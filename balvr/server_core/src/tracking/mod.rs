mod body;
mod eye_gaze;
mod face;
#[cfg(target_os = "linux")]
pub(crate) mod gaze_dfr_linux;
mod vmc;

pub use body::*;
pub use face::*;
pub use vmc::*;

use crate::{
    ConnectionContext, FILESYSTEM_LAYOUT, SESSION_MANAGER, ServerCoreEvent,
    connection::STREAMING_RECV_TIMEOUT,
    device_status::{PresenceDebouncer, TrackedPresence},
    hand_gestures::{self, HAND_GESTURE_BUTTON_SET, HandGestureManager},
    input_mapping::ButtonMappingManager,
};
use balvr_common::{
    ConnectionError, DEVICE_ID_TO_PATH, DeviceMotion, Pose, ViewParams,
    glam::{Quat, Vec3},
    info, inputs as inp, warn,
};
use balvr_events::{EventType, TrackingEvent};
use balvr_packets::{FaceData, TrackingData};
use balvr_session::{
    BodyTrackingConfig, HeadsetConfig, RecenteringMode, Settings, VMCConfig,
    settings_schema::Switch,
};
use balvr_sockets::StreamReceiver;
use eye_gaze::EyeGazeReceiver;
use std::{
    cmp::Ordering,
    f32::consts::PI,
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

const DEG_TO_RAD: f32 = PI / 180.0;

#[derive(Debug)]
pub enum HandType {
    Left = 0,
    Right = 1,
}

/// The eye tracking state of one tracking sample, in the headset's head-local frame.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct EyeSample {
    /// -Z along the combined gaze.
    pub gaze: Option<Quat>,
    /// How open the more open eye is, 0 closed to 1 open.
    pub openness: Option<f32>,
    /// Meters from the point between the eyes to where the gazes cross.
    pub fixation_distance: Option<f32>,
}

impl EyeSample {
    pub fn from_face(face: &FaceData) -> Self {
        Self {
            gaze: face.eyes_combined,
            openness: face::eye_openness(face),
            fixation_distance: face.fixation_distance,
        }
    }
}

/// Cache-friendly Structure-of-Arrays (SoA) ring buffer separating compact `Duration` timestamps
/// (16 B each) from heavy payloads (e.g., 848 B hand skeletons or 64 B `DeviceMotion`s).
/// Searches walk newest-to-oldest touching only `timestamps` until a match is found.
struct SoaRing<T> {
    timestamps: Vec<Duration>,
    values: Vec<T>,
    /// Index of the oldest entry when `len > 0`. Newest is `(head + len - 1) % cap`.
    head: usize,
    len: usize,
    cap: usize,
}

impl<T> SoaRing<T> {
    fn new(max_history_size: usize) -> Self {
        Self {
            timestamps: Vec::new(),
            values: Vec::new(),
            head: 0,
            len: 0,
            cap: max_history_size.max(1),
        }
    }

    fn push_newest(&mut self, timestamp: Duration, value: T) {
        if self.timestamps.len() < self.cap {
            if self.timestamps.is_empty() {
                self.timestamps.reserve_exact(self.cap);
                self.values.reserve_exact(self.cap);
            }
            self.timestamps.push(timestamp);
            self.values.push(value);
            self.len = self.timestamps.len();
        } else {
            // Ring is full: overwrite the oldest entry at `head` and advance `head`.
            self.timestamps[self.head] = timestamp;
            self.values[self.head] = value;
            self.head += 1;
            if self.head == self.cap {
                self.head = 0;
            }
        }
    }

    #[inline]
    fn newest_index(&self) -> Option<usize> {
        if self.len == 0 {
            None
        } else {
            let idx = self.head + self.len - 1;
            Some(if idx >= self.cap { idx - self.cap } else { idx })
        }
    }

    #[inline]
    fn latest(&self) -> Option<(Duration, &T)> {
        let idx = self.newest_index()?;
        Some((self.timestamps[idx], &self.values[idx]))
    }

    /// Iterates `(slot_index, timestamp)` from newest to oldest without touching `self.values`.
    #[inline]
    fn for_each_newest_first<R>(
        &self,
        mut f: impl FnMut(usize, Duration) -> Option<R>,
    ) -> Option<R> {
        if self.len == 0 {
            return None;
        }
        let mut idx = self.head + self.len - 1;
        if idx >= self.cap {
            idx -= self.cap;
        }
        for _ in 0..self.len {
            if let Some(res) = f(idx, self.timestamps[idx]) {
                return Some(res);
            }
            idx = if idx == 0 { self.cap - 1 } else { idx - 1 };
        }
        None
    }

    fn find_exact_newest(&self, target: Duration) -> Option<&T> {
        let idx = self.for_each_newest_first(|i, ts| (ts == target).then_some(i))?;
        Some(&self.values[idx])
    }
}

const NUM_DEVICE_SLOTS: usize = 20;

