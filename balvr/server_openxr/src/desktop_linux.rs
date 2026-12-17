//! Linux desktop streamer and VR overlay sidecar (`balvr_desktop_streamer`).
//!
//! Uses `xdg-desktop-portal` (`RemoteDesktop` + `ScreenCast`) via `ashpd` for Wayland/KDE
//! screen capture + pointer/keyboard input injection, `pipewire` (`libspa`) for receiving video
//! frames, and `desktop_encode_linux.cpp` (FFmpeg VA-API) for hardware H.264/HEVC/AV1 encoding.

use ashpd::desktop::{
    PersistMode, Session,
    remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use balvr_common::{error, info, parking_lot::Mutex};
use balvr_filesystem as afs;
use balvr_packets::{
    DesktopCursor, DesktopKey, DesktopPointer, DesktopScroll, DesktopSourceInfo, DesktopStreamInfo,
    DesktopStreams, StreamSourceId,
    overlay_ipc::{self, OverlayIpcFromServer, OverlayIpcToServer, OverlayServerInit},
};
use balvr_server_core::{ServerCoreContext, ServerCoreEvent, StreamerKind};
use balvr_session::{CodecType, DesktopStreamLayout};
use pipewire as pw;
use pw::{
    properties::properties,
    spa::{
        self,
        param::format::{MediaSubtype, MediaType},
        param::format_utils,
        param::video::{VideoFormat, VideoInfoRaw},
        pod::{Pod, Value, ValueArray, serialize::PodSerializer},
        utils::{Direction, Fraction, Rectangle},
    },
};
use serde::Deserialize;
use std::{
    collections::hash_map::DefaultHasher,
    ffi::c_void,
    fs,
    hash::{Hash, Hasher},
    io::{BufReader, BufWriter, Cursor},
    net::TcpStream,
    os::fd::OwnedFd,
    path::PathBuf,
    process::Command,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

fn dlog(msg: &str) {
    info!("{msg}");
}

const PICTURE_ALIGN: u32 = 16;
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

type NalCallback = unsafe extern "C" fn(
    userdata: *mut c_void,
    data: *const u8,
    size: usize,
    timestamp_us: u64,
    is_idr: i32,
    is_config: i32,
);

unsafe extern "C" {
    fn balvr_linux_desktop_encoder_create(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
        codec: i32,
        use_10bit: i32,
        adapter_index: i32,
        cb: NalCallback,
        userdata: *mut c_void,
    ) -> *mut c_void;
    fn balvr_linux_desktop_encoder_set_bitrate(enc: *mut c_void, bitrate_bps: u64, fps: u32);
    fn balvr_linux_desktop_encoder_encode_frame(
        enc: *mut c_void,
        pixels: *const u8,
        stride: u32,
        src_w: u32,
        src_h: u32,
        pixel_format: i32,
        timestamp_us: u64,
        force_idr: i32,
    ) -> i32;
    fn balvr_linux_desktop_encoder_encode_dmabuf(
        enc: *mut c_void,
        dmabuf_fd: i32,
        stride: u32,
        offset: u32,
        src_w: u32,
        src_h: u32,
        drm_modifier: u64,
        pixel_format: i32,
        timestamp_us: u64,
        force_idr: i32,
    ) -> i32;
    fn balvr_linux_desktop_encoder_destroy(enc: *mut c_void);

    fn balvr_kde_screencast_create() -> *mut c_void;
    fn balvr_kde_screencast_destroy(sc: *mut c_void);
    fn balvr_kde_screencast_stream_window(
        sc: *mut c_void,
        window_uuid: *const std::ffi::c_char,
        out_node_id: *mut u32,
        timeout_ms: i32,
    ) -> *mut c_void;
    fn balvr_kde_window_stream_destroy(stream: *mut c_void);

    fn balvr_wl_capture_create() -> *mut c_void;
    fn balvr_wl_capture_destroy(cap: *mut c_void);
    fn balvr_wl_capture_mode(cap: *const c_void) -> i32;
    fn balvr_wl_capture_list_toplevels(
        cap: *mut c_void,
        out: *mut WlToplevelInfo,
        max_count: usize,
    ) -> usize;
    fn balvr_wl_capture_start_window(
        cap: *mut c_void,
        window_key: *const std::ffi::c_char,
        max_fps: u32,
        cb: WlFrameCallback,
        userdata: *mut c_void,
    ) -> *mut c_void;
    fn balvr_wl_capture_stop_window(stream: *mut c_void);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WlToplevelInfo {
    identifier: [std::ffi::c_char; 256],
    title: [std::ffi::c_char; 256],
    app_id: [std::ffi::c_char; 256],
}

impl Default for WlToplevelInfo {
    fn default() -> Self {
        Self {
            identifier: [0; 256],
            title: [0; 256],
            app_id: [0; 256],
        }
    }
}

type WlFrameCallback = unsafe extern "C" fn(
    userdata: *mut c_void,
    pixels: *const u8,
    stride: u32,
    width: u32,
    height: u32,
    pixel_format: i32,
);

struct WlCaptureHandle(*mut c_void);
unsafe impl Send for WlCaptureHandle {}
unsafe impl Sync for WlCaptureHandle {}
impl Drop for WlCaptureHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { balvr_wl_capture_destroy(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

struct WlWindowStreamHandle(*mut c_void);
unsafe impl Send for WlWindowStreamHandle {}
impl Drop for WlWindowStreamHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { balvr_wl_capture_stop_window(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

struct KdeScreencastHandle(*mut c_void);
unsafe impl Send for KdeScreencastHandle {}
unsafe impl Sync for KdeScreencastHandle {}
impl Drop for KdeScreencastHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { balvr_kde_screencast_destroy(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

struct KdeWindowStreamHandle(*mut c_void);
unsafe impl Send for KdeWindowStreamHandle {}
impl Drop for KdeWindowStreamHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { balvr_kde_window_stream_destroy(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

trait DesktopSessionSink: Send + Sync {
    fn alloc_video_payload(&self, data: &[u8]) -> Vec<u8>;
    fn send_desktop_video(
        &self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        nal: Vec<u8>,
    );
    fn set_desktop_decoder_config(&self, stream: u8, codec: CodecType, config_nal: Vec<u8>);
    fn publish_desktop_streams(&self, streams: DesktopStreams);
    fn publish_pc_composite_textures(
        &self,
        _textures: Vec<balvr_packets::overlay_ipc::PcCompositeTextureInfo>,
    ) {
    }
    fn desktop_bitrate_bps(&self) -> u64;
}

impl DesktopSessionSink for ServerCoreContext {
    fn alloc_video_payload(&self, data: &[u8]) -> Vec<u8> {
        ServerCoreContext::alloc_video_payload(self, data)
    }

    fn send_desktop_video(
        &self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        nal: Vec<u8>,
    ) {
        ServerCoreContext::send_desktop_video(
            self,
            stream,
            timestamp,
            is_idr,
            is_frame_complete,
            None,
            nal,
        );
    }

    fn set_desktop_decoder_config(&self, stream: u8, codec: CodecType, config_nal: Vec<u8>) {
        ServerCoreContext::set_desktop_decoder_config(self, stream, codec, config_nal);
    }

    fn publish_desktop_streams(&self, streams: DesktopStreams) {
        ServerCoreContext::publish_desktop_streams(self, streams);
    }

    fn desktop_bitrate_bps(&self) -> u64 {
        ServerCoreContext::desktop_bitrate_bps(self)
    }
}

struct OverlayIpcSink {
    writer: Mutex<BufWriter<TcpStream>>,
    bitrate_bps: AtomicU64,
}

impl DesktopSessionSink for OverlayIpcSink {
    fn alloc_video_payload(&self, data: &[u8]) -> Vec<u8> {
        data.to_vec()
    }

    fn send_desktop_video(
        &self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        nal: Vec<u8>,
    ) {
        let _ = overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &OverlayIpcToServer::Video {
                stream,
                timestamp_us: u64::try_from(timestamp.as_micros()).unwrap_or(u64::MAX),
                is_idr,
                is_frame_complete,
                foveation_center: None,
                nal,
            },
        );
    }

    fn set_desktop_decoder_config(&self, stream: u8, codec: CodecType, config_nal: Vec<u8>) {
        let _ = overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &OverlayIpcToServer::DecoderConfig {
                stream,
                codec,
                config_nal,
            },
        );
    }

    fn publish_desktop_streams(&self, streams: DesktopStreams) {
        let _ = overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &OverlayIpcToServer::Streams(streams),
        );
    }

    fn publish_pc_composite_textures(
        &self,
        textures: Vec<balvr_packets::overlay_ipc::PcCompositeTextureInfo>,
    ) {
        let _ = overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &OverlayIpcToServer::PcCompositeTextures(textures),
        );
    }

    fn desktop_bitrate_bps(&self) -> u64 {
        self.bitrate_bps.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug)]
struct CapturedStreamMeta {
    stream_idx: u8,
    source_id: StreamSourceId,
    node_id: u32,
    logical_x: i32,
    logical_y: i32,
    logical_width: u32,
    logical_height: u32,
    width: u32,
    height: u32,
    enc_width: u32,
    enc_height: u32,
    ready: bool,
    name: String,
}

#[derive(Clone, Debug, Deserialize)]
struct KWinWindowInfo {
    id: String,
    title: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[derive(Clone, Debug)]
struct MappedWindow {
    source_id: StreamSourceId,
    /// KWin UUID (KDE), ext-foreign-toplevel identifier (mode 1), or Hyprland hex address (mode 2).
    capture_key: String,
    /// Optional Hyprland address (e.g. "0x...") for focusing on click.
    hypr_address: Option<String>,
    title: String,
    node_id: u32,
    /// Logical coordinates inside the monitor's stream (for pointer input).
    rel_x: f64,
    rel_y: f64,
    w: f64,
    h: f64,
}

#[derive(Default)]
struct SharedCatalog {
    streams: Vec<CapturedStreamMeta>,
    windows: Vec<MappedWindow>,
    pc_textures: Vec<balvr_packets::overlay_ipc::PcCompositeTextureInfo>,
}

fn upsert_pc_texture(
    sink: &Arc<dyn DesktopSessionSink>,
    catalog: &Arc<Mutex<SharedCatalog>>,
    info: balvr_packets::overlay_ipc::PcCompositeTextureInfo,
) {
    let textures = {
        let mut cat = catalog.lock();
        if let Some(existing) = cat.pc_textures.iter_mut().find(|t| t.source == info.source) {
            *existing = info;
        } else {
            cat.pc_textures.push(info);
        }
        cat.pc_textures.clone()
    };
    sink.publish_pc_composite_textures(textures);
}

struct KWinCatalogReceiver {
    tx: Mutex<Option<tokio::sync::oneshot::Sender<String>>>,
}

#[zbus::interface(name = "org.balvr.Catalog")]
impl KWinCatalogReceiver {
    fn windows(&self, json: String) {
        if let Some(tx) = self.tx.lock().take() {
            let _ = tx.send(json);
        }
    }
}

async fn query_kwin_windows(conn: &zbus::Connection) -> Vec<KWinWindowInfo> {
    if !std::env::var("XDG_CURRENT_DESKTOP")
        .map(|v| v.to_ascii_uppercase().contains("KDE"))
        .unwrap_or(false)
    {
        return Vec::new();
    }
    let Some(unique_name) = conn.unique_name().map(|n| n.as_str().to_owned()) else {
        return Vec::new();
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let receiver = KWinCatalogReceiver {
        tx: Mutex::new(Some(tx)),
    };
    let obj_path = "/org/balvr/Catalog";
    if conn.object_server().at(obj_path, receiver).await.is_err() {
        return Vec::new();
    }

    static KWIN_ENUM_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = KWIN_ENUM_SEQ.fetch_add(1, Ordering::Relaxed);
    let plugin = format!("balvr_enum_win_{}_{}", std::process::id(), seq);
    let script_path = std::env::temp_dir().join(format!("{plugin}.js"));
    let script = format!(
        r#"(function() {{
    var list = (typeof workspace.windowList === "function")
        ? workspace.windowList()
        : (typeof workspace.clientList === "function" ? workspace.clientList() : []);
    var out = [];
    for (var i = 0; i < list.length; i++) {{
        var w = list[i];
        if (!w) continue;
        if (w.desktopWindow || w.dock || w.splash || w.utility || w.dialog || w.tooltip) continue;
        if (w.normalWindow === false) continue;
        var g = w.frameGeometry;
        if (!g || g.width < 64 || g.height < 64) continue;
        var title = (w.caption && w.caption.length > 0) ? String(w.caption) : String(w.resourceClass || "Window");
        var id = String(w.internalId || (w.resourceClass + ":" + i));
        out.push({{ id: id, title: title, x: g.x, y: g.y, w: g.width, h: g.height }});
    }}
    callDBus("{unique_name}", "{obj_path}", "org.balvr.Catalog", "Windows", JSON.stringify(out));
}})();
"#
    );

    if fs::write(&script_path, script).is_ok() {
        if let Ok(out) = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.kde.KWin",
                "--object-path",
                "/Scripting",
                "--method",
                "org.kde.kwin.Scripting.loadScript",
                &script_path.to_string_lossy(),
                &plugin,
            ])
            .output()
            && out.status.success()
        {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let script_id = stdout
                .trim()
                .trim_matches(|c: char| !c.is_ascii_digit())
                .to_owned();
            if !script_id.is_empty() {
                let path = format!("/Scripting/Script{script_id}");
                let _ = Command::new("gdbus")
                    .args([
                        "call",
                        "--session",
                        "--dest",
                        "org.kde.KWin",
                        "--object-path",
                        &path,
                        "--method",
                        "org.kde.kwin.Script.run",
                    ])
                    .output();
            }
            let _ = Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    "org.kde.KWin",
                    "--object-path",
                    "/Scripting",
                    "--method",
                    "org.kde.kwin.Scripting.unloadScript",
                    &plugin,
                ])
                .output();
        }
        let _ = fs::remove_file(&script_path);
    }

    let json = tokio::time::timeout(Duration::from_millis(250), rx)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let _ = conn
        .object_server()
        .remove::<KWinCatalogReceiver, _>(obj_path)
        .await;

    serde_json::from_str::<Vec<KWinWindowInfo>>(&json).unwrap_or_default()
}

fn map_windows_to_streams(
    streams: &[CapturedStreamMeta],
    raw_windows: &[KWinWindowInfo],
) -> Vec<MappedWindow> {
    let mut out = Vec::new();
    for win in raw_windows {
        let cx = win.x + win.w * 0.5;
        let cy = win.y + win.h * 0.5;
        let Some((_, mon)) = streams.iter().enumerate().find(|(_, s)| {
            matches!(s.source_id, StreamSourceId::Monitor(_))
                && cx >= s.logical_x as f64
                && cx <= (s.logical_x as f64 + s.logical_width as f64)
                && cy >= s.logical_y as f64
                && cy <= (s.logical_y as f64 + s.logical_height as f64)
        }) else {
            continue;
        };
        let mw = mon.logical_width.max(1) as f64;
        let mh = mon.logical_height.max(1) as f64;
        let x0 = (win.x - mon.logical_x as f64).clamp(0.0, mw);
        let y0 = (win.y - mon.logical_y as f64).clamp(0.0, mh);
        let x1 = (win.x + win.w - mon.logical_x as f64).clamp(0.0, mw);
        let y1 = (win.y + win.h - mon.logical_y as f64).clamp(0.0, mh);
        if x1 - x0 < 32.0 || y1 - y0 < 32.0 {
            continue;
        }
        let mut h = DefaultHasher::new();
        win.id.hash(&mut h);
        let id = h.finish().max(1);
        out.push(MappedWindow {
            source_id: StreamSourceId::Window(id),
            capture_key: win.id.clone(),
            hypr_address: None,
            title: win.title.clone(),
            node_id: mon.node_id,
            rel_x: x0,
            rel_y: y0,
            w: x1 - x0,
            h: y1 - y0,
        });
    }
    out
}

#[derive(Clone, Debug, Deserialize)]
struct HyprClientInfo {
    address: String,
    title: String,
    #[serde(default)]
    class: String,
    #[serde(default)]
    at: [i32; 2],
    #[serde(default)]
    size: [i32; 2],
}

fn is_hyprland_desktop() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        || std::env::var("XDG_CURRENT_DESKTOP")
            .map(|v| v.to_ascii_uppercase().contains("HYPRLAND"))
            .unwrap_or(false)
}

fn query_hyprland_clients() -> Vec<HyprClientInfo> {
    if !is_hyprland_desktop() {
        return Vec::new();
    }
    let Ok(out) = Command::new("hyprctl").args(["clients", "-j"]).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    serde_json::from_slice::<Vec<HyprClientInfo>>(&out.stdout).unwrap_or_default()
}

fn focus_hyprland_window(address: &str) {
    let target = format!("address:{address}");
    let _ = Command::new("hyprctl")
        .args(["dispatch", "focuswindow", &target])
        .output();
}

fn cstr_to_string(buf: &[std::ffi::c_char]) -> String {
    unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn query_non_kde_windows(
    wl_cap: &WlCaptureHandle,
    streams: &[CapturedStreamMeta],
) -> Vec<MappedWindow> {
    let mode = unsafe { balvr_wl_capture_mode(wl_cap.0) };
    let default_mon = streams
        .iter()
        .find(|s| matches!(s.source_id, StreamSourceId::Monitor(_)));
    let hypr_clients = query_hyprland_clients();

    let mut out = Vec::new();
    if mode == 1 {
        let mut raw = vec![WlToplevelInfo::default(); 64];
        let count =
            unsafe { balvr_wl_capture_list_toplevels(wl_cap.0, raw.as_mut_ptr(), raw.len()) };
        for item in &raw[..count] {
            let id_str = cstr_to_string(&item.identifier);
            if id_str.is_empty() {
                continue;
            }
            let title = cstr_to_string(&item.title);
            let app_id = cstr_to_string(&item.app_id);
            let matched_hypr = hypr_clients.iter().find(|c| {
                (!title.is_empty() && c.title == title) || (!app_id.is_empty() && c.class == app_id)
            });

            let (mon, rel_x, rel_y, w, h, hypr_addr) = if let Some(hc) = matched_hypr {
                let cx = hc.at[0] as f64 + hc.size[0] as f64 * 0.5;
                let cy = hc.at[1] as f64 + hc.size[1] as f64 * 0.5;
                let mon = streams
                    .iter()
                    .find(|s| {
                        matches!(s.source_id, StreamSourceId::Monitor(_))
                            && cx >= s.logical_x as f64
                            && cx <= (s.logical_x as f64 + s.logical_width as f64)
                            && cy >= s.logical_y as f64
                            && cy <= (s.logical_y as f64 + s.logical_height as f64)
                    })
                    .or(default_mon);
                let mx = mon.map_or(0.0, |m| m.logical_x as f64);
                let my = mon.map_or(0.0, |m| m.logical_y as f64);
                (
                    mon,
                    (hc.at[0] as f64 - mx).max(0.0),
                    (hc.at[1] as f64 - my).max(0.0),
                    hc.size[0].max(64) as f64,
                    hc.size[1].max(64) as f64,
                    Some(hc.address.clone()),
                )
            } else {
                (
                    default_mon,
                    0.0,
                    0.0,
                    default_mon.map_or(1920.0, |m| m.logical_width as f64),
                    default_mon.map_or(1080.0, |m| m.logical_height as f64),
                    None,
                )
            };

            let mut hsh = DefaultHasher::new();
            id_str.hash(&mut hsh);
            out.push(MappedWindow {
                source_id: StreamSourceId::Window(hsh.finish().max(1)),
                capture_key: id_str,
                hypr_address: hypr_addr,
                title: if title.is_empty() { app_id } else { title },
                node_id: mon.map_or(0, |m| m.node_id),
                rel_x,
                rel_y,
                w,
                h,
            });
        }
    } else if mode == 2 {
        for hc in hypr_clients {
            if hc.size[0] < 64 || hc.size[1] < 64 {
                continue;
            }
            let cx = hc.at[0] as f64 + hc.size[0] as f64 * 0.5;
            let cy = hc.at[1] as f64 + hc.size[1] as f64 * 0.5;
            let mon = streams
                .iter()
                .find(|s| {
                    matches!(s.source_id, StreamSourceId::Monitor(_))
                        && cx >= s.logical_x as f64
                        && cx <= (s.logical_x as f64 + s.logical_width as f64)
                        && cy >= s.logical_y as f64
                        && cy <= (s.logical_y as f64 + s.logical_height as f64)
                })
                .or(default_mon);
            let mx = mon.map_or(0.0, |m| m.logical_x as f64);
            let my = mon.map_or(0.0, |m| m.logical_y as f64);
            let mut hsh = DefaultHasher::new();
            hc.address.hash(&mut hsh);
            out.push(MappedWindow {
                source_id: StreamSourceId::Window(hsh.finish().max(1)),
                capture_key: hc.address.clone(),
                hypr_address: Some(hc.address),
                title: if hc.title.is_empty() {
                    hc.class
                } else {
                    hc.title
                },
                node_id: mon.map_or(0, |m| m.node_id),
                rel_x: (hc.at[0] as f64 - mx).max(0.0),
                rel_y: (hc.at[1] as f64 - my).max(0.0),
                w: hc.size[0] as f64,
                h: hc.size[1] as f64,
            });
        }
    }
    out
}

struct WlShmEncoderState {
    stream_idx: u8,
    source_id: StreamSourceId,
    params: EncodeParams,
    sink: Arc<dyn DesktopSessionSink>,
    catalog: Arc<Mutex<SharedCatalog>>,
    active: Arc<AtomicBool>,
    idr_flags: Arc<Mutex<Vec<bool>>>,
    encoder: *mut c_void,
    shm_overlay: Option<ShmOverlayBuffer>,
    cb_state: Box<CallbackState>,
    enc_w: u32,
    enc_h: u32,
    last_bitrate: u64,
}

impl Drop for WlShmEncoderState {
    fn drop(&mut self) {
        if !self.encoder.is_null() {
            unsafe { balvr_linux_desktop_encoder_destroy(self.encoder) };
            self.encoder = std::ptr::null_mut();
        }
    }
}

unsafe extern "C" fn on_wl_shm_frame(
    userdata: *mut c_void,
    pixels: *const u8,
    stride: u32,
    width: u32,
    height: u32,
    pixel_format: i32,
) {
    if userdata.is_null() || pixels.is_null() || width == 0 || height == 0 {
        return;
    }
    let state = unsafe { &mut *(userdata as *mut WlShmEncoderState) };
    if !state.active.load(Ordering::Acquire) {
        return;
    }
    if state.params.pc_composite_only {
        let px_fmt = pixel_format as u32;
        let need_new = state
            .shm_overlay
            .as_ref()
            .is_none_or(|b| b.width != width || b.height != height);
        if need_new {
            state.shm_overlay = ShmOverlayBuffer::new(width, height, px_fmt);
            if let Some(buf) = &state.shm_overlay {
                upsert_pc_texture(
                    &state.sink,
                    &state.catalog,
                    balvr_packets::overlay_ipc::PcCompositeTextureInfo {
                        source: state.source_id,
                        shared_handle: buf.handle,
                        width,
                        height,
                        dxgi_format: px_fmt,
                    },
                );
            }
        }
        if let Some(buf) = &mut state.shm_overlay {
            let slice = unsafe {
                std::slice::from_raw_parts(pixels, (stride as usize) * (height as usize))
            };
            buf.write_frame(slice, stride, px_fmt);
        }
        return;
    }
    let (tw, th) = target_dimensions(width, height, state.params.max_long_side);
    if state.encoder.is_null() || tw != state.enc_w || th != state.enc_h {
        if !state.encoder.is_null() {
            unsafe { balvr_linux_desktop_encoder_destroy(state.encoder) };
            state.encoder = std::ptr::null_mut();
        }
        state.enc_w = tw;
        state.enc_h = th;
        {
            let mut cat = state.catalog.lock();
            if let Some(m) = cat
                .streams
                .iter_mut()
                .find(|m| m.stream_idx == state.stream_idx)
            {
                m.width = width;
                m.height = height;
                m.enc_width = tw;
                m.enc_height = th;
                m.ready = true;
            }
        }
        let stream_count = state.catalog.lock().streams.len().max(1) as u64;
        let total_br = state.sink.desktop_bitrate_bps().max(10_000_000);
        let per_stream_br = (total_br / stream_count).max(4_000_000);
        state.last_bitrate = per_stream_br;
        let cb_ptr = (&*state.cb_state as *const CallbackState) as *mut c_void;
        state.encoder = unsafe {
            balvr_linux_desktop_encoder_create(
                tw,
                th,
                state.params.refresh_rate.round().max(1.0) as u32,
                per_stream_br,
                codec_to_ffi(state.params.codec),
                0,
                state.params.adapter_index,
                on_encoded_nal,
                cb_ptr,
            )
        };
        publish_shared_catalog(&state.sink, &state.catalog);
        if state.encoder.is_null() {
            error!(
                "Linux Wayland window encoder creation failed for stream {} ({tw}x{th})",
                state.stream_idx
            );
            return;
        }
    }

    let force_idr = {
        let mut flags = state.idr_flags.lock();
        let idx = state.stream_idx as usize;
        if idx < flags.len() && flags[idx] {
            flags[idx] = false;
            1
        } else {
            0
        }
    };
    let ts_us = u64::try_from(EPOCH.elapsed().as_micros()).unwrap_or(u64::MAX);
    unsafe {
        balvr_linux_desktop_encoder_encode_frame(
            state.encoder,
            pixels,
            stride,
            width,
            height,
            pixel_format,
            ts_us,
            force_idr,
        );
    }
}

#[derive(Clone, Debug)]
struct EncodeParams {
    codec: CodecType,
    refresh_rate: f32,
    max_long_side: u32,
    adapter_index: i32,
    /// When true (`--overlay` VR mode), write raw pixels into `/dev/shm/balvr_pc_ovl_*`
    /// for PC-side Vulkan compositing instead of VA-API video encoding.
    pc_composite_only: bool,
}

const PC_OVL_SHM_MAGIC: u32 = 0x424F_5632; // 'BOV2' (double-buffered, 4096-byte page-aligned)
const PC_OVL_DMABUF_MAGIC: u32 = 0x424F_5644; // 'BOVD' (zero-copy DMA-BUF header)
const PC_OVL_SHM_HEADER_BYTES: usize = 4096;
static PC_OVL_SLOT_SEQ: AtomicU64 = AtomicU64::new(1);

struct DmabufRegistry {
    fds: Mutex<std::collections::HashMap<(u32, u32), std::os::fd::OwnedFd>>,
}

static DMABUF_REGISTRY: std::sync::OnceLock<Arc<DmabufRegistry>> = std::sync::OnceLock::new();

fn start_dmabuf_registry() -> Arc<DmabufRegistry> {
    DMABUF_REGISTRY
        .get_or_init(|| {
            let reg = Arc::new(DmabufRegistry {
                fds: Mutex::new(std::collections::HashMap::new()),
            });
            let pid = std::process::id();
            let sock_path = format!("/tmp/balvr_pc_dmabuf_{pid}.sock");
            let _ = fs::remove_file(&sock_path);
            if let Ok(listener) = std::os::unix::net::UnixListener::bind(&sock_path) {
                let reg_srv = Arc::clone(&reg);
                let _ = thread::Builder::new()
                    .name("balvr-dmabuf-srv".into())
                    .spawn(move || {
                        use std::io::Read;
                        use std::os::fd::AsRawFd;
                        for stream in listener.incoming().flatten() {
                            let mut stream = stream;
                            let mut req = [0u8; 8];
                            if stream.read_exact(&mut req).is_err() {
                                continue;
                            }
                            let slot = u32::from_le_bytes([req[0], req[1], req[2], req[3]]);
                            let buf_idx = u32::from_le_bytes([req[4], req[5], req[6], req[7]]);
                            let fd_opt = {
                                let map = reg_srv.fds.lock();
                                map.get(&(slot, buf_idx)).map(|f| f.as_raw_fd())
                            };
                            if let Some(send_fd) = fd_opt {
                                unsafe {
                                    let mut data = [b'K'];
                                    let mut iov = libc::iovec {
                                        iov_base: data.as_mut_ptr() as *mut c_void,
                                        iov_len: 1,
                                    };
                                    let mut cmsg_buf = [0u8; 64];
                                    let cmsg_space =
                                        libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32)
                                            as usize;
                                    let mut msg: libc::msghdr = std::mem::zeroed();
                                    msg.msg_iov = &mut iov;
                                    msg.msg_iovlen = 1;
                                    msg.msg_control = cmsg_buf.as_mut_ptr() as *mut c_void;
                                    msg.msg_controllen = cmsg_space as _;
                                    let cmsg = libc::CMSG_FIRSTHDR(&msg);
                                    if !cmsg.is_null() {
                                        (*cmsg).cmsg_level = libc::SOL_SOCKET;
                                        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                                        (*cmsg).cmsg_len =
                                            libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as _;
                                        std::ptr::copy_nonoverlapping(
                                            &send_fd as *const i32 as *const u8,
                                            libc::CMSG_DATA(cmsg),
                                            std::mem::size_of::<i32>(),
                                        );
                                    }
                                    let _ = libc::sendmsg(stream.as_raw_fd(), &msg, 0);
                                }
                            } else {
                                use std::io::Write;
                                let _ = stream.write_all(b"E");
                            }
                        }
                    });
            }
            reg
        })
        .clone()
}

fn register_dmabuf_fd(slot: u32, buf_idx: u32, raw_fd: i32) -> bool {
    let dup_fd = unsafe { libc::fcntl(raw_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return false;
    }
    use std::os::fd::FromRawFd;
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(dup_fd) };
    let reg = start_dmabuf_registry();
    reg.fds.lock().insert((slot, buf_idx), owned);
    true
}

fn unregister_dmabuf_slot(slot: u32) {
    if let Some(reg) = DMABUF_REGISTRY.get() {
        reg.fds.lock().retain(|&(s, _), _| s != slot);
    }
}

struct ShmDmabufHeader {
    path: PathBuf,
    slot: u32,
    handle: u64,
    ptr: *mut u8,
    seq: u32,
}

unsafe impl Send for ShmDmabufHeader {}

impl ShmDmabufHeader {
    fn new(width: u32, height: u32, pixel_format: u32, modifier: u64) -> Option<Self> {
        let slot = PC_OVL_SLOT_SEQ.fetch_add(1, Ordering::Relaxed) as u32;
        let pid = std::process::id();
        let handle = ((pid as u64) << 32) | (slot as u64);
        let path = PathBuf::from(format!("/dev/shm/balvr_pc_ovl_{pid}_{slot}"));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .ok()?;
        file.set_len(PC_OVL_SHM_HEADER_BYTES as u64).ok()?;
        use std::os::fd::AsRawFd;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PC_OVL_SHM_HEADER_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            let _ = fs::remove_file(&path);
            return None;
        }
        let header = ptr as *mut u32;
        unsafe {
            std::ptr::write_bytes(ptr, 0, PC_OVL_SHM_HEADER_BYTES);
            *header.add(0) = PC_OVL_DMABUF_MAGIC;
            *header.add(1) = 0;
            *header.add(2) = width;
            *header.add(3) = height;
            *header.add(4) = width * 4;
            *header.add(5) = pixel_format;
            *header.add(6) = 0; // active_buf_idx
            *header.add(7) = 0; // offset
            *header.add(8) = (modifier & 0xFFFF_FFFF) as u32;
            *header.add(9) = (modifier >> 32) as u32;
        }
        Some(Self {
            path,
            slot,
            handle,
            ptr: ptr as *mut u8,
            seq: 0,
        })
    }

    fn publish(&mut self, buf_idx: u32, stride: u32, offset: u32, pixel_format: u32) {
        unsafe {
            let header = self.ptr as *mut std::sync::atomic::AtomicU32;
            (*header.add(4)).store(stride, Ordering::Relaxed);
            (*header.add(5)).store(pixel_format, Ordering::Relaxed);
            (*header.add(6)).store(buf_idx, Ordering::Relaxed);
            (*header.add(7)).store(offset, Ordering::Relaxed);
            self.seq = self.seq.wrapping_add(1).max(1);
            (*header.add(1)).store(self.seq, Ordering::Release);
        }
    }
}

