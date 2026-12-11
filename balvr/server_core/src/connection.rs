use crate::{
    ConnectionContext, DesktopServerConfig, FILESYSTEM_LAYOUT, SESSION_MANAGER, ServerCoreEvent,
    ServerNegotiatedStreamingConfig, StreamerKind,
    bitrate::{BitrateManager, FovealInsetBudget},
    desktop,
    input_mapping::ButtonMappingManager,
    sockets::WelcomeSocket,
    statistics::StatisticsManager,
    tracking::{self, TrackingManager},
};
use balvr_adb::{WiredConnection, WiredConnectionStatus};
use balvr_common::{
    AnyhowToCon, BUTTON_INFO, BalvrFoveatedEncodingParams, CONTROLLER_PROFILE_INFO, ConResult,
    ConnectionError, ConnectionState, LifecycleState, OneShotNotifier,
    QUEST_CONTROLLER_PROFILE_PATH, con_bail, dbg_connection, debug, error,
    glam::{UVec2, Vec2},
    info,
    parking_lot::{Mutex, RwLock},
    settings_schema::Switch,
    warn,
};
use balvr_events::{AdbEvent, BatteryState, ButtonEvent, EventType, StreamInfo};
use balvr_packets::{
    AUDIO, ClientConnectionResult, ClientConnectionsAction, ClientControlPacket,
    ClientNegotiatedStreamingConfig, ClientStatistics, DESKTOP_VIDEO, DesktopVideoPacketHeader,
    HAPTICS, NegotiatedStream, RealTimeConfig, STATISTICS, ServerControlPacket, StreamConfigPacket,
    TRACKING, TrackingData, VIDEO, VideoPacketHeader, VideoStreamingCapabilities,
};
use balvr_server_io::ServerSessionManager;
use balvr_session::{
    AudioConfig, ClientConnectionConfig, CodecType, ControllersEmulationMode, DesktopSettings,
    DesktopStreamLayout, EncoderConfig, FrameSize, H264Profile, Settings, SocketProtocol,
    SteamvrHmdInitConfig, StreamLink,
};
use balvr_sockets::{
    CONTROL_PORT, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT, ProtoControlSocket, SocketConnection,
    StreamSocketConfig, WIRED_CLIENT_HOSTNAME, WIRELESS_CLIENT_HOSTNAME,
};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    net::{IpAddr, Ipv4Addr},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{RecvTimeoutError, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

const RETRY_CONNECT_MIN_INTERVAL: Duration = Duration::from_millis(250);
const AUDIO_DEVICE_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// After the cable is plugged in, keep dialing USB and ignore Wi-Fi this long. The headset
/// spends a few seconds leaving the old stream before it listens again, and a single one-second
/// try loses to mDNS.
const WIRED_SWITCH_WINDOW: Duration = Duration::from_secs(12);
const HANDSHAKE_ACTION_TIMEOUT: Duration = Duration::from_secs(4);
pub const STREAMING_RECV_TIMEOUT: Duration = Duration::from_millis(500);
const REAL_TIME_UPDATE_INTERVAL: Duration = Duration::from_secs(1);

const MAX_UNREAD_PACKETS: usize = 10; // Applies per stream

pub struct VideoPacket {
    pub header: VideoPacketHeader,
    pub payload: Vec<u8>,
    // Local queue metadata, never serialized into VideoPacketHeader.
    pub enqueued_at: Instant,
}

const VIDEO_WRITE_REPORT_INTERVAL: Duration = Duration::from_secs(5);
const VIDEO_WRITE_HISTORY_CAPACITY: usize = 64;

#[derive(Clone, Copy)]
struct VideoWriteCompletion {
    enqueued_at: Instant,
    completed_at: Instant,
}

#[derive(Clone, Copy)]
enum EyeWriteState {
    Pending,
    Succeeded(VideoWriteCompletion),
    Failed,
}

impl EyeWriteState {
    fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }

    fn is_succeeded(self) -> bool {
        matches!(self, Self::Succeeded(_))
    }
}

#[derive(Clone, Copy)]
struct VideoWriteFrame {
    timestamp: Duration,
    eyes: [EyeWriteState; 2],
}

#[derive(Default)]
struct VideoWriteEyeStats {
    succeeded: u64,
    failed: u64,
    write_sum_ms: f64,
    write_max_ms: f64,
    queue_sum_ms: f64,
    queue_max_ms: f64,
}

#[derive(Default)]
struct VideoWriteSkewStats {
    count: u64,
    sum_ms: f64,
    min_ms: f64,
    max_ms: f64,
}

impl VideoWriteSkewStats {
    fn record(&mut self, left: Instant, right: Instant) {
        let skew = if right >= left {
            right.duration_since(left).as_secs_f64() * 1000.0
        } else {
            -left.duration_since(right).as_secs_f64() * 1000.0
        };
        if self.count == 0 {
            self.min_ms = skew;
            self.max_ms = skew;
        } else {
            self.min_ms = self.min_ms.min(skew);
            self.max_ms = self.max_ms.max(skew);
        }
        self.count += 1;
        self.sum_ms += skew;
    }
}

// Owned by the video writer: fixed memory, no new locks or retained packet buffers.
// Completed entries remain in the ring to suppress repeated completion markers.
struct VideoWriteReport {
    start: Instant,
    history: [Option<VideoWriteFrame>; VIDEO_WRITE_HISTORY_CAPACITY],
    next_slot: usize,
    eyes: [VideoWriteEyeStats; 2],
    enqueue_skew: VideoWriteSkewStats,
    completion_skew: VideoWriteSkewStats,
    evicted_unmatched: u64,
    duplicates: u64,
    invalid_eyes: u64,
}

impl VideoWriteReport {
    fn new(start: Instant) -> Self {
        Self {
            start,
            history: [None; VIDEO_WRITE_HISTORY_CAPACITY],
            next_slot: 0,
            eyes: std::array::from_fn(|_| VideoWriteEyeStats::default()),
            enqueue_skew: VideoWriteSkewStats::default(),
            completion_skew: VideoWriteSkewStats::default(),
            evicted_unmatched: 0,
            duplicates: 0,
            invalid_eyes: 0,
        }
    }

    fn record(
        &mut self,
        timestamp: Duration,
        eye: u8,
        enqueued_at: Instant,
        write_started: Instant,
        completed_at: Instant,
        succeeded: bool,
    ) {
        let eye = usize::from(eye);
        if eye >= self.eyes.len() {
            self.invalid_eyes += 1;
            return;
        }
        let slot = (0..VIDEO_WRITE_HISTORY_CAPACITY)
            .map(|offset| {
                (self.next_slot + VIDEO_WRITE_HISTORY_CAPACITY - 1 - offset)
                    % VIDEO_WRITE_HISTORY_CAPACITY
            })
            .find(|&idx| self.history[idx].is_some_and(|frame| frame.timestamp == timestamp))
            .unwrap_or_else(|| {
                let slot = self.next_slot;
                self.next_slot = (slot + 1) % VIDEO_WRITE_HISTORY_CAPACITY;
                if let Some(frame) = self.history[slot]
                    && frame.eyes[0].is_succeeded() != frame.eyes[1].is_succeeded()
                    && (frame.eyes[0].is_pending() || frame.eyes[1].is_pending())
                {
                    self.evicted_unmatched += 1;
                }
                self.history[slot] = Some(VideoWriteFrame {
                    timestamp,
                    eyes: [EyeWriteState::Pending; 2],
                });
                slot
            });
        let frame = self.history[slot].as_mut().unwrap();
        if !frame.eyes[eye].is_pending() {
            self.duplicates += 1;
            // Still account for a failed duplicate write, never turn it into a success.
            if !succeeded {
                self.eyes[eye].failed += 1;
            }
            return;
        }
        let stats = &mut self.eyes[eye];
        if !succeeded {
            frame.eyes[eye] = EyeWriteState::Failed;
            stats.failed += 1;
            return;
        }
        stats.succeeded += 1;
        let write_ms = completed_at.duration_since(write_started).as_secs_f64() * 1000.0;
        let queue_ms = completed_at.duration_since(enqueued_at).as_secs_f64() * 1000.0;
        stats.write_sum_ms += write_ms;
        stats.write_max_ms = stats.write_max_ms.max(write_ms);
        stats.queue_sum_ms += queue_ms;
        stats.queue_max_ms = stats.queue_max_ms.max(queue_ms);
        frame.eyes[eye] = EyeWriteState::Succeeded(VideoWriteCompletion {
            enqueued_at,
            completed_at,
        });
        if let [
            EyeWriteState::Succeeded(left),
            EyeWriteState::Succeeded(right),
        ] = frame.eyes
        {
            self.enqueue_skew
                .record(left.enqueued_at, right.enqueued_at);
            self.completion_skew
                .record(left.completed_at, right.completed_at);
        }
    }

    fn report_if_due(&mut self, now: Instant) {
        let elapsed = now.duration_since(self.start);
        if elapsed < VIDEO_WRITE_REPORT_INTERVAL {
            return;
        }
        let pending_unmatched = self
            .history
            .iter()
            .flatten()
            .filter(|frame| {
                frame.eyes[0].is_succeeded() != frame.eyes[1].is_succeeded()
                    && (frame.eyes[0].is_pending() || frame.eyes[1].is_pending())
            })
            .count();
        let [left, right] = &self.eyes;
        let left_count = left.succeeded.max(1) as f64;
        let right_count = right.succeeded.max(1) as f64;
        let pair_count = self.completion_skew.count.max(1) as f64;
        info!(
            "Per-eye socket completion over {:.1} s (final packets only; OS handoff, not USB \
            delivery): L ok/err={}/{}, R ok/err={}/{}; successful write-call ms avg/max \
            L={:.3}/{:.3} R={:.3}/{:.3} (includes writer-lock wait); successful \
            enqueue-to-completion ms avg/max L={:.3}/{:.3} R={:.3}/{:.3}; \
            timestamp-matched pairs={}; signed R-L ms \
            avg/min/max enqueue={:.3}/{:.3}/{:.3}, completion={:.3}/{:.3}/{:.3}; \
            pending unmatched={}, evicted unmatched={}, duplicate finals={}, invalid eyes={}",
            elapsed.as_secs_f64(),
            left.succeeded,
            left.failed,
            right.succeeded,
            right.failed,
            left.write_sum_ms / left_count,
            left.write_max_ms,
            right.write_sum_ms / right_count,
            right.write_max_ms,
            left.queue_sum_ms / left_count,
            left.queue_max_ms,
            right.queue_sum_ms / right_count,
            right.queue_max_ms,
            self.completion_skew.count,
            self.enqueue_skew.sum_ms / pair_count,
            self.enqueue_skew.min_ms,
            self.enqueue_skew.max_ms,
            self.completion_skew.sum_ms / pair_count,
            self.completion_skew.min_ms,
            self.completion_skew.max_ms,
            pending_unmatched,
            self.evicted_unmatched,
            self.duplicates,
            self.invalid_eyes,
        );
        self.start = now;
        self.eyes = std::array::from_fn(|_| VideoWriteEyeStats::default());
        self.enqueue_skew = VideoWriteSkewStats::default();
        self.completion_skew = VideoWriteSkewStats::default();
        self.evicted_unmatched = 0;
        self.duplicates = 0;
        self.invalid_eyes = 0;
    }
}

fn align32(value: f32) -> u32 {
    ((value / 32.).floor() * 32.) as u32
}

#[inline]
fn is_streaming_flag(flag: &AtomicBool) -> bool {
    flag.load(Ordering::Acquire)
}

/// The refresh rate the client supports that is closest to `preferred`, or `None` when the client
/// reports no positive finite refresh rates.
pub(crate) fn closest_refresh_rate(supported: &[f32], preferred: f32) -> Option<f32> {
    let mut best_match = None;
    let mut min_diff = f32::MAX;
    for &rate in supported {
        if !rate.is_finite() || rate <= 0.0 {
            continue;
        }
        let diff = (rate - preferred).abs();
        if diff < min_diff {
            best_match = Some(rate);
            min_diff = diff;
        }
    }

    best_match
}

