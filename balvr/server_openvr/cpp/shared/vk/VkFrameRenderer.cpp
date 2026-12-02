#include "VkFrameRenderer.h"
#include "VkShaders.h"

#include "balvr_server/Logger.h"
#include "balvr_server/Settings.h"
#include "balvr_server/Utils.h"
#include "balvr_server/bindings.h"

#include <algorithm>
#include <cmath>
#include <cstring>

namespace balvr::vk {

namespace {

struct CompositeParamsUbo {
    uint32_t mode;
    uint32_t blendMode;
    uint32_t inputColorAdjust;
    uint32_t outputIsHdr;

    float encodingGamma;
    uint32_t useWarp;
    uint32_t eyeVisibility;
    float quadOpacity;

    float uvBounds[2][4];
    float eyeTans[2][4];
    float rotDiff[16]; // col-major mat4
    float quadCenter[2][4];
    float quadAxisU[2][4];
    float quadAxisV[2][4];
    float quadNormal[2][4];
    float fovealCenters[4];
};
static_assert(sizeof(CompositeParamsUbo) == 304);

struct GrainMaskPush {
    float threshold;
    uint32_t srcIsSplit;
    uint32_t blockOffsetX;
    uint32_t blockOffsetY;
    uint32_t blockEndX;
    uint32_t blockEndY;
};
static_assert(sizeof(GrainMaskPush) == 24);

struct GrainFilterPush {
    float threshold;
    uint32_t outputIsHdr;
    uint32_t srcIsSplit;
};
static_assert(sizeof(GrainFilterPush) == 12);

struct ColorCorrectionPush {
    float renderWidth;
    float renderHeight;
    float brightness;
    float contrast;
    float saturation;
    float gamma;
    float sharpening;
    float red;
    float green;
    float blue;
    uint32_t outputIsHdr;
};
static_assert(sizeof(ColorCorrectionPush) == 44);

struct FoveationPush {
    uint32_t targetResolution[2];
    uint32_t optimizedResolution[2];
    float eyeSizeRatio[2];
    float centerSize[2];
    float centerShiftLeft[2];
    float centerShiftRight[2];
    float edgeRatio[2];
    uint32_t outputIsHdr;
    uint32_t applyColor;
    float brightness;
    float contrast;
    float saturation;
    float invGamma;
    float red;
    float green;
    float blue;
    uint32_t srcIsSplit;
    uint32_t applyGrain;
    float grainThreshold;
    float sharpening;
    float invGammaSrgb;
    float srgbThresh;
    uint32_t _pad0;
};
static_assert(sizeof(FoveationPush) == 120);

struct RgbToYuvPush {
    uint32_t tenBit;
    uint32_t hdr;
    int32_t srcOffsetX;
    int32_t dstWidth;
    int32_t dstHeight;
    float encodingGamma;
    float transportToeK;
    uint32_t measureLuma;
    float insetDisc[4];
};
static_assert(sizeof(RgbToYuvPush) == 48);

inline uint32_t divUp(uint32_t a, uint32_t b) { return (a + b - 1) / b; }

void quatRotate(const float q[4], const float v[3], float out[3]) {
    const float tx = 2.0f * (q[1] * v[2] - q[2] * v[1]);
    const float ty = 2.0f * (q[2] * v[0] - q[0] * v[2]);
    const float tz = 2.0f * (q[0] * v[1] - q[1] * v[0]);
    out[0] = v[0] + q[3] * tx + (q[1] * tz - q[2] * ty);
    out[1] = v[1] + q[3] * ty + (q[2] * tx - q[0] * tz);
    out[2] = v[2] + q[3] * tz + (q[0] * ty - q[1] * tx);
}

// Computes R_layer^T * R_ref (3x3 orthogonal rotation difference) into a column-major 4x4 matrix.
// Returns true if the rotation differs meaningfully from identity.
bool computeRotDiff(const vr::HmdMatrix34_t& refPose, const vr::HmdMatrix34_t& layerPose, float outColMajor[16]) {
    std::memset(outColMajor, 0, sizeof(float) * 16);
    outColMajor[15] = 1.0f;
    float maxDiff = 0.0f;
    for (int col = 0; col < 3; ++col) {
        for (int row = 0; row < 3; ++row) {
            // (R_layer^T * R_ref)[row][col] = sum_k layer[k][row] * ref[k][col]
            float s = 0.0f;
            for (int k = 0; k < 3; ++k) {
                s += layerPose.m[k][row] * refPose.m[k][col];
            }
            outColMajor[col * 4 + row] = s;
            const float expected = (row == col) ? 1.0f : 0.0f;
            maxDiff = (std::max)(maxDiff, std::abs(s - expected));
        }
    }
    return maxDiff > 1e-4f;
}

} // namespace

VkFrameRenderer::VkFrameRenderer(std::shared_ptr<VkContext> ctx)
    : m_ctx(std::move(ctx)) {
    HmdMatrix_SetIdentity(&m_eyeToHead[0]);
    HmdMatrix_SetIdentity(&m_eyeToHead[1]);
    m_viewProj[0] = { -1.0f, 1.0f, 1.0f, -1.0f };
    m_viewProj[1] = { -1.0f, 1.0f, 1.0f, -1.0f };
}

VkFrameRenderer::~VkFrameRenderer() { Reset(); }

void VkFrameRenderer::SetViewParams(
    vr::HmdRect2_t projLeft,
    vr::HmdMatrix34_t eyeToHeadLeft,
    vr::HmdRect2_t projRight,
    vr::HmdMatrix34_t eyeToHeadRight
) {
    m_viewProj[0] = projLeft;
    m_eyeToHead[0] = eyeToHeadLeft;
    m_viewProj[1] = projRight;
    m_eyeToHead[1] = eyeToHeadRight;
}

void VkFrameRenderer::Reset() {
    if (!m_ctx) {
        return;
    }
    const auto& fn = m_ctx->Fn();
    VkDevice dev = m_ctx->Device();
    if (m_timelineValue > 0 && m_renderTimeline != VK_NULL_HANDLE) {
        WaitTimeline(m_timelineValue);
    }

    if (m_outputUnormSampleView != VK_NULL_HANDLE) {
        fn.destroyImageView(dev, m_outputUnormSampleView, nullptr);
        m_outputUnormSampleView = VK_NULL_HANDLE;
    }
    m_outputImg = nullptr;

    m_ctx->DestroyImage(m_ffrOutImg);
    m_ctx->DestroyImage(m_colorOutImg);
    m_ctx->DestroyImage(m_grainOutImg);
    m_ctx->DestroyImage(m_grainMaskImg);
    m_ctx->DestroyImage(m_composedImg);

    m_ctx->DestroyBuffer(m_compositeUbo);
    m_ctx->DestroyBuffer(m_lumaStatsBuf);

    m_ctx->DestroyImage(m_pcOverlay.depthImg);
    m_ctx->DestroyImage(m_pcOverlay.baseVrSceneImg);
    m_pcOverlay.baseSceneState = BaseSceneState::Empty;
    m_pcOverlay.hasBaseSceneFast.store(false, std::memory_order_release);
    m_ctx->DestroyImage(m_dummyR32f);
    m_ctx->DestroyImage(m_dummyRg16);
    m_ctx->DestroyImage(m_dummyR16);
    m_ctx->DestroyImage(m_dummyRg8);
    m_ctx->DestroyImage(m_dummyR8);
    m_ctx->DestroyImage(m_dummyRgba16f);
    m_ctx->DestroyImage(m_dummyRgba8);

    DestroyPipelines();

    if (m_nearestClampSampler != VK_NULL_HANDLE) {
        fn.destroySampler(dev, m_nearestClampSampler, nullptr);
        m_nearestClampSampler = VK_NULL_HANDLE;
    }
    if (m_linearClampSampler != VK_NULL_HANDLE) {
        fn.destroySampler(dev, m_linearClampSampler, nullptr);
        m_linearClampSampler = VK_NULL_HANDLE;
    }
    if (m_renderTimeline != VK_NULL_HANDLE) {
        fn.destroySemaphore(dev, m_renderTimeline, nullptr);
        m_renderTimeline = VK_NULL_HANDLE;
    }
    if (m_cmdPool != VK_NULL_HANDLE) {
        fn.destroyCommandPool(dev, m_cmdPool, nullptr);
        m_cmdPool = VK_NULL_HANDLE;
    }
    for (uint32_t i = 0; i < kCmdRingSize; ++i) {
        m_cmdBufs[i] = VK_NULL_HANDLE;
        m_cmdValues[i] = 0;
    }
    m_cmdCursor = 0;
    m_timelineValue = 0;
    m_yuvToeState = {};
#ifdef _WIN32
    for (auto& kv : m_pcOverlay.cache) {
        m_ctx->DestroyImage(kv.second.img);
    }
    m_pcOverlay.cache.clear();
    m_pcOverlay.lastFailedHandle.reset();
#endif
    m_postTopology = PassthroughOutput{};
    m_initialized = false;
    {
        std::lock_guard<std::mutex> lock(m_renderedMutex);
        m_renderedMeta.reset();
    }
}

bool VkFrameRenderer::Startup(bool exportOutputForD3D11) {
    if (m_initialized) {
        return true;
    }
    try {
        const auto* settings = Settings_Instance();
        m_enableHdr = settings->m_enableHdr;
        m_grainThreshold = settings->m_grainFilterThreshold;
        const bool enableGrain = m_grainThreshold > 0.0f;
        const bool enableColor = settings->m_enableColorCorrection;
        const bool enableFfe = settings->m_enableFoveatedEncoding;
        if (enableFfe) {
            m_postTopology = FusedFfrOutput{ enableGrain, enableColor };
        } else if (enableGrain || enableColor) {
            m_postTopology = UnfusedChain{ enableGrain, enableColor };
        } else {
            m_postTopology = PassthroughOutput{};
        }
        m_renderWidth = settings->m_renderWidth;
        m_renderHeight = settings->m_renderHeight;
        if (HasFfe()) {
            m_encodedWidth = settings->m_foveatedEncoding.encodedViewResolution[0] * 2;
            m_encodedHeight = settings->m_foveatedEncoding.encodedViewResolution[1];
        } else {
            m_encodedWidth = m_renderWidth;
            m_encodedHeight = m_renderHeight;
        }

        const auto& fn = m_ctx->Fn();
        VkDevice dev = m_ctx->Device();

        // Command pool + ring of command buffers on the async compute family.
        VkCommandPoolCreateInfo cpci{};
        cpci.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
        cpci.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
        cpci.queueFamilyIndex = m_ctx->ComputeQueueFamily();
        if (fn.createCommandPool(dev, &cpci, nullptr, &m_cmdPool) != VK_SUCCESS) {
            throw MakeException("VkFrameRenderer: vkCreateCommandPool failed");
        }
        VkCommandBufferAllocateInfo cbai{};
        cbai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
        cbai.commandPool = m_cmdPool;
        cbai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        cbai.commandBufferCount = kCmdRingSize;
        if (fn.allocateCommandBuffers(dev, &cbai, m_cmdBufs) != VK_SUCCESS) {
            throw MakeException("VkFrameRenderer: vkAllocateCommandBuffers failed");
        }

        m_renderTimeline = m_ctx->CreateTimelineSemaphore(0, false);

        // Samplers
        VkSamplerCreateInfo sci{};
        sci.sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO;
        sci.magFilter = VK_FILTER_LINEAR;
        sci.minFilter = VK_FILTER_LINEAR;
        sci.mipmapMode = VK_SAMPLER_MIPMAP_MODE_NEAREST;
        sci.addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        sci.addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        sci.addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        sci.maxLod = 1.0f;
        if (fn.createSampler(dev, &sci, nullptr, &m_linearClampSampler) != VK_SUCCESS) {
            throw MakeException("VkFrameRenderer: linear sampler failed");
        }
        sci.magFilter = VK_FILTER_NEAREST;
        sci.minFilter = VK_FILTER_NEAREST;
        if (fn.createSampler(dev, &sci, nullptr, &m_nearestClampSampler) != VK_SUCCESS) {
            throw MakeException("VkFrameRenderer: nearest sampler failed");
        }

        // UBO ring aligned to physical device minUniformBufferOffsetAlignment.
        VkPhysicalDeviceProperties props{};
        fn.getPhysicalDeviceProperties(m_ctx->PhysicalDevice(), &props);
        const VkDeviceSize align = (std::max)(VkDeviceSize(256), props.limits.minUniformBufferOffsetAlignment);
        m_compositeUboStride = ((sizeof(CompositeParamsUbo) + align - 1) / align) * align;
        m_compositeUbo = m_ctx->CreateHostBuffer(
            m_compositeUboStride * kMaxCompositeSlots, VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT
        );
        m_lumaStatsBuf = m_ctx->CreateHostBuffer(256 * sizeof(uint32_t), VK_BUFFER_USAGE_STORAGE_BUFFER_BIT);
        if (m_lumaStatsBuf.mapped) {
            std::memset(m_lumaStatsBuf.mapped, 0, 256 * sizeof(uint32_t));
        }

        // 1x1 dummy images for unused shader descriptor slots.
        const VkImageUsageFlags dummyUsage = VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT;
        m_dummyRgba8 = m_ctx->CreateImage2D(1, 1, VK_FORMAT_R8G8B8A8_UNORM, VK_FORMAT_R8G8B8A8_UNORM, dummyUsage);
        m_dummyRgba16f = m_ctx->CreateImage2D(1, 1, VK_FORMAT_R16G16B16A16_SFLOAT, VK_FORMAT_R16G16B16A16_SFLOAT, dummyUsage);
        m_dummyR8 = m_ctx->CreateImage2D(1, 1, VK_FORMAT_R8_UNORM, VK_FORMAT_R8_UNORM, dummyUsage);
        m_dummyRg8 = m_ctx->CreateImage2D(1, 1, VK_FORMAT_R8G8_UNORM, VK_FORMAT_R8G8_UNORM, dummyUsage);
        m_dummyR16 = m_ctx->CreateImage2D(1, 1, VK_FORMAT_R16_UNORM, VK_FORMAT_R16_UNORM, dummyUsage);
        m_dummyRg16 = m_ctx->CreateImage2D(1, 1, VK_FORMAT_R16G16_UNORM, VK_FORMAT_R16G16_UNORM, dummyUsage);
        m_dummyR32f = m_ctx->CreateImage2D(1, 1, VK_FORMAT_R32_SFLOAT, VK_FORMAT_R32_SFLOAT, dummyUsage);

        // Working images.
        const VkFormat workFmt = m_enableHdr ? VK_FORMAT_R16G16B16A16_SFLOAT : VK_FORMAT_R8G8B8A8_UNORM;
        const VkFormat workSampleFmt = m_enableHdr ? VK_FORMAT_R16G16B16A16_SFLOAT : VK_FORMAT_R8G8B8A8_SRGB;
        const VkImageUsageFlags workUsage = VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT
            | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;

        const bool finalIsComposed = std::holds_alternative<PassthroughOutput>(m_postTopology);
        const bool finalIsGrain = UsesUnfusedGrain() && !UsesUnfusedColor();
        const bool finalIsColor = UsesUnfusedColor();
        const bool finalIsFfe = HasFfe();

        m_composedImg = m_ctx->CreateImage2D(
            m_renderWidth, m_renderHeight, workFmt, workSampleFmt, workUsage, true,
            exportOutputForD3D11 && finalIsComposed
        );
        m_outputImg = &m_composedImg;

        if (HasGrain()) {
            m_grainMaskImg = m_ctx->CreateImage2D(
                m_renderWidth / 2, m_renderHeight / 2, VK_FORMAT_R8_UNORM, VK_FORMAT_R8_UNORM,
                VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT
            );
            if (UsesUnfusedGrain()) {
                m_grainOutImg = m_ctx->CreateImage2D(
                    m_renderWidth, m_renderHeight, workFmt, workSampleFmt, workUsage, true,
                    exportOutputForD3D11 && finalIsGrain
                );
                m_outputImg = &m_grainOutImg;
            }
        }

        if (UsesUnfusedColor()) {
            m_colorOutImg = m_ctx->CreateImage2D(
                m_renderWidth, m_renderHeight, workFmt, workSampleFmt, workUsage, true,
                exportOutputForD3D11 && finalIsColor
            );
            m_outputImg = &m_colorOutImg;
        }

        if (HasFfe()) {
            m_ffrOutImg = m_ctx->CreateImage2D(
                m_encodedWidth, m_encodedHeight, workFmt, workSampleFmt, workUsage, true,
                exportOutputForD3D11 && finalIsFfe
            );
            m_outputImg = &m_ffrOutImg;
        }

        // Create a raw UNORM (or FP16) sampled view of the final output image for rgb_to_yuv.comp.
        VkImageViewUsageCreateInfo viewUsage{};
        viewUsage.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_USAGE_CREATE_INFO;
        viewUsage.usage = VK_IMAGE_USAGE_SAMPLED_BIT;
        VkImageViewCreateInfo vci{};
        vci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        vci.pNext = &viewUsage;
        vci.image = m_outputImg->image;
        vci.viewType = VK_IMAGE_VIEW_TYPE_2D;
        vci.format = workFmt;
        vci.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 };
        if (fn.createImageView(dev, &vci, nullptr, &m_outputUnormSampleView) != VK_SUCCESS) {
            throw MakeException("VkFrameRenderer: output UNORM sample view failed");
        }

        CreatePipelines();

        // Transition dummy images to GENERAL once so validation and hardware stay happy.
        VkCommandBuffer cmd = m_cmdBufs[0];
        VkCommandBufferBeginInfo bi{};
        bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
        bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
        fn.beginCommandBuffer(cmd, &bi);
        VkImageResource* dummies[] = {
            &m_dummyRgba8, &m_dummyRgba16f, &m_dummyR8, &m_dummyRg8, &m_dummyR16, &m_dummyRg16,
            &m_dummyR32f
        };
        for (auto* d : dummies) {
            TransitionImage(
                cmd, d->image, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_GENERAL,
                VK_PIPELINE_STAGE_2_NONE, 0,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT | VK_ACCESS_2_SHADER_SAMPLED_READ_BIT
            );
            d->layout = VK_IMAGE_LAYOUT_GENERAL;
        }
        fn.endCommandBuffer(cmd);
        VkCommandBufferSubmitInfo cbsi{};
        cbsi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO;
        cbsi.commandBuffer = cmd;
        VkSemaphoreSubmitInfo sig{};
        sig.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
        sig.semaphore = m_renderTimeline;
        sig.value = ++m_timelineValue;
        sig.stageMask = VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT;
        VkSubmitInfo2 si{};
        si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2;
        si.commandBufferInfoCount = 1;
        si.pCommandBufferInfos = &cbsi;
        si.signalSemaphoreInfoCount = 1;
        si.pSignalSemaphoreInfos = &sig;
        {
            std::lock_guard<std::mutex> lock(m_ctx->QueueMutex());
            fn.queueSubmit2(m_ctx->RenderComputeQueue(), 1, &si, VK_NULL_HANDLE);
        }
        m_cmdValues[0] = m_timelineValue;
        m_cmdCursor = 1 % kCmdRingSize;

        m_initialized = true;
        Info(
            "VkFrameRenderer initialized: render %ux%u -> encoded %ux%u (%s, grain=%s, color=%s, ffe=%s)\n",
            m_renderWidth,
            m_renderHeight,
            m_encodedWidth,
            m_encodedHeight,
            m_enableHdr ? "HDR FP16" : "SDR RGBA8",
            HasGrain() ? "on" : "off",
            HasColorCorrection() ? "on" : "off",
            HasFfe() ? "on" : "off"
        );
        return true;
    } catch (const std::exception& e) {
        Error("VkFrameRenderer::Startup failed: %s\n", e.what());
        Reset();
        return false;
    }
}

