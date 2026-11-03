#include "window_capture.h"

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif

#include <d3d11.h>
#include <dxgi.h>
#include <cstdlib>
#include <map>
#include <memory>
#include <mutex>
#include <stdio.h>
#include <vector>

#include <winrt/Windows.Foundation.h>
#include <winrt/Windows.Graphics.Capture.h>
#include <winrt/Windows.Graphics.DirectX.h>
#include <winrt/Windows.Graphics.DirectX.Direct3D11.h>
#include <Windows.Graphics.Capture.Interop.h>
#include <windows.graphics.directx.direct3d11.interop.h>

namespace {

using CaptureItem = winrt::Windows::Graphics::Capture::GraphicsCaptureItem;
using FramePool = winrt::Windows::Graphics::Capture::Direct3D11CaptureFramePool;
using CaptureSession = winrt::Windows::Graphics::Capture::GraphicsCaptureSession;
using CaptureFrame = winrt::Windows::Graphics::Capture::Direct3D11CaptureFrame;
using WinrtDevice = winrt::Windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
using PixelFormat = winrt::Windows::Graphics::DirectX::DirectXPixelFormat;
using SurfaceAccess = ::Windows::Graphics::DirectX::Direct3D11::IDirect3DDxgiInterfaceAccess;

struct WindowCapture {
    CaptureItem item{ nullptr };
    FramePool pool{ nullptr };
    CaptureSession session{ nullptr };
    CaptureFrame frame{ nullptr };
    winrt::event_token arrived{};
    winrt::event_token closed{};
    bool have_arrived = false;
    bool have_closed = false;
    ID3D11Texture2D* copy = nullptr;
    uint64_t seen = 0;
    bool dead = false;
    int32_t pool_width = 0;
    int32_t pool_height = 0;
    uint64_t opened_ms = 0;
    uint64_t last_frame_ms = 0;
    uint64_t fast_interval_ms = 0;
    uint32_t frame_count = 0;
    std::mutex mu;

