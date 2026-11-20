#include "CEncoder.h"

#include <algorithm>
#include <cmath>

CEncoder::CEncoder()
    : m_bExiting(false)
    , m_targetTimestampNs(0) {
    m_encodeFinished.Set();
}

CEncoder::~CEncoder() {
    ShutdownInsetEncoder();
    if (m_rightEncoder) {
        m_rightEncoder->Shutdown();
        m_rightEncoder.reset();
    }
    if (m_videoEncoder) {
        m_videoEncoder->Shutdown();
        m_videoEncoder.reset();
    }
}

void CEncoder::Initialize(std::shared_ptr<CD3DRender> d3dRender) {
    m_FrameRender = std::make_shared<FrameRender>(d3dRender);
    if (!m_FrameRender->Startup()) {
        throw MakeException("Failed to set up the frame renderer");
    }
    CreateVideoEncoder(d3dRender);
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

    if (resetFrameRender) {
        m_FrameRender->Reset();
    }
    try {
        if (!m_FrameRender->Startup()) {
            Error("CEncoder: failed to rebuild the frame renderer\n");
            return false;
        }
    } catch (const std::exception& e) {
        Error("CEncoder: failed to rebuild the frame renderer: %s\n", e.what());
        return false;
    }

    ShutdownInsetEncoder();
    if (m_rightEncoder) {
        m_rightEncoder->Shutdown();
        m_rightEncoder.reset();
    }
    m_eyeTexture[0].Reset();
    m_eyeTexture[1].Reset();
    m_perEye = false;
    if (m_videoEncoder) {
        m_videoEncoder->Shutdown();
        m_videoEncoder.reset();
    }

    try {
        CreateVideoEncoder(d3dRender);
    } catch (const std::exception& e) {
        // Run() skips frames while there is no encoder.
        Error("CEncoder: failed to recreate the video encoder: %s\n", e.what());
        m_videoEncoder.reset();
        return false;
    }

    m_scheduler.InsertIDR();
    return true;
}