/// Moves a running stream from `old_rate` to `new_rate`, one of the client's supported rates.
/// Returns false when the client cannot be reached, which the connection's own checks turn into
/// a disconnection.
///
/// The client is told first so its display is already at the new rate when the server starts
/// producing frames for it; a client that is ahead of the server only shows a repeated frame.
fn change_streaming_refresh_rate(
    ctx: &ConnectionContext,
    control_sender: &Mutex<balvr_sockets::ControlSocketSender<ServerControlPacket>>,
    old_rate: f32,
    new_rate: f32,
) -> bool {
    info!("Changing the refresh rate from {old_rate}Hz to {new_rate}Hz without reconnecting");

    if let Err(e) = control_sender
        .lock()
        .send(&ServerControlPacket::RefreshRateChanged(new_rate))
    {
        info!("Cannot send the new refresh rate to the client: {e:?}");
        return false;
    }

    let frame_interval = Duration::from_secs_f32(1.0 / new_rate);
    if let Some(stats) = &mut *ctx.statistics_manager.write() {
        stats.set_frame_interval(frame_interval);
        ctx.cached_tracker_pose_offset_ns.store(
            u64::try_from(stats.tracker_pose_time_offset().as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
    ctx.bitrate_manager.lock().set_framerate(new_rate);
    ctx.dashboard_status.lock().report_refresh_rate(new_rate);

    // The next SteamVR launch advertises the last rate used. The rate is not part of the restart
    // hash, so this never restarts SteamVR.
    if crate::streamer_kind() == StreamerKind::SteamVr {
        SESSION_MANAGER
            .write()
            .session_mut()
            .steamvr_hmd_init_config
            .refresh_rate = new_rate as _;
    }

    ctx.events_sender
        .send(ServerCoreEvent::RefreshRateChanged(new_rate))
        .ok();

    true
}

/// Align one center coordinate using the same rule for static and gaze-driven foveation.
pub fn align_foveation_center_shift(center_shift: f32, edge_size: f32, edge_ratio: f32) -> f32 {
    if !center_shift.is_finite()
        || !edge_size.is_finite()
        || !edge_ratio.is_finite()
        || edge_size <= 0.0
        || edge_ratio <= 0.0
    {
        return 0.0;
    }

    let step = edge_ratio * 2.0 / edge_size;
    if !step.is_finite() || step >= 1.0 {
        return 0.0;
    }

    // Reserve one alignment step on each edge to avoid singular inverse coefficients.
    // Do not replace this with division by `step`: f32 rounding can change the ceiling.
    let aligned =
        (center_shift * edge_size / (edge_ratio * 2.0)).ceil() * (edge_ratio * 2.0) / edge_size;

    aligned.clamp(-1.0 + step, 1.0 - step)
}

// SteamVR has to restart for these: the headset's render target, the GPU the D3D device was
// created on, and the controllers registered once at driver start. The refresh rate is absent
// on purpose. It is applied on every connect. Body tracking is absent too: its trackers register
// with SteamVR the first time they are tracked.
pub fn compute_restart_settings_hash(
    steamvr_hmd_init_config: &SteamvrHmdInitConfig,
    settings: &Settings,
) -> u64 {
    let mut controller_is_tracker = false;
    let mut controller_profile: i32 = 0;
    let mut use_separate_hand_trackers = false;
    let controllers_enabled = if let Switch::Enabled(config) = &settings.headset.controllers {
        controller_is_tracker =
            matches!(config.emulation_mode, ControllersEmulationMode::ViveTracker);
        controller_profile = match config.emulation_mode {
            ControllersEmulationMode::RiftSTouch => 0,
            ControllersEmulationMode::Quest1Touch => 1,
            ControllersEmulationMode::Quest2Touch => 2,
            ControllersEmulationMode::Quest3Plus => 3,
            ControllersEmulationMode::QuestPro => 4,
            ControllersEmulationMode::Pico4 => 10,
            ControllersEmulationMode::ValveIndex => 20,
            ControllersEmulationMode::ViveWand => 40,
            ControllersEmulationMode::ViveTracker => 41,
            ControllersEmulationMode::PSVR2Sense => 60,
            ControllersEmulationMode::Custom { .. } => 500,
        };
        use_separate_hand_trackers = config
            .hand_skeleton
            .as_option()
            .is_some_and(|c| c.steamvr_input_2_0);
        true
    } else {
        false
    };

    let dbg = &settings.extra.logging.debug_groups;

    let mut h = DefaultHasher::new();

    // Negotiated fields (persisted in SteamvrHmdInitConfig). The refresh rate is deliberately
    // absent: it is applied on every connect and does not need a SteamVR restart.
    steamvr_hmd_init_config.eye_resolution_width.hash(&mut h);
    steamvr_hmd_init_config.eye_resolution_height.hash(&mut h);
    steamvr_hmd_init_config
        .target_eye_resolution_width
        .hash(&mut h);
    steamvr_hmd_init_config
        .target_eye_resolution_height
        .hash(&mut h);
    settings.video.adapter_index.hash(&mut h);
    settings.headset.tracking_ref_only.hash(&mut h);
    settings.headset.enable_vive_tracker_proxy.hash(&mut h);
    // Controllers
    controllers_enabled.hash(&mut h);
    controller_is_tracker.hash(&mut h);
    controller_profile.hash(&mut h);
    use_separate_hand_trackers.hash(&mut h);
    // The HMD declares eye gaze support once, when SteamVR activates it.
    settings.headset.eye_tracking.game_eye_gaze.hash(&mut h);
    // Debug groups. The filter copies these once at startup, so they still restart SteamVR.
    dbg.server_impl.hash(&mut h);
    dbg.client_impl.hash(&mut h);
    dbg.server_core.hash(&mut h);
    dbg.client_core.hash(&mut h);
    dbg.connection.hash(&mut h);
    dbg.sockets.hash(&mut h);
    dbg.server_gfx.hash(&mut h);
    dbg.client_gfx.hash(&mut h);
    dbg.encoder.hash(&mut h);
    dbg.decoder.hash(&mut h);

    h.finish()
}

struct FoveationHash {
    enabled: bool,
    eye_tracking: bool,
    center_size: [f32; 2],
    center_shift: [f32; 2],
    edge_ratio: [f32; 2],
}

fn foveation_hash(settings: &Settings) -> FoveationHash {
    if let Switch::Enabled(config) = &settings.video.foveated_encoding {
        FoveationHash {
            enabled: true,
            eye_tracking: settings.headset.eye_tracking.foveated_encoding,
            center_size: config.center_size,
            center_shift: config.center_shift,
            edge_ratio: config.edge_ratio,
        }
    } else {
        FoveationHash {
            enabled: false,
            eye_tracking: false,
            center_size: [0.0, 0.0],
            center_shift: [0.0, 0.0],
            edge_ratio: [0.0, 0.0],
        }
    }
}

fn hash_foveation(foveation: &FoveationHash, hasher: &mut DefaultHasher) {
    foveation.enabled.hash(hasher);
    foveation.eye_tracking.hash(hasher);
    foveation.center_size[0].to_bits().hash(hasher);
    foveation.center_size[1].to_bits().hash(hasher);
    foveation.center_shift[0].to_bits().hash(hasher);
    foveation.center_shift[1].to_bits().hash(hasher);
    foveation.edge_ratio[0].to_bits().hash(hasher);
    foveation.edge_ratio[1].to_bits().hash(hasher);
}

/// Encoder knobs shared by the VR and desktop stream hashes: presets, rate control, bit depth,
/// gamma, and HDR handling.
pub(crate) fn hash_encoder_config(enc: &EncoderConfig, h: &mut DefaultHasher) {
    let nvenc = &enc.nvenc;
    (enc.h264_profile as u32).hash(h);
    (enc.rate_control_mode as u32).hash(h);
    enc.filler_data.hash(h);
    (enc.entropy_coding as u32).hash(h);
    (enc.quality_preset as u32).hash(h);
    enc.enable_vbaq.hash(h);
    enc.use_10bit.hash(h);
    enc.encoding_gamma.map(f32::to_bits).hash(h);
    enc.software.force_software_encoding.hash(h);
    enc.software.thread_count.hash(h);
    (enc.pyrowave_chroma as u8).hash(h);
    enc.hdr.enable.hash(h);
    enc.hdr.force_hdr_srgb_correction.hash(h);
    enc.hdr.clamp_hdr_extended_range.hash(h);
    enc.amf.hash(h);
    (nvenc.quality_preset as u32).hash(h);
    (nvenc.tuning_preset as u32).hash(h);
    (nvenc.multi_pass as u32).hash(h);
    (nvenc.adaptive_quantization_mode as u32).hash(h);
    nvenc.low_delay_key_frame_scale.hash(h);
    nvenc.refresh_rate.hash(h);
    nvenc.enable_intra_refresh.hash(h);
    nvenc.intra_refresh_period.hash(h);
    nvenc.intra_refresh_count.hash(h);
    nvenc.max_num_ref_frames.hash(h);
    nvenc.gop_length.hash(h);
    nvenc.p_frame_strategy.hash(h);
    nvenc.rate_control_mode.hash(h);
    nvenc.rc_buffer_size.hash(h);
    nvenc.rc_initial_delay.hash(h);
    nvenc.rc_max_bitrate.hash(h);
    nvenc.rc_average_bitrate.hash(h);
    nvenc.enable_weighted_prediction.hash(h);
}

/// Encoder and picture settings. Changing these rebuilds the encoder. It does not restart SteamVR.
pub fn compute_stream_settings_hash(settings: &Settings) -> u64 {
    let foveation = foveation_hash(settings);

    let mut h = DefaultHasher::new();
    (settings.video.preferred_codec as u8).hash(&mut h);
    hash_encoder_config(&settings.video.encoder_config, &mut h);
    settings
        .video
        .foveal_chroma_inset
        .as_option()
        .map(|config| (config.size, config.bitrate_mbps))
        .hash(&mut h);
    hash_foveation(&foveation, &mut h);
    // Slider values stay out. Only the on/off switch changes the correction pass.
    settings.video.color_correction.enabled().hash(&mut h);
    settings.connection.minimum_idr_interval_ms.hash(&mut h);
    settings.video.bitrate.image_corruption_fix.hash(&mut h);
    h.finish()
}

/// Codec, foveation, HDR, and 10-bit. The decoder is set up for these at connect time, so a change
/// reconnects the headset. Encoder knobs (presets, QP, GOP, rate control) stay out.
pub fn compute_bitstream_contract_hash(settings: &Settings) -> u64 {
    let enc = &settings.video.encoder_config;
    let foveation = foveation_hash(settings);
    let mut h = DefaultHasher::new();
    (settings.video.preferred_codec as u8).hash(&mut h);
    (enc.h264_profile as u32).hash(&mut h);
    enc.use_10bit.hash(&mut h);
    enc.encoding_gamma.map(f32::to_bits).hash(&mut h);
    enc.hdr.enable.hash(&mut h);
    hash_foveation(&foveation, &mut h);
    settings
        .video
        .foveal_chroma_inset
        .as_option()
        .map(|config| config.size)
        .hash(&mut h);
    h.finish()
}

/// Resolution, HDR, 10-bit, color-correction enable, and foveation. These change the composition
/// target, so the frame renderer has to be built again. Color-correction sliders are not included.
pub fn compute_frame_pipeline_hash(
    render_width: u32,
    render_height: u32,
    enable_hdr: bool,
    use_10bit: bool,
    enable_color_correction: bool,
    settings: &Settings,
) -> u64 {
    let foveation = foveation_hash(settings);
    let mut h = DefaultHasher::new();
    render_width.hash(&mut h);
    render_height.hash(&mut h);
    enable_hdr.hash(&mut h);
    use_10bit.hash(&mut h);
    enable_color_correction.hash(&mut h);
    settings
        .video
        .grain_filter
        .as_option()
        .map(|filter| filter.threshold.to_bits())
        .hash(&mut h);
    hash_foveation(&foveation, &mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::{
        VIDEO_WRITE_HISTORY_CAPACITY, VideoWriteReport, closest_refresh_rate,
        compute_bitstream_contract_hash, compute_restart_settings_hash,
        compute_stream_settings_hash,
    };
    use balvr_session::{
        PerformanceLevel, SessionConfig, SteamvrHmdInitConfig, settings_schema::Switch,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn performance_level_does_not_change_restart_hash() {
        let base = SessionConfig::default().to_settings();
        let init = SteamvrHmdInitConfig::default();
        let base_hash = compute_restart_settings_hash(&init, &base);

        let mut performance = base.clone();
        performance.headset.performance_level.cpu = Switch::Enabled(PerformanceLevel::PowerSavings);
        performance.headset.performance_level.gpu = Switch::Disabled;
        let performance_hash = compute_restart_settings_hash(&init, &performance);
        assert_eq!(performance_hash, base_hash);

        let mut adapter = base;
        adapter.video.adapter_index = adapter.video.adapter_index.wrapping_add(1);
        let adapter_hash = compute_restart_settings_hash(&init, &adapter);
        assert_ne!(adapter_hash, base_hash);
    }

    #[test]
    fn refresh_rate_does_not_change_restart_hash_but_resolution_does() {
        let settings = SessionConfig::default().to_settings();
        let init = SteamvrHmdInitConfig::default();
        let base_hash = compute_restart_settings_hash(&init, &settings);

        let mut faster = init.clone();
        faster.refresh_rate = init.refresh_rate + 18;
        assert_eq!(compute_restart_settings_hash(&faster, &settings), base_hash);

        let mut wider = init;
        wider.eye_resolution_width += 32;
        assert_ne!(compute_restart_settings_hash(&wider, &settings), base_hash);
    }

    #[test]
    fn body_tracking_does_not_change_restart_hash() {
        let settings = SessionConfig::default().to_settings();
        let init = SteamvrHmdInitConfig::default();
        let base_hash = compute_restart_settings_hash(&init, &settings);

        let mut off = settings.clone();
        off.headset.body_tracking = Switch::Disabled;
        assert_eq!(compute_restart_settings_hash(&init, &off), base_hash);

        let mut osc = settings;
        if let Switch::Enabled(config) = &mut osc.headset.body_tracking {
            config.sink = balvr_session::BodyTrackingSinkConfig::VrchatBodyOsc { port: 9000 };
        }
        assert_eq!(compute_restart_settings_hash(&init, &osc), base_hash);
    }

    #[test]
    fn encoder_preset_changes_the_stream_hash_and_not_the_steamvr_hash() {
        let settings = SessionConfig::default().to_settings();
        let init = SteamvrHmdInitConfig::default();
        let steamvr_hash = compute_restart_settings_hash(&init, &settings);
        let stream_hash = compute_stream_settings_hash(&settings);
        let contract_hash = compute_bitstream_contract_hash(&settings);

        let mut preset = settings.clone();
        preset.video.encoder_config.nvenc.quality_preset =
            balvr_session::EncoderQualityPresetNvidia::P7;
        assert_eq!(compute_restart_settings_hash(&init, &preset), steamvr_hash);
        assert_ne!(compute_stream_settings_hash(&preset), stream_hash);
        // A preset does not change the picture the decoder was set up for.
        assert_eq!(compute_bitstream_contract_hash(&preset), contract_hash);

        let mut codec = settings;
        codec.video.preferred_codec = match codec.video.preferred_codec {
            balvr_session::CodecType::Hevc => balvr_session::CodecType::H264,
            _ => balvr_session::CodecType::Hevc,
        };
        assert_eq!(compute_restart_settings_hash(&init, &codec), steamvr_hash);
        assert_ne!(compute_stream_settings_hash(&codec), stream_hash);
        assert_ne!(compute_bitstream_contract_hash(&codec), contract_hash);
    }

    #[test]
    fn transport_step_switches_without_a_second_stream() {
        use super::{TransportStep, transport_step};

        // USB is ready while Wi-Fi is streaming: drop Wi-Fi, then the next pass connects wired.
        assert_eq!(
            transport_step(true, true, false, true, true, true),
            TransportStep::DisconnectCurrent
        );
        // The USB window ended without a USB stream. Leave the Wi-Fi stream up instead of
        // dropping it every pass.
        assert_eq!(
            transport_step(true, true, false, true, true, false),
            TransportStep::Wait
        );
        // The cable just appeared but adb cannot use it yet (unauthorized, client not
        // installed). Do not drop a working Wi-Fi stream for a USB link that cannot connect.
        assert_eq!(
            transport_step(true, false, false, true, true, true),
            TransportStep::Wait
        );
        // USB dropped, or the wired switch was turned off, while the cable stream is up.
        assert_eq!(
            transport_step(true, false, true, false, true, true),
            TransportStep::DisconnectCurrent
        );
        assert_eq!(
            transport_step(false, false, true, false, true, true),
            TransportStep::DisconnectCurrent
        );
        // Already on the cable, and the cable is still there. Do not open Wi-Fi beside it.
        assert_eq!(
            transport_step(true, true, true, false, true, true),
            TransportStep::Wait
        );
        // Disconnect is still finishing. Do not start another handshake yet.
        assert_eq!(
            transport_step(true, true, false, false, true, true),
            TransportStep::Wait
        );
        // Nothing is connected. Prefer the cable when it is ready, otherwise look for Wi-Fi
        // even if the wired entry is enabled and the headset is unplugged.
        assert_eq!(
            transport_step(true, true, false, false, false, false),
            TransportStep::ConnectWired
        );
        assert_eq!(
            transport_step(true, false, false, false, false, false),
            TransportStep::ConnectWireless
        );
        assert_eq!(
            transport_step(false, false, false, false, false, false),
            TransportStep::ConnectWireless
        );
        // Inside the USB window the client may still look paused from leaving Wi-Fi. Keep
        // dialing USB instead of letting Wi-Fi reconnect first.
        assert_eq!(
            transport_step(true, false, false, false, false, true),
            TransportStep::ConnectWired
        );
    }

    #[test]
    fn usb_is_retried_whenever_it_becomes_available() {
        use super::{WIRED_SWITCH_WINDOW, WiredAttempt, WiredPreference};

        let start = Instant::now();
        let mut attempt = WiredAttempt::new();

        // Plugged in while streaming on Wi-Fi: USB only for the window, then give up and leave
        // Wi-Fi alone.
        assert_eq!(
            attempt.observe(false, false, false, true, start),
            WiredPreference::Wifi
        );
        assert_eq!(
            attempt.observe(true, false, false, true, start),
            WiredPreference::Wired
        );
        assert_eq!(
            attempt.observe(true, false, false, true, start + Duration::from_secs(11)),
            WiredPreference::Wired
        );
        assert_eq!(
            attempt.observe(true, false, false, true, start + WIRED_SWITCH_WINDOW),
            WiredPreference::GaveUp
        );
        assert_eq!(
            attempt.observe(true, false, false, true, start + Duration::from_secs(20)),
            WiredPreference::Wifi
        );

        // The client on the cable becomes ready later (adb prompt accepted, app started):
        // try USB again without a replug.
        let ready = start + Duration::from_secs(30);
        assert_eq!(
            attempt.observe(true, true, false, true, ready),
            WiredPreference::Wired
        );
        // Ready against a live Wi-Fi stream, but never connected: one window, then Wi-Fi is left
        // alone again.
        assert_eq!(
            attempt.observe(true, true, false, false, ready + WIRED_SWITCH_WINDOW),
            WiredPreference::GaveUp
        );
        assert!(attempt.exhausted_against_wifi());
        assert_eq!(
            attempt.observe(true, true, false, true, ready + Duration::from_secs(20)),
            WiredPreference::Wifi
        );

        // A USB stream ends with the cable still in (headset slept, app restarted). USB gets
        // the next window, so Wi-Fi cannot take over first.
        let streamed = start + Duration::from_secs(60);
        assert_eq!(
            attempt.observe(true, true, true, false, streamed),
            WiredPreference::Wifi
        );
        assert_eq!(
            attempt.observe(true, false, false, false, streamed + Duration::from_secs(1)),
            WiredPreference::Wired
        );

        // Unplugged: Wi-Fi right away, and the next plug-in opens a new window.
        let unplugged = start + Duration::from_secs(90);
        assert_eq!(
            attempt.observe(false, false, false, false, unplugged),
            WiredPreference::Wifi
        );
        assert_eq!(
            attempt.observe(
                true,
                false,
                false,
                false,
                unplugged + Duration::from_secs(1)
            ),
            WiredPreference::Wired
        );
    }

    #[test]
    fn usb_window_exhausted_while_asleep_retries_when_wifi_connects() {
        use super::{WIRED_SWITCH_WINDOW, WiredAttempt, WiredPreference};

        let start = Instant::now();
        let mut attempt = WiredAttempt::new();

        // Headset sits asleep on the desk over USB (process running, so wired_ready is true,
        // nothing streaming on either link). The initial window expires while idle.
        assert_eq!(
            attempt.observe(true, true, false, false, start),
            WiredPreference::Wired
        );
        assert_eq!(
            attempt.observe(true, true, false, false, start + WIRED_SWITCH_WINDOW),
            WiredPreference::GaveUp
        );
        assert!(!attempt.exhausted_against_wifi());
        assert_eq!(
            attempt.observe(true, true, false, false, start + Duration::from_secs(20)),
            WiredPreference::Wifi
        );

        // User puts on the headset later and Wi-Fi happens to connect first. Because USB was
        // only ever tried while the headset was asleep, open one switch window to move to USB.
        let woke = start + Duration::from_secs(120);
        assert_eq!(
            attempt.observe(true, true, false, true, woke),
            WiredPreference::Wired
        );

        // If USB genuinely fails during this live window (e.g., broken forward or a second
        // headset on Wi-Fi), exhaust against Wi-Fi so Wi-Fi is left alone after reconnecting.
        assert_eq!(
            attempt.observe(true, true, false, false, woke + WIRED_SWITCH_WINDOW),
            WiredPreference::GaveUp
        );
        assert!(attempt.exhausted_against_wifi());
        assert_eq!(
            attempt.observe(true, true, false, true, woke + Duration::from_secs(20)),
            WiredPreference::Wifi
        );
    }

    #[test]
    fn wired_ready_flicker_during_wifi_switch_does_not_downgrade_scope() {
        use super::{WIRED_SWITCH_WINDOW, WiredAttempt, WiredPreference};

        let start = Instant::now();
        let mut attempt = WiredAttempt::new();

        // Cable plugged in while Wi-Fi is streaming and USB is ready.
        assert_eq!(
            attempt.observe(true, true, false, true, start),
            WiredPreference::Wired
        );
        // Wi-Fi drops and wired_ready momentarily flickers false -> true.
        assert_eq!(
            attempt.observe(true, false, false, false, start + Duration::from_secs(1)),
            WiredPreference::Wired
        );
        let flicker_back = start + Duration::from_secs(2);
        assert_eq!(
            attempt.observe(true, true, false, false, flicker_back),
            WiredPreference::Wired
        );
        // Window expires without USB connecting: must still be exhausted against Wi-Fi.
        assert_eq!(
            attempt.observe(true, true, false, false, flicker_back + WIRED_SWITCH_WINDOW),
            WiredPreference::GaveUp
        );
        assert!(attempt.exhausted_against_wifi());
        assert_eq!(
            attempt.observe(
                true,
                true,
                false,
                true,
                flicker_back + WIRED_SWITCH_WINDOW + Duration::from_secs(1),
            ),
            WiredPreference::Wifi
        );
    }

    #[test]
    fn forgotten_wifi_fallback_stays_forgotten_until_replug() {
        use super::{RETRY_CONNECT_MIN_INTERVAL, WifiFallbackProbe};

        let mut now = Instant::now();
        let mut probe = WifiFallbackProbe::default();
        assert!(!probe.probe_if_due(now, false, false));
        // Wi-Fi off at plug-in: first probe is immediate, then throttled by RETRY_CONNECT_MIN_INTERVAL.
        assert!(probe.probe_if_due(now, true, false));
        assert!(!probe.probe_if_due(now, true, false));
        now += RETRY_CONNECT_MIN_INTERVAL;
        assert!(probe.probe_if_due(now, true, false));
        probe.mark_saved();
        now += RETRY_CONNECT_MIN_INTERVAL;
        assert!(!probe.probe_if_due(now, true, true));
        // Forget in the dashboard while plugged in.
        assert!(!probe.probe_if_due(now, true, false));
        assert!(!probe.probe_if_due(now + RETRY_CONNECT_MIN_INTERVAL, true, false));
        // Replug resets throttle and saves it again immediately.
        assert!(!probe.probe_if_due(now, false, false));
        assert!(probe.probe_if_due(now, true, false));
    }

    #[test]
    fn wired_mode_saves_a_separate_wireless_client() {
        use super::{discovery_is_wired_headset, plan_wireless_fallback};
        use balvr_common::ConnectionState;
        use balvr_session::ClientConnectionConfig;
        use balvr_sockets::{WIRED_CLIENT_HOSTNAME, WIRELESS_CLIENT_HOSTNAME};
        use std::collections::HashMap;

        fn client(name: &str, ips: &[&str]) -> ClientConnectionConfig {
            ClientConnectionConfig {
                display_name: name.into(),
                current_ip: None,
                manual_ips: ips.iter().filter_map(|ip| ip.parse().ok()).collect(),
                trusted: true,
                connection_state: ConnectionState::Disconnected,
            }
        }

        let wired = client("Wired", &[]);
        let mut clients = HashMap::from([(WIRED_CLIENT_HOSTNAME.to_owned(), wired)]);
        let planned = plan_wireless_fallback(&clients, None, "192.168.1.42".parse().unwrap());
        assert_eq!(planned.hostname, WIRELESS_CLIENT_HOSTNAME);
        assert!(planned.add && planned.remember && planned.set_display_name);
        assert!(!planned.set_ips);

        clients.insert(
            WIRELESS_CLIENT_HOSTNAME.to_owned(),
            client("Wireless", &["192.168.1.42"]),
        );
        let same = plan_wireless_fallback(
            &clients,
            Some(WIRELESS_CLIENT_HOSTNAME),
            "192.168.1.42".parse().unwrap(),
        );
        assert!(!same.remember && !same.add && !same.set_ips);

        let moved = plan_wireless_fallback(
            &clients,
            Some(WIRELESS_CLIENT_HOSTNAME),
            "192.168.1.50".parse().unwrap(),
        );
        assert!(moved.set_ips && !moved.add);
        assert_eq!(moved.hostname, WIRELESS_CLIENT_HOSTNAME);

        let mut named = HashMap::from([(
            "1234.client.local.".to_owned(),
            client("Pico", &["10.0.0.5"]),
        )]);
        let adopted = plan_wireless_fallback(&named, None, "10.0.0.8".parse().unwrap());
        assert_eq!(adopted.hostname, "1234.client.local.");
        assert!(adopted.remember && adopted.set_ips && !adopted.add);

        named.insert(WIRED_CLIENT_HOSTNAME.to_owned(), client("Wired", &[]));
        named.insert(
            "other.client.local.".to_owned(),
            client("Other", &["10.0.0.9"]),
        );
        let separate = plan_wireless_fallback(&named, None, "10.0.0.8".parse().unwrap());
        assert_eq!(separate.hostname, WIRELESS_CLIENT_HOSTNAME);

        assert!(!discovery_is_wired_headset(None, "1234.client.local."));
        assert!(discovery_is_wired_headset(
            Some(WIRELESS_CLIENT_HOSTNAME),
            "1234.client.local."
        ));
        assert!(discovery_is_wired_headset(
            Some("1234.client.local."),
            "1234.client.local."
        ));
        assert!(!discovery_is_wired_headset(
            Some("1234.client.local."),
            "other.client.local."
        ));
    }

    #[test]
    fn closest_refresh_rate_picks_the_nearest_supported_rate() {
        let supported = [72.0, 90.0, 120.0];
        assert_eq!(closest_refresh_rate(&supported, 90.0), Some(90.0));
        assert_eq!(closest_refresh_rate(&supported, 80.0), Some(72.0));
        assert_eq!(closest_refresh_rate(&supported, 100.0), Some(90.0));
        assert_eq!(closest_refresh_rate(&supported, 60.0), Some(72.0));
        assert_eq!(closest_refresh_rate(&supported, 144.0), Some(120.0));
        assert_eq!(closest_refresh_rate(&[], 90.0), None);
    }

    #[test]
    fn video_write_matches_timestamps_in_either_eye_order_and_ignores_duplicates() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut report = VideoWriteReport::new(start);
        let first = Duration::from_secs(1);
        let second = Duration::from_secs(2);

        report.record(first, 1, at(1), at(2), at(3), true);
        report.record(second, 0, at(4), at(5), at(6), true);
        assert_eq!(report.completion_skew.count, 0);
        report.record(first, 0, at(7), at(8), at(9), true);
        assert_eq!(report.completion_skew.count, 1);
        assert_eq!(report.completion_skew.sum_ms, -6.0);
        assert_eq!(report.enqueue_skew.sum_ms, -6.0);
        report.record(first, 0, at(10), at(11), at(12), true);
        assert_eq!(report.duplicates, 1);
        assert_eq!(report.eyes[0].succeeded, 2);
        assert_eq!(report.completion_skew.count, 1);

        report.record(second, 1, at(10), at(11), at(12), true);
        assert_eq!(report.completion_skew.count, 2);
        assert_eq!(report.completion_skew.sum_ms, 0.0);
        assert_eq!(report.completion_skew.min_ms, -6.0);
        assert_eq!(report.completion_skew.max_ms, 6.0);
        assert_eq!(report.eyes[0].write_sum_ms, 2.0);
        assert_eq!(report.eyes[0].queue_sum_ms, 4.0);
    }

    #[test]
    fn video_write_errors_and_invalid_eyes_never_form_successful_pairs() {
        let start = Instant::now();
        let mut report = VideoWriteReport::new(start);
        let timestamp = Duration::from_secs(1);
        report.record(timestamp, 0, start, start, start, false);
        report.record(timestamp, 1, start, start, start, true);
        report.record(timestamp, 2, start, start, start, true);
        report.record(timestamp, u8::MAX, start, start, start, false);
        // A repeated final marker cannot repair an earlier failed write for this timestamp.
        report.record(timestamp, 0, start, start, start, true);
        assert_eq!(report.eyes[0].failed, 1);
        assert_eq!(report.eyes[0].succeeded, 0);
        assert_eq!(report.eyes[1].succeeded, 1);
        assert_eq!(report.completion_skew.count, 0);
        assert_eq!(report.invalid_eyes, 2);
        assert_eq!(report.duplicates, 1);
    }

    #[test]
    fn video_write_history_is_bounded_and_does_not_pair_evicted_timestamps() {
        let start = Instant::now();
        let mut report = VideoWriteReport::new(start);
        for timestamp in 0..VIDEO_WRITE_HISTORY_CAPACITY {
            report.record(
                Duration::from_nanos(timestamp as u64),
                0,
                start,
                start,
                start,
                true,
            );
        }
        assert_eq!(report.evicted_unmatched, 0);
        assert_eq!(
            report.history.iter().flatten().count(),
            VIDEO_WRITE_HISTORY_CAPACITY
        );
        report.record(Duration::from_secs(1), 0, start, start, start, true);
        assert_eq!(report.evicted_unmatched, 1);
        report.record(Duration::ZERO, 1, start, start, start, true);
        assert_eq!(report.evicted_unmatched, 2);
        assert_eq!(report.completion_skew.count, 0);
        // A still-retained older frame can pair, even after a newer timestamp arrived.
        report.record(Duration::from_nanos(2), 1, start, start, start, true);
        assert_eq!(report.completion_skew.count, 1);
        assert_eq!(report.evicted_unmatched, 2);
    }
}

// Alternate connection trials with manual IPs and clients discovered on the local network
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransportStep {
    /// Drop the stream that is up so the next pass can connect the other way.
    DisconnectCurrent,
    /// A connection is in progress, or the stream that is up is already the one we want.
    Wait,
    ConnectWired,
    ConnectWireless,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WiredPreference {
    /// No USB attempt is pending. Leave a live Wi-Fi stream alone.
    Wifi,
    /// USB just became available. Dial USB, drop Wi-Fi once USB is ready, and do not accept
    /// Wi-Fi yet.
    Wired,
    /// USB did not connect inside the window.
    GaveUp,
}

/// USB wins whenever it becomes available: the cable appears, the client on the cable becomes
/// ready, or a USB stream ends while the cable stays in. Each of those opens a window in which
/// only USB is dialed. A window that ends without a USB stream leaves Wi-Fi alone until USB
/// becomes available again, so a USB link that never connects does not drop Wi-Fi every pass.
///
/// Because `wired_ready` stays true while the headset is asleep with the client process paused,
/// a window that expired while nothing was streaming (`tried_against_wifi == false`) never tested
/// USB against an awake headset. If a Wi-Fi stream later appears while USB is still ready, open
/// one switch window against that live stream before giving up on USB.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SwitchScope {
    Idle,
    AgainstWifi,
}

enum WiredAttempt {
    Absent,
    TryingWindow {
        was_ready: bool,
        scope: SwitchScope,
        until: Instant,
    },
    Exhausted {
        was_ready: bool,
        scope: SwitchScope,
    },
}

impl WiredAttempt {
    fn new() -> Self {
        Self::Absent
    }

    fn exhausted_against_wifi(&self) -> bool {
        matches!(
            *self,
            Self::Exhausted {
                scope: SwitchScope::AgainstWifi,
                ..
            }
        )
    }

    fn observe(
        &mut self,
        device_present: bool,
        wired_ready: bool,
        wired_streaming: bool,
        other_streaming: bool,
        now: Instant,
    ) -> WiredPreference {
        if wired_streaming || !device_present {
            // While USB streams, forget the cable state so the end of the stream with the cable
            // still in opens a new window.
            *self = Self::Absent;
            return WiredPreference::Wifi;
        }

        let live_wifi = wired_ready && other_streaming;
        let escalate = |scope: SwitchScope, against_wifi: bool| {
            if scope == SwitchScope::AgainstWifi || against_wifi {
                SwitchScope::AgainstWifi
            } else {
                SwitchScope::Idle
            }
        };

        match *self {
            Self::Absent => {
                *self = Self::TryingWindow {
                    was_ready: wired_ready,
                    scope: escalate(SwitchScope::Idle, live_wifi),
                    until: now + WIRED_SWITCH_WINDOW,
                };
                WiredPreference::Wired
            }
            Self::TryingWindow {
                was_ready: false,
                scope,
                ..
            } if wired_ready => {
                *self = Self::TryingWindow {
                    was_ready: true,
                    scope: escalate(scope, other_streaming),
                    until: now + WIRED_SWITCH_WINDOW,
                };
                WiredPreference::Wired
            }
            Self::Exhausted {
                was_ready: false, ..
            } if wired_ready => {
                *self = Self::TryingWindow {
                    was_ready: true,
                    scope: escalate(SwitchScope::Idle, other_streaming),
                    until: now + WIRED_SWITCH_WINDOW,
                };
                WiredPreference::Wired
            }
            Self::Exhausted {
                scope: SwitchScope::Idle,
                ..
            } if live_wifi => {
                *self = Self::TryingWindow {
                    was_ready: true,
                    scope: SwitchScope::AgainstWifi,
                    until: now + WIRED_SWITCH_WINDOW,
                };
                WiredPreference::Wired
            }
            Self::TryingWindow { scope, until, .. } if now < until => {
                *self = Self::TryingWindow {
                    was_ready: wired_ready,
                    scope: escalate(scope, live_wifi),
                    until,
                };
                WiredPreference::Wired
            }
            Self::TryingWindow { scope, .. } => {
                *self = Self::Exhausted {
                    was_ready: wired_ready,
                    scope: escalate(scope, live_wifi),
                };
                WiredPreference::GaveUp
            }
            Self::Exhausted { scope, .. } => {
                *self = Self::Exhausted {
                    was_ready: wired_ready,
                    scope,
                };
                WiredPreference::Wifi
            }
        }
    }
}

/// Wired is ADB on localhost (always TCP). Wireless uses the configured stream protocol.
/// Switching replaces the sockets and leaves the encoder and SteamVR running.
///
/// `wired_ready` means adb reports the client process on the cable as running with ports
/// forwarded (it may still be paused while the headset is asleep).
/// `trying_wired` is the USB window: Wi-Fi is dropped only once USB is ready, but USB is dialed
/// even while the client still looks paused from leaving the Wi-Fi stream.
fn transport_step(
    wired_enabled: bool,
    wired_ready: bool,
    wired_streaming: bool,
    other_streaming: bool,
    any_busy: bool,
    trying_wired: bool,
) -> TransportStep {
    if wired_enabled && wired_ready && other_streaming && trying_wired {
        TransportStep::DisconnectCurrent
    } else if wired_streaming && (!wired_enabled || !wired_ready) {
        TransportStep::DisconnectCurrent
    } else if any_busy {
        TransportStep::Wait
    } else if wired_enabled && (wired_ready || trying_wired) {
        TransportStep::ConnectWired
    } else {
        TransportStep::ConnectWireless
    }
}

/// Saves the headset Wi-Fi address once per cable plug-in. Forgetting the saved address in the
/// dashboard holds until the cable is plugged in again.
enum WifiFallbackProbe {
    Pending { next_probe_at: Option<Instant> },
    Saved,
    ForgottenUntilUnplug,
}

impl Default for WifiFallbackProbe {
    fn default() -> Self {
        Self::Pending {
            next_probe_at: None,
        }
    }
}

impl WifiFallbackProbe {
    fn mark_saved(&mut self) {
        *self = Self::Saved;
    }

    fn probe_if_due(
        &mut self,
        now: Instant,
        device_present: bool,
        fallback_in_session: bool,
    ) -> bool {
        if !device_present {
            *self = Self::Pending {
                next_probe_at: None,
            };
            return false;
        }
        if matches!(*self, Self::Saved) && !fallback_in_session {
            *self = Self::ForgottenUntilUnplug;
        }

        match self {
            Self::Pending { next_probe_at } => {
                if next_probe_at.is_none_or(|due| now >= due) {
                    *next_probe_at = Some(now + RETRY_CONNECT_MIN_INTERVAL);
                    true
                } else {
                    false
                }
            }
            Self::Saved | Self::ForgottenUntilUnplug => false,
        }
    }
}

struct WirelessFallbackPlan {
    hostname: String,
    /// The saved hostname does not yet name this client.
    remember: bool,
    add: bool,
    set_ips: bool,
    set_display_name: bool,
}

/// The cable and Wi-Fi are separate client records. While USB is attached, the headset's Wi-Fi
/// address is written onto one wireless record so unplugging can connect without a new trust prompt.
fn plan_wireless_fallback(
    clients: &HashMap<String, ClientConnectionConfig>,
    remembered: Option<&str>,
    ip: IpAddr,
) -> WirelessFallbackPlan {
    let hostname = if let Some(name) = remembered
        && name != WIRED_CLIENT_HOSTNAME
        && clients.contains_key(name)
    {
        name.to_owned()
    } else {
        let mut trusted_wireless: Vec<&String> = clients
            .iter()
            .filter(|(host, client)| host.as_str() != WIRED_CLIENT_HOSTNAME && client.trusted)
            .map(|(host, _)| host)
            .collect();
        trusted_wireless.sort();
        if trusted_wireless.len() == 1 {
            trusted_wireless[0].clone()
        } else {
            WIRELESS_CLIENT_HOSTNAME.to_owned()
        }
    };

    let existing = clients.get(&hostname);
    let ips_match = existing
        .is_some_and(|client| client.manual_ips.len() == 1 && client.manual_ips.contains(&ip));

    WirelessFallbackPlan {
        remember: remembered != Some(hostname.as_str()),
        add: existing.is_none(),
        set_ips: existing.is_some() && !ips_match,
        set_display_name: existing.is_none(),
        hostname,
    }
}

/// `client.wireless` is a placeholder until the headset's own mDNS name is known. With nothing
/// saved (never plugged in, or forgotten in the dashboard) discovery adopts nothing: the fallback
/// only starts from the address read over USB.
fn discovery_is_wired_headset(remembered: Option<&str>, discovered: &str) -> bool {
    match remembered {
        None => false,
        Some(WIRELESS_CLIENT_HOSTNAME) => true,
        Some(name) => name == discovered,
    }
}

fn remember_wireless_address(ip: IpAddr) {
    {
        let manager = SESSION_MANAGER.read();
        let remembered = manager.session().wired_fallback_hostname.clone();
        let plan = plan_wireless_fallback(manager.client_list(), remembered.as_deref(), ip);
        if !plan.remember && !plan.add && !plan.set_ips && !plan.set_display_name {
            return;
        }
    }

    let mut manager = SESSION_MANAGER.write();
    let remembered = manager.session().wired_fallback_hostname.clone();
    let plan = plan_wireless_fallback(manager.client_list(), remembered.as_deref(), ip);
    if !plan.remember && !plan.add && !plan.set_ips && !plan.set_display_name {
        return;
    }

    info!("Wireless fallback for {} is {ip}", plan.hostname);
    if plan.remember {
        manager.session_mut().wired_fallback_hostname = Some(plan.hostname.clone());
    }
    if plan.add {
        manager.update_client_connections(
            plan.hostname.clone(),
            ClientConnectionsAction::AddIfMissing {
                trusted: true,
                manual_ips: vec![ip],
            },
        );
    } else if plan.set_ips {
        manager.update_client_connections(
            plan.hostname.clone(),
            ClientConnectionsAction::SetManualIps(vec![ip]),
        );
    }
    if plan.set_display_name {
        manager.update_client_connections(
            plan.hostname,
            ClientConnectionsAction::SetDisplayName("Wireless".to_owned()),
        );
    }
}

pub fn handshake_loop(ctx: Arc<ConnectionContext>, lifecycle_state: Arc<RwLock<LifecycleState>>) {
    dbg_connection!("handshake_loop: Begin");

    let welcome_socket = match WelcomeSocket::new() {
        Ok(socket) => socket,
        Err(e) => {
            error!("Failed to create discovery socket: {e:?}");
            return;
        }
    };

    let mut wired_connection = None;
    let mut wifi_fallback_probe = WifiFallbackProbe::default();
    let mut wired_attempt = WiredAttempt::new();

    while *lifecycle_state.read() != LifecycleState::ShuttingDown {
        let (wired_enabled, wired_streaming, other_streaming, any_busy) = {
            let session = SESSION_MANAGER.read();
            let mut wired_enabled = false;
            let mut wired_streaming = false;
            let mut other_streaming = false;
            let mut any_busy = false;
            for (hostname, info) in session.client_list() {
                let wired = hostname.as_str() == WIRED_CLIENT_HOSTNAME;
                if wired {
                    wired_enabled = true;
                }
                let busy = !matches!(info.connection_state, ConnectionState::Disconnected);
                any_busy |= busy;
                if info.connection_state == ConnectionState::Streaming {
                    if wired {
                        wired_streaming = true;
                    } else {
                        other_streaming = true;
                    }
                }
            }
            (wired_enabled, wired_streaming, other_streaming, any_busy)
        };

        dbg_connection!("handshake_loop: Try connect to wired device");

        let mut wired_ready = false;
        // Device presence, not "the client activity is resumed". The headset looks paused for a
        // few seconds while it leaves Wi-Fi, and that must not cancel a USB switch.
        let mut device_present = wired_enabled && wired_streaming;
        if wired_enabled && wired_streaming {
            // The forwarded video owns this USB link. Another adb command stalls it. The sockets
            // closing is what shows the cable was unplugged.
            wired_ready = true;
        } else if wired_enabled {
            // Make sure the wired connection is created once and kept alive
            let wired_connection = if let Some(connection) = &wired_connection {
                connection
            } else {
                let connection = match WiredConnection::new(
                    FILESYSTEM_LAYOUT.get().unwrap(),
                    |downloaded, maybe_total| {
                        if let Some(total) = maybe_total {
                            balvr_events::send_event(EventType::Adb(AdbEvent {
                                download_progress: downloaded as f32 / total as f32,
                            }));
                        };
                    },
                ) {
                    Ok(connection) => connection,
                    Err(e) => {
                        error!("{e:?}");
                        thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                        continue;
                    }
                };

                wired_connection = Some(connection);

                wired_connection.as_ref().unwrap()
            };

            let stream_port;
            let client_type;
            let client_autolaunch;
            {
                let session_manager_lock = SESSION_MANAGER.read();
                let connection = &session_manager_lock.settings().connection;
                stream_port = connection.stream_port;
                client_type = connection.wired_client_type.clone();
                client_autolaunch = connection.wired_client_autolaunch.as_option().cloned();
            }

            match wired_connection.setup(CONTROL_PORT, stream_port, &client_type, client_autolaunch)
            {
                Ok(WiredConnectionStatus::Ready) => wired_ready = true,
                Ok(WiredConnectionStatus::NoDevice) => {
                    dbg_connection!("handshake_loop: No wired devices found");
                }
                Ok(WiredConnectionStatus::AuthorizationNeeded) => {
                    warn!("Allow USB debugging in the headset to enable the wired connection");
                }
                Ok(WiredConnectionStatus::NotReady(_reason)) => {
                    dbg_connection!("handshake_loop: Wired connection not ready: {_reason}");
                }
                // Unauthorized or offline adb fails here. USB is not usable, so fall through
                // and let Wi-Fi connect.
                Err(e) => error!("{e:?}"),
            }
            device_present = wired_connection.device_present();

            let fallback_in_session = SESSION_MANAGER
                .read()
                .session()
                .wired_fallback_hostname
                .is_some();
            if wifi_fallback_probe.probe_if_due(Instant::now(), device_present, fallback_in_session)
            {
                match wired_connection.wifi_ipv4() {
                    Ok(Some(ip)) => {
                        remember_wireless_address(IpAddr::V4(ip));
                        wifi_fallback_probe.mark_saved();
                    }
                    Ok(None) => {}
                    Err(error) => debug!("Could not read the headset Wi-Fi address: {error}"),
                }
            }
        }

        let wired_preference = wired_attempt.observe(
            device_present,
            wired_ready,
            wired_streaming,
            other_streaming,
            Instant::now(),
        );
        if wired_preference == WiredPreference::GaveUp {
            if wired_attempt.exhausted_against_wifi() {
                info!("USB did not connect. Staying on Wi-Fi until USB becomes available again.");
            } else {
                debug!("USB window expired while idle; allowing wireless discovery.");
            }
        }
        let trying_wired = wired_preference == WiredPreference::Wired;

        match transport_step(
            wired_enabled,
            wired_ready,
            wired_streaming,
            other_streaming,
            any_busy,
            trying_wired,
        ) {
            TransportStep::DisconnectCurrent => {
                info!(
                    "Switching between wired and wireless. The encoder stays up and SteamVR \
                     stays open."
                );
                crate::disconnect_streaming_clients();
                thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                continue;
            }
            TransportStep::Wait => {
                thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                continue;
            }
            TransportStep::ConnectWired => {
                let mut wired_client_ips = HashMap::new();
                wired_client_ips.insert(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    WIRED_CLIENT_HOSTNAME.to_owned(),
                );
                match try_connect(
                    Arc::clone(&ctx),
                    Arc::clone(&lifecycle_state),
                    wired_client_ips,
                ) {
                    Ok(()) => {
                        thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                        continue;
                    }
                    Err(e) => {
                        warn!("Wired connect attempt failed: {e}");
                    }
                }
                if trying_wired {
                    thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                    continue;
                }
            }
            TransportStep::ConnectWireless => {}
        }

        dbg_connection!("handshake_loop: Try connect to manual IPs");

        let prefer_wired_over_wifi =
            wired_enabled && wired_ready && !wired_attempt.exhausted_against_wifi();

        let available_manual_client_ips = {
            let session = SESSION_MANAGER.read();
            let wired_fallback = prefer_wired_over_wifi
                .then(|| session.session().wired_fallback_hostname.as_deref())
                .flatten();
            let mut manual_client_ips = HashMap::new();
            for (hostname, connection_info) in
                session.client_list().iter().filter(|(hostname, info)| {
                    info.connection_state == ConnectionState::Disconnected
                        && hostname.as_str() != WIRED_CLIENT_HOSTNAME
                        && wired_fallback != Some(hostname.as_str())
                })
            {
                for ip in &connection_info.manual_ips {
                    manual_client_ips.insert(*ip, hostname.clone());
                }
            }
            manual_client_ips
        };

        if !available_manual_client_ips.is_empty()
            && try_connect(
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                available_manual_client_ips,
            )
            .is_ok()
        {
            thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
            continue;
        }

        let discovery_config = SESSION_MANAGER
            .read()
            .settings()
            .connection
            .client_discovery
            .clone();
        if let Switch::Enabled(config) = discovery_config {
            dbg_connection!("handshake_loop: Discovering clients");

            let clients = match welcome_socket.recv_all() {
                Ok(clients) => clients,
                Err(e) => {
                    warn!("mDNS listening error: {e:?}");

                    thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                    continue;
                }
            };

            if clients.is_empty() {
                thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                continue;
            }

            if prefer_wired_over_wifi
                && try_connect(
                    Arc::clone(&ctx),
                    Arc::clone(&lifecycle_state),
                    HashMap::from([(
                        IpAddr::V4(Ipv4Addr::LOCALHOST),
                        WIRED_CLIENT_HOSTNAME.to_owned(),
                    )]),
                )
                .is_ok()
            {
                thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                continue;
            }

            for (client_hostname, client_ip) in clients {
                let trusted = {
                    let mut session_manager = SESSION_MANAGER.write();
                    let wired_enabled = session_manager
                        .client_list()
                        .contains_key(WIRED_CLIENT_HOSTNAME);
                    let remembered = session_manager.session().wired_fallback_hostname.clone();
                    let adopt = wired_enabled
                        && discovery_is_wired_headset(remembered.as_deref(), &client_hostname);

                    session_manager.update_client_connections(
                        client_hostname.clone(),
                        ClientConnectionsAction::AddIfMissing {
                            trusted: false,
                            manual_ips: vec![],
                        },
                    );

                    let already_trusted = session_manager
                        .client_list()
                        .get(&client_hostname)
                        .is_some_and(|client| client.trusted);
                    if (config.auto_trust_clients || adopt) && !already_trusted {
                        session_manager.update_client_connections(
                            client_hostname.clone(),
                            ClientConnectionsAction::Trust,
                        );
                    }

                    if adopt {
                        if remembered.as_deref() != Some(client_hostname.as_str()) {
                            session_manager.session_mut().wired_fallback_hostname =
                                Some(client_hostname.clone());
                        }
                        let ips_match = session_manager
                            .client_list()
                            .get(&client_hostname)
                            .is_some_and(|client| {
                                client.manual_ips.len() == 1
                                    && client.manual_ips.contains(&client_ip)
                            });
                        if !ips_match {
                            info!("Wireless fallback for {client_hostname} is {client_ip}");
                            session_manager.update_client_connections(
                                client_hostname.clone(),
                                ClientConnectionsAction::SetManualIps(vec![client_ip]),
                            );
                        }
                        if client_hostname != WIRELESS_CLIENT_HOSTNAME {
                            let placeholder_idle = session_manager
                                .client_list()
                                .get(WIRELESS_CLIENT_HOSTNAME)
                                .is_some_and(|client| {
                                    matches!(client.connection_state, ConnectionState::Disconnected)
                                });
                            if placeholder_idle {
                                session_manager.update_client_connections(
                                    WIRELESS_CLIENT_HOSTNAME.to_owned(),
                                    ClientConnectionsAction::RemoveEntry,
                                );
                            }
                        }
                    }

                    session_manager
                        .client_list()
                        .get(&client_hostname)
                        .is_some_and(|c| c.trusted)
                };

                // do not attempt connection if the client is already connected
                if trusted
                    && SESSION_MANAGER
                        .read()
                        .client_list()
                        .get(&client_hostname)
                        .is_some_and(|c| c.connection_state == ConnectionState::Disconnected)
                    && let Err(e) = try_connect(
                        Arc::clone(&ctx),
                        Arc::clone(&lifecycle_state),
                        [(client_ip, client_hostname.clone())].into_iter().collect(),
                    )
                {
                    error!("Could not initiate connection for {client_hostname}: {e}");
                }

                thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
            }
        } else {
            thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
        }
    }

    balvr_common::dbg_connection!("handshake_loop: Joining connection threads");

    // At this point, LIFECYCLE_STATE == ShuttingDown, so all threads are already terminating
    for thread in ctx.connection_threads.lock().drain(..) {
        thread.join().ok();
    }

    balvr_common::dbg_connection!("handshake_loop: End");
}

fn try_connect(
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    mut client_ips: HashMap<IpAddr, String>,
) -> ConResult {
    dbg_connection!("try_connect: Finding client and creating control socket");

    let (socket, client_ip, connection_result) = balvr_sockets::connect_to_client(
        client_ips.keys().cloned().collect(),
        Duration::from_secs(2),
    )?;

    let Some(client_hostname) = client_ips.remove(&client_ip) else {
        con_bail!("unreachable");
    };

    dbg_connection!("try_connect: Pushing new client connection thread");

    let connection_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        move || {
            if let Err(e) = connection_pipeline(
                Arc::clone(&ctx),
                lifecycle_state,
                socket,
                connection_result,
                client_hostname.clone(),
                client_ip,
            ) {
                error!("Handshake error for {client_hostname}: {e}");
            }

            let action = {
                let mut clients_to_be_removed = ctx.clients_to_be_removed.lock();
                if clients_to_be_removed.remove(&client_hostname) {
                    ClientConnectionsAction::RemoveEntry
                } else {
                    ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnected)
                }
            };
            SESSION_MANAGER
                .write()
                .update_client_connections(client_hostname, action);
        }
    });

    let mut connection_threads = ctx.connection_threads.lock();
    // Drop the handles of finished connections so they don't pile up across reconnects.
    connection_threads.retain(|thread| !thread.is_finished());
    connection_threads.push(connection_thread);

    Ok(())
}

fn raise_video_send_priority() {
    // The encode thread hands the frame off and goes back to the next wavelet.
    // This thread is what actually puts the bytes on the wire.
    #[cfg(windows)]
    unsafe {
        unsafe extern "system" {
            fn GetCurrentThread() -> *mut core::ffi::c_void;
            fn SetThreadPriority(thread: *mut core::ffi::c_void, priority: i32) -> i32;
        }
        const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}

fn send_video_packet(
    ctx: &ConnectionContext,
    video_sender: &mut balvr_sockets::StreamSender<VideoPacketHeader>,
    report: &mut VideoWriteReport,
    mut packet: VideoPacket,
) {
    let recentering_origin = *ctx.recentering_origin.read();
    for params in &mut packet.header.global_view_params {
        params.pose = recentering_origin * params.pose;
    }

    // Prepare buffer without zero-filling the payload region, then immediately return the
    // producer payload Vec to the pool so encoder threads don't hit the OS allocator.
    let (write_started, result) =
        match video_sender.prepare_buffer_with_payload(&packet.header, &packet.payload) {
            Ok(buffer) => {
                crate::recycle_video_payload(ctx, packet.payload);
                let write_started = packet.header.is_frame_complete.then(Instant::now);
                (write_started, video_sender.send(buffer))
            }
            Err(error) => {
                crate::recycle_video_payload(ctx, packet.payload);
                (
                    packet.header.is_frame_complete.then(Instant::now),
                    Err(error),
                )
            }
        };
    if let Some(write_started) = write_started {
        let completed_at = Instant::now();
        report.record(
            packet.header.timestamp,
            packet.header.kind.eye_index(),
            packet.enqueued_at,
            write_started,
            completed_at,
            result.is_ok(),
        );
        report.report_if_due(completed_at);
    }
}

fn connection_pipeline(
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    socket: ProtoControlSocket,
    connection_result: ClientConnectionResult,
    client_hostname: String,
    client_ip: IpAddr,
) -> ConResult {
    dbg_connection!("connection_pipeline: Begin");

    // This session lock will make sure settings and client list cannot be changed while connecting
    // to thos client, no other client can connect until handshake is finished. It will then be
    // temporarily relocked while shutting down the threads.
    let mut session_manager_lock = SESSION_MANAGER.write();

    dbg_connection!("connection_pipeline: Setting client state in session");
    session_manager_lock.update_client_connections(
        client_hostname.clone(),
        ClientConnectionsAction::SetConnectionState(ConnectionState::Connecting),
    );
    session_manager_lock.update_client_connections(
        client_hostname.clone(),
        ClientConnectionsAction::UpdateCurrentIp(Some(client_ip)),
    );

    let maybe_streaming_caps =
        if let ClientConnectionResult::ConnectionAccepted(info) = connection_result {
            session_manager_lock.update_client_connections(
                client_hostname.clone(),
                ClientConnectionsAction::SetDisplayName(info.platform_string),
            );

            if info.client_protocol_id != balvr_common::protocol_id_u64() {
                warn!(
                    "Trusted client is incompatible! Expected protocol ID: {}, found: {}",
                    balvr_common::protocol_id_u64(),
                    info.client_protocol_id,
                );

                return Ok(());
            }

            info.streaming_capabilities
        } else {
            debug!("Found client in standby. Retrying");
            return Ok(());
        };

    let Some(streaming_caps) = maybe_streaming_caps else {
        con_bail!("Only streaming clients are supported for now");
    };

    let kind = crate::streamer_kind();
    let wired = client_ip.is_loopback();
    // Everything from here on, including the encoder settings the streamer builds from
    // `settings()`, uses this link's bandwidth settings.
    session_manager_lock.set_link(StreamLink::from_wired(wired));
    let app = session_manager_lock.settings().app();
    let audio = match kind {
        StreamerKind::SteamVr => session_manager_lock.settings().audio.clone(),
        StreamerKind::Desktop => session_manager_lock.desktop_settings().audio.clone(),
    };

    // On Windows, automatically attach BALVR's built-in virtual USB headset (`BALVR Headset`)
    // via `usbip-win2` when either Headset speaker (default device) or Headset microphone
    // (Automatic) is enabled. Falls back cleanly to WASAPI loopback / virtual cables otherwise.
    #[cfg(windows)]
    let want_usb_speaker = matches!(
        &audio.game_audio,
        Switch::Enabled(cfg) if cfg.device.is_none()
    );
    #[cfg(windows)]
    let want_usb_mic = matches!(
        &audio.microphone,
        Switch::Enabled(cfg)
            if matches!(cfg.devices, balvr_session::MicrophoneDevicesConfig::Automatic)
    );
    #[cfg(windows)]
    let try_usb_headset =
        (want_usb_speaker || want_usb_mic) && balvr_audio::usb_headset::is_usbip_available();

    #[cfg(windows)]
    let game_audio_sample_rate = if want_usb_speaker && try_usb_headset {
        balvr_audio::usb_headset::SAMPLE_RATE
    } else {
        game_audio_sample_rate(&audio)?
    };
    #[cfg(not(windows))]
    let game_audio_sample_rate = game_audio_sample_rate(&audio)?;

    dbg_connection!("connection_pipeline: send streaming config");
    let (negotiated, stream_config_packet) = match kind {
        StreamerKind::SteamVr => {
            let vr = negotiate_vr(
                &mut session_manager_lock,
                &streaming_caps,
                game_audio_sample_rate,
                wired,
            )?;
            if vr.restart_steamvr {
                // SteamVR reads the new eye size from the session the next time the driver loads.
                balvr_sockets::send_restart_signal(socket, vr.stream_config_packet)?;

                crate::notify_restart_driver();

                *lifecycle_state.write() = LifecycleState::ShuttingDown;

                return Ok(());
            }

            (
                Negotiated::Vr {
                    settings: Box::new(vr.settings),
                    config: vr.config,
                },
                vr.stream_config_packet,
            )
        }
        StreamerKind::Desktop => {
            let (settings, config, stream_config_packet) = negotiate_desktop(
                &mut session_manager_lock,
                &streaming_caps,
                game_audio_sample_rate,
                wired,
            )?;

            (
                Negotiated::Desktop {
                    settings: Box::new(settings),
                    config,
                },
                stream_config_packet,
            )
        }
    };
    // Start attaching the virtual USB headset concurrently so Windows PnP/WASAPI enumeration
    // overlaps with the rest of the handshake and client OpenXR/decoder setup instead of stalling
    // `StreamConfigPacket`.
    #[cfg(windows)]
    let usb_headset_handle = try_usb_headset
        .then(|| thread::spawn(balvr_audio::usb_headset::UsbHeadsetServer::start_and_attach));
    let fps = negotiated.refresh_rate();
    let desktop_session = matches!(negotiated, Negotiated::Desktop { .. });

    let stream_protocol = if wired {
        SocketProtocol::Tcp
    } else {
        app.connection.stream_protocol
    };

    dbg_connection!("connection_pipeline: Finishing handshake");
    let mut socket = SocketConnection::from_client_connection(
        socket,
        HANDSHAKE_ACTION_TIMEOUT,
        stream_config_packet,
        StreamSocketConfig {
            protocol: stream_protocol,
            port: app.connection.stream_port,
            buffer_config: app.connection.server_buffer_config,
            max_packet_size: app.connection.packet_size as _,
            dscp: app.connection.dscp,
        },
    )?;

    dbg_connection!("connection_pipeline: Handshake successful, spawning threads");

    let disconnect_notif = Arc::new(OneShotNotifier::new());

    let (steamvr_pipeline_frames, bitrate_history_size, decoder_max_bps, foveal_inset) =
        match &negotiated {
            Negotiated::Vr { settings, config } => (
                if let Switch::Enabled(config) = &settings.headset.controllers {
                    config.steamvr_pipeline_frames
                } else {
                    0.0
                },
                settings.video.bitrate.history_size,
                // The picture bitrate is split between the eyes' pictures; per-eye streams use
                // the headset's combined shared-VPU ceiling rather than doubling a single-stream
                // HEVC rating.
                config
                    .decoder_limits
                    .map(|limits| limits.total_bitrate_bps(config.per_eye_streams)),
                config
                    .foveal_inset_size
                    .and(settings.video.foveal_chroma_inset.as_option())
                    .map(|inset| FovealInsetBudget {
                        max_bps: inset.bitrate_mbps as f32 * 1e6,
                        follows_adaptive: inset.follow_adaptive_bitrate,
                    }),
            ),
            Negotiated::Desktop { settings, config } => (
                0.0,
                settings.picture.bitrate.history_size,
                config.decoder_limits.map(|limits| limits.max_bitrate_bps),
                None,
            ),
        };
    let stats = StatisticsManager::new(
        app.connection.statistics_history_size,
        Duration::from_secs_f32(1.0 / fps),
        steamvr_pipeline_frames,
    );
    ctx.cached_mtp_latency_ns.store(
        u64::try_from(stats.motion_to_photon_latency_average().as_nanos()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    ctx.cached_tracker_pose_offset_ns.store(
        u64::try_from(stats.tracker_pose_time_offset().as_nanos()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    *ctx.statistics_manager.write() = Some(stats);
    *ctx.bitrate_manager.lock() = BitrateManager::new(bitrate_history_size, fps)
        .with_decoder_limit(decoder_max_bps)
        .with_foveal_inset(foveal_inset);
    ctx.foveal_inset_bitrate_bps.store(0, Ordering::Relaxed);
    crate::sync_hot_settings_from(session_manager_lock.settings());

    let control_sender = Arc::new(Mutex::new(socket.request_reliable_stream()?));
    // Audio and haptics are a few KB each and go ahead of video shards waiting for the socket.
    let game_audio_sender: balvr_sockets::StreamSender<()> = socket.request_priority_stream(AUDIO);

    let mut control_receiver = socket.subscribe_to_reliable_stream()?;
    let mut microphone_receiver: balvr_sockets::StreamReceiver<()> =
        socket.subscribe_to_unreliable_stream(AUDIO, MAX_UNREAD_PACKETS);
    let mut statics_receiver =
        socket.subscribe_to_unreliable_stream::<ClientStatistics>(STATISTICS, MAX_UNREAD_PACKETS);

    // Per-connection wait-free streaming flag checked by all streaming threads (including
    // real-time WASAPI audio capture and TIME_CRITICAL video send) so hot loops never acquire
    // SESSION_MANAGER.read() or hash client_hostname. Flipped to false on disconnect or when
    // lifecycle_check_thread sees the session leave Streaming.
    let streaming = Arc::new(AtomicBool::new(true));
    // Ensure any early `?` error during setup (e.g. virtual microphone init failure) stops
    // already-spawned worker threads and lets audio capture unmute the Windows output device.
    struct StreamingStopGuard<'a> {
        streaming: Arc<AtomicBool>,
        ctx: &'a ConnectionContext,
    }
    impl Drop for StreamingStopGuard<'_> {
        fn drop(&mut self) {
            self.streaming.store(false, Ordering::Release);
            *self.ctx.video_channel_sender.lock() = None;
            *self.ctx.haptics_sender.lock() = None;
            self.ctx.desktop_video.lock().disconnect();
            self.ctx.desktop_control.lock().detach();
        }
    }
    let _streaming_guard = StreamingStopGuard {
        streaming: Arc::clone(&streaming),
        ctx: &ctx,
    };

    let (video_send_thread, overlay_video_send_thread) = if desktop_session {
        let mut video_sender =
            socket.request_unreliable_stream::<DesktopVideoPacketHeader>(DESKTOP_VIDEO);
        let (video_channel_sender, video_channel_receiver) =
            std::sync::mpsc::sync_channel(app.connection.max_queued_server_video_frames);
        ctx.desktop_video.lock().connect(video_channel_sender);

        let ctx = Arc::clone(&ctx);
        let streaming = Arc::clone(&streaming);
        let t = thread::spawn(move || {
            raise_video_send_priority();
            while is_streaming_flag(&streaming) {
                match video_channel_receiver.recv_timeout(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => {
                        video_sender
                            .send_header_with_payload(&packet.header, &packet.payload)
                            .ok();
                        crate::recycle_video_payload(&ctx, packet.payload);
                    }
                    Err(RecvTimeoutError::Timeout) => (),
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        (t, None)
    } else {
        let mut video_sender = socket.request_unreliable_stream(VIDEO);
        let haptics_sender = socket.request_priority_stream(HAPTICS);
        let (video_channel_sender, video_channel_receiver) =
            std::sync::mpsc::sync_channel(app.connection.max_queued_server_video_frames);
        *ctx.video_channel_sender.lock() = Some(crate::VideoChannel::new(video_channel_sender));
        *ctx.haptics_sender.lock() = Some(haptics_sender);

        // Also wire the DESKTOP_VIDEO unreliable stream for on-demand in-VR overlay panels.
        // Zero CPU when unused: blocks on `recv_timeout` until the overlay sidecar sends frames.
        let mut overlay_video_sender =
            socket.request_unreliable_stream::<DesktopVideoPacketHeader>(DESKTOP_VIDEO);
        let (overlay_channel_sender, overlay_channel_receiver) =
            std::sync::mpsc::sync_channel(app.connection.max_queued_server_video_frames);
        ctx.desktop_video.lock().connect(overlay_channel_sender);
        let overlay_t = thread::spawn({
            let ctx = Arc::clone(&ctx);
            let streaming = Arc::clone(&streaming);
            move || {
                while is_streaming_flag(&streaming) {
                    match overlay_channel_receiver.recv_timeout(STREAMING_RECV_TIMEOUT) {
                        Ok(packet) => {
                            overlay_video_sender
                                .send_header_with_payload(&packet.header, &packet.payload)
                                .ok();
                            crate::recycle_video_payload(&ctx, packet.payload);
                        }
                        Err(RecvTimeoutError::Timeout) => (),
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            }
        });

        let ctx = Arc::clone(&ctx);
        let streaming = Arc::clone(&streaming);
        let vr_t = thread::spawn(move || {
            raise_video_send_priority();
            let mut last_sent_timestamp: Option<Duration> = None;
            let mut write_report = VideoWriteReport::new(Instant::now());
            while is_streaming_flag(&streaming) {
                let mut packet = match video_channel_receiver.recv_timeout(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => packet,
                    Err(RecvTimeoutError::Timeout) => {
                        write_report.report_if_due(Instant::now());
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                };

                // Intra frames do not depend on each other. PyroWave marks every
                // frame as one. If a newer intra frame is already queued, the
                // bytes still in this queue would only delay it on the wire.
                // Sliced frames are different: earlier slices of this timestamp may
                // already have been sent, so only a still-whole intra packet can be skipped.
                let mut skipped = 0u32;
                while packet.header.is_idr
                    && packet.header.is_frame_complete
                    && last_sent_timestamp != Some(packet.header.timestamp)
                {
                    match video_channel_receiver.try_recv() {
                        Ok(newer)
                            if newer.header.is_idr
                                && newer.header.timestamp != packet.header.timestamp =>
                        {
                            skipped += 1;
                            crate::recycle_video_payload(&ctx, packet.payload);
                            packet = newer;
                        }
                        Ok(newer) => {
                            send_video_packet(&ctx, &mut video_sender, &mut write_report, packet);
                            packet = newer;
                            break;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return,
                    }
                }
                if skipped > 0 {
                    debug!("Skipped {skipped} queued intra frame(s) already replaced");
                }
                let sent_timestamp = packet.header.timestamp;
                send_video_packet(&ctx, &mut video_sender, &mut write_report, packet);
                last_sent_timestamp = Some(sent_timestamp);
            }
        });
        (vr_t, Some(overlay_t))
    };

    // The SteamVR driver points SteamVR's audio devices at the streamed ones.
    #[cfg(windows)]
    let set_openvr_audio_devices = !desktop_session;

    #[cfg(windows)]
    let usb_headset = usb_headset_handle.and_then(|handle| match handle.join() {
        Ok(Ok(server)) => Some(server),
        Ok(Err(e)) => {
            warn!(
                "BALVR Virtual USB Headset attach failed ({e:#}); falling back to standard Windows audio"
            );
            None
        }
        Err(_) => {
            warn!("BALVR Virtual USB Headset attach thread panicked; falling back to standard Windows audio");
            None
        }
    });
    #[cfg(windows)]
    let use_usb_speaker = want_usb_speaker
        && usb_headset
            .as_ref()
            .and_then(|s| s.speaker_device_id())
            .is_some();
    #[cfg(windows)]
    let use_usb_mic = want_usb_mic
        && usb_headset
            .as_ref()
            .and_then(|s| s.mic_device_id())
            .is_some();

    // Declared AFTER `usb_headset` so Rust drops these guards FIRST on disconnect/return,
    // restoring the user's exact Windows default playback/recording devices before detaching.
    #[cfg(windows)]
    let _default_speaker_guard = if use_usb_speaker {
        usb_headset
            .as_ref()
            .and_then(|s| s.speaker_device_id())
            .map(|id| balvr_audio::DefaultAudioDeviceGuard::switch_to(id, true))
    } else {
        None
    };
    #[cfg(windows)]
    let _default_mic_guard = if use_usb_mic {
        usb_headset
            .as_ref()
            .and_then(|s| s.mic_device_id())
            .map(|id| balvr_audio::DefaultAudioDeviceGuard::switch_to(id, false))
    } else {
        None
    };

    #[cfg_attr(target_os = "linux", expect(unused_variables))]
    let game_audio_thread = if let Switch::Enabled(config) = audio.game_audio.clone() {
        #[cfg(windows)]
        if use_usb_speaker && let Some(server) = usb_headset.as_ref() {
            if set_openvr_audio_devices && let Some(id) = server.speaker_device_id() {
                ctx.events_sender
                    .send(ServerCoreEvent::SetOpenvrProperty {
                        device_id: *balvr_common::HEAD_ID,
                        prop: balvr_session::OpenvrProperty {
                            key: balvr_session::OpenvrPropKey::AudioDefaultPlaybackDeviceIdString,
                            value: id.to_string(),
                        },
                    })
                    .ok();
            }
            let usb_audio = server.audio();
            let streaming = Arc::clone(&streaming);
            thread::spawn(move || {
                if let Err(e) = balvr_audio::usb_headset::stream_usb_speaker_audio(
                    Arc::new(move || is_streaming_flag(&streaming)),
                    game_audio_sender,
                    usb_audio,
                ) {
                    error!("USB headset speaker stream error: {e:?}");
                }
            })
        } else {
            let ctx = Arc::clone(&ctx);
            let streaming = Arc::clone(&streaming);
            thread::spawn(move || {
                while is_streaming_flag(&streaming) {
                    let device = match balvr_audio::new_output(config.device.as_ref()) {
                        Ok(data) => data,
                        Err(e) => {
                            warn!("New audio device failed: {e:?}");
                            thread::sleep(AUDIO_DEVICE_RETRY_INTERVAL);
                            continue;
                        }
                    };

                    if set_openvr_audio_devices {
                        if let Ok(id) = balvr_audio::get_windows_device_id(&device) {
                            let prop = balvr_session::OpenvrProperty {
                                key:
                                    balvr_session::OpenvrPropKey::AudioDefaultPlaybackDeviceIdString,
                                value: id,
                            };
                            ctx.events_sender
                                .send(ServerCoreEvent::SetOpenvrProperty {
                                    device_id: *balvr_common::HEAD_ID,
                                    prop,
                                })
                                .ok();
                        } else {
                            continue;
                        };
                    }

                    if let Err(e) = balvr_audio::record_audio_blocking(
                        Arc::new({
                            let streaming = Arc::clone(&streaming);
                            move || is_streaming_flag(&streaming)
                        }),
                        game_audio_sender.clone(),
                        &device,
                        2,
                        config.mute_when_streaming,
                    ) {
                        error!("Audio record error: {e:?}");
                    }

                    if set_openvr_audio_devices
                        && let Ok(id) = balvr_audio::new_output(None)
                            .and_then(|d| balvr_audio::get_windows_device_id(&d))
                    {
                        let prop = balvr_session::OpenvrProperty {
                            key: balvr_session::OpenvrPropKey::AudioDefaultPlaybackDeviceIdString,
                            value: id,
                        };
                        ctx.events_sender
                            .send(ServerCoreEvent::SetOpenvrProperty {
                                device_id: *balvr_common::HEAD_ID,
                                prop,
                            })
                            .ok();
                    }
                }
            })
        }
        #[cfg(not(windows))]
        {
            let streaming = Arc::clone(&streaming);
            thread::spawn(move || {
                #[cfg(not(target_os = "linux"))]
                while is_streaming_flag(&streaming) {
                    let device = match balvr_audio::new_output(config.device.as_ref()) {
                        Ok(data) => data,
                        Err(e) => {
                            warn!("New audio device failed: {e:?}");
                            thread::sleep(AUDIO_DEVICE_RETRY_INTERVAL);
                            continue;
                        }
                    };

                    if let Err(e) = balvr_audio::record_audio_blocking(
                        Arc::new({
                            let streaming = Arc::clone(&streaming);
                            move || is_streaming_flag(&streaming)
                        }),
                        game_audio_sender.clone(),
                        &device,
                        2,
                        config.mute_when_streaming,
                    ) {
                        error!("Audio record error: {e:?}");
                    }
                }
            })
        }
    } else {
        thread::spawn(|| ())
    };

    #[cfg(not(target_os = "linux"))]
    let microphone_thread = if let Switch::Enabled(config) = audio.microphone.clone() {
        #[cfg(windows)]
        let usb_mic_setup = if use_usb_mic {
            usb_headset.as_ref().map(|server| {
                if set_openvr_audio_devices && let Some(id) = server.mic_device_id() {
                    ctx.events_sender
                        .send(ServerCoreEvent::SetOpenvrProperty {
                            device_id: *balvr_common::HEAD_ID,
                            prop: balvr_session::OpenvrProperty {
                                key: balvr_session::OpenvrPropKey::AudioDefaultRecordingDeviceIdString,
                                value: id.to_string(),
                            },
                        })
                        .ok();
                }
                server.audio()
            })
        } else {
            None
        };
        #[cfg(not(windows))]
        let usb_mic_setup: Option<Arc<balvr_audio::usb_headset::UsbHeadsetAudio>> = None;

        if let Some(usb_audio) = usb_mic_setup {
            let streaming = Arc::clone(&streaming);
            thread::spawn(move || {
                balvr_common::show_err(balvr_audio::usb_headset::receive_usb_mic_loop(
                    move || is_streaming_flag(&streaming),
                    &mut microphone_receiver,
                    usb_audio,
                    streaming_caps.microphone_sample_rate,
                    config.buffering,
                ));
            })
        } else {
            #[allow(unused_variables)]
            let (sink, source) =
                balvr_audio::new_virtual_microphone_pair(config.devices).to_con()?;

            #[cfg(windows)]
            if set_openvr_audio_devices && let Ok(id) = balvr_audio::get_windows_device_id(&source)
            {
                ctx.events_sender
                    .send(ServerCoreEvent::SetOpenvrProperty {
                        device_id: *balvr_common::HEAD_ID,
                        prop: balvr_session::OpenvrProperty {
                            key: balvr_session::OpenvrPropKey::AudioDefaultRecordingDeviceIdString,
                            value: id,
                        },
                    })
                    .ok();
            }

            let streaming = Arc::clone(&streaming);
            thread::spawn(move || {
                balvr_common::show_err(balvr_audio::play_audio_loop(
                    move || is_streaming_flag(&streaming),
                    &sink,
                    1,
                    streaming_caps.microphone_sample_rate,
                    config.buffering,
                    &mut microphone_receiver,
                ));
            })
        }
    } else {
        thread::spawn(|| ())
    };

    #[cfg(target_os = "linux")]
    let microphone_thread = {
        use balvr_audio::linux::{self, AudioInfo};
        let mic = if let Switch::Enabled(config) = audio.microphone.clone() {
            Some((
                AudioInfo {
                    sample_rate: streaming_caps.microphone_sample_rate,
                    channel_count: 1,
                },
                config.buffering,
            ))
        } else {
            None
        };

        let audio_info = audio.game_audio.enabled().then_some(AudioInfo {
            sample_rate: game_audio_sample_rate,
            channel_count: 2,
        });

        if mic.is_some() || audio_info.is_some() {
            let streaming = Arc::clone(&streaming);
            thread::spawn(move || {
                linux::audio_loop(
                    move || is_streaming_flag(&streaming),
                    game_audio_sender,
                    audio_info,
                    &mut microphone_receiver,
                    mic,
                );
            })
        } else {
            thread::spawn(|| ())
        }
    };

    // Head and controller tracking only drive a VR session.
    let tracking_receive_thread = if let Negotiated::Vr { settings, .. } = &negotiated {
        *ctx.tracking_manager.write() =
            TrackingManager::new(app.connection.statistics_history_size);
        *ctx.recentering_origin.write() = balvr_common::Pose::IDENTITY;
        let tracking_receiver =
            socket.subscribe_to_unreliable_stream::<TrackingData>(TRACKING, MAX_UNREAD_PACKETS);

        let ctx = Arc::clone(&ctx);
        let settings = Settings::clone(settings);
        let streaming = Arc::clone(&streaming);
        thread::spawn(move || {
            tracking::tracking_loop(&ctx, settings, tracking_receiver, || {
                is_streaming_flag(&streaming)
            });
        })
    } else {
        thread::spawn(|| ())
    };

    let statistics_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let streaming = Arc::clone(&streaming);
        move || {
            while is_streaming_flag(&streaming) {
                let data = match statics_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(stats) => stats,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(_)) => return,
                };
                let Ok(client_stats) = data.get_header() else {
                    return;
                };

                // The statistics lock is taken after the session elsewhere, so release it before
                // reading the session.
                let report = ctx.statistics_manager.write().as_mut().map(|stats| {
                    let timestamp = client_stats.target_timestamp;
                    let decoder_latency = client_stats.video_decode;
                    let stats_report = stats.report_statistics(client_stats);
                    ctx.cached_mtp_latency_ns.store(
                        u64::try_from(stats.motion_to_photon_latency_average().as_nanos())
                            .unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                    (timestamp, decoder_latency, stats_report)
                });

                if let Some((timestamp, decoder_latency, stats_report)) = report {
                    if let Some(summary) = stats_report.summary {
                        balvr_events::send_event(EventType::StatisticsSummary(summary));
                    }
                    if let Some(graph) = stats_report.graph {
                        #[cfg(target_os = "linux")]
                        crate::tracking::gaze_dfr_linux::report_game_time(graph.game_time_s);
                        balvr_events::send_event(EventType::GraphStatistics(graph));
                    }

                    ctx.events_sender
                        .send(ServerCoreEvent::GameRenderLatencyFeedback(
                            stats_report.game_latency,
                        ))
                        .ok();

                    crate::with_cached_bitrate_config(|cfg| {
                        ctx.bitrate_manager.lock().report_frame_latencies(
                            &cfg.mode,
                            timestamp,
                            stats_report.network_latency,
                            decoder_latency,
                        );
                    });
                }
            }
        }
    });

    let real_time_update_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let control_sender = Arc::clone(&control_sender);
        let streaming = Arc::clone(&streaming);
        let supported_refresh_rates = streaming_caps.refresh_rates.clone();
        move || {
            enum RefreshRateDebouncer {
                Stable { current: f32 },
                Pending { current: f32, candidate: f32 },
            }
            let mut previous_config = None;
            let mut refresh_debouncer = RefreshRateDebouncer::Stable { current: fps };
            while is_streaming_flag(&streaming) {
                // The real-time headset options are VR settings. A desktop session only follows
                // its preferred FPS.
                let (config, wanted_refresh_rate) = {
                    let session_manager_lock = SESSION_MANAGER.read();
                    if desktop_session {
                        let picture = &session_manager_lock.desktop_settings().picture;
                        (
                            None,
                            closest_refresh_rate(&supported_refresh_rates, picture.preferred_fps),
                        )
                    } else {
                        let settings = session_manager_lock.settings();
                        (
                            Some(RealTimeConfig::from_settings(settings)),
                            closest_refresh_rate(
                                &supported_refresh_rates,
                                settings.video.preferred_fps,
                            ),
                        )
                    }
                };

                if let Some(config) = config
                    && previous_config.as_ref() != Some(&config)
                {
                    previous_config = Some(config.clone());

                    control_sender
                        .lock()
                        .send(&ServerControlPacket::RealTimeConfig(config))
                        .ok();
                }

                // A new preferred FPS (from the dashboard or SteamVR's refresh rate picker) moves
                // the running stream to the closest rate the client supports. Wait for the request
                // to survive one check so a run of quick picks changes the rate once.
                if let Some(wanted) = wanted_refresh_rate {
                    match refresh_debouncer {
                        RefreshRateDebouncer::Stable { current } if wanted == current => {}
                        RefreshRateDebouncer::Pending { current, .. } if wanted == current => {
                            refresh_debouncer = RefreshRateDebouncer::Stable { current };
                        }
                        RefreshRateDebouncer::Pending { current, candidate }
                            if wanted == candidate =>
                        {
                            if !change_streaming_refresh_rate(
                                &ctx,
                                &control_sender,
                                current,
                                wanted,
                            ) {
                                return;
                            }
                            refresh_debouncer = RefreshRateDebouncer::Stable { current: wanted };
                        }
                        RefreshRateDebouncer::Stable { current }
                        | RefreshRateDebouncer::Pending { current, .. } => {
                            refresh_debouncer = RefreshRateDebouncer::Pending {
                                current,
                                candidate: wanted,
                            };
                        }
                    }
                }

                thread::sleep(REAL_TIME_UPDATE_INTERVAL);
            }
        }
    });

    let keepalive_thread = thread::spawn({
        let control_sender = Arc::clone(&control_sender);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let streaming = Arc::clone(&streaming);
        move || {
            let mut sys = sysinfo::System::new();
            let mut last_telemetry: Option<Instant> = None;
            let mut notif_watcher = crate::notifications::NotificationWatcher::new();
            let mut last_notif_poll = Instant::now();
            while is_streaming_flag(&streaming) {
                if let Err(e) = control_sender.lock().send(&ServerControlPacket::KeepAlive) {
                    info!("Client disconnected. Cause: {e:?}");

                    disconnect_notif.notify();

                    return;
                }

                if last_telemetry.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                    last_telemetry = Some(Instant::now());
                    sys.refresh_cpu_usage();
                    sys.refresh_memory();
                    let cpu_pct = sys.global_cpu_usage().round().clamp(0.0, 100.0) as u8;
                    let gb = 1024.0 * 1024.0 * 1024.0;
                    let ram_used_gb = (sys.used_memory() as f64 / gb) as f32;
                    let ram_total_gb = (sys.total_memory() as f64 / gb) as f32;
                    let _ = control_sender
                        .lock()
                        .send(&ServerControlPacket::PcTelemetry(
                            balvr_packets::PcTelemetry {
                                cpu_pct,
                                ram_used_gb,
                                ram_total_gb,
                            },
                        ));
                }

                if last_notif_poll.elapsed() >= Duration::from_millis(1500) {
                    last_notif_poll = Instant::now();
                    for notif in notif_watcher.poll_new() {
                        let _ = control_sender
                            .lock()
                            .send(&ServerControlPacket::VrNotification(notif));
                    }
                }

                thread::sleep(KEEPALIVE_INTERVAL);
            }
        }
    });

    let control_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);

        enum ControlSessionInit {
            Desktop,
            Vr {
                input: VrInput,
                overlay_init: balvr_packets::overlay_ipc::OverlayServerInit,
            },
        }
        enum ControlSessionMode {
            Desktop,
            Vr {
                input: VrInput,
                overlay_bridge: crate::overlay_bridge::OverlayBridge,
            },
        }

        let session_init = match &negotiated {
            Negotiated::Vr { settings, .. } => {
                let controllers_config = settings.headset.controllers.as_option();
                let input = VrInput {
                    tracking_ref_only: settings.headset.tracking_ref_only,
                    button_mapping_manager: controllers_config.map(|config| {
                        if let Some(mappings) = &config.button_mappings {
                            ButtonMappingManager::new_manual(mappings)
                        } else {
                            ButtonMappingManager::new_automatic(
                                &CONTROLLER_PROFILE_INFO
                                    .get(&balvr_common::hash_string(QUEST_CONTROLLER_PROFILE_PATH))
                                    .unwrap()
                                    .button_set,
                                &config.emulation_mode,
                                &config.button_mapping_config,
                            )
                        }
                    }),
                    controllers_emulation_mode: controllers_config
                        .map(|config| config.emulation_mode.clone()),
                };
                let desktop_settings = session_manager_lock
                    .desktop_settings()
                    .clone()
                    .for_link(StreamLink::from_wired(wired));
                let (_, desktop_cfg) = desktop::negotiate(
                    &desktop_settings.picture,
                    &streaming_caps,
                    game_audio_sample_rate,
                    wired,
                );
                let overlay_init = balvr_packets::overlay_ipc::OverlayServerInit {
                    refresh_rate: desktop_cfg.refresh_rate.min(30.0),
                    codec: desktop_cfg.codec,
                    h264_profile: desktop_cfg.h264_profile,
                    use_10bit_encoder: desktop_cfg.use_10bit_encoder,
                    encoding_gamma: desktop_cfg.encoding_gamma,
                    enable_hdr: desktop_cfg.enable_hdr,
                    wired,
                    total_bitrate_bps: if wired { 25_000_000 } else { 18_000_000 },
                    decoder_limits: desktop_cfg.decoder_limits.map(|l| {
                        balvr_packets::overlay_ipc::OverlayDecoderLimits {
                            max_level: l.max_level,
                            high_tier: l.high_tier,
                            max_bitrate_bps: l.max_bitrate_bps,
                            max_per_eye_total_bitrate_bps: l.max_per_eye_total_bitrate_bps,
                        }
                    }),
                };
                ControlSessionInit::Vr {
                    input,
                    overlay_init,
                }
            }
            Negotiated::Desktop { .. } => ControlSessionInit::Desktop,
        };

        let disconnect_notif = Arc::clone(&disconnect_notif);
        let control_sender = Arc::clone(&control_sender);
        let client_hostname = client_hostname.clone();
        let streaming = Arc::clone(&streaming);
        move || {
            let mut mode = match session_init {
                ControlSessionInit::Desktop => ControlSessionMode::Desktop,
                ControlSessionInit::Vr {
                    input,
                    overlay_init,
                } => ControlSessionMode::Vr {
                    input,
                    overlay_bridge: crate::overlay_bridge::OverlayBridge::new(
                        Arc::clone(&ctx),
                        overlay_init,
                    ),
                },
            };
            let mut disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            while is_streaming_flag(&streaming) {
                let packet = match control_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => packet,
                    Err(ConnectionError::TryAgain(_)) => {
                        if Instant::now() > disconnection_deadline {
                            info!("Client disconnected. Timeout");
                            break;
                        } else {
                            continue;
                        }
                    }
                    Err(e) => {
                        info!("Client disconnected. Cause: {e}");
                        break;
                    }
                };

                match packet {
                    ClientControlPacket::PlayspaceSync(packet) => {
                        if let ControlSessionMode::Vr { input, .. } = &mode
                            && !input.tracking_ref_only
                        {
                            let session_manager_lock = SESSION_MANAGER.read();
                            let config = &session_manager_lock.settings().headset;
                            let origin = {
                                let mut tm = ctx.tracking_manager.write();
                                tm.recenter(&config.recentering_mode);
                                tm.recentering_origin()
                            };
                            *ctx.recentering_origin.write() = origin;

                            let area = packet.unwrap_or(Vec2::new(2.0, 2.0));
                            let wh = area.x * area.y;
                            if wh.is_finite() && wh > 0.0 {
                                info!("Received new playspace with size: {}", area);
                                ctx.events_sender
                                    .send(ServerCoreEvent::PlayspaceSync(area))
                                    .ok();
                            } else {
                                warn!("Received invalid playspace size: {}", area);
                                ctx.events_sender
                                    .send(ServerCoreEvent::PlayspaceSync(Vec2::new(2.0, 2.0)))
                                    .ok();
                            }
                        }
                    }
                    ClientControlPacket::RequestIdr => {
                        match &mode {
                            ControlSessionMode::Desktop => {
                                ctx.desktop_control.lock().send_decoder_configs();
                            }
                            ControlSessionMode::Vr { .. } => {
                                if let Some(config) = ctx.decoder_config.lock().clone() {
                                    control_sender
                                        .lock()
                                        .send(&ServerControlPacket::DecoderConfig(config))
                                        .ok();
                                }
                                let session_manager_lock = SESSION_MANAGER.read();
                                ctx.bitrate_manager.lock().report_decoder_saturation(
                                    &crate::bitrate_config(&session_manager_lock).mode,
                                );
                            }
                        }
                        ctx.events_sender.send(ServerCoreEvent::RequestIDR).ok();
                    }
                    ClientControlPacket::LocalViewParams(params) => {
                        *ctx.latest_local_view_params.write() = Some(params);
                        if matches!(mode, ControlSessionMode::Vr { .. }) {
                            ctx.events_sender
                                .send(ServerCoreEvent::LocalViewParams(params))
                                .ok();
                        }
                    }
                    ClientControlPacket::Battery(packet) => {
                        ctx.events_sender
                            .send(ServerCoreEvent::Battery(packet.clone()))
                            .ok();

                        ctx.dashboard_status.lock().report_battery(
                            packet.device_id,
                            BatteryState {
                                gauge: packet.gauge_value,
                                plugged: packet.is_plugged,
                            },
                        );
                    }
                    ClientControlPacket::MotionTrackers(trackers) => {
                        ctx.dashboard_status.lock().report_motion_trackers(trackers);
                    }
                    ClientControlPacket::Buttons(entries) => {
                        if crate::cached_log_button_presses() {
                            balvr_events::send_event(EventType::Buttons(
                                entries
                                    .iter()
                                    .map(|e| ButtonEvent {
                                        path: BUTTON_INFO.get(&e.path_id).map_or_else(
                                            || format!("Unknown (ID: {:#16x})", e.path_id),
                                            |info| info.path.to_owned(),
                                        ),
                                        value: e.value,
                                    })
                                    .collect(),
                            ));
                        }

                        if let ControlSessionMode::Vr { input, .. } = &mut mode
                            && let Some(manager) = input.button_mapping_manager.as_mut()
                        {
                            let button_entries = entries
                                .iter()
                                .flat_map(|entry| manager.map_button(entry))
                                .collect::<Vec<_>>();

                            if !button_entries.is_empty() {
                                ctx.events_sender
                                    .send(ServerCoreEvent::Buttons(button_entries))
                                    .ok();
                            }
                        }
                    }
                    ClientControlPacket::ActiveInteractionProfile { input_ids, .. } => {
                        if let ControlSessionMode::Vr { input, .. } = &mut mode {
                            input.button_mapping_manager = if let Switch::Enabled(config) =
                                &SESSION_MANAGER.read().settings().headset.controllers
                            {
                                if let Some(mappings) = &config.button_mappings {
                                    Some(ButtonMappingManager::new_manual(mappings))
                                } else {
                                    input.controllers_emulation_mode.as_ref().map(
                                        |emulation_mode| {
                                            ButtonMappingManager::new_automatic(
                                                &input_ids,
                                                emulation_mode,
                                                &config.button_mapping_config,
                                            )
                                        },
                                    )
                                }
                            } else {
                                None
                            };
                        }
                    }
                    ClientControlPacket::Log { level, message } => {
                        info!("Client {client_hostname}: [{level:?}] {message}")
                    }
                    ClientControlPacket::KeepAlive | ClientControlPacket::StreamReady => (),
                    ClientControlPacket::ProximityState(headset_is_worn) => {
                        ctx.events_sender
                            .send(ServerCoreEvent::ProximityState(headset_is_worn))
                            .ok();
                    }
                    ClientControlPacket::Reserved(message) => {
                        if message == balvr_packets::VIDEO_RESUME_SIGNAL {
                            match &mode {
                                ControlSessionMode::Desktop => {
                                    ctx.desktop_control.lock().send_decoder_configs();
                                }
                                ControlSessionMode::Vr { .. } => {
                                    if let Some(config) = ctx.decoder_config.lock().clone() {
                                        control_sender
                                            .lock()
                                            .send(&ServerControlPacket::DecoderConfig(config))
                                            .ok();
                                    }
                                    ctx.bitrate_manager.lock().on_video_resume();
                                }
                            }
                            ctx.events_sender.send(ServerCoreEvent::RequestIDR).ok();
                        } else if message == balvr_packets::CAPTURE_RECENTER_SIGNAL
                            && let ControlSessionMode::Vr { input, .. } = &mode
                            && !input.tracking_ref_only
                        {
                            let session_manager_lock = SESSION_MANAGER.read();
                            let config = &session_manager_lock.settings().headset;
                            let origin = {
                                let mut tm = ctx.tracking_manager.write();
                                tm.recenter(&config.recentering_mode);
                                tm.recentering_origin()
                            };
                            *ctx.recentering_origin.write() = origin;
                            info!("Recentered from the headset capture button");
                        }
                    }
                    ClientControlPacket::ReservedBuffer(_) => (),
                    ClientControlPacket::DesktopPointer(pointer) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopPointer(pointer))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopPointer(
                                    pointer,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopScroll(scroll) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopScroll(scroll))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopScroll(
                                    scroll,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopCursor(cursor) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopCursor(cursor))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopCursor(
                                    cursor,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopSelect(select) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopSelect(select))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopSelect(
                                    select,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopLook(source) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopLook(source))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopLook(
                                    source,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopRequestIdr(stream) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopRequestIdr(stream))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopRequestIdr(
                                    stream,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopClosePanel(panel) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopClosePanel(panel))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopClosePanel(
                                    panel,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopDetail(detail) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopDetail(detail))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopDetail(
                                    detail,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopGaze(gaze) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopGaze(gaze))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopGaze(
                                    gaze,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopPlayer(control) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopPlayer(control))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopPlayer(
                                    control,
                                ),
                            );
                        }
                    },
                    ClientControlPacket::DesktopKey(key) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            ctx.events_sender
                                .send(ServerCoreEvent::DesktopKey(key))
                                .ok();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            overlay_bridge.send(
                                &balvr_packets::overlay_ipc::OverlayIpcFromServer::DesktopKey(key),
                            );
                        }
                    },
                    ClientControlPacket::DesktopOverlayActive(active) => {
                        if let ControlSessionMode::Vr { overlay_bridge, .. } = &mut mode {
                            overlay_bridge.set_active(active);
                            if !active {
                                crate::clear_pc_composite_state();
                                overlay_bridge.send(
                                    &balvr_packets::overlay_ipc::OverlayIpcFromServer::SetPcCompositeSources(
                                        Vec::new(),
                                    ),
                                );
                            }
                        }
                    }
                    ClientControlPacket::VrOcclusionMask(quads) => {
                        crate::set_vr_occlusion_quads(match &mode {
                            ControlSessionMode::Desktop => Vec::new(),
                            ControlSessionMode::Vr { .. } => quads,
                        });
                    }
                    ClientControlPacket::VrPcOverlayPanels(panels) => match &mut mode {
                        ControlSessionMode::Desktop => {
                            crate::clear_pc_composite_state();
                        }
                        ControlSessionMode::Vr { overlay_bridge, .. } => {
                            let mut unique_sources = Vec::new();
                            for p in &panels {
                                if !unique_sources.contains(&p.source) {
                                    unique_sources.push(p.source);
                                }
                            }
                            let sources_changed = crate::set_vr_pc_overlay_panels_and_sources(
                                panels,
                                unique_sources.clone(),
                            );
                            if sources_changed {
                                overlay_bridge.send(
                                    &balvr_packets::overlay_ipc::OverlayIpcFromServer::SetPcCompositeSources(
                                        unique_sources,
                                    ),
                                );
                            }
                        }
                    },
                }

                disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            }

            disconnect_notif.notify()
        }
    });

    let stream_receive_thread = thread::spawn({
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let streaming = Arc::clone(&streaming);
        move || {
            while is_streaming_flag(&streaming) {
                match socket.recv_poll() {
                    Ok(()) => (),
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(e) => {
                        info!("Client disconnected. Cause: {e}");

                        disconnect_notif.notify();

                        return;
                    }
                }
            }
        }
    });

    let lifecycle_check_thread = thread::spawn({
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let client_hostname = client_hostname.clone();
        let streaming = Arc::clone(&streaming);
        move || {
            while SESSION_MANAGER
                .read()
                .client_list()
                .get(&client_hostname)
                .is_some_and(|c| c.connection_state == ConnectionState::Streaming)
                && *lifecycle_state.read() == LifecycleState::Resumed
            {
                thread::sleep(STREAMING_RECV_TIMEOUT);
            }

            streaming.store(false, Ordering::Release);
            disconnect_notif.notify()
        }
    });

    if app.connection.enable_on_connect_script {
        let on_connect_script = FILESYSTEM_LAYOUT.get().map(|l| l.connect_script()).unwrap();
        info!(
            "Running on connect script (connect): {}",
            on_connect_script.display()
        );
        if let Err(e) = Command::new(&on_connect_script)
            .env("ACTION", "connect")
            .spawn()
        {
            warn!("Failed to run connect script: {e}");
        }
    }
    if !desktop_session && app.extra.capture.startup_video_recording {
        info!("Creating recording file");
        crate::create_recording_file(&ctx, session_manager_lock.settings().video.preferred_codec);
    }

    session_manager_lock.update_client_connections(
        client_hostname.clone(),
        ClientConnectionsAction::SetConnectionState(ConnectionState::Streaming),
    );

    match negotiated {
        Negotiated::Vr { config, .. } => {
            ctx.desktop_control
                .lock()
                .attach(Arc::clone(&control_sender));
            ctx.dashboard_status
                .lock()
                .report_stream_started(StreamInfo {
                    codec: config.codec,
                    view_width: config.transcoding_view_resolution.x,
                    view_height: config.transcoding_view_resolution.y,
                    fps,
                    ten_bit: config.use_10bit_encoder,
                    hdr: config.enable_hdr,
                    foveated_encoding: config.foveated_encoding.is_some(),
                    wired,
                });

            #[cfg(target_os = "linux")]
            crate::tracking::gaze_dfr_linux::set_stream_params(
                fps,
                config
                    .foveated_encoding
                    .as_ref()
                    .map(|f| (f.center_size, f.edge_ratio)),
            );

            ctx.events_sender
                .send(ServerCoreEvent::ClientConnected(config))
                .ok();
        }
        Negotiated::Desktop { settings, config } => {
            ctx.desktop_control
                .lock()
                .attach(Arc::clone(&control_sender));

            // The configured picture size: the shared picture, or each source picture's long side.
            let (view_width, view_height) = match settings.picture.layout {
                DesktopStreamLayout::Shared { width, height } => (width, height),
                DesktopStreamLayout::PerSource { long_side } => (long_side, long_side),
            };
            ctx.dashboard_status
                .lock()
                .report_stream_started(StreamInfo {
                    codec: config.codec,
                    view_width,
                    view_height,
                    fps,
                    ten_bit: config.use_10bit_encoder,
                    hdr: config.enable_hdr,
                    foveated_encoding: false,
                    wired,
                });

            ctx.events_sender
                .send(ServerCoreEvent::DesktopClientConnected(config))
                .ok();
        }
    }

    dbg_connection!("connection_pipeline: Threads initialized; unlocking streams");
    balvr_common::wait_rwlock(&disconnect_notif, &mut session_manager_lock);
    dbg_connection!("connection_pipeline: Begin connection shutdown");

    // Flip the wait-free streaming flag immediately so all worker threads exit without waiting.
    streaming.store(false, Ordering::Release);

    // This requests shutdown from threads
    *ctx.video_channel_sender.lock() = None;
    *ctx.haptics_sender.lock() = None;
    ctx.desktop_video.lock().disconnect();
    ctx.desktop_control.lock().detach();
    crate::set_vr_occlusion_quads(Vec::new());
    crate::clear_pc_composite_state();

    *ctx.video_recording_file.lock() = None;
    ctx.has_video_recording.store(false, Ordering::Release);

    session_manager_lock.update_client_connections(
        client_hostname,
        ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnecting),
    );

    let enable_on_disconnect_script = session_manager_lock
        .settings()
        .connection
        .enable_on_disconnect_script;
    if enable_on_disconnect_script {
        let on_disconnect_script = FILESYSTEM_LAYOUT
            .get()
            .map(|l| l.disconnect_script())
            .unwrap();
        info!(
            "Running on disconnect script (disconnect): {}",
            on_disconnect_script.display()
        );
        if let Err(e) = Command::new(&on_disconnect_script)
            .env("ACTION", "disconnect")
            .spawn()
        {
            warn!("Failed to run disconnect script: {e}");
        }
    }

    // Allow threads to shutdown correctly
    drop(session_manager_lock);

    // Ensure shutdown of threads
    dbg_connection!("connection_pipeline: Shutdown threads");
    video_send_thread.join().ok();
    if let Some(t) = overlay_video_send_thread {
        t.join().ok();
    }
    game_audio_thread.join().ok();
    microphone_thread.join().ok();
    tracking_receive_thread.join().ok();
    statistics_thread.join().ok();
    real_time_update_thread.join().ok();
    control_receive_thread.join().ok();
    stream_receive_thread.join().ok();
    keepalive_thread.join().ok();
    lifecycle_check_thread.join().ok();

    ctx.dashboard_status.lock().report_disconnected();

    ctx.events_sender
        .send(ServerCoreEvent::ClientDisconnected)
        .ok();

    dbg_connection!("connection_pipeline: End");

    Ok(())
}

