use balvr_common::{DeviceMotion, LogEntry, LogSeverity, Pose, info};
use balvr_packets::{ButtonValue, FaceData};
use balvr_session::{CodecType, SessionConfig};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct StatisticsSummary {
    pub video_packets_total: usize,
    pub video_packets_per_sec: usize,
    pub video_mbytes_total: usize,
    pub video_mbits_per_sec: f32,
    pub total_latency_ms: f32,
    pub network_latency_ms: f32,
    pub encode_latency_ms: f32,
    pub decode_latency_ms: f32,
    pub client_fps: u32,
    pub server_fps: u32,
}

// Bitrate statistics minus the empirical output value
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct BitrateDirectives {
    pub scaled_calculated_throughput_bps: Option<f32>,
    pub decoder_latency_limiter_bps: Option<f32>,
    pub network_latency_limiter_bps: Option<f32>,
    pub encoder_latency_limiter_bps: Option<f32>,
    pub manual_max_throughput_bps: Option<f32>,
    pub manual_min_throughput_bps: Option<f32>,
    /// The foveal inset's bitrate: its target when it follows Adaptive bitrate, else measured.
    pub foveal_inset_bps: Option<f32>,
    pub requested_bitrate_bps: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct GraphStatistics {
    pub total_pipeline_latency_s: f32,
    pub game_time_s: f32,
    pub server_compositor_s: f32,
    pub encoder_s: f32,
    pub network_s: f32,
    pub decoder_s: f32,
    pub decoder_queue_s: f32,
    pub client_compositor_s: f32,
    pub vsync_queue_s: f32,
    pub client_fps: f32,
    pub server_fps: f32,
    pub bitrate_directives: BitrateDirectives,
    pub throughput_bps: f32,
    pub bitrate_bps: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TrackingEvent {
    pub device_motions: Vec<(String, DeviceMotion)>,
    pub hand_skeletons: [Option<[Pose; 26]>; 2],
    pub face: FaceData,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ButtonEvent {
    pub path: String,
    pub value: ButtonValue,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HapticsEvent {
    pub path: String,
    pub duration: Duration,
    pub frequency: f32,
    pub amplitude: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct AdbEvent {
    pub download_progress: f32,
}

/// Charge of a battery-powered device, as last reported by the headset.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct BatteryState {
    /// 0 (empty) to 1 (full)
    pub gauge: f32,
    pub plugged: bool,
}

/// What the headset tracks in one hand slot.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HandInput {
    #[default]
    None,
    Controller,
    HandTracking,
}

/// Which face expression format the headset delivers.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaceTrackingSource {
    Fb,
    Bd,
    Htc,
    Pico,
}

/// Live state of the connected headset and its peripherals. Sent when it changes; reset to the
/// default when the headset disconnects.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct DeviceStatus {
    pub hmd_battery: Option<BatteryState>,
    pub left_hand: HandInput,
    pub right_hand: HandInput,
    /// Controller charge, when the headset reports one. Missing on runtimes that do not.
    #[serde(default)]
    pub left_battery: Option<BatteryState>,
    #[serde(default)]
    pub right_battery: Option<BatteryState>,
    /// PICO Motion Trackers connected to the headset, waist first, then left and right ankle.
    /// Empty when it cannot tell.
    pub motion_trackers: Vec<balvr_common::MotionTracker>,
    /// SteamVR gets body trackers: from body tracking, or from motion trackers tracked as objects.
    pub body_tracking: bool,
    pub eye_tracking: bool,
    pub face_tracking: Option<FaceTrackingSource>,
}

/// Parameters the current stream was negotiated with. Sent once streaming starts.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StreamInfo {
    pub codec: CodecType,
    /// Per-eye stream resolution in pixels, before foveated encoding shrinks the encoded frame
    pub view_width: u32,
    pub view_height: u32,
    pub fps: f32,
    pub ten_bit: bool,
    pub hdr: bool,
    pub foveated_encoding: bool,
    pub wired: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "id", content = "data")]
pub enum EventType {
    Log(LogEntry),
    DebugGroup { group: String, message: String },
    Session(Box<SessionConfig>),
    StatisticsSummary(StatisticsSummary),
    GraphStatistics(GraphStatistics),
    Tracking(Box<TrackingEvent>),
    Buttons(Vec<ButtonEvent>),
    Haptics(HapticsEvent),
    DriversList(Vec<PathBuf>),
    ServerRequestsSelfRestart,
    Adb(AdbEvent),
    DeviceStatus(DeviceStatus),
    StreamInfo(StreamInfo),
    NewVersionFound { version: String, message: String },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Event {
    pub timestamp: String,
    pub event_type: EventType,
}

impl Event {
    pub fn event_type_string(&self) -> String {
        match &self.event_type {
            EventType::Log(entry) => match entry.severity {
                LogSeverity::Error => "ERROR".into(),
                LogSeverity::Warning => "WARNING".into(),
                LogSeverity::Info => "INFO".into(),
                LogSeverity::Debug => "DEBUG".into(),
            },
            EventType::DebugGroup { group, .. } => group.clone(),
            EventType::Session(_) => "SESSION".to_string(),
            EventType::StatisticsSummary(_) => "STATS".to_string(),
            EventType::GraphStatistics(_) => "GRAPH".to_string(),
            EventType::Tracking(_) => "TRACKING".to_string(),
            EventType::Buttons(_) => "BUTTONS".to_string(),
            EventType::Haptics(_) => "HAPTICS".to_string(),
            EventType::DriversList(_) => "DRV LIST".to_string(),
            EventType::ServerRequestsSelfRestart => "RESTART".to_string(),
            EventType::Adb(_) => "ADB".to_string(),
            EventType::DeviceStatus(_) => "DEVICES".to_string(),
            EventType::StreamInfo(_) => "STREAM".to_string(),
            EventType::NewVersionFound { .. } => "NEW VER".to_string(),
        }
    }

    pub fn message(&self) -> String {
        match &self.event_type {
            EventType::Log(log_entry) => log_entry.content.clone(),
            EventType::DebugGroup { message, .. } => message.clone(),
            EventType::Session(_) => "Updated".into(),
            EventType::StatisticsSummary(_) | EventType::GraphStatistics(_) => "".into(),
            EventType::Tracking(tracking) => serde_json::to_string(tracking).unwrap(),
            EventType::Buttons(buttons) => serde_json::to_string(buttons).unwrap(),
            EventType::Haptics(haptics) => serde_json::to_string(haptics).unwrap(),
            EventType::DriversList(drivers) => serde_json::to_string(drivers).unwrap(),
            EventType::ServerRequestsSelfRestart => "Request for server restart".into(),
            EventType::Adb(adb) => serde_json::to_string(adb).unwrap(),
            EventType::DeviceStatus(status) => serde_json::to_string(status).unwrap(),
            EventType::StreamInfo(info) => serde_json::to_string(info).unwrap(),
            EventType::NewVersionFound { version, .. } => version.clone(),
        }
    }
}

static DIRECT_EVENT_SINK: std::sync::OnceLock<fn(EventType)> = std::sync::OnceLock::new();

/// Registers a direct structured-event sink so `send_event` delivers `EventType` directly without
/// serializing to JSON through the text logger and deserializing it back.
pub fn set_event_sink(sink: fn(EventType)) {
    let _ = DIRECT_EVENT_SINK.set(sink);
}

pub fn send_event(event_type: EventType) {
    if let Some(sink) = DIRECT_EVENT_SINK.get() {
        sink(event_type);
        return;
    }
    info!("{}", serde_json::to_string(&event_type).unwrap());
}
