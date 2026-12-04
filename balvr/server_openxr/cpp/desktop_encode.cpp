#include "desktop_encode.h"

#include "CEncoder.h"
#include "video_player.h"
#include "window_capture.h"

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <d3d11.h>
#include <d3dcompiler.h>
#include <dxgi.h>
#include <dxgi1_2.h>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <variant>
#include <vector>
#include <wrl/client.h>

// The desktop streamer's D3D11 device. Capture, composition, and every stream's encoder use it
// from the capture thread only. Open videos decode on it too, from Media Foundation's threads,
// which is why video_player_open makes its immediate context thread safe.
static std::shared_ptr<CD3DRender> g_device;
// Held to create or drop g_device. The capture thread reads it unlocked: it is only replaced
// while no capture thread runs, and kept while a video is open, as its frames live on it.
static std::mutex g_device_lock;

struct DesktopOutputDesc {
    uint32_t index;
    int32_t left;
    int32_t top;
    int32_t right;
    int32_t bottom;
};

// How a foveated stream squeezes its picture before encoding: VR's axis-aligned warp over one
// view. The picture keeps full resolution in a center region and shrinks the edges by edgeRatio.
// Mirrored by the Rust side, field for field.
struct DesktopFoveation {
    // The encoder's picture size: views[0] x views[1] tiles of one view's encoded size. Each
    // view's squeezed picture fills viewRatio of its tile from the tile's top left.
    uint32_t encodedWidth;
    uint32_t encodedHeight;
    float viewRatio[2];
    float centerSize[2];
    float edgeRatio[2];
    // The starting center, an aligned shift per axis in -1..1.
    float centerShift[2];
    // Views the picture holds, across and down; {1,1} flat. Every view is squeezed alike around
    // the same center.
    uint32_t views[2];
};

// One source drawn into one stream's picture.
struct DesktopRegion {
    // Index of the stream's session in the sessions passed with this region.
    uint32_t session;
    // 0 is a monitor duplication with `id` the output index. 1 is the window `id`'s own capture,
    // so a window covered by another window on the desktop still shows its own contents. 2 is
    // the open video `id`'s latest frame.
    uint32_t kind;
    uint64_t id;
    // Where the source sits in the stream's picture: u0, v0, u1, v1, origin top left.
    float picture[4];
};

struct MonitorSurface {
    enum class ActiveOutput : uint8_t { CleanCopy, Composited };

    ComPtr<ID3D11Texture2D> copy;
    ComPtr<ID3D11ShaderResourceView> copySrv;
    ComPtr<ID3D11Texture2D> composited;
    ComPtr<ID3D11RenderTargetView> compositedRtv;
    uint32_t width = 0;
    uint32_t height = 0;
    DXGI_FORMAT format = DXGI_FORMAT_UNKNOWN;
    ActiveOutput output = ActiveOutput::CleanCopy;

    ID3D11Texture2D* current_texture() const {
        if (output == ActiveOutput::Composited && composited) {
            return composited.Get();
        }
        return copy.Get();
    }
};

struct PointerShape {
    uint32_t type = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    ComPtr<ID3D11Texture2D> tex;
    ComPtr<ID3D11ShaderResourceView> srv;
};

struct PointerPos {
    int32_t x = 0;
    int32_t y = 0;

    bool operator==(const PointerPos& other) const {
        return x == other.x && y == other.y;
    }
    bool operator!=(const PointerPos& other) const {
        return !(*this == other);
    }
};

struct MonitorCapture {
    ComPtr<IDXGIOutputDuplication> duplication;
    std::optional<MonitorSurface> surface;
    // Hardware cursor state from DXGI desktop duplication.
    std::optional<PointerPos> pointerPos;
    std::optional<PointerShape> pointerShape;
    std::vector<uint8_t> pointerShapeBuf;
    // Content serial of the picture returned by `capture_monitor`.
    uint64_t serial = 0;

    void reset_duplication() {
        duplication.Reset();
        pointerPos.reset();
        pointerShape.reset();
        if (surface) {
            surface->output = MonitorSurface::ActiveOutput::CleanCopy;
        }
    }
};

static std::map<uint32_t, MonitorCapture> g_monitors;

struct SharedExportTex {
    ComPtr<ID3D11Texture2D> tex;
    ComPtr<ID3D11RenderTargetView> rtv;
    uint64_t handle = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    DXGI_FORMAT format = DXGI_FORMAT_UNKNOWN;
    std::optional<uint64_t> lastSerial;
};

static std::optional<SharedExportTex> create_shared_export_tex(
    ID3D11Device* device, uint32_t width, uint32_t height, DXGI_FORMAT format
) {
    D3D11_TEXTURE2D_DESC sharedDesc{};
    sharedDesc.Width = width;
    sharedDesc.Height = height;
    sharedDesc.MipLevels = 1;
    sharedDesc.ArraySize = 1;
    sharedDesc.Format = format;
    sharedDesc.SampleDesc.Count = 1;
    sharedDesc.Usage = D3D11_USAGE_DEFAULT;
    sharedDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    sharedDesc.MiscFlags = D3D11_RESOURCE_MISC_SHARED;

    ComPtr<ID3D11Texture2D> tex;
    if (FAILED(device->CreateTexture2D(&sharedDesc, nullptr, &tex)) || !tex) {
        return std::nullopt;
    }
    ComPtr<ID3D11RenderTargetView> rtv;
    if (FAILED(device->CreateRenderTargetView(tex.Get(), nullptr, &rtv)) || !rtv) {
        return std::nullopt;
    }
    ComPtr<IDXGIResource> dxgiRes;
    HANDLE h = nullptr;
    if (FAILED(tex.As(&dxgiRes)) || !dxgiRes || FAILED(dxgiRes->GetSharedHandle(&h)) || !h) {
        return std::nullopt;
    }
    SharedExportTex out;
    out.tex = std::move(tex);
    out.rtv = std::move(rtv);
    out.handle = reinterpret_cast<uint64_t>(h);
    out.width = width;
    out.height = height;
    out.format = format;
    return out;
}

static std::map<std::pair<uint32_t, uint64_t>, SharedExportTex> g_shared_exports;

struct ShaderPassUninitialized {};
struct ShaderPassFailed {};
struct ShaderPassResources {
    ComPtr<ID3D11VertexShader> vs;
    ComPtr<ID3D11PixelShader> ps;
    ComPtr<ID3D11SamplerState> sampler;
    ComPtr<ID3D11RasterizerState> raster;
};
using ShaderPassState = std::variant<ShaderPassUninitialized, ShaderPassResources, ShaderPassFailed>;

struct CursorPassResources {
    ComPtr<ID3D11VertexShader> vs;
    ComPtr<ID3D11PixelShader> ps;
    ComPtr<ID3D11RasterizerState> raster;
    ComPtr<ID3D11Buffer> constants;
};
using CursorPassState = std::variant<ShaderPassUninitialized, CursorPassResources, ShaderPassFailed>;

static ShaderPassState g_desktop_blit;
// The foveation squeeze pass, shared by every foveated stream.
static ShaderPassState g_desktop_warp;
// Hardware cursor compositing pass for DXGI desktop duplication.
static CursorPassState g_desktop_cursor;