impl Drop for ShmDmabufHeader {
    fn drop(&mut self) {
        unregister_dmabuf_slot(self.slot);
        if !self.ptr.is_null() {
            unsafe {
                libc::munmap(self.ptr as *mut c_void, PC_OVL_SHM_HEADER_BYTES);
            }
            self.ptr = std::ptr::null_mut();
        }
        let _ = fs::remove_file(&self.path);
    }
}

fn cleanup_stale_shm_overlays() {
    let Ok(entries) = fs::read_dir("/dev/shm") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix("balvr_pc_ovl_") else {
            continue;
        };
        let Some((pid_str, _)) = rest.split_once('_') else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<i32>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        let alive = unsafe { libc::kill(pid, 0) == 0 || *libc::__errno_location() != libc::ESRCH };
        if !alive {
            let _ = fs::remove_file(entry.path());
        }
    }
}

struct ShmOverlayBuffer {
    path: PathBuf,
    handle: u64,
    ptr: *mut u8,
    map_len: usize,
    slot_stride: usize,
    width: u32,
    height: u32,
    active_slot: u32,
    seq: u32,
}

unsafe impl Send for ShmOverlayBuffer {}

impl ShmOverlayBuffer {
    fn new(width: u32, height: u32, pixel_format: u32) -> Option<Self> {
        let slot = PC_OVL_SLOT_SEQ.fetch_add(1, Ordering::Relaxed) as u32;
        let pid = std::process::id();
        let handle = ((pid as u64) << 32) | (slot as u64);
        let path = PathBuf::from(format!("/dev/shm/balvr_pc_ovl_{pid}_{slot}"));
        let frame_bytes = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        let slot_stride = (frame_bytes + 4095) & !4095;
        let map_len = PC_OVL_SHM_HEADER_BYTES + slot_stride.checked_mul(2)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .ok()?;
        file.set_len(map_len as u64).ok()?;
        use std::os::fd::AsRawFd;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            let _ = fs::remove_file(&path);
            return None;
        }
        let header = ptr as *mut u32;
        unsafe {
            std::ptr::write_bytes(ptr, 0, PC_OVL_SHM_HEADER_BYTES);
            *header.add(0) = PC_OVL_SHM_MAGIC;
            *header.add(1) = 0;
            *header.add(2) = width;
            *header.add(3) = height;
            *header.add(4) = width * 4;
            *header.add(5) = pixel_format;
            *header.add(6) = 0; // active_slot
            *header.add(7) = slot_stride as u32;
        }
        Some(Self {
            path,
            handle,
            ptr: ptr as *mut u8,
            map_len,
            slot_stride,
            width,
            height,
            active_slot: 0,
            seq: 0,
        })
    }

    fn write_frame(&mut self, pixels: &[u8], stride: u32, pixel_format: u32) {
        let row_bytes = (self.width as usize) * 4;
        let back_slot = 1 - (self.active_slot & 1);
        let dst_off = PC_OVL_SHM_HEADER_BYTES + (back_slot as usize) * self.slot_stride;
        unsafe {
            let dst_base = self.ptr.add(dst_off);
            if stride as usize == row_bytes {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr(),
                    dst_base,
                    row_bytes * self.height as usize,
                );
            } else {
                for y in 0..self.height as usize {
                    let src_off = y * stride as usize;
                    if src_off + row_bytes <= pixels.len() {
                        std::ptr::copy_nonoverlapping(
                            pixels.as_ptr().add(src_off),
                            dst_base.add(y * row_bytes),
                            row_bytes,
                        );
                    }
                }
            }
            let header = self.ptr as *mut std::sync::atomic::AtomicU32;
            (*header.add(5)).store(pixel_format, Ordering::Relaxed);
            (*header.add(6)).store(back_slot, Ordering::Relaxed);
            self.active_slot = back_slot;
            self.seq = self.seq.wrapping_add(1).max(1);
            (*header.add(1)).store(self.seq, Ordering::Release);
        }
    }
}

