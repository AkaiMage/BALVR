#include "CEncoder.h"
#include "balvr_server/Utils.h"
#include "shared/d3drender.h"
#include "desktop_encode.h"

#include <cstdarg>
#include <cstdint>
#include <d3d11_1.h>
#include <d3d11_4.h>
#include <dxgi.h>
#include <dxgi1_2.h>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <stdio.h>
#include <string>
#include <utility>
#include <vector>
#include <wrl/client.h>

static Settings g_settings{};
static std::mutex g_encoder_mutex;
static std::shared_ptr<CEncoder> g_encoder;

struct ScratchTexture {
    Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
    D3D11_TEXTURE2D_DESC desc{};
};

static constexpr int MAX_OPENXR_LAYERS = 16;
static constexpr int MAX_SCRATCH_SLOTS = MAX_OPENXR_LAYERS * 3; // 2 per projection + 1 per quad

// All D3D11 device-bound state lives in a single optional struct so adapter switch and shutdown
// tear down every dependent cache and scratch resource atomically via `reset_host_device()`.
struct D3dHostDevice {
    std::shared_ptr<CD3DRender> d3d;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext4> context4;
    int adapter_index = -1;
    bool is_amd = false;
    std::map<uint64_t, Microsoft::WRL::ComPtr<ID3D11Texture2D>> opened;
    std::map<uint64_t, Microsoft::WRL::ComPtr<ID3D11Fence>> fences;
    // Submissions are serialized under the Rust ENCODER mutex, so one lazily-allocated scratch slot
    // per active layer suffices instead of triplicating VRAM across every swapchain image handle.
    ScratchTexture scratch_array[MAX_SCRATCH_SLOTS];
    ScratchTexture scratch_flat[MAX_SCRATCH_SLOTS];
};

static std::optional<D3dHostDevice> g_host;

static std::shared_ptr<CEncoder> current_encoder() {
    std::lock_guard<std::mutex> lock(g_encoder_mutex);
    return g_encoder;
}

