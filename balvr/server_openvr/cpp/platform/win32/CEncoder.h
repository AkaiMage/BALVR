#pragma once
#include "shared/d3drender.h"

#include "shared/threadtools.h"

#include "FrameRender.h"
#include "VideoEncoder.h"
#include "VideoEncoderAMF.h"
#include "VideoEncoderNVENC.h"
#include "VideoEncoderVPL.h"
#include "VideoEncoderPyrowave.h"
#include "shared/vk/VkContext.h"
#include "shared/vk/VkFrameRenderer.h"
#include "balvr_server/Utils.h"
#include <d3d11.h>
#include <d3d11_1.h>
#include <d3d11_4.h>
#include <map>
#include <unordered_map>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <mutex>
#include <optional>
#include <shared_mutex>
#include <variant>
#include <wincodec.h>
#include <wincodecsdk.h>
#include <wrl.h>
#ifdef BALVR_GPL
#include "VideoEncoderSW.h"
#endif
#include "balvr_server/IDRScheduler.h"

using Microsoft::WRL::ComPtr;

// Starts the first encoder that works for one picture of width x height: PyroWave when that is
// the codec, else AMF, NVENC, then VPL (and the software encoder in GPL builds). Throws if none
// starts.
std::shared_ptr<VideoEncoder> CreatePictureEncoder(
    std::shared_ptr<CD3DRender> d3dRender, uint32_t width, uint32_t height, EncodedPicture picture
);

// Direct Vulkan external fence synchronization descriptors for OpenXR zero-bridge submission.
// When passed to CopyToStaging, CEncoder skips D3D11 TouchD3DTextureForSync + m_d3dToVkFence
// and synchronizes directly on the Vulkan Async Compute queue via imported timeline semaphores.
struct DirectVulkanFenceSync {
    HANDLE fenceNtHandle = nullptr;
    uint64_t waitValue = 0;
    uint64_t signalValue = 0;
};

struct DirectVulkanSync {
    // Unique shared D3D11.4 / D3D12 fences waited/signaled directly via Vulkan timeline semaphores.
    const DirectVulkanFenceSync* fences = nullptr;
    uint32_t fenceCount = 0;
};

//----------------------------------------------------------------------------
// Blocks on reading backbuffer from gpu, so WaitForPresent can return
// as soon as we know rendering made it this frame.  This step of the pipeline
// should run about 3ms per frame.
//----------------------------------------------------------------------------
class CEncoder : public CThread {
public:
    CEncoder();
    ~CEncoder();

    void Initialize(std::shared_ptr<CD3DRender> d3dRender);

    // Replaces the video encoder so it is built from the current Settings_Instance(). Returns
    // false and keeps the current encoder if the encoder thread does not go idle in time. If the
    // new encoder cannot be created, frames are skipped until the next successful call.
    // `resetFrameRender` rebuilds the composition target before the encoder. The encoder reads
    // that target's resolution when it is created.
    bool RecreateVideoEncoder(std::shared_ptr<CD3DRender> d3dRender, bool resetFrameRender = false);

    void SetViewParams(
        vr::HmdRect2_t projLeft,
        vr::HmdMatrix34_t eyeToHeadLeft,
        vr::HmdRect2_t projRight,
        vr::HmdMatrix34_t eyeToHeadRight
    );

    bool CopyToStaging(
        ID3D11Texture2D* pTexture[][2],
        vr::VRTextureBounds_t bounds[][2],
        vr::HmdMatrix34_t poses[],
        int layerCount,
        bool recentering,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        const std::string& message,
        const std::string& debugText,
        const FrameQuadOverlay* quads = nullptr,
        int quadCount = 0,
        const FrameEyeView* eyeViews = nullptr,
        const uint32_t textureSlices[][2] = nullptr,
        const DirectVulkanSync* directSync = nullptr
    );

    bool IsVulkanPipeline() const {
        return std::holds_alternative<VkPyrowavePipeline>(m_pipeline)
            || std::holds_alternative<VkAmfSinglePipeline>(m_pipeline)
            || std::holds_alternative<VkAmfPerEyePipeline>(m_pipeline);
    }
    bool SupportsDirectVulkanFence() const { return IsVulkanPipeline() && m_vk.has_value(); }

    virtual void Run();

    virtual void Stop();

    void NewFrameReady();

    void WaitForEncode();
    // False when the encoder has not released the context before timeoutMs.
    // The caller must not composite or call NewFrameReady in that case.
    bool WaitForEncodeTimed(uint32_t timeoutMs);
    // Encoder thread still owns the immediate context. Do not start another composite.
    bool TryWaitForEncode();
    void SignalEncodeFinished();

