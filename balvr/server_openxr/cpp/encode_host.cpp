#include "CEncoder.h"
#include "balvr_server/Utils.h"
#include "shared/d3drender.h"
#include "desktop_encode.h"

#include <cstdarg>
#include <cstdint>
#include <d3d11_1.h>
#include <dxgi.h>
#include <dxgi1_2.h>
#include <map>
#include <memory>
#include <mutex>
#include <stdio.h>
#include <string>
#include <utility>
#include <wrl/client.h>

static Settings g_settings{};
static std::shared_ptr<CD3DRender> g_d3d;
static int g_d3d_adapter = -1;
static bool g_is_amd = false;
static std::mutex g_encoder_mutex;
static std::shared_ptr<CEncoder> g_encoder;
static std::map<uint64_t, Microsoft::WRL::ComPtr<ID3D11Texture2D>> g_opened;

struct ScratchTexture {
    Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
    D3D11_TEXTURE2D_DESC desc{};
};

// Submissions are serialized under the Rust ENCODER mutex, so one reusable scratch pair per eye
// suffices instead of triplicating VRAM across every swapchain image handle.
static ScratchTexture g_scratch_array[2];
static ScratchTexture g_scratch_flat[2];

static std::shared_ptr<CEncoder> current_encoder() {
    std::lock_guard<std::mutex> lock(g_encoder_mutex);
    return g_encoder;
}

static void reset_scratch_textures() {
    auto encoder = current_encoder();
    for (int i = 0; i < 2; ++i) {
        if (encoder && g_scratch_flat[i].texture) {
            encoder->EvictInputView(g_scratch_flat[i].texture.Get());
        }
        g_scratch_flat[i] = {};
        g_scratch_array[i] = {};
    }
}

// Moves g_encoder out before joining its thread so callbacks on the encoder thread (such as
// RequestIDR -> balvr_openxr_encoder_insert_idr) cannot deadlock on g_encoder_mutex.
static void stop_current_encoder() {
    std::shared_ptr<CEncoder> encoder;
    {
        std::lock_guard<std::mutex> lock(g_encoder_mutex);
        encoder = std::move(g_encoder);
    }
    if (encoder) {
        encoder->Stop();
        encoder.reset();
    }
}

extern "C" void balvr_openxr_release_image(uint64_t handle) {
    auto encoder = current_encoder();
    if (auto found = g_opened.find(handle); found != g_opened.end()) {
        if (encoder) {
            encoder->EvictInputView(found->second.Get());
        }
        g_opened.erase(found);
    }
}

// A shared texture array ignores the slice index in CopySubresourceRegion on some AMD drivers.
// Copy the whole array onto a reusable private texture first on AMD; other GPUs copy the slice
// directly from the shared texture.
static ID3D11Texture2D* private_array(int slot, D3D11_TEXTURE2D_DESC desc) {
    ScratchTexture& scratch = g_scratch_array[slot];
    if (scratch.texture
        && scratch.desc.Width == desc.Width
        && scratch.desc.Height == desc.Height
        && scratch.desc.Format == desc.Format
        && scratch.desc.ArraySize == desc.ArraySize
        && scratch.desc.MipLevels == desc.MipLevels
        && scratch.desc.SampleDesc.Count == desc.SampleDesc.Count
        && scratch.desc.SampleDesc.Quality == desc.SampleDesc.Quality) {
        return scratch.texture.Get();
    }
    desc.MiscFlags = 0;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    desc.CPUAccessFlags = 0;
    desc.Usage = D3D11_USAGE_DEFAULT;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> copy;
    if (FAILED(g_d3d->GetDevice()->CreateTexture2D(&desc, nullptr, copy.GetAddressOf()))) {
        fprintf(stderr, "BALVR OpenXR: private eye copy failed\n");
        return nullptr;
    }
    scratch.texture = std::move(copy);
    scratch.desc = desc;
    return scratch.texture.Get();
}

