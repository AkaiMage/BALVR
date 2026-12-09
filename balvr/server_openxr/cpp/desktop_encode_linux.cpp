#include "desktop_encode_linux.h"

#include <algorithm>
#include <climits>
#include <cstdio>
#include <cstring>
#include <string>
#include <unistd.h>
#include <vector>

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/avutil.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/opt.h>
}

#ifndef DRM_FORMAT_ARGB8888
#define BALVR_FOURCC(a, b, c, d)                                                                   \
    ((uint32_t)(a) | ((uint32_t)(b) << 8) | ((uint32_t)(c) << 16) | ((uint32_t)(d) << 24))
#define DRM_FORMAT_ARGB8888 BALVR_FOURCC('A', 'R', '2', '4')
#define DRM_FORMAT_ABGR8888 BALVR_FOURCC('A', 'B', '2', '4')
#endif

namespace {

constexpr int CODEC_H264 = 0;
constexpr int CODEC_HEVC = 1;
constexpr int CODEC_AV1 = 2;

struct LinuxDesktopEncoder {
    AVBufferRef* hw_device_ctx = nullptr;
    AVBufferRef* hw_frames_ctx = nullptr;
    AVCodecContext* codec_ctx = nullptr;
    AVFrame* sw_frame = nullptr;
    AVFrame* hw_frame = nullptr;
    AVPacket* packet = nullptr;

    // Lazy zero-copy DMA-BUF -> scale_vaapi -> VA-API VPP pipeline.
    AVBufferRef* drm_device_ctx = nullptr;
    AVBufferRef* drm_frames_ctx = nullptr;
    AVBufferRef* dmabuf_vaapi_frames_ctx = nullptr;
    AVFilterGraph* vpp_graph = nullptr;
    AVFilterContext* vpp_in = nullptr;
    AVFilterContext* vpp_out = nullptr;
    AVFrame* vpp_mapped = nullptr;
    AVFrame* vpp_frame = nullptr;
    uint32_t vpp_src_w = 0;
    uint32_t vpp_src_h = 0;
    int vpp_pixel_format = -1;

    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t fps = 60;
    int codec = CODEC_H264;
    bool use_10bit = false;
    bool sent_config = false;

    balvr_linux_desktop_nal_cb cb = nullptr;
    void* userdata = nullptr;

    void reset_vpp() {
        av_frame_free(&vpp_frame);
        av_frame_free(&vpp_mapped);
        avfilter_graph_free(&vpp_graph);
        vpp_in = nullptr;
        vpp_out = nullptr;
        av_buffer_unref(&dmabuf_vaapi_frames_ctx);
        av_buffer_unref(&drm_frames_ctx);
        vpp_src_w = 0;
        vpp_src_h = 0;
        vpp_pixel_format = -1;
    }

