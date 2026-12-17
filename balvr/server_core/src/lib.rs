mod bitrate;
mod connection;
mod desktop;
mod device_status;
pub mod game_window;
mod hand_gestures;
mod haptics;
mod input_mapping;
mod logging_backend;
mod notifications;
mod overlay_bridge;
#[cfg(target_os = "linux")]
mod rt_priority_linux;
mod sockets;
mod statistics;
mod tracking;
mod web_server;

pub use connection::{
    align_foveation_center_shift, compute_bitstream_contract_hash, compute_frame_pipeline_hash,
    compute_stream_settings_hash,
};
pub use desktop::{compute_desktop_contract_hash, compute_desktop_stream_settings_hash};
pub use logging_backend::init_logging;
pub use tracking::{EyeSample, HandType};

use crate::connection::VideoPacket;
use balvr_common::{
    BalvrFoveatedEncodingParams, ConnectionState, DEVICE_ID_TO_PATH, DeviceMotion, LifecycleState,
    Pose, ViewParams, dbg_server_core, debug, error,
    glam::{Quat, UVec2, Vec2, Vec3},
    info,
    parking_lot::{Mutex, RwLock},
    settings_schema::Switch,
    warn,
};
use balvr_events::{EventType, HapticsEvent};
use balvr_filesystem as afs;
use balvr_packets::{
    BatteryInfo, ButtonEntry, ClientConnectionsAction, DecoderInitializationConfig, DesktopCursor,
    DesktopPointer, DesktopScroll, DesktopStreams, Haptics, VideoFrameKind, VideoPacketHeader,
};
use balvr_server_io::ServerSessionManager;
use balvr_session::{
    AppSettings, BitrateConfig, CodecType, ColorCorrectionConfig, DesktopSettings, H264Profile,
    OpenvrProperty, Settings, SteamvrHmdInitConfig, StreamLink,
};
use balvr_sockets::StreamSender;
use bitrate::{BitrateManager, DynamicEncoderParams};
use desktop::{DesktopControl, DesktopVideo};
use statistics::StatisticsManager;
use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    fs::File,
    io::Write,
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::broadcast};
use tracking::TrackingManager;

static FILESYSTEM_LAYOUT: OnceLock<afs::Layout> = OnceLock::new();

// This is lazily initialized when initializing logging or ServerCoreContext. So FILESYSTEM_LAYOUT
// needs to be initialized first using initialize_environment().
// NB: this must remain a global because only one instance should exist for the whole application
// execution time.
static SESSION_MANAGER: LazyLock<RwLock<ServerSessionManager>> = LazyLock::new(|| {
    RwLock::new(ServerSessionManager::new(
        FILESYSTEM_LAYOUT.get().map(|l| l.session()),
    ))
});

pub fn initialize_environment(layout: afs::Layout) {
    FILESYSTEM_LAYOUT.set(layout).unwrap();

    LazyLock::force(&SESSION_MANAGER);
}

/// What the client's hardware video decoder accepts for one codec. Every limit is per stream:
/// with per-eye streams each eye has its own decoder, and so does each desktop stream.
#[derive(Clone, Copy, Debug)]
pub struct DecoderLimits {
    /// Highest level, times ten as written in the codec's spec (61 is level 6.1).
    pub max_level: u32,
    /// HEVC: `max_level` holds in the high tier.
    pub high_tier: bool,
    /// Highest bitrate a single decoder instance declares, in bits per second.
    pub max_bitrate_bps: u64,
    /// Highest combined bitrate across both per-eye decoders when they share one hardware VPU.
    pub max_per_eye_total_bitrate_bps: u64,
}

impl DecoderLimits {
    /// The Pico 4 Enterprise, the headset this fork targets. Its `OMX.qcom.video.decoder.avc`
    /// lists level 6.1 for Baseline, Main and High with a 220 Mbps bitrate range, and
    /// `OMX.qcom.video.decoder.hevc` lists high tier 6.1 for Main and Main10 with 160 Mbps.
    /// Per-eye H.264 runs cleanly at 2 x 220 = 440 Mbps, whereas both HEVC eye decoders share
    /// the single Snapdragon XR2 Venus VPU and climb to 11-18 ms/frame at 200 Mbps in busy
    /// scenes (e.g. Beat Saber) alongside the 400 Mbps PyroWave foveal inset, so per-eye HEVC is
    /// capped at 150 Mbps total (~6-7 ms decode). No hardware AV1 decoder.
    pub fn pico_4_enterprise(codec: CodecType) -> Option<Self> {
        match codec {
            CodecType::H264 => Some(Self {
                max_level: 61,
                high_tier: false,
                max_bitrate_bps: 220_000_000,
                max_per_eye_total_bitrate_bps: 440_000_000,
            }),
            CodecType::Hevc => Some(Self {
                max_level: 61,
                high_tier: true,
                max_bitrate_bps: 160_000_000,
                max_per_eye_total_bitrate_bps: 150_000_000,
            }),
            CodecType::AV1 | CodecType::Pyrowave => None,
        }
    }

    pub fn total_bitrate_bps(self, per_eye_streams: bool) -> u64 {
        if per_eye_streams {
            self.max_per_eye_total_bitrate_bps
        } else {
            self.max_bitrate_bps
        }
    }
}

#[derive(Clone)]
pub struct ServerNegotiatedStreamingConfig {
    pub transcoding_view_resolution: UVec2,
    pub emulated_headset_view_resolution: UVec2,
    pub refresh_rate: f32,
    pub foveated_encoding: Option<BalvrFoveatedEncodingParams>,
    pub codec: CodecType,
    pub h264_profile: H264Profile,
    pub use_10bit_encoder: bool,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    pub foveal_inset_size: Option<u32>,
    /// Each eye is its own encoded picture with its own decoder on the client.
    pub per_eye_streams: bool,
    /// The client's decoder limits for `codec`. None when not known or not applicable.
    pub decoder_limits: Option<DecoderLimits>,
}

/// What the desktop streams were negotiated with. Each stream picks its own size; these hold for
/// all of them.
#[derive(Clone, Debug)]
pub struct DesktopServerConfig {
    pub refresh_rate: f32,
    pub codec: CodecType,
    pub h264_profile: H264Profile,
    pub use_10bit_encoder: bool,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    /// The client's decoder limits for `codec`, per stream. None when not known or not applicable.
    pub decoder_limits: Option<DecoderLimits>,
}

pub enum ServerCoreEvent {
    SetOpenvrProperty {
        device_id: u64,
        prop: OpenvrProperty,
    },
    ClientConnected(ServerNegotiatedStreamingConfig),
    /// A headset connected to the desktop streamer.
    DesktopClientConnected(DesktopServerConfig),
    ClientDisconnected,
    Battery(BatteryInfo),
    PlayspaceSync(Vec2),
    LocalViewParams([ViewParams; 2]), // In relation to head
    Tracking {
        poll_timestamp: Duration,
    },
    Buttons(Vec<ButtonEntry>), // Note: this is after mapping
    /// The client lost video and needs an IDR. For a desktop session: from every stream.
    RequestIDR,
    GameRenderLatencyFeedback(Duration), // only used for SteamVR
    ShutdownPending,
    RestartPending,
    ProximityState(bool),
    /// The stream moved to a new refresh rate while connected. The client is already told; the
    /// server integration has to retime its display and re-create anything built for the old
    /// rate (the video encoder, vsync pacing).
    RefreshRateChanged(f32),
    /// Encoder knobs changed. The picture format is the same, so the headset stays connected and
    /// the encoder is rebuilt in place.
    StreamSettingsChanged,
    /// Trigger click on the desktop picture. The desktop streamer turns it into a mouse click.
    DesktopPointer(DesktopPointer),
    /// Thumbstick scroll on the desktop picture. The desktop streamer turns it into a wheel.
    DesktopScroll(DesktopScroll),
    /// Ray hover on the desktop picture. The desktop streamer moves the cursor.
    DesktopCursor(DesktopCursor),
    /// A panel chose a different desktop or window.
    DesktopSelect(balvr_packets::DesktopSelect),
    /// The source the viewer is looking at, or none. The desktop streamer leans its bitrate there.
    DesktopLook(Option<balvr_packets::StreamSourceId>),
    /// The headset needs a key frame of this desktop stream only.
    DesktopRequestIdr(u8),
    /// The headset deleted this panel.
    DesktopClosePanel(u64),
    /// What the headset's panels need from each shown source: pixels along its long side and the
    /// most frames per second.
    DesktopDetail(Vec<balvr_packets::DesktopSourceDetail>),
    /// Where on a shown source the eyes rest. `None` when they are on no panel.
    DesktopGaze(Option<balvr_packets::DesktopGaze>),
    /// The dashboard opened a video file for the desktop streamer to play on a new panel.
    DesktopOpenVideo(std::path::PathBuf),
    /// A control on a video panel.
    DesktopPlayer(balvr_packets::DesktopPlayerControl),
    /// A key of the headset's virtual keyboard went down or up.
    DesktopKey(balvr_packets::DesktopKey),
}

