#ifdef BALVR_GPL

#include "VideoEncoderSW.h"

#include "balvr_server/Logger.h"
#include "balvr_server/Utils.h"
#include "balvr_server/bindings.h"

#include <algorithm>
#include <array>
#include <iostream>
#include <string>

VideoEncoderSW::VideoEncoderSW(std::shared_ptr<CD3DRender> d3dRender, int width, int height)
    : m_d3dRender(d3dRender)
    , m_codec(static_cast<BALVR_CODEC>(Settings_Instance()->m_codec))
    , m_refreshRate(Settings_Instance()->m_refreshRate)
    , m_renderWidth(width)
    , m_renderHeight(height)
    , m_bitrateInMBits(30) {
    // #ifdef BALVR_DEBUG_LOG
    //     av_log_set_level(AV_LOG_DEBUG);
    //     av_log_set_callback(LibVALog);
    //     Debug("Set FFMPEG/LibAV to debug logging");
    // #endif
}

VideoEncoderSW::~VideoEncoderSW() {
    if (m_codecContext) {
        Shutdown();
    }
}

void VideoEncoderSW::LibVALog(void* v, int level, const char* data, va_list va) {
    const char* prefix = "[libav]: ";
    std::stringstream sstream;
    sstream << prefix << data;
    vprintf(sstream.str().c_str(), va);
}

void VideoEncoderSW::Initialize() {
    int err;
    Debug("Initializing VideoEncoderSW.\n");

    const auto* settings = Settings_Instance();

    // Query codec
    AVCodecID codecId = ToFFMPEGCodec(m_codec);
    if (!codecId)
        throw MakeException("Invalid requested codec %d", m_codec);

    const AVCodec* codec = avcodec_find_encoder(codecId);
    if (codec == NULL)
        throw MakeException("Could not find codec id %d", codecId);

    // Initialize CodecContext
    m_codecContext = avcodec_alloc_context3(codec);
    if (m_codecContext == NULL)
        throw MakeException("Failed to allocate encoder id %d", codecId);

    // Set codec settings
    AVDictionary* opt = NULL;
    av_dict_set(&opt, "forced-idr", "1", 0);
    av_dict_set(&opt, "preset", "ultrafast", 0);
    av_dict_set(&opt, "tune", "zerolatency", 0);

    if (m_codec == BALVR_CODEC_H264) {
        switch (settings->m_h264Profile) {
        case BALVR_H264_PROFILE_BASELINE:
            m_codecContext->profile = AV_PROFILE_H264_BASELINE;
            break;
        case BALVR_H264_PROFILE_MAIN:
            m_codecContext->profile = AV_PROFILE_H264_MAIN;
            break;
        default:
            m_codecContext->profile =
                settings->m_use10bitEncoder ? AV_PROFILE_H264_HIGH_10 : AV_PROFILE_H264_HIGH;
            break;
        }
        av_dict_set(&opt, "coder", settings->m_entropyCoding == BALVR_CABAC ? "ac" : "vlc", 0);
    }

    m_codecContext->width = m_renderWidth;
    m_codecContext->height = m_renderHeight;
    m_codecContext->time_base = AVRational { 1, (int)(1e9) };
    m_codecContext->framerate = AVRational { settings->m_refreshRate, 1 };
    m_codecContext->sample_aspect_ratio = AVRational { 1, 1 };
    m_codecContext->pix_fmt
        = settings->m_use10bitEncoder ? AV_PIX_FMT_YUV420P10 : AV_PIX_FMT_YUV420P;
    m_codecContext->color_range = AVCOL_RANGE_JPEG;
    if (settings->m_enableHdr) {
        m_codecContext->color_primaries = AVCOL_PRI_BT2020;
        m_codecContext->color_trc = AVCOL_TRC_GAMMA22;
        m_codecContext->colorspace = AVCOL_SPC_BT2020_NCL;
    } else {
        m_codecContext->color_primaries = AVCOL_PRI_BT709;
        m_codecContext->color_trc = AVCOL_TRC_GAMMA22;
        m_codecContext->colorspace = AVCOL_SPC_BT709;
    }
    m_codecContext->max_b_frames = 0;
    m_codecContext->gop_size = INT_MAX;
    m_codecContext->bit_rate = m_bitrateInMBits * 1'000'000L;
    m_codecContext->rc_buffer_size = m_codecContext->bit_rate / settings->m_refreshRate * 1.1;
    switch (settings->m_rateControlMode) {
    case BALVR_CBR:
        if (settings->m_fillerData) {
            av_dict_set(&opt, "nal-hrd", "cbr", 0);
        }
        break;
    case BALVR_VBR:
        av_dict_set(&opt, "nal-hrd", "vbr", 0);
        break;
    }
    m_codecContext->rc_max_rate = m_codecContext->bit_rate;
    m_codecContext->thread_count = settings->m_swThreadCount;

    err = avcodec_open2(m_codecContext, codec, &opt);
    av_dict_free(&opt);
    if (err)
        throw MakeException("Cannot open video encoder codec: %d", err);

    m_packet = av_packet_alloc();
    m_encoderFrame = av_frame_alloc();
    if (!m_packet || !m_encoderFrame) {
        throw MakeException("Failed to allocate software encoding buffers");
    }
    m_encoderFrame->width = m_codecContext->width;
    m_encoderFrame->height = m_codecContext->height;
    m_encoderFrame->format = m_codecContext->pix_fmt;
    if ((err = av_frame_get_buffer(m_encoderFrame, 0)))
        throw MakeException("Error when allocating encoder frame: %d", err);

    Debug("Successfully initialized VideoEncoderSW");
}

