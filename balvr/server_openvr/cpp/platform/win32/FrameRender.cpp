#include "FrameRender.h"
#include "balvr_server/Logger.h"
#include "balvr_server/Utils.h"
#include "balvr_server/bindings.h"

extern uint64_t g_DriverTestMode;

using namespace d3d_render_utils;

namespace {

struct ColorCorrectionConstants {
    float renderWidth;
    float renderHeight;
    float brightness;
    float contrast;
    float saturation;
    float gamma;
    float sharpening;
    float red;
    float green;
    float blue;
    float _pad0;
    float _pad1;
};
static_assert(sizeof(ColorCorrectionConstants) == 48);

// contrast and saturation are stored as offsets from identity. The shader applies (value + 1).
// Red, green, and blue are channel gains and are uploaded as written.
ColorCorrectionConstants colorCorrectionFromSettings() {
    const auto* settings = Settings_Instance();
    return {
        static_cast<float>(settings->m_renderWidth),
        static_cast<float>(settings->m_renderHeight),
        settings->m_brightness,
        settings->m_contrast + 1.f,
        settings->m_saturation + 1.f,
        settings->m_gamma,
        settings->m_sharpening,
        settings->m_red,
        settings->m_green,
        settings->m_blue,
        0.f,
        0.f,
    };
}

ColorCorrectionConstants colorCorrectionFromLive(FfiColorCorrection const& live) {
    const auto* settings = Settings_Instance();
    return {
        static_cast<float>(settings->m_renderWidth),
        static_cast<float>(settings->m_renderHeight),
        live.brightness,
        live.contrast + 1.f,
        live.saturation + 1.f,
        live.gamma,
        live.sharpening,
        live.red,
        live.green,
        live.blue,
        0.f,
        0.f,
    };
}

}

static const DirectX::XMFLOAT4X4 _identityMat = DirectX::XMFLOAT4X4(
    1.0f, 0.0f, 0.0f, 0.0f, 0.0f, -1.0f, 0.0f, 0.0f, 0.0f, 0.0f, 1.0f, 0.0f, 0.0f, 0.0f, 0.0f, 1.0f
);

static DirectX::XMMATRIX HmdMatrix_AsDxMat(const vr::HmdMatrix34_t& m) {
    // I think the negative Y basis is a handedness thing?
    DirectX::XMFLOAT4X4 f = DirectX::XMFLOAT4X4(
        m.m[0][0],
        m.m[1][0],
        m.m[2][0],
        0.0f,
        -m.m[0][1],
        -m.m[1][1],
        -m.m[2][1],
        0.0f,
        m.m[0][2],
        m.m[1][2],
        m.m[2][2],
        0.0f,
        m.m[0][3],
        m.m[1][3],
        m.m[2][3],
        1.0f
    );
    return DirectX::XMLoadFloat4x4(&f);
}

static DirectX::XMMATRIX HmdMatrix_AsDxMatOrientOnly(vr::HmdMatrix34_t& m) {
    // I think the negative Y basis is a handedness thing?
    DirectX::XMFLOAT4X4 f = DirectX::XMFLOAT4X4(
        m.m[0][0],
        m.m[1][0],
        m.m[2][0],
        0.0f,
        -m.m[0][1],
        -m.m[1][1],
        -m.m[2][1],
        0.0f,
        m.m[0][2],
        m.m[1][2],
        m.m[2][2],
        0.0f,
        0.0f,
        0.0f,
        0.0f,
        1.0f
    );
    return DirectX::XMLoadFloat4x4(&f);
}

static DirectX::XMMATRIX HmdMatrix_AsDxMatPosOnly(const vr::HmdMatrix34_t& m) {
    DirectX::XMFLOAT4X4 f = DirectX::XMFLOAT4X4(
        1.0f,
        0.0f,
        0.0f,
        0.0f,
        0.0f,
        1.0f,
        0.0f,
        0.0f,
        0.0f,
        0.0f,
        1.0f,
        0.0f,
        m.m[0][3],
        m.m[1][3],
        m.m[2][3],
        1.0f
    );
    return DirectX::XMLoadFloat4x4(&f);
}

FrameRender::FrameRender(std::shared_ptr<CD3DRender> pD3DRender)
    : m_pD3DRender(pD3DRender) {
    // Set safe defaults for tangents and eye-to-HMD
    HmdMatrix_SetIdentity(&m_eyeToHead[0]);
    HmdMatrix_SetIdentity(&m_eyeToHead[1]);
    m_viewProj[0] = { -1.0f, 1.0f, 1.0f, -1.0f };
    m_viewProj[1] = { -1.0f, 1.0f, 1.0f, -1.0f };

    FrameRender::SetGpuPriority(m_pD3DRender->GetDevice());
}

FrameRender::~FrameRender() { }

void FrameRender::Reset() {
    m_inputViews = {};
    m_nextInputView = 0;
    m_ffr.reset();
    m_yuvPipeline.reset();
    m_grainFilterPipeline.reset();
    m_grainMaskPipeline.reset();
    m_grainLumaPipeline.reset();
    m_colorCorrectionPipeline.reset();
    m_colorCorrectionBuffer.Reset();
    m_colorCorrectionUploaded = false;
    m_pStagingTexture.Reset();
    m_pRenderTargetView.Reset();
    m_pBlendState.Reset();
    m_pBlendStatePremultiplied.Reset();
    m_pBlendStateFirst.Reset();
    m_depthStencilState.Reset();
    enableColorCorrection = false;
    enableFFE = false;
}

bool FrameRender::Startup() {
    if (m_pStagingTexture) {
        return true;
    }
    try {
        if (Initialize()) {
            return true;
        }
    } catch (...) {
        Reset();
        throw;
    }
    Reset();
    return false;
}