/// What a connection streams, with the settings it was negotiated from.
enum Negotiated {
    Vr {
        settings: Box<Settings>,
        config: ServerNegotiatedStreamingConfig,
    },
    Desktop {
        settings: Box<DesktopSettings>,
        config: DesktopServerConfig,
    },
}

impl Negotiated {
    fn refresh_rate(&self) -> f32 {
        match self {
            Self::Vr { config, .. } => config.refresh_rate,
            Self::Desktop { config, .. } => config.refresh_rate,
        }
    }
}

/// Input only a VR session handles: playspace, recentering, and controller buttons.
struct VrInput {
    tracking_ref_only: bool,
    button_mapping_manager: Option<ButtonMappingManager>,
    controllers_emulation_mode: Option<ControllersEmulationMode>,
}

struct VrNegotiation {
    settings: Settings,
    config: ServerNegotiatedStreamingConfig,
    stream_config_packet: StreamConfigPacket,
    /// The SteamVR restart settings changed. SteamVR restarts before it streams.
    restart_steamvr: bool,
}

/// The VR stream: view resolution, foveation, and picture format from the VR settings and the
/// client's capabilities, and the SteamVR restart check.
fn negotiate_vr(
    session_manager: &mut ServerSessionManager,
    streaming_caps: &VideoStreamingCapabilities,
    game_audio_sample_rate: u32,
    wired: bool,
) -> ConResult<VrNegotiation> {
    let initial_settings = session_manager.settings().clone();

    fn get_view_res(config: FrameSize, default_res: UVec2) -> UVec2 {
        let res = match config {
            FrameSize::Scale(scale) => default_res.as_vec2() * scale,
            FrameSize::Absolute { width, height } => {
                let width = width as f32;
                Vec2::new(
                    width,
                    height.map_or_else(
                        || {
                            let default_res = default_res.as_vec2();
                            width * default_res.y / default_res.x
                        },
                        |h| h as f32,
                    ),
                )
            }
        };

        UVec2::new(align32(res.x), align32(res.y))
    }

    let mut transcoding_view_resolution = get_view_res(
        initial_settings.video.transcoding_view_resolution.clone(),
        streaming_caps.default_view_resolution,
    );
    if transcoding_view_resolution.x > streaming_caps.max_view_resolution.x
        || transcoding_view_resolution.y > streaming_caps.max_view_resolution.y
    {
        warn!(
            "Chosen resolution {}x{} exceeds client maximum supported resolution of {}x{}. \
            Using maximum supported resolution at same aspect ratio.",
            transcoding_view_resolution.x,
            transcoding_view_resolution.y,
            streaming_caps.max_view_resolution.x,
            streaming_caps.max_view_resolution.y,
        );

        let transcoding_ratio =
            transcoding_view_resolution.x as f32 / transcoding_view_resolution.y as f32;

        if transcoding_ratio
            > streaming_caps.max_view_resolution.x as f32
                / streaming_caps.max_view_resolution.y as f32
        {
            transcoding_view_resolution = UVec2::new(
                align32(streaming_caps.max_view_resolution.x as f32),
                align32(streaming_caps.max_view_resolution.x as f32 / transcoding_ratio),
            );
        } else {
            transcoding_view_resolution = UVec2::new(
                align32(streaming_caps.max_view_resolution.y as f32 * transcoding_ratio),
                align32(streaming_caps.max_view_resolution.y as f32),
            );
        }
    }

    let emulated_headset_view_resolution = get_view_res(
        initial_settings
            .video
            .emulated_headset_view_resolution
            .clone(),
        streaming_caps.default_view_resolution,
    );

    let fps = closest_refresh_rate(
        &streaming_caps.refresh_rates,
        initial_settings.video.preferred_fps,
    )
    .unwrap_or(initial_settings.video.preferred_fps.max(1.0));

    if !streaming_caps
        .refresh_rates
        .contains(&initial_settings.video.preferred_fps)
    {
        warn!("Chosen refresh rate not supported. Using {fps}Hz");
    }

    let foveated_encoding = if let Switch::Enabled(config) =
        &initial_settings.video.foveated_encoding
    {
        if streaming_caps.foveated_encoding || config.force_enable {
            let mut params = BalvrFoveatedEncodingParams {
                edge_ratio: config.edge_ratio,
                ..Default::default()
            };

            for (axis, resolution) in transcoding_view_resolution
                .to_array()
                .into_iter()
                .enumerate()
            {
                let resolution = resolution as f32;
                // # Safety: `axis` comes from a two-element resolution array, and each
                // configuration array also contains exactly two axes.
                let (center_size, center_shift, edge_ratio) = (
                    config.center_size[axis],
                    config.center_shift[axis],
                    config.edge_ratio[axis],
                );
                let edge_size = resolution - center_size * resolution;

                // Preserve the existing C++ encoder's operation order and double intermediates.
                let center_size = (1.0
                    - (edge_size as f64 / (edge_ratio as f64 * 2.0)).ceil()
                        * (edge_ratio as f64 * 2.0)
                        / resolution as f64) as f32;
                let edge_size = resolution - center_size * resolution;
                let center_shift =
                    align_foveation_center_shift(center_shift, edge_size, edge_ratio);

                let scale =
                    (center_size as f64 + (1.0 - center_size as f64) / edge_ratio as f64) as f32;
                let optimized_resolution = scale * resolution;
                let encoded_resolution = (optimized_resolution / 32.0).ceil() as u32 * 32;

                // # Safety: `axis` is 0 or 1; all output axis arrays and the eye array have length 2.
                (
                    params.encoded_view_resolution[axis],
                    params.view_ratio[axis],
                    params.center_size[axis],
                    params.center_shifts[0][axis],
                    params.center_shifts[1][axis],
                ) = (
                    encoded_resolution,
                    optimized_resolution / encoded_resolution as f32,
                    center_size,
                    center_shift,
                    center_shift,
                );
            }

            Some(params)
        } else {
            warn!("Foveated encoding is not supported by the client.");

            None
        }
    } else {
        None
    };

    // The inset rides next to the per-eye H.264 streams and copies from the 1:1 foveated center,
    // so it needs both. Rounded rather than floored: the center size times the resolution is a
    // whole number of pixels up to float error.
    let foveal_inset_size = match (
        &initial_settings.video.foveal_chroma_inset,
        &foveated_encoding,
    ) {
        (Switch::Enabled(config), Some(params))
            if initial_settings.video.preferred_codec != CodecType::Pyrowave =>
        {
            let center = [0, 1].map(|axis| {
                (params.center_size[axis] * transcoding_view_resolution[axis] as f32).round() as u32
            });
            let size = config.size.min(center[0]).min(center[1]) & !1;
            (size > 0).then_some(size)
        }
        _ => None,
    };

    let encoder_profile = if initial_settings.video.encoder_config.h264_profile == H264Profile::High
    {
        let profile = if streaming_caps.encoder_high_profile {
            H264Profile::High
        } else {
            H264Profile::Main
        };

        if profile != H264Profile::High {
            warn!("High profile encoding is not supported by the client.");
        }

        profile
    } else {
        initial_settings.video.encoder_config.h264_profile
    };

    let mut enable_10_bits_encoding = initial_settings
        .video
        .encoder_config
        .use_10bit
        .unwrap_or(streaming_caps.prefer_10bit);

    if enable_10_bits_encoding && !streaming_caps.encoder_10_bits {
        warn!("10 bits encoding is not supported by the client.");
        enable_10_bits_encoding = false
    }

    let enable_hdr = initial_settings
        .video
        .encoder_config
        .hdr
        .enable
        .unwrap_or(streaming_caps.prefer_hdr);

    let encoding_gamma = initial_settings
        .video
        .encoder_config
        .encoding_gamma
        .unwrap_or(streaming_caps.preferred_encoding_gamma);

    let codec = if initial_settings.video.preferred_codec == CodecType::AV1 {
        let codec = if streaming_caps.encoder_av1 {
            CodecType::AV1
        } else {
            CodecType::Hevc
        };

        if codec != CodecType::AV1 {
            warn!("AV1 encoding is not supported by the client.");
        }

        codec
    } else {
        initial_settings.video.preferred_codec
    };

    // A software decoder (forced by this setting) is not described by the hardware limits.
    let decoder_limits = if initial_settings.video.force_software_decoder {
        None
    } else {
        crate::DecoderLimits::pico_4_enterprise(codec)
    };
    info!("Client decoder limits for {codec:?}: {decoder_limits:?}");
    let per_eye_streams = initial_settings.video.preferred_codec != CodecType::Pyrowave;

    let stream_config_packet = StreamConfigPacket::new(
        session_manager.session(),
        NegotiatedStream::Vr(ClientNegotiatedStreamingConfig {
            view_resolution: transcoding_view_resolution,
            refresh_rate_hint: fps,
            game_audio_sample_rate,
            foveated_encoding,
            encoding_gamma,
            enable_hdr,
            wired,
            per_eye_streams,
            foveal_inset_size,
        }),
    )
    .to_con()?;

    let new_steamvr_hmd_init_config = SteamvrHmdInitConfig {
        eye_resolution_width: transcoding_view_resolution.x,
        eye_resolution_height: transcoding_view_resolution.y,
        target_eye_resolution_width: emulated_headset_view_resolution.x,
        target_eye_resolution_height: emulated_headset_view_resolution.y,
        refresh_rate: fps as _,
        refresh_rates: streaming_caps.refresh_rates.clone(),
    };
    let new_hash = compute_restart_settings_hash(&new_steamvr_hmd_init_config, &initial_settings);
    let new_stream_hash = compute_stream_settings_hash(&initial_settings);
    let new_contract_hash = compute_bitstream_contract_hash(&initial_settings);
    let restart_steamvr = session_manager.session().restart_settings_hash != new_hash;
    if restart_steamvr {
        let mut session = session_manager.session_mut();
        session.steamvr_hmd_init_config = new_steamvr_hmd_init_config;
        session.restart_settings_hash = new_hash;
        session.stream_settings_hash = new_stream_hash;
        session.bitstream_contract_hash = new_contract_hash;
    } else {
        // Encoder and picture settings are applied by rebuilding the encoder on this connection.
        // They must not restart SteamVR.
        if session_manager.session().stream_settings_hash != new_stream_hash
            || session_manager.session().bitstream_contract_hash != new_contract_hash
        {
            let mut session = session_manager.session_mut();
            session.stream_settings_hash = new_stream_hash;
            session.bitstream_contract_hash = new_contract_hash;
        }

        // The refresh rate is not part of the restart hash, so a change does not restart SteamVR.
        // Persist it anyway: the next SteamVR launch advertises it, and the client's supported
        // rates, before any client connects.
        let init_config = &session_manager.session().steamvr_hmd_init_config;
        if init_config.refresh_rate != fps as u32
            || init_config.refresh_rates != streaming_caps.refresh_rates
        {
            let mut session = session_manager.session_mut();
            session.steamvr_hmd_init_config.refresh_rate = fps as _;
            session.steamvr_hmd_init_config.refresh_rates = streaming_caps.refresh_rates.clone();
        }
    }

    Ok(VrNegotiation {
        config: ServerNegotiatedStreamingConfig {
            transcoding_view_resolution,
            emulated_headset_view_resolution,
            refresh_rate: fps,
            foveated_encoding,
            codec,
            h264_profile: encoder_profile,
            use_10bit_encoder: enable_10_bits_encoding,
            encoding_gamma,
            enable_hdr,
            foveal_inset_size,
            per_eye_streams,
            decoder_limits,
        },
        settings: initial_settings,
        stream_config_packet,
        restart_steamvr,
    })
}

