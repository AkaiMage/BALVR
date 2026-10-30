// Asks the running SteamVR compositor to stop drawing while an OpenXR game owns the headset.
// SteamVR's processes stay alive. ResumeRendering happens before this process exits so the
// headset returns to SteamVR instead of a black screen.

#include <windows.h>

#include "openvr.h"

static HMODULE g_module = nullptr;
static vr::IVRCompositor* g_compositor = nullptr;
static bool g_ready = false;

using InitFn = intptr_t (*)(vr::EVRInitError*, vr::EVRApplicationType);
using GetFn = void* (*)(const char*, vr::EVRInitError*);
using ShutdownFn = void (*)();

static InitFn g_init = nullptr;
static GetFn g_get = nullptr;
static ShutdownFn g_shutdown = nullptr;

static HMODULE load_openvr() {
    wchar_t exe[MAX_PATH];
    DWORD length = GetModuleFileNameW(nullptr, exe, MAX_PATH);
    if (length == 0 || length >= MAX_PATH) {
        return nullptr;
    }
    wchar_t* slash = wcsrchr(exe, L'\\');
    if (slash == nullptr) {
        return nullptr;
    }
    *slash = L'\0';

    wchar_t path[MAX_PATH];
    _snwprintf_s(path, MAX_PATH, _TRUNCATE, L"%s\\openvr_api.dll", exe);
    HMODULE module = LoadLibraryW(path);
    if (module != nullptr) {
        return module;
    }
    _snwprintf_s(path, MAX_PATH, _TRUNCATE, L"%s\\bin\\win64\\openvr_api.dll", exe);
    return LoadLibraryW(path);
}

static bool ensure() {
    if (g_ready && g_compositor != nullptr) {
        return true;
    }
    if (g_module == nullptr) {
        g_module = load_openvr();
        if (g_module == nullptr) {
            return false;
        }
        g_init = reinterpret_cast<InitFn>(GetProcAddress(g_module, "VR_InitInternal"));
        g_get = reinterpret_cast<GetFn>(GetProcAddress(g_module, "VR_GetGenericInterface"));
        g_shutdown = reinterpret_cast<ShutdownFn>(GetProcAddress(g_module, "VR_ShutdownInternal"));
        if (g_init == nullptr || g_get == nullptr || g_shutdown == nullptr) {
            return false;
        }
    }

    vr::EVRInitError error = vr::VRInitError_None;
    g_init(&error, vr::VRApplication_Background);
    if (error != vr::VRInitError_None) {
        return false;
    }

    error = vr::VRInitError_None;
    g_compositor = static_cast<vr::IVRCompositor*>(g_get(vr::IVRCompositor_Version, &error));
    if (g_compositor == nullptr || error != vr::VRInitError_None) {
        g_shutdown();
        g_compositor = nullptr;
        return false;
    }
    g_ready = true;
    return true;
}

extern "C" bool BalvrPauseSteamvrCompositor(bool pause) {
    if (!ensure()) {
        return false;
    }
    g_compositor->SuspendRendering(pause);
    return true;
}

extern "C" void BalvrResumeSteamvrCompositor() {
    if (g_compositor != nullptr) {
        g_compositor->SuspendRendering(false);
    }
    if (g_ready && g_shutdown != nullptr) {
        g_shutdown();
    }
    g_ready = false;
    g_compositor = nullptr;
}
