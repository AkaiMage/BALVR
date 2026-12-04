#include "window_capture.h"

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif

#include <d3d11.h>
#include <d3dcompiler.h>
#include <dxgi.h>
#include <combaseapi.h>
#include <cstring>
#include <atomic>
#include <cstdlib>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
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

enum class SessionLiveness : uint8_t {
    Active,
    Closed,
};

enum class WindowVisibility : uint8_t {
    Background,
    Foreground,
    Minimized,
};

struct CallbackState {
    std::mutex mu;
    CaptureFrame frame{ nullptr };
    SessionLiveness liveness = SessionLiveness::Active;
    uint64_t last_frame_ms = 0;
    uint64_t fast_interval_ms = 0;
    uint32_t frame_count = 0;
};

struct CopiedSurface {
    winrt::com_ptr<ID3D11Texture2D> texture;
    winrt::com_ptr<ID3D11ShaderResourceView> srv;
    UINT width = 0;
    UINT height = 0;
    DXGI_FORMAT format = DXGI_FORMAT_UNKNOWN;
};

struct WgcSession {
    CaptureItem item{ nullptr };
    FramePool pool{ nullptr };
    CaptureSession session{ nullptr };
    std::optional<winrt::event_token> arrived;
    std::optional<winrt::event_token> closed;
    int32_t pool_width = 0;
    int32_t pool_height = 0;
    uint64_t opened_ms = 0;
    // frame_count when `WindowCapture::copy` was last filled from this session.
    uint32_t copied_count = 0;
    // Shared with free-threaded WinRT callbacks so an in-flight callback cannot UAF `this`.
    std::shared_ptr<CallbackState> cb = std::make_shared<CallbackState>();

    WgcSession() = default;
    WgcSession(const WgcSession&) = delete;
    WgcSession& operator=(const WgcSession&) = delete;
    WgcSession(WgcSession&&) noexcept = default;
    WgcSession& operator=(WgcSession&&) noexcept = default;

    ~WgcSession() {
        if (arrived && pool) {
            pool.FrameArrived(*arrived);
            arrived.reset();
        }
        if (closed && item) {
            item.Closed(*closed);
            closed.reset();
        }
        if (cb) {
            std::lock_guard<std::mutex> lock(cb->mu);
            cb->frame = nullptr;
            cb->liveness = SessionLiveness::Closed;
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
    }
};

struct WindowCapture {
    std::optional<WgcSession> wgc;
    std::optional<CopiedSurface> copy;
    // When this window was last asked for. A capture not asked for in a while is closed.
    uint64_t seen_ms = 0;
    WindowVisibility visibility = WindowVisibility::Background;
    // Comparison of the frame just copied with the one before it, waiting for
    // window_capture_resolve.
    std::optional<uint32_t> diff_slot;
    // Content serial of the picture in `copy`.
    uint64_t serial = 0;

