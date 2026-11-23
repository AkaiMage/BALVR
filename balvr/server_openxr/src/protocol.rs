//! Length-prefixed messages between the OpenXR runtime and the compositor.
//!
//! Frame bytes stay on the GPU. This pipe only carries timing, poses, and shared-texture handles.

use balvr_common::openxr_session;
use std::io::{self, Read, Write};

pub const PIPE_NAME: &str = r"\\.\pipe\balvr-openxr";
/// 8: `snapshot_age_ns` and `latency_ns` on `CONTROLLERS_RESULT` for exact `xrLocateSpace`
/// `time`-based action extrapolation.
pub const PROTOCOL_VERSION: u32 = 8;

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
pub const REQUEST_REFRESH_RATE: u32 = 17;
pub const REQUEST_REFRESH_RATE_ACK: u32 = 18;

#[derive(Clone, Debug)]
pub struct HelloAck {
    pub version: u32,
    pub adapter_luid: u64,
    pub refresh_hz: f32,
    pub eye_w: u32,
    pub eye_h: u32,
    /// The game may get the headset's eye gaze (XR_EXT_eye_gaze_interaction).
    pub eye_gaze: bool,
    pub offered_refresh_rates: Vec<f32>,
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

    pub const INVALID: Self = Self {
        valid: false,
        ..Self::IDENTITY
    };
}