pub struct ConnectionContext {
    events_sender: mpsc::Sender<ServerCoreEvent>,
    statistics_manager: RwLock<Option<StatisticsManager>>,
    bitrate_manager: Mutex<BitrateManager>,
    tracking_manager: RwLock<TrackingManager>,
    /// Hot/cold mirror of `TrackingManager::recentering_origin()` so `video_send_thread` does not
    /// contend with the 270 Hz `tracking_manager.write()` lock on every video NAL.
    recentering_origin: RwLock<Pose>,
    /// Latest per-eye local view poses + FOVs from the headset (used by Linux DFR gaze projection).
    pub(crate) latest_local_view_params: RwLock<Option<[ViewParams; 2]>>,
    /// Lock-free mirrors of `StatisticsManager`'s MTP average and tracker pose offset (nanos).
    cached_mtp_latency_ns: AtomicU64,
    cached_tracker_pose_offset_ns: AtomicU64,
    decoder_config: Mutex<Option<DecoderInitializationConfig>>,
    video_mirror_sender: Mutex<Option<broadcast::Sender<Vec<u8>>>>,
    video_recording_file: Mutex<Option<std::io::BufWriter<File>>>,
    has_video_mirror: AtomicBool,
    has_video_recording: AtomicBool,
    connection_threads: Mutex<Vec<JoinHandle<()>>>,
    clients_to_be_removed: Mutex<HashSet<String>>,
    video_channel_sender: Mutex<Option<VideoChannel>>,
    haptics_sender: Mutex<Option<StreamSender<Haptics>>>,
    dashboard_status: Mutex<device_status::DashboardStatus>,
    /// The desktop streams and their decoder configs, sent to the headset as they change.
    desktop_control: Mutex<DesktopControl>,
    desktop_video: Mutex<DesktopVideo>,
    /// Last bitrate the bitrate manager asked for.
    encoder_bitrate_bps: AtomicU64,
    /// The foveal inset's bitrate when Adaptive bitrate sets it, zero to keep its setting.
    foveal_inset_bitrate_bps: AtomicU64,
    /// Bounded pool of reusable video payload buffers to avoid 180-540 large (100-500 KB) heap
    /// alloc/free cycles per second across encoder and network send threads.
    video_payload_pool: Mutex<Vec<Vec<u8>>>,
}

const MAX_POOLED_VIDEO_BUFFERS: usize = 16;
const MAX_POOLED_VIDEO_BUFFER_CAP: usize = 2 * 1024 * 1024;

pub(crate) fn recycle_video_payload(ctx: &ConnectionContext, mut buf: Vec<u8>) {
    if buf.capacity() == 0 || buf.capacity() > MAX_POOLED_VIDEO_BUFFER_CAP {
        return;
    }
    buf.clear();
    let mut pool = ctx.video_payload_pool.lock();
    if pool.len() < MAX_POOLED_VIDEO_BUFFERS {
        pool.push(buf);
    }
}

