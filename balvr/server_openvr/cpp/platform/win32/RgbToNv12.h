#pragma once

#include <d3d11.h>
#include <wrl/client.h>

#include <cstdint>
#include <vector>

// Converts gamma-encoded RGBA8 frames to full-range BT.709 NV12 with RgbToNv12PixelShader:
// luma rounded per pixel, chroma averaged over each 2x2 block and sited at its center. AMF's own
// conversions truncate, which leaves the encoded picture up to a level darker.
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
    uint32_t m_width;
    uint32_t m_height;
    // Source bytes reinterpreted as UNORM: an sRGB view would decode them to linear light.
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_source;
    Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> m_sourceView;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_nv12;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_lumaTarget;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_chromaTarget;
    Microsoft::WRL::ComPtr<ID3D11VertexShader> m_vertexShader;
    Microsoft::WRL::ComPtr<ID3D11PixelShader> m_pixelShader;
    // Selects the plane in RgbToNv12PixelShader: [0] luma, [1] chroma.
    Microsoft::WRL::ComPtr<ID3D11Buffer> m_passConstants[2];
};
