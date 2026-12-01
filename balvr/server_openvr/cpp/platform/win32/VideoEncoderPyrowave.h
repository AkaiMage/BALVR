#pragma once

#include "VideoEncoder.h"
#include "shared/d3drender.h"
#include "shared/vk/VkContext.h"
#include <d3d11_4.h>
#include <chrono>
#include <cstdint>
#include <memory>
#include <optional>
#include <vector>
#include <wrl/client.h>

// Intra-only Vulkan encoder. Supports zero-copy encoding directly on a shared VkContext (or
// D3D11 shared-texture fallback for legacy callers).
class VideoEncoderPyrowave : public VideoEncoder {
public:
    VideoEncoderPyrowave(std::shared_ptr<CD3DRender> d3dRender, int width, int height);
    VideoEncoderPyrowave(std::shared_ptr<balvr::vk::VkContext> vkCtx, int width, int height);
    ~VideoEncoderPyrowave();

    bool IsVulkan() const { return m_vkCtx != nullptr; }

    // Foveal inset encoder: a (2*size) x size 4:4:4 picture holding one size x size square per
    // eye, at m_fovealInsetBitrateMbps or the bitrate Adaptive bitrate sets for it.
    static std::shared_ptr<VideoEncoderPyrowave>
    CreateInset(std::shared_ptr<CD3DRender> d3dRender, int size);
    static std::shared_ptr<VideoEncoderPyrowave>
    CreateInsetVulkan(std::shared_ptr<balvr::vk::VkContext> vkCtx, int size);

    void Initialize() override;
    void Shutdown() override;

    void Transmit(
        ID3D11Texture2D* texture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    ) override;

    // Zero-copy shared-VkDevice whole-frame encode (reads srcImage directly in SHADER_READ_ONLY_OPTIMAL).
    void TransmitVulkan(
        VkImage srcImage,
        VkSemaphore waitSem,
        uint64_t waitVal,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    );

    // Inset mode only. packedTexture is the side-by-side foveated frame; boxes are each eye's
    // square in it and origins the same squares in eye-local coordinates [eye][x, y].
    void TransmitInset(
        ID3D11Texture2D* packedTexture,
        uint64_t targetTimestampNs,
        const D3D11_BOX boxes[2],
        const uint16_t origins[2][2]
    );

    // Zero-copy shared-VkDevice foveal inset encode. Split into Submit + Finish so CEncoder can
    // submit left/right AMF + inset copy on Q0, immediately release CopyToStaging for the next
    // frame, overlap PyroWave compute on Q1 with VCN, and finish left eye without waiting on inset.
    bool SubmitInsetVulkan(
        VkImage packedImage,
        VkSemaphore waitSem,
        uint64_t waitVal,
        uint64_t targetTimestampNs,
        const D3D11_BOX boxes[2],
        const uint16_t origins[2][2]
    );
    void FinishInsetVulkan();

    void TransmitInsetVulkan(
        VkImage packedImage,
        VkSemaphore waitSem,
        uint64_t waitVal,
        uint64_t targetTimestampNs,
        const D3D11_BOX boxes[2],
        const uint16_t origins[2][2]
    );

private:
    size_t Encode(ID3D11Texture2D* texture, const D3D11_BOX* boxes, size_t targetBytes);
    bool SubmitEncodeVulkan(
        VkImage srcImage,
        VkSemaphore waitSem,
        uint64_t waitVal,
        const D3D11_BOX* boxes,
        size_t targetBytes,
        uint64_t* outReleaseVal
    );
    size_t FinishEncodeVulkan(uint64_t releaseVal, size_t targetBytes);
    size_t EncodeVulkan(
        VkImage srcImage,
        VkSemaphore waitSem,
        uint64_t waitVal,
        const D3D11_BOX* boxes,
        size_t targetBytes
    );
    size_t PacketizeEncoded(size_t targetBytes);
    void ReportInset(size_t bytes, double encodeMs);

    std::shared_ptr<CD3DRender> m_d3dRender;
    std::shared_ptr<balvr::vk::VkContext> m_vkCtx;
    VkCommandPool m_vkCmdPool = VK_NULL_HANDLE;
    VkCommandBuffer m_vkCmdBuf = VK_NULL_HANDLE;
    VkSemaphore m_vkTimeline = VK_NULL_HANDLE;
    uint64_t m_vkTimelineVal = 0;
    uint64_t m_vkWaitedTimelineVal = 0;
    balvr::vk::VkImageResource m_vkInsetImg{};
    struct PendingVulkanInset {
        uint64_t releaseVal = 0;
        size_t targetBytes = 0;
        uint64_t targetTimestampNs = 0;
        uint16_t origins[2][2]{};
        std::chrono::steady_clock::time_point submitTime{};
    };
    std::optional<PendingVulkanInset> m_pendingVkInset;
    int m_width;
    int m_height;
    int m_refreshRate;
    bool m_inset = false;
    size_t m_insetTargetBytes = 0;
    // The inset's bitrate, from its setting or from Adaptive bitrate when that sets it.
    uint64_t m_insetBitrateBps = 0;

    // Opaque PyroWave handles. Held as void* so this header does not include vulkan.h.
    void* m_device = nullptr;
    void* m_encoder = nullptr;
    void* m_image = nullptr;
    void* m_sync = nullptr;

    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_sharedTexture;
    Microsoft::WRL::ComPtr<ID3D11Fence> m_fence;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext4> m_context4;
    enum class D3d11FenceState {
        Idle,
        // releaseValue was allocated on m_timeline, but the GPU encode was not submitted yet
        // (or threw after ReleaseContext()). The next Encode() must signal it before waiting.
        ArmedNeedsSignal,
    };
    uint64_t m_timeline = 0;
    D3d11FenceState m_d3dFenceState = D3d11FenceState::Idle;
    bool m_configSent = false;
    // Reused so a multi-megabit frame does not allocate on the way to the socket.
    std::vector<uint8_t> m_bitstream;
    std::vector<uint8_t> m_framed;
    std::vector<uint8_t> m_packetMetaBuf;
    // Constant bitrate is reported once. Later calls return updated=0 and bitrate 0,
    // which means "keep the last value", the same as the other encoders.
    uint64_t m_bitrateBps = 0;
    float m_framerate = 0;
    size_t m_loggedTarget = 0;

    struct InsetReport {
        std::chrono::steady_clock::time_point start = std::chrono::steady_clock::now();
        int frames = 0;
        uint64_t bytes = 0;
        double encodeSumMs = 0.0;
        double encodeMaxMs = 0.0;
    } m_insetReport;
    bool m_insetFirstLogged = false;
};
