//! Length-prefixed messages between the OpenXR runtime and the compositor.
//!
//! Frame bytes stay on the GPU. This pipe only carries timing, poses, and shared-texture handles.

use balvr_common::openxr_session;
use std::io::{self, Read, Write};

pub const PIPE_NAME: &str = r"\\.\pipe\balvr-openxr";
/// 4: headset VSync phase (`next_vsync_ns`) in the wait-frame reply.
pub const PROTOCOL_VERSION: u32 = 4;

pub const HELLO: u32 = 1;
pub const HELLO_ACK: u32 = 2;
pub const WAIT_FRAME: u32 = 3;
pub const WAIT_FRAME_RESULT: u32 = 4;
pub const SUBMIT: u32 = 7;
pub const SUBMIT_ACK: u32 = 8;
pub const SHUTDOWN: u32 = 9;
pub const CONTROLLERS: u32 = 10;
pub const CONTROLLERS_RESULT: u32 = 11;
pub const HAPTICS: u32 = 12;
pub const HAPTICS_ACK: u32 = 13;
/// Texture handles in the client process; the compositor duplicates them before replying.
pub const IMAGES_SHARED: u32 = 14;
/// The compositor drops the textures and duplicate handles. No reply.
pub const IMAGES_RELEASED: u32 = 15;
pub const IMAGES_SHARED_ACK: u32 = 16;

#[derive(Clone, Debug)]
pub struct HelloAck {
    pub version: u32,
    pub adapter_luid: u64,
    pub refresh_hz: f32,
    pub eye_w: u32,
    pub eye_h: u32,
    /// The game may get the headset's eye gaze (XR_EXT_eye_gaze_interaction).
    pub eye_gaze: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct WaitFrameResult {
    pub period_ns: i64,
    pub latency_ns: i64,
    /// Nanoseconds from reply time until the headset's next estimated VSync; 0 when unknown.
    pub next_vsync_ns: i64,
    pub should_render: bool,
    pub views: EyeViews,
}

#[derive(Clone, Copy, Debug)]
pub struct PoseMsg {
    pub valid: bool,
    pub px: f32,
    pub py: f32,
    pub pz: f32,
    pub qx: f32,
    pub qy: f32,
    pub qz: f32,
    pub qw: f32,
}

impl PoseMsg {
    pub const IDENTITY: Self = Self {
        valid: true,
        px: 0.0,
        py: 0.0,
        pz: 0.0,
        qx: 0.0,
        qy: 0.0,
        qz: 0.0,
        qw: 1.0,
    };
}

/// Head pose plus the headset's per-eye poses and tangents. The game renders from these,
/// and the encoded frame is displayed with the same values.
#[derive(Clone, Copy, Debug)]
pub struct EyeViews {
    pub head: PoseMsg,
    pub eyes: [PoseMsg; 2],
    pub fov: [[f32; 4]; 2],
    /// Tracking poll time that produced `head`. The submitted frame must use this same value.
    pub stamp_ns: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Submit {
    pub time_ns: i64,
    pub left_handle: u64,
    pub right_handle: u64,
    pub left_slice: u32,
    pub right_slice: u32,
    pub left_bounds: [f32; 4],
    pub right_bounds: [f32; 4],
    pub pose: PoseMsg,
}

#[derive(Clone, Debug)]
pub struct ControllersMsg {
    pub left: PoseMsg,
    pub right: PoseMsg,
    /// The gaze ray in the head's tracking space, -Z along the gaze. Not valid while the eyes
    /// are closed or untracked.
    pub gaze: PoseMsg,
    pub buttons: Vec<(u64, f32)>,
}

#[derive(Clone, Copy, Debug)]
pub struct HapticsMsg {
    pub hand: u8,
    pub duration_ns: i64,
    pub frequency: f32,
    pub amplitude: f32,
}

/// Poses, timing, and handles only, so packets stay small.
const MAX_PAYLOAD: usize = 1024 * 1024;

pub fn write_packet(writer: &mut impl Write, tag: u32, payload: &[u8]) -> io::Result<()> {
    openxr_session::write_framed(writer, tag, payload, MAX_PAYLOAD)
}

pub fn read_packet(reader: &mut impl Read, payload: &mut Vec<u8>) -> io::Result<u32> {
    openxr_session::read_framed(reader, payload, MAX_PAYLOAD)
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "short ipc payload"))?;
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn i64(&mut self) -> io::Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn fov(&mut self) -> io::Result<[f32; 4]> {
        Ok([self.f32()?, self.f32()?, self.f32()?, self.f32()?])
    }

