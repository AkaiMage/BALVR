#pragma once

#define VULKAN_HPP_NO_CONSTRUCTORS
#include <cstddef>
#include <optional>
#include <unordered_map>
#include <vulkan/vulkan.h>
#include <vulkan/vulkan.hpp>
#include <vulkan/vulkan_core.h>
#include <vulkan/vulkan_enums.hpp>
#include <vulkan/vulkan_handles.hpp>
#include <vulkan/vulkan_structs.hpp>

#include "VkContext.hpp"
#include "balvr_server/bindings.h"
#include "utils.hpp"

#include "ffmpeg_helper.h"

namespace balvr::render {

constexpr u32 ImageCount = 6;
constexpr usize StagingImgCount = 2;

enum class HandleType {
    None,
    DmaBuf,
    OpaqueFd,
};

struct Image {
    vk::Image image = VK_NULL_HANDLE;
    vk::ImageLayout layout = vk::ImageLayout::eUndefined;
    vk::DeviceMemory memory = VK_NULL_HANDLE;
    vk::ImageView view = VK_NULL_HANDLE;

    void destroy(VkContext const& ctx) {
        ctx.dev.destroy(view);
        ctx.dev.destroy(image);
        ctx.dev.free(memory);
    }
};

struct Output {
    Image image;
    DrmImage drm;
    // VkSemaphore semaphore;
    VkImageCreateInfo imageCI;
    VkDeviceSize size;

    void destroy(VkContext const& ctx) {
        if (drm.fd >= 0) {
            close(drm.fd);
            drm.fd = -1;
        }
        image.destroy(ctx);
    }
};

struct PipelineCreateInfo {
    std::vector<u8> shaderData;
    std::vector<vk::SpecializationMapEntry> specs;
    std::vector<u8> specData;
};

struct RendererCreateInfo {
    vk::Format format;
    vk::Extent2D inputEyeExtent;
    vk::Extent2D outputExtent;
    std::array<int, ImageCount> inputImgFds;
    bool perEyeOutputs = false;
    bool use10BitOutput = false;
    u32 fovealInsetSize = 0;
};

struct EyeBounds {
    float uMin = 0.f;
    float vMin = 0.f;
    float uMax = 1.f;
    float vMax = 1.f;
};

// Push-constant payload for the rotational reprojection fold in the sampling
// shaders. rotationQuat is (x, y, z, w) unit quaternion; enabled == 0
// reproduces the unwarped sampling exactly.
struct WarpParams {
    float rotationQuat[4] = { 0.f, 0.f, 0.f, 1.f };
    float leftTans[4] = {}; // tanLeft, tanRight, tanUp, tanDown
    float rightTans[4] = {};
    u32 enabled = 0;
};

// Per-eye foveation center shifts for ffr.comp, updated every frame.
struct FoveationCenterShifts {
    float left[2] = {};
    float right[2] = {};
};
static_assert(sizeof(FoveationCenterShifts) == 16);

// The push-constant range shared by quad.comp and ffr.comp (112 bytes <= 128B
// Vulkan guaranteed minimum). Field offsets must match the GLSL layout.
struct PushConstants {
    float rotationQuat[4] = { 0.f, 0.f, 0.f, 1.f }; // 0
    float leftTans[4] = {};                         // 16
    float rightTans[4] = {};                        // 32
    float centerShiftLeft[2] = {};                  // 48
    float centerShiftRight[2] = {};                 // 56
    u32 warpEnabled = 0;                            // 64
    u32 colorEnabled = 0;                           // 68
    float brightness = 0.f;                         // 72
    float contrast = 1.f;                           // 76
    float saturation = 1.f;                         // 80
    float invGamma = 1.f;                           // 84
    float sharpening = 0.f;                         // 88
    float red = 1.f;                                // 92
    float green = 1.f;                              // 96
    float blue = 1.f;                               // 100
    float invEncodingGamma = 1.f;                   // 104
    float gazeAaStrength = 0.f;                     // 108
};
static_assert(sizeof(PushConstants) == 112);
static_assert(offsetof(PushConstants, leftTans) == 16);
static_assert(offsetof(PushConstants, centerShiftLeft) == 48);
static_assert(offsetof(PushConstants, warpEnabled) == 64);
static_assert(offsetof(PushConstants, colorEnabled) == 68);
static_assert(offsetof(PushConstants, sharpening) == 88);
static_assert(offsetof(PushConstants, invEncodingGamma) == 104);

// color.comp reads this instead of the warp block. The pipeline layout range is
// still the shared 128 bytes; this pass is only pushed the first 32.
// contrast and saturation are already shifted by +1 (identity is 1).
// red, green, and blue are channel gains (identity is 1).
struct ColorCorrectionPush {
    float brightness = 0.f;
    float contrast = 1.f;
    float saturation = 1.f;
    float gamma = 1.f;
    float sharpening = 0.f;
    float red = 1.f;
    float green = 1.f;
    float blue = 1.f;
};
static_assert(sizeof(ColorCorrectionPush) == 32);
static_assert(offsetof(ColorCorrectionPush, sharpening) == 16);
static_assert(offsetof(ColorCorrectionPush, red) == 20);
static_assert(offsetof(ColorCorrectionPush, blue) == 28);

// Push constants for overlay_panel.comp (112 bytes, fits in shared PushConstants range).
struct OverlayPanelPush {
    float eyeTans[4] = {};    // 0:  tanLeft, tanRight, tanUp, tanDown
    float quadCenter[4] = {}; // 16: eyeCenter.xyz, curve
    float quadAxisU[4] = {};  // 32: eyeU / widthM, widthM
    float quadAxisV[4] = {};  // 48: eyeV / heightM, opacity
    float quadNormal[4] = {}; // 64: eyeNormal.xyz, isBgra (1.0 = BGRA, 0.0 = RGBA)
    float uvRect[4] = {};     // 80: u0, v0, u1, v1
    u32 eyeIndex = 0;         // 96
    u32 eyeWidth = 0;         // 100
    u32 eyeHeight = 0;        // 104
    u32 bboxOrigin = 0;       // 108: x | (y << 16)
};
static_assert(sizeof(OverlayPanelPush) == 112);
static_assert(sizeof(OverlayPanelPush) <= sizeof(PushConstants));

struct PcOverlayTexture {
    u64 handle = 0;
    u32 width = 0;
    u32 height = 0;
    u32 lastSeq = 0;
    u32 pixelFormat = 0; // 0 = BGRA/BGRx, 1 = RGBA/RGBx
    u32 slotStride = 0;
    void* shmPtr = nullptr;
    usize shmLen = 0;
    vk::Buffer stagingBuf = VK_NULL_HANDLE;
    vk::DeviceMemory stagingMem = VK_NULL_HANDLE;
    void* stagingMapped = nullptr;
    bool zeroCopyHostPtr = false;
    bool isDmabuf = false;
    u32 activeDmabufIdx = 0;
    std::array<Image, 16> dmabufImages {};
    Image gpuImage;
    bool uploadedOnce = false;

