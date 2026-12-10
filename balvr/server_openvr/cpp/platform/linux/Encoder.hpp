#pragma once

#include <fstream>
#include <memory>
#include <optional>
#include <stdexcept>
#include <type_traits>

#include "EncodePipeline.h"
#include "EncodePipelinePyrowave.h"
#include "Renderer.hpp"

#include "balvr_server/IDRScheduler.h"
#include "balvr_server/Settings.h"
#include "balvr_server/bindings.h"
#include <algorithm>
#include <cmath>
#include <condition_variable>
#include <functional>
#include <mutex>
#include <thread>
#include <unistd.h>

namespace balvr {

// TODO: Move to source file
template <typename... T>
concept floats = (std::is_same_v<float, T> && ...);

template <typename... T>
auto makeSpecs(T... args)
    requires floats<T...>
{
    render::PipelineCreateInfo info {};

    constexpr auto Size = sizeof(float);
    u32 index = 0;

    // NOTE: This only works with little endian (but what pcvr target is big endian anyway)
    auto put = [&](float data) {
        std::array<u8, Size> arr;
        memcpy(arr.data(), reinterpret_cast<u8*>(&data), arr.size());

        auto const offset = static_cast<u32>(info.specData.size());
        info.specData.insert(info.specData.end(), arr.begin(), arr.end());
        info.specs.push_back({
            .constantID = index,
            .offset = offset,
            .size = Size,
        });
        ++index;
    };

    (put(args), ...);

    return info;
}

inline auto makeColorCorrection(vk::Extent2D extent) {
    // Width and height only. The slider values are push constants so they can
    // change without rebuilding this pipeline. Order matches color.comp.
    auto info = makeSpecs((float)extent.width, (float)extent.height);

    info.shaderData = std::vector(
        COLOR_SHADER_COMP_SPV_PTR, COLOR_SHADER_COMP_SPV_PTR + COLOR_SHADER_COMP_SPV_LEN
    );

    return info;
}

// The encoder-aligned parameters are computed on the Rust side from the
// negotiated config. The center shifts are not specialization constants: they
// can move every frame and reach the shader as push constants.
inline auto makeFoveation(Settings const& settings) {
    auto const& params = settings.m_foveatedEncoding;

    vk::Extent2D outSize {
        .width = params.encodedViewResolution[0] * 2,
        .height = params.encodedViewResolution[1],
    };

    // The order of this needs to be kept in sync with the shader!
    // clang-format off
    auto info = makeSpecs(
        params.viewRatio[0],
        params.viewRatio[1],
        params.centerSize[0],
        params.centerSize[1],
        params.edgeRatio[0],
        params.edgeRatio[1]);
    // clang-format on

    info.shaderData
        = std::vector(FFR_SHADER_COMP_SPV_PTR, FFR_SHADER_COMP_SPV_PTR + FFR_SHADER_COMP_SPV_LEN);

    return std::tuple(info, outSize);
}

class Encoder {
    // Single-task persistent worker thread so Eye 1 VA-API encode and PyroWave inset encode
    // overlap with Eye 0 VA-API encode with zero per-frame thread creation overhead.
    class ParallelWorker {
        std::mutex mtx;
        std::condition_variable cv;
        std::function<void()> task;
        std::exception_ptr err;
        bool busy = false;
        bool exiting = false;
        std::thread worker;

    public:
        ParallelWorker()
            : worker([this] {
                while (true) {
                    std::function<void()> fn;
                    {
                        std::unique_lock<std::mutex> lock(mtx);
                        cv.wait(lock, [this] { return busy || exiting; });
                        if (exiting && !busy) {
                            break;
                        }
                        fn = std::move(task);
                    }
                    std::exception_ptr caught;
                    try {
                        if (fn) {
                            fn();
                        }
                    } catch (...) {
                        caught = std::current_exception();
                    }
                    {
                        std::lock_guard<std::mutex> lock(mtx);
                        err = caught;
                        busy = false;
                    }
                    cv.notify_one();
                }
            }) { }

        ~ParallelWorker() {
            {
                std::lock_guard<std::mutex> lock(mtx);
                exiting = true;
            }
            cv.notify_one();
            if (worker.joinable()) {
                worker.join();
            }
        }

