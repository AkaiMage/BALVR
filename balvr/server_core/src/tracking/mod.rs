mod body;
mod eye_gaze;
mod face;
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
    collections::{HashMap, VecDeque},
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

// todo: Move this struct to Settings and use it for every tracked device
#[derive(Clone, Copy, Default)]
struct MotionConfig {
    // Position offset applied after rotation offset
    pose_offset: Pose,
    linear_velocity_cutoff: f32,
    angular_velocity_cutoff: f32,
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

pub struct TrackingManager {
    last_head_pose: Pose,             // client's reference space
    inverse_recentering_origin: Pose, // client's reference space
    device_motions_history: HashMap<u64, VecDeque<(Duration, DeviceMotion)>>,
    hand_skeletons_history: [VecDeque<(Duration, [Pose; 26])>; 2],
    eye_history: VecDeque<(Duration, EyeSample)>,
    max_history_size: usize,
}

impl TrackingManager {
    pub fn new(max_history_size: usize) -> TrackingManager {
        TrackingManager {
            last_head_pose: Pose::IDENTITY,
            inverse_recentering_origin: Pose::IDENTITY,
            device_motions_history: HashMap::new(),
            hand_skeletons_history: [VecDeque::new(), VecDeque::new()],
            eye_history: VecDeque::new(),
            max_history_size,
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

        self.inverse_recentering_origin = Pose {
            position,
            orientation,
        }
        .inverse();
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
        let mut device_motion_configs = HashMap::new();
        device_motion_configs.insert(*inp::HEAD_ID, MotionConfig::default());
        device_motion_configs.extend([
            (*inp::BODY_CHEST_ID, MotionConfig::default()),
            (*inp::BODY_HIPS_ID, MotionConfig::default()),
            (*inp::BODY_LEFT_ELBOW_ID, MotionConfig::default()),
            (*inp::BODY_RIGHT_ELBOW_ID, MotionConfig::default()),
            (*inp::BODY_LEFT_KNEE_ID, MotionConfig::default()),
            (*inp::BODY_LEFT_FOOT_ID, MotionConfig::default()),
            (*inp::BODY_RIGHT_KNEE_ID, MotionConfig::default()),
            (*inp::BODY_RIGHT_FOOT_ID, MotionConfig::default()),
        ]);

        if let Switch::Enabled(controllers) = &headset_config.controllers {
            let controller_config = MotionConfig {
                pose_offset: Pose::IDENTITY,
                linear_velocity_cutoff: controllers.linear_velocity_cutoff,
                angular_velocity_cutoff: controllers.angular_velocity_cutoff * DEG_TO_RAD,
            };
            for device_id in [
                *inp::HAND_LEFT_ID,
                *inp::HAND_RIGHT_ID,
                *inp::HAND_LEFT_OPENXR_GRIP_ID,
                *inp::HAND_RIGHT_OPENXR_GRIP_ID,
                *inp::HAND_LEFT_OPENXR_AIM_ID,
                *inp::HAND_RIGHT_OPENXR_AIM_ID,
            ] {
                device_motion_configs.insert(device_id, controller_config);
            }
        }

        for &(device_id, mut motion) in device_motions {
            if device_id == *inp::HEAD_ID {
                self.last_head_pose = motion.pose;
            }

            if let Some(config) = device_motion_configs.get(&device_id) {
                motion = self.recenter_motion(motion);

                motion.pose = motion.pose * config.pose_offset;

                fn cutoff(v: Vec3, threshold: f32) -> Vec3 {
                    if v.length_squared() > threshold * threshold {
                        v
                    } else {
                        Vec3::ZERO
                    }
                }

                motion.linear_velocity =
                    cutoff(motion.linear_velocity, config.linear_velocity_cutoff);
                motion.angular_velocity =
                    cutoff(motion.angular_velocity, config.angular_velocity_cutoff);
            }

            if let Some(motions) = self.device_motions_history.get_mut(&device_id) {
                motions.push_front((timestamp, motion));

                if motions.len() > self.max_history_size {
                    motions.pop_back();
                }
            } else {
                self.device_motions_history
                    .insert(device_id, VecDeque::from(vec![(timestamp, motion)]));
            }
        }
    }

    // If the exact sample_timestamp is not found, use the closest one if it's not older. This makes
    // sure that we return None if there is no newer sample and always return Some otherwise.
    pub fn get_device_motion(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
    ) -> Option<DeviceMotion> {
        self.device_motions_history
            .get(&device_id)
            .and_then(|motions| {
                // Get first element to initialize a valid motion reference
                if let Some((_, motion)) = motions.front() {
                    let mut best_timestamp_diff = Duration::MAX;
                    let mut best_motion_ref = motion;

                    // Note: we are iterating from most recent to oldest
                    for (ts, m) in motions {
                        match ts.cmp(&sample_timestamp) {
                            Ordering::Equal => return Some(*m),
                            Ordering::Greater => {
                                let diff = ts.saturating_sub(sample_timestamp);
                                if diff < best_timestamp_diff {
                                    best_timestamp_diff = diff;
                                    best_motion_ref = m;
                                }
                            }
                            Ordering::Less => continue,
                        }
                    }

                    (best_timestamp_diff != Duration::MAX).then_some(*best_motion_ref)
                } else {
                    None
                }
            })
    }

    /// Returns the newest `(timestamp, DeviceMotion)` sample recorded for `device_id`.
    pub fn get_latest_device_motion(&self, device_id: u64) -> Option<(Duration, DeviceMotion)> {
        self.device_motions_history
            .get(&device_id)
            .and_then(|motions| motions.front().copied())
    }

    /// Estimates instantaneous `(linear_accel, angular_accel)` in STAGE space at `sample_timestamp`
    /// by differentiating against a recent sample in `device_motions_history` (~6-30 ms earlier).
    /// Returns `(ZERO, ZERO)` when history is insufficient.
    pub fn get_device_acceleration(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
    ) -> (Vec3, Vec3) {
        const MIN_LOOKBACK: Duration = Duration::from_millis(6);
        const MAX_LOOKBACK: Duration = Duration::from_millis(30);
        const FALLBACK_MIN: Duration = Duration::from_millis(2);
        const FALLBACK_MAX: Duration = Duration::from_millis(40);
        const MAX_LINEAR_ACCEL: f32 = 200.0;
        const MAX_ANGULAR_ACCEL: f32 = 3000.0;

        let Some(motions) = self.device_motions_history.get(&device_id) else {
            return (Vec3::ZERO, Vec3::ZERO);
        };
        let Some(current) = self.get_device_motion(device_id, sample_timestamp) else {
            return (Vec3::ZERO, Vec3::ZERO);
        };

        let mut preferred = None;
        let mut fallback = None;
        // `motions` is ordered newest-first.
        for &(ts, m) in motions {
            let Some(dt) = sample_timestamp.checked_sub(ts) else {
                continue;
            };
            if dt >= MIN_LOOKBACK && dt <= MAX_LOOKBACK {
                preferred = Some((dt, m));
                break;
            }
            if fallback.is_none() && dt >= FALLBACK_MIN && dt <= FALLBACK_MAX {
                fallback = Some((dt, m));
            }
        }
        let Some((dt, prev)) = preferred.or(fallback) else {
            return (Vec3::ZERO, Vec3::ZERO);
        };
        let dt_s = dt.as_secs_f32();
        if dt_s <= f32::EPSILON {
            return (Vec3::ZERO, Vec3::ZERO);
        }
        let lin_acc = ((current.linear_velocity - prev.linear_velocity) / dt_s)
            .clamp_length_max(MAX_LINEAR_ACCEL);
        let ang_acc = ((current.angular_velocity - prev.angular_velocity) / dt_s)
            .clamp_length_max(MAX_ANGULAR_ACCEL);
        (lin_acc, ang_acc)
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

        let skeleton_history = &mut self.hand_skeletons_history[hand_type as usize];

        skeleton_history.push_back((timestamp, skeleton));

        if skeleton_history.len() > self.max_history_size {
            skeleton_history.pop_front();
        }
    }

    pub fn get_hand_skeleton(
        &self,
        hand_type: HandType,
        sample_timestamp: Duration,
    ) -> Option<&[Pose; 26]> {
        self.hand_skeletons_history[hand_type as usize]
            .iter()
            .find(|(timestamp, _)| *timestamp == sample_timestamp)
            .map(|(_, skeleton)| skeleton)
    }

    pub fn report_eye_sample(&mut self, timestamp: Duration, sample: EyeSample) {
        self.eye_history.push_back((timestamp, sample));

        if self.eye_history.len() > self.max_history_size {
            self.eye_history.pop_front();
        }
    }

    pub fn get_eye_sample(&self, sample_timestamp: Duration) -> Option<EyeSample> {
        // Use the first retained sample for an exact timestamp, including missing gaze.
        self.eye_history
            .iter()
            .find(|(timestamp, _)| *timestamp == sample_timestamp)
            .map(|(_, sample)| *sample)
    }

    pub fn unrecenter_view_params(&self, view_params: &mut [ViewParams; 2]) {
        for params in view_params {
            params.pose = self.inverse_recentering_origin.inverse() * params.pose;
        }
    }
}

#[derive(Default)]
struct TrackingTraceRecorder {
    writer: Option<(PathBuf, BufWriter<File>, u64)>,
    failed: bool,
}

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
        if enabled && self.writer.is_none() && !self.failed {
            let Some(path) = Self::trace_path() else {
                self.failed = true;
                return;
            };
            self.start_at_path(path);
        } else if !enabled {
            self.failed = false;
            self.finish();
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
            self.failed = true;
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
                    self.failed = true;
                    return;
                }
                info!("Recording controller tracking trace to {}", path.display());
                self.writer = Some((path, writer, 0));
            }
            Err(error) => {
                warn!(
                    "Failed to create tracking trace {}: {error}",
                    path.display()
                );
                self.failed = true;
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
        let Some((path, writer, samples)) = &mut self.writer else {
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
                self.writer = None;
                self.failed = true;
                return;
            }
            *samples += 1;
        }
    }

    fn finish(&mut self) {
        if let Some((path, mut writer, samples)) = self.writer.take() {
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
            BodyTrackingSink::new(config.sink, initial_settings.connection.osc_local_port).ok()
        });

    let mut vmc_sink = initial_settings
        .headset
        .vmc
        .into_option()
        .and_then(|config| VMCSink::new(config).ok());

    let mut presence_debouncer = PresenceDebouncer::new();
    let mut trace_recorder = TrackingTraceRecorder::default();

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

        let (controllers_config, gaze_yaw_offset_deg, gaze_pitch_offset_deg) = {
            let data_lock = SESSION_MANAGER.read();
            let headset = &data_lock.settings().headset;
            (
                headset.controllers.clone().into_option(),
                headset.eye_tracking.gaze_yaw_offset_deg,
                headset.eye_tracking.gaze_pitch_offset_deg,
            )
        };

        apply_face_gaze_offset(
            &mut tracking.face,
            gaze_yaw_offset_deg,
            gaze_pitch_offset_deg,
        );

        // The OSC send does not need the tracking or session locks.
        if let Some(sink) = &mut face_tracking_sink {
            sink.send_tracking(&tracking.face);
        }

        let device_motion_keys;
        let record_trace;
        let mut trace_hands = (None, None);
        {
            // Session first, then tracking: the control thread recenters in this order.
            let session_manager_lock = SESSION_MANAGER.read();
            let mut tracking_manager_lock = ctx.tracking_manager.write();
            let headset_config = &session_manager_lock.settings().headset;
            record_trace = session_manager_lock
                .settings()
                .extra
                .logging
                .record_tracking_trace;

            tracking.device_motions.extend_from_slice(
                &body::get_default_body_trackers_from_detached_controllers(
                    &tracking.device_motions,
                ),
            );
            tracking.device_motions.extend_from_slice(
                &body::get_default_body_trackers_from_motion_trackers_bd(&tracking.device_motions),
            );
            if let Some(skeleton) = &tracking.body {
                tracking
                    .device_motions
                    .extend_from_slice(&body::extract_default_trackers(skeleton));
            }

            device_motion_keys = tracking
                .device_motions
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>();

            let velocity_multiplier = session_manager_lock.settings().extra.velocities_multiplier;
            tracking.device_motions.iter_mut().for_each(|(_, motion)| {
                motion.linear_velocity *= velocity_multiplier;
                motion.angular_velocity *= velocity_multiplier;
            });

            tracking_manager_lock.report_device_motions(
                headset_config,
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

            if session_manager_lock.settings().extra.logging.log_tracking {
                let device_motions = device_motion_keys
                    .iter()
                    .filter_map(move |id| {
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
            controllers_config
                .as_ref()
                .and_then(|c| c.hand_tracking_interaction.as_option()),
            &mut gestures_button_mapping_manager,
        ) {
            if !device_motion_keys.contains(&*inp::HAND_LEFT_ID)
                && let Some(hand_skeleton) = tracking.hand_skeletons[0]
            {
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
            if !device_motion_keys.contains(&*inp::HAND_RIGHT_ID)
                && let Some(hand_skeleton) = tracking.hand_skeletons[1]
            {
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

        let publish_vmc = matches!(
            SESSION_MANAGER.read().settings().headset.vmc,
            Switch::Enabled(VMCConfig { publish: true, .. })
        );
        if publish_vmc {
            let orientation_correction = matches!(
                SESSION_MANAGER.read().settings().headset.vmc,
                Switch::Enabled(VMCConfig {
                    orientation_correction: true,
                    ..
                })
            );

            if let Some(sink) = &mut vmc_sink {
                let tracking_manager_lock = ctx.tracking_manager.read();
                let device_motions = device_motion_keys
                    .iter()
                    .map(move |id| {
                        (
                            *id,
                            tracking_manager_lock
                                .get_device_motion(*id, timestamp)
                                .unwrap(),
                        )
                    })
                    .collect::<Vec<(u64, DeviceMotion)>>();

                if let Some(skeleton) = tracking.hand_skeletons[0] {
                    sink.send_hand_tracking(HandType::Left, &skeleton, orientation_correction);
                }
                if let Some(skeleton) = tracking.hand_skeletons[1] {
                    sink.send_hand_tracking(HandType::Right, &skeleton, orientation_correction);
                }
                sink.send_tracking(&device_motions, orientation_correction);
            }
        }

        let track_body = matches!(
            SESSION_MANAGER.read().settings().headset.body_tracking,
            Switch::Enabled(BodyTrackingConfig { tracked: true, .. })
        );
        if track_body && let Some(sink) = &mut body_tracking_sink {
            let tracking_manager_lock = ctx.tracking_manager.read();
            let device_motions = device_motion_keys
                .iter()
                .map(move |id| {
                    (
                        *id,
                        tracking_manager_lock
                            .get_device_motion(*id, timestamp)
                            .unwrap(),
                    )
                })
                .collect::<Vec<_>>();
            sink.send_tracking(&device_motions);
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
