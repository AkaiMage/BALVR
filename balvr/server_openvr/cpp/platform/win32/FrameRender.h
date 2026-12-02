#pragma once

#include <array>
#include <memory>
#include <optional>
#include <stdint.h>
#include <string>

#include <d3d11.h>
#include <d3dcompiler.h>
#include <directxcolors.h>
#include <directxmath.h>
#include <wrl.h>

#include <cinttypes>
#include <dxgi.h>
#include <unknwn.h>
#include <windows.h>

#include "FFR.h"
#include "balvr_server/openvr_driver_wrap.h"
#include "d3d-render-utils/RenderPipelineYUV.h"
#include "shared/d3drender.h"

#define GPU_PRIORITY_VAL 7

using Microsoft::WRL::ComPtr;

template <class T> class ComQIPtr : public ComPtr<T> {

public:
    inline ComQIPtr(IUnknown* unk) {
        this->ptr_ = nullptr;
        unk->QueryInterface(__uuidof(T), (void**)this->GetAddressOf());
    }

    inline ComPtr<T>& operator=(IUnknown* unk) {
        ComPtr<T>::Clear();
        unk->QueryInterface(__uuidof(T), (void**)this->GetAddressOf());
        return *this;
    }
};

struct FrameQuadOverlay {
    ID3D11Texture2D* texture;
    vr::VRTextureBounds_t bounds;
    // Quad pose relative to the head (VIEW space): position (x, y, z) and orientation (x, y, z, w).
    float position[3];
    float orientation[4];
    float size[2];
    // 0 = both eyes, 1 = left eye only, 2 = right eye only.
    uint8_t eyeVisibility;
    bool blendAlpha;
    bool premultipliedAlpha;
};

struct FrameEyeView {
    float position[3];
    float orientation[4];
    // OpenXR FOV angles in radians: left, right, up, down.
    float fov[4];
};

class FrameRender {
public:
    FrameRender(std::shared_ptr<CD3DRender> pD3DRender);
    virtual ~FrameRender();

    bool Startup();
    // Drops the composition target so the next Startup builds it for the current settings.
    void Reset();
    void SetViewParams(
        vr::HmdRect2_t projLeft,
        vr::HmdMatrix34_t eyeToHeadLeft,
        vr::HmdRect2_t projRight,
        vr::HmdMatrix34_t eyeToHeadRight
    );
    bool RenderFrame(
        ID3D11Texture2D* pTexture[][2],
        vr::VRTextureBounds_t bounds[][2],
        vr::HmdMatrix34_t poses[],
        int layerCount,
        bool recentering,
        uint64_t targetTimestampNs,
        const std::string& message,
        const std::string& debugText,
        const FrameQuadOverlay* quads = nullptr,
        int quadCount = 0,
        const FrameEyeView* eyeViews = nullptr
    );
    // Draws one texture over the whole target, then runs the same color, foveation, and HDR
    // passes as RenderFrame.
    bool RenderPicture(ID3D11Texture2D* texture, uint64_t targetTimestampNs);
    void GetEncodingResolution(uint32_t* width, uint32_t* height);
    // Foveation center shifts [eye][axis] used to render targetTimestampNs. False without
    // foveated encoding or when the last rendered frame has another timestamp.
    bool GetFoveationCenterShifts(uint64_t targetTimestampNs, float shifts[2][2]);

    // Drops any cached shader view for `texture` so a retired swapchain image is not kept alive.
    void EvictInputView(ID3D11Texture2D* texture);
    ComPtr<ID3D11Texture2D> GetTexture();

private:
    bool Initialize();
    ComPtr<ID3D11ShaderResourceView> GetInputView(ID3D11Texture2D* texture, DXGI_FORMAT& format);
    struct InputView {
        ID3D11Texture2D* texture = nullptr;
        DXGI_FORMAT format = DXGI_FORMAT_UNKNOWN;
        ComPtr<ID3D11ShaderResourceView> view;
    };
    // The view retains its resource; bound the number of retired swap textures it can keep alive.
    std::array<InputView, 32> m_inputViews;
    size_t m_nextInputView = 0;

    // Shader flags that bring a texture of `format` into the composition's color space.
    uint32_t InputColorAdjust(DXGI_FORMAT format) const;
    // Color correction, foveation, and HDR conversion of the composed target.
    void RunPostPasses(uint64_t targetTimestampNs);

    std::shared_ptr<CD3DRender> m_pD3DRender;
    ComPtr<ID3D11Texture2D> m_pStagingTexture;

    ComPtr<ID3D11VertexShader> m_pVertexShader;
    ComPtr<ID3D11PixelShader> m_pPixelShader;

    ComPtr<ID3D11InputLayout> m_pVertexLayout;
    ComPtr<ID3D11Buffer> m_pVertexBuffer;
    ComPtr<ID3D11Buffer> m_pIndexBuffer;
    ComPtr<ID3D11Buffer> m_pFrameRenderCBuffer;

