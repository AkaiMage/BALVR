use crate::{
    Platform,
    extra_extensions::{
        self, BodyTrackerBD, BodyTrackerFB, EyeTrackerPico, EyeTrackerSocial, FaceTracker2FB,
        FaceTrackerBD, FaceTrackerPico, FacialTrackerHTC, MotionTrackerBD, MultimodalMeta,
    },
};
use balvr_common::{
    glam::{Quat, Vec2, Vec3},
    *,
};
use balvr_graphics::HandData;
use balvr_packets::{ButtonEntry, ButtonValue, FaceData, FaceExpressions};
use balvr_session::{
    BodyTrackingBDConfig, BodyTrackingSourcesConfig, FaceTrackingSourcesConfig, Settings,
};
use openxr as xr;
use std::{collections::HashSet, time::Duration};
use xr::SpaceLocationFlags;

const IPD_CHANGE_EPS: f32 = 0.001;

/// Short forward probe used on runtimes whose `XrSpaceVelocity` uses the wrong coordinate frame
/// (Pico, Vive, YVR). Probing 5 ms ahead stays well inside the runtime's un-clamped linear IMU
/// extrapolation window instead of sampling its 40-80 ms clamped/damped prediction curve.
const VELOCITY_PROBE_DT: Duration = Duration::from_millis(5);

/// Computes STAGE-space `(linear_velocity, angular_velocity)` from two poses separated by `dt`,
/// taking the shortest quaternion arc.
fn finite_difference_velocity(current: Pose, future: Pose, dt: Duration) -> (Vec3, Vec3) {
    let dt_s = dt.as_secs_f32();
    if dt_s <= f32::EPSILON {
        return (Vec3::ZERO, Vec3::ZERO);
    }
    let linear_velocity = (future.position - current.position) / dt_s;
    let mut dq = (future.orientation * current.orientation.inverse()).normalize();
    if dq.w < 0.0 {
        dq = -dq;
    }
    let angular_velocity = dq.to_scaled_axis() / dt_s;
    (linear_velocity, angular_velocity)
}

/// Applies a rigid-body local pose offset to `motion`, adding the tangential lever-arm velocity
/// `ω × (R * offset.position)` so fast wrist flicks don't drop the offset point's linear velocity.
fn apply_pose_offset(motion: DeviceMotion, offset: Pose) -> DeviceMotion {
    DeviceMotion {
        pose: motion.pose * offset,
        linear_velocity: motion.linear_velocity
            + motion
                .angular_velocity
                .cross(motion.pose.orientation * offset.position),
        angular_velocity: motion.angular_velocity,
    }
}

fn read_space_velocity(velocity: &xr::SpaceVelocity) -> (Vec3, Vec3) {
    let linear = if velocity
        .velocity_flags
        .contains(xr::SpaceVelocityFlags::LINEAR_VALID)
    {
        crate::from_xr_vec3(velocity.linear_velocity)
    } else {
        Vec3::ZERO
    };
    let angular = if velocity
        .velocity_flags
        .contains(xr::SpaceVelocityFlags::ANGULAR_VALID)
    {
        crate::from_xr_vec3(velocity.angular_velocity)
    } else {
        Vec3::ZERO
    };
    (linear, angular)
}

// Most OpenXR runtime, including Meta's one, do not follow perfectly the specification regarding
// controller pose. The Z axis should point down through the center of the controller grip, the X
// axis should go out perpendicular from the palm, and the position should be aligned roughtly with
// the center of the palm.
// https://registry.khronos.org/OpenXR/specs/1.1/html/xrspec.html
// Note: right controller offsets are calculated from left controller offsets by mirroring along the
// Y-Z plane.
fn get_controller_offset(platform: Platform, is_right_hand: bool) -> Pose {
    const DEG_TO_RAD: f32 = std::f32::consts::PI / 180.0;

    let left_offset = match platform {
        Platform::Quest1 => Pose {
            position: Vec3::new(-0.013, -0.005, 0.0),
            orientation: Quat::from_rotation_x(-20.0 * DEG_TO_RAD),
        },
        // todo: check Quest 2
        p if p.is_quest() => Pose {
            position: Vec3::new(-0.005, -0.005, 0.00),
            orientation: Quat::from_rotation_x(-15.0 * DEG_TO_RAD),
        },
        Platform::PicoNeo3 => Pose {
            position: Vec3::new(-0.013, -0.035, 0.0),
            orientation: Quat::IDENTITY,
        },
        // todo: check (base) Pico 4
        p if p.is_pico() => Pose {
            position: Vec3::new(-0.01, -0.035, 0.0),
            orientation: Quat::from_rotation_y(6.0 * DEG_TO_RAD)
                * Quat::from_rotation_x(-6.0 * DEG_TO_RAD),
        },
        p if p.is_vive() => Pose {
            position: Vec3::new(0.0, 0.0, -0.02),
            orientation: Quat::IDENTITY,
        },
        Platform::SamsungGalaxyXR => Pose {
            position: Vec3::new(0.0, 0.0, 0.055),
            orientation: Quat::IDENTITY,
        },
        _ => Pose::IDENTITY,
    };

    if is_right_hand {
        let p = left_offset.position;
        let q = left_offset.orientation;

        Pose {
            position: Vec3::new(-p[0], p[1], p[2]),
            orientation: Quat::from_xyzw(-q.x, q.y, q.z, -q.w),
        }
    } else {
        left_offset
    }
}

fn check_ext_object<T>(name: &str, result: xr::Result<T>) -> Option<T> {
    match result {
        Ok(obj) => Some(obj),
        Err(xr::sys::Result::ERROR_FEATURE_UNSUPPORTED) => {
            warn!("Cannot create unsupported {name}");
            None
        }
        Err(xr::sys::Result::ERROR_EXTENSION_NOT_PRESENT) => None,
        Err(e) => {
            warn!("Failed to create {name}: {e}");
            None
        }
    }
}

/// Pre-resolved indices into `ButtonActions::binary` / `ButtonActions::scalar` for hot
/// 270-360 Hz chord/desktop probes (eliminates SipHash lookups per tick).
#[derive(Default, Clone, Copy)]
pub struct HotHandActions {
    pub trigger_value: Option<usize>,
    pub trigger_click: Option<usize>,
    pub squeeze_click: Option<usize>,
    pub squeeze_value: Option<usize>,
    pub thumbstick_x: Option<usize>,
    pub thumbstick_y: Option<usize>,
    pub thumbstick_click: Option<usize>,
    pub primary_click: Option<usize>,
    pub secondary_click: Option<usize>,
    pub menu_click: Option<usize>,
    pub face_touch: [Option<usize>; 2],
}

/// SoA separation of binary and scalar OpenXR button actions: dense typed arrays eliminate
/// HashMap bucket probing and per-element enum branching in `update_buttons`.
pub struct ButtonActions {
    pub binary: Vec<(u64, xr::Action<bool>)>,
    pub scalar: Vec<(u64, xr::Action<f32>)>,
    /// 0 = left hand, 1 = right hand.
    pub hot: [HotHandActions; 2],
}

pub struct HandInteraction {
    pub controllers_profile_id: u64,
    pub input_ids: HashSet<u64>,
    pub pose_offset: Pose,

    pub grip_action: xr::Action<xr::Posef>,
    pub grip_space: xr::Space,

    pub aim_action: xr::Action<xr::Posef>,
    pub aim_space: xr::Space,

    pub detached_grip: Option<(xr::Action<xr::Posef>, xr::Space)>,

