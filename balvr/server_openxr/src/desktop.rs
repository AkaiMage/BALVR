//! Headset session for a desktop capture. This process listens for the headset itself, so
//! SteamVR does not have to be running. Each frame is the primary monitor, copied into both eyes.
//! The client is told this is a desktop session and draws it on a panel the user can move.

use crate::{encoder_ffi, settings_bridge};
use balvr_common::{HEAD_ID, Pose, error, info, parking_lot::Mutex};
use balvr_filesystem as afs;
use balvr_packets::{
    DesktopSourceInfo, DesktopSources, StreamSourceId, layout_stream_sources,
};
use balvr_server_core::{
    ServerCoreContext, ServerCoreEvent, ServerNegotiatedStreamingConfig, StreamerKind,
};
use balvr_session::CodecType;
use std::{
    collections::BTreeMap,
    mem,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
        },
        System::Threading::{AttachThreadInput, CreateMutexW, GetCurrentThreadId},
        UI::{
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
                MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
                MOUSEINPUT, SendInput,
            },
            WindowsAndMessaging::{
                BringWindowToTop, EnumWindows, GW_OWNER, GWL_EXSTYLE, GetForegroundWindow,
                GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
                IsIconic, IsWindowVisible, SW_RESTORE, SetCursorPos, SetForegroundWindow,
                ShowWindow, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
            },
        },
    },
    core::{BOOL, PCWSTR},
};

struct DesktopOutput {
    context: Arc<ServerCoreContext>,
}

impl encoder_ffi::VideoOutput for DesktopOutput {
    fn video(&self, frame: encoder_ffi::EncodedFrame) {
        let timestamp = Duration::from_nanos(frame.timestamp_ns);
        // Both eyes share the timestamp. Report the frame once, on the left eye.
        let reports_frame = frame.is_frame_complete && frame.eye_index == 0;
        if reports_frame {
            self.context.report_present(timestamp, Duration::ZERO);
        }
        self.context.send_video_nal(
            timestamp,
            frame.views,
            frame.centers,
            frame.is_idr,
            frame.is_frame_complete,
            frame.eye_index,
            frame.nal,
        );
        if reports_frame {
            self.context.report_composed(timestamp, Duration::ZERO);
        }
    }

    fn config_nals(&self, codec: CodecType, nal: &[u8]) {
        self.context.set_video_config_nals(nal.to_vec(), codec);
    }
}

struct Runtime {
    context: Arc<ServerCoreContext>,
    /// Last negotiated client. Picture-setting changes rebuild the encoder from this.
    config: Mutex<Option<ServerNegotiatedStreamingConfig>>,
    capture: Arc<AtomicBool>,
    period_ns: Arc<AtomicU64>,
    tracking_ns: Arc<AtomicU64>,
    head: Arc<Mutex<Pose>>,
    capture_thread: Mutex<Option<JoinHandle<()>>>,
    sources: Arc<Mutex<LiveSources>>,
}

/// Desktops and windows the headset can show, plus which panel is showing which one.
struct LiveSources {
    encode_width: u32,
    encode_height: u32,
    selected: BTreeMap<u64, StreamSourceId>,
    monitors: Vec<(StreamSourceId, RECT, u32, u32)>,
    windows: Vec<DesktopSourceInfo>,
}

impl LiveSources {
    fn catalog(&self) -> Vec<DesktopSourceInfo> {
        let mut sources = Vec::with_capacity(self.monitors.len() + self.windows.len());
        for (index, (id, _, width, height)) in self.monitors.iter().enumerate() {
            let name = if self.monitors.len() == 1 {
                "Desktop".to_string()
            } else {
                format!("Desktop {}", index + 1)
            };
            sources.push(DesktopSourceInfo {
                id: *id,
                name,
                width: *width,
                height: *height,
            });
        }
        sources.extend(self.windows.iter().cloned());
        sources
    }
}

impl Default for LiveSources {
    fn default() -> Self {
        Self {
            encode_width: 1,
            encode_height: 1,
            selected: BTreeMap::new(),
            monitors: Vec::new(),
            windows: Vec::new(),
        }
    }
}

