#include "OvrDirectModeComponent.h"

#include <vector>

OvrDirectModeComponent::OvrDirectModeComponent(
    std::shared_ptr<CD3DRender> pD3DRender, std::shared_ptr<PoseHistory> poseHistory
)
    : m_pD3DRender(pD3DRender)
    , m_poseHistory(poseHistory)
    , m_submitLayer(0) { }

OvrDirectModeComponent::~OvrDirectModeComponent() {
    std::lock_guard<std::mutex> lock(m_presentMutex);
    m_handleMap.clear();
    m_cachedSync.reset();
}

void OvrDirectModeComponent::SetEncoder(std::shared_ptr<CEncoder> pEncoder) {
    std::lock_guard<std::mutex> lock(m_presentMutex);
    m_pEncoder = std::move(pEncoder);
}

/** Specific to Oculus compositor support, textures supplied must be created using this method. */
void OvrDirectModeComponent::CreateSwapTextureSet(
    uint32_t unPid,
    const SwapTextureSetDesc_t* pSwapTextureSetDesc,
    SwapTextureSet_t* pOutSwapTextureSet
) {
    Debug(
        "OvrDirectModeComponent::CreateSwapTextureSet pid=%d Format=%d %dx%d SampleCount=%d",
        unPid,
        pSwapTextureSetDesc->nFormat,
        pSwapTextureSetDesc->nWidth,
        pSwapTextureSetDesc->nHeight,
        pSwapTextureSetDesc->nSampleCount
    );

    // HRESULT hr = D3D11CreateDevice(pAdapter, D3D_DRIVER_TYPE_HARDWARE, NULL, creationFlags, NULL,
    // 0, D3D11_SDK_VERSION, &pDevice, &eFeatureLevel, &pContext);

    D3D11_TEXTURE2D_DESC SharedTextureDesc = {};
    DXGI_FORMAT format = (DXGI_FORMAT)pSwapTextureSetDesc->nFormat;
    SharedTextureDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    if (format == DXGI_FORMAT_R32G8X24_TYPELESS || format == DXGI_FORMAT_R32_TYPELESS) {
        SharedTextureDesc.BindFlags = D3D11_BIND_DEPTH_STENCIL;
    }
    SharedTextureDesc.ArraySize = 1;
    SharedTextureDesc.MipLevels = 1;
    SharedTextureDesc.SampleDesc.Count
        = pSwapTextureSetDesc->nSampleCount == 0 ? 1 : pSwapTextureSetDesc->nSampleCount;
    SharedTextureDesc.SampleDesc.Quality = 0;
    SharedTextureDesc.Usage = D3D11_USAGE_DEFAULT;
    SharedTextureDesc.Format = format;

    // Some(or all?) applications request larger texture than we specified in
    // GetRecommendedRenderTargetSize. But, we must create textures in requested size to prevent
    // cropped output. And then we must shrink texture to H.264 movie size.
    SharedTextureDesc.Width = pSwapTextureSetDesc->nWidth;
    SharedTextureDesc.Height = pSwapTextureSetDesc->nHeight;

    // SharedTextureDesc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX |
    // D3D11_RESOURCE_MISC_SHARED_NTHANDLE;
    SharedTextureDesc.MiscFlags = D3D11_RESOURCE_MISC_SHARED;

    auto processResource = std::make_shared<ProcessResource>();
    processResource->pid = unPid;

    // On failure, hand back no handles; unique_ptr cleans up any created textures.
    auto fail = [&]() {
        for (int j = 0; j < 3; j++) {
            pOutSwapTextureSet->rSharedTextureHandles[j] = 0;
        }
    };

    for (int i = 0; i < 3; i++) {
        HRESULT hr = m_pD3DRender->GetDevice()->CreateTexture2D(
            &SharedTextureDesc, NULL, &processResource->textures[i]
        );
        // LogDriver("texture%d %p res:%d %s", i, texture[i], hr, GetDxErrorStr(hr).c_str());
        if (FAILED(hr)) {
            Error("CreateSwapTextureSet CreateTexture2D %p %ls", hr, GetErrorStr(hr).c_str());
            fail();
            return;
        }

        IDXGIResource* pResource;
        hr = processResource->textures[i]->QueryInterface(
            __uuidof(IDXGIResource), (void**)&pResource
        );
        if (FAILED(hr)) {
            Error("CreateSwapTextureSet QueryInterface %p %ls", hr, GetErrorStr(hr).c_str());
            fail();
            return;
        }
        // LogDriver("QueryInterface %p res:%d %s", pResource, hr, GetDxErrorStr(hr).c_str());

        hr = pResource->GetSharedHandle(&processResource->sharedHandles[i]);
        pResource->Release();
        if (FAILED(hr)) {
            Error("CreateSwapTextureSet GetSharedHandle %p %ls", hr, GetErrorStr(hr).c_str());
            fail();
            return;
        }
        // LogDriver("GetSharedHandle %p res:%d %s", processResource->sharedHandles[i], hr,
        // GetDxErrorStr(hr).c_str());

        pOutSwapTextureSet->rSharedTextureHandles[i]
            = (vr::SharedTextureHandle_t)processResource->sharedHandles[i];

        Debug("Created Texture %d %p", i, processResource->sharedHandles[i]);
    }

    {
        std::lock_guard<std::mutex> lock(m_presentMutex);
        for (int i = 0; i < 3; i++) {
            m_handleMap.insert(
                std::make_pair(processResource->sharedHandles[i], std::make_pair(processResource, i))
            );
        }
    }
}