    pub vibration_action: xr::Action<xr::Haptic>,
    pub skeleton_tracker: Option<xr::HandTracker>,
}

pub enum FaceExpressionsTracker {
    Fb(FaceTracker2FB),
    Bd(FaceTrackerBD),
    Pico(FaceTrackerPico),
    Htc {
        eye: Option<FacialTrackerHTC>,
        lip: Option<FacialTrackerHTC>,
    },
}

pub struct FaceSources {
    eyes_combined: Option<(xr::Action<xr::Posef>, xr::Space)>,
    eyes_social: Option<EyeTrackerSocial>,
    eye_tracker_pico: Option<EyeTrackerPico>,
    face_expressions_tracker: Option<FaceExpressionsTracker>,
}

pub enum BodyTracker {
    Fb {
        tracker: BodyTrackerFB,
        joint_count: usize,
    },
    BodyBD(BodyTrackerBD),
    MotionBD(MotionTrackerBD),
}

#[derive(Clone)]
pub struct InteractionSourcesConfig {
    pub face_tracking: Option<FaceTrackingSourcesConfig>,
    /// Something on the PC uses the headset's eyes: foveated encoding, SteamVR games, social
    /// presence or face tracking. Starts the eye trackers even with face tracking off.
    pub eye_tracking: bool,
    pub body_tracking: Option<BodyTrackingSourcesConfig>,
    pub prefers_multimodal_input: bool,
}

impl InteractionSourcesConfig {
    pub fn new(settings: &Settings) -> Self {
        let face_tracking = settings.headset.face_tracking.as_option();
        let eye_tracking = &settings.headset.eye_tracking;
        let eye_tracking_osc_override = eye_tracking.osc_override.enabled();

        Self {
            face_tracking: face_tracking.map(|c| c.sources.clone()).filter(|sources| {
                !eye_tracking_osc_override
                    || *sources == FaceTrackingSourcesConfig::PreferFullFaceTracking
            }),
            eye_tracking: eye_tracking.foveated_encoding
                || eye_tracking.game_eye_gaze
                || settings.headset.social_presence.enabled()
                || face_tracking.is_some(),
            body_tracking: settings
                .headset
                .body_tracking
                .as_option()
                .map(|c| c.sources.clone()),
            prefers_multimodal_input: settings
                .headset
                .multimodal_tracking
                .as_option()
                .is_some_and(|c| c.enabled),
        }
    }
}

enum MultimodalState {
    Unavailable,
    Paused(MultimodalMeta),
    Active(MultimodalMeta),
}

pub struct InteractionContext {
    xr_session: xr::Session<xr::Vulkan>,
    xr_system: xr::SystemId,
    extra_extensions: Vec<String>,
    platform: Platform,
    pub action_set: xr::ActionSet,
    pub button_actions: ButtonActions,
    pub hands_interaction: [HandInteraction; 2],
    multimodal: MultimodalState,
    pub face_sources: FaceSources,
    pub body_source: Option<BodyTracker>,
}