pub fn run() {
    if !single_instance() {
        eprintln!("BALVR desktop streamer is already running");
        return;
    }
    balvr_server_core::set_streamer_kind(StreamerKind::Desktop);

    let exe = std::env::current_exe().unwrap_or_default();
    let layout = afs::filesystem_layout_from_dashboard_exe(&exe)
        .unwrap_or_else(|| afs::Layout::new(exe.parent().unwrap_or(std::path::Path::new("."))));
    balvr_server_core::initialize_environment(layout.clone());
    let log_to_disk = balvr_server_core::settings().extra.logging.log_to_disk;
    balvr_server_core::init_logging(
        log_to_disk.then(|| layout.session_log()),
        Some(layout.crash_log()),
    );
    encoder_ffi::prepare_native(
        &layout.session().to_string_lossy(),
        &layout.openvr_driver_root_dir.to_string_lossy(),
    );
    // The encoder stretches this monitor into the square eye texture. The client sizes the panel
    // from this ratio so the picture is not stretched.
    if let Some((width, height)) = primary_output_size() {
        info!("Desktop capture is {width}x{height}");
        balvr_server_core::set_desktop_frame_size(width, height);
    } else {
        error!("Could not read the desktop size; the panel will use the encode aspect");
    }

    let (context, events) = ServerCoreContext::new();
    let context = Arc::new(context);
    encoder_ffi::set_video_output(Some(Arc::new(DesktopOutput {
        context: Arc::clone(&context),
    })));
    context.start_connection();
    info!("Desktop streamer listening");

    let mut mouse = MouseHold::default();
    let mut wheel = Wheel::default();
    let runtime = Runtime {
        context,
        config: Mutex::new(None),
        capture: Arc::new(AtomicBool::new(false)),
        period_ns: Arc::new(AtomicU64::new(16_666_667)),
        tracking_ns: Arc::new(AtomicU64::new(0)),
        head: Arc::new(Mutex::new(Pose::IDENTITY)),
        capture_thread: Mutex::new(None),
        sources: Arc::new(Mutex::new(LiveSources::default())),
    };

    loop {
        let event = match events.recv_timeout(Duration::from_millis(50)) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match event {
            ServerCoreEvent::ClientConnected(config) => {
                info!(
                    "Desktop client connected, {}x{} @ {} Hz",
                    config.transcoding_view_resolution.x,
                    config.transcoding_view_resolution.y,
                    config.refresh_rate
                );
                start_capture(&runtime, config);
            }
            ServerCoreEvent::ClientDisconnected => {
                mouse.release(&runtime.sources.lock());
                stop_capture(&runtime);
                *runtime.config.lock() = None;
                runtime.sources.lock().selected.clear();
            }
            ServerCoreEvent::RequestIDR => encoder_ffi::request_idr(),
            ServerCoreEvent::LocalViewParams(params) => {
                *encoder_ffi::LOCAL_VIEW_PARAMS.write() = params;
            }
            ServerCoreEvent::Tracking { poll_timestamp } => {
                if let Some(motion) = runtime.context.get_device_motion(*HEAD_ID, poll_timestamp) {
                    *runtime.head.lock() = motion.pose;
                }
                runtime.tracking_ns.store(
                    u64::try_from(poll_timestamp.as_nanos()).unwrap_or(0),
                    Ordering::Relaxed,
                );
            }
            ServerCoreEvent::RefreshRateChanged(refresh_hz) => {
                let config = {
                    let mut config = runtime.config.lock();
                    let Some(config) = config.as_mut() else {
                        continue;
                    };
                    config.refresh_rate = refresh_hz;
                    config.clone()
                };
                start_capture(&runtime, config);
            }
            ServerCoreEvent::StreamSettingsChanged => {
                let Some(config) = runtime.config.lock().clone() else {
                    continue;
                };
                start_capture(&runtime, config);
            }
            ServerCoreEvent::DesktopPointer(pointer) => {
                mouse.apply(&runtime.sources.lock(), pointer)
            }
            ServerCoreEvent::DesktopScroll(scroll) => {
                wheel.apply(&runtime.sources.lock(), &mut mouse, scroll)
            }
            ServerCoreEvent::DesktopCursor(cursor) => mouse.track(&runtime.sources.lock(), cursor),
            ServerCoreEvent::DesktopSelect(select) => {
                runtime
                    .sources
                    .lock()
                    .selected
                    .insert(select.panel, select.source);
                if let StreamSourceId::Window(hwnd) = select.source {
                    focus_window(hwnd);
                }
            }
            ServerCoreEvent::ShutdownPending => {
                mouse.release(&runtime.sources.lock());
                break;
            }
            // Picture changes are applied in place. This event is how the SteamVR driver is
            // asked to exit, and leaving would drop the headset.
            ServerCoreEvent::RestartPending => {}
            _ => {}
        }
    }

    stop_capture(&runtime);
    encoder_ffi::set_video_output(None);
    info!("Desktop streamer stopped");
}