    ID3D11Texture2D* copy_texture() const {
        return copy ? copy->texture.get() : nullptr;
    }
};

std::map<uint64_t, std::unique_ptr<WindowCapture>> g_windows;
// Streams below the headset's rate are not captured every frame, so a window is closed only
// after it has not been asked for this long. Reopening a capture costs a new session.
constexpr uint64_t CAPTURE_IDLE_MS = 2000;
uint64_t g_frame_ms = 0;
HWND g_foreground = nullptr;
WinrtDevice g_winrt_device{ nullptr };
ID3D11Device* g_device_raw = nullptr;
// The looked-at window. Its new frames wake the capture thread, so its picture is encoded when
// Windows draws it instead of on the next tick.
std::atomic<uint64_t> g_watched{ 0 };

HANDLE frame_event() {
    static HANDLE event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    return event;
}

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
    // C++/WinRT caches activation factories process-wide. Pin the process MTA once so
    // a capture thread exiting never tears down the apartment and unloads
    // GraphicsCapture.dll under the cached factories.
    static const bool mta_pinned = []() {
        CO_MTA_USAGE_COOKIE cookie = nullptr;
        return SUCCEEDED(CoIncrementMTAUsage(&cookie));
    }();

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
                if (!mta_pinned) {
                    winrt::clear_factory_cache();
                }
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

// WGC hands out a frame whenever DWM composes the window, which is every desktop refresh while
// anything on screen moves. A compute pass compares each new frame with the picture already held,
// so only a real change counts as new content. Every comparison of one encode call is read back
// at once.
constexpr uint32_t DIFF_SLOTS = 64;

enum class DiffState : uint8_t { Uninitialized, Ready, Failed };

struct FrameDiff {
    DiffState state = DiffState::Uninitialized;
    ID3D11Device* device = nullptr;
    winrt::com_ptr<ID3D11ComputeShader> shader;
    winrt::com_ptr<ID3D11Buffer> constants;
    winrt::com_ptr<ID3D11Buffer> results;
    winrt::com_ptr<ID3D11UnorderedAccessView> resultsView;
    winrt::com_ptr<ID3D11Buffer> staging;
    uint32_t queued = 0;
};
FrameDiff g_diff;

enum class ContentActivity : uint8_t {
    Static,
    Video,
};

// Per-HWND heuristics kept at file scope so they are pruned when a window dies or on shutdown
// instead of accumulating stale state across recycled HWNDs.
struct WindowHeuristics {
    ContentActivity activity = ContentActivity::Static;
    std::optional<uint64_t> stall_restarted_at;
    std::optional<uint64_t> resize_restarted_at;
};
std::map<uint64_t, WindowHeuristics> g_heuristics;

bool cooldown_elapsed(std::optional<uint64_t> last, uint64_t now, uint64_t cooldown_ms) {
    return !last.has_value() || (now > *last && now - *last > cooldown_ms);
}

void prune_hwnd_heuristics(uint64_t hwnd_value) {
    g_heuristics.erase(hwnd_value);
}

const char* const DIFF_SHADER = R"(
Texture2D<float4> next : register(t0);
Texture2D<float4> held : register(t1);
RWByteAddressBuffer changed : register(u0);
cbuffer Region : register(b0) { uint width; uint height; uint slot; uint unused; };
groupshared uint s_changed;
[numthreads(16, 16, 1)]
void main(uint3 id : SV_DispatchThreadID, uint groupIndex : SV_GroupIndex) {
    if (groupIndex == 0) {
        s_changed = 0;
    }
    GroupMemoryBarrierWithGroupSync();
    if (id.x < width && id.y < height) {
        if (any(next.Load(int3(id.xy, 0)) != held.Load(int3(id.xy, 0)))) {
            s_changed = 1;
        }
    }
    GroupMemoryBarrierWithGroupSync();
    if (groupIndex == 0 && s_changed != 0) {
        changed.Store(slot * 4, 1);
    }
}
)";

bool diff_ready(ID3D11Device* device) {
    if (g_diff.state == DiffState::Failed) {
        return false;
    }
    if (g_diff.state == DiffState::Ready && g_diff.device == device) {
        return true;
    }
    g_diff = FrameDiff{};
    g_diff.device = device;
    winrt::com_ptr<ID3DBlob> blob;
    winrt::com_ptr<ID3DBlob> errors;
    D3D11_BUFFER_DESC constants{ 16, D3D11_USAGE_DEFAULT, D3D11_BIND_CONSTANT_BUFFER, 0, 0, 0 };
    D3D11_BUFFER_DESC results{
        DIFF_SLOTS * 4, D3D11_USAGE_DEFAULT, D3D11_BIND_UNORDERED_ACCESS, 0,
        D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS, 0
    };
    D3D11_BUFFER_DESC staging{ DIFF_SLOTS * 4, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ, 0, 0 };
    D3D11_UNORDERED_ACCESS_VIEW_DESC view{};
    view.Format = DXGI_FORMAT_R32_TYPELESS;
    view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    view.Buffer.NumElements = DIFF_SLOTS;
    view.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    if (FAILED(D3DCompile(
            DIFF_SHADER, strlen(DIFF_SHADER), nullptr, nullptr, nullptr, "main", "cs_5_0", 0, 0,
            blob.put(), errors.put()
        ))
        || FAILED(device->CreateComputeShader(
            blob->GetBufferPointer(), blob->GetBufferSize(), nullptr, g_diff.shader.put()
        ))
        || FAILED(device->CreateBuffer(&constants, nullptr, g_diff.constants.put()))
        || FAILED(device->CreateBuffer(&results, nullptr, g_diff.results.put()))
        || FAILED(device->CreateUnorderedAccessView(
            g_diff.results.get(), &view, g_diff.resultsView.put()
        ))
        || FAILED(device->CreateBuffer(&staging, nullptr, g_diff.staging.put()))) {
        fprintf(stderr, "BALVR desktop: frame comparison unavailable; every window frame counts as new\n");
        g_diff = FrameDiff{};
        g_diff.state = DiffState::Failed;
        return false;
    }
    g_diff.state = DiffState::Ready;
    return true;
}

