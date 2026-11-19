use crate::{
    FfiDeviceMotion, FfiEyeGaze, FfiFov, FfiHandSkeleton, FfiPose, FfiQuat, FfiViewParams,
};
use balvr_common::{
    BODY_CHEST_ID, BODY_HIPS_ID, BODY_LEFT_ELBOW_ID, BODY_LEFT_FOOT_ID, BODY_LEFT_KNEE_ID,
    BODY_RIGHT_ELBOW_ID, BODY_RIGHT_FOOT_ID, BODY_RIGHT_KNEE_ID, DeviceMotion, Fov, HAND_LEFT_ID,
    HAND_RIGHT_ID, Pose, ViewParams, gaze,
    glam::{EulerRot, Quat, Vec3},
    info,
};
use balvr_server_core::EyeSample;
use std::{
    f32::consts::{FRAC_PI_2, PI},
    sync::LazyLock,
    time::{Duration, Instant},
};

const DEG_TO_RAD: f32 = PI / 180.0;

// SteamVR reports the eye tracker inactive once no gaze has arrived for this long.
const EYE_TRACKER_ACTIVE_TIMEOUT: Duration = Duration::from_secs(1);

const EYE_REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// What the eye samples of the last few seconds were, logged every `EYE_REPORT_INTERVAL`: how
/// many had no gaze and how many counted as closed, and where the eyes looked when they did.
#[derive(Default)]
pub struct EyeTrackingReport {
    since: Option<Instant>,
    samples: u32,
    without_gaze: u32,
    closed: u32,
    closed_with_gaze: u32,
    closed_pitch_sum: f32,
    openness_count: u32,
    openness_sum: f32,
    openness_min: f32,
    openness_max: f32,
}

impl EyeTrackingReport {
    pub fn note(&mut self, sample: &EyeSample, now: Instant) {
        let since = *self.since.get_or_insert(now);
        self.samples += 1;
        let gaze = gaze_rotation(sample);
        if gaze.is_none() {
            self.without_gaze += 1;
        }
        if eyes_closed(sample) {
            self.closed += 1;
            if let Some(gaze) = gaze {
                self.closed_with_gaze += 1;
                let direction = gaze * Vec3::NEG_Z;
                self.closed_pitch_sum += direction.y.clamp(-1.0, 1.0).asin().to_degrees();
            }
        }
        if let Some(openness) = sample.openness.filter(|openness| openness.is_finite()) {
            if self.openness_count == 0 {
                self.openness_min = openness;
                self.openness_max = openness;
            }
            self.openness_count += 1;
            self.openness_sum += openness;
            self.openness_min = self.openness_min.min(openness);
            self.openness_max = self.openness_max.max(openness);
        }

        let elapsed = now.saturating_duration_since(since);
        if elapsed < EYE_REPORT_INTERVAL {
            return;
        }
        // Nothing to say about a headset without eye tracking.
        if self.without_gaze < self.samples || self.openness_count > 0 {
            info!(
                "Eye tracking over {:.0} s: {} samples, {} without a gaze, {} below the {} blink \
                 openness ({} of them with a gaze, {:.0}° up on average); openness {:.2} to \
                 {:.2}, {:.2} average",
                elapsed.as_secs_f32(),
                self.samples,
                self.without_gaze,
                self.closed,
                gaze::BLINK_OPENNESS,
                self.closed_with_gaze,
                self.closed_pitch_sum / self.closed_with_gaze.max(1) as f32,
                self.openness_min,
                self.openness_max,
                self.openness_sum / self.openness_count.max(1) as f32,
            );
        }
        *self = Self::default();
    }
}

/// The sample's combined gaze, -Z along it, when it has one.
fn gaze_rotation(sample: &EyeSample) -> Option<Quat> {
    sample
        .gaze
        .filter(|gaze| gaze.is_finite() && gaze.length_squared() > f32::EPSILON)
        .map(Quat::normalize)
}

fn eyes_closed(sample: &EyeSample) -> bool {
    sample
        .openness
        .is_some_and(|openness| openness < gaze::BLINK_OPENNESS)
}

