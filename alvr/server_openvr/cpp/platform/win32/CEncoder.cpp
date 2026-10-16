#include "CEncoder.h"

CEncoder::CEncoder()
    : m_bExiting(false)
    , m_targetTimestampNs(0) {
    m_encodeFinished.Set();
}

CEncoder::~CEncoder() {
    if (m_videoEncoder) {
        m_videoEncoder->Shutdown();
        m_videoEncoder.reset();
    }
}

void CEncoder::Initialize(std::shared_ptr<CD3DRender> d3dRender) {
    m_FrameRender = std::make_shared<FrameRender>(d3dRender);
    m_FrameRender->Startup();
    CreateVideoEncoder(d3dRender);
}

bool CEncoder::RecreateVideoEncoder(std::shared_ptr<CD3DRender> d3dRender) {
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

    if (m_videoEncoder) {
        m_videoEncoder->Shutdown();
        m_videoEncoder.reset();
    }

    try {
        CreateVideoEncoder(d3dRender);
    } catch (Exception e) {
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

    if (Settings_Instance()->m_codec == ALVR_CODEC_PYROWAVE) {
        Info("Using VideoEncoderPyrowave.\n");
        m_videoEncoder
            = std::make_shared<VideoEncoderPyrowave>(d3dRender, encoderWidth, encoderHeight);
        m_videoEncoder->Initialize();
        return;
    }

    Exception vplException;
    Exception vceException;
    Exception nvencException;
#ifdef ALVR_GPL
    Exception swException;

    if (Settings_Instance()->m_forceSwEncoding) {
        try {
            Debug("Try to use VideoEncoderSW.\n");
            m_videoEncoder
                = std::make_shared<VideoEncoderSW>(d3dRender, encoderWidth, encoderHeight);
            m_videoEncoder->Initialize();
            return;
        } catch (Exception e) {
            swException = e;
        }
    }
#endif

    try {
        Debug("Try to use VideoEncoderAMF.\n");
        m_videoEncoder = std::make_shared<VideoEncoderAMF>(d3dRender, encoderWidth, encoderHeight);
        m_videoEncoder->Initialize();
        return;
    } catch (Exception e) {
        vceException = e;
    }
    try {
        Debug("Try to use VideoEncoderNVENC.\n");
        m_videoEncoder
            = std::make_shared<VideoEncoderNVENC>(d3dRender, encoderWidth, encoderHeight);
        m_videoEncoder->Initialize();
        return;
    } catch (Exception e) {
        nvencException = e;
    }
    try {
        Debug("Try to use VideoEncoderVPL.\n");
        m_videoEncoder = std::make_shared<VideoEncoderVPL>(d3dRender, encoderWidth, encoderHeight);
        m_videoEncoder->Initialize();
        return;
    } catch (Exception e) {
        vplException = e;
    }
#ifdef ALVR_GPL
    try {
        Debug("Try to use VideoEncoderSW.\n");
        m_videoEncoder = std::make_shared<VideoEncoderSW>(d3dRender, encoderWidth, encoderHeight);
        m_videoEncoder->Initialize();
        return;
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
    const std::string& debugText
) {
    std::shared_lock<std::shared_timed_mutex> composite(m_compositeMutex);
    m_presentationTime = presentationTime;
    m_targetTimestampNs = targetTimestampNs;
    m_FrameRender->Startup();

    m_FrameRender->RenderFrame(
        pTexture, bounds, poses, layerCount, recentering, targetTimestampNs, message, debugText
    );
    return true;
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
            // PyroWave signals this after the shared-texture copy, before the
            // GPU encode. Setting it again afterwards would race the next frame.
            bool released = false;
            m_videoEncoder->SetContextReleased([&] {
                released = true;
                m_encodeFinished.Set();
            });
            m_videoEncoder->Transmit(
                m_FrameRender->GetTexture().Get(),
                m_presentationTime,
                m_targetTimestampNs,
                m_scheduler.CheckIDRInsertion()
            );
            if (!released) {
                m_encodeFinished.Set();
            }
        } else {
            m_encodeFinished.Set();
        }
    }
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