/// While a rolling recording waits for its IDR, how often to ask the encoder for one again.
const ROLLING_IDR_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Explicit packet-loss and IDR recovery state for a video stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamRecovery {
    /// Stream has a valid reference frame and no slice of the current picture was dropped.
    Healthy,
    /// Client needs an IDR before non-IDR frames should be sent (when `avoid_video_glitching` is on).
    WaitingForIdr,
    /// An earlier slice of `timestamp` was dropped, so the remaining slices of `timestamp` must
    /// also be dropped to avoid sending a picture with a hole in it.
    DroppingFrame {
        timestamp: Duration,
        waiting_for_idr: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SliceDecision {
    Send,
    DropBrokenFrame,
    DropWaitingForIdr,
}

impl StreamRecovery {
    pub(crate) fn on_slice(
        &mut self,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        avoid_video_glitching: bool,
    ) -> SliceDecision {
        if let Self::DroppingFrame {
            timestamp: broken_ts,
            waiting_for_idr,
        } = *self
        {
            if broken_ts == timestamp {
                if is_frame_complete {
                    *self = if waiting_for_idr {
                        Self::WaitingForIdr
                    } else {
                        Self::Healthy
                    };
                }
                return SliceDecision::DropBrokenFrame;
            }
            *self = if waiting_for_idr {
                Self::WaitingForIdr
            } else {
                Self::Healthy
            };
        }

        // Only an IDR picture that has lost no earlier slice repairs the stream.
        if is_idr {
            *self = Self::Healthy;
        }
        if *self == Self::Healthy || !avoid_video_glitching {
            SliceDecision::Send
        } else {
            if !is_frame_complete {
                *self = Self::DroppingFrame {
                    timestamp,
                    waiting_for_idr: true,
                };
            }
            SliceDecision::DropWaitingForIdr
        }
    }

    pub(crate) fn on_send_full(&mut self, timestamp: Duration, is_frame_complete: bool) {
        *self = if is_frame_complete {
            Self::WaitingForIdr
        } else {
            Self::DroppingFrame {
                timestamp,
                waiting_for_idr: true,
            }
        };
    }
}

#[derive(Clone, Copy)]
enum RollingRotation {
    Recording { started_at: Instant },
    AwaitingIdr { last_request_at: Instant },
}

/// The VR video queue of the current connection and the send state that belongs to it. Each
/// connection starts from a fresh one.
struct VideoChannel {
    sender: SyncSender<VideoPacket>,
    /// Starts waiting for the initial IDR.
    recovery: StreamRecovery,
    rolling: RollingRotation,
    /// Bytes of the picture each eye is still sending, by timestamp.
    pending_frame_bytes: [Option<(Duration, usize)>; 2],
}

impl VideoChannel {
    fn new(sender: SyncSender<VideoPacket>) -> Self {
        Self {
            sender,
            recovery: StreamRecovery::WaitingForIdr,
            rolling: RollingRotation::Recording {
                started_at: Instant::now(),
            },
            pending_frame_bytes: [None; 2],
        }
    }
}

/// Lock-free cache of hot-path settings read at 90–540 Hz across tracking, video NALs,
/// motion-to-photon clamping, and OpenXR snapshots. Refreshed whenever `SESSION_MANAGER` is
/// updated so hot paths avoid contending on `SESSION_MANAGER.read()`.
struct HotSettingsCache {
    generation: AtomicU64,
    max_prediction_ms: AtomicU64,
    avoid_video_glitching: AtomicBool,
    rolling_video_secs: AtomicU64,
    preferred_codec: AtomicU8,
    gaze_yaw_offset_bits: std::sync::atomic::AtomicU32,
    gaze_pitch_offset_bits: std::sync::atomic::AtomicU32,
    log_button_presses: AtomicBool,
    enforce_server_frame_pacing: AtomicBool,
    transport_toe_strength_bits: std::sync::atomic::AtomicU32,
    transport_toe_adaptive: AtomicBool,
    adapt_to_framerate_enabled: AtomicBool,
}

static HOT_SETTINGS: HotSettingsCache = HotSettingsCache {
    generation: AtomicU64::new(1),
    max_prediction_ms: AtomicU64::new(100),
    avoid_video_glitching: AtomicBool::new(false),
    rolling_video_secs: AtomicU64::new(0),
    preferred_codec: AtomicU8::new(0),
    gaze_yaw_offset_bits: std::sync::atomic::AtomicU32::new(0),
    gaze_pitch_offset_bits: std::sync::atomic::AtomicU32::new(0),
    log_button_presses: AtomicBool::new(false),
    enforce_server_frame_pacing: AtomicBool::new(true),
    transport_toe_strength_bits: std::sync::atomic::AtomicU32::new(0.75_f32.to_bits()),
    transport_toe_adaptive: AtomicBool::new(true),
    adapt_to_framerate_enabled: AtomicBool::new(false),
};

fn codec_to_u8(codec: CodecType) -> u8 {
    match codec {
        CodecType::H264 => 0,
        CodecType::Hevc => 1,
        CodecType::AV1 => 2,
        CodecType::Pyrowave => 3,
    }
}

fn codec_from_u8(v: u8) -> CodecType {
    match v {
        1 => CodecType::Hevc,
        2 => CodecType::AV1,
        3 => CodecType::Pyrowave,
        _ => CodecType::H264,
    }
}

pub(crate) fn sync_hot_settings_from(settings: &Settings) {
    HOT_SETTINGS
        .max_prediction_ms
        .store(settings.headset.max_prediction_ms, Ordering::Relaxed);
    HOT_SETTINGS
        .avoid_video_glitching
        .store(settings.connection.avoid_video_glitching, Ordering::Relaxed);
    let rolling_secs = settings
        .extra
        .capture
        .rolling_video_files
        .as_option()
        .map_or(0, |c| c.duration_s.max(1));
    HOT_SETTINGS
        .rolling_video_secs
        .store(rolling_secs, Ordering::Relaxed);
    HOT_SETTINGS.preferred_codec.store(
        codec_to_u8(settings.video.preferred_codec),
        Ordering::Relaxed,
    );
    HOT_SETTINGS.gaze_yaw_offset_bits.store(
        settings.headset.eye_tracking.gaze_yaw_offset_deg.to_bits(),
        Ordering::Relaxed,
    );
    HOT_SETTINGS.gaze_pitch_offset_bits.store(
        settings
            .headset
            .eye_tracking
            .gaze_pitch_offset_deg
            .to_bits(),
        Ordering::Relaxed,
    );
    game_window::set_mode(settings.extra.game_window_mode);
    HOT_SETTINGS
        .log_button_presses
        .store(settings.extra.logging.log_button_presses, Ordering::Relaxed);
    HOT_SETTINGS.enforce_server_frame_pacing.store(
        settings.video.enforce_server_frame_pacing,
        Ordering::Relaxed,
    );
    let (toe_strength, toe_adaptive) = settings
        .video
        .transport_toe
        .as_option()
        .map_or((0.0_f32, false), |cfg| {
            (cfg.strength.clamp(0.0, 1.0), cfg.adaptive)
        });
    HOT_SETTINGS
        .transport_toe_strength_bits
        .store(toe_strength.to_bits(), Ordering::Relaxed);
    HOT_SETTINGS
        .transport_toe_adaptive
        .store(toe_adaptive, Ordering::Relaxed);
    HOT_SETTINGS.adapt_to_framerate_enabled.store(
        settings.video.bitrate.adapt_to_framerate.enabled(),
        Ordering::Relaxed,
    );
    HOT_SETTINGS.generation.fetch_add(1, Ordering::Release);
}

pub(crate) fn sync_hot_settings() {
    let lock = SESSION_MANAGER.read();
    sync_hot_settings_from(lock.settings());
}

/// Monotonic generation bumped whenever session settings or client capabilities change.
/// Callers can cache derived settings/snapshots and only re-read `SESSION_MANAGER` when this moves.
pub fn settings_generation() -> u64 {
    HOT_SETTINGS.generation.load(Ordering::Acquire)
}

pub fn cached_enforce_server_frame_pacing() -> bool {
    HOT_SETTINGS
        .enforce_server_frame_pacing
        .load(Ordering::Relaxed)
}

pub fn cached_transport_toe_config() -> (f32, bool) {
    (
        f32::from_bits(
            HOT_SETTINGS
                .transport_toe_strength_bits
                .load(Ordering::Relaxed),
        ),
        HOT_SETTINGS.transport_toe_adaptive.load(Ordering::Relaxed),
    )
}

pub(crate) fn cached_log_button_presses() -> bool {
    HOT_SETTINGS.log_button_presses.load(Ordering::Relaxed)
}

pub(crate) fn cached_gaze_offsets_deg() -> (f32, f32) {
    (
        f32::from_bits(HOT_SETTINGS.gaze_yaw_offset_bits.load(Ordering::Relaxed)),
        f32::from_bits(HOT_SETTINGS.gaze_pitch_offset_bits.load(Ordering::Relaxed)),
    )
}

/// Records the VR video stream to a file. Not offered for desktop sessions: their streams are
/// separate pictures that no single elementary stream file can hold.
pub fn create_recording_file(connection_context: &ConnectionContext, codec: CodecType) {
    if streamer_kind() == StreamerKind::Desktop {
        warn!("Video recording is not available for desktop streams");
        return;
    }

    let ext = match codec {
        CodecType::H264 => "h264",
        CodecType::Hevc => "h265",
        CodecType::AV1 => "av1",
        CodecType::Pyrowave => "pyrowave",
    };

    let path = FILESYSTEM_LAYOUT.get().unwrap().log_dir.join(format!(
        "recording.{}.{ext}",
        chrono::Local::now().format("%F.%H-%M-%S")
    ));

    match File::create(path) {
        Ok(file) => {
            let mut writer = std::io::BufWriter::with_capacity(256 * 1024, file);
            if let Some(config) = &*connection_context.decoder_config.lock() {
                writer.write_all(&config.config_buffer).ok();
            }

            *connection_context.video_recording_file.lock() = Some(writer);
            connection_context
                .has_video_recording
                .store(true, Ordering::Release);

            connection_context
                .events_sender
                .send(ServerCoreEvent::RequestIDR)
                .ok();
        }
        Err(e) => {
            error!("Failed to record video on disk: {e}");
        }
    }
}

pub fn notify_restart_driver() {
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing(),
    );
    if system
        .processes_by_name(OsStr::new(&afs::dashboard_fname()))
        .next()
        .is_some()
    {
        balvr_events::send_event(EventType::ServerRequestsSelfRestart);
    } else {
        error!("Cannot restart SteamVR. No dashboard process found on local device.");
    }
}

/// Which process owns the headset socket. The SteamVR driver is the default. The desktop
/// streamer sets this before it accepts a client, so a resolution change is applied on that
/// connection instead of asking the dashboard to restart SteamVR.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StreamerKind {
    SteamVr,
    Desktop,
}

static STREAMER_KIND: AtomicU8 = AtomicU8::new(0);

pub fn set_streamer_kind(kind: StreamerKind) {
    STREAMER_KIND.store(
        match kind {
            StreamerKind::SteamVr => 0,
            StreamerKind::Desktop => 1,
        },
        Ordering::Relaxed,
    );
}

pub fn streamer_kind() -> StreamerKind {
    match STREAMER_KIND.load(Ordering::Relaxed) {
        1 => StreamerKind::Desktop,
        _ => StreamerKind::SteamVr,
    }
}

/// VR settings. The desktop streamer reads `desktop_settings()` and `app_settings()` instead.
pub fn settings() -> Settings {
    SESSION_MANAGER.read().settings().clone()
}

/// Runs `f` on the current VR settings under the session read lock, without cloning them. Keep
/// `f` short: it holds the lock.
pub fn with_settings<R>(f: impl FnOnce(&Settings) -> R) -> R {
    f(SESSION_MANAGER.read().settings())
}

/// Reloads `session.json` from disk (read-only) so helper processes such as `balvr_xr_compositor`
/// pick up dashboard setting changes without restarting.
pub fn reload_session_from_disk() {
    let Some(layout) = FILESYSTEM_LAYOUT.get() else {
        return;
    };
    let mut reloaded = ServerSessionManager::read_only(&layout.session());
    let mut manager = SESSION_MANAGER.write();
    reloaded.set_link(manager.link());
    *manager = reloaded;
    sync_hot_settings_from(manager.settings());
}

/// Settings of a desktop session: picture, codec, layout, decoder, and audio.
pub fn desktop_settings() -> DesktopSettings {
    SESSION_MANAGER.read().desktop_settings().clone()
}

/// The desktop focus bitrate settings, or `None` when it is off. Read live; a change needs no
/// encoder rebuild.
pub fn desktop_focus_bitrate() -> Option<balvr_session::DesktopFocusBitrateConfig> {
    SESSION_MANAGER
        .read()
        .desktop_settings()
        .picture
        .focus_bitrate
        .as_option()
        .copied()
}

/// Settings every streamer shares: transport and logging.
pub fn app_settings() -> AppSettings {
    SESSION_MANAGER.read().settings().app()
}