fn start_capture(runtime: &Runtime, config: ServerNegotiatedStreamingConfig) {
    stop_capture(runtime);
    *runtime.config.lock() = Some(config.clone());
    let settings = settings_bridge::make_settings(Some(&config));
    if encoder_ffi::start_encoder(&settings).is_none() {
        error!("Desktop encoder failed to start");
        return;
    }
    encoder_ffi::request_idr();
    {
        let mut sources = runtime.sources.lock();
        sources.encode_width = config.transcoding_view_resolution.x.max(1);
        sources.encode_height = config.transcoding_view_resolution.y.max(1);
    }
    let hz = config.refresh_rate.max(1.0);
    runtime
        .period_ns
        .store((1_000_000_000.0 / f64::from(hz)) as u64, Ordering::Relaxed);
    runtime.capture.store(true, Ordering::SeqCst);

    let capture = Arc::clone(&runtime.capture);
    let period_ns = Arc::clone(&runtime.period_ns);
    let tracking_ns = Arc::clone(&runtime.tracking_ns);
    let head = Arc::clone(&runtime.head);
    let sources = Arc::clone(&runtime.sources);
    let context = Arc::clone(&runtime.context);
    *runtime.capture_thread.lock() = Some(thread::spawn(move || {
        capture_loop(capture, period_ns, tracking_ns, head, sources, context);
    }));
}

fn capture_loop(
    capture: Arc<AtomicBool>,
    period_ns: Arc<AtomicU64>,
    tracking_ns: Arc<AtomicU64>,
    head: Arc<Mutex<Pose>>,
    sources: Arc<Mutex<LiveSources>>,
    context: Arc<ServerCoreContext>,
) {
    let mut last_ts = 0u64;
    let mut logged_failure = false;
    let mut last_catalog = Instant::now() - Duration::from_secs(1);
    let mut published: Option<DesktopSources> = None;
    while capture.load(Ordering::SeqCst) {
        let started = Instant::now();
        let period = Duration::from_nanos(period_ns.load(Ordering::Relaxed).max(1_000_000));
        if last_catalog.elapsed() >= Duration::from_millis(500) {
            let packet = {
                let mut sources = sources.lock();
                refresh_sources(&mut sources);
                let next = DesktopSources {
                    encode_width: sources.encode_width,
                    encode_height: sources.encode_height,
                    sources: sources.catalog(),
                };
                if !next.sources.is_empty() && published.as_ref() != Some(&next) {
                    published = Some(next.clone());
                    Some(next)
                } else {
                    None
                }
            };
            if let Some(packet) = packet {
                context.publish_desktop_sources(packet);
            }
            last_catalog = Instant::now();
        }
        let tracking = tracking_ns.load(Ordering::Relaxed);
        let mut timestamp_ns = tracking.max(1);
        if timestamp_ns <= last_ts {
            timestamp_ns = last_ts + 1;
        }
        last_ts = timestamp_ns;
        encoder_ffi::remember_pose(timestamp_ns, *head.lock());
        let slots = capture_slots(&sources.lock());
        let submitted = if slots.is_empty() {
            encoder_ffi::submit_desktop_frame(timestamp_ns)
        } else {
            encoder_ffi::submit_desktop_slots(&slots, timestamp_ns)
        };
        if submitted {
            logged_failure = false;
        } else if !logged_failure {
            error!("Desktop capture did not produce a frame");
            logged_failure = true;
        }
        let elapsed = started.elapsed();
        if elapsed < period {
            thread::sleep(period - elapsed);
        }
    }
}

fn stop_capture(runtime: &Runtime) {
    runtime.capture.store(false, Ordering::SeqCst);
    if let Some(handle) = runtime.capture_thread.lock().take() {
        handle.join().ok();
    }
    encoder_ffi::stop_encoder();
}

