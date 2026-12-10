#define _GNU_SOURCE
#include <link.h>
#include <stdio.h>
#include <sys/socket.h>
#include <sys/un.h>

#include <cstdlib>
#include <iostream>
#include <unistd.h>

#include "OvrDirectModeComponent.h"

#include "balvr_server/Logger.h"
#include "balvr_server/include/openvr_math.h"
#include <cerrno>
#include <cmath>
#include <cstring>
#include <vector>

#include <linux/dma-buf.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>

// Multiples of the frame interval. Allow up to 12 frames (~133 ms at 90 Hz) so GPU-bound
// VR games (like heavy VRChat worlds) don't have valid frames dropped in the mailbox while
// the previous frame finishes encoding.
constexpr double JobAgeLimitFrames = 12.0;

// Cap on the writer-fence poll, in frame intervals (~300 ms at 90 Hz). Heavy GPU-bound VR
// worlds can queue 70-150 ms of GPU work before the swapchain write fence signals; waiting
// long enough avoids throwing away valid frames while still bounding against a wedged GPU.
// If a fence still hasn't signaled by this deadline, the frame is dropped (never presented
// unguarded) so left and right eye textures can never go out of sync.
constexpr int64_t GpuWaitPollCapFrames = 27;

// Minimum age before render, ms. The compositor's own scene writes carry only
// detached pre-signaled placeholder fences, so the GPU-side fence wait cannot
// see them; this bounds how fresh such a write can be when the read starts
// without stacking a flat sleep on top of fence polling and dragging 90 Hz
// below frame rate.
constexpr int GuardMinAgeMs = 2;

// Rotational warp deadband (~0.5 deg: sin^2(0.25 deg) ~= 1.90e-5). Below this
// angle, skip PC-side rotational warping so the 1:1 foveal center is sampled
// without sub-pixel bilinear softening; the headset's OpenXR ATW still
// reprojects from the original render pose cleanly.
constexpr double WarpDeadbandSinHalfSq = 1.90e-5;

// The negotiated refresh rate expressed as a frame period.
static std::chrono::nanoseconds frameInterval() {
    return std::chrono::nanoseconds((int64_t)(1e9 / Settings_Instance()->m_refreshRate));
}

// Export the sync file a reader must wait on (the writer's fences) from a
// dma-buf fd. Returns the sync_file fd, or -1 when there is nothing to wait
// on or the kernel lacks the ioctl. The caller owns the returned fd.
static int exportReadSyncFile(int dmabufFd) {
#if defined(DMA_BUF_IOCTL_EXPORT_SYNC_FILE)
    struct dma_buf_export_sync_file exportInfo = {};
    exportInfo.flags = DMA_BUF_SYNC_READ;
    exportInfo.fd = -1;
    if (ioctl(dmabufFd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &exportInfo) != 0) {
        return -1;
    }
    return exportInfo.fd;
#else
    (void)dmabufFd;
    return -1;
#endif
}

// Close whichever of a job's fence fds are open. Every path that drops a
// job without presenting it owes this call.
static void closeWaitFds(int fds[2]) {
    for (int e = 0; e < 2; ++e) {
        if (fds[e] >= 0) {
            close(fds[e]);
            fds[e] = -1;
        }
    }
}

// Loose on purpose: it rejects zeroed and uninitialized poses, which miss by
// orders of magnitude, not accumulated rounding drift.
constexpr double UnitQuatNormSqTolerance = 0.1;

static bool IsUnitQuat(double w, double x, double y, double z) {
    double normSq = w * w + x * x + y * y + z * z;
    return normSq > 1.0 - UnitQuatNormSqTolerance && normSq < 1.0 + UnitQuatNormSqTolerance;
}

