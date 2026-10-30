//! One headset session, shared the way VDXR shares its OVR session.
//!
//! The OpenVR driver owns the socket for the whole SteamVR lifetime. The OpenXR compositor
//! submits encoded frames into that session and leaves it when the game does. SteamVR keeps
//! acquiring compositor textures either way, so its frame loop is never paused.

use crate::{BalvrFoveatedEncodingParams, Fov, Pose, ViewParams};
use std::io::{self, Read, Write};

pub const PIPE_NAME: &str = r"\\.\pipe\balvr-openxr-session";

pub const SNAPSHOT: u32 = 1;
pub const VIDEO: u32 = 2;
pub const HAPTICS: u32 = 3;
pub const SESSION: u32 = 4;
pub const CONFIG_NALS: u32 = 5;
pub const ENCODER_PARAMS: u32 = 6;

const MAX_PAYLOAD: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct SessionSnapshot {
    pub stamp_ns: u64,
    pub head: Pose,
    pub views: [ViewParams; 2],
    pub left_hand: Pose,
    pub right_hand: Pose,
    pub buttons: Vec<(u64, f32)>,
    pub photon_ns: u64,
    pub eye_w: u32,
    pub eye_h: u32,
    pub refresh_hz: f32,
    pub codec: i32,
    pub bitrate_bps: u64,
    pub framerate: f32,
    pub params_updated: bool,
    pub request_idr: bool,
    pub streaming: bool,
    pub emulated_w: u32,
    pub emulated_h: u32,
    pub h264_profile: i32,
    pub use_10bit: bool,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    /// Client decoder limits for `codec`; 0 when unknown. Level is times ten (61 is 6.1).
    pub decoder_max_level: u32,
    pub decoder_high_tier: bool,
    pub decoder_max_bitrate: u64,
    pub foveated: Option<BalvrFoveatedEncodingParams>,
    /// Eye-tracked foveation centers for `stamp_ns`, already aligned, in left/right eye and X/Y
    /// order. Absent when eye-tracked foveation is off or no gaze was usable for that sample.
    pub foveation_centers: Option<[[f32; 2]; 2]>,
}

#[derive(Clone, Copy)]
pub struct VideoFrame<'a> {
    pub timestamp_ns: u64,
    pub is_idr: bool,
    pub is_frame_complete: bool,
    /// 0 or 1 when each eye is its own encoded picture; 0 for one side-by-side picture.
    pub eye_index: u8,
    pub views: [ViewParams; 2],
    pub centers: Option<[[f32; 2]; 2]>,
    pub nal: &'a [u8],
}

pub fn write_packet(writer: &mut impl Write, tag: u32, payload: &[u8]) -> io::Result<()> {
    writer.write_all(&tag.to_le_bytes())?;
    writer.write_all(&(payload.len() as u32).to_le_bytes())?;
    writer.write_all(payload)?;
    Ok(())
}

pub fn read_packet(reader: &mut impl Read) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; 8];
    reader.read_exact(&mut header)?;
    let tag = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::other("openxr session packet too large"));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok((tag, payload))
}

pub fn encode_snapshot(snapshot: &SessionSnapshot) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + snapshot.buttons.len() * 12);
    push_u64(&mut out, snapshot.stamp_ns);
    push_pose(&mut out, snapshot.head);
    for view in &snapshot.views {
        push_pose(&mut out, view.pose);
        push_fov(&mut out, view.fov);
    }
    push_pose(&mut out, snapshot.left_hand);
    push_pose(&mut out, snapshot.right_hand);
    push_u32(&mut out, snapshot.buttons.len() as u32);
    for (id, value) in &snapshot.buttons {
        push_u64(&mut out, *id);
        push_f32(&mut out, *value);
    }
    push_u64(&mut out, snapshot.photon_ns);
    push_u32(&mut out, snapshot.eye_w);
    push_u32(&mut out, snapshot.eye_h);
    push_f32(&mut out, snapshot.refresh_hz);
    push_i32(&mut out, snapshot.codec);
    push_u64(&mut out, snapshot.bitrate_bps);
    push_f32(&mut out, snapshot.framerate);
    out.push(u8::from(snapshot.params_updated));
    out.push(u8::from(snapshot.request_idr));
    out.push(u8::from(snapshot.streaming));
    push_u32(&mut out, snapshot.emulated_w);
    push_u32(&mut out, snapshot.emulated_h);
    push_i32(&mut out, snapshot.h264_profile);
    out.push(u8::from(snapshot.use_10bit));
    out.push(u8::from(snapshot.enable_hdr));
    push_f32(&mut out, snapshot.encoding_gamma);
    push_u32(&mut out, snapshot.decoder_max_level);
    out.push(u8::from(snapshot.decoder_high_tier));
    push_u64(&mut out, snapshot.decoder_max_bitrate);
    match snapshot.foveated {
        Some(params) => {
            out.push(1);
            push_foveation(&mut out, params);
        }
        None => out.push(0),
    }
    push_centers(&mut out, snapshot.foveation_centers);
    out
}