// Queues a comparison of the top-left width x height of `next` with `held`. Returns its slot, or
// std::nullopt when it cannot be compared and has to count as changed.
std::optional<uint32_t> queue_diff(
    ID3D11Device* device,
    ID3D11DeviceContext* context,
    ID3D11Texture2D* next,
    const D3D11_TEXTURE2D_DESC& nextDesc,
    ID3D11ShaderResourceView* heldView,
    UINT width,
    UINT height
) {
    if (!heldView || !(nextDesc.BindFlags & D3D11_BIND_SHADER_RESOURCE) || !diff_ready(device)
        || g_diff.queued >= DIFF_SLOTS) {
        return std::nullopt;
    }
    winrt::com_ptr<ID3D11ShaderResourceView> nextView;
    if (FAILED(device->CreateShaderResourceView(next, nullptr, nextView.put()))) {
        return std::nullopt;
    }
    if (g_diff.queued == 0) {
        const UINT zero[4] = {};
        context->ClearUnorderedAccessViewUint(g_diff.resultsView.get(), zero);
    }
    const uint32_t slot = g_diff.queued++;
    const uint32_t region[4] = { width, height, slot, 0 };
    context->UpdateSubresource(g_diff.constants.get(), 0, nullptr, region, 0, 0);
    ID3D11ShaderResourceView* bound[2] = { nextView.get(), heldView };
    ID3D11UnorderedAccessView* target = g_diff.resultsView.get();
    ID3D11Buffer* constantBuffer = g_diff.constants.get();
    context->CSSetShader(g_diff.shader.get(), nullptr, 0);
    context->CSSetConstantBuffers(0, 1, &constantBuffer);
    context->CSSetShaderResources(0, 2, bound);
    context->CSSetUnorderedAccessViews(0, 1, &target, nullptr);
    context->Dispatch((width + 15) / 16, (height + 15) / 16, 1);
    ID3D11ShaderResourceView* noViews[2] = {};
    ID3D11UnorderedAccessView* noTarget = nullptr;
    context->CSSetShaderResources(0, 2, noViews);
    context->CSSetUnorderedAccessViews(0, 1, &noTarget, nullptr);
    context->CSSetShader(nullptr, nullptr, 0);
    return slot;
}

bool copy_surface(
    ID3D11Device* device,
    ID3D11DeviceContext* context,
    const CaptureFrame& frame,
    WindowCapture& capture
) {
    capture.diff_slot.reset();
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
    const bool recreate = !capture.copy
        || capture.copy->width != width
        || capture.copy->height != height
        || capture.copy->format != desc.Format;
    if (recreate) {
        capture.copy.reset();
        D3D11_TEXTURE2D_DESC copyDesc = desc;
        copyDesc.Width = width;
        copyDesc.Height = height;
        copyDesc.MiscFlags = 0;
        copyDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        copyDesc.CPUAccessFlags = 0;
        copyDesc.Usage = D3D11_USAGE_DEFAULT;
        copyDesc.MipLevels = 1;
        copyDesc.ArraySize = 1;
        copyDesc.SampleDesc.Count = 1;
        copyDesc.SampleDesc.Quality = 0;
        CopiedSurface surface;
        if (FAILED(device->CreateTexture2D(&copyDesc, nullptr, surface.texture.put()))) {
            return false;
        }
        surface.width = width;
        surface.height = height;
        surface.format = desc.Format;
        device->CreateShaderResourceView(surface.texture.get(), nullptr, surface.srv.put());
        capture.copy = std::move(surface);
    }
    D3D11_BOX box{};
    box.right = width;
    box.bottom = height;
    box.back = 1;
    // The held picture is compared before the copy replaces it. A new texture has nothing to
    // compare with.
    capture.diff_slot = recreate
        ? std::nullopt
        : queue_diff(device, context, src.get(), desc, capture.copy->srv.get(), width, height);
    context->CopySubresourceRegion(capture.copy->texture.get(), 0, 0, 0, 0, src.get(), 0, &box);
    return capture.copy.has_value();
}