/** Used to textures created using CreateSwapTextureSet.  Only one of the set's handles needs to be
 * used to destroy the entire set. */
void OvrDirectModeComponent::DestroySwapTextureSet(vr::SharedTextureHandle_t sharedTextureHandle) {
    Debug("OvrDirectModeComponent::DestroySwapTextureSet %p", sharedTextureHandle);

    std::shared_ptr<ProcessResource> toRelease;
    {
        std::lock_guard<std::mutex> lock(m_presentMutex);
        auto it = m_handleMap.find((HANDLE)sharedTextureHandle);
        if (it != m_handleMap.end()) {
            // Release all reference (a bit forcible)
            toRelease = it->second.first;
            if (m_pEncoder) {
                for (int j = 0; j < 3; ++j) {
                    m_pEncoder->EvictInputView(toRelease->textures[j].Get());
                }
            }
            m_handleMap.erase(toRelease->sharedHandles[0]);
            m_handleMap.erase(toRelease->sharedHandles[1]);
            m_handleMap.erase(toRelease->sharedHandles[2]);
        } else {
            Debug("Requested to destroy not managing texture. handle:%p", sharedTextureHandle);
        }
    }
}

/** Used to purge all texture sets for a given process. */
void OvrDirectModeComponent::DestroyAllSwapTextureSets(uint32_t unPid) {
    Debug("OvrDirectModeComponent::DestroyAllSwapTextureSets pid=%d", unPid);

    std::vector<std::shared_ptr<ProcessResource>> toRelease;
    {
        std::lock_guard<std::mutex> lock(m_presentMutex);
        for (auto it = m_handleMap.begin(); it != m_handleMap.end();) {
            if (it->second.first->pid == unPid) {
                if (it->second.second == 0) {
                    toRelease.push_back(it->second.first);
                }
                it = m_handleMap.erase(it);
            } else {
                ++it;
            }
        }
        if (m_pEncoder) {
            for (const auto& p : toRelease) {
                for (int j = 0; j < 3; ++j) {
                    m_pEncoder->EvictInputView(p->textures[j].Get());
                }
            }
        }
    }
}

/** After Present returns, calls this to get the next index to use for rendering. */
void OvrDirectModeComponent::GetNextSwapTextureSetIndex(
    vr::SharedTextureHandle_t sharedTextureHandles[2], uint32_t (*pIndices)[2]
) {
    Debug("OvrDirectModeComponent::GetNextSwapTextureSetIndex");

    std::lock_guard<std::mutex> lock(m_presentMutex);
    for (int eye = 0; eye < 2; eye++) {
        auto it = m_handleMap.find((HANDLE)sharedTextureHandles[eye]);
        if (it == m_handleMap.end()) {
            continue;
        }
        auto& idx = it->second.first->nextIndex;
        idx = (idx + 1) % 3;
        if (pIndices) {
            (*pIndices)[eye] = idx;
        }
    }
}