/// The desktop streams. Reads only the desktop settings and the client's capabilities: no view
/// resolution, foveation, or SteamVR restart.
fn negotiate_desktop(
    session_manager: &mut ServerSessionManager,
    streaming_caps: &VideoStreamingCapabilities,
    game_audio_sample_rate: u32,
    wired: bool,
) -> ConResult<(DesktopSettings, DesktopServerConfig, StreamConfigPacket)> {
    let settings = session_manager.desktop_settings().clone();
    let (client_config, server_config) = desktop::negotiate(
        &settings.picture,
        streaming_caps,
        game_audio_sample_rate,
        wired,
    );
    let stream_config_packet = StreamConfigPacket::new(
        session_manager.session(),
        NegotiatedStream::Desktop(client_config),
    )
    .to_con()?;

    let stream_hash = desktop::compute_desktop_stream_settings_hash(&settings);
    let contract_hash = desktop::compute_desktop_contract_hash(&settings);
    if session_manager.session().stream_settings_hash != stream_hash
        || session_manager.session().bitstream_contract_hash != contract_hash
    {
        let mut session = session_manager.session_mut();
        session.stream_settings_hash = stream_hash;
        session.bitstream_contract_hash = contract_hash;
    }

    Ok((settings, server_config, stream_config_packet))
}

