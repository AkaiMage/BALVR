#pragma once

#include <cstdint>

struct ID3D11Device;
struct ID3D11DeviceContext;
struct ID3D11Texture2D;

// Drops every window capture. Safe to call when none are open.
void window_capture_shutdown();

// Marks the start of a frame so captures not requested again can be closed.
void window_capture_begin_frame();

// A new number for a picture that differs from every one before it. Captures stamp each new
// frame they copy, so a stream can tell a changed source from the same picture again.
uint64_t next_content_serial();

// The window's own picture, including the parts hidden behind other windows.
// The returned texture stays valid until the next call for this window or shutdown. `serial`
// points at the stamp of the picture in it, which holds until window_capture_end_frame. A new
// frame is compared with the last one on the GPU, and the stamp changes in window_capture_resolve
// only when the picture did.
ID3D11Texture2D* capture_window(
    ID3D11Device* device, ID3D11DeviceContext* context, uint64_t hwnd, const uint64_t** serial
);

// Reads back this frame's comparisons and stamps the windows whose picture changed. Call after
// every capture_window of the frame, before their serials are read.
void window_capture_resolve(ID3D11DeviceContext* context);

// Closes captures that were not requested since the matching begin.
void window_capture_end_frame();

// The window whose new frames end window_capture_wait_frame. 0 watches none.
void window_capture_watch(uint64_t hwnd);

// Waits until the watched window delivers a frame, at most `timeout_us`. True when one arrived,
// including one that arrived since the last wait.
bool window_capture_wait_frame(uint32_t timeout_us);