    fn pose(&mut self) -> io::Result<PoseMsg> {
        Ok(PoseMsg {
            valid: self.u8()? != 0,
            px: self.f32()?,
            py: self.f32()?,
            pz: self.f32()?,
            qx: self.f32()?,
            qy: self.f32()?,
            qz: self.f32()?,
            qw: self.f32()?,
        })
    }
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn push_i64(out: &mut Vec<u8>, value: i64) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn push_f32(out: &mut Vec<u8>, value: f32) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn push_fov(out: &mut Vec<u8>, fov: [f32; 4]) {
    for value in fov {
        push_f32(out, value);
    }
}

pub fn encode_hello() -> Vec<u8> {
    let mut out = Vec::new();
    push_u32(&mut out, PROTOCOL_VERSION);
    out
}

pub fn decode_hello(payload: &[u8]) -> io::Result<u32> {
    Cursor::new(payload).u32()
}

pub fn encode_hello_ack(ack: &HelloAck) -> Vec<u8> {
    let mut out = Vec::with_capacity(25);
    push_u32(&mut out, ack.version);
    push_u64(&mut out, ack.adapter_luid);
    push_f32(&mut out, ack.refresh_hz);
    push_u32(&mut out, ack.eye_w);
    push_u32(&mut out, ack.eye_h);
    out.push(u8::from(ack.eye_gaze));
    out
}

pub fn decode_hello_ack(payload: &[u8]) -> io::Result<HelloAck> {
    let mut cursor = Cursor::new(payload);
    Ok(HelloAck {
        version: cursor.u32()?,
        adapter_luid: cursor.u64()?,
        refresh_hz: cursor.f32()?,
        eye_w: cursor.u32()?,
        eye_h: cursor.u32()?,
        eye_gaze: cursor.u8()? != 0,
    })
}

pub fn encode_wait_frame_result(result: WaitFrameResult) -> Vec<u8> {
    let mut out = Vec::with_capacity(140);
    push_i64(&mut out, result.period_ns);
    push_i64(&mut out, result.latency_ns);
    push_i64(&mut out, result.next_vsync_ns);
    out.push(u8::from(result.should_render));
    push_eye_views(&mut out, &result.views);
    out
}

pub fn decode_wait_frame_result(payload: &[u8]) -> io::Result<WaitFrameResult> {
    let mut cursor = Cursor::new(payload);
    Ok(WaitFrameResult {
        period_ns: cursor.i64()?,
        latency_ns: cursor.i64()?,
        next_vsync_ns: cursor.i64()?,
        should_render: cursor.u8()? != 0,
        views: decode_eye_views(&mut cursor)?,
    })
}

fn push_pose(out: &mut Vec<u8>, pose: PoseMsg) {
    out.push(u8::from(pose.valid));
    push_f32(out, pose.px);
    push_f32(out, pose.py);
    push_f32(out, pose.pz);
    push_f32(out, pose.qx);
    push_f32(out, pose.qy);
    push_f32(out, pose.qz);
    push_f32(out, pose.qw);
}

fn push_eye_views(out: &mut Vec<u8>, views: &EyeViews) {
    push_pose(out, views.head);
    push_pose(out, views.eyes[0]);
    push_pose(out, views.eyes[1]);
    for eye in views.fov {
        push_fov(out, eye);
    }
    push_u64(out, views.stamp_ns);
}

fn decode_eye_views(cursor: &mut Cursor<'_>) -> io::Result<EyeViews> {
    Ok(EyeViews {
        head: cursor.pose()?,
        eyes: [cursor.pose()?, cursor.pose()?],
        fov: [cursor.fov()?, cursor.fov()?],
        stamp_ns: cursor.u64()?,
    })
}

pub fn encode_submit(submit: &Submit) -> Vec<u8> {
    let mut out = Vec::new();
    push_i64(&mut out, submit.time_ns);
    push_u64(&mut out, submit.left_handle);
    push_u64(&mut out, submit.right_handle);
    push_u32(&mut out, submit.left_slice);
    push_u32(&mut out, submit.right_slice);
    push_fov(&mut out, submit.left_bounds);
    push_fov(&mut out, submit.right_bounds);
    push_pose(&mut out, submit.pose);
    out
}

pub fn decode_submit(payload: &[u8]) -> io::Result<Submit> {
    let mut cursor = Cursor::new(payload);
    Ok(Submit {
        time_ns: cursor.i64()?,
        left_handle: cursor.u64()?,
        right_handle: cursor.u64()?,
        left_slice: cursor.u32()?,
        right_slice: cursor.u32()?,
        left_bounds: cursor.fov()?,
        right_bounds: cursor.fov()?,
        pose: cursor.pose()?,
    })
}

pub fn encode_handles(handles: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + handles.len() * 8);
    push_u32(&mut out, handles.len() as u32);
    for handle in handles {
        push_u64(&mut out, *handle);
    }
    out
}

pub fn decode_handles(payload: &[u8]) -> io::Result<[u64; 3]> {
    let mut cursor = Cursor::new(payload);
    let count = cursor.u32()? as usize;
    if count != 3 || payload.len() != 4 + count * 8 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "short ipc payload",
        ));
    }
    Ok([cursor.u64()?, cursor.u64()?, cursor.u64()?])
}

