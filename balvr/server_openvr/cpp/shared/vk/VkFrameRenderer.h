#pragma once

#include "VkContext.h"
#include "balvr_server/openvr_driver_wrap.h"

#include <array>
#include <atomic>
#include <cstdint>
#include <memory>
#include <mutex>
#include <optional>
#include <unordered_map>
#include <variant>
#include <vector>

struct FfiVrPcOverlayMask;

namespace balvr::vk {

struct VkStereoLayer {
    VkImageView leftView = VK_NULL_HANDLE;
    VkImageView rightView = VK_NULL_HANDLE;
    VkImage leftImage = VK_NULL_HANDLE;
    VkImage rightImage = VK_NULL_HANDLE;
    uint32_t leftWidth = 0;
    uint32_t leftHeight = 0;
    uint32_t rightWidth = 0;
    uint32_t rightHeight = 0;
    // Current layout of the imported external images (UNDEFINED if freshly written externally).
    VkImageLayout leftLayout = VK_IMAGE_LAYOUT_GENERAL;
    VkImageLayout rightLayout = VK_IMAGE_LAYOUT_GENERAL;
    vr::VRTextureBounds_t bounds[2]{};
    vr::HmdMatrix34_t pose{};
    uint32_t inputColorAdjust = 0;
};

struct VkQuadLayer {
    VkImageView view = VK_NULL_HANDLE;
    VkImage image = VK_NULL_HANDLE;
    VkImageLayout layout = VK_IMAGE_LAYOUT_GENERAL;
    vr::VRTextureBounds_t bounds{};
    float position[3]{};
    float orientation[4]{};
    float size[2]{};
    uint8_t eyeVisibility = 0;
    bool blendAlpha = false;
    bool premultipliedAlpha = false;
    uint32_t inputColorAdjust = 0;
};

struct VkEyeView {
    float position[3]{};
    float orientation[4]{};
    float fov[4]{}; // left, right, up, down (radians)
};

struct VkInsetDisc {
    float centerX = 0.0f;
    float centerY = 0.0f;
    float radiusSq = 0.0f; // 0 disables exclusion
};

struct VkSemaphoreWait {
    VkSemaphore semaphore = VK_NULL_HANDLE;
    uint64_t value = 0; // 0 for binary semaphore, >0 for timeline semaphore
};

struct VkSemaphoreSignal {
    VkSemaphore semaphore = VK_NULL_HANDLE;
    uint64_t value = 0; // 0 for binary semaphore, >0 for timeline semaphore
};

// Cross-platform Vulkan Compute renderer replacing D3D11 FrameRender + FFR + Grain + Color +
// RgbToNv12. Runs entirely on VkContext's REALTIME/HIGH Async Compute queue so BALVR's pre-encode
// shaders bypass the game's 3D graphics queue.
class VkFrameRenderer {
public:
    explicit VkFrameRenderer(std::shared_ptr<VkContext> ctx);
    ~VkFrameRenderer();

    VkFrameRenderer(const VkFrameRenderer&) = delete;
    VkFrameRenderer& operator=(const VkFrameRenderer&) = delete;

    // Allocates images and pipelines from current Settings_Instance().
    bool Startup(bool exportOutputForD3D11 = false);
    void Reset();

    void SetViewParams(
        vr::HmdRect2_t projLeft,
        vr::HmdMatrix34_t eyeToHeadLeft,
        vr::HmdRect2_t projRight,
        vr::HmdMatrix34_t eyeToHeadRight
    );

    // Executes composite -> grain -> color correction -> FFR on the async compute queue.
    // Returns the timeline value signaled on RenderTimeline() when the composed/FFR output image
    // is ready for PyroWave / YUV conversion / D3D11 bridge. Returns 0 on failure.
    uint64_t RenderFrame(
        const VkStereoLayer* layers,
        uint32_t layerCount,
        uint64_t targetTimestampNs,
        const VkQuadLayer* quads = nullptr,
        uint32_t quadCount = 0,
        const VkEyeView* eyeViews = nullptr,
        const VkSemaphoreWait* waits = nullptr,
        uint32_t waitCount = 0,
        const VkSemaphoreSignal* extraSignals = nullptr,
        uint32_t extraSignalCount = 0
    );

