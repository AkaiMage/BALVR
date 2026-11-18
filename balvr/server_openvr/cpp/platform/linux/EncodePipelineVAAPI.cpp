#include "EncodePipelineVAAPI.h"
#include "BALVR-common/packet_types.h"
#include "VkContext.hpp"
#include "balvr_server/Logger.h"
#include "balvr_server/bindings.h"
#include "ffmpeg_helper.h"
#include <chrono>

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/hwcontext.h>
#include <libavutil/opt.h>
}

namespace {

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
int64_t last_known_bitrate_bps = 0;

}

balvr::EncodePipelineVAAPI::EncodePipelineVAAPI(
    balvr::HWContext& vk_ctx,
    std::string devicePath,
    balvr::Vendor vendor,
    VkFrame& input_frame,
    uint32_t width,
    uint32_t height
) {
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

    encoder_ctx->gop_size = INT_MAX;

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
        encoder_ctx->gop_size = INT16_MAX;
        break;
    case BALVR_CODEC_AV1:
        encoder_ctx->profile = AV_PROFILE_AV1_MAIN;
        break;
    case BALVR_CODEC_PYROWAVE:
        break;
    }

    switch (settings->m_rateControlMode) {
    case BALVR_VBR:
        av_opt_set(encoder_ctx->priv_data, "rc_mode", "VBR", 0);
        break;
    case BALVR_CBR:
    default:
        av_opt_set(encoder_ctx->priv_data, "rc_mode", "CBR", 0);
        break;
    }

    av_opt_set_int(encoder_ctx->priv_data, "filler_data", settings->m_fillerData, 0);

    encoder_ctx->width = width;
    encoder_ctx->height = height;
    encoder_ctx->time_base = { 1, (int)1e9 };
    encoder_ctx->sample_aspect_ratio = AVRational { 1, 1 };
    encoder_ctx->pix_fmt = AV_PIX_FMT_VAAPI;
    encoder_ctx->max_b_frames = 0;
    encoder_ctx->color_range = AVCOL_RANGE_JPEG;
    encoder_ctx->color_primaries = AVCOL_PRI_BT709;
    encoder_ctx->color_trc = AVCOL_TRC_IEC61966_2_1;
    encoder_ctx->colorspace = AVCOL_SPC_BT709;

    // The manager reports a target only once per change, so a rebuild mid
    // session has to reuse the last one.
    auto params = GetDynamicEncoderParams();
    if (!params.updated || params.bitrate_bps <= 0) {
        params.bitrate_bps = last_known_bitrate_bps > 0 ? last_known_bitrate_bps : 30'000'000;
    }
    params.updated = true;
    params.framerate = settings->m_refreshRate;
    Info("VAAPI init bitrate: %.1f Mbps\n", params.bitrate_bps / 1e6);
    SetParams(params);

    vlVaQualityBits quality = {};
    quality.vbaq_mode
        = Settings_Instance()
              ->m_enableVbaq; // No noticable performance difference and should improve subjective
                              // quality by allocating more bits to smooth areas
    switch (settings->m_encoderQualityPreset) {
    case BALVR_QUALITY:
        if (vendor == Vendor::Amd) {
            quality.preset_mode = PRESET_MODE_QUALITY;
            encoder_ctx->compression_level
                = quality.quality; // (QUALITY preset, no pre-encoding, vbaq)
        } else if (vendor == Vendor::Intel) {
            encoder_ctx->compression_level = 1;
        }
        break;
    case BALVR_BALANCED:
        if (vendor == Vendor::Amd) {
            quality.preset_mode = PRESET_MODE_BALANCE;
            encoder_ctx->compression_level
                = quality.quality; // (BALANCE preset, no pre-encoding, vbaq)
        } else if (vendor == Vendor::Intel) {
            encoder_ctx->compression_level = 4;
        }
        break;
    case BALVR_SPEED:
    default:
        if (vendor == Vendor::Amd) {
            quality.preset_mode = PRESET_MODE_SPEED;
            encoder_ctx->compression_level
                = quality.quality; // (speed preset, no pre-encoding, vbaq)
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
        + ":out_range=full:out_color_matrix=bt709:format=";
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
    if (err < 0) {
        throw balvr::AvException("Cannot open video encoder codec:", err);
    }
}

balvr::EncodePipelineVAAPI::~EncodePipelineVAAPI() {
    avcodec_send_frame(encoder_ctx, nullptr);
    avcodec_free_context(&encoder_ctx);
    avfilter_graph_free(&filter_graph);
    av_frame_free(&mapped_frame);
    av_frame_free(&encoder_frame);
    av_buffer_unref(&hw_ctx);
    av_buffer_unref(&drm_ctx);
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
    last_known_bitrate_bps = params.bitrate_bps;
    encoder_ctx->bit_rate = params.bitrate_bps;
    encoder_ctx->framerate = AVRational { int(params.framerate * 1000), 1000 };
    encoder_ctx->rc_buffer_size = encoder_ctx->bit_rate / params.framerate;
    encoder_ctx->rc_max_rate = encoder_ctx->bit_rate;
    encoder_ctx->rc_initial_buffer_occupancy = encoder_ctx->rc_buffer_size;

    if (Settings_Instance()->m_amdBitrateCorruptionFix) {
        RequestIDR();
    }
}