/// Head pose plus velocities and the headset's per-eye poses and tangents. The game renders from
/// these, and the encoded frame is displayed with the same values.
#[derive(Clone, Copy, Debug)]
pub struct EyeViews {
    pub head: PoseMsg,
    pub head_linear_vel: [f32; 3],
    pub head_angular_vel: [f32; 3],
    pub eyes: [PoseMsg; 2],
    pub fov: [[f32; 4]; 2],
    /// Tracking poll time that produced `head`. The submitted frame must use this same value.
    pub stamp_ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedImageHandle {
    pub texture: u64,
    /// Optional shared fence NT handle (`0` for D3D11 keyed-mutex images; non-zero for D3D12).
    pub fence: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct ProjectionLayerMsg {
    pub left_handle: u64,
    pub right_handle: u64,
    pub left_fence_wait: u64,
    pub left_fence_signal: u64,
    pub right_fence_wait: u64,
    pub right_fence_signal: u64,
    pub left_slice: u32,
    pub right_slice: u32,
    pub left_bounds: [f32; 4],
    pub right_bounds: [f32; 4],
    pub layer_flags: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct QuadLayerMsg {
    pub handle: u64,
    pub fence_wait: u64,
    pub fence_signal: u64,
    pub slice: u32,
    pub bounds: [f32; 4],
    /// Quad center and orientation relative to the head (VIEW space).
    pub pose_in_head: PoseMsg,
    /// Width and height in meters.
    pub size: [f32; 2],
    /// 0 = both eyes, 1 = left eye only, 2 = right eye only.
    pub eye_visibility: u8,
    pub layer_flags: u64,
}

#[derive(Clone, Debug)]
pub struct Submit {
    pub time_ns: i64,
    pub pose: PoseMsg,
    pub projections: Vec<ProjectionLayerMsg>,
    pub quads: Vec<QuadLayerMsg>,
}

#[derive(Clone, Debug)]
pub struct ControllersMsg {
    pub left: PoseMsg,
    pub left_linear_vel: [f32; 3],
    pub left_angular_vel: [f32; 3],
    pub right: PoseMsg,
    pub right_linear_vel: [f32; 3],
    pub right_angular_vel: [f32; 3],
    pub left_aim: PoseMsg,
    pub left_aim_linear_vel: [f32; 3],
    pub left_aim_angular_vel: [f32; 3],
    pub right_aim: PoseMsg,
    pub right_aim_linear_vel: [f32; 3],
    pub right_aim_angular_vel: [f32; 3],
    pub left_skeleton: Option<[PoseMsg; 26]>,
    pub right_skeleton: Option<[PoseMsg; 26]>,
    /// The gaze ray in the head's tracking space, -Z along the gaze. Not valid while the eyes
    /// are closed or untracked.
    pub gaze: PoseMsg,
    pub buttons: Vec<(u64, f32)>,
    /// Elapsed nanoseconds since the compositor fetched the snapshot that produced these poses.
    pub snapshot_age_ns: u64,
    /// Motion-to-photon latency (nanoseconds) used as the prediction target of these poses.
    pub latency_ns: u64,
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
const MAX_SWAPCHAIN_HANDLES: usize = 16;
const MAX_COMPOSITION_LAYERS: usize = 16;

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

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.at)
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

    fn vec2(&mut self) -> io::Result<[f32; 2]> {
        Ok([self.f32()?, self.f32()?])
    }

    fn vec3(&mut self) -> io::Result<[f32; 3]> {
        Ok([self.f32()?, self.f32()?, self.f32()?])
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

    fn opt_skeleton(&mut self) -> io::Result<Option<[PoseMsg; 26]>> {
        if self.u8()? == 0 {
            return Ok(None);
        }
        let mut joints = [PoseMsg::INVALID; 26];
        for joint in &mut joints {
            *joint = self.pose()?;
        }
        Ok(Some(joints))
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
fn push_vec2(out: &mut Vec<u8>, v: [f32; 2]) {
    push_f32(out, v[0]);
    push_f32(out, v[1]);
}
fn push_vec3(out: &mut Vec<u8>, v: [f32; 3]) {
    push_f32(out, v[0]);
    push_f32(out, v[1]);
    push_f32(out, v[2]);
}
fn push_fov(out: &mut Vec<u8>, fov: [f32; 4]) {
    for value in fov {
        push_f32(out, value);
    }
}
fn push_opt_skeleton(out: &mut Vec<u8>, skeleton: Option<&[PoseMsg; 26]>) {
    match skeleton {
        Some(joints) => {
            out.push(1);
            for joint in joints {
                push_pose(out, *joint);
            }
        }
        None => out.push(0),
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
    let mut out = Vec::with_capacity(29 + ack.offered_refresh_rates.len() * 4);
    push_u32(&mut out, ack.version);
    push_u64(&mut out, ack.adapter_luid);
    push_f32(&mut out, ack.refresh_hz);
    push_u32(&mut out, ack.eye_w);
    push_u32(&mut out, ack.eye_h);
    out.push(u8::from(ack.eye_gaze));
    push_u32(&mut out, ack.offered_refresh_rates.len() as u32);
    for rate in &ack.offered_refresh_rates {
        push_f32(&mut out, *rate);
    }
    out
}

pub fn decode_hello_ack(payload: &[u8]) -> io::Result<HelloAck> {
    let mut cursor = Cursor::new(payload);
    let version = cursor.u32()?;
    let adapter_luid = cursor.u64()?;
    let refresh_hz = cursor.f32()?;
    let eye_w = cursor.u32()?;
    let eye_h = cursor.u32()?;
    let eye_gaze = cursor.u8()? != 0;
    let rate_count = cursor.u32()? as usize;
    if rate_count > 64 || rate_count > cursor.remaining() / 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid refresh rate count",
        ));
    }
    let mut offered_refresh_rates = Vec::with_capacity(rate_count);
    for _ in 0..rate_count {
        offered_refresh_rates.push(cursor.f32()?);
    }
    Ok(HelloAck {
        version,
        adapter_luid,
        refresh_hz,
        eye_w,
        eye_h,
        eye_gaze,
        offered_refresh_rates,
    })
}

pub fn encode_wait_frame_result_into(result: WaitFrameResult, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(164);
    push_i64(out, result.period_ns);
    push_i64(out, result.latency_ns);
    push_i64(out, result.next_vsync_ns);
    out.push(u8::from(result.should_render));
    push_eye_views(out, &result.views);
}

#[cfg(test)]
pub fn encode_wait_frame_result(result: WaitFrameResult) -> Vec<u8> {
    let mut out = Vec::with_capacity(164);
    encode_wait_frame_result_into(result, &mut out);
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
    push_vec3(out, views.head_linear_vel);
    push_vec3(out, views.head_angular_vel);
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
        head_linear_vel: cursor.vec3()?,
        head_angular_vel: cursor.vec3()?,
        eyes: [cursor.pose()?, cursor.pose()?],
        fov: [cursor.fov()?, cursor.fov()?],
        stamp_ns: cursor.u64()?,
    })
}

pub fn encode_submit_into(submit: &Submit, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(48 + submit.projections.len() * 96 + submit.quads.len() * 96);
    push_i64(out, submit.time_ns);
    push_pose(out, submit.pose);
    push_u32(out, submit.projections.len() as u32);
    for layer in &submit.projections {
        push_u64(out, layer.left_handle);
        push_u64(out, layer.right_handle);
        push_u64(out, layer.left_fence_wait);
        push_u64(out, layer.left_fence_signal);
        push_u64(out, layer.right_fence_wait);
        push_u64(out, layer.right_fence_signal);
        push_u32(out, layer.left_slice);
        push_u32(out, layer.right_slice);
        push_fov(out, layer.left_bounds);
        push_fov(out, layer.right_bounds);
        push_u64(out, layer.layer_flags);
    }
    push_u32(out, submit.quads.len() as u32);
    for quad in &submit.quads {
        push_u64(out, quad.handle);
        push_u64(out, quad.fence_wait);
        push_u64(out, quad.fence_signal);
        push_u32(out, quad.slice);
        push_fov(out, quad.bounds);
        push_pose(out, quad.pose_in_head);
        push_vec2(out, quad.size);
        out.push(quad.eye_visibility);
        push_u64(out, quad.layer_flags);
    }
}

#[cfg(test)]
pub fn encode_submit(submit: &Submit) -> Vec<u8> {
    let mut out = Vec::new();
    encode_submit_into(submit, &mut out);
    out
}

pub fn decode_submit(payload: &[u8]) -> io::Result<Submit> {
    let mut cursor = Cursor::new(payload);
    let time_ns = cursor.i64()?;
    let pose = cursor.pose()?;
    let proj_count = cursor.u32()? as usize;
    if proj_count > MAX_COMPOSITION_LAYERS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many projection layers",
        ));
    }
    let mut projections = Vec::with_capacity(proj_count);
    for _ in 0..proj_count {
        projections.push(ProjectionLayerMsg {
            left_handle: cursor.u64()?,
            right_handle: cursor.u64()?,
            left_fence_wait: cursor.u64()?,
            left_fence_signal: cursor.u64()?,
            right_fence_wait: cursor.u64()?,
            right_fence_signal: cursor.u64()?,
            left_slice: cursor.u32()?,
            right_slice: cursor.u32()?,
            left_bounds: cursor.fov()?,
            right_bounds: cursor.fov()?,
            layer_flags: cursor.u64()?,
        });
    }
    let quad_count = cursor.u32()? as usize;
    if quad_count > MAX_COMPOSITION_LAYERS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many quad layers",
        ));
    }
    let mut quads = Vec::with_capacity(quad_count);
    for _ in 0..quad_count {
        quads.push(QuadLayerMsg {
            handle: cursor.u64()?,
            fence_wait: cursor.u64()?,
            fence_signal: cursor.u64()?,
            slice: cursor.u32()?,
            bounds: cursor.fov()?,
            pose_in_head: cursor.pose()?,
            size: cursor.vec2()?,
            eye_visibility: cursor.u8()?,
            layer_flags: cursor.u64()?,
        });
    }
    Ok(Submit {
        time_ns,
        pose,
        projections,
        quads,
    })
}