// A triangle covering the viewport, uv 0..1 over it, origin top left.
static const char* FULLSCREEN_VS = R"(
    struct Out { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
    Out main(uint id : SV_VertexID) {
        Out o;
        float2 corner = float2((id << 1) & 2, id & 2);
        o.uv = corner;
        o.pos = float4(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
        return o;
    }
)";

static void release_desktop_sources() {
    g_desktop_blit = {};
    g_desktop_warp = {};
    g_desktop_cursor = {};
    g_shared_exports.clear();
    window_capture_shutdown();
    g_monitors.clear();
}

static IDXGIAdapter* device_adapter() {
    if (!g_device || !g_device->GetDevice()) {
        return nullptr;
    }
    IDXGIDevice* dxgi_device = nullptr;
    if (FAILED(g_device->GetDevice()->QueryInterface(__uuidof(IDXGIDevice), (void**)&dxgi_device))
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

// DXGI desktop duplication has to run on the encoding device, and that device must have been
// created with D3D11_CREATE_DEVICE_BGRA_SUPPORT.
static bool open_monitor(uint32_t index, MonitorCapture& slot) {
    if (slot.duplication) {
        return true;
    }
    IDXGIAdapter* adapter = device_adapter();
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
    ComPtr<IDXGIOutputDuplication> duplication;
    hr = output1->DuplicateOutput(g_device->GetDevice(), &duplication);
    output1->Release();
    if (FAILED(hr) || !duplication) {
        return false;
    }
    slot.duplication = std::move(duplication);
    return true;
}

struct CursorConstants {
    int32_t pointerPos[2];
    uint32_t shapeType;
    uint32_t padding;
};
static_assert(sizeof(CursorConstants) % 16 == 0, "constant buffers are whole registers");

static DXGI_FORMAT non_srgb_view_format(DXGI_FORMAT format) {
    if (format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB) {
        return DXGI_FORMAT_B8G8R8A8_UNORM;
    }
    if (format == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB) {
        return DXGI_FORMAT_B8G8R8X8_UNORM;
    }
    if (format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB) {
        return DXGI_FORMAT_R8G8B8A8_UNORM;
    }
    return format;
}

static bool ensure_cursor_pass() {
    if (std::holds_alternative<CursorPassResources>(g_desktop_cursor)) {
        return true;
    }
    if (std::holds_alternative<ShaderPassFailed>(g_desktop_cursor)) {
        return false;
    }
    ID3D11Device* device = g_device->GetDevice();
    const char* ps_src = R"(
        Texture2D bgTex : register(t0);
        Texture2D curTex : register(t1);
        cbuffer CursorCB : register(b0) {
            int2 pointerPos;
            uint shapeType;
            uint padding;
        };
        float4 main(float4 pos : SV_Position) : SV_Target {
            int2 dstPx = int2(pos.xy);
            int2 curPx = dstPx - pointerPos;
            float4 bg = bgTex.Load(int3(dstPx, 0));
            float4 cur = curTex.Load(int3(curPx, 0));
            if (shapeType == 1u) {
                // DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME:
                // R = xorBit (0 or 1), G = andBit (0 or 1).
                bool xorBit = cur.r > 0.5;
                bool andBit = cur.g > 0.5;
                if (!andBit) {
                    float c = xorBit ? 1.0 : 0.0;
                    return float4(c, c, c, 1.0);
                }
                if (xorBit) {
                    return float4(saturate(1.0 - bg.rgb), bg.a);
                }
                return bg;
            }
            if (shapeType == 4u) {
                // DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR:
                // A == 0 => opaque cur.rgb; A != 0 => bg.rgb XOR cur.rgb.
                if (cur.a < 0.5) {
                    return float4(cur.rgb, 1.0);
                }
                uint3 bgU = uint3(round(saturate(bg.rgb) * 255.0));
                uint3 curU = uint3(round(saturate(cur.rgb) * 255.0));
                return float4(float3(bgU ^ curU) / 255.0, bg.a);
            }
            // DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR: straight alpha over background.
            return float4(lerp(bg.rgb, cur.rgb, cur.a), bg.a);
        }
    )";
    CursorPassResources res;
    ID3DBlob* vs_blob = nullptr;
    ID3DBlob* ps_blob = nullptr;
    ID3DBlob* errors = nullptr;
    if (FAILED(D3DCompile(FULLSCREEN_VS, strlen(FULLSCREEN_VS), nullptr, nullptr, nullptr, "main", "vs_4_0", 0, 0, &vs_blob, &errors))
        || FAILED(D3DCompile(ps_src, strlen(ps_src), nullptr, nullptr, nullptr, "main", "ps_4_0", 0, 0, &ps_blob, &errors))
        || FAILED(device->CreateVertexShader(vs_blob->GetBufferPointer(), vs_blob->GetBufferSize(), nullptr, &res.vs))
        || FAILED(device->CreatePixelShader(ps_blob->GetBufferPointer(), ps_blob->GetBufferSize(), nullptr, &res.ps))) {
        g_desktop_cursor = ShaderPassFailed{};
        if (vs_blob) vs_blob->Release();
        if (ps_blob) ps_blob->Release();
        if (errors) errors->Release();
        return false;
    }
    vs_blob->Release();
    ps_blob->Release();
    if (errors) errors->Release();

    D3D11_RASTERIZER_DESC raster_desc{};
    raster_desc.FillMode = D3D11_FILL_SOLID;
    raster_desc.CullMode = D3D11_CULL_NONE;
    D3D11_BUFFER_DESC cb_desc{};
    cb_desc.ByteWidth = sizeof(CursorConstants);
    cb_desc.Usage = D3D11_USAGE_DYNAMIC;
    cb_desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    cb_desc.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
    if (FAILED(device->CreateRasterizerState(&raster_desc, &res.raster))
        || FAILED(device->CreateBuffer(&cb_desc, nullptr, &res.constants))) {
        g_desktop_cursor = ShaderPassFailed{};
        return false;
    }
    g_desktop_cursor = std::move(res);
    return true;
}

static bool update_pointer_shape(MonitorCapture& slot, uint32_t bufferSize) {
    if (bufferSize == 0) {
        return false;
    }
    slot.pointerShapeBuf.resize(bufferSize);
    UINT required = 0;
    DXGI_OUTDUPL_POINTER_SHAPE_INFO shapeInfo{};
    HRESULT hr = slot.duplication->GetFramePointerShape(
        bufferSize, slot.pointerShapeBuf.data(), &required, &shapeInfo
    );
    if (FAILED(hr) || shapeInfo.Width == 0 || shapeInfo.Height == 0) {
        return false;
    }
    uint32_t width = shapeInfo.Width;
    uint32_t height = shapeInfo.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME
        ? shapeInfo.Height / 2
        : shapeInfo.Height;
    if (height == 0) {
        return false;
    }

    std::vector<uint8_t> rgba(static_cast<size_t>(width) * height * 4, 0);
    if (shapeInfo.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME) {
        uint32_t pitch = shapeInfo.Pitch;
        for (uint32_t y = 0; y < height; ++y) {
            const uint8_t* andRow = slot.pointerShapeBuf.data() + static_cast<size_t>(y) * pitch;
            const uint8_t* xorRow = slot.pointerShapeBuf.data() + static_cast<size_t>(y + height) * pitch;
            uint8_t* dstRow = rgba.data() + static_cast<size_t>(y) * width * 4;
            for (uint32_t x = 0; x < width; ++x) {
                uint8_t mask = static_cast<uint8_t>(0x80u >> (x & 7u));
                bool andBit = (andRow[x >> 3] & mask) != 0;
                bool xorBit = (xorRow[x >> 3] & mask) != 0;
                // BGRA layout: B=0, G=andBit, R=xorBit, A=255
                dstRow[x * 4 + 0] = 0;
                dstRow[x * 4 + 1] = andBit ? 255 : 0;
                dstRow[x * 4 + 2] = xorBit ? 255 : 0;
                dstRow[x * 4 + 3] = 255;
            }
        }
    } else {
        uint32_t pitch = shapeInfo.Pitch;
        uint32_t rowBytes = width * 4;
        for (uint32_t y = 0; y < height; ++y) {
            const uint8_t* srcRow = slot.pointerShapeBuf.data() + static_cast<size_t>(y) * pitch;
            uint8_t* dstRow = rgba.data() + static_cast<size_t>(y) * rowBytes;
            std::memcpy(dstRow, srcRow, rowBytes);
        }
    }

    D3D11_TEXTURE2D_DESC texDesc{};
    texDesc.Width = width;
    texDesc.Height = height;
    texDesc.MipLevels = 1;
    texDesc.ArraySize = 1;
    texDesc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    texDesc.SampleDesc.Count = 1;
    texDesc.Usage = D3D11_USAGE_IMMUTABLE;
    texDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;

    D3D11_SUBRESOURCE_DATA init{};
    init.pSysMem = rgba.data();
    init.SysMemPitch = width * 4;

    ID3D11Device* device = g_device->GetDevice();
    ComPtr<ID3D11Texture2D> tex;
    ComPtr<ID3D11ShaderResourceView> srv;
    if (FAILED(device->CreateTexture2D(&texDesc, &init, &tex)) || !tex) {
        return false;
    }
    if (FAILED(device->CreateShaderResourceView(tex.Get(), nullptr, &srv)) || !srv) {
        return false;
    }
    PointerShape shape{};
    shape.type = shapeInfo.Type;
    shape.width = width;
    shape.height = height;
    shape.tex = std::move(tex);
    shape.srv = std::move(srv);
    slot.pointerShape = std::move(shape);
    return true;
}

static bool composite_monitor_cursor(MonitorCapture& slot) {
    if (!slot.surface || !slot.surface->copy || !slot.surface->composited
        || !slot.surface->compositedRtv || !slot.surface->copySrv
        || !slot.pointerPos || !slot.pointerShape || !slot.pointerShape->srv
        || !ensure_cursor_pass()) {
        return false;
    }
    MonitorSurface& surf = *slot.surface;
    const PointerPos pos = *slot.pointerPos;
    const PointerShape& shape = *slot.pointerShape;

    ID3D11DeviceContext* context = g_device->GetContext();
    context->CopySubresourceRegion(
        surf.composited.Get(), 0, 0, 0, 0, surf.copy.Get(), 0, nullptr
    );

    int32_t clipLeft = pos.x < 0 ? 0 : pos.x;
    int32_t clipTop = pos.y < 0 ? 0 : pos.y;
    int32_t clipRight = pos.x + static_cast<int32_t>(shape.width);
    int32_t clipBottom = pos.y + static_cast<int32_t>(shape.height);
    if (clipRight > static_cast<int32_t>(surf.width)) {
        clipRight = static_cast<int32_t>(surf.width);
    }
    if (clipBottom > static_cast<int32_t>(surf.height)) {
        clipBottom = static_cast<int32_t>(surf.height);
    }
    if (clipRight <= clipLeft || clipBottom <= clipTop) {
        return true;
    }

    const auto& pass = std::get<CursorPassResources>(g_desktop_cursor);
    D3D11_MAPPED_SUBRESOURCE mapped{};
    if (FAILED(context->Map(pass.constants.Get(), 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped))) {
        return false;
    }
    CursorConstants cb{};
    cb.pointerPos[0] = pos.x;
    cb.pointerPos[1] = pos.y;
    cb.shapeType = shape.type;
    std::memcpy(mapped.pData, &cb, sizeof(cb));
    context->Unmap(pass.constants.Get(), 0);

    D3D11_VIEWPORT viewport{};
    viewport.TopLeftX = static_cast<float>(clipLeft);
    viewport.TopLeftY = static_cast<float>(clipTop);
    viewport.Width = static_cast<float>(clipRight - clipLeft);
    viewport.Height = static_cast<float>(clipBottom - clipTop);
    viewport.MaxDepth = 1.f;

    ID3D11RenderTargetView* rtv = surf.compositedRtv.Get();
    ID3D11ShaderResourceView* srvs[2] = { surf.copySrv.Get(), shape.srv.Get() };
    context->OMSetRenderTargets(1, &rtv, nullptr);
    context->OMSetBlendState(nullptr, nullptr, 0xffffffffu);
    context->RSSetViewports(1, &viewport);
    context->RSSetState(pass.raster.Get());
    context->VSSetShader(pass.vs.Get(), nullptr, 0);
    context->PSSetShader(pass.ps.Get(), nullptr, 0);
    context->PSSetShaderResources(0, 2, srvs);
    context->PSSetConstantBuffers(0, 1, pass.constants.GetAddressOf());
    context->IASetInputLayout(nullptr);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->Draw(3, 0);

    ID3D11ShaderResourceView* nulls[2] = { nullptr, nullptr };
    context->PSSetShaderResources(0, 2, nulls);
    ID3D11RenderTargetView* nullRtv = nullptr;
    context->OMSetRenderTargets(1, &nullRtv, nullptr);
    return true;
}

static ID3D11Texture2D* current_monitor_texture(const MonitorCapture& slot) {
    return slot.surface ? slot.surface->current_texture() : nullptr;
}

// The monitor's latest picture (with the hardware cursor composited when visible). Without a new
// one it is the previous copy, or null before the first frame arrived. `serial` points at a stamp
// that changes whenever the desktop image or visible cursor changed.
static ID3D11Texture2D* capture_monitor(uint32_t index, const uint64_t** serial) {
    MonitorCapture& slot = g_monitors[index];
    *serial = &slot.serial;
    if (!open_monitor(index, slot)) {
        return current_monitor_texture(slot);
    }
    DXGI_OUTDUPL_FRAME_INFO info{};
    IDXGIResource* resource = nullptr;
    HRESULT hr = slot.duplication->AcquireNextFrame(0, &info, &resource);
    if (hr == DXGI_ERROR_WAIT_TIMEOUT) {
        return current_monitor_texture(slot);
    }
    if (FAILED(hr)) {
        slot.reset_duplication();
        return current_monitor_texture(slot);
    }

    bool cursorChanged = false;
    if (info.LastMouseUpdateTime.QuadPart != 0) {
        std::optional<PointerPos> nextPos;
        if (info.PointerPosition.Visible != FALSE) {
            nextPos = PointerPos{ info.PointerPosition.Position.x, info.PointerPosition.Position.y };
        }
        if (nextPos != slot.pointerPos) {
            cursorChanged = true;
            slot.pointerPos = nextPos;
        }
    }
    if (info.PointerShapeBufferSize > 0) {
        if (update_pointer_shape(slot, info.PointerShapeBufferSize) && slot.pointerPos.has_value()) {
            cursorChanged = true;
        }
    }

    // Only the pointer moved or changed shape; re-composite onto the clean desktop copy.
    if (info.LastPresentTime.QuadPart == 0 && slot.surface) {
        resource->Release();
        slot.duplication->ReleaseFrame();
        if (cursorChanged) {
            slot.surface->output = (slot.pointerPos.has_value() && composite_monitor_cursor(slot))
                ? MonitorSurface::ActiveOutput::Composited
                : MonitorSurface::ActiveOutput::CleanCopy;
            slot.serial = next_content_serial();
        }
        return current_monitor_texture(slot);
    }

    ID3D11Texture2D* src = nullptr;
    hr = resource->QueryInterface(__uuidof(ID3D11Texture2D), (void**)&src);
    resource->Release();
    if (FAILED(hr) || !src) {
        slot.duplication->ReleaseFrame();
        return current_monitor_texture(slot);
    }
    D3D11_TEXTURE2D_DESC desc{};
    src->GetDesc(&desc);
    bool recreate = !slot.surface
        || slot.surface->width != desc.Width
        || slot.surface->height != desc.Height
        || slot.surface->format != desc.Format;
    if (recreate) {
        slot.surface.reset();

        D3D11_TEXTURE2D_DESC copyDesc = desc;
        copyDesc.MiscFlags = 0;
        copyDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        copyDesc.CPUAccessFlags = 0;
        copyDesc.Usage = D3D11_USAGE_DEFAULT;
        copyDesc.MipLevels = 1;
        copyDesc.ArraySize = 1;
        copyDesc.SampleDesc.Count = 1;
        copyDesc.SampleDesc.Quality = 0;
        ID3D11Device* device = g_device->GetDevice();
        MonitorSurface surf{};
        if (FAILED(device->CreateTexture2D(&copyDesc, nullptr, &surf.copy)) || !surf.copy) {
            src->Release();
            slot.duplication->ReleaseFrame();
            return nullptr;
        }
        surf.width = desc.Width;
        surf.height = desc.Height;
        surf.format = desc.Format;

        DXGI_FORMAT viewFormat = non_srgb_view_format(desc.Format);
        D3D11_SHADER_RESOURCE_VIEW_DESC srvDesc{};
        srvDesc.Format = viewFormat;
        srvDesc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
        srvDesc.Texture2D.MostDetailedMip = 0;
        srvDesc.Texture2D.MipLevels = 1;
        if (FAILED(device->CreateShaderResourceView(surf.copy.Get(), &srvDesc, &surf.copySrv))) {
            srvDesc.Format = desc.Format;
            device->CreateShaderResourceView(surf.copy.Get(), &srvDesc, &surf.copySrv);
        }

        D3D11_TEXTURE2D_DESC compDesc = copyDesc;
        compDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        if (SUCCEEDED(device->CreateTexture2D(&compDesc, nullptr, &surf.composited))
            && surf.composited) {
            D3D11_RENDER_TARGET_VIEW_DESC rtvDesc{};
            rtvDesc.Format = viewFormat;
            rtvDesc.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
            rtvDesc.Texture2D.MipSlice = 0;
            if (FAILED(device->CreateRenderTargetView(surf.composited.Get(), &rtvDesc, &surf.compositedRtv))) {
                rtvDesc.Format = desc.Format;
                device->CreateRenderTargetView(surf.composited.Get(), &rtvDesc, &surf.compositedRtv);
            }
        }
        slot.surface = std::move(surf);
    }
    g_device->GetContext()->CopySubresourceRegion(
        slot.surface->copy.Get(), 0, 0, 0, 0, src, 0, nullptr
    );
    src->Release();
    slot.duplication->ReleaseFrame();
    slot.surface->output = (slot.pointerPos.has_value() && composite_monitor_cursor(slot))
        ? MonitorSurface::ActiveOutput::Composited
        : MonitorSurface::ActiveOutput::CleanCopy;
    slot.serial = next_content_serial();
    return current_monitor_texture(slot);
}

static ID3D11Texture2D* capture_source(const DesktopRegion& region, const uint64_t** serial) {
    if (region.kind == 1) {
        return capture_window(g_device->GetDevice(), g_device->GetContext(), region.id, serial);
    }
    if (region.kind == 2) {
        return video_player_capture(
            g_device->GetDevice(), static_cast<uint32_t>(region.id), serial
        );
    }
    return capture_monitor(static_cast<uint32_t>(region.id), serial);
}

// Draws all of `source` into the viewport on `target`.
static bool blit_region(
    ID3D11Texture2D* source,
    ID3D11RenderTargetView* target,
    float x,
    float y,
    float width,
    float height
) {
    if (std::holds_alternative<ShaderPassFailed>(g_desktop_blit)
        || !source || !target || width < 1.f || height < 1.f) {
        return false;
    }
    ID3D11Device* device = g_device->GetDevice();
    ID3D11DeviceContext* context = g_device->GetContext();
    if (std::holds_alternative<ShaderPassUninitialized>(g_desktop_blit)) {
        const char* vs_src = FULLSCREEN_VS;
        const char* ps_src = R"(
            Texture2D tex : register(t0);
            SamplerState samp : register(s0);
            float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
                return tex.SampleLevel(samp, uv, 0);
            }
        )";
        ShaderPassResources res;
        ID3DBlob* vs_blob = nullptr;
        ID3DBlob* ps_blob = nullptr;
        ID3DBlob* errors = nullptr;
        if (FAILED(D3DCompile(vs_src, strlen(vs_src), nullptr, nullptr, nullptr, "main", "vs_4_0", 0, 0, &vs_blob, &errors))
            || FAILED(D3DCompile(ps_src, strlen(ps_src), nullptr, nullptr, nullptr, "main", "ps_4_0", 0, 0, &ps_blob, &errors))
            || FAILED(device->CreateVertexShader(vs_blob->GetBufferPointer(), vs_blob->GetBufferSize(), nullptr, &res.vs))
            || FAILED(device->CreatePixelShader(ps_blob->GetBufferPointer(), ps_blob->GetBufferSize(), nullptr, &res.ps))) {
            g_desktop_blit = ShaderPassFailed{};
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
        if (FAILED(device->CreateSamplerState(&sampler_desc, &res.sampler))
            || FAILED(device->CreateRasterizerState(&raster_desc, &res.raster))) {
            g_desktop_blit = ShaderPassFailed{};
            return false;
        }
        g_desktop_blit = std::move(res);
    }
    const auto& blit = std::get<ShaderPassResources>(g_desktop_blit);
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
    context->RSSetState(blit.raster.Get());
    context->VSSetShader(blit.vs.Get(), nullptr, 0);
    context->PSSetShader(blit.ps.Get(), nullptr, 0);
    context->PSSetShaderResources(0, 1, &srv);
    context->PSSetSamplers(0, 1, blit.sampler.GetAddressOf());
    context->IASetInputLayout(nullptr);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->Draw(3, 0);
    ID3D11ShaderResourceView* unbound = nullptr;
    context->PSSetShaderResources(0, 1, &unbound);
    srv->Release();
    return true;
}

// The squeeze pass's constants, laid out as its cbuffer. Sizes are in pixels.
struct DesktopWarpConstants {
    float sourceSize[2];
    float outputSize[2];
    float viewRatio[2];
    float centerSize[2];
    float edgeRatio[2];
    float centerShift[2];
    // Views across and down, as floats for the shader.
    float views[2];
    float padding[2];
};
static_assert(sizeof(DesktopWarpConstants) % 16 == 0, "constant buffers are whole registers");

// The squeeze reads the composed picture as color, so it has to be an RGB format. An HDR picture
// leaves the composition already converted to planar YUV.
static bool warp_format_supported(DXGI_FORMAT format) {
    switch (format) {
    case DXGI_FORMAT_R8G8B8A8_UNORM:
    case DXGI_FORMAT_R8G8B8A8_UNORM_SRGB:
    case DXGI_FORMAT_B8G8R8A8_UNORM:
    case DXGI_FORMAT_B8G8R8A8_UNORM_SRGB:
    case DXGI_FORMAT_B8G8R8X8_UNORM:
    case DXGI_FORMAT_B8G8R8X8_UNORM_SRGB:
    case DXGI_FORMAT_R10G10B10A2_UNORM:
    case DXGI_FORMAT_R16G16B16A16_FLOAT:
        return true;
    default:
        return false;
    }
}

static bool warp_shaders_ready() {
    if (std::holds_alternative<ShaderPassFailed>(g_desktop_warp)) {
        return false;
    }
    if (std::holds_alternative<ShaderPassResources>(g_desktop_warp)) {
        return true;
    }
    // VR's CompressAxisAlignedPixelShader per view: the same forward map and the same box filter
    // over each output pixel's footprint, without the right eye's mirror. Every view tile is
    // squeezed alike around the same center. Tile uv past viewRatio is padding and stays black.
    const char* ps_src = R"(
        cbuffer Warp : register(b0) {
            float2 sourceSize;
            float2 outputSize;
            float2 viewRatio;
            float2 centerSize;
            float2 edgeRatio;
            float2 centerShift;
            float2 views;
            float2 padding;
        };
        Texture2D picture : register(t0);
        SamplerState samp : register(s0);

        // The outermost encoded pixels cover about twice edgeRatio source texels per axis.
        static const int MAX_TAPS_PER_AXIS = 16;
        // A footprint up to a quarter texel past a whole count keeps that tap count, so the
        // 1:1 center stays at one tap despite float error.
        static const float FOOTPRINT_TOLERANCE = .25;

        float CompressAxis(float u, float cs, float sh, float er) {
            float c0 = (1. - cs) / 2.;
            float c1 = (er - 1.) * c0 * (sh + 1.) / er;
            float c2 = (er - 1.) * cs + 1.;
            float loBound = c0 * (sh + 1.) / c2;
            float hiBound = c0 * (sh - 1.) / c2 + 1.;
            float center = u * c2 / er + c1;
            // Only the selected piece is evaluated: a zero-width edge at an endpoint would
            // otherwise turn the whole picture into NaN.
            if (u < loBound) {
                float g1 = u / max(loBound, 1e-6);
                return g1 * center + (1. - g1) * (u * c2);
            }
            if (u > hiBound) {
                float g2 = (1. - u) / max(1. - hiBound, 1e-6);
                return g2 * center + (1. - g2) * ((u - 1.) * c2 + 1.);
            }
            return center;
        }

        float2 SourceUV(float2 u) {
            return float2(
                CompressAxis(u.x, centerSize.x, centerShift.x, edgeRatio.x),
                CompressAxis(u.y, centerSize.y, centerShift.y, edgeRatio.y)
            );
        }

        float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
            float2 tile = min(floor(uv * views), views - 1.);
            float2 viewUV = (uv * views - tile) / viewRatio;
            if (viewUV.x > 1. || viewUV.y > 1.) {
                return float4(0., 0., 0., 1.);
            }
            // Box-filter the source area this output pixel covers: one bilinear tap reads only
            // 2x2 texels of a peripheral pixel's several, which aliases text as it moves. The
            // map is separable, so the per-axis extent comes from the pixel's corners. The map
            // works in one view's units; the taps in the whole picture's.
            float2 halfPixel = .5 / (outputSize / views * viewRatio);
            float2 center = (tile + SourceUV(viewUV)) / views;
            float2 footprint =
                (SourceUV(viewUV + halfPixel) - SourceUV(viewUV - halfPixel)) / views;
            int2 taps = clamp(
                int2(ceil(abs(footprint) * sourceSize - FOOTPRINT_TOLERANCE)),
                1,
                MAX_TAPS_PER_AXIS
            );
            // Taps stay half a texel inside this view's rectangle, so they repeat its edge
            // texels instead of reading a neighbor view (for one view: what the sampler's clamp
            // does anyway).
            float2 lo = tile / views + .5 / sourceSize;
            float2 hi = (tile + 1.) / views - .5 / sourceSize;
            float4 sum = 0.;
            [loop] for (int y = 0; y < taps.y; y++) {
                [loop] for (int x = 0; x < taps.x; x++) {
                    // Zero offset for a single tap, so the 1:1 center samples exactly.
                    float2 offset = (float2(x, y) + .5) / float2(taps) - .5;
                    float2 at = clamp(center + footprint * offset, lo, hi);
                    sum += picture.SampleLevel(samp, at, 0.);
                }
            }
            return sum / float(taps.x * taps.y);
        }
    )";
    ID3D11Device* device = g_device->GetDevice();
    ComPtr<ID3DBlob> vs_blob;
    ComPtr<ID3DBlob> ps_blob;
    ComPtr<ID3DBlob> errors;
    HRESULT hr = D3DCompile(
        FULLSCREEN_VS,
        strlen(FULLSCREEN_VS),
        nullptr,
        nullptr,
        nullptr,
        "main",
        "vs_4_0",
        0,
        0,
        &vs_blob,
        &errors
    );
    if (SUCCEEDED(hr)) {
        errors.Reset();
        hr = D3DCompile(
            ps_src, strlen(ps_src), nullptr, nullptr, nullptr, "main", "ps_4_0", 0, 0, &ps_blob,
            &errors
        );
    }
    if (FAILED(hr)) {
        g_desktop_warp = ShaderPassFailed{};
        fprintf(
            stderr,
            "BALVR desktop: the foveation shader did not compile: %s\n",
            errors ? static_cast<const char*>(errors->GetBufferPointer()) : "no message"
        );
        return false;
    }
    D3D11_SAMPLER_DESC sampler_desc{};
    sampler_desc.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    sampler_desc.AddressU = D3D11_TEXTURE_ADDRESS_CLAMP;
    sampler_desc.AddressV = D3D11_TEXTURE_ADDRESS_CLAMP;
    sampler_desc.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
    sampler_desc.MaxLOD = D3D11_FLOAT32_MAX;
    D3D11_RASTERIZER_DESC raster_desc{};
    raster_desc.FillMode = D3D11_FILL_SOLID;
    raster_desc.CullMode = D3D11_CULL_NONE;
    ShaderPassResources res;
    if (FAILED(device->CreateVertexShader(
            vs_blob->GetBufferPointer(), vs_blob->GetBufferSize(), nullptr, &res.vs
        ))
        || FAILED(device->CreatePixelShader(
            ps_blob->GetBufferPointer(), ps_blob->GetBufferSize(), nullptr, &res.ps
        ))
        || FAILED(device->CreateSamplerState(&sampler_desc, &res.sampler))
        || FAILED(device->CreateRasterizerState(&raster_desc, &res.raster))) {
        g_desktop_warp = ShaderPassFailed{};
        fprintf(stderr, "BALVR desktop: the foveation pass could not be created\n");
        return false;
    }
    g_desktop_warp = std::move(res);
    return true;
}