/// Hot-first flat slot table for all statically known tracked motion device IDs.
static DEVICE_SLOT_IDS: std::sync::LazyLock<[u64; NUM_DEVICE_SLOTS]> =
    std::sync::LazyLock::new(|| {
        [
            *inp::HEAD_ID,                      // 0  (Head)
            *inp::HAND_LEFT_ID,                 // 1  (Controller)
            *inp::HAND_RIGHT_ID,                // 2  (Controller)
            *inp::HAND_LEFT_OPENXR_GRIP_ID,     // 3  (Controller)
            *inp::HAND_RIGHT_OPENXR_GRIP_ID,    // 4  (Controller)
            *inp::HAND_LEFT_OPENXR_AIM_ID,      // 5  (Controller)
            *inp::HAND_RIGHT_OPENXR_AIM_ID,     // 6  (Controller)
            *inp::BODY_CHEST_ID,                // 7  (Body)
            *inp::BODY_HIPS_ID,                 // 8  (Body)
            *inp::BODY_LEFT_ELBOW_ID,           // 9  (Body)
            *inp::BODY_RIGHT_ELBOW_ID,          // 10 (Body)
            *inp::BODY_LEFT_KNEE_ID,            // 11 (Body)
            *inp::BODY_LEFT_FOOT_ID,            // 12 (Body)
            *inp::BODY_RIGHT_KNEE_ID,           // 13 (Body)
            *inp::BODY_RIGHT_FOOT_ID,           // 14 (Body)
            *inp::DETACHED_CONTROLLER_LEFT_ID,  // 15 (Other)
            *inp::DETACHED_CONTROLLER_RIGHT_ID, // 16 (Other)
            *inp::GENERIC_TRACKER_1_ID,         // 17 (Other)
            *inp::GENERIC_TRACKER_2_ID,         // 18 (Other)
            *inp::GENERIC_TRACKER_3_ID,         // 19 (Other)
        ]
    });

