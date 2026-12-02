#include "CEncoder.h"

#include <algorithm>
#include <cmath>
#include <cstring>
#include <dxgi1_2.h>
#include <vector>

CEncoder::CEncoder()
    : m_bExiting(false) { }

CEncoder::~CEncoder() {
    ShutdownPipeline();
    ShutdownVulkanBridge();
}

void CEncoder::ShutdownPipeline() {
    std::visit(
        [](auto& p) {
            using T = std::decay_t<decltype(p)>;
            if constexpr (std::is_same_v<T, VkPyrowavePipeline>
                          || std::is_same_v<T, VkAmfSinglePipeline>
                          || std::is_same_v<T, D3d11SinglePipeline>) {
                if (p.encoder) {
                    p.encoder->Shutdown();
                }
            } else if constexpr (std::is_same_v<T, VkAmfPerEyePipeline>
                                 || std::is_same_v<T, D3d11AmfPerEyePipeline>) {
                if (p.inset) {
                    p.inset->Shutdown();
                }
                if (p.right) {
                    p.right->Shutdown();
                }
                if (p.left) {
                    p.left->Shutdown();
                }
            }
        },
        m_pipeline
    );
    m_pipeline = std::monostate{};
    m_useVulkanPipeline = false;
}

void CEncoder::InitializeVulkanBridge(std::shared_ptr<CD3DRender> d3dRender) {
    ShutdownVulkanBridge();
    if (!d3dRender || !d3dRender->GetDevice() || !d3dRender->GetContext()) {
        return;
    }
    try {
        auto* device = d3dRender->GetDevice();
        auto* context = d3dRender->GetContext();

        ComPtr<ID3D11Device5> dev5;
        if (FAILED(device->QueryInterface(IID_PPV_ARGS(&dev5)))
            || FAILED(context->QueryInterface(IID_PPV_ARGS(&m_d3dContext4)))) {
            Warn("CEncoder: ID3D11Device5/Context4 unavailable; falling back to D3D11 pipeline.\n");
            return;
        }

        uint64_t luid = 0;
        ComPtr<IDXGIDevice> dxgiDev;
        ComPtr<IDXGIAdapter> adapter;
        DXGI_ADAPTER_DESC adapterDesc{};
        if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(&dxgiDev)))
            && SUCCEEDED(dxgiDev->GetAdapter(&adapter))
            && SUCCEEDED(adapter->GetDesc(&adapterDesc))) {
            std::memcpy(&luid, &adapterDesc.AdapterLuid, sizeof(luid));
        }

        m_vkCtx = std::make_shared<balvr::vk::VkContext>(luid);
        m_vkRenderer = std::make_shared<balvr::vk::VkFrameRenderer>(m_vkCtx);
        if (m_hasCachedViewParams) {
            m_vkRenderer->SetViewParams(
                m_cachedViewProj[0], m_cachedEyeToHead[0], m_cachedViewProj[1], m_cachedEyeToHead[1]
            );
        }

        if (FAILED(dev5->CreateFence(0, D3D11_FENCE_FLAG_SHARED, IID_PPV_ARGS(&m_d3dToVkFence)))) {
            throw MakeException("CreateFence(SHARED) failed");
        }
        HANDLE fenceHandle = nullptr;
        if (FAILED(m_d3dToVkFence->CreateSharedHandle(nullptr, GENERIC_ALL, nullptr, &fenceHandle))) {
            throw MakeException("ID3D11Fence::CreateSharedHandle failed");
        }
        try {
            m_vkSyncTimeline = m_vkCtx->ImportWin32TimelineSemaphore(fenceHandle);
        } catch (...) {
            CloseHandle(fenceHandle);
            throw;
        }
        CloseHandle(fenceHandle);
        m_syncFenceVal = 0;
        m_lastSubmittedRenderVal.store(0, std::memory_order_release);
    } catch (const std::exception& e) {
        Warn("CEncoder: Vulkan pipeline init failed (%s); falling back to D3D11.\n", e.what());
        ShutdownVulkanBridge();
    }
}

void CEncoder::ClearVkImportCache() {
    if (!m_vkCtx) {
        m_vkImportedTextures.clear();
        m_vkImportedFences.clear();
        return;
    }
    const uint64_t lastVal = m_lastSubmittedRenderVal.load(std::memory_order_acquire);
    if (m_vkRenderer && lastVal > 0) {
        m_vkRenderer->WaitTimeline(lastVal);
    }
    for (auto& kv : m_vkImportedTextures) {
        m_vkCtx->DestroyImage(kv.second.resource);
    }
    m_vkImportedTextures.clear();
    for (auto& kv : m_vkImportedFences) {
        if (kv.second != VK_NULL_HANDLE) {
            m_vkCtx->Fn().destroySemaphore(m_vkCtx->Device(), kv.second, nullptr);
        }
    }
    m_vkImportedFences.clear();
}

void CEncoder::ShutdownVulkanBridge() {
    ClearVkImportCache();
    m_externalNtHandles.clear();
    if (m_vkRenderer) {
        m_vkRenderer->Reset();
        m_vkRenderer.reset();
    }
    if (m_vkCtx && m_vkSyncTimeline != VK_NULL_HANDLE) {
        m_vkCtx->Fn().deviceWaitIdle(m_vkCtx->Device());
        m_vkCtx->Fn().destroySemaphore(m_vkCtx->Device(), m_vkSyncTimeline, nullptr);
        m_vkSyncTimeline = VK_NULL_HANDLE;
    }
    m_d3dToVkFence.Reset();
    m_d3dContext4.Reset();
    m_d3dTouchScratch.clear();
    m_vkCtx.reset();
    m_syncFenceVal = 0;
    m_lastSubmittedRenderVal.store(0, std::memory_order_release);
    m_useVulkanPipeline = false;
}

const CEncoder::ImportedVkTexture* CEncoder::ImportD3DTextureToVulkan(ID3D11Texture2D* texture) {
    if (!texture || !m_vkCtx) {
        return nullptr;
    }
    auto it = m_vkImportedTextures.find(texture);
    if (it != m_vkImportedTextures.end()) {
        return &it->second;
    }

    D3D11_TEXTURE2D_DESC desc{};
    texture->GetDesc(&desc);

    HANDLE handle = nullptr;
    bool isNtHandle = false;
    bool closeHandle = false;

    if (auto ntIt = m_externalNtHandles.find(texture); ntIt != m_externalNtHandles.end()) {
        handle = ntIt->second;
        isNtHandle = true;
    } else if (desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_NTHANDLE) {
        ComPtr<IDXGIResource1> res1;
        if (SUCCEEDED(texture->QueryInterface(IID_PPV_ARGS(&res1)))
            && SUCCEEDED(res1->CreateSharedHandle(nullptr, GENERIC_ALL, nullptr, &handle))) {
            isNtHandle = true;
            closeHandle = true;
        }
    } else if (desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED) {
        ComPtr<IDXGIResource> res;
        if (SUCCEEDED(texture->QueryInterface(IID_PPV_ARGS(&res)))
            && SUCCEEDED(res->GetSharedHandle(&handle))) {
            isNtHandle = false;
        }
    }

    if (!handle) {
        Error("CEncoder: texture %p has no Win32 shared handle for Vulkan import\n", texture);
        return nullptr;
    }

    ImportedVkTexture entry{};
    entry.dxgiFormat = desc.Format;
    try {
        entry.resource = m_vkCtx->ImportWin32Image(
            handle,
            isNtHandle,
            desc.Width,
            desc.Height,
            desc.Format,
            VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
            desc.ArraySize,
            desc.MipLevels
        );
    } catch (const std::exception& e) {
        if (closeHandle) {
            CloseHandle(handle);
        }
        Error("CEncoder: Vulkan import of D3D11 texture %p failed: %s\n", texture, e.what());
        return nullptr;
    }
    if (closeHandle) {
        CloseHandle(handle);
    }

    auto inserted = m_vkImportedTextures.emplace(texture, entry);
    return &inserted.first->second;
}

VkSemaphore CEncoder::ImportExternalFenceToVulkan(HANDLE fenceNtHandle) {
    if (!fenceNtHandle || !m_vkCtx) {
        return VK_NULL_HANDLE;
    }
    auto it = m_vkImportedFences.find(fenceNtHandle);
    if (it != m_vkImportedFences.end()) {
        return it->second;
    }
    try {
        VkSemaphore sem = m_vkCtx->ImportWin32TimelineSemaphore(fenceNtHandle);
        m_vkImportedFences.emplace(fenceNtHandle, sem);
        return sem;
    } catch (const std::exception& e) {
        Error("CEncoder: Vulkan import of D3D12 fence %p failed: %s\n", fenceNtHandle, e.what());
        return VK_NULL_HANDLE;
    }
}