// Squeezes `source` into all of `target`, a width x height picture, with `constants`.
static bool warp_picture(
    ID3D11ShaderResourceView* source,
    ID3D11RenderTargetView* target,
    ID3D11Buffer* constants,
    UINT width,
    UINT height
) {
    if (!warp_shaders_ready()) {
        return false;
    }
    const auto& warp = std::get<ShaderPassResources>(g_desktop_warp);
    ID3D11DeviceContext* context = g_device->GetContext();
    D3D11_VIEWPORT viewport{};
    viewport.Width = static_cast<float>(width);
    viewport.Height = static_cast<float>(height);
    viewport.MaxDepth = 1.f;
    context->OMSetRenderTargets(1, &target, nullptr);
    context->RSSetViewports(1, &viewport);
    context->RSSetState(warp.raster.Get());
    context->VSSetShader(warp.vs.Get(), nullptr, 0);
    context->PSSetShader(warp.ps.Get(), nullptr, 0);
    context->PSSetConstantBuffers(0, 1, &constants);
    context->PSSetShaderResources(0, 1, &source);
    context->PSSetSamplers(0, 1, warp.sampler.GetAddressOf());
    context->IASetInputLayout(nullptr);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->Draw(3, 0);
    // The encoder reads the target next, and the composition writes the source next frame.
    ID3D11ShaderResourceView* unbound_source = nullptr;
    ID3D11RenderTargetView* unbound_target = nullptr;
    context->PSSetShaderResources(0, 1, &unbound_source);
    context->OMSetRenderTargets(1, &unbound_target, nullptr);
    return true;
}