/// The gaze ray of a sample as a pose in the head's tracking space: at the point between the
/// eyes, -Z along the gaze. `head` is the head pose the sample was taken with and `views` the
/// head-local eye poses. None while the eyes are closed or the sample has no gaze.
pub fn eye_gaze_pose(sample: &EyeSample, head: Pose, views: &[ViewParams; 2]) -> Option<Pose> {
    let gaze = gaze_rotation(sample).filter(|_| !eyes_closed(sample))?;
    Some(
        head * Pose {
            orientation: gaze,
            position: (views[0].pose.position + views[1].pose.position) / 2.0,
        },
    )
}

/// Turns the headset's eye samples into SteamVR eye tracking updates: the raw gaze, unfiltered,
/// since games filter and predict for their own frames.
#[derive(Default)]
pub struct SteamvrEyeGaze {
    last_gaze_at: Option<Instant>,
}

impl SteamvrEyeGaze {
    pub fn update(&mut self, sample: EyeSample, now: Instant) -> FfiEyeGaze {
        let direction = gaze_rotation(&sample).map(|gaze| gaze * Vec3::NEG_Z);
        if direction.is_some() {
            self.last_gaze_at = Some(now);
        }

        FfiEyeGaze {
            active: self
                .last_gaze_at
                .is_some_and(|at| now.saturating_duration_since(at) < EYE_TRACKER_ACTIVE_TIMEOUT),
            valid: direction.is_some() && !eyes_closed(&sample),
            direction: direction.unwrap_or(Vec3::NEG_Z).to_array(),
            fixationDistance: sample
                .fixation_distance
                .filter(|distance| distance.is_finite() && *distance > 0.0)
                .unwrap_or(0.0),
        }
    }
}

pub static BODY_TRACKER_IDS: LazyLock<[u64; 8]> = LazyLock::new(|| {
    [
        // Upper body
        *BODY_CHEST_ID,
        *BODY_HIPS_ID,
        *BODY_LEFT_ELBOW_ID,
        *BODY_RIGHT_ELBOW_ID,
        // Legs
        *BODY_LEFT_KNEE_ID,
        *BODY_LEFT_FOOT_ID,
        *BODY_RIGHT_KNEE_ID,
        *BODY_RIGHT_FOOT_ID,
    ]
});

fn to_ffi_fov(fov: Fov) -> FfiFov {
    FfiFov {
        left: fov.left,
        right: fov.right,
        up: fov.up,
        down: fov.down,
    }
}

fn to_ffi_quat(quat: Quat) -> FfiQuat {
    FfiQuat {
        x: quat.x,
        y: quat.y,
        z: quat.z,
        w: quat.w,
    }
}

fn to_ffi_pose(pose: Pose) -> FfiPose {
    FfiPose {
        orientation: to_ffi_quat(pose.orientation),
        position: pose.position.to_array(),
    }
}

pub fn to_ffi_motion(device_id: u64, motion: DeviceMotion) -> FfiDeviceMotion {
    FfiDeviceMotion {
        deviceID: device_id,
        pose: to_ffi_pose(motion.pose),
        linearVelocity: motion.linear_velocity.to_array(),
        angularVelocity: motion.angular_velocity.to_array(),
    }
}

pub fn to_ffi_view_params(params: ViewParams) -> FfiViewParams {
    FfiViewParams {
        pose: to_ffi_pose(params.pose),
        fov: to_ffi_fov(params.fov),
    }
}

fn mirrored_offsets(t: [f32; 3], r: [f32; 3]) -> (Pose, Pose) {
    (
        Pose {
            orientation: Quat::from_euler(
                EulerRot::XYZ,
                r[0] * DEG_TO_RAD,
                r[1] * DEG_TO_RAD,
                r[2] * DEG_TO_RAD,
            ),
            position: Vec3::new(t[0], t[1], t[2]),
        },
        Pose {
            orientation: Quat::from_euler(
                EulerRot::XYZ,
                r[0] * DEG_TO_RAD,
                -r[1] * DEG_TO_RAD,
                -r[2] * DEG_TO_RAD,
            ),
            position: Vec3::new(-t[0], t[1], t[2]),
        },
    )
}