void CEncoder::TouchD3DTextureForSync(ID3D11Texture2D* texture, DXGI_FORMAT format) {
    if (!texture || !m_d3dRender || !m_d3dRender->GetDevice() || !m_d3dRender->GetContext()) {
        return;
    }
    auto& scratch = m_d3dTouchScratch[format];
    if (!scratch) {
        D3D11_TEXTURE2D_DESC d{};
        d.Width = 1;
        d.Height = 1;
        d.MipLevels = 1;
        d.ArraySize = 1;
        d.Format = format;
        d.SampleDesc.Count = 1;
        d.Usage = D3D11_USAGE_DEFAULT;
        if (FAILED(m_d3dRender->GetDevice()->CreateTexture2D(&d, nullptr, scratch.GetAddressOf()))) {
            return;
        }
    }
    const D3D11_BOX box{ 0, 0, 0, 1, 1, 1 };
    m_d3dRender->GetContext()->CopySubresourceRegion(scratch.Get(), 0, 0, 0, 0, texture, 0, &box);
}

void CEncoder::Initialize(std::shared_ptr<CD3DRender> d3dRender) {
    m_d3dRender = d3dRender;
    m_FrameRender = std::make_shared<FrameRender>(d3dRender);
    if (m_hasCachedViewParams) {
        m_FrameRender->SetViewParams(
            m_cachedViewProj[0], m_cachedEyeToHead[0], m_cachedViewProj[1], m_cachedEyeToHead[1]
        );
    }
    InitializeVulkanBridge(d3dRender);
    CreateVideoEncoder(d3dRender);
    if (!m_useVulkanPipeline) {
        if (!m_FrameRender->Startup()) {
            throw MakeException("Failed to set up the frame renderer");
        }
    }
}

bool CEncoder::RecreateVideoEncoder(std::shared_ptr<CD3DRender> d3dRender, bool resetFrameRender) {
    if (!m_FrameRender) {
        return false;
    }

    // Do not use m_encodeFinished to probe for idle. It is an auto-reset event that the composite
    // path waits on every frame, so waiting on it here would consume the signal and leave the next
    // composite timing out on every frame.
    //
    // A composite in flight (CopyToStaging) holds m_compositeMutex shared. Taking it exclusively
    // keeps new composites out. The encoder thread holds m_videoEncoderMutex while it transmits,
    // so taking that as well means no frame is inside the old encoder. m_encodeFinished is left
    // alone: it already says whether the encoder context is free, and a frame that is waiting
    // for the new encoder is transmitted by it once the locks are released.
    using namespace std::chrono_literals;
    std::unique_lock<std::shared_timed_mutex> composite(m_compositeMutex, std::defer_lock);
    if (!composite.try_lock_for(1000ms)) {
        Warn("CEncoder: a frame is still being composited after 1s, keeping the current video "
             "encoder\n");
        return false;
    }
    std::unique_lock<std::timed_mutex> lock(m_videoEncoderMutex, std::defer_lock);
    if (!lock.try_lock_for(1000ms)) {
        Warn("CEncoder: a frame is still being encoded after 1s, keeping the current video "
             "encoder\n");
        return false;
    }

    DiscardPendingVkFrame();

    if (resetFrameRender) {
        m_FrameRender->Reset();
        if (m_vkRenderer) {
            m_vkRenderer->Reset();
        }
    }

    ShutdownPipeline();
    m_lastSubmittedRenderVal.store(0, std::memory_order_release);
    if (resetFrameRender) {
        m_lastGameTimestampNs.store(0, std::memory_order_release);
    }
    // VkFrameRenderer::Startup() recreates the render timeline semaphore starting at 0;
    // bump m_pipelineEpoch so Run() discards any stale payload popped before this rebuild,
    // and clear the mailbox without clobbering an active CompositeLease (Compositing).
    {
        std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
        m_pipelineEpoch.fetch_add(1, std::memory_order_acq_rel);
        m_stagedImmediate.reset();
        m_stagedPendingVk.reset();
        if (m_slotState != FrameSlotState::Stopping && m_slotState != FrameSlotState::Compositing) {
            m_slotState = FrameSlotState::Idle;
        }
    }
    m_mailboxCv.notify_all();

    try {
        CreateVideoEncoder(d3dRender);
        if (!m_useVulkanPipeline && !m_FrameRender->Startup()) {
            Error("CEncoder: failed to rebuild the D3D11 frame renderer\n");
            return false;
        }
    } catch (const std::exception& e) {
        // Run() skips frames while there is no encoder.
        Error("CEncoder: failed to recreate the video encoder: %s\n", e.what());
        ShutdownPipeline();
        return false;
    }

    m_scheduler.InsertIDR();
    return true;
}

void CEncoder::CreateVideoEncoder(std::shared_ptr<CD3DRender> d3dRender) {
    m_pipeline = std::monostate{};
    m_useVulkanPipeline = false;

    const bool wantPyrowave = Settings_Instance()->m_codec == BALVR_CODEC_PYROWAVE;
    const bool wantAmfVulkan = m_vkCtx && m_vkRenderer && m_vkCtx->IsAmd()
        && m_vkCtx->HasAmfExtensions() && !Settings_Instance()->m_forceSwEncoding && !wantPyrowave
        && Settings_Instance()->m_codec != BALVR_CODEC_AV1;

    if (m_vkCtx && m_vkRenderer && (wantPyrowave || wantAmfVulkan)) {
        if (m_vkRenderer->Startup(false)) {
            uint32_t encoderWidth = 0, encoderHeight = 0;
            m_vkRenderer->GetEncodingResolution(&encoderWidth, &encoderHeight);

            if (wantPyrowave) {
                try {
                    auto pyro = std::make_shared<VideoEncoderPyrowave>(
                        m_vkCtx, static_cast<int>(encoderWidth), static_cast<int>(encoderHeight)
                    );
                    pyro->SetPicture(EncodedPicture::BothEyes);
                    pyro->Initialize();
                    m_pipeline = VkPyrowavePipeline{ std::move(pyro) };
                    m_useVulkanPipeline = true;
                    Info("Streamer pipeline: Vulkan REALTIME Async Compute + shared-VkDevice PyroWave\n");
                    return;
                } catch (const std::exception& e) {
                    Warn("Shared-VkDevice PyroWave init failed (%s); falling back.\n", e.what());
                }
            }

            if (wantAmfVulkan && encoderWidth >= 2 && encoderWidth % 2 == 0) {
                const uint32_t eyeWidth = encoderWidth / 2;
                try {
                    auto left = std::make_shared<VideoEncoderAMF>(
                        m_vkCtx, static_cast<int>(eyeWidth), static_cast<int>(encoderHeight)
                    );
                    left->Initialize();
                    auto right = std::make_shared<VideoEncoderAMF>(
                        m_vkCtx, static_cast<int>(eyeWidth), static_cast<int>(encoderHeight)
                    );
                    right->SetEyeIndex(1);
                    right->Initialize();

                    auto [inset, insetSize] = CreateInsetEncoder(d3dRender, true);
                    m_pipeline = VkAmfPerEyePipeline{
                        std::move(left), std::move(right), std::move(inset), insetSize
                    };
                    m_useVulkanPipeline = true;
                    Info(
                        "Streamer pipeline: Vulkan REALTIME Async Compute + per-eye AMF Vulkan "
                        "(%ux%u per eye, zero-copy %s)\n",
                        eyeWidth,
                        encoderHeight,
                        Settings_Instance()->m_use10bitEncoder ? "P010" : "NV12"
                    );
                    return;
                } catch (const std::exception& e) {
                    Warn("Per-eye AMF Vulkan init failed (%s). Trying single-frame AMF Vulkan.\n", e.what());
                }
            }

            if (wantAmfVulkan) {
                try {
                    auto amf = std::make_shared<VideoEncoderAMF>(
                        m_vkCtx, static_cast<int>(encoderWidth), static_cast<int>(encoderHeight)
                    );
                    amf->SetPicture(EncodedPicture::BothEyes);
                    amf->Initialize();
                    m_pipeline = VkAmfSinglePipeline{ std::move(amf) };
                    m_useVulkanPipeline = true;
                    Info(
                        "Streamer pipeline: Vulkan REALTIME Async Compute + AMF Vulkan (%ux%u)\n",
                        encoderWidth,
                        encoderHeight
                    );
                    return;
                } catch (const std::exception& e) {
                    Warn("AMF Vulkan init failed (%s); falling back to D3D11.\n", e.what());
                }
            }
        }
    }

    // D3D11 fallback path (NVIDIA NVENC, Intel VPL, AV1, software encoding, or Vulkan unavailable).
    if (!m_FrameRender->Startup()) {
        throw MakeException("Failed to set up the D3D11 frame renderer");
    }
    uint32_t encoderWidth, encoderHeight;
    m_FrameRender->GetEncodingResolution(&encoderWidth, &encoderHeight);

    const bool wantPerEye = !Settings_Instance()->m_forceSwEncoding
        && Settings_Instance()->m_codec != BALVR_CODEC_PYROWAVE
        && encoderWidth >= 2 && encoderWidth % 2 == 0;
    if (wantPerEye) {
        const uint32_t eyeWidth = encoderWidth / 2;
        try {
            auto left = std::make_shared<VideoEncoderAMF>(d3dRender, eyeWidth, encoderHeight);
            left->Initialize();
            auto right = std::make_shared<VideoEncoderAMF>(d3dRender, eyeWidth, encoderHeight);
            right->SetEyeIndex(1);
            right->Initialize();

            D3D11_TEXTURE2D_DESC desc;
            m_FrameRender->GetTexture()->GetDesc(&desc);
            desc.Width = eyeWidth;
            desc.Height = encoderHeight;
            desc.MipLevels = 1;
            desc.ArraySize = 1;
            desc.SampleDesc.Count = 1;
            desc.SampleDesc.Quality = 0;
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            desc.CPUAccessFlags = 0;
            desc.MiscFlags = 0;
            ComPtr<ID3D11Texture2D> eyeTex[2];
            for (int eye = 0; eye < 2; ++eye) {
                HRESULT hr = d3dRender->GetDevice()->CreateTexture2D(
                    &desc, nullptr, eyeTex[eye].ReleaseAndGetAddressOf()
                );
                if (FAILED(hr)) {
                    throw MakeException("Failed to create per-eye texture %d", eye);
                }
            }

            auto [inset, insetSize] = CreateInsetEncoder(d3dRender, false);
            D3d11AmfPerEyePipeline pipe{};
            pipe.left = std::move(left);
            pipe.right = std::move(right);
            pipe.eyeTexture[0] = std::move(eyeTex[0]);
            pipe.eyeTexture[1] = std::move(eyeTex[1]);
            pipe.inset = std::move(inset);
            pipe.insetSize = insetSize;
            m_pipeline = std::move(pipe);
            Info(
                "Per-eye streams: each eye is encoded at %ux%u instead of one %ux%u frame.\n",
                eyeWidth,
                encoderHeight,
                encoderWidth,
                encoderHeight
            );
            return;
        } catch (const std::exception& e) {
            Warn("Per-eye AMF init failed (%s). Using one side-by-side frame.\n", e.what());
        }
    }

    auto enc = CreatePictureEncoder(d3dRender, encoderWidth, encoderHeight, EncodedPicture::BothEyes);
    auto* amfPtr = dynamic_cast<VideoEncoderAMF*>(enc.get());
    m_pipeline = D3d11SinglePipeline{ std::move(enc), amfPtr };
}