static void reset_host_device() {
    if (!g_host) {
        return;
    }
    if (auto encoder = current_encoder()) {
        for (int i = 0; i < MAX_SCRATCH_SLOTS; ++i) {
            if (g_host->scratch_flat[i].texture) {
                encoder->EvictInputView(g_host->scratch_flat[i].texture.Get());
            }
        }
    }
    g_host.reset();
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

extern "C" void balvr_openxr_release_image(uint64_t handle, uint64_t fence_handle) {
    if (!g_host) {
        return;
    }
    auto encoder = current_encoder();
    if (auto found = g_host->opened.find(handle); found != g_host->opened.end()) {
        if (encoder) {
            encoder->EvictInputView(found->second.Get());
        }
        g_host->opened.erase(found);
    }
    if (fence_handle != 0) {
        if (encoder) {
            encoder->EvictExternalFence((HANDLE)fence_handle);
        }
        g_host->fences.erase(fence_handle);
    }
}

// A shared texture array ignores the slice index in CopySubresourceRegion on some AMD drivers.
// Copy the whole array onto a reusable private texture first on AMD; other GPUs copy the slice
// directly from the shared texture.
static ID3D11Texture2D* private_array(int slot, D3D11_TEXTURE2D_DESC desc) {
    ScratchTexture& scratch = g_host->scratch_array[slot];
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
    if (FAILED(g_host->d3d->GetDevice()->CreateTexture2D(&desc, nullptr, copy.GetAddressOf()))) {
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
    ScratchTexture& scratch = g_host->scratch_flat[slot];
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
        copy.MiscFlags = D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE;
        copy.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        copy.SampleDesc.Count = 1;
        copy.SampleDesc.Quality = 0;
        Microsoft::WRL::ComPtr<ID3D11Texture2D> target;
        if (FAILED(g_host->d3d->GetDevice()->CreateTexture2D(&copy, nullptr, target.GetAddressOf()))) {
            fprintf(stderr, "BALVR OpenXR: failed to flatten a texture array\n");
            return nullptr;
        }
        scratch.texture = std::move(target);
        scratch.desc = copy;
    }
    ID3D11Texture2D* dest = scratch.texture.Get();
    UINT subresource = slice * desc.MipLevels;
    if (desc.SampleDesc.Count > 1) {
        g_host->d3d->GetContext()->ResolveSubresource(
            dest, 0, copy_src, subresource, concrete_resolve_format(desc.Format)
        );
    } else {
        g_host->d3d->GetContext()->CopySubresourceRegion(dest, 0, 0, 0, 0, copy_src, subresource, nullptr);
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
    if (handle_value == 0 || !g_host || !g_host->d3d || !g_host->d3d->GetDevice()) {
        return nullptr;
    }
    auto found = g_host->opened.find(handle_value);
    if (found != g_host->opened.end()) {
        return found->second.Get();
    }

    Microsoft::WRL::ComPtr<ID3D11Device1> device;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
    if (FAILED(g_host->d3d->GetDevice()->QueryInterface(IID_PPV_ARGS(device.GetAddressOf()))) ||
        FAILED(device->OpenSharedResource1((HANDLE)handle_value, IID_PPV_ARGS(texture.GetAddressOf())))) {
        return nullptr;
    }
    ID3D11Texture2D* raw = g_host->opened.emplace(handle_value, std::move(texture)).first->second.Get();
    if (auto encoder = current_encoder()) {
        encoder->RegisterExternalNtHandle(raw, (HANDLE)handle_value);
    }
    return raw;
}

static ID3D11Fence* open_shared_fence(uint64_t handle_value) {
    if (handle_value == 0 || !g_host || !g_host->d3d || !g_host->d3d->GetDevice()) {
        return nullptr;
    }
    auto found = g_host->fences.find(handle_value);
    if (found != g_host->fences.end()) {
        return found->second.Get();
    }

    Microsoft::WRL::ComPtr<ID3D11Device5> device5;
    Microsoft::WRL::ComPtr<ID3D11Fence> fence;
    if (FAILED(g_host->d3d->GetDevice()->QueryInterface(IID_PPV_ARGS(device5.GetAddressOf()))) ||
        FAILED(device5->OpenSharedFence((HANDLE)handle_value, IID_PPV_ARGS(fence.GetAddressOf())))) {
        return nullptr;
    }
    return g_host->fences.emplace(handle_value, std::move(fence)).first->second.Get();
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
    if (g_host && g_host->adapter_index != settings->m_nAdapterIndex) {
        reset_host_device();
    }
    g_settings = *settings;
    if (!g_host) {
        auto d3d = std::make_shared<CD3DRender>();
        uint32_t adapter = (uint32_t)g_settings.m_nAdapterIndex;
        if (!d3d->Initialize(adapter) && !d3d->Initialize(0)) {
            fprintf(stderr, "BALVR OpenXR: D3D11 device init failed\n");
            return false;
        }
        D3dHostDevice host;
        host.is_amd = detect_amd_vendor(d3d->GetDevice());
        host.adapter_index = g_settings.m_nAdapterIndex;
        host.d3d = std::move(d3d);
        g_host.emplace(std::move(host));
    }
    if (out_luid) {
        *out_luid = 0;
        uint32_t adapter = (uint32_t)g_settings.m_nAdapterIndex;
        g_host->d3d->GetAdapterLuid((int32_t)adapter, out_luid);
        if (*out_luid == 0) {
            g_host->d3d->GetAdapterLuid(0, out_luid);
        }
    }
    return true;
}

extern "C" bool balvr_openxr_device_init(const Settings* settings, uint64_t* out_luid) {
    return ensure_device(settings, out_luid);
}

extern "C" bool balvr_openxr_encoder_init(const Settings* settings, uint64_t* out_luid) {
    // Stop any previous encoder before overwriting g_settings while keeping g_host->d3d and open
    // shared swapchain textures alive.
    stop_current_encoder();
    if (!ensure_device(settings, out_luid)) {
        return false;
    }
    try {
        auto encoder = std::make_shared<CEncoder>();
        encoder->Initialize(g_host->d3d);
        for (const auto& entry : g_host->opened) {
            encoder->RegisterExternalNtHandle(entry.second.Get(), (HANDLE)entry.first);
        }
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
    reset_host_device();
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
    uint64_t left_fence_handle;
    uint64_t left_fence_wait;
    uint64_t left_fence_signal;
    uint64_t right_fence_handle;
    uint64_t right_fence_wait;
    uint64_t right_fence_signal;
    uint32_t left_slice;
    uint32_t right_slice;
    float left_bounds[4];
    float right_bounds[4];
    uint64_t layer_flags;
};

struct FfiQuadLayer {
    uint64_t handle;
    uint64_t fence_handle;
    uint64_t fence_wait;
    uint64_t fence_signal;
    uint32_t slice;
    float bounds[4];
    float position[3];
    float orientation[4];
    float size[2];
    uint8_t eye_visibility;
    uint64_t layer_flags;
};

struct FenceSyncEntry {
    uint64_t handle;
    ID3D11Fence* fence;
    uint64_t wait_value;
    uint64_t signal_value;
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
    if (!g_host) {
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

    // Open all referenced shared textures and collect unique keyed-mutex textures (D3D11) and
    // unique shared fences (D3D12) so each synchronization primitive runs once per submit.
    constexpr size_t MAX_SYNC_ITEMS = MAX_OPENXR_LAYERS * 3;
    ID3D11Texture2D* unique_keyed_textures[MAX_SYNC_ITEMS]{};
    size_t unique_keyed_count = 0;
    FenceSyncEntry unique_fences[MAX_SYNC_ITEMS]{};
    size_t unique_fence_count = 0;
    auto remember_sync = [&](ID3D11Texture2D* tex, uint64_t fence_handle, uint64_t wait_val, uint64_t signal_val) -> bool {
        if (fence_handle != 0) {
            for (size_t i = 0; i < unique_fence_count; ++i) {
                if (unique_fences[i].handle == fence_handle) {
                    if (wait_val > unique_fences[i].wait_value) unique_fences[i].wait_value = wait_val;
                    if (signal_val > unique_fences[i].signal_value) unique_fences[i].signal_value = signal_val;
                    return true;
                }
            }
            if (unique_fence_count < MAX_SYNC_ITEMS) {
                unique_fences[unique_fence_count++] = { fence_handle, nullptr, wait_val, signal_val };
            }
            return true;
        }
        for (size_t i = 0; i < unique_keyed_count; ++i) {
            if (unique_keyed_textures[i] == tex) {
                return true;
            }
        }
        if (unique_keyed_count < MAX_SYNC_ITEMS) {
            unique_keyed_textures[unique_keyed_count++] = tex;
        }
        return true;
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
        if (!remember_sync(
                left,
                projections[i].left_fence_handle,
                projections[i].left_fence_wait,
                projections[i].left_fence_signal
            )
            || !remember_sync(
                right,
                projections[i].right_fence_handle,
                projections[i].right_fence_wait,
                projections[i].right_fence_signal
            )) {
            return false;
        }
    }
    ID3D11Texture2D* quad_src[MAX_OPENXR_LAYERS] = {};
    for (uint32_t i = 0; i < quad_count; ++i) {
        ID3D11Texture2D* tex = open_shared(quads[i].handle);
        if (!tex) {
            fprintf(stderr, "BALVR OpenXR: failed to open shared quad texture\n");
            return false;
        }
        quad_src[i] = tex;
        if (!remember_sync(tex, quads[i].fence_handle, quads[i].fence_wait, quads[i].fence_signal)) {
            return false;
        }
    }

    auto prepare_d3d_fences = [&]() -> bool {
        if (unique_fence_count == 0) {
            return true;
        }
        if (!g_host->context4
            && FAILED(
                g_host->d3d->GetContext()->QueryInterface(
                    IID_PPV_ARGS(g_host->context4.GetAddressOf())
                )
            )) {
            fprintf(stderr, "BALVR OpenXR: ID3D11DeviceContext4 unavailable for D3D12 interop\n");
            return false;
        }
        for (size_t i = 0; i < unique_fence_count; ++i) {
            if (!unique_fences[i].fence) {
                unique_fences[i].fence = open_shared_fence(unique_fences[i].handle);
                if (!unique_fences[i].fence) {
                    fprintf(stderr, "BALVR OpenXR: failed to open shared D3D12 fence\n");
                    return false;
                }
            }
        }
        return true;
    };

    struct HeldMutexes {
        IDXGIKeyedMutex* items[MAX_SYNC_ITEMS]{};
        size_t count = 0;
    };
    auto acquire_all = [&](HeldMutexes& acquired) -> bool {
        if (!prepare_d3d_fences()) {
            return false;
        }
        for (size_t i = 0; i < unique_keyed_count; ++i) {
            IDXGIKeyedMutex* mutex = nullptr;
            if (!acquire_keyed(unique_keyed_textures[i], &mutex)) {
                return false;
            }
            acquired.items[acquired.count++] = mutex;
        }
        for (size_t i = 0; i < unique_fence_count; ++i) {
            if (unique_fences[i].wait_value > 0
                && FAILED(
                    g_host->context4->Wait(unique_fences[i].fence, unique_fences[i].wait_value)
                )) {
                return false;
            }
        }
        return true;
    };
    auto release_all = [&](HeldMutexes& acquired) {
        const bool had_keyed = acquired.count > 0;
        for (size_t i = 0; i < acquired.count; ++i) {
            if (acquired.items[i]) {
                acquired.items[i]->ReleaseSync(0);
                acquired.items[i]->Release();
                acquired.items[i] = nullptr;
            }
        }
        acquired.count = 0;
        bool signaled = false;
        if (g_host->context4) {
            for (size_t i = 0; i < unique_fence_count; ++i) {
                if (unique_fences[i].fence && unique_fences[i].signal_value > 0) {
                    g_host->context4->Signal(unique_fences[i].fence, unique_fences[i].signal_value);
                    signaled = true;
                }
            }
        }
        if (signaled || had_keyed) {
            g_host->d3d->GetContext()->Flush();
        }
    };

    auto encoder = current_encoder();
    if (!encoder) {
        HeldMutexes held;
        bool ready = acquire_all(held);
        release_all(held);
        return ready;
    }

    D3D11_TEXTURE2D_DESC proj_desc[MAX_OPENXR_LAYERS][2] = {};
    D3D11_TEXTURE2D_DESC quad_desc[MAX_OPENXR_LAYERS] = {};
    const bool vk_pipeline = encoder->IsVulkanPipeline();
    bool all_direct_vk = vk_pipeline;
    for (uint32_t i = 0; i < projection_count; ++i) {
        proj_src[i][0]->GetDesc(&proj_desc[i][0]);
        if (proj_src[i][1] == proj_src[i][0]) {
            proj_desc[i][1] = proj_desc[i][0];
        } else {
            proj_src[i][1]->GetDesc(&proj_desc[i][1]);
        }
        if (proj_desc[i][0].SampleDesc.Count > 1 || proj_desc[i][1].SampleDesc.Count > 1) {
            all_direct_vk = false;
        }
    }
    for (uint32_t i = 0; i < quad_count; ++i) {
        quad_src[i]->GetDesc(&quad_desc[i]);
        if (quad_desc[i].SampleDesc.Count > 1 || quad_desc[i].ArraySize > 1) {
            all_direct_vk = false;
        }
    }
    const bool use_direct_vk_sync = all_direct_vk
        && unique_keyed_count == 0
        && unique_fence_count > 0
        && encoder->SupportsDirectVulkanFence();

    ReportPresent(target_timestamp_ns, 0);

    // Wait for the encoder thread to release the immediate context, bounded so a stuck encode
    // cannot pin the game's xrEndFrame indefinitely.
    if (!encoder->WaitForEncodeTimed(200)) {
        return false;
    }

    HeldMutexes held;
    if (!use_direct_vk_sync && !acquire_all(held)) {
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
        if (!g_host->is_amd || desc.ArraySize <= 1) {
            return static_cast<ID3D11Texture2D*>(nullptr);
        }
        auto local = private_array(slot, desc);
        if (local) {
            g_host->d3d->GetContext()->CopyResource(local, texture);
        }
        return local;
    };
    auto covers_full = [](const float bound[4]) {
        return bound[0] < 0.02f && bound[1] < 0.02f && bound[2] > 0.98f && bound[3] > 0.98f;
    };

    ID3D11Texture2D* textures[MAX_OPENXR_LAYERS][2] = {};
    uint32_t texture_slices[MAX_OPENXR_LAYERS][2] = {};
    vr::VRTextureBounds_t bounds[MAX_OPENXR_LAYERS][2] = {};
    vr::HmdMatrix34_t poses[MAX_OPENXR_LAYERS] = {};

    for (uint32_t i = 0; i < projection_count; ++i) {
        const auto& layer = projections[i];
        ID3D11Texture2D* left = proj_src[i][0];
        ID3D11Texture2D* right = proj_src[i][1];
        const bool same_texture = left == right;
        const D3D11_TEXTURE2D_DESC& left_desc = proj_desc[i][0];
        const D3D11_TEXTURE2D_DESC& right_desc = proj_desc[i][1];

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
                    "BALVR OpenXR: eye textures %ux%u array %u slices %u,%u (layers %u, quads %u, %s)\n",
                    left_desc.Width,
                    left_desc.Height,
                    left_desc.ArraySize,
                    layer.left_slice,
                    layer.right_slice,
                    projection_count,
                    quad_count,
                    (vk_pipeline && left_desc.SampleDesc.Count <= 1 && right_desc.SampleDesc.Count <= 1)
                        ? "zero-copy Vk array"
                        : "D3D11 flatten"
                );
                fflush(stderr);
            }
        }

        // On Vulkan, import non-MSAA Texture2DArray swapchains directly with per-slice 2D views,
        // avoiding 3 full-frame D3D11 copies (~210 MB/frame) in single-pass instanced games.
        const bool direct_left = vk_pipeline && left_desc.SampleDesc.Count <= 1;
        const bool direct_right = vk_pipeline && right_desc.SampleDesc.Count <= 1;
        const int slot_l = static_cast<int>(i * 2);
        const int slot_r = static_cast<int>(i * 2 + 1);
        ID3D11Texture2D* left_array = nullptr;
        if (direct_left) {
            textures[i][0] = left;
            texture_slices[i][0] = layer.left_slice < left_desc.ArraySize ? layer.left_slice : 0;
        } else {
            left_array = copy_array(slot_l, left, left_desc);
            textures[i][0] = flatten_slice(slot_l, left, left_desc, left_array, layer.left_slice);
            texture_slices[i][0] = 0;
        }
        if (direct_right) {
            textures[i][1] = right;
            texture_slices[i][1] = layer.right_slice < right_desc.ArraySize ? layer.right_slice : 0;
        } else {
            auto right_array = same_texture && !direct_left
                ? left_array
                : copy_array(slot_r, right, right_desc);
            textures[i][1] = flatten_slice(slot_r, right, right_desc, right_array, layer.right_slice);
            texture_slices[i][1] = 0;
        }
        if (!textures[i][0] || !textures[i][1]) {
            g_host->d3d->GetContext()->Flush();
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
        const D3D11_TEXTURE2D_DESC& desc = quad_desc[i];
        const int slot = MAX_OPENXR_LAYERS * 2 + static_cast<int>(i);
        auto local = copy_array(slot, tex, desc);
        ID3D11Texture2D* flat = flatten_slice(slot, tex, desc, local, q.slice);
        if (!flat) {
            g_host->d3d->GetContext()->Flush();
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

    DirectVulkanFenceSync direct_fences[MAX_SYNC_ITEMS]{};
    DirectVulkanSync direct_sync{};
    if (use_direct_vk_sync) {
        for (size_t i = 0; i < unique_fence_count; ++i) {
            direct_fences[i] = {
                (HANDLE)unique_fences[i].handle,
                unique_fences[i].wait_value,
                unique_fences[i].signal_value,
            };
        }
        direct_sync.fences = direct_fences;
        direct_sync.fenceCount = static_cast<uint32_t>(unique_fence_count);

        static bool logged_direct_sync = false;
        if (!logged_direct_sync) {
            logged_direct_sync = true;
            Info(
                "Direct zero-bridge Vulkan external-fence sync active (%zu shared fence%s)\n",
                unique_fence_count,
                unique_fence_count == 1 ? "" : "s"
            );
        }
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
            eye_views,
            texture_slices,
            use_direct_vk_sync ? &direct_sync : nullptr
        );
    } catch (const std::exception& error) {
        fprintf(stderr, "BALVR OpenXR: submit threw: %s\n", error.what());
        ok = false;
    } catch (...) {
        fprintf(stderr, "BALVR OpenXR: submit threw an unknown exception\n");
        ok = false;
    }

    if (!ok) {
        if (!use_direct_vk_sync) {
            g_host->d3d->GetContext()->Flush();
            release_all(held);
        }
        encoder->SignalEncodeFinished();
        return false;
    }
    if (use_direct_vk_sync) {
        // Zero D3D11 work on this frame: Vulkan Async Compute owns the keyed mutex / D3D12 fence
        // directly, so wake the encoder thread immediately with no D3D11 ReleaseSync/Flush.
        ReportComposed(target_timestamp_ns, 0);
        encoder->NewFrameReady();
    } else if (vk_pipeline) {
        // On Vulkan, CEncoder::Run never touches the D3D11 immediate context or input swapchains,
        // so wake it before ReleaseSync + Flush to overlap ConvertToYuv/AMF submit with WDDM flush.
        ReportComposed(target_timestamp_ns, 0);
        encoder->NewFrameReady();
        release_all(held);
    } else {
        release_all(held);
        ReportComposed(target_timestamp_ns, 0);
        encoder->NewFrameReady();
    }
    return true;
}
