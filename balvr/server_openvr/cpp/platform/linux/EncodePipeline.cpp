#include "EncodePipeline.h"

#include "balvr_server/Logger.h"
#include "balvr_server/bindings.h"
// #include "EncodePipelineSW.h"
#include "EncodePipelineNvEnc.h"
#include "EncodePipelineVAAPI.h"
#include "ffmpeg_helper.h"

extern "C" {
#include <libavcodec/avcodec.h>
}

// TODO: Uninheritance this
void balvr::EncodePipeline::SetParams(FfiDynamicEncoderParams params) {
    if (params.updated) {
        encoder_ctx->bit_rate = params.bitrate_bps / params.framerate * 60.0;
        encoder_ctx->framerate = AVRational { 60, 1 };
        encoder_ctx->rc_buffer_size = encoder_ctx->bit_rate / 60.0 * 1.1;
        encoder_ctx->rc_max_rate = encoder_ctx->bit_rate;
        encoder_ctx->rc_initial_buffer_occupancy = encoder_ctx->rc_buffer_size / 4 * 3;
    }
}

std::unique_ptr<balvr::EncodePipeline> balvr::EncodePipeline::Create(
    balvr::VkContext& vk_ctx,
    std::string devicePath,
    VkFrame& input_frame,
    /* VkFrameCtx &vk_frame_ctx,  */ uint32_t width,
    uint32_t height,
    int eyeIndex
) {
    using balvr::Vendor;
    if (Settings_Instance()->m_forceSwEncoding == false) {
        balvr::HWContext hwCtx(vk_ctx);
        if (vk_ctx.meta.vendor == Vendor::Nvidia) {
            try {
                auto nvenc = std::make_unique<balvr::EncodePipelineNvEnc>(
                    hwCtx, vk_ctx, input_frame, width, height
                );
                Info("Using NvEnc encoder");
                return nvenc;
            } catch (std::exception& e) {
                Error(
                    "Failed to create NvEnc encoder: %s\nPlease make sure you have installed CUDA "
                    "runtime.",
                    e.what()
                );
            }
        } else {
            try {
                auto vaapi = std::make_unique<balvr::EncodePipelineVAAPI>(
                    hwCtx, devicePath, vk_ctx.meta.vendor, input_frame, width, height, eyeIndex
                );
                Info("Using VAAPI encoder (eye=%d)", eyeIndex);
                return vaapi;
            } catch (std::exception& e) {
                Error(
                    "Failed to create VAAPI encoder: %s\nPlease make sure you have installed VAAPI "
                    "runtime.",
                    e.what()
                );
            }
        }
    }
    // auto sw = std::make_unique<balvr::EncodePipelineSW>(render, width, height);
    // Info("Using SW encoder");
    // return sw;
    return nullptr;
}

balvr::EncodePipeline::~EncodePipeline() {
    av_packet_free(&encoder_packet);
    avcodec_free_context(&encoder_ctx);
}

bool balvr::EncodePipeline::GetEncoded(FramePacket& packet) {
    av_packet_free(&encoder_packet);
    encoder_packet = av_packet_alloc();
    int err = avcodec_receive_packet(encoder_ctx, encoder_packet);
    if (err != 0) {
        av_packet_free(&encoder_packet);
        if (err == AVERROR(EAGAIN)) {
            return false;
        }
        throw balvr::AvException("failed to encode", err);
    }
    packet.data = encoder_packet->data;
    packet.size = encoder_packet->size;
    packet.pts = encoder_packet->pts;
    packet.isIDR = (encoder_packet->flags & AV_PKT_FLAG_KEY) != 0;
    return true;
}

int balvr::EncodePipeline::GetCodec() { return Settings_Instance()->m_codec; }