    ~LinuxDesktopEncoder() {
        reset_vpp();
        av_buffer_unref(&drm_device_ctx);
        av_packet_free(&packet);
        av_frame_free(&hw_frame);
        av_frame_free(&sw_frame);
        avcodec_free_context(&codec_ctx);
        av_buffer_unref(&hw_frames_ctx);
        av_buffer_unref(&hw_device_ctx);
    }
};

std::string pick_render_node(int adapter_index) {
    if (adapter_index >= 0) {
        std::string candidate = "/dev/dri/renderD" + std::to_string(128 + adapter_index);
        if (access(candidate.c_str(), R_OK | W_OK) == 0) {
            return candidate;
        }
    }
    for (int i = 128; i < 136; ++i) {
        std::string candidate = "/dev/dri/renderD" + std::to_string(i);
        if (access(candidate.c_str(), R_OK | W_OK) == 0) {
            return candidate;
        }
    }
    return "/dev/dri/renderD128";
}

char const* vaapi_encoder_name(int codec) {
    switch (codec) {
    case CODEC_HEVC:
        return "hevc_vaapi";
    case CODEC_AV1:
        return "av1_vaapi";
    case CODEC_H264:
    default:
        return "h264_vaapi";
    }
}

// BT.709 full-range RGB -> NV12 conversion with 2x2 bilinear filtering when scaling.
void rgbx_to_nv12(
    uint8_t const* src,
    uint32_t src_stride,
    uint32_t src_w,
    uint32_t src_h,
    int pixel_format,
    uint8_t* dst_y,
    int y_stride,
    uint8_t* dst_uv,
    int uv_stride,
    uint32_t dst_w,
    uint32_t dst_h
) {
    int const r_off = (pixel_format == 1) ? 0 : 2;
    int const g_off = 1;
    int const b_off = (pixel_format == 1) ? 2 : 0;

    bool const same_size = (src_w == dst_w && src_h == dst_h);
    if (same_size) {
        for (uint32_t y = 0; y < dst_h; ++y) {
            uint8_t const* row = src + (size_t)y * src_stride;
            uint8_t* y_out = dst_y + (size_t)y * y_stride;
            bool const do_uv = (y & 1) == 0;
            uint8_t* uv_out = do_uv ? (dst_uv + (size_t)(y >> 1) * uv_stride) : nullptr;
            for (uint32_t x = 0; x < dst_w; ++x) {
                uint8_t const* px = row + (size_t)x * 4;
                int const r = px[r_off];
                int const g = px[g_off];
                int const b = px[b_off];
                int const yv = (54 * r + 183 * g + 19 * b + 128) >> 8;
                y_out[x] = (uint8_t)std::clamp(yv, 0, 255);
                if (do_uv && (x & 1) == 0) {
                    int const u = ((-29 * r - 99 * g + 128 * b + 128) >> 8) + 128;
                    int const v = ((128 * r - 116 * g - 12 * b + 128) >> 8) + 128;
                    uv_out[x] = (uint8_t)std::clamp(u, 0, 255);
                    uv_out[x + 1] = (uint8_t)std::clamp(v, 0, 255);
                }
            }
        }
        return;
    }

    // Bilinear 16.16 fixed-point resampling for crisp downscaled text.
    uint64_t const step_x = ((uint64_t)src_w << 16) / std::max<uint32_t>(1, dst_w);
    uint64_t const step_y = ((uint64_t)src_h << 16) / std::max<uint32_t>(1, dst_h);
    uint32_t const max_sx = src_w - 1;
    uint32_t const max_sy = src_h - 1;

    for (uint32_t y = 0; y < dst_h; ++y) {
        uint64_t const sy_fp = y * step_y + (step_y >> 1);
        uint32_t const sy0 = std::min<uint32_t>(max_sy, (uint32_t)(sy_fp >> 16));
        uint32_t const sy1 = std::min<uint32_t>(max_sy, sy0 + 1);
        int const wy1 = (int)((sy_fp >> 8) & 0xFF);
        int const wy0 = 256 - wy1;

        uint8_t const* row0 = src + (size_t)sy0 * src_stride;
        uint8_t const* row1 = src + (size_t)sy1 * src_stride;
        uint8_t* y_out = dst_y + (size_t)y * y_stride;
        bool const do_uv = (y & 1) == 0;
        uint8_t* uv_out = do_uv ? (dst_uv + (size_t)(y >> 1) * uv_stride) : nullptr;

        uint64_t sx_fp = step_x >> 1;
        for (uint32_t x = 0; x < dst_w; ++x) {
            uint32_t const sx0 = std::min<uint32_t>(max_sx, (uint32_t)(sx_fp >> 16));
            uint32_t const sx1 = std::min<uint32_t>(max_sx, sx0 + 1);
            int const wx1 = (int)((sx_fp >> 8) & 0xFF);
            int const wx0 = 256 - wx1;
            sx_fp += step_x;

            uint8_t const* p00 = row0 + (size_t)sx0 * 4;
            uint8_t const* p10 = row0 + (size_t)sx1 * 4;
            uint8_t const* p01 = row1 + (size_t)sx0 * 4;
            uint8_t const* p11 = row1 + (size_t)sx1 * 4;

            int const w00 = (wx0 * wy0) >> 8;
            int const w10 = (wx1 * wy0) >> 8;
            int const w01 = (wx0 * wy1) >> 8;
            int const w11 = 256 - w00 - w10 - w01;

            int const r = (p00[r_off] * w00 + p10[r_off] * w10 + p01[r_off] * w01 + p11[r_off] * w11 + 128) >> 8;
            int const g = (p00[g_off] * w00 + p10[g_off] * w10 + p01[g_off] * w01 + p11[g_off] * w11 + 128) >> 8;
            int const b = (p00[b_off] * w00 + p10[b_off] * w10 + p01[b_off] * w01 + p11[b_off] * w11 + 128) >> 8;

            int const yv = (54 * r + 183 * g + 19 * b + 128) >> 8;
            y_out[x] = (uint8_t)std::clamp(yv, 0, 255);

            if (do_uv && (x & 1) == 0) {
                int const u = ((-29 * r - 99 * g + 128 * b + 128) >> 8) + 128;
                int const v = ((128 * r - 116 * g - 12 * b + 128) >> 8) + 128;
                uv_out[x] = (uint8_t)std::clamp(u, 0, 255);
                uv_out[x + 1] = (uint8_t)std::clamp(v, 0, 255);
            }
        }
    }
}

// Extract Annex-B config NALs (SPS/PPS for H.264, VPS/SPS/PPS for HEVC) from an IDR packet.
void emit_packet_with_config(
    LinuxDesktopEncoder* enc,
    uint8_t const* data,
    size_t size,
    uint64_t timestamp_us,
    bool is_idr
) {
    if (!enc->cb || size == 0) {
        return;
    }

    if (!enc->sent_config && is_idr && (enc->codec == CODEC_H264 || enc->codec == CODEC_HEVC)) {
        // Scan Annex-B start codes to collect leading parameter set NALs.
        std::vector<uint8_t> config;
        size_t i = 0;
        while (i + 4 <= size) {
            size_t sc_len = 0;
            if (data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1) {
                sc_len = 3;
            } else if (data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1) {
                sc_len = 4;
            } else {
                ++i;
                continue;
            }
            size_t nal_start = i + sc_len;
            if (nal_start >= size) {
                break;
            }
            size_t next = nal_start;
            while (next + 3 <= size) {
                if (data[next] == 0 && data[next + 1] == 0
                    && (data[next + 2] == 1
                        || (next + 4 <= size && data[next + 2] == 0 && data[next + 3] == 1))) {
                    break;
                }
                ++next;
            }
            if (next + 3 > size) {
                next = size;
            }

            bool is_param_set = false;
            if (enc->codec == CODEC_H264) {
                int nal_type = data[nal_start] & 0x1F;
                is_param_set = (nal_type == 7 || nal_type == 8);
            } else if (enc->codec == CODEC_HEVC) {
                int nal_type = (data[nal_start] >> 1) & 0x3F;
                is_param_set = (nal_type == 32 || nal_type == 33 || nal_type == 34);
            }
            if (is_param_set) {
                config.insert(config.end(), data + i, data + next);
            }
            i = next;
        }
        if (!config.empty()) {
            enc->cb(enc->userdata, config.data(), config.size(), timestamp_us, 1, 1);
            enc->sent_config = true;
        }
    } else if (!enc->sent_config && enc->codec == CODEC_AV1 && enc->codec_ctx->extradata_size > 0) {
        enc->cb(
            enc->userdata,
            enc->codec_ctx->extradata,
            (size_t)enc->codec_ctx->extradata_size,
            timestamp_us,
            1,
            1
        );
        enc->sent_config = true;
    }

    enc->cb(enc->userdata, data, size, timestamp_us, is_idr ? 1 : 0, 0);
}

} // namespace