fn to_ffi_skeleton(skeleton: &[Pose; 31]) -> FfiHandSkeleton {
    FfiHandSkeleton {
        jointRotations: skeleton
            .iter()
            .map(|j| to_ffi_quat(j.orientation))
            .collect::<Vec<_>>()
            .try_into()
            .unwrap(),
        jointPositions: skeleton
            .iter()
            .map(|j| j.position.to_array())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap(),
    }
}

pub fn to_openvr_ffi_hand_skeleton(
    offsets: ([f32; 3], [f32; 3]),
    device_id: u64,
    hand_skeleton: &[Pose; 26],
) -> FfiHandSkeleton {
    let (left_hand_skeleton_offset, right_hand_skeleton_offset) =
        mirrored_offsets(offsets.0, offsets.1);
    let id = device_id;

    let pose_offset = if id == *HAND_LEFT_ID {
        left_hand_skeleton_offset
    } else {
        right_hand_skeleton_offset
    };

    // global joints
    let gj = hand_skeleton;

    // Correct the orientation for auxiliary bones.
    pub fn aux_orientation(id: u64, pose: Pose) -> Pose {
        let o = pose.orientation;
        let p = pose.position;

        // Convert to SteamVR basis orientations
        let (orientation, position) = if id == *HAND_LEFT_ID {
            (
                Quat::from_xyzw(o.x, o.y, o.z, o.w)
                    * Quat::from_euler(EulerRot::YXZ, -FRAC_PI_2, FRAC_PI_2, 0.0),
                Vec3::new(p.x, p.y, p.z),
            )
        } else {
            (
                Quat::from_xyzw(o.x, o.y, o.z, o.w)
                    * Quat::from_euler(EulerRot::YXZ, FRAC_PI_2, -FRAC_PI_2, 0.0),
                Vec3::new(p.x, p.y, p.z),
            )
        };

        Pose {
            orientation,
            position,
        }
    }

    // Convert from global to local joint pose. The orientation frame of reference is also
    // converted from OpenXR to SteamVR (hand-specific!)
    pub fn local_pose(id: u64, parent: Pose, current: Pose) -> Pose {
        let o = parent.orientation.conjugate() * current.orientation;
        let p = parent.orientation.conjugate() * (current.position - parent.position);

        // Convert to SteamVR frame of reference
        let (orientation, position) = if id == *HAND_LEFT_ID {
            (
                Quat::from_xyzw(-o.z, -o.y, -o.x, o.w),
                Vec3::new(-p.z, -p.y, -p.x),
            )
        } else {
            (
                Quat::from_xyzw(o.z, o.y, -o.x, o.w),
                Vec3::new(p.z, p.y, -p.x),
            )
        };

        Pose {
            orientation,
            position,
        }
    }

    // Adjust hand position based on the emulated controller for joints
    // parented to the root.
    let root_parented_pose = |pose: Pose| -> Pose {
        let sign = if id == *HAND_LEFT_ID { -1.0 } else { 1.0 };
        let orientation = pose_offset.orientation.conjugate()
            * gj[0].orientation.conjugate()
            * pose.orientation
            * Quat::from_euler(EulerRot::XZY, PI, sign * FRAC_PI_2, 0.0);

        let position = -pose_offset.position
            + pose_offset.orientation.conjugate()
                * gj[0].orientation.conjugate()
                * (pose.position - gj[0].position);

        Pose {
            orientation,
            position,
        }
    };

    let fixed_g_wrist = Pose {
        orientation: gj[1].orientation
            * Quat::from_euler(EulerRot::YXZ, -FRAC_PI_2, FRAC_PI_2, 0.0),
        position: gj[1].position,
    };

    let skeleton = [
        // Palm. NB: this is ignored by SteamVR
        Pose {
            orientation: gj[0].orientation * pose_offset.orientation,
            position: gj[0].position
                + gj[0].orientation * pose_offset.orientation * pose_offset.position,
        },
        // Wrist
        root_parented_pose(gj[1]),
        // Thumb
        local_pose(id, fixed_g_wrist, gj[2]),
        local_pose(id, gj[2], gj[3]),
        local_pose(id, gj[3], gj[4]),
        local_pose(id, gj[4], gj[5]),
        // Index
        local_pose(id, fixed_g_wrist, gj[6]),
        local_pose(id, gj[6], gj[7]),
        local_pose(id, gj[7], gj[8]),
        local_pose(id, gj[8], gj[9]),
        local_pose(id, gj[9], gj[10]),
        // Middle
        local_pose(id, fixed_g_wrist, gj[11]),
        local_pose(id, gj[11], gj[12]),
        local_pose(id, gj[12], gj[13]),
        local_pose(id, gj[13], gj[14]),
        local_pose(id, gj[14], gj[15]),
        // Ring
        local_pose(id, fixed_g_wrist, gj[16]),
        local_pose(id, gj[16], gj[17]),
        local_pose(id, gj[17], gj[18]),
        local_pose(id, gj[18], gj[19]),
        local_pose(id, gj[19], gj[20]),
        // Little
        local_pose(id, fixed_g_wrist, gj[21]),
        local_pose(id, gj[21], gj[22]),
        local_pose(id, gj[22], gj[23]),
        local_pose(id, gj[23], gj[24]),
        local_pose(id, gj[24], gj[25]),
        // Aux bones
        aux_orientation(id, root_parented_pose(gj[4])),
        aux_orientation(id, root_parented_pose(gj[9])),
        aux_orientation(id, root_parented_pose(gj[14])),
        aux_orientation(id, root_parented_pose(gj[19])),
        aux_orientation(id, root_parented_pose(gj[24])),
    ];

    to_ffi_skeleton(&skeleton)
}