    // Scoped producer lease: acquires the frame slot (Idle -> Compositing) and automatically
    // returns it to Idle via SignalEncodeFinished() on early exit unless Publish() is called.
    class CompositeLease {
    public:
        CompositeLease() = default;
        CompositeLease(CEncoder* encoder, uint32_t timeoutMs)
            : m_encoder(encoder)
            , m_acquired(encoder && encoder->WaitForEncodeTimed(timeoutMs)) { }
        ~CompositeLease() {
            if (m_acquired && m_encoder) {
                m_encoder->SignalEncodeFinished();
            }
        }
        CompositeLease(const CompositeLease&) = delete;
        CompositeLease& operator=(const CompositeLease&) = delete;
        bool Acquired() const { return m_acquired; }
        void Publish() {
            if (m_acquired && m_encoder) {
                m_acquired = false;
                m_encoder->NewFrameReady();
            }
        }
        void Release() {
            if (m_acquired && m_encoder) {
                m_acquired = false;
                m_encoder->SignalEncodeFinished();
            }
        }

    private:
        CEncoder* m_encoder = nullptr;
        bool m_acquired = false;
    };

    void OnStreamStart();

    void InsertIDR();

    // Drops any cached FrameRender / Vulkan shader view referencing `texture`.
    void EvictInputView(ID3D11Texture2D* texture);
    // Drops a cached imported Vulkan timeline semaphore for a released OpenXR D3D12 fence.
    void EvictExternalFence(HANDLE fenceNtHandle);

    // Associates an already-opened Win32 NT shared texture handle (e.g. from OpenXR
    // OpenSharedResource1) so Vulkan can import the texture zero-copy without calling
    // IDXGIResource1::CreateSharedHandle on it.
    void RegisterExternalNtHandle(ID3D11Texture2D* texture, HANDLE ntHandle);

    bool IsUsingVulkanPipeline() const { return IsVulkanPipeline(); }

    // Number of video encoders that consume GetDynamicEncoderParams() per frame (2 for per-eye
    // AMF, 1 otherwise).
    uint32_t ActiveEncoderCount() const {
        return (std::holds_alternative<VkAmfPerEyePipeline>(m_pipeline)
                || std::holds_alternative<D3d11AmfPerEyePipeline>(m_pipeline))
            ? 2u
            : 1u;
    }

private:
    struct ImportedVkTexture {
        balvr::vk::VkImageResource resource{};
        DXGI_FORMAT dxgiFormat = DXGI_FORMAT_UNKNOWN;
    };
    struct FramePayload {
        uint64_t presentationTime = 0;
        uint64_t targetTimestampNs = 0;
        uint64_t renderTimelineVal = 0;
        uint64_t pipelineEpoch = 0;
    };
    struct PendingVkFrame {
        std::chrono::steady_clock::time_point queuedAt{};
        uint64_t presentationTime = 0;
        uint64_t targetTimestampNs = 0;
        std::vector<balvr::vk::VkStereoLayer> layers;
        std::vector<balvr::vk::VkQuadLayer> quads;
        balvr::vk::VkEyeView eyeViews[2]{};
        bool hasEyeViews = false;
        std::vector<balvr::vk::VkSemaphoreWait> waits;
        std::vector<balvr::vk::VkSemaphoreSignal> signals;
    };
    struct SlotIdle {};
    struct SlotCompositing {
        std::variant<std::monostate, FramePayload, PendingVkFrame> staged;
    };
    struct SlotReadyImmediate {
        FramePayload payload;
    };
    struct SlotPendingVkFence {
        PendingVkFrame pending;
    };
    struct SlotEncodingReal {};
    struct SlotEncodingSyntheticWithPending {
        // Pending deferred game frame held while Run() encodes a synthetic PC-overlay recomposite.
        // DiscardPendingVkFrame() may clear this optional without releasing the slot to Idle until
        // ReleaseFrameSlot() runs at the end of the synthetic encode.
        std::optional<PendingVkFrame> pending;
    };
    struct SlotStopping {};
    using FrameSlot = std::variant<
        SlotIdle,
        SlotCompositing,
        SlotReadyImmediate,
        SlotPendingVkFence,
        SlotEncodingReal,
        SlotEncodingSyntheticWithPending,
        SlotStopping>;
    struct VkPyrowavePipeline {
        std::shared_ptr<VideoEncoderPyrowave> encoder;
    };
    struct VkAmfSinglePipeline {
        std::shared_ptr<VideoEncoderAMF> encoder;
    };
    struct VkAmfPerEyePipeline {
        std::shared_ptr<VideoEncoderAMF> left;
        std::shared_ptr<VideoEncoderAMF> right;
        std::shared_ptr<VideoEncoderPyrowave> inset;
        int insetSize = 0;
    };
    struct D3d11AmfPerEyePipeline {
        std::shared_ptr<VideoEncoderAMF> left;
        std::shared_ptr<VideoEncoderAMF> right;
        ComPtr<ID3D11Texture2D> eyeTexture[2];
        std::shared_ptr<VideoEncoderPyrowave> inset;
        int insetSize = 0;
    };
    struct D3d11SinglePipeline {
        std::shared_ptr<VideoEncoder> encoder;
        VideoEncoderAMF* amf = nullptr;
    };
    using ActivePipeline = std::variant<
        std::monostate,
        VkPyrowavePipeline,
        VkAmfSinglePipeline,
        VkAmfPerEyePipeline,
        D3d11AmfPerEyePipeline,
        D3d11SinglePipeline>;

