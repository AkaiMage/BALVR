#pragma once

#include "VideoEncoder.h"
#include "shared/d3drender.h"
#include "shared/vk/VkContext.h"
#include <d3d11_4.h>
#include <chrono>
#include <cstdint>
#include <memory>
#include <optional>
#include <variant>
#include <vector>
#include <wrl/client.h>

// Intra-only Vulkan encoder. Supports zero-copy encoding directly on a shared VkContext (or
// D3D11 shared-texture fallback for legacy callers).
class VideoEncoderPyrowave : public VideoEncoder {
public:
    VideoEncoderPyrowave(std::shared_ptr<CD3DRender> d3dRender, int width, int height);
    VideoEncoderPyrowave(std::shared_ptr<balvr::vk::VkContext> vkCtx, int width, int height);
    ~VideoEncoderPyrowave();

    bool IsVulkan() const { return std::holds_alternative<VulkanBackend>(m_backend); }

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
    bool IsInset() const { return std::holds_alternative<InsetStreamState>(m_role); }

    struct PendingVulkanInset {
        uint64_t releaseVal = 0;
        size_t targetBytes = 0;
        uint64_t targetTimestampNs = 0;
        uint16_t origins[2][2]{};
        std::chrono::steady_clock::time_point submitTime{};
    };

    enum class D3d11FenceState {
        Idle,
        // releaseValue was allocated on timeline, but the GPU encode was not submitted yet
        // (or threw after ReleaseContext()). The next Encode() must signal it before waiting.
        ArmedNeedsSignal,
    };

    struct D3d11Backend {
        std::shared_ptr<CD3DRender> d3dRender;
        // Opaque PyroWave handles. Held as void* so this header does not include vulkan.h.
        void* image = nullptr;
        void* sync = nullptr;
        Microsoft::WRL::ComPtr<ID3D11Texture2D> sharedTexture;
        Microsoft::WRL::ComPtr<ID3D11Fence> fence;
        Microsoft::WRL::ComPtr<ID3D11DeviceContext4> context4;
        uint64_t timeline = 0;
        D3d11FenceState fenceState = D3d11FenceState::Idle;
    };

    struct VulkanBackend {
        std::shared_ptr<balvr::vk::VkContext> vkCtx;
        VkCommandPool cmdPool = VK_NULL_HANDLE;
        VkCommandBuffer cmdBuf = VK_NULL_HANDLE;
        VkSemaphore timeline = VK_NULL_HANDLE;
        uint64_t timelineVal = 0;
        uint64_t waitedTimelineVal = 0;
        balvr::vk::VkImageResource insetImg{};
        std::optional<PendingVulkanInset> pendingInset;
    };

    struct InsetReport {
        std::chrono::steady_clock::time_point start = std::chrono::steady_clock::now();
        int frames = 0;
        uint64_t bytes = 0;
        double encodeSumMs = 0.0;
        double encodeMaxMs = 0.0;
    };

    struct MainStreamState {
        // Constant bitrate is reported once. Later calls return updated=0 and bitrate 0,
        // which means "keep the last value", the same as the other encoders.
        uint64_t bitrateBps = 0;
        float framerate = 0.0f;
        size_t loggedTarget = 0;
    };

    struct InsetStreamState {
        size_t targetBytes = 0;
        // The inset's bitrate, from its setting or from Adaptive bitrate when that sets it.
        uint64_t bitrateBps = 0;
        InsetReport report{};
        bool firstLogged = false;
    };

    std::variant<D3d11Backend, VulkanBackend> m_backend;
    std::variant<MainStreamState, InsetStreamState> m_role;
    int m_width;
    int m_height;
    int m_refreshRate;

    // Opaque PyroWave handles shared by both backends.
    void* m_device = nullptr;
    void* m_encoder = nullptr;

    // Reused so a multi-megabit frame does not allocate on the way to the socket.
    std::vector<uint8_t> m_bitstream;
    std::vector<uint8_t> m_framed;
    std::vector<uint8_t> m_packetMetaBuf;
};