// Fill the warp push constants for a rotational reprojection from
// renderOrientation to latestOrientation. The shaders sample backwards, so the
// rotation they need is source-from-destination, R_render^T * R_latest; with
// the Hamilton product convention of openvr_math.h, conj(q_render) * q_latest
// composes the same way. Both quaternions are world-from-head, so the world
// frame cancels and the playspace transform never enters. Returns false, with
// params left disabled, on a degenerate FOV or a non-unit orientation.
static bool BuildWarpParams(
    const vr::HmdQuaternion_t& renderOrientation,
    const FfiQuat& latestOrientation,
    const FfiFov& leftFov,
    const FfiFov& rightFov,
    balvr::render::WarpParams& params,
    bool applyDeadband = true
) {
    float leftTans[4]
        = { tanf(leftFov.left), tanf(leftFov.right), tanf(leftFov.up), tanf(leftFov.down) };
    float rightTans[4]
        = { tanf(rightFov.left), tanf(rightFov.right), tanf(rightFov.up), tanf(rightFov.down) };
    if (leftTans[1] - leftTans[0] == 0.f || rightTans[1] - rightTans[0] == 0.f
        || leftTans[2] - leftTans[3] == 0.f || rightTans[2] - rightTans[3] == 0.f) {
        return false;
    }
    if (!IsUnitQuat(
            renderOrientation.w, renderOrientation.x, renderOrientation.y, renderOrientation.z
        )
        || !IsUnitQuat(
            latestOrientation.w, latestOrientation.x, latestOrientation.y, latestOrientation.z
        )) {
        return false;
    }

    vr::HmdQuaternion_t qLatest
        = { latestOrientation.w, latestOrientation.x, latestOrientation.y, latestOrientation.z };
    vr::HmdQuaternion_t qDelta = vrmath::quaternionConjugate(renderOrientation) * qLatest;

    const double sinHalfSq
        = qDelta.x * qDelta.x + qDelta.y * qDelta.y + qDelta.z * qDelta.z;
    if (applyDeadband && sinHalfSq < WarpDeadbandSinHalfSq) {
        return false;
    }

    params.rotationQuat[0] = static_cast<float>(qDelta.x);
    params.rotationQuat[1] = static_cast<float>(qDelta.y);
    params.rotationQuat[2] = static_cast<float>(qDelta.z);
    params.rotationQuat[3] = static_cast<float>(qDelta.w);
    memcpy(params.leftTans, leftTans, sizeof(leftTans));
    memcpy(params.rightTans, rightTans, sizeof(rightTans));
    params.enabled = 1;
    return true;
}

void OvrDirectModeComponent::SetViewParams(const FfiViewParams params[2]) {
    std::lock_guard<std::mutex> lock(m_viewParamsMutex);
    m_viewParams = std::array<FfiViewParams, 2> { params[0], params[1] };
}

OvrDirectModeComponent::OvrDirectModeComponent(std::shared_ptr<PoseHistory> poseHistory)
    : m_poseHistory(poseHistory)
    , m_submitLayer(0) {
    m_encodeWorker = std::thread(&OvrDirectModeComponent::EncodeWorkerLoop, this);
    StartVsyncAnnouncer();
}

OvrDirectModeComponent::~OvrDirectModeComponent() {
    // Stops before the encode worker: the announcer's grid is what
    // PostPresent holds against, and a hold outliving the worker leaves a
    // present waiting on a frame nothing will encode.
    StopVsyncAnnouncer();
    {
        std::lock_guard<std::mutex> lock(m_jobMutex);
        if (auto* pending = std::get_if<FrameJob>(&m_mailbox)) {
            closeWaitFds(pending->waitFds);
        }
        m_mailbox.emplace<MailboxExiting>();
    }
    m_jobCv.notify_one();
    if (m_encodeWorker.joinable()) {
        m_encodeWorker.join();
    }
    for (int fd : m_syncFds) {
        if (fd >= 0) {
            close(fd);
        }
    }
}

void OvrDirectModeComponent::DrainPendingJob() {
    std::lock_guard<std::mutex> lock(m_jobMutex);
    if (auto* pending = std::get_if<FrameJob>(&m_mailbox)) {
        closeWaitFds(pending->waitFds);
        m_mailbox.emplace<MailboxEmpty>();
    }
}

