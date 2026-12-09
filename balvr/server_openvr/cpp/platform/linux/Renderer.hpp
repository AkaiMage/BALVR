#pragma once

#define VULKAN_HPP_NO_CONSTRUCTORS
#include <cstddef>
#include <vulkan/vulkan.h>
#include <vulkan/vulkan.hpp>
#include <vulkan/vulkan_core.h>
#include <vulkan/vulkan_enums.hpp>
#include <vulkan/vulkan_handles.hpp>
#include <vulkan/vulkan_structs.hpp>

#include "VkContext.hpp"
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
};

// Push-constant payload for the rotational reprojection fold in the sampling
// shaders. Field offsets must match the GLSL block (0/64/80/96). enabled == 0
// reproduces the unwarped sampling exactly, so a zero-initialized struct is a
// correct passthrough.
struct WarpParams {
    float rotation[16] = {}; // column-major mat4, rotation in the upper-left 3x3
    float leftTans[4] = {}; // tanLeft, tanRight, tanUp, tanDown
    float rightTans[4] = {};
    u32 enabled = 0;
    u32 _padding[3] = {};
};
static_assert(sizeof(WarpParams) == 112);
static_assert(offsetof(WarpParams, rotation) == 0);
static_assert(offsetof(WarpParams, leftTans) == 64);
static_assert(offsetof(WarpParams, rightTans) == 80);
static_assert(offsetof(WarpParams, enabled) == 96);

// Per-eye foveation center shifts for ffr.comp, updated every frame.
struct FoveationCenterShifts {
    float left[2] = {};
    float right[2] = {};
};
static_assert(sizeof(FoveationCenterShifts) == 16);

// The push-constant range every pass shares. The warp sits at offset 0 so
// quad.comp can declare only that prefix; ffr.comp declares the whole block
// (centers at 112/120). Shaders that declare neither ignore it.
struct PushConstants {
    WarpParams warp;
    FoveationCenterShifts centerShifts;
};
static_assert(sizeof(PushConstants) == 128);
static_assert(offsetof(PushConstants, centerShifts) == 112);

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
    bool perEyeOutputs = false;
    Image sbsOutput;
    Output output;
    Output eyeOutputs[2];

    vk::QueryPool timestampPool;
    vk::CommandPool cmdPool;
    vk::CommandBuffer cmdBuf;
    vk::Sampler sampler;
    vk::DescriptorSetLayout descLayout;
    vk::Fence fence;

    std::vector<detail::RenderPipeline> pipes;

    // vk::Semaphore renderFinishedSem;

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

    WarpParams warpParams {};

    FoveationCenterShifts foveationCenterShifts {};

    // True when pipes[0] is the color-correction pass. That pass reads
    // colorCorrection instead of the warp payload.
    bool colorCorrectionEnabled = false;
    ColorCorrectionPush colorCorrection {};

    Output getOutput() { return output; }
    Output getEyeOutput(u32 eye) { return eyeOutputs[eye]; }

    void destroy(VkContext const& ctx);
};

}