/// The bitrate settings of the running streamer.
fn bitrate_config(session_manager: &ServerSessionManager) -> &BitrateConfig {
    match streamer_kind() {
        StreamerKind::SteamVr => &session_manager.settings().video.bitrate,
        StreamerKind::Desktop => &session_manager.desktop_settings().picture.bitrate,
    }
}

static CACHED_BITRATE_CONFIG: LazyLock<RwLock<(u64, BitrateConfig)>> = LazyLock::new(|| {
    let generation = settings_generation();
    let cfg = bitrate_config(&SESSION_MANAGER.read()).clone();
    RwLock::new((generation, cfg))
});

/// Runs `f` with the cached `BitrateConfig` for the running streamer, refreshing from
/// `SESSION_MANAGER` only when `settings_generation()` advances.
pub(crate) fn with_cached_bitrate_config<R>(f: impl FnOnce(&BitrateConfig) -> R) -> R {
    let generation = settings_generation();
    {
        let guard = CACHED_BITRATE_CONFIG.read();
        if guard.0 == generation {
            return f(&guard.1);
        }
    }
    let next = bitrate_config(&SESSION_MANAGER.read()).clone();
    let mut guard = CACHED_BITRATE_CONFIG.write();
    *guard = (generation, next);
    drop(guard);
    f(&CACHED_BITRATE_CONFIG.read().1)
}

static CACHED_HAPTICS_CONFIG: LazyLock<RwLock<(u64, bool, Option<balvr_session::HapticsConfig>)>> =
    LazyLock::new(|| {
        let generation = settings_generation();
        let lock = SESSION_MANAGER.read();
        let s = lock.settings();
        RwLock::new((
            generation,
            s.extra.logging.log_haptics,
            s.headset
                .controllers
                .as_option()
                .and_then(|c| c.haptics.as_option().cloned()),
        ))
    });

fn with_cached_haptics_config<R>(
    f: impl FnOnce(bool, Option<&balvr_session::HapticsConfig>) -> R,
) -> R {
    let generation = settings_generation();
    {
        let guard = CACHED_HAPTICS_CONFIG.read();
        if guard.0 == generation {
            return f(guard.1, guard.2.as_ref());
        }
    }
    let (log_haptics, haptics_cfg) = {
        let lock = SESSION_MANAGER.read();
        let s = lock.settings();
        (
            s.extra.logging.log_haptics,
            s.headset
                .controllers
                .as_option()
                .and_then(|c| c.haptics.as_option().cloned()),
        )
    };
    {
        let mut guard = CACHED_HAPTICS_CONFIG.write();
        *guard = (generation, log_haptics, haptics_cfg);
    }
    let guard = CACHED_HAPTICS_CONFIG.read();
    f(guard.1, guard.2.as_ref())
}

/// The running streamer's encoder-knob hash and picture-format hash.
fn stream_hashes(session_manager: &ServerSessionManager) -> (u64, u64) {
    match streamer_kind() {
        StreamerKind::SteamVr => {
            let settings = session_manager.settings();
            (
                connection::compute_stream_settings_hash(settings),
                connection::compute_bitstream_contract_hash(settings),
            )
        }
        StreamerKind::Desktop => {
            let desktop = session_manager.desktop_settings();
            (
                desktop::compute_desktop_stream_settings_hash(desktop),
                desktop::compute_desktop_contract_hash(desktop),
            )
        }
    }
}

fn disconnect_streaming_clients() {
    let mut session_manager = SESSION_MANAGER.write();
    let hostnames = session_manager
        .client_list()
        .iter()
        .filter(|(_, info)| {
            matches!(
                info.connection_state,
                ConnectionState::Streaming
                    | ConnectionState::Connecting
                    | ConnectionState::Connected
            )
        })
        .map(|(hostname, _)| hostname.clone())
        .collect::<Vec<_>>();
    for hostname in hostnames {
        session_manager.update_client_connections(
            hostname,
            ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnecting),
        );
    }
}

/// After a session write: rebuild the encoder in place when only encoder knobs changed, or drop
/// the headset connection when the picture format changed. SteamVR is left running. A SteamVR-hash
/// change is still applied on the next connection, which restarts the driver. The desktop streamer
/// compares its own desktop-settings hashes.
pub fn apply_changed_stream_settings(ctx: &ConnectionContext) {
    let (stream_hash, contract_hash, old_stream, old_contract, streaming) = {
        let session_manager = SESSION_MANAGER.read();
        let (stream_hash, contract_hash) = stream_hashes(&session_manager);
        let streaming = session_manager
            .client_list()
            .values()
            .any(|info| info.connection_state == ConnectionState::Streaming);
        let session = session_manager.session();
        (
            stream_hash,
            contract_hash,
            session.stream_settings_hash,
            session.bitstream_contract_hash,
            streaming,
        )
    };
    if stream_hash == old_stream && contract_hash == old_contract {
        return;
    }

    let contract_changed = contract_hash != old_contract;
    {
        let mut session_manager = SESSION_MANAGER.write();
        let mut session = session_manager.session_mut();
        session.stream_settings_hash = stream_hash;
        session.bitstream_contract_hash = contract_hash;
    }

    if !streaming {
        return;
    }

    if contract_changed {
        info!("Picture format changed. Reconnecting the headset. SteamVR stays open.");
        disconnect_streaming_clients();
    } else {
        ctx.events_sender
            .send(ServerCoreEvent::StreamSettingsChanged)
            .ok();
    }
}

/// Stores `fps` as the VR preferred FPS of the current link (`video.preferred_fps` over USB,
/// `video.wireless.preferred_fps` over Wi-Fi), the way the dashboard does, for SteamVR's refresh
/// rate picker. A running stream moves to the closest rate the client supports.
pub fn set_preferred_fps(fps: f32) {
    if !fps.is_finite() || fps <= 0.0 {
        warn!("Ignoring invalid preferred FPS {fps}");
        return;
    }

    let mut session_manager = SESSION_MANAGER.write();
    if session_manager.settings().video.preferred_fps == fps {
        return;
    }

    let path: &[&str] = match session_manager.link() {
        StreamLink::Usb => &["session_settings", "video", "preferred_fps"],
        StreamLink::Wifi => &["session_settings", "video", "wireless", "preferred_fps"],
    };
    let change = balvr_packets::PathValuePair {
        path: path
            .iter()
            .map(|name| balvr_packets::PathSegment::Name((*name).into()))
            .collect(),
        value: serde_json::json!(fps),
    };
    if let Err(e) = session_manager.set_session_values(vec![change]) {
        error!("Failed to set the preferred FPS to {fps}: {e}");
    } else {
        sync_hot_settings_from(session_manager.settings());
    }
}

static VR_OCCLUSION_QUADS: LazyLock<Mutex<Vec<balvr_packets::VrOcclusionQuad>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

pub fn set_vr_occlusion_quads(mut quads: Vec<balvr_packets::VrOcclusionQuad>) {
    quads.truncate(4);
    *VR_OCCLUSION_QUADS.lock() = quads;
}

pub fn has_vr_occlusion_quads() -> bool {
    !VR_OCCLUSION_QUADS.lock().is_empty()
}

pub fn vr_occlusion_quads() -> Vec<balvr_packets::VrOcclusionQuad> {
    VR_OCCLUSION_QUADS.lock().clone()
}

struct ValidSharedTexture {
    shared_handle: u64,
    width: u32,
    height: u32,
    dxgi_format: u32,
}

impl ValidSharedTexture {
    fn from_info(tex: balvr_packets::overlay_ipc::PcCompositeTextureInfo) -> Option<Self> {
        (tex.shared_handle != 0 && tex.width > 0 && tex.height > 0).then_some(Self {
            shared_handle: tex.shared_handle,
            width: tex.width,
            height: tex.height,
            dxgi_format: tex.dxgi_format,
        })
    }
}

#[derive(Default)]
struct PcCompositeState {
    panels: Vec<balvr_packets::VrPcOverlayPanel>,
    sources: Vec<balvr_packets::StreamSourceId>,
    textures: std::collections::HashMap<balvr_packets::StreamSourceId, ValidSharedTexture>,
}

static PC_COMPOSITE: LazyLock<Mutex<PcCompositeState>> =
    LazyLock::new(|| Mutex::new(PcCompositeState::default()));

pub fn set_vr_pc_overlay_panels_and_sources(
    mut panels: Vec<balvr_packets::VrPcOverlayPanel>,
    sources: Vec<balvr_packets::StreamSourceId>,
) -> bool {
    panels.truncate(8);
    let mut state = PC_COMPOSITE.lock();
    state.panels = panels;
    if state.sources != sources {
        state.sources = sources;
        true
    } else {
        false
    }
}