fn primary_output_size() -> Option<(u32, u32)> {
    let rect = primary_output_rect()?;
    Some((
        (rect.right - rect.left) as u32,
        (rect.bottom - rect.top) as u32,
    ))
}

fn primary_output_rect() -> Option<RECT> {
    static CACHED: OnceLock<Option<RECT>> = OnceLock::new();
    *CACHED.get_or_init(|| unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let output = adapter.EnumOutputs(0).ok()?;
        let rect = output.GetDesc().ok()?.DesktopCoordinates;
        (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
    })
}

#[derive(Default)]
struct MouseHold {
    down: bool,
    right: bool,
    x: f32,
    y: f32,
    source: StreamSourceId,
}

impl MouseHold {
    fn apply(&mut self, sources: &LiveSources, pointer: balvr_packets::DesktopPointer) {
        if !pointer.x.is_finite() || !pointer.y.is_finite() {
            return;
        }
        let x = pointer.x.clamp(0.0, 1.0);
        let y = pointer.y.clamp(0.0, 1.0);
        if pointer.pressed {
            if self.down {
                place_cursor(sources, x, y, pointer.source);
            } else {
                mouse_button(sources, x, y, pointer.right_button, true, pointer.source);
                self.down = true;
                self.right = pointer.right_button;
            }
        } else if self.down {
            mouse_button(sources, x, y, self.right, false, self.source);
            self.down = false;
        }
        self.x = x;
        self.y = y;
        self.source = pointer.source;
    }

    fn place(&mut self, x: f32, y: f32, source: StreamSourceId) {
        self.x = x;
        self.y = y;
        self.source = source;
    }

    /// Follow a ray while no button is held. A press keeps the cursor still until it becomes a drag.
    fn track(&mut self, sources: &LiveSources, cursor: balvr_packets::DesktopCursor) {
        if self.down || !cursor.x.is_finite() || !cursor.y.is_finite() {
            return;
        }
        let x = cursor.x.clamp(0.0, 1.0);
        let y = cursor.y.clamp(0.0, 1.0);
        place_cursor(sources, x, y, cursor.source);
        self.x = x;
        self.y = y;
        self.source = cursor.source;
    }

    fn release(&mut self, sources: &LiveSources) {
        if self.down {
            mouse_button(sources, self.x, self.y, self.right, false, self.source);
            self.down = false;
        }
    }
}

#[derive(Default)]
struct Wheel {
    pending_x: f32,
    pending_y: f32,
}

impl Wheel {
    /// Place the cursor on the ray hit, then turn the summed stick into wheel notches.
    fn apply(
        &mut self,
        sources: &LiveSources,
        mouse: &mut MouseHold,
        scroll: balvr_packets::DesktopScroll,
    ) {
        if !scroll.x.is_finite() || !scroll.y.is_finite() {
            return;
        }
        let x = scroll.x.clamp(0.0, 1.0);
        let y = scroll.y.clamp(0.0, 1.0);
        place_cursor(sources, x, y, scroll.source);
        mouse.place(x, y, scroll.source);
        if !scroll.wheel_x.is_finite() || !scroll.wheel_y.is_finite() {
            return;
        }
        self.pending_x += scroll.wheel_x;
        self.pending_y += scroll.wheel_y;
        let emit_x = (self.pending_x / WHEEL_NOTCH).trunc() * WHEEL_NOTCH;
        let emit_y = (self.pending_y / WHEEL_NOTCH).trunc() * WHEEL_NOTCH;
        self.pending_x -= emit_x;
        self.pending_y -= emit_y;
        if emit_y != 0.0 {
            mouse_wheel(emit_y as i32, false);
        }
        if emit_x != 0.0 {
            mouse_wheel(emit_x as i32, true);
        }
    }
}

const WHEEL_NOTCH: f32 = 120.0;

fn mouse_wheel(delta: i32, horizontal: bool) {
    if delta == 0 {
        return;
    }
    let input = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as u32,
                dwFlags: if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }];
    unsafe {
        SendInput(&input, mem::size_of::<INPUT>() as i32);
    }
}

