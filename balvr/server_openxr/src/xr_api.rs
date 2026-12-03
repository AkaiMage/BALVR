//! OpenXR ABI types used by the runtime. These match the Khronos headers on 64-bit Windows.
//! The runtime does not link the OpenXR loader.

use std::ffi::{c_char, c_void};

pub const CURRENT_API_VERSION: u64 = (1u64 << 48) | (1u64 << 32) | 42;

pub const TRUE: Bool32 = Bool32(1);
pub const FALSE: Bool32 = Bool32(0);

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Result(pub i32);

impl Result {
    pub const SUCCESS: Self = Self(0);
    pub const TIMEOUT_EXPIRED: Self = Self(1);
    pub const SESSION_LOSS_PENDING: Self = Self(3);
    pub const EVENT_UNAVAILABLE: Self = Self(4);
    pub const SPACE_BOUNDS_UNAVAILABLE: Self = Self(7);
    pub const SESSION_NOT_FOCUSED: Self = Self(8);
    pub const FRAME_DISCARDED: Self = Self(9);
    pub const ERROR_VALIDATION_FAILURE: Self = Self(-1);
    pub const ERROR_RUNTIME_FAILURE: Self = Self(-2);
    pub const ERROR_OUT_OF_MEMORY: Self = Self(-3);
    pub const ERROR_API_VERSION_UNSUPPORTED: Self = Self(-4);
    pub const ERROR_INITIALIZATION_FAILED: Self = Self(-6);
    pub const ERROR_FUNCTION_UNSUPPORTED: Self = Self(-7);
    pub const ERROR_FEATURE_UNSUPPORTED: Self = Self(-8);
    pub const ERROR_EXTENSION_NOT_PRESENT: Self = Self(-9);
    pub const ERROR_LIMIT_REACHED: Self = Self(-10);
    pub const ERROR_SIZE_INSUFFICIENT: Self = Self(-11);
    pub const ERROR_HANDLE_INVALID: Self = Self(-12);
    pub const ERROR_INSTANCE_LOST: Self = Self(-13);
    pub const ERROR_SESSION_RUNNING: Self = Self(-14);
    pub const ERROR_SESSION_NOT_RUNNING: Self = Self(-16);
    pub const ERROR_SESSION_LOST: Self = Self(-17);
    pub const ERROR_SYSTEM_INVALID: Self = Self(-18);
    pub const ERROR_PATH_INVALID: Self = Self(-19);
    pub const ERROR_PATH_COUNT_EXCEEDED: Self = Self(-20);
    pub const ERROR_PATH_FORMAT_INVALID: Self = Self(-21);
    pub const ERROR_PATH_UNSUPPORTED: Self = Self(-22);
    pub const ERROR_LAYER_INVALID: Self = Self(-23);
    pub const ERROR_LAYER_LIMIT_EXCEEDED: Self = Self(-24);
    pub const ERROR_SWAPCHAIN_RECT_INVALID: Self = Self(-25);
    pub const ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED: Self = Self(-26);
    pub const ERROR_ACTION_TYPE_MISMATCH: Self = Self(-27);
    pub const ERROR_SESSION_NOT_READY: Self = Self(-28);
    pub const ERROR_SESSION_NOT_STOPPING: Self = Self(-29);
    pub const ERROR_TIME_INVALID: Self = Self(-30);
    pub const ERROR_REFERENCE_SPACE_UNSUPPORTED: Self = Self(-31);
    pub const ERROR_FILE_ACCESS_ERROR: Self = Self(-32);
    pub const ERROR_FILE_CONTENTS_INVALID: Self = Self(-33);
    pub const ERROR_FORM_FACTOR_UNSUPPORTED: Self = Self(-34);
    pub const ERROR_FORM_FACTOR_UNAVAILABLE: Self = Self(-35);
    pub const ERROR_API_LAYER_NOT_PRESENT: Self = Self(-36);
    pub const ERROR_CALL_ORDER_INVALID: Self = Self(-37);
    pub const ERROR_GRAPHICS_DEVICE_INVALID: Self = Self(-38);
    pub const ERROR_POSE_INVALID: Self = Self(-39);
    pub const ERROR_INDEX_OUT_OF_RANGE: Self = Self(-40);
    pub const ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED: Self = Self(-41);
    pub const ERROR_ENVIRONMENT_BLEND_MODE_UNSUPPORTED: Self = Self(-42);
    pub const ERROR_NAME_DUPLICATED: Self = Self(-44);
    pub const ERROR_NAME_INVALID: Self = Self(-45);
    pub const ERROR_ACTIONSET_NOT_ATTACHED: Self = Self(-46);
    pub const ERROR_ACTIONSETS_ALREADY_ATTACHED: Self = Self(-47);
    pub const ERROR_LOCALIZED_NAME_DUPLICATED: Self = Self(-48);
    pub const ERROR_LOCALIZED_NAME_INVALID: Self = Self(-49);
    pub const ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING: Self = Self(-50);
    pub const ERROR_RUNTIME_UNAVAILABLE: Self = Self(-51);
    pub const ERROR_PERMISSION_INSUFFICIENT: Self = Self(-1000710000);
    pub const ERROR_EXTENSION_DEPENDENCY_NOT_ENABLED: Self = Self(-1000710001);
    pub const ERROR_DISPLAY_REFRESH_RATE_UNSUPPORTED_FB: Self = Self(-1000101000);
    pub const ERROR_COLOR_SPACE_UNSUPPORTED_FB: Self = Self(-1000108000);

    pub fn into_raw(self) -> i32 {
        self.0
    }

    pub fn to_xr_string(self) -> Option<&'static str> {
        Some(match self {
            Self::SUCCESS => "XR_SUCCESS",
            Self::TIMEOUT_EXPIRED => "XR_TIMEOUT_EXPIRED",
            Self::SESSION_LOSS_PENDING => "XR_SESSION_LOSS_PENDING",
            Self::EVENT_UNAVAILABLE => "XR_EVENT_UNAVAILABLE",
            Self::SPACE_BOUNDS_UNAVAILABLE => "XR_SPACE_BOUNDS_UNAVAILABLE",
            Self::SESSION_NOT_FOCUSED => "XR_SESSION_NOT_FOCUSED",
            Self::FRAME_DISCARDED => "XR_FRAME_DISCARDED",
            Self::ERROR_VALIDATION_FAILURE => "XR_ERROR_VALIDATION_FAILURE",
            Self::ERROR_RUNTIME_FAILURE => "XR_ERROR_RUNTIME_FAILURE",
            Self::ERROR_OUT_OF_MEMORY => "XR_ERROR_OUT_OF_MEMORY",
            Self::ERROR_API_VERSION_UNSUPPORTED => "XR_ERROR_API_VERSION_UNSUPPORTED",
            Self::ERROR_INITIALIZATION_FAILED => "XR_ERROR_INITIALIZATION_FAILED",
            Self::ERROR_FUNCTION_UNSUPPORTED => "XR_ERROR_FUNCTION_UNSUPPORTED",
            Self::ERROR_FEATURE_UNSUPPORTED => "XR_ERROR_FEATURE_UNSUPPORTED",
            Self::ERROR_EXTENSION_NOT_PRESENT => "XR_ERROR_EXTENSION_NOT_PRESENT",
            Self::ERROR_LIMIT_REACHED => "XR_ERROR_LIMIT_REACHED",
            Self::ERROR_SIZE_INSUFFICIENT => "XR_ERROR_SIZE_INSUFFICIENT",
            Self::ERROR_HANDLE_INVALID => "XR_ERROR_HANDLE_INVALID",
            Self::ERROR_INSTANCE_LOST => "XR_ERROR_INSTANCE_LOST",
            Self::ERROR_SESSION_RUNNING => "XR_ERROR_SESSION_RUNNING",
            Self::ERROR_SESSION_NOT_RUNNING => "XR_ERROR_SESSION_NOT_RUNNING",
            Self::ERROR_SESSION_LOST => "XR_ERROR_SESSION_LOST",
            Self::ERROR_SYSTEM_INVALID => "XR_ERROR_SYSTEM_INVALID",
            Self::ERROR_PATH_INVALID => "XR_ERROR_PATH_INVALID",
            Self::ERROR_PATH_COUNT_EXCEEDED => "XR_ERROR_PATH_COUNT_EXCEEDED",
            Self::ERROR_PATH_FORMAT_INVALID => "XR_ERROR_PATH_FORMAT_INVALID",
            Self::ERROR_PATH_UNSUPPORTED => "XR_ERROR_PATH_UNSUPPORTED",
            Self::ERROR_LAYER_INVALID => "XR_ERROR_LAYER_INVALID",
            Self::ERROR_LAYER_LIMIT_EXCEEDED => "XR_ERROR_LAYER_LIMIT_EXCEEDED",
            Self::ERROR_SWAPCHAIN_RECT_INVALID => "XR_ERROR_SWAPCHAIN_RECT_INVALID",
            Self::ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED => "XR_ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED",
            Self::ERROR_ACTION_TYPE_MISMATCH => "XR_ERROR_ACTION_TYPE_MISMATCH",
            Self::ERROR_SESSION_NOT_READY => "XR_ERROR_SESSION_NOT_READY",
            Self::ERROR_SESSION_NOT_STOPPING => "XR_ERROR_SESSION_NOT_STOPPING",
            Self::ERROR_TIME_INVALID => "XR_ERROR_TIME_INVALID",
            Self::ERROR_REFERENCE_SPACE_UNSUPPORTED => "XR_ERROR_REFERENCE_SPACE_UNSUPPORTED",
            Self::ERROR_FILE_ACCESS_ERROR => "XR_ERROR_FILE_ACCESS_ERROR",
            Self::ERROR_FILE_CONTENTS_INVALID => "XR_ERROR_FILE_CONTENTS_INVALID",
            Self::ERROR_FORM_FACTOR_UNSUPPORTED => "XR_ERROR_FORM_FACTOR_UNSUPPORTED",
            Self::ERROR_FORM_FACTOR_UNAVAILABLE => "XR_ERROR_FORM_FACTOR_UNAVAILABLE",
            Self::ERROR_API_LAYER_NOT_PRESENT => "XR_ERROR_API_LAYER_NOT_PRESENT",
            Self::ERROR_CALL_ORDER_INVALID => "XR_ERROR_CALL_ORDER_INVALID",
            Self::ERROR_GRAPHICS_DEVICE_INVALID => "XR_ERROR_GRAPHICS_DEVICE_INVALID",
            Self::ERROR_POSE_INVALID => "XR_ERROR_POSE_INVALID",
            Self::ERROR_INDEX_OUT_OF_RANGE => "XR_ERROR_INDEX_OUT_OF_RANGE",
            Self::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED => {
                "XR_ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED"
            }
            Self::ERROR_ENVIRONMENT_BLEND_MODE_UNSUPPORTED => {
                "XR_ERROR_ENVIRONMENT_BLEND_MODE_UNSUPPORTED"
            }
            Self::ERROR_NAME_DUPLICATED => "XR_ERROR_NAME_DUPLICATED",
            Self::ERROR_NAME_INVALID => "XR_ERROR_NAME_INVALID",
            Self::ERROR_ACTIONSET_NOT_ATTACHED => "XR_ERROR_ACTIONSET_NOT_ATTACHED",
            Self::ERROR_ACTIONSETS_ALREADY_ATTACHED => "XR_ERROR_ACTIONSETS_ALREADY_ATTACHED",
            Self::ERROR_LOCALIZED_NAME_DUPLICATED => "XR_ERROR_LOCALIZED_NAME_DUPLICATED",
            Self::ERROR_LOCALIZED_NAME_INVALID => "XR_ERROR_LOCALIZED_NAME_INVALID",
            Self::ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING => {
                "XR_ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING"
            }
            Self::ERROR_RUNTIME_UNAVAILABLE => "XR_ERROR_RUNTIME_UNAVAILABLE",
            Self::ERROR_PERMISSION_INSUFFICIENT => "XR_ERROR_PERMISSION_INSUFFICIENT",
            Self::ERROR_EXTENSION_DEPENDENCY_NOT_ENABLED => {
                "XR_ERROR_EXTENSION_DEPENDENCY_NOT_ENABLED"
            }
            Self::ERROR_DISPLAY_REFRESH_RATE_UNSUPPORTED_FB => {
                "XR_ERROR_DISPLAY_REFRESH_RATE_UNSUPPORTED_FB"
            }
            Self::ERROR_COLOR_SPACE_UNSUPPORTED_FB => "XR_ERROR_COLOR_SPACE_UNSUPPORTED_FB",
            _ => return None,
        })
    }
}