impl Drop for ShmOverlayBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                libc::munmap(self.ptr as *mut c_void, self.map_len);
            }
            self.ptr = std::ptr::null_mut();
        }
        let _ = fs::remove_file(&self.path);
    }
}

enum InputCommand {
    Cursor(DesktopCursor),
    Pointer(DesktopPointer),
    Scroll(DesktopScroll),
    Key(DesktopKey),
    FocusSource(StreamSourceId),
    SyncPcSources(Vec<StreamSourceId>),
    Shutdown,
}

fn focus_kwin_window(kwin_id: &str) {
    static FOCUS_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = FOCUS_SEQ.fetch_add(1, Ordering::Relaxed);
    let plugin = format!("balvr_focus_win_{}_{}", std::process::id(), seq);
    let script_path = std::env::temp_dir().join(format!("{plugin}.js"));
    let escaped = serde_json::to_string(kwin_id).unwrap_or_else(|_| "\"\"".to_owned());
    let script = format!(
        r#"(function() {{
    var target = {escaped};
    var list = (typeof workspace.windowList === "function")
        ? workspace.windowList()
        : (typeof workspace.clientList === "function" ? workspace.clientList() : []);
    for (var i = 0; i < list.length; i++) {{
        var w = list[i];
        if (!w) continue;
        if (String(w.internalId || "") === target) {{
            w.minimized = false;
            if ("activeWindow" in workspace) {{
                workspace.activeWindow = w;
            }} else if ("activeClient" in workspace) {{
                workspace.activeClient = w;
            }}
            break;
        }}
    }}
}})();
"#
    );
    if fs::write(&script_path, script).is_ok() {
        if let Ok(out) = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.kde.KWin",
                "--object-path",
                "/Scripting",
                "--method",
                "org.kde.kwin.Scripting.loadScript",
                &script_path.to_string_lossy(),
                &plugin,
            ])
            .output()
            && out.status.success()
        {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let script_id = stdout
                .trim()
                .trim_matches(|c: char| !c.is_ascii_digit())
                .to_owned();
            if !script_id.is_empty() {
                let path = format!("/Scripting/Script{script_id}");
                let _ = Command::new("gdbus")
                    .args([
                        "call",
                        "--session",
                        "--dest",
                        "org.kde.KWin",
                        "--object-path",
                        &path,
                        "--method",
                        "org.kde.kwin.Script.run",
                    ])
                    .output();
            }
            let _ = Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    "org.kde.KWin",
                    "--object-path",
                    "/Scripting",
                    "--method",
                    "org.kde.kwin.Scripting.unloadScript",
                    &plugin,
                ])
                .output();
        }
        let _ = fs::remove_file(&script_path);
    }
}

