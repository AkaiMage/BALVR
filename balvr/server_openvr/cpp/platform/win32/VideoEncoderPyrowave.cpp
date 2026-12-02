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
    : m_backend(D3d11Backend{ std::move(d3dRender) })
    , m_role(MainStreamState{})
    , m_width(width)
    , m_height(height)
    , m_refreshRate(Settings_Instance()->m_refreshRate) { }

VideoEncoderPyrowave::VideoEncoderPyrowave(
    std::shared_ptr<balvr::vk::VkContext> vkCtx, int width, int height
)
    : m_backend(VulkanBackend{ std::move(vkCtx) })
    , m_role(MainStreamState{})
    , m_width(width)
    , m_height(height)
    , m_refreshRate(Settings_Instance()->m_refreshRate) { }

VideoEncoderPyrowave::~VideoEncoderPyrowave() { Shutdown(); }

std::shared_ptr<VideoEncoderPyrowave>
VideoEncoderPyrowave::CreateInset(std::shared_ptr<CD3DRender> d3dRender, int size) {
    auto encoder = std::make_shared<VideoEncoderPyrowave>(std::move(d3dRender), size * 2, size);
    encoder->m_role = InsetStreamState{};
    return encoder;
}

std::shared_ptr<VideoEncoderPyrowave>
VideoEncoderPyrowave::CreateInsetVulkan(std::shared_ptr<balvr::vk::VkContext> vkCtx, int size) {
    auto encoder = std::make_shared<VideoEncoderPyrowave>(std::move(vkCtx), size * 2, size);
    encoder->m_role = InsetStreamState{};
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

    const bool isInset = IsInset();
    const bool chroma444
        = isInset || Settings_Instance()->m_pyrowaveChroma == PYROWAVE_CHROMA_SUBSAMPLING_444;
    pyrowave_device pyroDevice = nullptr;

    if (auto* vk = std::get_if<VulkanBackend>(&m_backend)) {
        pyroDevice = vk->vkCtx->CreatePyrowaveDevice();
        if (!pyroDevice) {
            throw MakeException("PyroWave create_device(shared VkDevice) failed");
        }
        m_device = pyroDevice;
        check_pyrowave(
            pyrowave_device_set_queue_type(pyroDevice, VK_QUEUE_COMPUTE_BIT), "set_queue_type"
        );

        pyrowave_encoder_create_info encoderInfo = {};
        encoderInfo.device = pyroDevice;
        encoderInfo.width = m_width;
        encoderInfo.height = m_height;
        encoderInfo.chroma
            = chroma444 ? PYROWAVE_CHROMA_SUBSAMPLING_444 : PYROWAVE_CHROMA_SUBSAMPLING_420;
        pyrowave_encoder encoder = nullptr;
        check_pyrowave(pyrowave_encoder_create(&encoderInfo, &encoder), "encoder_create");
        m_encoder = encoder;

        vk->timeline = vk->vkCtx->CreateTimelineSemaphore(0, false);
        vk->timelineVal = 0;

        if (isInset) {
            vk->insetImg = vk->vkCtx->CreateImage2D(
                static_cast<uint32_t>(m_width),
                static_cast<uint32_t>(m_height),
                VK_FORMAT_R8G8B8A8_UNORM,
                VK_FORMAT_R8G8B8A8_UNORM,
                VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT
            );
            VkCommandPoolCreateInfo cpci{};
            cpci.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
            cpci.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
            cpci.queueFamilyIndex = vk->vkCtx->ComputeQueueFamily();
            if (vk->vkCtx->Fn().createCommandPool(vk->vkCtx->Device(), &cpci, nullptr, &vk->cmdPool)
                != VK_SUCCESS) {
                throw MakeException("PyroWave Vulkan command pool failed");
            }
            VkCommandBufferAllocateInfo cbai{};
            cbai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
            cbai.commandPool = vk->cmdPool;
            cbai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
            cbai.commandBufferCount = 1;
            if (vk->vkCtx->Fn().allocateCommandBuffers(vk->vkCtx->Device(), &cbai, &vk->cmdBuf)
                != VK_SUCCESS) {
                throw MakeException("PyroWave Vulkan command buffer failed");
            }
        }

        if (auto* inset = std::get_if<InsetStreamState>(&m_role)) {
            inset->bitrateBps
                = (uint64_t)Settings_Instance()->m_fovealInsetBitrateMbps * 1'000'000ULL;
            inset->targetBytes = InsetTargetBytes(inset->bitrateBps, m_refreshRate);
        } else {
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
        }

        Info(
            "PyroWave %s ready (shared VkDevice): %dx%d %s, async compute, queue priority %s\n",
            isInset ? "foveal inset encoder" : "encoder",
            m_width,
            m_height,
            chroma444 ? "4:4:4" : "4:2:0",
            vk->vkCtx->ComputeGlobalPriorityName()
        );
        return;
    }

    auto& d3d = std::get<D3d11Backend>(m_backend);
    auto* device = d3d.d3dRender->GetDevice();
    auto* context = d3d.d3dRender->GetContext();

    ComPtr<ID3D11Device5> device5;
    HRESULT hr = device->QueryInterface(IID_PPV_ARGS(&device5));
    if (FAILED(hr)) {
        throw MakeException("PyroWave requires ID3D11Device5 (%ls)", GetErrorStr(hr).c_str());
    }
    hr = context->QueryInterface(IID_PPV_ARGS(&d3d.context4));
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
    check_pyrowave(
        pyrowave_device_set_queue_type(pyroDevice, VK_QUEUE_COMPUTE_BIT), "set_queue_type"
    );

    pyrowave_encoder_create_info encoderInfo = {};
    encoderInfo.device = pyroDevice;
    encoderInfo.width = m_width;
    encoderInfo.height = m_height;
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
    hr = device->CreateTexture2D(&sharedDesc, nullptr, &d3d.sharedTexture);
    if (FAILED(hr)) {
        throw MakeException(
            "PyroWave shared texture creation failed (%ls)", GetErrorStr(hr).c_str()
        );
    }

    ComPtr<IDXGIResource1> sharedResource;
    hr = d3d.sharedTexture.As(&sharedResource);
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
    d3d.image = image;

    hr = device5->CreateFence(0, D3D11_FENCE_FLAG_SHARED, IID_PPV_ARGS(&d3d.fence));
    if (FAILED(hr)) {
        throw MakeException("CreateFence failed (%ls)", GetErrorStr(hr).c_str());
    }
    HANDLE fenceHandle = nullptr;
    hr = d3d.fence->CreateSharedHandle(nullptr, GENERIC_ALL, nullptr, &fenceHandle);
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
    d3d.sync = sync;

    // The client builds the inset's decoder config itself; this config is for the main stream.
    if (auto* inset = std::get_if<InsetStreamState>(&m_role)) {
        inset->bitrateBps = (uint64_t)Settings_Instance()->m_fovealInsetBitrateMbps * 1'000'000ULL;
        inset->targetBytes = InsetTargetBytes(inset->bitrateBps, m_refreshRate);
    } else {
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
        isInset ? "foveal inset encoder" : "encoder",
        m_width,
        m_height,
        chroma444 ? "4:4:4" : "4:2:0",
        priority
    );
}

