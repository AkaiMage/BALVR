#include "kde_screencast.h"

#include <cstdio>
#include <cstring>
#include <mutex>
#include <poll.h>
#include <string>
#include <wayland-client.h>

namespace {

// Minimal hand-written wl_interface definitions matching KDE plasma-wayland-protocols
// `screencast.xml` (zkde_screencast_unstable_v1 / zkde_screencast_stream_unstable_v1).

extern const struct wl_interface zkde_screencast_stream_unstable_v1_interface;

static const struct wl_interface* stream_output_types[] = {
    &zkde_screencast_stream_unstable_v1_interface,
    &wl_output_interface,
    nullptr,
};

static const struct wl_interface* stream_window_types[] = {
    &zkde_screencast_stream_unstable_v1_interface,
    nullptr,
    nullptr,
};

static const struct wl_message zkde_screencast_requests[] = {
    { "stream_output", "nou", stream_output_types },
    { "stream_window", "nsu", stream_window_types },
    { "destroy", "", nullptr },
};

static const struct wl_interface zkde_screencast_unstable_v1_interface = {
    "zkde_screencast_unstable_v1",
    2,
    3,
    zkde_screencast_requests,
    0,
    nullptr,
};

static const struct wl_message zkde_screencast_stream_requests[] = {
    { "close", "", nullptr },
};

static const struct wl_message zkde_screencast_stream_events[] = {
    { "closed", "", nullptr },
    { "created", "u", nullptr },
    { "failed", "s", nullptr },
};

const struct wl_interface zkde_screencast_stream_unstable_v1_interface = {
    "zkde_screencast_stream_unstable_v1",
    2,
    1,
    zkde_screencast_stream_requests,
    3,
    zkde_screencast_stream_events,
};

constexpr uint32_t OPCODE_STREAM_WINDOW = 1;
constexpr uint32_t OPCODE_DESTROY = 2;
constexpr uint32_t OPCODE_STREAM_CLOSE = 0;
constexpr uint32_t POINTER_EMBEDDED = 2;

struct StreamListener {
    void (*closed)(void* data, struct wl_proxy* stream);
    void (*created)(void* data, struct wl_proxy* stream, uint32_t node);
    void (*failed)(void* data, struct wl_proxy* stream, const char* error);
};

} // namespace

struct balvr_kde_screencast {
    std::mutex mu;
    struct wl_display* display = nullptr;
    struct wl_registry* registry = nullptr;
    struct wl_proxy* manager = nullptr;
    uint32_t version = 0;
};

struct balvr_kde_window_stream {
    balvr_kde_screencast* sc = nullptr;
    struct wl_proxy* proxy = nullptr;
    uint32_t node_id = 0;
    bool done = false;
    bool ok = false;
    std::string error;
};

namespace {

void registry_global(
    void* data,
    struct wl_registry* registry,
    uint32_t name,
    const char* interface,
    uint32_t version
) {
    auto* sc = static_cast<balvr_kde_screencast*>(data);
    if (std::strcmp(interface, "zkde_screencast_unstable_v1") == 0 && !sc->manager) {
        uint32_t const bind_ver = version >= 2 ? 2 : version;
        sc->manager = static_cast<struct wl_proxy*>(wl_registry_bind(
            registry, name, &zkde_screencast_unstable_v1_interface, bind_ver
        ));
        sc->version = bind_ver;
    }
}

void registry_global_remove(void*, struct wl_registry*, uint32_t) {}

static const struct wl_registry_listener kRegistryListener = {
    registry_global,
    registry_global_remove,
};

void on_stream_closed(void* data, struct wl_proxy*) {
    auto* st = static_cast<balvr_kde_window_stream*>(data);
    st->done = true;
}

void on_stream_created(void* data, struct wl_proxy*, uint32_t node) {
    auto* st = static_cast<balvr_kde_window_stream*>(data);
    st->node_id = node;
    st->ok = true;
    st->done = true;
}

void on_stream_failed(void* data, struct wl_proxy*, const char* error) {
    auto* st = static_cast<balvr_kde_window_stream*>(data);
    st->error = error ? error : "unknown error";
    st->ok = false;
    st->done = true;
}

static const StreamListener kStreamListener = {
    on_stream_closed,
    on_stream_created,
    on_stream_failed,
};

} // namespace