void VideoEncoderSW::Shutdown() {
    Debug("Shutting down VideoEncoderSW.\n");

    av_packet_free(&m_packet);
    av_frame_free(&m_encoderFrame);

    avcodec_free_context(&m_codecContext);
    sws_freeContext(m_scalerContext);
    m_scalerContext = nullptr;

    Debug("Successfully shutdown VideoEncoderSW.\n");
}

void VideoEncoderSW::Transmit(
    ID3D11Texture2D* pTexture, uint64_t presentationTime, uint64_t targetTimestampNs, bool insertIDR
) {
    // Handle bitrate changes
    auto params = GetDynamicEncoderParams();
    if (params.updated) {
        m_codecContext->bit_rate = params.bitrate_bps;
        m_codecContext->framerate = AVRational { (int)params.framerate, 1 };
        m_codecContext->rc_buffer_size = m_codecContext->bit_rate / params.framerate * 1.1;
        m_codecContext->rc_max_rate = m_codecContext->bit_rate;
    }

    // Setup staging texture if not defined yet or if input dimensions/format changed.
    D3D11_TEXTURE2D_DESC inputDesc {};
    pTexture->GetDesc(&inputDesc);
    if (!m_stagingTex || m_stagingTexDesc.Width != inputDesc.Width
        || m_stagingTexDesc.Height != inputDesc.Height
        || m_stagingTexDesc.Format != inputDesc.Format) {
        m_stagingTex.Reset();
        if (m_scalerContext) {
            sws_freeContext(m_scalerContext);
            m_scalerContext = nullptr;
        }
        HRESULT hr = SetupStagingTexture(pTexture);
        if (FAILED(hr)) {
            Error("Failed to create staging texture: %p %ls", hr, GetErrorStr(hr).c_str());
            return;
        }
        Debug("Success in creating staging texture");
    }

    // Copy texture and map it to memory
    /// SteamVR crashes if the swapchain textures are set to staging, which is needed to be read by
    /// the CPU. Unless there's another solution we have to copy the texture every time, which is
    /// gonna be another performance hit.
    HRESULT hr = CopyTexture(pTexture);
    if (FAILED(hr)) {
        Error("Failed to copy texture to staging: %p %ls", hr, GetErrorStr(hr).c_str());
        return;
    }

    struct ScopedStagingUnmap {
        ID3D11DeviceContext* ctx;
        ID3D11Resource* res;
        ~ScopedStagingUnmap() {
            if (ctx && res) {
                ctx->Unmap(res, 0);
            }
        }
    };
    ScopedStagingUnmap unmapGuard { m_d3dRender->GetContext(), m_stagingTex.Get() };

    AVPixelFormat inputFormat = AV_PIX_FMT_RGBA;
    if (m_stagingTexDesc.Format == DXGI_FORMAT_NV12) {
        inputFormat = AV_PIX_FMT_NV12;
    } else if (m_stagingTexDesc.Format == DXGI_FORMAT_P010) {
        inputFormat = AV_PIX_FMT_P010LE;
    }

    // Setup software scaler if not defined yet; we can only define it here as we now have the
    // texture's size
    if (!m_scalerContext) {
        m_scalerContext = sws_getContext(
            m_stagingTexDesc.Width,
            m_stagingTexDesc.Height,
            inputFormat,
            m_codecContext->width,
            m_codecContext->height,
            m_codecContext->pix_fmt,
            SWS_BILINEAR,
            NULL,
            NULL,
            NULL
        );
        if (!m_scalerContext) {
            Error("Couldn't initialize SWScaler.");
            return;
        }
        Debug("Successfully initialized SWScaler.");
    }

    int err = av_frame_make_writable(m_encoderFrame);
    if (err < 0) {
        Error("Failed to make software encoder frame writable: %d", err);
        return;
    }

    const auto* luma = static_cast<const uint8_t*>(m_stagingTexMap.pData);
    const int pitch = static_cast<int>(m_stagingTexMap.RowPitch);
    const uint8_t* planes[4] = { luma };
    int strides[4] = { pitch };
    if (inputFormat == AV_PIX_FMT_NV12 || inputFormat == AV_PIX_FMT_P010LE) {
        planes[1] = luma + size_t(pitch) * m_stagingTexDesc.Height;
        strides[1] = pitch;
    }
    const int rows = sws_scale(
        m_scalerContext, planes, strides, 0, m_stagingTexDesc.Height,
        m_encoderFrame->data, m_encoderFrame->linesize
    );
    unmapGuard.ctx->Unmap(unmapGuard.res, 0);
    unmapGuard.res = nullptr;
    if (rows != m_encoderFrame->height) {
        Error("SWScale did not produce a complete frame: %d rows", rows);
        return;
    }

    // Send frame for encoding
    m_encoderFrame->pict_type = insertIDR ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    m_encoderFrame->pts = targetTimestampNs;

    if ((err = avcodec_send_frame(m_codecContext, m_encoderFrame)) < 0) {
        Error("Encoding frame failed: err code %d", err);
        return;
    }
    // Debug("Send frame succeeded.");

    // Retrieve frames from encoding and send them until buffer is emptied
    while ((err = avcodec_receive_packet(m_codecContext, m_packet)) == 0) {
        bool isIdr = (m_packet->flags & AV_PKT_FLAG_KEY) != 0;
        ParseFrameNals(
            m_codec, m_packet->data, m_packet->size, m_packet->pts, isIdr, true, EyeIndex()
        );
        av_packet_unref(m_packet);
    }
    if (err == AVERROR(EINVAL)) {
        Error("Received encoded frame failed: err code %d", err);
    }
}

