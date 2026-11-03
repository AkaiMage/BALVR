#include "CEncoder.h"
#include "balvr_server/Utils.h"
#include "shared/d3drender.h"
#include "window_capture.h"

#include <cstdarg>
#include <cstdint>
#include <cstring>
#include <d3d11_1.h>
#include <d3dcompiler.h>
#include <dxgi.h>
#include <dxgi1_2.h>
#include <map>
#include <memory>
#include <stdio.h>
#include <string>
#include <wrl/client.h>

static Settings g_settings{};
static std::shared_ptr<CD3DRender> g_d3d;
static std::shared_ptr<CEncoder> g_encoder;
static std::map<uint64_t, ID3D11Texture2D*> g_opened;
static std::map<std::pair<uint64_t, uint32_t>, ID3D11Texture2D*> g_flat;
static std::map<uint64_t, ID3D11Texture2D*> g_private;

static void release_flat() {
    for (auto& entry : g_flat) {
        if (entry.second) {
            entry.second->Release();
        }
    }
    g_flat.clear();
    for (auto& entry : g_private) {
        if (entry.second) {
            entry.second->Release();
        }
    }
    g_private.clear();
}

// A shared texture array ignores the slice index in CopySubresourceRegion on some AMD drivers.
// Copy the whole array onto a private texture first, then take the slice from that.
static ID3D11Texture2D* private_array(uint64_t handle, ID3D11Texture2D* source) {
    auto found = g_private.find(handle);
    if (found != g_private.end()) {
        return found->second;
    }
    D3D11_TEXTURE2D_DESC desc{};
    source->GetDesc(&desc);
    desc.MiscFlags = 0;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    desc.CPUAccessFlags = 0;
    desc.Usage = D3D11_USAGE_DEFAULT;
    ID3D11Texture2D* copy = nullptr;
    if (FAILED(g_d3d->GetDevice()->CreateTexture2D(&desc, nullptr, &copy))) {
        fprintf(stderr, "BALVR OpenXR: private eye copy failed\n");
        return nullptr;
    }
    g_private.emplace(handle, copy);
    return copy;
}

// CopySubresourceRegion drops the second slice of a shared texture array on some AMD drivers,
// so each eye is drawn from the array with the slice index in a constant.
static bool blit_array_slice(ID3D11Texture2D* source, ID3D11Texture2D* dest, uint32_t slice) {
    static ID3D11VertexShader* vs = nullptr;
    static ID3D11PixelShader* ps = nullptr;
    static ID3D11SamplerState* sampler = nullptr;
    static ID3D11Buffer* slice_cb = nullptr;
    static ID3D11RasterizerState* raster = nullptr;
    static bool failed = false;
    if (failed || !g_d3d || !g_d3d->GetDevice() || !g_d3d->GetContext()) {
        return false;
    }
    ID3D11Device* device = g_d3d->GetDevice();
    ID3D11DeviceContext* context = g_d3d->GetContext();
    if (!vs || !ps || !sampler || !slice_cb || !raster) {
        const char* vs_src = R"(
            struct Out { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
            Out main(uint id : SV_VertexID) {
                Out o;
                // Corner is 0 or 2. Clip position uses that range, and the visible
                // part of the triangle interpolates the texture coordinate through 0..1.
                float2 corner = float2((id << 1) & 2, id & 2);
                o.uv = corner;
                o.pos = float4(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
                return o;
            }
        )";
        const char* ps_src = R"(
            cbuffer SliceCB : register(b0) { uint slice; };
            Texture2DArray tex : register(t0);
            SamplerState samp : register(s0);
            float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
                return tex.SampleLevel(samp, float3(uv, (float)slice), 0);
            }
        )";
        ID3DBlob* vs_blob = nullptr;
        ID3DBlob* ps_blob = nullptr;
        ID3DBlob* errors = nullptr;
        if (FAILED(D3DCompile(
                vs_src, strlen(vs_src), nullptr, nullptr, nullptr, "main", "vs_4_0", 0, 0, &vs_blob, &errors
            ))
            || FAILED(D3DCompile(
                ps_src, strlen(ps_src), nullptr, nullptr, nullptr, "main", "ps_4_0", 0, 0, &ps_blob, &errors
            ))
            || FAILED(device->CreateVertexShader(
                vs_blob->GetBufferPointer(), vs_blob->GetBufferSize(), nullptr, &vs
            ))
            || FAILED(device->CreatePixelShader(
                ps_blob->GetBufferPointer(), ps_blob->GetBufferSize(), nullptr, &ps
            ))) {
            if (errors) {
                fprintf(stderr, "BALVR OpenXR: eye blit shader: %s\n", (char*)errors->GetBufferPointer());
            }
            failed = true;
            if (vs_blob) vs_blob->Release();
            if (ps_blob) ps_blob->Release();
            if (errors) errors->Release();
            return false;
        }
        vs_blob->Release();
        ps_blob->Release();
        if (errors) errors->Release();
        D3D11_SAMPLER_DESC sampler_desc{};
        sampler_desc.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
        sampler_desc.AddressU = D3D11_TEXTURE_ADDRESS_CLAMP;
        sampler_desc.AddressV = D3D11_TEXTURE_ADDRESS_CLAMP;
        sampler_desc.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
        D3D11_BUFFER_DESC cb_desc{};
        cb_desc.ByteWidth = 16;
        cb_desc.Usage = D3D11_USAGE_DYNAMIC;
        cb_desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        cb_desc.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
        D3D11_RASTERIZER_DESC raster_desc{};
        raster_desc.FillMode = D3D11_FILL_SOLID;
        raster_desc.CullMode = D3D11_CULL_NONE;
        if (FAILED(device->CreateSamplerState(&sampler_desc, &sampler))
            || FAILED(device->CreateBuffer(&cb_desc, nullptr, &slice_cb))
            || FAILED(device->CreateRasterizerState(&raster_desc, &raster))) {
            failed = true;
            return false;
        }
    }

    D3D11_TEXTURE2D_DESC desc{};
    source->GetDesc(&desc);
    auto srv_format = desc.Format;
    if (srv_format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB) {
        srv_format = DXGI_FORMAT_R8G8B8A8_UNORM;
    } else if (srv_format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB) {
        srv_format = DXGI_FORMAT_B8G8R8A8_UNORM;
    } else if (srv_format == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB) {
        srv_format = DXGI_FORMAT_B8G8R8X8_UNORM;
    }
    D3D11_SHADER_RESOURCE_VIEW_DESC srv_desc{};
    srv_desc.Format = srv_format;
    srv_desc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
    srv_desc.Texture2DArray.MostDetailedMip = 0;
    srv_desc.Texture2DArray.MipLevels = 1;
    srv_desc.Texture2DArray.FirstArraySlice = 0;
    srv_desc.Texture2DArray.ArraySize = desc.ArraySize;
    ID3D11ShaderResourceView* srv = nullptr;
    ID3D11RenderTargetView* rtv = nullptr;
    HRESULT srv_hr = device->CreateShaderResourceView(source, &srv_desc, &srv);
    if (FAILED(srv_hr)) {
        srv_desc.Format = desc.Format;
        srv_hr = device->CreateShaderResourceView(source, &srv_desc, &srv);
    }
    HRESULT rtv_hr = device->CreateRenderTargetView(dest, nullptr, &rtv);
    if (FAILED(srv_hr) || FAILED(rtv_hr)) {
        static bool logged_view = false;
        if (!logged_view) {
            logged_view = true;
            fprintf(
                stderr,
                "BALVR OpenXR: eye slice view failed srv=%08lx rtv=%08lx format %d slice %u\n",
                srv_hr,
                rtv_hr,
                desc.Format,
                slice
            );
        }
        if (srv) srv->Release();
        if (rtv) rtv->Release();
        return false;
    }
    struct SliceCB {
        uint32_t slice;
        uint32_t pad[3];
    } constants{ slice, { 0, 0, 0 } };
    D3D11_MAPPED_SUBRESOURCE mapped{};
    if (FAILED(context->Map(slice_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped))) {
        srv->Release();
        rtv->Release();
        return false;
    }
    memcpy(mapped.pData, &constants, sizeof(constants));
    context->Unmap(slice_cb, 0);

    D3D11_VIEWPORT viewport{};
    viewport.Width = (float)desc.Width;
    viewport.Height = (float)desc.Height;
    viewport.MaxDepth = 1.f;
    ID3D11RasterizerState* previous_raster = nullptr;
    context->RSGetState(&previous_raster);
    context->OMSetRenderTargets(1, &rtv, nullptr);
    context->RSSetViewports(1, &viewport);
    context->RSSetState(raster);
    context->VSSetShader(vs, nullptr, 0);
    context->PSSetShader(ps, nullptr, 0);
    context->PSSetShaderResources(0, 1, &srv);
    context->PSSetSamplers(0, 1, &sampler);
    context->PSSetConstantBuffers(0, 1, &slice_cb);
    context->IASetInputLayout(nullptr);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->Draw(3, 0);
    ID3D11ShaderResourceView* unbound = nullptr;
    ID3D11RenderTargetView* unbound_rt = nullptr;
    ID3D11Buffer* unbound_cb = nullptr;
    context->PSSetShaderResources(0, 1, &unbound);
    context->PSSetConstantBuffers(0, 1, &unbound_cb);
    context->OMSetRenderTargets(1, &unbound_rt, nullptr);
    context->RSSetState(previous_raster);
    if (previous_raster) {
        previous_raster->Release();
    }
    srv->Release();
    rtv->Release();
    return true;
}