pub fn has_vr_pc_overlay_panels() -> bool {
    let state = PC_COMPOSITE.lock();
    !state.panels.is_empty() && !state.textures.is_empty()
}

pub fn set_pc_composite_textures(
    textures: Vec<balvr_packets::overlay_ipc::PcCompositeTextureInfo>,
) {
    let mut state = PC_COMPOSITE.lock();
    state.textures.clear();
    for tex in textures {
        let source = tex.source;
        if let Some(valid) = ValidSharedTexture::from_info(tex) {
            state.textures.insert(source, valid);
        }
    }
}

pub fn clear_pc_composite_state() {
    let mut state = PC_COMPOSITE.lock();
    state.panels.clear();
    state.sources.clear();
    state.textures.clear();
}

/// Color-correction sliders of the running streamer, copied without cloning the rest of the
/// session. `None` when the correction pass is switched off.
pub fn color_correction_config() -> Option<ColorCorrectionConfig> {
    let session_manager = SESSION_MANAGER.read();
    match streamer_kind() {
        StreamerKind::SteamVr => session_manager
            .settings()
            .video
            .color_correction
            .as_option(),
        StreamerKind::Desktop => session_manager
            .desktop_settings()
            .picture
            .color_correction
            .as_option(),
    }
    .cloned()
}

pub fn steamvr_hmd_init_config() -> SteamvrHmdInitConfig {
    SESSION_MANAGER
        .read()
        .session()
        .steamvr_hmd_init_config
        .clone()
}

/// The rates offered when no client has reported what it supports yet.
const DEFAULT_OFFERED_REFRESH_RATES: [f32; 10] = [
    60.0, 72.0, 80.0, 90.0, 100.0, 120.0, 144.0, 180.0, 200.0, 240.0,
];

/// The refresh rates to offer in SteamVR's refresh rate picker: what the last connected client
/// supports, or the default list until a client has connected (or if it reported nothing usable).
pub fn offered_refresh_rates() -> Vec<f32> {
    offered_refresh_rates_from(&steamvr_hmd_init_config().refresh_rates)
}

fn offered_refresh_rates_from(client_rates: &[f32]) -> Vec<f32> {
    let mut rates: Vec<f32> = client_rates
        .iter()
        .copied()
        .filter(|rate| rate.is_finite() && *rate > 0.0)
        .collect();
    rates.sort_by(f32::total_cmp);
    rates.dedup();

    if rates.is_empty() {
        DEFAULT_OFFERED_REFRESH_RATES.to_vec()
    } else {
        rates
    }
}

pub fn registered_button_set() -> HashSet<u64> {
    let session_manager = SESSION_MANAGER.read();
    if let Switch::Enabled(input_mapping) = &session_manager.settings().headset.controllers {
        input_mapping::registered_button_set(&input_mapping.emulation_mode)
    } else {
        HashSet::new()
    }
}

pub struct ServerCoreContext {
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    connection_context: Arc<ConnectionContext>,
    connection_thread: Arc<RwLock<Option<JoinHandle<()>>>>,
    webserver_runtime: Option<Runtime>,
    // Dropped last, after connection threads and the web server are shut down.
    _wired_ownership: balvr_adb::WiredOwnership,
}

impl ServerCoreContext {
    pub fn new() -> (Self, mpsc::Receiver<ServerCoreEvent>) {
        dbg_server_core!("Creating");
        let wired_ownership = balvr_adb::WiredOwnership::acquire_streamer()
            .expect("Cannot safely take ownership of USB headset preparation");

        if SESSION_MANAGER
            .read()
            .settings()
            .extra
            .logging
            .prefer_backtrace
        {
            unsafe { env::set_var("RUST_BACKTRACE", "1") };
        }

        SESSION_MANAGER.write().clean_client_list();

        let (events_sender, events_receiver) = mpsc::channel();

        // Create a temporary StatisticsManager until a headset connects
        let initial_settings = SESSION_MANAGER.read().settings().clone();
        let stats = StatisticsManager::new(
            initial_settings.connection.statistics_history_size,
            Duration::from_secs_f32(1.0 / 90.0),
            match (streamer_kind(), &initial_settings.headset.controllers) {
                (StreamerKind::SteamVr, Switch::Enabled(config)) => config.steamvr_pipeline_frames,
                _ => 0.0,
            },
        );

        let initial_mtp_ns =
            u64::try_from(stats.motion_to_photon_latency_average().as_nanos()).unwrap_or(u64::MAX);
        let initial_tracker_offset_ns =
            u64::try_from(stats.tracker_pose_time_offset().as_nanos()).unwrap_or(u64::MAX);

        sync_hot_settings_from(&initial_settings);
        let connection_context = Arc::new(ConnectionContext {
            events_sender,
            statistics_manager: RwLock::new(Some(stats)),
            bitrate_manager: Mutex::new(BitrateManager::new(256, 60.0)),
            tracking_manager: RwLock::new(TrackingManager::new(
                initial_settings.connection.statistics_history_size,
            )),
            recentering_origin: RwLock::new(Pose::IDENTITY),
            latest_local_view_params: RwLock::new(None),
            cached_mtp_latency_ns: AtomicU64::new(initial_mtp_ns),
            cached_tracker_pose_offset_ns: AtomicU64::new(initial_tracker_offset_ns),
            decoder_config: Mutex::new(None),
            video_mirror_sender: Mutex::new(None),
            video_recording_file: Mutex::new(None),
            has_video_mirror: AtomicBool::new(false),
            has_video_recording: AtomicBool::new(false),
            connection_threads: Mutex::new(Vec::new()),
            clients_to_be_removed: Mutex::new(HashSet::new()),
            video_channel_sender: Mutex::new(None),
            haptics_sender: Mutex::new(None),
            dashboard_status: Mutex::new(device_status::DashboardStatus::default()),
            desktop_control: Mutex::new(DesktopControl::default()),
            desktop_video: Mutex::new(DesktopVideo::default()),
            encoder_bitrate_bps: AtomicU64::new(0),
            foveal_inset_bitrate_bps: AtomicU64::new(0),
            video_payload_pool: Mutex::new(Vec::with_capacity(MAX_POOLED_VIDEO_BUFFERS)),
        });

        let webserver_runtime = Runtime::new().unwrap();
        webserver_runtime.spawn({
            let connection_context = Arc::clone(&connection_context);
            async move { balvr_common::show_err(web_server::web_server(connection_context).await) }
        });
        #[cfg(target_os = "linux")]
        webserver_runtime.spawn(rt_priority_linux::run_priority_booster());

        (
            Self {
                lifecycle_state: Arc::new(RwLock::new(LifecycleState::StartingUp)),
                connection_context,
                connection_thread: Arc::new(RwLock::new(None)),
                webserver_runtime: Some(webserver_runtime),
                _wired_ownership: wired_ownership,
            },
            events_receiver,
        )
    }

    pub fn start_connection(&self) {
        dbg_server_core!("start_connection");

        // Note: Idle state is not used on the server side
        *self.lifecycle_state.write() = LifecycleState::Resumed;

        let connection_context = Arc::clone(&self.connection_context);
        let lifecycle_state = Arc::clone(&self.lifecycle_state);
        *self.connection_thread.write() = Some(thread::spawn(move || {
            connection::handshake_loop(connection_context, lifecycle_state);
        }));
    }

    pub fn get_device_motion(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
    ) -> Option<DeviceMotion> {
        dbg_server_core!("get_device_motion: dev={device_id} sample_ts={sample_timestamp:?}");

        self.connection_context
            .tracking_manager
            .read()
            .get_device_motion(device_id, sample_timestamp)
    }

    pub fn get_latest_device_motion(&self, device_id: u64) -> Option<(Duration, DeviceMotion)> {
        self.connection_context
            .tracking_manager
            .read()
            .get_latest_device_motion(device_id)
    }

    pub fn get_device_acceleration(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
    ) -> (Vec3, Vec3) {
        self.connection_context
            .tracking_manager
            .read()
            .get_device_acceleration(device_id, sample_timestamp)
    }

