use balvr_common::{
    BalvrFoveatedEncodingParams, BodySkeleton, ConnectionState, DeviceMotion, LogSeverity, Pose,
    ViewParams,
    anyhow::{Error, Result},
    glam::{Quat, UVec2, Vec2},
    semver::Version,
    settings_schema::Switch,
};
use balvr_session::{
    ClientsidePostProcessingConfig, CodecType, PassthroughMode, PerformanceLevel, SessionConfig,
    Settings,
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

#[derive(Serialize, Deserialize, Default)]
pub struct NegotiatedStreamingConfigExt {
    /// The picture is a desktop capture. The client draws it on a panel instead of across the view.
    #[serde(default)]
    pub desktop_panel: bool,
    /// Width divided by height of the captured monitor. The encode is square, so the panel uses
    /// this to show the picture without stretching it.
    #[serde(default)]
    pub desktop_aspect: Option<f32>,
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
    pub ext_str: String,
    /// Each eye is its own encoded picture. False keeps the side-by-side frame.
    pub per_eye_streams: bool,
    /// Side of the square foveal 4:4:4 inset per eye, in encoded pixels. None when disabled.
    pub foveal_inset_size: Option<u32>,
}

impl ClientNegotiatedStreamingConfig {
    pub fn with_ext(self, ext: NegotiatedStreamingConfigExt) -> Self {
        Self {
            ext_str: json::to_string(&ext).unwrap(),
            ..self
        }
    }

    pub fn ext(&self) -> Result<NegotiatedStreamingConfigExt> {
        if self.ext_str.is_empty() {
            return Ok(NegotiatedStreamingConfigExt::default());
        }
        Ok(json::from_str(&self.ext_str)?)
    }
}

#[derive(Serialize, Deserialize)]
pub struct StreamConfigPacket {
    pub session: String, // JSON session that allows for extrapolation
    pub negotiated: ClientNegotiatedStreamingConfig,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ClientStreamConfig {
    pub server_version: Version,
    pub settings: Settings,
    pub negotiated_config: ClientNegotiatedStreamingConfig,
}

impl StreamConfigPacket {
    pub fn new(
        session: &SessionConfig,
        negotiated: ClientNegotiatedStreamingConfig,
    ) -> Result<Self> {
        Ok(Self {
            session: json::to_string(session)?,
            negotiated,
        })
    }

    pub fn to_stream_config(self) -> Result<ClientStreamConfig> {
        let mut session_config = SessionConfig::default();
        session_config.merge_from_json(&json::from_str(&self.session)?)?;
        let desktop = self
            .negotiated
            .ext()
            .is_ok_and(|ext| ext.desktop_panel);
        let settings = session_config.settings_for_stream(desktop);

        Ok(ClientStreamConfig {
            server_version: session_config.server_version,
            settings,
            negotiated_config: self.negotiated,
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
    /// Desktops first, then windows by title. The encode size is the atlas the pictures share.
    DesktopSources(DesktopSources),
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

/// The pictures the streamer can capture, already ordered for the menu.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DesktopSources {
    pub encode_width: u32,
    pub encode_height: u32,
    pub sources: Vec<DesktopSourceInfo>,
}

/// One panel switched to a desktop or a window.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopSelect {
    pub panel: u64,
    pub source: StreamSourceId,
}

/// Where each source sits in the shared encoded picture. One source fills the frame.
/// Several sources share one row, each cell keeping that source's aspect.
pub fn layout_stream_sources(
    sources: &[(StreamSourceId, f32)],
    encode_aspect: f32,
) -> Vec<(StreamSourceId, [f32; 4])> {
    let sources: Vec<(StreamSourceId, f32)> = sources
        .iter()
        .copied()
        .filter(|(_, aspect)| aspect.is_finite() && *aspect > 0.05)
        .collect();
    if sources.is_empty() {
        return Vec::new();
    }
    if sources.len() == 1 {
        return vec![(sources[0].0, [0.0, 0.0, 1.0, 1.0])];
    }
    let encode_aspect = if encode_aspect.is_finite() && encode_aspect > 0.05 {
        encode_aspect
    } else {
        1.0
    };
    let sum: f32 = sources.iter().map(|(_, aspect)| *aspect).sum();
    if sum <= encode_aspect {
        let mut cursor = (1.0 - sum / encode_aspect) * 0.5;
        sources
            .into_iter()
            .map(|(id, aspect)| {
                let width = aspect / encode_aspect;
                let rect = [cursor, 0.0, cursor + width, 1.0];
                cursor += width;
                (id, rect)
            })
            .collect()
    } else {
        let height = encode_aspect / sum;
        let v0 = (1.0 - height) * 0.5;
        let v1 = v0 + height;
        let mut cursor = 0.0;
        sources
            .into_iter()
            .map(|(id, aspect)| {
                let width = aspect / sum;
                let rect = [cursor, v0, cursor + width, v1];
                cursor += width;
                (id, rect)
            })
            .collect()
    }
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
    /// Also used as a foveation input fallback when native combined gaze is unavailable.
    pub eyes_social: [Option<Quat>; 2],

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
    /// 0 is the left eye, 1 is the right eye. A side-by-side frame uses 0.
    /// 2 is the foveal 4:4:4 inset: both eyes' squares side by side, left eye first.
    pub eye_index: u8,
    /// Top-left of each eye's inset square in that eye's encoded picture. Set on inset packets.
    pub foveal_inset_origins: Option<[[u16; 2]; 2]>,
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
    use super::{
        PathSegment, RealTimeConfig, StreamSourceId, layout_stream_sources, parse_path,
        path_to_string,
    };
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

    #[test]
    fn one_source_fills_the_frame_and_two_keep_their_aspect() {
        let monitor = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(7);
        let alone = layout_stream_sources(&[(monitor, 16.0 / 9.0)], 1.0);
        assert_eq!(alone, vec![(monitor, [0.0, 0.0, 1.0, 1.0])]);

        let shared = layout_stream_sources(&[(monitor, 2.0), (window, 1.0)], 1.0);
        assert_eq!(shared.len(), 2);
        let encode_aspect = 1.0;
        for (id, rect) in &shared {
            let aspect = id_aspect(*id);
            let cell = ((rect[2] - rect[0]) / (rect[3] - rect[1])) * encode_aspect;
            assert!((cell - aspect).abs() < 1e-4, "{id:?} {rect:?} {cell}");
        }
        assert!(shared[0].1[0] < shared[1].1[0]);
    }

    fn id_aspect(id: StreamSourceId) -> f32 {
        match id {
            StreamSourceId::Monitor(_) => 2.0,
            StreamSourceId::Window(_) => 1.0,
        }
    }
}