WgcSession open_wgc_session(ID3D11Device* device, HWND hwnd, uint64_t hwnd_value) {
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
        session.IsCursorCaptureEnabled(true);
    } catch (winrt::hresult_error const&) {
    }
    try {
        session.IsBorderRequired(false);
    } catch (winrt::hresult_error const&) {
    }
    WgcSession wgc;
    wgc.item = item;
    wgc.pool = pool;
    wgc.session = session;
    wgc.pool_width = size.Width;
    wgc.pool_height = size.Height;
    wgc.opened_ms = GetTickCount64();
    auto cb = wgc.cb;
    wgc.arrived = pool.FrameArrived([cb, hwnd_value](auto&& sender, auto&&) {
        try {
            auto frame = sender.TryGetNextFrame();
            std::lock_guard<std::mutex> lock(cb->mu);
            if (cb->liveness == SessionLiveness::Active) {
                uint64_t now = GetTickCount64();
                if (cb->last_frame_ms != 0 && now >= cb->last_frame_ms) {
                    uint64_t gap = now - cb->last_frame_ms;
                    if (gap > 0 && gap < 200) {
                        cb->fast_interval_ms = gap;
                    }
                }
                cb->last_frame_ms = now;
                cb->frame_count += 1;
                cb->frame = frame;
                if (g_watched.load(std::memory_order_relaxed) == hwnd_value) {
                    SetEvent(frame_event());
                }
            }
        } catch (...) {
        }
    });
    wgc.closed = item.Closed([cb](auto&&, auto&&) {
        std::lock_guard<std::mutex> lock(cb->mu);
        cb->liveness = SessionLiveness::Closed;
    });
    session.StartCapture();
    fprintf(
        stderr, "BALVR desktop: capturing window %llu\n", static_cast<unsigned long long>(hwnd_value)
    );
    return wgc;
}

bool restart_wgc_session(
    WindowCapture& capture, ID3D11Device* device, HWND hwnd, uint64_t hwnd_value
) {
    // Destroy the previous WGC session before opening the replacement while keeping `capture.copy`
    // intact so the panel never flashes blank while waiting for the new session's first frame.
    capture.wgc.reset();
    try {
        capture.wgc.emplace(open_wgc_session(device, hwnd, hwnd_value));
        return true;
    } catch (winrt::hresult_error const& error) {
        log_once(hwnd_value, "capture failed", static_cast<int32_t>(error.code()));
        return false;
    } catch (...) {
        log_once(hwnd_value, "capture failed", static_cast<int32_t>(0x80004005));
        return false;
    }
}

} // namespace

void window_capture_shutdown() {
    g_windows.clear();
    g_heuristics.clear();
    g_diff = FrameDiff{};
    g_winrt_device = nullptr;
    g_device_raw = nullptr;
    winrt::clear_factory_cache();
}

void window_capture_watch(uint64_t hwnd) {
    g_watched.store(hwnd, std::memory_order_relaxed);
}

bool window_capture_wait_frame(uint32_t timeout_us) {
#ifndef CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
#define CREATE_WAITABLE_TIMER_HIGH_RESOLUTION 0x00000002
#endif
    // A plain wait timeout runs on the coarse system timer, which can be 15 ms. A
    // high-resolution timer keeps the fallback tick on time.
    static HANDLE timer = CreateWaitableTimerExW(
        nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS
    );
    HANDLE event = frame_event();
    const DWORD timeout_ms = (timeout_us + 999) / 1000;
    if (!event) {
        Sleep(timeout_ms);
        return false;
    }
    LARGE_INTEGER due{};
    due.QuadPart = -static_cast<LONGLONG>(timeout_us) * 10;
    if (!timer || !SetWaitableTimer(timer, &due, 0, nullptr, nullptr, FALSE)) {
        return WaitForSingleObject(event, timeout_ms) == WAIT_OBJECT_0;
    }
    HANDLE handles[2] = { event, timer };
    const DWORD woke = WaitForMultipleObjects(2, handles, FALSE, INFINITE);
    CancelWaitableTimer(timer);
    return woke == WAIT_OBJECT_0;
}

