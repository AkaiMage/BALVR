#include "VideoEncoderPyrowave.h"

#include "balvr_server/Logger.h"
#include "balvr_server/Settings.h"
#include "balvr_server/Utils.h"
#include "balvr_server/bindings.h"

#include <algorithm>
#include <cstring>
#include <dxgi1_2.h>
#include <vector>

#define VK_USE_PLATFORM_WIN32_KHR
#include <vulkan/vulkan.h>
#include <pyrowave/pyrowave.h>

using Microsoft::WRL::ComPtr;

namespace {

void check_pyrowave(pyrowave_result result, const char* what) {
    if (result != PYROWAVE_SUCCESS) {
        throw MakeException("PyroWave %s failed (%d)", what, (int)result);
    }
}

// Bytes per inset picture for `bitrateBps` at `refreshRate`. A small square needs far less than a
// whole frame, so the floor is well below the whole-frame 64 KiB.
size_t InsetTargetBytes(uint64_t bitrateBps, int refreshRate) {
    const double rate = refreshRate > 0 ? (double)refreshRate : 90.0;
    const double bytes = (double)bitrateBps / (8.0 * rate);
    return (size_t)(std::min)((std::max)(bytes, 8.0 * 1024), 8.0 * 1024 * 1024);
}

// BT.709 full-range, matching Granite's SDR scaler (chroma midpoint 128/255).
// The client inverts the same matrix.

} // namespace

VideoEncoderPyrowave::VideoEncoderPyrowave(
    std::shared_ptr<CD3DRender> d3dRender, int width, int height
)
    : m_d3dRender(std::move(d3dRender))
    , m_width(width)
    , m_height(height)
    , m_refreshRate(Settings_Instance()->m_refreshRate) { }

VideoEncoderPyrowave::~VideoEncoderPyrowave() { Shutdown(); }

std::shared_ptr<VideoEncoderPyrowave>
VideoEncoderPyrowave::CreateInset(std::shared_ptr<CD3DRender> d3dRender, int size) {
    auto encoder = std::make_shared<VideoEncoderPyrowave>(std::move(d3dRender), size * 2, size);
    encoder->m_inset = true;
    return encoder;
}

