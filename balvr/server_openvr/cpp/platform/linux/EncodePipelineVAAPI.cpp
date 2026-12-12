#include "EncodePipelineVAAPI.h"
#include "BALVR-common/packet_types.h"
#include "VkContext.hpp"
#include "balvr_server/Logger.h"
#include "balvr_server/bindings.h"
#include "ffmpeg_helper.h"
#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstring>

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/opt.h>
}

namespace {

// Post-warp 1:1 foveal center size and midpoint along one axis (matches CenterRoiMap.cpp).
float roiCenterFraction(float center, float edge) {
    center = std::clamp(center, 0.05f, 1.0f);
    if (edge < 1.01f) {
        return center;
    }
    float scale = center + (1.0f - center) / edge;
    if (scale < 0.05f) {
        return center;
    }
    return std::clamp(center / scale, 0.05f, 1.0f);
}

float roiWarpedCenterMid(float center, float edge, float shift) {
    if (center <= 0.0f || center >= 1.0f) {
        return 0.5f;
    }
    if (edge < 1.01f) {
        return 0.5f + 0.5f * (1.0f - center) * shift;
    }
    float c0 = (1.0f - center) * 0.5f;
    float c2 = (edge - 1.0f) * center + 1.0f;
    float lo = c0 * (shift + 1.0f) / c2;
    float hi = c0 * (shift - 1.0f) / c2 + 1.0f;
    return (lo + hi) * 0.5f;
}

AVRegionOfInterest makeEyeRoiRect(
    int eyeIndex,
    bool perEyeStream,
    int frameWidth,
    int frameHeight,
    const float viewRatio[2],
    float midX,
    float midY,
    float halfW,
    float halfH,
    AVRational qoffset
) {
    const int eyeW = perEyeStream ? frameWidth : (frameWidth / 2);
    const float ratioX = viewRatio[0] > 0.05f ? viewRatio[0] : 1.0f;
    const float ratioY = viewRatio[1] > 0.05f ? viewRatio[1] : 1.0f;

    float vLeft = std::clamp(midX - halfW, 0.0f, 1.0f) * ratioX;
    float vRight = std::clamp(midX + halfW, 0.0f, 1.0f) * ratioX;
    float vTop = std::clamp(midY - halfH, 0.0f, 1.0f) * ratioY;
    float vBottom = std::clamp(midY + halfH, 0.0f, 1.0f) * ratioY;

    // Right eye is horizontally mirrored in the foveated texture (matches ffr.comp).
    if (eyeIndex == 1) {
        float mLeft = 1.0f - vRight;
        float mRight = 1.0f - vLeft;
        vLeft = mLeft;
        vRight = mRight;
    }

    const int xBase = perEyeStream ? 0 : (eyeIndex * eyeW);
    int left = xBase + static_cast<int>(std::floor(vLeft * eyeW));
    int right = xBase + static_cast<int>(std::ceil(vRight * eyeW));
    int top = static_cast<int>(std::floor(vTop * frameHeight));
    int bottom = static_cast<int>(std::ceil(vBottom * frameHeight));

    left = std::clamp(left, xBase, xBase + eyeW - 1);
    right = std::clamp(right, left + 1, xBase + eyeW);
    top = std::clamp(top, 0, frameHeight - 1);
    bottom = std::clamp(bottom, top + 1, frameHeight);

    AVRegionOfInterest roi {};
    roi.self_size = sizeof(AVRegionOfInterest);
    roi.top = top;
    roi.bottom = bottom;
    roi.left = left;
    roi.right = right;
    roi.qoffset = qoffset;
    return roi;
}

using balvr::Vendor;

const char* encoder(BALVR_CODEC codec) {
    switch (codec) {
    case BALVR_CODEC_H264:
        return "h264_vaapi";
    case BALVR_CODEC_HEVC:
        return "hevc_vaapi";
    case BALVR_CODEC_AV1:
        return "av1_vaapi";
    case BALVR_CODEC_PYROWAVE:
        break;
    }
    throw std::runtime_error("invalid codec " + std::to_string(codec));
}

// Map the vulkan frames to corresponding vaapi frames
AVFrame*
map_frame(AVBufferRef* hw_frames_ref, AVBufferRef* drm_device_ctx, balvr::VkFrame& input_frame) {
    auto frames_ctx = (AVHWFramesContext*)(hw_frames_ref->data);

    int err;
    AVBufferRef* drm_frames_ref = NULL;
    if (!(drm_frames_ref = av_hwframe_ctx_alloc(drm_device_ctx))) {
        av_buffer_unref(&hw_frames_ref);
        throw std::runtime_error("Failed to create vulkan frame context.");
    }
    AVHWFramesContext* drm_frames_ctx = (AVHWFramesContext*)(drm_frames_ref->data);
    drm_frames_ctx->format = AV_PIX_FMT_DRM_PRIME;
    drm_frames_ctx->sw_format = frames_ctx->sw_format;
    drm_frames_ctx->width = frames_ctx->width;
    drm_frames_ctx->height = frames_ctx->height;
    drm_frames_ctx->initial_pool_size = 0;
    if ((err = av_hwframe_ctx_init(drm_frames_ref)) < 0) {
        av_buffer_unref(&drm_frames_ref);
        av_buffer_unref(&hw_frames_ref);
        throw balvr::AvException("Failed to initialize DRM frame context:", err);
    }

    AVFrame* vk_frame = av_frame_alloc();
    AVFrame* mapped_frame = av_frame_alloc();
    if (!vk_frame || !mapped_frame) {
        av_frame_free(&vk_frame);
        av_frame_free(&mapped_frame);
        av_buffer_unref(&drm_frames_ref);
        av_buffer_unref(&hw_frames_ref);
        throw balvr::AvException("Failed to allocate DRM mapping frames:", AVERROR(ENOMEM));
    }
    mapped_frame->format = AV_PIX_FMT_VAAPI;
    mapped_frame->hw_frames_ctx = hw_frames_ref;
    vk_frame->width = frames_ctx->width;
    vk_frame->height = frames_ctx->height;
    vk_frame->hw_frames_ctx = drm_frames_ref;
    vk_frame->data[0] = (uint8_t*)(AVDRMFrameDescriptor*)input_frame;
    vk_frame->format = AV_PIX_FMT_DRM_PRIME;
    vk_frame->buf[0] = av_buffer_alloc(1);
    err = vk_frame->buf[0] ? av_hwframe_map(mapped_frame, vk_frame, AV_HWFRAME_MAP_READ)
                           : AVERROR(ENOMEM);
    av_frame_free(&vk_frame);

    if (err < 0) {
        av_frame_free(&mapped_frame);
        throw balvr::AvException("Failed to map Vulkan output for VAAPI:", err);
    }

    return mapped_frame;
}

// Last target the bitrate manager delivered; see initEncoding.
std::atomic<int64_t> last_known_bitrate_bps { 0 };

}

