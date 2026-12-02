//! The driver's headset session, shared with the OpenXR compositor.
//!
//! VDXR's OpenXR runtime calls `ovr_EndFrame` on the one OVR session and `ovr_Destroy` when the
//! app exits. This pipe is that session: encoded frames come in here, and the socket to the
//! headset stays in this process.

use crate::{
    BUTTONS, HEAD_POSE_QUEUE, LOCAL_VIEW_PARAMS, LiveStream, SERVER_CORE_CONTEXT,
    STREAMING_SESSION, StreamingSession, tracking,
};
use balvr_common::{
    DeviceMotion, HAND_LEFT_ID, HAND_LEFT_OPENXR_AIM_ID, HAND_LEFT_OPENXR_GRIP_ID, HAND_RIGHT_ID,
    HAND_RIGHT_OPENXR_AIM_ID, HAND_RIGHT_OPENXR_GRIP_ID, HEAD_ID, Pose,
    glam::{EulerRot, Quat, Vec3},
    openxr_session::{self, SessionSnapshot},
    parking_lot::Mutex,
    settings_schema::Switch,
    warn,
};
use balvr_packets::Haptics;
use balvr_server_core::HandType;
use std::{
    fs::File,
    io,
    os::windows::io::FromRawHandle,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

enum OpenxrSessionOwner {
    Inactive,
    Active { owner_id: u64 },
}

static SESSION_OWNER: Mutex<OpenxrSessionOwner> = Mutex::new(OpenxrSessionOwner::Inactive);
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);
pub static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);
static REQUEST_IDR: AtomicBool = AtomicBool::new(false);
/// The bitrate manager reports a constant bitrate once. SteamVR's encoder takes that
/// report, so the game's encoder would otherwise keep the 30 Mbps fallback.
static LAST_BITRATE: Mutex<Option<(u64, f32)>> = Mutex::new(None);

pub fn note_bitrate(bitrate_bps: u64, framerate: f32) {
    if bitrate_bps > 0 {
        *LAST_BITRATE.lock() = Some((bitrate_bps, framerate));
    }
}

pub fn clear_bitrate() {
    *LAST_BITRATE.lock() = None;
}

#[unsafe(no_mangle)]
pub extern "C" fn OpenxrSessionActive() -> bool {
    SESSION_ACTIVE.load(Ordering::Relaxed)
}

pub fn note_idr() {
    REQUEST_IDR.store(true, Ordering::Relaxed);
}

/// When the compositor stops sending frames, SteamVR's encoder takes over on reference frames
/// the headset never decoded: its pictures turn to blocks over the game's last frame until a key
/// frame. So it starts with one, whether the compositor ended the session or its pipe dropped.
fn set_session_active(conn_id: u64, active: bool) {
    let request_idr = {
        let mut owner = SESSION_OWNER.lock();
        if active {
            *owner = OpenxrSessionOwner::Active { owner_id: conn_id };
            SESSION_ACTIVE.store(true, Ordering::Relaxed);
            false
        } else if matches!(*owner, OpenxrSessionOwner::Active { owner_id } if owner_id == conn_id) {
            *owner = OpenxrSessionOwner::Inactive;
            SESSION_ACTIVE.store(false, Ordering::Relaxed);
            true
        } else {
            false
        }
    };
    if request_idr {
        unsafe { crate::RequestIDR() };
    }
}

