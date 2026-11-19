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
#include <vector>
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

static constexpr int MAX_OPENXR_LAYERS = 16;
static constexpr int MAX_SCRATCH_SLOTS = MAX_OPENXR_LAYERS * 3; // 2 per projection + 1 per quad

// Submissions are serialized under the Rust ENCODER mutex, so one lazily-allocated scratch slot
// per active layer suffices instead of triplicating VRAM across every swapchain image handle.
static ScratchTexture g_scratch_array[MAX_SCRATCH_SLOTS];
static ScratchTexture g_scratch_flat[MAX_SCRATCH_SLOTS];

static std::shared_ptr<CEncoder> current_encoder() {
    std::lock_guard<std::mutex> lock(g_encoder_mutex);
    return g_encoder;
}

static void reset_scratch_textures() {
    auto encoder = current_encoder();
    for (int i = 0; i < MAX_SCRATCH_SLOTS; ++i) {
        if (encoder && g_scratch_flat[i].texture) {
            encoder->EvictInputView(g_scratch_flat[i].texture.Get());
        }
        g_scratch_flat[i] = {};
        g_scratch_array[i] = {};
    }
}

static DXGI_FORMAT concrete_resolve_format(DXGI_FORMAT format) {
    switch (format) {
    case DXGI_FORMAT_R8G8B8A8_TYPELESS:
        return DXGI_FORMAT_R8G8B8A8_UNORM_SRGB;
    case DXGI_FORMAT_B8G8R8A8_TYPELESS:
        return DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
    case DXGI_FORMAT_R16G16B16A16_TYPELESS:
        return DXGI_FORMAT_R16G16B16A16_FLOAT;
    case DXGI_FORMAT_R10G10B10A2_TYPELESS:
        return DXGI_FORMAT_R10G10B10A2_UNORM;
    default:
        return format;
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
        g_d3d->GetContext()->ResolveSubresource(
            dest, 0, copy_src, subresource, concrete_resolve_format(desc.Format)
        );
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

struct FfiProjectionLayer {
    uint64_t left_handle;
    uint64_t right_handle;
    uint32_t left_slice;
    uint32_t right_slice;
    float left_bounds[4];
    float right_bounds[4];
    uint64_t layer_flags;
};

struct FfiQuadLayer {
    uint64_t handle;
    uint32_t slice;
    float bounds[4];
    float position[3];
    float orientation[4];
    float size[2];
    uint8_t eye_visibility;
    uint64_t layer_flags;
};

extern "C" bool balvr_openxr_encoder_submit_layers(
    const FfiProjectionLayer* projections,
    uint32_t projection_count,
    const FfiQuadLayer* quads,
    uint32_t quad_count,
    const FrameEyeView eye_views[2],
    uint64_t presentation_time,
    uint64_t target_timestamp_ns
) {
    if (!g_d3d) {
        return false;
    }
    if (projection_count > MAX_OPENXR_LAYERS) {
        projection_count = MAX_OPENXR_LAYERS;
    }
    if (quad_count > MAX_OPENXR_LAYERS) {
        quad_count = MAX_OPENXR_LAYERS;
    }
    if (projection_count == 0 && quad_count == 0) {
        return true;
    }
    if ((projection_count > 0 && !projections) || (quad_count > 0 && !quads)) {
        return false;
    }

    // Open all referenced shared textures and collect unique pointers so each keyed mutex is
    // acquired and released exactly once.
    std::vector<ID3D11Texture2D*> unique_textures;
    auto remember_unique = [&](ID3D11Texture2D* tex) {
        for (auto* existing : unique_textures) {
            if (existing == tex) {
                return;
            }
        }
        unique_textures.push_back(tex);
    };
    ID3D11Texture2D* proj_src[MAX_OPENXR_LAYERS][2] = {};
    for (uint32_t i = 0; i < projection_count; ++i) {
        ID3D11Texture2D* left = open_shared(projections[i].left_handle);
        ID3D11Texture2D* right = projections[i].right_handle == projections[i].left_handle
            ? left
            : open_shared(projections[i].right_handle);
        if (!left || !right) {
            fprintf(stderr, "BALVR OpenXR: failed to open shared eye textures\n");
            return false;
        }
        proj_src[i][0] = left;
        proj_src[i][1] = right;
        remember_unique(left);
        remember_unique(right);
    }
    ID3D11Texture2D* quad_src[MAX_OPENXR_LAYERS] = {};
    for (uint32_t i = 0; i < quad_count; ++i) {
        ID3D11Texture2D* tex = open_shared(quads[i].handle);
        if (!tex) {
            fprintf(stderr, "BALVR OpenXR: failed to open shared quad texture\n");
            return false;
        }
        quad_src[i] = tex;
        remember_unique(tex);
    }

    auto acquire_all = [&](std::vector<IDXGIKeyedMutex*>& acquired) -> bool {
        acquired.reserve(unique_textures.size());
        for (auto* tex : unique_textures) {
            IDXGIKeyedMutex* mutex = nullptr;
            if (!acquire_keyed(tex, &mutex)) {
                return false;
            }
            acquired.push_back(mutex);
        }
        return true;
    };
    auto release_all = [](std::vector<IDXGIKeyedMutex*>& acquired) {
        for (auto* mutex : acquired) {
            if (mutex) {
                mutex->ReleaseSync(0);
                mutex->Release();
            }
        }
        acquired.clear();
    };

    auto encoder = current_encoder();
    if (!encoder) {
        std::vector<IDXGIKeyedMutex*> held;
        bool ready = acquire_all(held);
        release_all(held);
        return ready;
    }

    ReportPresent(target_timestamp_ns, 0);

    // Wait for the encoder thread to release the immediate context, bounded so a stuck encode
    // cannot pin the game's xrEndFrame indefinitely.
    if (!encoder->WaitForEncodeTimed(200)) {
        return false;
    }

    std::vector<IDXGIKeyedMutex*> held;
    if (!acquire_all(held)) {
        fprintf(stderr, "BALVR OpenXR: shared eye texture unavailable\n");
        release_all(held);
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
    auto covers_full = [](const float bound[4]) {
        return bound[0] < 0.02f && bound[1] < 0.02f && bound[2] > 0.98f && bound[3] > 0.98f;
    };

    ID3D11Texture2D* textures[MAX_OPENXR_LAYERS][2] = {};
    vr::VRTextureBounds_t bounds[MAX_OPENXR_LAYERS][2] = {};
    vr::HmdMatrix34_t poses[MAX_OPENXR_LAYERS] = {};

    for (uint32_t i = 0; i < projection_count; ++i) {
        const auto& layer = projections[i];
        ID3D11Texture2D* left = proj_src[i][0];
        ID3D11Texture2D* right = proj_src[i][1];
        const bool same_texture = left == right;
        D3D11_TEXTURE2D_DESC left_desc{};
        left->GetDesc(&left_desc);
        D3D11_TEXTURE2D_DESC right_desc = left_desc;
        if (!same_texture) {
            right->GetDesc(&right_desc);
        }

        float bound_l[4] = {
            layer.left_bounds[0], layer.left_bounds[1], layer.left_bounds[2], layer.left_bounds[3]
        };
        float bound_r[4] = {
            layer.right_bounds[0], layer.right_bounds[1], layer.right_bounds[2], layer.right_bounds[3]
        };
        // Double-wide single pass fallback: both eyes packed side-by-side into one 2:1 texture
        // when the app left both sub-image rects covering the full texture.
        if (same_texture && left_desc.ArraySize <= 1
            && left_desc.Width + 64 >= left_desc.Height * 2
            && covers_full(bound_l) && covers_full(bound_r)) {
            bound_l[0] = 0.f;
            bound_l[2] = 0.5f;
            bound_r[0] = 0.5f;
            bound_r[2] = 1.f;
        }
        if (i == 0) {
            static bool logged_eyes = false;
            if (!logged_eyes) {
                logged_eyes = true;
                fprintf(
                    stderr,
                    "BALVR OpenXR: eye textures %ux%u array %u slices %u,%u (layers %u, quads %u)\n",
                    left_desc.Width,
                    left_desc.Height,
                    left_desc.ArraySize,
                    layer.left_slice,
                    layer.right_slice,
                    projection_count,
                    quad_count
                );
                fflush(stderr);
            }
        }

        const int slot_l = static_cast<int>(i * 2);
        const int slot_r = static_cast<int>(i * 2 + 1);
        auto left_array = copy_array(slot_l, left, left_desc);
        auto right_array = same_texture ? left_array : copy_array(slot_r, right, right_desc);
        textures[i][0] = flatten_slice(slot_l, left, left_desc, left_array, layer.left_slice);
        textures[i][1] = flatten_slice(slot_r, right, right_desc, right_array, layer.right_slice);
        if (!textures[i][0] || !textures[i][1]) {
            g_d3d->GetContext()->Flush();
            release_all(held);
            encoder->SignalEncodeFinished();
            return false;
        }
        bounds[i][0] = { bound_l[0], bound_l[1], bound_l[2], bound_l[3] };
        bounds[i][1] = { bound_r[0], bound_r[1], bound_r[2], bound_r[3] };
        poses[i].m[0][0] = 1.f;
        poses[i].m[1][1] = 1.f;
        poses[i].m[2][2] = 1.f;
    }

    FrameQuadOverlay quad_overlays[MAX_OPENXR_LAYERS] = {};
    for (uint32_t i = 0; i < quad_count; ++i) {
        const auto& q = quads[i];
        ID3D11Texture2D* tex = quad_src[i];
        D3D11_TEXTURE2D_DESC desc{};
        tex->GetDesc(&desc);
        const int slot = MAX_OPENXR_LAYERS * 2 + static_cast<int>(i);
        auto local = copy_array(slot, tex, desc);
        ID3D11Texture2D* flat = flatten_slice(slot, tex, desc, local, q.slice);
        if (!flat) {
            g_d3d->GetContext()->Flush();
            release_all(held);
            encoder->SignalEncodeFinished();
            return false;
        }
        constexpr uint64_t BLEND_ALPHA = 0x2;
        constexpr uint64_t UNPREMULTIPLIED_ALPHA = 0x4;
        quad_overlays[i].texture = flat;
        quad_overlays[i].bounds = { q.bounds[0], q.bounds[1], q.bounds[2], q.bounds[3] };
        for (int c = 0; c < 3; ++c) {
            quad_overlays[i].position[c] = q.position[c];
        }
        for (int c = 0; c < 4; ++c) {
            quad_overlays[i].orientation[c] = q.orientation[c];
        }
        quad_overlays[i].size[0] = q.size[0];
        quad_overlays[i].size[1] = q.size[1];
        quad_overlays[i].eyeVisibility = q.eye_visibility;
        quad_overlays[i].blendAlpha = (q.layer_flags & BLEND_ALPHA) != 0;
        quad_overlays[i].premultipliedAlpha = (q.layer_flags & UNPREMULTIPLIED_ALPHA) == 0;
    }

    bool ok = false;
    try {
        ok = encoder->CopyToStaging(
            textures,
            bounds,
            poses,
            static_cast<int>(projection_count),
            false,
            presentation_time,
            target_timestamp_ns,
            "",
            "",
            quad_count > 0 ? quad_overlays : nullptr,
            static_cast<int>(quad_count),
            eye_views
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
    release_all(held);
    if (ok) {
        ReportComposed(target_timestamp_ns, 0);
        encoder->NewFrameReady();
    } else {
        encoder->SignalEncodeFinished();
    }
    return ok;
}
