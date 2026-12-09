#pragma once

#include <fstream>
#include <memory>
#include <optional>
#include <stdexcept>
#include <type_traits>

#include "EncodePipeline.h"
#include "Renderer.hpp"

#include "balvr_server/IDRScheduler.h"
#include "balvr_server/Settings.h"
#include "balvr_server/bindings.h"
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
    // Owns renderer, frame(s), and encoder(s) together so teardown always destroys them
    // in strict reverse dependency order: encoders -> frames -> renderer.
    struct ActiveEncodeSession {
        VkContext& vkCtx;
        render::Renderer renderer;
        std::unique_ptr<VkFrame> frames[2];
        std::unique_ptr<EncodePipeline> encoders[2];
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
        : vkCtx(std::vector<u8> {}) { }

    void createImages(render::RendererCreateInfo rendererCI) {
        session.reset();

        auto const& settings = Settings_Instance();

        vk::Extent2D inExtent {
            .width = rendererCI.inputEyeExtent.width * 2,
            .height = rendererCI.inputEyeExtent.height,
        };

        std::vector<render::PipelineCreateInfo> pipeCIs;

        if (settings->m_enableColorCorrection)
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
        session.emplace(vkCtx, rendererCI, pipeCIs, warpCapable, perEye);
        session->renderer.colorCorrectionEnabled = settings->m_enableColorCorrection;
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
    void present(
        u32 leftIdx,
        u32 rightIdx,
        u64 targetTimestampNs,
        render::WarpParams const& warp,
        int const waitFds[2]
    ) {
        if (!session || !session->encoders[0]
            || (session->perEyeStreams && !session->encoders[1])) {
            for (int e = 0; e < 2; ++e) {
                if (waitFds[e] >= 0) {
                    close(waitFds[e]);
                }
            }
            // Say it once instead of at frame rate.
            if (!encoderMissingLogged) {
                Error("Encoder not initialized, skipping frames until it is rebuilt.\n");
                encoderMissingLogged = true;
            }
            return;
        }
        session->renderer.warpParams = warp;
        ReportPresent(targetTimestampNs, 0);
        updateFoveationCenters(targetTimestampNs);
        updateColorCorrection();
        session->renderer.render(vkCtx, leftIdx, rightIdx, waitFds);
        ReportComposed(targetTimestampNs, 0);

        auto params = GetDynamicEncoderParams();
        bool const idr = idrScheduler.CheckIDRInsertion();

        if (session->perEyeStreams) {
            auto eyeParams = params;
            if (eyeParams.updated && eyeParams.bitrate_bps > 0) {
                eyeParams.bitrate_bps = std::max<uint64_t>(1, eyeParams.bitrate_bps / 2);
            }
            // Submit both eyes before reading packets so hardware VCN can overlap them.
            for (u32 eye = 0; eye < 2; ++eye) {
                session->encoders[eye]->SetParams(eyeParams);
                session->encoders[eye]->PushFrame(targetTimestampNs, idr);
            }
            for (u32 eye = 0; eye < 2; ++eye) {
                balvr::FramePacket framePacket {};
                if (!session->encoders[eye]->GetEncoded(framePacket)) {
                    continue;
                }
                ParseFrameNals(
                    session->encoders[eye]->GetCodec(),
                    framePacket.data,
                    framePacket.size,
                    targetTimestampNs,
                    framePacket.isIDR,
                    true,
                    static_cast<int>(eye)
                );
            }
        } else {
            session->encoders[0]->SetParams(params);
            session->encoders[0]->PushFrame(targetTimestampNs, idr);

            balvr::FramePacket framePacket {};
            if (!session->encoders[0]->GetEncoded(framePacket)) {
                // No packet for this frame (EAGAIN); framePacket holds nothing to parse.
                return;
            }

            ParseFrameNals(
                session->encoders[0]->GetCodec(),
                framePacket.data,
                framePacket.size,
                targetTimestampNs,
                framePacket.isIDR,
                true,
                0
            );
        }
    }

    void requestIdr() { idrScheduler.InsertIDR(); }

    // True when engaging the reprojection actually warps pixels with the
    // current pass chain. Also false while the encoder has not been built.
    bool warpCapable() const { return session && session->warpCapableChain; }

private:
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
