//! One headset session, shared the way VDXR shares its OVR session.
//!
//! The OpenVR driver owns the socket for the whole SteamVR lifetime. The OpenXR compositor
//! submits encoded frames into that session and leaves it when the game does. SteamVR keeps
//! acquiring compositor textures either way, so its frame loop is never paused.

use crate::{BalvrFoveatedEncodingParams, DeviceMotion, Fov, Pose, ViewParams};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

/// An opaque stationary VR overlay panel quad (in client STAGE space over the wire, or
/// recentered tracking space inside `SessionSnapshot`), already inset for ATW safety so the PC
/// pre-encode pass can solid-black-fill pixels behind it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct VrOcclusionQuad {
    pub position: [f32; 3],
    pub orientation: [f32; 4],
    pub size: [f32; 2],
}

/// An overflow VR overlay panel composited directly on the PC GPU in `VkFrameRenderer` before
/// encoding (recentered tracking space + Win32 D3D11 KMT shared texture handle).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct VrPcOverlayQuad {
    pub position: [f32; 3],
    pub orientation: [f32; 4],
    pub size: [f32; 2],
    pub uv: [[f32; 4]; 2],
    pub opacity: f32,
    pub curve: f32,
    pub shared_handle: u64,
    pub width: u32,
    pub height: u32,
    pub dxgi_format: u32,
}

pub const PIPE_NAME: &str = r"\\.\pipe\balvr-openxr-session";

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketTag {
    Snapshot = 1,
    Video = 2,
    Haptics = 3,
    Session = 4,
    ConfigNals = 5,
    EncoderParams = 6,
    Inset = 7,
    RefreshRate = 8,
}

impl PacketTag {
    pub fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::Snapshot),
            2 => Some(Self::Video),
            3 => Some(Self::Haptics),
            4 => Some(Self::Session),
            5 => Some(Self::ConfigNals),
            6 => Some(Self::EncoderParams),
            7 => Some(Self::Inset),
            8 => Some(Self::RefreshRate),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoderLimitsSnapshot {
    /// Codec level times ten (61 is 6.1).
    pub max_level: u32,
    pub high_tier: bool,
    pub max_bitrate: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FovealInsetSnapshot {
    /// Side of each eye's foveal 4:4:4 inset square in encoded pixels (`> 0`).
    pub size: u32,
    /// Target bitrate for the inset: Adaptive bitrate's share for it, or its setting.
    pub bitrate_bps: u64,
}

pub const MAX_PAYLOAD: usize = 8 * 1024 * 1024;
const HEADER_LEN: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorCorrectionSnapshot {
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub sharpening: f32,
    pub red: f32,
    pub green: f32,
    pub blue: f32,
}

#[derive(Clone)]
pub struct SessionSnapshot {
    pub stamp_ns: u64,
    pub head: Pose,
    pub head_linear_velocity: [f32; 3],
    pub head_angular_velocity: [f32; 3],
    pub views: [ViewParams; 2],
    pub left_hand: Option<DeviceMotion>,
    pub right_hand: Option<DeviceMotion>,
    pub left_hand_aim: Option<DeviceMotion>,
    pub right_hand_aim: Option<DeviceMotion>,
    pub left_hand_skeleton: Option<[Pose; 26]>,
    pub right_hand_skeleton: Option<[Pose; 26]>,
    pub buttons: Vec<(u64, f32)>,
    pub photon_ns: u64,
    pub eye_w: u32,
    pub eye_h: u32,
    pub refresh_hz: f32,
    pub offered_refresh_rates: Vec<f32>,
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
    /// Client decoder limits for `codec`, or `None` when unknown.
    pub decoder_limits: Option<DecoderLimitsSnapshot>,
    pub foveated: Option<BalvrFoveatedEncodingParams>,
    /// Eye-tracked foveation centers for `stamp_ns`, already aligned, in left/right eye and X/Y
    /// order. Absent when eye-tracked foveation is off or no gaze was usable for that sample.
    pub foveation_centers: Option<[[f32; 2]; 2]>,
    /// The gaze ray for `stamp_ns` in the head's tracking space, -Z along the gaze, when eye gaze
    /// for games is on and the eyes are open and tracked.
    pub eye_gaze: Option<Pose>,
    /// Foveal 4:4:4 inset configuration, or `None` when the headset gets no inset.
    pub foveal_inset: Option<FovealInsetSnapshot>,
    /// Nanoseconds from snapshot time until the headset's next estimated VSync; 0 when unknown.
    pub next_vsync_ns: u64,
    /// Live color-correction sliders from the dashboard, or `None` when disabled.
    pub color_correction: Option<ColorCorrectionSnapshot>,
    /// Live `headset.eye_tracking.game_eye_gaze` setting from `vrserver`.
    pub game_eye_gaze: bool,
    /// Non-zero hash of live encoder/pipeline settings (presets, grain filter, color-correction
    /// enable, etc.). When this changes, the compositor reloads `session.json` and rebuilds its
    /// encoder. Zero means unset (e.g., synthetic smoke snapshot).
    pub settings_hash: u64,
    /// Opaque stationary VR overlay panel quads (recentered tracking space, up to 4) behind which
    /// the pre-encode compute pass writes solid black.
    pub vr_occlusion_quads: Vec<VrOcclusionQuad>,
    /// Overflow VR overlay panels (recentered tracking space, up to 8) composited directly on the
    /// PC GPU via shared D3D11 handles before VR encoding.
    pub vr_pc_overlay_quads: Vec<VrPcOverlayQuad>,
}

#[derive(Clone, Copy)]
pub struct VideoFrame<'a> {
    pub timestamp_ns: u64,
    /// Elapsed nanoseconds from frame present (submit arrival) until encode completion.
    pub present_offset_ns: u64,
    /// Elapsed nanoseconds from frame composition (`CopyToStaging`) until encode completion.
    pub composed_offset_ns: u64,
    pub is_idr: bool,
    pub is_frame_complete: bool,
    /// 0 or 1 when each eye is its own encoded picture; 0 for one side-by-side picture.
    pub eye_index: u8,
    pub views: [ViewParams; 2],
    pub centers: Option<[[f32; 2]; 2]>,
    pub nal: &'a [u8],
}