balvr::EncodePipelineVAAPI::EncodePipelineVAAPI(
    balvr::HWContext& vk_ctx,
    std::string devicePath,
    balvr::Vendor vendor,
    VkFrame& input_frame,
    uint32_t width,
    uint32_t height,
    int eyeIndex
)
    : eye_index(eyeIndex) {
    /* VAAPI Encoding pipeline
     * The encoding pipeline has 3 frame types:
     * - input vulkan frames, only used to initialize the mapped frames
     * - mapped frames, one per input frame, same format, and point to the same memory on the device
     * - encoder frame, with a format compatible with the encoder, created by the filter
     * Each frame type has a corresponding hardware frame context, the vulkan one is provided
     *
     * The pipeline is simply made of a scale_vaapi object, that does the conversion between formats
     * and the encoder that takes the converted frame and produces packets.
     */
    int err = av_hwdevice_ctx_create(&hw_ctx, AV_HWDEVICE_TYPE_VAAPI, devicePath.c_str(), NULL, 0);
    if (err < 0) {
        throw balvr::AvException("Failed to create a VAAPI device:", err);
    }

    drm_ctx = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_DRM);
    AVHWDeviceContext* hwctx = (AVHWDeviceContext*)drm_ctx->data;
    AVDRMDeviceContext* drmctx = (AVDRMDeviceContext*)hwctx->hwctx;
    drmctx->fd = -1;
    err = av_hwdevice_ctx_init(drm_ctx);
    if (err < 0) {
        throw balvr::AvException("Failed to create DRM device:", err);
    }

    const auto* settings = Settings_Instance();

    auto codec_id = BALVR_CODEC(settings->m_codec);
    const char* encoder_name = encoder(codec_id);
    const AVCodec* codec = avcodec_find_encoder_by_name(encoder_name);
    if (codec == nullptr) {
        throw std::runtime_error(std::string("Failed to find encoder ") + encoder_name);
    }

    encoder_ctx = avcodec_alloc_context3(codec);
    if (not encoder_ctx) {
        throw std::runtime_error("failed to allocate VAAPI encoder");
    }

    const auto& amf = settings->m_amf;
    encoder_ctx->gop_size = (amf.gopSize > 0) ? static_cast<int>(amf.gopSize) : INT_MAX;

    switch (codec_id) {
    case BALVR_CODEC_H264:
        switch (settings->m_h264Profile) {
        case BALVR_H264_PROFILE_BASELINE:
            encoder_ctx->profile = AV_PROFILE_H264_BASELINE;
            break;
        case BALVR_H264_PROFILE_MAIN:
            encoder_ctx->profile = AV_PROFILE_H264_MAIN;
            break;
        default:
        case BALVR_H264_PROFILE_HIGH:
            encoder_ctx->profile = AV_PROFILE_H264_HIGH;
            break;
        }

        switch (settings->m_entropyCoding) {
        case BALVR_CABAC:
            av_opt_set(encoder_ctx->priv_data, "coder", "ac", 0);
            break;
        case BALVR_CAVLC:
            av_opt_set(encoder_ctx->priv_data, "coder", "vlc", 0);
            break;
        }

        break;
    case BALVR_CODEC_HEVC:
        encoder_ctx->profile = Settings_Instance()->m_use10bitEncoder ? AV_PROFILE_HEVC_MAIN_10
                                                                      : AV_PROFILE_HEVC_MAIN;
        encoder_ctx->gop_size = (amf.gopSize > 0) ? static_cast<int>(amf.gopSize) : INT16_MAX;
        if (amf.hevcTier == 0) {
            av_opt_set(encoder_ctx->priv_data, "tier", "main", 0);
        } else if (amf.hevcTier == 1 || settings->m_decoderMaxLevel == 0
                   || settings->m_decoderHighTier) {
            av_opt_set(encoder_ctx->priv_data, "tier", "high", 0);
        }
        break;
    case BALVR_CODEC_AV1:
        encoder_ctx->profile = AV_PROFILE_AV1_MAIN;
        break;
    case BALVR_CODEC_PYROWAVE:
        break;
    }

    if (amf.profileLevel >= 0) {
        encoder_ctx->level = static_cast<int>(amf.profileLevel);
    }
    if (amf.hevcGopsPerIdr >= 0) {
        av_opt_set_int(encoder_ctx->priv_data, "idr_interval", amf.hevcGopsPerIdr, 0);
    }
    if (amf.maxAuSize > 0) {
        av_opt_set_int(encoder_ctx->priv_data, "max_frame_size", std::max<int64_t>(1, amf.maxAuSize / 8), 0);
    }
    if (amf.slicesPerFrame > 1) {
        encoder_ctx->slices = static_cast<int>(amf.slicesPerFrame);
    }

    // Rate control: honor AMF override when non-default, otherwise use shared CBR/VBR setting.
    const char* rcModeStr = "CBR";
    switch (amf.rateControlMethod) {
    case 1: // ConstantQp
        rcModeStr = "CQP";
        break;
    case 2: // Cbr
    case 7: // HighQualityCbr
        rcModeStr = "CBR";
        break;
    case 3: // PeakConstrainedVbr
    case 4: // LatencyConstrainedVbr
    case 6: // HighQualityVbr
        rcModeStr = "VBR";
        break;
    case 5: // QualityVbr
        rcModeStr = "QVBR";
        break;
    case 0: // Default
    default:
        rcModeStr = (settings->m_rateControlMode == BALVR_VBR) ? "VBR" : "CBR";
        break;
    }
    av_opt_set(encoder_ctx->priv_data, "rc_mode", rcModeStr, 0);

    if (amf.rateControlMethod == 1) {
        int64_t const qp = (amf.qpP >= 0) ? amf.qpP : amf.qpI;
        if (qp >= 0 && qp <= 52) {
            av_opt_set_int(encoder_ctx->priv_data, "qp", qp, 0);
        }
    } else if (amf.rateControlMethod == 5 && amf.qvbrQualityLevel >= 1
               && amf.qvbrQualityLevel <= 51) {
        encoder_ctx->global_quality = static_cast<int>(amf.qvbrQualityLevel);
    }

    int64_t const minQp = (amf.minQpP >= 0) ? amf.minQpP : amf.minQp;
    int64_t const maxQp = (amf.maxQpP >= 0) ? amf.maxQpP : amf.maxQp;
    if (minQp >= 0 && minQp <= 51) {
        encoder_ctx->qmin = static_cast<int>(minQp);
    }
    if (maxQp >= 0 && maxQp <= 51) {
        encoder_ctx->qmax = static_cast<int>(maxQp);
    }

    av_opt_set_int(encoder_ctx->priv_data, "filler_data", settings->m_fillerData, 0);

    encoder_ctx->width = width;
    encoder_ctx->height = height;
    encoder_ctx->time_base = { 1, (int)1e9 };
    encoder_ctx->sample_aspect_ratio = AVRational { 1, 1 };
    encoder_ctx->pix_fmt = AV_PIX_FMT_VAAPI;
    encoder_ctx->max_b_frames = (amf.bPicPattern >= 0) ? static_cast<int>(amf.bPicPattern) : 0;
    encoder_ctx->color_range = AVCOL_RANGE_JPEG;
    if (settings->m_enableHdr) {
        encoder_ctx->color_primaries = AVCOL_PRI_BT2020;
        encoder_ctx->color_trc = AVCOL_TRC_SMPTE2084;
        encoder_ctx->colorspace = AVCOL_SPC_BT2020_NCL;
    } else {
        encoder_ctx->color_primaries = AVCOL_PRI_BT709;
        encoder_ctx->color_trc = AVCOL_TRC_IEC61966_2_1;
        encoder_ctx->colorspace = AVCOL_SPC_BT709;
    }

    // The manager reports a target only once per change, so a rebuild mid
    // session has to reuse the last one. Per-eye streams each get half of the
    // total stream bitrate.
    auto params = GetDynamicEncoderParams();
    int64_t const prevKnown = last_known_bitrate_bps.load(std::memory_order_relaxed);
    if (!params.updated || params.bitrate_bps <= 0) {
        params.bitrate_bps = prevKnown > 0 ? prevKnown : 30'000'000;
    } else if (eye_index >= 0) {
        params.bitrate_bps = std::max<uint64_t>(1, params.bitrate_bps / 2);
    }
    params.updated = true;
    params.framerate = settings->m_refreshRate;
    Info("VAAPI init bitrate (eye=%d): %.1f Mbps\n", eye_index, params.bitrate_bps / 1e6);
    SetParams(params);

    vlVaQualityBits quality = {};
    quality.valid_setting = 1;
    quality.vbaq_mode = settings->m_enableVbaq ? 1 : 0;
    if (codec_id == BALVR_CODEC_AV1 && amf.av1AqMode >= 0) {
        quality.vbaq_mode = amf.av1AqMode > 0 ? 1 : 0;
    }
    if (amf.preencode == 1 || (amf.preencode == -1 && settings->m_enableAmfPreAnalysis)) {
        quality.pre_encode_mode = 1;
    }
    int effectivePreset = settings->m_encoderQualityPreset;
    if (amf.qualityPreset == 1) {
        effectivePreset = BALVR_BALANCED;
    } else if (amf.qualityPreset == 2) {
        effectivePreset = BALVR_SPEED;
    } else if (amf.qualityPreset == 3) {
        effectivePreset = BALVR_QUALITY;
    } else if (amf.qualityPreset == 4) {
        effectivePreset = BALVR_QUALITY;
        if (amf.preencode != 0) {
            quality.pre_encode_mode = 1;
        }
    }
    switch (effectivePreset) {
    case BALVR_QUALITY:
        if (vendor == Vendor::Amd) {
            quality.preset_mode = PRESET_MODE_QUALITY;
            encoder_ctx->compression_level = quality.quality;
        } else if (vendor == Vendor::Intel) {
            encoder_ctx->compression_level = 1;
        }
        break;
    case BALVR_BALANCED:
        if (vendor == Vendor::Amd) {
            quality.preset_mode = PRESET_MODE_BALANCE;
            encoder_ctx->compression_level = quality.quality;
        } else if (vendor == Vendor::Intel) {
            encoder_ctx->compression_level = 4;
        }
        break;
    case BALVR_SPEED:
    default:
        if (vendor == Vendor::Amd) {
            quality.preset_mode = PRESET_MODE_SPEED;
            encoder_ctx->compression_level = quality.quality;
        } else if (vendor == Vendor::Intel) {
            encoder_ctx->compression_level = 7;
        }
        break;
    }

    av_opt_set_int(encoder_ctx->priv_data, "async_depth", 1, 0);

    AVBufferRef* hw_frames_ref;
    if (!(hw_frames_ref = av_hwframe_ctx_alloc(hw_ctx))) {
        throw std::runtime_error("Failed to create VAAPI frame context.");
    }

    auto frames_ctx = (AVHWFramesContext*)(hw_frames_ref->data);
    frames_ctx->format = AV_PIX_FMT_VAAPI;
    frames_ctx->sw_format = input_frame.avFormat();
    frames_ctx->width = input_frame.imageInfo().extent.width;
    frames_ctx->height = input_frame.imageInfo().extent.height;
    frames_ctx->initial_pool_size = 1;
    if ((err = av_hwframe_ctx_init(hw_frames_ref)) < 0) {
        av_buffer_unref(&hw_frames_ref);
        throw balvr::AvException("Failed to initialize VAAPI frame context:", err);
    }

    encoder_frame = av_frame_alloc();
    // Every vendor maps the renderer's output image. Importing a VA surface instead left the
    // encoder reading a surface the renderer never wrote to.
    mapped_frame = map_frame(hw_frames_ref, drm_ctx, input_frame);

    filter_graph = avfilter_graph_alloc();

    AVFilterInOut* outputs = avfilter_inout_alloc();
    AVFilterInOut* inputs = avfilter_inout_alloc();

    // TODO: Respect colorspace
    std::stringstream buffer_filter_args;
    buffer_filter_args << "video_size=" << mapped_frame->width << "x" << mapped_frame->height;
    buffer_filter_args << ":time_base=" << encoder_ctx->time_base.num << "/"
                       << encoder_ctx->time_base.den;
    filter_in = avfilter_graph_alloc_filter(filter_graph, avfilter_get_by_name("buffer"), "in");
    if (!filter_in) {
        throw std::runtime_error("filter_in allocation failed");
    }
    AVBufferSrcParameters* par = av_buffersrc_parameters_alloc();
    par->format = mapped_frame->format;
    par->hw_frames_ctx = av_buffer_ref(mapped_frame->hw_frames_ctx);
    av_buffersrc_parameters_set(filter_in, par);
    av_free(par);
    if ((err = avfilter_init_str(filter_in, buffer_filter_args.str().c_str()))) {
        throw balvr::AvException("filter_in creation failed:", err);
    }

    if ((err = avfilter_graph_create_filter(
             &filter_out, avfilter_get_by_name("buffersink"), "out", NULL, NULL, filter_graph
         ))) {
        throw balvr::AvException("filter_out creation failed:", err);
    }

    outputs->name = av_strdup("in");
    outputs->filter_ctx = filter_in;
    outputs->pad_idx = 0;
    outputs->next = NULL;

    inputs->name = av_strdup("out");
    inputs->filter_ctx = filter_out;
    inputs->pad_idx = 0;
    inputs->next = NULL;

    std::string filters = "scale_vaapi=w=" + std::to_string(width) + ":h=" + std::to_string(height)
        + ":out_range=full:out_color_matrix="
        + (settings->m_enableHdr ? "bt2020nc" : "bt709") + ":format=";
    if ((Settings_Instance()->m_codec == BALVR_CODEC_HEVC
         || Settings_Instance()->m_codec == BALVR_CODEC_AV1)
        && Settings_Instance()->m_use10bitEncoder) {
        filters += "p010";
    } else {
        filters += "nv12";
    }
    if ((err = avfilter_graph_parse_ptr(filter_graph, filters.c_str(), &inputs, &outputs, NULL))
        < 0) {
        throw balvr::AvException("avfilter_graph_parse_ptr failed:", err);
    }

    avfilter_inout_free(&outputs);
    avfilter_inout_free(&inputs);

    for (unsigned i = 0; i < filter_graph->nb_filters; ++i) {
        filter_graph->filters[i]->hw_device_ctx = av_buffer_ref(hw_ctx);
    }

    if ((err = avfilter_graph_config(filter_graph, NULL))) {
        throw balvr::AvException("avfilter_graph_config failed:", err);
    }

    AVBufferRef* out_hw_frames = av_buffersink_get_hw_frames_ctx(filter_out);
    if (!out_hw_frames) {
        throw std::runtime_error("Failed to get hw_frames_ctx from buffersink. scale_vaapi failed "
                                 "to output a hardware frame.");
    }

    encoder_ctx->hw_frames_ctx = av_buffer_ref(out_hw_frames);
    if (!encoder_ctx->hw_frames_ctx) {
        throw balvr::AvException("Failed to reference VAAPI output frames:", AVERROR(ENOMEM));
    }

    err = avcodec_open2(encoder_ctx, codec, NULL);
    if (err < 0 && codec_id == BALVR_CODEC_HEVC
        && (settings->m_decoderMaxLevel == 0 || settings->m_decoderHighTier)) {
        Warn("VAAPI HEVC High Tier open failed (%d); falling back to Main Tier\n", err);
        av_opt_set(encoder_ctx->priv_data, "tier", "main", 0);
        err = avcodec_open2(encoder_ctx, codec, NULL);
    }
    if (err < 0) {
        throw balvr::AvException("Cannot open video encoder codec:", err);
    }
}

