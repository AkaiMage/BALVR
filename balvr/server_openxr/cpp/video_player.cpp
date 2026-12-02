#include "video_player.h"

#include "window_capture.h"

#include <atomic>
#include <cmath>
#include <cstdio>
#include <map>
#include <memory>
#include <mutex>
#include <vector>
#include <windows.h>
// winbase.h makes GetCurrentTime a macro, which would rename IMFMediaEngine::GetCurrentTime.
#ifdef GetCurrentTime
#undef GetCurrentTime
#endif
#include <d3d10_1.h>
#include <d3d11.h>
#include <initguid.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mfmediaengine.h>
#include <wrl/client.h>

using Microsoft::WRL::ComPtr;

namespace {

// Records what the media engine reports from its own threads. It takes no lock, so an engine
// call that reports synchronously cannot deadlock against a caller holding a video's lock.
class VideoNotify final : public IMFMediaEngineNotify {
public:
    STDMETHODIMP QueryInterface(REFIID riid, void** out) override {
        if (!out) {
            return E_POINTER;
        }
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IMFMediaEngineNotify)) {
            *out = static_cast<IMFMediaEngineNotify*>(this);
            AddRef();
            return S_OK;
        }
        *out = nullptr;
        return E_NOINTERFACE;
    }

    STDMETHODIMP_(ULONG) AddRef() override { return ++m_refs; }

    STDMETHODIMP_(ULONG) Release() override {
        const ULONG refs = --m_refs;
        if (refs == 0) {
            delete this;
        }
        return refs;
    }

    enum class LoadState : uint8_t { Loading, Loaded, Failed };

    STDMETHODIMP EventNotify(DWORD event, DWORD_PTR param1, DWORD param2) override {
        switch (event) {
        case MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA: {
            LoadState expected = LoadState::Loading;
            m_state.compare_exchange_strong(expected, LoadState::Loaded);
            break;
        }
        case MF_MEDIA_ENGINE_EVENT_ERROR: {
            // param1 is the MF_MEDIA_ENGINE_ERR code, param2 the HRESULT behind it.
            int32_t error = static_cast<int32_t>(param2);
            if (error == 0) {
                error = param1 != 0 ? static_cast<int32_t>(param1) : static_cast<int32_t>(E_FAIL);
            }
            m_error.store(error, std::memory_order_release);
            m_state.store(LoadState::Failed, std::memory_order_release);
            break;
        }
        default:
            break;
        }
        return S_OK;
    }

    bool Loaded() const { return m_state.load(std::memory_order_acquire) == LoadState::Loaded; }
    int32_t Error() const {
        return m_state.load(std::memory_order_acquire) == LoadState::Failed
            ? m_error.load(std::memory_order_acquire)
            : 0;
    }

private:
    std::atomic<ULONG> m_refs{ 1 };
    std::atomic<LoadState> m_state{ LoadState::Loading };
    std::atomic<int32_t> m_error{ 0 };
};

