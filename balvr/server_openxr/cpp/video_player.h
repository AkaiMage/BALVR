#pragma once

#include <cstdint>

struct ID3D11Device;
struct ID3D11Texture2D;

// Where one video's playback is. Mirrored by the Rust side, field for field.
struct DesktopVideoStatus {
    // Seconds; 0 while unknown or for an endless stream.
    double duration;
    double position;
    // 0..1.
    float volume;
    // Native picture size, 0 x 0 until the player knows it.
    uint32_t width;
    uint32_t height;
    // 1 while the clock runs: not paused and not at the end.
    uint32_t playing;
    uint32_t ended;
    // 0, or the HRESULT (else the MF_MEDIA_ENGINE_ERR code) the file failed to play with.
    int32_t error;
};

// Starts playing the file at `path` with its decoding on `device`, which must be the device the
// picture is later captured on. Audio goes to the default output device. 0 when the player
// could not be created; a file that turns out unplayable reports `error` in its status instead.
uint32_t video_player_open(ID3D11Device* device, const wchar_t* path);

// How many videos are open. The device they decode on has to outlive them.
uint32_t video_player_count();

// The video's latest frame, copied into a texture of its native size on `device` when the player
// has a new one. Null before the first frame. `serial` points at the stamp of the picture in it.
// The texture and the stamp stay valid until video_player_end_frame, even if the video is closed
// meanwhile. Capture thread only.
ID3D11Texture2D* video_player_capture(ID3D11Device* device, uint32_t id, const uint64_t** serial);

// Lets go of the videos this frame captured. Capture thread only, after the frame is encoded.
void video_player_end_frame();