void OvrDirectModeComponent::EncodeWorkerLoop() {
    prctl(PR_SET_TIMERSLACK, 1UL, 0, 0, 0);
    uint64_t lastRealTargetTs = 0;
    vr::HmdQuaternion_t lastRealRenderOrientation = HmdQuaternion_Init(0.0, 0.0, 0.0, 1.0);
    uint64_t lastRealGeneration = 0;
    uint64_t lastSentStampTs = 0;
    auto lastEncodeStart = std::chrono::steady_clock::now();
    bool prevWasSynthetic = false;

    while (true) {
        FrameJob job;
        bool isSynthetic = false;
        {
            std::unique_lock<std::mutex> lock(m_jobMutex);
            bool const canRecomposite = (lastRealTargetTs > 0)
                && (GetVrPcOverlayQuads(lastRealTargetTs).count > 0);
            if (canRecomposite && std::holds_alternative<MailboxEmpty>(m_mailbox)) {
                double const hz
                    = std::max(30.0, static_cast<double>(Settings_Instance()->m_refreshRate));
                double const frameMs = 1000.0 / hz;
                // Wait 3.0x frame interval (~33 ms at 90 Hz) after a real game frame finishes so
                // brief compositor hiccups like Alt-Tab never enter synthetic mode; once in
                // synthetic fill mode (e.g. a 25-30 FPS game), pace at 1.0x frameMs.
                double const targetGapMs = prevWasSynthetic ? frameMs : (frameMs * 3.0);
                double const elapsedMs = std::chrono::duration<double, std::milli>(
                    std::chrono::steady_clock::now() - lastEncodeStart
                ).count();
                int const waitMs = elapsedMs >= targetGapMs
                    ? 1
                    : static_cast<int>(std::ceil(targetGapMs - elapsedMs));
                m_jobCv.wait_for(lock, std::chrono::milliseconds(waitMs), [this] {
                    return !std::holds_alternative<MailboxEmpty>(m_mailbox);
                });
            } else {
                m_jobCv.wait(lock, [this] {
                    return !std::holds_alternative<MailboxEmpty>(m_mailbox);
                });
            }
            if (std::holds_alternative<MailboxExiting>(m_mailbox)) {
                break;
            }
            if (auto* realJob = std::get_if<FrameJob>(&m_mailbox)) {
                job = std::move(*realJob);
                m_mailbox.emplace<MailboxEmpty>();
                m_inFlightSwapIdx[0].store(job.leftIdx % 3, std::memory_order_release);
                m_inFlightSwapIdx[1].store(job.rightIdx % 3, std::memory_order_release);
            } else {
                isSynthetic = true;
            }
        }

        if (isSynthetic) {
            try {
                std::lock_guard<std::mutex> encLock(m_encMutex);
                if (lastRealGeneration != m_encGeneration || !enc.canRecompositeOverlays()) {
                    lastRealTargetTs = 0;
                    prevWasSynthetic = false;
                    continue;
                }

                // Match Windows CEncoder::Run(): keep the cached baseVrSceneImg at lastRealTargetTs
                // (no PC warp) and clone its head pose onto a strictly monotonic +1us timestamp so
                // MediaCodec/StereoFrameGate never see duplicate microsecond PTS and headset ATW
                // handles head rotation cleanly.
                uint64_t const recompTs = std::max(lastSentStampTs, lastRealTargetTs) + 1000ULL;
                if (!CloneHeadPoseForRecomposite(lastRealTargetTs, recompTs)) {
                    lastRealTargetTs = 0;
                    prevWasSynthetic = false;
                    continue;
                }

                balvr::render::WarpParams const noWarp {};
                lastEncodeStart = std::chrono::steady_clock::now();
                enc.recomposite(recompTs, recompTs, noWarp);
                lastSentStampTs = recompTs;
                prevWasSynthetic = true;
            } catch (std::exception const& e) {
                Error("Encode worker (recomposite): %s\n", e.what());
                lastRealTargetTs = 0;
                prevWasSynthetic = false;
            }
            continue;
        }

        struct InFlightSlotGuard {
            std::atomic<uint32_t> (&slots)[2];
            bool active = true;
            void release() {
                if (active) {
                    slots[0].store(UINT32_MAX, std::memory_order_release);
                    slots[1].store(UINT32_MAX, std::memory_order_release);
                    active = false;
                }
            }
            ~InFlightSlotGuard() { release(); }
        } slotGuard { m_inFlightSwapIdx };

        auto const ageLimit = std::chrono::duration_cast<std::chrono::nanoseconds>(
            frameInterval() * JobAgeLimitFrames
        );
        if (std::chrono::steady_clock::now() - job.enqueueTime > ageLimit) {
            closeWaitFds(job.waitFds);
            continue;
        }

        // Strictly gate on both eyes' writer fences before reading the textures.
        // Never disarm fence synchronization and never present an unfinished frame:
        // reading an eye whose GPU write has not finished causes left/right eye desync.
        bool waitedRealFence = false;
        if (job.waitFds[0] >= 0 || job.waitFds[1] >= 0) {
            auto const pollStart = std::chrono::steady_clock::now();
            struct pollfd pfds[2] = {};
            nfds_t count = 0;
            for (int e = 0; e < 2; ++e) {
                if (job.waitFds[e] >= 0) {
                    pfds[count].fd = job.waitFds[e];
                    pfds[count].events = POLLIN;
                    ++count;
                }
            }
            auto const capNs = frameInterval() * GpuWaitPollCapFrames;
            auto const deadline = pollStart + capNs;
            bool allSignaled = false;
            while (!allSignaled) {
                int remainingMs = (int)std::chrono::duration_cast<std::chrono::milliseconds>(
                                      deadline - std::chrono::steady_clock::now()
                )
                                      .count();
                if (remainingMs < 0) {
                    break;
                }
                int const pr = poll(pfds, count, remainingMs);
                if (pr < 0) {
                    if (errno == EINTR) {
                        continue;
                    }
                    break;
                }
                if (pr == 0) {
                    break;
                }
                allSignaled = true;
                for (nfds_t i = 0; i < count; ++i) {
                    if ((pfds[i].revents & POLLIN) == 0) {
                        allSignaled = false;
                    }
                }
            }
            if (!allSignaled) {
                closeWaitFds(job.waitFds);
                if (++m_gpuWaitDropCount == 1 || (m_gpuWaitDropCount % 60) == 0) {
                    Warn(
                        "Encode worker: dropped unfinished frame after writer fence timeout "
                        "(total dropped=%u, revents=[0x%x, 0x%x])\n",
                        m_gpuWaitDropCount,
                        count > 0 ? pfds[0].revents : 0,
                        count > 1 ? pfds[1].revents : 0
                    );
                }
                continue;
            }
            auto const pollUs = std::chrono::duration_cast<std::chrono::microseconds>(
                                    std::chrono::steady_clock::now() - pollStart
            )
                                    .count();
            waitedRealFence = (pollUs >= 500);
            if (pollUs >= 50000) {
                static uint32_t slowFenceCount = 0;
                if (++slowFenceCount == 1 || (slowFenceCount % 60) == 0) {
                    Info(
                        "Encode worker: slow writer fence signaled after %.1f ms (count=%u)\n",
                        pollUs / 1000.0,
                        slowFenceCount
                    );
                }
            }
        }

        if (GuardMinAgeMs > 0 && !waitedRealFence) {
            auto const minReadyAt = job.enqueueTime + std::chrono::milliseconds(GuardMinAgeMs);
            auto const now = std::chrono::steady_clock::now();
            if (now < minReadyAt) {
                std::this_thread::sleep_until(minReadyAt);
            }
        }

        try {
            std::lock_guard<std::mutex> encLock(m_encMutex);

            if (job.generation != m_encGeneration) {
                closeWaitFds(job.waitFds);
                continue;
            }

            // Stamp real frames with their exact render pose timestamp (matching Windows), letting
            // the headset's OpenXR ATW handle head rotation at display scanout time. Skipping
            // PC-side rotational warp avoids both 1:1 foveal center bilinear softening and the
            // 0ms/22ms timestamp sawtooth caused by crossing the warp deadband.
            uint64_t stampTimestampNs = job.targetTimestampNs;
            balvr::render::WarpParams const warpParams {};

            if (stampTimestampNs <= lastSentStampTs) {
                uint64_t const nextTs = lastSentStampTs + 1000ULL;
                if (CloneHeadPoseForRecomposite(stampTimestampNs, nextTs)) {
                    stampTimestampNs = nextTs;
                }
            }

            lastEncodeStart = std::chrono::steady_clock::now();
            enc.present(
                job.leftIdx,
                job.rightIdx,
                stampTimestampNs,
                job.targetTimestampNs,
                warpParams,
                job.waitFds,
                job.bounds,
                [&slotGuard] { slotGuard.release(); }
            );
            // Measure idle gap for entering synthetic mode from the END of real encode so a
            // single slow real frame never immediately triggers synthetic re-compositing.
            lastEncodeStart = std::chrono::steady_clock::now();
            lastRealTargetTs = job.targetTimestampNs;
            lastRealRenderOrientation = job.renderOrientation;
            lastRealGeneration = job.generation;
            lastSentStampTs = std::max(lastSentStampTs, stampTimestampNs);
            prevWasSynthetic = false;
        } catch (std::exception const& e) {
            // An exception escaping a thread's start function is
            // std::terminate, which takes vrserver with it. Same recovery as
            // the compositor-thread paths: log, tear the encoder down, go
            // idle until the next client connect.
            // The job's fds may be partially consumed by the throw point, so
            // they are deliberately not closed here.
            Error("Encode worker: %s. Tearing down encoder and going idle.\n", e.what());
            std::lock_guard<std::mutex> encLock(m_encMutex);
            // The try block's lock released when the exception left it, so a
            // rebuild may have swapped the encoder in between. A moved
            // generation means this failure belongs to an encoder that no
            // longer exists; leave the new one alone.
            if (job.generation != m_encGeneration) {
                continue;
            }
            m_encGeneration++;
            try {
                enc.shutdown();
            } catch (std::exception const& e2) {
                // Teardown of already-broken state must not become the
                // std::terminate this handler exists to prevent.
                Error("Encode worker: teardown also failed: %s\n", e2.what());
            }
            EncoderState expected = EncoderState::Streaming;
            m_encoderState.compare_exchange_strong(expected, EncoderState::Idle);
        }
    }
}

