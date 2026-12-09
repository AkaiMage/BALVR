#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct balvr_wl_capture balvr_wl_capture;
typedef struct balvr_wl_window_stream balvr_wl_window_stream;

typedef struct balvr_wl_toplevel_info {
    char identifier[256];
    char title[256];
    char app_id[256];
} balvr_wl_toplevel_info;

// pixel_format: 0 = BGRA/BGRx (XRGB8888/ARGB8888), 1 = RGBA/RGBx (XBGR8888/ABGR8888)
typedef void (*balvr_wl_frame_cb)(
    void* userdata,
    const uint8_t* pixels,
    uint32_t stride,
    uint32_t width,
    uint32_t height,
    int pixel_format
);

// Connects to the Wayland display and detects:
//   mode 1: ext_image_copy_capture_manager_v1 + ext_foreign_toplevel_image_capture_source_manager_v1
//   mode 2: hyprland_toplevel_export_manager_v1 (fallback on older Hyprland)
// Returns NULL if neither is available.
balvr_wl_capture* balvr_wl_capture_create(void);
void balvr_wl_capture_destroy(balvr_wl_capture* cap);

// 0 = none, 1 = ext-image-copy-capture-v1, 2 = hyprland-toplevel-export-v1
int balvr_wl_capture_mode(const balvr_wl_capture* cap);

// For mode 1: pumps pending Wayland events and copies current toplevels into `out`.
// Returns the number of toplevels written.
size_t balvr_wl_capture_list_toplevels(
    balvr_wl_capture* cap,
    balvr_wl_toplevel_info* out,
    size_t max_count
);

// Starts an independent capture thread for a window:
//   - mode 1: `window_key` is `balvr_wl_toplevel_info.identifier`
//   - mode 2: `window_key` is Hyprland hex window address (e.g. "0x55a1b2c3d4e0")
balvr_wl_window_stream* balvr_wl_capture_start_window(
    balvr_wl_capture* cap,
    const char* window_key,
    uint32_t max_fps,
    balvr_wl_frame_cb cb,
    void* userdata
);

void balvr_wl_capture_stop_window(balvr_wl_window_stream* stream);

#ifdef __cplusplus
}
#endif