        void start(std::function<void()> fn) {
            {
                std::lock_guard<std::mutex> lock(mtx);
                task = std::move(fn);
                err = nullptr;
                busy = true;
            }
            cv.notify_one();
        }

        void wait() {
            std::exception_ptr toRethrow;
            {
                std::unique_lock<std::mutex> lock(mtx);
                cv.wait(lock, [this] { return !busy; });
                toRethrow = err;
                err = nullptr;
            }
            if (toRethrow) {
                std::rethrow_exception(toRethrow);
            }
        }
    };

    // Owns renderer, frame(s), and encoder(s) together so teardown always destroys them
    // in strict reverse dependency order: workers -> encoders -> frames -> renderer.
    struct ActiveEncodeSession {
        VkContext& vkCtx;
        render::Renderer renderer;
        std::unique_ptr<VkFrame> frames[2];
        std::unique_ptr<EncodePipeline> encoders[2];
        std::unique_ptr<EncodePipelinePyrowave> insetEncoder;
        ParallelWorker eye1Worker;
        ParallelWorker insetWorker;
        uint16_t insetOrigins[2][2] {};
        bool insetReadyForFrame = false;
        // Whether the pass chain ends in a shader carrying the warp fold (ffr.comp or quad.comp).
        bool warpCapableChain = false;
        bool perEyeStreams = false;

        ActiveEncodeSession(
            VkContext& ctx,
            render::RendererCreateInfo const& rendererCI,
            std::vector<render::PipelineCreateInfo> const& pipeCIs,
            bool warpCapable,
            bool perEye
        )
            : vkCtx(ctx)
            , renderer(ctx, rendererCI, pipeCIs)
            , warpCapableChain(warpCapable)
            , perEyeStreams(perEye) { }

        ActiveEncodeSession(ActiveEncodeSession const&) = delete;
        ActiveEncodeSession& operator=(ActiveEncodeSession const&) = delete;

        ~ActiveEncodeSession() {
            insetEncoder.reset();
            encoders[1].reset();
            encoders[0].reset();
            frames[1].reset();
            frames[0].reset();
            renderer.destroy(vkCtx);
        }
    };

    vk::Extent2D outExtent;

    VkContext vkCtx;

    std::optional<ActiveEncodeSession> session;
    bool encoderMissingLogged = false;
    IDRScheduler idrScheduler;

public:
    // TODO: How are we supposed to match the physical device with direct mode?
    Encoder()
        : vkCtx(
              std::vector<u8> {}, Settings_Instance() ? Settings_Instance()->m_nAdapterIndex : -1
          ) { }

