#include "RgbToNv12.h"

#include <cstdio>
#include <stdexcept>
#include <string>

using Microsoft::WRL::ComPtr;

namespace {

struct alignas(16) Nv12PassParams {
    uint32_t nv12Pass;
    uint32_t tenBit;
    uint32_t padding[2];
    float insetCenterX;
    float insetCenterY;
    float insetRadiusSq;
    float insetPadding;
};

static_assert(sizeof(Nv12PassParams) == 32, "Nv12PassParams must match HLSL cbuffer layout");

void ThrowIfFailed(HRESULT hr, const char* what) {
    if (FAILED(hr)) {
        char code[16];
        snprintf(code, sizeof(code), "0x%08lx", (unsigned long)hr);
        throw std::runtime_error(std::string("RgbToNv12: ") + what + " failed (" + code + ")");
    }
}

} // namespace

RgbToNv12::RgbToNv12(
    ID3D11Device* device,
    const std::vector<uint8_t>& quadVertexShader,
    const std::vector<uint8_t>& pixelShader,
    uint32_t width,
    uint32_t height,
    bool tenBit
)
    : m_width(width)
    , m_height(height)
    , m_tenBit(tenBit) {
    if (width % 2 != 0 || height % 2 != 0) {
        throw std::runtime_error("RgbToNv12: NV12/P010 needs an even width and height");
    }

    D3D11_TEXTURE2D_DESC sourceDesc = {};
    sourceDesc.Width = width;
    sourceDesc.Height = height;
    sourceDesc.MipLevels = 1;
    sourceDesc.ArraySize = 1;
    sourceDesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    sourceDesc.SampleDesc.Count = 1;
    sourceDesc.Usage = D3D11_USAGE_DEFAULT;
    sourceDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    ThrowIfFailed(device->CreateTexture2D(&sourceDesc, nullptr, &m_source), "source texture");
    ThrowIfFailed(
        device->CreateShaderResourceView(m_source.Get(), nullptr, &m_sourceView), "source view"
    );

    const DXGI_FORMAT lumaFormat = tenBit ? DXGI_FORMAT_R16_UNORM : DXGI_FORMAT_R8_UNORM;
    const DXGI_FORMAT chromaFormat = tenBit ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R8G8_UNORM;

    D3D11_TEXTURE2D_DESC chromaDesc = sourceDesc;
    chromaDesc.Width = width / 2;
    chromaDesc.Height = height / 2;
    chromaDesc.Format = chromaFormat;
    chromaDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    ThrowIfFailed(device->CreateTexture2D(&chromaDesc, nullptr, &m_chroma), "chroma texture");
    ThrowIfFailed(
        device->CreateRenderTargetView(m_chroma.Get(), nullptr, &m_chromaTarget),
        "chroma texture target"
    );
    ThrowIfFailed(
        device->CreateShaderResourceView(m_chroma.Get(), nullptr, &m_chromaView),
        "chroma texture view"
    );

    D3D11_TEXTURE2D_DESC nv12Desc = sourceDesc;
    nv12Desc.Format = tenBit ? DXGI_FORMAT_P010 : DXGI_FORMAT_NV12;
    nv12Desc.BindFlags = D3D11_BIND_RENDER_TARGET;
    ThrowIfFailed(
        device->CreateTexture2D(&nv12Desc, nullptr, &m_nv12), tenBit ? "P010 texture" : "NV12 texture"
    );

    // For NV12/P010, the view format picks the plane: R8/R16 is luma, R8G8/R16G16 the half-size CbCr plane.
    D3D11_RENDER_TARGET_VIEW_DESC targetDesc = {};
    targetDesc.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
    targetDesc.Format = lumaFormat;
    ThrowIfFailed(
        device->CreateRenderTargetView(m_nv12.Get(), &targetDesc, &m_lumaTarget), "luma target"
    );
    targetDesc.Format = chromaFormat;
    ThrowIfFailed(
        device->CreateRenderTargetView(m_nv12.Get(), &targetDesc, &m_nv12ChromaTarget),
        "chroma target"
    );

    ThrowIfFailed(
        device->CreateVertexShader(
            quadVertexShader.data(), quadVertexShader.size(), nullptr, &m_vertexShader
        ),
        "vertex shader"
    );
    ThrowIfFailed(
        device->CreatePixelShader(pixelShader.data(), pixelShader.size(), nullptr, &m_pixelShader),
        "pixel shader"
    );

    D3D11_BUFFER_DESC bufferDesc = {};
    bufferDesc.ByteWidth = sizeof(Nv12PassParams);
    bufferDesc.Usage = D3D11_USAGE_DEFAULT;
    bufferDesc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ThrowIfFailed(device->CreateBuffer(&bufferDesc, nullptr, &m_paramsBuffer), "params buffer");
}

void RgbToNv12::Draw(
    ID3D11DeviceContext* context,
    Pass pass,
    const InsetDisc& insetDisc,
    ID3D11RenderTargetView* target,
    ID3D11ShaderResourceView* chroma
) {
    // Unbind the previous pass's chroma first: it may be this pass's target.
    ID3D11ShaderResourceView* noView = nullptr;
    context->PSSetShaderResources(1, 1, &noView);
    context->OMSetRenderTargets(1, &target, nullptr);
    context->PSSetShaderResources(1, 1, &chroma);

    const Nv12PassParams params = {
        static_cast<uint32_t>(pass),
        m_tenBit ? 1u : 0u,
        { 0, 0 },
        insetDisc.centerX,
        insetDisc.centerY,
        insetDisc.radiusSq,
        0.0f,
    };
    context->UpdateSubresource(m_paramsBuffer.Get(), 0, nullptr, &params, 0, 0);

    const bool fullSize = pass == Luma;
    const D3D11_VIEWPORT viewport = {
        0.0f,
        0.0f,
        (float)(fullSize ? m_width : m_width / 2),
        (float)(fullSize ? m_height : m_height / 2),
        0.0f,
        1.0f,
    };
    context->RSSetViewports(1, &viewport);
    context->PSSetConstantBuffers(0, 1, m_paramsBuffer.GetAddressOf());
    context->Draw(4, 0);
}

void RgbToNv12::Convert(
    ID3D11DeviceContext* context, ID3D11Texture2D* source, InsetDisc insetDisc
) {
    // Same-family copy: an sRGB-typed source keeps its encoded bytes.
    context->CopyResource(m_source.Get(), source);

    context->IASetInputLayout(nullptr);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
    context->VSSetShader(m_vertexShader.Get(), nullptr, 0);
    context->PSSetShader(m_pixelShader.Get(), nullptr, 0);
    context->PSSetShaderResources(0, 1, m_sourceView.GetAddressOf());
    context->OMSetBlendState(nullptr, nullptr, 0xffffffff);
    context->RSSetState(nullptr);

    Draw(context, ChromaAverage, insetDisc, m_chromaTarget.Get(), nullptr);
    Draw(context, ChromaOutput, insetDisc, m_nv12ChromaTarget.Get(), m_chromaView.Get());
    Draw(context, Luma, insetDisc, m_lumaTarget.Get(), m_chromaView.Get());

    // Unbind so the NV12 texture can be copied and the source re-bound elsewhere.
    ID3D11RenderTargetView* noTarget = nullptr;
    context->OMSetRenderTargets(1, &noTarget, nullptr);
    ID3D11ShaderResourceView* noViews[2] = { nullptr, nullptr };
    context->PSSetShaderResources(0, 2, noViews);
}