// FrameRender samples a Texture2D shader view. Single-pass instanced submits one texture array
// with a slice per eye, so copy the requested slice into a 2D texture before the encoder sees it.
static ID3D11Texture2D* flatten_slice(uint64_t handle, ID3D11Texture2D* source, uint32_t slice) {
    if (!source || !g_d3d || !g_d3d->GetDevice() || !g_d3d->GetContext()) {
        return source;
    }
    D3D11_TEXTURE2D_DESC desc{};
    source->GetDesc(&desc);
    if (desc.ArraySize <= 1) {
        return source;
    }
    auto key = std::make_pair(handle, slice);
    ID3D11Texture2D* dest = nullptr;
    auto found = g_flat.find(key);
    if (found != g_flat.end()) {
        dest = found->second;
    } else {
        D3D11_TEXTURE2D_DESC copy = desc;
        copy.ArraySize = 1;
        copy.MipLevels = 1;
        copy.MiscFlags = 0;
        copy.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        copy.SampleDesc.Count = 1;
        copy.SampleDesc.Quality = 0;
        if (FAILED(g_d3d->GetDevice()->CreateTexture2D(&copy, nullptr, &dest))) {
            fprintf(stderr, "BALVR OpenXR: failed to flatten a texture array\n");
            return source;
        }
        g_flat[key] = dest;
    }
    if (slice >= desc.ArraySize) {
        slice = 0;
    }
    UINT subresource = slice * desc.MipLevels;
    ID3D11Texture2D* local = private_array(handle, source);
    if (local) {
        g_d3d->GetContext()->CopyResource(local, source);
        g_d3d->GetContext()->CopySubresourceRegion(dest, 0, 0, 0, 0, local, subresource, nullptr);
    } else if (desc.SampleDesc.Count > 1) {
        g_d3d->GetContext()->ResolveSubresource(dest, 0, source, subresource, desc.Format);
    } else {
        g_d3d->GetContext()->CopySubresourceRegion(dest, 0, 0, 0, 0, source, subresource, nullptr);
    }
    return dest;
}

const Settings* Settings_Instance() { return &g_settings; }

void DriverLog(const char* format, ...) {
    va_list args;
    va_start(args, format);
    vfprintf(stderr, format, args);
    fputc('\n', stderr);
    va_end(args);
}

void DriverLogVarArgs(const char* format, va_list args) {
    vfprintf(stderr, format, args);
    fputc('\n', stderr);
}

void DebugDriverLog(const char* format, ...) {
    va_list args;
    va_start(args, format);
    DriverLogVarArgs(format, args);
    va_end(args);
}