impl InteractionContext {
    pub fn new(
        xr_session: xr::Session<xr::Vulkan>,
        extra_extensions: Vec<String>,
        xr_system: xr::SystemId,
        platform: Platform,
    ) -> Self {
        let xr_instance = xr_session.instance();

        let action_set = xr_instance
            .create_action_set("balvr_interaction", "BALVR interaction", 0)
            .unwrap();

        let mut bindings = vec![];

        fn binding<'a, T: xr::ActionTy>(action: &'a xr::Action<T>, path: &str) -> xr::Binding<'a> {
            xr::Binding::new(action, action.instance().string_to_path(path).unwrap())
        }

        let controllers_profile_path = match platform {
            p if p.is_quest() => QUEST_CONTROLLER_PROFILE_PATH, // todo: create new controller profile for quest pro and 3
            Platform::PicoG3 => PICO_G3_CONTROLLER_PROFILE_PATH,
            Platform::PicoNeo3 => PICO_NEO3_CONTROLLER_PROFILE_PATH,
            Platform::Pico4Ultra => PICO4S_CONTROLLER_PROFILE_PATH,
            Platform::Pico4 | Platform::Pico4Pro | Platform::Pico4Enterprise => {
                PICO4_CONTROLLER_PROFILE_PATH
            }
            p if p.is_pico() => PICO4S_CONTROLLER_PROFILE_PATH,
            p if p.is_vive() => FOCUS3_CONTROLLER_PROFILE_PATH,
            p if p.is_yvr() => YVR_CONTROLLER_PROFILE_PATH,
            _ => QUEST_CONTROLLER_PROFILE_PATH,
        };
        let controllers_profile_id = balvr_common::hash_string(controllers_profile_path);

        // Create actions:

        let mut binary_actions = Vec::new();
        let mut scalar_actions = Vec::new();
        let mut hot = [HotHandActions::default(); 2];
        let button_set = CONTROLLER_PROFILE_INFO
            .get(&controllers_profile_id)
            .unwrap()
            .button_set
            .clone();
        for button_id in &button_set {
            let info = BUTTON_INFO.get(button_id).unwrap();

            let name = info.path[1..].replace('/', "_");
            let display_name = format!(
                "{}{}",
                name[0..1].to_uppercase(),
                name[1..].replace('_', " ")
            );

            match info.button_type {
                ButtonType::Binary => {
                    let idx = binary_actions.len();
                    binary_actions.push((
                        *button_id,
                        action_set.create_action(&name, &display_name, &[]).unwrap(),
                    ));
                    if *button_id == *LEFT_TRIGGER_CLICK_ID {
                        hot[0].trigger_click = Some(idx);
                    } else if *button_id == *RIGHT_TRIGGER_CLICK_ID {
                        hot[1].trigger_click = Some(idx);
                    } else if *button_id == *LEFT_SQUEEZE_CLICK_ID {
                        hot[0].squeeze_click = Some(idx);
                    } else if *button_id == *RIGHT_SQUEEZE_CLICK_ID {
                        hot[1].squeeze_click = Some(idx);
                    } else if *button_id == *LEFT_X_TOUCH_ID {
                        hot[0].face_touch[0] = Some(idx);
                    } else if *button_id == *LEFT_Y_TOUCH_ID {
                        hot[0].face_touch[1] = Some(idx);
                    } else if *button_id == *RIGHT_A_TOUCH_ID {
                        hot[1].face_touch[0] = Some(idx);
                    } else if *button_id == *RIGHT_B_TOUCH_ID {
                        hot[1].face_touch[1] = Some(idx);
                    } else if *button_id == *LEFT_X_CLICK_ID {
                        hot[0].primary_click = Some(idx);
                    } else if *button_id == *LEFT_Y_CLICK_ID {
                        hot[0].secondary_click = Some(idx);
                    } else if *button_id == *RIGHT_A_CLICK_ID {
                        hot[1].primary_click = Some(idx);
                    } else if *button_id == *RIGHT_B_CLICK_ID {
                        hot[1].secondary_click = Some(idx);
                    } else if *button_id == *LEFT_MENU_CLICK_ID {
                        hot[0].menu_click = Some(idx);
                    } else if *button_id == *RIGHT_MENU_CLICK_ID {
                        hot[1].menu_click = Some(idx);
                    } else if *button_id == *LEFT_THUMBSTICK_CLICK_ID {
                        hot[0].thumbstick_click = Some(idx);
                    } else if *button_id == *RIGHT_THUMBSTICK_CLICK_ID {
                        hot[1].thumbstick_click = Some(idx);
                    }
                }
                ButtonType::Scalar => {
                    let idx = scalar_actions.len();
                    scalar_actions.push((
                        *button_id,
                        action_set.create_action(&name, &display_name, &[]).unwrap(),
                    ));
                    if *button_id == *LEFT_TRIGGER_VALUE_ID {
                        hot[0].trigger_value = Some(idx);
                    } else if *button_id == *RIGHT_TRIGGER_VALUE_ID {
                        hot[1].trigger_value = Some(idx);
                    } else if *button_id == *LEFT_SQUEEZE_VALUE_ID {
                        hot[0].squeeze_value = Some(idx);
                    } else if *button_id == *RIGHT_SQUEEZE_VALUE_ID {
                        hot[1].squeeze_value = Some(idx);
                    } else if *button_id == *LEFT_THUMBSTICK_X_ID {
                        hot[0].thumbstick_x = Some(idx);
                    } else if *button_id == *LEFT_THUMBSTICK_Y_ID {
                        hot[0].thumbstick_y = Some(idx);
                    } else if *button_id == *RIGHT_THUMBSTICK_X_ID {
                        hot[1].thumbstick_x = Some(idx);
                    } else if *button_id == *RIGHT_THUMBSTICK_Y_ID {
                        hot[1].thumbstick_y = Some(idx);
                    }
                }
            }
        }
        let button_actions = ButtonActions {
            binary: binary_actions,
            scalar: scalar_actions,
            hot,
        };

        let left_grip_action = action_set
            .create_action("left_grip_pose", "Left grip pose", &[])
            .unwrap();
        let right_grip_action = action_set
            .create_action("right_grip_pose", "Right grip pose", &[])
            .unwrap();

        let left_aim_action = action_set
            .create_action("left_aim_pose", "Left aim pose", &[])
            .unwrap();
        let right_aim_action = action_set
            .create_action("right_aim_pose", "Right aim pose", &[])
            .unwrap();

        let left_vibration_action = action_set
            .create_action("left_hand_vibration", "Left hand vibration", &[])
            .unwrap();
        let right_vibration_action = action_set
            .create_action("right_hand_vibration", "Right hand vibration", &[])
            .unwrap();

        // Create action bindings:

        for (id, action) in &button_actions.binary {
            let path = &BUTTON_INFO.get(id).unwrap().path;
            bindings.push(binding(action, path));
        }
        for (id, action) in &button_actions.scalar {
            let path = &BUTTON_INFO.get(id).unwrap().path;
            bindings.push(binding(action, path));
        }

        bindings.push(binding(
            &left_grip_action,
            "/user/hand/left/input/grip/pose",
        ));
        bindings.push(binding(
            &right_grip_action,
            "/user/hand/right/input/grip/pose",
        ));

        bindings.push(binding(&left_aim_action, "/user/hand/left/input/aim/pose"));
        bindings.push(binding(
            &right_aim_action,
            "/user/hand/right/input/aim/pose",
        ));

        bindings.push(binding(
            &left_vibration_action,
            "/user/hand/left/output/haptic",
        ));
        bindings.push(binding(
            &right_vibration_action,
            "/user/hand/right/output/haptic",
        ));

        let multimodal_handle = check_ext_object(
            "MultimodalMeta",
            MultimodalMeta::new(xr_session.clone(), xr_system),
        );

        let mut left_detached_grip_action = None;
        let mut right_detached_grip_action = None;
        if multimodal_handle.is_some() {
            // Note: when multimodal input is enabled, both controllers and hands will always be
            // active. Held controllers and detached controllers are sent to the server as separate
            // devices.
            let left_detached_grip_action = left_detached_grip_action.insert(
                action_set
                    .create_action::<xr::Posef>(
                        "left_detached_grip_pose",
                        "Left detached grip pose",
                        &[],
                    )
                    .unwrap(),
            );
            let right_detached_grip_action = right_detached_grip_action.insert(
                action_set
                    .create_action::<xr::Posef>(
                        "right_detached_grip_pose",
                        "Right detached grip pose",
                        &[],
                    )
                    .unwrap(),
            );

            bindings.push(binding(
                left_detached_grip_action,
                "/user/detached_controller_meta/left/input/grip/pose",
            ));
            bindings.push(binding(
                right_detached_grip_action,
                "/user/detached_controller_meta/right/input/grip/pose",
            ));
        }

        // Apply bindings:
        xr_instance
            .suggest_interaction_profile_bindings(
                xr_instance
                    .string_to_path(controllers_profile_path)
                    .unwrap(),
                &bindings,
            )
            .unwrap();

        let left_grip_space = left_grip_action
            .create_space(&xr_session, xr::Path::NULL, xr::Posef::IDENTITY)
            .unwrap();
        let right_grip_space = right_grip_action
            .create_space(&xr_session, xr::Path::NULL, xr::Posef::IDENTITY)
            .unwrap();

        let left_aim_space = left_aim_action
            .create_space(&xr_session, xr::Path::NULL, xr::Posef::IDENTITY)
            .unwrap();
        let right_aim_space = right_aim_action
            .create_space(&xr_session, xr::Path::NULL, xr::Posef::IDENTITY)
            .unwrap();

        let left_detached_grip_space = left_detached_grip_action.as_ref().map(|action| {
            action
                .create_space(&xr_session, xr::Path::NULL, xr::Posef::IDENTITY)
                .unwrap()
        });
        let right_detached_grip_space = right_detached_grip_action.as_ref().map(|action| {
            action
                .create_space(&xr_session, xr::Path::NULL, xr::Posef::IDENTITY)
                .unwrap()
        });

        let left_hand_tracker = check_ext_object(
            "HandTracker (left)",
            xr_session.create_hand_tracker(xr::Hand::LEFT),
        );
        let right_hand_tracker = check_ext_object(
            "HandTracker (right)",
            xr_session.create_hand_tracker(xr::Hand::RIGHT),
        );

        let eyes_combined =
            if extra_extensions::supports_eye_gaze_interaction(&xr_session, xr_system) {
                let action = action_set
                    .create_action("combined_eye_gaze", "Combined eye gaze", &[])
                    .unwrap();

                let res = xr_instance.suggest_interaction_profile_bindings(
                    xr_instance
                        .string_to_path("/interaction_profiles/ext/eye_gaze_interaction")
                        .unwrap(),
                    &[binding(&action, "/user/eyes_ext/input/gaze_ext/pose")],
                );
                if res.is_err() {
                    warn!("Failed to register combined eye gaze input: {res:?}");
                }

                let space = action
                    .create_space(&xr_session, xr::Path::NULL, xr::Posef::IDENTITY)
                    .unwrap();

                Some((action, space))
            } else {
                None
            };

        // Note: HTC facial tracking can only be created at startup before xrBeginSession. We don't
        // know the reason.
        let face_expressions_tracker = if platform.is_vive() {
            let eye = check_ext_object(
                "FacialTrackerHTC (eyes)",
                FacialTrackerHTC::new(
                    xr_session.clone(),
                    xr_system,
                    xr::FacialTrackingTypeHTC::EYE_DEFAULT,
                ),
            );
            let lip = check_ext_object(
                "FacialTrackerHTC (lips)",
                FacialTrackerHTC::new(
                    xr_session.clone(),
                    xr_system,
                    xr::FacialTrackingTypeHTC::LIP_DEFAULT,
                ),
            );
            Some(FaceExpressionsTracker::Htc { eye, lip })
        } else {
            None
        };

        xr_session.attach_action_sets(&[&action_set]).unwrap();

        Self {
            xr_session,
            xr_system,
            extra_extensions,
            platform,
            action_set,
            button_actions,
            hands_interaction: [
                HandInteraction {
                    controllers_profile_id,
                    input_ids: button_set.clone(),
                    pose_offset: get_controller_offset(platform, false),
                    grip_action: left_grip_action,
                    grip_space: left_grip_space,
                    aim_action: left_aim_action,
                    aim_space: left_aim_space,
                    detached_grip: left_detached_grip_action.zip(left_detached_grip_space),
                    vibration_action: left_vibration_action,
                    skeleton_tracker: left_hand_tracker,
                },
                HandInteraction {
                    controllers_profile_id,
                    input_ids: button_set,
                    pose_offset: get_controller_offset(platform, true),
                    grip_action: right_grip_action,
                    grip_space: right_grip_space,
                    aim_action: right_aim_action,
                    aim_space: right_aim_space,
                    detached_grip: right_detached_grip_action.zip(right_detached_grip_space),
                    vibration_action: right_vibration_action,
                    skeleton_tracker: right_hand_tracker,
                },
            ],
            multimodal: match multimodal_handle {
                Some(handle) => MultimodalState::Paused(handle),
                None => MultimodalState::Unavailable,
            },
            face_sources: FaceSources {
                eyes_combined,
                eyes_social: None,
                eye_tracker_pico: None,
                face_expressions_tracker,
            },
            body_source: None,
        }
    }

    pub fn multimodal_hands_enabled(&self) -> bool {
        matches!(self.multimodal, MultimodalState::Active(_))
    }

    pub fn select_sources(&mut self, config: &InteractionSourcesConfig) {
        // First of all, disable/delete all sources. This ensures there are no conflicts
        self.multimodal =
            match std::mem::replace(&mut self.multimodal, MultimodalState::Unavailable) {
                MultimodalState::Unavailable => MultimodalState::Unavailable,
                MultimodalState::Paused(handle) | MultimodalState::Active(handle) => {
                    handle.pause().ok();
                    MultimodalState::Paused(handle)
                }
            };

        self.face_sources.eyes_social = None;
        self.face_sources.eye_tracker_pico = None;

        // HTC trackers must not be destroyed or the app will crash
        if !matches!(
            self.face_sources.face_expressions_tracker,
            Some(FaceExpressionsTracker::Htc { .. })
        ) {
            self.face_sources.face_expressions_tracker = None;
        }

        self.body_source = None;

        if let Some(config) = &config.face_tracking {
            if matches!(self.platform, Platform::QuestPro)
                && matches!(config, FaceTrackingSourcesConfig::PreferFullFaceTracking)
            {
                #[cfg(target_os = "android")]
                {
                    balvr_system_info::try_get_permission("android.permission.RECORD_AUDIO");
                    balvr_system_info::try_get_permission("com.oculus.permission.FACE_TRACKING")
                }
            }

            if matches!(
                self.platform,
                Platform::PicoNeo3 | Platform::Pico4Pro | Platform::Pico4Enterprise
            ) && matches!(config, FaceTrackingSourcesConfig::PreferFullFaceTracking)
                && extra_extensions::supports_eye_gaze_interaction(&self.xr_session, self.xr_system)
            {
                #[cfg(target_os = "android")]
                {
                    balvr_system_info::try_get_permission("android.permission.RECORD_AUDIO");
                    balvr_system_info::try_get_permission("com.picovr.permission.FACE_TRACKING")
                }
            }
        }

        if config.body_tracking.is_some()
            && self.platform.is_quest()
            && self.platform != Platform::Quest1
        {
            #[cfg(target_os = "android")]
            balvr_system_info::try_get_permission("com.oculus.permission.BODY_TRACKING")
        }

        // Note: We cannot enable multimodal if fb body tracking is active. It would result in a
        // ERROR_RUNTIME_FAILURE crash.
        if config.prefers_multimodal_input && config.body_tracking.is_none() {
            self.multimodal =
                match std::mem::replace(&mut self.multimodal, MultimodalState::Unavailable) {
                    MultimodalState::Paused(handle) => {
                        if handle.resume().is_ok() {
                            MultimodalState::Active(handle)
                        } else {
                            MultimodalState::Paused(handle)
                        }
                    }
                    other => other,
                };
        }

        // The permission request at startup does not wait for an answer. Without it the gaze is
        // never active, which on the PC only shows as foveation staying put.
        #[cfg(target_os = "android")]
        if config.eye_tracking
            && extra_extensions::supports_eye_gaze_interaction(&self.xr_session, self.xr_system)
            && let Some(permission) = match self.platform {
                Platform::QuestPro => Some("com.oculus.permission.EYE_TRACKING"),
                Platform::PicoNeo3 | Platform::Pico4Pro | Platform::Pico4Enterprise => {
                    Some("com.picovr.permission.EYE_TRACKING")
                }
                _ => None,
            }
            && !balvr_system_info::has_permission(permission)
        {
            warn!(
                "Eye tracking permission {permission} is not granted: foveated encoding keeps \
                 its configured center and SteamVR games get no gaze"
            );
        }

        // After the face tracker above was dropped: dropping it stops Pico's face mode, which
        // must not undo the eye tracker started here.
        if config.eye_tracking
            && matches!(
                self.platform,
                Platform::PicoNeo3 | Platform::Pico4Pro | Platform::Pico4Enterprise
            )
        {
            self.face_sources.eye_tracker_pico = check_ext_object(
                "EyeTrackerPico",
                EyeTrackerPico::new(self.xr_session.clone()),
            );
        }

        if config.eye_tracking {
            // Note: this is actually used by multiple vendors
            self.face_sources.eyes_social =
                check_ext_object("EyeTrackerSocial", EyeTrackerSocial::new(&self.xr_session));
        }

        if let Some(config) = &config.face_tracking {
            if matches!(config, FaceTrackingSourcesConfig::PreferFullFaceTracking) {
                // Leave an existing HTC tracker in place when these are unavailable. It is created
                // at startup and cannot be destroyed early.
                if let Some(tracker) = check_ext_object(
                    "FaceTracker2FB",
                    FaceTracker2FB::new(self.xr_session.clone(), true, true),
                ) {
                    self.face_sources.face_expressions_tracker =
                        Some(FaceExpressionsTracker::Fb(tracker));
                } else if let Some(tracker) = open_pico_face_tracker(
                    &self.xr_session,
                    self.xr_system,
                    // Pico 4 Pro / Enterprise implement the private face API, not
                    // XR_BD_facial_simulation. Prefer that API there, and keep BD as the
                    // fallback for runtimes that only expose the newer extension.
                    matches!(
                        self.platform,
                        Platform::PicoNeo3 | Platform::Pico4Pro | Platform::Pico4Enterprise
                    ),
                ) {
                    self.face_sources.face_expressions_tracker = Some(tracker);
                } else if matches!(
                    self.platform,
                    Platform::Pico4Pro | Platform::Pico4Enterprise | Platform::Pico4Ultra
                ) {
                    warn!(
                        "Full face tracking was requested but no Pico face tracker could be created"
                    );
                }
            }
        }

        if let Some(config) = &config.body_tracking {
            if config.meta.prefer_full_body {
                self.body_source = check_ext_object(
                    "BodyTrackerFB (full set)",
                    BodyTrackerFB::new(
                        &self.xr_session,
                        self.xr_system,
                        xr::BodyJointSetFB::FULL_BODY_M,
                        config.meta.prefer_high_fidelity,
                    ),
                )
                .map(|tracker| BodyTracker::Fb {
                    tracker,
                    joint_count: xr::FullBodyJointMETA::COUNT.into_raw() as usize,
                });
            }
            if self.body_source.is_none() {
                self.body_source = check_ext_object(
                    "BodyTrackerFB (default set)",
                    BodyTrackerFB::new(
                        &self.xr_session,
                        self.xr_system,
                        xr::BodyJointSetFB::DEFAULT,
                        config.meta.prefer_high_fidelity,
                    ),
                )
                .map(|tracker| BodyTracker::Fb {
                    tracker,
                    joint_count: xr::BodyJointFB::COUNT.into_raw() as usize,
                });
            }
            if self.body_source.is_none() {
                match config.bd {
                    BodyTrackingBDConfig::BodyTracking {
                        high_accuracy,
                        prompt_calibration_on_start,
                    } => {
                        if high_accuracy {
                            self.body_source = check_ext_object(
                                "BodyTrackerBD (high accuracy)",
                                BodyTrackerBD::new(
                                    self.xr_session.clone(),
                                    xr::BodyJointSetBD::FULL_BODY_JOINTS,
                                    self.xr_system,
                                    prompt_calibration_on_start,
                                ),
                            )
                            .map(BodyTracker::BodyBD);
                        }
                        if self.body_source.is_none() {
                            self.body_source = check_ext_object(
                                "BodyTrackerBD (low accuracy)",
                                BodyTrackerBD::new(
                                    self.xr_session.clone(),
                                    xr::BodyJointSetBD::BODY_WITHOUT_ARM,
                                    self.xr_system,
                                    prompt_calibration_on_start,
                                ),
                            )
                            .map(BodyTracker::BodyBD);
                        }
                    }
                    BodyTrackingBDConfig::ObjectTracking => {
                        self.body_source = check_ext_object(
                            "MotionTrackerBD (object tracking)",
                            MotionTrackerBD::new(self.xr_session.clone(), &self.extra_extensions),
                        )
                        .map(BodyTracker::MotionBD);
                    }
                }
            }
        }
    }
}