/// Sample rate of the game audio device, 0 when game audio is off. Fails when game audio and the
/// virtual microphone are the same device.
#[cfg(target_os = "windows")]
fn game_audio_sample_rate(audio: &AudioConfig) -> ConResult<u32> {
    let Switch::Enabled(game_audio_config) = &audio.game_audio else {
        return Ok(0);
    };

    let game_audio_device = balvr_audio::new_output(game_audio_config.device.as_ref()).to_con()?;

    if let Switch::Enabled(microphone_config) = &audio.microphone
        && matches!(
            microphone_config.devices,
            balvr_session::MicrophoneDevicesConfig::VAC
                | balvr_session::MicrophoneDevicesConfig::VBCable
        )
    {
        let (sink, _) =
            balvr_audio::new_virtual_microphone_pair(microphone_config.devices.clone()).to_con()?;

        // VoiceMeeter and Custom devices may have arbitrary internal routing.
        // Therefore, we cannot detect the loopback issue without knowing the routing.
        if balvr_audio::is_same_device(&game_audio_device, &sink) {
            con_bail!("Game audio and microphone cannot point to the same device!");
        }
    }

    balvr_audio::input_sample_rate(&game_audio_device).to_con()
}

#[cfg(not(target_os = "windows"))]
fn game_audio_sample_rate(_: &AudioConfig) -> ConResult<u32> {
    // Match PipeWire's native graph rate and Pico 4 Enterprise's 48 kHz hardware DAC to avoid
    // fractional 48k -> 44.1k -> 48k resampling jitter (235.2 samples per 256-sample quantum).
    Ok(48000)
}