pub fn serve() {
    let mut first = true;
    loop {
        match accept(first) {
            Ok(mut file) => {
                first = false;
                let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
                // Handle each pipe connection on its own thread so the compositor's bulk video
                // writes never serialize behind or stall its tracking/control snapshots.
                std::thread::spawn(move || {
                    thread_priority();
                    warn!("OpenXR session client connected");
                    if let Err(error) = serve_one(&mut file, conn_id) {
                        warn!("OpenXR session client ended: {error}");
                    }
                    set_session_active(conn_id, false);
                });
            }
            Err(error) => {
                warn!("OpenXR session pipe failed: {error}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn thread_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    // Directly on the critical path for every video NAL forward and xrWaitFrame snapshot.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

fn serve_one(file: &mut File, conn_id: u64) -> io::Result<()> {
    const ACK: &[u8] = &[1];
    let mut payload = Vec::new();
    let mut settings_cache = SnapshotSettingsCache::default();
    loop {
        let tag = openxr_session::read_packet(file, &mut payload)?;
        match tag {
            openxr_session::PacketTag::Snapshot => {
                let response = openxr_session::encode_snapshot(&snapshot(&mut settings_cache));
                openxr_session::write_packet(file, tag, &response)?;
            }
            openxr_session::PacketTag::Video => {
                deliver_video(&payload)?;
                openxr_session::write_packet(file, tag, ACK)?;
            }
            openxr_session::PacketTag::Haptics => {
                deliver_haptics(&payload);
                openxr_session::write_packet(file, tag, ACK)?;
            }
            openxr_session::PacketTag::Session => {
                let active = payload.first().copied().unwrap_or(0) != 0;
                set_session_active(conn_id, active);
                warn!("OpenXR session {}", if active { "begun" } else { "ended" });
                openxr_session::write_packet(file, tag, ACK)?;
            }
            openxr_session::PacketTag::ConfigNals => {
                deliver_config_nals(&payload);
                openxr_session::write_packet(file, tag, ACK)?;
            }
            openxr_session::PacketTag::Inset => {
                deliver_inset(&payload)?;
                openxr_session::write_packet(file, tag, ACK)?;
            }
            openxr_session::PacketTag::EncoderParams => {
                let response = encode_encoder_params();
                openxr_session::write_packet(file, tag, &response)?;
            }
            openxr_session::PacketTag::RefreshRate => {
                if payload.len() >= 4 {
                    let rate = f32::from_le_bytes(payload[..4].try_into().unwrap());
                    if rate.is_finite() && rate > 1.0 {
                        balvr_server_core::set_preferred_fps(rate);
                    }
                }
                openxr_session::write_packet(file, tag, ACK)?;
            }
        }
    }
}

#[derive(Default)]
struct SnapshotSettingsCache {
    generation: u64,
    offered_refresh_rates: Vec<f32>,
    controller_offsets: Option<([f32; 3], [f32; 3])>,
    controller_prediction: tracking::ControllerPredictionConfig,
    want_game_eye_gaze: bool,
    inset_setting_bps: u64,
    color_correction: Option<openxr_session::ColorCorrectionSnapshot>,
    settings_hash: u64,
}

impl SnapshotSettingsCache {
    fn refresh_if_needed(&mut self) {
        let generation = balvr_server_core::settings_generation();
        if self.generation == generation {
            return;
        }
        self.generation = generation;
        self.offered_refresh_rates = balvr_server_core::offered_refresh_rates();
        balvr_server_core::with_settings(|settings| {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let controllers = settings
                .headset
                .controllers
                .as_option()
                .filter(|c| c.tracked);
            self.controller_offsets = controllers.map(|c| {
                (
                    c.left_controller_position_offset,
                    c.left_controller_rotation_offset,
                )
            });
            self.controller_prediction =
                controllers.map_or_else(tracking::ControllerPredictionConfig::default, |c| {
                    tracking::ControllerPredictionConfig {
                        scale: c.prediction_scale,
                        max_prediction_ms: c.max_prediction_ms,
                        swing_reversal_damping: c.swing_reversal_damping,
                    }
                });
            self.want_game_eye_gaze = settings.headset.eye_tracking.game_eye_gaze;
            self.inset_setting_bps = settings
                .video
                .foveal_chroma_inset
                .as_option()
                .map_or(0, |inset| u64::from(inset.bitrate_mbps) * 1_000_000);
            self.color_correction = settings.video.color_correction.as_option().map(|c| {
                openxr_session::ColorCorrectionSnapshot {
                    brightness: c.brightness,
                    contrast: c.contrast,
                    saturation: c.saturation,
                    gamma: c.gamma,
                    sharpening: c.sharpening,
                    red: c.red,
                    green: c.green,
                    blue: c.blue,
                }
            });
            let mut h = DefaultHasher::new();
            balvr_server_core::compute_stream_settings_hash(settings).hash(&mut h);
            settings
                .video
                .grain_filter
                .as_option()
                .map(|filter| filter.threshold.to_bits())
                .hash(&mut h);
            self.settings_hash = h.finish().max(1);
        });
    }
}

fn snapshot(cache: &mut SnapshotSettingsCache) -> SessionSnapshot {
    cache.refresh_if_needed();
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
    let (live, foveation_centers) = match &*STREAMING_SESSION.lock() {
        StreamingSession::Connected(session) => (
            session.live,
            session
                .eye_tracked_foveation
                .as_ref()
                .and_then(|foveation| foveation.centers(stamp)),
        ),
        StreamingSession::Disconnected => (LiveStream::empty(), None),
    };
    let mut photon_ns = 20_000_000u64;
    let mut bitrate_bps = 0u64;
    let mut framerate = live.refresh;
    let mut params_updated = false;
    let mut head_linear_velocity = [0.0f32; 3];
    let mut head_angular_velocity = [0.0f32; 3];
    let mut left_hand = None;
    let mut right_hand = None;
    let mut left_hand_aim = None;
    let mut right_hand_aim = None;
    let mut left_hand_skeleton = None;
    let mut right_hand_skeleton = None;
    let mut eye_gaze = None;
    let mut foveal_inset_bitrate_bps = 0u64;
    let mut vr_occlusion_quads = Vec::new();
    let mut vr_pc_overlay_quads = Vec::new();
    let mut next_vsync_ns = 0u64;
    let controller_offsets = cache.controller_offsets;
    let controller_prediction = cache.controller_prediction;
    let want_game_eye_gaze = cache.want_game_eye_gaze;
    let inset_setting_bps = cache.inset_setting_bps;
    let context_guard = SERVER_CORE_CONTEXT.read();
    let streaming = context_guard.is_some();
    if let Some(context) = &*context_guard {
        let latency = context.get_motion_to_photon_latency();
        photon_ns = u64::try_from(latency.as_nanos()).unwrap_or(photon_ns);
        if let Some(until_vsync) = context.duration_until_next_vsync() {
            next_vsync_ns = u64::try_from(until_vsync.as_nanos()).unwrap_or(0);
        }

        // Acquire tracking_manager.read() once for head, all 4 hand poses, skeletons, and eye gaze.
        context.with_tracking_manager(|tm| {
            let head_motion = tm.get_device_motion(*HEAD_ID, stamp);
            if let Some(hm) = head_motion {
                head_linear_velocity = hm.linear_velocity.to_array();
                head_angular_velocity = hm.angular_velocity.to_array();
            }
            let predict_hand = |preferred_id: u64, fallback_id: Option<u64>, is_right: bool| {
                // Pull the freshest 270 Hz controller sample directly from TrackingManager rather
                // than pinning to HEAD_POSE_QUEUE's older `stamp`, shortening the needed prediction
                // horizon whenever a newer controller packet has already arrived.
                let (device_id, ctrl_stamp, motion) = tm
                    .get_latest_device_motion(preferred_id)
                    .map(|(ts, m)| (preferred_id, ts, m))
                    .or_else(|| {
                        fallback_id.and_then(|id| {
                            tm.get_latest_device_motion(id).map(|(ts, m)| (id, ts, m))
                        })
                    })?;
                let accel = tm.get_device_acceleration_with_current(device_id, ctrl_stamp, motion);
                let effective_mtp = effective_controller_horizon(stamp, ctrl_stamp, latency);
                let predicted = tracking::predict_controller_for_horizon(
                    motion,
                    accel,
                    effective_mtp,
                    controller_prediction,
                );
                Some(apply_openxr_controller_offset(
                    controller_offsets,
                    is_right,
                    predicted,
                ))
            };
            left_hand = predict_hand(*HAND_LEFT_OPENXR_GRIP_ID, Some(*HAND_LEFT_ID), false);
            right_hand = predict_hand(*HAND_RIGHT_OPENXR_GRIP_ID, Some(*HAND_RIGHT_ID), true);
            left_hand_aim = predict_hand(*HAND_LEFT_OPENXR_AIM_ID, None, false);
            right_hand_aim = predict_hand(*HAND_RIGHT_OPENXR_AIM_ID, None, true);
            left_hand_skeleton = tm.get_hand_skeleton(HandType::Left, stamp).copied();
            right_hand_skeleton = tm.get_hand_skeleton(HandType::Right, stamp).copied();
            // The gaze is taken with the head as it was sampled, not as predicted: the eyes hold on
            // what they look at while the head turns.
            if want_game_eye_gaze
                && let Some(sample) = tm.get_eye_sample(stamp)
                && let Some(head) = head_motion
            {
                eye_gaze = tracking::eye_gaze_pose(&sample, head.pose, &views);
            }
        });
        let (cached_bitrate, cached_framerate) = configured_bitrate();
        if cached_bitrate > 0 {
            bitrate_bps = cached_bitrate;
            framerate = cached_framerate;
            params_updated = true;
        }
        // Adaptive bitrate's share for the inset, else its setting, as the SteamVR encoder gets
        // from GetFovealInsetBitrateBps and m_fovealInsetBitrateMbps.
        foveal_inset_bitrate_bps = context
            .foveal_inset_bitrate_bps()
            .unwrap_or(inset_setting_bps);
        vr_occlusion_quads = context.vr_occlusion_quads_recentered();
        vr_pc_overlay_quads = context.vr_pc_overlay_quads_recentered();
    }
    drop(context_guard);
    SessionSnapshot {
        stamp_ns: u64::try_from(stamp.as_nanos()).unwrap_or(0),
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
        eye_w: live.eye_w,
        eye_h: live.eye_h,
        refresh_hz: live.refresh,
        offered_refresh_rates: cache.offered_refresh_rates.clone(),
        codec: live.codec,
        emulated_w: live.emulated_w,
        emulated_h: live.emulated_h,
        h264_profile: live.h264_profile,
        use_10bit: live.use_10bit,
        encoding_gamma: live.encoding_gamma,
        enable_hdr: live.enable_hdr,
        decoder_limits: (live.decoder_max_level > 0 || live.decoder_max_bitrate > 0).then_some(
            openxr_session::DecoderLimitsSnapshot {
                max_level: live.decoder_max_level,
                high_tier: live.decoder_high_tier,
                max_bitrate: live.decoder_max_bitrate,
            },
        ),
        foveated: live.foveated,
        foveation_centers,
        eye_gaze,
        bitrate_bps,
        framerate,
        params_updated,
        request_idr: REQUEST_IDR.swap(false, Ordering::Relaxed),
        streaming,
        foveal_inset: (live.foveal_inset_size > 0).then_some(openxr_session::FovealInsetSnapshot {
            size: live.foveal_inset_size,
            bitrate_bps: foveal_inset_bitrate_bps,
        }),
        next_vsync_ns,
        color_correction: cache.color_correction,
        game_eye_gaze: cache.want_game_eye_gaze,
        settings_hash: cache.settings_hash,
        vr_occlusion_quads,
        vr_pc_overlay_quads,
    }
}

/// Computes the remaining prediction horizon for a controller sampled at `ctrl_stamp` to hit the
/// frame's target display time (`head_stamp + latency`). A fresher 270 Hz controller sample needs
/// less forward extrapolation than `latency`.
fn effective_controller_horizon(
    head_stamp: Duration,
    ctrl_stamp: Duration,
    latency: Duration,
) -> Duration {
    if head_stamp > Duration::ZERO {
        head_stamp
            .saturating_add(latency)
            .saturating_sub(ctrl_stamp)
    } else {
        latency
    }
}

/// SteamVR's OpenVR `oculus_touch` driver expects the raw controller origin 11 cm forward of
/// OpenXR's palm grip center, so `left_controller_position_offset` defaults to `[0, 0, -0.11]`.
/// Native OpenXR games already consume standard OpenXR grip/aim poses, so we strip this SteamVR
/// baseline and apply only the user's explicit delta from it.
const STEAMVR_DEFAULT_CONTROLLER_POS_OFFSET: [f32; 3] = [0.0, 0.0, -0.11];

/// Applies user-configured controller position/rotation offsets (relative to SteamVR's default
/// `[0, 0, -0.11]` baseline) while keeping velocities in world (STAGE) coordinates as required by
/// OpenXR `XrSpaceVelocity`.
fn apply_openxr_controller_offset(
    offsets: Option<([f32; 3], [f32; 3])>,
    is_right: bool,
    motion: DeviceMotion,
) -> DeviceMotion {
    let Some((t, r)) = offsets else {
        return motion;
    };
    let t = [
        t[0] - STEAMVR_DEFAULT_CONTROLLER_POS_OFFSET[0],
        t[1] - STEAMVR_DEFAULT_CONTROLLER_POS_OFFSET[1],
        t[2] - STEAMVR_DEFAULT_CONTROLLER_POS_OFFSET[2],
    ];
    if t.iter().all(|v| v.abs() < 1e-6) && r.iter().all(|v| v.abs() < 1e-6) {
        return motion;
    }
    let deg_to_rad = std::f32::consts::PI / 180.0;
    let pose_offset = if !is_right {
        Pose {
            orientation: Quat::from_euler(
                EulerRot::XYZ,
                r[0] * deg_to_rad,
                r[1] * deg_to_rad,
                r[2] * deg_to_rad,
            ),
            position: Vec3::new(t[0], t[1], t[2]),
        }
    } else {
        Pose {
            orientation: Quat::from_euler(
                EulerRot::XYZ,
                r[0] * deg_to_rad,
                -r[1] * deg_to_rad,
                -r[2] * deg_to_rad,
            ),
            position: Vec3::new(-t[0], t[1], t[2]),
        }
    };
    DeviceMotion {
        pose: motion.pose * pose_offset,
        linear_velocity: motion.linear_velocity
            + motion
                .angular_velocity
                .cross(motion.pose.orientation * pose_offset.position),
        angular_velocity: motion.angular_velocity,
    }
}

fn deliver_video(payload: &[u8]) -> io::Result<()> {
    let frame = openxr_session::decode_video(payload)?;
    let timestamp = Duration::from_nanos(frame.timestamp_ns);
    let Some(context) = &*SERVER_CORE_CONTEXT.read() else {
        return Ok(());
    };
    // Both eyes of a per-eye frame share the timestamp. Report present and composed before
    // `send_video_nal` so `report_frame_encoded` measures actual encode latency (and feeds
    // accurate encoder latency to Adaptive Bitrate) instead of game + compose + encode time.
    let reports_frame = frame.is_frame_complete && frame.eye_index == 0;
    if reports_frame {
        const MAX_TIMING_OFFSET: Duration = Duration::from_secs(10);
        let present_offset = Duration::from_nanos(frame.present_offset_ns).min(MAX_TIMING_OFFSET);
        let composed_offset = Duration::from_nanos(frame.composed_offset_ns).min(present_offset);
        context.report_present(timestamp, present_offset);
        context.report_composed(timestamp, composed_offset);
    }
    context.send_video_nal(
        timestamp,
        frame.views,
        frame.centers,
        0.0,
        frame.is_idr,
        frame.is_frame_complete,
        frame.eye_index,
        context.alloc_video_payload(frame.nal),
    );
    Ok(())
}

fn deliver_inset(payload: &[u8]) -> io::Result<()> {
    let inset = openxr_session::decode_inset(payload)?;
    if let Some(context) = &*SERVER_CORE_CONTEXT.read() {
        context.send_foveal_inset(
            Duration::from_nanos(inset.timestamp_ns),
            inset.views,
            inset.centers,
            inset.origins,
            context.alloc_video_payload(inset.nal),
        );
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
    if let Some(cached) = *LAST_BITRATE.lock() {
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
    let refresh = match &*STREAMING_SESSION.lock() {
        StreamingSession::Connected(session) => session.live.refresh.max(1.0),
        StreamingSession::Disconnected => LiveStream::empty().refresh.max(1.0),
    };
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

fn accept(first: bool) -> io::Result<File> {
    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, HLOCAL,
                INVALID_HANDLE_VALUE, LocalFree,
            },
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                    SDDL_REVISION_1,
                },
                GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
                SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
            },
            Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
            System::{
                Pipes::{
                    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE,
                    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
                },
                Threading::{GetCurrentProcess, OpenProcessToken},
            },
        },
        core::{PCWSTR, PWSTR},
    };

    let name: Vec<u16> = openxr_session::PIPE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // Use the actual process user, not the token's default owner (which may be a group).
    // vrserver and the OpenXR adapter must run under the same account.
    #[repr(C)]
    struct TokenUserBuffer {
        user: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(io::Error::other)?;
    let mut user = TokenUserBuffer {
        user: TOKEN_USER::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some((&raw mut user).cast()),
            size_of::<TokenUserBuffer>() as u32,
            &mut 0,
        )
    };
    let _ = unsafe { CloseHandle(token) };
    result.map_err(io::Error::other)?;

    let mut sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.user.User.Sid, &mut sid) }.map_err(io::Error::other)?;
    let sid_string = unsafe { sid.to_string() };
    let _ = unsafe { LocalFree(Some(HLOCAL(sid.0.cast()))) };
    let sddl: Vec<u16> = format!("D:P(A;;GA;;;{})", sid_string.map_err(io::Error::other)?)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(io::Error::other)?;
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            4,
            64 * 1024,
            4 * 1024 * 1024,
            0,
            Some(&raw const security),
        )
    };
    let error = (handle == INVALID_HANDLE_VALUE).then(|| unsafe { GetLastError() });
    let _ = unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    if let Some(code) = error {
        return Err(io::Error::from_raw_os_error(code.0 as i32));
    }
    if let Err(error) = unsafe { ConnectNamedPipe(handle, None) }
        && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
    {
        // serve() retries; without this every failed connect would leak a pipe instance.
        let _ = unsafe { CloseHandle(handle) };
        return Err(io::Error::other(error.to_string()));
    }
    Ok(unsafe { File::from_raw_handle(handle.0 as *mut _) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openxr_controller_offset_strips_steamvr_default_and_preserves_user_delta() {
        let motion = DeviceMotion {
            pose: Pose {
                orientation: Quat::IDENTITY,
                position: Vec3::new(0.2, 1.0, -0.4),
            },
            linear_velocity: Vec3::new(0.5, 0.0, 0.0),
            angular_velocity: Vec3::new(0.0, 10.0, 0.0),
        };

        // Default SteamVR workaround `[0, 0, -0.11]` must be a no-op in Native OpenXR.
        let untouched = apply_openxr_controller_offset(
            Some((STEAMVR_DEFAULT_CONTROLLER_POS_OFFSET, [0.0; 3])),
            false,
            motion,
        );
        assert!(
            untouched
                .pose
                .position
                .abs_diff_eq(motion.pose.position, 1e-6)
        );
        assert!(
            untouched
                .linear_velocity
                .abs_diff_eq(motion.linear_velocity, 1e-6)
        );

        // User delta of +0.02 m X, +0.03 m Z relative to SteamVR default applies cleanly (and
        // mirrors X for right hand) with lever-arm velocity.
        let left =
            apply_openxr_controller_offset(Some(([0.02, 0.0, -0.08], [0.0; 3])), false, motion);
        assert!(
            left.pose
                .position
                .abs_diff_eq(Vec3::new(0.22, 1.0, -0.37), 1e-5)
        );
        let right =
            apply_openxr_controller_offset(Some(([0.02, 0.0, -0.08], [0.0; 3])), true, motion);
        assert!(
            right
                .pose
                .position
                .abs_diff_eq(Vec3::new(0.18, 1.0, -0.37), 1e-5)
        );
    }

    #[test]
    fn effective_controller_horizon_shortens_for_fresher_270hz_samples() {
        let latency = Duration::from_millis(40);
        // Same timestamp: full latency.
        assert_eq!(
            effective_controller_horizon(
                Duration::from_millis(1000),
                Duration::from_millis(1000),
                latency,
            ),
            Duration::from_millis(40)
        );
        // Controller sample 3 ms newer than head stamp: 3 ms less prediction needed.
        assert_eq!(
            effective_controller_horizon(
                Duration::from_millis(1000),
                Duration::from_millis(1003),
                latency,
            ),
            Duration::from_millis(37)
        );
        // Missing head stamp falls back cleanly to latency.
        assert_eq!(
            effective_controller_horizon(Duration::ZERO, Duration::from_millis(1003), latency),
            Duration::from_millis(40)
        );
    }
}