/// Real-time tunable controller prediction parameters. Head prediction is unaffected.
#[derive(Clone, Copy, Debug)]
pub struct ControllerPredictionConfig {
    pub scale: f32,
    pub max_prediction_ms: u64,
    pub swing_reversal_damping: f32,
}

impl Default for ControllerPredictionConfig {
    fn default() -> Self {
        Self {
            scale: 1.0,
            max_prediction_ms: 50,
            swing_reversal_damping: 0.6,
        }
    }
}

/// Computes the target controller prediction horizon from head motion-to-photon latency and
/// the user's controller prediction settings.
pub fn controller_prediction_horizon(mtp: Duration, cfg: ControllerPredictionConfig) -> Duration {
    let scaled_s = (mtp.as_secs_f32() * cfg.scale.clamp(0.0, 1.5)).max(0.0);
    let scaled = if scaled_s.is_finite() {
        Duration::from_secs_f32(scaled_s)
    } else {
        Duration::ZERO
    };
    scaled.min(Duration::from_millis(cfg.max_prediction_ms))
}

/// Predicts controller motion directly to the configured damped horizon (used by Native OpenXR).
pub fn predict_controller_for_horizon(
    motion: DeviceMotion,
    accel: (Vec3, Vec3),
    mtp: Duration,
    cfg: ControllerPredictionConfig,
) -> DeviceMotion {
    let dt_s = controller_prediction_horizon(mtp, cfg).as_secs_f32();
    motion.predict_damped(dt_s, accel.0, accel.1, cfg.swing_reversal_damping)
}