static bool covers_picture(const DesktopRegion& region) {
    return region.picture[0] <= 0.001f && region.picture[1] <= 0.001f
        && region.picture[2] >= 0.999f && region.picture[3] >= 0.999f;
}

// One source texture this frame and the region it fills.
struct DesktopLayer {
    ID3D11Texture2D* texture;
    const DesktopRegion* region;
    // Content serial of `texture`.
    uint64_t serial;
};

// Frames still encoded after a stream's sources stop changing, so the encoder can sharpen the
// still picture with the bitrate the moving one was using.
static constexpr int SETTLE_FRAMES = 4;

// Submitted frames whose center shift a foveated stream remembers. The encoders hold only a few
// frames, so their packets ask long before this many newer frames were submitted.
static constexpr size_t MAX_FRAME_CENTERS = 32;

// One desktop video stream: its own settings with the picture size and rate, its composition
// pass, and its encoder. Everything that can reach the encoder runs inside a SessionScope, so
// Settings_Instance() and the encoder's output callbacks see this stream.
class DesktopEncodeSession {
public:
    // Without `foveation` the picture is encoded as composed.
    DesktopEncodeSession(
        const Settings& settings, uint8_t stream, const DesktopFoveation* foveation
    )
        : m_settings(settings)
        , m_stream(stream) {
        if (foveation) {
            FoveationWarp warp;
            warp.config = *foveation;
            warp.centerShift[0] = foveation->centerShift[0];
            warp.centerShift[1] = foveation->centerShift[1];
            // Zero views means an older or careless caller: a flat picture.
            for (uint32_t& views : warp.config.views) {
                views = views ? views : 1;
            }
            m_foveation = std::move(warp);
        }
    }