fn place_cursor(sources: &LiveSources, x: f32, y: f32, source: StreamSourceId) {
    if let StreamSourceId::Window(hwnd) = source {
        focus_window(hwnd);
    }
    let Some((px, py)) = desktop_pixel(sources, x, y, source) else {
        return;
    };
    unsafe {
        SetCursorPos(px, py).ok();
    }
}

fn mouse_button(
    sources: &LiveSources,
    x: f32,
    y: f32,
    right: bool,
    pressed: bool,
    source: StreamSourceId,
) {
    place_cursor(sources, x, y, source);
    let flags = if right {
        if pressed {
            MOUSEEVENTF_RIGHTDOWN
        } else {
            MOUSEEVENTF_RIGHTUP
        }
    } else if pressed {
        MOUSEEVENTF_LEFTDOWN
    } else {
        MOUSEEVENTF_LEFTUP
    };
    let input = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }];
    unsafe {
        SendInput(&input, mem::size_of::<INPUT>() as i32);
    }
}

/// `x` and `y` are 0..1 across the chosen desktop or window, origin at the top left.
fn desktop_pixel(
    sources: &LiveSources,
    x: f32,
    y: f32,
    source: StreamSourceId,
) -> Option<(i32, i32)> {
    let rect = screen_rect(sources, source)?;
    let width = (rect.right - rect.left).max(1);
    let height = (rect.bottom - rect.top).max(1);
    let px = rect.left + (x.clamp(0.0, 1.0) * (width - 1) as f32).round() as i32;
    let py = rect.top + (y.clamp(0.0, 1.0) * (height - 1) as f32).round() as i32;
    Some((px, py))
}

fn screen_rect(sources: &LiveSources, source: StreamSourceId) -> Option<RECT> {
    match source {
        StreamSourceId::Monitor(index) => sources
            .monitors
            .iter()
            .find(|(id, _, _, _)| *id == StreamSourceId::Monitor(index))
            .map(|(_, rect, _, _)| *rect)
            .or_else(|| {
                if index == 0 {
                    primary_output_rect()
                } else {
                    None
                }
            }),
        StreamSourceId::Window(hwnd) => window_rect(hwnd),
    }
}

/// kind, monitor index, native id, and the region of that source's own texture.
/// A window is captured on its own, so two windows stacked on the desktop stay distinct.
fn source_capture(source: StreamSourceId) -> (u32, u32, u64, [f32; 4]) {
    match source {
        StreamSourceId::Monitor(index) => (0, index, index as u64, [0.0, 0.0, 1.0, 1.0]),
        StreamSourceId::Window(hwnd) => (1, 0, hwnd, [0.0, 0.0, 1.0, 1.0]),
    }
}

fn focus_window(hwnd_value: u64) {
    let hwnd = HWND(hwnd_value as *mut _);
    unsafe {
        if IsIconic(hwnd).as_bool() {
            ShowWindow(hwnd, SW_RESTORE);
        }
        let foreground = GetForegroundWindow();
        if foreground == hwnd {
            return;
        }
        let current = GetCurrentThreadId();
        let foreground_thread = GetWindowThreadProcessId(foreground, None);
        let target_thread = GetWindowThreadProcessId(hwnd, None);
        let attached_foreground = foreground_thread != 0
            && foreground_thread != current
            && AttachThreadInput(foreground_thread, current, true.into()).as_bool();
        let attached_target = target_thread != 0
            && target_thread != current
            && target_thread != foreground_thread
            && AttachThreadInput(target_thread, current, true.into()).as_bool();
        SetForegroundWindow(hwnd).ok();
        BringWindowToTop(hwnd).ok();
        if attached_target {
            AttachThreadInput(target_thread, current, false.into());
        }
        if attached_foreground {
            AttachThreadInput(foreground_thread, current, false.into());
        }
    }
}

fn window_rect(hwnd: u64) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect).ok()? };
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

fn refresh_sources(sources: &mut LiveSources) {
    let outputs = encoder_ffi::desktop_outputs();
    sources.monitors = outputs
        .into_iter()
        .filter_map(|output| {
            let width = output.right.saturating_sub(output.left) as u32;
            let height = output.bottom.saturating_sub(output.top) as u32;
            if width == 0 || height == 0 {
                return None;
            }
            Some((
                StreamSourceId::Monitor(output.index),
                RECT {
                    left: output.left,
                    top: output.top,
                    right: output.right,
                    bottom: output.bottom,
                },
                width,
                height,
            ))
        })
        .collect();
    if sources.monitors.is_empty()
        && let Some(rect) = primary_output_rect()
    {
        sources.monitors.push((
            StreamSourceId::Monitor(0),
            rect,
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        ));
    }
    sources.windows = enumerate_windows();
}