void OvrDirectModeComponent::CreateSwapTextureSet(
    uint32_t unPid,
    const SwapTextureSetDesc_t* pSwapTextureSetDesc,
    SwapTextureSet_t* pOutSwapTextureSet
) {
    Info(
        "CreateSwapTextureSet pid=%d Format=%d %dx%d SampleCount=%d\n",
        unPid,
        pSwapTextureSetDesc->nFormat,
        pSwapTextureSetDesc->nWidth,
        pSwapTextureSetDesc->nHeight,
        pSwapTextureSetDesc->nSampleCount
    );

    auto processResource = std::make_shared<ProcessResource>();
    processResource->textDesc = *pSwapTextureSetDesc;
    processResource->pid = unPid;

    {
        auto pid = getpid();
        Info("VrServer PID %d\n", pid);
    }

    uint32_t usageFlags = static_cast<uint32_t>(
        vk::ImageUsageFlagBits::eTransferSrc | vk::ImageUsageFlagBits::eSampled
        | vk::ImageUsageFlagBits::eInputAttachment
    );

    uint32_t creationFlags = static_cast<uint32_t>(vk::ImageCreateFlagBits::eMutableFormat);

    auto cleanupLocal = [&]() {
        for (int j = 0; j < 3; j++) {
            if (processResource->sharedHandles[j]) {
                vr::VRIPCResourceManager()->UnrefResource(processResource->sharedHandles[j]);
                processResource->sharedHandles[j] = 0;
            }
            if (processResource->fds[j] >= 0) {
                close(processResource->fds[j]);
                processResource->fds[j] = -1;
            }
            pOutSwapTextureSet->rSharedTextureHandles[j] = 0;
        }
    };

    for (int i = 0; i < 3; i++) {
        vr::SharedTextureHandle_t myHandle = 0;
        bool success = vr::VRIPCResourceManager()->NewSharedVulkanImage(
            pSwapTextureSetDesc->nFormat,
            pSwapTextureSetDesc->nWidth,
            pSwapTextureSetDesc->nHeight,
            true,
            false,
            // No compute access: sRGB formats cannot be storage images, and
            // with it SteamVR's own scene arrives as linear values.
            false,
            1,
            1,
            creationFlags,
            usageFlags,
            &myHandle
        );

        if (!success) {
            Error("VRCIPCResourceManager: Failed to create shared texture\n");
            cleanupLocal();
            return;
        }

        uint64_t ipcHandle = 0;
        vr::VRIPCResourceManager()->RefResource(myHandle, &ipcHandle);

        int fd = -1;
        auto ret = vr::VRIPCResourceManager()->ReceiveSharedFd(ipcHandle, &fd);
        if (ret == false) {
            Error("Failed to get fd for texture\n");
            vr::VRIPCResourceManager()->UnrefResource(myHandle);
            cleanupLocal();
            return;
        }

        processResource->fds[i] = fd;
        processResource->sharedHandles[i] = myHandle;
        pOutSwapTextureSet->rSharedTextureHandles[i] = myHandle;
        Info("Created Texture %d %p\n", i, processResource->sharedHandles[i]);
    }

    {
        std::lock_guard<std::mutex> lock(m_presentMutex);
        for (int i = 0; i < 3; i++) {
            m_handleMap.insert(
                std::make_pair(processResource->sharedHandles[i], std::make_pair(processResource, i))
            );
        }
    }
}