// Windows' Matroska source (MKVSource.dll) sets MF_MT_AUDIO_AVG_BYTES_PER_SECOND on uncompressed
// PCM tracks to sample_rate * bytes_per_sample, leaving out the channel count. The audio
// resampler MFT rejects stereo PCM whose byte rate does not equal sample_rate * block_align, and
// IMFMediaEngine then fails the whole file with MF_E_TOPO_CODEC_NOT_FOUND (0xc00d5212).
void fix_source_pcm_types(IMFMediaSource* source) {
    ComPtr<IMFPresentationDescriptor> presentation;
    if (!source || FAILED(source->CreatePresentationDescriptor(&presentation)) || !presentation) {
        return;
    }
    DWORD streams = 0;
    presentation->GetStreamDescriptorCount(&streams);
    auto patch = [](IMFMediaType* type) -> bool {
        if (!type) {
            return false;
        }
        GUID major{};
        GUID sub{};
        type->GetGUID(MF_MT_MAJOR_TYPE, &major);
        type->GetGUID(MF_MT_SUBTYPE, &sub);
        if (major != MFMediaType_Audio
            || (sub != MFAudioFormat_PCM && sub != MFAudioFormat_Float)) {
            return false;
        }
        UINT32 rate = 0;
        UINT32 align = 0;
        UINT32 avg = 0;
        type->GetUINT32(MF_MT_AUDIO_SAMPLES_PER_SECOND, &rate);
        type->GetUINT32(MF_MT_AUDIO_BLOCK_ALIGNMENT, &align);
        type->GetUINT32(MF_MT_AUDIO_AVG_BYTES_PER_SECOND, &avg);
        if (align == 0) {
            UINT32 channels = 0;
            UINT32 bits = 0;
            type->GetUINT32(MF_MT_AUDIO_NUM_CHANNELS, &channels);
            type->GetUINT32(MF_MT_AUDIO_BITS_PER_SAMPLE, &bits);
            if (channels > 0 && bits > 0) {
                align = channels * ((bits + 7) / 8);
                type->SetUINT32(MF_MT_AUDIO_BLOCK_ALIGNMENT, align);
            }
        }
        if (rate > 0 && align > 0 && avg != rate * align) {
            type->SetUINT32(MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * align);
            return true;
        }
        return false;
    };
    for (DWORD i = 0; i < streams; ++i) {
        BOOL selected = FALSE;
        ComPtr<IMFStreamDescriptor> desc;
        if (FAILED(presentation->GetStreamDescriptorByIndex(i, &selected, &desc)) || !desc) {
            continue;
        }
        ComPtr<IMFMediaTypeHandler> handler;
        if (FAILED(desc->GetMediaTypeHandler(&handler)) || !handler) {
            continue;
        }
        DWORD count = 0;
        handler->GetMediaTypeCount(&count);
        for (DWORD k = 0; k < count; ++k) {
            ComPtr<IMFMediaType> type;
            if (SUCCEEDED(handler->GetMediaTypeByIndex(k, &type))) {
                patch(type.Get());
            }
        }
        ComPtr<IMFMediaType> current;
        if (SUCCEEDED(handler->GetCurrentMediaType(&current)) && patch(current.Get())) {
            handler->SetCurrentMediaType(current.Get());
        }
    }
}

class VideoSourceExtension final : public IMFMediaEngineExtension {
public:
    VideoSourceExtension() { MFCreateSourceResolver(&m_resolver); }

    STDMETHODIMP QueryInterface(REFIID riid, void** out) override {
        if (!out) {
            return E_POINTER;
        }
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IMFMediaEngineExtension)) {
            *out = static_cast<IMFMediaEngineExtension*>(this);
            AddRef();
            return S_OK;
        }
        *out = nullptr;
        return E_NOINTERFACE;
    }

    STDMETHODIMP_(ULONG) AddRef() override { return ++m_refs; }

    STDMETHODIMP_(ULONG) Release() override {
        const ULONG refs = --m_refs;
        if (refs == 0) {
            delete this;
        }
        return refs;
    }

    STDMETHODIMP CanPlayType(BOOL, BSTR, MF_MEDIA_ENGINE_CANPLAY*) override { return E_NOTIMPL; }

    STDMETHODIMP BeginCreateObject(
        BSTR url,
        IMFByteStream* byte_stream,
        MF_OBJECT_TYPE type,
        IUnknown** cancel_cookie,
        IMFAsyncCallback* callback,
        IUnknown* state
    ) override {
        if (!m_resolver || type != MF_OBJECT_MEDIASOURCE) {
            return MF_E_UNSUPPORTED_BYTESTREAM_TYPE;
        }
        if (byte_stream) {
            m_from_stream.store(true);
            return m_resolver->BeginCreateObjectFromByteStream(
                byte_stream, url, MF_RESOLUTION_MEDIASOURCE, nullptr, cancel_cookie, callback, state
            );
        }
        if (url) {
            m_from_stream.store(false);
            return m_resolver->BeginCreateObjectFromURL(
                url, MF_RESOLUTION_MEDIASOURCE, nullptr, cancel_cookie, callback, state
            );
        }
        return E_INVALIDARG;
    }

    STDMETHODIMP CancelObjectCreation(IUnknown* cancel_cookie) override {
        return m_resolver ? m_resolver->CancelObjectCreation(cancel_cookie) : E_FAIL;
    }

    STDMETHODIMP EndCreateObject(IMFAsyncResult* result, IUnknown** out) override {
        if (!m_resolver || !out) {
            return E_POINTER;
        }
        MF_OBJECT_TYPE type = MF_OBJECT_INVALID;
        const HRESULT hr = m_from_stream.load()
            ? m_resolver->EndCreateObjectFromByteStream(result, &type, out)
            : m_resolver->EndCreateObjectFromURL(result, &type, out);
        if (SUCCEEDED(hr) && *out) {
            ComPtr<IMFMediaSource> source;
            if (SUCCEEDED((*out)->QueryInterface(IID_PPV_ARGS(&source)))) {
                fix_source_pcm_types(source.Get());
            }
        }
        return hr;
    }