/// One foveal 4:4:4 inset picture: both eyes' squares side by side, left eye first. It goes out
/// before the eye pictures of its frame.
#[derive(Clone, Copy)]
pub struct InsetFrame<'a> {
    pub timestamp_ns: u64,
    pub views: [ViewParams; 2],
    pub centers: Option<[[f32; 2]; 2]>,
    /// Top-left of each eye's square in that eye's encoded picture.
    pub origins: [[u16; 2]; 2],
    pub nal: &'a [u8],
}

fn write_parts(
    writer: &mut impl Write,
    tag: u32,
    prefix: &[u8],
    payload: &[u8],
    max_payload: usize,
) -> io::Result<()> {
    let len = prefix.len().saturating_add(payload.len());
    let len_u32 = u32::try_from(len)
        .ok()
        .filter(|_| len <= max_payload)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "packet payload exceeds the wire limit",
            )
        })?;
    let mut header = [0u8; 256];
    header[..4].copy_from_slice(&tag.to_le_bytes());
    header[4..HEADER_LEN].copy_from_slice(&len_u32.to_le_bytes());
    let prefix_end = HEADER_LEN + prefix.len();
    header[HEADER_LEN..prefix_end].copy_from_slice(prefix);
    // One pipe write for small control messages. Large NALs go straight to the pipe instead
    // of being copied into a packet buffer.
    if let Some(end) = prefix_end
        .checked_add(payload.len())
        .filter(|end| *end <= header.len())
    {
        header[prefix_end..end].copy_from_slice(payload);
        writer.write_all(&header[..end])
    } else {
        writer.write_all(&header[..prefix_end])?;
        writer.write_all(payload)
    }
}

pub fn write_config_nals(writer: &mut impl Write, codec: u8, nal: &[u8]) -> io::Result<()> {
    write_parts(
        writer,
        PacketTag::ConfigNals as u32,
        &[codec],
        nal,
        MAX_PAYLOAD,
    )
}

pub fn write_framed(
    writer: &mut impl Write,
    tag: u32,
    payload: &[u8],
    max_payload: usize,
) -> io::Result<()> {
    write_parts(writer, tag, &[], payload, max_payload)
}

