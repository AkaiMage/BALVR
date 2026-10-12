#pragma once

#include "VideoEncoder.h"
#include "shared/d3drender.h"
#include <d3d11_4.h>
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

    void Initialize() override;
    void Shutdown() override;

    void Transmit(
        ID3D11Texture2D* texture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    ) override;

private:
    std::shared_ptr<CD3DRender> m_d3dRender;
    int m_width;
    int m_height;
    int m_refreshRate;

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
};
