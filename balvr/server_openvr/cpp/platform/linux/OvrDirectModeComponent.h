#pragma once
#include "balvr_server/PoseHistory.h"
#include "balvr_server/Utils.h"
#include "balvr_server/bindings.h"
#include "openvr_driver.h"

#include "balvr_server/Settings.h"

#include <array>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <thread>
#include <variant>

#include <vulkan/vulkan.h>

#include "Encoder.hpp"

class OvrDirectModeComponent : public vr::IVRDriverDirectModeComponent {
public:
    OvrDirectModeComponent(
        /* std::shared_ptr<Renderer> pVKRender,  */ std::shared_ptr<PoseHistory> poseHistory
    );
    ~OvrDirectModeComponent();

    void RequestIdr() { enc.requestIdr(); }

    // Called from the event loop thread when negotiated settings arrive.
    // The state change itself is applied on the compositor thread inside
    // Present, which then builds the encoder from the new settings.
    void RequestEncoderReset() { m_encoderState = EncoderState::RebuildRequested; }

    // Called from the event loop thread when the client disconnects. Present
    // tears the encoder down and goes idle until the next connect.
    void RequestEncoderShutdown() { m_encoderState = EncoderState::ShutdownRequested; }

    // Called on the event loop thread whenever the client's projection
    // changes. Supplies the per-eye FOV the reprojection needs.
    void SetViewParams(const FfiViewParams params[2]);

    /** Specific to Oculus compositor support, textures supplied must be created using this method.
     */
    virtual void CreateSwapTextureSet(
        uint32_t unPid,
        const SwapTextureSetDesc_t* pSwapTextureSetDesc,
        SwapTextureSet_t* pOutSwapTextureSet
    );

    /** Used to textures created using CreateSwapTextureSet.  Only one of the set's handles needs to
     * be used to destroy the entire set. */
    virtual void DestroySwapTextureSet(vr::SharedTextureHandle_t sharedTextureHandle);

    /** Used to purge all texture sets for a given process. */
    virtual void DestroyAllSwapTextureSets(uint32_t unPid);

    /** After Present returns, calls this to get the next index to use for rendering. */
    virtual void GetNextSwapTextureSetIndex(
        vr::SharedTextureHandle_t sharedTextureHandles[2], uint32_t (*pIndices)[2]
    );

    /** Call once per layer to draw for this frame.  One shared texture handle per eye.  Textures
     * must be created using CreateSwapTextureSet and should be alternated per frame.  Call Present
     * once all layers have been submitted. */
    virtual void SubmitLayer(const SubmitLayerPerEye_t (&perEye)[2]);

    /** Submits queued layers for display. */
    virtual void Present(vr::SharedTextureHandle_t syncTexture);

    /** Called after Present to allow driver to take more time until vsync after they've
     * successfully acquired the sync texture in Present.*/
    virtual void PostPresent(const Throttling_t* pThrottling);

    /** Called to get additional frame timing stats from driver. */
    virtual void GetFrameTiming(vr::DriverDirectMode_FrameTiming* pFrameTiming);

private:
    std::shared_ptr<PoseHistory> m_poseHistory;

    // Resource for each process
    struct ProcessResource {
        vr::SharedTextureHandle_t sharedHandles[3] = { 0, 0, 0 };
        int fds[3] = { -1, -1, -1 };
        SwapTextureSetDesc_t textDesc = {};
        uint32_t pid = 0;
        uint32_t nextIndex = 0;
    };
    std::map<vr::SharedTextureHandle_t, std::pair<std::shared_ptr<ProcessResource>, int>>
        m_handleMap;
    void CleanupProcessResource(const std::shared_ptr<ProcessResource>& processResource);

    static const int MAX_LAYERS = 10;
    int m_submitLayer = 0;
    SubmitLayerPerEye_t m_submitLayers[MAX_LAYERS][2] = {};
    vr::HmdQuaternion_t m_framePoseRotation = {};
    uint64_t m_targetTimestampNs = 0;
    uint64_t m_prevTargetTimestampNs = 0;

    std::array<vr::SharedTextureHandle_t, 6> layer0Texts {};

    balvr::Encoder enc;

    // Written by the event loop thread, applied and advanced by the
    // compositor thread at the top of Present.
    enum class EncoderState { Idle, RebuildRequested, Streaming, ShutdownRequested };
    std::atomic<EncoderState> m_encoderState { EncoderState::Idle };

    std::mutex m_presentMutex;