void VideoEncoderPyrowave::Shutdown() {
    if (auto* vk = std::get_if<VulkanBackend>(&m_backend)) {
        vk->pendingInset.reset();
        if (vk->vkCtx && vk->timeline != VK_NULL_HANDLE && vk->timelineVal > 0) {
            VkSemaphoreWaitInfo wi{
                VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO, nullptr, 0, 1, &vk->timeline, &vk->timelineVal
            };
            vk->vkCtx->Fn().waitSemaphores(vk->vkCtx->Device(), &wi, 2'000'000'000ULL);
        }
    }
    if (m_encoder) {
        pyrowave_encoder_destroy((pyrowave_encoder)m_encoder);
        m_encoder = nullptr;
    }
    if (auto* d3d = std::get_if<D3d11Backend>(&m_backend)) {
        if (d3d->image) {
            pyrowave_image_destroy((pyrowave_image)d3d->image);
            d3d->image = nullptr;
        }
        if (d3d->sync) {
            pyrowave_sync_object_destroy((pyrowave_sync_object)d3d->sync);
            d3d->sync = nullptr;
        }
    }
    if (m_device) {
        pyrowave_device_destroy((pyrowave_device)m_device);
        m_device = nullptr;
    }
    if (auto* vk = std::get_if<VulkanBackend>(&m_backend)) {
        if (vk->vkCtx) {
            vk->vkCtx->DestroyImage(vk->insetImg);
            if (vk->cmdPool != VK_NULL_HANDLE) {
                vk->vkCtx->Fn().destroyCommandPool(vk->vkCtx->Device(), vk->cmdPool, nullptr);
                vk->cmdPool = VK_NULL_HANDLE;
                vk->cmdBuf = VK_NULL_HANDLE;
            }
            if (vk->timeline != VK_NULL_HANDLE) {
                vk->vkCtx->Fn().destroySemaphore(vk->vkCtx->Device(), vk->timeline, nullptr);
                vk->timeline = VK_NULL_HANDLE;
            }
            vk->timelineVal = 0;
            vk->waitedTimelineVal = 0;
        }
    } else if (auto* d3d = std::get_if<D3d11Backend>(&m_backend)) {
        d3d->context4.Reset();
        d3d->fence.Reset();
        d3d->sharedTexture.Reset();
    }
}

void VideoEncoderPyrowave::Transmit(
    ID3D11Texture2D* texture,
    uint64_t presentationTime,
    uint64_t targetTimestampNs,
    bool insertIDR
) {
    (void)presentationTime;
    (void)insertIDR;

    auto* main = std::get_if<MainStreamState>(&m_role);
    if (!m_encoder || !texture || !main || !std::holds_alternative<D3d11Backend>(m_backend)) {
        return;
    }

    auto params = GetDynamicEncoderParams();
    if (params.updated && params.bitrate_bps > 0) {
        main->bitrateBps = params.bitrate_bps;
        if (params.framerate > 1.0f) {
            main->framerate = params.framerate;
        }
    }
    float framerate = main->framerate > 1.0f ? main->framerate : (float)m_refreshRate;
    uint64_t bitrate = main->bitrateBps != 0 ? main->bitrateBps : 30'000'000ULL;
    size_t targetBytes = (size_t)((double)bitrate / (8.0 * (double)framerate));
    if (targetBytes < 64 * 1024) {
        targetBytes = 64 * 1024;
    }
    if (targetBytes > 8 * 1024 * 1024) {
        targetBytes = 8 * 1024 * 1024;
    }
    if (targetBytes != main->loggedTarget) {
        main->loggedTarget = targetBytes;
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

void VideoEncoderPyrowave::TransmitVulkan(
    VkImage srcImage,
    VkSemaphore waitSem,
    uint64_t waitVal,
    uint64_t presentationTime,
    uint64_t targetTimestampNs,
    bool insertIDR
) {
    (void)presentationTime;
    (void)insertIDR;
    auto* main = std::get_if<MainStreamState>(&m_role);
    if (!m_encoder || !std::holds_alternative<VulkanBackend>(m_backend)
        || srcImage == VK_NULL_HANDLE || !main) {
        return;
    }

    auto params = GetDynamicEncoderParams();
    if (params.updated && params.bitrate_bps > 0) {
        main->bitrateBps = params.bitrate_bps;
        if (params.framerate > 1.0f) {
            main->framerate = params.framerate;
        }
    }
    float framerate = main->framerate > 1.0f ? main->framerate : (float)m_refreshRate;
    uint64_t bitrate = main->bitrateBps != 0 ? main->bitrateBps : 30'000'000ULL;
    size_t targetBytes = (size_t)((double)bitrate / (8.0 * (double)framerate));
    targetBytes = (std::clamp)(targetBytes, size_t(64 * 1024), size_t(8 * 1024 * 1024));
    if (targetBytes != main->loggedTarget) {
        main->loggedTarget = targetBytes;
        Info(
            "PyroWave target %zu bytes (%.1f Mbps at %.1f fps)\n",
            targetBytes,
            (double)bitrate / 1e6,
            (double)framerate
        );
    }

    const size_t size = EncodeVulkan(srcImage, waitSem, waitVal, nullptr, targetBytes);
    if (size > 0) {
        VideoSend(targetTimestampNs, m_framed.data(), (int)size, true, true, 0);
    }
}

bool VideoEncoderPyrowave::SubmitInsetVulkan(
    VkImage packedImage,
    VkSemaphore waitSem,
    uint64_t waitVal,
    uint64_t targetTimestampNs,
    const D3D11_BOX boxes[2],
    const uint16_t origins[2][2]
) {
    auto* vk = std::get_if<VulkanBackend>(&m_backend);
    auto* inset = std::get_if<InsetStreamState>(&m_role);
    if (!vk || !inset) {
        return false;
    }
    if (vk->pendingInset) {
        Warn("PyroWave inset: previous in-flight inset was not finished before new submit; discarding.\n");
        vk->pendingInset.reset();
    }
    if (!m_encoder || !vk->vkCtx || packedImage == VK_NULL_HANDLE) {
        return false;
    }

    const uint64_t adaptiveBps = GetFovealInsetBitrateBps();
    if (adaptiveBps != 0 && adaptiveBps != inset->bitrateBps) {
        inset->bitrateBps = adaptiveBps;
        inset->targetBytes = InsetTargetBytes(inset->bitrateBps, m_refreshRate);
    }

    const auto start = std::chrono::steady_clock::now();
    uint64_t relVal = 0;
    if (!SubmitEncodeVulkan(packedImage, waitSem, waitVal, boxes, inset->targetBytes, &relVal)) {
        return false;
    }

    PendingVulkanInset pending{};
    pending.releaseVal = relVal;
    pending.targetBytes = inset->targetBytes;
    pending.targetTimestampNs = targetTimestampNs;
    memcpy(pending.origins, origins, sizeof(pending.origins));
    pending.submitTime = start;
    vk->pendingInset = pending;
    return true;
}

void VideoEncoderPyrowave::FinishInsetVulkan() {
    auto* vk = std::get_if<VulkanBackend>(&m_backend);
    auto* inset = std::get_if<InsetStreamState>(&m_role);
    if (!vk || !inset || !vk->pendingInset) {
        return;
    }
    const PendingVulkanInset pending = *vk->pendingInset;
    vk->pendingInset.reset();

    const size_t size = FinishEncodeVulkan(pending.releaseVal, pending.targetBytes);
    if (size == 0) {
        return;
    }
    const double encodeMs = std::chrono::duration<double, std::milli>(
                                std::chrono::steady_clock::now() - pending.submitTime
                            )
                                .count();

    if (!inset->firstLogged) {
        inset->firstLogged = true;
        Info(
            "Foveal inset (shared VkDevice): S=%d, target %zu bytes (%.0f Mbps at %d Hz), first "
            "rects left (%u, %u) right (%u, %u) eye-local\n",
            m_height,
            inset->targetBytes,
            (double)inset->bitrateBps / 1e6,
            m_refreshRate,
            pending.origins[0][0],
            pending.origins[0][1],
            pending.origins[1][0],
            pending.origins[1][1]
        );
    }

    InsetVideoSend(
        pending.targetTimestampNs,
        m_framed.data(),
        (int)size,
        pending.origins[0][0],
        pending.origins[0][1],
        pending.origins[1][0],
        pending.origins[1][1]
    );
    ReportInset(size, encodeMs);
}

void VideoEncoderPyrowave::TransmitInsetVulkan(
    VkImage packedImage,
    VkSemaphore waitSem,
    uint64_t waitVal,
    uint64_t targetTimestampNs,
    const D3D11_BOX boxes[2],
    const uint16_t origins[2][2]
) {
    if (SubmitInsetVulkan(packedImage, waitSem, waitVal, targetTimestampNs, boxes, origins)) {
        FinishInsetVulkan();
    }
}

void VideoEncoderPyrowave::TransmitInset(
    ID3D11Texture2D* packedTexture,
    uint64_t targetTimestampNs,
    const D3D11_BOX boxes[2],
    const uint16_t origins[2][2]
) {
    auto* inset = std::get_if<InsetStreamState>(&m_role);
    if (!m_encoder || !packedTexture || !inset
        || !std::holds_alternative<D3d11Backend>(m_backend)) {
        return;
    }

    const uint64_t adaptiveBps = GetFovealInsetBitrateBps();
    if (adaptiveBps != 0 && adaptiveBps != inset->bitrateBps) {
        inset->bitrateBps = adaptiveBps;
        inset->targetBytes = InsetTargetBytes(inset->bitrateBps, m_refreshRate);
    }

    const auto start = std::chrono::steady_clock::now();
    const size_t size = Encode(packedTexture, boxes, inset->targetBytes);
    if (size == 0) {
        return;
    }
    const double encodeMs
        = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - start)
              .count();

    if (!inset->firstLogged) {
        inset->firstLogged = true;
        Info(
            "Foveal inset: S=%d, target %zu bytes (%.0f Mbps at %d Hz), first rects left (%u, %u) "
            "right (%u, %u) eye-local, packed left box x %u-%u y %u-%u, right box x %u-%u y "
            "%u-%u\n",
            m_height,
            inset->targetBytes,
            (double)inset->bitrateBps / 1e6,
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
    auto* inset = std::get_if<InsetStreamState>(&m_role);
    if (!inset) {
        return;
    }
    auto& report = inset->report;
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
        inset->targetBytes,
        report.encodeSumMs / report.frames,
        report.encodeMaxMs
    );
    report = InsetReport {};
}

size_t VideoEncoderPyrowave::Encode(
    ID3D11Texture2D* texture, const D3D11_BOX* boxes, size_t targetBytes
) {
    auto& d3d = std::get<D3d11Backend>(m_backend);
    auto* context = d3d.d3dRender->GetContext();
    bool contextHeld = true;
    try {
    if (d3d.fenceState == D3d11FenceState::ArmedNeedsSignal) {
        // The previous encode never queued its release signal. Publish it now,
        // while this thread owns the context, so the wait below cannot hang.
        d3d.context4->Signal(d3d.fence.Get(), d3d.timeline);
        context->Flush();
        d3d.fenceState = D3d11FenceState::Idle;
    }
    if (d3d.timeline > 0) {
        d3d.context4->Wait(d3d.fence.Get(), d3d.timeline);
    }
    if (boxes) {
        // Left square at x 0, right square at x m_width / 2.
        context->CopySubresourceRegion(d3d.sharedTexture.Get(), 0, 0, 0, 0, texture, 0, &boxes[0]);
        context->CopySubresourceRegion(
            d3d.sharedTexture.Get(), 0, (UINT)(m_width / 2), 0, 0, texture, 0, &boxes[1]
        );
    } else {
        context->CopyResource(d3d.sharedTexture.Get(), texture);
    }
    const uint64_t acquireValue = ++d3d.timeline;
    d3d.context4->Signal(d3d.fence.Get(), acquireValue);
    context->Flush();

    pyrowave_image_view view = {};
    check_pyrowave(
        pyrowave_image_get_image_view(
            (pyrowave_image)d3d.image,
            VK_IMAGE_ASPECT_COLOR_BIT,
            VK_IMAGE_USAGE_SAMPLED_BIT,
            &view
        ),
        "get_image_view"
    );

    pyrowave_gpu_external_reference externalRef = {};
    externalRef.image = (pyrowave_image)d3d.image;
    externalRef.queue_family_index = VK_QUEUE_FAMILY_EXTERNAL;

    VkSemaphore semaphore = pyrowave_sync_object_get_semaphore((pyrowave_sync_object)d3d.sync);
    const uint64_t releaseValue = ++d3d.timeline;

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
    d3d.fenceState = D3d11FenceState::ArmedNeedsSignal;
    contextHeld = false;
    ReleaseContext();

    check_pyrowave(
        pyrowave_encoder_encode_gpu_scaled(
            (pyrowave_encoder)m_encoder, &acquire, &release, &scaling, &rateControl
        ),
        "encode_gpu_scaled"
    );
    // The compute queue signals releaseValue when the encode finishes.
    d3d.fenceState = D3d11FenceState::Idle;

    return PacketizeEncoded(targetBytes);
    } catch (const std::exception& e) {
        Error("PyroWave %s failed: %s\n", IsInset() ? "foveal inset encode" : "encode", e.what());
        if (!contextHeld) {
            // The context may belong to the present thread. The next Encode publishes
            // the armed release value before it waits.
            return 0;
        }
        if (d3d.fenceState == D3d11FenceState::ArmedNeedsSignal && d3d.fence && d3d.context4) {
            d3d.context4->Signal(d3d.fence.Get(), d3d.timeline);
            context->Flush();
            d3d.fenceState = D3d11FenceState::Idle;
        }
        ReleaseContext();
        return 0;
    }
}

bool VideoEncoderPyrowave::SubmitEncodeVulkan(
    VkImage srcImage,
    VkSemaphore waitSem,
    uint64_t waitVal,
    const D3D11_BOX* boxes,
    size_t targetBytes,
    uint64_t* outReleaseVal
) {
    try {
        auto& vk = std::get<VulkanBackend>(m_backend);
        const auto& fn = vk.vkCtx->Fn();
        VkImage encodeImg = srcImage;
        VkSemaphore acqSem = waitSem;
        uint64_t acqVal = waitVal;

        if (boxes) {
            // Wait for any prior inset encode on vk.insetImg before overwriting it. Skip the
            // kernel/driver wait when FinishEncodeVulkan already waited past vk.timelineVal.
            if (vk.timelineVal > vk.waitedTimelineVal) {
                VkSemaphoreWaitInfo wi{
                    VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO, nullptr, 0, 1, &vk.timeline, &vk.timelineVal
                };
                if (fn.waitSemaphores(vk.vkCtx->Device(), &wi, 2'000'000'000ULL) == VK_SUCCESS) {
                    vk.waitedTimelineVal = vk.timelineVal;
                }
            }

            fn.resetCommandBuffer(vk.cmdBuf, 0);
            VkCommandBufferBeginInfo bi{
                VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                nullptr,
                VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                nullptr
            };
            fn.beginCommandBuffer(vk.cmdBuf, &bi);

            VkImageMemoryBarrier2 preBarriers[2]{
                {
                    VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                    nullptr,
                    VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                    VK_ACCESS_2_SHADER_SAMPLED_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                    VK_PIPELINE_STAGE_2_TRANSFER_BIT,
                    VK_ACCESS_2_TRANSFER_READ_BIT,
                    VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    VK_QUEUE_FAMILY_IGNORED,
                    VK_QUEUE_FAMILY_IGNORED,
                    srcImage,
                    { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
                },
                {
                    VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                    nullptr,
                    VK_PIPELINE_STAGE_2_TOP_OF_PIPE_BIT,
                    0,
                    VK_PIPELINE_STAGE_2_TRANSFER_BIT,
                    VK_ACCESS_2_TRANSFER_WRITE_BIT,
                    VK_IMAGE_LAYOUT_UNDEFINED,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    VK_QUEUE_FAMILY_IGNORED,
                    VK_QUEUE_FAMILY_IGNORED,
                    vk.insetImg.image,
                    { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
                }
            };
            VkDependencyInfo dep1{
                VK_STRUCTURE_TYPE_DEPENDENCY_INFO, nullptr, 0, 0, nullptr, 0, nullptr, 2, preBarriers
            };
            fn.cmdPipelineBarrier2(vk.cmdBuf, &dep1);

            VkImageCopy regions[2]{};
            for (int eye = 0; eye < 2; ++eye) {
                regions[eye].srcSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 };
                regions[eye].srcOffset = {
                    static_cast<int32_t>(boxes[eye].left),
                    static_cast<int32_t>(boxes[eye].top),
                    0
                };
                regions[eye].dstSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 };
                regions[eye].dstOffset = { eye * (m_width / 2), 0, 0 };
                regions[eye].extent = {
                    static_cast<uint32_t>(m_width / 2),
                    static_cast<uint32_t>(m_height),
                    1
                };
            }
            fn.cmdCopyImage(
                vk.cmdBuf,
                srcImage,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                vk.insetImg.image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                2,
                regions
            );

            VkImageMemoryBarrier2 postBarriers[2]{
                {
                    VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                    nullptr,
                    VK_PIPELINE_STAGE_2_TRANSFER_BIT,
                    VK_ACCESS_2_TRANSFER_READ_BIT,
                    VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                    VK_ACCESS_2_SHADER_SAMPLED_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                    VK_QUEUE_FAMILY_IGNORED,
                    VK_QUEUE_FAMILY_IGNORED,
                    srcImage,
                    { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
                },
                {
                    VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                    nullptr,
                    VK_PIPELINE_STAGE_2_TRANSFER_BIT,
                    VK_ACCESS_2_TRANSFER_WRITE_BIT,
                    VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                    VK_ACCESS_2_SHADER_SAMPLED_READ_BIT,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                    VK_QUEUE_FAMILY_IGNORED,
                    VK_QUEUE_FAMILY_IGNORED,
                    vk.insetImg.image,
                    { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 }
                }
            };
            VkDependencyInfo dep2{
                VK_STRUCTURE_TYPE_DEPENDENCY_INFO, nullptr, 0, 0, nullptr, 0, nullptr, 2, postBarriers
            };
            fn.cmdPipelineBarrier2(vk.cmdBuf, &dep2);
            fn.endCommandBuffer(vk.cmdBuf);

            VkSemaphoreSubmitInfo waitInfo{};
            uint32_t waitCount = 0;
            if (waitSem != VK_NULL_HANDLE) {
                waitInfo.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
                waitInfo.semaphore = waitSem;
                waitInfo.value = waitVal;
                waitInfo.stageMask = VK_PIPELINE_STAGE_2_TRANSFER_BIT;
                waitCount = 1;
            }

            acqSem = vk.timeline;
            acqVal = vk.timelineVal + 1;
            VkSemaphoreSubmitInfo sigInfo{
                VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO,
                nullptr,
                vk.timeline,
                acqVal,
                VK_PIPELINE_STAGE_2_TRANSFER_BIT,
                0
            };
            VkCommandBufferSubmitInfo cbsi{
                VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO, nullptr, vk.cmdBuf, 0
            };
            VkSubmitInfo2 si{};
            si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2;
            si.waitSemaphoreInfoCount = waitCount;
            si.pWaitSemaphoreInfos = waitCount ? &waitInfo : nullptr;
            si.commandBufferInfoCount = 1;
            si.pCommandBufferInfos = &cbsi;
            si.signalSemaphoreInfoCount = 1;
            si.pSignalSemaphoreInfos = &sigInfo;
            // Submit the tiny 0.8 MB inset copy on RenderComputeQueue (Q0, same family as Q1) so
            // it executes strictly before the next frame's RenderFrame can overwrite srcImage,
            // allowing CopyToStaging to pipeline the next frame while VCN & PyroWave Q1 run.
            {
                std::lock_guard<std::mutex> lock(vk.vkCtx->QueueMutex());
                if (fn.queueSubmit2(vk.vkCtx->RenderComputeQueue(), 1, &si, VK_NULL_HANDLE)
                    != VK_SUCCESS) {
                    throw MakeException("PyroWave inset vkQueueSubmit2 failed");
                }
            }
            vk.timelineVal = acqVal;
            encodeImg = vk.insetImg.image;
        }

        const uint64_t relVal = vk.timelineVal + 1;
        pyrowave_gpu_sync_operation acquire{};
        acquire.sync.semaphore = acqSem;
        acquire.sync.value = acqVal;

        pyrowave_gpu_sync_operation release{};
        release.sync.semaphore = vk.timeline;
        release.sync.value = relVal;

        pyrowave_scaled_encode_info scaling{};
        scaling.view.image = encodeImg;
        scaling.view.width = static_cast<uint32_t>(m_width);
        scaling.view.height = static_cast<uint32_t>(m_height);
        scaling.view.image_format = VK_FORMAT_R8G8B8A8_UNORM;
        scaling.view.view_format = VK_FORMAT_R8G8B8A8_UNORM;
        scaling.view.aspect = VK_IMAGE_ASPECT_COLOR_BIT;
        scaling.view.swizzle = VK_COMPONENT_SWIZZLE_IDENTITY;
        scaling.view.layout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        scaling.input_color_space = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
        scaling.output_color_space = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
        scaling.intermediate_plane_format = VK_FORMAT_R8_UNORM;
        scaling.ycbcr_chroma_midpoint = 128.0f / 255.0f;
        scaling.skip_dither = true;

        pyrowave_rate_control rateControl{};
        rateControl.maximum_bitstream_size = targetBytes;

        check_pyrowave(
            pyrowave_encoder_encode_gpu_scaled(
                (pyrowave_encoder)m_encoder, &acquire, &release, &scaling, &rateControl
            ),
            "encode_gpu_scaled"
        );
        vk.timelineVal = relVal;
        *outReleaseVal = relVal;
        return true;
    } catch (const std::exception& e) {
        Error(
            "PyroWave %s (shared Vk) submit failed: %s\n",
            IsInset() ? "foveal inset encode" : "encode",
            e.what()
        );
        return false;
    }
}

size_t VideoEncoderPyrowave::FinishEncodeVulkan(uint64_t releaseVal, size_t targetBytes) {
    try {
        auto& vk = std::get<VulkanBackend>(m_backend);
        const auto& fn = vk.vkCtx->Fn();
        VkSemaphoreWaitInfo wi{
            VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO, nullptr, 0, 1, &vk.timeline, &releaseVal
        };
        if (fn.waitSemaphores(vk.vkCtx->Device(), &wi, 2'000'000'000ULL) == VK_SUCCESS) {
            if (releaseVal > vk.waitedTimelineVal) {
                vk.waitedTimelineVal = releaseVal;
            }
        }
        return PacketizeEncoded(targetBytes);
    } catch (const std::exception& e) {
        Error(
            "PyroWave %s (shared Vk) finish failed: %s\n",
            IsInset() ? "foveal inset encode" : "encode",
            e.what()
        );
        return 0;
    }
}

size_t VideoEncoderPyrowave::EncodeVulkan(
    VkImage srcImage,
    VkSemaphore waitSem,
    uint64_t waitVal,
    const D3D11_BOX* boxes,
    size_t targetBytes
) {
    uint64_t relVal = 0;
    if (!SubmitEncodeVulkan(srcImage, waitSem, waitVal, boxes, targetBytes, &relVal)) {
        return 0;
    }
    return FinishEncodeVulkan(relVal, targetBytes);
}

size_t VideoEncoderPyrowave::PacketizeEncoded(size_t targetBytes) {
    size_t packetCount = 0;
    check_pyrowave(
        pyrowave_encoder_compute_num_packets((pyrowave_encoder)m_encoder, targetBytes, &packetCount),
        "compute_num_packets"
    );
    if (packetCount == 0) {
        Warn("PyroWave produced no packets\n");
        return 0;
    }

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

    const size_t metaBytes = packetCount * sizeof(pyrowave_packet);
    if (m_packetMetaBuf.size() < metaBytes) {
        m_packetMetaBuf.resize(metaBytes);
    }
    auto* packets = reinterpret_cast<pyrowave_packet*>(m_packetMetaBuf.data());
    if (m_bitstream.size() < targetBytes) {
        m_bitstream.resize(targetBytes);
    }
    size_t writtenPackets = 0;
    check_pyrowave(
        pyrowave_encoder_packetize(
            (pyrowave_encoder)m_encoder,
            packets,
            targetBytes,
            &writtenPackets,
            m_bitstream.data(),
            targetBytes
        ),
        "packetize"
    );

    size_t totalFramed = 0;
    for (size_t i = 0; i < writtenPackets; ++i) {
        const auto& packet = packets[i];
        if (packet.offset + packet.size > targetBytes) {
            throw MakeException("PyroWave packet exceeds bitstream buffer");
        }
        totalFramed += sizeof(uint32_t) + packet.size;
    }
    if (m_framed.size() < totalFramed) {
        m_framed.resize(totalFramed);
    }
    uint8_t* dst = m_framed.data();
    for (size_t i = 0; i < writtenPackets; ++i) {
        const auto& packet = packets[i];
        const uint32_t size = (uint32_t)packet.size;
        memcpy(dst, &size, sizeof(size));
        dst += sizeof(size);
        memcpy(dst, m_bitstream.data() + packet.offset, packet.size);
        dst += packet.size;
    }
    return totalFramed;
}