/** Used to textures created using CreateSwapTextureSet.  Only one of the set's handles needs to be
 * used to destroy the entire set. */
void OvrDirectModeComponent::DestroySwapTextureSet(vr::SharedTextureHandle_t sharedTextureHandle) {
    Info("DestroySwapTextureSet %p\n", sharedTextureHandle);

    std::lock_guard<std::mutex> lock(m_presentMutex);
    auto id = m_handleMap.find(sharedTextureHandle);
    if (id != m_handleMap.end()) {
        auto p = id->second.first;
        CleanupProcessResource(p);
    } else {
        Debug("Requested to destroy not managing texture. handle:%p\n", sharedTextureHandle);
    }
}

/** Used to purge all texture sets for a given process. */
void OvrDirectModeComponent::DestroyAllSwapTextureSets(uint32_t unPid) {
    Info("DestroyAllSwapTextureSets pid=%d\n", unPid);

    std::lock_guard<std::mutex> lock(m_presentMutex);
    std::vector<std::shared_ptr<ProcessResource>> resourcesToDestroy;
    for (auto it = m_handleMap.begin(); it != m_handleMap.end(); ++it) {
        if (it->second.first->pid == unPid && it->second.second == 0) {
            resourcesToDestroy.push_back(it->second.first);
        }
    }
    for (const auto& p : resourcesToDestroy) {
        CleanupProcessResource(p);
    }
}

