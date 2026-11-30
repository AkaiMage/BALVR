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
#include <mutex>
#include <shared_mutex>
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

    bool IsVulkanPipeline() const { return m_useVulkanPipeline; }
    bool SupportsDirectVulkanFence() const { return m_useVulkanPipeline && m_vkCtx != nullptr; }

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

    bool IsUsingVulkanPipeline() const { return m_useVulkanPipeline; }

    // Number of video encoders that consume GetDynamicEncoderParams() per frame (2 for per-eye
    // AMF, 1 otherwise).
    uint32_t ActiveEncoderCount() const { return (m_perEye && m_rightEncoder) ? 2 : 1; }

private:
    struct ImportedVkTexture {
        balvr::vk::VkImageResource resource{};
        DXGI_FORMAT dxgiFormat = DXGI_FORMAT_UNKNOWN;
    };
    struct PendingVkFrame {
        bool valid = false;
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
    void InitializeVulkanBridge(std::shared_ptr<CD3DRender> d3dRender);
    void ShutdownVulkanBridge();
    void ClearVkImportCache();
    void DiscardPendingVkFrame();
    bool PollPendingVkFrame(uint64_t timeoutNs);
    void SignalPendingSemaphores(const std::vector<balvr::vk::VkSemaphoreSignal>& signals);
    const ImportedVkTexture* ImportD3DTextureToVulkan(ID3D11Texture2D* texture);
    VkSemaphore ImportExternalFenceToVulkan(HANDLE fenceNtHandle);
    void TouchD3DTextureForSync(ID3D11Texture2D* texture, DXGI_FORMAT format);
    // Throws if no video encoder is available.
    void CreateVideoEncoder(std::shared_ptr<CD3DRender> d3dRender);
    // Per-eye streams only. Leaves m_insetEncoder null when the inset is off or fails to start.
    void CreateInsetEncoder(std::shared_ptr<CD3DRender> d3dRender);
    void ShutdownInsetEncoder();
    // The foveal inset squares of the frame rendered for targetTimestampNs: boxes in the packed
    // side-by-side texture and origins [eye][x, y] in each eye's picture. False when that
    // frame's center shifts are not available.
    bool ComputeInsetRects(
        bool gotShifts, const float shifts[2][2], D3D11_BOX boxes[2], uint16_t origins[2][2]
    );
    // CPU call timing only. AMF output and socket completion reports match actual timestamps;
    // Finish may return an older picture, so these durations are not a same-frame send gap.
    void ReportPerEyeEncode(
        std::chrono::steady_clock::duration left, std::chrono::steady_clock::duration right
    );

    CThreadEvent m_newFrameReady, m_encodeFinished;
    // Held shared by CopyToStaging and exclusively while the video encoder is replaced.
    std::shared_timed_mutex m_compositeMutex;
    // Held by the encoder thread while it transmits one frame.
    std::timed_mutex m_videoEncoderMutex;
    std::shared_ptr<VideoEncoder> m_videoEncoder;
    // Cached typed non-owning aliases of m_videoEncoder to avoid per-frame dynamic_cast.
    VideoEncoderAMF* m_videoEncoderAmf = nullptr;
    VideoEncoderPyrowave* m_videoEncoderPyro = nullptr;
    // Per-eye streams only. m_videoEncoder is then the left eye's VideoEncoderAMF.
    std::shared_ptr<VideoEncoderAMF> m_rightEncoder;
    ComPtr<ID3D11Texture2D> m_eyeTexture[2];
    // Foveal 4:4:4 inset, next to the per-eye streams only. It reads the packed frame on the
    // encoder thread while that thread owns the context, between the AMF submits and finishes.
    std::shared_ptr<VideoEncoderPyrowave> m_insetEncoder;
    int m_insetSize = 0;
    bool m_insetShiftsMissingLogged = false;
    bool m_perEye = false;
    std::atomic<bool> m_bExiting{ false };
    uint64_t m_presentationTime = 0;
    uint64_t m_targetTimestampNs = 0;
    uint64_t m_lastGameTimestampNs = 0;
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
    std::shared_ptr<CD3DRender> m_d3dRender;
    std::shared_ptr<balvr::vk::VkContext> m_vkCtx;
    std::shared_ptr<balvr::vk::VkFrameRenderer> m_vkRenderer;
    ComPtr<ID3D11DeviceContext4> m_d3dContext4;
    ComPtr<ID3D11Fence> m_d3dToVkFence;
    VkSemaphore m_vkSyncTimeline = VK_NULL_HANDLE;
    uint64_t m_syncFenceVal = 0;
    std::atomic<uint64_t> m_lastRenderTimelineVal{ 0 };
    std::mutex m_pendingMutex;
    PendingVkFrame m_pendingVkFrame;
    std::atomic<bool> m_hasPendingVkFrame{ false };
    bool m_useVulkanPipeline = false;
    std::unordered_map<ID3D11Texture2D*, ImportedVkTexture> m_vkImportedTextures;
    std::unordered_map<HANDLE, VkSemaphore> m_vkImportedFences;
    std::unordered_map<DXGI_FORMAT, ComPtr<ID3D11Texture2D>> m_d3dTouchScratch;
    std::unordered_map<ID3D11Texture2D*, HANDLE> m_externalNtHandles;
    vr::HmdRect2_t m_cachedViewProj[2]{};
    vr::HmdMatrix34_t m_cachedEyeToHead[2]{};
    bool m_hasCachedViewParams = false;

    IDRScheduler m_scheduler;
};
