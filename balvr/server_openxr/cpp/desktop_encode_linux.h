#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef void (*balvr_linux_desktop_nal_cb)(
    void* userdata,
    const uint8_t* data,
    size_t size,
    uint64_t timestamp_us,
    int is_idr,
    int is_config
);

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
);

void balvr_linux_desktop_encoder_set_bitrate(void* enc, uint64_t bitrate_bps, uint32_t fps);

// pixel_format: 0 = BGRA/BGRx (B,G,R,X), 1 = RGBA/RGBx (R,G,B,X)
int balvr_linux_desktop_encoder_encode_frame(
    void* enc,
    const uint8_t* pixels,
    uint32_t stride,
    uint32_t src_w,
    uint32_t src_h,
    int pixel_format,
    uint64_t timestamp_us,
    int force_idr
);

// Zero-copy DMA-BUF -> VA-API VPP (scale_vaapi) -> VA-API hardware encode.
int balvr_linux_desktop_encoder_encode_dmabuf(
    void* enc,
    int dmabuf_fd,
    uint32_t stride,
    uint32_t offset,
    uint32_t src_w,
    uint32_t src_h,
    uint64_t drm_modifier,
    int pixel_format,
    uint64_t timestamp_us,
    int force_idr
);

void balvr_linux_desktop_encoder_destroy(void* enc);

#ifdef __cplusplus
}
#endif