void OvrDirectModeComponent::CleanupProcessResource(
    const std::shared_ptr<ProcessResource>& processResource
) {
    for (int i = 0; i < 3; i++) {
        if (processResource->sharedHandles[i]) {
            vr::VRIPCResourceManager()->UnrefResource(processResource->sharedHandles[i]);
            m_handleMap.erase(processResource->sharedHandles[i]);
            processResource->sharedHandles[i] = 0;
        }
        if (processResource->fds[i] >= 0) {
            close(processResource->fds[i]);
            processResource->fds[i] = -1;
        }
    }
}

/** After Present returns, calls this to get the next index to use for rendering. */
void OvrDirectModeComponent::GetNextSwapTextureSetIndex(
    vr::SharedTextureHandle_t sharedTextureHandles[2], uint32_t (*pIndices)[2]
) {
    Debug("OvrDirectModeComponent::GetNextSwapTextureSetIndex");

    std::lock_guard<std::mutex> lock(m_presentMutex);
    for (int eye = 0; eye < 2; eye++) {
        auto it = m_handleMap.find(sharedTextureHandles[eye]);
        if (it == m_handleMap.end()) {
            continue;
        }
        auto& idx = it->second.first->nextIndex;
        uint32_t next = (idx + 1) % 3;
        uint32_t const inFlight = m_inFlightSwapIdx[eye].load(std::memory_order_acquire);
        if (next == inFlight) {
            next = (next + 1) % 3;
        }
        idx = next;
        if (pIndices) {
            (*pIndices)[eye] = idx;
        }
    }
}

/** Call once per layer to draw for this frame.  One shared texture handle per eye.  Textures must
 * be created using CreateSwapTextureSet and should be alternated per frame.  Call Present once all
 * layers have been submitted. */
void OvrDirectModeComponent::SubmitLayer(const SubmitLayerPerEye_t (&perEye)[2]) {
    std::lock_guard<std::mutex> lock(m_presentMutex);

    auto pPose = &perEye[0].mHmdPose; // TODO: are both poses the same? Name HMD suggests yes.

    if (m_submitLayer == 0) {
        // Detect FrameIndex of submitted frame by pPose.
        // This is important part to achieve smooth headtracking.
        // We search for history of TrackingInfo and find the TrackingInfo which have nearest matrix
        // value.

        auto pose = m_poseHistory->GetBestPoseMatch(*pPose);
        if (pose) {
            // found the frameIndex
            m_prevTargetTimestampNs = m_targetTimestampNs;
            m_targetTimestampNs = pose->targetTimestampNs;

            m_framePoseRotation.x = pose->motion.pose.orientation.x;
            m_framePoseRotation.y = pose->motion.pose.orientation.y;
            m_framePoseRotation.z = pose->motion.pose.orientation.z;
            m_framePoseRotation.w = pose->motion.pose.orientation.w;
        } else {
            m_targetTimestampNs = 0;
            m_framePoseRotation = HmdQuaternion_Init(0.0, 0.0, 0.0, 0.0);
        }
    }
    if (m_submitLayer < MAX_LAYERS) {
        m_submitLayers[m_submitLayer][0] = perEye[0];
        m_submitLayers[m_submitLayer][1] = perEye[1];
        m_submitLayer++;
    } else {
        Warn("Too many layers submitted!\n");
    }
}