private:
    std::atomic<ULONG> m_refs{ 1 };
    std::atomic<bool> m_from_stream{ false };
    ComPtr<IMFSourceResolver> m_resolver;
};

// Capture-thread-only video frame surface; resizing atomically clears has_frame.
struct VideoSurface {
    ComPtr<ID3D11Texture2D> texture;
    bool has_frame = false;

    bool ensure_size(ID3D11Device* device, UINT width, UINT height) {
        if (texture) {
            D3D11_TEXTURE2D_DESC have{};
            texture->GetDesc(&have);
            if (have.Width == width && have.Height == height) {
                return true;
            }
            texture.Reset();
            has_frame = false;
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
        if (FAILED(device->CreateTexture2D(&desc, nullptr, &texture))) {
            fprintf(stderr, "BALVR desktop: no %ux%u texture for a video\n", width, height);
            return false;
        }
        return true;
    }

    ID3D11Texture2D* ready_texture() const { return has_frame ? texture.Get() : nullptr; }
};

struct Video {
    // Held for every engine call, so a close cannot shut the engine down under another call.
    std::mutex lock;
    ComPtr<IMFDXGIDeviceManager> manager;
    ComPtr<VideoNotify> notify;
    ComPtr<VideoSourceExtension> extension;
    // Reset to null immediately after Shutdown(); null means shut down.
    ComPtr<IMFMediaEngine> engine;
    // Capture thread only: the latest frame at the native size, once one was transferred.
    VideoSurface surface;
    uint64_t serial = 0;

    void shutdown_locked() {
        if (engine) {
            engine->Shutdown();
            engine.Reset();
        }
    }

    ~Video() { shutdown_locked(); }
};

std::mutex g_videos_lock;
std::map<uint32_t, std::shared_ptr<Video>> g_videos;
uint32_t g_next_id = 1;
// Videos captured this frame. Their textures and serials are referenced until the frame ends,
// so a video closed meanwhile is released only then. Capture thread only.
std::vector<std::shared_ptr<Video>> g_frame_videos;

std::shared_ptr<Video> find_video(uint32_t id) {
    std::lock_guard<std::mutex> guard(g_videos_lock);
    auto found = g_videos.find(id);
    return found == g_videos.end() ? nullptr : found->second;
}

// Media Foundation stays started for the life of the process.
bool media_foundation_ready() {
    static std::once_flag once;
    static bool ready = false;
    std::call_once(once, [] {
        const HRESULT hr = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        ready = SUCCEEDED(hr);
        if (!ready) {
            fprintf(stderr, "BALVR desktop: Media Foundation did not start (0x%08lx)\n", hr);
        }
    });
    return ready;
}

template <typename Call> bool with_engine(uint32_t id, Call call) {
    std::shared_ptr<Video> video = find_video(id);
    if (!video) {
        return false;
    }
    std::lock_guard<std::mutex> guard(video->lock);
    return video->engine && SUCCEEDED(call(video->engine.Get()));
}

} // namespace