bool InitDriverLog(void*) { return true; }
void CleanupDriverLog() { }

static vr::HmdMatrix34_t eye_matrix(float x) {
    vr::HmdMatrix34_t matrix{};
    matrix.m[0][0] = 1.f;
    matrix.m[1][1] = 1.f;
    matrix.m[2][2] = 1.f;
    matrix.m[0][3] = x;
    return matrix;
}

static ID3D11Texture2D* open_shared(uint64_t handle_value) {
    if (handle_value == 0 || !g_d3d || !g_d3d->GetDevice()) {
        return nullptr;
    }
    auto found = g_opened.find(handle_value);
    if (found != g_opened.end()) {
        return found->second;
    }

    ID3D11Texture2D* texture = nullptr;
    ID3D11Device1* device1 = nullptr;
    if (SUCCEEDED(g_d3d->GetDevice()->QueryInterface(__uuidof(ID3D11Device1), (void**)&device1))) {
        HRESULT hr = device1->OpenSharedResource1(
            (HANDLE)handle_value, __uuidof(ID3D11Texture2D), (void**)&texture
        );
        device1->Release();
        if (FAILED(hr)) {
            texture = nullptr;
        }
    }
    if (!texture) {
        texture = g_d3d->GetSharedTexture((HANDLE)handle_value);
    }
    if (texture) {
        g_opened.emplace(handle_value, texture);
    }
    return texture;
}

// Only a successful acquire may be released. Releasing after a timeout moves the key out from
// under the game, and its next xrWaitSwapchainImage then waits forever.
static bool acquire_keyed(ID3D11Texture2D* texture, IDXGIKeyedMutex** mutex) {
    *mutex = nullptr;
    if (!texture) {
        return false;
    }
    if (FAILED(texture->QueryInterface(__uuidof(IDXGIKeyedMutex), (void**)mutex))) {
        return false;
    }
    HRESULT hr = (*mutex)->AcquireSync(1, 2000);
    if (hr != S_OK) {
        (*mutex)->Release();
        *mutex = nullptr;
        return false;
    }
    return true;
}

extern "C" uint32_t balvr_openxr_settings_size() { return (uint32_t)sizeof(Settings); }

static bool ensure_device(const Settings* settings, uint64_t* out_luid) {
    if (!settings) {
        return false;
    }
    g_settings = *settings;
    if (!g_d3d) {
        g_d3d = std::make_shared<CD3DRender>();
        uint32_t adapter = (uint32_t)g_settings.m_nAdapterIndex;
        if (!g_d3d->Initialize(adapter) && !g_d3d->Initialize(0)) {
            fprintf(stderr, "BALVR OpenXR: D3D11 device init failed\n");
            g_d3d.reset();
            return false;
        }
    }
    if (out_luid) {
        *out_luid = 0;
        uint32_t adapter = (uint32_t)g_settings.m_nAdapterIndex;
        g_d3d->GetAdapterLuid((int32_t)adapter, out_luid);
        if (*out_luid == 0) {
            g_d3d->GetAdapterLuid(0, out_luid);
        }
    }
    return true;
}

extern "C" bool balvr_openxr_device_init(const Settings* settings, uint64_t* out_luid) {
    return ensure_device(settings, out_luid);
}

extern "C" bool balvr_openxr_encoder_init(const Settings* settings, uint64_t* out_luid) {
    if (!ensure_device(settings, out_luid)) {
        return false;
    }
    try {
        g_encoder = std::make_shared<CEncoder>();
        g_encoder->Initialize(g_d3d);
        g_encoder->Start();
        g_encoder->OnStreamStart();
    } catch (const std::exception& error) {
        fprintf(stderr, "BALVR OpenXR: encoder init failed: %s\n", error.what());
        g_encoder.reset();
        return false;
    }
    return true;
}

static IDXGIOutputDuplication* g_duplication = nullptr;
static ID3D11Texture2D* g_desktop_copy = nullptr;
static void release_desktop_sources();

static void release_desktop() {
    if (g_desktop_copy) {
        g_desktop_copy->Release();
        g_desktop_copy = nullptr;
    }
    if (g_duplication) {
        g_duplication->Release();
        g_duplication = nullptr;
    }
    release_desktop_sources();
}

// DXGI desktop duplication has to run on the encoder's device, and that device must have been
// created with D3D11_CREATE_DEVICE_BGRA_SUPPORT. One output on the adapter is enough: the first
// that accepts DuplicateOutput.
static bool ensure_duplication() {
    if (g_duplication) {
        return true;
    }
    if (!g_d3d || !g_d3d->GetDevice()) {
        return false;
    }
    ID3D11Device* device = g_d3d->GetDevice();
    IDXGIDevice* dxgi_device = nullptr;
    if (FAILED(device->QueryInterface(__uuidof(IDXGIDevice), (void**)&dxgi_device)) || !dxgi_device) {
        return false;
    }
    IDXGIAdapter* adapter = nullptr;
    HRESULT hr = dxgi_device->GetAdapter(&adapter);
    dxgi_device->Release();
    if (FAILED(hr) || !adapter) {
        return false;
    }
    bool ok = false;
    for (UINT index = 0;; ++index) {
        IDXGIOutput* output = nullptr;
        hr = adapter->EnumOutputs(index, &output);
        if (hr == DXGI_ERROR_NOT_FOUND) {
            break;
        }
        if (FAILED(hr) || !output) {
            continue;
        }
        IDXGIOutput1* output1 = nullptr;
        hr = output->QueryInterface(__uuidof(IDXGIOutput1), (void**)&output1);
        output->Release();
        if (FAILED(hr) || !output1) {
            continue;
        }
        IDXGIOutputDuplication* duplication = nullptr;
        hr = output1->DuplicateOutput(device, &duplication);
        output1->Release();
        if (SUCCEEDED(hr) && duplication) {
            g_duplication = duplication;
            ok = true;
            fprintf(stderr, "BALVR desktop: duplicating output %u\n", index);
            break;
        }
    }
    adapter->Release();
    if (!ok) {
        static bool logged = false;
        if (!logged) {
            logged = true;
            fprintf(stderr, "BALVR desktop: no output could be duplicated (%#x)\n", (unsigned)hr);
        }
    }
    return ok;
}

