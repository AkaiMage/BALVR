#pragma once

#include <d3d11.h>
#include <wrl/client.h>

#include <cstdint>
#include <vector>

// Converts gamma-encoded RGBA8 frames to full-range BT.709 NV12 with RgbToNv12PixelShader.
// Chroma starts as the 2x2 block average, sited at the block center, and is refined so the
// client's bilinear reconstruction keeps small saturated details; each luma sample is then chosen
// so its reconstructed pixel keeps the source luminance. Every plane is rounded on write. AMF's
// own conversions truncate, which leaves the encoded picture up to a level darker.
class RgbToNv12 {
public:
    // width and height must be even. Throws std::runtime_error when a D3D11 object can't be made.
    RgbToNv12(
        ID3D11Device* device,
        const std::vector<uint8_t>& quadVertexShader,
        const std::vector<uint8_t>& pixelShader,
        uint32_t width,
        uint32_t height
    );

    // Converts source (width x height, R8G8B8A8 UNORM or sRGB-typed; its bytes are used as
    // encoded) into Output(). Leaves the context's input assembler, shaders, render targets,
    // viewports and blend state changed.
    void Convert(ID3D11DeviceContext* context, ID3D11Texture2D* source);

    // The NV12 picture of the last Convert.
    ID3D11Texture2D* Output() const { return m_nv12.Get(); }

private:
    // The PASS_ constants of RgbToNv12PixelShader.
    enum Pass : uint32_t { ChromaAverage, ChromaRefine, ChromaOutput, Luma, PassCount };

    void Draw(
        ID3D11DeviceContext* context,
        Pass pass,
        ID3D11RenderTargetView* target,
        ID3D11ShaderResourceView* chroma
    );

    uint32_t m_width;
    uint32_t m_height;
    // Source bytes reinterpreted as UNORM: an sRGB view would decode them to linear light.
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_source;
    Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> m_sourceView;
    // Half-size float Cb, Cr between passes, ping-ponged by the refinement.
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_chroma[2];
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_chromaTargets[2];
    Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> m_chromaViews[2];
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_nv12;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_lumaTarget;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_nv12ChromaTarget;
    Microsoft::WRL::ComPtr<ID3D11VertexShader> m_vertexShader;
    Microsoft::WRL::ComPtr<ID3D11PixelShader> m_pixelShader;
    // Selects the step in RgbToNv12PixelShader, indexed by Pass.
    Microsoft::WRL::ComPtr<ID3D11Buffer> m_passConstants[PassCount];
};
