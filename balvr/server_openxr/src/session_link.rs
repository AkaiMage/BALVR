//! Client side of the driver's headset session. This process encodes the game's eyes
//! and hands the packet to the driver, the same way VDXR hands layers to `ovr_EndFrame`.
//!
//! Two independent pipe connections keep bulk encoded video/inset writes from stalling
//! tracking snapshots, haptics, and session control messages.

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

enum PipeConnection {
    Disconnected,
    Connected { file: File, sent_active: bool },
}

struct Link {
    conn: PipeConnection,
    response: Vec<u8>,
    desired_active: bool,
}

struct PipeChannel {
    /// Whether this channel owns `SESSION` active state on the driver.
    manages_session: bool,
    pipe: Mutex<Link>,
    /// Held by the one thread that is connecting. Holds the time of the last failed attempt.
    connect: Mutex<Option<Instant>>,
}

impl PipeChannel {
    const fn new(manages_session: bool) -> Self {
        Self {
            manages_session,
            pipe: Mutex::new(Link {
                conn: PipeConnection::Disconnected,
                response: Vec::new(),
                desired_active: false,
            }),
            connect: Mutex::new(None),
        }
    }

    fn lock_pipe(&self) -> MutexGuard<'_, Link> {
        self.pipe.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn request<T>(
        &self,
        tag: openxr_session::PacketTag,
        payload: &[u8],
        decode: impl FnOnce(&[u8]) -> T,
    ) -> Option<T> {
        self.exchange(
            tag,
            |file| openxr_session::write_packet(file, tag, payload),
            decode,
        )
    }

    fn exchange<T>(
        &self,
        tag: openxr_session::PacketTag,
        send: impl FnOnce(&mut File) -> io::Result<()>,
        decode: impl FnOnce(&[u8]) -> T,
    ) -> Option<T> {
        self.with_link(|pipe, response| {
            send(pipe)?;
            if openxr_session::read_packet(pipe, response)? != tag {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "session response tag mismatch",
                ));
            }
            Ok(decode(response))
        })
    }

    fn with_link<T>(&self, f: impl FnOnce(&mut File, &mut Vec<u8>) -> io::Result<T>) -> Option<T> {
        let mut guard = self.lock_pipe();
        if matches!(guard.conn, PipeConnection::Disconnected) {
            drop(guard);
            self.reconnect();
            guard = self.lock_pipe();
        }
        let Link {
            conn,
            response,
            desired_active,
        } = &mut *guard;
        let PipeConnection::Connected { file, sent_active } = conn else {
            return None;
        };
        if self.manages_session && *desired_active != *sent_active {
            let tag = openxr_session::PacketTag::Session;
            let reply = openxr_session::write_packet(file, tag, &[u8::from(*desired_active)])
                .and_then(|()| openxr_session::read_packet(file, response));
            if !matches!(reply, Ok(response_tag) if response_tag == tag)
                || response.as_slice() != [1]
            {
                *conn = PipeConnection::Disconnected;
                return None;
            }
            *sent_active = *desired_active;
        }
        match f(file, response) {
            Ok(value) => Some(value),
            // An oversized packet is refused before anything is written, so the pipe is still good.
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => None,
            Err(_) => {
                *conn = PipeConnection::Disconnected;
                None
            }
        }
    }

    /// Connects without holding `pipe`. No per-frame caller waits for a missing driver pipe, and
    /// one thread at a time tries to open it no more often than `CONNECT_RETRY`.
    fn reconnect(&self) {
        let mut last_failure = match self.connect.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        if last_failure.is_some_and(|failed| failed.elapsed() < CONNECT_RETRY) {
            return;
        }
        if matches!(self.lock_pipe().conn, PipeConnection::Connected { .. }) {
            return;
        }
        match File::options()
            .read(true)
            .write(true)
            .open(openxr_session::PIPE_NAME)
        {
            Ok(file) => {
                let mut link = self.lock_pipe();
                link.conn = PipeConnection::Connected {
                    file,
                    sent_active: false,
                };
                *last_failure = None;
            }
            Err(_) => *last_failure = Some(Instant::now()),
        }
    }
}

/// Control plane: session ownership, tracking snapshots, haptics, and fallback encoder params.
static CONTROL: PipeChannel = PipeChannel::new(true);
/// Data plane: bulk encoded eye NALs, foveal insets, and codec parameter sets.
static VIDEO: PipeChannel = PipeChannel::new(false);

/// A missing driver pipe is not retried sooner than this, so per-frame callers do not each wait
/// out the connect timeout.
const CONNECT_RETRY: Duration = Duration::from_secs(1);

#[allow(dead_code)]
pub fn snapshot() -> Option<SessionSnapshot> {
    CONTROL
        .request(openxr_session::PacketTag::Snapshot, &[], |payload| {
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
    VIDEO
        .exchange(
            openxr_session::PacketTag::Video,
            |file| openxr_session::write_video(file, frame),
            |response| response == [1],
        )
        .unwrap_or(false)
}

pub fn send_inset(inset: InsetFrame<'_>) -> bool {
    VIDEO
        .exchange(
            openxr_session::PacketTag::Inset,
            |file| openxr_session::write_inset(file, inset),
            |response| response == [1],
        )
        .unwrap_or(false)
}

pub fn config_nals(codec: i32, nal: &[u8]) {
    let _ = VIDEO.exchange(
        openxr_session::PacketTag::ConfigNals,
        |file| openxr_session::write_config_nals(file, codec as u8, nal),
        |_| (),
    );
}

pub fn encoder_params() -> Option<(u64, f32)> {
    CONTROL
        .request(openxr_session::PacketTag::EncoderParams, &[], |payload| {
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
pub fn rpc(tag: openxr_session::PacketTag, payload: &[u8]) {
    let _ = CONTROL.request(tag, payload, |_| ());
}

#[allow(dead_code)]
pub fn set_active(active: bool) {
    CONTROL.lock_pipe().desired_active = active;
    let _ = CONTROL.with_link(|_, _| Ok(()));
}