// TryWaitForEncode consumes an auto-reset event. Until a frame is handed to the
// encoder thread, every exit must return that event, including capture warm-up.
struct EncodeFrameGuard {
    CEncoder* encoder;

    ~EncodeFrameGuard() {
        if (encoder) {
            encoder->SignalEncodeFinished();
        }
    }
};

static bool present_desktop_texture(
    ID3D11Texture2D* texture,
    uint64_t presentation_time,
    uint64_t target_timestamp_ns,
    EncodeFrameGuard& frame
) {
    // Same full-frame stretch the OpenXR path uses, so each eye is the desktop picture.
    FfiFov full_fov{ -1.f, 1.f, 1.f, -1.f };
    g_encoder->SetViewParams(
        fov_to_tangents(full_fov),
        eye_matrix(0.f),
        fov_to_tangents(full_fov),
        eye_matrix(0.f)
    );
    ID3D11Texture2D* textures[1][2] = { { texture, texture } };
    vr::VRTextureBounds_t bounds[1][2] = {};
    bounds[0][0] = { 0.f, 0.f, 1.f, 1.f };
    bounds[0][1] = { 0.f, 0.f, 1.f, 1.f };
    vr::HmdMatrix34_t poses[1] = {};
    poses[0].m[0][0] = 1.f;
    poses[0].m[1][1] = 1.f;
    poses[0].m[2][2] = 1.f;
    bool ok = false;
    try {
        ok = g_encoder->CopyToStaging(
            textures, bounds, poses, 1, false, presentation_time, target_timestamp_ns, "", ""
        );
        if (ok) {
            g_encoder->NewFrameReady();
            frame.encoder = nullptr;
        }
    } catch (const std::exception& error) {
        fprintf(stderr, "BALVR desktop: submit threw: %s\n", error.what());
        ok = false;
    } catch (...) {
        fprintf(stderr, "BALVR desktop: submit threw\n");
        ok = false;
    }
    return ok;
}

struct DesktopOutputDesc {
    uint32_t index;
    int32_t left;
    int32_t top;
    int32_t right;
    int32_t bottom;
};

struct DesktopSlot {
    uint32_t kind;
    uint32_t monitor;
    uint64_t id;
    // Where this picture sits in the shared frame.
    float u0;
    float v0;
    float u1;
    float v1;
    // Region of that source's own texture. A window is not a crop of the desktop.
    float s0;
    float t0;
    float s1;
    float t1;
};

struct MonitorCapture {
    IDXGIOutputDuplication* duplication = nullptr;
    ID3D11Texture2D* copy = nullptr;
};

static std::map<uint32_t, MonitorCapture> g_monitors;
static ID3D11Texture2D* g_atlas = nullptr;
static ID3D11RenderTargetView* g_atlas_view = nullptr;
static uint32_t g_atlas_width = 0;
static uint32_t g_atlas_height = 0;
static ID3D11Texture2D* g_crop = nullptr;
static ID3D11RenderTargetView* g_crop_view = nullptr;
static uint32_t g_crop_width = 0;
static uint32_t g_crop_height = 0;

struct DesktopBlit {
    Microsoft::WRL::ComPtr<ID3D11VertexShader> vs;
    Microsoft::WRL::ComPtr<ID3D11PixelShader> ps;
    Microsoft::WRL::ComPtr<ID3D11SamplerState> sampler;
    Microsoft::WRL::ComPtr<ID3D11RasterizerState> raster;
    Microsoft::WRL::ComPtr<ID3D11Buffer> crop_cb;
    bool failed = false;
};

static DesktopBlit g_desktop_blit;

static void release_desktop_sources() {
    g_desktop_blit = {};
    window_capture_shutdown();
    for (auto& entry : g_monitors) {
        if (entry.second.copy) {
            entry.second.copy->Release();
        }
        if (entry.second.duplication) {
            entry.second.duplication->Release();
        }
    }
    g_monitors.clear();
    if (g_crop_view) {
        g_crop_view->Release();
        g_crop_view = nullptr;
    }
    if (g_crop) {
        g_crop->Release();
        g_crop = nullptr;
    }
    g_crop_width = 0;
    g_crop_height = 0;
    if (g_atlas_view) {
        g_atlas_view->Release();
        g_atlas_view = nullptr;
    }
    if (g_atlas) {
        g_atlas->Release();
        g_atlas = nullptr;
    }
    g_atlas_width = 0;
    g_atlas_height = 0;
}

static IDXGIAdapter* encoder_adapter() {
    if (!g_d3d || !g_d3d->GetDevice()) {
        return nullptr;
    }
    IDXGIDevice* dxgi_device = nullptr;
    if (FAILED(g_d3d->GetDevice()->QueryInterface(__uuidof(IDXGIDevice), (void**)&dxgi_device))
        || !dxgi_device) {
        return nullptr;
    }
    IDXGIAdapter* adapter = nullptr;
    HRESULT hr = dxgi_device->GetAdapter(&adapter);
    dxgi_device->Release();
    if (FAILED(hr)) {
        return nullptr;
    }
    return adapter;
}

extern "C" uint32_t balvr_desktop_outputs(DesktopOutputDesc* out, uint32_t capacity) {
    IDXGIAdapter* adapter = encoder_adapter();
    if (!adapter) {
        return 0;
    }
    uint32_t count = 0;
    for (UINT index = 0;; ++index) {
        IDXGIOutput* output = nullptr;
        HRESULT hr = adapter->EnumOutputs(index, &output);
        if (hr == DXGI_ERROR_NOT_FOUND) {
            break;
        }
        if (FAILED(hr) || !output) {
            continue;
        }
        DXGI_OUTPUT_DESC desc{};
        if (SUCCEEDED(output->GetDesc(&desc))) {
            if (out && count < capacity) {
                out[count].index = index;
                out[count].left = desc.DesktopCoordinates.left;
                out[count].top = desc.DesktopCoordinates.top;
                out[count].right = desc.DesktopCoordinates.right;
                out[count].bottom = desc.DesktopCoordinates.bottom;
            }
            count++;
        }
        output->Release();
    }
    adapter->Release();
    return count;
}