/// Reads one packet into `payload`, reusing its allocation, and returns the tag.
pub fn read_framed(
    reader: &mut impl Read,
    payload: &mut Vec<u8>,
    max_payload: usize,
) -> io::Result<u32> {
    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header)?;
    let tag = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if len > max_payload {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("packet payload of {len} bytes exceeds {max_payload}"),
        ));
    }
    payload.clear();
    payload.reserve(len);
    // Reads into spare capacity, so the buffer is not zero-filled first.
    if reader.by_ref().take(len as u64).read_to_end(payload)? != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(tag)
}

pub fn write_packet(writer: &mut impl Write, tag: PacketTag, payload: &[u8]) -> io::Result<()> {
    write_framed(writer, tag as u32, payload, MAX_PAYLOAD)
}

pub fn read_packet(reader: &mut impl Read, payload: &mut Vec<u8>) -> io::Result<PacketTag> {
    let raw = read_framed(reader, payload, MAX_PAYLOAD)?;
    PacketTag::from_u32(raw).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown session tag {raw}"),
        )
    })
}

pub fn encode_snapshot(snapshot: &SessionSnapshot) -> Vec<u8> {
    let mut out = Vec::with_capacity(512 + snapshot.buttons.len() * 12);
    push_u64(&mut out, snapshot.stamp_ns);
    push_pose(&mut out, snapshot.head);
    push_vec3(&mut out, snapshot.head_linear_velocity);
    push_vec3(&mut out, snapshot.head_angular_velocity);
    for view in &snapshot.views {
        push_pose(&mut out, view.pose);
        push_fov(&mut out, view.fov);
    }
    push_opt_motion(&mut out, snapshot.left_hand);
    push_opt_motion(&mut out, snapshot.right_hand);
    push_opt_motion(&mut out, snapshot.left_hand_aim);
    push_opt_motion(&mut out, snapshot.right_hand_aim);
    push_opt_skeleton(&mut out, snapshot.left_hand_skeleton.as_ref());
    push_opt_skeleton(&mut out, snapshot.right_hand_skeleton.as_ref());
    push_u32(&mut out, snapshot.buttons.len() as u32);
    for (id, value) in &snapshot.buttons {
        push_u64(&mut out, *id);
        push_f32(&mut out, *value);
    }
    push_u64(&mut out, snapshot.photon_ns);
    push_u32(&mut out, snapshot.eye_w);
    push_u32(&mut out, snapshot.eye_h);
    push_f32(&mut out, snapshot.refresh_hz);
    push_u32(&mut out, snapshot.offered_refresh_rates.len() as u32);
    for rate in &snapshot.offered_refresh_rates {
        push_f32(&mut out, *rate);
    }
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
    let (max_level, high_tier, max_bitrate) = match snapshot.decoder_limits {
        Some(limits) => (limits.max_level, limits.high_tier, limits.max_bitrate),
        None => (0, false, 0),
    };
    push_u32(&mut out, max_level);
    out.push(u8::from(high_tier));
    push_u64(&mut out, max_bitrate);
    match snapshot.foveated {
        Some(params) => {
            out.push(1);
            push_foveation(&mut out, params);
        }
        None => out.push(0),
    }
    push_centers(&mut out, snapshot.foveation_centers);
    match snapshot.eye_gaze {
        Some(pose) => {
            out.push(1);
            push_pose(&mut out, pose);
        }
        None => out.push(0),
    }
    let (inset_size, inset_bitrate_bps) = match snapshot.foveal_inset {
        Some(inset) => (inset.size, inset.bitrate_bps),
        None => (0, 0),
    };
    push_u32(&mut out, inset_size);
    push_u64(&mut out, inset_bitrate_bps);
    push_u64(&mut out, snapshot.next_vsync_ns);
    match snapshot.color_correction {
        Some(cc) => {
            out.push(1);
            push_f32(&mut out, cc.brightness);
            push_f32(&mut out, cc.contrast);
            push_f32(&mut out, cc.saturation);
            push_f32(&mut out, cc.gamma);
            push_f32(&mut out, cc.sharpening);
            push_f32(&mut out, cc.red);
            push_f32(&mut out, cc.green);
            push_f32(&mut out, cc.blue);
        }
        None => out.push(0),
    }
    out.push(u8::from(snapshot.game_eye_gaze));
    push_u64(&mut out, snapshot.settings_hash);
    let occ_count = snapshot.vr_occlusion_quads.len().min(4);
    out.push(occ_count as u8);
    for q in snapshot.vr_occlusion_quads.iter().take(occ_count) {
        push_vec3(&mut out, q.position);
        for c in q.orientation {
            push_f32(&mut out, c);
        }
        push_f32(&mut out, q.size[0]);
        push_f32(&mut out, q.size[1]);
    }
    let pc_count = snapshot.vr_pc_overlay_quads.len().min(8);
    out.push(pc_count as u8);
    for q in snapshot.vr_pc_overlay_quads.iter().take(pc_count) {
        push_vec3(&mut out, q.position);
        for c in q.orientation {
            push_f32(&mut out, c);
        }
        push_f32(&mut out, q.size[0]);
        push_f32(&mut out, q.size[1]);
        for eye_uv in q.uv {
            for c in eye_uv {
                push_f32(&mut out, c);
            }
        }
        push_f32(&mut out, q.opacity);
        push_f32(&mut out, q.curve);
        push_u64(&mut out, q.shared_handle);
        push_u32(&mut out, q.width);
        push_u32(&mut out, q.height);
        push_u32(&mut out, q.dxgi_format);
    }
    out
}