    ~DesktopEncodeSession();

    // Builds the composition pass and the encoder. Throws when either fails.
    void Start();

    uint8_t Stream() const { return m_stream; }

    const Settings& GetSettings() const { return m_settings; }

    void InsertIDR() { m_scheduler.InsertIDR(); }

    // The aligned center shift the squeeze uses from the next frame on. A new center is encoded
    // again over the settling frames, so a still picture sharpens where the eyes moved to.
    // Ignored without foveation.
    void SetFoveationCenter(float shiftX, float shiftY);

    // The center shift the frame submitted with `timestampNs` was squeezed with. False without
    // foveation or for a frame no longer remembered.
    bool FrameFoveationCenter(uint64_t timestampNs, float* shiftX, float* shiftY) const;

    // Whether this frame is worth encoding: a source changed since the last one, a key frame is
    // owed, or the picture is still settling. A still picture is not encoded again, so the
    // encoder's time goes to the streams that move.
    bool WantsFrame(const std::vector<DesktopLayer>& layers);

    // Draws this frame's sources into the picture and runs the color passes. False when
    // there is nothing to encode.
    bool Compose(const std::vector<DesktopLayer>& layers, uint64_t timestampNs);

    // Hands the composed picture, squeezed when foveated, to the encoder. AMF finishes it in
    // Finish, so every stream's picture is on the GPU before any of them is waited for. False
    // when nothing was handed over.
    bool Submit(uint64_t timestampNs);
    void Finish();

private:
    Settings m_settings;
    uint8_t m_stream;
    std::unique_ptr<FrameRender> m_render;
    std::shared_ptr<VideoEncoder> m_encoder;
    // m_encoder when it is AMF, which splits submitting from finishing.
    VideoEncoderAMF* m_amf = nullptr;
    IDRScheduler m_scheduler;
    enum class FrameStage : uint8_t { Idle, Composed, SubmittedAmf };

    struct FrameCenter {
        uint64_t timestampNs;
        float shift[2];
    };
    struct FoveationWarpResources {
        // Encoder-sized squeezed picture, read from the composed one through pictureView.
        ComPtr<ID3D11Texture2D> warped;
        ComPtr<ID3D11RenderTargetView> warpedView;
        ComPtr<ID3D11ShaderResourceView> pictureView;
        ComPtr<ID3D11Buffer> constants;
        bool constantsDirty = true;
    };
    struct FoveationWarp {
        DesktopFoveation config{};
        // The center shift the next frame is squeezed with.
        float centerShift[2] = { 0.f, 0.f };
        // Populated on StartWarp(); nullopt when uninitialized or failed.
        std::optional<FoveationWarpResources> resources;
        // Center shift of each recently submitted frame, oldest first, for its video packet.
        std::deque<FrameCenter> frameCenters;
    };