std::shared_ptr<VideoEncoder> CreatePictureEncoder(
    std::shared_ptr<CD3DRender> d3dRender, uint32_t width, uint32_t height, EncodedPicture picture
) {
    std::shared_ptr<VideoEncoder> encoder;
    if (Settings_Instance()->m_codec == BALVR_CODEC_PYROWAVE) {
        Info("Using VideoEncoderPyrowave.\n");
        encoder = std::make_shared<VideoEncoderPyrowave>(d3dRender, width, height);
        encoder->SetPicture(picture);
        encoder->Initialize();
        return encoder;
    }

    Exception vplException;
    Exception vceException;
    Exception nvencException;
#ifdef BALVR_GPL
    Exception swException;

    if (Settings_Instance()->m_forceSwEncoding) {
        try {
            Debug("Try to use VideoEncoderSW.\n");
            encoder = std::make_shared<VideoEncoderSW>(d3dRender, width, height);
            encoder->SetPicture(picture);
            encoder->Initialize();
            return encoder;
        } catch (Exception e) {
            swException = e;
        }
    }
#endif

    try {
        Debug("Try to use VideoEncoderAMF.\n");
        encoder = std::make_shared<VideoEncoderAMF>(d3dRender, width, height);
        encoder->SetPicture(picture);
        encoder->Initialize();
        return encoder;
    } catch (Exception e) {
        vceException = e;
    }
    try {
        Debug("Try to use VideoEncoderNVENC.\n");
        encoder = std::make_shared<VideoEncoderNVENC>(d3dRender, width, height);
        encoder->SetPicture(picture);
        encoder->Initialize();
        return encoder;
    } catch (Exception e) {
        nvencException = e;
    }
    try {
        Debug("Try to use VideoEncoderVPL.\n");
        encoder = std::make_shared<VideoEncoderVPL>(d3dRender, width, height);
        encoder->SetPicture(picture);
        encoder->Initialize();
        return encoder;
    } catch (Exception e) {
        vplException = e;
    }
#ifdef BALVR_GPL
    try {
        Debug("Try to use VideoEncoderSW.\n");
        encoder = std::make_shared<VideoEncoderSW>(d3dRender, width, height);
        encoder->SetPicture(picture);
        encoder->Initialize();
        return encoder;
    } catch (Exception e) {
        swException = e;
    }
    throw MakeException(
        "All VideoEncoder are not available. VCE: %s, NVENC: %s, VPL: %s, SW: %s",
        vceException.what(),
        nvencException.what(),
        vplException.what(),
        swException.what()
    );
#else
    throw MakeException(
        "All VideoEncoder are not available. VCE: %s, NVENC: %s, VPL: %s",
        vceException.what(),
        nvencException.what(),
        vplException.what()
    );
#endif
}

void CEncoder::SetViewParams(
    vr::HmdRect2_t projLeft,
    vr::HmdMatrix34_t eyeToHeadLeft,
    vr::HmdRect2_t projRight,
    vr::HmdMatrix34_t eyeToHeadRight
) {
    m_cachedViewProj[0] = projLeft;
    m_cachedViewProj[1] = projRight;
    m_cachedEyeToHead[0] = eyeToHeadLeft;
    m_cachedEyeToHead[1] = eyeToHeadRight;
    m_hasCachedViewParams = true;
    if (m_FrameRender) {
        m_FrameRender->SetViewParams(projLeft, eyeToHeadLeft, projRight, eyeToHeadRight);
    }
    if (m_vkRenderer) {
        m_vkRenderer->SetViewParams(projLeft, eyeToHeadLeft, projRight, eyeToHeadRight);
    }
}

