//! OpenXR ABI types used by the runtime. These match the Khronos headers on 64-bit Windows.
//! The runtime does not link the OpenXR loader.

use std::ffi::c_void;

pub const CURRENT_API_VERSION: u64 = (1u64 << 48) | 34;

pub const TRUE: Bool32 = Bool32(1);
pub const FALSE: Bool32 = Bool32(0);

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Result(pub i32);

impl Result {
    pub const SUCCESS: Self = Self(0);
    pub const TIMEOUT_EXPIRED: Self = Self(1);
    pub const EVENT_UNAVAILABLE: Self = Self(4);
    pub const SPACE_BOUNDS_UNAVAILABLE: Self = Self(7);
    pub const ERROR_VALIDATION_FAILURE: Self = Self(-1);
    pub const ERROR_RUNTIME_FAILURE: Self = Self(-2);
    pub const ERROR_API_VERSION_UNSUPPORTED: Self = Self(-4);
    pub const ERROR_INITIALIZATION_FAILED: Self = Self(-6);
    pub const ERROR_FUNCTION_UNSUPPORTED: Self = Self(-7);
    pub const ERROR_EXTENSION_NOT_PRESENT: Self = Self(-9);
    pub const ERROR_LIMIT_REACHED: Self = Self(-10);
    pub const ERROR_SIZE_INSUFFICIENT: Self = Self(-11);
    pub const ERROR_HANDLE_INVALID: Self = Self(-12);
    pub const ERROR_SESSION_RUNNING: Self = Self(-14);
    pub const ERROR_SESSION_NOT_RUNNING: Self = Self(-16);
    pub const ERROR_SYSTEM_INVALID: Self = Self(-18);
    pub const ERROR_PATH_INVALID: Self = Self(-19);
    pub const ERROR_PATH_UNSUPPORTED: Self = Self(-20);
    pub const ERROR_LAYER_INVALID: Self = Self(-23);
    pub const ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED: Self = Self(-26);
    pub const ERROR_SESSION_NOT_STOPPING: Self = Self(-29);
    pub const ERROR_REFERENCE_SPACE_UNSUPPORTED: Self = Self(-31);
    pub const ERROR_FORM_FACTOR_UNAVAILABLE: Self = Self(-35);
    pub const ERROR_CALL_ORDER_INVALID: Self = Self(-37);
    pub const ERROR_GRAPHICS_DEVICE_INVALID: Self = Self(-38);
    pub const ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED: Self = Self(-41);
    pub const ERROR_ACTIONSET_NOT_ATTACHED: Self = Self(-46);
    pub const ERROR_ACTIONSETS_ALREADY_ATTACHED: Self = Self(-47);
    pub const ERROR_RUNTIME_UNAVAILABLE: Self = Self(-51);
    pub const ERROR_DISPLAY_REFRESH_RATE_UNSUPPORTED_FB: Self = Self(-1000101000);

    pub fn into_raw(self) -> i32 {
        self.0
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
    pub const EVENT_DATA_SESSION_STATE_CHANGED: Self = Self(18);
    pub const ACTION_STATE_BOOLEAN: Self = Self(23);
    pub const ACTION_STATE_FLOAT: Self = Self(24);
    pub const ACTION_STATE_VECTOR2F: Self = Self(25);
    pub const ACTION_STATE_POSE: Self = Self(27);
    pub const INSTANCE_PROPERTIES: Self = Self(32);
    pub const FRAME_WAIT_INFO: Self = Self(33);
    pub const COMPOSITION_LAYER_PROJECTION: Self = Self(35);
    pub const COMPOSITION_LAYER_QUAD: Self = Self(36);
    pub const REFERENCE_SPACE_CREATE_INFO: Self = Self(37);
    pub const VIEW_CONFIGURATION_VIEW: Self = Self(41);
    pub const SPACE_LOCATION: Self = Self(42);
    pub const SPACE_VELOCITY: Self = Self(43);
    pub const FRAME_STATE: Self = Self(44);
    pub const VIEW_CONFIGURATION_PROPERTIES: Self = Self(45);
    pub const FRAME_BEGIN_INFO: Self = Self(46);
    pub const COMPOSITION_LAYER_PROJECTION_VIEW: Self = Self(48);
    pub const INTERACTION_PROFILE_STATE: Self = Self(53);
    pub const SWAPCHAIN_IMAGE_ACQUIRE_INFO: Self = Self(55);
    pub const SWAPCHAIN_IMAGE_WAIT_INFO: Self = Self(56);
    pub const GRAPHICS_BINDING_D3D11_KHR: Self = Self(1000027000);
    pub const SWAPCHAIN_IMAGE_D3D11_KHR: Self = Self(1000027001);
    pub const GRAPHICS_REQUIREMENTS_D3D11_KHR: Self = Self(1000027002);
    pub const GRAPHICS_BINDING_D3D12_KHR: Self = Self(1000028000);
    pub const SWAPCHAIN_IMAGE_D3D12_KHR: Self = Self(1000028001);
    pub const GRAPHICS_REQUIREMENTS_D3D12_KHR: Self = Self(1000028002);
    pub const EVENT_DATA_INTERACTION_PROFILE_CHANGED: Self = Self(52);
    pub const SYSTEM_EYE_GAZE_INTERACTION_PROPERTIES_EXT: Self = Self(1000030000);
    pub const EYE_GAZE_SAMPLE_TIME_EXT: Self = Self(1000030001);
    pub const VISIBILITY_MASK_KHR: Self = Self(1000031000);
    pub const SYSTEM_HAND_TRACKING_PROPERTIES_EXT: Self = Self(1000051000);
    pub const HAND_TRACKER_CREATE_INFO_EXT: Self = Self(1000051001);
    pub const HAND_JOINTS_LOCATE_INFO_EXT: Self = Self(1000051002);
    pub const HAND_JOINT_LOCATIONS_EXT: Self = Self(1000051003);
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

pub mod pfn {
    pub type VoidFunction = unsafe extern "system" fn();
}