void VideoEncoderPyrowave::Initialize() {
    if (m_width <= 0 || m_height <= 0) {
        throw MakeException("PyroWave resolution %dx%d is not positive", m_width, m_height);
    }
    if ((m_width % 2) != 0 || (m_height % 2) != 0) {
        throw MakeException("PyroWave 4:2:0 resolution %dx%d must be even", m_width, m_height);
    }
    if (Settings_Instance()->m_enableHdr) {
        throw MakeException("PyroWave does not encode HDR frames");
    }

    auto* device = m_d3dRender->GetDevice();
    auto* context = m_d3dRender->GetContext();

    ComPtr<ID3D11Device5> device5;
    HRESULT hr = device->QueryInterface(IID_PPV_ARGS(&device5));
    if (FAILED(hr)) {
        throw MakeException("PyroWave requires ID3D11Device5 (%ls)", GetErrorStr(hr).c_str());
    }
    hr = context->QueryInterface(IID_PPV_ARGS(&m_context4));
    if (FAILED(hr)) {
        throw MakeException("PyroWave requires ID3D11DeviceContext4 (%ls)", GetErrorStr(hr).c_str());
    }

    ComPtr<IDXGIDevice> dxgiDevice;
    hr = device->QueryInterface(IID_PPV_ARGS(&dxgiDevice));
    if (FAILED(hr)) {
        throw MakeException("QueryInterface IDXGIDevice failed (%ls)", GetErrorStr(hr).c_str());
    }
    ComPtr<IDXGIAdapter> adapter;
    hr = dxgiDevice->GetAdapter(&adapter);
    if (FAILED(hr)) {
        throw MakeException("GetAdapter failed (%ls)", GetErrorStr(hr).c_str());
    }
    DXGI_ADAPTER_DESC adapterDesc = {};
    adapter->GetDesc(&adapterDesc);

    pyrowave_device pyroDevice = nullptr;
    const auto* luid = reinterpret_cast<const pyrowave_luid*>(&adapterDesc.AdapterLuid);
    // Realtime asks the wavelet to jump ahead of the game's graphics work. Granite
    // drops to high, then medium, when the driver rejects the priority.
    check_pyrowave(
        pyrowave_create_device_by_compat(
            0,
            0,
            nullptr,
            nullptr,
            luid,
            VK_QUEUE_GLOBAL_PRIORITY_REALTIME,
            &pyroDevice
        ),
        "create_device_by_compat"
    );
    m_device = pyroDevice;
    // The compositor's D3D11 work owns the graphics engine. The wavelet encode runs
    // on async compute so the next frame can composite while this one encodes.
    // A realtime or high request already selects that queue. Set it again so a
    // medium fallback still leaves the graphics engine to the compositor.
    // Granite uses the graphics queue when the device has no compute queue.
    check_pyrowave(
        pyrowave_device_set_queue_type(pyroDevice, VK_QUEUE_COMPUTE_BIT), "set_queue_type"
    );

    pyrowave_encoder_create_info encoderInfo = {};
    encoderInfo.device = pyroDevice;
    encoderInfo.width = m_width;
    encoderInfo.height = m_height;
    // 4:2:0: full-size luma, half-size Cb and Cr. The client's fused RGBA target
    // rejects this mode, so it expands the three planes after the wavelet.
    // The inset exists to carry full chroma, so it ignores the whole-frame chroma setting.
    const bool chroma444 = m_inset
        || Settings_Instance()->m_pyrowaveChroma == PYROWAVE_CHROMA_SUBSAMPLING_444;
    encoderInfo.chroma
        = chroma444 ? PYROWAVE_CHROMA_SUBSAMPLING_444 : PYROWAVE_CHROMA_SUBSAMPLING_420;
    pyrowave_encoder encoder = nullptr;
    check_pyrowave(pyrowave_encoder_create(&encoderInfo, &encoder), "encoder_create");
    m_encoder = encoder;

    D3D11_TEXTURE2D_DESC sharedDesc = {};
    sharedDesc.Width = (UINT)m_width;
    sharedDesc.Height = (UINT)m_height;
    sharedDesc.MipLevels = 1;
    sharedDesc.ArraySize = 1;
    sharedDesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    sharedDesc.SampleDesc.Count = 1;
    sharedDesc.Usage = D3D11_USAGE_DEFAULT;
    sharedDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    sharedDesc.MiscFlags = D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE;
    hr = device->CreateTexture2D(&sharedDesc, nullptr, &m_sharedTexture);
    if (FAILED(hr)) {
        throw MakeException(
            "PyroWave shared texture creation failed (%ls)", GetErrorStr(hr).c_str()
        );
    }

    ComPtr<IDXGIResource1> sharedResource;
    hr = m_sharedTexture.As(&sharedResource);
    if (FAILED(hr)) {
        throw MakeException("IDXGIResource1 failed (%ls)", GetErrorStr(hr).c_str());
    }
    HANDLE textureHandle = nullptr;
    hr = sharedResource->CreateSharedHandle(nullptr, GENERIC_ALL, nullptr, &textureHandle);
    if (FAILED(hr)) {
        throw MakeException("CreateSharedHandle failed (%ls)", GetErrorStr(hr).c_str());
    }

    VkImageCreateInfo imageCreateInfo = { VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO };
    imageCreateInfo.imageType = VK_IMAGE_TYPE_2D;
    imageCreateInfo.format = VK_FORMAT_R8G8B8A8_UNORM;
    imageCreateInfo.extent = { (uint32_t)m_width, (uint32_t)m_height, 1 };
    imageCreateInfo.mipLevels = 1;
    imageCreateInfo.arrayLayers = 1;
    imageCreateInfo.samples = VK_SAMPLE_COUNT_1_BIT;
    imageCreateInfo.tiling = VK_IMAGE_TILING_OPTIMAL;
    imageCreateInfo.usage = VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    imageCreateInfo.sharingMode = VK_SHARING_MODE_EXCLUSIVE;

    pyrowave_image_create_info imageInfo = {};
    imageInfo.device = pyroDevice;
    imageInfo.external_handle = (pyrowave_os_handle)textureHandle;
    imageInfo.handle_type = VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_TEXTURE_BIT;
    imageInfo.image_create_info = &imageCreateInfo;
    pyrowave_image image = nullptr;
    auto imageResult = pyrowave_image_create(&imageInfo, &image);
    // PyroWave takes ownership of and closes imported Win32 NT handles on success.
    if (imageResult != PYROWAVE_SUCCESS) {
        CloseHandle(textureHandle);
    }
    check_pyrowave(imageResult, "image_create");
    m_image = image;

    hr = device5->CreateFence(0, D3D11_FENCE_FLAG_SHARED, IID_PPV_ARGS(&m_fence));
    if (FAILED(hr)) {
        throw MakeException("CreateFence failed (%ls)", GetErrorStr(hr).c_str());
    }
    HANDLE fenceHandle = nullptr;
    hr = m_fence->CreateSharedHandle(nullptr, GENERIC_ALL, nullptr, &fenceHandle);
    if (FAILED(hr)) {
        throw MakeException("Fence CreateSharedHandle failed (%ls)", GetErrorStr(hr).c_str());
    }

    pyrowave_sync_object_create_info syncInfo = {};
    syncInfo.device = pyroDevice;
    syncInfo.external_handle = (pyrowave_os_handle)fenceHandle;
    syncInfo.handle_type = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D11_FENCE_BIT;
    syncInfo.semaphore_type = VK_SEMAPHORE_TYPE_TIMELINE;
    pyrowave_sync_object sync = nullptr;
    auto syncResult = pyrowave_sync_object_create(&syncInfo, &sync);
    if (syncResult != PYROWAVE_SUCCESS) {
        CloseHandle(fenceHandle);
    }
    check_pyrowave(syncResult, "sync_object_create");
    m_sync = sync;

    // The client builds the inset's decoder config itself; this config is for the main stream.
    if (!m_inset) {
        struct PyrowaveStreamConfig {
            char magic[4];
            uint32_t width;
            uint32_t height;
            uint32_t chroma;
        } streamConfig = { { 'P', 'W', 'V', '1' },
                           (uint32_t)m_width,
                           (uint32_t)m_height,
                           (uint32_t)encoderInfo.chroma };
        SetVideoConfigNals(
            reinterpret_cast<const unsigned char*>(&streamConfig),
            (int)sizeof(streamConfig),
            BALVR_CODEC_PYROWAVE
        );
        m_configSent = true;
    } else {
        m_insetBitrateBps = (uint64_t)Settings_Instance()->m_fovealInsetBitrateMbps * 1'000'000ULL;
        m_insetTargetBytes = InsetTargetBytes(m_insetBitrateBps, m_refreshRate);
    }

    const char* priority = "medium";
    switch (pyrowave_device_get_global_priority(pyroDevice)) {
    case VK_QUEUE_GLOBAL_PRIORITY_REALTIME:
        priority = "realtime";
        break;
    case VK_QUEUE_GLOBAL_PRIORITY_HIGH:
        priority = "high";
        break;
    case VK_QUEUE_GLOBAL_PRIORITY_LOW:
        priority = "low";
        break;
    default:
        break;
    }
    Info(
        "PyroWave %s ready: %dx%d %s, async compute, queue priority %s\n",
        m_inset ? "foveal inset encoder" : "encoder",
        m_width,
        m_height,
        chroma444 ? "4:4:4" : "4:2:0",
        priority
    );
}