bool CEncoder::CopyToStaging(
    ID3D11Texture2D* pTexture[][2],
    vr::VRTextureBounds_t bounds[][2],
    vr::HmdMatrix34_t poses[],
    int layerCount,
    bool recentering,
    uint64_t presentationTime,
    uint64_t targetTimestampNs,
    const std::string& message,
    const std::string& debugText,
    const FrameQuadOverlay* quads,
    int quadCount,
    const FrameEyeView* eyeViews,
    const uint32_t textureSlices[][2],
    const DirectVulkanSync* directSync
) {
    std::shared_lock<std::shared_timed_mutex> composite(m_compositeMutex);
    // Only defer Vulkan RenderFrame submission when PC VR overlay panels are actually active;
    // otherwise submit directly onto Q0 so doneVal never waits on CEncoder::Run().
    const bool hasPcOverlays = GetVrPcOverlayQuads(targetTimestampNs).count > 0;
    const bool deferVkRender
        = m_useVulkanPipeline && m_vkRenderer && m_vkRenderer->HasBaseVrScene() && hasPcOverlays;
    try {
        if (m_useVulkanPipeline && m_vkRenderer && m_d3dContext4 && m_d3dToVkFence) {
            constexpr size_t kInlineMax = 16;
            std::pair<ID3D11Texture2D*, DXGI_FORMAT> uniqueTexStack[kInlineMax];
            size_t uniqueTexCount = 0;
            std::vector<std::pair<ID3D11Texture2D*, DXGI_FORMAT>> uniqueTexHeap;
            auto rememberInputTex = [&](ID3D11Texture2D* tex, DXGI_FORMAT fmt) {
                for (size_t i = 0; i < uniqueTexCount; ++i) {
                    if (uniqueTexStack[i].first == tex) {
                        return;
                    }
                }
                for (const auto& kv : uniqueTexHeap) {
                    if (kv.first == tex) {
                        return;
                    }
                }
                if (uniqueTexCount < kInlineMax) {
                    uniqueTexStack[uniqueTexCount++] = { tex, fmt };
                } else {
                    uniqueTexHeap.emplace_back(tex, fmt);
                }
            };
            balvr::vk::VkStereoLayer vkLayerStack[8]{};
            uint32_t vkLayerCount = 0;
            std::vector<balvr::vk::VkStereoLayer> vkLayerHeap;
            const bool useLayerHeap = layerCount > 8;
            if (useLayerHeap) {
                vkLayerHeap.reserve(layerCount);
            }
            for (int i = 0; i < layerCount; ++i) {
                if (!pTexture[i][0] || !pTexture[i][1]) {
                    continue;
                }
                const auto* leftImp = ImportD3DTextureToVulkan(pTexture[i][0]);
                const auto* rightImp = ImportD3DTextureToVulkan(pTexture[i][1]);
                if (!leftImp || !rightImp) {
                    return false;
                }
                rememberInputTex(pTexture[i][0], leftImp->dxgiFormat);
                rememberInputTex(pTexture[i][1], rightImp->dxgiFormat);
                const uint32_t leftSlice = textureSlices ? textureSlices[i][0] : 0u;
                const uint32_t rightSlice = textureSlices ? textureSlices[i][1] : 0u;
                balvr::vk::VkStereoLayer layer{};
                layer.leftView = leftImp->resource.SliceView(leftSlice);
                layer.rightView = rightImp->resource.SliceView(rightSlice);
                layer.leftImage = leftImp->resource.image;
                layer.rightImage = rightImp->resource.image;
                layer.leftWidth = leftImp->resource.width;
                layer.leftHeight = leftImp->resource.height;
                layer.rightWidth = rightImp->resource.width;
                layer.rightHeight = rightImp->resource.height;
                layer.bounds[0] = bounds[i][0];
                layer.bounds[1] = bounds[i][1];
                layer.pose = poses[i];
                layer.inputColorAdjust = balvr::vk::VkFrameRenderer::InputColorAdjust(
                    leftImp->dxgiFormat, m_vkRenderer->IsHdr()
                );
                if (useLayerHeap) {
                    vkLayerHeap.push_back(layer);
                } else {
                    vkLayerStack[vkLayerCount++] = layer;
                }
            }

            constexpr int kQuadInline = 8;
            balvr::vk::VkQuadLayer vkQuadStack[kQuadInline]{};
            std::vector<balvr::vk::VkQuadLayer> vkQuadHeap;
            uint32_t vkQuadCount = 0;
            const bool useQuadHeap = quads && quadCount > kQuadInline;
            balvr::vk::VkEyeView vkEyes[2]{};
            if (quads && quadCount > 0 && eyeViews) {
                for (int e = 0; e < 2; ++e) {
                    std::memcpy(vkEyes[e].position, eyeViews[e].position, sizeof(vkEyes[e].position));
                    std::memcpy(vkEyes[e].orientation, eyeViews[e].orientation, sizeof(vkEyes[e].orientation));
                    std::memcpy(vkEyes[e].fov, eyeViews[e].fov, sizeof(vkEyes[e].fov));
                }
                if (useQuadHeap) {
                    vkQuadHeap.reserve(quadCount);
                }
                for (int q = 0; q < quadCount; ++q) {
                    const auto* qImp = ImportD3DTextureToVulkan(quads[q].texture);
                    if (!qImp) {
                        continue;
                    }
                    rememberInputTex(quads[q].texture, qImp->dxgiFormat);
                    balvr::vk::VkQuadLayer ql{};
                    ql.view = qImp->resource.sampleView;
                    ql.image = qImp->resource.image;
                    ql.bounds = quads[q].bounds;
                    std::memcpy(ql.position, quads[q].position, sizeof(ql.position));
                    std::memcpy(ql.orientation, quads[q].orientation, sizeof(ql.orientation));
                    std::memcpy(ql.size, quads[q].size, sizeof(ql.size));
                    ql.eyeVisibility = quads[q].eyeVisibility;
                    ql.blendAlpha = quads[q].blendAlpha;
                    ql.premultipliedAlpha = quads[q].premultipliedAlpha;
                    ql.inputColorAdjust = balvr::vk::VkFrameRenderer::InputColorAdjust(
                        qImp->dxgiFormat, m_vkRenderer->IsHdr()
                    );
                    if (useQuadHeap) {
                        vkQuadHeap.push_back(ql);
                    } else {
                        vkQuadStack[vkQuadCount++] = ql;
                    }
                }
            }

            const balvr::vk::VkStereoLayer* layerPtr = useLayerHeap ? vkLayerHeap.data() : vkLayerStack;
            const uint32_t layerTotal = useLayerHeap ? static_cast<uint32_t>(vkLayerHeap.size()) : vkLayerCount;
            const uint32_t quadTotal = useQuadHeap ? static_cast<uint32_t>(vkQuadHeap.size()) : vkQuadCount;
            const balvr::vk::VkQuadLayer* quadPtr = quadTotal ? (useQuadHeap ? vkQuadHeap.data() : vkQuadStack) : nullptr;

            if (directSync) {
                // Direct zero-bridge Vulkan sync: bypass D3D11 TouchD3DTextureForSync,
                // m_d3dToVkFence Signal/Wait, and D3D11 Flushes completely via hardware-async
                // imported Vulkan timeline semaphores (D3D11.4 / D3D12 shared fences).
                constexpr uint32_t kSyncInline = 16;
                balvr::vk::VkSemaphoreWait waitStack[kSyncInline]{};
                balvr::vk::VkSemaphoreSignal sigStack[kSyncInline]{};
                std::vector<balvr::vk::VkSemaphoreWait> waitHeap;
                std::vector<balvr::vk::VkSemaphoreSignal> sigHeap;
                uint32_t waitCount = 0;
                uint32_t sigCount = 0;
                const bool useFenceHeap = directSync->fenceCount > kSyncInline;
                if (useFenceHeap) {
                    waitHeap.reserve(directSync->fenceCount);
                    sigHeap.reserve(directSync->fenceCount);
                }
                for (uint32_t i = 0; i < directSync->fenceCount; ++i) {
                    const auto& f = directSync->fences[i];
                    VkSemaphore sem = ImportExternalFenceToVulkan(f.fenceNtHandle);
                    if (sem == VK_NULL_HANDLE) {
                        return false;
                    }
                    if (f.waitValue > 0) {
                        if (useFenceHeap) {
                            waitHeap.push_back({ sem, f.waitValue });
                        } else {
                            waitStack[waitCount++] = { sem, f.waitValue };
                        }
                    }
                    if (f.signalValue > 0) {
                        if (useFenceHeap) {
                            sigHeap.push_back({ sem, f.signalValue });
                        } else {
                            sigStack[sigCount++] = { sem, f.signalValue };
                        }
                    }
                }
                if (useFenceHeap) {
                    waitCount = static_cast<uint32_t>(waitHeap.size());
                    sigCount = static_cast<uint32_t>(sigHeap.size());
                }

                const balvr::vk::VkSemaphoreWait* waitPtr
                    = waitCount ? (useFenceHeap ? waitHeap.data() : waitStack) : nullptr;
                const balvr::vk::VkSemaphoreSignal* sigPtr
                    = sigCount ? (useFenceHeap ? sigHeap.data() : sigStack) : nullptr;
                if (deferVkRender) {
                    PendingVkFrame pending{};
                    pending.queuedAt = std::chrono::steady_clock::now();
                    pending.presentationTime = presentationTime;
                    pending.targetTimestampNs = targetTimestampNs;
                    pending.layers.assign(layerPtr, layerPtr + layerTotal);
                    pending.quads.assign(quadPtr, quadPtr + quadTotal);
                    pending.hasEyeViews = quadTotal > 0;
                    if (quadTotal > 0) {
                        std::memcpy(pending.eyeViews, vkEyes, sizeof(vkEyes));
                    }
                    pending.waits.assign(waitPtr, waitPtr + waitCount);
                    pending.signals.assign(sigPtr, sigPtr + sigCount);

                    std::vector<balvr::vk::VkSemaphoreSignal> orphanedSignals;
                    {
                        std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
                        if (m_stagedPendingVk) {
                            orphanedSignals = std::move(m_stagedPendingVk->signals);
                        }
                        m_stagedImmediate.reset();
                        m_stagedPendingVk = std::move(pending);
                    }
                    if (!orphanedSignals.empty()) {
                        SignalPendingSemaphores(orphanedSignals);
                    }
                    return true;
                }

                const uint64_t renderVal = m_vkRenderer->RenderFrame(
                    layerPtr,
                    layerTotal,
                    targetTimestampNs,
                    quadPtr,
                    quadTotal,
                    quadTotal ? vkEyes : nullptr,
                    waitPtr,
                    waitCount,
                    sigPtr,
                    sigCount
                );
                if (renderVal == 0) {
                    return false;
                }
                m_lastSubmittedRenderVal.store(renderVal, std::memory_order_release);
                {
                    std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
                    m_stagedPendingVk.reset();
                    m_stagedImmediate = FramePayload{
                        presentationTime,
                        targetTimestampNs,
                        renderVal,
                        m_pipelineEpoch.load(std::memory_order_acquire)
                    };
                }
                m_lastGameTimestampNs.store(targetTimestampNs, std::memory_order_release);
                return true;
            }

            // Touch each imported D3D11 texture with a 1x1 copy before Signal and after Wait so
            // WDDM explicitly binds the resource's IDXGIKeyedMutex acquire/release fences around
            // the Vulkan timeline fence even on zero-copy direct-imported swapchain arrays.
            auto touchAllInputs = [&]() {
                for (size_t i = 0; i < uniqueTexCount; ++i) {
                    TouchD3DTextureForSync(uniqueTexStack[i].first, uniqueTexStack[i].second);
                }
                for (const auto& kv : uniqueTexHeap) {
                    TouchD3DTextureForSync(kv.first, kv.second);
                }
            };
            touchAllInputs();
            const uint64_t waitVal = ++m_syncFenceVal;
            const uint64_t doneVal = ++m_syncFenceVal;
            m_d3dContext4->Signal(m_d3dToVkFence.Get(), waitVal);
            m_d3dContext4->Flush();

            balvr::vk::VkSemaphoreWait waitInfo{ m_vkSyncTimeline, waitVal };
            balvr::vk::VkSemaphoreSignal sigInfo{ m_vkSyncTimeline, doneVal };
            if (deferVkRender) {
                // Queue the GPU-side D3D11 wait on doneVal before ReleaseSync so WDDM protects
                // the eye textures, but defer submitting RenderFrame onto Vulkan Q0 until
                // CEncoder::Run() observes waitVal signaled. This keeps Q0 completely free for
                // 60-90 Hz PC overlay re-compositing while a GPU-bound game renders (e.g. 20 FPS
                // VRChat taking 45 ms on the 3D queue).
                m_d3dContext4->Wait(m_d3dToVkFence.Get(), doneVal);
                touchAllInputs();
                PendingVkFrame pending{};
                pending.queuedAt = std::chrono::steady_clock::now();
                pending.presentationTime = presentationTime;
                pending.targetTimestampNs = targetTimestampNs;
                pending.layers.assign(layerPtr, layerPtr + layerTotal);
                pending.quads.assign(quadPtr, quadPtr + quadTotal);
                pending.hasEyeViews = quadTotal > 0;
                if (quadTotal > 0) {
                    std::memcpy(pending.eyeViews, vkEyes, sizeof(vkEyes));
                }
                pending.waits.assign(1, waitInfo);
                pending.signals.assign(1, sigInfo);

                std::vector<balvr::vk::VkSemaphoreSignal> orphanedSignals;
                {
                    std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
                    if (m_stagedPendingVk) {
                        orphanedSignals = std::move(m_stagedPendingVk->signals);
                    }
                    m_stagedImmediate.reset();
                    m_stagedPendingVk = std::move(pending);
                }
                if (!orphanedSignals.empty()) {
                    SignalPendingSemaphores(orphanedSignals);
                }
                return true;
            }

            const uint64_t renderVal = m_vkRenderer->RenderFrame(
                layerPtr,
                layerTotal,
                targetTimestampNs,
                quadPtr,
                quadTotal,
                quadTotal ? vkEyes : nullptr,
                &waitInfo,
                1,
                &sigInfo,
                1
            );
            if (renderVal == 0) {
                // Ensure D3D11 does not hang waiting on doneVal if RenderFrame failed to submit.
                m_d3dContext4->Signal(m_d3dToVkFence.Get(), doneVal);
                return false;
            }
            m_d3dContext4->Wait(m_d3dToVkFence.Get(), doneVal);
            touchAllInputs();
            m_lastSubmittedRenderVal.store(renderVal, std::memory_order_release);
            {
                std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
                m_stagedPendingVk.reset();
                m_stagedImmediate = FramePayload{
                    presentationTime,
                    targetTimestampNs,
                    renderVal,
                    m_pipelineEpoch.load(std::memory_order_acquire)
                };
            }
            m_lastGameTimestampNs.store(targetTimestampNs, std::memory_order_release);
            return true;
        }

        const bool ok = m_FrameRender->Startup() && m_FrameRender->RenderFrame(
            pTexture,
            bounds,
            poses,
            layerCount,
            recentering,
            targetTimestampNs,
            message,
            debugText,
            quads,
            quadCount,
            eyeViews
        );
        if (ok) {
            std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
            m_stagedPendingVk.reset();
            m_stagedImmediate = FramePayload{
                presentationTime,
                targetTimestampNs,
                0,
                m_pipelineEpoch.load(std::memory_order_acquire)
            };
            m_lastGameTimestampNs.store(targetTimestampNs, std::memory_order_release);
        }
        return ok;
    } catch (const std::exception& e) {
        Error("CEncoder: failed to render frame: %s\n", e.what());
        return false;
    }
}