fn restore_token_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|base| base.join("balvr").join("portal_restore_token"))
}

fn load_restore_token() -> Option<String> {
    let path = restore_token_path()?;
    let tok = fs::read_to_string(path).ok()?;
    let trimmed = tok.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn save_restore_token(token: &str) {
    if let Some(path) = restore_token_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(path, token);
    }
}

fn align_dim(v: u32) -> u32 {
    ((v + PICTURE_ALIGN / 2) / PICTURE_ALIGN * PICTURE_ALIGN).max(PICTURE_ALIGN)
}

fn target_dimensions(src_w: u32, src_h: u32, max_long_side: u32) -> (u32, u32) {
    let long = src_w.max(src_h).max(1);
    if max_long_side > 0 && long > max_long_side {
        let scale = max_long_side as f64 / long as f64;
        (
            align_dim((src_w as f64 * scale).round() as u32),
            align_dim((src_h as f64 * scale).round() as u32),
        )
    } else {
        (align_dim(src_w), align_dim(src_h))
    }
}

fn codec_to_ffi(codec: CodecType) -> i32 {
    match codec {
        CodecType::H264 => 0,
        CodecType::Hevc => 1,
        CodecType::AV1 => 2,
        CodecType::Pyrowave => 1, // Fallback to HEVC VA-API for desktop streams on Linux
    }
}

enum ActiveWindowCapture {
    KdePipeWire {
        source_id: StreamSourceId,
        _kde_stream: KdeWindowStreamHandle,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    },
    WaylandShm {
        source_id: StreamSourceId,
        stream: Option<WlWindowStreamHandle>,
        _encoder_state: Box<WlShmEncoderState>,
    },
}

impl ActiveWindowCapture {
    fn source_id(&self) -> StreamSourceId {
        match self {
            Self::KdePipeWire { source_id, .. } | Self::WaylandShm { source_id, .. } => *source_id,
        }
    }
}

impl Drop for ActiveWindowCapture {
    fn drop(&mut self) {
        match self {
            ActiveWindowCapture::KdePipeWire { stop, thread, .. } => {
                stop.store(true, Ordering::Release);
                if let Some(h) = thread.take() {
                    let _ = h.join();
                }
            }
            ActiveWindowCapture::WaylandShm { stream, .. } => {
                // Stop worker thread before `_encoder_state` is dropped.
                stream.take();
            }
        }
    }
}

struct PortalHandle {
    streams: Vec<CapturedStreamMeta>,
    pw_fd: OwnedFd,
    input_tx: mpsc::Sender<InputCommand>,
    _portal_thread: thread::JoinHandle<()>,
}