VkFrameRenderer::ComputePipeline VkFrameRenderer::BuildPipeline(
    const uint32_t* spvWords,
    size_t spvBytes,
    const std::vector<VkDescriptorSetLayoutBinding>& bindings,
    uint32_t pushConstantBytes,
    const std::vector<uint32_t>& specVals
) {
    const auto& fn = m_ctx->Fn();
    VkDevice dev = m_ctx->Device();
    ComputePipeline p{};

    VkDescriptorSetLayoutCreateInfo dslci{};
    dslci.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO;
    dslci.flags = VK_DESCRIPTOR_SET_LAYOUT_CREATE_PUSH_DESCRIPTOR_BIT_KHR;
    dslci.bindingCount = static_cast<uint32_t>(bindings.size());
    dslci.pBindings = bindings.data();
    if (fn.createDescriptorSetLayout(dev, &dslci, nullptr, &p.dsl) != VK_SUCCESS) {
        throw MakeException("VkFrameRenderer: createDescriptorSetLayout failed");
    }

    VkPushConstantRange pcr{};
    pcr.stageFlags = VK_SHADER_STAGE_COMPUTE_BIT;
    pcr.offset = 0;
    pcr.size = pushConstantBytes;

    VkPipelineLayoutCreateInfo plci{};
    plci.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO;
    plci.setLayoutCount = 1;
    plci.pSetLayouts = &p.dsl;
    if (pushConstantBytes > 0) {
        plci.pushConstantRangeCount = 1;
        plci.pPushConstantRanges = &pcr;
    }
    if (fn.createPipelineLayout(dev, &plci, nullptr, &p.layout) != VK_SUCCESS) {
        fn.destroyDescriptorSetLayout(dev, p.dsl, nullptr);
        throw MakeException("VkFrameRenderer: createPipelineLayout failed");
    }

    VkShaderModuleCreateInfo smci{};
    smci.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO;
    smci.codeSize = spvBytes;
    smci.pCode = spvWords;
    VkShaderModule mod = VK_NULL_HANDLE;
    if (fn.createShaderModule(dev, &smci, nullptr, &mod) != VK_SUCCESS) {
        fn.destroyPipelineLayout(dev, p.layout, nullptr);
        fn.destroyDescriptorSetLayout(dev, p.dsl, nullptr);
        throw MakeException("VkFrameRenderer: createShaderModule failed");
    }

    std::vector<VkSpecializationMapEntry> specEntries;
    VkSpecializationInfo specInfo{};
    if (!specVals.empty()) {
        specEntries.resize(specVals.size());
        for (size_t i = 0; i < specVals.size(); ++i) {
            specEntries[i].constantID = static_cast<uint32_t>(i);
            specEntries[i].offset = static_cast<uint32_t>(i * sizeof(uint32_t));
            specEntries[i].size = sizeof(uint32_t);
        }
        specInfo.mapEntryCount = static_cast<uint32_t>(specEntries.size());
        specInfo.pMapEntries = specEntries.data();
        specInfo.dataSize = specVals.size() * sizeof(uint32_t);
        specInfo.pData = specVals.data();
    }

    VkComputePipelineCreateInfo cpci{};
    cpci.sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO;
    cpci.stage.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    cpci.stage.stage = VK_SHADER_STAGE_COMPUTE_BIT;
    cpci.stage.module = mod;
    cpci.stage.pName = "main";
    if (!specVals.empty()) {
        cpci.stage.pSpecializationInfo = &specInfo;
    }
    cpci.layout = p.layout;
    VkResult vr = fn.createComputePipelines(dev, VK_NULL_HANDLE, 1, &cpci, nullptr, &p.pipeline);
    fn.destroyShaderModule(dev, mod, nullptr);
    if (vr != VK_SUCCESS) {
        fn.destroyPipelineLayout(dev, p.layout, nullptr);
        fn.destroyDescriptorSetLayout(dev, p.dsl, nullptr);
        throw MakeException("VkFrameRenderer: createComputePipelines failed (%d)", (int)vr);
    }
    return p;
}