HRESULT VideoEncoderSW::SetupStagingTexture(ID3D11Texture2D* pTexture) {
    D3D11_TEXTURE2D_DESC desc;
    pTexture->GetDesc(&desc);
    m_stagingTexDesc.Width = desc.Width;
    m_stagingTexDesc.Height = desc.Height;
    m_stagingTexDesc.MipLevels = desc.MipLevels;
    m_stagingTexDesc.ArraySize = desc.ArraySize;
    m_stagingTexDesc.Format = desc.Format;
    m_stagingTexDesc.SampleDesc = desc.SampleDesc;
    m_stagingTexDesc.Usage = D3D11_USAGE_STAGING;
    m_stagingTexDesc.BindFlags = 0;
    m_stagingTexDesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    m_stagingTexDesc.MiscFlags = 0;

    return m_d3dRender->GetDevice()->CreateTexture2D(&m_stagingTexDesc, nullptr, &m_stagingTex);
}

HRESULT VideoEncoderSW::CopyTexture(ID3D11Texture2D* pTexture) {
    m_d3dRender->GetContext()->CopyResource(m_stagingTex.Get(), pTexture);
    return m_d3dRender->GetContext()->Map(
        m_stagingTex.Get(), 0, D3D11_MAP_READ, 0, &m_stagingTexMap
    );
}

AVCodecID VideoEncoderSW::ToFFMPEGCodec(BALVR_CODEC codec) {
    switch (codec) {
    case BALVR_CODEC_H264:
        return AV_CODEC_ID_H264;
    case BALVR_CODEC_HEVC:
        return AV_CODEC_ID_HEVC;
    case BALVR_CODEC_AV1:
        return AV_CODEC_ID_AV1;
    default:
        return AV_CODEC_ID_NONE;
    }
}

#endif // BALVR_GPL