void VideoEncoderPyrowave::Shutdown() {
    if (m_encoder) {
        pyrowave_encoder_destroy((pyrowave_encoder)m_encoder);
        m_encoder = nullptr;
    }
    if (m_image) {
        pyrowave_image_destroy((pyrowave_image)m_image);
        m_image = nullptr;
    }
    if (m_sync) {
        pyrowave_sync_object_destroy((pyrowave_sync_object)m_sync);
        m_sync = nullptr;
    }
    if (m_device) {
        pyrowave_device_destroy((pyrowave_device)m_device);
        m_device = nullptr;
    }
    m_context4.Reset();
    m_fence.Reset();
    m_sharedTexture.Reset();
}

void VideoEncoderPyrowave::Transmit(
    ID3D11Texture2D* texture,
    uint64_t presentationTime,
    uint64_t targetTimestampNs,
    bool insertIDR
) {
    (void)presentationTime;
    (void)insertIDR;

    if (!m_encoder || !texture || m_inset) {
        return;
    }

    auto params = GetDynamicEncoderParams();
    if (params.updated && params.bitrate_bps > 0) {
        m_bitrateBps = params.bitrate_bps;
        if (params.framerate > 1.0f) {
            m_framerate = params.framerate;
        }
    }
    float framerate = m_framerate > 1.0f ? m_framerate : (float)m_refreshRate;
    uint64_t bitrate = m_bitrateBps != 0 ? m_bitrateBps : 30'000'000ULL;
    size_t targetBytes = (size_t)((double)bitrate / (8.0 * (double)framerate));
    if (targetBytes < 64 * 1024) {
        targetBytes = 64 * 1024;
    }
    if (targetBytes > 8 * 1024 * 1024) {
        targetBytes = 8 * 1024 * 1024;
    }
    if (targetBytes != m_loggedTarget) {
        m_loggedTarget = targetBytes;
        Info(
            "PyroWave target %zu bytes (%.1f Mbps at %.1f fps)\n",
            targetBytes,
            (double)bitrate / 1e6,
            (double)framerate
        );
    }

    const size_t size = Encode(texture, nullptr, targetBytes);
    if (size > 0) {
        VideoSend(targetTimestampNs, m_framed.data(), (int)size, true, true, 0);
    }
}