/** Submits queued layers for display. */
void OvrDirectModeComponent::Present(vr::SharedTextureHandle_t syncTexture) {
    std::lock_guard<std::mutex> presentLock(m_presentMutex);
    int const layerCount = m_submitLayer;
    m_submitLayer = 0;

    switch (m_encoderState.load()) {
    case EncoderState::RebuildRequested: {
        Info("Rebuilding encoder from negotiated settings\n");
        DrainPendingJob();
        std::lock_guard<std::mutex> encLock(m_encMutex);
        m_encGeneration++;
        enc.shutdown();
        layer0Texts.fill(0);
        EncoderState expected = EncoderState::RebuildRequested;
        if (!m_encoderState.compare_exchange_strong(expected, EncoderState::Streaming)) {
            return;
        }
        break;
    }
    case EncoderState::ShutdownRequested: {
        DrainPendingJob();
        std::lock_guard<std::mutex> encLock(m_encMutex);
        m_encGeneration++;
        enc.shutdown();
        layer0Texts.fill(0);
        EncoderState expected = EncoderState::ShutdownRequested;
        m_encoderState.compare_exchange_strong(expected, EncoderState::Idle);
        return;
    }
    // Before a client connects there are no negotiated settings, so building
    // an encoder here would use wrong defaults and fail noisily. Do nothing
    // until streaming starts.
    case EncoderState::Idle:
        return;
    case EncoderState::Streaming:
        break;
    }

    if (layerCount <= 0) {
        return;
    }
    if (layerCount > 1) {
        static bool multiLayerLogged = false;
        if (!multiLayerLogged) {
            Warn("DirectMode Present received %d layers; compositing layer 0 only\n", layerCount);
            multiLayerLogged = true;
        }
    }

    std::optional<u32> leftIdx;
    std::optional<u32> rightIdx;

    for (u32 i = 0; i < layer0Texts.size(); ++i) {
        if (layer0Texts[i] == m_submitLayers[0][0].hTexture)
            leftIdx = i;

        if (layer0Texts[i] == m_submitLayers[0][1].hTexture)
            rightIdx = i;
    }

    if (!leftIdx.has_value() || !rightIdx.has_value()) {
        auto leftIt = m_handleMap.find(m_submitLayers[0][0].hTexture);
        auto rightIt = m_handleMap.find(m_submitLayers[0][1].hTexture);

        if (leftIt == m_handleMap.end() || rightIt == m_handleMap.end()) {
            Error(
                "Textures not found in handle map %llu, %llu\n",
                m_submitLayers[0][0].hTexture,
                m_submitLayers[0][1].hTexture
            );
            return;
        }

        std::array<int, 6> fds;

        // Vulkan takes ownership of an fd when it imports it, so the copies kept
        // in the handle map are only good for a single import. Hand it a dup
        // every time or the next rebuild fails with InvalidExternalHandle.
        for (u32 i = 0; i < 3; ++i) {
            layer0Texts[i] = leftIt->second.first->sharedHandles[i];
            fds[i] = dup(leftIt->second.first->fds[i]);
        }
        for (u32 i = 0; i < 3; ++i) {
            layer0Texts[i + 3] = rightIt->second.first->sharedHandles[i];
            fds[i + 3] = dup(rightIt->second.first->fds[i]);
        }

        for (u32 i = 0; i < fds.size(); ++i) {
            if (fds[i] == -1) {
                Error("Could not duplicate texture fd %u, skipping encoder setup\n", i);
                for (u32 j = 0; j < fds.size(); ++j) {
                    if (fds[j] != -1)
                        close(fds[j]);
                }
                layer0Texts.fill(0);
                return;
            }
        }

        // Keep a second dup of each texture fd for exporting write fences at
        // Present; Vulkan consumes the import dups below.
        for (u32 i = 0; i < fds.size(); ++i) {
            if (m_syncFds[i] >= 0) {
                close(m_syncFds[i]);
            }
            m_syncFds[i] = dup(fds[i]);
        }

        auto const& settings = Settings_Instance();

        // Hopefully it's the same for both eyes in a layer
        auto& desc = leftIt->second.first->textDesc;

        balvr::render::RendererCreateInfo rendererCI {
            .format = (vk::Format)(VkFormat)desc.nFormat,
            .inputEyeExtent {
                .width = desc.nWidth,
                .height = desc.nHeight,
            },
            .outputExtent {
                .width = settings->m_recommendedTargetWidth,
                .height = settings->m_recommendedTargetHeight,
            },
            .inputImgFds = fds,
        };

        // Renderer and encoder setup can throw (Vulkan import, VAAPI). An
        // exception escaping Present kills vrserver, so log and stay idle.
        DrainPendingJob();
        std::lock_guard<std::mutex> encLock(m_encMutex);
        m_encGeneration++;

        try {
            enc.createImages(rendererCI);
            enc.initEncoding();
        } catch (std::exception const& e) {
            Error(
                "Could not set up the encoder: %s. Staying idle until the next client connect.\n",
                e.what()
            );
            enc.shutdown();
            layer0Texts.fill(0);
            EncoderState expected = EncoderState::Streaming;
            m_encoderState.compare_exchange_strong(expected, EncoderState::Idle);
        }

        // We'll get em next time
        return;
    }

    // TODO: Merge layers or something

    FrameJob job {};
    job.leftIdx = leftIdx.value();
    job.rightIdx = rightIdx.value();
    job.targetTimestampNs = m_targetTimestampNs;
    job.renderOrientation = m_framePoseRotation;
    job.generation = m_encGeneration;
    job.enqueueTime = std::chrono::steady_clock::now();
    for (int e = 0; e < 2; ++e) {
        auto const& b = m_submitLayers[0][e].bounds;
        job.bounds[e] = { b.uMin, b.vMin, b.uMax, b.vMax };
    }

    // Export each eye's write fences so the render submission starts exactly
    // when the writer finishes. Both eyes or neither: a single armed eye
    // would order one read correctly and leave the other racing, which is
    // strictly harder to diagnose than the symmetric fallback.
    {
        u32 const eyeSlot[2] = { leftIdx.value(), rightIdx.value() };
        for (int e = 0; e < 2; ++e) {
            if (m_syncFds[eyeSlot[e]] >= 0) {
                job.waitFds[e] = exportReadSyncFile(m_syncFds[eyeSlot[e]]);
            }
        }
        if (job.waitFds[0] < 0 || job.waitFds[1] < 0) {
            closeWaitFds(job.waitFds);
        }
    }

    {
        std::lock_guard<std::mutex> lock(m_jobMutex);
        if (std::holds_alternative<MailboxExiting>(m_mailbox)) {
            // Teardown already drained the mailbox; do not repopulate it.
            closeWaitFds(job.waitFds);
            return;
        }
        // Latest wins: a still-pending job is replaced, and its fences will
        // never be waited on, so close them here.
        if (auto* pending = std::get_if<FrameJob>(&m_mailbox)) {
            closeWaitFds(pending->waitFds);
        }
        m_mailbox.emplace<FrameJob>(std::move(job));
    }
    m_jobCv.notify_one();
}

