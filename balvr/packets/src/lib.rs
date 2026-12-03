use balvr_common::{
    BalvrFoveatedEncodingParams, BodySkeleton, ConnectionState, DeviceMotion, LogSeverity, Pose,
    ViewParams,
    anyhow::{Error, Result},
    glam::{Quat, UVec2, Vec2},
    semver::Version,
    settings_schema::Switch,
};
use balvr_session::{
    AppSettings, ClientToneMappingConfig, ClientsidePostProcessingConfig, CodecType,
    DesktopSettings, PassthroughMode, PerformanceLevel, PicoColorBoostConfig, SessionConfig,
    Settings, StreamLink,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json as json;
use std::{
    collections::HashSet,
    fmt::{self, Debug, Write as _},
    net::IpAddr,
    sync::LazyLock,
    time::Duration,
};

pub const TRACKING: u16 = 0;
pub const HAPTICS: u16 = 1;
pub const AUDIO: u16 = 2;
pub const VIDEO: u16 = 3;
pub const STATISTICS: u16 = 4;
pub const DESKTOP_VIDEO: u16 = 5;

/// Sent via `ClientControlPacket::Reserved` when the client resumes rendering after a short
/// OpenXR `STOPPING` pause (e.g. double-tap system passthrough) to request a fresh IDR frame
/// without triggering adaptive-bitrate decoder-saturation backoff.
pub const VIDEO_RESUME_SIGNAL: &str = "balvr.video.resume";

/// Port used by the PC background launcher agent (TCP for control, UDP for LAN discovery).
/// Forwarded over USB via `adb reverse tcp:9945 tcp:9945` so the headset can reach `127.0.0.1:9945`.
pub const LAUNCHER_PORT: u16 = 9945;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum LauncherMode {
    Idle,
    LaunchingVr,
    Vr,
    LaunchingDesktop,
    Desktop,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LauncherStatus {
    pub pc_name: String,
    pub mode: LauncherMode,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum LauncherRequest {
    Status { client_hostname: String },
    LaunchVr { client_hostname: String },
    LaunchDesktop { client_hostname: String },
    StopAll { client_hostname: String },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum LauncherResponse {
    Status(LauncherStatus),
    Accepted(LauncherStatus),
    Untrusted,
    Error(String),
}

impl LauncherRequest {
    pub fn to_json_bytes(&self) -> Result<Vec<u8>> {
        let mut s = json::to_string(self)?;
        s.push('\n');
        Ok(s.into_bytes())
    }
}

impl LauncherResponse {
    pub fn from_json_str(s: &str) -> Result<Self> {
        Ok(json::from_str(s.trim())?)
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct VideoStreamingCapabilitiesExt {
    // Nothing for now
}

#[derive(Serialize, Deserialize, Clone)]
pub struct VideoStreamingCapabilities {
    pub default_view_resolution: UVec2,
    pub max_view_resolution: UVec2,
    pub refresh_rates: Vec<f32>,
    pub microphone_sample_rate: u32,
    pub foveated_encoding: bool,
    pub encoder_high_profile: bool,
    pub encoder_10_bits: bool,
    pub encoder_av1: bool,
    pub prefer_10bit: bool,
    pub preferred_encoding_gamma: f32,
    pub prefer_hdr: bool,
    pub ext_str: String,
}

impl VideoStreamingCapabilities {
    pub fn with_ext(self, ext: VideoStreamingCapabilitiesExt) -> Self {
        Self {
            ext_str: json::to_string(&ext).unwrap(),
            ..self
        }
    }

    pub fn ext(&self) -> Result<VideoStreamingCapabilitiesExt> {
        let _ext_json = json::from_str::<json::Value>(&self.ext_str)?;

        // decode values here

        Ok(VideoStreamingCapabilitiesExt {})
    }
}

#[derive(Serialize, Deserialize)]
pub struct ConnectionAcceptedInfo {
    pub client_protocol_id: u64,
    pub platform_string: String,
    pub server_ip: IpAddr, // must be unused for now
    pub streaming_capabilities: Option<VideoStreamingCapabilities>,
}

#[derive(Serialize, Deserialize)]
pub enum ClientConnectionResult {
    ConnectionAccepted(Box<ConnectionAcceptedInfo>),
    ClientStandby,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ClientNegotiatedStreamingConfig {
    pub view_resolution: UVec2,
    pub refresh_rate_hint: f32,
    pub game_audio_sample_rate: u32,
    pub foveated_encoding: Option<BalvrFoveatedEncodingParams>,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    pub wired: bool,
    /// Each eye is its own encoded picture. False keeps the side-by-side frame.
    pub per_eye_streams: bool,
    /// Side of the square foveal 4:4:4 inset per eye, in encoded pixels. None when disabled.
    pub foveal_inset_size: Option<u32>,
}

/// What the client needs to show a desktop session.
#[derive(Serialize, Deserialize, Clone)]
pub struct DesktopNegotiatedConfig {
    pub refresh_rate_hint: f32,
    pub game_audio_sample_rate: u32,
    pub codec: CodecType,
    pub enable_hdr: bool,
    pub encoding_gamma: f32,
    pub wired: bool,
}

#[derive(Serialize, Deserialize, Clone)]
pub enum NegotiatedStream {
    Vr(ClientNegotiatedStreamingConfig),
    Desktop(DesktopNegotiatedConfig),
}

#[derive(Serialize, Deserialize)]
pub struct StreamConfigPacket {
    pub session: String, // JSON session that allows for extrapolation
    pub negotiated: NegotiatedStream,
}

#[derive(Clone)]
pub struct VrStreamConfig {
    pub server_version: Version,
    pub settings: Settings,
    pub negotiated_config: ClientNegotiatedStreamingConfig,
}

#[derive(Clone)]
pub struct DesktopStreamConfig {
    pub server_version: Version,
    pub app: AppSettings,
    pub settings: DesktopSettings,
    pub negotiated_config: DesktopNegotiatedConfig,
}

#[derive(Clone)]
pub enum ClientStreamConfig {
    Vr(VrStreamConfig),
    Desktop(DesktopStreamConfig),
}

impl ClientStreamConfig {
    pub fn app(&self) -> AppSettings {
        match self {
            Self::Vr(config) => config.settings.app(),
            Self::Desktop(config) => config.app.clone(),
        }
    }

    pub fn server_version(&self) -> &Version {
        match self {
            Self::Vr(config) => &config.server_version,
            Self::Desktop(config) => &config.server_version,
        }
    }
}

impl StreamConfigPacket {
    pub fn new(session: &SessionConfig, negotiated: NegotiatedStream) -> Result<Self> {
        Ok(Self {
            session: json::to_string(session)?,
            negotiated,
        })
    }

    /// Decodes the session the server sent, resolved for the link the stream uses.
    pub fn to_stream_config(self) -> Result<ClientStreamConfig> {
        let mut session_config = SessionConfig::default();
        session_config.merge_from_json(&json::from_str(&self.session)?)?;
        let settings = session_config.to_settings();

        Ok(match self.negotiated {
            NegotiatedStream::Vr(negotiated_config) => ClientStreamConfig::Vr(VrStreamConfig {
                server_version: session_config.server_version,
                settings: settings.for_link(StreamLink::from_wired(negotiated_config.wired)),
                negotiated_config,
            }),
            NegotiatedStream::Desktop(negotiated_config) => {
                ClientStreamConfig::Desktop(DesktopStreamConfig {
                    app: settings.app(),
                    settings: session_config
                        .to_desktop_settings()
                        .for_link(StreamLink::from_wired(negotiated_config.wired)),
                    server_version: session_config.server_version,
                    negotiated_config,
                })
            }
        })
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct DecoderInitializationConfig {
    pub codec: CodecType,
    pub config_buffer: Vec<u8>, // e.g. SPS + PPS NALs
    pub ext_str: String,
}

#[derive(Serialize, Deserialize)]
pub enum ServerControlPacket {
    StartStream,
    DecoderConfig(DecoderInitializationConfig),
    Restarting,
    KeepAlive,
    RealTimeConfig(RealTimeConfig),
    Reserved(String),
    ReservedBuffer(Vec<u8>),
    /// The rate the client's display and input polling should run at from now on, chosen from
    /// the client's advertised refresh rates. Sent while streaming, without a reconnection.
    /// Kept after the reserved variants so older clients see the same indices for those.
    RefreshRateChanged(f32),
    /// What the PC can capture and what each desktop stream holds.
    DesktopStreams(DesktopStreams),
    /// Decoder setup for one desktop stream.
    DesktopDecoderConfig {
        stream: u8,
        config: DecoderInitializationConfig,
    },
    /// Show this source on a new panel: a video just opened on the PC.
    DesktopShowSource(DesktopShowSource),
    /// Playback of every open video, for their panels' controls. Sent several times a second
    /// while a video is open.
    DesktopPlayerStates(Vec<DesktopPlayerState>),
    /// Periodic PC host telemetry for the headset Wrist Watch HUD (sent every ~2 s).
    PcTelemetry(PcTelemetry),
    /// A Windows toast notification forwarded to the headset's floating VR notification banner.
    VrNotification(VrNotification),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct VrNotification {
    pub app: String,
    pub title: String,
    pub body: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct PcTelemetry {
    pub cpu_pct: u8,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BatteryInfo {
    pub device_id: u64,
    pub gauge_value: f32, // range [0, 1]
    pub is_plugged: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum ButtonValue {
    Binary(bool),
    Scalar(f32),
}

#[derive(Serialize, Deserialize)]
pub struct ButtonEntry {
    pub path_id: u64,
    pub value: ButtonValue,
}

#[derive(Serialize, Deserialize)]
pub enum ClientControlPacket {
    PlayspaceSync(Option<Vec2>),
    RequestIdr,
    KeepAlive,
    StreamReady, // This flag notifies the server the client streaming socket is ready listening
    LocalViewParams([ViewParams; 2]), // In relation to head
    Battery(BatteryInfo),
    Buttons(Vec<ButtonEntry>),
    ActiveInteractionProfile {
        device_id: u64,
        profile_id: u64,
        input_ids: HashSet<u64>,
    },
    Log {
        level: LogSeverity,
        message: String,
    },
    ProximityState(bool),
    Reserved(String),
    ReservedBuffer(Vec<u8>),
    /// A trigger click aimed at the desktop panel. `x` and `y` are 0..1 across the captured
    /// picture, origin at the top left. `pressed` is false when the trigger is released.
    DesktopPointer(DesktopPointer),
    /// Thumbstick scroll at a point on the desktop picture. New variants stay at the end so
    /// existing packet indices do not move.
    DesktopScroll(DesktopScroll),
    /// Move the desktop cursor to a ray hit. Sent while no mouse button is held.
    DesktopCursor(DesktopCursor),
    /// The panel should show this desktop or window from now on.
    DesktopSelect(DesktopSelect),
    /// The desktop or window under the eye gaze, or the head direction without eye tracking.
    /// `None` when no panel is there. Sent when it changes and again every second.
    DesktopLook(Option<StreamSourceId>),
    /// The headset started a new decoder for this desktop stream. Only a key frame of that
    /// stream gives it a picture to build on.
    DesktopRequestIdr(u8),
    /// The panel with this id was deleted. Its source is no longer shown by it.
    DesktopClosePanel(u64),
    /// What the headset's panels need from each shown desktop or window: pixels along its long
    /// side, the most frames per second, and how it is seen. The PC encodes no larger and no
    /// faster than that. A source left out has no limit and counts as looked at. Sent when a need
    /// changes and again every second.
    DesktopDetail(Vec<DesktopSourceDetail>),
    /// Where on a desktop or window the eyes rest, so its encoder spends its bits there. `None`
    /// when the eyes are on no panel. Sent when it moves by a quarter of its radius, and again
    /// every second.
    DesktopGaze(Option<DesktopGaze>),
    /// A control on a video panel: play, pause, seek, volume, or close the video.
    DesktopPlayer(DesktopPlayerControl),
    /// A key of the headset's virtual keyboard went down or up.
    DesktopKey(DesktopKey),
    /// PICO Motion Trackers connected to the headset, waist first, then left and right ankle. Sent
    /// when one connects, disconnects, gets its position or changes charge.
    MotionTrackers(Vec<balvr_common::MotionTracker>),
    /// Sent by a VR headset to enable/pause the on-demand in-VR desktop overlay sidecar.
    DesktopOverlayActive(bool),
    /// Opaque stationary VR overlay panel quads (in client STAGE space, already inset for ATW
    /// safety) that the PC pre-encode pass can solid-black-fill to reclaim video bitrate.
    VrOcclusionMask(Vec<VrOcclusionQuad>),
    /// Overflow VR overlay panels (panels beyond the headset's OpenXR quad budget) to be
    /// composited directly on the PC GPU before VR encoding (zero extra headset decoders/layers).
    VrPcOverlayPanels(Vec<VrPcOverlayPanel>),
}

pub use balvr_common::openxr_session::{VrOcclusionQuad, VrPcOverlayQuad};

/// An overflow VR overlay panel sent from headset to PC (in client STAGE space) for direct
/// PC-side GPU compositing before VR encode.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct VrPcOverlayPanel {
    pub panel_id: u64,
    pub source: StreamSourceId,
    pub position: [f32; 3],
    pub orientation: [f32; 4],
    pub size: [f32; 2],
    /// Per-eye source UV bounds `[left, right]`, each `[u0, v0, u1, v1]`.
    pub uv: [[f32; 4]; 2],
    pub opacity: f32,
    /// Half the horizontal arc angle in radians (0.0 = flat quad).
    pub curve: f32,
}

/// The eyes' resting point on one shown desktop or window.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct DesktopGaze {
    pub source: StreamSourceId,
    /// 0..1 across the source's picture, origin at the top left, like `DesktopPointer`. On a 3D
    /// panel, the point in its left or top view.
    pub x: f32,
    pub y: f32,
    /// The radius seen sharply, as a fraction of the source picture's long side.
    pub radius: f32,
}

/// What the headset's panels need from one shown desktop or window's stream.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopSourceDetail {
    pub source: StreamSourceId,
    /// What its largest panel spans on the headset's display, in steps.
    pub long_side: u32,
    /// The fastest frame rate a panel showing it is limited to. `None` when a panel takes every
    /// frame.
    pub max_fps: Option<u16>,
    /// Degrees from where the eyes look to the nearest of its panels, in steps of 5. 0 when the
    /// eyes are on one.
    pub gaze_deg: u8,
    /// One of its panels is in the headset's view, or close enough to its edge to enter it soon.
    pub in_view: bool,
    /// How a panel showing it in 3D splits it into the eyes' views, across and down: [2, 1] side
    /// by side, [1, 2] top and bottom, [1, 1] flat. Its stream is foveated alike in each view.
    pub views: [u8; 2],
    /// With eye tracking, the radius the eyes see sharply on its smallest-looking panel, in
    /// thousandths of the source's long side, in steps. The PC sizes the full-resolution region
    /// of its foveated stream from it. `None` without eye tracking: the PC keeps the configured
    /// region.
    pub fovea: Option<u16>,
}

/// Where a controller ray hits the desktop picture, and which mouse button the trigger applies.
#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub struct DesktopPointer {
    pub x: f32,
    pub y: f32,
    /// Thumb resting on that controller's face buttons. Lifted off is the left button.
    pub right_button: bool,
    pub pressed: bool,
    /// Which picture this hit belongs to. The cursor lands on that desktop or window.
    pub source: StreamSourceId,
}

/// Scroll the window under a point on the desktop picture.
#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub struct DesktopScroll {
    /// 0..1 across the picture, origin at the top left. The cursor is placed here first.
    pub x: f32,
    pub y: f32,
    /// Wheel movement for this frame. 120 is one notch. Positive x is right, positive y is up.
    pub wheel_x: f32,
    pub wheel_y: f32,
    pub source: StreamSourceId,
}

/// Where the desktop cursor should rest. 0..1 across the picture, origin at the top left.
#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub struct DesktopCursor {
    pub x: f32,
    pub y: f32,
    pub source: StreamSourceId,
}

/// A desktop output or an application window the headset can show on a panel.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamSourceId {
    Monitor(u32),
    Window(u64),
    /// A video file the PC plays, opened from the dashboard.
    Video(u32),
}

/// How a picture holds a 3D image: one view for each eye, side by side or top and bottom.
/// "Half" squeezes each view to half the picture, so it is shown at the picture's aspect.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DesktopStereoLayout {
    #[default]
    Flat,
    HalfSideBySide,
    FullSideBySide,
    HalfTopBottom,
    FullTopBottom,
}

/// The PC opened a source for the headset to show on a new panel, as a video dropped on the
/// dashboard, with the 3D layout its name or size suggests.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct DesktopShowSource {
    pub source: StreamSourceId,
    pub layout: DesktopStereoLayout,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopPlaybackState {
    Playing,
    Paused,
    /// Played to its end and stopped there.
    Ended,
}

/// Where one video's playback is, for its panels' controls.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct DesktopPlayerState {
    pub source: StreamSourceId,
    /// Seconds. 0 while unknown.
    pub duration: f64,
    pub position: f64,
    pub playback: DesktopPlaybackState,
    /// 0 to 1.
    pub volume: f32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum DesktopPlayerCommand {
    Play,
    Pause,
    /// To this many seconds from the start.
    Seek(f64),
    /// 0 to 1.
    Volume(f32),
    /// Stops the video and drops it from the sources.
    Close,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct DesktopPlayerControl {
    pub source: StreamSourceId,
    pub command: DesktopPlayerCommand,
}

/// A key of the headset's virtual keyboard went down or up. `vk` is a Windows virtual-key code.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopKey {
    pub vk: u16,
    pub down: bool,
}

impl Default for StreamSourceId {
    fn default() -> Self {
        Self::Monitor(0)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DesktopSourceInfo {
    pub id: StreamSourceId,
    pub name: String,
    pub width: u32,
    pub height: u32,
}

/// One packet of a desktop video stream. `DesktopStreams` says what each stream holds.
#[derive(Serialize, Deserialize)]
pub struct DesktopVideoPacketHeader {
    pub stream: u8,
    pub timestamp: Duration,
    pub is_idr: bool,
    /// False while more slices of this timestamp are still coming.
    pub is_frame_complete: bool,
    /// Where the stream's full-resolution center sat in this frame: the aligned center shift
    /// per axis, -1 to 1, as `BalvrFoveatedEncodingParams::center_shifts` holds it. `None` for a
    /// stream encoded without foveation.
    pub foveation_center: Option<[f32; 2]>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DesktopStreamInfo {
    pub stream: u8,
    /// The picture's size before foveation, which the headset un-squeezes it back to.
    pub width: u32,
    pub height: u32,
    /// Where each source sits in this stream's picture: [u0, v0, u1, v1], origin top left.
    pub regions: Vec<(StreamSourceId, [f32; 4])>,
    /// How the picture is squeezed before encoding: full resolution in a center region that
    /// moves with the eyes, the rest reduced by the edge ratio. One view: both entries of
    /// `center_shifts` hold the starting center, and each frame's center comes with it.
    pub foveation: Option<BalvrFoveatedEncodingParams>,
    /// The views the picture holds, across and down, [1, 1] for a flat one. With foveation each
    /// is squeezed alike, around the same center: `foveation` describes one view, its
    /// `encoded_view_resolution` one view's encoded size, and the encoded picture lays the views
    /// out the same way.
    pub views: [u8; 2],
}

/// What the PC can capture (menu order) and what it is encoding right now.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DesktopStreams {
    pub sources: Vec<DesktopSourceInfo>,
    pub streams: Vec<DesktopStreamInfo>,
}

/// One panel switched to a desktop or a window.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopSelect {
    pub panel: u64,
    pub source: StreamSourceId,
}

/// Reserved control message sent when the headset capture button asks for a recenter.
/// Kept on the reserved channel so a streamer that does not know it ignores the message.
pub const CAPTURE_RECENTER_SIGNAL: &str = "capture-recenter";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum FaceExpressions {
    Fb(Vec<f32>), // 70 values
    Bd(Vec<f32>), // 52 values
    Htc {
        eye: Option<Vec<f32>>, // 14 values
        lip: Option<Vec<f32>>, // 37 values
    },
    /// Legacy Pico 4 Pro / Enterprise blendshapes from `xrGetFaceTrackingDataPICO` (52 values).
    Pico(Vec<f32>),
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct FaceData {
    /// Head-local orientation whose -Z axis follows the combined gaze direction.
    /// The sample is associated with TrackingData::poll_timestamp, not an independent gaze clock.
    pub eyes_combined: Option<Quat>,
    /// Head-local per-eye orientations, potentially smoothed by the runtime for social presence.
    /// On runtimes without per-eye gaze, the client derives them from the combined gaze and
    /// `fixation_distance`.
    pub eyes_social: [Option<Quat>; 2],
    /// Left and right eye openness from the eye tracker: 0 closed, 1 open.
    pub eye_openness: [Option<f32>; 2],
    /// Left and right pupil size in the runtime's own unit. Pico reports about 26 to 33 in a
    /// bright scene, likely eye camera pixels, so only its changes mean anything.
    pub pupil_size: [Option<f32>; 2],
    /// Meters from the point between the eyes to where the two gazes cross, from their vergence.
    /// `gaze::MAX_FIXATION_DISTANCE` when the gazes are parallel.
    pub fixation_distance: Option<f32>,

    pub face_expressions: Option<FaceExpressions>,
}

#[derive(Serialize, Deserialize)]
pub struct TrackingData {
    pub poll_timestamp: Duration,
    pub device_motions: Vec<(u64, DeviceMotion)>,
    pub hand_skeletons: [Option<[Pose; 26]>; 2],
    pub face: FaceData,
    pub body: Option<BodySkeleton>,
}

/// `VideoPacketHeader::eye_index` of the foveal 4:4:4 inset stream.
pub const FOVEAL_INSET_INDEX: u8 = 2;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoFrameKind {
    /// Left eye (or single side-by-side stereo picture).
    LeftOrSideBySide,
    /// Right eye when each eye is its own encoded picture.
    Right,
    /// Foveal 4:4:4 inset: both eyes' squares side by side, left eye first, with each eye's
    /// top-left origin in that eye's encoded picture.
    FovealInset { origins: [[u16; 2]; 2] },
}

impl VideoFrameKind {
    pub fn eye_index(self) -> u8 {
        match self {
            Self::LeftOrSideBySide => 0,
            Self::Right => 1,
            Self::FovealInset { .. } => FOVEAL_INSET_INDEX,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct VideoPacketHeader {
    pub timestamp: Duration,
    pub global_view_params: [ViewParams; 2],
    /// Centers used to encode this frame, already aligned. Normally absent when FFR is disabled.
    pub foveation_center_shifts: Option<[[f32; 2]; 2]>,
    pub is_idr: bool,
    /// False while more slices of this timestamp are still coming. The decoder submits the
    /// concatenated slices once, on the packet that finishes the frame.
    pub is_frame_complete: bool,
    pub kind: VideoFrameKind,
    /// Per-frame sRGB toe-lift transport strength `k` (`0.0` = off) used to encode this frame.
    pub transport_toe_k: f32,
}

#[derive(Serialize, Deserialize)]
pub struct Haptics {
    pub device_id: u64,
    pub duration: Duration,
    pub frequency: f32,
    pub amplitude: f32,
}

#[derive(Serialize, Deserialize, Clone)]
pub enum PathSegment {
    Name(String),
    Index(usize),
}

impl fmt::Display for PathSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathSegment::Name(name) => write!(f, "{name}"),
            PathSegment::Index(index) => write!(f, "[{index}]"),
        }
    }
}

impl Debug for PathSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl From<&str> for PathSegment {
    fn from(value: &str) -> Self {
        PathSegment::Name(value.to_owned())
    }
}

impl From<String> for PathSegment {
    fn from(value: String) -> Self {
        PathSegment::Name(value)
    }
}

impl From<usize> for PathSegment {
    fn from(value: usize) -> Self {
        PathSegment::Index(value)
    }
}

// A name segment + a (possibly empty) list of `[index]` segments.
static COMPOUND_SEGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z0-9_]+)((?:\[[0-9]+\])*)").unwrap());

/// Parses a settings path like `"video.foveated_encoding.enable"` or
/// `"headset.controllers.content.gestures[2].joystick_range"` into name/index segments.
pub fn parse_path(path: &str) -> Result<Vec<PathSegment>> {
    fn parse_error(path: &str, rest: &str, expected: &str) -> Error {
        let found = rest
            .chars()
            .next()
            .map_or_else(|| "end of input".to_owned(), |c| format!("`{c}`"));
        Error::msg(format!(
            "invalid path \"{path}\" at column {}: expected {expected}, found {found}",
            path.len() - rest.len() + 1,
        ))
    }

    let mut segments = Vec::new();
    let mut rest = path;

    loop {
        let Some(caps) = COMPOUND_SEGMENT.captures(rest) else {
            return Err(parse_error(path, rest, "a name `[A-Za-z0-9_]+`"));
        };
        segments.push(PathSegment::Name(caps[1].to_owned()));
        for index in caps[2].split(['[', ']']).filter(|s| !s.is_empty()) {
            match index.parse() {
                Ok(index) => segments.push(PathSegment::Index(index)),
                Err(_) => {
                    let at = &rest[caps[1].len()..];
                    return Err(parse_error(
                        path,
                        at,
                        &format!("index `{index}` to fit in a usize"),
                    ));
                }
            }
        }
        rest = &rest[caps[0].len()..];

        if rest.is_empty() {
            return Ok(segments);
        }
        rest = rest
            .strip_prefix('.')
            .ok_or_else(|| parse_error(path, rest, "`.` or end of input"))?;
    }
}

pub fn path_to_string(path: &[PathSegment]) -> String {
    let mut string = String::new();
    for (i, segment) in path.iter().enumerate() {
        if i != 0 && matches!(segment, PathSegment::Name(_)) {
            string.push('.');
        }
        let _ = write!(string, "{segment}");
    }
    string
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum ClientConnectionsAction {
    AddIfMissing {
        trusted: bool,
        manual_ips: Vec<IpAddr>,
    },
    SetDisplayName(String),
    Trust,
    SetManualIps(Vec<IpAddr>),
    RemoveEntry,
    UpdateCurrentIp(Option<IpAddr>),
    SetConnectionState(ConnectionState),
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct ClientStatistics {
    pub target_timestamp: Duration, // identifies the frame
    pub frame_interval: Duration,
    pub video_decode: Duration,
    pub video_decoder_queue: Duration,
    pub rendering: Duration,
    pub vsync_queue: Duration,
    pub total_pipeline_latency: Duration,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PathValuePair {
    pub path: Vec<PathSegment>,
    pub value: json::Value,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum FirewallRulesAction {
    Add,
    Remove,
}

// Note: server sends a packet to the client at low frequency, binary encoding, without ensuring
// compatibility between different versions, even if within the same major version.
#[derive(Serialize, Deserialize, PartialEq, Clone)]
pub struct RealTimeConfig {
    pub passthrough: Option<PassthroughMode>,
    pub clientside_post_processing: Option<ClientsidePostProcessingConfig>,
    pub pico_color_boost: Option<PicoColorBoostConfig>,
    pub client_tone_mapping: Option<ClientToneMappingConfig>,
    pub cpu_performance_level: Option<PerformanceLevel>,
    pub gpu_performance_level: Option<PerformanceLevel>,
    pub ext_str: String,
}

impl RealTimeConfig {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            passthrough: settings.video.passthrough.clone().into_option(),
            clientside_post_processing: settings
                .video
                .clientside_post_processing
                .clone()
                .into_option(),
            pico_color_boost: settings.video.pico_color_boost.clone().into_option(),
            client_tone_mapping: settings.video.client_tone_mapping.clone().into_option(),
            cpu_performance_level: realtime_performance_level(
                &settings.headset.performance_level.cpu,
            ),
            gpu_performance_level: realtime_performance_level(
                &settings.headset.performance_level.gpu,
            ),
            ext_str: String::new(), // No extensions for now
        }
    }
}

// XR_EXT_performance_settings cannot clear a hint. Sustained High is the normal VR
// session level, so a disabled switch replaces the previous override on the running client.
fn realtime_performance_level(switch: &Switch<PerformanceLevel>) -> Option<PerformanceLevel> {
    Some(match switch {
        Switch::Enabled(level) => level.clone(),
        Switch::Disabled => PerformanceLevel::SustainedHigh,
    })
}

#[cfg(test)]
mod tests {
    use super::{PathSegment, RealTimeConfig, parse_path, path_to_string};
    use crate::PerformanceLevel;
    use balvr_session::{SessionConfig, settings_schema::Switch};

    #[test]
    fn performance_switch_disable_sends_a_present_level() {
        let mut settings = SessionConfig::default().to_settings();
        settings.headset.performance_level.cpu = Switch::Enabled(PerformanceLevel::PowerSavings);
        settings.headset.performance_level.gpu = Switch::Enabled(PerformanceLevel::PowerSavings);

        let enabled = RealTimeConfig::from_settings(&settings);
        assert!(enabled.cpu_performance_level == Some(PerformanceLevel::PowerSavings));
        assert!(enabled.gpu_performance_level == Some(PerformanceLevel::PowerSavings));

        settings.headset.performance_level.cpu = Switch::Disabled;
        let cpu_off = RealTimeConfig::from_settings(&settings);
        let Some(cpu) = cpu_off.cpu_performance_level else {
            panic!("cpu level is present when the switch is off");
        };
        assert!(cpu != PerformanceLevel::PowerSavings);
        assert!(cpu_off.gpu_performance_level == enabled.gpu_performance_level);

        settings.headset.performance_level.cpu = Switch::Enabled(PerformanceLevel::PowerSavings);
        settings.headset.performance_level.gpu = Switch::Disabled;
        let gpu_off = RealTimeConfig::from_settings(&settings);
        let Some(gpu) = gpu_off.gpu_performance_level else {
            panic!("gpu level is present when the switch is off");
        };
        assert!(gpu != PerformanceLevel::PowerSavings);
        assert!(gpu_off.cpu_performance_level == Some(PerformanceLevel::PowerSavings));
    }

    fn debug_path(path: &str) -> String {
        format!("{:?}", parse_path(path).unwrap())
    }

    #[test]
    fn parses_names_only() {
        assert_eq!(debug_path("my.element.content"), "[my, element, content]");
    }

    #[test]
    fn parses_index_between_names() {
        let segments = parse_path("my.element[1].content").unwrap();
        assert!(matches!(
            segments.as_slice(),
            [
                PathSegment::Name(a),
                PathSegment::Name(b),
                PathSegment::Index(1),
                PathSegment::Name(c),
            ] if a == "my" && b == "element" && c == "content"
        ));
    }

    #[test]
    fn parses_chained_indices() {
        assert_eq!(debug_path("matrix[1][2]"), "[matrix, [1], [2]]");
        assert_eq!(debug_path("a[0][12][345]"), "[a, [0], [12], [345]]");
    }

    #[test]
    fn accepts_underscores_and_digits_in_names() {
        assert_eq!(debug_path("_priv.x1[0]._2y"), "[_priv, x1, [0], _2y]");
    }

    #[test]
    fn rejects_malformed_paths() {
        for path in [
            "",
            ".foo",
            "foo.",
            "foo..bar",
            ".[1]",
            "foo.[1]",
            "[0].foo",
            "foo[]",
            "foo[",
            "foo[1",
            "foo[1]bar",
            "foo[-1]",
            "foo[1.5]",
            "foo[key]",
            "foo-bar",
            "foo bar",
            "foo.bar!",
            "foé",
        ] {
            assert!(
                parse_path(path).is_err(),
                "expected \"{path}\" to be rejected"
            );
        }
    }

    #[test]
    fn rejects_index_overflow() {
        assert!(parse_path("foo[99999999999999999999999999]").is_err());
    }

    #[test]
    fn path_to_string_round_trips() {
        for path in [
            "a",
            "a.b.c",
            "a[0]",
            "a[1][2].b",
            "video.foveated_encoding.strength",
            "headset.controllers.content.gestures[2].joystick_range",
        ] {
            assert_eq!(path_to_string(&parse_path(path).unwrap()), path);
        }
    }

    #[test]
    fn error_points_at_the_failing_column() {
        assert_eq!(
            parse_path("foo..bar").unwrap_err().to_string(),
            "invalid path \"foo..bar\" at column 5: expected a name `[A-Za-z0-9_]+`, found `.`",
        );
        assert_eq!(
            parse_path("foo[1]x").unwrap_err().to_string(),
            "invalid path \"foo[1]x\" at column 7: expected `.` or end of input, found `x`",
        );
        assert_eq!(
            parse_path("foo[]").unwrap_err().to_string(),
            "invalid path \"foo[]\" at column 4: expected `.` or end of input, found `[`",
        );
    }
}

/// Localhost IPC framing between `balvr_server_core` (VR mode) and the on-demand
/// `balvr_desktop_streamer --overlay` sidecar process.
pub mod overlay_ipc {
    use super::*;
    use balvr_session::H264Profile;
    use std::io::{self, Read, Write};

    const TAG_CONTROL_JSON: u8 = 1;
    const TAG_VIDEO_NAL: u8 = 2;
    const TAG_DECODER_CONFIG: u8 = 3;

    #[derive(Serialize, Deserialize, Clone, Debug)]
    pub struct OverlayDecoderLimits {
        pub max_level: u32,
        pub high_tier: bool,
        pub max_bitrate_bps: u64,
        pub max_per_eye_total_bitrate_bps: u64,
    }

    #[derive(Serialize, Deserialize, Clone, Debug)]
    pub struct OverlayServerInit {
        pub refresh_rate: f32,
        pub codec: CodecType,
        pub h264_profile: H264Profile,
        pub use_10bit_encoder: bool,
        pub encoding_gamma: f32,
        pub enable_hdr: bool,
        pub wired: bool,
        /// Target total overlay bitrate in bits/sec while running alongside VR.
        pub total_bitrate_bps: u64,
        pub decoder_limits: Option<OverlayDecoderLimits>,
    }

    /// Shared D3D11 KMT texture handle exported by the VR overlay sidecar for direct PC GPU
    /// compositing of overflow VR overlay panels (zero video encoding / zero network video).
    #[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PcCompositeTextureInfo {
        pub source: StreamSourceId,
        pub shared_handle: u64,
        pub width: u32,
        pub height: u32,
        pub dxgi_format: u32,
    }

    #[derive(Serialize, Deserialize, Clone, Debug)]
    pub enum OverlayIpcFromServer {
        Start(OverlayServerInit),
        SetActive(bool),
        DesktopPointer(DesktopPointer),
        DesktopScroll(DesktopScroll),
        DesktopCursor(DesktopCursor),
        DesktopSelect(DesktopSelect),
        DesktopLook(Option<StreamSourceId>),
        DesktopRequestIdr(u8),
        DesktopClosePanel(u64),
        DesktopDetail(Vec<DesktopSourceDetail>),
        DesktopGaze(Option<DesktopGaze>),
        DesktopPlayer(DesktopPlayerControl),
        DesktopKey(DesktopKey),
        /// Capture-only sources exported via shared D3D11 KMT handles for PC-side VR compositing.
        SetPcCompositeSources(Vec<StreamSourceId>),
        Shutdown,
    }

    #[derive(Serialize, Deserialize, Clone, Debug)]
    enum OverlayToServerControl {
        Streams(DesktopStreams),
        Players(Vec<DesktopPlayerState>),
        ShowSource(DesktopShowSource),
        PcCompositeTextures(Vec<PcCompositeTextureInfo>),
    }

    pub enum OverlayIpcToServer {
        Streams(DesktopStreams),
        Players(Vec<DesktopPlayerState>),
        ShowSource(DesktopShowSource),
        PcCompositeTextures(Vec<PcCompositeTextureInfo>),
        DecoderConfig {
            stream: u8,
            codec: CodecType,
            config_nal: Vec<u8>,
        },
        Video {
            stream: u8,
            timestamp_us: u64,
            is_idr: bool,
            is_frame_complete: bool,
            foveation_center: Option<[f32; 2]>,
            nal: Vec<u8>,
        },
    }

    fn codec_to_u8(codec: CodecType) -> u8 {
        match codec {
            CodecType::H264 => 0,
            CodecType::Hevc => 1,
            CodecType::AV1 => 2,
            CodecType::Pyrowave => 3,
        }
    }

    fn codec_from_u8(v: u8) -> io::Result<CodecType> {
        match v {
            0 => Ok(CodecType::H264),
            1 => Ok(CodecType::Hevc),
            2 => Ok(CodecType::AV1),
            3 => Ok(CodecType::Pyrowave),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid codec tag",
            )),
        }
    }

    pub fn write_from_server(w: &mut impl Write, msg: &OverlayIpcFromServer) -> io::Result<()> {
        let bytes =
            serde_json::to_vec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let len = u32::try_from(bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "message too large"))?;
        w.write_all(&len.to_le_bytes())?;
        w.write_all(&bytes)?;
        w.flush()
    }

    pub fn read_from_server(r: &mut impl Read) -> io::Result<OverlayIpcFromServer> {
        let mut len_buf = [0u8; 4];
        r.read_exact(&mut len_buf)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len > 16 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "overlay ipc control frame too large",
            ));
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf)?;
        serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn write_to_server(w: &mut impl Write, msg: &OverlayIpcToServer) -> io::Result<()> {
        match msg {
            OverlayIpcToServer::Streams(s) => {
                write_control(w, &OverlayToServerControl::Streams(s.clone()))
            }
            OverlayIpcToServer::Players(p) => {
                write_control(w, &OverlayToServerControl::Players(p.clone()))
            }
            OverlayIpcToServer::ShowSource(s) => {
                write_control(w, &OverlayToServerControl::ShowSource(*s))
            }
            OverlayIpcToServer::PcCompositeTextures(t) => {
                write_control(w, &OverlayToServerControl::PcCompositeTextures(t.clone()))
            }
            OverlayIpcToServer::DecoderConfig {
                stream,
                codec,
                config_nal,
            } => {
                let len = u32::try_from(2 + config_nal.len())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "config too large"))?;
                let mut hdr = [0u8; 7];
                hdr[0] = TAG_DECODER_CONFIG;
                hdr[1..5].copy_from_slice(&len.to_le_bytes());
                hdr[5] = *stream;
                hdr[6] = codec_to_u8(*codec);
                w.write_all(&hdr)?;
                w.write_all(config_nal)?;
                w.flush()
            }
            OverlayIpcToServer::Video {
                stream,
                timestamp_us,
                is_idr,
                is_frame_complete,
                foveation_center,
                nal,
            } => {
                let mut flags = 0u8;
                if *is_idr {
                    flags |= 1;
                }
                if *is_frame_complete {
                    flags |= 2;
                }
                let (fx, fy) = if let Some([x, y]) = foveation_center {
                    flags |= 4;
                    (*x, *y)
                } else {
                    (0.0, 0.0)
                };
                let len = u32::try_from(18 + nal.len())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "nal too large"))?;
                let mut hdr = [0u8; 23];
                hdr[0] = TAG_VIDEO_NAL;
                hdr[1..5].copy_from_slice(&len.to_le_bytes());
                hdr[5] = *stream;
                hdr[6] = flags;
                hdr[7..15].copy_from_slice(&timestamp_us.to_le_bytes());
                hdr[15..19].copy_from_slice(&fx.to_le_bytes());
                hdr[19..23].copy_from_slice(&fy.to_le_bytes());
                w.write_all(&hdr)?;
                w.write_all(nal)?;
                w.flush()
            }
        }
    }

    fn write_control(w: &mut impl Write, ctrl: &OverlayToServerControl) -> io::Result<()> {
        let bytes =
            serde_json::to_vec(ctrl).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let len = u32::try_from(bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "control too large"))?;
        let mut hdr = [0u8; 5];
        hdr[0] = TAG_CONTROL_JSON;
        hdr[1..5].copy_from_slice(&len.to_le_bytes());
        w.write_all(&hdr)?;
        w.write_all(&bytes)?;
        w.flush()
    }

    pub fn read_to_server(r: &mut impl Read) -> io::Result<OverlayIpcToServer> {
        let mut hdr = [0u8; 5];
        r.read_exact(&mut hdr)?;
        let tag = hdr[0];
        let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        if len > 64 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "overlay ipc payload too large",
            ));
        }
        match tag {
            TAG_CONTROL_JSON => {
                let mut buf = vec![0u8; len];
                r.read_exact(&mut buf)?;
                let ctrl: OverlayToServerControl = serde_json::from_slice(&buf)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Ok(match ctrl {
                    OverlayToServerControl::Streams(s) => OverlayIpcToServer::Streams(s),
                    OverlayToServerControl::Players(p) => OverlayIpcToServer::Players(p),
                    OverlayToServerControl::ShowSource(s) => OverlayIpcToServer::ShowSource(s),
                    OverlayToServerControl::PcCompositeTextures(t) => {
                        OverlayIpcToServer::PcCompositeTextures(t)
                    }
                })
            }
            TAG_DECODER_CONFIG => {
                if len < 2 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "short decoder config",
                    ));
                }
                let mut meta = [0u8; 2];
                r.read_exact(&mut meta)?;
                let mut config_nal = vec![0u8; len - 2];
                r.read_exact(&mut config_nal)?;
                Ok(OverlayIpcToServer::DecoderConfig {
                    stream: meta[0],
                    codec: codec_from_u8(meta[1])?,
                    config_nal,
                })
            }
            TAG_VIDEO_NAL => {
                if len < 18 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "short video nal",
                    ));
                }
                let mut meta = [0u8; 18];
                r.read_exact(&mut meta)?;
                let stream = meta[0];
                let flags = meta[1];
                let timestamp_us = u64::from_le_bytes(meta[2..10].try_into().unwrap());
                let fx = f32::from_le_bytes(meta[10..14].try_into().unwrap());
                let fy = f32::from_le_bytes(meta[14..18].try_into().unwrap());
                let mut nal = vec![0u8; len - 18];
                r.read_exact(&mut nal)?;
                Ok(OverlayIpcToServer::Video {
                    stream,
                    timestamp_us,
                    is_idr: (flags & 1) != 0,
                    is_frame_complete: (flags & 2) != 0,
                    foveation_center: ((flags & 4) != 0).then_some([fx, fy]),
                    nal,
                })
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown overlay ipc tag",
            )),
        }
    }
}