fn start_portal_session(
    catalog: Arc<Mutex<SharedCatalog>>,
    sink: Arc<dyn DesktopSessionSink>,
    params: EncodeParams,
    active_flag: Arc<AtomicBool>,
    idr_flags: Arc<Mutex<Vec<bool>>>,
) -> Result<PortalHandle, String> {
    let max_long_side = params.max_long_side;
    let (init_tx, init_rx) = mpsc::channel::<Result<(Vec<CapturedStreamMeta>, OwnedFd), String>>();
    let (input_tx, input_rx) = mpsc::channel::<InputCommand>();

    let portal_thread = thread::Builder::new()
        .name("balvr-linux-portal".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("tokio runtime init failed: {e}")));
                    return;
                }
            };

            rt.block_on(async move {
                let restore_token = load_restore_token();
                match open_remote_desktop_and_screencast(restore_token.as_deref(), max_long_side)
                    .await
                {
                    Ok((rd, session, streams, pw_fd)) => {
                        let kde_sc_raw = unsafe { balvr_kde_screencast_create() };
                        let kde_sc = (!kde_sc_raw.is_null()).then(|| KdeScreencastHandle(kde_sc_raw));
                        let wl_cap = if kde_sc.is_none() {
                            let raw = unsafe { balvr_wl_capture_create() };
                            (!raw.is_null()).then(|| WlCaptureHandle(raw))
                        } else {
                            None
                        };
                        if kde_sc.is_some() {
                            dlog("Per-window capture backend: KDE zkde_screencast_unstable_v1");
                        } else if let Some(cap) = &wl_cap {
                            let mode = unsafe { balvr_wl_capture_mode(cap.0) };
                            dlog(&format!(
                                "Per-window capture backend: {}",
                                if mode == 1 {
                                    "Wayland ext-image-copy-capture-v1"
                                } else {
                                    "Hyprland hyprland-toplevel-export-v1"
                                }
                            ));
                        } else {
                            dlog("Per-window capture backend: xdg-desktop-portal fallback");
                        }
                        let dbus_conn = if kde_sc.is_some() {
                            zbus::Connection::session().await.ok()
                        } else {
                            None
                        };
                        {
                            let mut cat = catalog.lock();
                            cat.streams = streams.clone();
                            if let Some(conn) = &dbus_conn {
                                let raw_wins = query_kwin_windows(conn).await;
                                cat.windows = map_windows_to_streams(&cat.streams, &raw_wins);
                            } else if let Some(cap) = &wl_cap {
                                cat.windows = query_non_kde_windows(cap, &cat.streams);
                            }
                            dlog(&format!(
                                "portal ready: {} stream(s), {} window(s)",
                                cat.streams.len(),
                                cat.windows.len()
                            ));
                        }
                        let _ = init_tx.send(Ok((streams, pw_fd)));

                        let mut window_captures: Vec<ActiveWindowCapture> = Vec::new();
                        let map_coords = |source: StreamSourceId, x: f32, y: f32| -> Option<(u32, f64, f64)> {
                            let cat = catalog.lock();
                            if let Some(w) = cat.windows.iter().find(|w| w.source_id == source) {
                                return Some((
                                    w.node_id,
                                    w.rel_x + (x.clamp(0.0, 1.0) as f64) * w.w,
                                    w.rel_y + (y.clamp(0.0, 1.0) as f64) * w.h,
                                ));
                            }
                            if let Some(s) = cat.streams.iter().find(|s| s.source_id == source) {
                                return Some((
                                    s.node_id,
                                    (x.clamp(0.0, 1.0) as f64) * s.logical_width as f64,
                                    (y.clamp(0.0, 1.0) as f64) * s.logical_height as f64,
                                ));
                            }
                            None
                        };

                        let mut last_win_poll = Instant::now();
                        loop {
                            match input_rx.recv_timeout(Duration::from_millis(50)) {
                                Ok(InputCommand::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                Err(mpsc::RecvTimeoutError::Timeout) => {
                                    // Skip KWin D-Bus script polling when inactive (e.g. VR game
                                    // without edit mode) and throttle to 3s when active.
                                    if active_flag.load(Ordering::Acquire)
                                        && last_win_poll.elapsed() >= Duration::from_secs(3)
                                    {
                                        last_win_poll = Instant::now();
                                        if let Some(conn) = &dbus_conn {
                                            let raw_wins = query_kwin_windows(conn).await;
                                            let changed = {
                                                let mut cat = catalog.lock();
                                                let next = map_windows_to_streams(&cat.streams, &raw_wins);
                                                let diff = next.len() != cat.windows.len()
                                                    || next.iter().zip(cat.windows.iter()).any(|(a, b)| {
                                                        a.source_id != b.source_id || a.title != b.title
                                                    });
                                                if diff {
                                                    cat.windows = next;
                                                }
                                                diff
                                            };
                                            if changed && catalog.lock().streams.iter().any(|s| s.ready) {
                                                publish_shared_catalog(&sink, &catalog);
                                            }
                                        } else if let Some(cap) = &wl_cap {
                                            let changed = {
                                                let mut cat = catalog.lock();
                                                let next = query_non_kde_windows(cap, &cat.streams);
                                                let diff = next.len() != cat.windows.len()
                                                    || next.iter().zip(cat.windows.iter()).any(|(a, b)| {
                                                        a.source_id != b.source_id || a.title != b.title
                                                    });
                                                if diff {
                                                    cat.windows = next;
                                                }
                                                diff
                                            };
                                            if changed && catalog.lock().streams.iter().any(|s| s.ready) {
                                                publish_shared_catalog(&sink, &catalog);
                                            }
                                        }
                                    }
                                }
                                Ok(InputCommand::Cursor(c)) => {
                                    if let Some((node_id, px, py)) = map_coords(c.source, c.x, c.y) {
                                        let _ = rd
                                            .notify_pointer_motion_absolute(
                                                &session,
                                                node_id,
                                                px,
                                                py,
                                                Default::default(),
                                            )
                                            .await;
                                    }
                                }
                                Ok(InputCommand::Pointer(p)) => {
                                    if p.pressed
                                        && let StreamSourceId::Window(_) = p.source
                                    {
                                        let win_focus = catalog
                                            .lock()
                                            .windows
                                            .iter()
                                            .find(|w| w.source_id == p.source)
                                            .map(|w| (w.capture_key.clone(), w.hypr_address.clone()));
                                        if let Some((key, hypr_addr)) = win_focus {
                                            if kde_sc.is_some() {
                                                focus_kwin_window(&key);
                                            } else if let Some(addr) = hypr_addr {
                                                focus_hyprland_window(&addr);
                                            }
                                        }
                                    }
                                    if let Some((node_id, px, py)) = map_coords(p.source, p.x, p.y) {
                                        let _ = rd
                                            .notify_pointer_motion_absolute(
                                                &session,
                                                node_id,
                                                px,
                                                py,
                                                Default::default(),
                                            )
                                            .await;
                                    }
                                    let btn = if p.right_button { BTN_RIGHT } else { BTN_LEFT };
                                    let state = if p.pressed {
                                        KeyState::Pressed
                                    } else {
                                        KeyState::Released
                                    };
                                    let _ = rd
                                        .notify_pointer_button(
                                            &session,
                                            btn,
                                            state,
                                            Default::default(),
                                        )
                                        .await;
                                }
                                Ok(InputCommand::Scroll(s)) => {
                                    if let Some((node_id, px, py)) = map_coords(s.source, s.x, s.y) {
                                        let _ = rd
                                            .notify_pointer_motion_absolute(
                                                &session,
                                                node_id,
                                                px,
                                                py,
                                                Default::default(),
                                            )
                                            .await;
                                    }
                                    if s.wheel_y.abs() > 0.5 {
                                        let dy = (s.wheel_y as f64 / 120.0) * 15.0;
                                        let _ = rd
                                            .notify_pointer_axis(
                                                &session,
                                                0.0,
                                                dy,
                                                Default::default(),
                                            )
                                            .await;
                                    }
                                    if s.wheel_x.abs() > 0.5 {
                                        let dx = -(s.wheel_x as f64 / 120.0) * 15.0;
                                        let _ = rd
                                            .notify_pointer_axis(
                                                &session,
                                                dx,
                                                0.0,
                                                Default::default(),
                                            )
                                            .await;
                                    }
                                    let _ = Axis::Vertical;
                                }
                                Ok(InputCommand::FocusSource(source)) => {
                                    let win_info = {
                                        let cat = catalog.lock();
                                        let already_streaming = cat
                                            .streams
                                            .iter()
                                            .any(|s| s.source_id == source);
                                        if already_streaming {
                                            None
                                        } else {
                                            cat.windows
                                                .iter()
                                                .find(|w| w.source_id == source)
                                                .cloned()
                                        }
                                    };
                                    if let Some(win) = win_info {
                                        if let Some(sc) = &kde_sc {
                                            // Unminimize if minimized so KWin produces frames.
                                            focus_kwin_window(&win.capture_key);
                                            if let Ok(uuid_c) = std::ffi::CString::new(win.capture_key.as_str()) {
                                                let mut node_id: u32 = 0;
                                                let raw_stream = unsafe {
                                                    balvr_kde_screencast_stream_window(
                                                        sc.0,
                                                        uuid_c.as_ptr(),
                                                        &mut node_id,
                                                        2000,
                                                    )
                                                };
                                                if !raw_stream.is_null() && node_id != 0 {
                                                    let stream_idx = {
                                                        let mut cat = catalog.lock();
                                                        let next_idx = cat
                                                            .streams
                                                            .iter()
                                                            .map(|s| s.stream_idx)
                                                            .max()
                                                            .map_or(0, |m| m.saturating_add(1));
                                                        let w = (win.w.round() as u32).max(16);
                                                        let h = (win.h.round() as u32).max(16);
                                                        let (ew, eh) =
                                                            target_dimensions(w, h, params.max_long_side);
                                                        cat.streams.push(CapturedStreamMeta {
                                                            stream_idx: next_idx,
                                                            source_id: win.source_id,
                                                            node_id,
                                                            logical_x: 0,
                                                            logical_y: 0,
                                                            logical_width: w,
                                                            logical_height: h,
                                                            width: w,
                                                            height: h,
                                                            enc_width: ew,
                                                            enc_height: eh,
                                                            ready: false,
                                                            name: win.title.clone(),
                                                        });
                                                        next_idx
                                                    };
                                                    {
                                                        let mut flags = idr_flags.lock();
                                                        if flags.len() <= stream_idx as usize {
                                                            flags.resize(stream_idx as usize + 1, true);
                                                        }
                                                    }
                                                    let meta = {
                                                        catalog
                                                            .lock()
                                                            .streams
                                                            .iter()
                                                            .find(|s| s.stream_idx == stream_idx)
                                                            .cloned()
                                                            .unwrap()
                                                    };
                                                    dlog(&format!(
                                                        "started independent KWin stream idx={stream_idx} node={node_id} for {:?}",
                                                        win.title
                                                    ));
                                                    let stop = Arc::new(AtomicBool::new(false));
                                                    let handle = spawn_pipewire_capture(
                                                        None,
                                                        vec![meta],
                                                        params.clone(),
                                                        Arc::clone(&sink),
                                                        Arc::clone(&catalog),
                                                        Arc::clone(&active_flag),
                                                        Arc::clone(&stop),
                                                        Arc::clone(&idr_flags),
                                                    );
                                                    window_captures.push(ActiveWindowCapture::KdePipeWire {
                                                        source_id: win.source_id,
                                                        _kde_stream: KdeWindowStreamHandle(raw_stream),
                                                        stop,
                                                        thread: Some(handle),
                                                    });
                                                } else {
                                                    dlog(&format!(
                                                        "KWin stream_window failed for {:?} (uuid={})",
                                                        win.title, win.capture_key
                                                    ));
                                                }
                                            }
                                        } else if let Some(cap) = &wl_cap
                                            && let Ok(key_c) = std::ffi::CString::new(win.capture_key.as_str())
                                        {
                                            let stream_idx = {
                                                let mut cat = catalog.lock();
                                                let next_idx = cat
                                                    .streams
                                                    .iter()
                                                    .map(|s| s.stream_idx)
                                                    .max()
                                                    .map_or(0, |m| m.saturating_add(1));
                                                let w = (win.w.round() as u32).max(16);
                                                let h = (win.h.round() as u32).max(16);
                                                let (ew, eh) =
                                                    target_dimensions(w, h, params.max_long_side);
                                                cat.streams.push(CapturedStreamMeta {
                                                    stream_idx: next_idx,
                                                    source_id: win.source_id,
                                                    node_id: win.node_id,
                                                    logical_x: 0,
                                                    logical_y: 0,
                                                    logical_width: w,
                                                    logical_height: h,
                                                    width: w,
                                                    height: h,
                                                    enc_width: ew,
                                                    enc_height: eh,
                                                    ready: false,
                                                    name: win.title.clone(),
                                                });
                                                next_idx
                                            };
                                            {
                                                let mut flags = idr_flags.lock();
                                                if flags.len() <= stream_idx as usize {
                                                    flags.resize(stream_idx as usize + 1, true);
                                                }
                                            }
                                            let effective_codec = if params.codec == CodecType::Pyrowave {
                                                CodecType::Hevc
                                            } else {
                                                params.codec
                                            };
                                            let mut enc_state = Box::new(WlShmEncoderState {
                                                stream_idx,
                                                source_id: win.source_id,
                                                params: params.clone(),
                                                sink: Arc::clone(&sink),
                                                catalog: Arc::clone(&catalog),
                                                active: Arc::clone(&active_flag),
                                                idr_flags: Arc::clone(&idr_flags),
                                                encoder: std::ptr::null_mut(),
                                                shm_overlay: None,
                                                cb_state: Box::new(CallbackState {
                                                    sink: Arc::clone(&sink),
                                                    stream_idx,
                                                    codec: effective_codec,
                                                }),
                                                enc_w: 0,
                                                enc_h: 0,
                                                last_bitrate: 0,
                                            });
                                            let state_ptr = (&mut *enc_state as *mut WlShmEncoderState) as *mut c_void;
                                            let raw_stream = unsafe {
                                                balvr_wl_capture_start_window(
                                                    cap.0,
                                                    key_c.as_ptr(),
                                                    params.refresh_rate.round().max(1.0) as u32,
                                                    on_wl_shm_frame,
                                                    state_ptr,
                                                )
                                            };
                                            if !raw_stream.is_null() {
                                                dlog(&format!(
                                                    "started independent Wayland SHM capture stream idx={stream_idx} for {:?}",
                                                    win.title
                                                ));
                                                window_captures.push(ActiveWindowCapture::WaylandShm {
                                                    source_id: win.source_id,
                                                    stream: Some(WlWindowStreamHandle(raw_stream)),
                                                    _encoder_state: enc_state,
                                                });
                                            }
                                        }
                                    }
                                }
                                Ok(InputCommand::SyncPcSources(wanted)) => {
                                    // Stop any window capture streams no longer in use so KWin
                                    // immediately frees their 4K DMA-BUF VRAM pools for VR games.
                                    let mut removed = Vec::new();
                                    window_captures.retain(|cap| {
                                        let keep = wanted.contains(&cap.source_id());
                                        if !keep {
                                            removed.push(cap.source_id());
                                        }
                                        keep
                                    });
                                    if !removed.is_empty() {
                                        let mut cat = catalog.lock();
                                        cat.streams.retain(|s| !removed.contains(&s.source_id));
                                        cat.pc_textures.retain(|t| !removed.contains(&t.source));
                                    }
                                }
                                Ok(InputCommand::Key(k)) => {
                                    if let Some(evdev) = vk_to_evdev(k.vk) {
                                        let state = if k.down {
                                            KeyState::Pressed
                                        } else {
                                            KeyState::Released
                                        };
                                        let _ = rd
                                            .notify_keyboard_keycode(
                                                &session,
                                                evdev,
                                                state,
                                                Default::default(),
                                            )
                                            .await;
                                    }
                                }
                            }
                        }
                        window_captures.clear();
                        let _ = session.close().await;
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                    }
                }
            });
        })
        .map_err(|e| format!("failed to spawn portal thread: {e}"))?;

    let (streams, pw_fd) = init_rx
        .recv()
        .map_err(|_| "portal thread exited before responding".to_owned())??;

    Ok(PortalHandle {
        streams,
        pw_fd,
        input_tx,
        _portal_thread: portal_thread,
    })
}

async fn open_remote_desktop_and_screencast(
    restore_token: Option<&str>,
    max_long_side: u32,
) -> Result<
    (
        RemoteDesktop,
        Session<RemoteDesktop>,
        Vec<CapturedStreamMeta>,
        OwnedFd,
    ),
    String,
> {
    let rd = RemoteDesktop::new()
        .await
        .map_err(|e| format!("RemoteDesktop portal unavailable: {e}"))?;
    let sc = Screencast::new()
        .await
        .map_err(|e| format!("ScreenCast portal unavailable: {e}"))?;
    let session = rd
        .create_session(Default::default())
        .await
        .map_err(|e| format!("RemoteDesktop create_session failed: {e}"))?;

    rd.select_devices(
        &session,
        SelectDevicesOptions::default()
            .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(restore_token),
    )
    .await
    .map_err(|e| format!("RemoteDesktop select_devices failed: {e}"))?
    .response()
    .map_err(|e| format!("RemoteDesktop select_devices rejected: {e}"))?;

    sc.select_sources(
        &session,
        SelectSourcesOptions::default()
            .set_cursor_mode(CursorMode::Embedded)
            .set_sources(SourceType::Monitor | SourceType::Window)
            .set_multiple(true),
    )
    .await
    .map_err(|e| format!("ScreenCast select_sources failed: {e}"))?
    .response()
    .map_err(|e| format!("ScreenCast select_sources rejected: {e}"))?;

    info!("Linux desktop: waiting for xdg-desktop-portal RemoteDesktop/ScreenCast approval...");
    let started = rd
        .start(&session, None, Default::default())
        .await
        .map_err(|e| format!("RemoteDesktop start failed: {e}"))?
        .response()
        .map_err(|e| format!("RemoteDesktop start cancelled/rejected: {e}"))?;

    if let Some(tok) = started.restore_token() {
        save_restore_token(tok);
    }

    let raw_streams = started.streams();
    if raw_streams.is_empty() {
        return Err("Portal returned no screen cast streams".to_owned());
    }
    info!(
        "Linux desktop: portal approved {} stream(s)",
        raw_streams.len()
    );

    let mut metas = Vec::with_capacity(raw_streams.len());
    for (idx, s) in raw_streams.iter().enumerate() {
        let (lx, ly) = s.position().unwrap_or((0, 0));
        let (lw, lh) = s.size().unwrap_or((1920, 1080));
        dlog(&format!(
            "portal stream[{idx}]: node={} type={:?} pos={:?} size={:?}",
            s.pipe_wire_node_id(),
            s.source_type(),
            s.position(),
            s.size()
        ));
        let logical_width = lw.max(16) as u32;
        let logical_height = lh.max(16) as u32;
        let (enc_width, enc_height) =
            target_dimensions(logical_width, logical_height, max_long_side);
        let is_window = s.source_type() == Some(SourceType::Window);
        let source_id = if is_window {
            StreamSourceId::Window(s.pipe_wire_node_id() as u64)
        } else {
            StreamSourceId::Monitor(idx as u32)
        };
        let name = if is_window {
            format!("Window {}", idx + 1)
        } else {
            format!("Display {}", idx + 1)
        };
        metas.push(CapturedStreamMeta {
            stream_idx: idx as u8,
            source_id,
            node_id: s.pipe_wire_node_id(),
            logical_x: lx,
            logical_y: ly,
            logical_width,
            logical_height,
            width: logical_width,
            height: logical_height,
            enc_width,
            enc_height,
            ready: false,
            name,
        });
    }

    let pw_fd = sc
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .map_err(|e| format!("open_pipe_wire_remote failed: {e}"))?;

    Ok((rd, session, metas, pw_fd))
}