void CEncoder::Run() {
    Debug("CEncoder: Start thread. Id=%d\n", GetCurrentThreadId());
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_MOST_URGENT);

    auto lastEncodeStart = std::chrono::steady_clock::now();
    bool prevWasSynthetic = false;
    while (!m_bExiting) {
        const uint64_t lastGameTs = m_lastGameTimestampNs.load(std::memory_order_acquire);
        const bool canRecompositePcPanels = m_useVulkanPipeline && m_vkRenderer
            && m_vkRenderer->HasBaseVrScene() && lastGameTs > 0
            && GetVrPcOverlayQuads(lastGameTs).count > 0;

        enum class WakeKind { None, RealImmediate, RealPendingVk, SyntheticRecomposite, Exit };
        WakeKind wake = WakeKind::None;
        FramePayload payload{};

        {
            std::unique_lock<std::mutex> mbLock(m_mailboxMutex);
            if (m_slotState == FrameSlotState::Stopping || m_bExiting) {
                wake = WakeKind::Exit;
            } else if (m_slotState == FrameSlotState::ReadyImmediate) {
                if (m_stagedImmediate) {
                    payload = *m_stagedImmediate;
                    m_stagedImmediate.reset();
                }
                m_slotState = FrameSlotState::EncodingReal;
                wake = WakeKind::RealImmediate;
            } else if (m_slotState == FrameSlotState::PendingVkFence) {
                wake = WakeKind::RealPendingVk;
            } else if (canRecompositePcPanels) {
                const float hz
                    = std::max(30.0f, static_cast<float>(Settings_Instance()->m_refreshRate));
                const double frameMs = 1000.0 / hz;
                // After a real game frame, wait 1.5x the display interval (~16.7 ms at 90 Hz) so we
                // NEVER collide with a normal 90 Hz game; once in synthetic fill mode (e.g. 26-45
                // FPS VRChat), pace at 1.0x frameMs from the previous encode start.
                const double targetGapMs = prevWasSynthetic ? frameMs : (frameMs * 1.5);
                const double elapsedMs = std::chrono::duration<double, std::milli>(
                    std::chrono::steady_clock::now() - lastEncodeStart
                ).count();
                const uint32_t waitMs = elapsedMs >= targetGapMs
                    ? 1u
                    : static_cast<uint32_t>(std::ceil(targetGapMs - elapsedMs));
                const bool signaled = m_mailboxCv.wait_for(
                    mbLock,
                    std::chrono::milliseconds(waitMs),
                    [this]() {
                        return m_slotState == FrameSlotState::ReadyImmediate
                            || m_slotState == FrameSlotState::PendingVkFence
                            || m_slotState == FrameSlotState::Stopping || m_bExiting;
                    }
                );
                if (m_slotState == FrameSlotState::Stopping || m_bExiting) {
                    wake = WakeKind::Exit;
                } else if (signaled && m_slotState == FrameSlotState::ReadyImmediate) {
                    if (m_stagedImmediate) {
                        payload = *m_stagedImmediate;
                        m_stagedImmediate.reset();
                    }
                    m_slotState = FrameSlotState::EncodingReal;
                    wake = WakeKind::RealImmediate;
                } else if (signaled && m_slotState == FrameSlotState::PendingVkFence) {
                    wake = WakeKind::RealPendingVk;
                } else {
                    wake = WakeKind::SyntheticRecomposite;
                }
            } else {
                m_mailboxCv.wait(mbLock, [this]() {
                    return m_slotState == FrameSlotState::ReadyImmediate
                        || m_slotState == FrameSlotState::PendingVkFence
                        || m_slotState == FrameSlotState::Stopping || m_bExiting;
                });
                if (m_slotState == FrameSlotState::Stopping || m_bExiting) {
                    wake = WakeKind::Exit;
                } else if (m_slotState == FrameSlotState::ReadyImmediate) {
                    if (m_stagedImmediate) {
                        payload = *m_stagedImmediate;
                        m_stagedImmediate.reset();
                    }
                    m_slotState = FrameSlotState::EncodingReal;
                    wake = WakeKind::RealImmediate;
                } else if (m_slotState == FrameSlotState::PendingVkFence) {
                    wake = WakeKind::RealPendingVk;
                }
            }
        }

        if (wake == WakeKind::Exit) {
            break;
        }

        bool isSyntheticRecomposite = false;
        bool shouldReleaseSlot = (wake == WakeKind::RealImmediate);

        if (wake == WakeKind::RealPendingVk) {
            // A real game frame is waiting on the game's 3D GPU render fence.
            // Wait up to the remaining display frame budget:
            // - At 90 FPS: the fence signals quickly -> render & encode the real frame immediately.
            // - In GPU-bound 20 FPS VRChat: the fence times out -> leave it pending and run
            //   RecompositePcOverlayFrame on the unblocked Q0 at full 60-90 Hz!
            uint64_t waitNs = 16'000'000ULL;
            if (canRecompositePcPanels) {
                const float hz
                    = std::max(30.0f, static_cast<float>(Settings_Instance()->m_refreshRate));
                const double frameMs = 1000.0 / hz;
                const double targetGapMs = prevWasSynthetic ? frameMs : (frameMs * 1.5);
                const double elapsedMs = std::chrono::duration<double, std::milli>(
                    std::chrono::steady_clock::now() - lastEncodeStart
                ).count();
                const double remMs = std::max(0.5, targetGapMs - elapsedMs);
                waitNs = static_cast<uint64_t>(remMs * 1'000'000.0);
            }
            if (PollPendingVkFrame(waitNs)) {
                // Fence signaled (or 120 ms deadline reached): consume below under m_videoEncoderMutex.
            } else if (m_bExiting) {
                break;
            } else if (canRecompositePcPanels) {
                wake = WakeKind::SyntheticRecomposite;
            } else {
                continue;
            }
        }

        if (m_bExiting) {
            if (shouldReleaseSlot) {
                ReleaseFrameSlot();
            }
            break;
        }

        std::lock_guard<std::timed_mutex> lock(m_videoEncoderMutex);

        if (wake == WakeKind::RealImmediate
            && payload.pipelineEpoch != m_pipelineEpoch.load(std::memory_order_acquire)) {
            // RecreateVideoEncoder() rebuilt the pipeline (and its Vulkan timeline semaphore)
            // while we were waiting on m_videoEncoderMutex, and already reset m_slotState.
            // Never submit a stale renderTimelineVal onto Q0 or release a newer lease's slot.
            continue;
        }

        if (wake == WakeKind::RealPendingVk) {
            std::shared_lock<std::shared_timed_mutex> compLock(m_compositeMutex);
            std::optional<PendingVkFrame> pending;
            {
                std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
                if (m_slotState != FrameSlotState::PendingVkFence || !m_stagedPendingVk) {
                    continue;
                }
                pending = std::move(m_stagedPendingVk);
                m_stagedPendingVk.reset();
                m_slotState = FrameSlotState::EncodingReal;
            }
            shouldReleaseSlot = true;

            const uint64_t renderVal = m_vkRenderer ? m_vkRenderer->RenderFrame(
                pending->layers.empty() ? nullptr : pending->layers.data(),
                static_cast<uint32_t>(pending->layers.size()),
                pending->targetTimestampNs,
                pending->quads.empty() ? nullptr : pending->quads.data(),
                static_cast<uint32_t>(pending->quads.size()),
                pending->hasEyeViews ? pending->eyeViews : nullptr,
                pending->waits.empty() ? nullptr : pending->waits.data(),
                static_cast<uint32_t>(pending->waits.size()),
                pending->signals.empty() ? nullptr : pending->signals.data(),
                static_cast<uint32_t>(pending->signals.size())
            ) : 0;
            if (renderVal == 0) {
                SignalPendingSemaphores(pending->signals);
                ReleaseFrameSlot();
                continue;
            }
            m_lastSubmittedRenderVal.store(renderVal, std::memory_order_release);
            payload = FramePayload{ pending->presentationTime, pending->targetTimestampNs, renderVal };
            m_lastGameTimestampNs.store(pending->targetTimestampNs, std::memory_order_release);
        } else if (wake == WakeKind::SyntheticRecomposite) {
            isSyntheticRecomposite = true;
            // Take exclusive try_lock on m_compositeMutex so we never overlap CopyToStaging.
            std::unique_lock<std::shared_timed_mutex> compLock(m_compositeMutex, std::try_to_lock);
            const uint64_t gameTs = m_lastGameTimestampNs.load(std::memory_order_acquire);
            if (!compLock.owns_lock() || !m_vkRenderer || !m_vkRenderer->HasBaseVrScene()
                || gameTs == 0) {
                lastEncodeStart = std::chrono::steady_clock::now();
                continue;
            }

            // Only run synthetic recomposite when the slot is Idle (claim it as EncodingReal so
            // CopyToStaging cannot collide with OutputImage) or PendingVkFence (slot is already
            // held by the deferred frame, so keep it in PendingVkFence and do NOT release it).
            {
                std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
                if (m_slotState == FrameSlotState::Idle) {
                    m_slotState = FrameSlotState::EncodingReal;
                    shouldReleaseSlot = true;
                } else if (m_slotState == FrameSlotState::PendingVkFence) {
                    shouldReleaseSlot = false;
                } else {
                    lastEncodeStart = std::chrono::steady_clock::now();
                    continue;
                }
            }

            const uint64_t recompTs = std::max(m_lastEncodedTimestampNs, gameTs) + 1000ULL;
            if (!CloneHeadPoseForRecomposite(gameTs, recompTs)) {
                if (shouldReleaseSlot) {
                    ReleaseFrameSlot();
                }
                lastEncodeStart = std::chrono::steady_clock::now();
                continue;
            }
            const uint64_t renderVal = m_vkRenderer->RecompositePcOverlayFrame(recompTs);
            if (renderVal == 0) {
                if (shouldReleaseSlot) {
                    ReleaseFrameSlot();
                }
                lastEncodeStart = std::chrono::steady_clock::now();
                continue;
            }
            m_lastSubmittedRenderVal.store(renderVal, std::memory_order_release);
            payload = FramePayload{ 0, recompTs, renderVal };
        } else if (wake != WakeKind::RealImmediate) {
            continue;
        }

        lastEncodeStart = std::chrono::steady_clock::now();
        prevWasSynthetic = isSyntheticRecomposite;
        m_lastEncodedTimestampNs = payload.targetTimestampNs;

        const bool hasPipeline = !std::holds_alternative<std::monostate>(m_pipeline);
        const bool hasFrame = hasPipeline
            && (m_useVulkanPipeline
                    ? (m_vkRenderer && payload.renderTimelineVal > 0)
                    : (m_FrameRender && m_FrameRender->GetTexture()));

        bool released = false;
        auto releaseOnce = [&]() {
            if (!released) {
                released = true;
                if (shouldReleaseSlot) {
                    ReleaseFrameSlot();
                }
            }
        };

        if (hasFrame) {
            const bool insertIdr = m_scheduler.CheckIDRInsertion();
            // Run is the start function of a bare std::thread: an exception escaping it is
            // std::terminate, which takes vrserver with it. Encoders throw on routine failures
            // (surface allocation, reconfigure), so log, request an IDR and keep going.
            try {
                float frameShifts[2][2]{};
                const bool gotShifts = m_useVulkanPipeline
                    ? m_vkRenderer->GetFoveationCenterShifts(payload.targetTimestampNs, frameShifts)
                    : m_FrameRender->GetFoveationCenterShifts(payload.targetTimestampNs, frameShifts);

                std::visit(
                    [&](auto& p) {
                        using T = std::decay_t<decltype(p)>;
                        if constexpr (std::is_same_v<T, VkAmfPerEyePipeline>) {
                            D3D11_BOX insetBoxes[2];
                            uint16_t insetOrigins[2][2];
                            const bool sendInset = p.inset
                                && ComputeInsetRects(
                                    p.insetSize, gotShifts, frameShifts, insetBoxes, insetOrigins
                                );
                            if (sendInset) {
                                p.left->SetFovealInsetRect(
                                    insetOrigins[0][0], insetOrigins[0][1], p.insetSize
                                );
                                p.right->SetFovealInsetRect(
                                    insetOrigins[1][0], insetOrigins[1][1], p.insetSize
                                );
                            } else {
                                p.left->SetFovealInsetRect(0, 0, 0);
                                p.right->SetFovealInsetRect(0, 0, 0);
                            }
                            if (gotShifts) {
                                p.left->UpdateEyeCenterRoi(frameShifts);
                                p.right->UpdateEyeCenterRoi(frameShifts);
                            }

                            uint32_t encW = 0, encH = 0;
                            m_vkRenderer->GetEncodingResolution(&encW, &encH);
                            const int eyeW = static_cast<int>(encW / 2);
                            const auto leftStart = std::chrono::steady_clock::now();
                            p.left->SubmitVulkan(
                                *m_vkRenderer,
                                0,
                                payload.renderTimelineVal,
                                payload.presentationTime,
                                payload.targetTimestampNs,
                                insertIdr
                            );
                            p.right->SubmitVulkan(
                                *m_vkRenderer,
                                eyeW,
                                payload.renderTimelineVal,
                                payload.presentationTime,
                                payload.targetTimestampNs,
                                insertIdr
                            );
                            bool insetSubmitted = false;
                            if (sendInset) {
                                insetSubmitted = p.inset->SubmitInsetVulkan(
                                    m_vkRenderer->OutputImage().image,
                                    m_vkRenderer->RenderTimeline(),
                                    payload.renderTimelineVal,
                                    payload.targetTimestampNs,
                                    insetBoxes,
                                    insetOrigins
                                );
                            }

                            // All reads of m_vkRenderer->OutputImage() are queued FIFO on Q0.
                            // Release CopyToStaging now so frame N+1 can render on Q0 while VCN
                            // and PyroWave Q1 finish frame N.
                            releaseOnce();

                            p.left->Finish();
                            const auto rightStart = std::chrono::steady_clock::now();
                            p.right->Finish();
                            ReportPerEyeEncode(
                                rightStart - leftStart,
                                std::chrono::steady_clock::now() - rightStart
                            );
                            if (insetSubmitted) {
                                p.inset->FinishInsetVulkan();
                            }
                        } else if constexpr (std::is_same_v<T, VkAmfSinglePipeline>) {
                            if (gotShifts) {
                                p.encoder->UpdateEyeCenterRoi(frameShifts);
                            }
                            p.encoder->SubmitVulkan(
                                *m_vkRenderer,
                                0,
                                payload.renderTimelineVal,
                                payload.presentationTime,
                                payload.targetTimestampNs,
                                insertIdr
                            );
                            releaseOnce();
                            p.encoder->Finish();
                        } else if constexpr (std::is_same_v<T, VkPyrowavePipeline>) {
                            p.encoder->TransmitVulkan(
                                m_vkRenderer->OutputImage().image,
                                m_vkRenderer->RenderTimeline(),
                                payload.renderTimelineVal,
                                payload.presentationTime,
                                payload.targetTimestampNs,
                                insertIdr
                            );
                        } else if constexpr (std::is_same_v<T, D3d11AmfPerEyePipeline>) {
                            D3D11_BOX insetBoxes[2];
                            uint16_t insetOrigins[2][2];
                            const bool sendInset = p.inset
                                && ComputeInsetRects(
                                    p.insetSize, gotShifts, frameShifts, insetBoxes, insetOrigins
                                );
                            if (sendInset) {
                                p.left->SetFovealInsetRect(
                                    insetOrigins[0][0], insetOrigins[0][1], p.insetSize
                                );
                                p.right->SetFovealInsetRect(
                                    insetOrigins[1][0], insetOrigins[1][1], p.insetSize
                                );
                            } else {
                                p.left->SetFovealInsetRect(0, 0, 0);
                                p.right->SetFovealInsetRect(0, 0, 0);
                            }
                            if (gotShifts) {
                                p.left->UpdateEyeCenterRoi(frameShifts);
                                p.right->UpdateEyeCenterRoi(frameShifts);
                            }

                            D3D11_TEXTURE2D_DESC eyeDesc;
                            p.eyeTexture[0]->GetDesc(&eyeDesc);
                            D3D11_BOX leftBox = { 0, 0, 0, eyeDesc.Width, eyeDesc.Height, 1 };
                            D3D11_BOX rightBox
                                = { eyeDesc.Width, 0, 0, eyeDesc.Width * 2, eyeDesc.Height, 1 };
                            ComPtr<ID3D11Device> device;
                            p.eyeTexture[0]->GetDevice(device.GetAddressOf());
                            ComPtr<ID3D11DeviceContext> deviceContext;
                            device->GetImmediateContext(deviceContext.GetAddressOf());
                            deviceContext->CopySubresourceRegion(
                                p.eyeTexture[0].Get(),
                                0,
                                0,
                                0,
                                0,
                                m_FrameRender->GetTexture().Get(),
                                0,
                                &leftBox
                            );
                            deviceContext->CopySubresourceRegion(
                                p.eyeTexture[1].Get(),
                                0,
                                0,
                                0,
                                0,
                                m_FrameRender->GetTexture().Get(),
                                0,
                                &rightBox
                            );
                            const auto leftStart = std::chrono::steady_clock::now();
                            p.left->Submit(
                                p.eyeTexture[0].Get(),
                                payload.presentationTime,
                                payload.targetTimestampNs,
                                insertIdr
                            );
                            p.right->Submit(
                                p.eyeTexture[1].Get(),
                                payload.presentationTime,
                                payload.targetTimestampNs,
                                insertIdr
                            );
                            std::chrono::steady_clock::duration insetDuration {};
                            if (sendInset) {
                                const auto insetStart = std::chrono::steady_clock::now();
                                p.inset->TransmitInset(
                                    m_FrameRender->GetTexture().Get(),
                                    payload.targetTimestampNs,
                                    insetBoxes,
                                    insetOrigins
                                );
                                insetDuration = std::chrono::steady_clock::now() - insetStart;
                            }
                            p.left->Finish();
                            const auto rightStart = std::chrono::steady_clock::now();
                            p.right->Finish();
                            ReportPerEyeEncode(
                                rightStart - leftStart - insetDuration,
                                std::chrono::steady_clock::now() - rightStart
                            );
                        } else if constexpr (std::is_same_v<T, D3d11SinglePipeline>) {
                            if (gotShifts && p.amf) {
                                p.amf->UpdateEyeCenterRoi(frameShifts);
                            }
                            p.encoder->SetContextReleased([&] { releaseOnce(); });
                            p.encoder->Transmit(
                                m_FrameRender->GetTexture().Get(),
                                payload.presentationTime,
                                payload.targetTimestampNs,
                                insertIdr
                            );
                        }
                    },
                    m_pipeline
                );
            } catch (std::exception const& e) {
                Error("CEncoder: failed to encode a frame: %s\n", e.what());
                m_scheduler.InsertIDR();
            } catch (...) {
                Error("CEncoder: failed to encode a frame (unknown exception)\n");
                m_scheduler.InsertIDR();
            }
            if (auto* d3dSingle = std::get_if<D3d11SinglePipeline>(&m_pipeline)) {
                d3dSingle->encoder->SetContextReleased({});
            }
            releaseOnce();
        } else {
            releaseOnce();
        }
    }
}