macro_rules! handle {
    ($name:ident) => {
        #[repr(transparent)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $name(pub u64);
        impl $name {
            pub const NULL: Self = Self(0);
            pub fn from_raw(value: u64) -> Self {
                Self(value)
            }
            pub fn into_raw(self) -> u64 {
                self.0
            }
        }
    };
}

handle!(Instance);
handle!(Session);
handle!(Space);
handle!(Swapchain);
handle!(Action);
handle!(ActionSet);
handle!(Path);
handle!(SystemId);
handle!(HandTrackerEXT);
handle!(DebugUtilsMessengerEXT);
handle!(FaceTracker2FB);
handle!(FacialTrackerHTC);
handle!(EyeTrackerFB);
handle!(BodyTrackerFB);

#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct Version(pub u64);
impl Version {
    pub fn from_raw(value: u64) -> Self {
        Self(value)
    }
    pub fn into_raw(self) -> u64 {
        self.0
    }
    pub fn major(self) -> u16 {
        (self.0 >> 48) as u16
    }
}

#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct Time(pub i64);
impl Time {
    pub fn from_nanos(value: i64) -> Self {
        Self(value)
    }
    pub fn as_nanos(self) -> i64 {
        self.0
    }
}

#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct Duration(pub i64);
impl Duration {
    pub const INFINITE: Self = Self(0x7fff_ffff_ffff_ffff);
    pub fn from_nanos(value: i64) -> Self {
        Self(value)
    }
    pub fn as_nanos(self) -> i64 {
        self.0
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Bool32(pub u32);

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct StructureType(pub i32);
impl StructureType {
    pub const API_LAYER_PROPERTIES: Self = Self(1);
    pub const EXTENSION_PROPERTIES: Self = Self(2);
    pub const INSTANCE_CREATE_INFO: Self = Self(3);
    pub const SYSTEM_GET_INFO: Self = Self(4);
    pub const SYSTEM_PROPERTIES: Self = Self(5);
    pub const VIEW_LOCATE_INFO: Self = Self(6);
    pub const VIEW: Self = Self(7);
    pub const SESSION_CREATE_INFO: Self = Self(8);
    pub const SWAPCHAIN_CREATE_INFO: Self = Self(9);
    pub const SESSION_BEGIN_INFO: Self = Self(10);
    pub const VIEW_STATE: Self = Self(11);
    pub const FRAME_END_INFO: Self = Self(12);
    pub const HAPTIC_VIBRATION: Self = Self(13);
    pub const EVENT_DATA_BUFFER: Self = Self(16);
    pub const EVENT_DATA_INSTANCE_LOSS_PENDING: Self = Self(17);
    pub const EVENT_DATA_SESSION_STATE_CHANGED: Self = Self(18);
    pub const ACTION_STATE_BOOLEAN: Self = Self(23);
    pub const ACTION_STATE_FLOAT: Self = Self(24);
    pub const ACTION_STATE_VECTOR2F: Self = Self(25);
    pub const ACTION_STATE_POSE: Self = Self(27);
    pub const ACTION_SET_CREATE_INFO: Self = Self(28);
    pub const ACTION_CREATE_INFO: Self = Self(29);
    pub const INSTANCE_PROPERTIES: Self = Self(32);
    pub const FRAME_WAIT_INFO: Self = Self(33);
    pub const COMPOSITION_LAYER_PROJECTION: Self = Self(35);
    pub const COMPOSITION_LAYER_QUAD: Self = Self(36);
    pub const REFERENCE_SPACE_CREATE_INFO: Self = Self(37);
    pub const ACTION_SPACE_CREATE_INFO: Self = Self(38);
    pub const EVENT_DATA_REFERENCE_SPACE_CHANGE_PENDING: Self = Self(40);
    pub const VIEW_CONFIGURATION_VIEW: Self = Self(41);
    pub const SPACE_LOCATION: Self = Self(42);
    pub const SPACE_VELOCITY: Self = Self(43);
    pub const FRAME_STATE: Self = Self(44);
    pub const VIEW_CONFIGURATION_PROPERTIES: Self = Self(45);
    pub const FRAME_BEGIN_INFO: Self = Self(46);
    pub const COMPOSITION_LAYER_PROJECTION_VIEW: Self = Self(48);
    pub const EVENT_DATA_EVENTS_LOST: Self = Self(49);
    pub const INTERACTION_PROFILE_SUGGESTED_BINDING: Self = Self(51);
    pub const EVENT_DATA_INTERACTION_PROFILE_CHANGED: Self = Self(52);
    pub const INTERACTION_PROFILE_STATE: Self = Self(53);
    pub const SWAPCHAIN_IMAGE_ACQUIRE_INFO: Self = Self(55);
    pub const SWAPCHAIN_IMAGE_WAIT_INFO: Self = Self(56);
    pub const SWAPCHAIN_IMAGE_RELEASE_INFO: Self = Self(57);
    pub const ACTION_STATE_GET_INFO: Self = Self(58);
    pub const HAPTIC_ACTION_INFO: Self = Self(59);
    pub const SESSION_ACTION_SETS_ATTACH_INFO: Self = Self(60);
    pub const ACTIONS_SYNC_INFO: Self = Self(61);
    pub const BOUND_SOURCES_FOR_ACTION_ENUMERATE_INFO: Self = Self(62);
    pub const INPUT_SOURCE_LOCALIZED_NAME_GET_INFO: Self = Self(63);
    // OpenXR 1.1 / KHR_locate_spaces
    pub const SPACES_LOCATE_INFO: Self = Self(1000471000);
    pub const SPACE_LOCATIONS: Self = Self(1000471001);
    pub const SPACE_VELOCITIES: Self = Self(1000471002);
    // Composition layer extensions
    pub const COMPOSITION_LAYER_CUBE_KHR: Self = Self(1000006000);
    pub const COMPOSITION_LAYER_DEPTH_INFO_KHR: Self = Self(1000010000);
    pub const COMPOSITION_LAYER_CYLINDER_KHR: Self = Self(1000017000);
    pub const COMPOSITION_LAYER_EQUIRECT_KHR: Self = Self(1000018000);
    pub const COMPOSITION_LAYER_COLOR_SCALE_BIAS_KHR: Self = Self(1000034000);
    pub const COMPOSITION_LAYER_IMAGE_LAYOUT_FB: Self = Self(1000040000);
    pub const COMPOSITION_LAYER_ALPHA_BLEND_FB: Self = Self(1000041001);
    pub const COMPOSITION_LAYER_EQUIRECT2_KHR: Self = Self(1000091000);
    // Debug utils
    pub const DEBUG_UTILS_OBJECT_NAME_INFO_EXT: Self = Self(1000019000);
    pub const DEBUG_UTILS_MESSENGER_CALLBACK_DATA_EXT: Self = Self(1000019001);
    pub const DEBUG_UTILS_MESSENGER_CREATE_INFO_EXT: Self = Self(1000019002);
    pub const DEBUG_UTILS_LABEL_EXT: Self = Self(1000019003);
    // Graphics APIs
    pub const GRAPHICS_BINDING_OPENGL_WIN32_KHR: Self = Self(1000023000);
    pub const SWAPCHAIN_IMAGE_OPENGL_KHR: Self = Self(1000023004);
    pub const GRAPHICS_REQUIREMENTS_OPENGL_KHR: Self = Self(1000023005);
    pub const GRAPHICS_BINDING_VULKAN_KHR: Self = Self(1000025000);
    pub const SWAPCHAIN_IMAGE_VULKAN_KHR: Self = Self(1000025001);
    pub const GRAPHICS_REQUIREMENTS_VULKAN_KHR: Self = Self(1000025002);
    pub const VULKAN_INSTANCE_CREATE_INFO_KHR: Self = Self(1000090000);
    pub const VULKAN_DEVICE_CREATE_INFO_KHR: Self = Self(1000090001);
    pub const VULKAN_GRAPHICS_DEVICE_GET_INFO_KHR: Self = Self(1000090003);
    pub const GRAPHICS_BINDING_D3D11_KHR: Self = Self(1000027000);
    pub const SWAPCHAIN_IMAGE_D3D11_KHR: Self = Self(1000027001);
    pub const GRAPHICS_REQUIREMENTS_D3D11_KHR: Self = Self(1000027002);
    pub const GRAPHICS_BINDING_D3D12_KHR: Self = Self(1000028000);
    pub const SWAPCHAIN_IMAGE_D3D12_KHR: Self = Self(1000028001);
    pub const GRAPHICS_REQUIREMENTS_D3D12_KHR: Self = Self(1000028002);
    // Eye gaze & visibility mask
    pub const SYSTEM_EYE_GAZE_INTERACTION_PROPERTIES_EXT: Self = Self(1000030000);
    pub const EYE_GAZE_SAMPLE_TIME_EXT: Self = Self(1000030001);
    pub const VISIBILITY_MASK_KHR: Self = Self(1000031000);
    pub const EVENT_DATA_VISIBILITY_MASK_CHANGED_KHR: Self = Self(1000031001);
    // Hand tracking
    pub const SYSTEM_HAND_TRACKING_PROPERTIES_EXT: Self = Self(1000051000);
    pub const HAND_TRACKER_CREATE_INFO_EXT: Self = Self(1000051001);
    pub const HAND_JOINTS_LOCATE_INFO_EXT: Self = Self(1000051002);
    pub const HAND_JOINT_LOCATIONS_EXT: Self = Self(1000051003);
    pub const HAND_JOINT_VELOCITIES_EXT: Self = Self(1000051004);
    pub const HAND_JOINTS_MOTION_RANGE_INFO_EXT: Self = Self(1000080000);
    pub const HAND_TRACKING_AIM_STATE_FB: Self = Self(1000111001);
    pub const HAND_TRACKING_DATA_SOURCE_INFO_EXT: Self = Self(1000428000);
    pub const HAND_TRACKING_DATA_SOURCE_STATE_EXT: Self = Self(1000428001);
    // Body tracking
    pub const BODY_TRACKER_CREATE_INFO_FB: Self = Self(1000076001);
    pub const BODY_JOINTS_LOCATE_INFO_FB: Self = Self(1000076002);
    pub const SYSTEM_BODY_TRACKING_PROPERTIES_FB: Self = Self(1000076004);
    pub const BODY_JOINT_LOCATIONS_FB: Self = Self(1000076005);
    pub const BODY_SKELETON_FB: Self = Self(1000076006);
    // Input binding modifications & priorities
    pub const INTERACTION_PROFILE_DPAD_BINDING_EXT: Self = Self(1000078000);
    pub const INTERACTION_PROFILE_ANALOG_THRESHOLD_VALVE: Self = Self(1000079000);
    pub const BINDING_MODIFICATIONS_KHR: Self = Self(1000120000);
    pub const ACTIVE_ACTION_SET_PRIORITIES_EXT: Self = Self(1000373000);
    // Display refresh rate & color space
    pub const EVENT_DATA_DISPLAY_REFRESH_RATE_CHANGED_FB: Self = Self(1000101000);
    pub const SYSTEM_COLOR_SPACE_PROPERTIES_FB: Self = Self(1000108000);
    // Vive tracker
    pub const VIVE_TRACKER_PATHS_HTCX: Self = Self(1000103000);
    pub const EVENT_DATA_VIVE_TRACKER_CONNECTED_HTCX: Self = Self(1000103001);
    // Facial / Face / Social eye tracking
    pub const SYSTEM_FACIAL_TRACKING_PROPERTIES_HTC: Self = Self(1000104000);
    pub const FACIAL_TRACKER_CREATE_INFO_HTC: Self = Self(1000104001);
    pub const FACIAL_EXPRESSIONS_HTC: Self = Self(1000104002);
    pub const EYE_TRACKER_CREATE_INFO_FB: Self = Self(1000202001);
    pub const EYE_GAZES_INFO_FB: Self = Self(1000202002);
    pub const EYE_GAZES_FB: Self = Self(1000202003);
    pub const SYSTEM_EYE_TRACKING_PROPERTIES_FB: Self = Self(1000202004);
    pub const SYSTEM_FACE_TRACKING_PROPERTIES2_FB: Self = Self(1000287013);
    pub const FACE_TRACKER_CREATE_INFO2_FB: Self = Self(1000287014);
    pub const FACE_EXPRESSION_INFO2_FB: Self = Self(1000287015);
    pub const FACE_EXPRESSION_WEIGHTS2_FB: Self = Self(1000287016);
    // User presence & simultaneous hands/controllers
    pub const EVENT_DATA_USER_PRESENCE_CHANGED_EXT: Self = Self(1000470000);
    pub const SYSTEM_USER_PRESENCE_PROPERTIES_EXT: Self = Self(1000470001);
    pub const SYSTEM_SIMULTANEOUS_HANDS_AND_CONTROLLERS_PROPERTIES_META: Self = Self(1000532001);
    pub const SIMULTANEOUS_HANDS_AND_CONTROLLERS_TRACKING_RESUME_INFO_META: Self = Self(1000532002);
    pub const SIMULTANEOUS_HANDS_AND_CONTROLLERS_TRACKING_PAUSE_INFO_META: Self = Self(1000532003);

    pub fn to_xr_string(self) -> Option<&'static str> {
        Some(match self {
            Self::API_LAYER_PROPERTIES => "XR_TYPE_API_LAYER_PROPERTIES",
            Self::EXTENSION_PROPERTIES => "XR_TYPE_EXTENSION_PROPERTIES",
            Self::INSTANCE_CREATE_INFO => "XR_TYPE_INSTANCE_CREATE_INFO",
            Self::SYSTEM_GET_INFO => "XR_TYPE_SYSTEM_GET_INFO",
            Self::SYSTEM_PROPERTIES => "XR_TYPE_SYSTEM_PROPERTIES",
            Self::VIEW_LOCATE_INFO => "XR_TYPE_VIEW_LOCATE_INFO",
            Self::VIEW => "XR_TYPE_VIEW",
            Self::SESSION_CREATE_INFO => "XR_TYPE_SESSION_CREATE_INFO",
            Self::SWAPCHAIN_CREATE_INFO => "XR_TYPE_SWAPCHAIN_CREATE_INFO",
            Self::SESSION_BEGIN_INFO => "XR_TYPE_SESSION_BEGIN_INFO",
            Self::VIEW_STATE => "XR_TYPE_VIEW_STATE",
            Self::FRAME_END_INFO => "XR_TYPE_FRAME_END_INFO",
            Self::HAPTIC_VIBRATION => "XR_TYPE_HAPTIC_VIBRATION",
            Self::EVENT_DATA_BUFFER => "XR_TYPE_EVENT_DATA_BUFFER",
            Self::EVENT_DATA_INSTANCE_LOSS_PENDING => "XR_TYPE_EVENT_DATA_INSTANCE_LOSS_PENDING",
            Self::EVENT_DATA_SESSION_STATE_CHANGED => "XR_TYPE_EVENT_DATA_SESSION_STATE_CHANGED",
            Self::ACTION_STATE_BOOLEAN => "XR_TYPE_ACTION_STATE_BOOLEAN",
            Self::ACTION_STATE_FLOAT => "XR_TYPE_ACTION_STATE_FLOAT",
            Self::ACTION_STATE_VECTOR2F => "XR_TYPE_ACTION_STATE_VECTOR2F",
            Self::ACTION_STATE_POSE => "XR_TYPE_ACTION_STATE_POSE",
            Self::ACTION_SET_CREATE_INFO => "XR_TYPE_ACTION_SET_CREATE_INFO",
            Self::ACTION_CREATE_INFO => "XR_TYPE_ACTION_CREATE_INFO",
            Self::INSTANCE_PROPERTIES => "XR_TYPE_INSTANCE_PROPERTIES",
            Self::FRAME_WAIT_INFO => "XR_TYPE_FRAME_WAIT_INFO",
            Self::COMPOSITION_LAYER_PROJECTION => "XR_TYPE_COMPOSITION_LAYER_PROJECTION",
            Self::COMPOSITION_LAYER_QUAD => "XR_TYPE_COMPOSITION_LAYER_QUAD",
            Self::REFERENCE_SPACE_CREATE_INFO => "XR_TYPE_REFERENCE_SPACE_CREATE_INFO",
            Self::ACTION_SPACE_CREATE_INFO => "XR_TYPE_ACTION_SPACE_CREATE_INFO",
            Self::EVENT_DATA_REFERENCE_SPACE_CHANGE_PENDING => {
                "XR_TYPE_EVENT_DATA_REFERENCE_SPACE_CHANGE_PENDING"
            }
            Self::VIEW_CONFIGURATION_VIEW => "XR_TYPE_VIEW_CONFIGURATION_VIEW",
            Self::SPACE_LOCATION => "XR_TYPE_SPACE_LOCATION",
            Self::SPACE_VELOCITY => "XR_TYPE_SPACE_VELOCITY",
            Self::FRAME_STATE => "XR_TYPE_FRAME_STATE",
            Self::VIEW_CONFIGURATION_PROPERTIES => "XR_TYPE_VIEW_CONFIGURATION_PROPERTIES",
            Self::FRAME_BEGIN_INFO => "XR_TYPE_FRAME_BEGIN_INFO",
            Self::COMPOSITION_LAYER_PROJECTION_VIEW => "XR_TYPE_COMPOSITION_LAYER_PROJECTION_VIEW",
            Self::EVENT_DATA_EVENTS_LOST => "XR_TYPE_EVENT_DATA_EVENTS_LOST",
            Self::INTERACTION_PROFILE_SUGGESTED_BINDING => {
                "XR_TYPE_INTERACTION_PROFILE_SUGGESTED_BINDING"
            }
            Self::EVENT_DATA_INTERACTION_PROFILE_CHANGED => {
                "XR_TYPE_EVENT_DATA_INTERACTION_PROFILE_CHANGED"
            }
            Self::INTERACTION_PROFILE_STATE => "XR_TYPE_INTERACTION_PROFILE_STATE",
            Self::SWAPCHAIN_IMAGE_ACQUIRE_INFO => "XR_TYPE_SWAPCHAIN_IMAGE_ACQUIRE_INFO",
            Self::SWAPCHAIN_IMAGE_WAIT_INFO => "XR_TYPE_SWAPCHAIN_IMAGE_WAIT_INFO",
            Self::SWAPCHAIN_IMAGE_RELEASE_INFO => "XR_TYPE_SWAPCHAIN_IMAGE_RELEASE_INFO",
            Self::ACTION_STATE_GET_INFO => "XR_TYPE_ACTION_STATE_GET_INFO",
            Self::HAPTIC_ACTION_INFO => "XR_TYPE_HAPTIC_ACTION_INFO",
            Self::SESSION_ACTION_SETS_ATTACH_INFO => "XR_TYPE_SESSION_ACTION_SETS_ATTACH_INFO",
            Self::ACTIONS_SYNC_INFO => "XR_TYPE_ACTIONS_SYNC_INFO",
            Self::BOUND_SOURCES_FOR_ACTION_ENUMERATE_INFO => {
                "XR_TYPE_BOUND_SOURCES_FOR_ACTION_ENUMERATE_INFO"
            }
            Self::INPUT_SOURCE_LOCALIZED_NAME_GET_INFO => {
                "XR_TYPE_INPUT_SOURCE_LOCALIZED_NAME_GET_INFO"
            }
            Self::SPACES_LOCATE_INFO => "XR_TYPE_SPACES_LOCATE_INFO",
            Self::SPACE_LOCATIONS => "XR_TYPE_SPACE_LOCATIONS",
            Self::SPACE_VELOCITIES => "XR_TYPE_SPACE_VELOCITIES",
            Self::COMPOSITION_LAYER_CUBE_KHR => "XR_TYPE_COMPOSITION_LAYER_CUBE_KHR",
            Self::COMPOSITION_LAYER_DEPTH_INFO_KHR => "XR_TYPE_COMPOSITION_LAYER_DEPTH_INFO_KHR",
            Self::COMPOSITION_LAYER_CYLINDER_KHR => "XR_TYPE_COMPOSITION_LAYER_CYLINDER_KHR",
            Self::COMPOSITION_LAYER_EQUIRECT_KHR => "XR_TYPE_COMPOSITION_LAYER_EQUIRECT_KHR",
            Self::COMPOSITION_LAYER_EQUIRECT2_KHR => "XR_TYPE_COMPOSITION_LAYER_EQUIRECT2_KHR",
            Self::COMPOSITION_LAYER_COLOR_SCALE_BIAS_KHR => {
                "XR_TYPE_COMPOSITION_LAYER_COLOR_SCALE_BIAS_KHR"
            }
            Self::COMPOSITION_LAYER_IMAGE_LAYOUT_FB => "XR_TYPE_COMPOSITION_LAYER_IMAGE_LAYOUT_FB",
            Self::COMPOSITION_LAYER_ALPHA_BLEND_FB => "XR_TYPE_COMPOSITION_LAYER_ALPHA_BLEND_FB",
            Self::DEBUG_UTILS_OBJECT_NAME_INFO_EXT => "XR_TYPE_DEBUG_UTILS_OBJECT_NAME_INFO_EXT",
            Self::DEBUG_UTILS_MESSENGER_CALLBACK_DATA_EXT => {
                "XR_TYPE_DEBUG_UTILS_MESSENGER_CALLBACK_DATA_EXT"
            }
            Self::DEBUG_UTILS_MESSENGER_CREATE_INFO_EXT => {
                "XR_TYPE_DEBUG_UTILS_MESSENGER_CREATE_INFO_EXT"
            }
            Self::DEBUG_UTILS_LABEL_EXT => "XR_TYPE_DEBUG_UTILS_LABEL_EXT",
            Self::GRAPHICS_BINDING_OPENGL_WIN32_KHR => "XR_TYPE_GRAPHICS_BINDING_OPENGL_WIN32_KHR",
            Self::SWAPCHAIN_IMAGE_OPENGL_KHR => "XR_TYPE_SWAPCHAIN_IMAGE_OPENGL_KHR",
            Self::GRAPHICS_REQUIREMENTS_OPENGL_KHR => "XR_TYPE_GRAPHICS_REQUIREMENTS_OPENGL_KHR",
            Self::GRAPHICS_BINDING_VULKAN_KHR => "XR_TYPE_GRAPHICS_BINDING_VULKAN_KHR",
            Self::SWAPCHAIN_IMAGE_VULKAN_KHR => "XR_TYPE_SWAPCHAIN_IMAGE_VULKAN_KHR",
            Self::GRAPHICS_REQUIREMENTS_VULKAN_KHR => "XR_TYPE_GRAPHICS_REQUIREMENTS_VULKAN_KHR",
            Self::VULKAN_INSTANCE_CREATE_INFO_KHR => "XR_TYPE_VULKAN_INSTANCE_CREATE_INFO_KHR",
            Self::VULKAN_DEVICE_CREATE_INFO_KHR => "XR_TYPE_VULKAN_DEVICE_CREATE_INFO_KHR",
            Self::VULKAN_GRAPHICS_DEVICE_GET_INFO_KHR => {
                "XR_TYPE_VULKAN_GRAPHICS_DEVICE_GET_INFO_KHR"
            }
            Self::GRAPHICS_BINDING_D3D11_KHR => "XR_TYPE_GRAPHICS_BINDING_D3D11_KHR",
            Self::SWAPCHAIN_IMAGE_D3D11_KHR => "XR_TYPE_SWAPCHAIN_IMAGE_D3D11_KHR",
            Self::GRAPHICS_REQUIREMENTS_D3D11_KHR => "XR_TYPE_GRAPHICS_REQUIREMENTS_D3D11_KHR",
            Self::GRAPHICS_BINDING_D3D12_KHR => "XR_TYPE_GRAPHICS_BINDING_D3D12_KHR",
            Self::SWAPCHAIN_IMAGE_D3D12_KHR => "XR_TYPE_SWAPCHAIN_IMAGE_D3D12_KHR",
            Self::GRAPHICS_REQUIREMENTS_D3D12_KHR => "XR_TYPE_GRAPHICS_REQUIREMENTS_D3D12_KHR",
            Self::SYSTEM_EYE_GAZE_INTERACTION_PROPERTIES_EXT => {
                "XR_TYPE_SYSTEM_EYE_GAZE_INTERACTION_PROPERTIES_EXT"
            }
            Self::EYE_GAZE_SAMPLE_TIME_EXT => "XR_TYPE_EYE_GAZE_SAMPLE_TIME_EXT",
            Self::VISIBILITY_MASK_KHR => "XR_TYPE_VISIBILITY_MASK_KHR",
            Self::EVENT_DATA_VISIBILITY_MASK_CHANGED_KHR => {
                "XR_TYPE_EVENT_DATA_VISIBILITY_MASK_CHANGED_KHR"
            }
            Self::SYSTEM_HAND_TRACKING_PROPERTIES_EXT => {
                "XR_TYPE_SYSTEM_HAND_TRACKING_PROPERTIES_EXT"
            }
            Self::HAND_TRACKER_CREATE_INFO_EXT => "XR_TYPE_HAND_TRACKER_CREATE_INFO_EXT",
            Self::HAND_JOINTS_LOCATE_INFO_EXT => "XR_TYPE_HAND_JOINTS_LOCATE_INFO_EXT",
            Self::HAND_JOINT_LOCATIONS_EXT => "XR_TYPE_HAND_JOINT_LOCATIONS_EXT",
            Self::HAND_JOINT_VELOCITIES_EXT => "XR_TYPE_HAND_JOINT_VELOCITIES_EXT",
            Self::HAND_JOINTS_MOTION_RANGE_INFO_EXT => "XR_TYPE_HAND_JOINTS_MOTION_RANGE_INFO_EXT",
            Self::HAND_TRACKING_AIM_STATE_FB => "XR_TYPE_HAND_TRACKING_AIM_STATE_FB",
            Self::HAND_TRACKING_DATA_SOURCE_INFO_EXT => {
                "XR_TYPE_HAND_TRACKING_DATA_SOURCE_INFO_EXT"
            }
            Self::HAND_TRACKING_DATA_SOURCE_STATE_EXT => {
                "XR_TYPE_HAND_TRACKING_DATA_SOURCE_STATE_EXT"
            }
            Self::BODY_TRACKER_CREATE_INFO_FB => "XR_TYPE_BODY_TRACKER_CREATE_INFO_FB",
            Self::BODY_JOINTS_LOCATE_INFO_FB => "XR_TYPE_BODY_JOINTS_LOCATE_INFO_FB",
            Self::SYSTEM_BODY_TRACKING_PROPERTIES_FB => {
                "XR_TYPE_SYSTEM_BODY_TRACKING_PROPERTIES_FB"
            }
            Self::BODY_JOINT_LOCATIONS_FB => "XR_TYPE_BODY_JOINT_LOCATIONS_FB",
            Self::BODY_SKELETON_FB => "XR_TYPE_BODY_SKELETON_FB",
            Self::INTERACTION_PROFILE_DPAD_BINDING_EXT => {
                "XR_TYPE_INTERACTION_PROFILE_DPAD_BINDING_EXT"
            }
            Self::INTERACTION_PROFILE_ANALOG_THRESHOLD_VALVE => {
                "XR_TYPE_INTERACTION_PROFILE_ANALOG_THRESHOLD_VALVE"
            }
            Self::BINDING_MODIFICATIONS_KHR => "XR_TYPE_BINDING_MODIFICATIONS_KHR",
            Self::ACTIVE_ACTION_SET_PRIORITIES_EXT => "XR_TYPE_ACTIVE_ACTION_SET_PRIORITIES_EXT",
            Self::EVENT_DATA_DISPLAY_REFRESH_RATE_CHANGED_FB => {
                "XR_TYPE_EVENT_DATA_DISPLAY_REFRESH_RATE_CHANGED_FB"
            }
            Self::SYSTEM_COLOR_SPACE_PROPERTIES_FB => "XR_TYPE_SYSTEM_COLOR_SPACE_PROPERTIES_FB",
            Self::VIVE_TRACKER_PATHS_HTCX => "XR_TYPE_VIVE_TRACKER_PATHS_HTCX",
            Self::EVENT_DATA_VIVE_TRACKER_CONNECTED_HTCX => {
                "XR_TYPE_EVENT_DATA_VIVE_TRACKER_CONNECTED_HTCX"
            }
            Self::SYSTEM_FACIAL_TRACKING_PROPERTIES_HTC => {
                "XR_TYPE_SYSTEM_FACIAL_TRACKING_PROPERTIES_HTC"
            }
            Self::FACIAL_TRACKER_CREATE_INFO_HTC => "XR_TYPE_FACIAL_TRACKER_CREATE_INFO_HTC",
            Self::FACIAL_EXPRESSIONS_HTC => "XR_TYPE_FACIAL_EXPRESSIONS_HTC",
            Self::EYE_TRACKER_CREATE_INFO_FB => "XR_TYPE_EYE_TRACKER_CREATE_INFO_FB",
            Self::EYE_GAZES_INFO_FB => "XR_TYPE_EYE_GAZES_INFO_FB",
            Self::EYE_GAZES_FB => "XR_TYPE_EYE_GAZES_FB",
            Self::SYSTEM_EYE_TRACKING_PROPERTIES_FB => "XR_TYPE_SYSTEM_EYE_TRACKING_PROPERTIES_FB",
            Self::SYSTEM_FACE_TRACKING_PROPERTIES2_FB => {
                "XR_TYPE_SYSTEM_FACE_TRACKING_PROPERTIES2_FB"
            }
            Self::FACE_TRACKER_CREATE_INFO2_FB => "XR_TYPE_FACE_TRACKER_CREATE_INFO2_FB",
            Self::FACE_EXPRESSION_INFO2_FB => "XR_TYPE_FACE_EXPRESSION_INFO2_FB",
            Self::FACE_EXPRESSION_WEIGHTS2_FB => "XR_TYPE_FACE_EXPRESSION_WEIGHTS2_FB",
            Self::EVENT_DATA_USER_PRESENCE_CHANGED_EXT => {
                "XR_TYPE_EVENT_DATA_USER_PRESENCE_CHANGED_EXT"
            }
            Self::SYSTEM_USER_PRESENCE_PROPERTIES_EXT => {
                "XR_TYPE_SYSTEM_USER_PRESENCE_PROPERTIES_EXT"
            }
            Self::SYSTEM_SIMULTANEOUS_HANDS_AND_CONTROLLERS_PROPERTIES_META => {
                "XR_TYPE_SYSTEM_SIMULTANEOUS_HANDS_AND_CONTROLLERS_PROPERTIES_META"
            }
            Self::SIMULTANEOUS_HANDS_AND_CONTROLLERS_TRACKING_RESUME_INFO_META => {
                "XR_TYPE_SIMULTANEOUS_HANDS_AND_CONTROLLERS_TRACKING_RESUME_INFO_META"
            }
            Self::SIMULTANEOUS_HANDS_AND_CONTROLLERS_TRACKING_PAUSE_INFO_META => {
                "XR_TYPE_SIMULTANEOUS_HANDS_AND_CONTROLLERS_TRACKING_PAUSE_INFO_META"
            }
            _ => return None,
        })
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FormFactor(pub i32);
impl FormFactor {
    pub const HEAD_MOUNTED_DISPLAY: Self = Self(1);
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ViewConfigurationType(pub i32);
impl ViewConfigurationType {
    pub const PRIMARY_STEREO: Self = Self(2);
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EnvironmentBlendMode(pub i32);
impl EnvironmentBlendMode {
    pub const OPAQUE: Self = Self(1);
    pub const ALPHA_BLEND: Self = Self(3);
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ReferenceSpaceType(pub i32);
impl ReferenceSpaceType {
    pub const VIEW: Self = Self(1);
    pub const LOCAL: Self = Self(2);
    pub const STAGE: Self = Self(3);
    /// Floor under the headset. OpenXR 1.1 / `XR_EXT_local_floor`. Unity's floor origin uses this.
    pub const LOCAL_FLOOR: Self = Self(1000426000);
    pub const UNBOUNDED_MSFT: Self = Self(1000038000);
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SessionState(pub i32);
impl SessionState {
    pub const IDLE: Self = Self(1);
    pub const READY: Self = Self(2);
    pub const SYNCHRONIZED: Self = Self(3);
    pub const VISIBLE: Self = Self(4);
    pub const FOCUSED: Self = Self(5);
    pub const STOPPING: Self = Self(6);
    pub const LOSS_PENDING: Self = Self(7);
    pub const EXITING: Self = Self(8);
}

macro_rules! flags {
    ($name:ident, $($flag:ident = $value:expr),* $(,)?) => {
        #[repr(transparent)]
        #[derive(Clone, Copy)]
        pub struct $name(pub u64);
        impl $name {
            pub const EMPTY: Self = Self(0);
            $(pub const $flag: Self = Self($value);)*
        }
        impl std::ops::BitOr for $name {
            type Output = Self;
            fn bitor(self, rhs: Self) -> Self {
                Self(self.0 | rhs.0)
            }
        }
    };
}

flags! {
    ViewStateFlags,
    ORIENTATION_VALID = 0x1,
    POSITION_VALID = 0x2,
    ORIENTATION_TRACKED = 0x4,
    POSITION_TRACKED = 0x8,
}
flags! {
    SpaceLocationFlags,
    ORIENTATION_VALID = 0x1,
    POSITION_VALID = 0x2,
    ORIENTATION_TRACKED = 0x4,
    POSITION_TRACKED = 0x8,
}
flags! {
    SpaceVelocityFlags,
    LINEAR_VALID = 0x1,
    ANGULAR_VALID = 0x2,
}

pub const SWAPCHAIN_CREATE_STATIC_IMAGE_BIT: u64 = 0x2;

#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct SwapchainUsageFlags(pub u64);
impl SwapchainUsageFlags {
    pub const COLOR_ATTACHMENT: Self = Self(0x1);
    pub const DEPTH_STENCIL_ATTACHMENT: Self = Self(0x2);
    pub const UNORDERED_ACCESS: Self = Self(0x4);
    pub const TRANSFER_SRC: Self = Self(0x8);
    pub const TRANSFER_DST: Self = Self(0x10);
    pub const SAMPLED: Self = Self(0x20);
    pub const MUTABLE_FORMAT: Self = Self(0x40);
    pub const INPUT_ATTACHMENT: Self = Self(0x80);
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}
impl std::ops::BitOr for SwapchainUsageFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

pub const COMPOSITION_LAYER_BLEND_TEXTURE_SOURCE_ALPHA_BIT: u64 = 0x2;
pub const COMPOSITION_LAYER_UNPREMULTIPLIED_ALPHA_BIT: u64 = 0x4;
pub const COMPOSITION_LAYER_INVERTED_ALPHA_BIT_EXT: u64 = 0x8;
pub const COMPOSITION_LAYER_IMAGE_LAYOUT_VERTICAL_FLIP_BIT_FB: u64 = 0x1;

pub const INPUT_SOURCE_LOCALIZED_NAME_USER_PATH_BIT: u64 = 0x1;
pub const INPUT_SOURCE_LOCALIZED_NAME_INTERACTION_PROFILE_BIT: u64 = 0x2;
pub const INPUT_SOURCE_LOCALIZED_NAME_COMPONENT_BIT: u64 = 0x4;

pub const HAND_TRACKING_AIM_COMPUTED_BIT_FB: u64 = 0x1;
pub const HAND_TRACKING_AIM_VALID_BIT_FB: u64 = 0x2;
pub const HAND_TRACKING_AIM_INDEX_PINCHING_BIT_FB: u64 = 0x4;
pub const HAND_TRACKING_AIM_MIDDLE_PINCHING_BIT_FB: u64 = 0x8;
pub const HAND_TRACKING_AIM_RING_PINCHING_BIT_FB: u64 = 0x10;
pub const HAND_TRACKING_AIM_LITTLE_PINCHING_BIT_FB: u64 = 0x20;
pub const HAND_TRACKING_AIM_SYSTEM_GESTURE_BIT_FB: u64 = 0x40;
pub const HAND_TRACKING_AIM_DOMINANT_HAND_BIT_FB: u64 = 0x80;
pub const HAND_TRACKING_AIM_MENU_PRESSED_BIT_FB: u64 = 0x100;

pub const HAND_TRACKING_DATA_SOURCE_UNOBSTRUCTED_EXT: i32 = 1;
pub const HAND_TRACKING_DATA_SOURCE_CONTROLLER_EXT: i32 = 2;

pub const FACE_EXPRESSION2_COUNT_FB: usize = 70;
pub const FACE_CONFIDENCE2_COUNT_FB: usize = 2;
pub const FACE_TRACKING_DATA_SOURCE2_VISUAL_FB: i32 = 0;

pub const FACIAL_TRACKING_TYPE_EYE_DEFAULT_HTC: i32 = 1;
pub const FACIAL_TRACKING_TYPE_LIP_DEFAULT_HTC: i32 = 2;
pub const FACIAL_EXPRESSION_EYE_COUNT_HTC: usize = 14;
pub const FACIAL_EXPRESSION_LIP_COUNT_HTC: usize = 37;

pub const EYE_POSITION_COUNT_FB: usize = 2;
pub const BODY_JOINT_COUNT_FB: usize = 70;
pub const FULL_BODY_JOINT_COUNT_META: usize = 84;
pub const BODY_JOINT_SET_DEFAULT_FB: i32 = 0;
pub const BODY_JOINT_SET_FULL_BODY_META: i32 = 1000274000;

pub const COLOR_SPACE_UNMANAGED_FB: i32 = 0;
pub const COLOR_SPACE_REC2020_FB: i32 = 1;
pub const COLOR_SPACE_REC709_FB: i32 = 2;
pub const COLOR_SPACE_RIFT_CV1_FB: i32 = 3;
pub const COLOR_SPACE_RIFT_S_FB: i32 = 4;
pub const COLOR_SPACE_QUEST_FB: i32 = 5;
pub const COLOR_SPACE_P3_FB: i32 = 6;
pub const COLOR_SPACE_ADOBE_RGB_FB: i32 = 7;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Vector2f {
    pub x: f32,
    pub y: f32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Vector3f {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Quaternionf {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Posef {
    pub orientation: Quaternionf,
    pub position: Vector3f,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Fovf {
    pub angle_left: f32,
    pub angle_right: f32,
    pub angle_up: f32,
    pub angle_down: f32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Offset2Di {
    pub x: i32,
    pub y: i32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Extent2Di {
    pub width: i32,
    pub height: i32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Extent2Df {
    pub width: f32,
    pub height: f32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rect2Di {
    pub offset: Offset2Di,
    pub extent: Extent2Di,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Luid {
    pub low_part: u32,
    pub high_part: i32,
}

#[repr(C)]
pub struct BaseInStructure {
    pub ty: StructureType,
    pub next: *const c_void,
}

#[repr(C)]
pub struct BaseOutStructure {
    pub ty: StructureType,
    pub next: *mut BaseOutStructure,
}

#[repr(C)]
pub struct ApplicationInfo {
    pub application_name: [i8; 128],
    pub application_version: u32,
    pub engine_name: [i8; 128],
    pub engine_version: u32,
    pub api_version: Version,
}

#[repr(C)]
pub struct InstanceCreateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub create_flags: u64,
    pub application_info: ApplicationInfo,
    pub enabled_api_layer_count: u32,
    pub enabled_api_layer_names: *const *const i8,
    pub enabled_extension_count: u32,
    pub enabled_extension_names: *const *const i8,
}

#[repr(C)]
pub struct InstanceProperties {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub runtime_version: Version,
    pub runtime_name: [i8; 128],
}

#[repr(C)]
pub struct ExtensionProperties {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub extension_name: [i8; 128],
    pub extension_version: u32,
}

#[repr(C)]
pub struct ApiLayerProperties {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub layer_name: [i8; 256],
    pub spec_version: Version,
    pub layer_version: u32,
    pub description: [i8; 256],
}

#[repr(C)]
pub struct SystemGetInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub form_factor: FormFactor,
}

#[repr(C)]
pub struct SystemGraphicsProperties {
    pub max_swapchain_image_height: u32,
    pub max_swapchain_image_width: u32,
    pub max_layer_count: u32,
}

#[repr(C)]
pub struct SystemTrackingProperties {
    pub orientation_tracking: Bool32,
    pub position_tracking: Bool32,
}

#[repr(C)]
pub struct SystemProperties {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub system_id: SystemId,
    pub vendor_id: u32,
    pub system_name: [i8; 256],
    pub graphics_properties: SystemGraphicsProperties,
    pub tracking_properties: SystemTrackingProperties,
}

#[repr(C)]
pub struct SessionCreateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub create_flags: u64,
    pub system_id: SystemId,
}

#[repr(C)]
pub struct SessionBeginInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub primary_view_configuration_type: ViewConfigurationType,
}

#[repr(C)]
pub struct ViewConfigurationProperties {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub view_configuration_type: ViewConfigurationType,
    pub fov_mutable: Bool32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ViewConfigurationView {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub recommended_image_rect_width: u32,
    pub max_image_rect_width: u32,
    pub recommended_image_rect_height: u32,
    pub max_image_rect_height: u32,
    pub recommended_swapchain_sample_count: u32,
    pub max_swapchain_sample_count: u32,
}

#[repr(C)]
pub struct SwapchainCreateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub create_flags: u64,
    pub usage_flags: SwapchainUsageFlags,
    pub format: i64,
    pub sample_count: u32,
    pub width: u32,
    pub height: u32,
    pub face_count: u32,
    pub array_size: u32,
    pub mip_count: u32,
}

#[repr(C)]
pub struct SwapchainImageBaseHeader {
    pub ty: StructureType,
    pub next: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SwapchainImageD3D11KHR {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub texture: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SwapchainImageD3D12KHR {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub texture: *mut c_void,
}

#[repr(C)]
pub struct SwapchainImageAcquireInfo {
    pub ty: StructureType,
    pub next: *const c_void,
}

#[repr(C)]
pub struct SwapchainImageWaitInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub timeout: Duration,
}

#[repr(C)]
pub struct SwapchainImageReleaseInfo {
    pub ty: StructureType,
    pub next: *const c_void,
}

#[repr(C)]
pub struct GraphicsBindingD3D11KHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub device: *mut c_void,
}

#[repr(C)]
pub struct GraphicsRequirementsD3D11KHR {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub adapter_luid: Luid,
    pub min_feature_level: u32,
}

#[repr(C)]
pub struct GraphicsBindingD3D12KHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub device: *mut c_void,
    pub queue: *mut c_void,
}

#[repr(C)]
pub struct GraphicsRequirementsD3D12KHR {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub adapter_luid: Luid,
    pub min_feature_level: u32,
}

#[repr(C)]
pub struct FrameWaitInfo {
    pub ty: StructureType,
    pub next: *const c_void,
}
#[repr(C)]
pub struct FrameState {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub predicted_display_time: Time,
    pub predicted_display_period: Duration,
    pub should_render: Bool32,
}
#[repr(C)]
pub struct FrameBeginInfo {
    pub ty: StructureType,
    pub next: *const c_void,
}
#[repr(C)]
pub struct FrameEndInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub display_time: Time,
    pub environment_blend_mode: EnvironmentBlendMode,
    pub layer_count: u32,
    pub layers: *const *const CompositionLayerBaseHeader,
}

#[repr(C)]
pub struct ViewLocateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub view_configuration_type: ViewConfigurationType,
    pub display_time: Time,
    pub space: Space,
}
#[repr(C)]
pub struct ViewState {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub view_state_flags: ViewStateFlags,
}
#[repr(C)]
pub struct View {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub pose: Posef,
    pub fov: Fovf,
}

#[repr(C)]
pub struct ReferenceSpaceCreateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub reference_space_type: ReferenceSpaceType,
    pub pose_in_reference_space: Posef,
}
#[repr(C)]
pub struct ActionSpaceCreateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub action: Action,
    pub subaction_path: Path,
    pub pose_in_action_space: Posef,
}
#[repr(C)]
pub struct SpaceLocation {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub location_flags: SpaceLocationFlags,
    pub pose: Posef,
}
#[repr(C)]
pub struct SpaceVelocity {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub velocity_flags: SpaceVelocityFlags,
    pub linear_velocity: Vector3f,
    pub angular_velocity: Vector3f,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SwapchainSubImage {
    pub swapchain: Swapchain,
    pub image_rect: Rect2Di,
    pub image_array_index: u32,
}
#[repr(C)]
pub struct CompositionLayerBaseHeader {
    pub ty: StructureType,
    pub next: *const c_void,
    pub layer_flags: u64,
    pub space: Space,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CompositionLayerProjectionView {
    pub ty: StructureType,
    pub next: *const c_void,
    pub pose: Posef,
    pub fov: Fovf,
    pub sub_image: SwapchainSubImage,
}
#[repr(C)]
pub struct CompositionLayerProjection {
    pub ty: StructureType,
    pub next: *const c_void,
    pub layer_flags: u64,
    pub space: Space,
    pub view_count: u32,
    pub views: *const CompositionLayerProjectionView,
}
#[repr(C)]
pub struct CompositionLayerQuad {
    pub ty: StructureType,
    pub next: *const c_void,
    pub layer_flags: u64,
    pub space: Space,
    pub eye_visibility: i32,
    pub sub_image: SwapchainSubImage,
    pub pose: Posef,
    pub size: Extent2Df,
}

#[repr(C)]
pub struct EventDataBuffer {
    pub ty: StructureType,
    pub next: *const c_void,
    pub varying: [u8; 4000],
}
#[repr(C)]
pub struct EventDataSessionStateChanged {
    pub ty: StructureType,
    pub next: *const c_void,
    pub session: Session,
    pub state: SessionState,
    pub time: Time,
}
#[repr(C)]
pub struct EventDataInteractionProfileChanged {
    pub ty: StructureType,
    pub next: *const c_void,
    pub session: Session,
}

#[repr(C)]
pub struct SystemEyeGazeInteractionPropertiesEXT {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub supports_eye_gaze_interaction: Bool32,
}
#[repr(C)]
pub struct EyeGazeSampleTimeEXT {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub time: Time,
}

#[repr(C)]
pub struct VisibilityMaskKHR {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub vertex_capacity_input: u32,
    pub vertex_count_output: u32,
    pub vertices: *mut Vector2f,
    pub index_capacity_input: u32,
    pub index_count_output: u32,
    pub indices: *mut u32,
}

#[repr(C)]
pub struct SystemHandTrackingPropertiesEXT {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub supports_hand_tracking: Bool32,
}
#[repr(C)]
pub struct HandTrackerCreateInfoEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub hand: i32,
    pub hand_joint_set: i32,
}
#[repr(C)]
pub struct HandJointsLocateInfoEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub base_space: Space,
    pub time: Time,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HandJointLocationEXT {
    pub location_flags: SpaceLocationFlags,
    pub pose: Posef,
    pub radius: f32,
}
#[repr(C)]
pub struct HandJointLocationsEXT {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub is_active: Bool32,
    pub joint_count: u32,
    pub joint_locations: *mut HandJointLocationEXT,
}

#[repr(C)]
pub struct ActionSetCreateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub action_set_name: [i8; 64],
    pub localized_action_set_name: [i8; 128],
    pub priority: u32,
}
#[repr(C)]
pub struct ActionCreateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub action_name: [i8; 64],
    pub action_type: i32,
    pub count_subaction_paths: u32,
    pub subaction_paths: *const Path,
    pub localized_action_name: [i8; 128],
}
#[repr(C)]
pub struct ActionSuggestedBinding {
    pub action: Action,
    pub binding: Path,
}
#[repr(C)]
pub struct InteractionProfileSuggestedBinding {
    pub ty: StructureType,
    pub next: *const c_void,
    pub interaction_profile: Path,
    pub count_suggested_bindings: u32,
    pub suggested_bindings: *const ActionSuggestedBinding,
}
#[repr(C)]
pub struct SessionActionSetsAttachInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub count_action_sets: u32,
    pub action_sets: *const ActionSet,
}
#[repr(C)]
pub struct InteractionProfileState {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub interaction_profile: Path,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ActiveActionSet {
    pub action_set: ActionSet,
    pub subaction_path: Path,
}
#[repr(C)]
pub struct ActionsSyncInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub count_active_action_sets: u32,
    pub active_action_sets: *const ActiveActionSet,
}
#[repr(C)]
pub struct ActionStateGetInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub action: Action,
    pub subaction_path: Path,
}
#[repr(C)]
pub struct ActionStateBoolean {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub current_state: Bool32,
    pub changed_since_last_sync: Bool32,
    pub last_change_time: Time,
    pub is_active: Bool32,
}
#[repr(C)]
pub struct ActionStateFloat {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub current_state: f32,
    pub changed_since_last_sync: Bool32,
    pub last_change_time: Time,
    pub is_active: Bool32,
}
#[repr(C)]
pub struct ActionStateVector2f {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub current_state: Vector2f,
    pub changed_since_last_sync: Bool32,
    pub last_change_time: Time,
    pub is_active: Bool32,
}
#[repr(C)]
pub struct ActionStatePose {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub is_active: Bool32,
}
#[repr(C)]
pub struct BoundSourcesForActionEnumerateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub action: Action,
}
#[repr(C)]
pub struct InputSourceLocalizedNameGetInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub source_path: Path,
    pub which_components: u64,
}
#[repr(C)]
pub struct HapticActionInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub action: Action,
    pub subaction_path: Path,
}
#[repr(C)]
pub struct HapticVibration {
    pub ty: StructureType,
    pub next: *const c_void,
    pub duration: Duration,
    pub frequency: f32,
    pub amplitude: f32,
}
#[repr(C)]
pub struct HapticBaseHeader {
    pub ty: StructureType,
    pub next: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Color4f {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Uuid {
    pub data: [u8; 16],
}

// OpenXR 1.1 / XR_KHR_locate_spaces
#[repr(C)]
pub struct SpacesLocateInfo {
    pub ty: StructureType,
    pub next: *const c_void,
    pub base_space: Space,
    pub time: Time,
    pub space_count: u32,
    pub spaces: *const Space,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpaceLocationData {
    pub location_flags: SpaceLocationFlags,
    pub pose: Posef,
}
#[repr(C)]
pub struct SpaceLocations {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub location_count: u32,
    pub locations: *mut SpaceLocationData,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpaceVelocityData {
    pub velocity_flags: SpaceVelocityFlags,
    pub linear_velocity: Vector3f,
    pub angular_velocity: Vector3f,
}
#[repr(C)]
pub struct SpaceVelocities {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub velocity_count: u32,
    pub velocities: *mut SpaceVelocityData,
}

// Additional events
#[repr(C)]
pub struct EventDataReferenceSpaceChangePending {
    pub ty: StructureType,
    pub next: *const c_void,
    pub session: Session,
    pub reference_space_type: ReferenceSpaceType,
    pub change_time: Time,
    pub pose_valid: Bool32,
    pub pose_in_previous_space: Posef,
}
#[repr(C)]
pub struct EventDataInstanceLossPending {
    pub ty: StructureType,
    pub next: *const c_void,
    pub loss_time: Time,
}
#[repr(C)]
pub struct EventDataEventsLost {
    pub ty: StructureType,
    pub next: *const c_void,
    pub lost_event_count: u32,
}
#[repr(C)]
pub struct EventDataDisplayRefreshRateChangedFB {
    pub ty: StructureType,
    pub next: *const c_void,
    pub from_display_refresh_rate: f32,
    pub to_display_refresh_rate: f32,
}
#[repr(C)]
pub struct EventDataVisibilityMaskChangedKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub session: Session,
    pub view_configuration_type: ViewConfigurationType,
    pub view_index: u32,
}
#[repr(C)]
pub struct EventDataUserPresenceChangedEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub session: Session,
    pub is_user_present: Bool32,
}
#[repr(C)]
pub struct SystemUserPresencePropertiesEXT {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub supports_user_presence: Bool32,
}

// Composition layer extensions
#[repr(C)]
pub struct CompositionLayerDepthInfoKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub sub_image: SwapchainSubImage,
    pub min_depth: f32,
    pub max_depth: f32,
    pub near_z: f32,
    pub far_z: f32,
}
#[repr(C)]
pub struct CompositionLayerCylinderKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub layer_flags: u64,
    pub space: Space,
    pub eye_visibility: i32,
    pub sub_image: SwapchainSubImage,
    pub pose: Posef,
    pub radius: f32,
    pub central_angle: f32,
    pub aspect_ratio: f32,
}
#[repr(C)]
pub struct CompositionLayerEquirectKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub layer_flags: u64,
    pub space: Space,
    pub eye_visibility: i32,
    pub sub_image: SwapchainSubImage,
    pub pose: Posef,
    pub radius: f32,
    pub scale: Vector2f,
    pub bias: Vector2f,
}
#[repr(C)]
pub struct CompositionLayerEquirect2KHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub layer_flags: u64,
    pub space: Space,
    pub eye_visibility: i32,
    pub sub_image: SwapchainSubImage,
    pub pose: Posef,
    pub radius: f32,
    pub central_horizontal_angle: f32,
    pub upper_vertical_angle: f32,
    pub lower_vertical_angle: f32,
}
#[repr(C)]
pub struct CompositionLayerCubeKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub layer_flags: u64,
    pub space: Space,
    pub eye_visibility: i32,
    pub swapchain: Swapchain,
    pub image_array_index: u32,
    pub orientation: Quaternionf,
}
#[repr(C)]
pub struct CompositionLayerColorScaleBiasKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub color_scale: Color4f,
    pub color_bias: Color4f,
}
#[repr(C)]
pub struct CompositionLayerAlphaBlendFB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub src_factor_color: i32,
    pub dst_factor_color: i32,
    pub src_factor_alpha: i32,
    pub dst_factor_alpha: i32,
}
#[repr(C)]
pub struct CompositionLayerImageLayoutFB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub flags: u64,
}
#[repr(C)]
pub struct SystemColorSpacePropertiesFB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub color_space: i32,
}

