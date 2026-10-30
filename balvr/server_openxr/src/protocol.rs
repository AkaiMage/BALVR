//! Length-prefixed messages between the OpenXR runtime and the compositor.
//!
//! Frame bytes stay on the GPU. This pipe only carries timing, poses, and shared-texture handles.

use std::io::{self, Read, Write};

pub const PIPE_NAME: &str = r"\\.\pipe\balvr-openxr";
pub const PROTOCOL_VERSION: u32 = 1;

pub const HELLO: u32 = 1;
pub const HELLO_ACK: u32 = 2;
pub const WAIT_FRAME: u32 = 3;
pub const WAIT_FRAME_RESULT: u32 = 4;
pub const LOCATE_HEAD: u32 = 5;
pub const POSE: u32 = 6;
pub const SUBMIT: u32 = 7;
pub const SUBMIT_ACK: u32 = 8;
pub const SHUTDOWN: u32 = 9;
pub const CONTROLLERS: u32 = 10;
pub const CONTROLLERS_RESULT: u32 = 11;
pub const HAPTICS: u32 = 12;
pub const HAPTICS_ACK: u32 = 13;

#[derive(Clone, Debug)]
pub struct HelloAck {
    pub version: u32,
    pub pid: u32,
    pub adapter_luid: u64,
    pub refresh_hz: f32,
    pub eye_w: u32,
    pub eye_h: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct WaitFrameResult {
    pub period_ns: i64,
    pub latency_ns: i64,
    pub should_render: bool,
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
    pub left_fov: [f32; 4],
    pub right_fov: [f32; 4],
    pub left_bounds: [f32; 4],
    pub right_bounds: [f32; 4],
    pub pose: PoseMsg,
}

#[derive(Clone, Debug)]
pub struct ControllersMsg {
    pub left: PoseMsg,
    pub right: PoseMsg,
    pub buttons: Vec<(u64, f32)>,
}

#[derive(Clone, Copy, Debug)]
pub struct HapticsMsg {
    pub hand: u8,
    pub duration_ns: i64,
    pub frequency: f32,
    pub amplitude: f32,
}

pub fn write_packet(writer: &mut impl Write, tag: u32, payload: &[u8]) -> io::Result<()> {
    writer.write_all(&tag.to_le_bytes())?;
    writer.write_all(&(payload.len() as u32).to_le_bytes())?;
    writer.write_all(payload)?;
    // `File::flush` calls FlushFileBuffers. On a named pipe that returns
    // ERROR_INVALID_FUNCTION immediately, or it waits until the other end reads
    // and deadlocks the hello handshake. WriteFile has already queued the bytes.
    Ok(())
}

pub fn read_packet(reader: &mut impl Read) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; 8];
    reader.read_exact(&mut header)?;
    let tag = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    if len > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "openxr ipc packet too large",
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload)?;
    }
    Ok((tag, payload))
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
    let mut out = Vec::new();
    push_u32(&mut out, ack.version);
    push_u32(&mut out, ack.pid);
    push_u64(&mut out, ack.adapter_luid);
    push_f32(&mut out, ack.refresh_hz);
    push_u32(&mut out, ack.eye_w);
    push_u32(&mut out, ack.eye_h);
    out
}

pub fn decode_hello_ack(payload: &[u8]) -> io::Result<HelloAck> {
    let mut cursor = Cursor::new(payload);
    Ok(HelloAck {
        version: cursor.u32()?,
        pid: cursor.u32()?,
        adapter_luid: cursor.u64()?,
        refresh_hz: cursor.f32()?,
        eye_w: cursor.u32()?,
        eye_h: cursor.u32()?,
    })
}

pub fn encode_wait_frame_result(result: WaitFrameResult) -> Vec<u8> {
    let mut out = Vec::new();
    push_i64(&mut out, result.period_ns);
    push_i64(&mut out, result.latency_ns);
    out.push(u8::from(result.should_render));
    out
}