    pub fn get_hand_skeleton(
        &self,
        hand_type: HandType,
        timestamp: Duration,
    ) -> Option<[Pose; 26]> {
        dbg_server_core!("get_hand_skeleton: hand={hand_type:?} ts={timestamp:?}");

        self.connection_context
            .tracking_manager
            .read()
            .get_hand_skeleton(hand_type, timestamp)
            .copied()
    }

    /// Return head-local gaze for an exact retained tracking timestamp, with -Z along the gaze.
    /// Returns None if the sample has no gaze or is no longer in the bounded history.
    pub fn get_combined_eye_gaze(&self, sample_timestamp: Duration) -> Option<Quat> {
        self.get_eye_sample(sample_timestamp)
            .and_then(|sample| sample.gaze)
    }

    /// Return the eye state for an exact retained tracking timestamp. None if the sample is no
    /// longer in the bounded history.
    pub fn get_eye_sample(&self, sample_timestamp: Duration) -> Option<EyeSample> {
        dbg_server_core!("get_eye_sample: sample_ts={sample_timestamp:?}");

        self.connection_context
            .tracking_manager
            .read()
            .get_eye_sample(sample_timestamp)
    }

    /// Acquires `tracking_manager.read()` once so callers can fetch head, controllers,
    /// accelerations, skeletons, eyes, and body trackers under a single lock acquisition.
    pub fn with_tracking_manager<R>(&self, f: impl FnOnce(&TrackingManager) -> R) -> R {
        let guard = self.connection_context.tracking_manager.read();
        f(&guard)
    }

    /// Returns active VR overlay occlusion quads transformed from client STAGE space into the
    /// server's recentered tracking space (matching `HEAD_POSE_QUEUE` / `SessionSnapshot`).
    pub fn vr_occlusion_quads_recentered(&self) -> Vec<balvr_packets::VrOcclusionQuad> {
        let mut quads = vr_occlusion_quads();
        if quads.is_empty() {
            return quads;
        }
        let tm = self.connection_context.tracking_manager.read();
        for q in &mut quads {
            let pose = tm.recenter_pose(Pose {
                orientation: Quat::from_array(q.orientation).normalize(),
                position: Vec3::from_array(q.position),
            });
            q.position = pose.position.to_array();
            q.orientation = pose.orientation.to_array();
        }
        quads
    }

    /// Returns active PC-composited VR overlay overflow quads resolved against the sidecar's
    /// exported D3D11 KMT shared textures and transformed into the server's recentered space.
    pub fn vr_pc_overlay_quads_recentered(
        &self,
    ) -> Vec<balvr_common::openxr_session::VrPcOverlayQuad> {
        let state = PC_COMPOSITE.lock();
        if state.panels.is_empty() || state.textures.is_empty() {
            return Vec::new();
        }
        let tm = self.connection_context.tracking_manager.read();
        let mut out = Vec::with_capacity(state.panels.len());
        for p in &state.panels {
            let Some(tex) = state.textures.get(&p.source) else {
                continue;
            };
            let pose = tm.recenter_pose(Pose {
                orientation: Quat::from_array(p.orientation).normalize(),
                position: Vec3::from_array(p.position),
            });
            out.push(balvr_common::openxr_session::VrPcOverlayQuad {
                position: pose.position.to_array(),
                orientation: pose.orientation.to_array(),
                size: p.size,
                uv: p.uv,
                opacity: p.opacity,
                curve: p.curve,
                shared_handle: tex.shared_handle,
                width: tex.width,
                height: tex.height,
                dxgi_format: tex.dxgi_format,
            });
        }
        out
    }

    pub fn get_motion_to_photon_latency(&self) -> Duration {
        dbg_server_core!("get_motion_to_photon_latency");

        let latency = Duration::from_nanos(
            self.connection_context
                .cached_mtp_latency_ns
                .load(Ordering::Relaxed),
        );

        let max_prediction =
            Duration::from_millis(HOT_SETTINGS.max_prediction_ms.load(Ordering::Relaxed));

        if latency > max_prediction {
            // Pose polling calls this many times per frame. Logging each one stalls the stream
            // once latency is already high.
            static LAST_WARN: Mutex<Option<Instant>> = Mutex::new(None);
            let mut last_warn = LAST_WARN.lock();
            let now = Instant::now();
            if last_warn.is_none_or(|then| now.duration_since(then) >= Duration::from_secs(1)) {
                warn!("Latency is too high. Clamping prediction");
                *last_warn = Some(now);
            }

            max_prediction
        } else {
            latency
        }
    }

    pub fn get_tracker_pose_time_offset(&self) -> Duration {
        dbg_server_core!("get_tracker_pose_time_offset");

        Duration::from_nanos(
            self.connection_context
                .cached_tracker_pose_offset_ns
                .load(Ordering::Relaxed),
        )
    }

    /// Replaces what the PC can capture and the desktop streams it encodes. A streaming headset
    /// gets it now, a connecting one when it starts streaming.
    pub fn publish_desktop_streams(&self, streams: DesktopStreams) {
        dbg_server_core!("publish_desktop_streams");

        self.connection_context
            .desktop_control
            .lock()
            .publish_streams(streams);
    }

    /// Has a streaming headset show `show.source` on a new panel, in its 3D layout.
    pub fn show_desktop_source(&self, show: balvr_packets::DesktopShowSource) {
        dbg_server_core!("show_desktop_source");

        self.connection_context
            .desktop_control
            .lock()
            .send(&balvr_packets::ServerControlPacket::DesktopShowSource(show));
    }

    /// Playback of every open video, for a streaming headset's panel controls.
    pub fn send_desktop_player_states(&self, states: Vec<balvr_packets::DesktopPlayerState>) {
        self.connection_context.desktop_control.lock().send(
            &balvr_packets::ServerControlPacket::DesktopPlayerStates(states),
        );
    }

    /// Stores the decoder setup (parameter sets or sequence header) of one desktop stream and
    /// sends it to a streaming headset. It is sent again on every IDR request.
    pub fn set_desktop_decoder_config(&self, stream: u8, codec: CodecType, config_nal: Vec<u8>) {
        dbg_server_core!("set_desktop_decoder_config");

        self.connection_context
            .desktop_control
            .lock()
            .set_decoder_config(
                stream,
                DecoderInitializationConfig {
                    codec,
                    config_buffer: config_nal,
                    ext_str: String::new(),
                },
            );
    }

    /// Sends one packet of a desktop stream. Every stream's picture of one capture carries the
    /// same timestamp; statistics and the bitrate manager count them as one frame.
    pub fn send_desktop_video(
        &self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        foveation_center: Option<[f32; 2]>,
        nal: Vec<u8>,
    ) {
        dbg_server_core!("send_desktop_video");

        let ctx = &self.connection_context;
        let avoid_video_glitching = HOT_SETTINGS.avoid_video_glitching.load(Ordering::Relaxed);
        let Some(outcome) = ctx.desktop_video.lock().send(
            stream,
            timestamp,
            is_idr,
            is_frame_complete,
            foveation_center,
            nal,
            avoid_video_glitching,
        ) else {
            return;
        };

        if outcome.request_idr {
            ctx.events_sender
                .send(ServerCoreEvent::DesktopRequestIdr(stream))
                .ok();
        }

        // Read before taking the statistics locks, which other threads take after the session.
        let adapt_to_framerate = outcome
            .frame_started
            .then(|| with_cached_bitrate_config(|cfg| cfg.adapt_to_framerate.clone()));
        if let Some(stats) = &mut *ctx.statistics_manager.write() {
            let mut bitrate_manager = ctx.bitrate_manager.lock();
            if let Some(adapt_to_framerate) = &adapt_to_framerate {
                stats.report_desktop_frame_started(timestamp);
                bitrate_manager.report_frame_present(adapt_to_framerate);
            }
            match outcome.picture_complete {
                Some((bytes, true)) => {
                    let encoder_latency = stats.report_frame_encoded(timestamp, bytes);
                    bitrate_manager.report_frame_encoded(timestamp, encoder_latency, bytes);
                }
                Some((bytes, false)) => {
                    stats.add_frame_bytes(timestamp, bytes);
                    bitrate_manager.add_frame_bytes(timestamp, bytes);
                }
                None => (),
            }
        }
    }

    /// Bitrate for all desktop streams together, from the desktop `picture.bitrate` settings
    /// through the bitrate manager. Zero until the first update after a connection.
    pub fn desktop_bitrate_bps(&self) -> u64 {
        dbg_server_core!("desktop_bitrate_bps");

        self.update_encoder_params();
        self.connection_context
            .encoder_bitrate_bps
            .load(Ordering::Relaxed)
    }

