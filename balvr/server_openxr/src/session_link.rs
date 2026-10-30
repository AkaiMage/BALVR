//! Client side of the driver's headset session. This process encodes the game's eyes
//! and hands the packet to the driver, the same way VDXR hands layers to `ovr_EndFrame`.

use balvr_common::{
    ViewParams,
    openxr_session::{self, SessionSnapshot, VideoFrame},
};
use std::{
    fs::{File, OpenOptions},
    io,
    sync::Mutex,
    time::Duration,
};

static PIPE: Mutex<Option<File>> = Mutex::new(None);

pub fn snapshot() -> Option<SessionSnapshot> {
    rpc(openxr_session::SNAPSHOT, &[])
        .and_then(|payload| openxr_session::decode_snapshot(&payload).ok())
}

pub fn set_active(active: bool) {
    let _ = rpc(openxr_session::SESSION, &[u8::from(active)]);
}

pub fn send_video(
    timestamp_ns: u64,
    is_idr: bool,
    is_frame_complete: bool,
    eye_index: u8,
    views: [ViewParams; 2],
    centers: Option<[[f32; 2]; 2]>,
    nal: &[u8],
) -> bool {
    let payload = openxr_session::encode_video(VideoFrame {
        timestamp_ns,
        is_idr,
        is_frame_complete,
        eye_index,
        views,
        centers,
        nal,
    });
    rpc(openxr_session::VIDEO, &payload).is_some()
}

pub fn send_haptics(hand: u8, duration_ns: u64, frequency: f32, amplitude: f32) {
    let mut payload = Vec::with_capacity(17);
    payload.push(hand);
    payload.extend_from_slice(&duration_ns.to_le_bytes());
    payload.extend_from_slice(&frequency.to_le_bytes());
    payload.extend_from_slice(&amplitude.to_le_bytes());
    let _ = rpc(openxr_session::HAPTICS, &payload);
}

pub fn config_nals(codec: i32, nal: &[u8]) {
    let mut payload = Vec::with_capacity(1 + nal.len());
    payload.push(codec as u8);
    payload.extend_from_slice(nal);
    let _ = rpc(openxr_session::CONFIG_NALS, &payload);
}

pub fn encoder_params() -> Option<(u64, f32)> {
    let payload = rpc(openxr_session::ENCODER_PARAMS, &[])?;
    if payload.len() < 13 || payload[0] == 0 {
        return None;
    }
    let bitrate = u64::from_le_bytes(payload[1..9].try_into().ok()?);
    let framerate = f32::from_le_bytes(payload[9..13].try_into().ok()?);
    Some((bitrate, framerate))
}

fn rpc(tag: u32, payload: &[u8]) -> Option<Vec<u8>> {
    let mut guard = PIPE.lock().unwrap_or_else(|error| error.into_inner());
    if guard.is_none() {
        *guard = connect().ok();
    }
    let Some(file) = guard.as_mut() else {
        return None;
    };
    match exchange(file, tag, payload) {
        Ok(response) => Some(response),
        Err(_) => {
            *guard = None;
            None
        }
    }
}

fn exchange(file: &mut File, tag: u32, payload: &[u8]) -> io::Result<Vec<u8>> {
    openxr_session::write_packet(file, tag, payload)?;
    let (response_tag, response) = openxr_session::read_packet(file)?;
    if response_tag != tag {
        return Err(io::Error::other("session response tag mismatch"));
    }
    Ok(response)
}

fn connect() -> io::Result<File> {
    // SteamVR's driver creates the pipe when it starts. A game can launch first.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .open(openxr_session::PIPE_NAME)
        {
            Ok(file) => return Ok(file),
            Err(error) if std::time::Instant::now() < deadline => {
                let _ = error;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
}
