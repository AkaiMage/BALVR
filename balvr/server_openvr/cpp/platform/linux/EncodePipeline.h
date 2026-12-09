#pragma once
#include "balvr_server/bindings.h"
#include <cstdint>
#include <memory>

#include "VkContext.hpp"

extern "C" struct AVCodecContext;
extern "C" struct AVPacket;

class Renderer;

namespace balvr {

class VkFrame;
class VkFrameCtx;
class VkContext;

struct FramePacket {
    uint8_t* data;
    int size;
    uint64_t pts;
    bool isIDR;
};

class EncodePipeline {
public:
    struct Timestamp {
        uint64_t gpu = 0;
        uint64_t cpu = 0;
    };

    virtual ~EncodePipeline();

    virtual void PushFrame(uint64_t targetTimestampNs, bool idr) = 0;
    virtual bool GetEncoded(FramePacket& data);
    virtual Timestamp GetTimestamp() { return timestamp; }
    virtual int GetCodec();

    virtual void SetParams(FfiDynamicEncoderParams params);
    virtual void UpdateEyeCenterRoi(const float shifts[2][2]) { (void)shifts; }
    static std::unique_ptr<EncodePipeline> Create(
        balvr::VkContext& vk_ctx,
        std::string devicePath,
        VkFrame& input_frame,
        /* VkFrameCtx &vk_frame_ctx,  */ uint32_t width,
        uint32_t height,
        int eyeIndex = -1
    );

protected:
    AVCodecContext* encoder_ctx = nullptr; // shall be initialized by child class
    AVPacket* encoder_packet = NULL;
    Timestamp timestamp = {};
};

}