    pub fn send_haptics(&self, haptics: Haptics) {
        dbg_server_core!("send_haptics");

        let mapped = with_cached_haptics_config(|log_haptics, config| {
            if log_haptics {
                balvr_events::send_event(EventType::Haptics(HapticsEvent {
                    path: DEVICE_ID_TO_PATH.get(&haptics.device_id).map_or_else(
                        || format!("Unknown (ID: {:#16x})", haptics.device_id),
                        |p| (*p).to_owned(),
                    ),
                    duration: haptics.duration,
                    frequency: haptics.frequency,
                    amplitude: haptics.amplitude,
                }))
            }
            config.map(|cfg| haptics::map_haptics(cfg, haptics))
        });

        if let (Some(mapped), Some(sender)) =
            (mapped, &mut *self.connection_context.haptics_sender.lock())
        {
            sender.send_header(&mapped).ok();
        }
    }

    pub fn set_video_config_nals(&self, config_buffer: Vec<u8>, codec: CodecType) {
        dbg_server_core!("set_video_config_nals");

        if let Some(sender) = &*self.connection_context.video_mirror_sender.lock() {
            sender.send(config_buffer.clone()).ok();
        }

        if let Some(file) = &mut *self.connection_context.video_recording_file.lock() {
            file.write_all(&config_buffer).ok();
        }

        *self.connection_context.decoder_config.lock() = Some(DecoderInitializationConfig {
            codec,
            config_buffer,
            ext_str: String::new(),
        });
    }

    /// Copies `data` into a warm recycled `Vec<u8>` from the connection's video payload pool,
    /// avoiding per-frame 100-500 KB OS heap allocations on encoder and OpenXR IPC threads.
    pub fn alloc_video_payload(&self, data: &[u8]) -> Vec<u8> {
        let mut buf = self
            .connection_context
            .video_payload_pool
            .lock()
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(data.len()));
        buf.clear();
        buf.extend_from_slice(data);
        buf
    }

    #[expect(clippy::too_many_arguments)]
    pub fn send_video_nal(
        &self,
        timestamp: Duration,
        global_view_params: [ViewParams; 2],
        foveation_center_shifts: Option<[[f32; 2]; 2]>,
        transport_toe_k: f32,
        is_idr: bool,
        is_frame_complete: bool,
        eye_index: u8,
        nal_buffer: Vec<u8>,
    ) {
        dbg_server_core!("send_video_nal");

        let avoid_video_glitching = HOT_SETTINGS.avoid_video_glitching.load(Ordering::Relaxed);
        let rolling_secs = HOT_SETTINGS.rolling_video_secs.load(Ordering::Relaxed);
        let rolling_interval = (rolling_secs > 0).then(|| Duration::from_secs(rolling_secs));

        if let Some(channel) = &mut *self.connection_context.video_channel_sender.lock() {
            let buffer_size = nal_buffer.len();
            // Size of this eye's whole picture once its last packet is here. With per-eye
            // streams the right eye is a second picture of the same frame and is added to it.
            let picture_bytes = {
                let slot = &mut channel.pending_frame_bytes[usize::from(eye_index.min(1))];
                let total = match slot.as_mut() {
                    Some((pending_timestamp, bytes)) if *pending_timestamp == timestamp => {
                        *bytes += buffer_size;
                        *bytes
                    }
                    _ => {
                        *slot = Some((timestamp, buffer_size));
                        buffer_size
                    }
                };
                if is_frame_complete {
                    *slot = None;
                }
                total
            };

            if let Some(interval) = rolling_interval {
                let now = Instant::now();
                let due = match channel.rolling {
                    RollingRotation::Recording { started_at } => now > started_at + interval,
                    RollingRotation::AwaitingIdr { .. } => true,
                };
                if due {
                    if is_idr {
                        let codec =
                            codec_from_u8(HOT_SETTINGS.preferred_codec.load(Ordering::Relaxed));
                        create_recording_file(&self.connection_context, codec);
                        channel.rolling = RollingRotation::Recording { started_at: now };
                    } else {
                        let should_request = match channel.rolling {
                            RollingRotation::Recording { .. } => true,
                            RollingRotation::AwaitingIdr { last_request_at } => {
                                now.duration_since(last_request_at) >= ROLLING_IDR_RETRY_INTERVAL
                            }
                        };
                        if should_request {
                            self.connection_context
                                .events_sender
                                .send(ServerCoreEvent::RequestIDR)
                                .ok();
                            channel.rolling = RollingRotation::AwaitingIdr {
                                last_request_at: now,
                            };
                        }
                    }
                }
            }

            match channel.recovery.on_slice(
                timestamp,
                is_idr,
                is_frame_complete,
                avoid_video_glitching,
            ) {
                SliceDecision::Send => {
                    if self
                        .connection_context
                        .has_video_mirror
                        .load(Ordering::Acquire)
                        && let Some(sender) = &*self.connection_context.video_mirror_sender.lock()
                    {
                        sender.send(nal_buffer.clone()).ok();
                    }

                    if self
                        .connection_context
                        .has_video_recording
                        .load(Ordering::Acquire)
                        && let Some(file) =
                            &mut *self.connection_context.video_recording_file.lock()
                    {
                        file.write_all(&nal_buffer).ok();
                    }

                    let kind = if eye_index == 0 {
                        VideoFrameKind::LeftOrSideBySide
                    } else {
                        VideoFrameKind::Right
                    };
                    let sender_result = channel.sender.try_send(VideoPacket {
                        header: VideoPacketHeader {
                            timestamp,
                            global_view_params,
                            foveation_center_shifts,
                            is_idr,
                            is_frame_complete,
                            kind,
                            transport_toe_k,
                        },
                        payload: nal_buffer,
                        enqueued_at: Instant::now(),
                    });
                    if let Err(err) = sender_result {
                        let is_full = matches!(err, TrySendError::Full(_));
                        let dropped = match err {
                            TrySendError::Full(pkt) | TrySendError::Disconnected(pkt) => pkt,
                        };
                        recycle_video_payload(&self.connection_context, dropped.payload);
                        if is_full {
                            channel.recovery.on_send_full(timestamp, is_frame_complete);
                            self.connection_context
                                .events_sender
                                .send(ServerCoreEvent::RequestIDR)
                                .ok();
                            warn!("Dropping video packet. Reason: Can't push to network");
                        }
                    }
                }
                SliceDecision::DropBrokenFrame => {
                    recycle_video_payload(&self.connection_context, nal_buffer);
                }
                SliceDecision::DropWaitingForIdr => {
                    recycle_video_payload(&self.connection_context, nal_buffer);
                    warn!("Dropping video packet. Reason: Waiting for IDR frame");
                }
            }

            if is_frame_complete {
                if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
                    if eye_index == 0 {
                        let encoder_latency = stats.report_frame_encoded(timestamp, picture_bytes);

                        self.connection_context
                            .bitrate_manager
                            .lock()
                            .report_frame_encoded(timestamp, encoder_latency, picture_bytes);
                    } else {
                        stats.add_frame_bytes(timestamp, picture_bytes);
                        self.connection_context
                            .bitrate_manager
                            .lock()
                            .add_frame_bytes(timestamp, picture_bytes);
                    }
                }
            }
        }
    }

    /// Sends one foveal 4:4:4 inset picture. The inset is optional on the client, so it stays out
    /// of the H.264 IDR and corruption bookkeeping and the recording: a packet that does not fit
    /// in the queue is dropped. It is not marked IDR either, so the send thread never treats it as
    /// a newer intra frame that replaces queued H.264 data. Its bytes count in the statistics and
    /// the bitrate manager, since it shares the link with the picture.
    pub fn send_foveal_inset(
        &self,
        timestamp: Duration,
        global_view_params: [ViewParams; 2],
        foveation_center_shifts: Option<[[f32; 2]; 2]>,
        origins: [[u16; 2]; 2],
        buffer: Vec<u8>,
    ) {
        dbg_server_core!("send_foveal_inset");

        if let Some(VideoChannel { sender, .. }) =
            &*self.connection_context.video_channel_sender.lock()
        {
            let size_bytes = buffer.len();
            let result = sender.try_send(VideoPacket {
                header: VideoPacketHeader {
                    timestamp,
                    global_view_params,
                    foveation_center_shifts,
                    is_idr: false,
                    is_frame_complete: true,
                    kind: VideoFrameKind::FovealInset { origins },
                    transport_toe_k: 0.0,
                },
                payload: buffer,
                enqueued_at: Instant::now(),
            });
            if let Err(err) = result {
                let is_full = matches!(err, TrySendError::Full(_));
                let dropped = match err {
                    TrySendError::Full(pkt) | TrySendError::Disconnected(pkt) => pkt,
                };
                recycle_video_payload(&self.connection_context, dropped.payload);
                if is_full {
                    debug!("Dropping foveal inset. Reason: Can't push to network");
                }
                return;
            }
            if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
                stats.add_frame_bytes(timestamp, size_bytes);
            }
            self.connection_context
                .bitrate_manager
                .lock()
                .report_foveal_inset_sent(timestamp, size_bytes);
        }
    }

    /// The foveal inset's bitrate when Adaptive bitrate sets it. None keeps its own setting.
    pub fn foveal_inset_bitrate_bps(&self) -> Option<u64> {
        Some(
            self.connection_context
                .foveal_inset_bitrate_bps
                .load(Ordering::Relaxed),
        )
        .filter(|&bps| bps > 0)
    }

    pub fn get_dynamic_encoder_params(&self) -> Option<DynamicEncoderParams> {
        dbg_server_core!("get_dynamic_encoder_params");

        self.update_encoder_params()
    }

    /// Asks the bitrate manager for new encoder parameters from the running streamer's bitrate
    /// settings. Some when they changed.
    fn update_encoder_params(&self) -> Option<DynamicEncoderParams> {
        let update = with_cached_bitrate_config(|cfg| {
            self.connection_context
                .bitrate_manager
                .lock()
                .get_encoder_params(cfg)
        });

        update.map(|(params, stats)| {
            if let Some(stats_manager) = &mut *self.connection_context.statistics_manager.write() {
                stats_manager.report_throughput_stats(stats);
            }
            self.connection_context
                .encoder_bitrate_bps
                .store(params.bitrate_bps as u64, Ordering::Relaxed);
            self.connection_context.foveal_inset_bitrate_bps.store(
                params.foveal_inset_bitrate_bps.map_or(0, |bps| bps as u64),
                Ordering::Relaxed,
            );
            params
        })
    }

    pub fn report_composed(&self, target_timestamp: Duration, offset: Duration) {
        dbg_server_core!("report_composed");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
            stats.report_frame_composed(target_timestamp, offset);
        }
    }

    pub fn report_present(&self, target_timestamp: Duration, offset: Duration) {
        dbg_server_core!("report_present");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
            stats.report_frame_present(target_timestamp, offset);
        }

        if HOT_SETTINGS
            .adapt_to_framerate_enabled
            .load(Ordering::Relaxed)
        {
            with_cached_bitrate_config(|cfg| {
                self.connection_context
                    .bitrate_manager
                    .lock()
                    .report_frame_present(&cfg.adapt_to_framerate);
            });
        } else {
            self.connection_context
                .bitrate_manager
                .lock()
                .report_frame_present(&Switch::Disabled);
        }
    }

    pub fn duration_until_next_vsync(&self) -> Option<Duration> {
        dbg_server_core!("duration_until_next_vsync");

        self.connection_context
            .statistics_manager
            .write()
            .as_mut()
            .map(|stats| stats.duration_until_next_vsync())
    }
}