    ~WindowCapture() {
        if (have_arrived && pool) {
            pool.FrameArrived(arrived);
            have_arrived = false;
        }
        if (have_closed && item) {
            item.Closed(closed);
            have_closed = false;
        }
        {
            std::lock_guard<std::mutex> lock(mu);
            frame = nullptr;
            dead = true;
        }
        if (session) {
            try {
                session.Close();
            } catch (...) {
            }
            session = nullptr;
        }
        if (pool) {
            try {
                pool.Close();
            } catch (...) {
            }
            pool = nullptr;
        }
        item = nullptr;
        if (copy) {
            copy->Release();
            copy = nullptr;
        }
    }
};

std::map<uint64_t, std::unique_ptr<WindowCapture>> g_windows;
uint64_t g_epoch = 1;
HWND g_foreground = nullptr;
HWND g_previous_foreground = nullptr;
WinrtDevice g_winrt_device{ nullptr };
ID3D11Device* g_device_raw = nullptr;

void log_once(uint64_t hwnd, const char* what, int32_t hr) {
    static uint64_t last_hwnd = 0;
    static int32_t last_hr = 0;
    if (last_hwnd == hwnd && last_hr == hr) {
        return;
    }
    last_hwnd = hwnd;
    last_hr = hr;
    fprintf(
        stderr,
        "BALVR desktop: window %llu %s (0x%08X)\n",
        static_cast<unsigned long long>(hwnd),
        what,
        static_cast<unsigned>(hr)
    );
}

void ensure_apartment() {
    struct Apartment {
        bool initialized = false;

        Apartment() {
            try {
                winrt::init_apartment(winrt::apartment_type::multi_threaded);
                initialized = true;
            } catch (winrt::hresult_error const& error) {
                log_once(0, "WinRT apartment", static_cast<int32_t>(error.code()));
            }
        }

        ~Apartment() {
            if (initialized) {
                winrt::uninit_apartment();
            }
        }
    };
    // Capture restarts run on new threads; WinRT initialization belongs to each
    // thread, not to the process or D3D device.
    thread_local Apartment apartment;
}

WinrtDevice winrt_device(ID3D11Device* device) {
    if (g_winrt_device && g_device_raw == device) {
        return g_winrt_device;
    }
    g_winrt_device = nullptr;
    g_device_raw = nullptr;
    winrt::com_ptr<IDXGIDevice> dxgi;
    winrt::check_hresult(device->QueryInterface(IID_PPV_ARGS(dxgi.put())));
    winrt::com_ptr<::IInspectable> inspectable;
    winrt::check_hresult(CreateDirect3D11DeviceFromDXGIDevice(dxgi.get(), inspectable.put()));
    g_winrt_device = inspectable.as<WinrtDevice>();
    g_device_raw = device;
    return g_winrt_device;
}

CaptureItem item_for_window(HWND hwnd) {
    auto factory = winrt::get_activation_factory<CaptureItem>();
    auto interop = factory.as<IGraphicsCaptureItemInterop>();
    CaptureItem item{ nullptr };
    winrt::check_hresult(interop->CreateForWindow(
        hwnd, winrt::guid_of<CaptureItem>(), winrt::put_abi(item)
    ));
    return item;
}

bool copy_surface(
    ID3D11Device* device,
    ID3D11DeviceContext* context,
    const CaptureFrame& frame,
    WindowCapture& capture
) {
    auto access = frame.Surface().as<SurfaceAccess>();
    winrt::com_ptr<ID3D11Texture2D> src;
    HRESULT hr = access->GetInterface(__uuidof(ID3D11Texture2D), src.put_void());
    if (FAILED(hr) || !src) {
        return false;
    }
    D3D11_TEXTURE2D_DESC desc{};
    src->GetDesc(&desc);
    // The surface is often larger than the window. The content is the top-left
    // ContentSize rectangle; the rest is black padding.
    auto content = frame.ContentSize();
    UINT width = desc.Width;
    UINT height = desc.Height;
    if (content.Width > 0 && content.Height > 0
        && static_cast<UINT>(content.Width) <= desc.Width
        && static_cast<UINT>(content.Height) <= desc.Height) {
        width = static_cast<UINT>(content.Width);
        height = static_cast<UINT>(content.Height);
    }
    bool recreate = capture.copy == nullptr;
    if (capture.copy) {
        D3D11_TEXTURE2D_DESC have{};
        capture.copy->GetDesc(&have);
        recreate = have.Width != width || have.Height != height || have.Format != desc.Format;
    }
    if (recreate) {
        if (capture.copy) {
            capture.copy->Release();
            capture.copy = nullptr;
        }
        D3D11_TEXTURE2D_DESC copy = desc;
        copy.Width = width;
        copy.Height = height;
        copy.MiscFlags = 0;
        copy.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        copy.CPUAccessFlags = 0;
        copy.Usage = D3D11_USAGE_DEFAULT;
        copy.MipLevels = 1;
        copy.ArraySize = 1;
        copy.SampleDesc.Count = 1;
        copy.SampleDesc.Quality = 0;
        if (FAILED(device->CreateTexture2D(&copy, nullptr, &capture.copy))) {
            return false;
        }
    }
    D3D11_BOX box{};
    box.right = width;
    box.bottom = height;
    box.back = 1;
    context->CopySubresourceRegion(capture.copy, 0, 0, 0, 0, src.get(), 0, &box);
    return capture.copy != nullptr;
}

void open_capture(WindowCapture& capture, ID3D11Device* device, HWND hwnd, uint64_t hwnd_value) {
    auto item = item_for_window(hwnd);
    auto size = item.Size();
    if (size.Width < 1 || size.Height < 1) {
        size.Width = 16;
        size.Height = 16;
    }
    auto pool = FramePool::CreateFreeThreaded(
        winrt_device(device), PixelFormat::B8G8R8A8UIntNormalized, 2, size
    );
    auto session = pool.CreateCaptureSession(item);
    try {
        session.IsCursorCaptureEnabled(false);
    } catch (winrt::hresult_error const&) {
    }
    try {
        session.IsBorderRequired(false);
    } catch (winrt::hresult_error const&) {
    }
    capture.item = item;
    capture.pool = pool;
    capture.session = session;
    capture.pool_width = size.Width;
    capture.pool_height = size.Height;
    capture.dead = false;
    capture.opened_ms = GetTickCount64();
    WindowCapture* self = &capture;
    capture.arrived = pool.FrameArrived([self](auto&& sender, auto&&) {
        try {
            auto frame = sender.TryGetNextFrame();
            std::lock_guard<std::mutex> lock(self->mu);
            if (!self->dead) {
                uint64_t now = GetTickCount64();
                if (self->last_frame_ms != 0) {
                    uint64_t gap = now - self->last_frame_ms;
                    if (gap > 0 && gap < 200) {
                        self->fast_interval_ms = gap;
                    }
                }
                self->last_frame_ms = now;
                self->frame_count += 1;
                self->frame = frame;
            }
        } catch (...) {
        }
    });
    capture.have_arrived = true;
    capture.closed = item.Closed([self](auto&&, auto&&) {
        std::lock_guard<std::mutex> lock(self->mu);
        self->dead = true;
    });
    capture.have_closed = true;
    session.StartCapture();
    fprintf(
        stderr, "BALVR desktop: capturing window %llu\n", static_cast<unsigned long long>(hwnd_value)
    );
}

} // namespace

void window_capture_shutdown() {
    g_windows.clear();
    g_winrt_device = nullptr;
    g_device_raw = nullptr;
}

void window_capture_begin_frame() {
    g_epoch++;
    g_previous_foreground = g_foreground;
    g_foreground = GetForegroundWindow();
}