pub fn get_reference_space(
    xr_session: &xr::Session<xr::Vulkan>,
    ty: xr::ReferenceSpaceType,
) -> xr::Result<xr::Space> {
    xr_session.create_reference_space(ty, xr::Posef::IDENTITY)
}

pub fn get_head_data(
    xr_session: &xr::Session<xr::Vulkan>,
    platform: Platform,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    time: Duration,
    last_view_params: &[ViewParams; 2],
    check_ipd: bool,
) -> Option<(DeviceMotion, Option<[ViewParams; 2]>)> {
    let xr_time = crate::to_xr_time(time);

    let (head_location, head_velocity) = view_reference_space
        .relate(stage_reference_space, xr_time)
        .ok()?;

    if !head_location
        .location_flags
        .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
    {
        return None;
    }

    let (linear_velocity, angular_velocity) = read_space_velocity(&head_velocity);
    let mut motion = DeviceMotion {
        pose: crate::from_xr_pose(head_location.pose),
        linear_velocity,
        angular_velocity,
    };

    // Some headsets use wrong frame of reference for linear and angular velocities.
    if platform.is_pico() || platform.is_vive() || platform.is_yvr() {
        let xr_probe_time = crate::to_xr_time(time + VELOCITY_PROBE_DT);

        let predicted_location = view_reference_space
            .locate(stage_reference_space, xr_probe_time)
            .ok()?;

        if !predicted_location
            .location_flags
            .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
        {
            return None;
        }

        let future_pose = crate::from_xr_pose(predicted_location.pose);
        let (lin, ang) = finite_difference_velocity(motion.pose, future_pose, VELOCITY_PROBE_DT);
        motion.linear_velocity = lin;
        motion.angular_velocity = ang;
    }

    // Only poll `xrLocateViews` for IPD changes at a throttled cadence (~10 Hz) instead of 270 Hz.
    let view_params = if check_ipd {
        let (view_flags, views) = xr_session
            .locate_views(
                xr::ViewConfigurationType::PRIMARY_STEREO,
                xr_time,
                stage_reference_space,
            )
            .ok()?;

        if !view_flags.contains(xr::ViewStateFlags::POSITION_VALID)
            || !view_flags.contains(xr::ViewStateFlags::ORIENTATION_VALID)
        {
            return None;
        }

        let last_ipd_m = last_view_params[0]
            .pose
            .position
            .distance(last_view_params[1].pose.position);
        let current_ipd_m = crate::from_xr_vec3(views[1].pose.position)
            .distance(crate::from_xr_vec3(views[0].pose.position));
        if f32::abs(current_ipd_m - last_ipd_m) > IPD_CHANGE_EPS {
            Some([
                ViewParams {
                    pose: motion.pose.inverse() * crate::from_xr_pose(views[0].pose),
                    fov: crate::from_xr_fov(views[0].fov),
                },
                ViewParams {
                    pose: motion.pose.inverse() * crate::from_xr_pose(views[1].pose),
                    fov: crate::from_xr_fov(views[1].fov),
                },
            ])
        } else {
            None
        }
    } else {
        None
    };

    Some((motion, view_params))
}