std::pair<std::shared_ptr<VideoEncoderPyrowave>, int>
CEncoder::CreateInsetEncoder(std::shared_ptr<CD3DRender> d3dRender, bool vulkan) {
    const auto* settings = Settings_Instance();
    const int size = (int)settings->m_fovealInsetSize;
    if (size <= 0) {
        return { nullptr, 0 };
    }

    uint32_t encoderWidth, encoderHeight;
    if (vulkan && m_vkRenderer) {
        m_vkRenderer->GetEncodingResolution(&encoderWidth, &encoderHeight);
    } else {
        m_FrameRender->GetEncodingResolution(&encoderWidth, &encoderHeight);
    }
    const auto& foveation = settings->m_foveatedEncoding;
    // The rects are computed in the foveated picture's coordinates, which must be the per-eye
    // pictures the client pastes into.
    if (!settings->m_enableFoveatedEncoding
        || foveation.encodedViewResolution[0] != encoderWidth / 2
        || foveation.encodedViewResolution[1] != encoderHeight
        || (uint32_t)size > foveation.encodedViewResolution[0]
        || (uint32_t)size > foveation.encodedViewResolution[1]) {
        Error(
            "Foveal inset disabled: size %d does not fit the foveated %ux%u per-eye pictures "
            "(encoder %ux%u, foveated encoding %s)\n",
            size,
            foveation.encodedViewResolution[0],
            foveation.encodedViewResolution[1],
            encoderWidth / 2,
            encoderHeight,
            settings->m_enableFoveatedEncoding ? "on" : "off"
        );
        return { nullptr, 0 };
    }

    try {
        auto inset = (vulkan && m_vkCtx)
            ? VideoEncoderPyrowave::CreateInsetVulkan(m_vkCtx, size)
            : VideoEncoderPyrowave::CreateInset(d3dRender, size);
        inset->Initialize();
        m_insetShiftsMissingLogged = false;
        return { std::move(inset), size };
    } catch (Exception e) {
        Error("Foveal inset disabled: PyroWave inset encoder init failed (%s)\n", e.what());
        return { nullptr, 0 };
    }
}

