#include "wayland_toplevel_capture.h"

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <mutex>
#include <poll.h>
#include <string>
#include <sys/mman.h>
#include <thread>
#include <unistd.h>
#include <vector>
#include <wayland-client.h>

namespace {

// ============================================================================
// Hand-written wl_interface definitions matching the official staging XMLs:
//   - ext-foreign-toplevel-list-v1.xml
//   - ext-image-capture-source-v1.xml
//   - ext-image-copy-capture-v1.xml
//   - hyprland-toplevel-export-v1.xml
// ============================================================================

extern const struct wl_interface ext_foreign_toplevel_handle_v1_interface;
extern const struct wl_interface ext_image_capture_source_v1_interface;
extern const struct wl_interface ext_image_copy_capture_session_v1_interface;
extern const struct wl_interface ext_image_copy_capture_frame_v1_interface;
extern const struct wl_interface hyprland_toplevel_export_frame_v1_interface;

// --- ext-foreign-toplevel-list-v1 ---
static const struct wl_interface* ftl_toplevel_types[] = {
    &ext_foreign_toplevel_handle_v1_interface,
};
static const struct wl_message ftl_requests[] = {
    { "stop", "", nullptr },
    { "destroy", "", nullptr },
};
static const struct wl_message ftl_events[] = {
    { "toplevel", "n", ftl_toplevel_types },
    { "finished", "", nullptr },
};
static const struct wl_interface ext_foreign_toplevel_list_v1_interface = {
    "ext_foreign_toplevel_list_v1", 1, 2, ftl_requests, 2, ftl_events,
};

static const struct wl_message fth_requests[] = {
    { "destroy", "", nullptr },
};
static const struct wl_message fth_events[] = {
    { "closed", "", nullptr },
    { "done", "", nullptr },
    { "title", "s", nullptr },
    { "app_id", "s", nullptr },
    { "identifier", "s", nullptr },
};
const struct wl_interface ext_foreign_toplevel_handle_v1_interface = {
    "ext_foreign_toplevel_handle_v1", 1, 1, fth_requests, 5, fth_events,
};

// --- ext-image-capture-source-v1 ---
static const struct wl_message ics_requests[] = {
    { "destroy", "", nullptr },
};
const struct wl_interface ext_image_capture_source_v1_interface = {
    "ext_image_capture_source_v1", 1, 1, ics_requests, 0, nullptr,
};

static const struct wl_interface* ft_icsm_create_types[] = {
    &ext_image_capture_source_v1_interface,
    &ext_foreign_toplevel_handle_v1_interface,
};
static const struct wl_message ft_icsm_requests[] = {
    { "create_source", "no", ft_icsm_create_types },
    { "destroy", "", nullptr },
};
static const struct wl_interface ext_foreign_toplevel_image_capture_source_manager_v1_interface = {
    "ext_foreign_toplevel_image_capture_source_manager_v1", 1, 2, ft_icsm_requests, 0, nullptr,
};

// --- ext-image-copy-capture-v1 ---
static const struct wl_interface* iccm_create_session_types[] = {
    &ext_image_copy_capture_session_v1_interface,
    &ext_image_capture_source_v1_interface,
    nullptr,
};
static const struct wl_message iccm_requests[] = {
    { "create_session", "nou", iccm_create_session_types },
    { "create_pointer_cursor_session", "noo", nullptr },
    { "destroy", "", nullptr },
};
static const struct wl_interface ext_image_copy_capture_manager_v1_interface = {
    "ext_image_copy_capture_manager_v1", 1, 3, iccm_requests, 0, nullptr,
};

static const struct wl_interface* iccs_create_frame_types[] = {
    &ext_image_copy_capture_frame_v1_interface,
};
static const struct wl_message iccs_requests[] = {
    { "create_frame", "n", iccs_create_frame_types },
    { "destroy", "", nullptr },
};
static const struct wl_message iccs_events[] = {
    { "buffer_size", "uu", nullptr },
    { "shm_format", "u", nullptr },
    { "dmabuf_device", "a", nullptr },
    { "dmabuf_format", "ua", nullptr },
    { "done", "", nullptr },
    { "stopped", "", nullptr },
};
const struct wl_interface ext_image_copy_capture_session_v1_interface = {
    "ext_image_copy_capture_session_v1", 1, 2, iccs_requests, 6, iccs_events,
};

static const struct wl_interface* iccf_attach_types[] = {
    &wl_buffer_interface,
};
static const struct wl_message iccf_requests[] = {
    { "destroy", "", nullptr },
    { "attach_buffer", "o", iccf_attach_types },
    { "damage_buffer", "iiii", nullptr },
    { "capture", "", nullptr },
};
static const struct wl_message iccf_events[] = {
    { "transform", "u", nullptr },
    { "damage", "iiii", nullptr },
    { "presentation_time", "uuu", nullptr },
    { "ready", "", nullptr },
    { "failed", "u", nullptr },
};
const struct wl_interface ext_image_copy_capture_frame_v1_interface = {
    "ext_image_copy_capture_frame_v1", 1, 4, iccf_requests, 5, iccf_events,
};

// --- hyprland-toplevel-export-v1 ---
static const struct wl_interface* hte_capture_types[] = {
    &hyprland_toplevel_export_frame_v1_interface,
    nullptr,
    nullptr,
};
static const struct wl_message hte_mgr_requests[] = {
    { "capture_toplevel", "niu", hte_capture_types },
    { "destroy", "", nullptr },
    { "capture_toplevel_with_wlr_toplevel_handle", "nio", nullptr },
};
static const struct wl_interface hyprland_toplevel_export_manager_v1_interface = {
    "hyprland_toplevel_export_manager_v1", 2, 3, hte_mgr_requests, 0, nullptr,
};

static const struct wl_interface* hte_copy_types[] = {
    &wl_buffer_interface,
    nullptr,
};
static const struct wl_message hte_frame_requests[] = {
    { "copy", "oi", hte_copy_types },
    { "destroy", "", nullptr },
};
static const struct wl_message hte_frame_events[] = {
    { "buffer", "uuuu", nullptr },
    { "damage", "uuuu", nullptr },
    { "flags", "u", nullptr },
    { "ready", "uuu", nullptr },
    { "failed", "", nullptr },
    { "linux_dmabuf", "uuu", nullptr },
    { "buffer_done", "", nullptr },
};
const struct wl_interface hyprland_toplevel_export_frame_v1_interface = {
    "hyprland_toplevel_export_frame_v1", 2, 2, hte_frame_requests, 7, hte_frame_events,
};

// ============================================================================
// SHM buffer helper
// ============================================================================

struct ShmBuffer {
    struct wl_buffer* buffer = nullptr;
    uint8_t* data = nullptr;
    size_t size = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t stride = 0;
    uint32_t wl_format = 0;

