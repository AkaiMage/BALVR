use crate::{
    encoder_ffi::{self, CONTEXT, HEAD_POSE, LOCAL_VIEW_PARAMS},
    settings_bridge,
};
use alvr_common::{Pose, error, info};
use alvr_filesystem as afs;
use alvr_server_core::{ServerCoreContext, ServerCoreEvent};
use alvr_xr_runtime::protocol::{
    self, HelloAck, PoseMsg, HELLO, HELLO_ACK, LOCATE_HEAD, POSE, SHUTDOWN, SUBMIT, SUBMIT_ACK,
    WAIT_FRAME, WAIT_FRAME_RESULT,
};
use std::{
    fs::File,
    io,
    os::windows::io::FromRawHandle,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE},
        Storage::FileSystem::PIPE_ACCESS_DUPLEX,
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
                PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
            Threading::GetCurrentProcessId,
        },
    },
    core::PCWSTR,
};

struct SharedState {
    luid: u64,
    refresh_hz: f32,
    eye_w: u32,
    eye_h: u32,
}

pub fn run() {
    let exe = std::env::current_exe().unwrap_or_default();
    let layout = afs::filesystem_layout_from_dashboard_exe(&exe)
        .unwrap_or_else(|| afs::Layout::new(exe.parent().unwrap_or(std::path::Path::new("."))));
    alvr_server_core::initialize_environment(layout.clone());
    let log_to_disk = alvr_server_core::settings().extra.logging.log_to_disk;
    alvr_server_core::init_logging(
        log_to_disk.then(|| layout.session_log()),
        Some(layout.crash_log()),
    );
    encoder_ffi::prepare_native(
        &layout.session().to_string_lossy(),
        &layout.openvr_driver_root_dir.to_string_lossy(),
    );

    let initial = settings_bridge::make_settings(None);
    let (eye_w, eye_h, refresh_hz) = settings_bridge::eye_size(&initial);
    let luid = encoder_ffi::start_encoder(&initial).unwrap_or(0);
    let state = Arc::new(Mutex::new(SharedState {
        luid,
        refresh_hz,
        eye_w,
        eye_h,
    }));
    let stop = Arc::new(AtomicBool::new(false));

    let (context, events) = ServerCoreContext::new();
    {
        let state = Arc::clone(&state);
        thread::spawn(move || event_loop(events, state));
        *CONTEXT.write() = Some(context);
    }

    info!("ALVR OpenXR compositor listening");
    eprintln!(
        "ALVR OpenXR compositor ready (pid {}, luid {luid:#x}, {eye_w}x{eye_h} @ {refresh_hz}Hz)",
        unsafe { GetCurrentProcessId() }
    );

    while !stop.load(Ordering::Relaxed) {
        if let Err(error) = serve_one_client(&state, &stop) {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            eprintln!("ALVR OpenXR pipe error: {error}");
            error!("OpenXR pipe error: {error}");
            thread::sleep(Duration::from_millis(200));
        }
    }

    encoder_ffi::stop_encoder();
    CONTEXT.write().take();
}

fn event_loop(
    events: std::sync::mpsc::Receiver<ServerCoreEvent>,
    state: Arc<Mutex<SharedState>>,
) {
    if let Some(context) = &*CONTEXT.read() {
        context.start_connection();
    }
    loop {
        let event = match events.recv_timeout(Duration::from_millis(50)) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match event {
            ServerCoreEvent::ClientConnected(config) => {
                let settings = settings_bridge::make_settings(Some(&config));
                let (eye_w, eye_h, refresh_hz) = settings_bridge::eye_size(&settings);
                encoder_ffi::stop_encoder();
                let luid = encoder_ffi::start_encoder(&settings).unwrap_or(0);
                if let Ok(mut state) = state.lock() {
                    state.luid = luid;
                    state.eye_w = eye_w;
                    state.eye_h = eye_h;
                    state.refresh_hz = refresh_hz;
                }
                eprintln!("ALVR OpenXR: headset connected, encoder restarted at {eye_w}x{eye_h}");
            }
            ServerCoreEvent::ClientDisconnected => {
                eprintln!("ALVR OpenXR: headset disconnected");
            }
            ServerCoreEvent::LocalViewParams(params) => {
                *LOCAL_VIEW_PARAMS.write() = params;
            }
            ServerCoreEvent::Tracking { poll_timestamp } => {
                if let Some(context) = &*CONTEXT.read()
                    && let Some(motion) =
                        context.get_device_motion(*alvr_common::HEAD_ID, poll_timestamp)
                {
                    *HEAD_POSE.lock() = motion.pose;
                }
            }
            ServerCoreEvent::RequestIDR => encoder_ffi::request_idr(),
            ServerCoreEvent::ShutdownPending => break,
            _ => {}
        }
    }
}

