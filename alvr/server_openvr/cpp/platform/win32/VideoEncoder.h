#pragma once

#include "NvEncoderD3D11.h"
#include "shared/d3drender.h"
#include <functional>
#include <memory>

class VideoEncoder {
public:
    virtual void Initialize() = 0;
    virtual void Shutdown() = 0;

    virtual void Transmit(
        ID3D11Texture2D* pTexture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    ) = 0;

    // The encode thread and the compositor share one immediate D3D11 context.
    // An encoder that still has GPU work after its last context call can release
    // the context early so the next frame is composited during that work.
    void SetContextReleased(std::function<void()> callback) {
        m_contextReleased = std::move(callback);
    }

protected:
    void ReleaseContext() {
        if (m_contextReleased) {
            auto callback = std::move(m_contextReleased);
            callback();
        }
    }

private:
    std::function<void()> m_contextReleased;
};