pub fn decode_wait_frame_result(payload: &[u8]) -> io::Result<WaitFrameResult> {
    let mut cursor = Cursor::new(payload);
    Ok(WaitFrameResult {
        period_ns: cursor.i64()?,
        latency_ns: cursor.i64()?,
        should_render: cursor.u8()? != 0,
    })
}

pub fn encode_pose(pose: PoseMsg) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(u8::from(pose.valid));
    push_f32(&mut out, pose.px);
    push_f32(&mut out, pose.py);
    push_f32(&mut out, pose.pz);
    push_f32(&mut out, pose.qx);
    push_f32(&mut out, pose.qy);
    push_f32(&mut out, pose.qz);
    push_f32(&mut out, pose.qw);
    out
}

pub fn decode_pose(payload: &[u8]) -> io::Result<PoseMsg> {
    let mut cursor = Cursor::new(payload);
    decode_pose_cursor(&mut cursor)
}

fn decode_pose_cursor(cursor: &mut Cursor<'_>) -> io::Result<PoseMsg> {
    Ok(PoseMsg {
        valid: cursor.u8()? != 0,
        px: cursor.f32()?,
        py: cursor.f32()?,
        pz: cursor.f32()?,
        qx: cursor.f32()?,
        qy: cursor.f32()?,
        qz: cursor.f32()?,
        qw: cursor.f32()?,
    })
}

pub fn encode_eye_views(views: &EyeViews) -> Vec<u8> {
    let mut out = encode_pose(views.head);
    out.extend_from_slice(&encode_pose(views.eyes[0]));
    out.extend_from_slice(&encode_pose(views.eyes[1]));
    for eye in views.fov {
        push_fov(&mut out, eye);
    }
    push_u64(&mut out, views.stamp_ns);
    out
}

pub fn decode_eye_views(payload: &[u8]) -> io::Result<EyeViews> {
    let mut cursor = Cursor::new(payload);
    let head = decode_pose_cursor(&mut cursor)?;
    let left = decode_pose_cursor(&mut cursor)?;
    let right = decode_pose_cursor(&mut cursor)?;
    Ok(EyeViews {
        head,
        eyes: [left, right],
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
    push_fov(&mut out, submit.left_fov);
    push_fov(&mut out, submit.right_fov);
    push_fov(&mut out, submit.left_bounds);
    push_fov(&mut out, submit.right_bounds);
    out.extend_from_slice(&encode_pose(submit.pose));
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
        left_fov: cursor.fov()?,
        right_fov: cursor.fov()?,
        left_bounds: cursor.fov()?,
        right_bounds: cursor.fov()?,
        pose: cursor.pose()?,
    })
}

pub fn encode_controllers(msg: &ControllersMsg) -> Vec<u8> {
    let mut out = encode_pose(msg.left);
    out.extend_from_slice(&encode_pose(msg.right));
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
    let count = cursor.u32()? as usize;
    let mut buttons = Vec::with_capacity(count);
    for _ in 0..count {
        buttons.push((cursor.u64()?, cursor.f32()?));
    }
    Ok(ControllersMsg {
        left,
        right,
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
            pid: 42,
            adapter_luid: 0x1122_3344_5566_7788,
            refresh_hz: 90.0,
            eye_w: 1440,
            eye_h: 1584,
        };
        let decoded = decode_hello_ack(&encode_hello_ack(&ack)).unwrap();
        assert_eq!(decoded.pid, 42);
        assert_eq!(decoded.adapter_luid, ack.adapter_luid);
        assert_eq!(decoded.eye_w, 1440);
        assert!((decoded.refresh_hz - 90.0).abs() < f32::EPSILON);
    }

    #[test]
    fn submit_roundtrip() {
        let submit = Submit {
            time_ns: 1234,
            left_handle: 7,
            right_handle: 8,
            left_slice: 0,
            right_slice: 1,
            left_fov: [-0.9, 0.8, 0.9, -0.95],
            right_fov: [-0.8, 0.9, 0.9, -0.95],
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