const VkFrameRenderer::ComputePipeline& VkFrameRenderer::GetOrCreateRgbToYuvPipeline(
    bool tenBit, bool hasToeOrMeasure
) {
    auto& slot = m_rgbToYuvPipes[tenBit ? 1 : 0][hasToeOrMeasure ? 1 : 0];
    if (slot.pipeline != VK_NULL_HANDLE) {
        return slot;
    }
    auto b = [](uint32_t binding, VkDescriptorType type) {
        return VkDescriptorSetLayoutBinding{ binding, type, 1, VK_SHADER_STAGE_COMPUTE_BIT, nullptr };
    };
    const float rawEncGamma = static_cast<float>(Settings_Instance()->m_encodingGamma);
    const float encGamma = (std::isfinite(rawEncGamma) && rawEncGamma >= 0.05f) ? rawEncGamma : 1.0f;
    const uint32_t hasEncGamma = (std::fabs(encGamma - 1.0f) >= 1e-4f) ? 1u : 0u;
    slot = BuildPipeline(
        shaders::krgb_to_yuv_spv,
        shaders::krgb_to_yuv_spv_size,
        {
            b(0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
            b(1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
            b(2, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
            b(3, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
            b(4, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
            b(5, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER),
        },
        sizeof(RgbToYuvPush),
        {
            tenBit ? 1u : 0u,
            m_enableHdr ? 1u : 0u,
            hasEncGamma,
            hasToeOrMeasure ? 1u : 0u,
            hasToeOrMeasure ? 1u : 0u,
        }
    );
    return slot;
}

void VkFrameRenderer::CreatePipelines() {
    auto b = [](uint32_t binding, VkDescriptorType type) {
        return VkDescriptorSetLayoutBinding{ binding, type, 1, VK_SHADER_STAGE_COMPUTE_BIT, nullptr };
    };

    m_compositePipe = BuildPipeline(
        shaders::kcomposite_spv,
        shaders::kcomposite_spv_size,
        {
            b(0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
            b(1, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
            b(2, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
            b(3, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
            b(4, VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER),
            b(5, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
        },
        0,
        { m_enableHdr ? 1u : 0u, 0u }
    );

    if (HasGrain()) {
        m_grainMaskPipe = BuildPipeline(
            shaders::kgrain_mask_spv,
            shaders::kgrain_mask_spv_size,
            {
                b(0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
                b(1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
                b(2, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
            },
            sizeof(GrainMaskPush)
        );
        if (UsesUnfusedGrain()) {
            m_grainFilterPipe = BuildPipeline(
                shaders::kgrain_filter_spv,
                shaders::kgrain_filter_spv_size,
                {
                    b(0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
                    b(1, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
                    b(2, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
                    b(3, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
                    b(4, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
                },
                sizeof(GrainFilterPush)
            );
        }
    }

    if (UsesUnfusedColor()) {
        m_colorCorrectionPipe = BuildPipeline(
            shaders::kcolor_correction_spv,
            shaders::kcolor_correction_spv_size,
            {
                b(0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
                b(1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
                b(2, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
            },
            sizeof(ColorCorrectionPush)
        );
    }

    if (HasFfe()) {
        m_ffrPipe = BuildPipeline(
            shaders::kffr_spv,
            shaders::kffr_spv_size,
            {
                b(0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
                b(1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
                b(2, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE),
                b(3, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
                b(4, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER),
            },
            sizeof(FoveationPush),
            {
                m_enableHdr ? 1u : 0u,
                HasGrain() ? 1u : 0u,
                HasColorCorrection() ? 1u : 0u,
            }
        );
    }

    // Pre-build the default (no transport toe) RGB->YUV compute pipeline for the active bit depth.
    (void)GetOrCreateRgbToYuvPipeline(Settings_Instance()->m_use10bitEncoder, false);
}

void VkFrameRenderer::DestroyPipelines() {
    const auto& fn = m_ctx->Fn();
    VkDevice dev = m_ctx->Device();
    auto destroy = [&](ComputePipeline& p) {
        if (p.pipeline != VK_NULL_HANDLE) {
            fn.destroyPipeline(dev, p.pipeline, nullptr);
            p.pipeline = VK_NULL_HANDLE;
        }
        if (p.layout != VK_NULL_HANDLE) {
            fn.destroyPipelineLayout(dev, p.layout, nullptr);
            p.layout = VK_NULL_HANDLE;
        }
        if (p.dsl != VK_NULL_HANDLE) {
            fn.destroyDescriptorSetLayout(dev, p.dsl, nullptr);
            p.dsl = VK_NULL_HANDLE;
        }
    };
    for (int i = 0; i < 2; ++i) {
        for (int j = 0; j < 2; ++j) {
            destroy(m_rgbToYuvPipes[i][j]);
        }
    }
    destroy(m_ffrPipe);
    destroy(m_colorCorrectionPipe);
    destroy(m_grainFilterPipe);
    destroy(m_grainMaskPipe);
    destroy(m_compositePipe);
}

void VkFrameRenderer::TransitionImage(
    VkCommandBuffer cmd,
    VkImage image,
    VkImageLayout oldLayout,
    VkImageLayout newLayout,
    VkPipelineStageFlags2 srcStage,
    VkAccessFlags2 srcAccess,
    VkPipelineStageFlags2 dstStage,
    VkAccessFlags2 dstAccess,
    VkImageAspectFlags aspect
) const {
    VkImageMemoryBarrier2 barrier{};
    barrier.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2;
    barrier.srcStageMask = srcStage;
    barrier.srcAccessMask = srcAccess;
    barrier.dstStageMask = dstStage;
    barrier.dstAccessMask = dstAccess;
    barrier.oldLayout = oldLayout;
    barrier.newLayout = newLayout;
    barrier.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
    barrier.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
    barrier.image = image;
    barrier.subresourceRange = { aspect, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS };

    VkDependencyInfo dep{};
    dep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
    dep.imageMemoryBarrierCount = 1;
    dep.pImageMemoryBarriers = &barrier;
    m_ctx->Fn().cmdPipelineBarrier2(cmd, &dep);
}

bool VkFrameRenderer::WaitTimeline(uint64_t timelineValue, uint64_t timeoutNs) const {
    if (timelineValue == 0 || m_renderTimeline == VK_NULL_HANDLE) {
        return true;
    }
    VkSemaphoreWaitInfo wi{};
    wi.sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO;
    wi.semaphoreCount = 1;
    wi.pSemaphores = &m_renderTimeline;
    wi.pValues = &timelineValue;
    return m_ctx->Fn().waitSemaphores(m_ctx->Device(), &wi, timeoutNs) == VK_SUCCESS;
}

uint64_t VkFrameRenderer::RenderFrame(
    const VkStereoLayer* layers,
    uint32_t layerCount,
    uint64_t targetTimestampNs,
    const VkQuadLayer* quads,
    uint32_t quadCount,
    const VkEyeView* eyeViews,
    const VkSemaphoreWait* waits,
    uint32_t waitCount,
    const VkSemaphoreSignal* extraSignals,
    uint32_t extraSignalCount
) {
    if (!m_initialized) {
        return 0;
    }

    std::lock_guard<std::mutex> recordLock(m_recordMutex);
    const uint32_t slot = m_cmdCursor;
    m_cmdCursor = (m_cmdCursor + 1) % kCmdRingSize;
    if (m_cmdValues[slot] > 0) {
        WaitTimeline(m_cmdValues[slot]);
    }

    const auto& fn = m_ctx->Fn();
    VkCommandBuffer cmd = m_cmdBufs[slot];
    fn.resetCommandBuffer(cmd, 0);
    VkCommandBufferBeginInfo bi{};
    bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
    bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    fn.beginCommandBuffer(cmd, &bi);

    // Transport encoding_gamma is applied at the very end in rgb_to_yuv.comp (directly into
    // 10-bit P010 / 8-bit NV12) so 8-bit SDR working buffers, grain, color correction, FFR,
    // and the 4:4:4 PyroWave foveal inset all operate on clean, unwarped sRGB.
    const float encodingGamma = 1.0f;

    // Single-layer identity fast path: when there is exactly one full-FOV stereo layer with no
    // quads, no color/gamma adjustment, and a downstream pass that directly consumes split-eye
    // inputs (grain or FFR), skip composite.comp entirely (saving ~0.48 ms and ~105 MB/frame).
    auto isUnitBounds = [](const vr::VRTextureBounds_t& b) {
        return b.uMin == 0.0f && b.vMin == 0.0f && b.uMax == 1.0f && b.vMax == 1.0f;
    };
    const FfiVrOcclusionMask occlusionMask = GetVrOcclusionMask(targetTimestampNs);
    const uint32_t occlusionCount = occlusionMask.count > 4u ? 4u : occlusionMask.count;
    const FfiVrPcOverlayMask pcOverlayMask = GetVrPcOverlayQuads(targetTimestampNs);
    const uint32_t pcOverlayCount = pcOverlayMask.count > 8u ? 8u : pcOverlayMask.count;

    const bool hasValidFirst = (layerCount > 0 && layers && layers[0].leftView != VK_NULL_HANDLE
                                && layers[0].rightView != VK_NULL_HANDLE);
    bool canSkipComposite = false;
    if (hasValidFirst && layerCount == 1 && quadCount == 0 && occlusionCount == 0
        && pcOverlayCount == 0 && layers[0].inputColorAdjust == 0
        && std::abs(encodingGamma - 1.0f) < 1e-6f
        && isUnitBounds(layers[0].bounds[0]) && isUnitBounds(layers[0].bounds[1])
        && (HasGrain() || HasFfe())) {
        const auto& l0 = layers[0];
        if (HasGrain() || !HasFfe()) {
            canSkipComposite = (l0.leftWidth == m_renderWidth / 2 && l0.leftHeight == m_renderHeight
                                && l0.rightWidth == m_renderWidth / 2
                                && l0.rightHeight == m_renderHeight);
        } else {
            canSkipComposite = (l0.leftWidth > 0 && l0.leftHeight > 0
                                && l0.leftWidth == l0.rightWidth
                                && l0.leftHeight == l0.rightHeight);
        }
    }

    if (canSkipComposite) {
        const auto& layer = layers[0];
        VkImageMemoryBarrier2 extBarriers[2]{};
        uint32_t extCount = 0;
        if (layer.leftImage != VK_NULL_HANDLE) {
            extBarriers[extCount++] = {
                VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                nullptr,
                VK_PIPELINE_STAGE_2_NONE,
                0,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_SAMPLED_READ_BIT,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_QUEUE_FAMILY_IGNORED,
                VK_QUEUE_FAMILY_IGNORED,
                layer.leftImage,
                { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
            };
        }
        if (layer.rightImage != VK_NULL_HANDLE && layer.rightImage != layer.leftImage) {
            extBarriers[extCount++] = {
                VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                nullptr,
                VK_PIPELINE_STAGE_2_NONE,
                0,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_SAMPLED_READ_BIT,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_QUEUE_FAMILY_IGNORED,
                VK_QUEUE_FAMILY_IGNORED,
                layer.rightImage,
                { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
            };
        }
        if (extCount > 0) {
            VkDependencyInfo dep{};
            dep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
            dep.imageMemoryBarrierCount = extCount;
            dep.pImageMemoryBarriers = extBarriers;
            fn.cmdPipelineBarrier2(cmd, &dep);
        }
        RecordPostPasses(
            cmd, targetTimestampNs, layer.leftView, layer.rightView, VK_IMAGE_LAYOUT_GENERAL
        );
    } else {
    // Transition composed target to GENERAL for compute read/write (waits on prior frame's
    // compute/transfer reads when m_composedImg is the final OutputImage).
    TransitionImage(
        cmd,
        m_composedImg.image,
        m_composedImg.layout,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_2_TRANSFER_BIT,
        VK_ACCESS_2_SHADER_SAMPLED_READ_BIT | VK_ACCESS_2_TRANSFER_READ_BIT
            | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
        VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT
    );
    m_composedImg.layout = VK_IMAGE_LAYOUT_GENERAL;

    const uint32_t groupsX = divUp(m_renderWidth, 16);
    const uint32_t groupsY = divUp(m_renderHeight, 16);

    auto pushAndDispatchComposite = [&](const CompositeParamsUbo& ubo,
                                        VkImageView leftView,
                                        VkImageView rightView) {
        const uint32_t uboSlot = m_compositeUboCursor;
        m_compositeUboCursor = (m_compositeUboCursor + 1) % kMaxCompositeSlots;
        const VkDeviceSize offset = static_cast<VkDeviceSize>(uboSlot) * m_compositeUboStride;
        std::memcpy(static_cast<uint8_t*>(m_compositeUbo.mapped) + offset, &ubo, sizeof(ubo));

        VkDescriptorImageInfo leftInfo{
            m_linearClampSampler,
            leftView != VK_NULL_HANDLE ? leftView : m_dummyRgba8.sampleView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo rightInfo{
            m_linearClampSampler,
            rightView != VK_NULL_HANDLE ? rightView : m_dummyRgba8.sampleView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo sdrOutInfo{
            VK_NULL_HANDLE,
            m_enableHdr ? m_dummyRgba8.storageView : m_composedImg.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo hdrOutInfo{
            VK_NULL_HANDLE,
            m_enableHdr ? m_composedImg.storageView : m_dummyRgba16f.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo depthInfo{
            VK_NULL_HANDLE,
            m_pcOverlay.depthImg.storageView != VK_NULL_HANDLE ? m_pcOverlay.depthImg.storageView
                                                              : m_dummyR32f.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorBufferInfo bufInfo{ m_compositeUbo.buffer, offset, sizeof(CompositeParamsUbo) };

        VkWriteDescriptorSet writes[6]{};
        writes[0] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 0, 0, 1,
                      VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &leftInfo, nullptr, nullptr };
        writes[1] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 1, 0, 1,
                      VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &rightInfo, nullptr, nullptr };
        writes[2] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 2, 0, 1,
                      VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &sdrOutInfo, nullptr, nullptr };
        writes[3] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 3, 0, 1,
                      VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &hdrOutInfo, nullptr, nullptr };
        writes[4] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 4, 0, 1,
                      VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, nullptr, &bufInfo, nullptr };
        writes[5] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 5, 0, 1,
                      VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &depthInfo, nullptr, nullptr };

        fn.cmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_compositePipe.pipeline);
        fn.cmdPushDescriptorSetKHR(
            cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_compositePipe.layout, 0, 6, writes
        );
        fn.cmdDispatch(cmd, groupsX, groupsY, 1);
    };

    // Determine if we need an initial clear (zero layers or first layer missing).
    bool drewBase = false;
    if (!hasValidFirst) {
        CompositeParamsUbo clearUbo{};
        clearUbo.mode = 0;
        clearUbo.outputIsHdr = m_enableHdr ? 1u : 0u;
        pushAndDispatchComposite(clearUbo, VK_NULL_HANDLE, VK_NULL_HANDLE);
        drewBase = true;
    }

    for (uint32_t i = 0; i < layerCount; ++i) {
        const auto& layer = layers[i];
        if (layer.leftView == VK_NULL_HANDLE || layer.rightView == VK_NULL_HANDLE) {
            continue;
        }
        // External D3D11/D3D12/DMA-BUF images hold live pixels and must NEVER be transitioned from
        // UNDEFINED (which may discard DCC metadata on AMD); keep them in GENERAL layout.
        // Batch all per-layer barriers into a single cmdPipelineBarrier2 call.
        VkImageMemoryBarrier2 layerBarriers[3]{};
        uint32_t layerBarrierCount = 0;
        if (layer.leftImage != VK_NULL_HANDLE) {
            layerBarriers[layerBarrierCount++] = {
                VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                nullptr,
                VK_PIPELINE_STAGE_2_NONE,
                0,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_SAMPLED_READ_BIT,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_QUEUE_FAMILY_IGNORED,
                VK_QUEUE_FAMILY_IGNORED,
                layer.leftImage,
                { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
            };
        }
        if (layer.rightImage != VK_NULL_HANDLE && layer.rightImage != layer.leftImage) {
            layerBarriers[layerBarrierCount++] = {
                VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                nullptr,
                VK_PIPELINE_STAGE_2_NONE,
                0,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_SAMPLED_READ_BIT,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_QUEUE_FAMILY_IGNORED,
                VK_QUEUE_FAMILY_IGNORED,
                layer.rightImage,
                { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
            };
        }
        if (drewBase) {
            layerBarriers[layerBarrierCount++] = {
                VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                nullptr,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_QUEUE_FAMILY_IGNORED,
                VK_QUEUE_FAMILY_IGNORED,
                m_composedImg.image,
                { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
            };
        }
        if (layerBarrierCount > 0) {
            VkDependencyInfo dep{};
            dep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
            dep.imageMemoryBarrierCount = layerBarrierCount;
            dep.pImageMemoryBarriers = layerBarriers;
            fn.cmdPipelineBarrier2(cmd, &dep);
        }

        CompositeParamsUbo ubo{};
        ubo.mode = 1;
        ubo.blendMode = drewBase ? 1u : 0u;
        ubo.inputColorAdjust = layer.inputColorAdjust;
        ubo.outputIsHdr = m_enableHdr ? 1u : 0u;
        ubo.encodingGamma = encodingGamma;
        ubo.eyeVisibility = 0;
        for (int e = 0; e < 2; ++e) {
            ubo.uvBounds[e][0] = layer.bounds[e].uMin;
            ubo.uvBounds[e][1] = layer.bounds[e].vMin;
            ubo.uvBounds[e][2] = layer.bounds[e].uMax;
            ubo.uvBounds[e][3] = layer.bounds[e].vMax;
            ubo.eyeTans[e][0] = m_viewProj[e].vTopLeft.v[0];
            ubo.eyeTans[e][1] = m_viewProj[e].vBottomRight.v[0];
            ubo.eyeTans[e][2] = -m_viewProj[e].vTopLeft.v[1];
            ubo.eyeTans[e][3] = -m_viewProj[e].vBottomRight.v[1];
        }
        if (i > 0) {
            ubo.useWarp = computeRotDiff(layers[0].pose, layer.pose, ubo.rotDiff) ? 1u : 0u;
        }
        pushAndDispatchComposite(ubo, layer.leftView, layer.rightView);
        drewBase = true;
    }

    // Optional OpenXR 3D quad overlays.
    if (quads && quadCount > 0 && eyeViews) {
        for (uint32_t q = 0; q < quadCount; ++q) {
            const auto& quad = quads[q];
            if (quad.view == VK_NULL_HANDLE || quad.size[0] <= 0.0f || quad.size[1] <= 0.0f) {
                continue;
            }
            VkImageMemoryBarrier2 quadBarriers[2]{};
            uint32_t quadBarrierCount = 0;
            if (quad.image != VK_NULL_HANDLE) {
                quadBarriers[quadBarrierCount++] = {
                    VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                    nullptr,
                    VK_PIPELINE_STAGE_2_NONE,
                    0,
                    VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                    VK_ACCESS_2_SHADER_SAMPLED_READ_BIT,
                    VK_IMAGE_LAYOUT_GENERAL,
                    VK_IMAGE_LAYOUT_GENERAL,
                    VK_QUEUE_FAMILY_IGNORED,
                    VK_QUEUE_FAMILY_IGNORED,
                    quad.image,
                    { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
                };
            }
            quadBarriers[quadBarrierCount++] = {
                VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                nullptr,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_QUEUE_FAMILY_IGNORED,
                VK_QUEUE_FAMILY_IGNORED,
                m_composedImg.image,
                { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
            };
            VkDependencyInfo dep{};
            dep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
            dep.imageMemoryBarrierCount = quadBarrierCount;
            dep.pImageMemoryBarriers = quadBarriers;
            fn.cmdPipelineBarrier2(cmd, &dep);

            CompositeParamsUbo ubo{};
            ubo.mode = 2;
            ubo.blendMode = !quad.blendAlpha ? 0u : (quad.premultipliedAlpha ? 2u : 1u);
            ubo.inputColorAdjust = quad.inputColorAdjust;
            ubo.outputIsHdr = m_enableHdr ? 1u : 0u;
            ubo.encodingGamma = encodingGamma;
            ubo.eyeVisibility = quad.eyeVisibility;

            const float localU[3] = { 1.0f, 0.0f, 0.0f };
            const float localV[3] = { 0.0f, 1.0f, 0.0f };
            const float localN[3] = { 0.0f, 0.0f, 1.0f };
            float headU[3], headV[3], headN[3];
            quatRotate(quad.orientation, localU, headU);
            quatRotate(quad.orientation, localV, headV);
            quatRotate(quad.orientation, localN, headN);

            for (int e = 0; e < 2; ++e) {
                ubo.uvBounds[e][0] = quad.bounds.uMin;
                ubo.uvBounds[e][1] = quad.bounds.vMin;
                ubo.uvBounds[e][2] = quad.bounds.uMax;
                ubo.uvBounds[e][3] = quad.bounds.vMax;

                const auto& ev = eyeViews[e];
                ubo.eyeTans[e][0] = std::tan(ev.fov[0]);
                ubo.eyeTans[e][1] = std::tan(ev.fov[1]);
                ubo.eyeTans[e][2] = std::tan(ev.fov[2]);
                ubo.eyeTans[e][3] = std::tan(ev.fov[3]);

                const float invEyeQ[4]
                    = { -ev.orientation[0], -ev.orientation[1], -ev.orientation[2], ev.orientation[3] };
                const float relCenter[3] = {
                    quad.position[0] - ev.position[0],
                    quad.position[1] - ev.position[1],
                    quad.position[2] - ev.position[2],
                };
                float eyeC[3], eyeU[3], eyeV[3], eyeN[3];
                quatRotate(invEyeQ, relCenter, eyeC);
                quatRotate(invEyeQ, headU, eyeU);
                quatRotate(invEyeQ, headV, eyeV);
                quatRotate(invEyeQ, headN, eyeN);

                for (int k = 0; k < 3; ++k) {
                    ubo.quadCenter[e][k] = eyeC[k];
                    ubo.quadAxisU[e][k] = eyeU[k] / quad.size[0];
                    ubo.quadAxisV[e][k] = eyeV[k] / quad.size[1];
                    ubo.quadNormal[e][k] = eyeN[k];
                }
            }
            pushAndDispatchComposite(ubo, quad.view, quad.view);
        }
    }

    // PC-composited VR overlay overflow panels (panels #3..N rendered directly on PC GPU
    // from D3D11 KMT shared textures exported by balvr_desktop_streamer --overlay).
#ifdef _WIN32
    SyncAndEvictOverlayCache(pcOverlayMask, pcOverlayCount);

    if (pcOverlayCount > 0) {
        // Snapshot the clean pre-panel VR game scene so CEncoder::Run() can independently
        // re-composite fresh 90 Hz PC overlay panel poses + captures if the VR game drops below
        // display refresh rate.
        const bool baseFirstUse = (m_pcOverlay.baseVrSceneImg.image == VK_NULL_HANDLE);
        if (baseFirstUse) {
            const VkFormat workFmt
                = m_enableHdr ? VK_FORMAT_R16G16B16A16_SFLOAT : VK_FORMAT_R8G8B8A8_UNORM;
            const VkFormat workSampleFmt
                = m_enableHdr ? VK_FORMAT_R16G16B16A16_SFLOAT : VK_FORMAT_R8G8B8A8_SRGB;
            m_pcOverlay.baseVrSceneImg = m_ctx->CreateImage2D(
                m_renderWidth,
                m_renderHeight,
                workFmt,
                workSampleFmt,
                VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT
            );
        }
        VkImageMemoryBarrier2 snapPre[2]{};
        snapPre[0] = {
            VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
            nullptr,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            VK_PIPELINE_STAGE_2_COPY_BIT,
            VK_ACCESS_2_TRANSFER_READ_BIT,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED,
            m_composedImg.image,
            { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
        };
        snapPre[1] = {
            VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
            nullptr,
            baseFirstUse ? VK_PIPELINE_STAGE_2_NONE : VK_PIPELINE_STAGE_2_COPY_BIT,
            baseFirstUse ? VkAccessFlags2(0) : VK_ACCESS_2_TRANSFER_READ_BIT,
            VK_PIPELINE_STAGE_2_COPY_BIT,
            VK_ACCESS_2_TRANSFER_WRITE_BIT,
            baseFirstUse ? VK_IMAGE_LAYOUT_UNDEFINED : VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED,
            m_pcOverlay.baseVrSceneImg.image,
            { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
        };
        VkDependencyInfo snapPreDep{};
        snapPreDep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
        snapPreDep.imageMemoryBarrierCount = 2;
        snapPreDep.pImageMemoryBarriers = snapPre;
        fn.cmdPipelineBarrier2(cmd, &snapPreDep);

        VkImageCopy snapCopy{};
        snapCopy.srcSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 };
        snapCopy.dstSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 };
        snapCopy.extent = { m_renderWidth, m_renderHeight, 1 };
        fn.cmdCopyImage(
            cmd,
            m_composedImg.image,
            VK_IMAGE_LAYOUT_GENERAL,
            m_pcOverlay.baseVrSceneImg.image,
            VK_IMAGE_LAYOUT_GENERAL,
            1,
            &snapCopy
        );

        VkImageMemoryBarrier2 snapPost{
            VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
            nullptr,
            VK_PIPELINE_STAGE_2_COPY_BIT,
            VK_ACCESS_2_TRANSFER_READ_BIT,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED,
            m_composedImg.image,
            { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
        };
        VkDependencyInfo snapPostDep{};
        snapPostDep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
        snapPostDep.imageMemoryBarrierCount = 1;
        snapPostDep.pImageMemoryBarriers = &snapPost;
        fn.cmdPipelineBarrier2(cmd, &snapPostDep);
        m_pcOverlay.baseSceneState = BaseSceneState::Valid;
        m_pcOverlay.hasBaseSceneFast.store(true, std::memory_order_release);

        RecordPcOverlayPasses(cmd, pcOverlayMask, pcOverlayCount, targetTimestampNs);
        drewBase = true;
    } else {
        m_pcOverlay.baseSceneState = BaseSceneState::Empty;
        m_pcOverlay.hasBaseSceneFast.store(false, std::memory_order_release);
    }
#endif

    // Pre-encode occlusion masking behind opaque stationary headset overlay panels.
    // Writes solid linear black into m_composedImg BEFORE grain, color correction, FFR, HEVC,
    // and PyroWave foveal inset so occluded pixels cost ~0 bits.
    if (occlusionCount > 0) {
        if (drewBase || (quads && quadCount > 0)) {
            VkImageMemoryBarrier2 occBarrier{
                VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                nullptr,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_QUEUE_FAMILY_IGNORED,
                VK_QUEUE_FAMILY_IGNORED,
                m_composedImg.image,
                { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
            };
            VkDependencyInfo dep{};
            dep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
            dep.imageMemoryBarrierCount = 1;
            dep.pImageMemoryBarriers = &occBarrier;
            fn.cmdPipelineBarrier2(cmd, &dep);
        }

        const float localU[3] = { 1.0f, 0.0f, 0.0f };
        const float localV[3] = { 0.0f, 1.0f, 0.0f };
        const float localN[3] = { 0.0f, 0.0f, 1.0f };

        for (uint32_t q = 0; q < occlusionCount; ++q) {
            const auto& quad = occlusionMask.quads[q];
            if (quad.size[0] <= 0.0f || quad.size[1] <= 0.0f) {
                continue;
            }
            CompositeParamsUbo ubo{};
            ubo.mode = 4;
            ubo.outputIsHdr = m_enableHdr ? 1u : 0u;
            ubo.eyeVisibility = 0;

            float worldU[3], worldV[3], worldN[3];
            quatRotate(quad.orientation, localU, worldU);
            quatRotate(quad.orientation, localV, worldV);
            quatRotate(quad.orientation, localN, worldN);

            for (int e = 0; e < 2; ++e) {
                const auto& ev = occlusionMask.eyes[e];
                ubo.eyeTans[e][0] = std::tan(ev.fov[0]);
                ubo.eyeTans[e][1] = std::tan(ev.fov[1]);
                ubo.eyeTans[e][2] = std::tan(ev.fov[2]);
                ubo.eyeTans[e][3] = std::tan(ev.fov[3]);

                const float invEyeQ[4]
                    = { -ev.orientation[0], -ev.orientation[1], -ev.orientation[2], ev.orientation[3] };
                const float relCenter[3] = {
                    quad.position[0] - ev.position[0],
                    quad.position[1] - ev.position[1],
                    quad.position[2] - ev.position[2],
                };
                float eyeC[3], eyeU[3], eyeV[3], eyeN[3];
                quatRotate(invEyeQ, relCenter, eyeC);
                quatRotate(invEyeQ, worldU, eyeU);
                quatRotate(invEyeQ, worldV, eyeV);
                quatRotate(invEyeQ, worldN, eyeN);

                for (int k = 0; k < 3; ++k) {
                    ubo.quadCenter[e][k] = eyeC[k];
                    ubo.quadAxisU[e][k] = eyeU[k] / quad.size[0];
                    ubo.quadAxisV[e][k] = eyeV[k] / quad.size[1];
                    ubo.quadNormal[e][k] = eyeN[k];
                }
            }
            pushAndDispatchComposite(ubo, VK_NULL_HANDLE, VK_NULL_HANDLE);
        }
    }

    RecordPostPasses(cmd, targetTimestampNs);
    }
    fn.endCommandBuffer(cmd);

    // Build Vulkan 1.3 queueSubmit2 with all external waits + our timeline signal (stack fast path).
    VkSemaphoreSubmitInfo waitStack[8]{};
    std::vector<VkSemaphoreSubmitInfo> waitHeap;
    VkSemaphoreSubmitInfo* waitPtr = waitStack;
    uint32_t waitInfoCount = 0;
    if (waitCount > 8) {
        waitHeap.reserve(waitCount);
    }
    for (uint32_t i = 0; i < waitCount; ++i) {
        if (waits[i].semaphore == VK_NULL_HANDLE) {
            continue;
        }
        VkSemaphoreSubmitInfo wi{};
        wi.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
        wi.semaphore = waits[i].semaphore;
        wi.value = waits[i].value;
        wi.stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        if (waitCount > 8) {
            waitHeap.push_back(wi);
        } else {
            waitStack[waitInfoCount++] = wi;
        }
    }
    if (waitCount > 8) {
        waitPtr = waitHeap.data();
        waitInfoCount = static_cast<uint32_t>(waitHeap.size());
    }

    const uint64_t nextVal = m_timelineValue + 1;
    VkSemaphoreSubmitInfo sigStack[8]{};
    std::vector<VkSemaphoreSubmitInfo> sigHeap;
    VkSemaphoreSubmitInfo* sigPtr = sigStack;
    uint32_t sigInfoCount = 0;
    const bool useSigHeap = (1 + extraSignalCount) > 8;
    if (useSigHeap) {
        sigHeap.reserve(1 + extraSignalCount);
    }
    {
        VkSemaphoreSubmitInfo si{};
        si.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
        si.semaphore = m_renderTimeline;
        si.value = nextVal;
        si.stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        if (useSigHeap) {
            sigHeap.push_back(si);
        } else {
            sigStack[sigInfoCount++] = si;
        }
    }
    for (uint32_t i = 0; i < extraSignalCount; ++i) {
        if (extraSignals[i].semaphore == VK_NULL_HANDLE) {
            continue;
        }
        VkSemaphoreSubmitInfo si{};
        si.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
        si.semaphore = extraSignals[i].semaphore;
        si.value = extraSignals[i].value;
        si.stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        if (useSigHeap) {
            sigHeap.push_back(si);
        } else {
            sigStack[sigInfoCount++] = si;
        }
    }
    if (useSigHeap) {
        sigPtr = sigHeap.data();
        sigInfoCount = static_cast<uint32_t>(sigHeap.size());
    }

    VkCommandBufferSubmitInfo cbsi{};
    cbsi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO;
    cbsi.commandBuffer = cmd;

    VkSubmitInfo2 submitInfo{};
    submitInfo.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2;
    submitInfo.waitSemaphoreInfoCount = waitInfoCount;
    submitInfo.pWaitSemaphoreInfos = waitInfoCount ? waitPtr : nullptr;
    submitInfo.commandBufferInfoCount = 1;
    submitInfo.pCommandBufferInfos = &cbsi;
    submitInfo.signalSemaphoreInfoCount = sigInfoCount;
    submitInfo.pSignalSemaphoreInfos = sigPtr;

    VkResult vr;
    {
        std::lock_guard<std::mutex> lock(m_ctx->QueueMutex());
        vr = fn.queueSubmit2(m_ctx->RenderComputeQueue(), 1, &submitInfo, VK_NULL_HANDLE);
    }
    if (vr != VK_SUCCESS) {
        Error("VkFrameRenderer::RenderFrame queueSubmit2 failed (%d)\n", (int)vr);
        return 0;
    }
    m_timelineValue = nextVal;
    m_cmdValues[slot] = nextVal;
    return nextVal;
}

#ifdef _WIN32
void VkFrameRenderer::SyncAndEvictOverlayCache(
    const FfiVrPcOverlayMask& pcOverlayMask, uint32_t pcOverlayCount
) {
    if (m_pcOverlay.cache.empty()) {
        return;
    }
    auto isActive = [&](uint64_t handle, const ImportedPcOverlayTex& entry) {
        for (uint32_t q = 0; q < pcOverlayCount; ++q) {
            if (pcOverlayMask.quads[q].sharedHandle == handle
                && pcOverlayMask.quads[q].width == entry.width
                && pcOverlayMask.quads[q].height == entry.height
                && pcOverlayMask.quads[q].dxgiFormat == entry.dxgiFormat) {
                return true;
            }
        }
        return false;
    };
    bool needEvict = false;
    for (const auto& kv : m_pcOverlay.cache) {
        if (!isActive(kv.first, kv.second)) {
            needEvict = true;
            break;
        }
    }
    if (!needEvict) {
        return;
    }
    WaitTimeline(m_timelineValue);
    for (auto it = m_pcOverlay.cache.begin(); it != m_pcOverlay.cache.end();) {
        if (!isActive(it->first, it->second)) {
            m_ctx->DestroyImage(it->second.img);
            it = m_pcOverlay.cache.erase(it);
        } else {
            ++it;
        }
    }
}

void VkFrameRenderer::RecordPcOverlayPasses(
    VkCommandBuffer cmd,
    const FfiVrPcOverlayMask& pcOverlayMask,
    uint32_t pcOverlayCount,
    uint64_t targetTimestampNs
) {
    const auto& fn = m_ctx->Fn();
    const uint32_t groupsX = (m_renderWidth + 15u) / 16u;
    const uint32_t groupsY = (m_renderHeight + 15u) / 16u;

    auto pushAndDispatchComposite = [&](const CompositeParamsUbo& ubo,
                                        VkImageView leftView,
                                        VkImageView rightView) {
        const uint32_t uboSlot = m_compositeUboCursor;
        m_compositeUboCursor = (m_compositeUboCursor + 1) % kMaxCompositeSlots;
        const VkDeviceSize offset = static_cast<VkDeviceSize>(uboSlot) * m_compositeUboStride;
        std::memcpy(static_cast<uint8_t*>(m_compositeUbo.mapped) + offset, &ubo, sizeof(ubo));

        VkDescriptorImageInfo leftInfo{
            m_linearClampSampler,
            leftView != VK_NULL_HANDLE ? leftView : m_dummyRgba8.sampleView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo rightInfo{
            m_linearClampSampler,
            rightView != VK_NULL_HANDLE ? rightView : m_dummyRgba8.sampleView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo sdrOutInfo{
            VK_NULL_HANDLE,
            m_enableHdr ? m_dummyRgba8.storageView : m_composedImg.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo hdrOutInfo{
            VK_NULL_HANDLE,
            m_enableHdr ? m_composedImg.storageView : m_dummyRgba16f.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo depthInfo{
            VK_NULL_HANDLE,
            m_pcOverlay.depthImg.storageView != VK_NULL_HANDLE ? m_pcOverlay.depthImg.storageView
                                                              : m_dummyR32f.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorBufferInfo bufInfo{ m_compositeUbo.buffer, offset, sizeof(CompositeParamsUbo) };

        VkWriteDescriptorSet writes[6]{};
        writes[0] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 0, 0, 1,
                      VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &leftInfo, nullptr, nullptr };
        writes[1] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 1, 0, 1,
                      VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &rightInfo, nullptr, nullptr };
        writes[2] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 2, 0, 1,
                      VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &sdrOutInfo, nullptr, nullptr };
        writes[3] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 3, 0, 1,
                      VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &hdrOutInfo, nullptr, nullptr };
        writes[4] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 4, 0, 1,
                      VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, nullptr, &bufInfo, nullptr };
        writes[5] = { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 5, 0, 1,
                      VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &depthInfo, nullptr, nullptr };

        fn.cmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_compositePipe.pipeline);
        fn.cmdPushDescriptorSetKHR(
            cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_compositePipe.layout, 0, 6, writes
        );
        fn.cmdDispatch(cmd, groupsX, groupsY, 1);
    };

    auto quatRotate = [](const float q[4], const float v[3], float out[3]) {
        const float qx = q[0], qy = q[1], qz = q[2], qw = q[3];
        const float tx = 2.0f * (qy * v[2] - qz * v[1]);
        const float ty = 2.0f * (qz * v[0] - qx * v[2]);
        const float tz = 2.0f * (qx * v[1] - qy * v[0]);
        out[0] = v[0] + qw * tx + (qy * tz - qz * ty);
        out[1] = v[1] + qw * ty + (qz * tx - qx * tz);
        out[2] = v[2] + qw * tz + (qx * ty - qy * tx);
    };

    if (m_pcOverlay.depthImg.image == VK_NULL_HANDLE) {
        m_pcOverlay.depthImg = m_ctx->CreateImage2D(
            m_renderWidth,
            m_renderHeight,
            VK_FORMAT_R32_SFLOAT,
            VK_FORMAT_R32_SFLOAT,
            VK_IMAGE_USAGE_STORAGE_BIT
        );
        TransitionImage(
            cmd,
            m_pcOverlay.depthImg.image,
            VK_IMAGE_LAYOUT_UNDEFINED,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_PIPELINE_STAGE_2_NONE,
            0,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT
        );
        m_pcOverlay.depthImg.layout = VK_IMAGE_LAYOUT_GENERAL;
    } else {
        TransitionImage(
            cmd,
            m_pcOverlay.depthImg.image,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT
        );
    }

    // Clear per-pixel PC overlay depth to +inf (1e30).
    CompositeParamsUbo clearDepthUbo{};
    clearDepthUbo.mode = 5;
    clearDepthUbo.outputIsHdr = m_enableHdr ? 1u : 0u;
    pushAndDispatchComposite(clearDepthUbo, VK_NULL_HANDLE, VK_NULL_HANDLE);

    // Draw opaque panels first (depth-tested & depth-writing in any order), then translucent
    // panels back-to-front (depth-tested against opaque depth).
    uint32_t order[8];
    float distSq[8];
    bool isOpaqueArr[8];
    const float eyeMid[3] = {
        0.5f * (pcOverlayMask.eyes[0].position[0] + pcOverlayMask.eyes[1].position[0]),
        0.5f * (pcOverlayMask.eyes[0].position[1] + pcOverlayMask.eyes[1].position[1]),
        0.5f * (pcOverlayMask.eyes[0].position[2] + pcOverlayMask.eyes[1].position[2]),
    };
    for (uint32_t q = 0; q < pcOverlayCount; ++q) {
        order[q] = q;
        const float dx = pcOverlayMask.quads[q].position[0] - eyeMid[0];
        const float dy = pcOverlayMask.quads[q].position[1] - eyeMid[1];
        const float dz = pcOverlayMask.quads[q].position[2] - eyeMid[2];
        distSq[q] = dx * dx + dy * dy + dz * dz;
        isOpaqueArr[q] = pcOverlayMask.quads[q].opacity >= 0.999f;
    }
    std::sort(order, order + pcOverlayCount, [&](uint32_t a, uint32_t b) {
        if (isOpaqueArr[a] != isOpaqueArr[b]) {
            return isOpaqueArr[a];
        }
        return distSq[a] > distSq[b];
    });

    // Resolve eye-tracked foveation center (or static fallback) in non-mirrored eyeUV [0, 1]
    // for foveated 4x RGSS anti-aliasing inside composite.comp.
    float gazeCenters[4] = { 0.5f, 0.5f, 0.5f, 0.5f };
    {
        const auto* settings = Settings_Instance();
        float shiftL[2] = {
            settings->m_foveatedEncoding.centerShifts[0][0],
            settings->m_foveatedEncoding.centerShifts[0][1],
        };
        float shiftR[2] = {
            settings->m_foveatedEncoding.centerShifts[1][0],
            settings->m_foveatedEncoding.centerShifts[1][1],
        };
        const auto eyeCenters = GetEyeTrackedFoveationCenters(targetTimestampNs);
        if (eyeCenters.valid) {
            shiftL[0] = eyeCenters.centerShifts[0][0];
            shiftL[1] = eyeCenters.centerShifts[0][1];
            shiftR[0] = eyeCenters.centerShifts[1][0];
            shiftR[1] = eyeCenters.centerShifts[1][1];
        } else {
            std::lock_guard<std::mutex> lock(m_renderedMutex);
            if (m_renderedMeta) {
                shiftL[0] = m_renderedMeta->shifts[0][0];
                shiftL[1] = m_renderedMeta->shifts[0][1];
                shiftR[0] = m_renderedMeta->shifts[1][0];
                shiftR[1] = m_renderedMeta->shifts[1][1];
            }
        }
        gazeCenters[0] = std::clamp(0.5f + 0.5f * shiftL[0], 0.0f, 1.0f);
        gazeCenters[1] = std::clamp(0.5f + 0.5f * shiftL[1], 0.0f, 1.0f);
        // Right-eye ffr eyeUV is mirrored horizontally relative to composite.comp's eyeUV.
        gazeCenters[2] = std::clamp(0.5f - 0.5f * shiftR[0], 0.0f, 1.0f);
        gazeCenters[3] = std::clamp(0.5f + 0.5f * shiftR[1], 0.0f, 1.0f);
    }

    const float localU[3] = { 1.0f, 0.0f, 0.0f };
    const float localV[3] = { 0.0f, 1.0f, 0.0f };
    const float localN[3] = { 0.0f, 0.0f, 1.0f };

    for (uint32_t idx = 0; idx < pcOverlayCount; ++idx) {
        const auto& quad = pcOverlayMask.quads[order[idx]];
        const bool isOpaque = isOpaqueArr[order[idx]];
        if (quad.sharedHandle == 0 || quad.width == 0 || quad.height == 0
            || quad.size[0] <= 0.0f || quad.size[1] <= 0.0f || quad.opacity <= 0.001f) {
            continue;
        }
        auto it = m_pcOverlay.cache.find(quad.sharedHandle);
        if (it == m_pcOverlay.cache.end()) {
            try {
                ImportedPcOverlayTex imported{};
                imported.img = m_ctx->ImportWin32Image(
                    reinterpret_cast<HANDLE>(static_cast<uintptr_t>(quad.sharedHandle)),
                    false,
                    quad.width,
                    quad.height,
                    static_cast<DXGI_FORMAT>(quad.dxgiFormat),
                    VK_IMAGE_USAGE_SAMPLED_BIT,
                    1,
                    1
                );
                imported.width = quad.width;
                imported.height = quad.height;
                imported.dxgiFormat = quad.dxgiFormat;
                it = m_pcOverlay.cache.emplace(quad.sharedHandle, imported).first;
                Info(
                    "VkFrameRenderer: imported PC overlay KMT handle %llu (%ux%u fmt=%u)\n",
                    static_cast<unsigned long long>(quad.sharedHandle),
                    quad.width,
                    quad.height,
                    quad.dxgiFormat
                );
            } catch (const std::exception& e) {
                if (m_pcOverlay.lastFailedHandle != quad.sharedHandle) {
                    m_pcOverlay.lastFailedHandle = quad.sharedHandle;
                    Error(
                        "VkFrameRenderer: ImportWin32Image failed for PC overlay handle %llu (%ux%u fmt=%u): %s\n",
                        static_cast<unsigned long long>(quad.sharedHandle),
                        quad.width,
                        quad.height,
                        quad.dxgiFormat,
                        e.what()
                    );
                }
                continue;
            }
        }
        const auto& imported = it->second;
        if (imported.img.sampleView == VK_NULL_HANDLE) {
            continue;
        }

        VkImageMemoryBarrier2 quadBarriers[3]{};
        uint32_t quadBarrierCount = 0;
        quadBarriers[quadBarrierCount++] = {
            VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
            nullptr,
            VK_PIPELINE_STAGE_2_NONE,
            0,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_SAMPLED_READ_BIT,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED,
            imported.img.image,
            { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
        };
        quadBarriers[quadBarrierCount++] = {
            VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
            nullptr,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED,
            m_composedImg.image,
            { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
        };
        quadBarriers[quadBarrierCount++] = {
            VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
            nullptr,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED,
            m_pcOverlay.depthImg.image,
            { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS }
        };
        VkDependencyInfo dep{};
        dep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
        dep.imageMemoryBarrierCount = quadBarrierCount;
        dep.pImageMemoryBarriers = quadBarriers;
        fn.cmdPipelineBarrier2(cmd, &dep);

        const auto fmt = static_cast<DXGI_FORMAT>(quad.dxgiFormat);
        const bool isUnormSrgbContent = (fmt == DXGI_FORMAT_B8G8R8A8_UNORM
            || fmt == DXGI_FORMAT_B8G8R8X8_UNORM
            || fmt == DXGI_FORMAT_R8G8B8A8_UNORM);

        CompositeParamsUbo ubo{};
        ubo.mode = 2;
        ubo.blendMode = isOpaque ? 0u : 3u;
        ubo.inputColorAdjust = isUnormSrgbContent ? 2u : 0u;
        ubo.outputIsHdr = m_enableHdr ? 1u : 0u;
        ubo.encodingGamma = 1.0f;
        ubo.eyeVisibility = 0;
        ubo.quadOpacity = quad.opacity;
        std::memcpy(ubo.fovealCenters, gazeCenters, sizeof(gazeCenters));

        float worldU[3], worldV[3], worldN[3];
        quatRotate(quad.orientation, localU, worldU);
        quatRotate(quad.orientation, localV, worldV);
        quatRotate(quad.orientation, localN, worldN);

        for (int e = 0; e < 2; ++e) {
            ubo.uvBounds[e][0] = quad.uv[0];
            ubo.uvBounds[e][1] = quad.uv[1];
            ubo.uvBounds[e][2] = quad.uv[2];
            ubo.uvBounds[e][3] = quad.uv[3];

            const auto& ev = pcOverlayMask.eyes[e];
            ubo.eyeTans[e][0] = std::tan(ev.fov[0]);
            ubo.eyeTans[e][1] = std::tan(ev.fov[1]);
            ubo.eyeTans[e][2] = std::tan(ev.fov[2]);
            ubo.eyeTans[e][3] = std::tan(ev.fov[3]);

            const float invEyeQ[4]
                = { -ev.orientation[0], -ev.orientation[1], -ev.orientation[2], ev.orientation[3] };
            const float relCenter[3] = {
                quad.position[0] - ev.position[0],
                quad.position[1] - ev.position[1],
                quad.position[2] - ev.position[2],
            };
            float eyeC[3], eyeU[3], eyeV[3], eyeN[3];
            quatRotate(invEyeQ, relCenter, eyeC);
            quatRotate(invEyeQ, worldU, eyeU);
            quatRotate(invEyeQ, worldV, eyeV);
            quatRotate(invEyeQ, worldN, eyeN);

            for (int k = 0; k < 3; ++k) {
                ubo.quadCenter[e][k] = eyeC[k];
                ubo.quadAxisU[e][k] = eyeU[k] / quad.size[0];
                ubo.quadAxisV[e][k] = eyeV[k] / quad.size[1];
                ubo.quadNormal[e][k] = eyeN[k];
            }
            ubo.quadCenter[e][3] = quad.curve;
            ubo.quadAxisU[e][3] = quad.size[0];
            ubo.quadAxisV[e][3] = 0.0f;
            ubo.quadNormal[e][3] = isOpaque ? 1.0f : 2.0f;
        }
        pushAndDispatchComposite(ubo, imported.img.sampleView, imported.img.sampleView);
    }
}
#endif

uint64_t VkFrameRenderer::RecompositePcOverlayFrame(uint64_t targetTimestampNs) {
#ifndef _WIN32
    (void)targetTimestampNs;
    return 0;
#else
    if (!m_pcOverlay.hasBaseSceneFast.load(std::memory_order_acquire)) {
        return 0;
    }

    const FfiVrPcOverlayMask pcOverlayMask = GetVrPcOverlayQuads(targetTimestampNs);
    const uint32_t pcOverlayCount = pcOverlayMask.count > 8u ? 8u : pcOverlayMask.count;
    if (pcOverlayCount == 0) {
        return 0;
    }

    std::lock_guard<std::mutex> recordLock(m_recordMutex);
    if (!m_initialized || m_pcOverlay.baseSceneState != BaseSceneState::Valid
        || m_pcOverlay.baseVrSceneImg.image == VK_NULL_HANDLE) {
        return 0;
    }
    SyncAndEvictOverlayCache(pcOverlayMask, pcOverlayCount);

    const uint32_t slot = m_cmdCursor;
    m_cmdCursor = (m_cmdCursor + 1) % kCmdRingSize;
    if (m_cmdValues[slot] > 0) {
        WaitTimeline(m_cmdValues[slot]);
    }

    const auto& fn = m_ctx->Fn();
    VkCommandBuffer cmd = m_cmdBufs[slot];
    fn.resetCommandBuffer(cmd, 0);
    VkCommandBufferBeginInfo bi{};
    bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
    bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    fn.beginCommandBuffer(cmd, &bi);

    // Restore clean pre-panel VR game scene from m_pcOverlay.baseVrSceneImg -> m_composedImg.
    VkImageMemoryBarrier2 preCopy[2]{};
    preCopy[0] = {
        VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
        nullptr,
        VK_PIPELINE_STAGE_2_COPY_BIT,
        VK_ACCESS_2_TRANSFER_WRITE_BIT,
        VK_PIPELINE_STAGE_2_COPY_BIT,
        VK_ACCESS_2_TRANSFER_READ_BIT,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_QUEUE_FAMILY_IGNORED,
        VK_QUEUE_FAMILY_IGNORED,
        m_pcOverlay.baseVrSceneImg.image,
        { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
    };
    preCopy[1] = {
        VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
        nullptr,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
        VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        VK_PIPELINE_STAGE_2_COPY_BIT,
        VK_ACCESS_2_TRANSFER_WRITE_BIT,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_QUEUE_FAMILY_IGNORED,
        VK_QUEUE_FAMILY_IGNORED,
        m_composedImg.image,
        { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
    };
    VkDependencyInfo preCopyDep{};
    preCopyDep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
    preCopyDep.imageMemoryBarrierCount = 2;
    preCopyDep.pImageMemoryBarriers = preCopy;
    fn.cmdPipelineBarrier2(cmd, &preCopyDep);

    VkImageCopy restoreCopy{};
    restoreCopy.srcSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 };
    restoreCopy.dstSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 };
    restoreCopy.extent = { m_renderWidth, m_renderHeight, 1 };
    fn.cmdCopyImage(
        cmd,
        m_pcOverlay.baseVrSceneImg.image,
        VK_IMAGE_LAYOUT_GENERAL,
        m_composedImg.image,
        VK_IMAGE_LAYOUT_GENERAL,
        1,
        &restoreCopy
    );

    VkImageMemoryBarrier2 postCopy{
        VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
        nullptr,
        VK_PIPELINE_STAGE_2_COPY_BIT,
        VK_ACCESS_2_TRANSFER_WRITE_BIT,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
        VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_QUEUE_FAMILY_IGNORED,
        VK_QUEUE_FAMILY_IGNORED,
        m_composedImg.image,
        { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
    };
    VkDependencyInfo postCopyDep{};
    postCopyDep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
    postCopyDep.imageMemoryBarrierCount = 1;
    postCopyDep.pImageMemoryBarriers = &postCopy;
    fn.cmdPipelineBarrier2(cmd, &postCopyDep);

    RecordPcOverlayPasses(cmd, pcOverlayMask, pcOverlayCount, targetTimestampNs);
    RecordPostPasses(cmd, targetTimestampNs);

    fn.endCommandBuffer(cmd);

    const uint64_t nextVal = m_timelineValue + 1;
    VkSemaphoreSubmitInfo sigInfo{};
    sigInfo.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
    sigInfo.semaphore = m_renderTimeline;
    sigInfo.value = nextVal;
    sigInfo.stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;

    VkCommandBufferSubmitInfo cbsi{};
    cbsi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO;
    cbsi.commandBuffer = cmd;

    VkSubmitInfo2 submitInfo{};
    submitInfo.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2;
    submitInfo.commandBufferInfoCount = 1;
    submitInfo.pCommandBufferInfos = &cbsi;
    submitInfo.signalSemaphoreInfoCount = 1;
    submitInfo.pSignalSemaphoreInfos = &sigInfo;

    VkResult vr;
    {
        std::lock_guard<std::mutex> lock(m_ctx->QueueMutex());
        vr = fn.queueSubmit2(m_ctx->RenderComputeQueue(), 1, &submitInfo, VK_NULL_HANDLE);
    }
    if (vr != VK_SUCCESS) {
        Error("VkFrameRenderer::RecompositePcOverlayFrame queueSubmit2 failed (%d)\n", (int)vr);
        return 0;
    }
    m_timelineValue = nextVal;
    m_cmdValues[slot] = nextVal;
    return nextVal;
#endif
}

uint64_t VkFrameRenderer::RenderPicture(
    VkImage srcImage,
    VkImageView srcView,
    uint32_t inputColorAdjust,
    uint64_t targetTimestampNs,
    const VkSemaphoreWait* waits,
    uint32_t waitCount,
    const VkSemaphoreSignal* extraSignals,
    uint32_t extraSignalCount
) {
    if (!m_initialized || srcView == VK_NULL_HANDLE) {
        return 0;
    }
    std::lock_guard<std::mutex> recordLock(m_recordMutex);
    const uint32_t slot = m_cmdCursor;
    m_cmdCursor = (m_cmdCursor + 1) % kCmdRingSize;
    if (m_cmdValues[slot] > 0) {
        WaitTimeline(m_cmdValues[slot]);
    }

    const auto& fn = m_ctx->Fn();
    VkCommandBuffer cmd = m_cmdBufs[slot];
    fn.resetCommandBuffer(cmd, 0);
    VkCommandBufferBeginInfo bi{};
    bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
    bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    fn.beginCommandBuffer(cmd, &bi);

    if (srcImage != VK_NULL_HANDLE) {
        TransitionImage(
            cmd, srcImage, VK_IMAGE_LAYOUT_GENERAL, VK_IMAGE_LAYOUT_GENERAL,
            VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT, VK_ACCESS_2_MEMORY_WRITE_BIT,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_SAMPLED_READ_BIT
        );
    }
    TransitionImage(
        cmd, m_composedImg.image, m_composedImg.layout, VK_IMAGE_LAYOUT_GENERAL,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_2_TRANSFER_BIT,
        VK_ACCESS_2_SHADER_SAMPLED_READ_BIT | VK_ACCESS_2_TRANSFER_READ_BIT
            | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT
    );
    m_composedImg.layout = VK_IMAGE_LAYOUT_GENERAL;

    CompositeParamsUbo ubo{};
    ubo.mode = 3;
    ubo.blendMode = 0;
    ubo.inputColorAdjust = inputColorAdjust;
    ubo.outputIsHdr = m_enableHdr ? 1u : 0u;
    ubo.encodingGamma = 1.0f;

    const uint32_t uboSlot = m_compositeUboCursor;
    m_compositeUboCursor = (m_compositeUboCursor + 1) % kMaxCompositeSlots;
    const VkDeviceSize offset = static_cast<VkDeviceSize>(uboSlot) * m_compositeUboStride;
    std::memcpy(static_cast<uint8_t*>(m_compositeUbo.mapped) + offset, &ubo, sizeof(ubo));

    VkDescriptorImageInfo srcInfo{ m_linearClampSampler, srcView, VK_IMAGE_LAYOUT_GENERAL };
    VkDescriptorImageInfo sdrOut{ VK_NULL_HANDLE, m_enableHdr ? m_dummyRgba8.storageView : m_composedImg.storageView, VK_IMAGE_LAYOUT_GENERAL };
    VkDescriptorImageInfo hdrOut{ VK_NULL_HANDLE, m_enableHdr ? m_composedImg.storageView : m_dummyRgba16f.storageView, VK_IMAGE_LAYOUT_GENERAL };
    VkDescriptorImageInfo depthOut{ VK_NULL_HANDLE, m_dummyR32f.storageView, VK_IMAGE_LAYOUT_GENERAL };
    VkDescriptorBufferInfo bufInfo{ m_compositeUbo.buffer, offset, sizeof(CompositeParamsUbo) };
    VkWriteDescriptorSet writes[6]{
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 0, 0, 1, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcInfo, nullptr, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 1, 0, 1, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcInfo, nullptr, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 2, 0, 1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &sdrOut, nullptr, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 3, 0, 1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &hdrOut, nullptr, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 4, 0, 1, VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, nullptr, &bufInfo, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 5, 0, 1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &depthOut, nullptr, nullptr },
    };
    fn.cmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_compositePipe.pipeline);
    fn.cmdPushDescriptorSetKHR(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_compositePipe.layout, 0, 6, writes);
    fn.cmdDispatch(cmd, divUp(m_renderWidth, 16), divUp(m_renderHeight, 16), 1);

    RecordPostPasses(cmd, targetTimestampNs);
    fn.endCommandBuffer(cmd);

    constexpr uint32_t kSyncStack = 8;
    VkSemaphoreSubmitInfo waitStack[kSyncStack]{};
    std::vector<VkSemaphoreSubmitInfo> waitHeap;
    uint32_t waitInfoCount = 0;
    const bool useWaitHeap = waitCount > kSyncStack;
    if (useWaitHeap) {
        waitHeap.reserve(waitCount);
    }
    for (uint32_t i = 0; i < waitCount; ++i) {
        if (waits[i].semaphore != VK_NULL_HANDLE) {
            VkSemaphoreSubmitInfo s{
                VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO,
                nullptr,
                waits[i].semaphore,
                waits[i].value,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                0
            };
            if (useWaitHeap) {
                waitHeap.push_back(s);
            } else {
                waitStack[waitInfoCount++] = s;
            }
        }
    }
    const uint64_t nextVal = m_timelineValue + 1;
    VkSemaphoreSubmitInfo sigStack[kSyncStack]{};
    std::vector<VkSemaphoreSubmitInfo> sigHeap;
    uint32_t sigInfoCount = 0;
    const bool useSigHeap = (1u + extraSignalCount) > kSyncStack;
    if (useSigHeap) {
        sigHeap.reserve(1u + extraSignalCount);
    }
    {
        VkSemaphoreSubmitInfo s{
            VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO,
            nullptr,
            m_renderTimeline,
            nextVal,
            VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            0
        };
        if (useSigHeap) {
            sigHeap.push_back(s);
        } else {
            sigStack[sigInfoCount++] = s;
        }
    }
    for (uint32_t i = 0; i < extraSignalCount; ++i) {
        if (extraSignals[i].semaphore != VK_NULL_HANDLE) {
            VkSemaphoreSubmitInfo s{
                VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO,
                nullptr,
                extraSignals[i].semaphore,
                extraSignals[i].value,
                VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                0
            };
            if (useSigHeap) {
                sigHeap.push_back(s);
            } else {
                sigStack[sigInfoCount++] = s;
            }
        }
    }
    VkCommandBufferSubmitInfo cbsi{ VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO, nullptr, cmd, 0 };
    VkSubmitInfo2 submitInfo{};
    submitInfo.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2;
    submitInfo.waitSemaphoreInfoCount = useWaitHeap ? static_cast<uint32_t>(waitHeap.size()) : waitInfoCount;
    submitInfo.pWaitSemaphoreInfos = useWaitHeap ? waitHeap.data() : (waitInfoCount ? waitStack : nullptr);
    submitInfo.commandBufferInfoCount = 1;
    submitInfo.pCommandBufferInfos = &cbsi;
    submitInfo.signalSemaphoreInfoCount = useSigHeap ? static_cast<uint32_t>(sigHeap.size()) : sigInfoCount;
    submitInfo.pSignalSemaphoreInfos = useSigHeap ? sigHeap.data() : sigStack;
    {
        std::lock_guard<std::mutex> lock(m_ctx->QueueMutex());
        if (fn.queueSubmit2(m_ctx->RenderComputeQueue(), 1, &submitInfo, VK_NULL_HANDLE) != VK_SUCCESS) {
            return 0;
        }
    }
    m_timelineValue = nextVal;
    m_cmdValues[slot] = nextVal;
    return nextVal;
}

void VkFrameRenderer::RecordPostPasses(
    VkCommandBuffer cmd,
    uint64_t targetTimestampNs,
    VkImageView directLeftView,
    VkImageView directRightView,
    VkImageLayout directLayout
) {
    const auto& fn = m_ctx->Fn();
    bool directSplit = (directLeftView != VK_NULL_HANDLE && directRightView != VK_NULL_HANDLE);
    VkImageResource* current = &m_composedImg;

    auto makeReadBarrier = [](VkImageResource& img) {
        VkImageMemoryBarrier2 b{};
        b.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2;
        b.srcStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        b.srcAccessMask = VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT;
        b.dstStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        b.dstAccessMask = VK_ACCESS_2_SHADER_SAMPLED_READ_BIT;
        b.oldLayout = img.layout;
        b.newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        b.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        b.image = img.image;
        b.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS };
        img.layout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        return b;
    };
    auto makeWriteBarrier = [](VkImageResource& img) {
        VkImageMemoryBarrier2 b{};
        b.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2;
        b.srcStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_2_TRANSFER_BIT;
        b.srcAccessMask = VK_ACCESS_2_SHADER_SAMPLED_READ_BIT | VK_ACCESS_2_TRANSFER_READ_BIT
            | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT;
        b.dstStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        b.dstAccessMask = VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT;
        b.oldLayout = img.layout;
        b.newLayout = VK_IMAGE_LAYOUT_GENERAL;
        b.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        b.image = img.image;
        b.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS };
        img.layout = VK_IMAGE_LAYOUT_GENERAL;
        return b;
    };
    auto submitBarriers = [&](const VkImageMemoryBarrier2* barriers, uint32_t count) {
        if (count == 0) {
            return;
        }
        VkDependencyInfo dep{};
        dep.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
        dep.imageMemoryBarrierCount = count;
        dep.pImageMemoryBarriers = barriers;
        fn.cmdPipelineBarrier2(cmd, &dep);
    };

    // Gather live color-correction parameters up front. When FFR is enabled, both point color
    // correction AND 1:1 foveal sharpening are fused into ffr.comp (eliminating a full 5120x2560
    // pass and ~105 MB/frame of VRAM traffic).
    ColorCorrectionPush colorPush{};
    bool colorIsIdentity = true;
    if (HasColorCorrection()) {
        const auto* settings = Settings_Instance();
        const auto live = GetColorCorrection();
        colorPush.renderWidth = static_cast<float>(m_renderWidth);
        colorPush.renderHeight = static_cast<float>(m_renderHeight);
        if (live.enabled) {
            colorPush.brightness = live.brightness;
            colorPush.contrast = live.contrast + 1.0f;
            colorPush.saturation = live.saturation + 1.0f;
            colorPush.gamma = live.gamma;
            colorPush.sharpening = live.sharpening;
            colorPush.red = live.red;
            colorPush.green = live.green;
            colorPush.blue = live.blue;
        } else {
            colorPush.brightness = settings->m_brightness;
            colorPush.contrast = settings->m_contrast + 1.0f;
            colorPush.saturation = settings->m_saturation + 1.0f;
            colorPush.gamma = settings->m_gamma;
            colorPush.sharpening = settings->m_sharpening;
            colorPush.red = settings->m_red;
            colorPush.green = settings->m_green;
            colorPush.blue = settings->m_blue;
        }
        colorPush.outputIsHdr = m_enableHdr ? 1u : 0u;
        colorIsIdentity = (colorPush.brightness == 0.0f && colorPush.contrast == 1.0f
                           && colorPush.saturation == 1.0f && colorPush.gamma == 1.0f
                           && colorPush.sharpening == 0.0f && colorPush.red == 1.0f
                           && colorPush.green == 1.0f && colorPush.blue == 1.0f);
    }

    const auto* fusedFfr = std::get_if<FusedFfrOutput>(&m_postTopology);
    const bool fuseColorIntoFfr = fusedFfr && fusedFfr->colorCorrection;
    const bool fuseGrainIntoFfr = fusedFfr && fusedFfr->grain;

    // Gather foveation parameters + eye-tracked centers up front so foveal-ROI grain_mask knows
    // the exact 1:1 center bounding box for each eye.
    FoveationPush ffrPush{};
    if (fusedFfr) {
        const auto* settings = Settings_Instance();
        const auto& foveation = settings->m_foveatedEncoding;
        ffrPush.targetResolution[0] = m_renderWidth / 2;
        ffrPush.targetResolution[1] = m_renderHeight;
        ffrPush.optimizedResolution[0] = foveation.encodedViewResolution[0];
        ffrPush.optimizedResolution[1] = foveation.encodedViewResolution[1];
        ffrPush.eyeSizeRatio[0] = foveation.viewRatio[0];
        ffrPush.eyeSizeRatio[1] = foveation.viewRatio[1];
        ffrPush.centerSize[0] = foveation.centerSize[0];
        ffrPush.centerSize[1] = foveation.centerSize[1];
        ffrPush.centerShiftLeft[0] = foveation.centerShifts[0][0];
        ffrPush.centerShiftLeft[1] = foveation.centerShifts[0][1];
        ffrPush.centerShiftRight[0] = foveation.centerShifts[1][0];
        ffrPush.centerShiftRight[1] = foveation.centerShifts[1][1];
        ffrPush.edgeRatio[0] = foveation.edgeRatio[0];
        ffrPush.edgeRatio[1] = foveation.edgeRatio[1];
        ffrPush.outputIsHdr = m_enableHdr ? 1u : 0u;
        ffrPush.invGamma = 1.0f;
        ffrPush.invGammaSrgb = 1.0f / 2.4f;
        ffrPush.srgbThresh = 0.0031308f;
        if (fuseColorIntoFfr && !colorIsIdentity) {
            ffrPush.applyColor = 1u;
            ffrPush.brightness = colorPush.brightness;
            ffrPush.contrast = colorPush.contrast;
            ffrPush.saturation = colorPush.saturation;
            const float g = (colorPush.gamma > 1e-4f) ? colorPush.gamma : 1.0f;
            ffrPush.invGamma = 1.0f / g;
            ffrPush.invGammaSrgb = ffrPush.invGamma / 2.4f;
            ffrPush.srgbThresh = (g == 1.0f) ? 0.0031308f : std::pow(0.0031308f, g);
            ffrPush.red = colorPush.red;
            ffrPush.green = colorPush.green;
            ffrPush.blue = colorPush.blue;
            ffrPush.sharpening = colorPush.sharpening;
        }

        const auto centers = GetEyeTrackedFoveationCenters(targetTimestampNs);
#ifdef BALVR_DEBUG_LOG
        static bool s_prevValid = false;
        static float s_prevShiftY = 0.0f;
        static bool s_hasPrevShiftY = false;
#endif
        if (centers.valid) {
            ffrPush.centerShiftLeft[0] = centers.centerShifts[0][0];
            ffrPush.centerShiftLeft[1] = centers.centerShifts[0][1];
            ffrPush.centerShiftRight[0] = centers.centerShifts[1][0];
            ffrPush.centerShiftRight[1] = centers.centerShifts[1][1];
        }
#ifdef BALVR_DEBUG_LOG
        else if (s_prevValid) {
            Warn(
                "[JUMP-DIAG] VkFrameRenderer: eye-tracked centers dropped to static (%.3f, %.3f) for ts=%llu\n",
                ffrPush.centerShiftLeft[0],
                ffrPush.centerShiftLeft[1],
                (unsigned long long)targetTimestampNs
            );
        }
        if (s_hasPrevShiftY && std::abs(ffrPush.centerShiftLeft[1] - s_prevShiftY) > 0.45f) {
            Warn(
                "[JUMP-DIAG] VkFrameRenderer: centerShiftY jump %.3f -> %.3f (valid=%d ts=%llu)\n",
                s_prevShiftY,
                ffrPush.centerShiftLeft[1],
                centers.valid ? 1 : 0,
                (unsigned long long)targetTimestampNs
            );
        }
        s_prevValid = centers.valid;
        s_prevShiftY = ffrPush.centerShiftLeft[1];
        s_hasPrevShiftY = true;
#endif
        {
            std::lock_guard<std::mutex> lock(m_renderedMutex);
            RenderedFrameMeta meta{};
            meta.timestampNs = targetTimestampNs;
            meta.shifts[0][0] = ffrPush.centerShiftLeft[0];
            meta.shifts[0][1] = ffrPush.centerShiftLeft[1];
            meta.shifts[1][0] = ffrPush.centerShiftRight[0];
            meta.shifts[1][1] = ffrPush.centerShiftRight[1];
            m_renderedMeta = meta;
        }
        ReportEncoderFoveationCenters(
            targetTimestampNs,
            ffrPush.centerShiftLeft[0],
            ffrPush.centerShiftLeft[1],
            ffrPush.centerShiftRight[0],
            ffrPush.centerShiftRight[1]
        );
    }

    const float threshNorm = m_grainThreshold / 255.0f;

    if (HasGrain()) {
        VkImageMemoryBarrier2 barriers[2]{};
        uint32_t bCount = 0;
        if (!directSplit) {
            barriers[bCount++] = makeReadBarrier(*current);
        }
        barriers[bCount++] = makeWriteBarrier(m_grainMaskImg);
        submitBarriers(barriers, bCount);

        VkDescriptorImageInfo srcLeftInfo{
            m_nearestClampSampler,
            directSplit ? directLeftView : current->sampleView,
            directSplit ? directLayout : VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL
        };
        VkDescriptorImageInfo dstMaskInfo{
            VK_NULL_HANDLE, m_grainMaskImg.storageView, VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo srcRightInfo{
            m_nearestClampSampler,
            directSplit ? directRightView : m_dummyRgba8.sampleView,
            directSplit ? directLayout : VK_IMAGE_LAYOUT_GENERAL
        };
        VkWriteDescriptorSet writes[3]{
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 0, 0, 1,
              VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcLeftInfo, nullptr, nullptr },
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 1, 0, 1,
              VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &dstMaskInfo, nullptr, nullptr },
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 2, 0, 1,
              VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcRightInfo, nullptr, nullptr },
        };
        fn.cmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_grainMaskPipe.pipeline);
        fn.cmdPushDescriptorSetKHR(
            cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_grainMaskPipe.layout, 0, 3, writes
        );

        if (fuseGrainIntoFfr) {
            // Dispatch grain_mask only on the "+" cross where ffr.comp samples it (taps.x < 3
            // OR taps.y < 3): 1 horizontal strip + top/bottom vertical strips per eye, skipping
            // the 4 large outer quadrants where box-averaging already spans >= 3x3 source pixels.
            auto computeAxisRange = [](float centerSize,
                                       float centerShift,
                                       float edgeRatio,
                                       float eyeSizeRatio,
                                       uint32_t targetDim,
                                       uint32_t optDim,
                                       float maxFootPx,
                                       float& outMin,
                                       float& outMax) {
                const float c0 = (1.0f - centerSize) * 0.5f;
                const float c1 = (edgeRatio - 1.0f) * c0 * (centerShift + 1.0f) / edgeRatio;
                const float c2 = (edgeRatio - 1.0f) * centerSize + 1.0f;
                const float loBound = c0 * (centerShift + 1.0f) / c2;
                const float hiBound = c0 * (centerShift - 1.0f) / c2 + 1.0f;
                auto compress = [&](float u) {
                    const float ctr = u * c2 / edgeRatio + c1;
                    if (u < loBound) {
                        const float d2 = u * c2;
                        const float g1 = u / (std::max)(loBound, 1e-6f);
                        return g1 * ctr + (1.0f - g1) * d2;
                    }
                    if (u > hiBound) {
                        const float d3 = (u - 1.0f) * c2 + 1.0f;
                        const float g2 = (1.0f - u) / (std::max)(1.0f - hiBound, 1e-6f);
                        return g2 * ctr + (1.0f - g2) * d3;
                    }
                    return ctr;
                };
                const float maxSlope = maxFootPx
                    * (static_cast<float>(optDim) * eyeSizeRatio)
                    / static_cast<float>(targetDim);
                const float slopeCenter = c2 / edgeRatio;
                const float slopeEdge = c2 * (2.0f - 1.0f / edgeRatio);
                float t = 0.0f;
                if (maxSlope > slopeCenter) {
                    t = (std::clamp)(
                        (maxSlope - slopeCenter) / (std::max)(slopeEdge - slopeCenter, 1e-6f),
                        0.0f,
                        1.0f
                    );
                }
                const float uMin = (std::clamp)(loBound * (1.0f - t), 0.0f, 1.0f);
                const float uMax = (std::clamp)(hiBound + (1.0f - hiBound) * t, 0.0f, 1.0f);
                outMin = (std::clamp)(compress(uMin), 0.0f, 1.0f);
                outMax = (std::clamp)(compress(uMax), 0.0f, 1.0f);
                if (outMin > outMax) {
                    std::swap(outMin, outMax);
                }
            };

            auto dispatchRect = [&](uint32_t eyeBaseX, int32_t rx0, int32_t ry0, int32_t rx1, int32_t ry1) {
                if (rx1 <= rx0 || ry1 <= ry0) {
                    return;
                }
                GrainMaskPush push{
                    threshNorm,
                    directSplit ? 1u : 0u,
                    eyeBaseX + static_cast<uint32_t>(rx0),
                    static_cast<uint32_t>(ry0),
                    eyeBaseX + static_cast<uint32_t>(rx1),
                    static_cast<uint32_t>(ry1)
                };
                fn.cmdPushConstants(
                    cmd, m_grainMaskPipe.layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(push), &push
                );
                fn.cmdDispatch(
                    cmd,
                    divUp(static_cast<uint32_t>(rx1 - rx0), 8),
                    divUp(static_cast<uint32_t>(ry1 - ry0), 8),
                    1
                );
            };

            const int32_t maskEyeW = static_cast<int32_t>(m_renderWidth / 4);
            const int32_t maskH = static_cast<int32_t>(m_renderHeight / 2);
            const int32_t padBlocks = 12;
            constexpr float kMaxFootPx = 3.15f; // covers footPx < 3.0 in ffr.comp with margin
            for (int eye = 0; eye < 2; ++eye) {
                const float shiftX = (eye == 0) ? ffrPush.centerShiftLeft[0] : ffrPush.centerShiftRight[0];
                const float shiftY = (eye == 0) ? ffrPush.centerShiftLeft[1] : ffrPush.centerShiftRight[1];
                float srcMinX = 0.0f, srcMaxX = 1.0f, srcMinY = 0.0f, srcMaxY = 1.0f;
                computeAxisRange(
                    ffrPush.centerSize[0], shiftX, ffrPush.edgeRatio[0], ffrPush.eyeSizeRatio[0],
                    ffrPush.targetResolution[0], ffrPush.optimizedResolution[0], kMaxFootPx, srcMinX, srcMaxX
                );
                computeAxisRange(
                    ffrPush.centerSize[1], shiftY, ffrPush.edgeRatio[1], ffrPush.eyeSizeRatio[1],
                    ffrPush.targetResolution[1], ffrPush.optimizedResolution[1], kMaxFootPx, srcMinY, srcMaxY
                );
                // Right-eye ffr eyeUV is horizontally mirrored relative to texture X.
                const float localMinX = (eye == 1) ? (1.0f - srcMaxX) : srcMinX;
                const float localMaxX = (eye == 1) ? (1.0f - srcMinX) : srcMaxX;

                const int32_t x0 = (std::max)(0, static_cast<int32_t>(std::floor(localMinX * maskEyeW)) - padBlocks);
                const int32_t x1 = (std::min)(maskEyeW, static_cast<int32_t>(std::ceil(localMaxX * maskEyeW)) + padBlocks);
                const int32_t y0 = (std::max)(0, static_cast<int32_t>(std::floor(srcMinY * maskH)) - padBlocks);
                const int32_t y1 = (std::min)(maskH, static_cast<int32_t>(std::ceil(srcMaxY * maskH)) + padBlocks);
                const uint32_t eyeBaseX = static_cast<uint32_t>(eye * maskEyeW);
                // 3 non-overlapping strips covering the exact "+" cross (taps.x < 3 || taps.y < 3).
                dispatchRect(eyeBaseX, 0, y0, maskEyeW, y1);
                dispatchRect(eyeBaseX, x0, 0, x1, y0);
                dispatchRect(eyeBaseX, x0, y1, x1, maskH);
            }
        } else {
            GrainMaskPush push{
                threshNorm,
                directSplit ? 1u : 0u,
                0u,
                0u,
                m_renderWidth / 2,
                m_renderHeight / 2
            };
            fn.cmdPushConstants(
                cmd, m_grainMaskPipe.layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(push), &push
            );
            fn.cmdDispatch(cmd, divUp(m_renderWidth / 2, 8), divUp(m_renderHeight / 2, 8), 1);

            VkImageMemoryBarrier2 fBarriers[2] = {
                makeReadBarrier(m_grainMaskImg),
                makeWriteBarrier(m_grainOutImg)
            };
            submitBarriers(fBarriers, 2);

            GrainFilterPush fPush{ threshNorm, m_enableHdr ? 1u : 0u, directSplit ? 1u : 0u };
            VkDescriptorImageInfo maskInfo{
                m_nearestClampSampler, m_grainMaskImg.sampleView, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL
            };
            VkDescriptorImageInfo sdrOut{
                VK_NULL_HANDLE,
                m_enableHdr ? m_dummyRgba8.storageView : m_grainOutImg.storageView,
                VK_IMAGE_LAYOUT_GENERAL
            };
            VkDescriptorImageInfo hdrOut{
                VK_NULL_HANDLE,
                m_enableHdr ? m_grainOutImg.storageView : m_dummyRgba16f.storageView,
                VK_IMAGE_LAYOUT_GENERAL
            };
            VkWriteDescriptorSet fWrites[5]{
                { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 0, 0, 1,
                  VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcLeftInfo, nullptr, nullptr },
                { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 1, 0, 1,
                  VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &maskInfo, nullptr, nullptr },
                { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 2, 0, 1,
                  VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &sdrOut, nullptr, nullptr },
                { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 3, 0, 1,
                  VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &hdrOut, nullptr, nullptr },
                { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 4, 0, 1,
                  VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcRightInfo, nullptr, nullptr },
            };
            fn.cmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_grainFilterPipe.pipeline);
            fn.cmdPushConstants(
                cmd, m_grainFilterPipe.layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(fPush), &fPush
            );
            fn.cmdPushDescriptorSetKHR(
                cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_grainFilterPipe.layout, 0, 5, fWrites
            );
            fn.cmdDispatch(cmd, divUp(m_renderWidth, 16), divUp(m_renderHeight, 16), 1);
            current = &m_grainOutImg;
            directSplit = false;
        }
    }

    if (UsesUnfusedColor()) {
        VkImageMemoryBarrier2 barriers[2] = {
            makeReadBarrier(*current),
            makeWriteBarrier(m_colorOutImg)
        };
        submitBarriers(barriers, 2);

        VkDescriptorImageInfo srcInfo{
            m_linearClampSampler, current->sampleView, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL
        };
        VkDescriptorImageInfo sdrOut{
            VK_NULL_HANDLE,
            m_enableHdr ? m_dummyRgba8.storageView : m_colorOutImg.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo hdrOut{
            VK_NULL_HANDLE,
            m_enableHdr ? m_colorOutImg.storageView : m_dummyRgba16f.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkWriteDescriptorSet writes[3]{
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 0, 0, 1,
              VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcInfo, nullptr, nullptr },
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 1, 0, 1,
              VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &sdrOut, nullptr, nullptr },
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 2, 0, 1,
              VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &hdrOut, nullptr, nullptr },
        };
        fn.cmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_colorCorrectionPipe.pipeline);
        fn.cmdPushConstants(
            cmd, m_colorCorrectionPipe.layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(colorPush), &colorPush
        );
        fn.cmdPushDescriptorSetKHR(
            cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_colorCorrectionPipe.layout, 0, 3, writes
        );
        fn.cmdDispatch(cmd, divUp(m_renderWidth, 16), divUp(m_renderHeight, 16), 1);
        current = &m_colorOutImg;
        directSplit = false;
    }

    if (fusedFfr) {
        VkImageMemoryBarrier2 barriers[3]{};
        uint32_t bCount = 0;
        if (!directSplit && current->layout != VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL) {
            barriers[bCount++] = makeReadBarrier(*current);
        }
        if (fuseGrainIntoFfr) {
            barriers[bCount++] = makeReadBarrier(m_grainMaskImg);
        }
        barriers[bCount++] = makeWriteBarrier(m_ffrOutImg);
        submitBarriers(barriers, bCount);

        ffrPush.srcIsSplit = directSplit ? 1u : 0u;
        ffrPush.applyGrain = fuseGrainIntoFfr ? 1u : 0u;
        ffrPush.grainThreshold = threshNorm;

        VkDescriptorImageInfo srcInfo{
            m_linearClampSampler,
            directSplit ? directLeftView : current->sampleView,
            directSplit ? directLayout : VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL
        };
        VkDescriptorImageInfo sdrOut{
            VK_NULL_HANDLE,
            m_enableHdr ? m_dummyRgba8.storageView : m_ffrOutImg.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo hdrOut{
            VK_NULL_HANDLE,
            m_enableHdr ? m_ffrOutImg.storageView : m_dummyRgba16f.storageView,
            VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo srcRightInfo{
            m_linearClampSampler,
            directSplit ? directRightView : m_dummyRgba8.sampleView,
            directSplit ? directLayout : VK_IMAGE_LAYOUT_GENERAL
        };
        VkDescriptorImageInfo maskInfo{
            m_nearestClampSampler,
            fuseGrainIntoFfr ? m_grainMaskImg.sampleView : m_dummyR8.sampleView,
            fuseGrainIntoFfr ? VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL : VK_IMAGE_LAYOUT_GENERAL
        };
        VkWriteDescriptorSet writes[5]{
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 0, 0, 1,
              VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcInfo, nullptr, nullptr },
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 1, 0, 1,
              VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &sdrOut, nullptr, nullptr },
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 2, 0, 1,
              VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &hdrOut, nullptr, nullptr },
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 3, 0, 1,
              VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcRightInfo, nullptr, nullptr },
            { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 4, 0, 1,
              VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &maskInfo, nullptr, nullptr },
        };
        fn.cmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_ffrPipe.pipeline);
        fn.cmdPushConstants(
            cmd, m_ffrPipe.layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(ffrPush), &ffrPush
        );
        fn.cmdPushDescriptorSetKHR(
            cmd, VK_PIPELINE_BIND_POINT_COMPUTE, m_ffrPipe.layout, 0, 5, writes
        );
        fn.cmdDispatch(cmd, divUp(m_encodedWidth, 8), divUp(m_encodedHeight, 8), 1);
        current = &m_ffrOutImg;
    }

    // Leave final output image in SHADER_READ_ONLY_OPTIMAL for rgb_to_yuv.comp and PyroWave.
    TransitionImage(
        cmd, current->image, current->layout, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_2_TRANSFER_BIT,
        VK_ACCESS_2_SHADER_SAMPLED_READ_BIT | VK_ACCESS_2_TRANSFER_READ_BIT
    );
    current->layout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
}

bool VkFrameRenderer::ConvertToYuv(
    const VkYuvImageResource& dstYuv,
    int srcOffsetX,
    const VkInsetDisc& insetDisc,
    uint64_t waitRenderValue,
    VkSemaphore signalSem,
    uint64_t signalValue,
    VkSemaphore waitBinarySem
) {
    if (!m_initialized || dstYuv.image == VK_NULL_HANDLE) {
        return false;
    }

    std::lock_guard<std::mutex> recordLock(m_recordMutex);
    const uint32_t slot = m_cmdCursor;
    m_cmdCursor = (m_cmdCursor + 1) % kCmdRingSize;
    if (m_cmdValues[slot] > 0) {
        WaitTimeline(m_cmdValues[slot]);
    }

    const auto& fn = m_ctx->Fn();
    VkCommandBuffer cmd = m_cmdBufs[slot];
    fn.resetCommandBuffer(cmd, 0);
    VkCommandBufferBeginInfo bi{};
    bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
    bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    fn.beginCommandBuffer(cmd, &bi);

    // Transition multi-planar YUV target into GENERAL for direct plane writes.
    // srcStageMask must match (or follow) the COMPUTE_SHADER_BIT semaphore wait stage so the
    // layout transition is ordered after any prior VCN read via waitBinarySem.
    TransitionImage(
        cmd,
        dstYuv.image,
        VK_IMAGE_LAYOUT_UNDEFINED,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
        0,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
        VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        VK_IMAGE_ASPECT_COLOR_BIT
    );

    VkDescriptorImageInfo srcInfo{ m_linearClampSampler, m_outputUnormSampleView, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL };
    VkDescriptorImageInfo y8Info{ VK_NULL_HANDLE, dstYuv.tenBit ? m_dummyR8.storageView : dstYuv.yStorageView, VK_IMAGE_LAYOUT_GENERAL };
    VkDescriptorImageInfo uv8Info{ VK_NULL_HANDLE, dstYuv.tenBit ? m_dummyRg8.storageView : dstYuv.uvStorageView, VK_IMAGE_LAYOUT_GENERAL };
    VkDescriptorImageInfo y16Info{ VK_NULL_HANDLE, dstYuv.tenBit ? dstYuv.yStorageView : m_dummyR16.storageView, VK_IMAGE_LAYOUT_GENERAL };
    VkDescriptorImageInfo uv16Info{ VK_NULL_HANDLE, dstYuv.tenBit ? dstYuv.uvStorageView : m_dummyRg16.storageView, VK_IMAGE_LAYOUT_GENERAL };

    VkDescriptorBufferInfo lumaStatsInfo{ m_lumaStatsBuf.buffer, 0, 256 * sizeof(uint32_t) };
    VkWriteDescriptorSet writes[6]{
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 0, 0, 1, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &srcInfo, nullptr, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 1, 0, 1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &y8Info, nullptr, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 2, 0, 1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &uv8Info, nullptr, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 3, 0, 1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &y16Info, nullptr, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 4, 0, 1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &uv16Info, nullptr, nullptr },
        { VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, VK_NULL_HANDLE, 5, 0, 1, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, nullptr, &lumaStatsInfo, nullptr },
    };

    const bool isFirstEye = (waitRenderValue == 0 || waitRenderValue != m_yuvToeState.lastYuvRenderValue);
    bool measureLuma = false;
    if (isFirstEye) {
        m_yuvToeState.lastYuvRenderValue = waitRenderValue;
        float toeStrength = 0.0f;
        bool toeAdaptive = false;
        GetTransportToeConfig(&toeStrength, &toeAdaptive);
        if (m_enableHdr || !std::isfinite(toeStrength) || toeStrength <= 1e-4f) {
            m_yuvToeState.activeFrameToeK = 0.0f;
        } else if (toeAdaptive) {
            measureLuma = true;
            if (m_lumaStatsBuf.mapped) {
                const auto* samples = static_cast<const uint32_t*>(m_lumaStatsBuf.mapped);
                uint32_t sum = 0;
                uint32_t count = 0;
                for (uint32_t i = 0; i < 256; ++i) {
                    const uint32_t v = samples[i];
                    if ((v & 0x40000000u) != 0u) {
                        sum += (v & 0x3FFu);
                        ++count;
                    }
                }
                if (count > 0) {
                    const float avgLuma = std::clamp(
                        static_cast<float>(sum) / (1023.0f * static_cast<float>(count)),
                        0.0f,
                        1.0f
                    );
                    m_yuvToeState.smoothedLuma = 0.90f * m_yuvToeState.smoothedLuma + 0.10f * avgLuma;
                }
            }
            // Full toe strength in dark scenes (<= 0.15 avg sRGB luma), smoothly relaxing to 0 in
            // bright scenes (>= 0.45 avg sRGB luma).
            const float t = std::clamp((0.45f - m_yuvToeState.smoothedLuma) / (0.45f - 0.15f), 0.0f, 1.0f);
            const float smooth = t * t * (3.0f - 2.0f * t);
            m_yuvToeState.activeFrameToeK = std::clamp(toeStrength * smooth, 0.0f, 1.0f);
        } else {
            m_yuvToeState.activeFrameToeK = std::clamp(toeStrength, 0.0f, 1.0f);
        }
        uint64_t renderedTs = 0;
        {
            std::lock_guard<std::mutex> lock(m_renderedMutex);
            if (m_renderedMeta) {
                renderedTs = m_renderedMeta->timestampNs;
            }
        }
        if (renderedTs != 0) {
            ReportEncoderTransportToe(renderedTs, m_yuvToeState.activeFrameToeK);
        }
    }

    const bool hasToeOrMeasure = (!m_enableHdr) && (m_yuvToeState.activeFrameToeK > 1e-4f || measureLuma);
    const auto& yuvPipe = GetOrCreateRgbToYuvPipeline(dstYuv.tenBit, hasToeOrMeasure);
    fn.cmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, yuvPipe.pipeline);
    fn.cmdPushDescriptorSetKHR(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, yuvPipe.layout, 0, 6, writes);

    const float rawEncGamma = static_cast<float>(Settings_Instance()->m_encodingGamma);
    RgbToYuvPush push{};
    push.tenBit = dstYuv.tenBit ? 1u : 0u;
    push.hdr = m_enableHdr ? 1u : 0u;
    push.srcOffsetX = srcOffsetX;
    push.dstWidth = static_cast<int32_t>(dstYuv.width);
    push.dstHeight = static_cast<int32_t>(dstYuv.height);
    push.encodingGamma = (std::isfinite(rawEncGamma) && rawEncGamma >= 0.05f) ? rawEncGamma : 1.0f;
    push.transportToeK = m_yuvToeState.activeFrameToeK;
    push.measureLuma = measureLuma ? 1u : 0u;
    push.insetDisc[0] = insetDisc.centerX;
    push.insetDisc[1] = insetDisc.centerY;
    push.insetDisc[2] = insetDisc.radiusSq;
    push.insetDisc[3] = 0.0f;

    fn.cmdPushConstants(cmd, yuvPipe.layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(push), &push);
    fn.cmdDispatch(cmd, divUp(dstYuv.width, 16), divUp(dstYuv.height, 16), 1);

    // Make compute writes available for VCN via the signaled semaphore without stalling
    // subsequent disjoint compute dispatches (e.g. right-eye ConvertToYuv) on Q0.
    TransitionImage(
        cmd,
        dstYuv.image,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
        VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        VK_PIPELINE_STAGE_2_BOTTOM_OF_PIPE_BIT,
        0,
        VK_IMAGE_ASPECT_COLOR_BIT
    );

    fn.endCommandBuffer(cmd);

    VkSemaphoreSubmitInfo waitInfos[2]{};
    uint32_t waitCount = 0;
    if (waitRenderValue > 0) {
        waitInfos[waitCount].sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
        waitInfos[waitCount].semaphore = m_renderTimeline;
        waitInfos[waitCount].value = waitRenderValue;
        waitInfos[waitCount].stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        ++waitCount;
    }
    if (waitBinarySem != VK_NULL_HANDLE) {
        waitInfos[waitCount].sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
        waitInfos[waitCount].semaphore = waitBinarySem;
        waitInfos[waitCount].value = 0;
        waitInfos[waitCount].stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        ++waitCount;
    }

    const uint64_t nextVal = m_timelineValue + 1;
    VkSemaphoreSubmitInfo sigInfos[2]{};
    sigInfos[0].sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
    sigInfos[0].semaphore = m_renderTimeline;
    sigInfos[0].value = nextVal;
    sigInfos[0].stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
    uint32_t sigCount = 1;
    if (signalSem != VK_NULL_HANDLE) {
        sigInfos[1].sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
        sigInfos[1].semaphore = signalSem;
        sigInfos[1].value = signalValue;
        sigInfos[1].stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        sigCount = 2;
    }

    VkCommandBufferSubmitInfo cbsi{ VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO, nullptr, cmd, 0 };
    VkSubmitInfo2 si{};
    si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2;
    si.waitSemaphoreInfoCount = waitCount;
    si.pWaitSemaphoreInfos = waitCount ? waitInfos : nullptr;
    si.commandBufferInfoCount = 1;
    si.pCommandBufferInfos = &cbsi;
    si.signalSemaphoreInfoCount = sigCount;
    si.pSignalSemaphoreInfos = sigInfos;

    VkResult vr;
    {
        std::lock_guard<std::mutex> lock(m_ctx->QueueMutex());
        vr = fn.queueSubmit2(m_ctx->RenderComputeQueue(), 1, &si, VK_NULL_HANDLE);
    }
    if (vr != VK_SUCCESS) {
        Error("VkFrameRenderer::ConvertToYuv queueSubmit2 failed (%d)\n", (int)vr);
        return false;
    }
    m_timelineValue = nextVal;
    m_cmdValues[slot] = nextVal;
    return true;
}

void VkFrameRenderer::GetEncodingResolution(uint32_t* width, uint32_t* height) const {
    *width = m_encodedWidth;
    *height = m_encodedHeight;
}

bool VkFrameRenderer::GetFoveationCenterShifts(uint64_t targetTimestampNs, float shifts[2][2]) const {
    std::lock_guard<std::mutex> lock(m_renderedMutex);
    if (!HasFfe() || !m_renderedMeta || m_renderedMeta->timestampNs != targetTimestampNs) {
        return false;
    }
    for (int eye = 0; eye < 2; ++eye) {
        shifts[eye][0] = m_renderedMeta->shifts[eye][0];
        shifts[eye][1] = m_renderedMeta->shifts[eye][1];
    }
    return true;
}

#ifdef _WIN32
uint32_t VkFrameRenderer::InputColorAdjust(DXGI_FORMAT format, bool enableHdr) {
    // Match FrameRender::GetInputView() / VkContext::DxgiToVkFormats(): TYPELESS 8-bit color
    // targets are sampled through an sRGB view, so hardware already decodes sRGB -> linear.
    const bool isSrgb = (format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        || format == DXGI_FORMAT_R8G8B8A8_TYPELESS
        || format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        || format == DXGI_FORMAT_B8G8R8A8_TYPELESS
        || format == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB
        || format == DXGI_FORMAT_B8G8R8X8_TYPELESS);
    uint32_t adjust = 0;
    const auto* settings = Settings_Instance();
    if (enableHdr) {
        if (isSrgb) {
            adjust = 1;
        }
        if (settings->m_forceHdrSrgbCorrection) {
            adjust = 1;
        }
        if (settings->m_clampHdrExtendedRange) {
            adjust |= 0x10;
        }
    } else {
        if (!isSrgb) {
            adjust = 2;
            if (settings->m_forceHdrSrgbCorrection) {
                adjust = 0;
            }
        }
        if (settings->m_clampHdrExtendedRange) {
            adjust |= 0x10;
        }
    }
    return adjust;
}
#endif

} // namespace balvr::vk