pub fn decode_snapshot(bytes: &[u8]) -> io::Result<SessionSnapshot> {
    let mut cursor = bytes;
    let stamp_ns = take_u64(&mut cursor)?;
    let head = take_pose(&mut cursor)?;
    let head_linear_velocity = take_vec3(&mut cursor)?;
    let head_angular_velocity = take_vec3(&mut cursor)?;
    let mut views = [ViewParams::DUMMY; 2];
    for view in &mut views {
        view.pose = take_pose(&mut cursor)?;
        view.fov = take_fov(&mut cursor)?;
    }
    let left_hand = take_opt_motion(&mut cursor)?;
    let right_hand = take_opt_motion(&mut cursor)?;
    let left_hand_aim = take_opt_motion(&mut cursor)?;
    let right_hand_aim = take_opt_motion(&mut cursor)?;
    let left_hand_skeleton = take_opt_skeleton(&mut cursor)?;
    let right_hand_skeleton = take_opt_skeleton(&mut cursor)?;
    let button_count = take_u32(&mut cursor)? as usize;
    const MAX_SNAPSHOT_BUTTONS: usize = 512;
    if button_count > MAX_SNAPSHOT_BUTTONS || button_count > cursor.len() / 12 {
        return Err(io::Error::other("too many buttons"));
    }
    let mut buttons = Vec::with_capacity(button_count);
    for _ in 0..button_count {
        buttons.push((take_u64(&mut cursor)?, take_f32(&mut cursor)?));
    }
    let photon_ns = take_u64(&mut cursor)?;
    let eye_w = take_u32(&mut cursor)?;
    let eye_h = take_u32(&mut cursor)?;
    let refresh_hz = take_f32(&mut cursor)?;
    let rate_count = take_u32(&mut cursor)? as usize;
    if rate_count > 64 || rate_count > cursor.len() / 4 {
        return Err(io::Error::other("too many refresh rates"));
    }
    let mut offered_refresh_rates = Vec::with_capacity(rate_count);
    for _ in 0..rate_count {
        offered_refresh_rates.push(take_f32(&mut cursor)?);
    }
    Ok(SessionSnapshot {
        stamp_ns,
        head,
        head_linear_velocity,
        head_angular_velocity,
        views,
        left_hand,
        right_hand,
        left_hand_aim,
        right_hand_aim,
        left_hand_skeleton,
        right_hand_skeleton,
        buttons,
        photon_ns,
        eye_w,
        eye_h,
        refresh_hz,
        offered_refresh_rates,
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
        decoder_limits: {
            let max_level = take_u32(&mut cursor)?;
            let high_tier = take_u8(&mut cursor)? != 0;
            let max_bitrate = take_u64(&mut cursor)?;
            (max_level > 0 || max_bitrate > 0).then_some(DecoderLimitsSnapshot {
                max_level,
                high_tier,
                max_bitrate,
            })
        },
        foveated: if take_u8(&mut cursor)? != 0 {
            Some(take_foveation(&mut cursor)?)
        } else {
            None
        },
        foveation_centers: take_centers(&mut cursor)?,
        eye_gaze: if take_u8(&mut cursor)? != 0 {
            Some(take_pose(&mut cursor)?)
        } else {
            None
        },
        foveal_inset: {
            let size = take_u32(&mut cursor)?;
            let bitrate_bps = take_u64(&mut cursor)?;
            (size > 0).then_some(FovealInsetSnapshot { size, bitrate_bps })
        },
        next_vsync_ns: take_u64(&mut cursor)?,
        color_correction: if take_u8(&mut cursor)? != 0 {
            Some(ColorCorrectionSnapshot {
                brightness: take_f32(&mut cursor)?,
                contrast: take_f32(&mut cursor)?,
                saturation: take_f32(&mut cursor)?,
                gamma: take_f32(&mut cursor)?,
                sharpening: take_f32(&mut cursor)?,
                red: take_f32(&mut cursor)?,
                green: take_f32(&mut cursor)?,
                blue: take_f32(&mut cursor)?,
            })
        } else {
            None
        },
        game_eye_gaze: take_u8(&mut cursor)? != 0,
        settings_hash: take_u64(&mut cursor)?,
        vr_occlusion_quads: {
            let occ_count = (take_u8(&mut cursor)? as usize).min(4);
            let mut quads = Vec::with_capacity(occ_count);
            for _ in 0..occ_count {
                let position = take_vec3(&mut cursor)?;
                let orientation = [
                    take_f32(&mut cursor)?,
                    take_f32(&mut cursor)?,
                    take_f32(&mut cursor)?,
                    take_f32(&mut cursor)?,
                ];
                let size = [take_f32(&mut cursor)?, take_f32(&mut cursor)?];
                quads.push(VrOcclusionQuad {
                    position,
                    orientation,
                    size,
                });
            }
            quads
        },
        vr_pc_overlay_quads: {
            let pc_count = (take_u8(&mut cursor)? as usize).min(8);
            let mut quads = Vec::with_capacity(pc_count);
            for _ in 0..pc_count {
                let position = take_vec3(&mut cursor)?;
                let orientation = [
                    take_f32(&mut cursor)?,
                    take_f32(&mut cursor)?,
                    take_f32(&mut cursor)?,
                    take_f32(&mut cursor)?,
                ];
                let size = [take_f32(&mut cursor)?, take_f32(&mut cursor)?];
                let uv = [
                    [
                        take_f32(&mut cursor)?,
                        take_f32(&mut cursor)?,
                        take_f32(&mut cursor)?,
                        take_f32(&mut cursor)?,
                    ],
                    [
                        take_f32(&mut cursor)?,
                        take_f32(&mut cursor)?,
                        take_f32(&mut cursor)?,
                        take_f32(&mut cursor)?,
                    ],
                ];
                let opacity = take_f32(&mut cursor)?;
                let curve = take_f32(&mut cursor)?;
                let shared_handle = take_u64(&mut cursor)?;
                let width = take_u32(&mut cursor)?;
                let height = take_u32(&mut cursor)?;
                let dxgi_format = take_u32(&mut cursor)?;
                quads.push(VrPcOverlayQuad {
                    position,
                    orientation,
                    size,
                    uv,
                    opacity,
                    curve,
                    shared_handle,
                    width,
                    height,
                    dxgi_format,
                });
            }
            quads
        },
    })
}