    // Picture-sized target that several sources are drawn into before the color passes.
    ComPtr<ID3D11Texture2D> m_atlas;
    ComPtr<ID3D11RenderTargetView> m_atlasView;
    FrameStage m_frameStage = FrameStage::Idle;
    // Serial each source had when this stream last encoded it.
    std::map<std::pair<uint32_t, uint64_t>, uint64_t> m_seen;
    int m_settleFrames = 0;
    std::optional<FoveationWarp> m_foveation;
    // Why frames were encoded or skipped, and how often the foveation region moved, printed
    // every few seconds.
    struct WantReport {
        uint64_t startMs = 0;
        uint32_t changed = 0;
        uint32_t keyFrame = 0;
        uint32_t settling = 0;
        uint32_t skipped = 0;
        uint32_t regionMoves = 0;
    } m_wantReport;
    void CountWant(uint32_t WantReport::*counter);
    // Creates the squeezed picture and its pass's resources. Nullopt when the squeeze cannot run.
    std::optional<FoveationWarpResources> CreateWarpResources(const DesktopFoveation& foveation);
};

static thread_local DesktopEncodeSession* t_session = nullptr;

struct SessionScope {
    explicit SessionScope(DesktopEncodeSession* session)
        : m_previous(t_session) {
        t_session = session;
    }
    ~SessionScope() { t_session = m_previous; }

    DesktopEncodeSession* m_previous;
};

const Settings* desktop_session_settings() {
    return t_session ? &t_session->GetSettings() : nullptr;
}

DesktopEncodeSession::~DesktopEncodeSession() {
    SessionScope scope(this);
    if (m_encoder) {
        m_encoder->Shutdown();
    }
    m_amf = nullptr;
    m_encoder.reset();
    m_render.reset();
}

void DesktopEncodeSession::Start() {
    SessionScope scope(this);
    m_render = std::make_unique<FrameRender>(g_device);
    if (!m_render->Startup()) {
        throw MakeException("the composition pass did not start");
    }
    uint32_t width = 0;
    uint32_t height = 0;
    if (m_foveation) {
        // The composition stays at the full picture size; only the squeezed copy reaches the
        // encoder.
        const DesktopFoveation& cfg = m_foveation->config;
        width = cfg.encodedWidth;
        height = cfg.encodedHeight;
        m_settings.m_enableFoveatedEncoding = true;
        m_settings.m_foveatedEncoding.centerSize[0] = cfg.centerSize[0];
        m_settings.m_foveatedEncoding.centerSize[1] = cfg.centerSize[1];
        m_settings.m_foveatedEncoding.edgeRatio[0] = cfg.edgeRatio[0];
        m_settings.m_foveatedEncoding.edgeRatio[1] = cfg.edgeRatio[1];
    } else {
        m_render->GetEncodingResolution(&width, &height);
    }
    m_encoder = CreatePictureEncoder(g_device, width, height, EncodedPicture::Flat);
    m_amf = dynamic_cast<VideoEncoderAMF*>(m_encoder.get());
    if (m_foveation) {
        const DesktopFoveation& cfg = m_foveation->config;
        if (m_amf) {
            m_amf->UpdateCenterRoi(cfg.viewRatio, m_foveation->centerShift, cfg.views);
        }
        m_foveation->resources = CreateWarpResources(cfg);
        if (cfg.views[0] == 1 && cfg.views[1] == 1) {
            fprintf(
                stderr,
                "BALVR desktop: stream %u squeezes %ux%u into %ux%u\n",
                m_stream,
                m_settings.m_renderWidth,
                m_settings.m_renderHeight,
                width,
                height
            );
        } else {
            fprintf(
                stderr,
                "BALVR desktop: stream %u squeezes %ux%u into %ux%u in %ux%u views\n",
                m_stream,
                m_settings.m_renderWidth,
                m_settings.m_renderHeight,
                width,
                height,
                cfg.views[0],
                cfg.views[1]
            );
        }
    }

    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = static_cast<UINT>(m_settings.m_renderWidth);
    desc.Height = static_cast<UINT>(m_settings.m_renderHeight);
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    if (FAILED(g_device->GetDevice()->CreateTexture2D(&desc, nullptr, &m_atlas))
        || FAILED(g_device->GetDevice()->CreateRenderTargetView(m_atlas.Get(), nullptr, &m_atlasView)
        )) {
        throw MakeException("the %ux%u picture could not be created", desc.Width, desc.Height);
    }

    m_scheduler.OnStreamStart();
    fprintf(
        stderr,
        "BALVR desktop: stream %u encodes %ux%u at %d Hz\n",
        m_stream,
        width,
        height,
        m_settings.m_refreshRate
    );
}

std::optional<DesktopEncodeSession::FoveationWarpResources>
DesktopEncodeSession::CreateWarpResources(const DesktopFoveation& foveation) {
    ID3D11Device* device = g_device->GetDevice();
    ID3D11Texture2D* picture = m_render->GetTexture().Get();
    D3D11_TEXTURE2D_DESC desc{};
    picture->GetDesc(&desc);
    if (!warp_format_supported(desc.Format)) {
        fprintf(
            stderr,
            "BALVR desktop: stream %u cannot squeeze its picture of format %d, nothing will be "
            "encoded\n",
            m_stream,
            static_cast<int>(desc.Format)
        );
        return std::nullopt;
    }
    if (foveation.encodedWidth == 0 || foveation.encodedHeight == 0) {
        fprintf(stderr, "BALVR desktop: stream %u has an empty squeezed picture\n", m_stream);
        return std::nullopt;
    }
    D3D11_TEXTURE2D_DESC warped_desc{};
    warped_desc.Width = foveation.encodedWidth;
    warped_desc.Height = foveation.encodedHeight;
    warped_desc.MipLevels = 1;
    warped_desc.ArraySize = 1;
    warped_desc.Format = desc.Format;
    warped_desc.SampleDesc.Count = 1;
    warped_desc.Usage = D3D11_USAGE_DEFAULT;
    warped_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    D3D11_BUFFER_DESC constants_desc{};
    constants_desc.ByteWidth = sizeof(DesktopWarpConstants);
    constants_desc.Usage = D3D11_USAGE_DEFAULT;
    constants_desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    FoveationWarpResources res;
    if (FAILED(device->CreateTexture2D(&warped_desc, nullptr, &res.warped))
        || FAILED(device->CreateRenderTargetView(res.warped.Get(), nullptr, &res.warpedView))
        || FAILED(device->CreateShaderResourceView(picture, nullptr, &res.pictureView))
        || FAILED(device->CreateBuffer(&constants_desc, nullptr, &res.constants))) {
        fprintf(
            stderr,
            "BALVR desktop: stream %u could not create its %ux%u squeezed picture\n",
            m_stream,
            warped_desc.Width,
            warped_desc.Height
        );
        return std::nullopt;
    }
    // Compiled now, so a stream that cannot squeeze says so when it starts.
    if (!warp_shaders_ready()) {
        return std::nullopt;
    }
    return res;
}

void DesktopEncodeSession::CountWant(uint32_t WantReport::*counter) {
    auto& report = m_wantReport;
    const uint64_t now = GetTickCount64();
    if (report.startMs == 0) {
        report.startMs = now;
    }
    ++(report.*counter);
    if (now - report.startMs >= 5000) {
        fprintf(
            stderr,
            "BALVR desktop: stream %u over %.1f s: %u changed, %u key frame, %u settling, %u "
            "skipped, %u region moves\n",
            m_stream,
            (now - report.startMs) / 1000.0,
            report.changed,
            report.keyFrame,
            report.settling,
            report.skipped,
            report.regionMoves
        );
        report = WantReport{ now };
    }
}

void DesktopEncodeSession::SetFoveationCenter(float shiftX, float shiftY) {
    if (!m_foveation
        || (shiftX == m_foveation->centerShift[0] && shiftY == m_foveation->centerShift[1])) {
        return;
    }
    SessionScope scope(this);
    m_foveation->centerShift[0] = shiftX;
    m_foveation->centerShift[1] = shiftY;
    if (m_foveation->resources) {
        m_foveation->resources->constantsDirty = true;
    }
    if (m_amf) {
        m_amf->UpdateCenterRoi(
            m_foveation->config.viewRatio, m_foveation->centerShift, m_foveation->config.views
        );
    }
    ++m_wantReport.regionMoves;
    m_settleFrames = SETTLE_FRAMES;
}

bool DesktopEncodeSession::FrameFoveationCenter(
    uint64_t timestampNs, float* shiftX, float* shiftY
) const {
    if (!m_foveation) {
        return false;
    }
    // Newest first: the frame asked about is almost always the one just submitted.
    for (auto frame = m_foveation->frameCenters.rbegin();
         frame != m_foveation->frameCenters.rend();
         ++frame) {
        if (frame->timestampNs == timestampNs) {
            *shiftX = frame->shift[0];
            *shiftY = frame->shift[1];
            return true;
        }
    }
    return false;
}