void VideoEncoderPyrowave::TransmitInset(
    ID3D11Texture2D* packedTexture,
    uint64_t targetTimestampNs,
    const D3D11_BOX boxes[2],
    const uint16_t origins[2][2]
) {
    if (!m_encoder || !packedTexture || !m_inset) {
        return;
    }

    const uint64_t adaptiveBps = GetFovealInsetBitrateBps();
    if (adaptiveBps != 0 && adaptiveBps != m_insetBitrateBps) {
        m_insetBitrateBps = adaptiveBps;
        m_insetTargetBytes = InsetTargetBytes(m_insetBitrateBps, m_refreshRate);
    }

    const auto start = std::chrono::steady_clock::now();
    const size_t size = Encode(packedTexture, boxes, m_insetTargetBytes);
    if (size == 0) {
        return;
    }
    const double encodeMs
        = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - start)
              .count();

    if (!m_insetFirstLogged) {
        m_insetFirstLogged = true;
        Info(
            "Foveal inset: S=%d, target %zu bytes (%.0f Mbps at %d Hz), first rects left (%u, %u) "
            "right (%u, %u) eye-local, packed left box x %u-%u y %u-%u, right box x %u-%u y "
            "%u-%u\n",
            m_height,
            m_insetTargetBytes,
            (double)m_insetBitrateBps / 1e6,
            m_refreshRate,
            origins[0][0],
            origins[0][1],
            origins[1][0],
            origins[1][1],
            boxes[0].left,
            boxes[0].right,
            boxes[0].top,
            boxes[0].bottom,
            boxes[1].left,
            boxes[1].right,
            boxes[1].top,
            boxes[1].bottom
        );
    }

    InsetVideoSend(
        targetTimestampNs,
        m_framed.data(),
        (int)size,
        origins[0][0],
        origins[0][1],
        origins[1][0],
        origins[1][1]
    );
    ReportInset(size, encodeMs);
}