#[expect(clippy::too_many_arguments)]
pub fn get_hand_data(
    xr_session: &xr::Session<xr::Vulkan>,
    platform: Platform,
    reference_space: &xr::Space,
    time: Duration,
    hand_source: &HandInteraction,
    last_controller_pose: &mut Pose,
    last_palm_pose: &mut Pose,
    skip_skeleton_if_grip: bool,
) -> HandData {
    let xr_time = crate::to_xr_time(time);
    let xr_probe_time = crate::to_xr_time(time + VELOCITY_PROBE_DT);

    let (grip_motion, raw_grip_motion, raw_aim_motion) = if hand_source
        .grip_action
        .is_active(xr_session, xr::Path::NULL)
        .unwrap_or(false)
        && let Ok((location, velocity)) = hand_source.grip_space.relate(reference_space, xr_time)
    {
        let orientation_valid = location
            .location_flags
            .contains(xr::SpaceLocationFlags::ORIENTATION_VALID);
        let position_valid = location
            .location_flags
            .contains(xr::SpaceLocationFlags::POSITION_VALID);

        if orientation_valid {
            last_controller_pose.orientation = crate::from_xr_quat(location.pose.orientation);
        }

        if position_valid {
            last_controller_pose.position = crate::from_xr_vec3(location.pose.position);
        }

        let (mut linear_velocity, mut angular_velocity) = read_space_velocity(&velocity);

        // Some headsets use wrong frame of reference for linear and angular velocities.
        if (platform.is_pico() || platform.is_vive())
            && let Ok(future_location) = hand_source
                .grip_space
                .locate(reference_space, xr_probe_time)
            && future_location.location_flags.contains(
                xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID,
            )
        {
            let future_pose = crate::from_xr_pose(future_location.pose);
            (linear_velocity, angular_velocity) =
                finite_difference_velocity(*last_controller_pose, future_pose, VELOCITY_PROBE_DT);
        }

        let raw_grip = DeviceMotion {
            pose: *last_controller_pose,
            linear_velocity,
            angular_velocity,
        };
        let steamvr_grip = apply_pose_offset(raw_grip, hand_source.pose_offset);
        let raw_aim = aim_pose(xr_session, hand_source, reference_space, time).map(|aim| {
            let grip_to_aim = raw_grip.pose.inverse() * aim;
            apply_pose_offset(raw_grip, grip_to_aim)
        });

        (Some(steamvr_grip), Some(raw_grip), raw_aim)
    } else {
        (None, None, None)
    };

    let detached_grip_motion = if !skip_skeleton_if_grip
        && let Some((detached_grip_action, detached_space)) = &hand_source.detached_grip
        && detached_grip_action
            .is_active(xr_session, xr::Path::NULL)
            .unwrap_or(false)
        && let Ok((location, velocity)) = detached_space.relate(reference_space, xr_time)
    {
        if location
            .location_flags
            .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
        {
            last_controller_pose.orientation = crate::from_xr_quat(location.pose.orientation);
        }

        if location
            .location_flags
            .contains(xr::SpaceLocationFlags::POSITION_VALID)
        {
            last_controller_pose.position = crate::from_xr_vec3(location.pose.position);
        }

        let (mut linear_velocity, mut angular_velocity) = read_space_velocity(&velocity);
        if (platform.is_pico() || platform.is_vive())
            && let Ok(future_location) = detached_space.locate(reference_space, xr_probe_time)
            && future_location.location_flags.contains(
                xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID,
            )
        {
            let future_pose = crate::from_xr_pose(future_location.pose);
            (linear_velocity, angular_velocity) =
                finite_difference_velocity(*last_controller_pose, future_pose, VELOCITY_PROBE_DT);
        }

        Some(DeviceMotion {
            pose: *last_controller_pose,
            linear_velocity,
            angular_velocity,
        })
    } else {
        None
    };

    let skeleton_joints = if (!skip_skeleton_if_grip || grip_motion.is_none())
        && let Some(tracker) = &hand_source.skeleton_tracker
        && let Some(joint_locations) = reference_space
            .locate_hand_joints(tracker, xr_time)
            .ok()
            .flatten()
    {
        // A hand standing in for a controller needs these joints. A partial skeleton is not one.
        let tracked = [0, 1, 5, 6, 7, 10, 11, 12, 15, 16, 17, 20, 21, 22, 25]
            .iter()
            .all(|&index| {
                joint_locations.get(index).is_some_and(|joint| {
                    joint
                        .location_flags
                        .contains(xr::SpaceLocationFlags::POSITION_VALID)
                })
            });
        if !tracked {
            None
        } else {
            if joint_locations[0]
                .location_flags
                .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
            {
                last_palm_pose.orientation =
                    crate::from_xr_quat(joint_locations[0].pose.orientation);
            }
            if joint_locations[0]
                .location_flags
                .contains(xr::SpaceLocationFlags::POSITION_VALID)
            {
                last_palm_pose.position = crate::from_xr_vec3(joint_locations[0].pose.position);
            }
            let mut joints = std::array::from_fn(|i| crate::from_xr_pose(joint_locations[i].pose));
            joints[0] = *last_palm_pose;
            Some(joints)
        }
    } else {
        None
    };

    HandData {
        grip_motion,
        raw_grip_motion,
        raw_aim_motion,
        detached_grip_motion,
        skeleton_joints,
    }
}