void window_capture_begin_frame() {
    g_frame_ms = GetTickCount64();
    g_foreground = GetForegroundWindow();
}

void window_capture_resolve(ID3D11DeviceContext* context) {
    if (g_diff.queued == 0) {
        return;
    }
    uint32_t changed[DIFF_SLOTS] = {};
    const uint32_t queued = g_diff.queued;
    g_diff.queued = 0;
    context->CopyResource(g_diff.staging.get(), g_diff.results.get());
    D3D11_MAPPED_SUBRESOURCE mapped{};
    // Non-blocking readback avoids stalling the capture/encode thread on a full GPU pipeline
    // drain; if the GPU is still busy, `!read` conservatively marks the window as changed.
    const bool read = SUCCEEDED(
        context->Map(g_diff.staging.get(), 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, &mapped)
    );
    if (read) {
        memcpy(changed, mapped.pData, queued * sizeof(uint32_t));
        context->Unmap(g_diff.staging.get(), 0);
    }
    for (auto& entry : g_windows) {
        WindowCapture& capture = *entry.second;
        if (!capture.diff_slot) {
            continue;
        }
        // An unreadable result counts as a change: a missed one would freeze the panel.
        if (!read || changed[*capture.diff_slot] != 0) {
            capture.serial = next_content_serial();
        }
        capture.diff_slot.reset();
    }
}

void window_capture_end_frame() {
    for (auto it = g_windows.begin(); it != g_windows.end();) {
        if (g_frame_ms - it->second->seen_ms > CAPTURE_IDLE_MS) {
            uint64_t hwnd_value = it->first;
            it = g_windows.erase(it);
            HWND hwnd = reinterpret_cast<HWND>(static_cast<uintptr_t>(hwnd_value));
            if (!IsWindow(hwnd)) {
                prune_hwnd_heuristics(hwnd_value);
            }
        } else {
            ++it;
        }
    }
}

uint64_t next_content_serial() {
    static uint64_t serial = 0;
    return ++serial;
}