static bool open_monitor(uint32_t index, MonitorCapture& slot) {
    if (slot.duplication) {
        return true;
    }
    IDXGIAdapter* adapter = encoder_adapter();
    if (!adapter) {
        return false;
    }
    IDXGIOutput* output = nullptr;
    HRESULT hr = adapter->EnumOutputs(index, &output);
    adapter->Release();
    if (FAILED(hr) || !output) {
        return false;
    }
    IDXGIOutput1* output1 = nullptr;
    hr = output->QueryInterface(__uuidof(IDXGIOutput1), (void**)&output1);
    output->Release();
    if (FAILED(hr) || !output1) {
        return false;
    }
    IDXGIOutputDuplication* duplication = nullptr;
    hr = output1->DuplicateOutput(g_d3d->GetDevice(), &duplication);
    output1->Release();
    if (FAILED(hr) || !duplication) {
        return false;
    }
    slot.duplication = duplication;
    return true;
}

static ID3D11Texture2D* capture_monitor(uint32_t index) {
    MonitorCapture& slot = g_monitors[index];
    if (!open_monitor(index, slot)) {
        return slot.copy;
    }
    DXGI_OUTDUPL_FRAME_INFO info{};
    IDXGIResource* resource = nullptr;
    HRESULT hr = slot.duplication->AcquireNextFrame(0, &info, &resource);
    if (hr == DXGI_ERROR_WAIT_TIMEOUT) {
        return slot.copy;
    }
    if (FAILED(hr)) {
        if (slot.duplication) {
            slot.duplication->Release();
            slot.duplication = nullptr;
        }
        return slot.copy;
    }
    ID3D11Texture2D* src = nullptr;
    hr = resource->QueryInterface(__uuidof(ID3D11Texture2D), (void**)&src);
    resource->Release();
    if (FAILED(hr) || !src) {
        slot.duplication->ReleaseFrame();
        return slot.copy;
    }
    D3D11_TEXTURE2D_DESC desc{};
    src->GetDesc(&desc);
    bool recreate = slot.copy == nullptr;
    if (slot.copy) {
        D3D11_TEXTURE2D_DESC have{};
        slot.copy->GetDesc(&have);
        recreate = have.Width != desc.Width || have.Height != desc.Height || have.Format != desc.Format;
    }
    if (recreate) {
        if (slot.copy) {
            slot.copy->Release();
            slot.copy = nullptr;
        }
        D3D11_TEXTURE2D_DESC copy = desc;
        copy.MiscFlags = 0;
        copy.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        copy.CPUAccessFlags = 0;
        copy.Usage = D3D11_USAGE_DEFAULT;
        copy.MipLevels = 1;
        copy.ArraySize = 1;
        copy.SampleDesc.Count = 1;
        copy.SampleDesc.Quality = 0;
        if (FAILED(g_d3d->GetDevice()->CreateTexture2D(&copy, nullptr, &slot.copy))) {
            src->Release();
            slot.duplication->ReleaseFrame();
            return nullptr;
        }
    }
    g_d3d->GetContext()->CopySubresourceRegion(slot.copy, 0, 0, 0, 0, src, 0, nullptr);
    src->Release();
    slot.duplication->ReleaseFrame();
    return slot.copy;
}

static ID3D11Texture2D* ensure_target(
    ID3D11Texture2D** texture,
    ID3D11RenderTargetView** view,
    uint32_t* have_width,
    uint32_t* have_height,
    uint32_t width,
    uint32_t height
) {
    if (width < 1 || height < 1) {
        return nullptr;
    }
    if (*texture && *view && *have_width == width && *have_height == height) {
        return *texture;
    }
    if (*view) {
        (*view)->Release();
        *view = nullptr;
    }
    if (*texture) {
        (*texture)->Release();
        *texture = nullptr;
    }
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    if (FAILED(g_d3d->GetDevice()->CreateTexture2D(&desc, nullptr, texture))) {
        return nullptr;
    }
    if (FAILED(g_d3d->GetDevice()->CreateRenderTargetView(*texture, nullptr, view))) {
        (*texture)->Release();
        *texture = nullptr;
        return nullptr;
    }
    *have_width = width;
    *have_height = height;
    return *texture;
}

static ID3D11Texture2D* ensure_atlas(uint32_t width, uint32_t height) {
    if (width < 16 || height < 16) {
        return nullptr;
    }
    if (g_atlas && g_atlas_width == width && g_atlas_height == height && g_atlas_view) {
        return g_atlas;
    }
    if (g_atlas_view) {
        g_atlas_view->Release();
        g_atlas_view = nullptr;
    }
    if (g_atlas) {
        g_atlas->Release();
        g_atlas = nullptr;
    }
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    if (FAILED(g_d3d->GetDevice()->CreateTexture2D(&desc, nullptr, &g_atlas))) {
        return nullptr;
    }
    if (FAILED(g_d3d->GetDevice()->CreateRenderTargetView(g_atlas, nullptr, &g_atlas_view))) {
        g_atlas->Release();
        g_atlas = nullptr;
        return nullptr;
    }
    g_atlas_width = width;
    g_atlas_height = height;
    return g_atlas;
}