balvr::EncodePipelineVAAPI::~EncodePipelineVAAPI() {
    // Do not call avcodec_send_frame(encoder_ctx, nullptr) here: if the encoder errored or
    // never completed initialization, FFmpeg's hw_base_encode_send_frame can SIGSEGV on flush,
    // and we discard any remaining packets on teardown anyway. avcodec_free_context safely
    // closes VA-API surfaces and buffers.
    avcodec_free_context(&encoder_ctx);
    avfilter_graph_free(&filter_graph);
    av_frame_free(&mapped_frame);
    av_frame_free(&encoder_frame);
    av_buffer_unref(&hw_ctx);
    av_buffer_unref(&drm_ctx);
}

void balvr::EncodePipelineVAAPI::UpdateEyeCenterRoi(const float shifts[2][2]) {
    std::memcpy(roi_center_shifts, shifts, sizeof(roi_center_shifts));
    has_roi_shifts = true;
}

void balvr::EncodePipelineVAAPI::PushFrame(uint64_t targetTimestampNs, bool idr) {
    timestamp.cpu = std::chrono::duration_cast<std::chrono::nanoseconds>(
                        std::chrono::steady_clock::now().time_since_epoch()
    )
                        .count();
    int err = av_buffersrc_add_frame_flags(
        filter_in, mapped_frame, AV_BUFFERSRC_FLAG_PUSH | AV_BUFFERSRC_FLAG_KEEP_REF
    );
    if (err != 0) {
        throw balvr::AvException("av_buffersrc_add_frame failed", err);
    }
    err = av_buffersink_get_frame(filter_out, encoder_frame);
    if (err != 0) {
        throw balvr::AvException("av_buffersink_get_frame failed", err);
    }

    const auto* settings = Settings_Instance();
    if (settings->m_enableFoveatedEncoding && settings->m_amf.centerBitratePriority
        && encoder_ctx->width >= 2 && encoder_ctx->height >= 2) {
        const auto& fov = settings->m_foveatedEncoding;
        const float (*shifts)[2] = has_roi_shifts ? roi_center_shifts : fov.centerShifts;
        const float fracX = roiCenterFraction(fov.centerSize[0], fov.edgeRatio[0]);
        const float fracY = roiCenterFraction(fov.centerSize[1], fov.edgeRatio[1]);
        const float coreHalfX = fracX * 0.5f;
        const float coreHalfY = fracY * 0.5f;
        const float ringHalfX = std::min(fracX, 1.0f);
        const float ringHalfY = std::min(fracY, 1.0f);

        // Overlapping ROIs: FFmpeg vaapi_encode gives priority to earlier entries, so list the
        // 1:1 foveal core(s) (-6 QP) first, followed by the transition ring(s) (-2 QP).
        const bool perEye = (eye_index == 0 || eye_index == 1);
        const int roiCount = perEye ? 2 : 4;
        AVFrameSideData* sd = av_frame_new_side_data(
            encoder_frame, AV_FRAME_DATA_REGIONS_OF_INTEREST, roiCount * sizeof(AVRegionOfInterest)
        );
        if (sd) {
            auto* rois = reinterpret_cast<AVRegionOfInterest*>(sd->data);
            if (perEye) {
                const float midX
                    = roiWarpedCenterMid(fov.centerSize[0], fov.edgeRatio[0], shifts[eye_index][0]);
                const float midY
                    = roiWarpedCenterMid(fov.centerSize[1], fov.edgeRatio[1], shifts[eye_index][1]);
                rois[0] = makeEyeRoiRect(
                    eye_index,
                    true,
                    encoder_ctx->width,
                    encoder_ctx->height,
                    fov.viewRatio,
                    midX,
                    midY,
                    coreHalfX,
                    coreHalfY,
                    AVRational { -6, 51 }
                );
                rois[1] = makeEyeRoiRect(
                    eye_index,
                    true,
                    encoder_ctx->width,
                    encoder_ctx->height,
                    fov.viewRatio,
                    midX,
                    midY,
                    ringHalfX,
                    ringHalfY,
                    AVRational { -2, 51 }
                );
            } else {
                for (int eye = 0; eye < 2; ++eye) {
                    const float midX
                        = roiWarpedCenterMid(fov.centerSize[0], fov.edgeRatio[0], shifts[eye][0]);
                    const float midY
                        = roiWarpedCenterMid(fov.centerSize[1], fov.edgeRatio[1], shifts[eye][1]);
                    rois[eye] = makeEyeRoiRect(
                        eye,
                        false,
                        encoder_ctx->width,
                        encoder_ctx->height,
                        fov.viewRatio,
                        midX,
                        midY,
                        coreHalfX,
                        coreHalfY,
                        AVRational { -6, 51 }
                    );
                    rois[2 + eye] = makeEyeRoiRect(
                        eye,
                        false,
                        encoder_ctx->width,
                        encoder_ctx->height,
                        fov.viewRatio,
                        midX,
                        midY,
                        ringHalfX,
                        ringHalfY,
                        AVRational { -2, 51 }
                    );
                }
            }
        }
    }

    encoder_frame->pict_type = idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    encoder_frame->pts = targetTimestampNs;

    if ((err = avcodec_send_frame(encoder_ctx, encoder_frame)) < 0) {
        throw balvr::AvException("avcodec_send_frame failed: ", err);
    }
    av_frame_unref(encoder_frame);
}