uint32_t video_player_open(ID3D11Device* device, const wchar_t* path) {
    if (!device || !path || !*path || !media_foundation_ready()) {
        return 0;
    }
    // The engine's class factory is a COM object. A thread already in an apartment keeps it.
    CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    // The engine decodes on its own threads with this device, while the capture thread composes
    // and encodes on it, so its immediate context has to serialize its users.
    ComPtr<ID3D10Multithread> multithread;
    if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(&multithread)))) {
        multithread->SetMultithreadProtected(TRUE);
    }

    auto video = std::make_shared<Video>();
    video->notify.Attach(new VideoNotify());
    video->extension.Attach(new VideoSourceExtension());
    UINT token = 0;
    HRESULT hr = MFCreateDXGIDeviceManager(&token, &video->manager);
    if (SUCCEEDED(hr)) {
        hr = video->manager->ResetDevice(device, token);
    }
    ComPtr<IMFAttributes> attributes;
    if (SUCCEEDED(hr)) {
        hr = MFCreateAttributes(&attributes, 4);
    }
    if (SUCCEEDED(hr)) {
        hr = attributes->SetUnknown(MF_MEDIA_ENGINE_CALLBACK, video->notify.Get());
    }
    if (SUCCEEDED(hr)) {
        hr = attributes->SetUnknown(MF_MEDIA_ENGINE_EXTENSION, video->extension.Get());
    }
    if (SUCCEEDED(hr)) {
        hr = attributes->SetUnknown(MF_MEDIA_ENGINE_DXGI_MANAGER, video->manager.Get());
    }
    if (SUCCEEDED(hr)) {
        hr = attributes->SetUINT32(MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM);
    }
    ComPtr<IMFMediaEngineClassFactory> factory;
    if (SUCCEEDED(hr)) {
        hr = CoCreateInstance(
            CLSID_MFMediaEngineClassFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&factory)
        );
    }
    // Without a window the engine is a frame server: frames are pulled by video_player_capture.
    // Audio plays on the default output device.
    if (SUCCEEDED(hr)) {
        hr = factory->CreateInstance(0, attributes.Get(), &video->engine);
    }
    if (SUCCEEDED(hr)) {
        hr = video->engine->SetAutoPlay(TRUE);
    }
    if (SUCCEEDED(hr)) {
        // A URL without a scheme is a file path to Media Foundation's source resolver.
        BSTR url = SysAllocString(path);
        hr = url ? video->engine->SetSource(url) : E_OUTOFMEMORY;
        SysFreeString(url);
    }
    if (FAILED(hr)) {
        fprintf(stderr, "BALVR desktop: the video player did not start (0x%08lx)\n", hr);
        return 0;
    }

    std::lock_guard<std::mutex> guard(g_videos_lock);
    // 0 means no video.
    if (g_next_id == 0) {
        g_next_id = 1;
    }
    const uint32_t id = g_next_id++;
    g_videos.emplace(id, std::move(video));
    return id;
}

uint32_t video_player_count() {
    std::lock_guard<std::mutex> guard(g_videos_lock);
    return static_cast<uint32_t>(g_videos.size());
}