    void InitializeVulkanBridge(std::shared_ptr<CD3DRender> d3dRender);
    void ShutdownVulkanBridge();
    void ClearVkImportCache();
    void DiscardPendingVkFrame();
    bool PollPendingVkFrame(uint64_t timeoutNs);
    void SignalPendingSemaphores(const std::vector<balvr::vk::VkSemaphoreSignal>& signals);
    void ReleaseFrameSlot();
    const ImportedVkTexture* ImportD3DTextureToVulkan(ID3D11Texture2D* texture);
    VkSemaphore ImportExternalFenceToVulkan(HANDLE fenceNtHandle);
    void TouchD3DTextureForSync(ID3D11Texture2D* texture, DXGI_FORMAT format);
    // Throws if no video encoder is available.
    void CreateVideoEncoder(std::shared_ptr<CD3DRender> d3dRender);
    void ShutdownPipeline();
    // Per-eye streams only. Returns null when the inset is off or fails to start.
    std::pair<std::shared_ptr<VideoEncoderPyrowave>, int>
    CreateInsetEncoder(std::shared_ptr<CD3DRender> d3dRender, bool vulkan);
    // The foveal inset squares of the frame rendered for targetTimestampNs: boxes in the packed
    // side-by-side texture and origins [eye][x, y] in each eye's picture. False when that
    // frame's center shifts are not available.
    bool ComputeInsetRects(
        int insetSize,
        bool gotShifts,
        const float shifts[2][2],
        D3D11_BOX boxes[2],
        uint16_t origins[2][2]
    );
    // CPU call timing only. AMF output and socket completion reports match actual timestamps;
    // Finish may return an older picture, so these durations are not a same-frame send gap.
    void ReportPerEyeEncode(
        std::chrono::steady_clock::duration left, std::chrono::steady_clock::duration right
    );

    // Explicit producer/consumer frame mailbox replacing separate Win32 events & pending flags.
    std::mutex m_mailboxMutex;
    std::condition_variable m_mailboxCv;
    FrameSlot m_slot{ SlotIdle{} };

    // Held shared by CopyToStaging and exclusively while the video encoder is replaced.
    std::shared_timed_mutex m_compositeMutex;
    // Held by the encoder thread while it transmits one frame.
    std::timed_mutex m_videoEncoderMutex;
    ActivePipeline m_pipeline;
    bool m_insetShiftsMissingLogged = false;
    std::atomic<bool> m_bExiting{ false };
    std::atomic<uint64_t> m_lastGameTimestampNs{ 0 };
    uint64_t m_lastEncodedTimestampNs = 0;

    struct PerEyeEncodeReport {
        std::chrono::steady_clock::time_point start = std::chrono::steady_clock::now();
        int frames = 0;
        double leftSumMs = 0.0;
        double leftMaxMs = 0.0;
        double rightSumMs = 0.0;
        double rightMaxMs = 0.0;
    } m_perEyeEncodeReport;

    std::shared_ptr<FrameRender> m_FrameRender;

    // Shared Vulkan compute renderer + D3D11-to-Vulkan timeline fence bridge.
    struct VulkanBridge {
        std::shared_ptr<balvr::vk::VkContext> ctx;
        std::shared_ptr<balvr::vk::VkFrameRenderer> renderer;
        ComPtr<ID3D11DeviceContext4> d3dContext4;
        ComPtr<ID3D11Fence> d3dToVkFence;
        VkSemaphore syncTimeline = VK_NULL_HANDLE;
        uint64_t syncFenceVal = 0;
        std::unordered_map<ID3D11Texture2D*, ImportedVkTexture> importedTextures;
        std::unordered_map<HANDLE, VkSemaphore> importedFences;
        std::unordered_map<DXGI_FORMAT, ComPtr<ID3D11Texture2D>> d3dTouchScratch;
    };
    struct CachedViewParams {
        vr::HmdRect2_t viewProj[2]{};
        vr::HmdMatrix34_t eyeToHead[2]{};
    };

    std::shared_ptr<CD3DRender> m_d3dRender;
    std::optional<VulkanBridge> m_vk;
    // High-water mark of the last VkFrameRenderer timeline value submitted to Q0, used only to
    // wait for GPU completion before evicting/destroying imported Vulkan images or fences.
    std::atomic<uint64_t> m_lastSubmittedRenderVal{ 0 };
    // Incremented on every RecreateVideoEncoder() so Run() discards any frame payload popped
    // before the rebuild (whose renderTimelineVal belongs to the destroyed timeline semaphore).
    std::atomic<uint64_t> m_pipelineEpoch{ 0 };
    std::unordered_map<ID3D11Texture2D*, HANDLE> m_externalNtHandles;
    std::optional<CachedViewParams> m_cachedViewParams;

    IDRScheduler m_scheduler;
};