fn capture_slots(sources: &LiveSources) -> Vec<encoder_ffi::DesktopSlot> {
    let default_source = sources
        .monitors
        .first()
        .map(|(id, _, _, _)| *id)
        .unwrap_or(StreamSourceId::Monitor(0));
    let panels: Vec<(u64, StreamSourceId)> = if sources.selected.is_empty() {
        vec![(0, default_source)]
    } else {
        sources
            .selected
            .iter()
            .map(|(panel, source)| (*panel, *source))
            .collect()
    };
    let catalog = sources.catalog();
    let mut unique = Vec::new();
    for (_, source) in panels {
        if unique.iter().any(|(id, _)| *id == source) {
            continue;
        }
        let aspect = catalog
            .iter()
            .find(|info| info.id == source)
            .map(|info| info.width as f32 / info.height.max(1) as f32)
            .filter(|aspect| aspect.is_finite() && *aspect > 0.05)
            .unwrap_or(16.0 / 9.0);
        unique.push((source, aspect));
    }
    if unique.is_empty() {
        unique.push((default_source, 16.0 / 9.0));
    }
    let encode_aspect = if sources.encode_height == 0 {
        1.0
    } else {
        sources.encode_width as f32 / sources.encode_height as f32
    };
    layout_stream_sources(&unique, encode_aspect)
        .into_iter()
        .map(|(id, uv)| {
            let (kind, monitor, native_id, crop) = source_capture(id);
            encoder_ffi::DesktopSlot {
                kind,
                monitor,
                id: native_id,
                u0: uv[0],
                v0: uv[1],
                u1: uv[2],
                v1: uv[3],
                s0: crop[0],
                t0: crop[1],
                s1: crop[2],
                t1: crop[3],
            }
        })
        .collect()
}

struct EnumCtx {
    windows: Vec<DesktopSourceInfo>,
}

unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
    if unsafe { !IsWindowVisible(hwnd).as_bool() } {
        return BOOL(1);
    }
    let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    let tool = ex & WS_EX_TOOLWINDOW.0 != 0;
    let app = ex & WS_EX_APPWINDOW.0 != 0;
    if tool && !app {
        return BOOL(1);
    }
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) }.unwrap_or(HWND(std::ptr::null_mut()));
    if !owner.0.is_null() && !app {
        return BOOL(1);
    }
    let mut cloaked = 0u32;
    let _ = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            mem::size_of::<u32>() as u32,
        )
    };
    if cloaked != 0 {
        return BOOL(1);
    }
    let mut title = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut title) };
    if len <= 0 {
        return BOOL(1);
    }
    let name = String::from_utf16_lossy(&title[..len as usize])
        .trim()
        .to_string();
    if name.is_empty() {
        return BOOL(1);
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return BOOL(1);
    }
    let width = rect.right.saturating_sub(rect.left) as u32;
    let height = rect.bottom.saturating_sub(rect.top) as u32;
    if width < 32 || height < 32 {
        return BOOL(1);
    }
    ctx.windows.push(DesktopSourceInfo {
        id: StreamSourceId::Window(hwnd.0 as u64),
        name,
        width,
        height,
    });
    BOOL(1)
}

fn enumerate_windows() -> Vec<DesktopSourceInfo> {
    let mut ctx = EnumCtx {
        windows: Vec::new(),
    };
    unsafe {
        EnumWindows(Some(enum_window), LPARAM(&mut ctx as *mut EnumCtx as isize)).ok();
    }
    ctx.windows
        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    ctx.windows
}

fn single_instance() -> bool {
    let name: Vec<u16> = "Local\\BALVRDesktopStreamer\0".encode_utf16().collect();
    unsafe {
        match CreateMutexW(None, true, PCWSTR(name.as_ptr())) {
            Ok(handle) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    return false;
                }
                std::mem::forget(handle);
                true
            }
            Err(_) => true,
        }
    }
}