struct CallbackState {
    sink: Arc<dyn DesktopSessionSink>,
    stream_idx: u8,
    codec: CodecType,
}

unsafe extern "C" fn on_encoded_nal(
    userdata: *mut c_void,
    data: *const u8,
    size: usize,
    timestamp_us: u64,
    is_idr: i32,
    is_config: i32,
) {
    if userdata.is_null() || data.is_null() || size == 0 {
        return;
    }
    let state = unsafe { &*(userdata as *const CallbackState) };
    let slice = unsafe { std::slice::from_raw_parts(data, size) };
    if is_config != 0 {
        state
            .sink
            .set_desktop_decoder_config(state.stream_idx, state.codec, slice.to_vec());
    } else {
        let payload = state.sink.alloc_video_payload(slice);
        state.sink.send_desktop_video(
            state.stream_idx,
            Duration::from_micros(timestamp_us),
            is_idr != 0,
            true,
            payload,
        );
    }
}

struct PipeWireStreamUserData {
    meta: CapturedStreamMeta,
    params: EncodeParams,
    sink: Arc<dyn DesktopSessionSink>,
    catalog: Arc<Mutex<SharedCatalog>>,
    active: Arc<AtomicBool>,
    idr_flags: Arc<Mutex<Vec<bool>>>,
    video_info: VideoInfoRaw,
    encoder: *mut c_void,
    shm_overlay: Option<ShmOverlayBuffer>,
    dmabuf_overlay: Option<ShmDmabufHeader>,
    dmabuf_fds: Vec<(i32, u32)>,
    cb_state: Box<CallbackState>,
    enc_w: u32,
    enc_h: u32,
    last_bitrate: u64,
    last_encode: Option<Instant>,
    encoded_frames: u64,
}

impl Drop for PipeWireStreamUserData {
    fn drop(&mut self) {
        if !self.encoder.is_null() {
            unsafe { balvr_linux_desktop_encoder_destroy(self.encoder) };
            self.encoder = std::ptr::null_mut();
        }
    }
}

fn build_video_format_pod_dmabuf(max_fps: u32) -> Vec<u8> {
    let mut obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 16384,
                height: 16384
            }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction {
                num: max_fps.max(1),
                denom: 1
            },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    // Offer DRM_FORMAT_MOD_LINEAR (0) for single-plane zero-copy VRAM DMA-BUF.
    obj.properties.push(spa::pod::Property {
        key: spa::param::format::FormatProperties::VideoModifier.as_raw(),
        flags: spa::pod::PropertyFlags::MANDATORY,
        value: Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
            spa::utils::ChoiceFlags::empty(),
            spa::utils::ChoiceEnum::Enum {
                default: 0i64,
                alternatives: vec![0i64],
            },
        ))),
    });
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("serialize spa dmabuf video format pod")
        .0
        .into_inner()
}

fn build_video_buffers_pod_dmabuf() -> Vec<u8> {
    let data_types = (1i32 << spa::buffer::DataType::DmaBuf.as_raw())
        | (1i32 << spa::buffer::DataType::MemPtr.as_raw())
        | (1i32 << spa::buffer::DataType::MemFd.as_raw());
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_blocks,
                flags: spa::pod::PropertyFlags::empty(),
                value: Value::Int(1),
            },
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                flags: spa::pod::PropertyFlags::empty(),
                value: Value::Int(data_types),
            },
        ],
    };
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("serialize spa dmabuf buffers pod")
        .0
        .into_inner()
}

fn build_video_format_pod(max_fps: u32) -> Vec<u8> {
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 16384,
                height: 16384
            }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction {
                num: max_fps.max(1),
                denom: 1
            },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    let _ = Value::None;
    let _ = ValueArray::Id(Vec::new());
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("serialize spa video format pod")
        .0
        .into_inner()
}

fn build_video_buffers_pod(width: u32, height: u32) -> Vec<u8> {
    let stride = (width * 4) as i32;
    let size = (width * height * 4) as i32;
    let data_types = (1i32 << spa::buffer::DataType::MemPtr.as_raw())
        | (1i32 << spa::buffer::DataType::MemFd.as_raw());
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_blocks,
                flags: spa::pod::PropertyFlags::empty(),
                value: Value::Int(1),
            },
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_size,
                flags: spa::pod::PropertyFlags::empty(),
                value: Value::Int(size),
            },
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_stride,
                flags: spa::pod::PropertyFlags::empty(),
                value: Value::Int(stride),
            },
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_align,
                flags: spa::pod::PropertyFlags::empty(),
                value: Value::Int(16),
            },
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                flags: spa::pod::PropertyFlags::empty(),
                value: Value::Int(data_types),
            },
        ],
    };
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("serialize spa buffers pod")
        .0
        .into_inner()
}

fn publish_shared_catalog(sink: &Arc<dyn DesktopSessionSink>, catalog: &Arc<Mutex<SharedCatalog>>) {
    let cat = catalog.lock();
    let mut sources = Vec::with_capacity(cat.streams.len() + cat.windows.len());
    let mut streams = Vec::with_capacity(cat.streams.len());
    for m in &cat.streams {
        sources.push(DesktopSourceInfo {
            id: m.source_id,
            name: m.name.clone(),
            width: m.width,
            height: m.height,
        });
        if m.ready {
            streams.push(DesktopStreamInfo {
                stream: m.stream_idx,
                width: m.enc_width,
                height: m.enc_height,
                regions: vec![(m.source_id, [0.0, 0.0, 1.0, 1.0])],
                foveation: None,
                views: [1, 1],
            });
        }
    }
    for win in &cat.windows {
        if !sources.iter().any(|s| s.id == win.source_id) {
            sources.push(DesktopSourceInfo {
                id: win.source_id,
                name: win.title.clone(),
                width: (win.w.round() as u32).max(16),
                height: (win.h.round() as u32).max(16),
            });
        }
    }
    drop(cat);
    sink.publish_desktop_streams(DesktopStreams { sources, streams });
}