    void createImages(render::RendererCreateInfo rendererCI) {
        session.reset();

        auto const& settings = Settings_Instance();

        vk::Extent2D inExtent {
            .width = rendererCI.inputEyeExtent.width * 2,
            .height = rendererCI.inputEyeExtent.height,
        };

        std::vector<render::PipelineCreateInfo> pipeCIs;

        // When foveated encoding is enabled, color correction and center-only sharpening are
        // fused into ffr.comp (eliminating a full 5120x2560 read/write pass and peripheral
        // sharpening ringing). Only add standalone color.comp when foveation is disabled.
        bool const standaloneColor
            = settings->m_enableColorCorrection && !settings->m_enableFoveatedEncoding;
        if (standaloneColor)
            pipeCIs.push_back(makeColorCorrection(inExtent));

        // NOTE: This needs to be last as it needs to render into the output image
        if (settings->m_enableFoveatedEncoding) {
            auto [info, newExtent] = makeFoveation(*settings);
            rendererCI.outputExtent = newExtent;

            pipeCIs.push_back(info);
        }

        bool warpCapable = false;
        if (pipeCIs.empty()) {
            pipeCIs.push_back({
                .shaderData = std::vector(
                    QUAD_SHADER_COMP_SPV_PTR, QUAD_SHADER_COMP_SPV_PTR + QUAD_SHADER_COMP_SPV_LEN
                ),
            });
            warpCapable = true;
        } else {
            warpCapable = settings->m_enableFoveatedEncoding;
        }

        outExtent = rendererCI.outputExtent;
        bool const perEye
            = (settings->m_codec != BALVR_CODEC_PYROWAVE) && (outExtent.width % 2 == 0);
        rendererCI.perEyeOutputs = perEye;
        rendererCI.use10BitOutput
            = (settings->m_codec == BALVR_CODEC_HEVC || settings->m_codec == BALVR_CODEC_AV1)
            && settings->m_use10bitEncoder && vkCtx.meta.vendor != Vendor::Nvidia
            && vkCtx.meta.feats.features.shaderStorageImageWriteWithoutFormat;
#ifdef BALVR_HAS_PYROWAVE
        if (perEye && settings->m_enableFoveatedEncoding && settings->m_fovealInsetSize > 0
            && !settings->m_enableHdr) {
            rendererCI.fovealInsetSize = settings->m_fovealInsetSize;
        }
#endif
        session.emplace(vkCtx, rendererCI, pipeCIs, warpCapable, perEye);
        session->renderer.standaloneColorPass = standaloneColor;
        session->renderer.colorCorrectionEnabled = settings->m_enableColorCorrection;
        session->renderer.encodingGamma
            = (settings->m_encodingGamma > 1e-4) ? static_cast<float>(settings->m_encodingGamma) : 1.f;
        session->renderer.gazeAaStrength = settings->m_gazeAaStrength;
        if (settings->m_enableColorCorrection) {
            session->renderer.colorCorrection = {
                .brightness = settings->m_brightness,
                .contrast = settings->m_contrast + 1.f,
                .saturation = settings->m_saturation + 1.f,
                .gamma = settings->m_gamma,
                .sharpening = settings->m_sharpening,
                .red = settings->m_red,
                .green = settings->m_green,
                .blue = settings->m_blue,
            };
        }
    }

    void initEncoding() {
        if (!session) {
            throw std::runtime_error("createImages() must be called before initEncoding()");
        }

        VkPhysicalDeviceDrmPropertiesEXT drmProps = {};
        drmProps.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT;

        VkPhysicalDeviceProperties2 deviceProps = {};
        deviceProps.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        deviceProps.pNext = &drmProps;
        vkGetPhysicalDeviceProperties2(vkCtx.physDev, &deviceProps);

        std::string devicePath;
        for (int i = 128; i < 136; ++i) {
            auto path = "/dev/dri/renderD" + std::to_string(i);
            int fd = open(path.c_str(), O_RDONLY);
            if (fd == -1) {
                continue;
            }
            struct stat s = {};
            int ret = fstat(fd, &s);
            close(fd);
            if (ret != 0) {
                continue;
            }
            dev_t primaryDev = makedev(drmProps.primaryMajor, drmProps.primaryMinor);
            dev_t renderDev = makedev(drmProps.renderMajor, drmProps.renderMinor);
            if (primaryDev == s.st_rdev || renderDev == s.st_rdev) {
                devicePath = path;
                break;
            }
        }
        if (devicePath.empty()) {
            devicePath = "/dev/dri/renderD128";
        }
        Info("Using device path %s", devicePath.c_str());

        // av_log_set_level(AV_LOG_DEBUG);

        if (session->perEyeStreams) {
            u32 const eyeW = outExtent.width / 2;
            for (u32 eye = 0; eye < 2; ++eye) {
                auto out = session->renderer.getEyeOutput(eye);
                session->frames[eye] = std::make_unique<VkFrame>(
                    vkCtx, out.image.image, out.imageCI, out.size, out.image.memory, out.drm
                );
                session->encoders[eye] = EncodePipeline::Create(
                    vkCtx,
                    devicePath,
                    *session->frames[eye],
                    eyeW,
                    outExtent.height,
                    static_cast<int>(eye)
                );
                if (!session->encoders[eye]) {
                    throw std::runtime_error("no usable encoder for the current settings");
                }
            }
#ifdef BALVR_HAS_PYROWAVE
            u32 const insetSize = session->renderer.getFovealInsetSize();
            if (insetSize > 0) {
                try {
                    session->insetEncoder = std::make_unique<EncodePipelinePyrowave>(
                        vkCtx,
                        session->renderer.getInsetOutput(),
                        insetSize * 2,
                        insetSize,
                        true
                    );
                } catch (std::exception const& e) {
                    Error("Foveal inset disabled: PyroWave inset encoder init failed (%s)", e.what());
                    session->insetEncoder.reset();
                }
            }
#endif
        } else if (Settings_Instance()->m_codec == BALVR_CODEC_PYROWAVE) {
            auto out = session->renderer.getOutput();
            session->encoders[0] = std::make_unique<EncodePipelinePyrowave>(
                vkCtx, out, outExtent.width, outExtent.height, false
            );
        } else {
            auto out = session->renderer.getOutput();
            session->frames[0] = std::make_unique<VkFrame>(
                vkCtx, out.image.image, out.imageCI, out.size, out.image.memory, out.drm
            );
            session->encoders[0] = EncodePipeline::Create(
                vkCtx, devicePath, *session->frames[0], outExtent.width, outExtent.height, -1
            );
            if (!session->encoders[0]) {
                throw std::runtime_error("no usable encoder for the current settings");
            }
        }
        encoderMissingLogged = false;

        idrScheduler.OnStreamStart();
    }