// Debug utils
#[repr(C)]
pub struct DebugUtilsObjectNameInfoEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub object_type: i32,
    pub object_handle: u64,
    pub object_name: *const c_char,
}
#[repr(C)]
pub struct DebugUtilsLabelEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub label_name: *const c_char,
}
#[repr(C)]
pub struct DebugUtilsMessengerCallbackDataEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub message_id: *const c_char,
    pub function_name: *const c_char,
    pub message: *const c_char,
    pub object_count: u32,
    pub objects: *mut DebugUtilsObjectNameInfoEXT,
    pub session_label_count: u32,
    pub session_labels: *mut DebugUtilsLabelEXT,
}
#[repr(C)]
pub struct DebugUtilsMessengerCreateInfoEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub message_severities: u64,
    pub message_types: u64,
    pub user_callback: Option<pfn::DebugUtilsMessengerCallbackEXT>,
    pub user_data: *mut c_void,
}

// Hand tracking extensions
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HandJointVelocityEXT {
    pub velocity_flags: SpaceVelocityFlags,
    pub linear_velocity: Vector3f,
    pub angular_velocity: Vector3f,
}
#[repr(C)]
pub struct HandJointVelocitiesEXT {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub joint_count: u32,
    pub joint_velocities: *mut HandJointVelocityEXT,
}
#[repr(C)]
pub struct HandTrackingAimStateFB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub status: u64,
    pub aim_pose: Posef,
    pub pinch_strength_index: f32,
    pub pinch_strength_middle: f32,
    pub pinch_strength_ring: f32,
    pub pinch_strength_little: f32,
}
#[repr(C)]
pub struct HandTrackingDataSourceInfoEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub requested_data_source_count: u32,
    pub requested_data_sources: *mut i32,
}
#[repr(C)]
pub struct HandTrackingDataSourceStateEXT {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub is_active: Bool32,
    pub data_source: i32,
}
#[repr(C)]
pub struct HandJointsMotionRangeInfoEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub hand_joints_motion_range: i32,
}
#[repr(C)]
pub struct SystemSimultaneousHandsAndControllersPropertiesMETA {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub supports_simultaneous_hands_and_controllers: Bool32,
}
#[repr(C)]
pub struct SimultaneousHandsAndControllersTrackingResumeInfoMETA {
    pub ty: StructureType,
    pub next: *const c_void,
}
#[repr(C)]
pub struct SimultaneousHandsAndControllersTrackingPauseInfoMETA {
    pub ty: StructureType,
    pub next: *const c_void,
}