fn spawn_pipewire_capture(
    pw_fd: Option<OwnedFd>,
    metas: Vec<CapturedStreamMeta>,
    params: EncodeParams,
    sink: Arc<dyn DesktopSessionSink>,
    catalog: Arc<Mutex<SharedCatalog>>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    idr_flags: Arc<Mutex<Vec<bool>>>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("balvr-linux-pw-capture".into())
        .spawn(move || {
            pw::init();
            let mainloop = match pw::main_loop::MainLoopRc::new(None) {
                Ok(ml) => ml,
                Err(e) => {
                    error!("PipeWire MainLoop init failed: {e}");
                    return;
                }
            };
            let context = match pw::context::ContextRc::new(&mainloop, None) {
                Ok(ctx) => ctx,
                Err(e) => {
                    error!("PipeWire Context init failed: {e}");
                    return;
                }
            };
            let core = match pw_fd {
                Some(fd) => context.connect_fd_rc(fd, None),
                None => context.connect_rc(None),
            };
            let core = match core {
                Ok(c) => c,
                Err(e) => {
                    error!("PipeWire connect failed: {e}");
                    return;
                }
            };

            let quit_ml = mainloop.clone();
            let stop_timer = Arc::clone(&stop);
            let timer = mainloop.loop_().add_timer(move |_| {
                if stop_timer.load(Ordering::Acquire) {
                    quit_ml.quit();
                }
            });
            let _ = timer.update_timer(
                Some(Duration::from_millis(100)),
                Some(Duration::from_millis(100)),
            );

            let stream_count = metas.len().max(1) as u64;
            let mut active_streams = Vec::new();
            let mut active_listeners = Vec::new();

            for meta in metas {
                let props = properties! {
                    *pw::keys::MEDIA_TYPE => "Video",
                    *pw::keys::MEDIA_CATEGORY => "Capture",
                    *pw::keys::MEDIA_ROLE => "Screen",
                };
                let stream = match pw::stream::StreamBox::new(&core, "balvr-desktop", props) {
                    Ok(s) => s,
                    Err(e) => {
                        error!("PipeWire stream create failed: {e}");
                        continue;
                    }
                };

                let (enc_w, enc_h) = target_dimensions(meta.width, meta.height, params.max_long_side);
                let effective_codec = if params.codec == CodecType::Pyrowave {
                    CodecType::Hevc
                } else {
                    params.codec
                };
                let cb_state = Box::new(CallbackState {
                    sink: Arc::clone(&sink),
                    stream_idx: meta.stream_idx,
                    codec: effective_codec,
                });

                let user_data = PipeWireStreamUserData {
                    meta: meta.clone(),
                    params: params.clone(),
                    sink: Arc::clone(&sink),
                    catalog: Arc::clone(&catalog),
                    active: Arc::clone(&active),
                    idr_flags: Arc::clone(&idr_flags),
                    video_info: VideoInfoRaw::default(),
                    encoder: std::ptr::null_mut(),
                    shm_overlay: None,
                    dmabuf_overlay: None,
                    dmabuf_fds: Vec::new(),
                    cb_state,
                    enc_w,
                    enc_h,
                    last_bitrate: 0,
                    last_encode: None,
                    encoded_frames: 0,
                };

                let listener = stream
                    .add_local_listener_with_user_data(user_data)
                    .state_changed(|_, data, old, new| {
                        info!(
                            "PipeWire desktop stream {} state: {:?} -> {:?}",
                            data.meta.stream_idx, old, new
                        );
                    })
                    .param_changed(move |stream, data, id, param| {
                        let Some(param) = param else {
                            return;
                        };
                        if id != spa::param::ParamType::Format.as_raw() {
                            return;
                        }
                        if let Ok((MediaType::Video, MediaSubtype::Raw)) =
                            format_utils::parse_format(param)
                        {
                            let mut info = VideoInfoRaw::default();
                            if info.parse(param).is_ok() {
                                let size = info.size();
                                data.video_info = info;
                                if size.width > 0 && size.height > 0 {
                                    let is_dmabuf = (info.flags().bits()
                                        & spa::sys::SPA_VIDEO_FLAG_MODIFIER)
                                        != 0;
                                    let buf_pod = if is_dmabuf {
                                        build_video_buffers_pod_dmabuf()
                                    } else {
                                        build_video_buffers_pod(size.width, size.height)
                                    };
                                    if let Some(pod) = Pod::from_bytes(&buf_pod) {
                                        let mut params = [pod];
                                        let _ = stream.update_params(&mut params);
                                    }
                                    let (tw, th) = target_dimensions(
                                        size.width,
                                        size.height,
                                        data.params.max_long_side,
                                    );
                                    if tw != data.enc_w || th != data.enc_h || data.encoder.is_null() {
                                        if !data.encoder.is_null() {
                                            unsafe { balvr_linux_desktop_encoder_destroy(data.encoder) };
                                            data.encoder = std::ptr::null_mut();
                                        }
                                        data.enc_w = tw;
                                        data.enc_h = th;
                                        // Update the published DesktopStreams dimensions so the
                                        // headset matches the real PipeWire physical resolution
                                        // (avoids HiDPI cropping on 4K displays).
                                        {
                                            let mut cat = data.catalog.lock();
                                            if let Some(m) = cat
                                                .streams
                                                .iter_mut()
                                                .find(|m| m.stream_idx == data.meta.stream_idx)
                                            {
                                                m.width = size.width;
                                                m.height = size.height;
                                                m.enc_width = tw;
                                                m.enc_height = th;
                                                m.ready = true;
                                            }
                                        }
                                        if data.params.pc_composite_only {
                                            let px_fmt = match data.video_info.format() {
                                                VideoFormat::RGBA | VideoFormat::RGBx => 1u32,
                                                _ => 0u32,
                                            };
                                            data.dmabuf_fds.clear();
                                            let handle_opt = if is_dmabuf {
                                                data.shm_overlay = None;
                                                data.dmabuf_overlay = ShmDmabufHeader::new(
                                                    size.width,
                                                    size.height,
                                                    px_fmt,
                                                    info.modifier(),
                                                );
                                                data.dmabuf_overlay.as_ref().map(|b| b.handle)
                                            } else {
                                                data.dmabuf_overlay = None;
                                                data.shm_overlay = ShmOverlayBuffer::new(
                                                    size.width,
                                                    size.height,
                                                    px_fmt,
                                                );
                                                data.shm_overlay.as_ref().map(|b| b.handle)
                                            };
                                            if let Some(shared_handle) = handle_opt {
                                                upsert_pc_texture(
                                                    &data.sink,
                                                    &data.catalog,
                                                    balvr_packets::overlay_ipc::PcCompositeTextureInfo {
                                                        source: data.meta.source_id,
                                                        shared_handle,
                                                        width: size.width,
                                                        height: size.height,
                                                        dxgi_format: px_fmt,
                                                    },
                                                );
                                            }
                                            publish_shared_catalog(&data.sink, &data.catalog);
                                        } else {
                                            let total_br = data.sink.desktop_bitrate_bps().max(10_000_000);
                                            let per_stream_br = (total_br / stream_count).max(4_000_000);
                                            data.last_bitrate = per_stream_br;
                                            let cb_ptr =
                                                (&*data.cb_state as *const CallbackState) as *mut c_void;
                                            data.encoder = unsafe {
                                                balvr_linux_desktop_encoder_create(
                                                    tw,
                                                    th,
                                                    data.params.refresh_rate.round().max(1.0) as u32,
                                                    per_stream_br,
                                                    codec_to_ffi(data.params.codec),
                                                    0,
                                                    data.params.adapter_index,
                                                    on_encoded_nal,
                                                    cb_ptr,
                                                )
                                            };
                                            publish_shared_catalog(&data.sink, &data.catalog);
                                            if data.encoder.is_null() {
                                                dlog(&format!(
                                                    "encoder_create FAILED stream={} {}x{} -> {tw}x{th}",
                                                    data.meta.stream_idx, size.width, size.height
                                                ));
                                                error!(
                                                    "Linux desktop encoder creation failed for stream {} ({tw}x{th})",
                                                    data.meta.stream_idx
                                                );
                                            } else {
                                                dlog(&format!(
                                                    "encoder_create OK stream={} {}x{} -> {tw}x{th} fmt={:?} br={:.1}Mbps",
                                                    data.meta.stream_idx,
                                                    size.width,
                                                    size.height,
                                                    data.video_info.format(),
                                                    per_stream_br as f64 / 1e6
                                                ));
                                                info!(
                                                    "Linux desktop VA-API encoder ready: stream {} ({}x{} -> {tw}x{th}, {:.0} fps, {:.1} Mbps)",
                                                    data.meta.stream_idx,
                                                    size.width,
                                                    size.height,
                                                    data.params.refresh_rate,
                                                    per_stream_br as f64 / 1e6
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    })
                    .process(move |stream, data| {
                        let Some(mut pw_buf) = stream.dequeue_buffer() else {
                            return;
                        };
                        if !data.active.load(Ordering::Acquire) {
                            return;
                        }
                        if !data.params.pc_composite_only && data.encoder.is_null() {
                            return;
                        }
                        let min_period =
                            Duration::from_secs_f64(1.0 / data.params.refresh_rate.max(1.0) as f64);
                        let now = Instant::now();
                        if let Some(last) = data.last_encode
                            && now.duration_since(last) < min_period.mul_f32(0.8)
                        {
                            return;
                        }

                        let size = data.video_info.size();
                        if size.width == 0 || size.height == 0 {
                            return;
                        }
                        let pixel_format = match data.video_info.format() {
                            VideoFormat::RGBA | VideoFormat::RGBx => 1,
                            _ => 0,
                        };

                        let datas = pw_buf.datas_mut();
                        let Some(plane) = datas.first_mut() else {
                            return;
                        };
                        let chunk = plane.chunk();
                        let stride = if chunk.stride() > 0 {
                            chunk.stride() as u32
                        } else {
                            size.width * 4
                        };
                        let offset = chunk.offset() as usize;
                        let len = chunk.size() as usize;

                        if plane.type_() == spa::buffer::DataType::DmaBuf {
                            let raw_fd = plane.as_raw().fd as i32;
                            if data.params.pc_composite_only {
                                if raw_fd >= 0 {
                                    if data.dmabuf_overlay.is_none() {
                                        data.shm_overlay = None;
                                        data.dmabuf_fds.clear();
                                        data.dmabuf_overlay = ShmDmabufHeader::new(
                                            size.width,
                                            size.height,
                                            pixel_format as u32,
                                            data.video_info.modifier(),
                                        );
                                        if let Some(hdr) = &data.dmabuf_overlay {
                                            upsert_pc_texture(
                                                &data.sink,
                                                &data.catalog,
                                                balvr_packets::overlay_ipc::PcCompositeTextureInfo {
                                                    source: data.meta.source_id,
                                                    shared_handle: hdr.handle,
                                                    width: size.width,
                                                    height: size.height,
                                                    dxgi_format: pixel_format as u32,
                                                },
                                            );
                                        }
                                    }
                                    if let Some(hdr) = &mut data.dmabuf_overlay {
                                        let buf_idx = if let Some(&(_, idx)) =
                                            data.dmabuf_fds.iter().find(|&&(fd, _)| fd == raw_fd)
                                        {
                                            Some(idx)
                                        } else if data.dmabuf_fds.len() < 16 {
                                            let idx = data.dmabuf_fds.len() as u32;
                                            if register_dmabuf_fd(hdr.slot, idx, raw_fd) {
                                                data.dmabuf_fds.push((raw_fd, idx));
                                                Some(idx)
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        };
                                        if let Some(idx) = buf_idx {
                                            hdr.publish(
                                                idx,
                                                stride,
                                                offset as u32,
                                                pixel_format as u32,
                                            );
                                            data.last_encode = Some(now);
                                        }
                                    }
                                }
                                return;
                            }

                            // Desktop mode zero-copy DMA-BUF -> scale_vaapi -> VA-API encode!
                            if raw_fd >= 0 && !data.encoder.is_null() {
                                let total_br = data.sink.desktop_bitrate_bps();
                                if total_br > 0 {
                                    let target_br = (total_br / stream_count).max(4_000_000);
                                    if data.last_bitrate == 0
                                        || (target_br as f64 - data.last_bitrate as f64).abs()
                                            / data.last_bitrate as f64
                                            >= 0.2
                                    {
                                        data.last_bitrate = target_br;
                                        unsafe {
                                            balvr_linux_desktop_encoder_set_bitrate(
                                                data.encoder,
                                                target_br,
                                                data.params.refresh_rate.round().max(1.0) as u32,
                                            );
                                        }
                                    }
                                }
                                let force_idr = {
                                    let mut flags = data.idr_flags.lock();
                                    let idx = data.meta.stream_idx as usize;
                                    if idx < flags.len() && flags[idx] {
                                        flags[idx] = false;
                                        1
                                    } else {
                                        0
                                    }
                                };
                                let ts_us =
                                    u64::try_from(EPOCH.elapsed().as_micros()).unwrap_or(u64::MAX);
                                let res = unsafe {
                                    balvr_linux_desktop_encoder_encode_dmabuf(
                                        data.encoder,
                                        raw_fd,
                                        stride,
                                        offset as u32,
                                        size.width,
                                        size.height,
                                        data.video_info.modifier(),
                                        pixel_format,
                                        ts_us,
                                        force_idr,
                                    )
                                };
                                if res >= 0 {
                                    data.last_encode = Some(now);
                                    data.encoded_frames += 1;
                                    if data.encoded_frames == 1 || data.encoded_frames % 180 == 0 {
                                        dlog(&format!(
                                            "encoded dmabuf frame #{} stream={} {}x{} stride={} emitted={}",
                                            data.encoded_frames,
                                            data.meta.stream_idx,
                                            size.width,
                                            size.height,
                                            stride,
                                            res
                                        ));
                                    }
                                }
                            }
                            return;
                        }

                        let Some(slice) = plane.data() else {
                            return;
                        };
                        if len == 0 || offset + len > slice.len() {
                            return;
                        }
                        let pixels = &slice[offset..offset + len];
                        if (pixels.len() as u64) < (stride as u64) * (size.height as u64) {
                            return;
                        }

                        if data.params.pc_composite_only {
                            if let Some(buf) = &mut data.shm_overlay {
                                buf.write_frame(pixels, stride, pixel_format as u32);
                                data.last_encode = Some(now);
                            }
                            return;
                        }

                        let total_br = data.sink.desktop_bitrate_bps();
                        if total_br > 0 {
                            let target_br = (total_br / stream_count).max(4_000_000);
                            if data.last_bitrate == 0
                                || (target_br as f64 - data.last_bitrate as f64).abs()
                                    / data.last_bitrate as f64
                                    >= 0.2
                            {
                                data.last_bitrate = target_br;
                                unsafe {
                                    balvr_linux_desktop_encoder_set_bitrate(
                                        data.encoder,
                                        target_br,
                                        data.params.refresh_rate.round().max(1.0) as u32,
                                    );
                                }
                            }
                        }

                        let force_idr = {
                            let mut flags = data.idr_flags.lock();
                            let idx = data.meta.stream_idx as usize;
                            if idx < flags.len() && flags[idx] {
                                flags[idx] = false;
                                1
                            } else {
                                0
                            }
                        };

                        let ts_us = u64::try_from(EPOCH.elapsed().as_micros()).unwrap_or(u64::MAX);
                        let res = unsafe {
                            balvr_linux_desktop_encoder_encode_frame(
                                data.encoder,
                                pixels.as_ptr(),
                                stride,
                                size.width,
                                size.height,
                                pixel_format,
                                ts_us,
                                force_idr,
                            )
                        };
                        if res >= 0 {
                            data.last_encode = Some(now);
                            data.encoded_frames += 1;
                            if data.encoded_frames == 1 || data.encoded_frames % 180 == 0 {
                                dlog(&format!(
                                    "encoded frame #{} stream={} {}x{} stride={} emitted={}",
                                    data.encoded_frames,
                                    data.meta.stream_idx,
                                    size.width,
                                    size.height,
                                    stride,
                                    res
                                ));
                            }
                        } else {
                            dlog(&format!(
                                "encode_frame FAILED stream={} err={res}",
                                data.meta.stream_idx
                            ));
                        }
                    })
                    .register();

                let listener = match listener {
                    Ok(l) => l,
                    Err(e) => {
                        error!("PipeWire listener register failed: {e}");
                        continue;
                    }
                };

                let max_fps = params.refresh_rate.round().max(1.0) as u32;
                let dmabuf_pod_bytes = build_video_format_pod_dmabuf(max_fps);
                let shm_pod_bytes = build_video_format_pod(max_fps);
                let mut pod_vec = [
                    Pod::from_bytes(&dmabuf_pod_bytes).expect("valid dmabuf pod"),
                    Pod::from_bytes(&shm_pod_bytes).expect("valid pod"),
                ];
                if let Err(e) = stream.connect(
                    Direction::Input,
                    Some(meta.node_id),
                    pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                    &mut pod_vec,
                ) {
                    error!(
                        "PipeWire stream connect failed for node {}: {e}",
                        meta.node_id
                    );
                    continue;
                }

                active_listeners.push(listener);
                active_streams.push(stream);
            }

            mainloop.run();
            drop(active_listeners);
            drop(active_streams);
        })
        .expect("spawn pipewire capture thread")
}

/// Standalone Linux desktop streamer (launched from Dashboard -> Desktop mode).
pub fn run() {
    balvr_server_core::set_streamer_kind(StreamerKind::Desktop);
    let exe = std::env::current_exe().unwrap_or_default();
    let layout = afs::filesystem_layout_from_dashboard_exe(&exe)
        .unwrap_or_else(|| afs::Layout::new(exe.parent().unwrap_or(std::path::Path::new("."))));
    balvr_server_core::initialize_environment(layout.clone());
    let log_to_disk = balvr_server_core::app_settings().extra.logging.log_to_disk;
    balvr_server_core::init_logging(
        log_to_disk.then(|| layout.session_log()),
        Some(layout.crash_log()),
    );
    let (ctx, events_rx) = ServerCoreContext::new();
    let ctx = Arc::new(ctx);
    ctx.start_connection();
    info!("Linux balvr_desktop_streamer listening for headset");

    let mut active_portal: Option<PortalHandle> = None;
    let mut active_catalog: Option<Arc<Mutex<SharedCatalog>>> = None;
    let mut capture_stop: Option<Arc<AtomicBool>> = None;
    let mut capture_thread: Option<thread::JoinHandle<()>> = None;
    let active_flag = Arc::new(AtomicBool::new(true));
    let idr_flags: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));

    let stop_capture = |portal: &mut Option<PortalHandle>,
                        stop: &mut Option<Arc<AtomicBool>>,
                        handle: &mut Option<thread::JoinHandle<()>>| {
        if let Some(s) = stop.take() {
            s.store(true, Ordering::Release);
        }
        if let Some(h) = handle.take() {
            let _ = h.join();
        }
        if let Some(p) = portal.take() {
            let _ = p.input_tx.send(InputCommand::Shutdown);
        }
    };

    while let Ok(event) = events_rx.recv() {
        match event {
            ServerCoreEvent::DesktopClientConnected(cfg) => {
                stop_capture(&mut active_portal, &mut capture_stop, &mut capture_thread);
                let desktop = balvr_server_core::desktop_settings();
                let max_long_side = match desktop.picture.layout {
                    DesktopStreamLayout::PerSource { long_side } => long_side,
                    DesktopStreamLayout::Shared { width, height } => width.max(height),
                };
                let params = EncodeParams {
                    codec: cfg.codec,
                    refresh_rate: cfg.refresh_rate,
                    max_long_side,
                    adapter_index: desktop.picture.adapter_index as i32,
                    pc_composite_only: false,
                };
                let sink: Arc<dyn DesktopSessionSink> =
                    Arc::clone(&ctx) as Arc<dyn DesktopSessionSink>;
                let catalog = Arc::new(Mutex::new(SharedCatalog::default()));
                match start_portal_session(
                    Arc::clone(&catalog),
                    Arc::clone(&sink),
                    params.clone(),
                    Arc::clone(&active_flag),
                    Arc::clone(&idr_flags),
                ) {
                    Ok(portal) => {
                        *idr_flags.lock() = vec![true; portal.streams.len()];
                        let stop = Arc::new(AtomicBool::new(false));
                        let pw_fd = portal.pw_fd.try_clone().expect("dup pipewire fd");
                        let handle = spawn_pipewire_capture(
                            Some(pw_fd),
                            portal.streams.clone(),
                            params,
                            sink,
                            catalog,
                            Arc::clone(&active_flag),
                            Arc::clone(&stop),
                            Arc::clone(&idr_flags),
                        );
                        active_portal = Some(portal);
                        capture_stop = Some(stop);
                        capture_thread = Some(handle);
                    }
                    Err(e) => {
                        error!("Linux desktop portal session failed: {e}");
                    }
                }
            }
            ServerCoreEvent::ClientDisconnected => {
                stop_capture(&mut active_portal, &mut capture_stop, &mut capture_thread);
            }
            ServerCoreEvent::RequestIDR => {
                for flag in idr_flags.lock().iter_mut() {
                    *flag = true;
                }
            }
            ServerCoreEvent::DesktopRequestIdr(stream) => {
                let mut flags = idr_flags.lock();
                if let Some(f) = flags.get_mut(stream as usize) {
                    *f = true;
                }
            }
            ServerCoreEvent::DesktopCursor(c) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::Cursor(c));
                }
            }
            ServerCoreEvent::DesktopPointer(pt) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::Pointer(pt));
                }
            }
            ServerCoreEvent::DesktopScroll(sc) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::Scroll(sc));
                }
            }
            ServerCoreEvent::DesktopSelect(sel) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::FocusSource(sel.source));
                }
            }
            ServerCoreEvent::DesktopKey(k) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::Key(k));
                }
            }
            ServerCoreEvent::ShutdownPending | ServerCoreEvent::RestartPending => {
                break;
            }
            _ => {}
        }
    }

    stop_capture(&mut active_portal, &mut capture_stop, &mut capture_thread);
}