    // Tears down the encode pipeline so the next createImages + initEncoding
    // rebuilds from current settings. Only call this from the thread that runs present().
    void shutdown() {
        // Drain the queue before releasing the frame. Nothing on the VAAPI
        // path leaves Vulkan work in flight, but the Nvidia path signals the
        // frame's semaphore from a queue submission and will need this when
        // it comes back.
        vkCtx.dev.waitIdle();

        session.reset();
        encoderMissingLogged = false;
    }

    // waitFds are sync_file fds the render submission must wait on before
    // sampling the eye textures; ownership transfers here on every path.
    // onInputsReleased, if provided, is called as soon as the GPU finishes reading
    // the input swapchain eye textures (before VA-API encoding starts).
    void present(
        u32 leftIdx,
        u32 rightIdx,
        u64 targetTimestampNs,
        u64 renderTimestampNs,
        render::WarpParams const& warp,
        int const waitFds[2],
        render::EyeBounds const bounds[2] = nullptr,
        std::function<void()> onInputsReleased = {}
    ) {
        if (!session || !session->encoders[0]
            || (session->perEyeStreams && !session->encoders[1])) {
            for (int e = 0; e < 2; ++e) {
                if (waitFds[e] >= 0) {
                    close(waitFds[e]);
                }
            }
            if (onInputsReleased) {
                onInputsReleased();
            }
            // Say it once instead of at frame rate.
            if (!encoderMissingLogged) {
                Error("Encoder not initialized, skipping frames until it is rebuilt.\n");
                encoderMissingLogged = true;
            }
            return;
        }
        session->renderer.warpParams = warp;
        if (bounds != nullptr) {
            session->renderer.eyeBounds[0] = bounds[0];
            session->renderer.eyeBounds[1] = bounds[1];
        } else {
            session->renderer.eyeBounds[0] = {};
            session->renderer.eyeBounds[1] = {};
        }
        ReportPresent(targetTimestampNs, 0);
        updateFoveationCenters(targetTimestampNs);
        updateColorCorrection();
        // Overlay panels are composited onto stagingImgs[0] BEFORE ffr.comp/quad.comp applies
        // rotational warp (renderOrientation -> targetTimestampNs), so query the panel eye views
        // at the pre-warp renderTimestampNs to avoid double-rotating them.
        session->renderer.pcOverlayMask = GetVrPcOverlayQuads(
            renderTimestampNs != 0 ? renderTimestampNs : targetTimestampNs
        );
        session->renderer.render(vkCtx, leftIdx, rightIdx, waitFds);
        if (onInputsReleased) {
            onInputsReleased();
        }
        ReportComposed(targetTimestampNs, 0);
        encodeAndTransmit(targetTimestampNs);
    }

    bool canRecompositeOverlays() const {
        return session && session->encoders[0] && (!session->perEyeStreams || session->encoders[1])
            && session->renderer.hasBaseVrSceneReady();
    }