    // Single full-frame picture pass (desktop streaming).
    uint64_t RenderPicture(
        VkImage srcImage,
        VkImageView srcView,
        uint32_t inputColorAdjust,
        uint64_t targetTimestampNs,
        const VkSemaphoreWait* waits = nullptr,
        uint32_t waitCount = 0,
        const VkSemaphoreSignal* extraSignals = nullptr,
        uint32_t extraSignalCount = 0
    );

    // Re-composites fresh PC-composited VR overlay panels + fresh eye-tracked FFR onto the last
    // clean VR game scene (`m_baseVrSceneImg`) independently of the game's render framerate.
    // Returns the new RenderTimeline() value, or 0 if unavailable / no active PC panels.
    uint64_t RecompositePcOverlayFrame(uint64_t targetTimestampNs);
    bool HasBaseVrScene() const {
        return m_pcOverlay.hasBaseSceneFast.load(std::memory_order_acquire);
    }

    // Converts a slice of the rendered output image (offsetX, dst.width x dst.height) directly
    // into a multi-planar NV12 or P010 VkImage on the async compute queue.
    // Waits on `waitRenderValue` on RenderTimeline() (plus optional `waitBinarySem`) and signals
    // `signalSem` (binary or timeline).
    bool ConvertToYuv(
        const VkYuvImageResource& dstYuv,
        int srcOffsetX,
        const VkInsetDisc& insetDisc,
        uint64_t waitRenderValue,
        VkSemaphore signalSem = VK_NULL_HANDLE,
        uint64_t signalValue = 0,
        VkSemaphore waitBinarySem = VK_NULL_HANDLE
    );

