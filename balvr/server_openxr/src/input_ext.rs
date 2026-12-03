//! Input, binding modification, hand interaction, and hand-tracking helper logic:
//! - `XR_EXT_dpad_binding`
//! - `XR_VALVE_analog_threshold`
//! - `XR_EXT_palm_pose`
//! - `XR_EXT_hand_interaction` & `XR_MSFT_hand_interaction`
//! - `XR_FB_hand_tracking_aim`
//! - `XR_EXT_hand_tracking` joint radii & joint velocity estimation
//! - `xrGetInputSourceLocalizedName` (`which_components`)

use balvr_common::glam::{Quat, Vec3};

use crate::{protocol::PoseMsg, xr_api as xr};

/// Anatomical joint radii (meters) for the 26 `XrHandJointEXT` joints.
/// Ordered to match `XR_HAND_JOINT_PALM_EXT` (0) .. `XR_HAND_JOINT_LITTLE_TIP_EXT` (25).
pub const HAND_JOINT_RADII_M: [f32; 26] = [
    0.032,  // 0: PALM
    0.028,  // 1: WRIST
    0.015,  // 2: THUMB_METACARPAL
    0.013,  // 3: THUMB_PROXIMAL
    0.011,  // 4: THUMB_DISTAL
    0.009,  // 5: THUMB_TIP
    0.014,  // 6: INDEX_METACARPAL
    0.011,  // 7: INDEX_PROXIMAL
    0.009,  // 8: INDEX_INTERMEDIATE
    0.008,  // 9: INDEX_DISTAL
    0.007,  // 10: INDEX_TIP
    0.014,  // 11: MIDDLE_METACARPAL
    0.011,  // 12: MIDDLE_PROXIMAL
    0.009,  // 13: MIDDLE_INTERMEDIATE
    0.008,  // 14: MIDDLE_DISTAL
    0.007,  // 15: MIDDLE_TIP
    0.013,  // 16: RING_METACARPAL
    0.010,  // 17: RING_PROXIMAL
    0.0085, // 18: RING_INTERMEDIATE
    0.0075, // 19: RING_DISTAL
    0.0065, // 20: RING_TIP
    0.012,  // 21: LITTLE_METACARPAL
    0.009,  // 22: LITTLE_PROXIMAL
    0.0075, // 23: LITTLE_INTERMEDIATE
    0.0065, // 24: LITTLE_DISTAL
    0.006,  // 25: LITTLE_TIP
];