/// Predicts controller motion for SteamVR, where SteamVR extrapolates linearly over
/// `steamvr_pipeline_latency` using the submitted velocity.
///
/// The pose is predicted to `horizon.saturating_sub(steamvr_pipeline_latency)` and the velocity is
/// chosen so SteamVR's linear extrapolation over `steamvr_pipeline_latency` lands on the exact
/// damped target pose at `horizon` (matching Native OpenXR).
pub fn predict_controller_for_steamvr(
    motion: DeviceMotion,
    accel: (Vec3, Vec3),
    mtp: Duration,
    steamvr_pipeline_latency: Duration,
    cfg: ControllerPredictionConfig,
) -> DeviceMotion {
    let horizon = controller_prediction_horizon(mtp, cfg);
    let rust_dt = horizon.saturating_sub(steamvr_pipeline_latency);
    let mut at_rust = motion.predict_damped(
        rust_dt.as_secs_f32(),
        accel.0,
        accel.1,
        cfg.swing_reversal_damping,
    );

    if steamvr_pipeline_latency > Duration::ZERO {
        let at_full = motion.predict_damped(
            horizon.as_secs_f32(),
            accel.0,
            accel.1,
            cfg.swing_reversal_damping,
        );
        let span_s = steamvr_pipeline_latency.as_secs_f32();
        at_rust.linear_velocity = (at_full.pose.position - at_rust.pose.position) / span_s;

        let mut dq = at_full.pose.orientation * at_rust.pose.orientation.conjugate();
        if dq.w < 0.0 {
            dq = -dq;
        }
        at_rust.angular_velocity = dq.normalize().to_scaled_axis() / span_s;
    }

    at_rust
}

