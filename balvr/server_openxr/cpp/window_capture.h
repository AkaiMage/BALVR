#pragma once

#include <cstdint>

struct ID3D11Device;
struct ID3D11DeviceContext;
struct ID3D11Texture2D;

// Drops every window capture. Safe to call when none are open.
void window_capture_shutdown();

// Marks the start of a frame so captures not requested again can be closed.
void window_capture_begin_frame();

// The window's own picture, including the parts hidden behind other windows.
// The returned texture stays valid until the next call for this window or shutdown.
ID3D11Texture2D* capture_window(ID3D11Device* device, ID3D11DeviceContext* context, uint64_t hwnd);

// Closes captures that were not requested since the matching begin.
void window_capture_end_frame();