void OvrDirectModeComponent::PostPresent(const Throttling_t* pThrottling) {
    // Prop_Hmd_SupportsAppThrottling_Bool is set, so SteamVR sends throttle
    // hints here and predicts poses assuming we honor them. Ignoring them
    // while it throttles an app predicts poses for a cadence we are not
    // keeping, which reprojects the world against head motion.
    uint32_t throttleFrames = 0;
    if (pThrottling != nullptr) {
        throttleFrames = pThrottling->nFramesToThrottle;
        if (pThrottling->nFramesToThrottle != m_lastThrottleFrames
            || pThrottling->nAdditionalFramesToPredict != m_lastPredictFrames) {
            m_lastThrottleFrames = pThrottling->nFramesToThrottle;
            m_lastPredictFrames = pThrottling->nAdditionalFramesToPredict;
            Info(
                "Throttling: framesToThrottle=%u additionalFramesToPredict=%u\n",
                pThrottling->nFramesToThrottle,
                pThrottling->nAdditionalFramesToPredict
            );
        }
    }

    PaceAfterPresent(throttleFrames);
}

void OvrDirectModeComponent::GetFrameTiming(vr::DriverDirectMode_FrameTiming* pFrameTiming) {
    if (pFrameTiming == nullptr
        || pFrameTiming->m_nSize < sizeof(vr::DriverDirectMode_FrameTiming)) {
        return;
    }

    // Skipped ticks are not reported as dropped frames: the compositor reads a
    // drop as GPU overload and enables interleaved reprojection, which halves
    // the rate, so the grid then skips a tick every frame and reports another
    // drop, throttled from then on. Consume the counter without reporting it
    // until there is a channel that does not throttle.
    (void)TakeSkippedVsyncs();
    pFrameTiming->m_nNumFramePresents = 1;
    pFrameTiming->m_nNumMisPresented = 0;
    pFrameTiming->m_nNumDroppedFrames = 0;
    // These bits overlap the throttle mask and must not be echoed back
    // unhandled, per the interface header.
    pFrameTiming->m_nReprojectionFlags = 0;
}