    void recomposite(
        u64 targetTimestampNs, u64 renderTimestampNs, render::WarpParams const& warp
    ) {
        if (!canRecompositeOverlays()) {
            return;
        }
        session->renderer.warpParams = warp;
        ReportPresent(targetTimestampNs, 0);
        updateFoveationCenters(targetTimestampNs);
        updateColorCorrection();
        session->renderer.pcOverlayMask = GetVrPcOverlayQuads(
            renderTimestampNs != 0 ? renderTimestampNs : targetTimestampNs
        );
        session->renderer.recompositeOverlays(vkCtx);
        ReportComposed(targetTimestampNs, 0);
        encodeAndTransmit(targetTimestampNs);
    }

    void requestIdr() { idrScheduler.InsertIDR(); }

    // True when engaging the reprojection actually warps pixels with the
    // current pass chain. Also false while the encoder has not been built.
    bool warpCapable() const { return session && session->warpCapableChain; }

private:
    void encodeAndTransmit(u64 targetTimestampNs) {
        auto params = GetDynamicEncoderParams();
        bool const idr = idrScheduler.CheckIDRInsertion();

        if (session->perEyeStreams) {
            auto eyeParams = params;
            if (eyeParams.updated && eyeParams.bitrate_bps > 0) {
                eyeParams.bitrate_bps = std::max<uint64_t>(1, eyeParams.bitrate_bps / 2);
            }
            // Run Eye 0, Eye 1, and PyroWave foveal inset concurrently: FFmpeg vaapi_encode blocks
            // inside avcodec_send_frame (and scale_vaapi), so serializing them doubled encode time.
            session->eye1Worker.start([this, eyeParams, targetTimestampNs, idr] {
                session->encoders[1]->SetParams(eyeParams);
                session->encoders[1]->PushFrame(targetTimestampNs, idr);
                balvr::FramePacket framePacket {};
                if (session->encoders[1]->GetEncoded(framePacket)) {
                    uint64_t const pktTs = framePacket.pts > 0
                        ? static_cast<uint64_t>(framePacket.pts)
                        : targetTimestampNs;
                    ParseFrameNals(
                        session->encoders[1]->GetCodec(),
                        framePacket.data,
                        framePacket.size,
                        pktTs,
                        framePacket.isIDR,
                        true,
                        1
                    );
                }
            });
            bool const runInset = session->insetEncoder && session->insetReadyForFrame;
            if (runInset) {
                session->insetWorker.start([this, targetTimestampNs] {
                    session->insetEncoder->TransmitInset(targetTimestampNs, session->insetOrigins);
                });
            }

            std::exception_ptr eye0Err;
            try {
                session->encoders[0]->SetParams(eyeParams);
                session->encoders[0]->PushFrame(targetTimestampNs, idr);
                balvr::FramePacket framePacket {};
                if (session->encoders[0]->GetEncoded(framePacket)) {
                    uint64_t const pktTs = framePacket.pts > 0
                        ? static_cast<uint64_t>(framePacket.pts)
                        : targetTimestampNs;
                    ParseFrameNals(
                        session->encoders[0]->GetCodec(),
                        framePacket.data,
                        framePacket.size,
                        pktTs,
                        framePacket.isIDR,
                        true,
                        0
                    );
                }
            } catch (...) {
                eye0Err = std::current_exception();
            }

            std::exception_ptr workerErr;
            try {
                session->eye1Worker.wait();
            } catch (...) {
                if (!workerErr) {
                    workerErr = std::current_exception();
                }
            }
            if (runInset) {
                try {
                    session->insetWorker.wait();
                } catch (...) {
                    if (!workerErr) {
                        workerErr = std::current_exception();
                    }
                }
            }
            if (eye0Err) {
                std::rethrow_exception(eye0Err);
            }
            if (workerErr) {
                std::rethrow_exception(workerErr);
            }
        } else {
            session->encoders[0]->SetParams(params);
            session->encoders[0]->PushFrame(targetTimestampNs, idr);

            balvr::FramePacket framePacket {};
            if (!session->encoders[0]->GetEncoded(framePacket)) {
                // No packet for this frame (EAGAIN); framePacket holds nothing to parse.
                return;
            }

            int const codec = session->encoders[0]->GetCodec();
            if (codec == BALVR_CODEC_PYROWAVE) {
                VideoSend(
                    targetTimestampNs, framePacket.data, framePacket.size, true, true, 0
                );
            } else {
                ParseFrameNals(
                    codec,
                    framePacket.data,
                    framePacket.size,
                    targetTimestampNs,
                    framePacket.isIDR,
                    true,
                    0
                );
            }
        }
    }
    void updateColorCorrection() {
        if (!session || !session->renderer.colorCorrectionEnabled) {
            return;
        }

        auto const params = GetColorCorrection();
        if (!params.enabled) {
            return;
        }

        auto& cc = session->renderer.colorCorrection;
        cc.brightness = params.brightness;
        cc.contrast = params.contrast + 1.f;
        cc.saturation = params.saturation + 1.f;
        cc.gamma = params.gamma;
        cc.sharpening = params.sharpening;
        cc.red = params.red;
        cc.green = params.green;
        cc.blue = params.blue;
    }