pub fn decode_snapshot(bytes: &[u8]) -> io::Result<SessionSnapshot> {
    let mut cursor = bytes;
    let stamp_ns = take_u64(&mut cursor)?;
    let head = take_pose(&mut cursor)?;
    let mut views = [ViewParams::DUMMY; 2];
    for view in &mut views {
        view.pose = take_pose(&mut cursor)?;
        view.fov = take_fov(&mut cursor)?;
    }
    let left_hand = take_pose(&mut cursor)?;
    let right_hand = take_pose(&mut cursor)?;
    let button_count = take_u32(&mut cursor)? as usize;
    if button_count > 64 {
        return Err(io::Error::other("too many buttons"));
    }
    let mut buttons = Vec::with_capacity(button_count);
    for _ in 0..button_count {
        buttons.push((take_u64(&mut cursor)?, take_f32(&mut cursor)?));
    }
    Ok(SessionSnapshot {
        stamp_ns,
        head,
        views,
        left_hand,
        right_hand,
        buttons,
        photon_ns: take_u64(&mut cursor)?,
        eye_w: take_u32(&mut cursor)?,
        eye_h: take_u32(&mut cursor)?,
        refresh_hz: take_f32(&mut cursor)?,
        codec: take_i32(&mut cursor)?,
        bitrate_bps: take_u64(&mut cursor)?,
        framerate: take_f32(&mut cursor)?,
        params_updated: take_u8(&mut cursor)? != 0,
        request_idr: take_u8(&mut cursor)? != 0,
        streaming: take_u8(&mut cursor)? != 0,
        emulated_w: take_u32(&mut cursor)?,
        emulated_h: take_u32(&mut cursor)?,
        h264_profile: take_i32(&mut cursor)?,
        use_10bit: take_u8(&mut cursor)? != 0,
        enable_hdr: take_u8(&mut cursor)? != 0,
        encoding_gamma: take_f32(&mut cursor)?,
        decoder_max_level: take_u32(&mut cursor)?,
        decoder_high_tier: take_u8(&mut cursor)? != 0,
        decoder_max_bitrate: take_u64(&mut cursor)?,
        foveated: if take_u8(&mut cursor)? != 0 {
            Some(take_foveation(&mut cursor)?)
        } else {
            None
        },
        foveation_centers: take_centers(&mut cursor)?,
    })
}

pub fn encode_video(frame: VideoFrame<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + frame.nal.len());
    push_u64(&mut out, frame.timestamp_ns);
    out.push(u8::from(frame.is_idr));
    out.push(u8::from(frame.is_frame_complete));
    out.push(frame.eye_index);
    for view in &frame.views {
        push_pose(&mut out, view.pose);
        push_fov(&mut out, view.fov);
    }
    push_centers(&mut out, frame.centers);
    out.extend_from_slice(frame.nal);
    out
}

pub fn decode_video(bytes: &[u8]) -> io::Result<VideoFrame<'_>> {
    let mut cursor = bytes;
    let timestamp_ns = take_u64(&mut cursor)?;
    let is_idr = take_u8(&mut cursor)? != 0;
    let is_frame_complete = take_u8(&mut cursor)? != 0;
    let eye_index = take_u8(&mut cursor)?;
    let mut views = [ViewParams::DUMMY; 2];
    for view in &mut views {
        view.pose = take_pose(&mut cursor)?;
        view.fov = take_fov(&mut cursor)?;
    }
    let centers = take_centers(&mut cursor)?;
    Ok(VideoFrame {
        timestamp_ns,
        is_idr,
        is_frame_complete,
        eye_index,
        views,
        centers,
        nal: cursor,
    })
}

fn push_centers(out: &mut Vec<u8>, centers: Option<[[f32; 2]; 2]>) {
    match centers {
        Some(centers) => {
            out.push(1);
            for eye in centers {
                push_f32(out, eye[0]);
                push_f32(out, eye[1]);
            }
        }
        None => out.push(0),
    }
}