    void destroy(VkContext const& ctx);
};

namespace detail {

    class RenderPipeline {
        vk::ShaderModule shader;
        vk::PipelineLayout pipeLayout;
        vk::Pipeline pipe;

    public:
        RenderPipeline(
            VkContext const& ctx, vk::DescriptorSetLayout& layout, PipelineCreateInfo& pipelineCI
        );

        void render(
            VkContext const& ctx,
            vk::CommandBuffer cmdBuf,
            vk::ImageView in,
            vk::ImageView out,
            vk::Extent2D outSize,
            void const* pushData,
            u32 pushBytes
        );

        void destroy(VkContext const& ctx);
    };

}

class Renderer {
    vk::Extent2D eyeExtent;
    vk::Extent2D outExtent;

    Image inputImages[ImageCount];
    Image stagingImgs[StagingImgCount];
    vk::Format stagingFormat = vk::Format::eR8G8B8A8Unorm;
    Image baseVrSceneImg;
    bool hasBaseVrScene = false;
    u32 noOverlayFrames = 0;
    bool perEyeOutputs = false;
    Image sbsOutput;
    Output output;
    Output eyeOutputs[2];
    u32 fovealInsetSize = 0;
    Output insetOutput;

    vk::QueryPool timestampPool;
    vk::CommandPool cmdPool;
    vk::CommandBuffer cmdBuf;
    vk::Sampler sampler;
    vk::DescriptorSetLayout descLayout;
    vk::Fence fence;

    std::vector<detail::RenderPipeline> pipes;
    std::optional<detail::RenderPipeline> overlayPipe;
    std::optional<detail::RenderPipeline> eyeBlitPipe;
    std::unordered_map<u64, PcOverlayTexture> pcOverlayTextures;
    std::vector<vk::ImageMemoryBarrier> scratchBarriers;

    // Lock-free shared-memory publisher (/dev/shm/vrchat_dfr_occlude) for opaque desktop
    // panel bounding boxes so DXVK DFR can stamp 2x2 VRS behind occluded areas.
    int dfrOccludeFd = -1;
    u32* dfrOccludeWords = nullptr;
    u32 lastDfrOccludeCount[2] = { 0, 0 };
    float lastDfrOccludeRects[2][8][4] {};
    void publishDfrOccludeRects(u32 const count[2], float const rects[2][8][4]);
    void closeDfrOccludeShm();

    // vk::Semaphore renderFinishedSem;

    void renderInternal(
        VkContext& vkCtx, u32 leftIdx, u32 rightIdx, int const waitFds[2], bool isRecomposite
    );

public:
    Renderer(
        VkContext const& vkCtx,
        RendererCreateInfo const& createInfo,
        std::vector<PipelineCreateInfo> pipeCIs
    );

    // TODO: Import output (somehow?)

    // NOTE: Use the output immediately afterwards, as this synchronizes to the end of gpu
    // operations
    // waitFds, when given, are sync_file fds imported as temporary semaphores
    // the submission waits on before the eye copies. Ownership transfers to
    // this call: a successful import hands the fd to Vulkan, a failed one is
    // closed here.
    void render(VkContext& vkCtx, u32 leftIdx, u32 rightIdx, int const waitFds[2] = nullptr);
    void recompositeOverlays(VkContext& vkCtx);
    bool hasBaseVrSceneReady() const { return hasBaseVrScene; }

    WarpParams warpParams {};
    EyeBounds eyeBounds[2] {};

    FoveationCenterShifts foveationCenterShifts {};

    // True when pipes[0] is a standalone color.comp pass (non-foveated path).
    // When foveated encoding is active, color correction and center-only sharpening
    // are fused directly into ffr.comp instead.
    bool standaloneColorPass = false;
    bool colorCorrectionEnabled = false;
    ColorCorrectionPush colorCorrection {};
    float encodingGamma = 1.f;
    float gazeAaStrength = 0.f;

    struct InsetOrigin {
        u32 x = 0;
        u32 y = 0;
    };
    InsetOrigin insetOrigins[2] {};
    bool insetOriginsValid = false;

    FfiVrPcOverlayMask pcOverlayMask {};

    Output getOutput() { return output; }
    Output getEyeOutput(u32 eye) { return eyeOutputs[eye]; }
    Output getInsetOutput() const { return insetOutput; }
    u32 getFovealInsetSize() const { return fovealInsetSize; }

    void destroy(VkContext const& ctx);
};

}