/// Two 11-float views, then a flag and up to 4 foveation center floats.
const VIEWS_AND_CENTERS_LEN: usize = 2 * 11 * 4 + 1 + 4 * 4;

fn write_views_and_centers(
    out: &mut &mut [u8],
    views: [ViewParams; 2],
    centers: Option<[[f32; 2]; 2]>,
) -> io::Result<()> {
    for view in views {
        for value in pose_values(view.pose)
            .into_iter()
            .chain(fov_values(view.fov))
        {
            out.write_all(&value.to_le_bytes())?;
        }
    }
    out.write_all(&[centers.is_some() as u8])?;
    if let Some(centers) = centers {
        for value in centers.into_iter().flatten() {
            out.write_all(&value.to_le_bytes())?;
        }
    }
    Ok(())
}

fn take_views(bytes: &mut &[u8]) -> io::Result<[ViewParams; 2]> {
    let mut views = [ViewParams::DUMMY; 2];
    for view in &mut views {
        view.pose = take_pose(bytes)?;
        view.fov = take_fov(bytes)?;
    }
    Ok(views)
}

pub fn write_video(writer: &mut impl Write, frame: VideoFrame<'_>) -> io::Result<()> {
    // Timestamp, present/composed elapsed offsets, and 3 flags ahead of the views.
    const METADATA_LEN: usize = 8 + 8 + 8 + 3 + VIEWS_AND_CENTERS_LEN;
    let mut metadata = [0u8; METADATA_LEN];
    let mut out = &mut metadata[..];
    out.write_all(&frame.timestamp_ns.to_le_bytes())?;
    out.write_all(&frame.present_offset_ns.to_le_bytes())?;
    out.write_all(&frame.composed_offset_ns.to_le_bytes())?;
    out.write_all(&[
        frame.is_idr as u8,
        frame.is_frame_complete as u8,
        frame.eye_index,
    ])?;
    write_views_and_centers(&mut out, frame.views, frame.centers)?;
    let used = METADATA_LEN - out.len();
    write_parts(
        writer,
        PacketTag::Video as u32,
        &metadata[..used],
        frame.nal,
        MAX_PAYLOAD,
    )
}

