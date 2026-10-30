//! The driver's headset session, shared with the OpenXR compositor.
//!
//! VDXR's OpenXR runtime calls `ovr_EndFrame` on the one OVR session and `ovr_Destroy` when the
//! app exits. This pipe is that session: encoded frames come in here, and the socket to the
//! headset stays in this process.

use crate::{
    BUTTONS, EYE_TRACKED_FOVEATION, HEAD_POSE_QUEUE, LIVE_STREAM, LOCAL_VIEW_PARAMS,
    SERVER_CORE_CONTEXT,
};
use balvr_common::{
    HAND_LEFT_ID, HAND_RIGHT_ID, Pose,
    openxr_session::{self, SessionSnapshot},
    parking_lot::Mutex,
    settings_schema::Switch,
    warn,
};
use balvr_packets::Haptics;
use std::{
    fs::File,
    io,
    os::windows::io::FromRawHandle,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

pub static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);
static REQUEST_IDR: AtomicBool = AtomicBool::new(false);
/// The bitrate manager reports a constant bitrate once. SteamVR's encoder takes that
/// report, so the game's encoder would otherwise keep the 30 Mbps fallback.
static LAST_BITRATE: Mutex<(u64, f32)> = Mutex::new((0, 0.0));

pub fn note_bitrate(bitrate_bps: u64, framerate: f32) {
    if bitrate_bps > 0 {
        *LAST_BITRATE.lock() = (bitrate_bps, framerate);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn OpenxrSessionActive() -> bool {
    SESSION_ACTIVE.load(Ordering::Relaxed)
}

pub fn note_idr() {
    REQUEST_IDR.store(true, Ordering::Relaxed);
}

pub fn serve() {
    thread_priority();
    loop {
        match accept() {
            Ok(mut file) => {
                warn!("OpenXR session client connected");
                if let Err(error) = serve_one(&mut file) {
                    warn!("OpenXR session client ended: {error}");
                }
                SESSION_ACTIVE.store(false, Ordering::Relaxed);
            }
            Err(error) => {
                warn!("OpenXR session pipe failed: {error}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn thread_priority() {
    // The pipe thread is not a render thread. Leave the priority alone.
}

fn serve_one(file: &mut File) -> io::Result<()> {
    loop {
        let (tag, payload) = openxr_session::read_packet(file)?;
        let response = match tag {
            openxr_session::SNAPSHOT => openxr_session::encode_snapshot(&snapshot()),
            openxr_session::VIDEO => {
                deliver_video(&payload)?;
                vec![1]
            }
            openxr_session::HAPTICS => {
                deliver_haptics(&payload);
                vec![1]
            }
            openxr_session::SESSION => {
                let active = payload.first().copied().unwrap_or(0) != 0;
                SESSION_ACTIVE.store(active, Ordering::Relaxed);
                warn!("OpenXR session {}", if active { "begun" } else { "ended" });
                vec![1]
            }
            openxr_session::CONFIG_NALS => {
                deliver_config_nals(&payload);
                vec![1]
            }
            openxr_session::ENCODER_PARAMS => encode_encoder_params(),
            _ => return Err(io::Error::other(format!("unknown session tag {tag}"))),
        };
        openxr_session::write_packet(file, tag, &response)?;
    }
}

fn snapshot() -> SessionSnapshot {
    let (stamp, head) = HEAD_POSE_QUEUE
        .lock()
        .back()
        .cloned()
        .unwrap_or((Duration::ZERO, Pose::IDENTITY));
    let views = *LOCAL_VIEW_PARAMS.read();
    let buttons = BUTTONS
        .lock()
        .iter()
        .map(|(id, value)| (*id, *value))
        .collect();
    let live = *LIVE_STREAM.lock();
    // The driver filters gaze on every tracking sample, keyed by the same poll time the
    // compositor stamps its frame with.
    let foveation_centers = EYE_TRACKED_FOVEATION
        .lock()
        .as_ref()
        .and_then(|foveation| foveation.centers(stamp));
    let mut photon_ns = 20_000_000u64;
    let mut bitrate_bps = 0u64;
    let mut framerate = live.refresh;
    let mut params_updated = false;
    let mut left_hand = Pose::IDENTITY;
    let mut right_hand = Pose::IDENTITY;
    let streaming = SERVER_CORE_CONTEXT.read().is_some();
    if let Some(context) = &*SERVER_CORE_CONTEXT.read() {
        let latency = context.get_motion_to_photon_latency();
        photon_ns = u64::try_from(latency.as_nanos()).unwrap_or(photon_ns);
        // The head in HEAD_POSE_QUEUE is already predicted to stamp + latency. The game draws
        // the controllers into that same frame, so they need the same target. Raw samples
        // would trail the head by the whole motion-to-photon latency.
        let target = stamp + latency;
        if let Some(motion) = context.get_device_motion(*HAND_LEFT_ID, stamp) {
            left_hand = motion.predict(stamp, target).pose;
        }
        if let Some(motion) = context.get_device_motion(*HAND_RIGHT_ID, stamp) {
            right_hand = motion.predict(stamp, target).pose;
        }
        let (cached_bitrate, cached_framerate) = configured_bitrate();
        if cached_bitrate > 0 {
            bitrate_bps = cached_bitrate;
            framerate = cached_framerate;
            params_updated = true;
        }
    }
    SessionSnapshot {
        stamp_ns: u64::try_from(stamp.as_nanos()).unwrap_or(0),
        head,
        views,
        left_hand,
        right_hand,
        buttons,
        photon_ns,
        eye_w: live.eye_w,
        eye_h: live.eye_h,
        refresh_hz: live.refresh,
        codec: live.codec,
        emulated_w: live.emulated_w,
        emulated_h: live.emulated_h,
        h264_profile: live.h264_profile,
        use_10bit: live.use_10bit,
        encoding_gamma: live.encoding_gamma,
        enable_hdr: live.enable_hdr,
        decoder_max_level: live.decoder_max_level,
        decoder_high_tier: live.decoder_high_tier,
        decoder_max_bitrate: live.decoder_max_bitrate,
        foveated: live.foveated,
        foveation_centers,
        bitrate_bps,
        framerate,
        params_updated,
        request_idr: REQUEST_IDR.swap(false, Ordering::Relaxed),
        streaming,
    }
}

fn deliver_video(payload: &[u8]) -> io::Result<()> {
    let frame = openxr_session::decode_video(payload)?;
    let timestamp = Duration::from_nanos(frame.timestamp_ns);
    let Some(context) = &*SERVER_CORE_CONTEXT.read() else {
        return Ok(());
    };
    // Both eyes of a per-eye frame share the timestamp. Report the frame once, on the left eye.
    let reports_frame = frame.is_frame_complete && frame.eye_index == 0;
    if reports_frame {
        context.report_present(timestamp, Duration::ZERO);
    }
    context.send_video_nal(
        timestamp,
        frame.views,
        frame.centers,
        frame.is_idr,
        frame.is_frame_complete,
        frame.eye_index,
        frame.nal.to_vec(),
    );
    if reports_frame {
        context.report_composed(timestamp, Duration::ZERO);
    }
    Ok(())
}

fn deliver_haptics(payload: &[u8]) {
    if payload.len() < 17 {
        return;
    }
    let hand = payload[0];
    let duration_ns = u64::from_le_bytes(payload[1..9].try_into().unwrap());
    let frequency = f32::from_le_bytes(payload[9..13].try_into().unwrap());
    let amplitude = f32::from_le_bytes(payload[13..17].try_into().unwrap());
    let Some(context) = &*SERVER_CORE_CONTEXT.read() else {
        return;
    };
    let device_id = if hand == 1 {
        *HAND_RIGHT_ID
    } else {
        *HAND_LEFT_ID
    };
    context.send_haptics(Haptics {
        device_id,
        duration: Duration::from_nanos(duration_ns),
        frequency,
        amplitude,
    });
}

fn deliver_config_nals(payload: &[u8]) {
    if payload.is_empty() {
        return;
    }
    let codec = match payload[0] {
        0 => balvr_session::CodecType::H264,
        1 => balvr_session::CodecType::Hevc,
        3 => balvr_session::CodecType::Pyrowave,
        _ => balvr_session::CodecType::AV1,
    };
    let Some(context) = &*SERVER_CORE_CONTEXT.read() else {
        return;
    };
    context.set_video_config_nals(payload[1..].to_vec(), codec);
}

fn configured_bitrate() -> (u64, f32) {
    if let Some(context) = &*SERVER_CORE_CONTEXT.read()
        && let Some(params) = context.get_dynamic_encoder_params()
    {
        note_bitrate(params.bitrate_bps as u64, params.framerate);
    }
    let cached = *LAST_BITRATE.lock();
    if cached.0 > 0 {
        return cached;
    }
    let settings = balvr_server_core::settings();
    let mbps = match &settings.video.bitrate.mode {
        balvr_session::BitrateMode::ConstantMbps(mbps) => *mbps as f32,
        balvr_session::BitrateMode::Adaptive {
            max_throughput_mbps,
            min_throughput_mbps,
            ..
        } => match max_throughput_mbps {
            Switch::Enabled(max) => *max as f32,
            Switch::Disabled => match min_throughput_mbps {
                Switch::Enabled(min) => *min as f32,
                Switch::Disabled => 100.0,
            },
        },
    };
    let refresh = LIVE_STREAM.lock().refresh.max(1.0);
    ((mbps * 1_000_000.0) as u64, refresh)
}

fn encode_encoder_params() -> Vec<u8> {
    let (bitrate_bps, framerate) = configured_bitrate();
    let mut out = vec![0u8; 13];
    if bitrate_bps > 0 {
        out[0] = 1;
        out[1..9].copy_from_slice(&bitrate_bps.to_le_bytes());
        out[9..13].copy_from_slice(&framerate.to_le_bytes());
    }
    out
}

fn accept() -> io::Result<File> {
    use windows::{
        Win32::{
            Foundation::{ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE},
            Storage::FileSystem::PIPE_ACCESS_DUPLEX,
            System::Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
                PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
        },
        core::PCWSTR,
    };

    let name: Vec<u16> = openxr_session::PIPE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            4 * 1024 * 1024,
            64 * 1024,
            0,
            None,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let code = unsafe { GetLastError() }.0 as i32;
        return Err(io::Error::from_raw_os_error(code));
    }
    if let Err(error) = unsafe { ConnectNamedPipe(handle, None) }
        && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
    {
        return Err(io::Error::other(error.to_string()));
    }
    Ok(unsafe { File::from_raw_handle(handle.0 as *mut _) })
}
