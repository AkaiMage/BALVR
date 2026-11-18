use crate::{
    FfiDeviceMotion, FfiEyeGaze, FfiFov, FfiHandSkeleton, FfiPose, FfiQuat, FfiViewParams,
};
use balvr_common::{
    BODY_CHEST_ID, BODY_HIPS_ID, BODY_LEFT_ELBOW_ID, BODY_LEFT_FOOT_ID, BODY_LEFT_KNEE_ID,
    BODY_RIGHT_ELBOW_ID, BODY_RIGHT_FOOT_ID, BODY_RIGHT_KNEE_ID, DeviceMotion, Fov, HAND_LEFT_ID,
    HAND_RIGHT_ID, Pose, ViewParams, gaze,
    glam::{EulerRot, Quat, Vec3},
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

/// Turns the headset's eye samples into SteamVR eye tracking updates: the raw gaze, unfiltered,
/// since games filter and predict for their own frames.
#[derive(Default)]
pub struct SteamvrEyeGaze {
    last_gaze_at: Option<Instant>,
}

impl SteamvrEyeGaze {
    pub fn update(&mut self, sample: EyeSample, now: Instant) -> FfiEyeGaze {
        let direction = sample
            .gaze
            .filter(|gaze| gaze.is_finite() && gaze.length_squared() > f32::EPSILON)
            .map(|gaze| gaze.normalize() * Vec3::NEG_Z);
        if direction.is_some() {
            self.last_gaze_at = Some(now);
        }
        let blinking = sample
            .openness
            .is_some_and(|openness| openness < gaze::BLINK_OPENNESS);

        FfiEyeGaze {
            active: self
                .last_gaze_at
                .is_some_and(|at| now.saturating_duration_since(at) < EYE_TRACKER_ACTIVE_TIMEOUT),
            valid: direction.is_some() && !blinking,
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

    DeviceMotion {
        pose: motion.pose * pose_offset,
        linear_velocity: motion.linear_velocity
            + motion
                .angular_velocity
                .cross(motion.pose.orientation * pose_offset.position),
        angular_velocity: motion.pose.orientation.conjugate() * motion.angular_velocity,
    }
}