pub fn decode_video(bytes: &[u8]) -> io::Result<VideoFrame<'_>> {
    let mut cursor = bytes;
    let timestamp_ns = take_u64(&mut cursor)?;
    let present_offset_ns = take_u64(&mut cursor)?;
    let composed_offset_ns = take_u64(&mut cursor)?;
    let is_idr = take_u8(&mut cursor)? != 0;
    let is_frame_complete = take_u8(&mut cursor)? != 0;
    let eye_index = take_u8(&mut cursor)?;
    let views = take_views(&mut cursor)?;
    let centers = take_centers(&mut cursor)?;
    Ok(VideoFrame {
        timestamp_ns,
        present_offset_ns,
        composed_offset_ns,
        is_idr,
        is_frame_complete,
        eye_index,
        views,
        centers,
        nal: cursor,
    })
}

pub fn write_inset(writer: &mut impl Write, frame: InsetFrame<'_>) -> io::Result<()> {
    // Timestamp and four 16-bit origin coordinates ahead of the views.
    const METADATA_LEN: usize = 8 + 4 * 2 + VIEWS_AND_CENTERS_LEN;
    let mut metadata = [0u8; METADATA_LEN];
    let mut out = &mut metadata[..];
    out.write_all(&frame.timestamp_ns.to_le_bytes())?;
    for value in frame.origins.into_iter().flatten() {
        out.write_all(&value.to_le_bytes())?;
    }
    write_views_and_centers(&mut out, frame.views, frame.centers)?;
    let used = METADATA_LEN - out.len();
    write_parts(
        writer,
        PacketTag::Inset as u32,
        &metadata[..used],
        frame.nal,
        MAX_PAYLOAD,
    )
}