pub fn encode_handles(handles: &[SharedImageHandle]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + handles.len() * 16);
    push_u32(&mut out, handles.len() as u32);
    for handle in handles {
        push_u64(&mut out, handle.texture);
        push_u64(&mut out, handle.fence);
    }
    out
}

pub fn decode_handles(payload: &[u8]) -> io::Result<Vec<SharedImageHandle>> {
    let mut cursor = Cursor::new(payload);
    let count = cursor.u32()? as usize;
    if count == 0 || count > MAX_SWAPCHAIN_HANDLES || payload.len() != 4 + count * 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid handle list",
        ));
    }
    let mut handles = Vec::with_capacity(count);
    for _ in 0..count {
        handles.push(SharedImageHandle {
            texture: cursor.u64()?,
            fence: cursor.u64()?,
        });
    }
    Ok(handles)
}

pub fn encode_controllers_into(msg: &ControllersMsg, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(256 + 12 * msg.buttons.len());
    push_pose(out, msg.left);
    push_vec3(out, msg.left_linear_vel);
    push_vec3(out, msg.left_angular_vel);
    push_pose(out, msg.right);
    push_vec3(out, msg.right_linear_vel);
    push_vec3(out, msg.right_angular_vel);
    push_pose(out, msg.left_aim);
    push_vec3(out, msg.left_aim_linear_vel);
    push_vec3(out, msg.left_aim_angular_vel);
    push_pose(out, msg.right_aim);
    push_vec3(out, msg.right_aim_linear_vel);
    push_vec3(out, msg.right_aim_angular_vel);
    push_opt_skeleton(out, msg.left_skeleton.as_ref());
    push_opt_skeleton(out, msg.right_skeleton.as_ref());
    push_pose(out, msg.gaze);
    push_u32(out, msg.buttons.len() as u32);
    for (id, value) in &msg.buttons {
        push_u64(out, *id);
        push_f32(out, *value);
    }
    push_u64(out, msg.snapshot_age_ns);
    push_u64(out, msg.latency_ns);
}