    ComPtr<ID3D11SamplerState> m_pSamplerLinear;

    ComPtr<ID3D11RenderTargetView> m_pRenderTargetView;
    ComPtr<ID3D11DepthStencilState> m_depthStencilState;

    D3D11_VIEWPORT m_viewportL, m_viewportR, m_viewport;
    D3D11_RECT m_scissorL, m_scissorR, m_scissor;

    ComPtr<ID3D11BlendState> m_pBlendStateFirst;
    ComPtr<ID3D11BlendState> m_pBlendState;
    ComPtr<ID3D11BlendState> m_pBlendStatePremultiplied;

    ComPtr<ID3D11Resource> m_recenterTexture;
    ComPtr<ID3D11ShaderResourceView> m_recenterResourceView;
    ComPtr<ID3D11Resource> m_messageBGTexture;
    ComPtr<ID3D11ShaderResourceView> m_messageBGResourceView;

    vr::HmdRect2_t m_viewProj[2];
    vr::HmdMatrix34_t m_eyeToHead[2];

    struct SimpleVertex {
        DirectX::XMFLOAT4 Pos;
        DirectX::XMFLOAT2 Tex;
        uint32_t View;
    };
    // Parameter for Draw method. 2-triangles for both eyes.
    static const int VERTEX_INDEX_COUNT = 12;

    // Run first on the composed frame, before color correction can sharpen the grain: brightness,
    // then where it looks like grain at half resolution, then the filter there.
    struct GrainStage {
        std::unique_ptr<d3d_render_utils::RenderPipeline> luma;
        std::unique_ptr<d3d_render_utils::RenderPipeline> mask;
        std::unique_ptr<d3d_render_utils::RenderPipeline> filter;
    };
    struct ColorCorrectionStage {
        std::unique_ptr<d3d_render_utils::RenderPipeline> pipeline;
        ComPtr<ID3D11Buffer> buffer;
        bool uploaded = false;
        uint8_t lastBytes[64] = {};
    };

    std::optional<GrainStage> m_grain;
    std::optional<ColorCorrectionStage> m_colorCorrection;
    std::unique_ptr<FFR> m_ffr;
    std::unique_ptr<d3d_render_utils::RenderPipelineYUV> m_yuvPipeline;

    static bool SetGpuPriority(ID3D11Device* device) {
        typedef enum _D3DKMT_SCHEDULINGPRIORITYCLASS {
            D3DKMT_SCHEDULINGPRIORITYCLASS_IDLE,
            D3DKMT_SCHEDULINGPRIORITYCLASS_BELOW_NORMAL,
            D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL,
            D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
            D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
            D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME
        } D3DKMT_SCHEDULINGPRIORITYCLASS;

        ComQIPtr<IDXGIDevice> dxgiDevice(device);
        if (!dxgiDevice) {
            Info("[GPU PRIO FIX] Failed to get IDXGIDevice\n");
            return false;
        }

        HMODULE gdi32 = GetModuleHandleW(L"GDI32");
        if (!gdi32) {
            Info("[GPU PRIO FIX] Failed to get GDI32\n");
            return false;
        }

        NTSTATUS(WINAPI * d3dkmt_spspc)(HANDLE, D3DKMT_SCHEDULINGPRIORITYCLASS);
        d3dkmt_spspc = (decltype(d3dkmt_spspc)
        )GetProcAddress(gdi32, "D3DKMTSetProcessSchedulingPriorityClass");
        if (!d3dkmt_spspc) {
            Info("[GPU PRIO FIX] Failed to get d3dkmt_spspc\n");
            return false;
        }

        const D3DKMT_SCHEDULINGPRIORITYCLASS classes[] = {
            D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME,
            D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
            D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
        };
        const char* const classNames[] = { "REALTIME", "HIGH", "ABOVE_NORMAL" };
        bool processPriorityOk = false;
        for (int i = 0; i < 3; ++i) {
            NTSTATUS status = d3dkmt_spspc(GetCurrentProcess(), classes[i]);
            if (status == 0) {
                Info("[GPU PRIO FIX] Set process GPU priority class to %s\n", classNames[i]);
                processPriorityOk = true;
                break;
            }
        }
        if (!processPriorityOk) {
            Info("[GPU PRIO FIX] Could not raise process GPU priority class; continuing with thread priority.\n");
        }

        // Always raise DXGI GPU thread priority even when D3DKMT REALTIME requires elevation.
        HRESULT hr = dxgiDevice->SetGPUThreadPriority(GPU_PRIORITY_VAL);
        if (FAILED(hr)) {
            Info("[GPU PRIO FIX] SetGPUThreadPriority(%d) failed: 0x%08X\n", GPU_PRIORITY_VAL, (unsigned)hr);
            return processPriorityOk;
        }

        Debug("[GPU PRIO FIX] D3D11 GPU priority setup success (thread priority=%d)\n", GPU_PRIORITY_VAL);
        return true;
    }
};