fn serve_one_client(state: &Mutex<SharedState>, stop: &AtomicBool) -> io::Result<()> {
    let name: Vec<u16> = protocol::PIPE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            None,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let code = unsafe { GetLastError() }.0 as i32;
        return Err(io::Error::from_raw_os_error(code));
    }

    // ERROR_PIPE_CONNECTED means the client connected before ConnectNamedPipe returned.
    if let Err(error) = unsafe { ConnectNamedPipe(handle, None) }
        && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
    {
        return Err(io::Error::other(error.to_string()));
    }

    let mut file = unsafe { File::from_raw_handle(handle.0 as *mut _) };
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let (tag, payload) = protocol::read_packet(&mut file)?;
        match tag {
            HELLO => {
                let version = protocol::decode_hello(&payload)?;
                if version != protocol::PROTOCOL_VERSION {
                    return Err(io::Error::other("protocol mismatch"));
                }
                let snapshot = state.lock().unwrap_or_else(|error| error.into_inner());
                let ack = HelloAck {
                    version: protocol::PROTOCOL_VERSION,
                    pid: unsafe { GetCurrentProcessId() },
                    adapter_luid: snapshot.luid,
                    refresh_hz: snapshot.refresh_hz,
                    eye_w: snapshot.eye_w,
                    eye_h: snapshot.eye_h,
                };
                drop(snapshot);
                protocol::write_packet(&mut file, HELLO_ACK, &protocol::encode_hello_ack(&ack))?;
            }
            WAIT_FRAME => {
                let (period_ns, latency_ns) = pace(state);
                let result = protocol::WaitFrameResult {
                    period_ns,
                    latency_ns,
                    should_render: true,
                };
                protocol::write_packet(
                    &mut file,
                    WAIT_FRAME_RESULT,
                    &protocol::encode_wait_frame_result(result),
                )?;
            }
            LOCATE_HEAD => {
                let pose = *HEAD_POSE.lock();
                protocol::write_packet(&mut file, POSE, &protocol::encode_pose(pose_msg(pose)))?;
            }
            SUBMIT => {
                let submit = protocol::decode_submit(&payload)?;
                let pose = pose_from_msg(submit.pose);
                let timestamp = submit.time_ns.max(0) as u64;
                encoder_ffi::remember_pose(timestamp, pose);
                let head = encoder_ffi::pose_from_glam(pose);
                let ok = unsafe {
                    encoder_ffi::alvr_openxr_encoder_submit(
                        submit.left_handle,
                        submit.right_handle,
                        submit.left_fov.as_ptr(),
                        submit.right_fov.as_ptr(),
                        submit.left_bounds.as_ptr(),
                        submit.right_bounds.as_ptr(),
                        head.as_ptr(),
                        timestamp,
                        timestamp,
                    )
                };
                if ok {
                    eprintln!("ALVR OpenXR: accepted frame t={timestamp}");
                }
                protocol::write_packet(&mut file, SUBMIT_ACK, &[u8::from(ok)])?;
            }
            SHUTDOWN => {
                stop.store(true, Ordering::Relaxed);
                break;
            }
            _ => return Err(io::Error::other(format!("unknown ipc tag {tag}"))),
        }
    }
    Ok(())
}

fn pace(state: &Mutex<SharedState>) -> (i64, i64) {
    let refresh = state
        .lock()
        .map(|state| state.refresh_hz)
        .unwrap_or(72.0)
        .max(1.0);
    let period_ns = (1_000_000_000.0 / refresh) as i64;
    let latency_ns = CONTEXT
        .read()
        .as_ref()
        .map(|context| context.get_motion_to_photon_latency())
        .unwrap_or_else(|| Duration::from_millis(20))
        .as_nanos()
        .min(i64::MAX as u128) as i64;
    if let Some(wait) = CONTEXT
        .read()
        .as_ref()
        .and_then(|context| context.duration_until_next_vsync())
    {
        thread::sleep(wait.min(Duration::from_millis(50)));
    } else {
        thread::sleep(Duration::from_nanos(period_ns as u64));
    }
    (period_ns, latency_ns.max(period_ns / 2))
}

fn pose_msg(pose: Pose) -> PoseMsg {
    PoseMsg {
        valid: true,
        px: pose.position.x,
        py: pose.position.y,
        pz: pose.position.z,
        qx: pose.orientation.x,
        qy: pose.orientation.y,
        qz: pose.orientation.z,
        qw: pose.orientation.w,
    }
}

fn pose_from_msg(pose: PoseMsg) -> Pose {
    Pose {
        position: alvr_common::glam::Vec3::new(pose.px, pose.py, pose.pz),
        orientation: alvr_common::glam::Quat::from_xyzw(pose.qx, pose.qy, pose.qz, pose.qw),
    }
}
