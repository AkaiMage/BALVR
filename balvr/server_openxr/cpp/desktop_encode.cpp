#include "desktop_encode.h"

#include "CEncoder.h"
#include "window_capture.h"

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <d3d11.h>
#include <d3dcompiler.h>
#include <dxgi.h>
#include <dxgi1_2.h>
#include <map>
#include <memory>
#include <vector>
#include <wrl/client.h>

// The desktop streamer's D3D11 device. Capture, composition, and every stream's encoder use it
// from the capture thread only, so its immediate context has one user.
static std::shared_ptr<CD3DRender> g_device;

struct DesktopOutputDesc {
    uint32_t index;
    int32_t left;
    int32_t top;
    int32_t right;
    int32_t bottom;
};

// One source drawn into one stream's picture.
struct DesktopRegion {
    // Index of the stream's session in the sessions passed with this region.
    uint32_t session;
    // 0 is a monitor duplication with `id` the output index. 1 is the window `id`'s own capture,
    // so a window covered by another window on the desktop still shows its own contents.
    uint32_t kind;
    uint64_t id;
    // Where the source sits in the stream's picture: u0, v0, u1, v1, origin top left.
    float picture[4];
};

struct MonitorCapture {
    IDXGIOutputDuplication* duplication = nullptr;
    ID3D11Texture2D* copy = nullptr;
    // Content serial of the picture in `copy`.
    uint64_t serial = 0;
};

static std::map<uint32_t, MonitorCapture> g_monitors;

struct DesktopBlit {
    ComPtr<ID3D11VertexShader> vs;
    ComPtr<ID3D11PixelShader> ps;
    ComPtr<ID3D11SamplerState> sampler;
    ComPtr<ID3D11RasterizerState> raster;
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
    IDXGIOutputDuplication* duplication = nullptr;
    hr = output1->DuplicateOutput(g_device->GetDevice(), &duplication);
    output1->Release();
    if (FAILED(hr) || !duplication) {
        return false;
    }
    slot.duplication = duplication;
    return true;
}

// The monitor's latest picture. Without a new one it is the previous copy, or null before the
// first frame arrived. `serial` points at a stamp that changes only when the desktop image did.
static ID3D11Texture2D* capture_monitor(uint32_t index, const uint64_t** serial) {
    MonitorCapture& slot = g_monitors[index];
    *serial = &slot.serial;
    if (!open_monitor(index, slot)) {
        return slot.copy;
    }
    DXGI_OUTDUPL_FRAME_INFO info{};
    IDXGIResource* resource = nullptr;
    HRESULT hr = slot.duplication->AcquireNextFrame(0, &info, &resource);
    if (hr == DXGI_ERROR_WAIT_TIMEOUT) {
        return slot.copy;
    }
    // Only the pointer moved. The duplicated image has no pointer, so it is the same picture.
    if (SUCCEEDED(hr) && info.LastPresentTime.QuadPart == 0 && slot.copy) {
        resource->Release();
        slot.duplication->ReleaseFrame();
        return slot.copy;
    }
    if (FAILED(hr)) {
        slot.duplication->Release();
        slot.duplication = nullptr;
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
        if (FAILED(g_device->GetDevice()->CreateTexture2D(&copy, nullptr, &slot.copy))) {
            src->Release();
            slot.duplication->ReleaseFrame();
            return nullptr;
        }
    }
    g_device->GetContext()->CopySubresourceRegion(slot.copy, 0, 0, 0, 0, src, 0, nullptr);
    src->Release();
    slot.duplication->ReleaseFrame();
    slot.serial = next_content_serial();
    return slot.copy;
}