pub fn update_buttons_into(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
    out: &mut Vec<ButtonEntry>,
) {
    out.clear();
    for (id, action) in &button_actions.binary {
        let Ok(state) = action.state(xr_session, xr::Path::NULL) else {
            continue;
        };
        if state.changed_since_last_sync {
            out.push(ButtonEntry {
                path_id: *id,
                value: ButtonValue::Binary(state.current_state),
            });
        }
    }
    for (id, action) in &button_actions.scalar {
        let Ok(state) = action.state(xr_session, xr::Path::NULL) else {
            continue;
        };
        if state.changed_since_last_sync {
            out.push(ButtonEntry {
                path_id: *id,
                value: ButtonValue::Scalar(state.current_state),
            });
        }
    }
}

const RIGHT_TRIGGER_PULL: f32 = 0.65;
const SQUEEZE_PULL: f32 = 0.65;

#[inline]
fn binary_held_idx(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
    idx: Option<usize>,
) -> Option<bool> {
    let idx = idx?;
    button_actions.binary[idx]
        .1
        .state(xr_session, xr::Path::NULL)
        .ok()
        .map(|state| state.current_state)
}

#[inline]
fn scalar_value_idx(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
    idx: Option<usize>,
) -> f32 {
    let Some(idx) = idx else {
        return 0.0;
    };
    button_actions.scalar[idx]
        .1
        .state(xr_session, xr::Path::NULL)
        .map(|state| state.current_state)
        .unwrap_or(0.0)
}

pub fn squeeze_held(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
    right: bool,
) -> bool {
    let hot = &button_actions.hot[usize::from(right)];
    if let Some(held) = binary_held_idx(xr_session, button_actions, hot.squeeze_click) {
        return held;
    }
    scalar_value_idx(xr_session, button_actions, hot.squeeze_value) >= SQUEEZE_PULL
}

pub fn thumbstick(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
    right: bool,
) -> Vec2 {
    let hot = &button_actions.hot[usize::from(right)];
    Vec2::new(
        scalar_value_idx(xr_session, button_actions, hot.thumbstick_x),
        scalar_value_idx(xr_session, button_actions, hot.thumbstick_y),
    )
}

pub fn right_trigger_pulled(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
) -> bool {
    trigger_pulled(xr_session, button_actions, true)
}

pub fn trigger_pulled(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
    right: bool,
) -> bool {
    let hot = &button_actions.hot[usize::from(right)];
    if scalar_value_idx(xr_session, button_actions, hot.trigger_value) >= RIGHT_TRIGGER_PULL {
        return true;
    }
    binary_held_idx(xr_session, button_actions, hot.trigger_click).unwrap_or(false)
}

/// True when A (right) or X (left) is clicked.
pub fn any_primary_clicked(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
) -> bool {
    [0, 1].iter().any(|&hand| {
        binary_held_idx(
            xr_session,
            button_actions,
            button_actions.hot[hand].primary_click,
        ) == Some(true)
    })
}

/// True when either controller's grip (squeeze) is pulled.
pub fn any_grip_squeezed(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
) -> bool {
    [0, 1].iter().any(|&hand| {
        let hot = &button_actions.hot[hand];
        scalar_value_idx(xr_session, button_actions, hot.squeeze_value) >= RIGHT_TRIGGER_PULL
            || binary_held_idx(xr_session, button_actions, hot.squeeze_click) == Some(true)
    })
}

/// True when B (right) or Y (left) is clicked.
pub fn any_secondary_clicked(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
) -> bool {
    [0, 1].iter().any(|&hand| {
        binary_held_idx(
            xr_session,
            button_actions,
            button_actions.hot[hand].secondary_click,
        ) == Some(true)
    })
}

/// Live analog + button inputs for animating the 3D controller model in the lobby.
pub fn lobby_controller_input(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
    right: bool,
) -> balvr_graphics::LobbyControllerInput {
    let hot = &button_actions.hot[usize::from(right)];
    let trig_val = scalar_value_idx(xr_session, button_actions, hot.trigger_value);
    let trig_clk = binary_held_idx(xr_session, button_actions, hot.trigger_click).unwrap_or(false);
    let grip_val = scalar_value_idx(xr_session, button_actions, hot.squeeze_value);
    let grip_clk = binary_held_idx(xr_session, button_actions, hot.squeeze_click).unwrap_or(false);
    balvr_graphics::LobbyControllerInput {
        trigger: if trig_clk {
            trig_val.max(1.0)
        } else {
            trig_val
        }
        .clamp(0.0, 1.0),
        grip: if grip_clk {
            grip_val.max(1.0)
        } else {
            grip_val
        }
        .clamp(0.0, 1.0),
        stick: thumbstick(xr_session, button_actions, right),
        stick_click: binary_held_idx(xr_session, button_actions, hot.thumbstick_click)
            .unwrap_or(false),
        primary: binary_held_idx(xr_session, button_actions, hot.primary_click).unwrap_or(false),
        secondary: binary_held_idx(xr_session, button_actions, hot.secondary_click)
            .unwrap_or(false),
        menu: binary_held_idx(xr_session, button_actions, hot.menu_click).unwrap_or(false),
    }
}