#[inline]
fn device_slot_index(device_id: u64) -> Option<usize> {
    let ids = &*DEVICE_SLOT_IDS;
    for (i, &id) in ids.iter().enumerate() {
        if id == device_id {
            return Some(i);
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceMotionClass {
    Head,
    Controller,
    Body,
    Other,
}

#[inline]
fn slot_motion_class(slot: usize) -> DeviceMotionClass {
    match slot {
        0 => DeviceMotionClass::Head,
        1..=6 => DeviceMotionClass::Controller,
        7..=14 => DeviceMotionClass::Body,
        _ => DeviceMotionClass::Other,
    }
}

pub struct TrackingManager {
    last_head_pose: Pose,             // client's reference space
    inverse_recentering_origin: Pose, // client's reference space
    recentering_origin: Pose,         // cached inverse of inverse_recentering_origin
    recenter_epoch: u64,
    device_motions_slots: [SoaRing<DeviceMotion>; NUM_DEVICE_SLOTS],
    extra_motions_history: Vec<(u64, SoaRing<DeviceMotion>)>,
    hand_skeletons_history: [SoaRing<[Pose; 26]>; 2],
    eye_history: SoaRing<EyeSample>,
    latest_face: Option<FaceData>,
    latest_body: Option<balvr_common::BodySkeleton>,
    max_history_size: usize,
}

impl TrackingManager {
    pub fn new(max_history_size: usize) -> TrackingManager {
        TrackingManager {
            last_head_pose: Pose::IDENTITY,
            inverse_recentering_origin: Pose::IDENTITY,
            recentering_origin: Pose::IDENTITY,
            recenter_epoch: 0,
            device_motions_slots: std::array::from_fn(|_| SoaRing::new(max_history_size)),
            extra_motions_history: Vec::new(),
            hand_skeletons_history: [
                SoaRing::new(max_history_size),
                SoaRing::new(max_history_size),
            ],
            eye_history: SoaRing::new(max_history_size),
            latest_face: None,
            latest_body: None,
            max_history_size,
        }
    }

    #[inline]
    fn motion_ring(&self, device_id: u64) -> Option<&SoaRing<DeviceMotion>> {
        if let Some(slot) = device_slot_index(device_id) {
            let ring = &self.device_motions_slots[slot];
            (ring.len > 0).then_some(ring)
        } else {
            self.extra_motions_history
                .iter()
                .find(|(id, _)| *id == device_id)
                .map(|(_, ring)| ring)
        }
    }

    pub fn recenter(&mut self, recentering_mode: &RecenteringMode) {
        let position = match recentering_mode {
            RecenteringMode::Stage => Vec3::ZERO,
            RecenteringMode::LocalFloor => {
                let mut pos = self.last_head_pose.position;
                pos.y = 0.0;

                pos
            }
            RecenteringMode::Local { view_height } | RecenteringMode::Tilted { view_height } => {
                self.last_head_pose.position - Vec3::new(0.0, *view_height, 0.0)
            }
        };

        let orientation = match recentering_mode {
            RecenteringMode::Stage => Quat::IDENTITY,
            RecenteringMode::LocalFloor | RecenteringMode::Local { .. } => {
                let mut rot = self.last_head_pose.orientation;
                // extract yaw rotation
                rot.x = 0.0;
                rot.z = 0.0;
                rot = rot.normalize();

                rot
            }
            RecenteringMode::Tilted { .. } => self.last_head_pose.orientation,
        };

        self.recentering_origin = Pose {
            position,
            orientation,
        };
        self.inverse_recentering_origin = self.recentering_origin.inverse();
        self.recenter_epoch = self.recenter_epoch.wrapping_add(1).max(1);
    }

    #[inline]
    pub fn recenter_epoch(&self) -> u64 {
        self.recenter_epoch
    }

    pub fn latest_face(&self) -> Option<&FaceData> {
        self.latest_face.as_ref()
    }

    pub fn latest_body(&self) -> Option<&balvr_common::BodySkeleton> {
        self.latest_body.as_ref()
    }

    pub fn latest_tracker_motions(&self) -> Vec<(u64, DeviceMotion)> {
        let mut out = Vec::new();
        for (slot, &id) in DEVICE_SLOT_IDS.iter().enumerate() {
            if matches!(
                slot_motion_class(slot),
                DeviceMotionClass::Body | DeviceMotionClass::Other
            ) && let Some((_, motion)) = self.get_latest_device_motion(id)
            {
                out.push((id, motion));
            }
        }
        out
    }

    #[inline]
    pub fn recentering_origin(&self) -> Pose {
        self.recentering_origin
    }

    pub fn recenter_pose(&self, pose: Pose) -> Pose {
        self.inverse_recentering_origin * pose
    }

    pub fn recenter_motion(&self, motion: DeviceMotion) -> DeviceMotion {
        self.inverse_recentering_origin * motion
    }

    // Performs all kinds of tracking transformations, driven by settings.
    pub fn report_device_motions(
        &mut self,
        headset_config: &HeadsetConfig,
        timestamp: Duration,
        device_motions: &[(u64, DeviceMotion)],
    ) {
        let controller_cutoffs = headset_config.controllers.as_option().map(|controllers| {
            let lin = controllers.linear_velocity_cutoff;
            let ang = controllers.angular_velocity_cutoff * DEG_TO_RAD;
            (lin * lin, ang * ang)
        });

        for &(device_id, mut motion) in device_motions {
            let slot = device_slot_index(device_id);
            let class = slot.map_or(DeviceMotionClass::Other, slot_motion_class);

            if class == DeviceMotionClass::Head {
                self.last_head_pose = motion.pose;
            }

            match class {
                DeviceMotionClass::Head | DeviceMotionClass::Body => {
                    motion = self.recenter_motion(motion);
                }
                DeviceMotionClass::Controller => {
                    if let Some((lin_sq, ang_sq)) = controller_cutoffs {
                        motion = self.recenter_motion(motion);
                        if lin_sq > 0.0 && motion.linear_velocity.length_squared() <= lin_sq {
                            motion.linear_velocity = Vec3::ZERO;
                        }
                        if ang_sq > 0.0 && motion.angular_velocity.length_squared() <= ang_sq {
                            motion.angular_velocity = Vec3::ZERO;
                        }
                    }
                }
                DeviceMotionClass::Other => {}
            }

            if let Some(slot) = slot {
                self.device_motions_slots[slot].push_newest(timestamp, motion);
            } else if let Some((_, ring)) = self
                .extra_motions_history
                .iter_mut()
                .find(|(id, _)| *id == device_id)
            {
                ring.push_newest(timestamp, motion);
            } else {
                let mut ring = SoaRing::new(self.max_history_size);
                ring.push_newest(timestamp, motion);
                self.extra_motions_history.push((device_id, ring));
            }
        }
    }

    fn find_motion_in_ring(
        ring: &SoaRing<DeviceMotion>,
        sample_timestamp: Duration,
    ) -> Option<DeviceMotion> {
        let mut best_timestamp_diff = Duration::MAX;
        let mut best_idx = None;

        // Scan compact timestamps newest-to-oldest without touching DeviceMotion payloads.
        let exact = ring.for_each_newest_first(|idx, ts| match ts.cmp(&sample_timestamp) {
            Ordering::Equal => Some(idx),
            Ordering::Greater => {
                let diff = ts.saturating_sub(sample_timestamp);
                if diff < best_timestamp_diff {
                    best_timestamp_diff = diff;
                    best_idx = Some(idx);
                }
                None
            }
            Ordering::Less => None,
        });

        let winner = exact.or(best_idx)?;
        Some(ring.values[winner])
    }

    // If the exact sample_timestamp is not found, use the closest one if it's not older. This makes
    // sure that we return None if there is no newer sample and always return Some otherwise.
    pub fn get_device_motion(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
    ) -> Option<DeviceMotion> {
        let ring = self.motion_ring(device_id)?;
        Self::find_motion_in_ring(ring, sample_timestamp)
    }

    /// Returns the newest `(timestamp, DeviceMotion)` sample recorded for `device_id`.
    pub fn get_latest_device_motion(&self, device_id: u64) -> Option<(Duration, DeviceMotion)> {
        let (ts, motion) = self.motion_ring(device_id)?.latest()?;
        Some((ts, *motion))
    }

    fn accel_from_ring(
        ring: &SoaRing<DeviceMotion>,
        sample_timestamp: Duration,
        current: DeviceMotion,
    ) -> (Vec3, Vec3) {
        const MIN_LOOKBACK: Duration = Duration::from_millis(6);
        const MAX_LOOKBACK: Duration = Duration::from_millis(30);
        const FALLBACK_MIN: Duration = Duration::from_millis(2);
        const FALLBACK_MAX: Duration = Duration::from_millis(40);
        const MAX_LINEAR_ACCEL: f32 = 200.0;
        const MAX_ANGULAR_ACCEL: f32 = 3000.0;

        let mut fallback: Option<(Duration, usize)> = None;
        let preferred = ring.for_each_newest_first(|idx, ts| {
            let dt = sample_timestamp.checked_sub(ts)?;
            if dt >= MIN_LOOKBACK && dt <= MAX_LOOKBACK {
                return Some((dt, idx));
            }
            if fallback.is_none() && dt >= FALLBACK_MIN && dt <= FALLBACK_MAX {
                fallback = Some((dt, idx));
            }
            None
        });
        let Some((dt, prev_idx)) = preferred.or(fallback) else {
            return (Vec3::ZERO, Vec3::ZERO);
        };
        let dt_s = dt.as_secs_f32();
        if dt_s <= f32::EPSILON {
            return (Vec3::ZERO, Vec3::ZERO);
        }
        let prev = ring.values[prev_idx];
        let lin_acc = ((current.linear_velocity - prev.linear_velocity) / dt_s)
            .clamp_length_max(MAX_LINEAR_ACCEL);
        let ang_acc = ((current.angular_velocity - prev.angular_velocity) / dt_s)
            .clamp_length_max(MAX_ANGULAR_ACCEL);
        (lin_acc, ang_acc)
    }

    /// Estimates instantaneous `(linear_accel, angular_accel)` in STAGE space at `sample_timestamp`
    /// given an already-fetched `current` motion, avoiding a second lookup.
    pub fn get_device_acceleration_with_current(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
        current: DeviceMotion,
    ) -> (Vec3, Vec3) {
        let Some(ring) = self.motion_ring(device_id) else {
            return (Vec3::ZERO, Vec3::ZERO);
        };
        Self::accel_from_ring(ring, sample_timestamp, current)
    }

    /// Estimates instantaneous `(linear_accel, angular_accel)` in STAGE space at `sample_timestamp`
    /// by differentiating against a recent sample in `device_motions_history` (~6-30 ms earlier).
    /// Returns `(ZERO, ZERO)` when history is insufficient.
    pub fn get_device_acceleration(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
    ) -> (Vec3, Vec3) {
        let Some(ring) = self.motion_ring(device_id) else {
            return (Vec3::ZERO, Vec3::ZERO);
        };
        let Some(current) = Self::find_motion_in_ring(ring, sample_timestamp) else {
            return (Vec3::ZERO, Vec3::ZERO);
        };
        Self::accel_from_ring(ring, sample_timestamp, current)
    }

    pub fn report_hand_skeleton(
        &mut self,
        hand_type: HandType,
        timestamp: Duration,
        mut skeleton: [Pose; 26],
    ) {
        for pose in &mut skeleton {
            *pose = self.recenter_pose(*pose);
        }

        self.hand_skeletons_history[hand_type as usize].push_newest(timestamp, skeleton);
    }

    pub fn get_hand_skeleton(
        &self,
        hand_type: HandType,
        sample_timestamp: Duration,
    ) -> Option<&[Pose; 26]> {
        self.hand_skeletons_history[hand_type as usize].find_exact_newest(sample_timestamp)
    }

    pub fn report_eye_sample(&mut self, timestamp: Duration, sample: EyeSample) {
        self.eye_history.push_newest(timestamp, sample);
    }

    pub fn get_eye_sample(&self, sample_timestamp: Duration) -> Option<EyeSample> {
        self.eye_history
            .find_exact_newest(sample_timestamp)
            .copied()
    }

    pub fn unrecenter_view_params(&self, view_params: &mut [ViewParams; 2]) {
        for params in view_params {
            params.pose = self.recentering_origin * params.pose;
        }
    }
}

#[derive(Default)]
enum TraceState {
    #[default]
    Idle,
    Recording {
        path: PathBuf,
        writer: BufWriter<File>,
        samples: u64,
    },
    Failed,
}

#[derive(Default)]
struct TrackingTraceRecorder(TraceState);

impl TrackingTraceRecorder {
    fn trace_path() -> Option<PathBuf> {
        if let Some(custom) = std::env::var_os("BALVR_TRACKING_TRACE_PATH")
            && !custom.is_empty()
        {
            return Some(PathBuf::from(custom));
        }
        FILESYSTEM_LAYOUT
            .get()
            .map(|layout| layout.log_dir.join("tracking_trace.csv"))
    }

    fn set_enabled(&mut self, enabled: bool) {
        match (enabled, &self.0) {
            (true, TraceState::Idle) => {
                let Some(path) = Self::trace_path() else {
                    self.0 = TraceState::Failed;
                    return;
                };
                self.start_at_path(path);
            }
            (false, _) => {
                self.finish();
                self.0 = TraceState::Idle;
            }
            (true, TraceState::Recording { .. } | TraceState::Failed) => {}
        }
    }

    fn start_at_path(&mut self, path: PathBuf) {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            warn!(
                "Failed to create tracking trace directory {}: {error}",
                parent.display()
            );
            self.0 = TraceState::Failed;
            return;
        }
        match File::create(&path) {
            Ok(file) => {
                let mut writer = BufWriter::with_capacity(64 * 1024, file);
                if let Err(error) = writeln!(
                    writer,
                    "ts_ns,mtp_ns,hand,px,py,pz,qx,qy,qz,qw,vx,vy,vz,wx,wy,wz"
                ) {
                    warn!("Failed to write tracking trace header: {error}");
                    self.0 = TraceState::Failed;
                    return;
                }
                info!("Recording controller tracking trace to {}", path.display());
                self.0 = TraceState::Recording {
                    path,
                    writer,
                    samples: 0,
                };
            }
            Err(error) => {
                warn!(
                    "Failed to create tracking trace {}: {error}",
                    path.display()
                );
                self.0 = TraceState::Failed;
            }
        }
    }

    fn record(
        &mut self,
        timestamp: Duration,
        mtp: Duration,
        left: Option<DeviceMotion>,
        right: Option<DeviceMotion>,
    ) {
        let TraceState::Recording {
            path,
            writer,
            samples,
        } = &mut self.0
        else {
            return;
        };
        let ts_ns = timestamp.as_nanos() as u64;
        let mtp_ns = mtp.as_nanos() as u64;
        for (hand, motion) in [("L", left), ("R", right)] {
            let Some(m) = motion else {
                continue;
            };
            let p = m.pose.position;
            let q = m.pose.orientation;
            let v = m.linear_velocity;
            let w = m.angular_velocity;
            if let Err(error) = writeln!(
                writer,
                "{ts_ns},{mtp_ns},{hand},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                p.x, p.y, p.z, q.x, q.y, q.z, q.w, v.x, v.y, v.z, w.x, w.y, w.z
            ) {
                warn!("Stopping tracking trace {}: {error}", path.display());
                self.0 = TraceState::Failed;
                return;
            }
            *samples += 1;
        }
    }

    fn finish(&mut self) {
        if let TraceState::Recording {
            path,
            mut writer,
            samples,
        } = std::mem::replace(&mut self.0, TraceState::Idle)
        {
            let _ = writer.flush();
            info!(
                "Saved controller tracking trace ({samples} samples) to {}",
                path.display()
            );
        }
    }
}

impl Drop for TrackingTraceRecorder {
    fn drop(&mut self) {
        self.finish();
    }
}

pub fn tracking_loop(
    ctx: &ConnectionContext,
    initial_settings: Settings,
    mut tracking_receiver: StreamReceiver<TrackingData>,
    is_streaming: impl Fn() -> bool,
) {
    let mut hand_gesture_manager = HandGestureManager::new();

    let mut gestures_button_mapping_manager =
        initial_settings
            .headset
            .controllers
            .as_option()
            .map(|config| {
                ButtonMappingManager::new_automatic(
                    &HAND_GESTURE_BUTTON_SET,
                    &config.emulation_mode,
                    &config.button_mapping_config,
                )
            });

    let eye_tracking_osc_port = initial_settings
        .headset
        .eye_tracking
        .osc_override
        .as_option()
        .map(|config| config.port);
    let mut eye_gaze_receiver = eye_tracking_osc_port.and_then(|port| {
        EyeGazeReceiver::new(port)
            .inspect_err(|error| warn!("Failed to bind external gaze OSC port {port}: {error}"))
            .ok()
    });

    let mut face_tracking_sink = initial_settings
        .headset
        .social_presence
        .into_option()
        .and_then(|config| {
            FaceTrackingSink::new(config, initial_settings.connection.osc_local_port)
                .inspect_err(|error| warn!("Failed to initialize social presence sink: {error}"))
                .ok()
        });

    let mut body_tracking_sink = initial_settings
        .headset
        .body_tracking
        .into_option()
        .and_then(|config| {
            BodyTrackingSink::new(config.sink, initial_settings.connection.osc_local_port)
                .inspect_err(|error| warn!("Failed to initialize body tracking sink: {error}"))
                .ok()
        });

    let mut vmc_sink = initial_settings
        .headset
        .vmc
        .into_option()
        .and_then(|config| VMCSink::new(config).ok());

    #[cfg(target_os = "linux")]
    let mut dfr_gaze_publisher: Option<gaze_dfr_linux::LinuxDfrGazePublisher> = initial_settings
        .headset
        .eye_tracking
        .linux_dfr_vrs
        .then(gaze_dfr_linux::LinuxDfrGazePublisher::start)
        .flatten();

    let mut presence_debouncer = PresenceDebouncer::new();
    let mut trace_recorder = TrackingTraceRecorder::default();

    struct CachedTrackingSettings {
        generation: u64,
        headset: balvr_session::HeadsetConfig,
        record_trace: bool,
        publish_vmc: bool,
        vmc_orientation_correction: bool,
        track_body: bool,
        velocity_multiplier: f32,
        log_tracking: bool,
    }
    let snapshot_tracking_settings = |generation: u64| {
        let session_manager_lock = SESSION_MANAGER.read();
        let settings = session_manager_lock.settings();
        let headset = settings.headset.clone();
        let publish_vmc = matches!(
            headset.vmc,
            Switch::Enabled(VMCConfig { publish: true, .. })
        );
        let vmc_orientation_correction = matches!(
            headset.vmc,
            Switch::Enabled(VMCConfig {
                orientation_correction: true,
                ..
            })
        );
        let track_body = matches!(
            headset.body_tracking,
            Switch::Enabled(BodyTrackingConfig { tracked: true, .. })
        );
        CachedTrackingSettings {
            generation,
            headset,
            record_trace: settings.extra.logging.record_tracking_trace,
            publish_vmc,
            vmc_orientation_correction,
            track_body,
            velocity_multiplier: settings.extra.velocities_multiplier,
            log_tracking: settings.extra.logging.log_tracking,
        }
    };
    let mut cached_settings = snapshot_tracking_settings(crate::settings_generation());
    let mut sink_motions: Vec<(u64, DeviceMotion)> = Vec::new();

    while is_streaming() {
        let data = match tracking_receiver.recv(STREAMING_RECV_TIMEOUT) {
            Ok(tracking) => tracking,
            Err(ConnectionError::TryAgain(_)) => continue,
            Err(ConnectionError::Other(_)) => return,
        };
        let Ok(mut tracking) = data.get_header() else {
            return;
        };

        let timestamp = tracking.poll_timestamp;

        // Read before the OSC override replaces the headset's eye gaze and before body trackers
        // derived from other devices are added.
        if let Some(presence) =
            presence_debouncer.update(TrackedPresence::from_tracking(&tracking), Instant::now())
        {
            ctx.dashboard_status
                .lock()
                .report_tracked_presence(presence);
        }

        if eye_tracking_osc_port.is_some() {
            // Select one eye input before foveation and social output consume it. Do not fall
            // back to headset eyes when OSC input is missing, invalid or unavailable. The headset's
            // vergence belongs to its own gaze; its eyelid openness still applies.
            tracking.face.eyes_social = [None; 2];
            tracking.face.fixation_distance = None;
            tracking.face.eyes_combined = if let Some(receiver) = &mut eye_gaze_receiver {
                match receiver.receive(timestamp) {
                    Ok(gaze) => gaze,
                    Err(error) => {
                        warn!("External gaze OSC receiver stopped: {error}");
                        eye_gaze_receiver = None;

                        None
                    }
                }
            } else {
                None
            };
        }

        if let Some(stats) = &mut *ctx.statistics_manager.write() {
            stats.report_tracking_received(timestamp);
        }

        let (gaze_yaw_offset_deg, gaze_pitch_offset_deg) = crate::cached_gaze_offsets_deg();

        apply_face_gaze_offset(
            &mut tracking.face,
            gaze_yaw_offset_deg,
            gaze_pitch_offset_deg,
        );

        // The OSC send does not need the tracking or session locks.
        if let Some(sink) = &mut face_tracking_sink {
            sink.send_tracking(&tracking.face);
        }

        let current_gen = crate::settings_generation();
        if cached_settings.generation != current_gen {
            cached_settings = snapshot_tracking_settings(current_gen);
            #[cfg(target_os = "linux")]
            {
                let want_dfr = cached_settings.headset.eye_tracking.linux_dfr_vrs;
                if want_dfr && dfr_gaze_publisher.is_none() {
                    dfr_gaze_publisher = gaze_dfr_linux::LinuxDfrGazePublisher::start();
                } else if !want_dfr && dfr_gaze_publisher.is_some() {
                    dfr_gaze_publisher = None;
                }
            }
        }

        #[cfg(target_os = "linux")]
        if let Some(publisher) = &dfr_gaze_publisher {
            let views = *ctx.latest_local_view_params.read();
            publisher.publish(
                tracking.face.eyes_combined,
                views.as_ref(),
                tracking.face.fixation_distance,
            );
        }

        let record_trace = cached_settings.record_trace;
        let publish_vmc = cached_settings.publish_vmc;
        let vmc_orientation_correction = cached_settings.vmc_orientation_correction;
        let track_body = cached_settings.track_body;
        let mut trace_hands = (None, None);
        let mut has_left_hand = false;
        let mut has_right_hand = false;

        // Body tracker derivation and velocity scaling do not touch TrackingManager; do them
        // outside the write lock so OpenXR/SteamVR pose reads are never blocked by them.
        body::append_default_body_trackers_from_detached_controllers(&mut tracking.device_motions);
        body::append_default_body_trackers_from_motion_trackers_bd(&mut tracking.device_motions);
        if let Some(skeleton) = &tracking.body {
            body::append_default_trackers(skeleton, &mut tracking.device_motions);
        }

        let left_hand_id = *inp::HAND_LEFT_ID;
        let right_hand_id = *inp::HAND_RIGHT_ID;
        let velocity_multiplier = cached_settings.velocity_multiplier;
        for (id, motion) in &mut tracking.device_motions {
            if *id == left_hand_id {
                has_left_hand = true;
            } else if *id == right_hand_id {
                has_right_hand = true;
            }
            motion.linear_velocity *= velocity_multiplier;
            motion.angular_velocity *= velocity_multiplier;
        }
        let need_gestures = (!has_left_hand && tracking.hand_skeletons[0].is_some())
            || (!has_right_hand && tracking.hand_skeletons[1].is_some());
        let gestures_config = if need_gestures {
            cached_settings
                .headset
                .controllers
                .as_option()
                .and_then(|c| c.hand_tracking_interaction.as_option())
                .cloned()
        } else {
            None
        };

        {
            let mut tracking_manager_lock = ctx.tracking_manager.write();

            tracking_manager_lock.report_device_motions(
                &cached_settings.headset,
                timestamp,
                &tracking.device_motions,
            );

            if let Some(skeleton) = tracking.hand_skeletons[0] {
                tracking_manager_lock.report_hand_skeleton(HandType::Left, timestamp, skeleton);
            }
            if let Some(skeleton) = tracking.hand_skeletons[1] {
                tracking_manager_lock.report_hand_skeleton(HandType::Right, timestamp, skeleton);
            }

            tracking_manager_lock
                .report_eye_sample(timestamp, EyeSample::from_face(&tracking.face));
            tracking_manager_lock.latest_face = Some(tracking.face.clone());
            tracking_manager_lock.latest_body = tracking.body.clone();

            if record_trace {
                trace_hands = (
                    tracking_manager_lock
                        .get_device_motion(*inp::HAND_LEFT_OPENXR_GRIP_ID, timestamp)
                        .or_else(|| {
                            tracking_manager_lock.get_device_motion(*inp::HAND_LEFT_ID, timestamp)
                        }),
                    tracking_manager_lock
                        .get_device_motion(*inp::HAND_RIGHT_OPENXR_GRIP_ID, timestamp)
                        .or_else(|| {
                            tracking_manager_lock.get_device_motion(*inp::HAND_RIGHT_ID, timestamp)
                        }),
                );
            }

            if cached_settings.log_tracking {
                let device_motions = tracking
                    .device_motions
                    .iter()
                    .filter_map(|(id, _)| {
                        Some((
                            (*DEVICE_ID_TO_PATH.get(id)?).into(),
                            tracking_manager_lock
                                .get_device_motion(*id, timestamp)
                                .unwrap(),
                        ))
                    })
                    .collect::<Vec<(String, DeviceMotion)>>();

                balvr_events::send_event(EventType::Tracking(Box::new(TrackingEvent {
                    device_motions,
                    hand_skeletons: tracking.hand_skeletons,
                    face: tracking.face,
                })))
            }
        };

        trace_recorder.set_enabled(record_trace);
        if record_trace {
            let mtp = ctx
                .statistics_manager
                .read()
                .as_ref()
                .map(|stats| stats.motion_to_photon_latency_average())
                .unwrap_or_default();
            trace_recorder.record(timestamp, mtp, trace_hands.0, trace_hands.1);
        }

        // Handle hand gestures
        if let (Some(gestures_config), Some(gestures_button_mapping_manager)) = (
            gestures_config.as_ref(),
            &mut gestures_button_mapping_manager,
        ) {
            if !has_left_hand && let Some(hand_skeleton) = tracking.hand_skeletons[0] {
                ctx.events_sender
                    .send(ServerCoreEvent::Buttons(
                        hand_gestures::trigger_hand_gesture_actions(
                            gestures_button_mapping_manager,
                            *inp::HAND_LEFT_ID,
                            &hand_gesture_manager.get_active_gestures(
                                &hand_skeleton,
                                gestures_config,
                                *inp::HAND_LEFT_ID,
                            ),
                            gestures_config.only_touch,
                        ),
                    ))
                    .ok();
            }
            if !has_right_hand && let Some(hand_skeleton) = tracking.hand_skeletons[1] {
                ctx.events_sender
                    .send(ServerCoreEvent::Buttons(
                        hand_gestures::trigger_hand_gesture_actions(
                            gestures_button_mapping_manager,
                            *inp::HAND_RIGHT_ID,
                            &hand_gesture_manager.get_active_gestures(
                                &hand_skeleton,
                                gestures_config,
                                *inp::HAND_RIGHT_ID,
                            ),
                            gestures_config.only_touch,
                        ),
                    ))
                    .ok();
            }
        }

        ctx.events_sender
            .send(ServerCoreEvent::Tracking {
                poll_timestamp: tracking.poll_timestamp,
            })
            .ok();

        let need_vmc = publish_vmc && vmc_sink.is_some();
        let need_body = track_body
            && body_tracking_sink
                .as_ref()
                .is_some_and(BodyTrackingSink::needs_motions);
        if need_vmc || need_body {
            sink_motions.clear();
            {
                let tracking_manager_lock = ctx.tracking_manager.read();
                sink_motions.extend(tracking.device_motions.iter().map(|(id, _)| {
                    (
                        *id,
                        tracking_manager_lock
                            .get_device_motion(*id, timestamp)
                            .unwrap(),
                    )
                }));
            }
            if need_vmc && let Some(sink) = &mut vmc_sink {
                if let Some(skeleton) = tracking.hand_skeletons[0] {
                    sink.send_hand_tracking(HandType::Left, &skeleton, vmc_orientation_correction);
                }
                if let Some(skeleton) = tracking.hand_skeletons[1] {
                    sink.send_hand_tracking(HandType::Right, &skeleton, vmc_orientation_correction);
                }
                sink.send_tracking(&sink_motions, vmc_orientation_correction);
            }
            if need_body && let Some(sink) = &mut body_tracking_sink {
                sink.send_tracking(&sink_motions);
            }
        }
    }
}

/// Applies a head-local yaw/pitch trim (in degrees; +pitch = up, +yaw = right) to eye gaze
/// orientations so static eye-tracker calibration/fit offsets can be corrected live.
fn apply_face_gaze_offset(face: &mut balvr_packets::FaceData, yaw_deg: f32, pitch_deg: f32) {
    if !yaw_deg.is_finite() || !pitch_deg.is_finite() || (yaw_deg == 0.0 && pitch_deg == 0.0) {
        return;
    }
    let offset = Quat::from_euler(
        balvr_common::glam::EulerRot::YXZ,
        -yaw_deg.to_radians(),
        pitch_deg.to_radians(),
        0.0,
    );
    if let Some(gaze) = &mut face.eyes_combined {
        *gaze = (offset * *gaze).normalize();
    }
    for eye in &mut face.eyes_social {
        if let Some(gaze) = eye {
            *gaze = (offset * *gaze).normalize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use balvr_session::SessionConfig;

    #[test]
    fn soa_ring_wraps_and_finds_newest_exact_or_closest_newer() {
        let mut mgr = TrackingManager::new(4);
        let headset = SessionConfig::default().to_settings().headset;
        let head_id = *inp::HEAD_ID;

        for step in 1u64..=6 {
            let ts = Duration::from_millis(step * 10);
            let motion = DeviceMotion {
                pose: Pose {
                    position: Vec3::new(step as f32, 0.0, 0.0),
                    orientation: Quat::IDENTITY,
                },
                linear_velocity: Vec3::ZERO,
                angular_velocity: Vec3::ZERO,
            };
            mgr.report_device_motions(&headset, ts, &[(head_id, motion)]);
            mgr.report_eye_sample(
                ts,
                EyeSample {
                    fixation_distance: Some(step as f32),
                    ..Default::default()
                },
            );
            let mut skel = [Pose::IDENTITY; 26];
            skel[0].position.x = step as f32;
            mgr.report_hand_skeleton(HandType::Left, ts, skel);
        }

        // Capacity 4 retains steps 3, 4, 5, 6 (timestamps 30, 40, 50, 60 ms).
        assert_eq!(
            mgr.get_latest_device_motion(head_id)
                .map(|(t, m)| (t, m.pose.position.x)),
            Some((Duration::from_millis(60), 6.0))
        );
        assert_eq!(
            mgr.get_device_motion(head_id, Duration::from_millis(40))
                .map(|m| m.pose.position.x),
            Some(4.0)
        );
        // Closest sample not older than 35 ms is 40 ms (step 4).
        assert_eq!(
            mgr.get_device_motion(head_id, Duration::from_millis(35))
                .map(|m| m.pose.position.x),
            Some(4.0)
        );
        // Newer than all retained samples -> None.
        assert!(
            mgr.get_device_motion(head_id, Duration::from_millis(70))
                .is_none()
        );
        // Evicted sample (20 ms) returns closest retained newer sample (30 ms) for motion,
        // and None for exact-match eye/skeleton histories.
        assert_eq!(
            mgr.get_device_motion(head_id, Duration::from_millis(20))
                .map(|m| m.pose.position.x),
            Some(3.0)
        );
        assert!(mgr.get_eye_sample(Duration::from_millis(20)).is_none());
        assert_eq!(
            mgr.get_eye_sample(Duration::from_millis(60))
                .and_then(|s| s.fixation_distance),
            Some(6.0)
        );
        assert!(
            mgr.get_hand_skeleton(HandType::Left, Duration::from_millis(20))
                .is_none()
        );
        assert_eq!(
            mgr.get_hand_skeleton(HandType::Left, Duration::from_millis(50))
                .map(|s| s[0].position.x),
            Some(5.0)
        );
    }

    #[test]
    fn get_device_acceleration_uses_preferred_lookback_and_clamps() {
        let mut mgr = TrackingManager::new(100);
        let headset = SessionConfig::default().to_settings().headset;
        let device_id = *inp::HAND_RIGHT_ID;

        let push = |mgr: &mut TrackingManager, ms: u64, lin_x: f32, ang_x: f32| {
            mgr.report_device_motions(
                &headset,
                Duration::from_millis(ms),
                &[(
                    device_id,
                    DeviceMotion {
                        pose: Pose::IDENTITY,
                        linear_velocity: Vec3::new(lin_x, 0.0, 0.0),
                        angular_velocity: Vec3::new(ang_x, 0.0, 0.0),
                    },
                )],
            );
        };

        // Single sample has no history -> zero acceleration.
        push(&mut mgr, 100, 1.0, 20.0);
        assert_eq!(
            mgr.get_device_acceleration(device_id, Duration::from_millis(100)),
            (Vec3::ZERO, Vec3::ZERO)
        );

        // Add samples at 104 ms (dt=4 ms, fallback) and 108 ms (dt=8 ms, preferred vs 100 ms).
        push(&mut mgr, 104, 0.6, 17.6);
        push(&mut mgr, 108, 0.2, 15.2);

        // At t=108 ms, preferred lookback picks t=100 ms (dt=8 ms):
        // lin_acc = (0.2 - 1.0) / 0.008 = -100 m/s², ang_acc = (15.2 - 20.0) / 0.008 = -600 rad/s².
        let (lin_acc, ang_acc) = mgr.get_device_acceleration(device_id, Duration::from_millis(108));
        assert!(lin_acc.abs_diff_eq(Vec3::new(-100.0, 0.0, 0.0), 1e-2));
        assert!(ang_acc.abs_diff_eq(Vec3::new(-600.0, 0.0, 0.0), 1e-1));

        // Extreme spike gets clamped to 200 m/s² and 3000 rad/s².
        push(&mut mgr, 116, 100.0, -1000.0);
        let (lin_clamped, ang_clamped) =
            mgr.get_device_acceleration(device_id, Duration::from_millis(116));
        assert!((lin_clamped.length() - 200.0).abs() < 1e-3);
        assert!((ang_clamped.length() - 3000.0).abs() < 1e-2);

        let (latest_ts, latest_motion) = mgr.get_latest_device_motion(device_id).unwrap();
        assert_eq!(latest_ts, Duration::from_millis(116));
        assert_eq!(latest_motion.linear_velocity.x, 100.0);
    }

    #[test]
    fn tracking_trace_recorder_writes_csv_header_and_hand_rows() {
        let path = std::env::temp_dir().join(format!(
            "balvr_tracking_trace_test_{}.csv",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let mut recorder = TrackingTraceRecorder::default();
        recorder.start_at_path(path.clone());
        recorder.record(
            Duration::from_nanos(1_000_000_000),
            Duration::from_millis(38),
            Some(DeviceMotion {
                pose: Pose {
                    position: Vec3::new(-0.2, 1.1, -0.3),
                    orientation: Quat::IDENTITY,
                },
                linear_velocity: Vec3::new(1.0, 2.0, 3.0),
                angular_velocity: Vec3::new(4.0, 5.0, 6.0),
            }),
            None,
        );
        recorder.finish();

        let contents = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            "ts_ns,mtp_ns,hand,px,py,pz,qx,qy,qz,qw,vx,vy,vz,wx,wy,wz"
        );
        assert_eq!(
            lines[1],
            "1000000000,38000000,L,-0.2,1.1,-0.3,0,0,0,1,1,2,3,4,5,6"
        );
    }

    #[test]
    fn gaze_offset_shifts_pitch_up_and_yaw_right() {
        let mut face = balvr_packets::FaceData {
            eyes_combined: Some(Quat::IDENTITY),
            eyes_social: [Some(Quat::IDENTITY), None],
            ..Default::default()
        };
        apply_face_gaze_offset(&mut face, 5.0, 4.0);
        let dir = face.eyes_combined.unwrap() * Vec3::NEG_Z;
        assert!(dir.x > 0.05, "+yaw should shift gaze right, got {dir:?}");
        assert!(dir.y > 0.05, "+pitch should shift gaze up, got {dir:?}");
        assert!(dir.z < -0.9, "gaze should stay forward, got {dir:?}");
        assert_eq!(face.eyes_social[0], face.eyes_combined);
        assert!(face.eyes_social[1].is_none());
    }
}