extern "C" {

void* balvr_linux_desktop_encoder_create(
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint64_t bitrate_bps,
    int codec,
    int use_10bit,
    int adapter_index,
    balvr_linux_desktop_nal_cb cb,
    void* userdata
) {
    uint32_t const aligned_w = std::max<uint32_t>(16, (width + 1) & ~1u);
    uint32_t const aligned_h = std::max<uint32_t>(16, (height + 1) & ~1u);
    uint32_t const clamped_fps = std::max<uint32_t>(1, fps);

    auto* enc = new LinuxDesktopEncoder();
    enc->width = aligned_w;
    enc->height = aligned_h;
    enc->fps = clamped_fps;
    enc->codec = codec;
    // Use 8-bit NV12 for desktop capture (PipeWire desktop streams are 8-bit BGRx/BGRA).
    enc->use_10bit = false;
    (void)use_10bit;
    enc->cb = cb;
    enc->userdata = userdata;

    std::string device_path = pick_render_node(adapter_index);
    int err = av_hwdevice_ctx_create(
        &enc->hw_device_ctx, AV_HWDEVICE_TYPE_VAAPI, device_path.c_str(), nullptr, 0
    );
    if (err < 0) {
        fprintf(stderr, "desktop_encode_linux: VAAPI device init failed on %s (%d)\n", device_path.c_str(), err);
        delete enc;
        return nullptr;
    }

    const AVCodec* av_codec = avcodec_find_encoder_by_name(vaapi_encoder_name(codec));
    if (!av_codec && codec != CODEC_H264) {
        enc->codec = CODEC_H264;
        av_codec = avcodec_find_encoder_by_name("h264_vaapi");
    }
    if (!av_codec) {
        fprintf(stderr, "desktop_encode_linux: VAAPI encoder not found\n");
        delete enc;
        return nullptr;
    }

    enc->codec_ctx = avcodec_alloc_context3(av_codec);
    if (!enc->codec_ctx) {
        delete enc;
        return nullptr;
    }

    enc->codec_ctx->width = (int)aligned_w;
    enc->codec_ctx->height = (int)aligned_h;
    enc->codec_ctx->time_base = AVRational { 1, 1000000 };
    enc->codec_ctx->framerate = AVRational { (int)clamped_fps, 1 };
    enc->codec_ctx->sample_aspect_ratio = AVRational { 1, 1 };
    enc->codec_ctx->pix_fmt = AV_PIX_FMT_VAAPI;
    enc->codec_ctx->max_b_frames = 0;
    enc->codec_ctx->gop_size = (enc->codec == CODEC_HEVC) ? INT16_MAX : INT_MAX;
    enc->codec_ctx->color_range = AVCOL_RANGE_JPEG;
    enc->codec_ctx->color_primaries = AVCOL_PRI_BT709;
    enc->codec_ctx->color_trc = AVCOL_TRC_IEC61966_2_1;
    enc->codec_ctx->colorspace = AVCOL_SPC_BT709;

    if (enc->codec == CODEC_H264) {
        enc->codec_ctx->profile = AV_PROFILE_H264_HIGH;
        av_opt_set(enc->codec_ctx->priv_data, "coder", "ac", 0);
    } else if (enc->codec == CODEC_HEVC) {
        enc->codec_ctx->profile = AV_PROFILE_HEVC_MAIN;
        av_opt_set(enc->codec_ctx->priv_data, "tier", "high", 0);
    } else if (enc->codec == CODEC_AV1) {
        enc->codec_ctx->profile = AV_PROFILE_AV1_MAIN;
    }

    av_opt_set(enc->codec_ctx->priv_data, "rc_mode", "CBR", 0);
    av_opt_set_int(enc->codec_ctx->priv_data, "async_depth", 1, 0);

    int64_t const br = std::max<int64_t>(2'000'000, (int64_t)bitrate_bps);
    enc->codec_ctx->bit_rate = br;
    enc->codec_ctx->rc_max_rate = br;
    enc->codec_ctx->rc_buffer_size = (int)(br / clamped_fps * 1.5);
    enc->codec_ctx->rc_initial_buffer_occupancy = enc->codec_ctx->rc_buffer_size * 3 / 4;

    enc->hw_frames_ctx = av_hwframe_ctx_alloc(enc->hw_device_ctx);
    if (!enc->hw_frames_ctx) {
        delete enc;
        return nullptr;
    }
    auto* frames_ctx = (AVHWFramesContext*)enc->hw_frames_ctx->data;
    frames_ctx->format = AV_PIX_FMT_VAAPI;
    frames_ctx->sw_format = AV_PIX_FMT_NV12;
    frames_ctx->width = (int)aligned_w;
    frames_ctx->height = (int)aligned_h;
    frames_ctx->initial_pool_size = 4;
    err = av_hwframe_ctx_init(enc->hw_frames_ctx);
    if (err < 0) {
        fprintf(stderr, "desktop_encode_linux: av_hwframe_ctx_init failed (%d)\n", err);
        delete enc;
        return nullptr;
    }

    enc->codec_ctx->hw_frames_ctx = av_buffer_ref(enc->hw_frames_ctx);
    err = avcodec_open2(enc->codec_ctx, av_codec, nullptr);
    if (err < 0) {
        fprintf(stderr, "desktop_encode_linux: avcodec_open2 failed (%d)\n", err);
        delete enc;
        return nullptr;
    }

    enc->sw_frame = av_frame_alloc();
    enc->sw_frame->format = AV_PIX_FMT_NV12;
    enc->sw_frame->width = (int)aligned_w;
    enc->sw_frame->height = (int)aligned_h;
    if (av_frame_get_buffer(enc->sw_frame, 32) < 0) {
        delete enc;
        return nullptr;
    }

    enc->hw_frame = av_frame_alloc();
    if (av_hwframe_get_buffer(enc->hw_frames_ctx, enc->hw_frame, 0) < 0) {
        delete enc;
        return nullptr;
    }

    enc->packet = av_packet_alloc();
    return enc;
}

void balvr_linux_desktop_encoder_set_bitrate(void* handle, uint64_t bitrate_bps, uint32_t fps) {
    auto* enc = static_cast<LinuxDesktopEncoder*>(handle);
    if (!enc || !enc->codec_ctx) {
        return;
    }
    uint32_t const clamped_fps = std::max<uint32_t>(1, fps);
    int64_t const br = std::max<int64_t>(2'000'000, (int64_t)bitrate_bps);
    enc->fps = clamped_fps;
    enc->codec_ctx->bit_rate = br;
    enc->codec_ctx->rc_max_rate = br;
    enc->codec_ctx->rc_buffer_size = (int)(br / clamped_fps * 1.5);
    enc->codec_ctx->rc_initial_buffer_occupancy = enc->codec_ctx->rc_buffer_size * 3 / 4;
}

int balvr_linux_desktop_encoder_encode_frame(
    void* handle,
    const uint8_t* pixels,
    uint32_t stride,
    uint32_t src_w,
    uint32_t src_h,
    int pixel_format,
    uint64_t timestamp_us,
    int force_idr
) {
    auto* enc = static_cast<LinuxDesktopEncoder*>(handle);
    if (!enc || !enc->codec_ctx || !pixels || src_w == 0 || src_h == 0) {
        return -1;
    }

    if (av_frame_make_writable(enc->sw_frame) < 0) {
        return -1;
    }

    rgbx_to_nv12(
        pixels,
        stride,
        src_w,
        src_h,
        pixel_format,
        enc->sw_frame->data[0],
        enc->sw_frame->linesize[0],
        enc->sw_frame->data[1],
        enc->sw_frame->linesize[1],
        enc->width,
        enc->height
    );

    if (av_hwframe_transfer_data(enc->hw_frame, enc->sw_frame, 0) < 0) {
        return -1;
    }

    enc->hw_frame->pts = (int64_t)timestamp_us;
    enc->hw_frame->pict_type = (force_idr || !enc->sent_config) ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    enc->hw_frame->flags = (force_idr || !enc->sent_config) ? AV_FRAME_FLAG_KEY : 0;

    int err = avcodec_send_frame(enc->codec_ctx, enc->hw_frame);
    if (err < 0) {
        return err;
    }

    int emitted = 0;
    while (true) {
        av_packet_unref(enc->packet);
        err = avcodec_receive_packet(enc->codec_ctx, enc->packet);
        if (err == AVERROR(EAGAIN) || err == AVERROR_EOF) {
            break;
        }
        if (err < 0) {
            return err;
        }
        bool const is_idr = (enc->packet->flags & AV_PKT_FLAG_KEY) != 0;
        emit_packet_with_config(enc, enc->packet->data, (size_t)enc->packet->size, timestamp_us, is_idr);
        ++emitted;
    }
    return emitted;
}

static bool ensure_dmabuf_vpp(
    LinuxDesktopEncoder* enc, uint32_t src_w, uint32_t src_h, int pixel_format
) {
    if (enc->vpp_graph && enc->vpp_src_w == src_w && enc->vpp_src_h == src_h
        && enc->vpp_pixel_format == pixel_format) {
        return true;
    }
    enc->reset_vpp();

    if (!enc->drm_device_ctx) {
        enc->drm_device_ctx = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_DRM);
        if (!enc->drm_device_ctx) {
            return false;
        }
        auto* hwctx = (AVHWDeviceContext*)enc->drm_device_ctx->data;
        auto* drmctx = (AVDRMDeviceContext*)hwctx->hwctx;
        drmctx->fd = -1;
        if (av_hwdevice_ctx_init(enc->drm_device_ctx) < 0) {
            av_buffer_unref(&enc->drm_device_ctx);
            return false;
        }
    }

    enc->drm_frames_ctx = av_hwframe_ctx_alloc(enc->drm_device_ctx);
    if (!enc->drm_frames_ctx) {
        return false;
    }
    auto* drm_fctx = (AVHWFramesContext*)enc->drm_frames_ctx->data;
    drm_fctx->format = AV_PIX_FMT_DRM_PRIME;
    drm_fctx->sw_format = (pixel_format == 1) ? AV_PIX_FMT_RGBA : AV_PIX_FMT_BGRA;
    drm_fctx->width = (int)src_w;
    drm_fctx->height = (int)src_h;
    if (av_hwframe_ctx_init(enc->drm_frames_ctx) < 0) {
        enc->reset_vpp();
        return false;
    }

    enc->dmabuf_vaapi_frames_ctx = av_hwframe_ctx_alloc(enc->hw_device_ctx);
    if (!enc->dmabuf_vaapi_frames_ctx) {
        return false;
    }
    auto* fctx = (AVHWFramesContext*)enc->dmabuf_vaapi_frames_ctx->data;
    fctx->format = AV_PIX_FMT_VAAPI;
    fctx->sw_format = (pixel_format == 1) ? AV_PIX_FMT_RGBA : AV_PIX_FMT_BGRA;
    fctx->width = (int)src_w;
    fctx->height = (int)src_h;
    fctx->initial_pool_size = 1;
    if (av_hwframe_ctx_init(enc->dmabuf_vaapi_frames_ctx) < 0) {
        enc->reset_vpp();
        return false;
    }

    enc->vpp_graph = avfilter_graph_alloc();
    if (!enc->vpp_graph) {
        enc->reset_vpp();
        return false;
    }

    enc->vpp_in = avfilter_graph_alloc_filter(enc->vpp_graph, avfilter_get_by_name("buffer"), "in");
    if (!enc->vpp_in) {
        enc->reset_vpp();
        return false;
    }
    AVBufferSrcParameters* par = av_buffersrc_parameters_alloc();
    par->format = AV_PIX_FMT_VAAPI;
    par->width = (int)src_w;
    par->height = (int)src_h;
    par->time_base = AVRational { 1, 1000000 };
    par->hw_frames_ctx = av_buffer_ref(enc->dmabuf_vaapi_frames_ctx);
    av_buffersrc_parameters_set(enc->vpp_in, par);
    av_free(par);
    std::string buf_args
        = "video_size=" + std::to_string(src_w) + "x" + std::to_string(src_h) + ":time_base=1/1000000";
    if (avfilter_init_str(enc->vpp_in, buf_args.c_str()) < 0) {
        enc->reset_vpp();
        return false;
    }

    if (avfilter_graph_create_filter(
            &enc->vpp_out, avfilter_get_by_name("buffersink"), "out", nullptr, nullptr, enc->vpp_graph
        )
        < 0) {
        enc->reset_vpp();
        return false;
    }

    AVFilterInOut* outputs = avfilter_inout_alloc();
    AVFilterInOut* inputs = avfilter_inout_alloc();
    outputs->name = av_strdup("in");
    outputs->filter_ctx = enc->vpp_in;
    outputs->pad_idx = 0;
    outputs->next = nullptr;
    inputs->name = av_strdup("out");
    inputs->filter_ctx = enc->vpp_out;
    inputs->pad_idx = 0;
    inputs->next = nullptr;

    std::string filter_desc = "scale_vaapi=w=" + std::to_string(enc->width)
        + ":h=" + std::to_string(enc->height)
        + ":out_range=full:out_color_matrix=bt709:format=nv12";
    int err = avfilter_graph_parse_ptr(enc->vpp_graph, filter_desc.c_str(), &inputs, &outputs, nullptr);
    avfilter_inout_free(&outputs);
    avfilter_inout_free(&inputs);
    if (err < 0) {
        enc->reset_vpp();
        return false;
    }

    for (unsigned i = 0; i < enc->vpp_graph->nb_filters; ++i) {
        enc->vpp_graph->filters[i]->hw_device_ctx = av_buffer_ref(enc->hw_device_ctx);
    }
    if (avfilter_graph_config(enc->vpp_graph, nullptr) < 0) {
        enc->reset_vpp();
        return false;
    }

    enc->vpp_mapped = av_frame_alloc();
    enc->vpp_frame = av_frame_alloc();
    enc->vpp_src_w = src_w;
    enc->vpp_src_h = src_h;
    enc->vpp_pixel_format = pixel_format;
    return true;
}