/// The thumb is on that hand's face buttons. The thumbstick and the thumbrest do not count:
/// resting there is the usual grip, and a lifted thumb is a left click.
pub fn thumb_on_buttons(
    xr_session: &xr::Session<xr::Vulkan>,
    button_actions: &ButtonActions,
    right: bool,
) -> bool {
    let hot = &button_actions.hot[usize::from(right)];
    hot.face_touch
        .iter()
        .any(|&idx| binary_held_idx(xr_session, button_actions, idx) == Some(true))
}

/// OpenXR aim pose. -Z is the direction the controller is pointing.
pub fn aim_pose(
    xr_session: &xr::Session<xr::Vulkan>,
    hand: &HandInteraction,
    reference_space: &xr::Space,
    time: Duration,
) -> Option<Pose> {
    if !hand
        .aim_action
        .is_active(xr_session, xr::Path::NULL)
        .unwrap_or(false)
    {
        return None;
    }
    let location = hand
        .aim_space
        .locate(reference_space, crate::to_xr_time(time))
        .ok()?;
    if !location.location_flags.contains(
        xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID,
    ) {
        return None;
    }
    Some(Pose {
        orientation: crate::from_xr_quat(location.pose.orientation),
        position: crate::from_xr_vec3(location.pose.position),
    })
}

/// Combined eye gaze in stage space. -Z is where the user is looking.
/// Pico reports that pose in stage space; other runtimes report it relative to the head.
pub fn eye_gaze_pose(
    xr_session: &xr::Session<xr::Vulkan>,
    platform: Platform,
    sources: &FaceSources,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    head: Pose,
    time: Duration,
) -> Option<Pose> {
    let (action, space) = sources.eyes_combined.as_ref()?;
    if !action
        .is_active(xr_session, xr::Path::NULL)
        .unwrap_or(false)
    {
        return None;
    }
    // On the tested PICO 4 Pro, locating gaze in view space returned an identity rotation.
    let pico = matches!(
        platform,
        Platform::PicoNeo3 | Platform::Pico4Pro | Platform::Pico4Enterprise
    );
    let location = space
        .locate(
            if pico {
                stage_reference_space
            } else {
                view_reference_space
            },
            crate::to_xr_time(time),
        )
        .ok()?;
    if !location
        .location_flags
        .contains(SpaceLocationFlags::ORIENTATION_VALID)
    {
        return None;
    }
    let orientation = crate::from_xr_quat(location.pose.orientation);
    let position = location
        .location_flags
        .contains(SpaceLocationFlags::POSITION_VALID)
        .then(|| crate::from_xr_vec3(location.pose.position));
    if pico {
        Some(Pose {
            orientation,
            position: position.unwrap_or(head.position),
        })
    } else {
        Some(
            head * Pose {
                orientation,
                position: position.unwrap_or(Vec3::ZERO),
            },
        )
    }
}

fn open_pico_face_tracker(
    session: &xr::Session<xr::Vulkan>,
    system: xr::SystemId,
    legacy_first: bool,
) -> Option<FaceExpressionsTracker> {
    let legacy = || {
        let tracker = check_ext_object("FaceTrackerPico", FaceTrackerPico::new(session.clone()))?;
        if let Err(error) = tracker.start_face_tracking() {
            warn!("Failed to start Pico face tracking: {error}");
            return None;
        }
        Some(FaceExpressionsTracker::Pico(tracker))
    };
    let bd = || {
        check_ext_object("FaceTrackerBD", FaceTrackerBD::new(session.clone(), system))
            .map(FaceExpressionsTracker::Bd)
    };

    if legacy_first {
        legacy().or_else(bd)
    } else {
        bd().or_else(legacy)
    }
}

// Return native combined and per-eye social gazes separately, both in head-local space.
// `eyes` are the head-local left and right eye positions; they place the per-eye gazes derived
// from the combined gaze and the vergence distance.
#[expect(clippy::too_many_arguments)]
pub fn get_face_data(
    xr_session: &xr::Session<xr::Vulkan>,
    platform: Platform,
    sources: &FaceSources,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    head_orientation: Quat,
    eyes: [Vec3; 2],
    time: Duration,
) -> FaceData {
    let xr_time = crate::to_xr_time(time);
    // On the tested PICO 4 Pro, locating gaze in VIEW space returned an identity rotation.
    // For the PICO models below, use STAGE space and remove the head rotation from the
    // same sampling time to recover head-local gaze.
    let pico_eye_gaze_workaround = matches!(
        platform,
        Platform::PicoNeo3 | Platform::Pico4Pro | Platform::Pico4Enterprise
    );

    let eyes_combined = if let Some((action, space)) = &sources.eyes_combined
        && action
            .is_active(xr_session, xr::Path::NULL)
            .unwrap_or(false)
        && let Ok(location) = space.locate(
            if pico_eye_gaze_workaround {
                stage_reference_space
            } else {
                view_reference_space
            },
            xr_time,
        )
        && location
            .location_flags
            .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
    {
        let orientation = crate::from_xr_quat(location.pose.orientation);

        Some(if pico_eye_gaze_workaround {
            head_orientation.inverse() * orientation
        } else {
            orientation
        })
    } else {
        None
    };

    let mut eyes_social = if let Some(tracker) = &sources.eyes_social
        && let Ok(gazes) = tracker.get_eye_gazes(view_reference_space, xr_time)
    {
        [
            gazes[0].map(|p| crate::from_xr_quat(p.orientation)),
            gazes[1].map(|p| crate::from_xr_quat(p.orientation)),
        ]
    } else {
        [None, None]
    };

    let (eye_openness, pupil_size, fixation_distance) = if let Some(tracker) =
        &sources.eye_tracker_pico
    {
        let fixation_distance = tracker
            .per_eye_rays()
            .ok()
            .flatten()
            .and_then(|[left, right]| {
                gaze::vergence_fixation_distance(
                    [left.direction, right.direction],
                    left.origin.zip(right.origin).map(|(l, r)| [l, r]),
                    eyes[0].distance(eyes[1]),
                )
            });
        (
            tracker.openness().unwrap_or_default(),
            tracker.pupil_sizes().unwrap_or_default(),
            fixation_distance,
        )
    } else {
        ([None; 2], [None; 2], None)
    };

    // Pico has no per-eye gaze in OpenXR. Its per-eye rays are in an undocumented frame, so only
    // their vergence is used, around the combined gaze that is known to be head-local.
    if eyes_social == [None, None]
        && let (Some(combined), Some(distance)) = (eyes_combined, fixation_distance)
    {
        eyes_social = gaze::fixation_orientations(combined, distance, eyes).map(Some);
    }

    let face_expressions = if let Some(tracker) = &sources.face_expressions_tracker {
        match tracker {
            FaceExpressionsTracker::Fb(tracker) => tracker
                .get_face_expression_weights(xr_time)
                .ok()
                .flatten()
                .map(FaceExpressions::Fb),
            FaceExpressionsTracker::Bd(face_tracker_bd) => face_tracker_bd
                .get_facial_simulation_data(xr_time)
                .ok()
                .flatten()
                .map(FaceExpressions::Bd),
            FaceExpressionsTracker::Pico(tracker) => tracker
                .get_face_tracking_data(xr_time)
                .ok()
                .flatten()
                .map(FaceExpressions::Pico),
            FaceExpressionsTracker::Htc { eye, lip } => {
                let eye = eye
                    .as_ref()
                    .and_then(|tracker| tracker.get_facial_expressions(xr_time).ok().flatten());
                let lip = lip
                    .as_ref()
                    .and_then(|tracker| tracker.get_facial_expressions(xr_time).ok().flatten());

                Some(FaceExpressions::Htc { eye, lip })
            }
        }
    } else {
        None
    };

    FaceData {
        eyes_combined,
        eyes_social,
        eye_openness,
        pupil_size,
        fixation_distance,
        face_expressions,
    }
}