#[cfg(test)]
pub fn encode_controllers(msg: &ControllersMsg) -> Vec<u8> {
    let mut out = Vec::new();
    encode_controllers_into(msg, &mut out);
    out
}

pub fn decode_controllers(payload: &[u8]) -> io::Result<ControllersMsg> {
    let mut cursor = Cursor::new(payload);
    let left = cursor.pose()?;
    let left_linear_vel = cursor.vec3()?;
    let left_angular_vel = cursor.vec3()?;
    let right = cursor.pose()?;
    let right_linear_vel = cursor.vec3()?;
    let right_angular_vel = cursor.vec3()?;
    let left_aim = cursor.pose()?;
    let left_aim_linear_vel = cursor.vec3()?;
    let left_aim_angular_vel = cursor.vec3()?;
    let right_aim = cursor.pose()?;
    let right_aim_linear_vel = cursor.vec3()?;
    let right_aim_angular_vel = cursor.vec3()?;
    let left_skeleton = cursor.opt_skeleton()?;
    let right_skeleton = cursor.opt_skeleton()?;
    let gaze = cursor.pose()?;
    let count = cursor.u32()? as usize;
    if count > cursor.remaining() / 12 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let mut buttons = Vec::with_capacity(count);
    for _ in 0..count {
        buttons.push((cursor.u64()?, cursor.f32()?));
    }
    let snapshot_age_ns = cursor.u64()?;
    let latency_ns = cursor.u64()?;
    Ok(ControllersMsg {
        left,
        left_linear_vel,
        left_angular_vel,
        right,
        right_linear_vel,
        right_angular_vel,
        left_aim,
        left_aim_linear_vel,
        left_aim_angular_vel,
        right_aim,
        right_aim_linear_vel,
        right_aim_angular_vel,
        left_skeleton,
        right_skeleton,
        gaze,
        buttons,
        snapshot_age_ns,
        latency_ns,
    })
}

pub fn encode_haptics_into(msg: &HapticsMsg, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(17);
    out.push(msg.hand);
    push_i64(out, msg.duration_ns);
    push_f32(out, msg.frequency);
    push_f32(out, msg.amplitude);
}