    // Eye-tracked centers when the client supplies gaze, the negotiated static
    // ones otherwise. Looked up and reported under the timestamp the frame is
    // sent with, which after a warp is the newest pose's, so the client
    // decodes the frame with the same centers it was encoded with.
    void updateFoveationCenters(u64 targetTimestampNs) {
        auto const& settings = Settings_Instance();
        if (!session || !settings->m_enableFoveatedEncoding) {
            return;
        }

        auto const gazeCenters = GetEyeTrackedFoveationCenters(targetTimestampNs);
        auto const& centers = gazeCenters.valid ? gazeCenters.centerShifts
                                                : settings->m_foveatedEncoding.centerShifts;

        auto& shifts = session->renderer.foveationCenterShifts;
        shifts.left[0] = centers[0][0];
        shifts.left[1] = centers[0][1];
        shifts.right[0] = centers[1][0];
        shifts.right[1] = centers[1][1];

        for (u32 eye = 0; eye < 2; ++eye) {
            if (session->encoders[eye]) {
                session->encoders[eye]->UpdateEyeCenterRoi(centers);
            }
        }

        // Compute per-eye 1:1 foveal inset origins matching Windows CEncoder::ComputeInsetRects.
        session->insetReadyForFrame = false;
        session->renderer.insetOriginsValid = false;
        u32 const insetSize = session->renderer.getFovealInsetSize();
        if (session->insetEncoder && insetSize > 0) {
            auto const& foveation = settings->m_foveatedEncoding;
            long const size = static_cast<long>(insetSize);
            for (int eye = 0; eye < 2; ++eye) {
                long start[2];
                for (int a = 0; a < 2; ++a) {
                    double const resolution = foveation.encodedViewResolution[a];
                    double const content = resolution * foveation.viewRatio[a];
                    double const centerSize = foveation.centerSize[a];
                    double const edgeRatio = foveation.edgeRatio[a];
                    double const shift = centers[eye][a];
                    double const c0 = (1.0 - centerSize) / 2.0;
                    double const c2 = (edgeRatio - 1.0) * centerSize + 1.0;
                    double const lo = c0 * (shift + 1.0) / c2;
                    double const hi = c0 * (shift - 1.0) / c2 + 1.0;
                    long const q = std::lround(lo * content + ((hi - lo) * content - size) / 2.0);
                    start[a] = std::clamp(
                        q, 0L, static_cast<long>(foveation.encodedViewResolution[a]) - size
                    );
                }
                long const x = eye == 0
                    ? start[0]
                    : static_cast<long>(foveation.encodedViewResolution[0]) - start[0] - size;
                long const y = start[1];
                session->insetOrigins[eye][0] = static_cast<uint16_t>(x);
                session->insetOrigins[eye][1] = static_cast<uint16_t>(y);
                session->renderer.insetOrigins[eye] = {
                    .x = static_cast<u32>(x),
                    .y = static_cast<u32>(y),
                };
            }
            session->insetReadyForFrame = true;
            session->renderer.insetOriginsValid = true;
        }

        ReportEncoderFoveationCenters(
            targetTimestampNs, shifts.left[0], shifts.left[1], shifts.right[0], shifts.right[1]
        );
    }

public:
    ~Encoder() {
        // Destroy the active session before vkCtx.destroy() so ~VkFrame and
        // renderer.destroy() never touch a dead device.
        session.reset();
        vkCtx.destroy();
    }
};

}