void CEncoder::CreateVideoEncoder(std::shared_ptr<CD3DRender> d3dRender) {
    uint32_t encoderWidth, encoderHeight;
    m_FrameRender->GetEncodingResolution(&encoderWidth, &encoderHeight);

    const bool wantPerEye = !Settings_Instance()->m_forceSwEncoding
        && Settings_Instance()->m_codec != BALVR_CODEC_PYROWAVE
        && encoderWidth >= 2 && encoderWidth % 2 == 0;
    if (wantPerEye) {
        const uint32_t eyeWidth = encoderWidth / 2;
        std::shared_ptr<VideoEncoderAMF> left;
        std::shared_ptr<VideoEncoderAMF> right;
        try {
            left = std::make_shared<VideoEncoderAMF>(d3dRender, eyeWidth, encoderHeight);
            left->Initialize();
            right = std::make_shared<VideoEncoderAMF>(d3dRender, eyeWidth, encoderHeight);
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
            for (int eye = 0; eye < 2; ++eye) {
                HRESULT hr = d3dRender->GetDevice()->CreateTexture2D(
                    &desc, nullptr, m_eyeTexture[eye].ReleaseAndGetAddressOf()
                );
                if (FAILED(hr)) {
                    throw MakeException("Failed to create per-eye texture %d", eye);
                }
            }

            m_videoEncoder = left;
            m_rightEncoder = right;
            m_perEye = true;
            Info(
                "Per-eye streams: each eye is encoded at %ux%u instead of one %ux%u frame.\n",
                eyeWidth,
                encoderHeight,
                encoderWidth,
                encoderHeight
            );
            CreateInsetEncoder(d3dRender);
            return;
        } catch (const std::exception& e) {
            Warn("Per-eye AMF init failed (%s). Using one side-by-side frame.\n", e.what());
            m_videoEncoder.reset();
            m_rightEncoder.reset();
            m_eyeTexture[0].Reset();
            m_eyeTexture[1].Reset();
            m_perEye = false;
        }
    }

    m_videoEncoder
        = CreatePictureEncoder(d3dRender, encoderWidth, encoderHeight, EncodedPicture::BothEyes);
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
    m_FrameRender->SetViewParams(projLeft, eyeToHeadLeft, projRight, eyeToHeadRight);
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
    const FrameEyeView* eyeViews
) {
    std::shared_lock<std::shared_timed_mutex> composite(m_compositeMutex);
    m_presentationTime = presentationTime;
    m_targetTimestampNs = targetTimestampNs;
    try {
        return m_FrameRender->Startup() && m_FrameRender->RenderFrame(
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
    } catch (const std::exception& e) {
        Error("CEncoder: failed to render frame: %s\n", e.what());
        return false;
    }
}

void CEncoder::Run() {
    Debug("CEncoder: Start thread. Id=%d\n", GetCurrentThreadId());
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_MOST_URGENT);

    while (!m_bExiting) {
        m_newFrameReady.Wait();
        if (m_bExiting)
            break;

        std::lock_guard<std::timed_mutex> lock(m_videoEncoderMutex);
        if (m_videoEncoder && m_FrameRender->GetTexture()) {
            const bool insertIdr = m_scheduler.CheckIDRInsertion();
            // PyroWave signals this after the shared-texture copy, before the
            // GPU encode. Setting it again afterwards would race the next frame.
            bool released = false;
            // Run is the start function of a bare std::thread: an exception escaping it is
            // std::terminate, which takes vrserver with it. Encoders throw on routine failures
            // (surface allocation, reconfigure), so log, request an IDR and keep going.
            try {
                if (!m_perEye) {
                    m_videoEncoder->SetContextReleased([&] {
                        released = true;
                        m_encodeFinished.Set();
                    });
                }
                D3D11_BOX insetBoxes[2];
                uint16_t insetOrigins[2][2];
                const bool sendInset = m_perEye && m_rightEncoder && m_insetEncoder
                    && ComputeInsetRects(m_targetTimestampNs, insetBoxes, insetOrigins);
                if (m_perEye && m_rightEncoder) {
                    auto& left = static_cast<VideoEncoderAMF&>(*m_videoEncoder);
                    if (sendInset) {
                        left.SetFovealInsetRect(insetOrigins[0][0], insetOrigins[0][1], m_insetSize);
                        m_rightEncoder->SetFovealInsetRect(
                            insetOrigins[1][0], insetOrigins[1][1], m_insetSize
                        );
                    } else {
                        left.SetFovealInsetRect(0, 0, 0);
                        m_rightEncoder->SetFovealInsetRect(0, 0, 0);
                    }
                }

                // The center bitrate map follows the region this frame was packed around (and
                // hollows out the opaque inset core set above so H.264 bits go to visible pixels).
                float frameShifts[2][2];
                if (m_FrameRender->GetFoveationCenterShifts(m_targetTimestampNs, frameShifts)) {
                    if (auto* amf = dynamic_cast<VideoEncoderAMF*>(m_videoEncoder.get())) {
                        amf->UpdateEyeCenterRoi(frameShifts);
                    }
                    if (m_rightEncoder) {
                        m_rightEncoder->UpdateEyeCenterRoi(frameShifts);
                    }
                }
                if (m_perEye && m_rightEncoder) {
                    D3D11_TEXTURE2D_DESC eyeDesc;
                    m_eyeTexture[0]->GetDesc(&eyeDesc);
                    D3D11_BOX leftBox = { 0, 0, 0, eyeDesc.Width, eyeDesc.Height, 1 };
                    D3D11_BOX rightBox
                        = { eyeDesc.Width, 0, 0, eyeDesc.Width * 2, eyeDesc.Height, 1 };
                    ComPtr<ID3D11Device> device;
                    m_eyeTexture[0]->GetDevice(device.GetAddressOf());
                    ComPtr<ID3D11DeviceContext> deviceContext;
                    device->GetImmediateContext(deviceContext.GetAddressOf());
                    deviceContext->CopySubresourceRegion(
                        m_eyeTexture[0].Get(),
                        0,
                        0,
                        0,
                        0,
                        m_FrameRender->GetTexture().Get(),
                        0,
                        &leftBox
                    );
                    deviceContext->CopySubresourceRegion(
                        m_eyeTexture[1].Get(),
                        0,
                        0,
                        0,
                        0,
                        m_FrameRender->GetTexture().Get(),
                        0,
                        &rightBox
                    );
                    // Per-eye streams are AMF only (CreateVideoEncoder). Submit both inputs
                    // before querying either output; no CPU thread or wait is added to overlap
                    // GPU work. The inset copy and encode run while AMF encodes, so they do not
                    // delay the submits. This thread keeps the context until both Finish calls
                    // return.
                    auto& left = static_cast<VideoEncoderAMF&>(*m_videoEncoder);
                    const auto leftStart = std::chrono::steady_clock::now();
                    left.Submit(
                        m_eyeTexture[0].Get(), m_presentationTime, m_targetTimestampNs, insertIdr
                    );
                    m_rightEncoder->Submit(
                        m_eyeTexture[1].Get(), m_presentationTime, m_targetTimestampNs, insertIdr
                    );
                    std::chrono::steady_clock::duration insetDuration {};
                    if (sendInset) {
                        const auto insetStart = std::chrono::steady_clock::now();
                        m_insetEncoder->TransmitInset(
                            m_FrameRender->GetTexture().Get(),
                            m_targetTimestampNs,
                            insetBoxes,
                            insetOrigins
                        );
                        insetDuration = std::chrono::steady_clock::now() - insetStart;
                    }
                    left.Finish();
                    const auto rightStart = std::chrono::steady_clock::now();
                    m_rightEncoder->Finish();
                    ReportPerEyeEncode(
                        rightStart - leftStart - insetDuration,
                        std::chrono::steady_clock::now() - rightStart
                    );
                } else {
                    m_videoEncoder->Transmit(
                        m_FrameRender->GetTexture().Get(),
                        m_presentationTime,
                        m_targetTimestampNs,
                        insertIdr
                    );
                }
            } catch (std::exception const& e) {
                Error("CEncoder: failed to encode a frame: %s\n", e.what());
                m_scheduler.InsertIDR();
            } catch (...) {
                Error("CEncoder: failed to encode a frame (unknown exception)\n");
                m_scheduler.InsertIDR();
            }
            if (!released) {
                m_videoEncoder->SetContextReleased({});
                m_encodeFinished.Set();
            }
        } else {
            m_encodeFinished.Set();
        }
    }
}

