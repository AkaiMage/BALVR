//! Client side of the driver's headset session. This process encodes the game's eyes
//! and hands the packet to the driver, the same way VDXR hands layers to `ovr_EndFrame`.

use balvr_common::{
    ViewParams,
    openxr_session::{self, InsetFrame, SessionSnapshot, VideoFrame},
};
use std::{
    fs::File,
    io,
    sync::{Mutex, MutexGuard, TryLockError},
    time::{Duration, Instant},
};

struct Link {
    file: Option<File>,
    response: Vec<u8>,
    desired_active: bool,
    sent_active: bool,
}

static PIPE: Mutex<Link> = Mutex::new(Link {
    file: None,
    response: Vec::new(),
    desired_active: false,
    sent_active: false,
});
/// Held by the one thread that is connecting. Holds the time of the last failed attempt.
static CONNECT: Mutex<Option<Instant>> = Mutex::new(None);
/// A missing driver pipe is not retried sooner than this, so per-frame callers do not each wait
/// out the connect timeout.
const CONNECT_RETRY: Duration = Duration::from_secs(1);

#[allow(dead_code)]
pub fn snapshot() -> Option<SessionSnapshot> {
    request(openxr_session::SNAPSHOT, &[], |payload| {
        openxr_session::decode_snapshot(payload).ok()
    })
    .flatten()
}

pub fn send_video(
    timestamp_ns: u64,
    present_offset_ns: u64,
    composed_offset_ns: u64,
    is_idr: bool,
    is_frame_complete: bool,
    eye_index: u8,
    views: [ViewParams; 2],
    centers: Option<[[f32; 2]; 2]>,
    nal: &[u8],
) -> bool {
    let frame = VideoFrame {
        timestamp_ns,
        present_offset_ns,
        composed_offset_ns,
        is_idr,
        is_frame_complete,
        eye_index,
        views,
        centers,
        nal,
    };
    exchange(
        openxr_session::VIDEO,
        |file| openxr_session::write_video(file, frame),
        |response| response == [1],
    )
    .unwrap_or(false)
}

pub fn send_inset(inset: InsetFrame<'_>) -> bool {
    exchange(
        openxr_session::INSET,
        |file| openxr_session::write_inset(file, inset),
        |response| response == [1],
    )
    .unwrap_or(false)
}

pub fn config_nals(codec: i32, nal: &[u8]) {
    let _ = exchange(
        openxr_session::CONFIG_NALS,
        |file| openxr_session::write_config_nals(file, codec as u8, nal),
        |_| (),
    );
}

pub fn encoder_params() -> Option<(u64, f32)> {
    request(openxr_session::ENCODER_PARAMS, &[], |payload| {
        if payload.len() != 13 || payload[0] == 0 {
            return None;
        }
        let bitrate = u64::from_le_bytes(payload[1..9].try_into().ok()?);
        let framerate = f32::from_le_bytes(payload[9..13].try_into().ok()?);
        Some((bitrate, framerate))
    })
    .flatten()
}

#[allow(dead_code)]
pub fn rpc(tag: u32, payload: &[u8]) {
    let _ = request(tag, payload, |_| ());
}

#[allow(dead_code)]
pub fn set_active(active: bool) {
    lock_pipe().desired_active = active;
    let _ = with_link(|_, _| Ok(()));
}

fn request<T>(tag: u32, payload: &[u8], decode: impl FnOnce(&[u8]) -> T) -> Option<T> {
    exchange(
        tag,
        |file| openxr_session::write_packet(file, tag, payload),
        decode,
    )
}

fn exchange<T>(
    tag: u32,
    send: impl FnOnce(&mut File) -> io::Result<()>,
    decode: impl FnOnce(&[u8]) -> T,
) -> Option<T> {
    with_link(|pipe, response| {
        send(pipe)?;
        if openxr_session::read_framed(pipe, response, openxr_session::MAX_PAYLOAD)? != tag {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "session response tag mismatch",
            ));
        }
        Ok(decode(response))
    })
}

fn with_link<T>(f: impl FnOnce(&mut File, &mut Vec<u8>) -> io::Result<T>) -> Option<T> {
    let mut guard = lock_pipe();
    if guard.file.is_none() {
        drop(guard);
        reconnect();
        guard = lock_pipe();
    }
    let Link {
        file,
        response,
        desired_active,
        sent_active,
    } = &mut *guard;
    let pipe = file.as_mut()?;
    if desired_active != sent_active {
        let tag = openxr_session::SESSION;
        let reply =
            openxr_session::write_packet(pipe, tag, &[u8::from(*desired_active)]).and_then(|()| {
                openxr_session::read_framed(pipe, response, openxr_session::MAX_PAYLOAD)
            });
        if !matches!(reply, Ok(response_tag) if response_tag == tag) || response.as_slice() != [1] {
            *file = None;
            return None;
        }
        *sent_active = *desired_active;
    }
    match f(pipe, response) {
        Ok(value) => Some(value),
        // An oversized packet is refused before anything is written, so the pipe is still good.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => None,
        Err(_) => {
            *file = None;
            None
        }
    }
}

fn lock_pipe() -> MutexGuard<'static, Link> {
    PIPE.lock().unwrap_or_else(|error| error.into_inner())
}

/// Connects without holding `PIPE`. No per-frame caller waits for a missing driver pipe, and
/// one thread at a time tries to open it no more often than `CONNECT_RETRY`.
fn reconnect() {
    let mut last_failure = match CONNECT.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };
    if last_failure.is_some_and(|failed| failed.elapsed() < CONNECT_RETRY) {
        return;
    }
    if lock_pipe().file.is_some() {
        return;
    }
    match File::options()
        .read(true)
        .write(true)
        .open(openxr_session::PIPE_NAME)
    {
        Ok(file) => {
            let mut link = lock_pipe();
            link.file = Some(file);
            link.sent_active = false;
            *last_failure = None;
        }
        Err(_) => *last_failure = Some(Instant::now()),
    }
}