impl Drop for ServerCoreContext {
    fn drop(&mut self) {
        dbg_server_core!("Drop");
        game_window::set_active_game_pid(None);

        // Invoke connection runtimes shutdown
        *self.lifecycle_state.write() = LifecycleState::ShuttingDown;

        dbg_server_core!("Setting clients as Disconnecting");
        {
            let mut session_manager_lock = SESSION_MANAGER.write();

            let hostnames = session_manager_lock
                .client_list()
                .iter()
                .filter(|&(_, info)| {
                    !matches!(
                        info.connection_state,
                        ConnectionState::Disconnected | ConnectionState::Disconnecting
                    )
                })
                .map(|(hostname, _)| hostname.clone())
                .collect::<Vec<_>>();

            for hostname in hostnames {
                session_manager_lock.update_client_connections(
                    hostname,
                    ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnecting),
                );
            }
        }

        dbg_server_core!("Joining connection thread");
        if let Some(thread) = self.connection_thread.write().take() {
            thread.join().ok();
        }

        // apply openvr config for the next launch
        if streamer_kind() == StreamerKind::SteamVr {
            dbg_server_core!("Setting restart settings cache");
            let mut session_manager_lock = SESSION_MANAGER.write();
            let new_steamvr_hmd_init_config = session_manager_lock
                .session()
                .steamvr_hmd_init_config
                .clone();
            let settings = session_manager_lock.settings();
            let new_hash =
                connection::compute_restart_settings_hash(&new_steamvr_hmd_init_config, settings);
            let stream_hash = connection::compute_stream_settings_hash(settings);
            let contract_hash = connection::compute_bitstream_contract_hash(settings);
            let mut session = session_manager_lock.session_mut();
            session.steamvr_hmd_init_config = new_steamvr_hmd_init_config;
            session.restart_settings_hash = new_hash;
            session.stream_settings_hash = stream_hash;
            session.bitstream_contract_hash = contract_hash;
        }

        self.webserver_runtime.take();
        balvr_server_io::flush_pending_session_saves();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_OFFERED_REFRESH_RATES, SESSION_MANAGER, offered_refresh_rates_from,
        set_preferred_fps,
    };

    #[test]
    fn offered_rates_follow_the_client_and_fall_back_to_the_default_list() {
        assert_eq!(
            offered_refresh_rates_from(&[120.0, 72.0, 90.0, 90.0]),
            [72.0, 90.0, 120.0]
        );

        // Nothing reported, or nothing usable: the default list.
        let default = DEFAULT_OFFERED_REFRESH_RATES.to_vec();
        assert_eq!(offered_refresh_rates_from(&[]), default);
        assert_eq!(
            offered_refresh_rates_from(&[0.0, -72.0, f32::NAN, f32::INFINITY]),
            default
        );
        // Unusable entries are dropped, not the whole list.
        assert_eq!(offered_refresh_rates_from(&[f32::NAN, 90.0]), [90.0]);
    }

    #[test]
    fn preferred_fps_is_stored_in_the_vr_settings_only() {
        let desktop_fps = SESSION_MANAGER
            .read()
            .desktop_settings()
            .picture
            .preferred_fps;

        set_preferred_fps(72.0);
        assert_eq!(SESSION_MANAGER.read().settings().video.preferred_fps, 72.0);
        // The desktop streamer has its own preferred FPS.
        assert_eq!(
            SESSION_MANAGER
                .read()
                .desktop_settings()
                .picture
                .preferred_fps,
            desktop_fps
        );

        // Values that cannot be a refresh rate leave the setting alone.
        set_preferred_fps(f32::NAN);
        set_preferred_fps(-1.0);
        assert_eq!(SESSION_MANAGER.read().settings().video.preferred_fps, 72.0);
    }

    #[test]
    fn stream_recovery_keeps_waiting_for_idr_when_first_idr_slice_drops() {
        use super::{SliceDecision, StreamRecovery};
        use std::time::Duration;

        let mut recovery = StreamRecovery::WaitingForIdr;
        let t1 = Duration::from_millis(10);
        let t2 = Duration::from_millis(20);
        let t3 = Duration::from_millis(30);

        // Slice 0 of IDR t1 is eligible to send, then fails because the queue is full.
        assert_eq!(
            recovery.on_slice(t1, true, false, true),
            SliceDecision::Send
        );
        recovery.on_send_full(t1, false);

        // Slice 1 of the same broken IDR must be dropped AND must not clear WaitingForIdr.
        assert_eq!(
            recovery.on_slice(t1, true, true, true),
            SliceDecision::DropBrokenFrame
        );
        assert_eq!(recovery, StreamRecovery::WaitingForIdr);

        // Subsequent P-frame t2 is dropped while waiting for a fresh IDR.
        assert_eq!(
            recovery.on_slice(t2, false, true, true),
            SliceDecision::DropWaitingForIdr
        );
        assert_eq!(recovery, StreamRecovery::WaitingForIdr);

        // Fresh complete IDR t3 restores Healthy state.
        assert_eq!(recovery.on_slice(t3, true, true, true), SliceDecision::Send);
        assert_eq!(recovery, StreamRecovery::Healthy);
    }
}