bool DesktopEncodeSession::WantsFrame(const std::vector<DesktopLayer>& layers) {
    bool changed = false;
    for (const auto& layer : layers) {
        uint64_t& seen = m_seen[std::make_pair(layer.region->kind, layer.region->id)];
        if (seen != layer.serial) {
            seen = layer.serial;
            changed = true;
        }
    }
    if (changed) {
        m_settleFrames = SETTLE_FRAMES;
        CountWant(&WantReport::changed);
        return true;
    }
    if (m_scheduler.IsScheduled()) {
        CountWant(&WantReport::keyFrame);
        return true;
    }
    if (m_settleFrames > 0) {
        --m_settleFrames;
        CountWant(&WantReport::settling);
        return true;
    }
    CountWant(&WantReport::skipped);
    return false;
}

bool DesktopEncodeSession::Compose(const std::vector<DesktopLayer>& layers, uint64_t timestampNs) {
    m_frameStage = FrameStage::Idle;
    if (layers.empty()) {
        return false;
    }
    // One source over the whole picture is scaled by the color pass itself.
    if (layers.size() == 1 && covers_picture(*layers[0].region)) {
        if (m_render->RenderPicture(layers[0].texture, timestampNs)) {
            m_frameStage = FrameStage::Composed;
            return true;
        }
        return false;
    }
    auto* context = g_device->GetContext();
    float black[4] = { 0.f, 0.f, 0.f, 1.f };
    context->ClearRenderTargetView(m_atlasView.Get(), black);
    const float width = static_cast<float>(m_settings.m_renderWidth);
    const float height = static_cast<float>(m_settings.m_renderHeight);
    bool drawn = false;
    for (const auto& layer : layers) {
        const float* cell = layer.region->picture;
        drawn |= blit_region(
            layer.texture,
            m_atlasView.Get(),
            cell[0] * width,
            cell[1] * height,
            (cell[2] - cell[0]) * width,
            (cell[3] - cell[1]) * height
        );
    }
    ID3D11RenderTargetView* unbound = nullptr;
    context->OMSetRenderTargets(1, &unbound, nullptr);
    if (!drawn) {
        return false;
    }
    if (m_render->RenderPicture(m_atlas.Get(), timestampNs)) {
        m_frameStage = FrameStage::Composed;
        return true;
    }
    return false;
}

bool DesktopEncodeSession::Submit(uint64_t timestampNs) {
    if (m_frameStage != FrameStage::Composed || !m_encoder) {
        m_frameStage = FrameStage::Idle;
        return false;
    }
    // Transition out of Composed before submitting so a thrown Submit() never leaves Finish()
    // thinking a frame is in flight.
    m_frameStage = FrameStage::Idle;
    ID3D11Texture2D* picture = m_render->GetTexture().Get();
    if (m_foveation) {
        // The encoder was made at the squeezed size, so an unsqueezed picture cannot stand in.
        // Why the squeeze cannot run was logged when it first failed.
        if (!m_foveation->resources) {
            return false;
        }
        const DesktopFoveation& foveation = m_foveation->config;
        auto& res = *m_foveation->resources;
        if (res.constantsDirty) {
            const DesktopWarpConstants constants = {
                { static_cast<float>(m_settings.m_renderWidth),
                  static_cast<float>(m_settings.m_renderHeight) },
                { static_cast<float>(foveation.encodedWidth),
                  static_cast<float>(foveation.encodedHeight) },
                { foveation.viewRatio[0], foveation.viewRatio[1] },
                { foveation.centerSize[0], foveation.centerSize[1] },
                { foveation.edgeRatio[0], foveation.edgeRatio[1] },
                { m_foveation->centerShift[0], m_foveation->centerShift[1] },
                { static_cast<float>(foveation.views[0]),
                  static_cast<float>(foveation.views[1]) },
                { 0.f, 0.f },
            };
            g_device->GetContext()->UpdateSubresource(
                res.constants.Get(), 0, nullptr, &constants, 0, 0
            );
            res.constantsDirty = false;
        }
        if (!warp_picture(
                res.pictureView.Get(),
                res.warpedView.Get(),
                res.constants.Get(),
                foveation.encodedWidth,
                foveation.encodedHeight
            )) {
            m_foveation->resources.reset();
            return false;
        }
        picture = res.warped.Get();
        // Recorded before the encoder sees the frame: a synchronous encoder sends its packet
        // from inside Transmit.
        m_foveation->frameCenters.push_back(
            { timestampNs, { m_foveation->centerShift[0], m_foveation->centerShift[1] } }
        );
        while (m_foveation->frameCenters.size() > MAX_FRAME_CENTERS) {
            m_foveation->frameCenters.pop_front();
        }
    }
    const bool insertIdr = m_scheduler.CheckIDRInsertion();
    if (m_amf) {
        m_amf->Submit(picture, timestampNs, timestampNs, insertIdr);
        m_frameStage = FrameStage::SubmittedAmf;
    } else {
        m_encoder->Transmit(picture, timestampNs, timestampNs, insertIdr);
    }
    return true;
}

void DesktopEncodeSession::Finish() {
    if (m_frameStage == FrameStage::SubmittedAmf && m_amf) {
        m_frameStage = FrameStage::Idle;
        m_amf->Finish();
    } else {
        m_frameStage = FrameStage::Idle;
    }
}

static bool init_device(uint32_t adapter_index) {
    if (g_device) {
        return true;
    }
    auto device = std::make_shared<CD3DRender>();
    if (!device->Initialize(adapter_index) && !device->Initialize(0)) {
        fprintf(stderr, "BALVR desktop: D3D11 device init failed\n");
        return false;
    }
    g_device = device;
    return true;
}

extern "C" bool balvr_desktop_device_init(uint32_t adapter_index) {
    std::lock_guard<std::mutex> guard(g_device_lock);
    return init_device(adapter_index);
}

// Every session must be destroyed first. The device stays while a video is open, as the video
// decodes on it and the next capture thread must capture its frames on the same device.
extern "C" void balvr_desktop_shutdown() {
    std::lock_guard<std::mutex> guard(g_device_lock);
    release_desktop_sources();
    if (video_player_count() == 0) {
        g_device.reset();
    }
}

// Starts playing the file at the null-terminated UTF-16 `path`, on the streamer's device, which
// is opened on `adapter_index` when no capture runs. 0 when no player could be made.
extern "C" uint32_t balvr_desktop_video_open(const wchar_t* path, uint32_t adapter_index) {
    std::lock_guard<std::mutex> guard(g_device_lock);
    if (!init_device(adapter_index)) {
        return 0;
    }
    return video_player_open(g_device->GetDevice(), path);
}