fn take_centers(bytes: &mut &[u8]) -> io::Result<Option<[[f32; 2]; 2]>> {
    if take_u8(bytes)? == 0 {
        return Ok(None);
    }
    Ok(Some([
        [take_f32(bytes)?, take_f32(bytes)?],
        [take_f32(bytes)?, take_f32(bytes)?],
    ]))
}

fn push_foveation(out: &mut Vec<u8>, params: BalvrFoveatedEncodingParams) {
    push_u32(out, params.encoded_view_resolution[0]);
    push_u32(out, params.encoded_view_resolution[1]);
    push_f32(out, params.view_ratio[0]);
    push_f32(out, params.view_ratio[1]);
    push_f32(out, params.center_size[0]);
    push_f32(out, params.center_size[1]);
    for eye in params.center_shifts {
        push_f32(out, eye[0]);
        push_f32(out, eye[1]);
    }
    push_f32(out, params.edge_ratio[0]);
    push_f32(out, params.edge_ratio[1]);
}

fn take_foveation(bytes: &mut &[u8]) -> io::Result<BalvrFoveatedEncodingParams> {
    Ok(BalvrFoveatedEncodingParams {
        encoded_view_resolution: [take_u32(bytes)?, take_u32(bytes)?],
        view_ratio: [take_f32(bytes)?, take_f32(bytes)?],
        center_size: [take_f32(bytes)?, take_f32(bytes)?],
        center_shifts: [
            [take_f32(bytes)?, take_f32(bytes)?],
            [take_f32(bytes)?, take_f32(bytes)?],
        ],
        edge_ratio: [take_f32(bytes)?, take_f32(bytes)?],
    })
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn push_i32(out: &mut Vec<u8>, value: i32) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn push_f32(out: &mut Vec<u8>, value: f32) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn push_pose(out: &mut Vec<u8>, pose: Pose) {
    push_f32(out, pose.position.x);
    push_f32(out, pose.position.y);
    push_f32(out, pose.position.z);
    push_f32(out, pose.orientation.x);
    push_f32(out, pose.orientation.y);
    push_f32(out, pose.orientation.z);
    push_f32(out, pose.orientation.w);
}
fn push_fov(out: &mut Vec<u8>, fov: Fov) {
    push_f32(out, fov.left);
    push_f32(out, fov.right);
    push_f32(out, fov.up);
    push_f32(out, fov.down);
}

fn take_u8(bytes: &mut &[u8]) -> io::Result<u8> {
    let (value, rest) = bytes
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "snapshot"))?;
    *bytes = rest;
    Ok(*value)
}
fn take_exact<'a>(bytes: &mut &'a [u8], len: usize) -> io::Result<&'a [u8]> {
    if bytes.len() < len {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "snapshot"));
    }
    let (head, tail) = bytes.split_at(len);
    *bytes = tail;
    Ok(head)
}
fn take_u32(bytes: &mut &[u8]) -> io::Result<u32> {
    let raw = take_exact(bytes, 4)?;
    Ok(u32::from_le_bytes(raw.try_into().unwrap()))
}
fn take_u64(bytes: &mut &[u8]) -> io::Result<u64> {
    let raw = take_exact(bytes, 8)?;
    Ok(u64::from_le_bytes(raw.try_into().unwrap()))
}
fn take_i32(bytes: &mut &[u8]) -> io::Result<i32> {
    let raw = take_exact(bytes, 4)?;
    Ok(i32::from_le_bytes(raw.try_into().unwrap()))
}
fn take_f32(bytes: &mut &[u8]) -> io::Result<f32> {
    let raw = take_exact(bytes, 4)?;
    Ok(f32::from_le_bytes(raw.try_into().unwrap()))
}
fn take_pose(bytes: &mut &[u8]) -> io::Result<Pose> {
    Ok(Pose {
        position: crate::glam::Vec3::new(take_f32(bytes)?, take_f32(bytes)?, take_f32(bytes)?),
        orientation: crate::glam::Quat::from_xyzw(
            take_f32(bytes)?,
            take_f32(bytes)?,
            take_f32(bytes)?,
            take_f32(bytes)?,
        ),
    })
}
fn take_fov(bytes: &mut &[u8]) -> io::Result<Fov> {
    Ok(Fov {
        left: take_f32(bytes)?,
        right: take_f32(bytes)?,
        up: take_f32(bytes)?,
        down: take_f32(bytes)?,
    })
}