    // Last throttle hints, for change logging only.
    uint32_t m_lastThrottleFrames = 0;
    uint32_t m_lastPredictFrames = 0;

    // Single-slot latest-wins mailbox: at steady state the worker drains
    // faster than frames arrive, and if it falls behind, the newest frame
    // replaces the stale pending one.
    struct FrameJob {
        uint32_t leftIdx = 0;
        uint32_t rightIdx = 0;
        uint64_t targetTimestampNs = 0;
        // Orientation the layer was rendered with, captured in Present. The
        // worker needs it to build the reprojection, and it cannot read
        // m_framePoseRotation itself because the compositor thread has
        // overwritten it by then.
        vr::HmdQuaternion_t renderOrientation{};
        // Encoder-state generation this job was built against. The worker
        // discards the job if the generation moved (rebuild, shutdown, set
        // switch) between enqueue and processing.
        uint64_t generation = 0;
        balvr::render::EyeBounds bounds[2] {};
        // sync_file fds exported from the eye textures' write fences in
        // Present. Owned by the job: moved-from jobs reset waitFds to {-1, -1}
        // so fds can never be double-closed.
        int waitFds[2] = { -1, -1 };
        std::chrono::steady_clock::time_point enqueueTime{};

        FrameJob() = default;
        FrameJob(const FrameJob&) = delete;
        FrameJob& operator=(const FrameJob&) = delete;
        FrameJob(FrameJob&& other) noexcept
            : leftIdx(other.leftIdx)
            , rightIdx(other.rightIdx)
            , targetTimestampNs(other.targetTimestampNs)
            , renderOrientation(other.renderOrientation)
            , generation(other.generation)
            , bounds{ other.bounds[0], other.bounds[1] }
            , waitFds{ other.waitFds[0], other.waitFds[1] }
            , enqueueTime(other.enqueueTime) {
            other.waitFds[0] = -1;
            other.waitFds[1] = -1;
        }
        FrameJob& operator=(FrameJob&& other) noexcept {
            if (this != &other) {
                leftIdx = other.leftIdx;
                rightIdx = other.rightIdx;
                targetTimestampNs = other.targetTimestampNs;
                renderOrientation = other.renderOrientation;
                generation = other.generation;
                bounds[0] = other.bounds[0];
                bounds[1] = other.bounds[1];
                waitFds[0] = other.waitFds[0];
                waitFds[1] = other.waitFds[1];
                enqueueTime = other.enqueueTime;
                other.waitFds[0] = -1;
                other.waitFds[1] = -1;
            }
            return *this;
        }
    };
    void EncodeWorkerLoop();
    // Drop a pending job. Call before any path that touches the encoder from
    // the compositor thread.
    void DrainPendingJob();

    struct MailboxEmpty {};
    struct MailboxExiting {};
    using Mailbox = std::variant<MailboxEmpty, FrameJob, MailboxExiting>;

    std::thread m_encodeWorker;
    std::mutex m_jobMutex;
    std::condition_variable m_jobCv;
    Mailbox m_mailbox{ MailboxEmpty{} };
    // Swapchain slot (0..2) per eye currently being read by EncodeWorkerLoop (from popping
    // a FrameJob until Renderer::render() completes). GetNextSwapTextureSetIndex skips these
    // slots so vrcompositor can never overwrite an eye texture while we are reading it.
    std::atomic<uint32_t> m_inFlightSwapIdx[2] { UINT32_MAX, UINT32_MAX };
    // Serializes encoder access: the worker's per-frame enc.present against
    // the compositor thread's rebuild and shutdown paths. Never held together
    // with m_jobMutex.
    std::mutex m_encMutex;
    // Incremented under m_encMutex by every compositor-thread path that
    // mutates encoder state. A job whose generation is stale gets dropped
    // instead of presenting old indices against rebuilt state.
    uint64_t m_encGeneration = 0;

    // A second dup of each imported texture fd, kept for exporting the
    // writer's fences at Present. Replaced wholesale on every texture-set
    // switch, so stale sets never accumulate.
    int m_syncFds[6] = { -1, -1, -1, -1, -1, -1 };
    uint32_t m_gpuWaitDropCount = 0;

    // Written by the event loop thread in SetViewParams, read by the worker.
    // Invalid until the client's projection arrives, and the reprojection
    // stays off until then because it has no FOV to build a ray from.
    std::mutex m_viewParamsMutex;
    std::optional<std::array<FfiViewParams, 2>> m_viewParams;
};