extern "C" uint32_t balvr_desktop_outputs(DesktopOutputDesc* out, uint32_t capacity) {
    IDXGIAdapter* adapter = device_adapter();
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

// `settings` describes this stream's picture: m_renderWidth x m_renderHeight at m_refreshRate.
// With `foveation` that picture is squeezed into foveation's encoded size before encoding.
extern "C" DesktopEncodeSession* balvr_desktop_session_create(
    const Settings* settings, uint8_t stream, const DesktopFoveation* foveation
) {
    if (!settings || !g_device) {
        return nullptr;
    }
    auto session = std::make_unique<DesktopEncodeSession>(*settings, stream, foveation);
    try {
        session->Start();
    } catch (const std::exception& error) {
        fprintf(stderr, "BALVR desktop: stream %u did not start: %s\n", stream, error.what());
        return nullptr;
    }
    return session.release();
}

extern "C" void balvr_desktop_session_destroy(DesktopEncodeSession* session) { delete session; }

extern "C" void balvr_desktop_session_insert_idr(DesktopEncodeSession* session) {
    if (session) {
        session->InsertIDR();
    }
}

// New region center, an aligned shift per axis. Ignored for an unfoveated session.
extern "C" void balvr_desktop_session_set_foveation_center(
    DesktopEncodeSession* session, float shiftX, float shiftY
) {
    if (session) {
        session->SetFoveationCenter(shiftX, shiftY);
    }
}

// For the encoder output callbacks on this thread: the center shift the current stream squeezed
// the frame submitted with `timestampNs` with. False when it is unfoveated or the frame unknown.
extern "C" bool balvr_desktop_frame_foveation_center(
    uint64_t timestampNs, float* shiftX, float* shiftY
) {
    if (!t_session || !shiftX || !shiftY) {
        return false;
    }
    return t_session->FrameFoveationCenter(timestampNs, shiftX, shiftY);
}

// The stream whose encoder is running on this thread, or -1. The encoder's output callbacks use
// it to tell desktop streams apart.
extern "C" int32_t balvr_desktop_current_stream() {
    return t_session ? static_cast<int32_t>(t_session->Stream()) : -1;
}

// An encoder on this thread asked for a key frame of its own stream.
extern "C" void balvr_desktop_current_insert_idr() {
    if (t_session) {
        t_session->InsertIDR();
    }
}

// New frames of this window wake balvr_desktop_wait_frame. 0 watches none.
extern "C" void balvr_desktop_watch_window(uint64_t hwnd) {
    window_capture_watch(hwnd);
}

// Waits for a new frame of the watched window, at most `timeout_us`. True when one arrived.
extern "C" bool balvr_desktop_wait_frame(uint32_t timeout_us) {
    return window_capture_wait_frame(timeout_us);
}

// Captures every source once, composes each stream's picture, and encodes it. A stream whose
// sources drew nothing new is skipped (see WantsFrame). The output callbacks run on this thread
// before this returns. `encoded` is how many streams were handed to their encoder. False when a
// stream had no picture.
extern "C" bool balvr_desktop_encode(
    DesktopEncodeSession* const* sessions,
    uint32_t session_count,
    const DesktopRegion* regions,
    uint32_t region_count,
    uint64_t timestamp_ns,
    uint32_t* encoded
) {
    *encoded = 0;
    if (!g_device || !sessions || session_count == 0 || (!regions && region_count > 0)) {
        return false;
    }
    window_capture_begin_frame();
    struct Captured {
        uint32_t kind;
        uint64_t id;
        ID3D11Texture2D* texture;
        const uint64_t* serial;
    };
    static std::vector<Captured> captured;
    static std::vector<std::vector<DesktopLayer>> layers;
    captured.clear();
    auto find_captured = [&](uint32_t kind, uint64_t id) -> const Captured* {
        for (const auto& c : captured) {
            if (c.kind == kind && c.id == id) {
                return &c;
            }
        }
        return nullptr;
    };
    for (uint32_t index = 0; index < region_count; ++index) {
        const DesktopRegion& region = regions[index];
        if (region.session >= session_count || find_captured(region.kind, region.id) != nullptr) {
            continue;
        }
        const uint64_t* serial = nullptr;
        ID3D11Texture2D* texture = capture_source(region, &serial);
        captured.push_back(Captured{ region.kind, region.id, texture, serial });
    }
    // Window serials only change once their frames have been compared with the last ones.
    window_capture_resolve(g_device->GetContext());
    if (layers.size() < session_count) {
        layers.resize(session_count);
    }
    for (uint32_t i = 0; i < session_count; ++i) {
        layers[i].clear();
    }
    for (uint32_t index = 0; index < region_count; ++index) {
        const DesktopRegion& region = regions[index];
        if (region.session >= session_count) {
            continue;
        }
        const Captured* found = find_captured(region.kind, region.id);
        if (found && found->texture) {
            layers[region.session].push_back({ found->texture, &region, *found->serial });
        }
    }

    bool every_stream = true;
    for (uint32_t index = 0; index < session_count; ++index) {
        DesktopEncodeSession* session = sessions[index];
        SessionScope scope(session);
        try {
            if (!session->WantsFrame(layers[index])) {
                continue;
            }
            if (!session->Compose(layers[index], timestamp_ns)) {
                every_stream = false;
                continue;
            }
            if (!session->Submit(timestamp_ns)) {
                every_stream = false;
                continue;
            }
            ++*encoded;
        } catch (const std::exception& error) {
            fprintf(stderr, "BALVR desktop: stream %u submit threw: %s\n", session->Stream(), error.what());
            every_stream = false;
        }
    }
    for (uint32_t index = 0; index < session_count; ++index) {
        DesktopEncodeSession* session = sessions[index];
        SessionScope scope(session);
        try {
            session->Finish();
        } catch (const std::exception& error) {
            fprintf(stderr, "BALVR desktop: stream %u encode threw: %s\n", session->Stream(), error.what());
            every_stream = false;
        }
    }
    window_capture_end_frame();
    video_player_end_frame();
    return every_stream;
}

struct DesktopSharedSource {
    uint32_t kind;
    uint64_t id;
};

struct DesktopSharedExport {
    uint32_t kind;
    uint64_t id;
    uint64_t sharedHandle;
    uint32_t width;
    uint32_t height;
    uint32_t dxgiFormat;
};

// Capture-only export for PC-composited VR overlay overflow panels. Copies each requested
// source into a D3D11_RESOURCE_MISC_SHARED texture on content serial change and flushes so
// the VR server's Vulkan compositor can sample it cross-process via KMT handle.
extern "C" uint32_t balvr_desktop_export_shared(
    const DesktopSharedSource* sources,
    uint32_t count,
    DesktopSharedExport* out
) {
    if (!g_device) {
        return 0;
    }
    if (!sources || count == 0 || !out) {
        g_shared_exports.clear();
        return 0;
    }

    // Evict shared textures no longer requested.
    for (auto it = g_shared_exports.begin(); it != g_shared_exports.end();) {
        bool keep = false;
        for (uint32_t i = 0; i < count; ++i) {
            if (it->first.first == sources[i].kind && it->first.second == sources[i].id) {
                keep = true;
                break;
            }
        }
        if (!keep) {
            it = g_shared_exports.erase(it);
        } else {
            ++it;
        }
    }

    window_capture_begin_frame();
    struct Captured {
        uint32_t kind;
        uint64_t id;
        ID3D11Texture2D* texture;
        const uint64_t* serial;
    };
    std::vector<Captured> captured;
    captured.reserve(count);
    for (uint32_t i = 0; i < count; ++i) {
        DesktopRegion region{};
        region.kind = sources[i].kind;
        region.id = sources[i].id;
        const uint64_t* serial = nullptr;
        ID3D11Texture2D* texture = capture_source(region, &serial);
        captured.push_back(Captured{ sources[i].kind, sources[i].id, texture, serial });
    }
    window_capture_resolve(g_device->GetContext());

    ID3D11Device* device = g_device->GetDevice();
    ID3D11DeviceContext* context = g_device->GetContext();
    bool anyCopied = false;
    uint32_t written = 0;

    for (const auto& c : captured) {
        if (!c.texture) {
            continue;
        }
        D3D11_TEXTURE2D_DESC desc{};
        c.texture->GetDesc(&desc);
        if (desc.Width == 0 || desc.Height == 0) {
            continue;
        }

        // Always export as DXGI_FORMAT_B8G8R8A8_UNORM so legacy KMT shared handles succeed
        // across D3D11 -> Vulkan even when the desktop monitor is 10-bit/HDR/B8G8R8X8.
        constexpr DXGI_FORMAT kExportFormat = DXGI_FORMAT_B8G8R8A8_UNORM;
        const auto key = std::make_pair(c.kind, c.id);
        auto it = g_shared_exports.find(key);
        if (it == g_shared_exports.end()
            || it->second.width != desc.Width
            || it->second.height != desc.Height) {
            auto created = create_shared_export_tex(device, desc.Width, desc.Height, kExportFormat);
            if (!created) {
                if (it != g_shared_exports.end()) {
                    g_shared_exports.erase(it);
                }
                continue;
            }
            it = g_shared_exports.insert_or_assign(key, std::move(*created)).first;
        }
        auto& slot = it->second;

        const uint64_t serial = c.serial ? *c.serial : 0;
        if (!slot.lastSerial || *slot.lastSerial != serial || serial == 0) {
            if (desc.Format == kExportFormat) {
                context->CopySubresourceRegion(slot.tex.Get(), 0, 0, 0, 0, c.texture, 0, nullptr);
            } else {
                blit_region(
                    c.texture,
                    slot.rtv.Get(),
                    0.f,
                    0.f,
                    static_cast<float>(desc.Width),
                    static_cast<float>(desc.Height)
                );
                ID3D11RenderTargetView* unbound = nullptr;
                context->OMSetRenderTargets(1, &unbound, nullptr);
            }
            slot.lastSerial = serial;
            anyCopied = true;
        }

        out[written++] = DesktopSharedExport{
            c.kind,
            c.id,
            slot.handle,
            slot.width,
            slot.height,
            static_cast<uint32_t>(slot.format),
        };
    }

    if (anyCopied) {
        context->Flush();
    }
    window_capture_end_frame();
    video_player_end_frame();
    return written;
}