/** Call once per layer to draw for this frame.  One shared texture handle per eye.  Textures must
 * be created using CreateSwapTextureSet and should be alternated per frame.  Call Present once all
 * layers have been submitted. */
void OvrDirectModeComponent::SubmitLayer(const SubmitLayerPerEye_t (&perEye)[2]) {
    Debug("OvrDirectModeComponent::SubmitLayer");

    std::lock_guard<std::mutex> lock(m_presentMutex);

    // mHmdPose is the same pose for both eyes, getting the eye view pose
    //  requires some records keeping, unfortunately (m_eyeToHead)
    auto pPose = &perEye[0].mHmdPose;

    if (m_submitLayer == 0) {
        // Detect FrameIndex of submitted frame by pPose.
        // This is important part to achieve smooth headtracking.
        // We search for history of TrackingInfo and find the TrackingInfo which have nearest matrix
        // value.

        auto pose = m_poseHistory->GetBestPoseMatch(*pPose);
        if (pose) {
            // found the frameIndex
            m_prevTargetTimestampNs = m_targetTimestampNs;
            m_targetTimestampNs = pose->targetTimestampNs;
        } else {
            m_targetTimestampNs = 0;
        }
    }
    if (m_submitLayer < MAX_LAYERS) {
        m_submitLayers[m_submitLayer][0] = perEye[0];
        m_submitLayers[m_submitLayer][1] = perEye[1];
        m_submitLayer++;
    } else {
        Warn("Too many layers submitted!");
    }
}

extern "C" bool OpenxrSessionActive();

/** Submits queued layers for display. */
void OvrDirectModeComponent::Present(vr::SharedTextureHandle_t syncTexture) {
    Debug("OvrDirectModeComponent::Present");

    std::lock_guard<std::mutex> lock(m_presentMutex);

    // An OpenXR session is the ovr_EndFrame for this headset. Still take the sync
    // texture so vrcompositor's frame loop keeps running, and do not encode it.
    // Encoding SteamVR on top of the OpenXR frame is what made the game stutter.
    if (OpenxrSessionActive()) {
        m_submitLayer = 0;
        ID3D11Texture2D* pSyncTexture = m_pD3DRender->GetSharedTexture((HANDLE)syncTexture);
        if (pSyncTexture) {
            IDXGIKeyedMutex* keyed = nullptr;
            if (SUCCEEDED(pSyncTexture->QueryInterface(__uuidof(IDXGIKeyedMutex), (void**)&keyed))
                && keyed) {
                if (keyed->AcquireSync(0, 10) == S_OK) {
                    keyed->ReleaseSync(0);
                }
                keyed->Release();
            }
        }
        return;
    }

    ReportPresent(m_targetTimestampNs, 0);

    bool useMutex = true;

    IDXGIKeyedMutex* pKeyedMutex = NULL;

    uint32_t layerCount = m_submitLayer;
    m_submitLayer = 0;

    if (m_prevTargetTimestampNs == m_targetTimestampNs) {
        Debug("Duplicated frame. FrameIndex=%llu (encoding it anyway)", m_targetTimestampNs);
    }

    ID3D11Texture2D* pSyncTexture = m_pD3DRender->GetSharedTexture((HANDLE)syncTexture);
    if (!pSyncTexture) {
        Warn("[VDispDvr] SyncTexture is NULL!");
        return;
    }

    // Wait for the encoder to finish with the immediate context BEFORE acquiring the keyed mutex,
    // so a busy encoder never holds vrcompositor's sync texture hostage for up to 200 ms.
    CEncoder::CompositeLease encodeLease(m_pEncoder.get(), 200);
    if (m_pEncoder && !encodeLease.Acquired()) {
        return;
    }

    if (useMutex) {
        // Access to shared texture must be wrapped in AcquireSync/ReleaseSync
        // to ensure the compositor has finished rendering to it before it gets used.
        // This enforces scheduling of work on the gpu between processes.
        if (!m_cachedSync || m_cachedSync->handle != (HANDLE)syncTexture) {
            m_cachedSync.reset();
            ComPtr<IDXGIKeyedMutex> mutex;
            if (SUCCEEDED(pSyncTexture->QueryInterface(
                    __uuidof(IDXGIKeyedMutex), (void**)mutex.GetAddressOf()
                ))
                && mutex) {
                m_cachedSync = CachedSyncMutex{ (HANDLE)syncTexture, std::move(mutex) };
            }
        }
        pKeyedMutex = m_cachedSync ? m_cachedSync->mutex.Get() : nullptr;
        if (pKeyedMutex) {
            HRESULT hr = pKeyedMutex->AcquireSync(0, 50);
            if (hr != S_OK) {
                Debug(
                    "[VDispDvr] ACQUIRESYNC FAILED!!! hr=%d %p %ls", hr, hr, GetErrorStr(hr).c_str()
                );
                return;
            }
        }
    }

    bool copied = CopyTexture(layerCount);

    // On the Vulkan pipeline, CopyToStaging already signaled and flushed the D3D11->Vk fence,
    // so wake the encoder thread before releasing the keyed mutex to overlap WDDM work.
    const bool wakeEarly = copied && m_pEncoder && m_pEncoder->IsVulkanPipeline();
    if (wakeEarly) {
        ReportComposed(m_targetTimestampNs, 0);
        encodeLease.Publish();
    }

    if (useMutex) {
        if (pKeyedMutex) {
            pKeyedMutex->ReleaseSync(0);
        }
    }

    if (!copied) {
        return;
    }

    if (!wakeEarly) {
        ReportComposed(m_targetTimestampNs, 0);
        encodeLease.Publish();
    }
}