bool CEncoder::ComputeInsetRects(
    int insetSize,
    bool gotShifts,
    const float shifts[2][2],
    D3D11_BOX boxes[2],
    uint16_t origins[2][2]
) {
    if (!gotShifts) {
        if (!m_insetShiftsMissingLogged) {
            m_insetShiftsMissingLogged = true;
            Warn("Foveal inset skipped: no center shifts were rendered for the encoded frame\n");
        }
        return false;
    }

    const auto& foveation = Settings_Instance()->m_foveatedEncoding;
    const long size = insetSize;
    for (int eye = 0; eye < 2; ++eye) {
        long start[2];
        for (int a = 0; a < 2; ++a) {
            // Same piecewise bounds as CompressAxis in CompressAxisAlignedPixelShader.hlsl: the
            // 1:1 center of this eye spans [lo, hi] of the eye's content.
            const double resolution = foveation.encodedViewResolution[a];
            const double content = resolution * foveation.viewRatio[a];
            const double centerSize = foveation.centerSize[a];
            const double edgeRatio = foveation.edgeRatio[a];
            const double shift = shifts[eye][a];
            const double c0 = (1.0 - centerSize) / 2.0;
            const double c2 = (edgeRatio - 1.0) * centerSize + 1.0;
            const double lo = c0 * (shift + 1.0) / c2;
            const double hi = c0 * (shift - 1.0) / c2 + 1.0;
            const long q = std::lround(lo * content + ((hi - lo) * content - size) / 2.0);
            start[a] = (std::clamp)(q, 0L, (long)foveation.encodedViewResolution[a] - size);
        }
        // The right eye's eye-space x runs from the right edge of its picture (TextureToEyeUV).
        const long x
            = eye == 0 ? start[0] : (long)foveation.encodedViewResolution[0] - start[0] - size;
        const long y = start[1];
        origins[eye][0] = (uint16_t)x;
        origins[eye][1] = (uint16_t)y;
        const UINT packedX = (UINT)x + (eye == 0 ? 0 : foveation.encodedViewResolution[0]);
        boxes[eye] = { packedX, (UINT)y, 0, packedX + (UINT)size, (UINT)(y + size), 1 };
    }
    return true;
}