void CEncoder::CreateInsetEncoder(std::shared_ptr<CD3DRender> d3dRender) {
    ShutdownInsetEncoder();
    const auto* settings = Settings_Instance();
    const int size = (int)settings->m_fovealInsetSize;
    if (size <= 0) {
        return;
    }

    uint32_t encoderWidth, encoderHeight;
    m_FrameRender->GetEncodingResolution(&encoderWidth, &encoderHeight);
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
        return;
    }

    try {
        auto inset = VideoEncoderPyrowave::CreateInset(d3dRender, size);
        inset->Initialize();
        m_insetEncoder = inset;
        m_insetSize = size;
        m_insetShiftsMissingLogged = false;
    } catch (Exception e) {
        Error("Foveal inset disabled: PyroWave inset encoder init failed (%s)\n", e.what());
    }
}

void CEncoder::ShutdownInsetEncoder() {
    if (m_insetEncoder) {
        m_insetEncoder->Shutdown();
        m_insetEncoder.reset();
    }
    m_insetSize = 0;
}

bool CEncoder::ComputeInsetRects(
    uint64_t targetTimestampNs, D3D11_BOX boxes[2], uint16_t origins[2][2]
) {
    float shifts[2][2];
    if (!m_FrameRender->GetFoveationCenterShifts(targetTimestampNs, shifts)) {
        if (!m_insetShiftsMissingLogged) {
            m_insetShiftsMissingLogged = true;
            Warn("Foveal inset skipped: no center shifts were rendered for the encoded frame\n");
        }
        return false;
    }

    const auto& foveation = Settings_Instance()->m_foveatedEncoding;
    const long size = m_insetSize;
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

void CEncoder::Stop() {
    m_bExiting = true;
    m_newFrameReady.Set();
    Join();
    m_FrameRender.reset();
}

void CEncoder::NewFrameReady() {
    m_encodeFinished.Reset();
    m_newFrameReady.Set();
}

void CEncoder::WaitForEncode() { m_encodeFinished.Wait(); }

bool CEncoder::WaitForEncodeTimed(uint32_t timeoutMs) { return m_encodeFinished.Wait(timeoutMs); }

bool CEncoder::TryWaitForEncode() { return m_encodeFinished.Wait(0); }

void CEncoder::SignalEncodeFinished() { m_encodeFinished.Set(); }

void CEncoder::OnStreamStart() { m_scheduler.OnStreamStart(); }

void CEncoder::InsertIDR() { m_scheduler.InsertIDR(); }

void CEncoder::EvictInputView(ID3D11Texture2D* texture) {
    std::unique_lock<std::shared_timed_mutex> composite(m_compositeMutex);
    if (m_FrameRender) {
        m_FrameRender->EvictInputView(texture);
    }
}