#[cfg(test)]
pub fn encode_haptics(msg: &HapticsMsg) -> Vec<u8> {
    let mut out = Vec::new();
    encode_haptics_into(msg, &mut out);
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
            offered_refresh_rates: vec![72.0, 90.0],
        };
        let decoded = decode_hello_ack(&encode_hello_ack(&ack)).unwrap();
        assert_eq!(decoded.adapter_luid, ack.adapter_luid);
        assert_eq!(decoded.eye_w, 1440);
        assert!(decoded.eye_gaze);
        assert_eq!(decoded.offered_refresh_rates, vec![72.0, 90.0]);
        assert!((decoded.refresh_hz - 90.0).abs() < f32::EPSILON);
    }

    #[test]
    fn controllers_carry_velocities_skeletons_and_gaze() {
        let msg = ControllersMsg {
            left: PoseMsg::IDENTITY,
            left_linear_vel: [1.0, 2.0, 3.0],
            left_angular_vel: [0.1, 0.2, 0.3],
            right: PoseMsg::INVALID,
            right_linear_vel: [0.0; 3],
            right_angular_vel: [0.0; 3],
            left_aim: PoseMsg {
                pz: -0.05,
                ..PoseMsg::IDENTITY
            },
            left_aim_linear_vel: [1.5, 2.5, 3.5],
            left_aim_angular_vel: [0.1, 0.2, 0.3],
            right_aim: PoseMsg::INVALID,
            right_aim_linear_vel: [0.0; 3],
            right_aim_angular_vel: [0.0; 3],
            left_skeleton: Some([PoseMsg::IDENTITY; 26]),
            right_skeleton: None,
            gaze: PoseMsg {
                valid: false,
                pz: -0.5,
                ..PoseMsg::IDENTITY
            },
            buttons: vec![(3, 1.0)],
            snapshot_age_ns: 250_000,
            latency_ns: 38_000_000,
        };
        let decoded = decode_controllers(&encode_controllers(&msg)).unwrap();
        assert!(!decoded.right.valid);
        assert_eq!(decoded.left_linear_vel, [1.0, 2.0, 3.0]);
        assert!(decoded.left_skeleton.is_some());
        assert!(decoded.right_skeleton.is_none());
        assert!(!decoded.gaze.valid);
        assert_eq!(decoded.gaze.pz, -0.5);
        assert_eq!(decoded.buttons, msg.buttons);
        assert_eq!(decoded.snapshot_age_ns, 250_000);
        assert_eq!(decoded.latency_ns, 38_000_000);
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
                head_linear_vel: [0.2, 0.0, -0.1],
                head_angular_vel: [0.0, 0.5, 0.0],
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
        assert_eq!(decoded.views.head_angular_vel, [0.0, 0.5, 0.0]);
        assert_eq!(decoded.views.eyes[1].px, result.views.eyes[1].px);
        assert_eq!(decoded.views.fov, result.views.fov);
    }

    #[test]
    fn submit_roundtrip_with_projections_and_quads() {
        let submit = Submit {
            time_ns: 1234,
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
            projections: vec![ProjectionLayerMsg {
                left_handle: 7,
                right_handle: 8,
                left_fence_wait: 1,
                left_fence_signal: 2,
                right_fence_wait: 3,
                right_fence_signal: 4,
                left_slice: 0,
                right_slice: 1,
                left_bounds: [0.0, 0.0, 1.0, 1.0],
                right_bounds: [0.0, 0.0, 0.5, 1.0],
                layer_flags: 2,
            }],
            quads: vec![QuadLayerMsg {
                handle: 9,
                fence_wait: 5,
                fence_signal: 6,
                slice: 0,
                bounds: [0.0, 0.0, 1.0, 1.0],
                pose_in_head: PoseMsg {
                    pz: -1.5,
                    ..PoseMsg::IDENTITY
                },
                size: [1.2, 0.8],
                eye_visibility: 0,
                layer_flags: 6,
            }],
        };
        let decoded = decode_submit(&encode_submit(&submit)).unwrap();
        assert_eq!(decoded.time_ns, 1234);
        assert_eq!(decoded.pose.py, 2.0);
        assert_eq!(decoded.projections.len(), 1);
        assert_eq!(decoded.projections[0].left_handle, 7);
        assert_eq!(decoded.projections[0].left_fence_wait, 1);
        assert_eq!(decoded.projections[0].right_fence_signal, 4);
        assert_eq!(decoded.projections[0].right_bounds, [0.0, 0.0, 0.5, 1.0]);
        assert_eq!(decoded.quads.len(), 1);
        assert_eq!(decoded.quads[0].fence_wait, 5);
        assert_eq!(decoded.quads[0].fence_signal, 6);
        assert_eq!(decoded.quads[0].size, [1.2, 0.8]);
        assert_eq!(decoded.quads[0].pose_in_head.pz, -1.5);
    }

    #[test]
    fn decode_handles_supports_static_and_triple_swapchains() {
        let single = [SharedImageHandle {
            texture: 42,
            fence: 99,
        }];
        assert_eq!(decode_handles(&encode_handles(&single)).unwrap(), single);
        let triple = [
            SharedImageHandle {
                texture: 1,
                fence: 0,
            },
            SharedImageHandle {
                texture: 2,
                fence: 0,
            },
            SharedImageHandle {
                texture: 3,
                fence: 0,
            },
        ];
        assert_eq!(decode_handles(&encode_handles(&triple)).unwrap(), triple);
        assert!(decode_handles(&encode_handles(&[])).is_err());
    }
}