int balvr_linux_desktop_encoder_encode_dmabuf(
    void* handle,
    int dmabuf_fd,
    uint32_t stride,
    uint32_t offset,
    uint32_t src_w,
    uint32_t src_h,
    uint64_t drm_modifier,
    int pixel_format,
    uint64_t timestamp_us,
    int force_idr
) {
    auto* enc = static_cast<LinuxDesktopEncoder*>(handle);
    if (!enc || !enc->codec_ctx || dmabuf_fd < 0 || src_w == 0 || src_h == 0) {
        return -1;
    }
    if (!ensure_dmabuf_vpp(enc, src_w, src_h, pixel_format)) {
        return -1;
    }

    AVDRMFrameDescriptor drm_desc {};
    drm_desc.nb_objects = 1;
    drm_desc.objects[0].fd = dmabuf_fd;
    drm_desc.objects[0].size = (size_t)stride * src_h + offset;
    drm_desc.objects[0].format_modifier = drm_modifier;
    drm_desc.nb_layers = 1;
    drm_desc.layers[0].format = (pixel_format == 1) ? DRM_FORMAT_ABGR8888 : DRM_FORMAT_ARGB8888;
    drm_desc.layers[0].nb_planes = 1;
    drm_desc.layers[0].planes[0].object_index = 0;
    drm_desc.layers[0].planes[0].offset = (ptrdiff_t)offset;
    drm_desc.layers[0].planes[0].pitch = (ptrdiff_t)stride;

    AVFrame* drm_frame = av_frame_alloc();
    drm_frame->format = AV_PIX_FMT_DRM_PRIME;
    drm_frame->width = (int)src_w;
    drm_frame->height = (int)src_h;
    drm_frame->data[0] = (uint8_t*)&drm_desc;
    drm_frame->hw_frames_ctx = av_buffer_ref(enc->drm_frames_ctx);

    av_frame_unref(enc->vpp_mapped);
    enc->vpp_mapped->format = AV_PIX_FMT_VAAPI;
    enc->vpp_mapped->hw_frames_ctx = av_buffer_ref(enc->dmabuf_vaapi_frames_ctx);
    int err = av_hwframe_map(enc->vpp_mapped, drm_frame, AV_HWFRAME_MAP_READ);
    av_frame_free(&drm_frame);
    if (err < 0) {
        av_frame_unref(enc->vpp_mapped);
        return err;
    }
    enc->vpp_mapped->width = (int)src_w;
    enc->vpp_mapped->height = (int)src_h;

    err = av_buffersrc_add_frame_flags(
        enc->vpp_in, enc->vpp_mapped, AV_BUFFERSRC_FLAG_PUSH | AV_BUFFERSRC_FLAG_KEEP_REF
    );
    av_frame_unref(enc->vpp_mapped);
    if (err < 0) {
        return err;
    }

    av_frame_unref(enc->vpp_frame);
    err = av_buffersink_get_frame(enc->vpp_out, enc->vpp_frame);
    if (err < 0) {
        return err;
    }

    enc->vpp_frame->pts = (int64_t)timestamp_us;
    enc->vpp_frame->pict_type
        = (force_idr || !enc->sent_config) ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    enc->vpp_frame->flags = (force_idr || !enc->sent_config) ? AV_FRAME_FLAG_KEY : 0;

    err = avcodec_send_frame(enc->codec_ctx, enc->vpp_frame);
    av_frame_unref(enc->vpp_frame);
    if (err < 0) {
        return err;
    }

    int emitted = 0;
    while (true) {
        av_packet_unref(enc->packet);
        err = avcodec_receive_packet(enc->codec_ctx, enc->packet);
        if (err == AVERROR(EAGAIN) || err == AVERROR_EOF) {
            break;
        }
        if (err < 0) {
            return err;
        }
        bool const is_idr = (enc->packet->flags & AV_PKT_FLAG_KEY) != 0;
        emit_packet_with_config(
            enc, enc->packet->data, (size_t)enc->packet->size, timestamp_us, is_idr
        );
        ++emitted;
    }
    return emitted;
}

void balvr_linux_desktop_encoder_destroy(void* handle) {
    delete static_cast<LinuxDesktopEncoder*>(handle);
}

} // extern "C"