bool FrameRender::Initialize() {

    //
    // Create staging texture
    // This is input texture of Video Encoder and is render target of both eyes.
    //

    D3D11_TEXTURE2D_DESC compositionTextureDesc;
    ZeroMemory(&compositionTextureDesc, sizeof(compositionTextureDesc));
    compositionTextureDesc.Width = Settings_Instance()->m_renderWidth;
    compositionTextureDesc.Height = Settings_Instance()->m_renderHeight;
    compositionTextureDesc.Format = Settings_Instance()->m_enableHdr
        ? DXGI_FORMAT_R16G16B16A16_FLOAT
        : DXGI_FORMAT_R8G8B8A8_UNORM_SRGB;
    compositionTextureDesc.MipLevels = 1;
    compositionTextureDesc.ArraySize = 1;
    compositionTextureDesc.SampleDesc.Count = 1;
    compositionTextureDesc.Usage = D3D11_USAGE_DEFAULT;
    compositionTextureDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;

    ComPtr<ID3D11Texture2D> compositionTexture;

    if (FAILED(m_pD3DRender->GetDevice()->CreateTexture2D(
            &compositionTextureDesc, NULL, &compositionTexture
        ))) {
        Error("Failed to create staging texture!\n");
        return false;
    }

    HRESULT hr = m_pD3DRender->GetDevice()->CreateRenderTargetView(
        compositionTexture.Get(), NULL, &m_pRenderTargetView
    );
    if (FAILED(hr)) {
        Error("CreateRenderTargetView %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    D3D11_DEPTH_STENCIL_DESC depthStencilDesc;
    depthStencilDesc.DepthEnable = FALSE;
    depthStencilDesc.DepthWriteMask = D3D11_DEPTH_WRITE_MASK_ALL;
    depthStencilDesc.DepthFunc = D3D11_COMPARISON_ALWAYS;
    depthStencilDesc.StencilEnable = FALSE;
    depthStencilDesc.StencilReadMask = 0xFF;
    depthStencilDesc.StencilWriteMask = 0xFF;

    // Stencil operations if pixel is front-facing
    depthStencilDesc.FrontFace.StencilFailOp = D3D11_STENCIL_OP_KEEP;
    depthStencilDesc.FrontFace.StencilDepthFailOp = D3D11_STENCIL_OP_INCR;
    depthStencilDesc.FrontFace.StencilPassOp = D3D11_STENCIL_OP_KEEP;
    depthStencilDesc.FrontFace.StencilFunc = D3D11_COMPARISON_ALWAYS;

    // Stencil operations if pixel is back-facing
    depthStencilDesc.BackFace.StencilFailOp = D3D11_STENCIL_OP_KEEP;
    depthStencilDesc.BackFace.StencilDepthFailOp = D3D11_STENCIL_OP_DECR;
    depthStencilDesc.BackFace.StencilPassOp = D3D11_STENCIL_OP_KEEP;
    depthStencilDesc.BackFace.StencilFunc = D3D11_COMPARISON_ALWAYS;

    m_pD3DRender->GetDevice()->CreateDepthStencilState(&depthStencilDesc, &m_depthStencilState);

    // Left eye viewport

    m_viewportL.Width = (float)Settings_Instance()->m_renderWidth / 2.0;
    m_viewportL.Height = (float)Settings_Instance()->m_renderHeight;
    m_viewportL.MinDepth = 0.0f;
    m_viewportL.MaxDepth = 1.0f;
    m_viewportL.TopLeftX = 0;
    m_viewportL.TopLeftY = 0;

    // Right eye viewport
    m_viewportR.Width = (float)Settings_Instance()->m_renderWidth / 2.0;
    m_viewportR.Height = (float)Settings_Instance()->m_renderHeight;
    m_viewportR.MinDepth = 0.0f;
    m_viewportR.MaxDepth = 1.0f;
    m_viewportR.TopLeftX = (float)Settings_Instance()->m_renderWidth / 2.0;
    m_viewportR.TopLeftY = 0;

    // Final composition viewport
    m_viewport.Width = (float)Settings_Instance()->m_renderWidth;
    m_viewport.Height = (float)Settings_Instance()->m_renderHeight;
    m_viewport.MinDepth = 0.0f;
    m_viewport.MaxDepth = 1.0f;
    m_viewport.TopLeftX = 0;
    m_viewport.TopLeftY = 0;

    // Left eye scissor
    m_scissorL.bottom = 0.0f;
    m_scissorL.left = 0.0f;
    m_scissorL.right = (float)Settings_Instance()->m_renderWidth / 2.0f;
    m_scissorL.top = (float)Settings_Instance()->m_renderHeight;

    // Right eye scissor
    m_scissorR.bottom = 0.0f;
    m_scissorR.left = (float)Settings_Instance()->m_renderWidth / 2.0f;
    m_scissorR.right = (float)Settings_Instance()->m_renderWidth;
    m_scissorR.top = (float)Settings_Instance()->m_renderHeight;

    // Final composition scissor
    m_scissor.bottom = 0.0f;
    m_scissor.left = 0.0f;
    m_scissor.right = (float)Settings_Instance()->m_renderWidth;
    m_scissor.top = (float)Settings_Instance()->m_renderHeight;

    //
    // Compile shaders
    //

    std::vector<uint8_t> vshader(
        FRAME_RENDER_VS_CSO_PTR, FRAME_RENDER_VS_CSO_PTR + FRAME_RENDER_VS_CSO_LEN
    );
    hr = m_pD3DRender->GetDevice()->CreateVertexShader(
        (const DWORD*)&vshader[0], vshader.size(), NULL, &m_pVertexShader
    );
    if (FAILED(hr)) {
        Error("CreateVertexShader %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    std::vector<uint8_t> pshader(
        FRAME_RENDER_PS_CSO_PTR, FRAME_RENDER_PS_CSO_PTR + FRAME_RENDER_PS_CSO_LEN
    );
    hr = m_pD3DRender->GetDevice()->CreatePixelShader(
        (const DWORD*)&pshader[0], pshader.size(), NULL, &m_pPixelShader
    );
    if (FAILED(hr)) {
        Error("CreatePixelShader %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    //
    // Create input layout
    //

    // Define the input layout
    D3D11_INPUT_ELEMENT_DESC layout[] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 0, D3D11_INPUT_PER_VERTEX_DATA, 0 },
        { "TEXCOORD", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 16, D3D11_INPUT_PER_VERTEX_DATA, 0 },
        { "VIEW", 0, DXGI_FORMAT_R32_UINT, 0, 24, D3D11_INPUT_PER_VERTEX_DATA, 0 },
    };
    UINT numElements = ARRAYSIZE(layout);

    // Create the input layout
    hr = m_pD3DRender->GetDevice()->CreateInputLayout(
        layout, numElements, &vshader[0], vshader.size(), &m_pVertexLayout
    );
    if (FAILED(hr)) {
        Error("CreateInputLayout %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    // Set the input layout
    m_pD3DRender->GetContext()->IASetInputLayout(m_pVertexLayout.Get());

    //
    // Create frame render CBuffer
    //
    struct FrameRenderBuffer {
        float encodingGamma;
        float _align0;
        float _align1;
        float _align2;
    };
    FrameRenderBuffer frameRenderStruct
        = { (float)(1.0 / Settings_Instance()->m_encodingGamma), 0.0f, 0.0f, 0.0f };
    m_pFrameRenderCBuffer = CreateBuffer(m_pD3DRender->GetDevice(), frameRenderStruct);

    //
    // Create vertex buffer
    //

    // Src texture has various geometry and we should use the part of the textures.
    // That part are defined by uv-coordinates of "bounds" passed to
    // IVRDriverDirectModeComponent::SubmitLayer. So we should update uv-coordinates for every
    // frames and layers.
    D3D11_BUFFER_DESC bd;
    ZeroMemory(&bd, sizeof(bd));
    bd.Usage = D3D11_USAGE_DYNAMIC;
    bd.ByteWidth = sizeof(SimpleVertex) * 8;
    bd.BindFlags = D3D11_BIND_VERTEX_BUFFER;
    bd.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;

    hr = m_pD3DRender->GetDevice()->CreateBuffer(&bd, NULL, &m_pVertexBuffer);
    if (FAILED(hr)) {
        Error("CreateBuffer 1 %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    // Set vertex buffer
    UINT stride = sizeof(SimpleVertex);
    UINT offset = 0;
    m_pD3DRender->GetContext()->IASetVertexBuffers(
        0, 1, m_pVertexBuffer.GetAddressOf(), &stride, &offset
    );

    //
    // Create index buffer
    //

    WORD indices[] = { 0, 1, 2, 0, 3, 1,

                       4, 5, 6, 4, 7, 5 };

    bd.Usage = D3D11_USAGE_DEFAULT;
    bd.ByteWidth = sizeof(indices);
    bd.BindFlags = D3D11_BIND_INDEX_BUFFER;
    bd.CPUAccessFlags = 0;

    D3D11_SUBRESOURCE_DATA InitData;
    ZeroMemory(&InitData, sizeof(InitData));
    InitData.pSysMem = indices;

    hr = m_pD3DRender->GetDevice()->CreateBuffer(&bd, &InitData, &m_pIndexBuffer);
    if (FAILED(hr)) {
        Error("CreateBuffer 2 %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    // Set index buffer
    m_pD3DRender->GetContext()->IASetIndexBuffer(m_pIndexBuffer.Get(), DXGI_FORMAT_R16_UINT, 0);

    // Set primitive topology
    m_pD3DRender->GetContext()->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

    // Create the sample state
    D3D11_SAMPLER_DESC sampDesc;
    ZeroMemory(&sampDesc, sizeof(sampDesc));
    sampDesc.Filter = D3D11_FILTER_ANISOTROPIC;
    sampDesc.AddressU = D3D11_TEXTURE_ADDRESS_WRAP;
    sampDesc.AddressV = D3D11_TEXTURE_ADDRESS_WRAP;
    sampDesc.AddressW = D3D11_TEXTURE_ADDRESS_WRAP;
    sampDesc.MaxAnisotropy = D3D11_REQ_MAXANISOTROPY;
    sampDesc.ComparisonFunc = D3D11_COMPARISON_NEVER;
    sampDesc.MinLOD = 0;
    sampDesc.MaxLOD = D3D11_FLOAT32_MAX;
    hr = m_pD3DRender->GetDevice()->CreateSamplerState(&sampDesc, &m_pSamplerLinear);
    if (FAILED(hr)) {
        Error("CreateSamplerState %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    //
    // Create alpha blend state
    // We need alpha blending to support layer.
    //

    // BlendState for first layer.
    // Some VR apps (like SteamVR Home beta) submit the texture that alpha is zero on all pixels.
    // So we need to ignore alpha of first layer.
    D3D11_BLEND_DESC BlendDesc;
    ZeroMemory(&BlendDesc, sizeof(BlendDesc));
    BlendDesc.AlphaToCoverageEnable = FALSE;
    BlendDesc.IndependentBlendEnable = FALSE;
    for (int i = 0; i < 8; i++) {
        BlendDesc.RenderTarget[i].BlendEnable = TRUE;
        BlendDesc.RenderTarget[i].SrcBlend = D3D11_BLEND_ONE;
        BlendDesc.RenderTarget[i].DestBlend = D3D11_BLEND_ZERO;
        BlendDesc.RenderTarget[i].BlendOp = D3D11_BLEND_OP_ADD;
        BlendDesc.RenderTarget[i].SrcBlendAlpha = D3D11_BLEND_ONE;
        BlendDesc.RenderTarget[i].DestBlendAlpha = D3D11_BLEND_ZERO;
        BlendDesc.RenderTarget[i].BlendOpAlpha = D3D11_BLEND_OP_ADD;
        BlendDesc.RenderTarget[i].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_RED
            | D3D11_COLOR_WRITE_ENABLE_GREEN | D3D11_COLOR_WRITE_ENABLE_BLUE;
    }

    hr = m_pD3DRender->GetDevice()->CreateBlendState(&BlendDesc, &m_pBlendStateFirst);
    if (FAILED(hr)) {
        Error("CreateBlendState %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    // BleandState for other layers than first.
    BlendDesc.AlphaToCoverageEnable = FALSE;
    BlendDesc.IndependentBlendEnable = FALSE;
    for (int i = 0; i < 8; i++) {
        BlendDesc.RenderTarget[i].BlendEnable = TRUE;
        BlendDesc.RenderTarget[i].SrcBlend = D3D11_BLEND_SRC_ALPHA;
        BlendDesc.RenderTarget[i].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
        BlendDesc.RenderTarget[i].BlendOp = D3D11_BLEND_OP_ADD;
        BlendDesc.RenderTarget[i].SrcBlendAlpha = D3D11_BLEND_ONE;
        BlendDesc.RenderTarget[i].DestBlendAlpha = D3D11_BLEND_ZERO;
        BlendDesc.RenderTarget[i].BlendOpAlpha = D3D11_BLEND_OP_ADD;
        BlendDesc.RenderTarget[i].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
    }

    hr = m_pD3DRender->GetDevice()->CreateBlendState(&BlendDesc, &m_pBlendState);
    if (FAILED(hr)) {
        Error("CreateBlendState %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    // Premultiplied alpha blend state for OpenXR layers without UNPREMULTIPLIED_ALPHA_BIT.
    for (int i = 0; i < 8; i++) {
        BlendDesc.RenderTarget[i].SrcBlend = D3D11_BLEND_ONE;
        BlendDesc.RenderTarget[i].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    }
    hr = m_pD3DRender->GetDevice()->CreateBlendState(&BlendDesc, &m_pBlendStatePremultiplied);
    if (FAILED(hr)) {
        Error("CreateBlendState premultiplied %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }

    m_pStagingTexture = compositionTexture;

    std::vector<uint8_t> quadShaderCSO(
        QUAD_SHADER_CSO_PTR, QUAD_SHADER_CSO_PTR + QUAD_SHADER_CSO_LEN
    );
    ComPtr<ID3D11VertexShader> quadVertexShader
        = CreateVertexShader(m_pD3DRender->GetDevice(), quadShaderCSO);

    const float grainFilterThreshold = Settings_Instance()->m_grainFilterThreshold;
    if (grainFilterThreshold > 0.f) {
        std::vector<uint8_t> grainLumaShaderCSO(
            GRAIN_LUMA_CSO_PTR, GRAIN_LUMA_CSO_PTR + GRAIN_LUMA_CSO_LEN
        );
        std::vector<uint8_t> grainMaskShaderCSO(
            GRAIN_MASK_CSO_PTR, GRAIN_MASK_CSO_PTR + GRAIN_MASK_CSO_LEN
        );
        std::vector<uint8_t> grainFilterShaderCSO(
            GRAIN_FILTER_CSO_PTR, GRAIN_FILTER_CSO_PTR + GRAIN_FILTER_CSO_LEN
        );
        const uint32_t width = Settings_Instance()->m_renderWidth;
        const uint32_t height = Settings_Instance()->m_renderHeight;
        ComPtr<ID3D11Texture2D> lumaTexture
            = CreateTexture(m_pD3DRender->GetDevice(), width, height, DXGI_FORMAT_R16_FLOAT);
        // One weight per 2x2 block.
        ComPtr<ID3D11Texture2D> maskTexture = CreateTexture(
            m_pD3DRender->GetDevice(), width / 2, height / 2, DXGI_FORMAT_R8_UNORM
        );
        ComPtr<ID3D11Texture2D> filteredTexture = CreateTexture(
            m_pD3DRender->GetDevice(), width, height, compositionTextureDesc.Format
        );
        struct GrainFilterParams {
            float threshold;
            float _padding[3];
        } grainFilterParams = { grainFilterThreshold / 255.f, { 0.f, 0.f, 0.f } };
        ComPtr<ID3D11Buffer> grainFilterBuffer
            = CreateBuffer(m_pD3DRender->GetDevice(), grainFilterParams);

        m_grainLumaPipeline = std::make_unique<RenderPipeline>(m_pD3DRender->GetDevice());
        m_grainLumaPipeline->Initialize(
            { m_pStagingTexture.Get() },
            quadVertexShader.Get(),
            grainLumaShaderCSO,
            lumaTexture.Get()
        );
        m_grainMaskPipeline = std::make_unique<RenderPipeline>(m_pD3DRender->GetDevice());
        m_grainMaskPipeline->Initialize(
            { lumaTexture.Get() },
            quadVertexShader.Get(),
            grainMaskShaderCSO,
            maskTexture.Get(),
            grainFilterBuffer.Get()
        );
        m_grainFilterPipeline = std::make_unique<RenderPipeline>(m_pD3DRender->GetDevice());
        m_grainFilterPipeline->Initialize(
            { m_pStagingTexture.Get(), maskTexture.Get() },
            quadVertexShader.Get(),
            grainFilterShaderCSO,
            filteredTexture.Get(),
            grainFilterBuffer.Get()
        );

        m_pStagingTexture = filteredTexture;
    }

    enableColorCorrection = Settings_Instance()->m_enableColorCorrection;
    if (enableColorCorrection) {
        std::vector<uint8_t> colorCorrectionShaderCSO(
            COLOR_CORRECTION_CSO_PTR, COLOR_CORRECTION_CSO_PTR + COLOR_CORRECTION_CSO_LEN
        );

        ComPtr<ID3D11Texture2D> colorCorrectedTexture = CreateTexture(
            m_pD3DRender->GetDevice(),
            Settings_Instance()->m_renderWidth,
            Settings_Instance()->m_renderHeight,
            Settings_Instance()->m_enableHdr ? DXGI_FORMAT_R16G16B16A16_FLOAT
                                             : DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        );

        // DEFAULT so the sliders can replace the constants on later frames.
        // IMMUTABLE would freeze the values from the moment streaming started.
        auto colorCorrectionStruct = colorCorrectionFromSettings();
        m_colorCorrectionBuffer = CreateBuffer(
            m_pD3DRender->GetDevice(), colorCorrectionStruct, D3D11_USAGE_DEFAULT
        );

        m_colorCorrectionPipeline = std::make_unique<RenderPipeline>(m_pD3DRender->GetDevice());
        m_colorCorrectionPipeline->Initialize(
            { m_pStagingTexture.Get() },
            quadVertexShader.Get(),
            colorCorrectionShaderCSO,
            colorCorrectedTexture.Get(),
            m_colorCorrectionBuffer.Get()
        );

        m_pStagingTexture = colorCorrectedTexture;
    }

    enableFFE = Settings_Instance()->m_enableFoveatedEncoding;
    if (enableFFE) {
        m_ffr = std::make_unique<FFR>(m_pD3DRender->GetDevice());
        m_ffr->Initialize(m_pStagingTexture.Get());

        m_pStagingTexture = m_ffr->GetOutputTexture();
    }

    if (Settings_Instance()->m_enableHdr) {
        std::vector<uint8_t> yuv420ShaderCSO(
            RGBTOYUV420_CSO_PTR, RGBTOYUV420_CSO_PTR + RGBTOYUV420_CSO_LEN
        );
        uint32_t texWidth, texHeight;
        GetEncodingResolution(&texWidth, &texHeight);

        ComPtr<ID3D11Texture2D> yuvTexture = CreateTexture(
            m_pD3DRender->GetDevice(),
            texWidth,
            texHeight,
            Settings_Instance()->m_use10bitEncoder ? DXGI_FORMAT_P010 : DXGI_FORMAT_NV12
        );

        struct YUVParams {
            float offset[4];
            float yCoeff[4];
            float uCoeff[4];
            float vCoeff[4];

            float renderWidth;
            float renderHeight;
            float _padding0;
            float _padding1;
        };

        // Bless this page for ending my stint of plugging in random values
        // from other projects:
        // https://kdashg.github.io/misc/colors/from-coeffs.html
        YUVParams paramStruct_bt2020_8bit_full
            = { { 0.0000000f, 0.5019608f, 0.5019608f, 0.0f }, // offset
                { 0.2627000f, 0.6780000f, 0.0593000f, 0.0f }, // yCoeff
                { -0.1390825f, -0.3589567f, 0.4980392f, 0.0f }, // uCoeff
                { 0.4980392f, -0.4579826f, -0.0400566f, 0.0f }, // vCoeff
                (float)texWidth,
                (float)texHeight,
                0.0,
                0.0 };

        YUVParams paramStruct_bt2020_10bit_full
            = { { 0.0000000f, 0.5004888f, 0.5004888f, 0.0f }, // offset
                { 0.2627000f, 0.6780000f, 0.0593000f, 0.0f }, // yCoeff
                { -0.1394936f, -0.3600177f, 0.4995112f, 0.0f }, // uCoeff
                { 0.4995112f, -0.4593363f, -0.0401750f, 0.0f }, // vCoeff
                (float)texWidth,
                (float)texHeight,
                0.0,
                0.0 };

        const YUVParams& paramStruct = Settings_Instance()->m_use10bitEncoder
            ? paramStruct_bt2020_10bit_full
            : paramStruct_bt2020_8bit_full;

        ComPtr<ID3D11Buffer> paramBuffer = CreateBuffer(m_pD3DRender->GetDevice(), paramStruct);

        m_yuvPipeline = std::make_unique<RenderPipelineYUV>(m_pD3DRender->GetDevice());
        m_yuvPipeline->Initialize(
            { m_pStagingTexture.Get() },
            quadVertexShader.Get(),
            yuv420ShaderCSO,
            yuvTexture.Get(),
            paramBuffer.Get()
        );

        m_pStagingTexture = yuvTexture;
    }

    Debug("Staging Texture created\n");

    return true;
}

void FrameRender::SetViewParams(
    vr::HmdRect2_t projLeft,
    vr::HmdMatrix34_t eyeToHeadLeft,
    vr::HmdRect2_t projRight,
    vr::HmdMatrix34_t eyeToHeadRight
) {
    m_viewProj[0] = projLeft;
    m_eyeToHead[0] = eyeToHeadLeft;
    m_viewProj[1] = projRight;
    m_eyeToHead[1] = eyeToHeadRight;
}

bool FrameRender::RenderFrame(
    ID3D11Texture2D* pTexture[][2],
    vr::VRTextureBounds_t bounds[][2],
    vr::HmdMatrix34_t poses[],
    int layerCount,
    bool recentering,
    uint64_t targetTimestampNs,
    const std::string& message,
    const std::string& debugText,
    const FrameQuadOverlay* quads,
    int quadCount,
    const FrameEyeView* eyeViews
) {
    // Set render target
    m_pD3DRender->GetContext()->OMSetRenderTargets(1, m_pRenderTargetView.GetAddressOf(), NULL);

    m_pD3DRender->GetContext()->OMSetDepthStencilState(m_depthStencilState.Get(), 0);

    // Clear the back buffer
    m_pD3DRender->GetContext()->ClearRenderTargetView(
        m_pRenderTargetView.Get(), DirectX::Colors::MidnightBlue
    );

    // Overlay recentering texture on top of all layers.
    int recenterLayer = -1;
    if (recentering) {
        recenterLayer = layerCount;
        layerCount++;
    }

    // Set up our projection, HMD, and HMD-to-eye transforms once
    const auto nearZ = 0.001f;
    const auto farZ = 1.0f;
    DirectX::XMMATRIX projectionMatL = DirectX::XMMatrixPerspectiveOffCenterRH(
        m_viewProj[0].vTopLeft.v[0] * nearZ,
        m_viewProj[0].vBottomRight.v[0] * nearZ,
        -m_viewProj[0].vTopLeft.v[1] * nearZ,
        -m_viewProj[0].vBottomRight.v[1] * nearZ,
        nearZ,
        farZ
    );
    DirectX::XMMATRIX projectionMatR = DirectX::XMMatrixPerspectiveOffCenterRH(
        m_viewProj[1].vTopLeft.v[0] * nearZ,
        m_viewProj[1].vBottomRight.v[0] * nearZ,
        -m_viewProj[1].vTopLeft.v[1] * nearZ,
        -m_viewProj[1].vBottomRight.v[1] * nearZ,
        nearZ,
        farZ
    );
    DirectX::XMMATRIX hmdToEyeMatL
        = DirectX::XMMatrixInverse(nullptr, HmdMatrix_AsDxMatPosOnly(m_eyeToHead[0]));
    DirectX::XMMATRIX hmdToEyeMatR
        = DirectX::XMMatrixInverse(nullptr, HmdMatrix_AsDxMatPosOnly(m_eyeToHead[1]));
    DirectX::XMMATRIX hmdPoseForTargetTs = (layerCount > 0 && poses != nullptr)
        ? HmdMatrix_AsDxMatOrientOnly(poses[0]) // Set to HmdMatrix_AsDxMat to debug the rendering
        : DirectX::XMMatrixIdentity();

    // I think the negative Y basis is a handedness thing?
    DirectX::XMMATRIX identityMat = DirectX::XMLoadFloat4x4(&_identityMat);

    for (int i = 0; i < layerCount; i++) {
        ID3D11Texture2D* textures[2];
        vr::VRTextureBounds_t bound[2];

        if (i == recenterLayer) {
            textures[0] = (ID3D11Texture2D*)m_recenterTexture.Get();
            textures[1] = (ID3D11Texture2D*)m_recenterTexture.Get();
            bound[0].uMin = bound[0].vMin = bound[1].uMin = bound[1].vMin = 0.0f;
            bound[0].uMax = bound[0].vMax = bound[1].uMax = bound[1].vMax = 1.0f;
        } else {
            textures[0] = pTexture[i][0];
            textures[1] = pTexture[i][1];
            bound[0] = bounds[i][0];
            bound[1] = bounds[i][1];
        }
        if (textures[0] == NULL || textures[1] == NULL) {
            Debug(
                "Ignore NULL layer. layer=%d/%d%s%s\n",
                i,
                layerCount,
                recentering ? L" (recentering)" : L"",
                !message.empty() ? L" (message)" : L""
            );
            continue;
        }

        DXGI_FORMAT leftFormat;
        DXGI_FORMAT rightFormat;
        auto leftView = GetInputView(textures[0], leftFormat);
        auto rightView = GetInputView(textures[1], rightFormat);
        if (!leftView || !rightView) {
            return false;
        }

        if (i == 0) {
            m_pD3DRender->GetContext()->OMSetBlendState(m_pBlendStateFirst.Get(), NULL, 0xffffffff);
        } else {
            m_pD3DRender->GetContext()->OMSetBlendState(m_pBlendState.Get(), NULL, 0xffffffff);
        }

        const uint32_t inputColorAdjust = InputColorAdjust(leftFormat);

        //
        // Update uv-coordinates in vertex buffer according to bounds.
        //

        DirectX::XMMATRIX framePose
            = (i == recenterLayer) ? identityMat : HmdMatrix_AsDxMatOrientOnly(poses[i]);
        DirectX::XMMATRIX framePoseInv = DirectX::XMMatrixInverse(nullptr, framePose);

        // framePose is the position of the layer in space, ie an identity matrix
        // would place the quad perpendicular in the floor at 0,0,0
        DirectX::XMMATRIX viewMatDiff
            = DirectX::XMMatrixInverse(nullptr, hmdPoseForTargetTs * framePoseInv);

        DirectX::XMMATRIX transformMatL = viewMatDiff * hmdToEyeMatL * projectionMatL;
        DirectX::XMMATRIX transformMatR = viewMatDiff * hmdToEyeMatR * projectionMatR;

        if (i == recenterLayer) {
            transformMatL = identityMat;
            transformMatR = identityMat;
        }

        const auto depth = 700.0f;
        const auto m = 1.0f;
        DirectX::XMFLOAT4 vertsL[4];
        DirectX::XMFLOAT4 vertsR[4];

        DirectX::XMVECTORF32 vertsL_VF32[4]
            = { { { { -1.0f * -m_viewProj[0].vTopLeft.v[0] * depth * m,
                      1.0f * -m_viewProj[0].vTopLeft.v[1] * depth * m,
                      -depth,
                      1.0f } } },
                { { { 1.0f * m_viewProj[0].vBottomRight.v[0] * depth * m,
                      -1.0f * m_viewProj[0].vBottomRight.v[1] * depth * m,
                      -depth,
                      1.0f } } },
                { { { 1.0f * m_viewProj[0].vBottomRight.v[0] * depth * m,
                      1.0f * -m_viewProj[0].vTopLeft.v[1] * depth * m,
                      -depth,
                      1.0f } } },
                { { { -1.0f * -m_viewProj[0].vTopLeft.v[0] * depth * m,
                      -1.0f * m_viewProj[0].vBottomRight.v[1] * depth * m,
                      -depth,
                      1.0f } } } };

        for (int i = 0; i < 4; i++) {
            DirectX::XMStoreFloat4(
                &vertsL[i], DirectX::XMVector3Transform(vertsL_VF32[i], transformMatL)
            );
        }

        DirectX::XMVECTORF32 vertsR_VF32[4]
            = { { { { -1.0f * -m_viewProj[1].vTopLeft.v[0] * depth * m,
                      1.0f * -m_viewProj[1].vTopLeft.v[1] * depth * m,
                      -depth,
                      1.0f } } },
                { { { 1.0f * m_viewProj[1].vBottomRight.v[0] * depth * m,
                      -1.0f * m_viewProj[1].vBottomRight.v[1] * depth * m,
                      -depth,
                      1.0f } } },
                { { { 1.0f * m_viewProj[1].vBottomRight.v[0] * depth * m,
                      1.0f * -m_viewProj[1].vTopLeft.v[1] * depth * m,
                      -depth,
                      1.0f } } },
                { { { -1.0f * -m_viewProj[1].vTopLeft.v[0] * depth * m,
                      -1.0f * m_viewProj[1].vBottomRight.v[1] * depth * m,
                      -depth,
                      1.0f } } } };

        for (int i = 0; i < 4; i++) {
            DirectX::XMStoreFloat4(
                &vertsR[i], DirectX::XMVector3Transform(vertsR_VF32[i], transformMatR)
            );
        }

        // We discard the z value because we never want any clipping,
        // but we do want the w value for perspective correction.
        SimpleVertex vertices[] = {
            // Left View
            { DirectX::XMFLOAT4(vertsL[0].x, vertsL[0].y, 0.5, vertsL[0].w),
              DirectX::XMFLOAT2(bound[0].uMin, bound[0].vMax),
              0 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsL[1].x, vertsL[1].y, 0.5, vertsL[1].w),
              DirectX::XMFLOAT2(bound[0].uMax, bound[0].vMin),
              0 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsL[2].x, vertsL[2].y, 0.5, vertsL[2].w),
              DirectX::XMFLOAT2(bound[0].uMax, bound[0].vMax),
              0 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsL[3].x, vertsL[3].y, 0.5, vertsL[3].w),
              DirectX::XMFLOAT2(bound[0].uMin, bound[0].vMin),
              0 + (inputColorAdjust * 2) },
            // Right View
            { DirectX::XMFLOAT4(vertsR[0].x, vertsR[0].y, 0.5, vertsR[0].w),
              DirectX::XMFLOAT2(bound[1].uMin, bound[1].vMax),
              1 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsR[1].x, vertsR[1].y, 0.5, vertsR[1].w),
              DirectX::XMFLOAT2(bound[1].uMax, bound[1].vMin),
              1 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsR[2].x, vertsR[2].y, 0.5, vertsR[2].w),
              DirectX::XMFLOAT2(bound[1].uMax, bound[1].vMax),
              1 + (inputColorAdjust * 2) },
            { DirectX::XMFLOAT4(vertsR[3].x, vertsR[3].y, 0.5, vertsR[3].w),
              DirectX::XMFLOAT2(bound[1].uMin, bound[1].vMin),
              1 + (inputColorAdjust * 2) },
        };

        D3D11_MAPPED_SUBRESOURCE mapped = { 0 };
        const HRESULT hr = m_pD3DRender->GetContext()->Map(
            m_pVertexBuffer.Get(), 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped
        );
        if (FAILED(hr)) {
            Error("Map %p %ls\n", hr, GetErrorStr(hr).c_str());
            return false;
        }
        memcpy(mapped.pData, vertices, sizeof(vertices));

        m_pD3DRender->GetContext()->Unmap(m_pVertexBuffer.Get(), 0);

        // Set the input layout
        m_pD3DRender->GetContext()->IASetInputLayout(m_pVertexLayout.Get());

        //
        // Set buffers
        //

        UINT stride = sizeof(SimpleVertex);
        UINT offset = 0;
        m_pD3DRender->GetContext()->IASetVertexBuffers(
            0, 1, m_pVertexBuffer.GetAddressOf(), &stride, &offset
        );

        m_pD3DRender->GetContext()->IASetIndexBuffer(m_pIndexBuffer.Get(), DXGI_FORMAT_R16_UINT, 0);
        m_pD3DRender->GetContext()->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        m_pD3DRender->GetContext()->PSSetConstantBuffers(
            0, 1, m_pFrameRenderCBuffer.GetAddressOf()
        );

        //
        // Set shaders
        //

        m_pD3DRender->GetContext()->VSSetShader(m_pVertexShader.Get(), nullptr, 0);
        m_pD3DRender->GetContext()->PSSetShader(m_pPixelShader.Get(), nullptr, 0);

        ID3D11ShaderResourceView* shaderResourceView[2] = { leftView.Get(), rightView.Get() };
        m_pD3DRender->GetContext()->PSSetShaderResources(0, 2, shaderResourceView);

        m_pD3DRender->GetContext()->PSSetSamplers(0, 1, m_pSamplerLinear.GetAddressOf());

        //
        // Draw
        //

        // Left eye
        m_pD3DRender->GetContext()->RSSetViewports(1, &m_viewportL);
        m_pD3DRender->GetContext()->RSSetScissorRects(1, &m_scissorL);
        m_pD3DRender->GetContext()->DrawIndexed(VERTEX_INDEX_COUNT / 2, 0, 0);

        // Right eye
        m_pD3DRender->GetContext()->RSSetViewports(1, &m_viewportR);
        m_pD3DRender->GetContext()->RSSetScissorRects(1, &m_scissorR);
        m_pD3DRender->GetContext()->DrawIndexed(
            VERTEX_INDEX_COUNT / 2, (VERTEX_INDEX_COUNT / 2), 0
        );
    }

    // Render optional stereo quad overlays (HUDs, menus, splash screens) on top of projection
    // layers before post-processing.
    if (quads && quadCount > 0 && eyeViews) {
        auto quat_rotate = [](const float q[4], const float v[3], float out[3]) {
            const float tx = 2.0f * (q[1] * v[2] - q[2] * v[1]);
            const float ty = 2.0f * (q[2] * v[0] - q[0] * v[2]);
            const float tz = 2.0f * (q[0] * v[1] - q[1] * v[0]);
            out[0] = v[0] + q[3] * tx + (q[1] * tz - q[2] * ty);
            out[1] = v[1] + q[3] * ty + (q[2] * tx - q[0] * tz);
            out[2] = v[2] + q[3] * tz + (q[0] * ty - q[1] * tx);
        };
        auto* ctx = m_pD3DRender->GetContext();
        ctx->IASetInputLayout(m_pVertexLayout.Get());
        UINT stride = sizeof(SimpleVertex);
        UINT offset = 0;
        ctx->IASetVertexBuffers(0, 1, m_pVertexBuffer.GetAddressOf(), &stride, &offset);
        ctx->IASetIndexBuffer(m_pIndexBuffer.Get(), DXGI_FORMAT_R16_UINT, 0);
        ctx->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx->PSSetConstantBuffers(0, 1, m_pFrameRenderCBuffer.GetAddressOf());
        ctx->VSSetShader(m_pVertexShader.Get(), nullptr, 0);
        ctx->PSSetShader(m_pPixelShader.Get(), nullptr, 0);
        ctx->PSSetSamplers(0, 1, m_pSamplerLinear.GetAddressOf());

        for (int q = 0; q < quadCount; ++q) {
            const auto& quad = quads[q];
            if (!quad.texture || quad.size[0] <= 0.0f || quad.size[1] <= 0.0f) {
                continue;
            }
            DXGI_FORMAT quadFormat;
            auto quadView = GetInputView(quad.texture, quadFormat);
            if (!quadView) {
                continue;
            }
            ID3D11BlendState* blend = !quad.blendAlpha
                ? m_pBlendStateFirst.Get()
                : (quad.premultipliedAlpha ? m_pBlendStatePremultiplied.Get()
                                           : m_pBlendState.Get());
            ctx->OMSetBlendState(blend, NULL, 0xffffffff);
            ID3D11ShaderResourceView* srvs[2] = { quadView.Get(), quadView.Get() };
            ctx->PSSetShaderResources(0, 2, srvs);

            const float hw = quad.size[0] * 0.5f;
            const float hh = quad.size[1] * 0.5f;
            // Matches FrameRender's index order (0=BL, 1=TR, 2=BR, 3=TL).
            const float localCorners[4][3] = {
                { -hw, -hh, 0.0f },
                {  hw,  hh, 0.0f },
                {  hw, -hh, 0.0f },
                { -hw,  hh, 0.0f },
            };
            const DirectX::XMFLOAT2 uvs[4] = {
                { quad.bounds.uMin, quad.bounds.vMax },
                { quad.bounds.uMax, quad.bounds.vMin },
                { quad.bounds.uMax, quad.bounds.vMax },
                { quad.bounds.uMin, quad.bounds.vMin },
            };
            float headCorners[4][3];
            for (int c = 0; c < 4; ++c) {
                float rot[3];
                quat_rotate(quad.orientation, localCorners[c], rot);
                headCorners[c][0] = rot[0] + quad.position[0];
                headCorners[c][1] = rot[1] + quad.position[1];
                headCorners[c][2] = rot[2] + quad.position[2];
            }

            const uint32_t viewFlags = InputColorAdjust(quadFormat) * 2;
            for (int eye = 0; eye < 2; ++eye) {
                if ((quad.eyeVisibility == 1 && eye != 0)
                    || (quad.eyeVisibility == 2 && eye != 1)) {
                    continue;
                }
                const auto& ev = eyeViews[eye];
                const float tanL = std::tan(ev.fov[0]);
                const float tanR = std::tan(ev.fov[1]);
                const float tanU = std::tan(ev.fov[2]);
                const float tanD = std::tan(ev.fov[3]);
                const float spanX = tanR - tanL;
                const float spanY = tanU - tanD;
                if (std::abs(spanX) < 1e-4f || std::abs(spanY) < 1e-4f) {
                    continue;
                }
                const float invEyeQ[4]
                    = { -ev.orientation[0], -ev.orientation[1], -ev.orientation[2], ev.orientation[3] };
                SimpleVertex verts[4];
                bool allInFront = true;
                for (int c = 0; c < 4; ++c) {
                    const float rel[3] = {
                        headCorners[c][0] - ev.position[0],
                        headCorners[c][1] - ev.position[1],
                        headCorners[c][2] - ev.position[2],
                    };
                    float pEye[3];
                    quat_rotate(invEyeQ, rel, pEye);
                    const float w = -pEye[2];
                    if (w <= 0.001f) {
                        allInFront = false;
                        break;
                    }
                    const float cx = (2.0f * pEye[0] - (tanR + tanL) * w) / spanX;
                    const float cy = (2.0f * pEye[1] - (tanU + tanD) * w) / spanY;
                    verts[c] = { DirectX::XMFLOAT4(cx, cy, 0.5f * w, w), uvs[c], viewFlags };
                }
                if (!allInFront) {
                    continue;
                }
                D3D11_MAPPED_SUBRESOURCE mapped = { 0 };
                if (FAILED(ctx->Map(m_pVertexBuffer.Get(), 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped))) {
                    continue;
                }
                memcpy(mapped.pData, verts, sizeof(verts));
                ctx->Unmap(m_pVertexBuffer.Get(), 0);
                ctx->RSSetViewports(1, eye == 0 ? &m_viewportL : &m_viewportR);
                ctx->RSSetScissorRects(1, eye == 0 ? &m_scissorL : &m_scissorR);
                ctx->DrawIndexed(VERTEX_INDEX_COUNT / 2, 0, 0);
            }
        }
    }

    // Unbind input views so the immediate context does not retain a retired swapchain texture.
    ID3D11ShaderResourceView* unbound[2] = { nullptr, nullptr };
    m_pD3DRender->GetContext()->PSSetShaderResources(0, 2, unbound);

    // Restore full viewport/scissor rect for the rest
    m_pD3DRender->GetContext()->RSSetViewports(1, &m_viewport);
    m_pD3DRender->GetContext()->RSSetScissorRects(1, &m_scissor);

    RunPostPasses(targetTimestampNs);

    return true;
}

void FrameRender::EvictInputView(ID3D11Texture2D* texture) {
    if (!texture) {
        return;
    }
    for (auto& entry : m_inputViews) {
        if (entry.texture == texture) {
            entry = {};
        }
    }
}

ComPtr<ID3D11ShaderResourceView> FrameRender::GetInputView(
    ID3D11Texture2D* texture, DXGI_FORMAT& format
) {
    for (const auto& entry : m_inputViews) {
        if (entry.texture == texture) {
            format = entry.format;
            return entry.view;
        }
    }

    D3D11_TEXTURE2D_DESC textureDesc;
    texture->GetDesc(&textureDesc);
    DXGI_FORMAT srvFormat = textureDesc.Format;
    switch (srvFormat) {
    case DXGI_FORMAT_R8G8B8A8_TYPELESS:
        srvFormat = DXGI_FORMAT_R8G8B8A8_UNORM_SRGB;
        break;
    case DXGI_FORMAT_B8G8R8A8_TYPELESS:
        srvFormat = DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
        break;
    case DXGI_FORMAT_R16G16B16A16_TYPELESS:
        srvFormat = DXGI_FORMAT_R16G16B16A16_FLOAT;
        break;
    case DXGI_FORMAT_R10G10B10A2_TYPELESS:
        srvFormat = DXGI_FORMAT_R10G10B10A2_UNORM;
        break;
    case DXGI_FORMAT_R32_TYPELESS:
        srvFormat = DXGI_FORMAT_R32_FLOAT;
        break;
    default:
        break;
    }
    D3D11_SHADER_RESOURCE_VIEW_DESC desc = {};
    desc.Format = srvFormat;
    desc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
    desc.Texture2D.MipLevels = 1;
    ComPtr<ID3D11ShaderResourceView> view;
    const HRESULT hr = m_pD3DRender->GetDevice()->CreateShaderResourceView(texture, &desc, &view);
    if (FAILED(hr)) {
        Error("CreateShaderResourceView %p %ls\n", hr, GetErrorStr(hr).c_str());
        return {};
    }
    format = desc.Format;
    m_inputViews[m_nextInputView] = { texture, format, view };
    m_nextInputView = (m_nextInputView + 1) % m_inputViews.size();
    return view;
}

bool FrameRender::RenderPicture(ID3D11Texture2D* texture, uint64_t targetTimestampNs) {
    if (!texture) {
        return false;
    }
    auto* context = m_pD3DRender->GetContext();

    DXGI_FORMAT format;
    auto view = GetInputView(texture, format);
    if (!view) {
        return false;
    }

    // One quad over the whole target in clip space, drawn by the first view's shader path.
    const uint32_t view0 = InputColorAdjust(format) * 2;
    SimpleVertex vertices[] = {
        { DirectX::XMFLOAT4(-1.f, -1.f, 0.5f, 1.f), DirectX::XMFLOAT2(0.f, 1.f), view0 },
        { DirectX::XMFLOAT4(1.f, 1.f, 0.5f, 1.f), DirectX::XMFLOAT2(1.f, 0.f), view0 },
        { DirectX::XMFLOAT4(1.f, -1.f, 0.5f, 1.f), DirectX::XMFLOAT2(1.f, 1.f), view0 },
        { DirectX::XMFLOAT4(-1.f, 1.f, 0.5f, 1.f), DirectX::XMFLOAT2(0.f, 0.f), view0 },
    };
    D3D11_MAPPED_SUBRESOURCE mapped = { 0 };
    HRESULT hr = context->Map(m_pVertexBuffer.Get(), 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped);
    if (FAILED(hr)) {
        Error("Map %p %ls\n", hr, GetErrorStr(hr).c_str());
        return false;
    }
    memcpy(mapped.pData, vertices, sizeof(vertices));
    context->Unmap(m_pVertexBuffer.Get(), 0);

    context->OMSetRenderTargets(1, m_pRenderTargetView.GetAddressOf(), NULL);
    context->OMSetDepthStencilState(m_depthStencilState.Get(), 0);
    context->OMSetBlendState(m_pBlendStateFirst.Get(), NULL, 0xffffffff);
    context->RSSetViewports(1, &m_viewport);
    context->RSSetScissorRects(1, &m_scissor);

    UINT stride = sizeof(SimpleVertex);
    UINT offset = 0;
    context->IASetInputLayout(m_pVertexLayout.Get());
    context->IASetVertexBuffers(0, 1, m_pVertexBuffer.GetAddressOf(), &stride, &offset);
    context->IASetIndexBuffer(m_pIndexBuffer.Get(), DXGI_FORMAT_R16_UINT, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->PSSetConstantBuffers(0, 1, m_pFrameRenderCBuffer.GetAddressOf());
    context->VSSetShader(m_pVertexShader.Get(), nullptr, 0);
    context->PSSetShader(m_pPixelShader.Get(), nullptr, 0);
    ID3D11ShaderResourceView* views[2] = { view.Get(), view.Get() };
    context->PSSetShaderResources(0, 2, views);
    context->PSSetSamplers(0, 1, m_pSamplerLinear.GetAddressOf());
    context->DrawIndexed(VERTEX_INDEX_COUNT / 2, 0, 0);

    ID3D11ShaderResourceView* unbound[2] = { nullptr, nullptr };
    context->PSSetShaderResources(0, 2, unbound);

    RunPostPasses(targetTimestampNs);

    return true;
}

uint32_t FrameRender::InputColorAdjust(DXGI_FORMAT format) const {
    uint32_t inputColorAdjust = 0;
    if (Settings_Instance()->m_enableHdr) {
        if (format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB || format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            || format == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB) {
            inputColorAdjust = 1; // do sRGB manually
        }
        if (Settings_Instance()->m_forceHdrSrgbCorrection) {
            inputColorAdjust = 1;
        }
        if (Settings_Instance()->m_clampHdrExtendedRange) {
            inputColorAdjust |= 0x10; // Clamp values to 0.0 to 1.0
        }
    } else {
        if (format != DXGI_FORMAT_R8G8B8A8_UNORM_SRGB && format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            && format != DXGI_FORMAT_B8G8R8X8_UNORM_SRGB) {
            inputColorAdjust = 2; // undo sRGB?

            if (Settings_Instance()->m_forceHdrSrgbCorrection) {
                inputColorAdjust = 0;
            }
        }

        if (Settings_Instance()->m_clampHdrExtendedRange) {
            inputColorAdjust |= 0x10; // Clamp values to 0.0 to 1.0
        }
    }
    return inputColorAdjust;
}

void FrameRender::RunPostPasses(uint64_t targetTimestampNs) {
    if (m_grainFilterPipeline) {
        m_grainLumaPipeline->Render();
        m_grainMaskPipeline->Render();
        m_grainFilterPipeline->Render();
    }
    if (enableColorCorrection) {
        // enabled == 0 means the switch was turned off and SteamVR has not restarted yet.
        // Keep the constants already in the buffer so the picture does not jump backward.
        const auto live = GetColorCorrection();
        if (live.enabled) {
            auto colorCorrectionStruct = colorCorrectionFromLive(live);
            static_assert(
                sizeof(colorCorrectionStruct) <= sizeof(m_lastColorCorrectionBytes),
                "ColorCorrectionConstants exceeds cached byte buffer"
            );
            if (!m_colorCorrectionUploaded
                || std::memcmp(
                       m_lastColorCorrectionBytes,
                       &colorCorrectionStruct,
                       sizeof(colorCorrectionStruct)
                   ) != 0) {
                UpdateBuffer(
                    m_pD3DRender->GetContext(),
                    m_colorCorrectionBuffer.Get(),
                    &colorCorrectionStruct
                );
                std::memcpy(
                    m_lastColorCorrectionBytes,
                    &colorCorrectionStruct,
                    sizeof(colorCorrectionStruct)
                );
                m_colorCorrectionUploaded = true;
            }
        }
        m_colorCorrectionPipeline->Render();
    }

    if (enableFFE) {
        m_ffr->Render(targetTimestampNs);
    }

    if (Settings_Instance()->m_enableHdr) {
        m_yuvPipeline->Render();
    }

    m_pD3DRender->GetContext()->Flush();
}

ComPtr<ID3D11Texture2D> FrameRender::GetTexture() { return m_pStagingTexture; }

void FrameRender::GetEncodingResolution(uint32_t* width, uint32_t* height) {
    if (enableFFE) {
        m_ffr->GetOptimizedResolution(width, height);
    } else {
        *width = Settings_Instance()->m_renderWidth;
        *height = Settings_Instance()->m_renderHeight;
    }
}

bool FrameRender::GetFoveationCenterShifts(uint64_t targetTimestampNs, float shifts[2][2]) {
    return enableFFE && m_ffr && m_ffr->GetRenderedCenterShifts(targetTimestampNs, shifts);
}