ID3D11Texture2D* video_player_capture(ID3D11Device* device, uint32_t id, const uint64_t** serial) {
    static const uint64_t NO_PICTURE = 0;
    *serial = &NO_PICTURE;
    std::shared_ptr<Video> video = find_video(id);
    if (!video || !device) {
        return nullptr;
    }
    g_frame_videos.push_back(video);
    *serial = &video->serial;
    std::lock_guard<std::mutex> guard(video->lock);
    LONGLONG pts = 0;
    // S_OK only when the engine has a frame due that was not handed out yet.
    if (video->engine && video->engine->OnVideoStreamTick(&pts) == S_OK) {
        DWORD width = 0;
        DWORD height = 0;
        if (SUCCEEDED(video->engine->GetNativeVideoSize(&width, &height)) && width && height
            && video->surface.ensure_size(device, width, height)) {
            RECT target{ 0, 0, static_cast<LONG>(width), static_cast<LONG>(height) };
            MFARGB black{ 0, 0, 0, 255 };
            if (SUCCEEDED(video->engine->TransferVideoFrame(
                    video->surface.texture.Get(), nullptr, &target, &black
                ))) {
                video->surface.has_frame = true;
                video->serial = next_content_serial();
            }
        }
    }
    return video->surface.ready_texture();
}

void video_player_end_frame() { g_frame_videos.clear(); }

// Stops the video and forgets it. Its texture lives on until a frame capturing it has ended.
extern "C" void balvr_desktop_video_close(uint32_t id) {
    std::shared_ptr<Video> video;
    {
        std::lock_guard<std::mutex> guard(g_videos_lock);
        auto found = g_videos.find(id);
        if (found == g_videos.end()) {
            return;
        }
        video = std::move(found->second);
        g_videos.erase(found);
    }
    std::lock_guard<std::mutex> guard(video->lock);
    video->shutdown_locked();
}

// Playing after the end starts over from the beginning.
extern "C" bool balvr_desktop_video_play(uint32_t id) {
    return with_engine(id, [](IMFMediaEngine* engine) { return engine->Play(); });
}

extern "C" bool balvr_desktop_video_pause(uint32_t id) {
    return with_engine(id, [](IMFMediaEngine* engine) { return engine->Pause(); });
}

// To `seconds` from the start. The engine keeps it inside the file.
extern "C" bool balvr_desktop_video_seek(uint32_t id, double seconds) {
    if (!std::isfinite(seconds)) {
        return false;
    }
    const double target = seconds > 0.0 ? seconds : 0.0;
    return with_engine(id, [target](IMFMediaEngine* engine) {
        return engine->SetCurrentTime(target);
    });
}

// 0..1 of the file's own level.
extern "C" bool balvr_desktop_video_volume(uint32_t id, float volume) {
    if (!std::isfinite(volume)) {
        return false;
    }
    const double level = volume < 0.f ? 0.0 : (volume > 1.f ? 1.0 : static_cast<double>(volume));
    return with_engine(id, [level](IMFMediaEngine* engine) { return engine->SetVolume(level); });
}

// False for a video that is not open.
extern "C" bool balvr_desktop_video_status(uint32_t id, DesktopVideoStatus* out) {
    if (!out) {
        return false;
    }
    std::shared_ptr<Video> video = find_video(id);
    if (!video) {
        return false;
    }
    std::lock_guard<std::mutex> guard(video->lock);
    if (!video->engine) {
        return false;
    }
    IMFMediaEngine* engine = video->engine.Get();
    // NaN while unknown, infinite for an endless stream.
    const double duration = engine->GetDuration();
    const double position = engine->GetCurrentTime();
    out->duration = std::isfinite(duration) && duration > 0.0 ? duration : 0.0;
    out->position = std::isfinite(position) && position > 0.0 ? position : 0.0;
    out->volume = static_cast<float>(engine->GetVolume());
    DWORD width = 0;
    DWORD height = 0;
    if (!video->notify->Loaded() || !engine->HasVideo()
        || FAILED(engine->GetNativeVideoSize(&width, &height))) {
        width = 0;
        height = 0;
    }
    out->width = width;
    out->height = height;
    const bool ended = engine->IsEnded() != FALSE;
    out->ended = ended ? 1 : 0;
    out->playing = !ended && engine->IsPaused() == FALSE ? 1 : 0;
    out->error = video->notify->Error();
    return true;
}