extern "C" {

balvr_kde_screencast* balvr_kde_screencast_create(void) {
    struct wl_display* display = wl_display_connect(nullptr);
    if (!display) {
        return nullptr;
    }
    auto* sc = new balvr_kde_screencast();
    sc->display = display;
    sc->registry = wl_display_get_registry(display);
    wl_registry_add_listener(sc->registry, &kRegistryListener, sc);
    wl_display_roundtrip(display);
    if (!sc->manager || sc->version < 2) {
        balvr_kde_screencast_destroy(sc);
        return nullptr;
    }
    return sc;
}

void balvr_kde_screencast_destroy(balvr_kde_screencast* sc) {
    if (!sc) {
        return;
    }
    if (sc->manager) {
        wl_proxy_marshal_flags(
            sc->manager,
            OPCODE_DESTROY,
            nullptr,
            wl_proxy_get_version(sc->manager),
            WL_MARSHAL_FLAG_DESTROY
        );
        sc->manager = nullptr;
    }
    if (sc->registry) {
        wl_registry_destroy(sc->registry);
        sc->registry = nullptr;
    }
    if (sc->display) {
        wl_display_flush(sc->display);
        wl_display_disconnect(sc->display);
        sc->display = nullptr;
    }
    delete sc;
}

balvr_kde_window_stream* balvr_kde_screencast_stream_window(
    balvr_kde_screencast* sc,
    const char* window_uuid,
    uint32_t* out_node_id,
    int timeout_ms
) {
    if (!sc || !sc->manager || !window_uuid || !out_node_id) {
        return nullptr;
    }
    std::lock_guard<std::mutex> lock(sc->mu);

    auto* st = new balvr_kde_window_stream();
    st->sc = sc;

    st->proxy = wl_proxy_marshal_flags(
        sc->manager,
        OPCODE_STREAM_WINDOW,
        &zkde_screencast_stream_unstable_v1_interface,
        wl_proxy_get_version(sc->manager),
        0,
        nullptr,
        window_uuid,
        POINTER_EMBEDDED
    );
    if (!st->proxy) {
        delete st;
        return nullptr;
    }

    wl_proxy_add_listener(
        st->proxy,
        reinterpret_cast<void (**)(void)>(const_cast<StreamListener*>(&kStreamListener)),
        st
    );

    if (wl_display_flush(sc->display) < 0) {
        balvr_kde_window_stream_destroy(st);
        return nullptr;
    }

    int const fd = wl_display_get_fd(sc->display);
    int remaining = timeout_ms > 0 ? timeout_ms : 1500;
    while (!st->done && remaining > 0) {
        while (wl_display_prepare_read(sc->display) != 0) {
            if (wl_display_dispatch_pending(sc->display) < 0) {
                st->done = true;
                break;
            }
        }
        if (st->done) {
            wl_display_cancel_read(sc->display);
            break;
        }
        wl_display_flush(sc->display);
        struct pollfd pfd { fd, POLLIN, 0 };
        int const step = remaining < 100 ? remaining : 100;
        int const pr = poll(&pfd, 1, step);
        remaining -= step;
        if (pr > 0) {
            if (wl_display_read_events(sc->display) < 0) {
                break;
            }
            if (wl_display_dispatch_pending(sc->display) < 0) {
                break;
            }
        } else {
            wl_display_cancel_read(sc->display);
            if (pr < 0) {
                break;
            }
        }
    }

    if (!st->ok || st->node_id == 0) {
        fprintf(
            stderr,
            "kde_screencast: stream_window(%s) failed: %s\n",
            window_uuid,
            st->error.empty() ? "timeout or rejected" : st->error.c_str()
        );
        wl_proxy_marshal_flags(
            st->proxy,
            OPCODE_STREAM_CLOSE,
            nullptr,
            wl_proxy_get_version(st->proxy),
            WL_MARSHAL_FLAG_DESTROY
        );
        wl_display_flush(sc->display);
        delete st;
        return nullptr;
    }

    *out_node_id = st->node_id;
    return st;
}

void balvr_kde_window_stream_destroy(balvr_kde_window_stream* st) {
    if (!st) {
        return;
    }
    if (st->sc && st->proxy) {
        std::lock_guard<std::mutex> lock(st->sc->mu);
        wl_proxy_marshal_flags(
            st->proxy,
            OPCODE_STREAM_CLOSE,
            nullptr,
            wl_proxy_get_version(st->proxy),
            WL_MARSHAL_FLAG_DESTROY
        );
        wl_display_flush(st->sc->display);
    }
    delete st;
}

} // extern "C"