// FrameRender samples a single-sample Texture2D shader view. Single-pass instanced submits a
// texture array (one slice per eye) and MSAA submits multisampled textures, so copy/resolve the
// requested eye into a reusable 2D scratch texture before the encoder sees it.
static ID3D11Texture2D* flatten_slice(
    int slot, ID3D11Texture2D* source, const D3D11_TEXTURE2D_DESC& desc,
    ID3D11Texture2D* local, uint32_t slice
) {
    if (desc.ArraySize <= 1 && desc.SampleDesc.Count <= 1) {
        return source;
    }
    ID3D11Texture2D* copy_src = local ? local : source;
    if (!copy_src) {
        return nullptr;
    }
    if (slice >= desc.ArraySize) {
        slice = 0;
    }
    ScratchTexture& scratch = g_scratch_flat[slot];
    if (!scratch.texture
        || scratch.desc.Width != desc.Width
        || scratch.desc.Height != desc.Height
        || scratch.desc.Format != desc.Format) {
        if (auto encoder = current_encoder(); encoder && scratch.texture) {
            encoder->EvictInputView(scratch.texture.Get());
        }
        D3D11_TEXTURE2D_DESC copy = desc;
        copy.ArraySize = 1;
        copy.MipLevels = 1;
        copy.MiscFlags = 0;
        copy.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        copy.SampleDesc.Count = 1;
        copy.SampleDesc.Quality = 0;
        Microsoft::WRL::ComPtr<ID3D11Texture2D> target;
        if (FAILED(g_d3d->GetDevice()->CreateTexture2D(&copy, nullptr, target.GetAddressOf()))) {
            fprintf(stderr, "BALVR OpenXR: failed to flatten a texture array\n");
            return nullptr;
        }
        scratch.texture = std::move(target);
        scratch.desc = copy;
    }
    ID3D11Texture2D* dest = scratch.texture.Get();
    UINT subresource = slice * desc.MipLevels;
    if (desc.SampleDesc.Count > 1) {
        g_d3d->GetContext()->ResolveSubresource(dest, 0, copy_src, subresource, desc.Format);
    } else {
        g_d3d->GetContext()->CopySubresourceRegion(dest, 0, 0, 0, 0, copy_src, subresource, nullptr);
    }
    return dest;
}

// A desktop stream's encoder sees that stream's settings. Everything else sees the VR settings.
const Settings* Settings_Instance() {
    const Settings* desktop = desktop_session_settings();
    return desktop ? desktop : &g_settings;
}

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
        return found->second.Get();
    }

    Microsoft::WRL::ComPtr<ID3D11Device1> device;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
    if (FAILED(g_d3d->GetDevice()->QueryInterface(IID_PPV_ARGS(device.GetAddressOf()))) ||
        FAILED(device->OpenSharedResource1((HANDLE)handle_value, IID_PPV_ARGS(texture.GetAddressOf())))) {
        return nullptr;
    }
    return g_opened.emplace(handle_value, std::move(texture)).first->second.Get();
}

// ReleaseSync is valid only after a successful acquire.
static bool acquire_keyed(ID3D11Texture2D* texture, IDXGIKeyedMutex** mutex) {
    *mutex = nullptr;
    if (!texture) {
        return false;
    }
    if (FAILED(texture->QueryInterface(__uuidof(IDXGIKeyedMutex), (void**)mutex))) {
        return false;
    }
    HRESULT hr = (*mutex)->AcquireSync(0, 10);
    if (hr != S_OK) {
        (*mutex)->Release();
        *mutex = nullptr;
        return false;
    }
    return true;
}

extern "C" uint32_t balvr_openxr_settings_size() { return (uint32_t)sizeof(Settings); }

static bool detect_amd_vendor(ID3D11Device* device) {
    if (!device) {
        return false;
    }
    Microsoft::WRL::ComPtr<IDXGIDevice> dxgi_device;
    Microsoft::WRL::ComPtr<IDXGIAdapter> adapter;
    DXGI_ADAPTER_DESC desc{};
    if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(dxgi_device.GetAddressOf())))
        && SUCCEEDED(dxgi_device->GetAdapter(adapter.GetAddressOf()))
        && SUCCEEDED(adapter->GetDesc(&desc))) {
        return desc.VendorId == 0x1002;
    }
    return false;
}