// Sample `source` through crop (s0, t0, s1, t1) into the viewport on `target`.
static bool blit_region(
    ID3D11Texture2D* source,
    ID3D11RenderTargetView* target,
    float x,
    float y,
    float width,
    float height,
    float s0,
    float t0,
    float s1,
    float t1
) {
    auto& vs = g_desktop_blit.vs;
    auto& ps = g_desktop_blit.ps;
    auto& sampler = g_desktop_blit.sampler;
    auto& raster = g_desktop_blit.raster;
    auto& crop_cb = g_desktop_blit.crop_cb;
    auto& failed = g_desktop_blit.failed;
    if (failed || !source || !target || width < 1.f || height < 1.f) {
        return false;
    }
    ID3D11Device* device = g_d3d->GetDevice();
    ID3D11DeviceContext* context = g_d3d->GetContext();
    if (!vs || !ps || !sampler || !raster || !crop_cb) {
        const char* vs_src = R"(
            struct Out { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
            Out main(uint id : SV_VertexID) {
                Out o;
                float2 corner = float2((id << 1) & 2, id & 2);
                o.uv = corner;
                o.pos = float4(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
                return o;
            }
        )";
        const char* ps_src = R"(
            cbuffer CropCB : register(b0) { float4 crop; };
            Texture2D tex : register(t0);
            SamplerState samp : register(s0);
            float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
                return tex.SampleLevel(samp, lerp(crop.xy, crop.zw, uv), 0);
            }
        )";
        ID3DBlob* vs_blob = nullptr;
        ID3DBlob* ps_blob = nullptr;
        ID3DBlob* errors = nullptr;
        if (FAILED(D3DCompile(vs_src, strlen(vs_src), nullptr, nullptr, nullptr, "main", "vs_4_0", 0, 0, &vs_blob, &errors))
            || FAILED(D3DCompile(ps_src, strlen(ps_src), nullptr, nullptr, nullptr, "main", "ps_4_0", 0, 0, &ps_blob, &errors))
            || FAILED(device->CreateVertexShader(vs_blob->GetBufferPointer(), vs_blob->GetBufferSize(), nullptr, &vs))
            || FAILED(device->CreatePixelShader(ps_blob->GetBufferPointer(), ps_blob->GetBufferSize(), nullptr, &ps))) {
            failed = true;
            if (vs_blob) vs_blob->Release();
            if (ps_blob) ps_blob->Release();
            if (errors) errors->Release();
            return false;
        }
        vs_blob->Release();
        ps_blob->Release();
        if (errors) errors->Release();
        D3D11_SAMPLER_DESC sampler_desc{};
        sampler_desc.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
        sampler_desc.AddressU = D3D11_TEXTURE_ADDRESS_CLAMP;
        sampler_desc.AddressV = D3D11_TEXTURE_ADDRESS_CLAMP;
        sampler_desc.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
        D3D11_RASTERIZER_DESC raster_desc{};
        raster_desc.FillMode = D3D11_FILL_SOLID;
        raster_desc.CullMode = D3D11_CULL_NONE;
        D3D11_BUFFER_DESC cb_desc{};
        cb_desc.ByteWidth = 16;
        cb_desc.Usage = D3D11_USAGE_DYNAMIC;
        cb_desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        cb_desc.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
        if (FAILED(device->CreateSamplerState(&sampler_desc, &sampler))
            || FAILED(device->CreateRasterizerState(&raster_desc, &raster))
            || FAILED(device->CreateBuffer(&cb_desc, nullptr, &crop_cb))) {
            failed = true;
            return false;
        }
    }
    float crop[4] = { s0, t0, s1, t1 };
    D3D11_MAPPED_SUBRESOURCE mapped{};
    if (FAILED(context->Map(crop_cb.Get(), 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped))) {
        return false;
    }
    memcpy(mapped.pData, crop, sizeof(crop));
    context->Unmap(crop_cb.Get(), 0);
    D3D11_TEXTURE2D_DESC desc{};
    source->GetDesc(&desc);
    auto srv_format = desc.Format;
    if (srv_format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB) {
        srv_format = DXGI_FORMAT_B8G8R8A8_UNORM;
    } else if (srv_format == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB) {
        srv_format = DXGI_FORMAT_B8G8R8X8_UNORM;
    }
    D3D11_SHADER_RESOURCE_VIEW_DESC srv_desc{};
    srv_desc.Format = srv_format;
    srv_desc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
    srv_desc.Texture2D.MostDetailedMip = 0;
    srv_desc.Texture2D.MipLevels = 1;
    ID3D11ShaderResourceView* srv = nullptr;
    if (FAILED(device->CreateShaderResourceView(source, &srv_desc, &srv))) {
        srv_desc.Format = desc.Format;
        if (FAILED(device->CreateShaderResourceView(source, &srv_desc, &srv))) {
            return false;
        }
    }
    D3D11_VIEWPORT viewport{};
    viewport.TopLeftX = x;
    viewport.TopLeftY = y;
    viewport.Width = width;
    viewport.Height = height;
    viewport.MaxDepth = 1.f;
    context->OMSetRenderTargets(1, &target, nullptr);
    context->RSSetViewports(1, &viewport);
    context->RSSetState(raster.Get());
    context->VSSetShader(vs.Get(), nullptr, 0);
    context->PSSetShader(ps.Get(), nullptr, 0);
    context->PSSetShaderResources(0, 1, &srv);
    context->PSSetSamplers(0, 1, sampler.GetAddressOf());
    context->PSSetConstantBuffers(0, 1, crop_cb.GetAddressOf());
    context->IASetInputLayout(nullptr);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->Draw(3, 0);
    ID3D11ShaderResourceView* unbound = nullptr;
    ID3D11Buffer* unbound_cb = nullptr;
    context->PSSetShaderResources(0, 1, &unbound);
    context->PSSetConstantBuffers(0, 1, &unbound_cb);
    srv->Release();
    return true;
}

static bool full_source(const DesktopSlot& slot) {
    return slot.s0 <= 0.001f && slot.t0 <= 0.001f && slot.s1 >= 0.999f && slot.t1 >= 0.999f;
}

// kind 0 is a monitor duplication. kind 1 is that window's own capture, so a window
// covered by another window on the desktop still shows its own contents.
static ID3D11Texture2D* texture_for_slot(const DesktopSlot& slot) {
    if (slot.kind == 1) {
        return capture_window(g_d3d->GetDevice(), g_d3d->GetContext(), slot.id);
    }
    return capture_monitor(slot.monitor);
}

