#include "CEncoder.h"
#include "alvr_server/Utils.h"
#include "shared/d3drender.h"

#include <cstdarg>
#include <d3d11_1.h>
#include <dxgi.h>
#include <map>
#include <memory>
#include <stdio.h>
#include <string>

static Settings g_settings{};
static std::shared_ptr<CD3DRender> g_d3d;
static std::shared_ptr<CEncoder> g_encoder;
static std::map<uint64_t, ID3D11Texture2D*> g_opened;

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

static vr::HmdMatrix34_t pose_matrix(const float pose[7]) {
    FfiPose ffi{};
    ffi.orientation.x = pose[3];
    ffi.orientation.y = pose[4];
    ffi.orientation.z = pose[5];
    ffi.orientation.w = pose[6];
    ffi.position[0] = pose[0];
    ffi.position[1] = pose[1];
    ffi.position[2] = pose[2];
    return pose_to_mat(ffi);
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

static void acquire_keyed(ID3D11Texture2D* texture, IDXGIKeyedMutex** mutex) {
    *mutex = nullptr;
    if (!texture) {
        return;
    }
    if (SUCCEEDED(texture->QueryInterface(__uuidof(IDXGIKeyedMutex), (void**)mutex))) {
        HRESULT hr = (*mutex)->AcquireSync(1, 100);
        if (hr != S_OK && hr != WAIT_TIMEOUT) {
            (*mutex)->Release();
            *mutex = nullptr;
        }
    }
}

extern "C" uint32_t alvr_openxr_settings_size() { return (uint32_t)sizeof(Settings); }

extern "C" bool alvr_openxr_encoder_init(const Settings* settings, uint64_t* out_luid) {
    if (!settings) {
        return false;
    }
    g_settings = *settings;
    g_d3d = std::make_shared<CD3DRender>();
    uint32_t adapter = (uint32_t)g_settings.m_nAdapterIndex;
    if (!g_d3d->Initialize(adapter) && !g_d3d->Initialize(0)) {
        fprintf(stderr, "ALVR OpenXR: D3D11 device init failed\n");
        g_d3d.reset();
        return false;
    }
    if (out_luid) {
        *out_luid = 0;
        g_d3d->GetAdapterLuid((int32_t)adapter, out_luid);
        if (*out_luid == 0) {
            g_d3d->GetAdapterLuid(0, out_luid);
        }
    }
    try {
        g_encoder = std::make_shared<CEncoder>();
        g_encoder->Initialize(g_d3d);
        g_encoder->Start();
        g_encoder->OnStreamStart();
    } catch (const std::exception& error) {
        fprintf(stderr, "ALVR OpenXR: encoder init failed: %s\n", error.what());
        g_encoder.reset();
        return g_d3d != nullptr;
    }
    return true;
}

extern "C" void alvr_openxr_encoder_shutdown() {
    if (g_encoder) {
        g_encoder->Stop();
        g_encoder.reset();
    }
    g_opened.clear();
    g_d3d.reset();
}

extern "C" void alvr_openxr_encoder_insert_idr() {
    if (g_encoder) {
        g_encoder->InsertIDR();
    }
}

extern "C" bool alvr_openxr_encoder_submit(
    uint64_t left_handle,
    uint64_t right_handle,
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
        fprintf(stderr, "ALVR OpenXR: failed to open shared eye textures\n");
        return false;
    }

    IDXGIKeyedMutex* left_mutex = nullptr;
    IDXGIKeyedMutex* right_mutex = nullptr;
    acquire_keyed(left, &left_mutex);
    if (right != left) {
        acquire_keyed(right, &right_mutex);
    }

    FfiFov left_ffi{ left_fov[0], left_fov[1], left_fov[2], left_fov[3] };
    FfiFov right_ffi{ right_fov[0], right_fov[1], right_fov[2], right_fov[3] };
    g_encoder->SetViewParams(
        fov_to_tangents(left_ffi),
        eye_matrix(-0.032f),
        fov_to_tangents(right_ffi),
        eye_matrix(0.032f)
    );

    ID3D11Texture2D* textures[1][2] = { { left, right } };
    vr::VRTextureBounds_t bounds[1][2] = {};
    bounds[0][0] = { left_bounds[0], left_bounds[1], left_bounds[2], left_bounds[3] };
    bounds[0][1] = { right_bounds[0], right_bounds[1], right_bounds[2], right_bounds[3] };
    vr::HmdMatrix34_t poses[1] = { pose_matrix(head_pose) };

    bool ok = false;
    try {
        ok = g_encoder->CopyToStaging(
            textures, bounds, poses, 1, false, presentation_time, target_timestamp_ns, "", ""
        );
        if (ok) {
            g_encoder->NewFrameReady();
        }
    } catch (const std::exception& error) {
        fprintf(stderr, "ALVR OpenXR: submit threw: %s\n", error.what());
        ok = false;
    } catch (...) {
        fprintf(stderr, "ALVR OpenXR: submit threw an unknown exception\n");
        ok = false;
    }

    if (left_mutex) {
        left_mutex->ReleaseSync(0);
        left_mutex->Release();
    }
    if (right_mutex) {
        right_mutex->ReleaseSync(0);
        right_mutex->Release();
    }
    return ok;
}