void balvr::EncodePipelineVAAPI::SetParams(FfiDynamicEncoderParams params) {
    if (!params.updated) {
        return;
    }
    // Survives encoder rebuilds; see the note on the variable.
    last_known_bitrate_bps.store(params.bitrate_bps, std::memory_order_relaxed);
    const auto& amf = Settings_Instance()->m_amf;
    encoder_ctx->bit_rate = params.bitrate_bps;
    encoder_ctx->framerate = AVRational { int(params.framerate * 1000), 1000 };
    // Default 1.1x single-frame VBV (matches Windows AMF AmfVbvBufferSize), or AMF override.
    double const vbvFrames = (amf.vbvBufferHundredths > 0)
        ? (static_cast<double>(amf.vbvBufferHundredths) / 100.0)
        : 1.1;
    encoder_ctx->rc_buffer_size
        = static_cast<int64_t>(encoder_ctx->bit_rate / params.framerate * vbvFrames);
    encoder_ctx->rc_max_rate = (amf.peakBitratePercent > 0)
        ? static_cast<int64_t>(encoder_ctx->bit_rate * (amf.peakBitratePercent / 100.0))
        : encoder_ctx->bit_rate;
    int64_t const fullness = (amf.initialVbvFullness >= 0 && amf.initialVbvFullness <= 64)
        ? amf.initialVbvFullness
        : 64;
    encoder_ctx->rc_initial_buffer_occupancy = encoder_ctx->rc_buffer_size * fullness / 64;

    if (Settings_Instance()->m_amdBitrateCorruptionFix) {
        RequestIDR();
    }
}
