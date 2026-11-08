#pragma once

#include "NvEncoderD3D11.h"
#include "shared/d3drender.h"
#include <functional>
#include <memory>

// What one encoded picture holds. AMF sizes its bitrate share and center map from this.
enum class EncodedPicture {
    // One eye of a per-eye pair: half the frame bitrate, one lens center.
    OneEye,
    // Both eyes side by side: the whole frame bitrate, a lens center in each half.
    BothEyes,
    // A flat picture with no lens, such as a desktop stream: the whole bitrate, its center map
    // only when foveated.
    Flat,
};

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

    void SetEyeIndex(int eye) { m_eyeIndex = eye; }

    void SetPicture(EncodedPicture picture) { m_picture = picture; }

    int EyeIndex() const { return m_eyeIndex; }

    EncodedPicture Picture() const { return m_picture; }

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
    int m_eyeIndex = 0;
    EncodedPicture m_picture = EncodedPicture::OneEye;
};
