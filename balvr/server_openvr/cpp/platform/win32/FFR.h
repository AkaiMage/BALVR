#pragma once

#include "d3d-render-utils/RenderPipeline.h"

#include <array>
#include <mutex>
#include <optional>

class FFR {
public:
    FFR(ID3D11Device* device);
    void Initialize(ID3D11Texture2D* compositionTexture);
    void Render(uint64_t targetTimestampNs);
    void GetOptimizedResolution(uint32_t* width, uint32_t* height);
    ID3D11Texture2D* GetOutputTexture();
    // Center shifts [eye][axis] that Render uploaded for targetTimestampNs. False when the last
    // rendered frame has another timestamp.
    bool GetRenderedCenterShifts(uint64_t targetTimestampNs, float shifts[2][2]);

private:
    Microsoft::WRL::ComPtr<ID3D11Device> mDevice;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> mImmediateContext;
    Microsoft::WRL::ComPtr<ID3D11Buffer> mFoveatedRenderingBuffer;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> mOptimizedTexture;
    Microsoft::WRL::ComPtr<ID3D11VertexShader> mQuadVertexShader;

    std::vector<d3d_render_utils::RenderPipeline> mPipelines;

    struct RenderedFrameMeta {
        uint64_t timestampNs;
        float shifts[2][2];
    };

    // Written by the compositing thread, read by the encoder thread.
    std::mutex mRenderedMutex;
    std::optional<RenderedFrameMeta> mRenderedFrame;

    std::optional<std::array<uint8_t, 64>> mLastFovVarsBytes;
};