/// On-demand VR overlay sidecar (`balvr_desktop_streamer --overlay --overlay-port <port>`).
pub fn run_overlay(port: u16) {
    balvr_server_core::init_logging(None, None);
    cleanup_stale_shm_overlays();
    let _ = start_dmabuf_registry();
    let stream = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(s) => s,
        Err(e) => {
            error!("Linux overlay sidecar failed to connect to 127.0.0.1:{port}: {e}");
            return;
        }
    };
    let _ = stream.set_nodelay(true);
    let read_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            error!("Linux overlay sidecar stream clone failed: {e}");
            return;
        }
    };
    let sink = Arc::new(OverlayIpcSink {
        writer: Mutex::new(BufWriter::new(stream)),
        bitrate_bps: AtomicU64::new(30_000_000),
    });

    let mut reader = BufReader::new(read_stream);
    let active_flag = Arc::new(AtomicBool::new(false));
    let idr_flags: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let mut active_portal: Option<PortalHandle> = None;
    let mut active_catalog: Option<Arc<Mutex<SharedCatalog>>> = None;
    let mut capture_stop: Option<Arc<AtomicBool>> = None;
    let mut capture_thread: Option<thread::JoinHandle<()>> = None;

    while let Ok(msg) = overlay_ipc::read_from_server(&mut reader) {
        match msg {
            OverlayIpcFromServer::Start(init) => {
                let OverlayServerInit {
                    refresh_rate,
                    codec,
                    total_bitrate_bps,
                    ..
                } = init;
                sink.bitrate_bps
                    .store(total_bitrate_bps.max(10_000_000), Ordering::Relaxed);
                let params = EncodeParams {
                    codec,
                    refresh_rate,
                    max_long_side: 1920,
                    adapter_index: -1,
                    pc_composite_only: true,
                };
                let dyn_sink: Arc<dyn DesktopSessionSink> = Arc::clone(&sink) as _;
                let catalog = Arc::new(Mutex::new(SharedCatalog::default()));
                match start_portal_session(
                    Arc::clone(&catalog),
                    Arc::clone(&dyn_sink),
                    params.clone(),
                    Arc::clone(&active_flag),
                    Arc::clone(&idr_flags),
                ) {
                    Ok(portal) => {
                        *idr_flags.lock() = vec![true; portal.streams.len()];
                        let stop = Arc::new(AtomicBool::new(false));
                        let pw_fd = portal.pw_fd.try_clone().expect("dup pipewire fd");
                        let handle = spawn_pipewire_capture(
                            Some(pw_fd),
                            portal.streams.clone(),
                            params,
                            dyn_sink,
                            Arc::clone(&catalog),
                            Arc::clone(&active_flag),
                            Arc::clone(&stop),
                            Arc::clone(&idr_flags),
                        );
                        active_portal = Some(portal);
                        active_catalog = Some(catalog);
                        capture_stop = Some(stop);
                        capture_thread = Some(handle);
                    }
                    Err(e) => {
                        error!("Linux VR overlay portal session failed: {e}");
                    }
                }
            }
            OverlayIpcFromServer::SetActive(active) => {
                active_flag.store(active, Ordering::Release);
                if active {
                    for f in idr_flags.lock().iter_mut() {
                        *f = true;
                    }
                    // Server clears PC_COMPOSITE_TEXTURES when edit mode closes; re-publish all
                    // existing DMA-BUF/SHM texture handles immediately when edit mode re-opens.
                    if let Some(cat) = &active_catalog {
                        let textures = cat.lock().pc_textures.clone();
                        if !textures.is_empty() {
                            sink.publish_pc_composite_textures(textures);
                        }
                    }
                }
            }
            OverlayIpcFromServer::DesktopRequestIdr(stream_idx) => {
                if let Some(f) = idr_flags.lock().get_mut(stream_idx as usize) {
                    *f = true;
                }
            }
            OverlayIpcFromServer::DesktopCursor(c) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::Cursor(c));
                }
            }
            OverlayIpcFromServer::DesktopPointer(pt) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::Pointer(pt));
                }
            }
            OverlayIpcFromServer::DesktopScroll(sc) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::Scroll(sc));
                }
            }
            OverlayIpcFromServer::SetPcCompositeSources(sources) => {
                if let Some(p) = &active_portal {
                    let _ = p
                        .input_tx
                        .send(InputCommand::SyncPcSources(sources.clone()));
                    for src in &sources {
                        if let StreamSourceId::Window(_) = src {
                            let _ = p.input_tx.send(InputCommand::FocusSource(*src));
                        }
                    }
                }
                if !sources.is_empty()
                    && let Some(cat) = &active_catalog
                {
                    let textures = cat.lock().pc_textures.clone();
                    if !textures.is_empty() {
                        sink.publish_pc_composite_textures(textures);
                    }
                }
            }
            OverlayIpcFromServer::DesktopSelect(sel) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::FocusSource(sel.source));
                }
            }
            OverlayIpcFromServer::DesktopKey(k) => {
                if let Some(p) = &active_portal {
                    let _ = p.input_tx.send(InputCommand::Key(k));
                }
            }
            OverlayIpcFromServer::Shutdown => break,
            _ => {}
        }
    }

    if let Some(s) = capture_stop.take() {
        s.store(true, Ordering::Release);
    }
    if let Some(h) = capture_thread.take() {
        let _ = h.join();
    }
    if let Some(p) = active_portal.take() {
        let _ = p.input_tx.send(InputCommand::Shutdown);
    }
}

/// Maps Windows Virtual-Key codes (sent by headset virtual keyboard) to Linux evdev keycodes.
fn vk_to_evdev(vk: u16) -> Option<i32> {
    Some(match vk {
        0x08 => 14,        // Backspace
        0x09 => 15,        // Tab
        0x0D => 28,        // Enter
        0x10 | 0xA0 => 42, // Left Shift
        0xA1 => 54,        // Right Shift
        0x11 | 0xA2 => 29, // Left Ctrl
        0xA3 => 97,        // Right Ctrl
        0x12 | 0xA4 => 56, // Left Alt
        0xA5 => 100,       // Right Alt
        0x14 => 58,        // Caps Lock
        0x1B => 1,         // Escape
        0x20 => 57,        // Space
        0x21 => 104,       // Page Up
        0x22 => 109,       // Page Down
        0x23 => 107,       // End
        0x24 => 102,       // Home
        0x25 => 105,       // Left
        0x26 => 103,       // Up
        0x27 => 106,       // Right
        0x28 => 108,       // Down
        0x2D => 110,       // Insert
        0x2E => 111,       // Delete
        0x30 => 11,        // 0
        0x31 => 2,         // 1
        0x32 => 3,         // 2
        0x33 => 4,         // 3
        0x34 => 5,         // 4
        0x35 => 6,         // 5
        0x36 => 7,         // 6
        0x37 => 8,         // 7
        0x38 => 9,         // 8
        0x39 => 10,        // 9
        0x41 => 30,        // A
        0x42 => 48,        // B
        0x43 => 46,        // C
        0x44 => 32,        // D
        0x45 => 18,        // E
        0x46 => 33,        // F
        0x47 => 34,        // G
        0x48 => 35,        // H
        0x49 => 23,        // I
        0x4A => 36,        // J
        0x4B => 37,        // K
        0x4C => 38,        // L
        0x4D => 50,        // M
        0x4E => 49,        // N
        0x4F => 24,        // O
        0x50 => 25,        // P
        0x51 => 16,        // Q
        0x52 => 19,        // R
        0x53 => 31,        // S
        0x54 => 20,        // T
        0x55 => 22,        // U
        0x56 => 47,        // V
        0x57 => 17,        // W
        0x58 => 45,        // X
        0x59 => 21,        // Y
        0x5A => 44,        // Z
        0x5B => 125,       // Left Super
        0x5C => 126,       // Right Super
        0x70 => 59,        // F1
        0x71 => 60,        // F2
        0x72 => 61,        // F3
        0x73 => 62,        // F4
        0x74 => 63,        // F5
        0x75 => 64,        // F6
        0x76 => 65,        // F7
        0x77 => 66,        // F8
        0x78 => 67,        // F9
        0x79 => 68,        // F10
        0x7A => 87,        // F11
        0x7B => 88,        // F12
        0xBA => 39,        // ;
        0xBB => 13,        // =
        0xBC => 51,        // ,
        0xBD => 12,        // -
        0xBE => 52,        // .
        0xBF => 53,        // /
        0xC0 => 41,        // `
        0xDB => 26,        // [
        0xDC => 43,        // \
        0xDD => 27,        // ]
        0xDE => 40,        // '
        _ => return None,
    })
}