static ID3D11Texture2D* crop_source(ID3D11Texture2D* source, const DesktopSlot& slot) {
    D3D11_TEXTURE2D_DESC desc{};
    source->GetDesc(&desc);
    uint32_t width = static_cast<uint32_t>((slot.s1 - slot.s0) * static_cast<float>(desc.Width));
    uint32_t height = static_cast<uint32_t>((slot.t1 - slot.t0) * static_cast<float>(desc.Height));
    width = width < 1 ? 1 : width;
    height = height < 1 ? 1 : height;
    if (!ensure_target(&g_crop, &g_crop_view, &g_crop_width, &g_crop_height, width, height)) {
        return nullptr;
    }
    if (!blit_region(
            source, g_crop_view, 0.f, 0.f, static_cast<float>(width), static_cast<float>(height),
            slot.s0, slot.t0, slot.s1, slot.t1
        )) {
        return nullptr;
    }
    ID3D11RenderTargetView* unbound = nullptr;
    g_d3d->GetContext()->OMSetRenderTargets(1, &unbound, nullptr);
    return g_crop;
}

extern "C" bool balvr_desktop_submit_slots(
    const DesktopSlot* slots,
    uint32_t count,
    uint64_t presentation_time,
    uint64_t target_timestamp_ns
) {
    if (!g_d3d || !g_encoder || !slots || count == 0) {
        return false;
    }
    // The previous frame is still reading these textures until its encode finishes.
    if (!g_encoder->TryWaitForEncode()) {
        return true;
    }
    EncodeFrameGuard frame{ g_encoder.get() };
    window_capture_begin_frame();
    if (count == 1) {
        ID3D11Texture2D* texture = texture_for_slot(slots[0]);
        window_capture_end_frame();
        if (!texture) {
            return false;
        }
        // A whole monitor, or a window's own capture, is submitted as itself.
        if (!full_source(slots[0])) {
            texture = crop_source(texture, slots[0]);
            if (!texture) {
                return false;
            }
        }
        return present_desktop_texture(texture, presentation_time, target_timestamp_ns, frame);
    }
    // One eye's picture. FrameRender stretches this into each eye, so the atlas matches that
    // eye rather than the side-by-side composition.
    uint32_t width = g_settings.m_renderWidth / 2;
    uint32_t height = g_settings.m_renderHeight;
    if (width < 16) {
        width = g_settings.m_renderWidth;
    }
    if (!ensure_atlas(width, height)) {
        window_capture_end_frame();
        return false;
    }
    float black[4] = { 0.f, 0.f, 0.f, 1.f };
    g_d3d->GetContext()->ClearRenderTargetView(g_atlas_view, black);
    for (uint32_t index = 0; index < count; ++index) {
        ID3D11Texture2D* texture = texture_for_slot(slots[index]);
        if (!texture) {
            continue;
        }
        float x = slots[index].u0 * static_cast<float>(width);
        float y = slots[index].v0 * static_cast<float>(height);
        float cell_w = (slots[index].u1 - slots[index].u0) * static_cast<float>(width);
        float cell_h = (slots[index].v1 - slots[index].v0) * static_cast<float>(height);
        blit_region(
            texture, g_atlas_view, x, y, cell_w, cell_h,
            slots[index].s0, slots[index].t0, slots[index].s1, slots[index].t1
        );
    }
    ID3D11RenderTargetView* unbound = nullptr;
    g_d3d->GetContext()->OMSetRenderTargets(1, &unbound, nullptr);
    window_capture_end_frame();
    return present_desktop_texture(g_atlas, presentation_time, target_timestamp_ns, frame);
}

static bool submit_desktop_texture(
    ID3D11Texture2D* texture,
    uint64_t presentation_time,
    uint64_t target_timestamp_ns
) {
    if (!g_encoder->TryWaitForEncode()) {
        return true;
    }
    EncodeFrameGuard frame{ g_encoder.get() };
    return present_desktop_texture(texture, presentation_time, target_timestamp_ns, frame);
}

extern "C" bool balvr_desktop_submit_frame(
    uint64_t presentation_time,
    uint64_t target_timestamp_ns
) {
    if (!g_d3d || !g_encoder) {
        return false;
    }
    if (!ensure_duplication()) {
        return false;
    }
    DXGI_OUTDUPL_FRAME_INFO info{};
    IDXGIResource* resource = nullptr;
    HRESULT hr = g_duplication->AcquireNextFrame(0, &info, &resource);
    if (hr == DXGI_ERROR_WAIT_TIMEOUT) {
        if (g_desktop_copy) {
            return submit_desktop_texture(g_desktop_copy, presentation_time, target_timestamp_ns);
        }
        return true;
    }
    if (FAILED(hr)) {
        static bool logged = false;
        if (!logged) {
            logged = true;
            fprintf(stderr, "BALVR desktop: AcquireNextFrame %#x\n", (unsigned)hr);
        }
        release_desktop();
        return false;
    }
    ID3D11Texture2D* src = nullptr;
    hr = resource->QueryInterface(__uuidof(ID3D11Texture2D), (void**)&src);
    resource->Release();
    if (FAILED(hr) || !src) {
        g_duplication->ReleaseFrame();
        return false;
    }
    D3D11_TEXTURE2D_DESC desc{};
    src->GetDesc(&desc);
    bool recreate = g_desktop_copy == nullptr;
    if (g_desktop_copy) {
        D3D11_TEXTURE2D_DESC have{};
        g_desktop_copy->GetDesc(&have);
        recreate = have.Width != desc.Width || have.Height != desc.Height || have.Format != desc.Format;
    }
    if (recreate) {
        if (g_desktop_copy) {
            g_desktop_copy->Release();
            g_desktop_copy = nullptr;
        }
        D3D11_TEXTURE2D_DESC copy = desc;
        copy.MiscFlags = 0;
        copy.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        copy.CPUAccessFlags = 0;
        copy.Usage = D3D11_USAGE_DEFAULT;
        copy.MipLevels = 1;
        copy.ArraySize = 1;
        copy.SampleDesc.Count = 1;
        copy.SampleDesc.Quality = 0;
        if (FAILED(g_d3d->GetDevice()->CreateTexture2D(&copy, nullptr, &g_desktop_copy))) {
            fprintf(stderr, "BALVR desktop: copy texture failed\n");
            src->Release();
            g_duplication->ReleaseFrame();
            return false;
        }
        fprintf(stderr, "BALVR desktop: %ux%u format %u\n", desc.Width, desc.Height, desc.Format);
    }
    g_d3d->GetContext()->CopySubresourceRegion(g_desktop_copy, 0, 0, 0, 0, src, 0, nullptr);
    src->Release();
    g_duplication->ReleaseFrame();
    return submit_desktop_texture(g_desktop_copy, presentation_time, target_timestamp_ns);
}