pub fn encode_controllers(msg: &ControllersMsg) -> Vec<u8> {
    let mut out = Vec::with_capacity(91 + 12 * msg.buttons.len());
    push_pose(&mut out, msg.left);
    push_pose(&mut out, msg.right);
    push_pose(&mut out, msg.gaze);
    push_u32(&mut out, msg.buttons.len() as u32);
    for (id, value) in &msg.buttons {
        push_u64(&mut out, *id);
        push_f32(&mut out, *value);
    }
    out
}

pub fn decode_controllers(payload: &[u8]) -> io::Result<ControllersMsg> {
    let mut cursor = Cursor::new(payload);
    let left = cursor.pose()?;
    let right = cursor.pose()?;
    let gaze = cursor.pose()?;
    let count = cursor.u32()? as usize;
    if count > payload.len().saturating_sub(cursor.at) / 12 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let mut buttons = Vec::with_capacity(count);
    for _ in 0..count {
        buttons.push((cursor.u64()?, cursor.f32()?));
    }
    Ok(ControllersMsg {
        left,
        right,
        gaze,
        buttons,
    })
}

pub fn encode_haptics(msg: &HapticsMsg) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(msg.hand);
    push_i64(&mut out, msg.duration_ns);
    push_f32(&mut out, msg.frequency);
    push_f32(&mut out, msg.amplitude);
    out
}

pub fn decode_haptics(payload: &[u8]) -> io::Result<HapticsMsg> {
    let mut cursor = Cursor::new(payload);
    Ok(HapticsMsg {
        hand: cursor.u8()?,
        duration_ns: cursor.i64()?,
        frequency: cursor.f32()?,
        amplitude: cursor.f32()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_ack_roundtrip() {
        let ack = HelloAck {
            version: PROTOCOL_VERSION,
            adapter_luid: 0x1122_3344_5566_7788,
            refresh_hz: 90.0,
            eye_w: 1440,
            eye_h: 1584,
            eye_gaze: true,
        };
        let decoded = decode_hello_ack(&encode_hello_ack(&ack)).unwrap();
        assert_eq!(decoded.adapter_luid, ack.adapter_luid);
        assert_eq!(decoded.eye_w, 1440);
        assert!(decoded.eye_gaze);
        assert!((decoded.refresh_hz - 90.0).abs() < f32::EPSILON);
    }

    #[test]
    fn controllers_carry_the_gaze_before_the_buttons() {
        let msg = ControllersMsg {
            left: PoseMsg::IDENTITY,
            right: PoseMsg::IDENTITY,
            gaze: PoseMsg {
                valid: false,
                pz: -0.5,
                ..PoseMsg::IDENTITY
            },
            buttons: vec![(3, 1.0)],
        };
        let decoded = decode_controllers(&encode_controllers(&msg)).unwrap();
        assert!(!decoded.gaze.valid);
        assert_eq!(decoded.gaze.pz, -0.5);
        assert_eq!(decoded.buttons, msg.buttons);
    }

    #[test]
    fn frame_reply_keeps_the_tracking_stamp() {
        let result = WaitFrameResult {
            period_ns: 11_111_111,
            latency_ns: 22_000_000,
            next_vsync_ns: 5_555_555,
            should_render: true,
            views: EyeViews {
                head: PoseMsg::IDENTITY,
                eyes: [
                    PoseMsg {
                        px: -0.032,
                        ..PoseMsg::IDENTITY
                    },
                    PoseMsg {
                        px: 0.032,
                        ..PoseMsg::IDENTITY
                    },
                ],
                fov: [[-0.9, 0.9, 0.95, -0.95]; 2],
                stamp_ns: 123,
            },
        };
        let decoded = decode_wait_frame_result(&encode_wait_frame_result(result)).unwrap();
        assert_eq!(decoded.period_ns, result.period_ns);
        assert_eq!(decoded.latency_ns, result.latency_ns);
        assert_eq!(decoded.next_vsync_ns, result.next_vsync_ns);
        assert!(decoded.should_render);
        assert_eq!(decoded.views.stamp_ns, result.views.stamp_ns);
        assert_eq!(decoded.views.eyes[1].px, result.views.eyes[1].px);
        assert_eq!(decoded.views.fov, result.views.fov);
    }

    #[test]
    fn submit_roundtrip() {
        let submit = Submit {
            time_ns: 1234,
            left_handle: 7,
            right_handle: 8,
            left_slice: 0,
            right_slice: 1,
            left_bounds: [0.0, 0.0, 1.0, 1.0],
            right_bounds: [0.0, 0.0, 0.5, 1.0],
            pose: PoseMsg {
                valid: true,
                px: 1.0,
                py: 2.0,
                pz: 3.0,
                qx: 0.0,
                qy: 0.0,
                qz: 0.0,
                qw: 1.0,
            },
        };
        let decoded = decode_submit(&encode_submit(&submit)).unwrap();
        assert_eq!(decoded.time_ns, 1234);
        assert_eq!(decoded.left_handle, 7);
        assert_eq!(decoded.right_bounds, [0.0, 0.0, 0.5, 1.0]);
        assert_eq!(decoded.pose.py, 2.0);
    }
}
