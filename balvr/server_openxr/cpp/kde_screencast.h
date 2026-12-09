#pragma once

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct balvr_kde_screencast balvr_kde_screencast;
typedef struct balvr_kde_window_stream balvr_kde_window_stream;

balvr_kde_screencast* balvr_kde_screencast_create(void);
void balvr_kde_screencast_destroy(balvr_kde_screencast* sc);

// Requests an independent KWin PipeWire screencast stream for `window_uuid`.
// Returns NULL if unavailable or rejected; otherwise writes `*out_node_id`.
balvr_kde_window_stream* balvr_kde_screencast_stream_window(
    balvr_kde_screencast* sc,
    const char* window_uuid,
    uint32_t* out_node_id,
    int timeout_ms
);

void balvr_kde_window_stream_destroy(balvr_kde_window_stream* stream);

#ifdef __cplusplus
}
#endif