void VideoEncoderPyrowave::ReportInset(size_t bytes, double encodeMs) {
    auto& report = m_insetReport;
    report.frames++;
    report.bytes += bytes;
    report.encodeSumMs += encodeMs;
    report.encodeMaxMs = (std::max)(report.encodeMaxMs, encodeMs);

    const double elapsedS
        = std::chrono::duration<double>(std::chrono::steady_clock::now() - report.start).count();
    if (elapsedS < 5.0) {
        return;
    }
    Info(
        "Foveal inset over %.0f s: %d frames sent, %.0f bytes avg (target %zu), copy+encode "
        "%.2f ms avg (worst %.2f ms)\n",
        elapsedS,
        report.frames,
        (double)report.bytes / report.frames,
        m_insetTargetBytes,
        report.encodeSumMs / report.frames,
        report.encodeMaxMs
    );
    report = InsetReport {};
}

size_t VideoEncoderPyrowave::Encode(
    ID3D11Texture2D* texture, const D3D11_BOX* boxes, size_t targetBytes
) {
    auto* context = m_d3dRender->GetContext();
    bool contextHeld = true;
    try {
    if (m_gpuReleaseArmed) {
        // The previous encode never queued its release signal. Publish it now,
        // while this thread owns the context, so the wait below cannot hang.
        m_context4->Signal(m_fence.Get(), m_timeline);
        context->Flush();
        m_gpuReleaseArmed = false;
    }
    if (m_timeline > 0) {
        m_context4->Wait(m_fence.Get(), m_timeline);
    }
    if (boxes) {
        // Left square at x 0, right square at x m_width / 2.
        context->CopySubresourceRegion(m_sharedTexture.Get(), 0, 0, 0, 0, texture, 0, &boxes[0]);
        context->CopySubresourceRegion(
            m_sharedTexture.Get(), 0, (UINT)(m_width / 2), 0, 0, texture, 0, &boxes[1]
        );
    } else {
        context->CopyResource(m_sharedTexture.Get(), texture);
    }
    const uint64_t acquireValue = ++m_timeline;
    m_context4->Signal(m_fence.Get(), acquireValue);
    context->Flush();

    pyrowave_image_view view = {};
    check_pyrowave(
        pyrowave_image_get_image_view(
            (pyrowave_image)m_image,
            VK_IMAGE_ASPECT_COLOR_BIT,
            VK_IMAGE_USAGE_SAMPLED_BIT,
            &view
        ),
        "get_image_view"
    );

    pyrowave_gpu_external_reference externalRef = {};
    externalRef.image = (pyrowave_image)m_image;
    externalRef.queue_family_index = VK_QUEUE_FAMILY_EXTERNAL;

    VkSemaphore semaphore = pyrowave_sync_object_get_semaphore((pyrowave_sync_object)m_sync);
    const uint64_t releaseValue = ++m_timeline;

    pyrowave_gpu_sync_operation acquire = {};
    acquire.images = &externalRef;
    acquire.num_images = 1;
    acquire.sync.semaphore = semaphore;
    acquire.sync.value = acquireValue;

    pyrowave_gpu_sync_operation release = {};
    release.sync.semaphore = semaphore;
    release.sync.value = releaseValue;

    pyrowave_scaled_encode_info scaling = {};
    scaling.view = view;
    scaling.input_color_space = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
    scaling.output_color_space = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
    scaling.intermediate_plane_format = VK_FORMAT_R8_UNORM;
    scaling.ycbcr_chroma_midpoint = 128.0f / 255.0f;
    // 8-bit dither reads as grain on UI text. The rate-control budget covers the steps.
    scaling.skip_dither = true;

    pyrowave_rate_control rateControl = {};
    rateControl.maximum_bitstream_size = targetBytes;

    // The copy is queued. The compositor can composite the next frame into the
    // source texture while compute encodes this one. Do not touch the context
    // after this point: the present thread may own it. The inset encoder has no
    // release callback, so its caller keeps the context.
    m_gpuReleaseArmed = true;
    contextHeld = false;
    ReleaseContext();

    check_pyrowave(
        pyrowave_encoder_encode_gpu_scaled(
            (pyrowave_encoder)m_encoder, &acquire, &release, &scaling, &rateControl
        ),
        "encode_gpu_scaled"
    );
    // The compute queue signals releaseValue when the encode finishes.
    m_gpuReleaseArmed = false;

    size_t packetCount = 0;
    check_pyrowave(
        pyrowave_encoder_compute_num_packets((pyrowave_encoder)m_encoder, targetBytes, &packetCount),
        "compute_num_packets"
    );
    if (packetCount == 0) {
        Warn("PyroWave produced no packets\n");
        return 0;
    }

    // The rate-control budget is also the packet boundary, so the frame is one
    // packet. Write that packet straight into the send buffer, after the 4-byte
    // size the client uses to split packets.
    if (packetCount == 1) {
        if (m_framed.size() < 4 + targetBytes) {
            m_framed.resize(4 + targetBytes);
        }
        pyrowave_packet packet = {};
        size_t writtenPackets = 0;
        check_pyrowave(
            pyrowave_encoder_packetize(
                (pyrowave_encoder)m_encoder,
                &packet,
                targetBytes,
                &writtenPackets,
                m_framed.data() + 4,
                targetBytes
            ),
            "packetize"
        );
        if (writtenPackets != 1 || packet.offset + packet.size > targetBytes) {
            throw MakeException("PyroWave packet exceeds bitstream buffer");
        }
        if (packet.offset != 0) {
            memmove(m_framed.data() + 4, m_framed.data() + 4 + packet.offset, packet.size);
        }
        uint32_t size = (uint32_t)packet.size;
        memcpy(m_framed.data(), &size, sizeof(size));
        return sizeof(size) + packet.size;
    }

    std::vector<pyrowave_packet> packets(packetCount);
    if (m_bitstream.size() < targetBytes) {
        m_bitstream.resize(targetBytes);
    }
    size_t writtenPackets = 0;
    check_pyrowave(
        pyrowave_encoder_packetize(
            (pyrowave_encoder)m_encoder,
            packets.data(),
            targetBytes,
            &writtenPackets,
            m_bitstream.data(),
            targetBytes
        ),
        "packetize"
    );

    m_framed.clear();
    m_framed.reserve(targetBytes + writtenPackets * 4);
    for (size_t i = 0; i < writtenPackets; ++i) {
        const auto& packet = packets[i];
        if (packet.offset + packet.size > targetBytes) {
            throw MakeException("PyroWave packet exceeds bitstream buffer");
        }
        uint32_t size = (uint32_t)packet.size;
        const auto* sizeBytes = reinterpret_cast<const uint8_t*>(&size);
        m_framed.insert(m_framed.end(), sizeBytes, sizeBytes + sizeof(size));
        m_framed.insert(
            m_framed.end(),
            m_bitstream.begin() + packet.offset,
            m_bitstream.begin() + packet.offset + packet.size
        );
    }
    return m_framed.size();
    } catch (const std::exception& e) {
        Error("PyroWave %s failed: %s\n", m_inset ? "foveal inset encode" : "encode", e.what());
        if (!contextHeld) {
            // The context may belong to the present thread. The next Encode publishes
            // the armed release value before it waits.
            return 0;
        }
        if (m_gpuReleaseArmed && m_fence && m_context4) {
            m_context4->Signal(m_fence.Get(), m_timeline);
            context->Flush();
            m_gpuReleaseArmed = false;
        }
        ReleaseContext();
        return 0;
    }
}