static ID3D11Texture2D* capture_window_picture(
    ID3D11Device* device, ID3D11DeviceContext* context, uint64_t hwnd_value
) {
    if (!device || !context || hwnd_value == 0) {
        return nullptr;
    }
    ensure_apartment();
    HWND hwnd = reinterpret_cast<HWND>(static_cast<uintptr_t>(hwnd_value));
    auto found = g_windows.find(hwnd_value);
    if (found == g_windows.end()) {
        auto cap = std::make_unique<WindowCapture>();
        if (!restart_wgc_session(*cap, device, hwnd, hwnd_value)) {
            return nullptr;
        }
        // Already in front is not focus coming back.
        cap->visibility = IsIconic(hwnd) ? WindowVisibility::Minimized
            : (g_foreground == hwnd)     ? WindowVisibility::Foreground
                                         : WindowVisibility::Background;
        found = g_windows.emplace(hwnd_value, std::move(cap)).first;
    }
    WindowCapture& capture = *found->second;
    capture.seen_ms = g_frame_ms;
    if (!IsWindow(hwnd)) {
        g_windows.erase(found);
        prune_hwnd_heuristics(hwnd_value);
        return nullptr;
    }
    // A minimized window draws nothing. Keep its last picture rather than restart the session
    // every time it stays silent or copy the title-bar stub. Record Minimized so returning to
    // Foreground triggers focus_returned cleanly.
    if (IsIconic(hwnd)) {
        capture.visibility = WindowVisibility::Minimized;
        return capture.copy_texture();
    }
    if (!capture.wgc && !restart_wgc_session(capture, device, hwnd, hwnd_value)) {
        return capture.copy_texture();
    }
    WgcSession& wgc = *capture.wgc;
    bool restart = false;
    {
        std::lock_guard<std::mutex> lock(wgc.cb->mu);
        const uint64_t now = g_frame_ms;
        if (wgc.cb->fast_interval_ms > 0 && wgc.cb->fast_interval_ms < 200) {
            g_heuristics[hwnd_value].activity = ContentActivity::Video;
        }
        const auto h_it = g_heuristics.find(hwnd_value);
        const bool video = h_it != g_heuristics.end()
            && h_it->second.activity == ContentActivity::Video;
        const WindowVisibility next_vis = (g_foreground == hwnd)
            ? WindowVisibility::Foreground
            : WindowVisibility::Background;
        const bool gained = next_vis == WindowVisibility::Foreground
            && capture.visibility != WindowVisibility::Foreground;
        capture.visibility = next_vis;
        const uint64_t since_frame
            = (wgc.cb->last_frame_ms != 0 && now > wgc.cb->last_frame_ms)
            ? (now - wgc.cb->last_frame_ms)
            : 0;
        const uint64_t since_open
            = (wgc.opened_ms != 0 && now > wgc.opened_ms) ? (now - wgc.opened_ms) : 0;
        // Focusing another window stops frames from a fullscreen video, and the old
        // session does not resume when that window is focused again.
        bool stalled = video && wgc.cb->last_frame_ms != 0 && since_frame > 350;
        bool focus_returned = video && gained && (wgc.cb->frame_count == 0 || since_frame > 200);
        bool focused_and_silent = video && next_vis == WindowVisibility::Foreground
            && wgc.opened_ms != 0 && since_open > 400
            && (wgc.cb->last_frame_ms == 0 || since_frame > 400);
        restart = stalled || focus_returned || focused_and_silent;
    }
    if (restart) {
        uint64_t now = GetTickCount64();
        auto& heuristics = g_heuristics[hwnd_value];
        if (cooldown_elapsed(heuristics.stall_restarted_at, now, 800)) {
            heuristics.stall_restarted_at = now;
            fprintf(
                stderr,
                "BALVR desktop: window %llu capture stalled, restarting\n",
                static_cast<unsigned long long>(hwnd_value)
            );
            restart_wgc_session(capture, device, hwnd, hwnd_value);
            return capture.copy_texture();
        }
    }

    CaptureFrame frame{ nullptr };
    uint32_t frame_count = 0;
    SessionLiveness liveness = SessionLiveness::Closed;
    {
        std::lock_guard<std::mutex> lock(wgc.cb->mu);
        frame = wgc.cb->frame;
        frame_count = wgc.cb->frame_count;
        liveness = wgc.cb->liveness;
    }
    if (liveness == SessionLiveness::Closed) {
        g_windows.erase(hwnd_value);
        prune_hwnd_heuristics(hwnd_value);
        return nullptr;
    }
    // No frame since the last copy: the window drew nothing new.
    if (!frame || (capture.copy && frame_count == wgc.copied_count)) {
        return capture.copy_texture();
    }
    try {
        if (!copy_surface(device, context, frame, capture)) {
            return capture.copy_texture();
        }
        wgc.copied_count = frame_count;
        // A frame that could not be compared counts as new. The rest wait for the comparison.
        if (!capture.diff_slot) {
            capture.serial = next_content_serial();
        }
        auto size = frame.ContentSize();
        // Recreate leaves FrameArrived silent on some drivers, so a fullscreen video
        // freezes on the last windowed frame. A new session picks up the new size.
        if (size.Width > 16 && size.Height > 16
            && (std::abs(size.Width - wgc.pool_width) > 16
                || std::abs(size.Height - wgc.pool_height) > 16)) {
            uint64_t now = GetTickCount64();
            auto& heuristics = g_heuristics[hwnd_value];
            if (cooldown_elapsed(heuristics.resize_restarted_at, now, 1000)) {
                heuristics.resize_restarted_at = now;
                fprintf(
                    stderr,
                    "BALVR desktop: window %llu capture size changed, restarting\n",
                    static_cast<unsigned long long>(hwnd_value)
                );
                restart_wgc_session(capture, device, hwnd, hwnd_value);
            }
        }
    } catch (winrt::hresult_error const& error) {
        log_once(hwnd_value, "frame copy failed", static_cast<int32_t>(error.code()));
    }
    return capture.copy_texture();
}

ID3D11Texture2D* capture_window(
    ID3D11Device* device,
    ID3D11DeviceContext* context,
    uint64_t hwnd_value,
    const uint64_t** serial
) {
    static const uint64_t no_serial = 0;
    ID3D11Texture2D* picture = capture_window_picture(device, context, hwnd_value);
    auto found = g_windows.find(hwnd_value);
    *serial = found != g_windows.end() ? &found->second->serial : &no_serial;
    return picture;
}