    ~ShmBuffer() { reset(); }

    void reset() {
        if (buffer) {
            wl_buffer_destroy(buffer);
            buffer = nullptr;
        }
        if (data && data != MAP_FAILED) {
            munmap(data, size);
            data = nullptr;
        }
        size = 0;
        width = 0;
        height = 0;
        stride = 0;
    }

    bool allocate(struct wl_shm* shm, uint32_t w, uint32_t h, uint32_t str, uint32_t fmt) {
        if (buffer && width == w && height == h && stride == str && wl_format == fmt) {
            return true;
        }
        reset();
        size_t const total = (size_t)str * h;
        if (total == 0) {
            return false;
        }
        int fd = memfd_create("balvr-wl-capture", MFD_CLOEXEC);
        if (fd < 0) {
            return false;
        }
        if (ftruncate(fd, (off_t)total) != 0) {
            close(fd);
            return false;
        }
        void* mapped = mmap(nullptr, total, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (mapped == MAP_FAILED) {
            close(fd);
            return false;
        }
        struct wl_shm_pool* pool = wl_shm_create_pool(shm, fd, (int32_t)total);
        close(fd);
        if (!pool) {
            munmap(mapped, total);
            return false;
        }
        buffer = wl_shm_pool_create_buffer(
            pool, 0, (int32_t)w, (int32_t)h, (int32_t)str, fmt
        );
        wl_shm_pool_destroy(pool);
        if (!buffer) {
            munmap(mapped, total);
            return false;
        }
        data = static_cast<uint8_t*>(mapped);
        size = total;
        width = w;
        height = h;
        stride = str;
        wl_format = fmt;
        return true;
    }
};

// Map wl_shm format to desktop_encode_linux pixel_format (0=BGRA/BGRx, 1=RGBA/RGBx), or -1.
int wl_shm_to_pixel_format(uint32_t fmt) {
    switch (fmt) {
    case WL_SHM_FORMAT_XRGB8888:
    case WL_SHM_FORMAT_ARGB8888:
        return 0; // little-endian B,G,R,X
    case WL_SHM_FORMAT_XBGR8888:
    case WL_SHM_FORMAT_ABGR8888:
        return 1; // little-endian R,G,B,X
    default:
        return -1;
    }
}

bool dispatch_with_timeout(struct wl_display* display, int timeout_ms) {
    while (wl_display_prepare_read(display) != 0) {
        if (wl_display_dispatch_pending(display) < 0) {
            return false;
        }
    }
    if (wl_display_flush(display) < 0) {
        wl_display_cancel_read(display);
        return false;
    }
    struct pollfd pfd { wl_display_get_fd(display), POLLIN, 0 };
    int const pr = poll(&pfd, 1, timeout_ms);
    if (pr > 0) {
        if (wl_display_read_events(display) < 0) {
            return false;
        }
        return wl_display_dispatch_pending(display) >= 0;
    }
    wl_display_cancel_read(display);
    return pr >= 0;
}

// ============================================================================
// Toplevel tracking for Mode 1 (ext-foreign-toplevel-list-v1)
// ============================================================================

struct TrackedToplevel {
    balvr_wl_capture* owner = nullptr;
    struct wl_proxy* handle = nullptr;
    std::string identifier;
    std::string title;
    std::string app_id;
    bool closed = false;
};

struct FtlListener {
    void (*toplevel)(void*, struct wl_proxy*, struct wl_proxy*);
    void (*finished)(void*, struct wl_proxy*);
};

struct FthListener {
    void (*closed)(void*, struct wl_proxy*);
    void (*done)(void*, struct wl_proxy*);
    void (*title)(void*, struct wl_proxy*, const char*);
    void (*app_id)(void*, struct wl_proxy*, const char*);
    void (*identifier)(void*, struct wl_proxy*, const char*);
};

} // namespace

struct balvr_wl_capture {
    std::mutex mu;
    struct wl_display* display = nullptr;
    struct wl_registry* registry = nullptr;
    struct wl_shm* shm = nullptr;