static bool ensure_device(const Settings* settings, uint64_t* out_luid) {
    if (!settings) {
        return false;
    }
    if (g_d3d && g_d3d_adapter != settings->m_nAdapterIndex) {
        g_opened.clear();
        reset_scratch_textures();
        g_d3d.reset();
        g_d3d_adapter = -1;
        g_is_amd = false;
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
        g_d3d_adapter = g_settings.m_nAdapterIndex;
        g_is_amd = detect_amd_vendor(g_d3d->GetDevice());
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
    // Stop any previous encoder before overwriting g_settings while keeping g_d3d and open
    // shared swapchain textures alive.
    stop_current_encoder();
    if (!ensure_device(settings, out_luid)) {
        return false;
    }
    try {
        auto encoder = std::make_shared<CEncoder>();
        encoder->Initialize(g_d3d);
        encoder->Start();
        encoder->OnStreamStart();
        std::lock_guard<std::mutex> lock(g_encoder_mutex);
        g_encoder = std::move(encoder);
    } catch (const std::exception& error) {
        fprintf(stderr, "BALVR OpenXR: encoder init failed: %s\n", error.what());
        return false;
    }
    return true;
}

extern "C" void balvr_openxr_encoder_shutdown() {
    stop_current_encoder();
    g_opened.clear();
    reset_scratch_textures();
    g_d3d.reset();
    g_d3d_adapter = -1;
    g_is_amd = false;
}

extern "C" void balvr_openxr_encoder_insert_idr() {
    if (auto encoder = current_encoder()) {
        encoder->InsertIDR();
    }
}

extern "C" uint32_t balvr_openxr_encoder_count() {
    if (auto encoder = current_encoder()) {
        return encoder->ActiveEncoderCount();
    }
    return 1;
}

extern "C" bool balvr_openxr_encoder_submit(
    uint64_t left_handle,
    uint64_t right_handle,
    uint32_t left_slice,
    uint32_t right_slice,
    const float left_bounds[4],
    const float right_bounds[4],
    uint64_t presentation_time,
    uint64_t target_timestamp_ns
) {
    if (!g_d3d) {
        return false;
    }
    ID3D11Texture2D* left = open_shared(left_handle);
    ID3D11Texture2D* right = right_handle == left_handle ? left : open_shared(right_handle);
    if (!left || !right) {
        fprintf(stderr, "BALVR OpenXR: failed to open shared eye textures\n");
        return false;
    }
    auto encoder = current_encoder();
    if (!encoder) {
        IDXGIKeyedMutex* left_mutex = nullptr;
        IDXGIKeyedMutex* right_mutex = nullptr;
        bool left_ready = acquire_keyed(left, &left_mutex);
        bool right_ready = right == left || acquire_keyed(right, &right_mutex);
        if (left_mutex) {
            left_mutex->ReleaseSync(0);
            left_mutex->Release();
        }
        if (right_mutex) {
            right_mutex->ReleaseSync(0);
            right_mutex->Release();
        }
        return left_ready && right_ready;
    }

    ReportPresent(target_timestamp_ns, 0);

    // The encoder thread keeps the immediate context until the previous frame is encoded. Wait
    // for it, as SteamVR's Present does. Skipping instead dropped every other frame whenever the
    // game's GPU work plus the encode took longer than a refresh: the game ran at full rate and
    // the headset got half. The bound keeps a stuck encode from pinning the game's xrEndFrame.
    if (!encoder->WaitForEncodeTimed(200)) {
        return false;
    }

    // Both sides hand the texture back at key 0. Do not wait on the pipe if the game
    // already owns an image again.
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
        fprintf(stderr, "BALVR OpenXR: shared eye texture unavailable\n");
        release_to_game();
        encoder->SignalEncodeFinished();
        return false;
    }

    // Stretch each eye across its half of the encoded frame. An identity pose keeps that
    // picture filling the lens.
    FfiFov full_fov{ -1.f, 1.f, 1.f, -1.f };
    encoder->SetViewParams(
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

    auto copy_array = [&](int slot, ID3D11Texture2D* texture, const D3D11_TEXTURE2D_DESC& desc) {
        if (!g_is_amd || desc.ArraySize <= 1) {
            return static_cast<ID3D11Texture2D*>(nullptr);
        }
        auto local = private_array(slot, desc);
        if (local) {
            g_d3d->GetContext()->CopyResource(local, texture);
        }
        return local;
    };
    D3D11_TEXTURE2D_DESC right_desc = left_desc;
    if (!same_texture) {
        right->GetDesc(&right_desc);
    }
    auto left_array = copy_array(0, left, left_desc);
    auto right_array = same_texture ? left_array : copy_array(1, right, right_desc);
    ID3D11Texture2D* textures[1][2] = {{
        flatten_slice(0, left, left_desc, left_array, slice_l),
        flatten_slice(1, right, right_desc, right_array, slice_r),
    }};
    if (!textures[0][0] || !textures[0][1]) {
        g_d3d->GetContext()->Flush();
        release_to_game();
        encoder->SignalEncodeFinished();
        return false;
    }
    vr::VRTextureBounds_t bounds[1][2] = {};
    bounds[0][0] = { bound_l[0], bound_l[1], bound_l[2], bound_l[3] };
    bounds[0][1] = { bound_r[0], bound_r[1], bound_r[2], bound_r[3] };
    vr::HmdMatrix34_t poses[1] = {};
    poses[0].m[0][0] = 1.f;
    poses[0].m[1][1] = 1.f;
    poses[0].m[2][2] = 1.f;

    bool ok = false;
    try {
        ok = encoder->CopyToStaging(
            textures, bounds, poses, 1, false, presentation_time, target_timestamp_ns, "", ""
        );
    } catch (const std::exception& error) {
        fprintf(stderr, "BALVR OpenXR: submit threw: %s\n", error.what());
        ok = false;
    } catch (...) {
        fprintf(stderr, "BALVR OpenXR: submit threw an unknown exception\n");
        ok = false;
    }

    if (!ok) {
        g_d3d->GetContext()->Flush();
    }
    release_to_game();
    if (ok) {
        ReportComposed(target_timestamp_ns, 0);
        encoder->NewFrameReady();
    } else {
        encoder->SignalEncodeFinished();
    }
    return ok;
}