void OvrDirectModeComponent::PostPresent(const vr::IVRDriverDirectModeComponent::Throttling_t*) {
    Debug("OvrDirectModeComponent::PostPresent");

    WaitForVSync();
}

bool OvrDirectModeComponent::CopyTexture(uint32_t layerCount) {

    uint64_t presentationTime = GetTimestampUs();

    ID3D11Texture2D* pTexture[MAX_LAYERS][2];
    vr::VRTextureBounds_t bounds[MAX_LAYERS][2];
    vr::HmdMatrix34_t poses[MAX_LAYERS];

    for (uint32_t i = 0; i < layerCount; i++) {
        pTexture[i][0] = nullptr;
        pTexture[i][1] = nullptr;
        // Find left eye texture.
        HANDLE leftEyeTexture = (HANDLE)m_submitLayers[i][0].hTexture;
        auto it = m_handleMap.find(leftEyeTexture);
        if (it == m_handleMap.end()) {
            // Ignore this layer.
            Debug(
                "Submitted texture is not found on HandleMap. eye=right layer=%d/%d Texture "
                "Handle=%p",
                i,
                layerCount,
                leftEyeTexture
            );
        } else {
            ID3D11Texture2D* leftTex = it->second.first->textures[it->second.second].Get();

            // Find right eye texture.
            HANDLE rightEyeTexture = (HANDLE)m_submitLayers[i][1].hTexture;
            it = m_handleMap.find(rightEyeTexture);
            if (it == m_handleMap.end()) {
                // Ignore this layer
                Debug(
                    "Submitted texture is not found on HandleMap. eye=left layer=%d/%d Texture "
                    "Handle=%p",
                    i,
                    layerCount,
                    rightEyeTexture
                );
            } else {
                pTexture[i][0] = leftTex;
                pTexture[i][1] = it->second.first->textures[it->second.second].Get();
            }
        }

        bounds[i][0] = m_submitLayers[i][0].bounds;
        bounds[i][1] = m_submitLayers[i][1].bounds;
        poses[i] = m_submitLayers[i][0].mHmdPose;
    }

    if (m_pEncoder) {
        std::string debugText;

        uint64_t submitFrameIndex = m_targetTimestampNs;

        // Copy entire texture to staging so we can read the pixels to send to remote device.
        const bool rendered = m_pEncoder->CopyToStaging(
            pTexture,
            bounds,
            poses,
            layerCount,
            false,
            presentationTime,
            submitFrameIndex,
            "",
            debugText
        );

        // Vulkan CopyToStaging already flushes after signaling the D3D11->Vk fence.
        if (!m_pEncoder->IsVulkanPipeline()) {
            m_pD3DRender->GetContext()->Flush();
        }
        if (!rendered) {
            return false;
        }
    }
    return true;
}