    // Mode 1 globals
    struct wl_proxy* ftl_list = nullptr;
    struct wl_proxy* ft_source_mgr = nullptr;
    struct wl_proxy* copy_mgr = nullptr;

    // Mode 2 global
    struct wl_proxy* hypr_mgr = nullptr;

    int mode = 0;
    std::vector<std::unique_ptr<TrackedToplevel>> toplevels;
};

struct balvr_wl_window_stream {
    std::atomic<bool> stop { false };
    std::thread worker;
};

namespace {

void on_fth_closed(void* data, struct wl_proxy*) {
    static_cast<TrackedToplevel*>(data)->closed = true;
}
void on_fth_done(void*, struct wl_proxy*) {}
void on_fth_title(void* data, struct wl_proxy*, const char* title) {
    static_cast<TrackedToplevel*>(data)->title = title ? title : "";
}
void on_fth_app_id(void* data, struct wl_proxy*, const char* app_id) {
    static_cast<TrackedToplevel*>(data)->app_id = app_id ? app_id : "";
}
void on_fth_identifier(void* data, struct wl_proxy*, const char* id) {
    static_cast<TrackedToplevel*>(data)->identifier = id ? id : "";
}

static const FthListener kFthListener = {
    on_fth_closed,
    on_fth_done,
    on_fth_title,
    on_fth_app_id,
    on_fth_identifier,
};

void on_ftl_toplevel(void* data, struct wl_proxy*, struct wl_proxy* handle) {
    auto* cap = static_cast<balvr_wl_capture*>(data);
    auto tl = std::make_unique<TrackedToplevel>();
    tl->owner = cap;
    tl->handle = handle;
    wl_proxy_add_listener(
        handle,
        reinterpret_cast<void (**)(void)>(const_cast<FthListener*>(&kFthListener)),
        tl.get()
    );
    cap->toplevels.push_back(std::move(tl));
}

void on_ftl_finished(void*, struct wl_proxy*) {}

static const FtlListener kFtlListener = {
    on_ftl_toplevel,
    on_ftl_finished,
};

void on_registry_global(
    void* data,
    struct wl_registry* registry,
    uint32_t name,
    const char* iface,
    uint32_t version
) {
    auto* cap = static_cast<balvr_wl_capture*>(data);
    if (std::strcmp(iface, wl_shm_interface.name) == 0 && !cap->shm) {
        cap->shm = static_cast<struct wl_shm*>(
            wl_registry_bind(registry, name, &wl_shm_interface, 1)
        );
    } else if (std::strcmp(iface, "ext_foreign_toplevel_list_v1") == 0 && !cap->ftl_list) {
        cap->ftl_list = static_cast<struct wl_proxy*>(
            wl_registry_bind(registry, name, &ext_foreign_toplevel_list_v1_interface, 1)
        );
        wl_proxy_add_listener(
            cap->ftl_list,
            reinterpret_cast<void (**)(void)>(const_cast<FtlListener*>(&kFtlListener)),
            cap
        );
    } else if (
        std::strcmp(iface, "ext_foreign_toplevel_image_capture_source_manager_v1") == 0
        && !cap->ft_source_mgr
    ) {
        cap->ft_source_mgr = static_cast<struct wl_proxy*>(wl_registry_bind(
            registry, name, &ext_foreign_toplevel_image_capture_source_manager_v1_interface, 1
        ));
    } else if (std::strcmp(iface, "ext_image_copy_capture_manager_v1") == 0 && !cap->copy_mgr) {
        cap->copy_mgr = static_cast<struct wl_proxy*>(
            wl_registry_bind(registry, name, &ext_image_copy_capture_manager_v1_interface, 1)
        );
    } else if (
        std::strcmp(iface, "hyprland_toplevel_export_manager_v1") == 0 && !cap->hypr_mgr
    ) {
        uint32_t const v = version >= 2 ? 2 : 1;
        cap->hypr_mgr = static_cast<struct wl_proxy*>(
            wl_registry_bind(registry, name, &hyprland_toplevel_export_manager_v1_interface, v)
        );
    }
}

void on_registry_remove(void*, struct wl_registry*, uint32_t) {}

static const struct wl_registry_listener kRegistryListener = {
    on_registry_global,
    on_registry_remove,
};

// ============================================================================
// Mode 1 worker: ext-image-copy-capture-v1 (dedicated Wayland connection)
// ============================================================================

struct ExtSessionState {
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t chosen_format = 0;
    bool has_format = false;
    bool constraints_done = false;
    bool stopped = false;
};

struct ExtSessionListener {
    void (*buffer_size)(void*, struct wl_proxy*, uint32_t, uint32_t);
    void (*shm_format)(void*, struct wl_proxy*, uint32_t);
    void (*dmabuf_device)(void*, struct wl_proxy*, struct wl_array*);
    void (*dmabuf_format)(void*, struct wl_proxy*, uint32_t, struct wl_array*);
    void (*done)(void*, struct wl_proxy*);
    void (*stopped)(void*, struct wl_proxy*);
};

void ext_sess_size(void* d, struct wl_proxy*, uint32_t w, uint32_t h) {
    auto* s = static_cast<ExtSessionState*>(d);
    s->width = w;
    s->height = h;
}
void ext_sess_shm_fmt(void* d, struct wl_proxy*, uint32_t fmt) {
    auto* s = static_cast<ExtSessionState*>(d);
    if (wl_shm_to_pixel_format(fmt) >= 0 && (!s->has_format || fmt == WL_SHM_FORMAT_XRGB8888)) {
        s->chosen_format = fmt;
        s->has_format = true;
    }
}
void ext_sess_dmabuf_dev(void*, struct wl_proxy*, struct wl_array*) {}
void ext_sess_dmabuf_fmt(void*, struct wl_proxy*, uint32_t, struct wl_array*) {}
void ext_sess_done(void* d, struct wl_proxy*) {
    static_cast<ExtSessionState*>(d)->constraints_done = true;
}
void ext_sess_stopped(void* d, struct wl_proxy*) {
    static_cast<ExtSessionState*>(d)->stopped = true;
}

static const ExtSessionListener kExtSessionListener = {
    ext_sess_size, ext_sess_shm_fmt, ext_sess_dmabuf_dev,
    ext_sess_dmabuf_fmt, ext_sess_done, ext_sess_stopped,
};

struct ExtFrameState {
    bool done = false;
    bool ready = false;
    uint32_t fail_reason = 0;
};

struct ExtFrameListener {
    void (*transform)(void*, struct wl_proxy*, uint32_t);
    void (*damage)(void*, struct wl_proxy*, int32_t, int32_t, int32_t, int32_t);
    void (*presentation_time)(void*, struct wl_proxy*, uint32_t, uint32_t, uint32_t);
    void (*ready)(void*, struct wl_proxy*);
    void (*failed)(void*, struct wl_proxy*, uint32_t);
};

void ext_frame_transform(void*, struct wl_proxy*, uint32_t) {}
void ext_frame_damage(void*, struct wl_proxy*, int32_t, int32_t, int32_t, int32_t) {}
void ext_frame_pts(void*, struct wl_proxy*, uint32_t, uint32_t, uint32_t) {}
void ext_frame_ready(void* d, struct wl_proxy*) {
    auto* f = static_cast<ExtFrameState*>(d);
    f->ready = true;
    f->done = true;
}
void ext_frame_failed(void* d, struct wl_proxy*, uint32_t reason) {
    auto* f = static_cast<ExtFrameState*>(d);
    f->fail_reason = reason;
    f->ready = false;
    f->done = true;
}

static const ExtFrameListener kExtFrameListener = {
    ext_frame_transform, ext_frame_damage, ext_frame_pts, ext_frame_ready, ext_frame_failed,
};

void run_ext_capture_worker(
    std::string target_identifier,
    uint32_t max_fps,
    balvr_wl_frame_cb cb,
    void* userdata,
    std::atomic<bool>* stop
) {
    balvr_wl_capture* local = balvr_wl_capture_create();
    if (!local || local->mode != 1) {
        balvr_wl_capture_destroy(local);
        return;
    }

    // Find the matching foreign toplevel handle on this dedicated connection.
    struct wl_proxy* target_handle = nullptr;
    for (auto const& tl : local->toplevels) {
        if (!tl->closed && tl->identifier == target_identifier) {
            target_handle = tl->handle;
            break;
        }
    }
    if (!target_handle) {
        balvr_wl_capture_destroy(local);
        return;
    }

    // create_source(source, toplevel_handle) -> opcode 0
    struct wl_proxy* source = wl_proxy_marshal_flags(
        local->ft_source_mgr,
        0,
        &ext_image_capture_source_v1_interface,
        1,
        0,
        nullptr,
        target_handle
    );
    if (!source) {
        balvr_wl_capture_destroy(local);
        return;
    }

    // create_session(session, source, options=1 [paint_cursors]) -> opcode 0
    struct wl_proxy* session = wl_proxy_marshal_flags(
        local->copy_mgr,
        0,
        &ext_image_copy_capture_session_v1_interface,
        1,
        0,
        nullptr,
        source,
        1u
    );
    if (!session) {
        wl_proxy_marshal_flags(source, 0, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);
        balvr_wl_capture_destroy(local);
        return;
    }

    ExtSessionState sess_state {};
    wl_proxy_add_listener(
        session,
        reinterpret_cast<void (**)(void)>(const_cast<ExtSessionListener*>(&kExtSessionListener)),
        &sess_state
    );
    wl_display_roundtrip(local->display);

    ShmBuffer shm_buf;
    auto const frame_period = std::chrono::microseconds(1'000'000 / std::max<uint32_t>(1, max_fps));

    while (!stop->load(std::memory_order_acquire) && !sess_state.stopped) {
        auto const frame_start = std::chrono::steady_clock::now();
        if (!sess_state.constraints_done || !sess_state.has_format || sess_state.width == 0
            || sess_state.height == 0) {
            if (!dispatch_with_timeout(local->display, 50)) {
                break;
            }
            continue;
        }

        uint32_t const stride = sess_state.width * 4;
        if (!shm_buf.allocate(
                local->shm, sess_state.width, sess_state.height, stride, sess_state.chosen_format
            )) {
            break;
        }

        // session.create_frame() -> opcode 0
        struct wl_proxy* frame = wl_proxy_marshal_flags(
            session, 0, &ext_image_copy_capture_frame_v1_interface, 1, 0, nullptr
        );
        if (!frame) {
            break;
        }
        ExtFrameState fstate {};
        wl_proxy_add_listener(
            frame,
            reinterpret_cast<void (**)(void)>(const_cast<ExtFrameListener*>(&kExtFrameListener)),
            &fstate
        );
        // attach_buffer (opcode 1), damage_buffer (opcode 2), capture (opcode 3)
        wl_proxy_marshal_flags(frame, 1, nullptr, 1, 0, shm_buf.buffer);
        wl_proxy_marshal_flags(
            frame, 2, nullptr, 1, 0, 0, 0, (int32_t)sess_state.width, (int32_t)sess_state.height
        );
        wl_proxy_marshal_flags(frame, 3, nullptr, 1, 0);

        while (!fstate.done && !stop->load(std::memory_order_acquire) && !sess_state.stopped) {
            if (!dispatch_with_timeout(local->display, 50)) {
                sess_state.stopped = true;
                break;
            }
        }

        // frame.destroy() -> opcode 0
        wl_proxy_marshal_flags(frame, 0, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);

        if (fstate.ready && cb) {
            int const px_fmt = wl_shm_to_pixel_format(shm_buf.wl_format);
            if (px_fmt >= 0) {
                cb(userdata, shm_buf.data, shm_buf.stride, shm_buf.width, shm_buf.height, px_fmt);
            }
        } else if (fstate.fail_reason == 2) {
            break; // stopped
        }

        auto const elapsed = std::chrono::steady_clock::now() - frame_start;
        if (elapsed < frame_period) {
            std::this_thread::sleep_for(frame_period - elapsed);
        }
    }

    shm_buf.reset();
    // session.destroy() -> opcode 1
    wl_proxy_marshal_flags(session, 1, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);
    // source.destroy() -> opcode 0
    wl_proxy_marshal_flags(source, 0, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);
    balvr_wl_capture_destroy(local);
}

// ============================================================================
// Mode 2 worker: hyprland-toplevel-export-v1 (older Hyprland fallback)
// ============================================================================

struct HyprFrameState {
    uint32_t format = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t stride = 0;
    bool has_shm = false;
    bool buffer_done = false;
    bool done = false;
    bool ready = false;
};

struct HyprFrameListener {
    void (*buffer)(void*, struct wl_proxy*, uint32_t, uint32_t, uint32_t, uint32_t);
    void (*damage)(void*, struct wl_proxy*, uint32_t, uint32_t, uint32_t, uint32_t);
    void (*flags)(void*, struct wl_proxy*, uint32_t);
    void (*ready)(void*, struct wl_proxy*, uint32_t, uint32_t, uint32_t);
    void (*failed)(void*, struct wl_proxy*);
    void (*linux_dmabuf)(void*, struct wl_proxy*, uint32_t, uint32_t, uint32_t);
    void (*buffer_done)(void*, struct wl_proxy*);
};

void hypr_frame_buffer(
    void* d, struct wl_proxy*, uint32_t fmt, uint32_t w, uint32_t h, uint32_t stride
) {
    auto* f = static_cast<HyprFrameState*>(d);
    if (wl_shm_to_pixel_format(fmt) >= 0) {
        f->format = fmt;
        f->width = w;
        f->height = h;
        f->stride = stride;
        f->has_shm = true;
    }
}
void hypr_frame_damage(void*, struct wl_proxy*, uint32_t, uint32_t, uint32_t, uint32_t) {}
void hypr_frame_flags(void*, struct wl_proxy*, uint32_t) {}
void hypr_frame_ready(void* d, struct wl_proxy*, uint32_t, uint32_t, uint32_t) {
    auto* f = static_cast<HyprFrameState*>(d);
    f->ready = true;
    f->done = true;
}
void hypr_frame_failed(void* d, struct wl_proxy*) {
    auto* f = static_cast<HyprFrameState*>(d);
    f->ready = false;
    f->done = true;
}
void hypr_frame_dmabuf(void*, struct wl_proxy*, uint32_t, uint32_t, uint32_t) {}
void hypr_frame_buffer_done(void* d, struct wl_proxy*) {
    static_cast<HyprFrameState*>(d)->buffer_done = true;
}

static const HyprFrameListener kHyprFrameListener = {
    hypr_frame_buffer, hypr_frame_damage, hypr_frame_flags, hypr_frame_ready,
    hypr_frame_failed, hypr_frame_dmabuf, hypr_frame_buffer_done,
};

void run_hypr_capture_worker(
    uint32_t handle,
    uint32_t max_fps,
    balvr_wl_frame_cb cb,
    void* userdata,
    std::atomic<bool>* stop
) {
    balvr_wl_capture* local = balvr_wl_capture_create();
    if (!local || !local->hypr_mgr || !local->shm) {
        balvr_wl_capture_destroy(local);
        return;
    }

    ShmBuffer shm_buf;
    auto const frame_period = std::chrono::microseconds(1'000'000 / std::max<uint32_t>(1, max_fps));
    int consecutive_failures = 0;

    while (!stop->load(std::memory_order_acquire)) {
        auto const frame_start = std::chrono::steady_clock::now();
        // capture_toplevel(frame, overlay_cursor=1, handle) -> opcode 0
        struct wl_proxy* frame = wl_proxy_marshal_flags(
            local->hypr_mgr,
            0,
            &hyprland_toplevel_export_frame_v1_interface,
            wl_proxy_get_version(local->hypr_mgr),
            0,
            nullptr,
            1,
            handle
        );
        if (!frame) {
            break;
        }
        HyprFrameState fstate {};
        wl_proxy_add_listener(
            frame,
            reinterpret_cast<void (**)(void)>(const_cast<HyprFrameListener*>(&kHyprFrameListener)),
            &fstate
        );

        while (!fstate.buffer_done && !fstate.done && !stop->load(std::memory_order_acquire)) {
            if (!dispatch_with_timeout(local->display, 50)) {
                fstate.done = true;
                break;
            }
        }

        if (fstate.buffer_done && !fstate.done && fstate.has_shm
            && shm_buf.allocate(
                local->shm, fstate.width, fstate.height, fstate.stride, fstate.format
            )) {
            // copy(buffer, ignore_damage=1) -> opcode 0
            wl_proxy_marshal_flags(frame, 0, nullptr, 1, 0, shm_buf.buffer, 1);
            while (!fstate.done && !stop->load(std::memory_order_acquire)) {
                if (!dispatch_with_timeout(local->display, 50)) {
                    break;
                }
            }
        }

        // frame.destroy() -> opcode 1
        wl_proxy_marshal_flags(frame, 1, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);

        if (fstate.ready && cb) {
            consecutive_failures = 0;
            int const px_fmt = wl_shm_to_pixel_format(shm_buf.wl_format);
            if (px_fmt >= 0) {
                cb(userdata, shm_buf.data, shm_buf.stride, shm_buf.width, shm_buf.height, px_fmt);
            }
        } else {
            if (++consecutive_failures > 30) {
                break;
            }
        }

        auto const elapsed = std::chrono::steady_clock::now() - frame_start;
        if (elapsed < frame_period) {
            std::this_thread::sleep_for(frame_period - elapsed);
        }
    }

    shm_buf.reset();
    balvr_wl_capture_destroy(local);
}

} // namespace

extern "C" {

balvr_wl_capture* balvr_wl_capture_create(void) {
    struct wl_display* display = wl_display_connect(nullptr);
    if (!display) {
        return nullptr;
    }
    auto* cap = new balvr_wl_capture();
    cap->display = display;
    cap->registry = wl_display_get_registry(display);
    wl_registry_add_listener(cap->registry, &kRegistryListener, cap);
    wl_display_roundtrip(display);
    // Second roundtrip receives initial ext_foreign_toplevel_list_v1 toplevel events.
    wl_display_roundtrip(display);

    if (cap->shm && cap->copy_mgr && cap->ft_source_mgr && cap->ftl_list) {
        cap->mode = 1;
    } else if (cap->shm && cap->hypr_mgr) {
        cap->mode = 2;
    } else {
        balvr_wl_capture_destroy(cap);
        return nullptr;
    }
    return cap;
}

void balvr_wl_capture_destroy(balvr_wl_capture* cap) {
    if (!cap) {
        return;
    }
    for (auto& tl : cap->toplevels) {
        if (tl->handle) {
            wl_proxy_marshal_flags(tl->handle, 0, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);
            tl->handle = nullptr;
        }
    }
    cap->toplevels.clear();
    if (cap->ftl_list) {
        wl_proxy_marshal_flags(cap->ftl_list, 1, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);
    }
    if (cap->ft_source_mgr) {
        wl_proxy_marshal_flags(cap->ft_source_mgr, 1, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);
    }
    if (cap->copy_mgr) {
        wl_proxy_marshal_flags(cap->copy_mgr, 2, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);
    }
    if (cap->hypr_mgr) {
        wl_proxy_marshal_flags(cap->hypr_mgr, 1, nullptr, 1, WL_MARSHAL_FLAG_DESTROY);
    }
    if (cap->shm) {
        wl_shm_destroy(cap->shm);
    }
    if (cap->registry) {
        wl_registry_destroy(cap->registry);
    }
    if (cap->display) {
        wl_display_flush(cap->display);
        wl_display_disconnect(cap->display);
    }
    delete cap;
}

int balvr_wl_capture_mode(const balvr_wl_capture* cap) { return cap ? cap->mode : 0; }

size_t balvr_wl_capture_list_toplevels(
    balvr_wl_capture* cap, balvr_wl_toplevel_info* out, size_t max_count
) {
    if (!cap || cap->mode != 1 || !out || max_count == 0) {
        return 0;
    }
    std::lock_guard<std::mutex> lock(cap->mu);
    // Drain any pending toplevel added/closed/title updates.
    wl_display_roundtrip(cap->display);

    size_t written = 0;
    for (auto const& tl : cap->toplevels) {
        if (tl->closed || tl->identifier.empty() || written >= max_count) {
            continue;
        }
        auto& dst = out[written++];
        std::memset(&dst, 0, sizeof(dst));
        std::snprintf(dst.identifier, sizeof(dst.identifier), "%s", tl->identifier.c_str());
        std::snprintf(
            dst.title,
            sizeof(dst.title),
            "%s",
            tl->title.empty() ? (tl->app_id.empty() ? "Window" : tl->app_id.c_str())
                              : tl->title.c_str()
        );
        std::snprintf(dst.app_id, sizeof(dst.app_id), "%s", tl->app_id.c_str());
    }
    return written;
}

balvr_wl_window_stream* balvr_wl_capture_start_window(
    balvr_wl_capture* cap,
    const char* window_key,
    uint32_t max_fps,
    balvr_wl_frame_cb cb,
    void* userdata
) {
    if (!cap || !window_key || !cb) {
        return nullptr;
    }
    auto* st = new balvr_wl_window_stream();
    if (cap->mode == 1) {
        std::string id(window_key);
        st->worker = std::thread(run_ext_capture_worker, id, max_fps, cb, userdata, &st->stop);
    } else if (cap->mode == 2) {
        unsigned long long addr = std::strtoull(window_key, nullptr, 16);
        uint32_t const handle = static_cast<uint32_t>(addr & 0xFFFFFFFFULL);
        st->worker = std::thread(run_hypr_capture_worker, handle, max_fps, cb, userdata, &st->stop);
    } else {
        delete st;
        return nullptr;
    }
    return st;
}

void balvr_wl_capture_stop_window(balvr_wl_window_stream* stream) {
    if (!stream) {
        return;
    }
    stream->stop.store(true, std::memory_order_release);
    if (stream->worker.joinable()) {
        stream->worker.join();
    }
    delete stream;
}

} // extern "C"