// Apply controller offsets workarounds for SteamVR
pub fn offset_controller_motion(
    offsets: ([f32; 3], [f32; 3]),
    device_id: u64,
    motion: DeviceMotion,
) -> DeviceMotion {
    let (t, r) = offsets;
    let pose_offset = if device_id == *HAND_LEFT_ID {
        Pose {
            orientation: Quat::from_euler(
                EulerRot::XYZ,
                r[0] * DEG_TO_RAD,
                r[1] * DEG_TO_RAD,
                r[2] * DEG_TO_RAD,
            ),
            position: Vec3::new(t[0], t[1], t[2]),
        }
    } else if device_id == *HAND_RIGHT_ID {
        Pose {
            orientation: Quat::from_euler(
                EulerRot::XYZ,
                r[0] * DEG_TO_RAD,
                -r[1] * DEG_TO_RAD,
                -r[2] * DEG_TO_RAD,
            ),
            position: Vec3::new(-t[0], t[1], t[2]),
        }
    } else {
        panic!("device_id is not associated to a controller");
    };

    let offset_pose = motion.pose * pose_offset;
    DeviceMotion {
        pose: offset_pose,
        linear_velocity: motion.linear_velocity
            + motion
                .angular_velocity
                .cross(motion.pose.orientation * pose_offset.position),
        angular_velocity: offset_pose.orientation.conjugate() * motion.angular_velocity,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eye_views() -> [ViewParams; 2] {
        [-0.032, 0.032].map(|x| ViewParams {
            pose: Pose {
                orientation: Quat::IDENTITY,
                position: Vec3::new(x, 0.01, 0.0),
            },
            ..ViewParams::DUMMY
        })
    }

    #[test]
    fn gaze_pose_starts_between_the_eyes_and_turns_with_the_head() {
        let head = Pose {
            orientation: Quat::from_rotation_y(FRAC_PI_2),
            position: Vec3::new(1.0, 1.6, -2.0),
        };
        let look_right = Quat::from_rotation_y(-10.0 * DEG_TO_RAD);
        let sample = EyeSample {
            gaze: Some(look_right),
            openness: Some(1.0),
            ..Default::default()
        };

        let pose = eye_gaze_pose(&sample, head, &eye_views()).unwrap();
        assert!(pose.position.abs_diff_eq(Vec3::new(1.0, 1.61, -2.0), 1e-5));
        let forward = pose.orientation * Vec3::NEG_Z;
        let expected = head.orientation * look_right * Vec3::NEG_Z;
        assert!(forward.abs_diff_eq(expected, 1e-5));
    }

    #[test]
    fn no_gaze_pose_while_blinking_or_without_gaze() {
        let blink = EyeSample {
            gaze: Some(Quat::IDENTITY),
            openness: Some(0.0),
            ..Default::default()
        };
        assert!(eye_gaze_pose(&blink, Pose::IDENTITY, &eye_views()).is_none());
        assert!(eye_gaze_pose(&EyeSample::default(), Pose::IDENTITY, &eye_views()).is_none());
    }

    #[test]
    fn offset_controller_motion_rotates_angular_velocity_into_offset_frame() {
        let motion = DeviceMotion {
            pose: Pose::IDENTITY,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::new(0.0, 10.0, 0.0),
        };
        let offset =
            offset_controller_motion(([0.0, 0.0, -0.05], [90.0, 0.0, 0.0]), *HAND_LEFT_ID, motion);
        // Lever arm: (0, 10, 0) x (0, 0, -0.05) = (-0.5, 0, 0).
        assert!(
            offset
                .linear_velocity
                .abs_diff_eq(Vec3::new(-0.5, 0.0, 0.0), 1e-4)
        );
        // World +Y angular velocity viewed in a +90° X-rotated local frame points along -Z
        // (since RotX(+90°) maps local -Z to world +Y).
        assert!(
            offset
                .angular_velocity
                .abs_diff_eq(Vec3::new(0.0, 0.0, -10.0), 1e-4)
        );
    }

    #[test]
    fn controller_prediction_horizon_scales_and_clamps() {
        let cfg = ControllerPredictionConfig {
            scale: 0.7,
            max_prediction_ms: 30,
            swing_reversal_damping: 0.75,
        };
        let scaled = controller_prediction_horizon(Duration::from_millis(40), cfg);
        assert!(
            scaled.abs_diff(Duration::from_millis(28)) < Duration::from_micros(5),
            "expected ~28ms, got {scaled:?}"
        );
        assert_eq!(
            controller_prediction_horizon(Duration::from_millis(60), cfg),
            Duration::from_millis(30)
        );
        assert_eq!(
            controller_prediction_horizon(
                Duration::from_millis(45),
                ControllerPredictionConfig { scale: 0.0, ..cfg }
            ),
            Duration::ZERO
        );
    }

    #[test]
    fn steamvr_and_openxr_controller_prediction_land_on_same_damped_pose() {
        let motion = DeviceMotion {
            pose: Pose {
                orientation: Quat::from_rotation_y(0.4),
                position: Vec3::new(0.3, 1.2, -0.5),
            },
            linear_velocity: Vec3::new(1.2, -2.5, 0.4),
            angular_velocity: Vec3::new(18.0, -4.0, 2.0),
        };
        let accel = (
            Vec3::new(-30.0, 60.0, -10.0),
            Vec3::new(-550.0, 80.0, -40.0),
        );
        let mtp = Duration::from_millis(45);
        let steamvr_span = Duration::from_millis(23);

        for cfg in [
            // Horizon > steamvr_span (normal damped case)
            ControllerPredictionConfig {
                scale: 1.0,
                max_prediction_ms: 50,
                swing_reversal_damping: 0.75,
            },
            // Horizon < steamvr_span (capped below SteamVR pipeline)
            ControllerPredictionConfig {
                scale: 0.5,
                max_prediction_ms: 15,
                swing_reversal_damping: 0.75,
            },
            // Zero prediction
            ControllerPredictionConfig {
                scale: 0.0,
                max_prediction_ms: 50,
                swing_reversal_damping: 0.75,
            },
        ] {
            let openxr_target = predict_controller_for_horizon(motion, accel, mtp, cfg);
            let steamvr_submitted =
                predict_controller_for_steamvr(motion, accel, mtp, steamvr_span, cfg);
            let steamvr_final = steamvr_submitted.predict(Duration::ZERO, steamvr_span);

            assert!(
                steamvr_final
                    .pose
                    .position
                    .abs_diff_eq(openxr_target.pose.position, 1e-4),
                "position mismatch for {cfg:?}: {:?} vs {:?}",
                steamvr_final.pose.position,
                openxr_target.pose.position
            );
            let dot = steamvr_final
                .pose
                .orientation
                .dot(openxr_target.pose.orientation)
                .abs();
            assert!(
                (dot - 1.0).abs() < 1e-4,
                "orientation mismatch for {cfg:?}: dot={dot}"
            );
        }
    }
}