static ID3D11Texture2D* capture_source(const DesktopRegion& region, const uint64_t** serial) {
    if (region.kind == 1) {
        return capture_window(g_device->GetDevice(), g_device->GetContext(), region.id, serial);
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
    auto& vs = g_desktop_blit.vs;
    auto& ps = g_desktop_blit.ps;
    auto& sampler = g_desktop_blit.sampler;
    auto& raster = g_desktop_blit.raster;
    auto& failed = g_desktop_blit.failed;
    if (failed || !source || !target || width < 1.f || height < 1.f) {
        return false;
    }
    ID3D11Device* device = g_device->GetDevice();
    ID3D11DeviceContext* context = g_device->GetContext();
    if (!vs || !ps || !sampler || !raster) {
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
            Texture2D tex : register(t0);
            SamplerState samp : register(s0);
            float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
                return tex.SampleLevel(samp, uv, 0);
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
        if (FAILED(device->CreateSamplerState(&sampler_desc, &sampler))
            || FAILED(device->CreateRasterizerState(&raster_desc, &raster))) {
            failed = true;
            return false;
        }
    }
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
    context->IASetInputLayout(nullptr);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->Draw(3, 0);
    ID3D11ShaderResourceView* unbound = nullptr;
    context->PSSetShaderResources(0, 1, &unbound);
    srv->Release();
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

// One desktop video stream: its own settings with the picture size and rate, its composition
// pass, and its encoder. Everything that can reach the encoder runs inside a SessionScope, so
// Settings_Instance() and the encoder's output callbacks see this stream.
class DesktopEncodeSession {
public:
    DesktopEncodeSession(const Settings& settings, uint8_t stream)
        : m_settings(settings)
        , m_stream(stream) { }

    ~DesktopEncodeSession();

    // Builds the composition pass and the encoder. Throws when either fails.
    void Start();

    uint8_t Stream() const { return m_stream; }

    const Settings& GetSettings() const { return m_settings; }

    void InsertIDR() { m_scheduler.InsertIDR(); }

    // Whether this frame is worth encoding: a source changed since the last one, a key frame is
    // owed, or the picture is still settling. A still picture is not encoded again, so the
    // encoder's time goes to the streams that move.
    bool WantsFrame(const std::vector<DesktopLayer>& layers);

    // Draws this frame's sources into the picture and runs the color passes. False when
    // there is nothing to encode.
    bool Compose(const std::vector<DesktopLayer>& layers, uint64_t timestampNs);

    // Hands the composed picture to the encoder. AMF finishes it in Finish, so every stream's
    // picture is on the GPU before any of them is waited for.
    void Submit(uint64_t timestampNs);
    void Finish();

private:
    Settings m_settings;
    uint8_t m_stream;
    std::unique_ptr<FrameRender> m_render;
    std::shared_ptr<VideoEncoder> m_encoder;
    // m_encoder when it is AMF, which splits submitting from finishing.
    VideoEncoderAMF* m_amf = nullptr;
    IDRScheduler m_scheduler;
    // Picture-sized target that several sources are drawn into before the color passes.
    ComPtr<ID3D11Texture2D> m_atlas;
    ComPtr<ID3D11RenderTargetView> m_atlasView;
    bool m_composed = false;
    // Serial each source had when this stream last encoded it.
    std::map<std::pair<uint32_t, uint64_t>, uint64_t> m_seen;
    int m_settleFrames = 0;
    // Why frames were encoded or skipped, printed every few seconds.
    struct WantReport {
        uint64_t startMs = 0;
        uint32_t changed = 0;
        uint32_t keyFrame = 0;
        uint32_t settling = 0;
        uint32_t skipped = 0;
    } m_wantReport;
    void CountWant(uint32_t WantReport::*counter);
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
    m_render->GetEncodingResolution(&width, &height);
    m_encoder = CreatePictureEncoder(g_device, width, height, EncodedPicture::Flat);
    m_amf = dynamic_cast<VideoEncoderAMF*>(m_encoder.get());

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
            "skipped\n",
            m_stream,
            (now - report.startMs) / 1000.0,
            report.changed,
            report.keyFrame,
            report.settling,
            report.skipped
        );
        report = WantReport{ now };
    }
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
    m_composed = false;
    if (layers.empty()) {
        return false;
    }
    // One source over the whole picture is scaled by the color pass itself.
    if (layers.size() == 1 && covers_picture(*layers[0].region)) {
        m_composed = m_render->RenderPicture(layers[0].texture, timestampNs);
        return m_composed;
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
    m_composed = m_render->RenderPicture(m_atlas.Get(), timestampNs);
    return m_composed;
}

void DesktopEncodeSession::Submit(uint64_t timestampNs) {
    if (!m_composed || !m_encoder) {
        m_composed = false;
        return;
    }
    ID3D11Texture2D* picture = m_render->GetTexture().Get();
    const bool insertIdr = m_scheduler.CheckIDRInsertion();
    if (m_amf) {
        m_amf->Submit(picture, timestampNs, timestampNs, insertIdr);
    } else {
        m_composed = false;
        m_encoder->Transmit(picture, timestampNs, timestampNs, insertIdr);
    }
}

void DesktopEncodeSession::Finish() {
    if (m_composed && m_amf) {
        m_amf->Finish();
    }
    m_composed = false;
}

extern "C" bool balvr_desktop_device_init(uint32_t adapter_index) {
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

// Every session must be destroyed first.
extern "C" void balvr_desktop_shutdown() {
    release_desktop_sources();
    g_device.reset();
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
extern "C" DesktopEncodeSession* balvr_desktop_session_create(const Settings* settings, uint8_t stream) {
    if (!settings || !g_device) {
        return nullptr;
    }
    auto session = std::make_unique<DesktopEncodeSession>(*settings, stream);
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
        ID3D11Texture2D* texture;
        const uint64_t* serial;
    };
    std::map<std::pair<uint32_t, uint64_t>, Captured> captured;
    for (uint32_t index = 0; index < region_count; ++index) {
        const DesktopRegion& region = regions[index];
        const auto key = std::make_pair(region.kind, region.id);
        if (region.session >= session_count || captured.count(key) != 0) {
            continue;
        }
        const uint64_t* serial = nullptr;
        ID3D11Texture2D* texture = capture_source(region, &serial);
        captured.emplace(key, Captured{ texture, serial });
    }
    // Window serials only change once their frames have been compared with the last ones.
    window_capture_resolve(g_device->GetContext());
    std::vector<std::vector<DesktopLayer>> layers(session_count);
    for (uint32_t index = 0; index < region_count; ++index) {
        const DesktopRegion& region = regions[index];
        auto found = captured.find(std::make_pair(region.kind, region.id));
        if (found != captured.end() && found->second.texture) {
            layers[region.session].push_back({ found->second.texture, &region, *found->second.serial });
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
            session->Submit(timestamp_ns);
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
    return every_stream;
}