pub fn get_body_skeleton(
    source: &BodyTracker,
    reference_space: &xr::Space,
    time: Duration,
) -> Option<BodySkeleton> {
    let xr_time = crate::to_xr_time(time);

    let check_and_convert_pose = |pose, location_flags: &xr::SpaceLocationFlags| {
        if location_flags
            .contains(SpaceLocationFlags::ORIENTATION_VALID | SpaceLocationFlags::POSITION_VALID)
        {
            Some(crate::from_xr_pose(pose))
        } else {
            None
        }
    };

    match source {
        BodyTracker::Fb {
            tracker,
            joint_count,
        } => {
            const MAX_FB_JOINTS: usize = 84;
            let count = (*joint_count).min(MAX_FB_JOINTS);
            let mut raw = [std::mem::MaybeUninit::uninit(); MAX_FB_JOINTS];
            if tracker
                .locate_body_joints_into(xr_time, reference_space, &mut raw[..count])
                .unwrap_or(false)
            {
                let joints = &raw[..count];
                let joint_pose = |i: usize| {
                    // SAFETY: `locate_body_joints_into` returned `true`, so OpenXR wrote `count` joints.
                    let joint = unsafe { joints[i].assume_init_ref() };
                    check_and_convert_pose(joint.pose, &joint.location_flags)
                };
                let upper_body = std::array::from_fn(joint_pose);
                let lower_body = (count >= 84).then(|| std::array::from_fn(|i| joint_pose(70 + i)));

                Some(BodySkeleton::Fb(Box::new(BodySkeletonFb {
                    upper_body,
                    lower_body,
                })))
            } else {
                None
            }
        }
        BodyTracker::BodyBD(tracker) => {
            let mut raw = [std::mem::MaybeUninit::uninit(); xr::sys::BODY_JOINT_COUNT_BD];
            if tracker
                .locate_body_joints_into(xr_time, reference_space, &mut raw)
                .unwrap_or(false)
            {
                let joints = std::array::from_fn(|i| {
                    // SAFETY: `locate_body_joints_into` returned `true`, so all 24 joints were written.
                    let joint = unsafe { raw[i].assume_init_ref() };
                    check_and_convert_pose(joint.pose, &joint.location_flags)
                });

                Some(BodySkeleton::Bd(Box::new(BodySkeletonBd(joints))))
            } else {
                None
            }
        }
        // Motion trackers are polled separately
        BodyTracker::MotionBD(_) => None,
    }
}

pub fn append_bd_motion_trackers(
    source: &BodyTracker,
    time: Duration,
    out: &mut Vec<(u64, DeviceMotion)>,
) {
    let xr_time = crate::to_xr_time(time);

    if let BodyTracker::MotionBD(tracker) = source {
        let mut raw = [const { std::mem::MaybeUninit::uninit() }; 3];
        let count = tracker
            .locate_motion_trackers_into(xr_time, &mut raw)
            .unwrap_or(0);
        if count == 0 {
            return;
        }
        // SAFETY: `locate_motion_trackers_into` initialized `raw[..count]`.
        let trackers = unsafe {
            std::slice::from_raw_parts_mut(
                raw.as_mut_ptr()
                    .cast::<extra_extensions::MotionTrackerLocationsBD>(),
                count,
            )
        };
        trackers.sort_by(|a, b| a.serial.cmp(&b.serial));

        let joints_ids = [
            *GENERIC_TRACKER_1_ID,
            *GENERIC_TRACKER_2_ID,
            *GENERIC_TRACKER_3_ID,
        ];

        for (i, item) in trackers.iter().enumerate() {
            out.push((
                joints_ids[i],
                DeviceMotion {
                    pose: crate::from_xr_pose(item.local_pose.pose),
                    linear_velocity: crate::from_xr_vec3(item.local_pose.linear_velocity),
                    angular_velocity: crate::from_xr_vec3(item.local_pose.angular_velocity),
                },
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finite_difference_velocity_recovers_fast_wrist_flick_and_handles_negated_quat() {
        let dt = VELOCITY_PROBE_DT;
        let dt_s = dt.as_secs_f32();
        let lin_true = Vec3::new(1.5, -2.2, 0.8);
        let ang_true = Vec3::new(25.0, -8.0, 4.0);
        let current = Pose {
            orientation: Quat::from_euler(balvr_common::glam::EulerRot::XYZ, 0.4, -0.7, 0.2),
            position: Vec3::new(0.2, 1.1, -0.4),
        };
        let mut future = Pose {
            orientation: (Quat::from_scaled_axis(ang_true * dt_s) * current.orientation)
                .normalize(),
            position: current.position + lin_true * dt_s,
        };
        // Negate the quaternion (same 3D rotation, opposite hemisphere) to test shortest-arc sign.
        future.orientation = -future.orientation;

        let (lin, ang) = finite_difference_velocity(current, future, dt);
        assert!((lin - lin_true).length() < 1e-4, "lin={lin} vs {lin_true}");
        assert!((ang - ang_true).length() < 1e-3, "ang={ang} vs {ang_true}");
    }

    #[test]
    fn apply_pose_offset_includes_pico_lever_arm_velocity() {
        let pico_offset = get_controller_offset(Platform::Pico4Enterprise, false);
        let base_rot = Quat::from_rotation_y(0.6);
        let ang = Vec3::new(20.0, 0.0, 0.0);
        let raw = DeviceMotion {
            pose: Pose {
                orientation: base_rot,
                position: Vec3::new(0.1, 1.0, -0.3),
            },
            linear_velocity: Vec3::new(0.5, -0.2, 0.1),
            angular_velocity: ang,
        };
        let shifted = apply_pose_offset(raw, pico_offset);

        // Over a tiny step `dt`, the shifted motion's linear velocity must match the true velocity
        // of the offset point rotating rigidly with the controller.
        let dt = 1e-4_f32;
        let raw_next_pose = Pose {
            orientation: Quat::from_scaled_axis(ang * dt) * raw.pose.orientation,
            position: raw.pose.position + raw.linear_velocity * dt,
        };
        let true_shifted_next_pos = (raw_next_pose * pico_offset).position;
        let true_vel = (true_shifted_next_pos - shifted.pose.position) / dt;
        assert!(
            (shifted.linear_velocity - true_vel).length() < 1e-2,
            "shifted={} vs true={}",
            shifted.linear_velocity,
            true_vel
        );
    }
}