pub fn decode_inset(bytes: &[u8]) -> io::Result<InsetFrame<'_>> {
    let mut cursor = bytes;
    let timestamp_ns = take_u64(&mut cursor)?;
    let mut origins = [[0u16; 2]; 2];
    for value in origins.iter_mut().flatten() {
        let raw = take_exact(&mut cursor, 2)?;
        *value = u16::from_le_bytes([raw[0], raw[1]]);
    }
    let views = take_views(&mut cursor)?;
    let centers = take_centers(&mut cursor)?;
    Ok(InsetFrame {
        timestamp_ns,
        views,
        centers,
        origins,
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
    for value in pose_values(pose) {
        push_f32(out, value);
    }
}
fn push_vec3(out: &mut Vec<u8>, v: [f32; 3]) {
    for value in v {
        push_f32(out, value);
    }
}
fn push_opt_motion(out: &mut Vec<u8>, motion: Option<DeviceMotion>) {
    match motion {
        Some(motion) => {
            out.push(1);
            push_pose(out, motion.pose);
            push_vec3(out, motion.linear_velocity.to_array());
            push_vec3(out, motion.angular_velocity.to_array());
        }
        None => out.push(0),
    }
}
fn push_opt_skeleton(out: &mut Vec<u8>, skeleton: Option<&[Pose; 26]>) {
    match skeleton {
        Some(joints) => {
            out.push(1);
            for pose in joints {
                push_pose(out, *pose);
            }
        }
        None => out.push(0),
    }
}

fn pose_values(pose: Pose) -> [f32; 7] {
    [
        pose.position.x,
        pose.position.y,
        pose.position.z,
        pose.orientation.x,
        pose.orientation.y,
        pose.orientation.z,
        pose.orientation.w,
    ]
}

fn push_fov(out: &mut Vec<u8>, fov: Fov) {
    for value in fov_values(fov) {
        push_f32(out, value);
    }
}

fn fov_values(fov: Fov) -> [f32; 4] {
    [fov.left, fov.right, fov.up, fov.down]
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
fn take_vec3(bytes: &mut &[u8]) -> io::Result<[f32; 3]> {
    Ok([take_f32(bytes)?, take_f32(bytes)?, take_f32(bytes)?])
}
fn take_opt_motion(bytes: &mut &[u8]) -> io::Result<Option<DeviceMotion>> {
    if take_u8(bytes)? == 0 {
        return Ok(None);
    }
    Ok(Some(DeviceMotion {
        pose: take_pose(bytes)?,
        linear_velocity: crate::glam::Vec3::from_array(take_vec3(bytes)?),
        angular_velocity: crate::glam::Vec3::from_array(take_vec3(bytes)?),
    }))
}
fn take_opt_skeleton(bytes: &mut &[u8]) -> io::Result<Option<[Pose; 26]>> {
    if take_u8(bytes)? == 0 {
        return Ok(None);
    }
    let mut joints = [Pose::IDENTITY; 26];
    for joint in &mut joints {
        *joint = take_pose(bytes)?;
    }
    Ok(Some(joints))
}
fn take_fov(bytes: &mut &[u8]) -> io::Result<Fov> {
    Ok(Fov {
        left: take_f32(bytes)?,
        right: take_f32(bytes)?,
        up: take_f32(bytes)?,
        down: take_f32(bytes)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_oversized_payload_before_writing() {
        let mut wire = Vec::new();
        let error = write_framed(&mut wire, PacketTag::Video as u32, &[0; 5], 4).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(wire.is_empty());
    }

    #[test]
    fn streams_a_video_packet_and_reuses_the_read_buffer() {
        let mut wire = Vec::new();
        let nal = [0x37; 512];
        let frame = VideoFrame {
            timestamp_ns: 123,
            present_offset_ns: 4_500_000,
            composed_offset_ns: 3_100_000,
            is_idr: true,
            is_frame_complete: true,
            eye_index: 1,
            views: [ViewParams::DUMMY; 2],
            centers: Some([[0.25, 0.75], [0.5, 1.0]]),
            nal: &nal,
        };
        write_video(&mut wire, frame).unwrap();
        write_packet(&mut wire, PacketTag::Snapshot, &[]).unwrap();
        let mut reader = wire.as_slice();
        let mut buffer = Vec::with_capacity(1024);
        let expected_ptr = buffer.as_ptr();
        assert_eq!(
            read_packet(&mut reader, &mut buffer).unwrap(),
            PacketTag::Video
        );
        let decoded = decode_video(&buffer).unwrap();
        assert_eq!(decoded.timestamp_ns, frame.timestamp_ns);
        assert_eq!(decoded.present_offset_ns, frame.present_offset_ns);
        assert_eq!(decoded.composed_offset_ns, frame.composed_offset_ns);
        assert_eq!(decoded.is_idr, frame.is_idr);
        assert_eq!(decoded.is_frame_complete, frame.is_frame_complete);
        assert_eq!(decoded.eye_index, frame.eye_index);
        assert_eq!(decoded.centers, frame.centers);
        assert_eq!(decoded.nal, frame.nal);
        assert_eq!(buffer.as_ptr(), expected_ptr);
        assert_eq!(
            read_packet(&mut reader, &mut buffer).unwrap(),
            PacketTag::Snapshot
        );
        assert!(buffer.is_empty());
        assert_eq!(buffer.as_ptr(), expected_ptr);
    }

    #[test]
    fn inset_packet_keeps_each_eyes_origin() {
        let mut wire = Vec::new();
        let nal = [0x5a; 300];
        let frame = InsetFrame {
            timestamp_ns: 9,
            views: [ViewParams::DUMMY; 2],
            centers: None,
            origins: [[360, 312], [400, 1]],
            nal: &nal,
        };
        write_inset(&mut wire, frame).unwrap();
        let mut buffer = Vec::new();
        assert_eq!(
            read_packet(&mut wire.as_slice(), &mut buffer).unwrap(),
            PacketTag::Inset
        );
        let decoded = decode_inset(&buffer).unwrap();
        assert_eq!(decoded.timestamp_ns, frame.timestamp_ns);
        assert_eq!(decoded.origins, frame.origins);
        assert_eq!(decoded.centers, None);
        assert_eq!(decoded.nal, frame.nal);
    }

    #[test]
    fn snapshot_carries_the_gaze_after_the_foveation_centers() {
        let gaze = Pose {
            orientation: crate::glam::Quat::from_rotation_y(0.2),
            position: crate::glam::Vec3::new(0.1, 1.6, -0.3),
        };
        let mut snapshot = SessionSnapshot {
            stamp_ns: 42,
            head: Pose::IDENTITY,
            head_linear_velocity: [0.1, 0.2, 0.3],
            head_angular_velocity: [0.4, 0.5, 0.6],
            views: [ViewParams::DUMMY; 2],
            left_hand: Some(DeviceMotion::IDENTITY),
            right_hand: None,
            left_hand_aim: Some(DeviceMotion {
                pose: Pose {
                    orientation: crate::glam::Quat::from_rotation_x(-0.2),
                    position: crate::glam::Vec3::new(0.0, 0.01, -0.05),
                },
                linear_velocity: crate::glam::Vec3::new(0.1, 0.2, 0.3),
                angular_velocity: crate::glam::Vec3::new(0.4, 0.5, 0.6),
            }),
            right_hand_aim: None,
            left_hand_skeleton: Some([Pose::IDENTITY; 26]),
            right_hand_skeleton: None,
            buttons: vec![(7, 0.5)],
            photon_ns: 1,
            eye_w: 2,
            eye_h: 3,
            refresh_hz: 90.0,
            offered_refresh_rates: vec![72.0, 90.0],
            codec: 1,
            bitrate_bps: 4,
            framerate: 90.0,
            params_updated: true,
            request_idr: false,
            streaming: true,
            emulated_w: 5,
            emulated_h: 6,
            h264_profile: 0,
            use_10bit: false,
            encoding_gamma: 1.0,
            enable_hdr: false,
            decoder_limits: Some(DecoderLimitsSnapshot {
                max_level: 61,
                high_tier: true,
                max_bitrate: 7,
            }),
            foveated: None,
            foveation_centers: Some([[0.1, 0.2], [0.3, 0.4]]),
            eye_gaze: Some(gaze),
            foveal_inset: Some(FovealInsetSnapshot {
                size: 400,
                bitrate_bps: 600_000_000,
            }),
            next_vsync_ns: 6_500_000,
            color_correction: Some(ColorCorrectionSnapshot {
                brightness: 0.1,
                contrast: 0.2,
                saturation: 0.3,
                gamma: 1.1,
                sharpening: 0.4,
                red: 1.0,
                green: 0.95,
                blue: 0.9,
            }),
            game_eye_gaze: true,
            settings_hash: 0xdead_beef_cafe,
            vr_occlusion_quads: Vec::new(),
            vr_pc_overlay_quads: Vec::new(),
        };
        let decoded = decode_snapshot(&encode_snapshot(&snapshot)).unwrap();
        assert_eq!(decoded.foveation_centers, snapshot.foveation_centers);
        assert_eq!(decoded.decoder_limits, snapshot.decoder_limits);
        assert_eq!(decoded.foveal_inset, snapshot.foveal_inset);
        assert_eq!(decoded.next_vsync_ns, snapshot.next_vsync_ns);
        assert_eq!(decoded.color_correction, snapshot.color_correction);
        assert_eq!(decoded.game_eye_gaze, snapshot.game_eye_gaze);
        assert_eq!(decoded.settings_hash, snapshot.settings_hash);
        let decoded_gaze = decoded.eye_gaze.unwrap();
        assert_eq!(decoded_gaze.position, gaze.position);
        assert_eq!(decoded_gaze.orientation, gaze.orientation);

        snapshot.eye_gaze = None;
        assert!(
            decode_snapshot(&encode_snapshot(&snapshot))
                .unwrap()
                .eye_gaze
                .is_none()
        );

        snapshot.buttons = (0..80).map(|i| (i as u64 + 1, i as f32 * 0.01)).collect();
        let decoded = decode_snapshot(&encode_snapshot(&snapshot)).unwrap();
        assert_eq!(decoded.buttons.len(), 80);
    }
}