    // Waits on CPU until `timelineValue` completes on RenderTimeline().
    bool WaitTimeline(uint64_t timelineValue, uint64_t timeoutNs = 2'000'000'000ULL) const;

    void GetEncodingResolution(uint32_t* width, uint32_t* height) const;
    bool GetFoveationCenterShifts(uint64_t targetTimestampNs, float shifts[2][2]) const;

    // Final RGBA output image (after grain, color correction, and FFR).
    // Note: in SDR, `storageView` is R8G8B8A8_UNORM (gamma-encoded bytes, suitable for PyroWave
    // and rgb_to_yuv.comp) while `sampleView` is R8G8B8A8_SRGB (linear light).
    const VkImageResource& OutputImage() const { return *m_outputImg; }
    VkImageView OutputUnormView() const { return m_outputUnormSampleView; }
    VkSemaphore RenderTimeline() const { return m_renderTimeline; }
    uint64_t LastRenderTimelineValue() const { return m_timelineValue; }
    bool IsHdr() const { return m_enableHdr; }

    // Helper matching FrameRender::InputColorAdjust() for Windows DXGI formats.
#ifdef _WIN32
    static uint32_t InputColorAdjust(DXGI_FORMAT format, bool enableHdr);
#endif

private:
    struct ComputePipeline {
        VkDescriptorSetLayout dsl = VK_NULL_HANDLE;
        VkPipelineLayout layout = VK_NULL_HANDLE;
        VkPipeline pipeline = VK_NULL_HANDLE;
    };

    void CreatePipelines();
    void DestroyPipelines();
    ComputePipeline BuildPipeline(
        const uint32_t* spvWords,
        size_t spvBytes,
        const std::vector<VkDescriptorSetLayoutBinding>& bindings,
        uint32_t pushConstantBytes,
        const std::vector<uint32_t>& specVals = {}
    );
    const ComputePipeline& GetOrCreateRgbToYuvPipeline(bool tenBit, bool hasToeOrMeasure);

    void TransitionImage(
        VkCommandBuffer cmd,
        VkImage image,
        VkImageLayout oldLayout,
        VkImageLayout newLayout,
        VkPipelineStageFlags2 srcStage,
        VkAccessFlags2 srcAccess,
        VkPipelineStageFlags2 dstStage,
        VkAccessFlags2 dstAccess,
        VkImageAspectFlags aspect = VK_IMAGE_ASPECT_COLOR_BIT
    ) const;

    void RecordPostPasses(
        VkCommandBuffer cmd,
        uint64_t targetTimestampNs,
        VkImageView directLeftView = VK_NULL_HANDLE,
        VkImageView directRightView = VK_NULL_HANDLE,
        VkImageLayout directLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL
    );
#ifdef _WIN32
    void SyncAndEvictOverlayCache(
        const FfiVrPcOverlayMask& pcOverlayMask, uint32_t pcOverlayCount
    );
    void RecordPcOverlayPasses(
        VkCommandBuffer cmd,
        const FfiVrPcOverlayMask& pcOverlayMask,
        uint32_t pcOverlayCount,
        uint64_t targetTimestampNs
    );
#endif

    // Explicit post-processing topology built once in Startup() so image allocations,
    // pipeline creation, and dispatch order share a single source of truth.
    struct PassthroughOutput {};
    struct UnfusedChain {
        bool grain = false;
        bool colorCorrection = false;
    };
    struct FusedFfrOutput {
        bool grain = false;
        bool colorCorrection = false;
    };
    using PostProcessTopology = std::variant<PassthroughOutput, UnfusedChain, FusedFfrOutput>;

    bool HasFfe() const { return std::holds_alternative<FusedFfrOutput>(m_postTopology); }
    bool HasGrain() const {
        if (const auto* u = std::get_if<UnfusedChain>(&m_postTopology)) {
            return u->grain;
        }
        if (const auto* f = std::get_if<FusedFfrOutput>(&m_postTopology)) {
            return f->grain;
        }
        return false;
    }
    bool HasColorCorrection() const {
        if (const auto* u = std::get_if<UnfusedChain>(&m_postTopology)) {
            return u->colorCorrection;
        }
        if (const auto* f = std::get_if<FusedFfrOutput>(&m_postTopology)) {
            return f->colorCorrection;
        }
        return false;
    }
    bool UsesUnfusedGrain() const {
        const auto* u = std::get_if<UnfusedChain>(&m_postTopology);
        return u && u->grain;
    }
    bool UsesUnfusedColor() const {
        const auto* u = std::get_if<UnfusedChain>(&m_postTopology);
        return u && u->colorCorrection;
    }

    enum class RendererState : uint8_t { Uninitialized, Ready };

    static VkImageMemoryBarrier2 MakeImageBarrier(
        VkImageResource& img,
        VkImageLayout newLayout,
        VkPipelineStageFlags2 srcStage,
        VkAccessFlags2 srcAccess,
        VkPipelineStageFlags2 dstStage,
        VkAccessFlags2 dstAccess
    ) {
        const VkImageLayout oldLayout = img.layout;
        img.layout = newLayout;
        return VkImageMemoryBarrier2{
            VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
            nullptr,
            srcStage,
            srcAccess,
            dstStage,
            dstAccess,
            oldLayout,
            newLayout,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED,
            img.image,
            { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
        };
    }

    void ResetLocked();

    std::shared_ptr<VkContext> m_ctx;
    RendererState m_state = RendererState::Uninitialized;
    bool m_enableHdr = false;
    PostProcessTopology m_postTopology = PassthroughOutput{};
    float m_grainThreshold = 0.0f;
    uint32_t m_renderWidth = 0;
    uint32_t m_renderHeight = 0;
    uint32_t m_encodedWidth = 0;
    uint32_t m_encodedHeight = 0;

    vr::HmdRect2_t m_viewProj[2]{};
    vr::HmdMatrix34_t m_eyeToHead[2]{};

    std::mutex m_recordMutex;
    static constexpr uint32_t kCmdRingSize = 8;
    struct AcquiredCmd {
        uint32_t slot = 0;
        VkCommandBuffer cmd = VK_NULL_HANDLE;
    };
    struct CmdRing {
        VkCommandPool pool = VK_NULL_HANDLE;
        VkCommandBuffer bufs[kCmdRingSize]{};
        uint64_t values[kCmdRingSize]{};
        uint32_t cursor = 0;
    };
    CmdRing m_cmdRing{};
    // Caller must hold m_recordMutex. Waits on the ring slot's prior timeline value, resets, and begins it.
    AcquiredCmd AcquireCmdBuffer();
    void CommitCmdBuffer(uint32_t slot, uint64_t timelineVal);

    VkSemaphore m_renderTimeline = VK_NULL_HANDLE;
    uint64_t m_timelineValue = 0;

    VkSampler m_linearClampSampler = VK_NULL_HANDLE;
    VkSampler m_nearestClampSampler = VK_NULL_HANDLE;

    // 1x1 dummy images to bind unused SDR/HDR or 8-bit/16-bit shader descriptors cleanly.
    VkImageResource m_dummyRgba8{};
    VkImageResource m_dummyRgba16f{};
    VkImageResource m_dummyR8{};
    VkImageResource m_dummyRg8{};
    VkImageResource m_dummyR16{};
    VkImageResource m_dummyRg16{};
    VkImageResource m_dummyR32f{};

    // Ring of CompositeParams UBO slots (enough for multi-layer + quads across kCmdRingSize).
    static constexpr uint32_t kMaxCompositeSlots = 64;
    VkDeviceSize m_compositeUboStride = 512;
    VkBufferResource m_compositeUbo{};
    uint32_t m_compositeUboCursor = 0;
    VkBufferResource m_lumaStatsBuf{};
    struct YuvToeSessionState {
        uint64_t lastYuvRenderValue = 0;
        float smoothedLuma = 0.25f;
        float activeFrameToeK = 0.0f;
    };
    YuvToeSessionState m_yuvToeState{};

    // Working images.
    VkImageResource m_composedImg{};
    VkImageResource m_grainMaskImg{};
    VkImageResource m_grainOutImg{};
    VkImageResource m_colorOutImg{};
    VkImageResource m_ffrOutImg{};

    VkImageResource* m_outputImg = nullptr;
    // UNORM sampled view of m_outputImg (gamma-encoded for SDR, FP16 for HDR) for rgb_to_yuv.
    VkImageView m_outputUnormSampleView = VK_NULL_HANDLE;

    ComputePipeline m_compositePipe{};
    ComputePipeline m_grainMaskPipe{};
    ComputePipeline m_grainFilterPipe{};
    ComputePipeline m_colorCorrectionPipe{};
    ComputePipeline m_ffrPipe{};
    // Specialized by [tenBit][hasToeOrMeasure]; default [use10bit][0] is pre-built at startup.
    ComputePipeline m_rgbToYuvPipes[2][2]{};

    struct RenderedFrameMeta {
        uint64_t timestampNs = 0;
        float shifts[2][2]{};
    };
    mutable std::mutex m_renderedMutex;
    std::optional<RenderedFrameMeta> m_renderedMeta;

    // PC-composited VR overlay state, all mutated and validated under `m_recordMutex`.
    enum class BaseSceneState : uint8_t { Empty, Valid };
#ifdef _WIN32
    struct ImportedPcOverlayTex {
        VkImageResource img{};
        uint32_t width = 0;
        uint32_t height = 0;
        uint32_t dxgiFormat = 0;
    };
#endif
    struct PcOverlayState {
        // Lazily allocated R32_SFLOAT per-pixel depth buffer for PC-composited VR overlay quads.
        VkImageResource depthImg{};
        // Lazily allocated snapshot of the clean pre-panel VR game scene for independent 90 Hz
        // PC overlay re-compositing when the VR game drops below display refresh rate.
        VkImageResource baseVrSceneImg{};
        BaseSceneState baseSceneState = BaseSceneState::Empty;
        // Lock-free hint for early-out; RecompositePcOverlayFrame re-checks baseSceneState under
        // m_recordMutex before touching baseVrSceneImg.
        std::atomic<bool> hasBaseSceneFast{ false };
#ifdef _WIN32
        std::unordered_map<uint64_t, ImportedPcOverlayTex> cache;
        std::optional<uint64_t> lastFailedHandle;
#endif
        void ClearBaseScene() {
            baseSceneState = BaseSceneState::Empty;
            hasBaseSceneFast.store(false, std::memory_order_release);
        }
        void MarkBaseSceneValid() {
            baseSceneState = BaseSceneState::Valid;
            hasBaseSceneFast.store(true, std::memory_order_release);
        }
    };
    PcOverlayState m_pcOverlay{};
};

} // namespace balvr::vk