// Binding modifications & priorities
#[repr(C)]
pub struct BindingModificationBaseHeaderKHR {
    pub ty: StructureType,
    pub next: *const c_void,
}
#[repr(C)]
pub struct BindingModificationsKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub binding_modification_count: u32,
    pub binding_modifications: *const *const BindingModificationBaseHeaderKHR,
}
#[repr(C)]
pub struct InteractionProfileDpadBindingEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub binding: Path,
    pub action_set: ActionSet,
    pub force_threshold: f32,
    pub force_threshold_released: f32,
    pub center_region: f32,
    pub wedge_angle: f32,
    pub is_sticky: Bool32,
    pub on_haptic: *const HapticBaseHeader,
    pub off_haptic: *const HapticBaseHeader,
}
#[repr(C)]
pub struct InteractionProfileAnalogThresholdVALVE {
    pub ty: StructureType,
    pub next: *const c_void,
    pub action: Action,
    pub binding: Path,
    pub on_threshold: f32,
    pub off_threshold: f32,
    pub on_haptic: *const HapticBaseHeader,
    pub off_haptic: *const HapticBaseHeader,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ActiveActionSetPriorityEXT {
    pub action_set: ActionSet,
    pub priority_override: u32,
}
#[repr(C)]
pub struct ActiveActionSetPrioritiesEXT {
    pub ty: StructureType,
    pub next: *const c_void,
    pub action_set_priority_count: u32,
    pub action_set_priorities: *const ActiveActionSetPriorityEXT,
}

// Vive tracker
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ViveTrackerPathsHTCX {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub persistent_path: Path,
    pub role_path: Path,
}
unsafe impl Send for ViveTrackerPathsHTCX {}
#[repr(C)]
pub struct EventDataViveTrackerConnectedHTCX {
    pub ty: StructureType,
    pub next: *const c_void,
    pub paths: *mut ViveTrackerPathsHTCX,
}

// Face, Facial, Social Eye, & Body tracking
#[repr(C)]
pub struct SystemFaceTrackingProperties2FB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub supports_visual_face_tracking: Bool32,
    pub supports_audio_face_tracking: Bool32,
}
#[repr(C)]
pub struct FaceTrackerCreateInfo2FB {
    pub ty: StructureType,
    pub next: *const c_void,
    pub face_expression_set: i32,
    pub requested_data_source_count: u32,
    pub requested_data_sources: *mut i32,
}
#[repr(C)]
pub struct FaceExpressionInfo2FB {
    pub ty: StructureType,
    pub next: *const c_void,
    pub time: Time,
}
#[repr(C)]
pub struct FaceExpressionWeights2FB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub weight_count: u32,
    pub weights: *mut f32,
    pub confidence_count: u32,
    pub confidences: *mut f32,
    pub is_valid: Bool32,
    pub is_eye_following_blendshapes_valid: Bool32,
    pub data_source: i32,
    pub time: Time,
}
#[repr(C)]
pub struct SystemFacialTrackingPropertiesHTC {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub support_eye_facial_tracking: Bool32,
    pub support_lip_facial_tracking: Bool32,
}
#[repr(C)]
pub struct FacialTrackerCreateInfoHTC {
    pub ty: StructureType,
    pub next: *const c_void,
    pub facial_tracking_type: i32,
}
#[repr(C)]
pub struct FacialExpressionsHTC {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub is_active: Bool32,
    pub sample_time: Time,
    pub expression_count: u32,
    pub expression_weightings: *mut f32,
}
#[repr(C)]
pub struct SystemEyeTrackingPropertiesFB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub supports_eye_tracking: Bool32,
}
#[repr(C)]
pub struct EyeTrackerCreateInfoFB {
    pub ty: StructureType,
    pub next: *const c_void,
}
#[repr(C)]
pub struct EyeGazesInfoFB {
    pub ty: StructureType,
    pub next: *const c_void,
    pub base_space: Space,
    pub time: Time,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EyeGazeFB {
    pub is_valid: Bool32,
    pub gaze_pose: Posef,
    pub gaze_confidence: f32,
}
#[repr(C)]
pub struct EyeGazesFB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub gaze: [EyeGazeFB; EYE_POSITION_COUNT_FB],
    pub time: Time,
}
#[repr(C)]
pub struct SystemBodyTrackingPropertiesFB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub supports_body_tracking: Bool32,
}
#[repr(C)]
pub struct BodyTrackerCreateInfoFB {
    pub ty: StructureType,
    pub next: *const c_void,
    pub body_joint_set: i32,
}
#[repr(C)]
pub struct BodyJointsLocateInfoFB {
    pub ty: StructureType,
    pub next: *const c_void,
    pub base_space: Space,
    pub time: Time,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BodyJointLocationFB {
    pub location_flags: SpaceLocationFlags,
    pub pose: Posef,
}
#[repr(C)]
pub struct BodyJointLocationsFB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub is_active: Bool32,
    pub confidence: f32,
    pub joint_count: u32,
    pub joint_locations: *mut BodyJointLocationFB,
    pub skeleton_changed_count: u32,
    pub time: Time,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BodySkeletonJointFB {
    pub joint: i32,
    pub parent_joint: i32,
    pub pose: Posef,
}
#[repr(C)]
pub struct BodySkeletonFB {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub joint_count: u32,
    pub joints: *mut BodySkeletonJointFB,
}

// Vulkan & OpenGL graphics bindings
#[repr(C)]
pub struct GraphicsBindingVulkanKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub instance: *mut c_void,
    pub physical_device: *mut c_void,
    pub device: *mut c_void,
    pub queue_family_index: u32,
    pub queue_index: u32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SwapchainImageVulkanKHR {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub image: u64,
}
#[repr(C)]
pub struct GraphicsRequirementsVulkanKHR {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub min_api_version_supported: Version,
    pub max_api_version_supported: Version,
}
#[repr(C)]
pub struct VulkanInstanceCreateInfoKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub system_id: SystemId,
    pub create_flags: u64,
    pub pfn_get_instance_proc_addr: Option<pfn::VkGetInstanceProcAddr>,
    pub vulkan_create_info: *const c_void,
    pub vulkan_allocator: *const c_void,
}
#[repr(C)]
pub struct VulkanDeviceCreateInfoKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub system_id: SystemId,
    pub create_flags: u64,
    pub pfn_get_instance_proc_addr: Option<pfn::VkGetInstanceProcAddr>,
    pub vulkan_physical_device: *mut c_void,
    pub vulkan_create_info: *const c_void,
    pub vulkan_allocator: *const c_void,
}
#[repr(C)]
pub struct VulkanGraphicsDeviceGetInfoKHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub system_id: SystemId,
    pub vulkan_instance: *mut c_void,
}
#[repr(C)]
pub struct GraphicsBindingOpenGLWin32KHR {
    pub ty: StructureType,
    pub next: *const c_void,
    pub h_dc: *mut c_void,
    pub h_glrc: *mut c_void,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SwapchainImageOpenGLKHR {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub image: u32,
}
#[repr(C)]
pub struct GraphicsRequirementsOpenGLKHR {
    pub ty: StructureType,
    pub next: *mut c_void,
    pub min_api_version_supported: Version,
    pub max_api_version_supported: Version,
}

pub mod pfn {
    use super::*;
    pub type VoidFunction = unsafe extern "system" fn();
    pub type DebugUtilsMessengerCallbackEXT = unsafe extern "system" fn(
        message_severity: u64,
        message_types: u64,
        callback_data: *const DebugUtilsMessengerCallbackDataEXT,
        user_data: *mut c_void,
    ) -> Bool32;
    pub type VkGetInstanceProcAddr = unsafe extern "system" fn(
        instance: *mut c_void,
        name: *const c_char,
    ) -> Option<VoidFunction>;
}