/// OpenXR hand joint indices.
pub const JOINT_PALM: usize = 0;
pub const JOINT_THUMB_TIP: usize = 5;
pub const JOINT_INDEX_PROXIMAL: usize = 7;
pub const JOINT_INDEX_TIP: usize = 10;
pub const JOINT_MIDDLE_TIP: usize = 15;
pub const JOINT_RING_TIP: usize = 20;
pub const JOINT_LITTLE_TIP: usize = 25;

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct DpadBindingConfig {
    pub profile: u64,
    pub action_set: u64,
    pub binding_path_id: u64,
    pub force_threshold: f32,
    pub force_threshold_released: f32,
    pub center_region: f32,
    pub wedge_angle: f32,
    pub is_sticky: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct AnalogThresholdConfig {
    pub profile: u64,
    pub action: u64,
    pub binding_path_id: u64,
    pub on_threshold: f32,
    pub off_threshold: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DpadDirection {
    Center,
    Up,
    Down,
    Left,
    Right,
}

/// Parses a binding path ending in `/dpad_center`, `/dpad_up`, `/dpad_down`, `/dpad_left`, or
/// `/dpad_right` into `(base_2d_path, direction)`.
pub fn parse_dpad_binding_path(path: &str) -> Option<(&str, DpadDirection)> {
    if let Some(base) = path.strip_suffix("/dpad_center") {
        Some((base, DpadDirection::Center))
    } else if let Some(base) = path.strip_suffix("/dpad_up") {
        Some((base, DpadDirection::Up))
    } else if let Some(base) = path.strip_suffix("/dpad_down") {
        Some((base, DpadDirection::Down))
    } else if let Some(base) = path.strip_suffix("/dpad_left") {
        Some((base, DpadDirection::Left))
    } else if let Some(base) = path.strip_suffix("/dpad_right") {
        Some((base, DpadDirection::Right))
    } else {
        None
    }
}

/// Evaluates whether a virtual D-pad direction is active given a 2D thumbstick/trackpad `(x, y)`,
/// optional force/click value, hysteresis (`was_active`), and `DpadBindingConfig`.
pub fn eval_dpad_direction(
    dir: DpadDirection,
    x: f32,
    y: f32,
    force: Option<f32>,
    was_active: bool,
    cfg: Option<&DpadBindingConfig>,
) -> bool {
    let center_region = cfg.map_or(0.5, |c| c.center_region.clamp(0.0, 1.0));
    let wedge_angle = cfg.map_or(std::f32::consts::FRAC_PI_2, |c| {
        c.wedge_angle.clamp(0.0, std::f32::consts::PI)
    });
    let force_on = cfg.map_or(0.5, |c| c.force_threshold.clamp(0.0, 1.0));
    let force_off = cfg.map_or(0.4, |c| c.force_threshold_released.clamp(0.0, force_on));

    if let Some(f) = force {
        let thresh = if was_active { force_off } else { force_on };
        if f < thresh {
            return false;
        }
    }

    let mag = (x * x + y * y).sqrt();
    if dir == DpadDirection::Center {
        return mag <= center_region;
    }
    if mag <= center_region {
        return false;
    }
    let angle = y.atan2(x); // (-pi, pi], 0 = +X (right), pi/2 = +Y (up)
    let half_wedge = wedge_angle * 0.5;
    let target = match dir {
        DpadDirection::Right => 0.0f32,
        DpadDirection::Up => std::f32::consts::FRAC_PI_2,
        DpadDirection::Left => std::f32::consts::PI,
        DpadDirection::Down => -std::f32::consts::FRAC_PI_2,
        DpadDirection::Center => unreachable!(),
    };
    let mut diff = (angle - target).abs();
    if diff > std::f32::consts::PI {
        diff = std::f32::consts::TAU - diff;
    }
    diff <= half_wedge
}

/// Applies `XR_VALVE_analog_threshold` hysteresis to a scalar input.
pub fn eval_analog_threshold(
    value: f32,
    was_active: bool,
    cfg: Option<&AnalogThresholdConfig>,
) -> bool {
    let (on_t, off_t) = match cfg {
        Some(c) => (c.on_threshold, c.off_threshold.min(c.on_threshold)),
        None => (0.5, 0.5),
    };
    if was_active {
        value >= off_t
    } else {
        value >= on_t
    }
}

/// Computes `XrHandTrackingAimStateFB` and hand interaction pinch/poke/aim values from a 26-joint
/// hand skeleton in STAGE space plus head pose in STAGE space.
#[allow(dead_code)]
pub struct ComputedHandInteraction {
    pub aim_pose: balvr_common::Pose,
    pub poke_pose: balvr_common::Pose,
    pub pinch_pose: balvr_common::Pose,
    pub palm_pose: balvr_common::Pose,
    pub pinch_index: f32,
    pub pinch_middle: f32,
    pub pinch_ring: f32,
    pub pinch_little: f32,
    pub grasp_value: f32,
    pub aim_valid: bool,
    pub system_gesture: bool,
}

fn glam_pose(p: PoseMsg) -> balvr_common::Pose {
    balvr_common::Pose {
        position: Vec3::new(p.px, p.py, p.pz),
        orientation: Quat::from_xyzw(p.qx, p.qy, p.qz, p.qw).normalize(),
    }
}

fn pinch_strength(a: Vec3, b: Vec3) -> f32 {
    let dist = a.distance(b);
    // 0.015 m = full pinch (1.0), 0.065 m = released (0.0)
    ((0.065 - dist) / 0.050).clamp(0.0, 1.0)
}

pub fn compute_hand_interaction(
    joints: &[PoseMsg; 26],
    head: balvr_common::Pose,
    is_right: bool,
) -> Option<ComputedHandInteraction> {
    if !joints[JOINT_PALM].valid || !joints[JOINT_THUMB_TIP].valid || !joints[JOINT_INDEX_TIP].valid
    {
        return None;
    }
    let palm = glam_pose(joints[JOINT_PALM]);
    let thumb = glam_pose(joints[JOINT_THUMB_TIP]);
    let index_tip = glam_pose(joints[JOINT_INDEX_TIP]);
    let index_prox = if joints[JOINT_INDEX_PROXIMAL].valid {
        glam_pose(joints[JOINT_INDEX_PROXIMAL])
    } else {
        palm
    };
    let pinch_index = pinch_strength(thumb.position, index_tip.position);
    let pinch_middle = if joints[JOINT_MIDDLE_TIP].valid {
        pinch_strength(thumb.position, glam_pose(joints[JOINT_MIDDLE_TIP]).position)
    } else {
        0.0
    };
    let pinch_ring = if joints[JOINT_RING_TIP].valid {
        pinch_strength(thumb.position, glam_pose(joints[JOINT_RING_TIP]).position)
    } else {
        0.0
    };
    let pinch_little = if joints[JOINT_LITTLE_TIP].valid {
        pinch_strength(thumb.position, glam_pose(joints[JOINT_LITTLE_TIP]).position)
    } else {
        0.0
    };

    // Grasp / fist strength from average fingertip proximity to palm.
    let mut finger_close_sum = 0.0f32;
    let mut finger_count = 0.0f32;
    for &tip_idx in &[
        JOINT_INDEX_TIP,
        JOINT_MIDDLE_TIP,
        JOINT_RING_TIP,
        JOINT_LITTLE_TIP,
    ] {
        if joints[tip_idx].valid {
            let d = glam_pose(joints[tip_idx]).position.distance(palm.position);
            finger_close_sum += ((0.11 - d) / 0.06).clamp(0.0, 1.0);
            finger_count += 1.0;
        }
    }
    let grasp_value = if finger_count > 0.0 {
        (finger_close_sum / finger_count).clamp(0.0, 1.0)
    } else {
        0.0
    };

    // Aim ray originates at the index proximal / palm and points away from the shoulder/head.
    let shoulder_offset = Vec3::new(if is_right { 0.18 } else { -0.18 }, -0.22, 0.0);
    let shoulder = head.position + head.orientation * shoulder_offset;
    let ray_origin = index_prox.position;
    let raw_dir = ray_origin - shoulder;
    let aim_valid = raw_dir.length_squared() > 1e-4;
    let aim_dir = if aim_valid {
        raw_dir.normalize()
    } else {
        palm.orientation * Vec3::NEG_Z
    };
    let aim_orientation = Quat::from_rotation_arc(Vec3::NEG_Z, aim_dir).normalize();
    let aim_pose = balvr_common::Pose {
        position: ray_origin,
        orientation: aim_orientation,
    };

    let pinch_pose = balvr_common::Pose {
        position: thumb.position.lerp(index_tip.position, 0.5),
        orientation: aim_orientation,
    };

    // Palm normal faces head for system gesture check.
    let palm_normal = palm.orientation * Vec3::NEG_Y;
    let to_head = (head.position - palm.position).normalize_or_zero();
    let system_gesture = palm_normal.dot(to_head) > 0.65;

    Some(ComputedHandInteraction {
        aim_pose,
        poke_pose: index_tip,
        pinch_pose,
        palm_pose: palm,
        pinch_index,
        pinch_middle,
        pinch_ring,
        pinch_little,
        grasp_value,
        aim_valid,
        system_gesture,
    })
}

/// Computes linear and angular velocities for each of the 26 hand joints between two consecutive
/// skeleton samples.
pub fn compute_hand_joint_velocities(
    prev: &[PoseMsg; 26],
    curr: &[PoseMsg; 26],
    dt_s: f32,
) -> [(Vec3, Vec3, bool); 26] {
    let mut out = [(Vec3::ZERO, Vec3::ZERO, false); 26];
    if dt_s < 1e-4 || dt_s > 0.25 {
        return out;
    }
    let inv_dt = 1.0 / dt_s;
    for i in 0..26 {
        if !prev[i].valid || !curr[i].valid {
            continue;
        }
        let p0 = glam_pose(prev[i]);
        let p1 = glam_pose(curr[i]);
        let lin = (p1.position - p0.position) * inv_dt;
        let mut dq = p1.orientation * p0.orientation.inverse();
        if dq.w < 0.0 {
            dq = -dq;
        }
        let (axis, angle) = dq.normalize().to_axis_angle();
        let ang = if angle.is_finite() && axis.is_finite() {
            axis * (angle * inv_dt)
        } else {
            Vec3::ZERO
        };
        out[i] = (lin, ang, true);
    }
    out
}

/// Fallback palm pose derived from controller grip pose (`XR_EXT_palm_pose` / OpenXR 1.1).
pub fn fallback_palm_pose_and_vel(
    grip_pose: PoseMsg,
    lin: Vec3,
    ang: Vec3,
) -> (balvr_common::Pose, Vec3, Vec3) {
    let grip = glam_pose(grip_pose);
    // Palm sits slightly forward along the handle from grip origin.
    let offset = balvr_common::Pose {
        orientation: Quat::IDENTITY,
        position: Vec3::new(0.0, 0.0, -0.02),
    };
    let palm_lin = lin + ang.cross(grip.orientation * offset.position);
    (grip * offset, palm_lin, ang)
}

/// Formats a localized human-readable input source name honoring `which_components`.
pub fn format_localized_source_name(
    source_path: &str,
    active_profile: Option<&str>,
    which_components: u64,
) -> String {
    let mask = if which_components == 0 {
        xr::INPUT_SOURCE_LOCALIZED_NAME_USER_PATH_BIT
            | xr::INPUT_SOURCE_LOCALIZED_NAME_INTERACTION_PROFILE_BIT
            | xr::INPUT_SOURCE_LOCALIZED_NAME_COMPONENT_BIT
    } else {
        which_components
    };
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if (mask & xr::INPUT_SOURCE_LOCALIZED_NAME_USER_PATH_BIT) != 0 {
        let user = if source_path.starts_with("/user/hand/left") {
            "Left Hand"
        } else if source_path.starts_with("/user/hand/right") {
            "Right Hand"
        } else if source_path.starts_with("/user/head") {
            "Head"
        } else if source_path.starts_with("/user/eyes_ext") {
            "Eyes"
        } else if source_path.starts_with("/user/vive_tracker_htcx") {
            "Vive Tracker"
        } else {
            "User"
        };
        parts.push(user);
    }
    if (mask & xr::INPUT_SOURCE_LOCALIZED_NAME_INTERACTION_PROFILE_BIT) != 0 {
        let profile = match active_profile.unwrap_or("") {
            p if p.contains("meta/touch_controller_plus") => "Meta Touch Plus Controller",
            p if p.contains("facebook/touch_controller_pro") => "Meta Touch Pro Controller",
            p if p.contains("oculus/touch_controller") => "Oculus Touch Controller",
            p if p.contains("bytedance/pico4") => "PICO 4 Controller",
            p if p.contains("bytedance/pico_neo3") => "PICO Neo 3 Controller",
            p if p.contains("valve/index_controller") => "Valve Index Controller",
            p if p.contains("htc/vive_focus3") => "HTC Vive Focus 3 Controller",
            p if p.contains("htc/vive_cosmos") => "HTC Vive Cosmos Controller",
            p if p.contains("htc/vive_controller") => "HTC Vive Controller",
            p if p.contains("hp/mixed_reality") => "HP Mixed Reality Controller",
            p if p.contains("microsoft/motion_controller") => "Windows Mixed Reality Controller",
            p if p.contains("ext/hand_interaction") => "Hand Interaction",
            p if p.contains("microsoft/hand_interaction") => "Hand Interaction",
            p if p.contains("ext/eye_gaze_interaction") => "Eye Gaze",
            p if p.contains("htc/vive_tracker_htcx") => "HTC Vive Tracker",
            _ => "OpenXR Controller",
        };
        parts.push(profile);
    }
    if (mask & xr::INPUT_SOURCE_LOCALIZED_NAME_COMPONENT_BIT) != 0 {
        let component = if source_path.contains("/trigger") {
            "Trigger"
        } else if source_path.contains("/squeeze") {
            "Grip"
        } else if source_path.contains("/thumbstick") {
            "Thumbstick"
        } else if source_path.contains("/trackpad") {
            "Trackpad"
        } else if source_path.contains("/input/a/") {
            "A Button"
        } else if source_path.contains("/input/b/") {
            "B Button"
        } else if source_path.contains("/input/x/") {
            "X Button"
        } else if source_path.contains("/input/y/") {
            "Y Button"
        } else if source_path.contains("/input/menu/") {
            "Menu Button"
        } else if source_path.contains("/input/system/") {
            "System Button"
        } else if source_path.contains("/input/thumbrest/") {
            "Thumbrest"
        } else if source_path.contains("/input/grip/") {
            "Grip Pose"
        } else if source_path.contains("/input/aim/") {
            "Aim Pose"
        } else if source_path.contains("/input/palm") {
            "Palm Pose"
        } else if source_path.contains("/input/pinch_ext/") {
            "Pinch"
        } else if source_path.contains("/input/poke_ext/") {
            "Poke Pose"
        } else if source_path.contains("/input/grasp_ext/") {
            "Grasp"
        } else if source_path.contains("/input/gaze_ext/") {
            "Gaze Pose"
        } else if source_path.contains("/output/haptic") {
            "Haptic"
        } else {
            source_path
        };
        parts.push(component);
    }
    if parts.is_empty() {
        source_path.to_owned()
    } else {
        parts.join(" ")
    }
}
