#pragma once

#include <d3d11.h>
#include <wrl/client.h>

#include <cstdint>
#include <vector>

// Converts gamma-encoded RGBA8 frames to full-range BT.709 NV12 with RgbToNv12PixelShader.
// Chroma uses an unbiased, rounded 2x2 block average (no chroma overshoot/ringing); each luma
// sample is then chosen so the client's bilinear 4:2:0 reconstruction preserves the source pixel's
// linear luminance, except inside the opaque core of an active foveal 4:4:4 inset where plain
// BT.709 luma is written directly. Every plane is rounded on write.
class RgbToNv12 {
public:
    // Optional foveal inset exclusion disc in eye-local encoded pixels.
    // radiusSq <= 0 disables exclusion.
    struct InsetDisc {
        float centerX = 0.0f;
        float centerY = 0.0f;
        float radiusSq = 0.0f;
    };

    // width and height must be even. When tenBit is true, writes full-range BT.709 P010 instead of
    // NV12. Throws std::runtime_error when a D3D11 object can't be made.
    RgbToNv12(
        ID3D11Device* device,
        const std::vector<uint8_t>& quadVertexShader,
        const std::vector<uint8_t>& pixelShader,
        uint32_t width,
        uint32_t height,
        bool tenBit = false
    );

    // Converts source (width x height, R8G8B8A8 UNORM or sRGB-typed; its bytes are used as
    // encoded) into Output(). Leaves the context's input assembler, shaders, render targets,
    // viewports and blend state changed.
    void Convert(
        ID3D11DeviceContext* context, ID3D11Texture2D* source, InsetDisc insetDisc = {}
    );

    // The NV12 picture of the last Convert.
    ID3D11Texture2D* Output() const { return m_nv12.Get(); }

private:
    // The PASS_ constants of RgbToNv12PixelShader.
    enum Pass : uint32_t { ChromaAverage, ChromaOutput, Luma, PassCount };

    void Draw(
        ID3D11DeviceContext* context,
        Pass pass,
        const InsetDisc& insetDisc,
        ID3D11RenderTargetView* target,
        ID3D11ShaderResourceView* chroma
    );

    uint32_t m_width;
    uint32_t m_height;
    bool m_tenBit;
    // Source bytes reinterpreted as UNORM: an sRGB view would decode them to linear light.
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_source;
    Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> m_sourceView;
    // Half-size 8-bit UNORM Cb, Cr (with midpoint offset) readable by PASS_CHROMA_OUTPUT and
    // PASS_LUMA without binding the NV12 texture as both SRV and RTV.
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_chroma;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_chromaTarget;
    Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> m_chromaView;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_nv12;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_lumaTarget;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_nv12ChromaTarget;
    Microsoft::WRL::ComPtr<ID3D11VertexShader> m_vertexShader;
    Microsoft::WRL::ComPtr<ID3D11PixelShader> m_pixelShader;
    // Per-draw constant buffer carrying Pass and InsetDisc.
    Microsoft::WRL::ComPtr<ID3D11Buffer> m_paramsBuffer;
};