void CEncoder::ReportPerEyeEncode(
    std::chrono::steady_clock::duration left, std::chrono::steady_clock::duration right
) {
    using Ms = std::chrono::duration<double, std::milli>;
    auto& report = m_perEyeEncodeReport;
    const double leftMs = Ms(left).count();
    const double rightMs = Ms(right).count();
    report.frames++;
    report.leftSumMs += leftMs;
    report.leftMaxMs = (std::max)(report.leftMaxMs, leftMs);
    report.rightSumMs += rightMs;
    report.rightMaxMs = (std::max)(report.rightMaxMs, rightMs);

    const double elapsedS
        = std::chrono::duration<double>(std::chrono::steady_clock::now() - report.start).count();
    if (elapsedS < 5.0) {
        return;
    }
    Info(
        "Per-eye Finish calls over %.0f s: %d pairs. Submit-both + left Finish %.1f ms avg "
        "(worst %.1f ms), right Finish %.1f ms avg (worst %.1f ms). Not socket send timing.\n",
        elapsedS,
        report.frames,
        report.leftSumMs / report.frames,
        report.leftMaxMs,
        report.rightSumMs / report.frames,
        report.rightMaxMs
    );
    report = PerEyeEncodeReport {};
}

void CEncoder::SignalPendingSemaphores(
    const std::vector<balvr::vk::VkSemaphoreSignal>& signals
) {
    if (!m_vkCtx || !m_vkCtx->Fn().signalSemaphore) {
        return;
    }
    for (const auto& s : signals) {
        if (s.semaphore == VK_NULL_HANDLE || s.value == 0) {
            continue;
        }
        VkSemaphoreSignalInfo si{};
        si.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SIGNAL_INFO;
        si.semaphore = s.semaphore;
        si.value = s.value;
        m_vkCtx->Fn().signalSemaphore(m_vkCtx->Device(), &si);
    }
}

void CEncoder::DiscardPendingVkFrame() {
    std::optional<PendingVkFrame> dropped;
    {
        std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
        if (!m_stagedPendingVk) {
            return;
        }
        dropped = std::move(m_stagedPendingVk);
        m_stagedPendingVk.reset();
        if (m_slotState == FrameSlotState::PendingVkFence) {
            m_slotState = FrameSlotState::Idle;
        }
    }
    SignalPendingSemaphores(dropped->signals);
    m_mailboxCv.notify_all();
}

bool CEncoder::PollPendingVkFrame(uint64_t timeoutNs) {
    if (!m_vkCtx || !m_vkCtx->Fn().waitSemaphores) {
        return true;
    }
    VkSemaphore sems[16]{};
    uint64_t vals[16]{};
    uint32_t count = 0;
    {
        std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
        if (m_slotState != FrameSlotState::PendingVkFence || !m_stagedPendingVk) {
            return true;
        }
        // Hard deadline: never hold vrcompositor's keyed mutex (via D3D11 Wait(doneVal)) hostage
        // across a multi-second game launch/exit stall. Hand (waits -> signals) to Vulkan Q0 now.
        const auto age = std::chrono::steady_clock::now() - m_stagedPendingVk->queuedAt;
        if (age >= std::chrono::milliseconds(120)) {
            return true;
        }
        for (const auto& w : m_stagedPendingVk->waits) {
            if (w.semaphore == VK_NULL_HANDLE || w.value == 0) {
                continue;
            }
            if (count < 16) {
                sems[count] = w.semaphore;
                vals[count] = w.value;
                ++count;
            }
        }
    }
    if (count == 0) {
        return true;
    }
    VkSemaphoreWaitInfo wi{};
    wi.sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO;
    wi.semaphoreCount = count;
    wi.pSemaphores = sems;
    wi.pValues = vals;
    const VkResult vr = m_vkCtx->Fn().waitSemaphores(m_vkCtx->Device(), &wi, timeoutNs);
    return vr != VK_TIMEOUT;
}

void CEncoder::ReleaseFrameSlot() {
    {
        std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
        if (m_slotState == FrameSlotState::EncodingReal) {
            m_slotState = FrameSlotState::Idle;
        }
    }
    m_mailboxCv.notify_all();
}

void CEncoder::Stop() {
    {
        std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
        m_bExiting = true;
        m_slotState = FrameSlotState::Stopping;
    }
    m_mailboxCv.notify_all();
    Join();
    DiscardPendingVkFrame();
    ShutdownPipeline();
    ShutdownVulkanBridge();
    m_FrameRender.reset();
}

void CEncoder::NewFrameReady() {
    {
        std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
        if (m_slotState == FrameSlotState::Stopping) {
            return;
        }
        if (m_stagedPendingVk) {
            m_slotState = FrameSlotState::PendingVkFence;
        } else if (m_stagedImmediate) {
            m_slotState = FrameSlotState::ReadyImmediate;
        } else {
            // RecreateVideoEncoder() cleared the staged frame before Publish(); return to Idle.
            m_slotState = FrameSlotState::Idle;
        }
    }
    m_mailboxCv.notify_all();
}

void CEncoder::WaitForEncode() {
    std::unique_lock<std::mutex> mbLock(m_mailboxMutex);
    m_mailboxCv.wait(mbLock, [this]() {
        return m_slotState == FrameSlotState::Idle || m_slotState == FrameSlotState::Stopping;
    });
    if (m_slotState == FrameSlotState::Idle) {
        m_slotState = FrameSlotState::Compositing;
    }
}

bool CEncoder::WaitForEncodeTimed(uint32_t timeoutMs) {
    std::unique_lock<std::mutex> mbLock(m_mailboxMutex);
    const bool ready = m_mailboxCv.wait_for(
        mbLock,
        std::chrono::milliseconds(timeoutMs),
        [this]() {
            return m_slotState == FrameSlotState::Idle || m_slotState == FrameSlotState::Stopping;
        }
    );
    if (ready && m_slotState == FrameSlotState::Idle) {
        m_slotState = FrameSlotState::Compositing;
        return true;
    }
    return false;
}

bool CEncoder::TryWaitForEncode() {
    std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
    if (m_slotState == FrameSlotState::Idle) {
        m_slotState = FrameSlotState::Compositing;
        return true;
    }
    return false;
}

void CEncoder::SignalEncodeFinished() {
    std::vector<balvr::vk::VkSemaphoreSignal> orphanedSignals;
    {
        std::lock_guard<std::mutex> mbLock(m_mailboxMutex);
        if (m_stagedPendingVk) {
            orphanedSignals = std::move(m_stagedPendingVk->signals);
            m_stagedPendingVk.reset();
        }
        m_stagedImmediate.reset();
        if (m_slotState != FrameSlotState::Stopping) {
            m_slotState = FrameSlotState::Idle;
        }
    }
    if (!orphanedSignals.empty()) {
        SignalPendingSemaphores(orphanedSignals);
    }
    m_mailboxCv.notify_all();
}

void CEncoder::OnStreamStart() { m_scheduler.OnStreamStart(); }

void CEncoder::InsertIDR() { m_scheduler.InsertIDR(); }

void CEncoder::RegisterExternalNtHandle(ID3D11Texture2D* texture, HANDLE ntHandle) {
    if (!texture || !ntHandle) {
        return;
    }
    std::unique_lock<std::shared_timed_mutex> composite(m_compositeMutex);
    m_externalNtHandles[texture] = ntHandle;
}

void CEncoder::EvictInputView(ID3D11Texture2D* texture) {
    std::unique_lock<std::shared_timed_mutex> composite(m_compositeMutex);
    DiscardPendingVkFrame();
    if (m_FrameRender) {
        m_FrameRender->EvictInputView(texture);
    }
    m_externalNtHandles.erase(texture);
    if (auto it = m_vkImportedTextures.find(texture); it != m_vkImportedTextures.end()) {
        const uint64_t lastVal = m_lastSubmittedRenderVal.load(std::memory_order_acquire);
        if (m_vkRenderer && lastVal > 0) {
            m_vkRenderer->WaitTimeline(lastVal);
        }
        if (m_vkCtx) {
            m_vkCtx->DestroyImage(it->second.resource);
        }
        m_vkImportedTextures.erase(it);
    }
}

void CEncoder::EvictExternalFence(HANDLE fenceNtHandle) {
    if (!fenceNtHandle) {
        return;
    }
    std::unique_lock<std::shared_timed_mutex> composite(m_compositeMutex);
    DiscardPendingVkFrame();
    if (auto it = m_vkImportedFences.find(fenceNtHandle); it != m_vkImportedFences.end()) {
        const uint64_t lastVal = m_lastSubmittedRenderVal.load(std::memory_order_acquire);
        if (m_vkRenderer && lastVal > 0) {
            m_vkRenderer->WaitTimeline(lastVal);
        }
        if (m_vkCtx && it->second != VK_NULL_HANDLE) {
            m_vkCtx->Fn().destroySemaphore(m_vkCtx->Device(), it->second, nullptr);
        }
        m_vkImportedFences.erase(it);
    }
}