extern "C" void balvr_openxr_encoder_shutdown() {
    if (g_encoder) {
        g_encoder->Stop();
        g_encoder.reset();
    }
    g_opened.clear();
    release_flat();
    release_desktop();
    g_d3d.reset();
}

extern "C" void balvr_openxr_encoder_insert_idr() {
    if (g_encoder) {
        g_encoder->InsertIDR();
    }
}

extern "C" bool balvr_openxr_encoder_submit(
    uint64_t left_handle,
    uint64_t right_handle,
    uint32_t left_slice,
    uint32_t right_slice,
    const float left_fov[4],
    const float right_fov[4],
    const float left_bounds[4],
    const float right_bounds[4],
    const float head_pose[7],
    uint64_t presentation_time,
    uint64_t target_timestamp_ns
) {
    if (!g_d3d || !g_encoder) {
        return false;
    }
    ID3D11Texture2D* left = open_shared(left_handle);
    ID3D11Texture2D* right = open_shared(right_handle);
    if (!left || !right) {
        fprintf(stderr, "BALVR OpenXR: failed to open shared eye textures\n");
        return false;
    }

    // The game released these images with key 1 and its next xrWaitSwapchainImage waits for
    // key 0. Every submit, skipped or not, has to take key 1 and hand back key 0, or the game
    // stalls for the whole wait timeout the next time it reuses the image.
    IDXGIKeyedMutex* left_mutex = nullptr;
    IDXGIKeyedMutex* right_mutex = nullptr;
    bool left_ready = acquire_keyed(left, &left_mutex);
    bool right_ready = right == left || acquire_keyed(right, &right_mutex);
    auto release_to_game = [&] {
        if (left_mutex) {
            left_mutex->ReleaseSync(0);
            left_mutex->Release();
            left_mutex = nullptr;
        }
        if (right_mutex) {
            right_mutex->ReleaseSync(0);
            right_mutex->Release();
            right_mutex = nullptr;
        }
    };
    if (!left_ready || !right_ready) {
        fprintf(stderr, "BALVR OpenXR: timed out waiting for the game to release an eye texture\n");
        release_to_game();
        return false;
    }

    // The encoder thread uses this immediate context. Waiting here stalls the game for
    // the whole encode, and the frames that pile up during startup are what the headset
    // has to catch up on. Skip this frame and keep the last encoded one instead.
    if (!g_encoder->TryWaitForEncode()) {
        release_to_game();
        return true;
    }

    // Stretch each eye across its half of the encoded frame. An identity pose keeps that
    // picture filling the lens.
    FfiFov full_fov{ -1.f, 1.f, 1.f, -1.f };
    g_encoder->SetViewParams(
        fov_to_tangents(full_fov),
        eye_matrix(0.f),
        fov_to_tangents(full_fov),
        eye_matrix(0.f)
    );

    D3D11_TEXTURE2D_DESC left_desc{};
    left->GetDesc(&left_desc);
    uint32_t slice_l = left_slice;
    uint32_t slice_r = right_slice;
    float bound_l[4] = { left_bounds[0], left_bounds[1], left_bounds[2], left_bounds[3] };
    float bound_r[4] = { right_bounds[0], right_bounds[1], right_bounds[2], right_bounds[3] };
    const bool same_texture = left == right;
    auto covers_full = [](const float bound[4]) {
        return bound[0] < 0.02f && bound[1] < 0.02f && bound[2] > 0.98f && bound[3] > 0.98f;
    };
    // Single Pass Instanced: one array, slice 0 and slice 1. Some apps submit index 0 twice.
    if (same_texture && left_desc.ArraySize >= 2 && slice_l == slice_r) {
        slice_l = 0;
        slice_r = 1;
    }
    // Double-wide single pass: both eyes are side by side in one 2D texture.
    if (same_texture && left_desc.ArraySize <= 1 && left_desc.Width > left_desc.Height * 3 / 2
        && covers_full(bound_l) && covers_full(bound_r)) {
        bound_l[0] = 0.f;
        bound_l[2] = 0.5f;
        bound_r[0] = 0.5f;
        bound_r[2] = 1.f;
    }
    static bool logged_eyes = false;
    if (!logged_eyes) {
        logged_eyes = true;
        fprintf(
            stderr,
            "BALVR OpenXR: eye textures %ux%u array %u slices %u,%u\n",
            left_desc.Width,
            left_desc.Height,
            left_desc.ArraySize,
            slice_l,
            slice_r
        );
        fflush(stderr);
    }

    ID3D11Texture2D* textures[1][2] = {
        { flatten_slice(left_handle, left, slice_l), flatten_slice(right_handle, right, slice_r) }
    };
    vr::VRTextureBounds_t bounds[1][2] = {};
    bounds[0][0] = { bound_l[0], bound_l[1], bound_l[2], bound_l[3] };
    bounds[0][1] = { bound_r[0], bound_r[1], bound_r[2], bound_r[3] };
    vr::HmdMatrix34_t poses[1] = {};
    poses[0].m[0][0] = 1.f;
    poses[0].m[1][1] = 1.f;
    poses[0].m[2][2] = 1.f;
    (void)head_pose;
    (void)left_fov;
    (void)right_fov;

    bool ok = false;
    try {
        ok = g_encoder->CopyToStaging(
            textures, bounds, poses, 1, false, presentation_time, target_timestamp_ns, "", ""
        );
        if (ok) {
            g_encoder->NewFrameReady();
        }
    } catch (const std::exception& error) {
        fprintf(stderr, "BALVR OpenXR: submit threw: %s\n", error.what());
        ok = false;
    } catch (...) {
        fprintf(stderr, "BALVR OpenXR: submit threw an unknown exception\n");
        ok = false;
    }

    release_to_game();
    if (!ok) {
        g_encoder->SignalEncodeFinished();
    }
    return ok;
}
