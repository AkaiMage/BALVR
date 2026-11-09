#pragma once

#include "VideoEncoder.h"
#include "shared/d3drender.h"
#include <d3d11_4.h>
#include <chrono>
#include <cstdint>
#include <memory>
#include <vector>
#include <wrl/client.h>

// Intra-only Vulkan encoder. The D3D11 frame is shared into PyroWave and each
// frame is packetized on its own, so a lost packet never poisons the next one.
class VideoEncoderPyrowave : public VideoEncoder {
public:
    VideoEncoderPyrowave(std::shared_ptr<CD3DRender> d3dRender, int width, int height);
    ~VideoEncoderPyrowave();

    // Foveal inset encoder: a (2*size) x size 4:4:4 picture holding one size x size square per
    // eye, at m_fovealInsetBitrateMbps or the bitrate Adaptive bitrate sets for it. It sends no
    // stream config and is never told to release the context early, so it only touches the
    // context inside TransmitInset.
    static std::shared_ptr<VideoEncoderPyrowave>
    CreateInset(std::shared_ptr<CD3DRender> d3dRender, int size);

    void Initialize() override;
    void Shutdown() override;

    void Transmit(
        ID3D11Texture2D* texture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    ) override;

    // Inset mode only. packedTexture is the side-by-side foveated frame; boxes are each eye's
    // square in it and origins the same squares in eye-local coordinates [eye][x, y].
    void TransmitInset(
        ID3D11Texture2D* packedTexture,
        uint64_t targetTimestampNs,
        const D3D11_BOX boxes[2],
        const uint16_t origins[2][2]
    );

private:
    // Copies the input into the shared texture (whole texture when boxes is null, else the two
    // eye squares side by side), encodes it and leaves the framed packets in m_framed. Returns
    // the framed size, 0 when nothing should be sent.
    size_t Encode(ID3D11Texture2D* texture, const D3D11_BOX* boxes, size_t targetBytes);
    void ReportInset(size_t bytes, double encodeMs);

    std::shared_ptr<CD3DRender> m_d3dRender;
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
    uint64_t m_timeline = 0;
    // Set when releaseValue was published but the GPU encode was not submitted.
    // The next Transmit signals it before waiting, so a failed encode cannot wedge the copy.
    bool m_gpuReleaseArmed = false;
    bool m_configSent = false;
    // Reused so a multi-megabit frame does not allocate on the way to the socket.
    std::vector<uint8_t> m_bitstream;
    std::vector<uint8_t> m_framed;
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
