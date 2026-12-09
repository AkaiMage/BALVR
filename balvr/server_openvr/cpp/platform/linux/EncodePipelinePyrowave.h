#pragma once

#include "EncodePipeline.h"
#include "Renderer.hpp"

#include <chrono>
#include <cstddef>
#include <cstdint>
#include <vector>

namespace balvr {

class EncodePipelinePyrowave : public EncodePipeline {
public:
    EncodePipelinePyrowave(
        VkContext const& vkCtx,
        render::Output const& output,
        uint32_t width,
        uint32_t height,
        bool isInset = false
    );
    ~EncodePipelinePyrowave() override;

    void PushFrame(uint64_t targetTimestampNs, bool idr) override;
    bool GetEncoded(FramePacket& packet) override;
    int GetCodec() override;
    void SetParams(FfiDynamicEncoderParams params) override;

    void TransmitInset(uint64_t targetTimestampNs, uint16_t const origins[2][2]);

private:
    size_t encodeAndPacketize(size_t targetBytes);
    void reportInset(size_t bytes, double encodeMs);

    void* m_device = nullptr;
    void* m_encoder = nullptr;
    void* m_image = nullptr;

    uint32_t m_width = 0;
    uint32_t m_height = 0;
    int m_refreshRate = 90;
    bool m_isInset = false;

    uint64_t m_bitrateBps = 0;
    float m_framerate = 0.0f;
    size_t m_loggedTarget = 0;

    uint64_t m_insetBitrateBps = 0;
    size_t m_insetTargetBytes = 0;
    bool m_insetFirstLogged = false;
    struct InsetReport {
        std::chrono::steady_clock::time_point start = std::chrono::steady_clock::now();
        int frames = 0;
        size_t bytes = 0;
        double encodeSumMs = 0.0;
        double encodeMaxMs = 0.0;
    } m_insetReport;

    std::vector<uint8_t> m_bitstream;
    std::vector<uint8_t> m_packetMetaBuf;
    std::vector<uint8_t> m_framed;
    size_t m_framedSize = 0;
    uint64_t m_lastPts = 0;
};

} // namespace balvr
