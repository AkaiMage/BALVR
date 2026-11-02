//! Headset session for a desktop capture. This process listens for the headset itself, so
//! SteamVR does not have to be running. Each frame is the primary monitor, copied into both eyes.
//! The client is told this is a desktop session and draws it on a panel the user can move.

use crate::{encoder_ffi, settings_bridge};
use balvr_common::{HEAD_ID, Pose, error, info, parking_lot::Mutex};
use balvr_filesystem as afs;
use balvr_server_core::{
    ServerCoreContext, ServerCoreEvent, ServerNegotiatedStreamingConfig, StreamerKind,
};
use balvr_session::CodecType;
use std::{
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
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, RECT},
        Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
        System::Threading::CreateMutexW,
        UI::{
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_HWHEEL, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
                MOUSEINPUT, SendInput,
            },
            WindowsAndMessaging::SetCursorPos,
        },
    },
    core::PCWSTR,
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
                mouse.release();
                stop_capture(&runtime);
                *runtime.config.lock() = None;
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
            ServerCoreEvent::DesktopPointer(pointer) => mouse.apply(pointer),
            ServerCoreEvent::DesktopScroll(scroll) => wheel.apply(&mut mouse, scroll),
            ServerCoreEvent::DesktopCursor(cursor) => mouse.track(cursor),
            ServerCoreEvent::ShutdownPending => {
                mouse.release();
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
    let hz = config.refresh_rate.max(1.0);
    runtime
        .period_ns
        .store((1_000_000_000.0 / f64::from(hz)) as u64, Ordering::Relaxed);
    runtime.capture.store(true, Ordering::SeqCst);

    let capture = Arc::clone(&runtime.capture);
    let period_ns = Arc::clone(&runtime.period_ns);
    let tracking_ns = Arc::clone(&runtime.tracking_ns);
    let head = Arc::clone(&runtime.head);
    *runtime.capture_thread.lock() = Some(thread::spawn(move || {
        capture_loop(capture, period_ns, tracking_ns, head);
    }));
}

fn capture_loop(
    capture: Arc<AtomicBool>,
    period_ns: Arc<AtomicU64>,
    tracking_ns: Arc<AtomicU64>,
    head: Arc<Mutex<Pose>>,
) {
    let mut last_ts = 0u64;
    let mut logged_failure = false;
    while capture.load(Ordering::SeqCst) {
        let started = Instant::now();
        let period = Duration::from_nanos(period_ns.load(Ordering::Relaxed).max(1_000_000));
        let tracking = tracking_ns.load(Ordering::Relaxed);
        let mut timestamp_ns = tracking.max(1);
        if timestamp_ns <= last_ts {
            timestamp_ns = last_ts + 1;
        }
        last_ts = timestamp_ns;
        encoder_ffi::remember_pose(timestamp_ns, *head.lock());
        if encoder_ffi::submit_desktop_frame(timestamp_ns) {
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
}

impl MouseHold {
    fn apply(&mut self, pointer: balvr_packets::DesktopPointer) {
        if !pointer.x.is_finite() || !pointer.y.is_finite() {
            return;
        }
        let x = pointer.x.clamp(0.0, 1.0);
        let y = pointer.y.clamp(0.0, 1.0);
        if pointer.pressed {
            if self.down {
                place_cursor(x, y);
            } else {
                mouse_button(x, y, pointer.right_button, true);
                self.down = true;
                self.right = pointer.right_button;
            }
        } else if self.down {
            mouse_button(x, y, self.right, false);
            self.down = false;
        }
        self.x = x;
        self.y = y;
    }

    fn place(&mut self, x: f32, y: f32) {
        self.x = x;
        self.y = y;
    }

    /// Follow a ray while no button is held. A press keeps the cursor still until it becomes a drag.
    fn track(&mut self, cursor: balvr_packets::DesktopCursor) {
        if self.down || !cursor.x.is_finite() || !cursor.y.is_finite() {
            return;
        }
        let x = cursor.x.clamp(0.0, 1.0);
        let y = cursor.y.clamp(0.0, 1.0);
        place_cursor(x, y);
        self.x = x;
        self.y = y;
    }

    fn release(&mut self) {
        if self.down {
            mouse_button(self.x, self.y, self.right, false);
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
    fn apply(&mut self, mouse: &mut MouseHold, scroll: balvr_packets::DesktopScroll) {
        if !scroll.x.is_finite() || !scroll.y.is_finite() {
            return;
        }
        let x = scroll.x.clamp(0.0, 1.0);
        let y = scroll.y.clamp(0.0, 1.0);
        place_cursor(x, y);
        mouse.place(x, y);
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

fn place_cursor(x: f32, y: f32) {
    let Some((px, py)) = desktop_pixel(x, y) else {
        return;
    };
    unsafe {
        SetCursorPos(px, py).ok();
    }
}

fn mouse_button(x: f32, y: f32, right: bool, pressed: bool) {
    place_cursor(x, y);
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

/// `x` and `y` are 0..1 across the primary monitor, origin at the top left.
fn desktop_pixel(x: f32, y: f32) -> Option<(i32, i32)> {
    let rect = primary_output_rect()?;
    let width = (rect.right - rect.left).max(1);
    let height = (rect.bottom - rect.top).max(1);
    let px = rect.left + (x.clamp(0.0, 1.0) * (width - 1) as f32).round() as i32;
    let py = rect.top + (y.clamp(0.0, 1.0) * (height - 1) as f32).round() as i32;
    Some((px, py))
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
