#include "RgbToNv12.h"

#include <cstdio>
#include <stdexcept>
#include <string>

using Microsoft::WRL::ComPtr;

namespace {

// Refinement passes over the chroma. Through the AMF encoder at QP 1-4 (scripts/color-probe),
// CIEDE2000 against the source fell 17% on small red details on dark foliage and 18% on random
// 4 px patches with three passes; a fourth gained under 1%.
constexpr int kChromaRefinePasses = 3;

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
    uint32_t height
)
    : m_width(width)
    , m_height(height) {
    if (width % 2 != 0 || height % 2 != 0) {
        throw std::runtime_error("RgbToNv12: NV12 needs an even width and height");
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

    D3D11_TEXTURE2D_DESC chromaDesc = sourceDesc;
    chromaDesc.Width = width / 2;
    chromaDesc.Height = height / 2;
    chromaDesc.Format = DXGI_FORMAT_R32G32_FLOAT;
    chromaDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    for (int i = 0; i < 2; i++) {
        ThrowIfFailed(
            device->CreateTexture2D(&chromaDesc, nullptr, &m_chroma[i]), "chroma texture"
        );
        ThrowIfFailed(
            device->CreateRenderTargetView(m_chroma[i].Get(), nullptr, &m_chromaTargets[i]),
            "chroma texture target"
        );
        ThrowIfFailed(
            device->CreateShaderResourceView(m_chroma[i].Get(), nullptr, &m_chromaViews[i]),
            "chroma texture view"
        );
    }

    D3D11_TEXTURE2D_DESC nv12Desc = sourceDesc;
    nv12Desc.Format = DXGI_FORMAT_NV12;
    nv12Desc.BindFlags = D3D11_BIND_RENDER_TARGET;
    ThrowIfFailed(device->CreateTexture2D(&nv12Desc, nullptr, &m_nv12), "NV12 texture");

    // For NV12, the view format picks the plane: R8 is luma, R8G8 the half-size CbCr plane.
    D3D11_RENDER_TARGET_VIEW_DESC targetDesc = {};
    targetDesc.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
    targetDesc.Format = DXGI_FORMAT_R8_UNORM;
    ThrowIfFailed(
        device->CreateRenderTargetView(m_nv12.Get(), &targetDesc, &m_lumaTarget), "luma target"
    );
    targetDesc.Format = DXGI_FORMAT_R8G8_UNORM;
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

    for (uint32_t pass = 0; pass < PassCount; pass++) {
        const uint32_t constants[4] = { pass, 0, 0, 0 };
        D3D11_BUFFER_DESC bufferDesc = {};
        bufferDesc.ByteWidth = sizeof(constants);
        bufferDesc.Usage = D3D11_USAGE_IMMUTABLE;
        bufferDesc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        D3D11_SUBRESOURCE_DATA data = { constants, 0, 0 };
        ThrowIfFailed(
            device->CreateBuffer(&bufferDesc, &data, &m_passConstants[pass]), "pass constants"
        );
    }
}

void RgbToNv12::Draw(
    ID3D11DeviceContext* context,
    Pass pass,
    ID3D11RenderTargetView* target,
    ID3D11ShaderResourceView* chroma
) {
    // Unbind the previous pass's chroma first: it may be this pass's target.
    ID3D11ShaderResourceView* noView = nullptr;
    context->PSSetShaderResources(1, 1, &noView);
    context->OMSetRenderTargets(1, &target, nullptr);
    context->PSSetShaderResources(1, 1, &chroma);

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
    context->PSSetConstantBuffers(0, 1, m_passConstants[pass].GetAddressOf());
    context->Draw(4, 0);
}

void RgbToNv12::Convert(ID3D11DeviceContext* context, ID3D11Texture2D* source) {
    // Same-family copy: an sRGB-typed source keeps its encoded bytes.
    context->CopyResource(m_source.Get(), source);

    context->IASetInputLayout(nullptr);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
    context->VSSetShader(m_vertexShader.Get(), nullptr, 0);
    context->PSSetShader(m_pixelShader.Get(), nullptr, 0);
    context->PSSetShaderResources(0, 1, m_sourceView.GetAddressOf());
    context->OMSetBlendState(nullptr, nullptr, 0xffffffff);
    context->RSSetState(nullptr);

    Draw(context, ChromaAverage, m_chromaTargets[0].Get(), nullptr);
    int current = 0;
    for (int i = 0; i < kChromaRefinePasses; i++) {
        Draw(context, ChromaRefine, m_chromaTargets[1 - current].Get(), m_chromaViews[current].Get());
        current = 1 - current;
    }
    Draw(context, ChromaOutput, m_nv12ChromaTarget.Get(), m_chromaViews[current].Get());
    Draw(context, Luma, m_lumaTarget.Get(), m_chromaViews[current].Get());

    // Unbind so the NV12 texture can be copied and the source re-bound elsewhere.
    ID3D11RenderTargetView* noTarget = nullptr;
    context->OMSetRenderTargets(1, &noTarget, nullptr);
    ID3D11ShaderResourceView* noViews[2] = { nullptr, nullptr };
    context->PSSetShaderResources(0, 2, noViews);
}