void window_capture_end_frame() {
    std::vector<uint64_t> drop;
    for (auto& entry : g_windows) {
        if (entry.second->seen != g_epoch) {
            drop.push_back(entry.first);
        }
    }
    for (uint64_t hwnd : drop) {
        g_windows.erase(hwnd);
    }
}

ID3D11Texture2D* capture_window(ID3D11Device* device, ID3D11DeviceContext* context, uint64_t hwnd_value) {
    if (!device || !context || hwnd_value == 0) {
        return nullptr;
    }
    ensure_apartment();
    HWND hwnd = reinterpret_cast<HWND>(static_cast<uintptr_t>(hwnd_value));
    auto found = g_windows.find(hwnd_value);
    if (found == g_windows.end()) {
        auto placed = g_windows.emplace(hwnd_value, std::make_unique<WindowCapture>()).first;
        try {
            open_capture(*placed->second, device, hwnd, hwnd_value);
        } catch (winrt::hresult_error const& error) {
            log_once(hwnd_value, "capture failed", static_cast<int32_t>(error.code()));
            g_windows.erase(placed);
            return nullptr;
        } catch (...) {
            log_once(hwnd_value, "capture failed", static_cast<int32_t>(0x80004005));
            g_windows.erase(placed);
            return nullptr;
        }
        found = g_windows.find(hwnd_value);
    }
    WindowCapture& capture = *found->second;
    capture.seen = g_epoch;
    if (!IsWindow(hwnd)) {
        g_windows.erase(found);
        return nullptr;
    }
    // A minimized window draws nothing. Keep its last picture rather than restart the session
    // every time it stays silent or copy the title-bar stub. Focus coming back restarts it.
    if (IsIconic(hwnd)) {
        return capture.copy;
    }
    bool restart = false;
    {
        std::lock_guard<std::mutex> lock(capture.mu);
        uint64_t now = GetTickCount64();
        static std::map<uint64_t, uint8_t> was_video;
        if (capture.fast_interval_ms > 0 && capture.fast_interval_ms < 200) {
            was_video[hwnd_value] = 1;
        }
        bool video = was_video[hwnd_value] != 0;
        bool gained = g_foreground == hwnd && g_previous_foreground != hwnd;
        // Focusing another window stops frames from a fullscreen video, and the old
        // session does not resume when that window is focused again.
        bool stalled = video && capture.last_frame_ms != 0 && now - capture.last_frame_ms > 350;
        bool focus_returned = video && gained
            && (capture.frame_count == 0 || now - capture.last_frame_ms > 200);
        bool focused_and_silent = video && g_foreground == hwnd && capture.opened_ms != 0
            && now - capture.opened_ms > 400
            && (capture.last_frame_ms == 0 || now - capture.last_frame_ms > 400);
        restart = stalled || focus_returned || focused_and_silent;
    }
    if (restart) {
        static std::map<uint64_t, uint64_t> restarted_at;
        uint64_t now = GetTickCount64();
        auto at = restarted_at.find(hwnd_value);
        if (at == restarted_at.end() || now - at->second > 800) {
            restarted_at[hwnd_value] = now;
            g_windows.erase(hwnd_value);
            fprintf(
                stderr,
                "BALVR desktop: window %llu capture stalled, restarting\n",
                static_cast<unsigned long long>(hwnd_value)
            );
            return capture_window(device, context, hwnd_value);
        }
    }

    CaptureFrame frame{ nullptr };
    bool dead = false;
    {
        std::lock_guard<std::mutex> lock(capture.mu);
        frame = capture.frame;
        dead = capture.dead;
    }
    if (dead) {
        g_windows.erase(hwnd_value);
        return nullptr;
    }
    if (!frame) {
        return capture.copy;
    }
    try {
        if (!copy_surface(device, context, frame, capture)) {
            return capture.copy;
        }
        auto size = frame.ContentSize();
        // Recreate leaves FrameArrived silent on some drivers, so a fullscreen video
        // freezes on the last windowed frame. A new session picks up the new size.
        if (size.Width > 16 && size.Height > 16
            && (std::abs(size.Width - capture.pool_width) > 16
                || std::abs(size.Height - capture.pool_height) > 16)) {
            static std::map<uint64_t, uint64_t> restarted_at;
            uint64_t now = GetTickCount64();
            auto at = restarted_at.find(hwnd_value);
            if (at == restarted_at.end() || now - at->second > 1000) {
                restarted_at[hwnd_value] = now;
                g_windows.erase(hwnd_value);
                fprintf(
                    stderr,
                    "BALVR desktop: window %llu capture size changed, restarting\n",
                    static_cast<unsigned long long>(hwnd_value)
                );
                return capture_window(device, context, hwnd_value);
            }
        }
    } catch (winrt::hresult_error const& error) {
        log_once(hwnd_value, "frame copy failed", static_cast<int32_t>(error.code()));
    }
    return capture.copy;
}
