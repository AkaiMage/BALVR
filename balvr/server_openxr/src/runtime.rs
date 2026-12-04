//! OpenXR 1.0 subset used by a D3D11 application such as Khronos hello_xr.
//!
//! The DLL is loaded into the game. Tracking and encoded frames live in the compositor process.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::{CStr, c_char, c_void},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use balvr_common::glam::{Quat, Vec3};
use windows::{
    Win32::{
        Foundation::HANDLE,
        System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE,
            SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
        },
    },
    core::PCWSTR,
};

use crate::xr_api as xr;

use crate::{
    d3d11::{GpuDevice, ImageWait, SharedImage},
    d3d12::{D3D12Device, D3D12Image, D3D12ImageWait},
    debug_utils::{DebugMessengerRec, DebugUtilsState},
    input_ext::{
        AnalogThresholdConfig, DpadBindingConfig, HAND_JOINT_RADII_M, compute_hand_interaction,
        compute_hand_joint_velocities, eval_analog_threshold, eval_dpad_direction,
        fallback_palm_pose_and_vel, format_localized_source_name, parse_dpad_binding_path,
    },
    ipc::CompositorLink,
    opengl::{OPENGL_SWAPCHAIN_FORMATS, OpenGLDevice, OpenGLImage},
    protocol::{
        EyeViews, HapticsMsg, PoseMsg, ProjectionLayerMsg, QUAD_KIND_CUBE, QUAD_KIND_CYLINDER,
        QUAD_KIND_EQUIRECT2, QUAD_KIND_QUAD, QuadLayerMsg, SharedImageHandle, Submit,
    },
    tracking_ext::{BodySkeletonMsg, FaceExpressionsMsg, ViveTrackerRec, vive_tracker_role_path},
    vulkan::{
        VULKAN_DEVICE_EXTENSIONS, VULKAN_INSTANCE_EXTENSIONS, VULKAN_SWAPCHAIN_FORMATS,
        VulkanDevice, VulkanImage,
    },
};

const INSTANCE_ID: u64 = 1;
const SESSION_ID: u64 = 2;

static RUNTIME: OnceLock<Mutex<Option<Runtime>>> = OnceLock::new();

fn runtime() -> &'static Mutex<Option<Runtime>> {
    RUNTIME.get_or_init(|| Mutex::new(None))
}

/// IPC must not run while the runtime mutex is held. Unity's render thread needs that mutex to
/// release the eye texture the compositor is waiting for.
fn call_pipe<T>(f: impl FnOnce(&mut CompositorLink) -> T) -> Result<T, xr::Result> {
    let link = with_runtime(|runtime| Arc::clone(&runtime.link))?;
    let mut link = link.lock().unwrap_or_else(|error| error.into_inner());
    Ok(f(&mut link))
}

struct SpaceRec {
    kind: SpaceKind,
    offset: balvr_common::Pose,
}

#[derive(Clone, Copy)]
enum SpaceKind {
    Reference(xr::ReferenceSpaceType),
    Action { action: u64, subaction: u64 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionType {
    BooleanInput,
    FloatInput,
    Vector2fInput,
    PoseInput,
    VibrationOutput,
    Other(i32),
}

impl ActionType {
    fn from_raw(raw: i32) -> Self {
        match raw {
            1 => Self::BooleanInput,
            2 => Self::FloatInput,
            3 => Self::Vector2fInput,
            4 => Self::PoseInput,
            100 => Self::VibrationOutput,
            other => Self::Other(other),
        }
    }
}

struct ActionRec {
    action_set: u64,
    action_type: ActionType,
    #[allow(dead_code)]
    subaction_paths: Vec<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandSide {
    Left,
    Right,
}

impl HandSide {
    fn from_raw(raw: i32) -> Option<Self> {
        match raw {
            1 => Some(Self::Left),
            2 => Some(Self::Right),
            _ => None,
        }
    }
}

struct HandTrackerRec {
    hand: HandSide,
}

struct Binding {
    profile: u64,
    action: u64,
    path_id: u64,
    path: String,
    scalar: Vec<u64>,
    vector: [u64; 2],
}

#[derive(Clone, Copy, Default)]
struct SyncedInput {
    x: f32,
    y: f32,
    changed: bool,
    last_change_time: i64,
    active: bool,
}

enum SessionDevice {
    D3D11(GpuDevice),
    D3D12(D3D12Device),
    Vulkan(VulkanDevice),
    OpenGL(OpenGLDevice),
    Headless,
}

impl SessionDevice {
    fn share(&self) -> Self {
        match self {
            Self::D3D11(dev) => Self::D3D11(dev.share()),
            Self::D3D12(dev) => Self::D3D12(dev.share()),
            Self::Vulkan(dev) => Self::Vulkan(dev.share()),
            Self::OpenGL(dev) => Self::OpenGL(dev.share()),
            Self::Headless => Self::Headless,
        }
    }

    fn adapter_luid(&self) -> Option<u64> {
        match self {
            Self::D3D11(dev) => dev.adapter_luid(),
            Self::D3D12(dev) => Some(dev.adapter_luid()),
            Self::Vulkan(dev) => dev.adapter_luid(),
            Self::OpenGL(dev) => dev.adapter_luid(),
            Self::Headless => None,
        }
    }

    fn swapchain_formats(&self) -> &'static [i64] {
        match self {
            Self::D3D11(_) | Self::D3D12(_) | Self::Headless => &SWAPCHAIN_FORMATS,
            Self::Vulkan(_) => &VULKAN_SWAPCHAIN_FORMATS,
            Self::OpenGL(_) => &OPENGL_SWAPCHAIN_FORMATS,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_images(
        &self,
        width: u32,
        height: u32,
        format: i64,
        sample_count: u32,
        face_count: u32,
        array_size: u32,
        mip_count: u32,
        usage: xr::SwapchainUsageFlags,
        static_image: bool,
    ) -> Result<Vec<SwapchainImage>, String> {
        match self {
            Self::D3D11(dev) => dev
                .create_images(
                    width,
                    height,
                    format,
                    sample_count,
                    face_count,
                    array_size,
                    mip_count,
                    usage,
                    static_image,
                )
                .map(|v| v.into_iter().map(SwapchainImage::D3D11).collect()),
            Self::D3D12(dev) => dev
                .create_images(
                    width,
                    height,
                    format,
                    sample_count,
                    face_count,
                    array_size,
                    mip_count,
                    usage,
                    static_image,
                )
                .map(|v| v.into_iter().map(SwapchainImage::D3D12).collect()),
            Self::Vulkan(dev) => dev
                .create_images(
                    width,
                    height,
                    format,
                    sample_count,
                    face_count,
                    array_size,
                    mip_count,
                    usage,
                    static_image,
                )
                .map(|v| v.into_iter().map(SwapchainImage::Vulkan).collect()),
            Self::OpenGL(dev) => dev
                .create_images(
                    width,
                    height,
                    format,
                    sample_count,
                    face_count,
                    array_size,
                    mip_count,
                    usage,
                    static_image,
                )
                .map(|v| v.into_iter().map(SwapchainImage::OpenGL).collect()),
            Self::Headless => Err("headless session cannot create swapchains".to_owned()),
        }
    }

    fn flush_before_release(&self) {
        if let Self::D3D11(dev) = self {
            dev.flush();
        }
    }
}

enum SwapchainImage {
    D3D11(SharedImage),
    D3D12(D3D12Image),
    Vulkan(VulkanImage),
    OpenGL(OpenGLImage),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SwapchainImageApi {
    D3D11,
    D3D12,
    Vulkan,
    OpenGL,
}

impl SwapchainImage {
    fn width(&self) -> u32 {
        match self {
            Self::D3D11(img) => img.width,
            Self::D3D12(img) => img.width,
            Self::Vulkan(img) => img.width,
            Self::OpenGL(img) => img.width,
        }
    }

    fn height(&self) -> u32 {
        match self {
            Self::D3D11(img) => img.height,
            Self::D3D12(img) => img.height,
            Self::Vulkan(img) => img.height,
            Self::OpenGL(img) => img.height,
        }
    }

    fn api(&self) -> SwapchainImageApi {
        match self {
            Self::D3D11(_) => SwapchainImageApi::D3D11,
            Self::D3D12(_) => SwapchainImageApi::D3D12,
            Self::Vulkan(_) => SwapchainImageApi::Vulkan,
            Self::OpenGL(_) => SwapchainImageApi::OpenGL,
        }
    }

    fn texture_ptr(&self) -> *mut c_void {
        match self {
            Self::D3D11(img) => img.texture_ptr(),
            Self::D3D12(img) => img.texture_ptr(),
            Self::Vulkan(_) | Self::OpenGL(_) => std::ptr::null_mut(),
        }
    }

    fn vk_image(&self) -> u64 {
        match self {
            Self::Vulkan(img) => img.vk_image(),
            _ => 0,
        }
    }

    fn gl_texture(&self) -> u32 {
        match self {
            Self::OpenGL(img) => img.gl_texture(),
            _ => 0,
        }
    }

    fn shared_handle(&self) -> Option<u64> {
        match self {
            Self::D3D11(img) => img.shared_handle(),
            Self::D3D12(img) => img.shared_handle(),
            Self::Vulkan(img) => img.shared_handle(),
            Self::OpenGL(img) => img.shared_handle(),
        }
    }

    fn shared_entry(&self) -> Option<SharedImageHandle> {
        Some(SharedImageHandle {
            texture: self.shared_handle()?,
            fence: match self {
                Self::D3D12(img) => img.fence_handle().unwrap_or(0),
                Self::D3D11(_) | Self::Vulkan(_) | Self::OpenGL(_) => 0,
            },
        })
    }

    fn waiter(&self) -> ImageWaiter {
        match self {
            Self::D3D11(img) => ImageWaiter::D3D11(img.waiter()),
            Self::D3D12(img) => ImageWaiter::D3D12(img.waiter()),
            Self::Vulkan(img) => ImageWaiter::D3D11(img.waiter()),
            Self::OpenGL(img) => ImageWaiter::D3D11(img.waiter()),
        }
    }

    fn on_wait_ready(&mut self) -> windows::core::Result<()> {
        match self {
            Self::D3D11(_) | Self::Vulkan(_) => Ok(()),
            Self::D3D12(img) => img.on_wait_ready(),
            Self::OpenGL(img) => img.on_wait_ready(),
        }
    }

    fn release(&mut self) -> windows::core::Result<()> {
        match self {
            Self::D3D11(img) => img.release(),
            Self::D3D12(img) => img.release(),
            Self::Vulkan(img) => img.release(),
            Self::OpenGL(img) => img.release(),
        }
    }

    fn prepare_submit(&mut self, is_static: bool) -> (u64, u64) {
        match self {
            Self::D3D12(img) => img.prepare_submit(is_static),
            Self::D3D11(_) | Self::Vulkan(_) | Self::OpenGL(_) => (0, 0),
        }
    }

    fn rollback_submit(&mut self) {
        if let Self::D3D12(img) = self {
            img.rollback_submit();
        }
    }
}

enum ImageWaiter {
    D3D11(ImageWait),
    D3D12(D3D12ImageWait),
}

impl ImageWaiter {
    fn acquire(&self, timeout_ms: u32) -> Result<bool, ()> {
        match self {
            Self::D3D11(wait) => wait.acquire(timeout_ms),
            Self::D3D12(wait) => wait.wait(timeout_ms),
        }
    }
}

#[derive(Clone, Copy)]
enum SwapchainMode {
    Dynamic { next_index: u32 },
    Static { acquired: bool },
}

impl SwapchainMode {
    fn is_static(self) -> bool {
        matches!(self, Self::Static { .. })
    }
}

struct SwapchainRec {
    images: Vec<SwapchainImage>,
    acquired: VecDeque<u32>,
    mode: SwapchainMode,
    wait_state: ImageWaitState,
    last_released: Option<u32>,
    width: u32,
    height: u32,
    array_size: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageWaitState {
    Idle,
    Waiting { index: u32 },
    Ready { index: u32 },
    Releasing { index: u32 },
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum RuntimeEvent {
    SessionState(xr::SessionState),
    ProfileChanged,
    ReferenceSpaceChangePending {
        space_type: xr::ReferenceSpaceType,
        change_time: i64,
    },
    InstanceLossPending {
        loss_time: i64,
    },
    EventsLost {
        count: u32,
    },
    DisplayRefreshRateChanged {
        from_hz: f32,
        to_hz: f32,
    },
    VisibilityMaskChanged {
        view_index: u32,
    },
    UserPresenceChanged {
        is_present: bool,
    },
    ViveTrackerConnected {
        persistent_path: u64,
        role_path: u64,
    },
}

const MAX_PENDING_EVENTS: usize = 128;

enum ActionSetState {
    Detached,
    Attached {
        attached: HashSet<u64>,
        active: Vec<(u64, u64, u32)>,
    },
}

fn pick_swapchain_image(
    len: u32,
    next_index: &mut u32,
    acquired: &VecDeque<u32>,
    last_released: Option<u32>,
) -> Option<u32> {
    if len == 0 {
        return None;
    }
    let start = *next_index % len;
    let next = (0..len)
        .map(|offset| (start + offset) % len)
        .find(|candidate| !acquired.contains(candidate) && last_released != Some(*candidate))
        .or_else(|| {
            (0..len)
                .map(|offset| (start + offset) % len)
                .find(|candidate| !acquired.contains(candidate))
        })?;
    *next_index = (next + 1) % len;
    Some(next)
}

/// High-resolution Windows waitable timer for frame pacing. Avoids the 15.6 ms default timer
/// granularity of `std::thread::sleep` on games that never call `timeBeginPeriod`.
struct WaitTimer(Option<OwnedHandle>);

impl WaitTimer {
    fn new() -> Self {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))
            .ok()
            .map(|handle| OwnedHandle::from_raw_handle(handle.0))
        };
        Self(handle)
    }

    fn sleep_for(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let Some(handle) = &self.0 else {
            std::thread::sleep(duration);
            return;
        };
        // Negative due time specifies a relative wait in 100-nanosecond intervals.
        let ticks_100ns = i64::try_from(duration.as_nanos() / 100)
            .unwrap_or(i64::MAX)
            .max(1);
        let due_time = -ticks_100ns;
        let ok = unsafe {
            SetWaitableTimer(
                HANDLE(handle.as_raw_handle()),
                &due_time,
                0,
                None,
                None,
                false,
            )
        };
        if ok.is_ok() {
            unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), INFINITE) };
        } else {
            std::thread::sleep(duration);
        }
    }
}

/// Computes the deadline for the next `xrWaitFrame` call, phase-locked to the headset VSync grid
/// when `next_vsync_ns` is known.
fn next_frame_deadline(
    now: Instant,
    period: Duration,
    next_vsync_ns: i64,
    previous_deadline: Option<Instant>,
) -> Instant {
    if next_vsync_ns > 0 {
        let period_ns = period.as_nanos().max(1);
        let rem = (next_vsync_ns as u128) % period_ns;
        let mut offset = Duration::from_nanos(if rem == 0 { period_ns } else { rem } as u64);
        // Target the VSync grid tick nearest `now + period` (in `[period / 2, 1.5 * period)`).
        // Keeping at least `period / 2` between wakeups prevents double-firing in the same frame
        // slot (which can even read the same 270 Hz tracking stamp twice when < 3.7 ms apart)
        // while staying cleanly locked to the headset VSync grid.
        if offset < period / 2 {
            offset += period;
        }
        return now + offset;
    }
    match previous_deadline {
        Some(last) if last + period > now => last + period,
        _ => now + period,
    }
}

fn shared_handles(images: &[SwapchainImage]) -> Option<Vec<SharedImageHandle>> {
    if images.is_empty() {
        return None;
    }
    images
        .iter()
        .map(SwapchainImage::shared_entry)
        .collect::<Option<Vec<SharedImageHandle>>>()
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FrameCycle {
    Idle,
    InProgress,
}

enum SessionPhase {
    Idle,
    Running {
        frame_deadline: Option<Instant>,
        frame: FrameCycle,
    },
    Stopping {
        frame_deadline: Option<Instant>,
        frame: FrameCycle,
    },
}

impl SessionPhase {
    fn is_running(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    fn is_stopping(&self) -> bool {
        matches!(self, Self::Stopping { .. })
    }

    fn frame_deadline(&self) -> Option<Instant> {
        match *self {
            Self::Idle => None,
            Self::Running { frame_deadline, .. } | Self::Stopping { frame_deadline, .. } => {
                frame_deadline
            }
        }
    }

    fn set_frame_deadline(&mut self, deadline: Option<Instant>) {
        match self {
            Self::Idle => {}
            Self::Running { frame_deadline, .. } | Self::Stopping { frame_deadline, .. } => {
                *frame_deadline = deadline;
            }
        }
    }

    fn begin_frame(&mut self) -> xr::Result {
        match self {
            Self::Idle => xr::Result::ERROR_SESSION_NOT_RUNNING,
            Self::Running { frame, .. } | Self::Stopping { frame, .. } => match *frame {
                FrameCycle::InProgress => xr::Result::FRAME_DISCARDED,
                FrameCycle::Idle => {
                    *frame = FrameCycle::InProgress;
                    xr::Result::SUCCESS
                }
            },
        }
    }

    fn end_frame(&mut self) -> xr::Result {
        match self {
            Self::Idle => xr::Result::ERROR_SESSION_NOT_RUNNING,
            Self::Running { frame, .. } | Self::Stopping { frame, .. } => match *frame {
                FrameCycle::Idle => xr::Result::ERROR_CALL_ORDER_INVALID,
                FrameCycle::InProgress => {
                    *frame = FrameCycle::Idle;
                    xr::Result::SUCCESS
                }
            },
        }
    }
}

struct SessionRec {
    device: SessionDevice,
    phase: SessionPhase,
    frame_period: Duration,
    wait_timer: Arc<WaitTimer>,
    spaces: HashMap<u64, SpaceRec>,
    swapchains: HashMap<u64, SwapchainRec>,
    hand_trackers: HashMap<u64, HandTrackerRec>,
    face_trackers: HashSet<u64>,
    facial_trackers: HashMap<u64, i32>,
    eye_trackers: HashSet<u64>,
    body_trackers: HashMap<u64, i32>,
    action_set_state: ActionSetState,
    tracking: VecDeque<(i64, EyeViews)>,
    /// Eye-level yaw-only origin captured on the first non-identity head pose for `LOCAL` space.
    local_origin: Option<balvr_common::Pose>,
    last_input: HashMap<(u64, u64), (f32, f32, i64)>,
    synced_inputs: HashMap<(u64, u64), SyncedInput>,
    color_space: i32,
    simultaneous_hands_active: bool,
}

impl SessionRec {
    fn new(device: SessionDevice, refresh_hz: f32) -> Self {
        Self {
            device,
            phase: SessionPhase::Idle,
            frame_period: Duration::from_nanos((1_000_000_000.0 / refresh_hz.max(1.0)) as u64),
            wait_timer: Arc::new(WaitTimer::new()),
            spaces: HashMap::new(),
            swapchains: HashMap::new(),
            hand_trackers: HashMap::new(),
            face_trackers: HashSet::new(),
            facial_trackers: HashMap::new(),
            eye_trackers: HashSet::new(),
            body_trackers: HashMap::new(),
            action_set_state: ActionSetState::Detached,
            tracking: VecDeque::with_capacity(TRACKING_HISTORY_CAPACITY),
            local_origin: None,
            last_input: HashMap::new(),
            synced_inputs: HashMap::new(),
            color_space: xr::COLOR_SPACE_REC709_FB,
            simultaneous_hands_active: true,
        }
    }
}

const TRACKING_HISTORY_CAPACITY: usize = 32;

#[derive(Clone, Copy)]
struct TrackedMotion {
    pose: PoseMsg,
    linear_vel: Vec3,
    angular_vel: Vec3,
}

impl TrackedMotion {
    fn from_msg(pose: PoseMsg, linear_vel: [f32; 3], angular_vel: [f32; 3]) -> Option<Self> {
        pose.valid.then(|| Self {
            pose,
            linear_vel: Vec3::from_array(linear_vel),
            angular_vel: Vec3::from_array(angular_vel),
        })
    }
}

#[derive(Clone, Copy)]
struct GazeSample {
    pose: PoseMsg,
    /// Runtime time the current gaze arrived. The pipe carries no sample time; the head pose that
    /// comes with the gaze is treated as sampled now in the same way.
    time: i64,
}

struct Runtime {
    /// Pipe to the compositor. Clone the `Arc` and drop the runtime lock before any call that
    /// waits, so the render thread can still release swapchain images.
    link: Arc<Mutex<CompositorLink>>,
    session: Option<SessionRec>,
    action_sets: HashSet<u64>,
    action_set_priorities: HashMap<u64, u32>,
    actions: HashMap<u64, ActionRec>,
    paths: HashMap<u64, String>,
    path_by_string: HashMap<String, u64>,
    next_id: u64,
    events: VecDeque<RuntimeEvent>,
    qpc_origin: i64,
    qpc_freq: i64,
    eye_w: u32,
    eye_h: u32,
    adapter_luid: u64,
    refresh_hz: f32,
    offered_refresh_rates: Vec<f32>,
    bindings: Vec<Binding>,
    dpad_bindings: Vec<DpadBindingConfig>,
    analog_thresholds: Vec<AnalogThresholdConfig>,
    cached_left_profile: Option<u64>,
    cached_right_profile: Option<u64>,
    grip: [Option<TrackedMotion>; 2],
    aim: [Option<TrackedMotion>; 2],
    /// OpenXR runtime time (nanoseconds) that the latest controller poses are already predicted to.
    controllers_target_time: i64,
    left_skeleton: Option<[PoseMsg; 26]>,
    right_skeleton: Option<[PoseMsg; 26]>,
    prev_left_skeleton: Option<[PoseMsg; 26]>,
    prev_right_skeleton: Option<[PoseMsg; 26]>,
    prev_skeleton_time: i64,
    curr_skeleton_time: i64,
    enabled_extensions: HashSet<String>,
    graphics_requirements_queried: bool,
    /// `VkInstance` recorded from `xrCreateVulkanInstanceKHR` or `xrGetVulkanGraphicsDevice{,2}KHR`
    /// so `xrCreateVulkanDeviceKHR` can resolve `vkCreateDevice` with a non-null `VkInstance`.
    vulkan_instance: Option<usize>,
    /// The compositor may give games the eye gaze.
    eye_gaze_supported: bool,
    face_tracking_supported: bool,
    body_tracking_supported: bool,
    passthrough_supported: bool,
    /// In the head's tracking space, -Z along the gaze. `None` while the eyes are closed or
    /// untracked.
    gaze: Option<GazeSample>,
    eyes_social: [PoseMsg; 2],
    face_expressions: FaceExpressionsMsg,
    body_skeleton: Option<BodySkeletonMsg>,
    vive_trackers: Vec<ViveTrackerRec>,
    vive_tracker_event_storage: Vec<Box<xr::ViveTrackerPathsHTCX>>,
    play_area_bounds: Option<[f32; 2]>,
    user_present: bool,
    last_recenter_epoch: u64,
    debug_utils: DebugUtilsState,
    buttons: HashMap<u64, f32>,
    sync_keys: HashSet<(u64, u64)>,
    logged_extra_layers: bool,
}

pub type GetInstanceProcAddr = unsafe extern "system" fn(
    instance: xr::Instance,
    name: *const c_char,
    function: *mut Option<xr::pfn::VoidFunction>,
) -> xr::Result;

#[repr(C)]
pub struct NegotiateLoaderInfo {
    pub struct_type: u32,
    pub struct_version: u32,
    pub struct_size: usize,
    pub min_interface_version: u32,
    pub max_interface_version: u32,
    pub min_api_version: u64,
    pub max_api_version: u64,
}

#[repr(C)]
pub struct NegotiateRuntimeRequest {
    pub struct_type: u32,
    pub struct_version: u32,
    pub struct_size: usize,
    pub runtime_interface_version: u32,
    pub runtime_api_version: u64,
    pub get_instance_proc_addr: Option<GetInstanceProcAddr>,
}

const LOADER_INFO: u32 = 1;
const RUNTIME_REQUEST: u32 = 3;
const LOADER_INFO_VERSION: u32 = 1;
const RUNTIME_INFO_VERSION: u32 = 1;
const LOADER_RUNTIME_VERSION: u32 = 1;

pub unsafe extern "system" fn xr_negotiate_loader_runtime_interface(
    loader_info: *const NegotiateLoaderInfo,
    runtime_request: *mut NegotiateRuntimeRequest,
) -> xr::Result {
    if loader_info.is_null() || runtime_request.is_null() {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }
    let loader_info = unsafe { &*loader_info };
    let runtime_request = unsafe { &mut *runtime_request };
    if loader_info.struct_type != LOADER_INFO
        || loader_info.struct_version != LOADER_INFO_VERSION
        || loader_info.struct_size != size_of::<NegotiateLoaderInfo>()
        || runtime_request.struct_type != RUNTIME_REQUEST
        || runtime_request.struct_version != RUNTIME_INFO_VERSION
        || runtime_request.struct_size != size_of::<NegotiateRuntimeRequest>()
    {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }
    let supported_major = 1u32;
    if supported_major > loader_info.max_interface_version
        || supported_major < loader_info.min_interface_version
    {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }
    runtime_request.get_instance_proc_addr = Some(xr_get_instance_proc_addr);
    runtime_request.runtime_interface_version = LOADER_RUNTIME_VERSION;
    runtime_request.runtime_api_version = xr::Version::from_raw(xr::CURRENT_API_VERSION).into_raw();
    xr::Result::SUCCESS
}

pub unsafe extern "system" fn xr_get_instance_proc_addr(
    instance: xr::Instance,
    name: *const c_char,
    function: *mut Option<xr::pfn::VoidFunction>,
) -> xr::Result {
    if name.is_null() || function.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    unsafe { *function = None };
    let Ok(name) = unsafe { CStr::from_ptr(name) }.to_str() else {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    };
    let global = matches!(
        name,
        "xrEnumerateInstanceExtensionProperties"
            | "xrEnumerateApiLayerProperties"
            | "xrCreateInstance"
    );
    if instance.into_raw() == 0 && !global {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    if instance.into_raw() != 0 && instance.into_raw() != INSTANCE_ID && !global {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    let Some(ptr) = lookup(name) else {
        return xr::Result::ERROR_FUNCTION_UNSUPPORTED;
    };
    unsafe { *function = Some(ptr) };
    xr::Result::SUCCESS
}

fn lookup(name: &str) -> Option<xr::pfn::VoidFunction> {
    let ptr = match name {
        "xrEnumerateInstanceExtensionProperties" => {
            xr_enumerate_instance_extension_properties as *const ()
        }
        "xrEnumerateApiLayerProperties" => xr_enumerate_api_layer_properties as *const (),
        "xrCreateInstance" => xr_create_instance as *const (),
        "xrDestroyInstance" => xr_destroy_instance as *const (),
        "xrGetInstanceProperties" => xr_get_instance_properties as *const (),
        "xrGetInstanceProcAddr" => xr_get_instance_proc_addr as *const (),
        "xrResultToString" => xr_result_to_string as *const (),
        "xrStructureTypeToString" => xr_structure_type_to_string as *const (),
        "xrGetSystem" => xr_get_system as *const (),
        "xrGetSystemProperties" => xr_get_system_properties as *const (),
        "xrEnumerateViewConfigurations" => xr_enumerate_view_configurations as *const (),
        "xrGetViewConfigurationProperties" => xr_get_view_configuration_properties as *const (),
        "xrEnumerateViewConfigurationViews" => xr_enumerate_view_configuration_views as *const (),
        "xrEnumerateEnvironmentBlendModes" => xr_enumerate_environment_blend_modes as *const (),
        "xrCreateSession" => xr_create_session as *const (),
        "xrDestroySession" => xr_destroy_session as *const (),
        "xrBeginSession" => xr_begin_session as *const (),
        "xrEndSession" => xr_end_session as *const (),
        "xrRequestExitSession" => xr_request_exit_session as *const (),
        "xrPollEvent" => xr_poll_event as *const (),
        "xrLocateViews" => xr_locate_views as *const (),
        "xrEnumerateReferenceSpaces" => xr_enumerate_reference_spaces as *const (),
        "xrCreateReferenceSpace" => xr_create_reference_space as *const (),
        "xrGetReferenceSpaceBoundsRect" => xr_get_reference_space_bounds_rect as *const (),
        "xrCreateActionSpace" => xr_create_action_space as *const (),
        "xrLocateSpace" => xr_locate_space as *const (),
        "xrDestroySpace" => xr_destroy_space as *const (),
        "xrEnumerateSwapchainFormats" => xr_enumerate_swapchain_formats as *const (),
        "xrCreateSwapchain" => xr_create_swapchain as *const (),
        "xrDestroySwapchain" => xr_destroy_swapchain as *const (),
        "xrEnumerateSwapchainImages" => xr_enumerate_swapchain_images as *const (),
        "xrAcquireSwapchainImage" => xr_acquire_swapchain_image as *const (),
        "xrWaitSwapchainImage" => xr_wait_swapchain_image as *const (),
        "xrReleaseSwapchainImage" => xr_release_swapchain_image as *const (),
        "xrWaitFrame" => xr_wait_frame as *const (),
        "xrBeginFrame" => xr_begin_frame as *const (),
        "xrEndFrame" => xr_end_frame as *const (),
        "xrStringToPath" => xr_string_to_path as *const (),
        "xrPathToString" => xr_path_to_string as *const (),
        "xrCreateActionSet" => xr_create_action_set as *const (),
        "xrDestroyActionSet" => xr_destroy_action_set as *const (),
        "xrCreateAction" => xr_create_action as *const (),
        "xrDestroyAction" => xr_destroy_action as *const (),
        "xrSuggestInteractionProfileBindings" => {
            xr_suggest_interaction_profile_bindings as *const ()
        }
        "xrAttachSessionActionSets" => xr_attach_session_action_sets as *const (),
        "xrGetCurrentInteractionProfile" => xr_get_current_interaction_profile as *const (),
        "xrSyncActions" => xr_sync_actions as *const (),
        "xrGetActionStateBoolean" => xr_get_action_state_boolean as *const (),
        "xrGetActionStateFloat" => xr_get_action_state_float as *const (),
        "xrGetActionStateVector2f" => xr_get_action_state_vector2f as *const (),
        "xrGetActionStatePose" => xr_get_action_state_pose as *const (),
        "xrEnumerateBoundSourcesForAction" => xr_enumerate_bound_sources_for_action as *const (),
        "xrGetInputSourceLocalizedName" => xr_get_input_source_localized_name as *const (),
        "xrApplyHapticFeedback" => xr_apply_haptic_feedback as *const (),
        "xrStopHapticFeedback" => xr_stop_haptic_feedback as *const (),
        "xrGetD3D11GraphicsRequirementsKHR" => xr_get_d3d11_graphics_requirements_khr as *const (),
        "xrGetD3D12GraphicsRequirementsKHR" => xr_get_d3d12_graphics_requirements_khr as *const (),
        "xrConvertWin32PerformanceCounterToTimeKHR" => {
            xr_convert_win32_performance_counter_to_time_khr as *const ()
        }
        "xrConvertTimeToWin32PerformanceCounterKHR" => {
            xr_convert_time_to_win32_performance_counter_khr as *const ()
        }
        "xrGetVisibilityMaskKHR" => xr_get_visibility_mask_khr as *const (),
        "xrEnumerateDisplayRefreshRatesFB" => xr_enumerate_display_refresh_rates_fb as *const (),
        "xrGetDisplayRefreshRateFB" => xr_get_display_refresh_rate_fb as *const (),
        "xrRequestDisplayRefreshRateFB" => xr_request_display_refresh_rate_fb as *const (),
        "xrCreateHandTrackerEXT" => xr_create_hand_tracker_ext as *const (),
        "xrDestroyHandTrackerEXT" => xr_destroy_hand_tracker_ext as *const (),
        "xrLocateHandJointsEXT" => xr_locate_hand_joints_ext as *const (),
        // OpenXR 1.1 / XR_KHR_locate_spaces
        "xrLocateSpaces" | "xrLocateSpacesKHR" => xr_locate_spaces as *const (),
        // Vulkan & OpenGL graphics APIs
        "xrGetVulkanInstanceExtensionsKHR" => xr_get_vulkan_instance_extensions_khr as *const (),
        "xrGetVulkanDeviceExtensionsKHR" => xr_get_vulkan_device_extensions_khr as *const (),
        "xrGetVulkanGraphicsDeviceKHR" => xr_get_vulkan_graphics_device_khr as *const (),
        "xrGetVulkanGraphicsRequirementsKHR" | "xrGetVulkanGraphicsRequirements2KHR" => {
            xr_get_vulkan_graphics_requirements_khr as *const ()
        }
        "xrCreateVulkanInstanceKHR" => xr_create_vulkan_instance_khr as *const (),
        "xrGetVulkanGraphicsDevice2KHR" => xr_get_vulkan_graphics_device2_khr as *const (),
        "xrCreateVulkanDeviceKHR" => xr_create_vulkan_device_khr as *const (),
        "xrGetOpenGLGraphicsRequirementsKHR" => {
            xr_get_opengl_graphics_requirements_khr as *const ()
        }
        // Color space
        "xrEnumerateColorSpacesFB" => xr_enumerate_color_spaces_fb as *const (),
        "xrSetColorSpaceFB" => xr_set_color_space_fb as *const (),
        // Debug utils
        "xrSetDebugUtilsObjectNameEXT" => xr_set_debug_utils_object_name_ext as *const (),
        "xrCreateDebugUtilsMessengerEXT" => xr_create_debug_utils_messenger_ext as *const (),
        "xrDestroyDebugUtilsMessengerEXT" => xr_destroy_debug_utils_messenger_ext as *const (),
        "xrSubmitDebugUtilsMessageEXT" => xr_submit_debug_utils_message_ext as *const (),
        "xrSessionBeginDebugUtilsLabelRegionEXT" => {
            xr_session_begin_debug_utils_label_region_ext as *const ()
        }
        "xrSessionEndDebugUtilsLabelRegionEXT" => {
            xr_session_end_debug_utils_label_region_ext as *const ()
        }
        "xrSessionInsertDebugUtilsLabelEXT" => xr_session_insert_debug_utils_label_ext as *const (),
        // Simultaneous hands & controllers
        "xrResumeSimultaneousHandsAndControllersTrackingMETA" => {
            xr_resume_simultaneous_hands_and_controllers_meta as *const ()
        }
        "xrPauseSimultaneousHandsAndControllersTrackingMETA" => {
            xr_pause_simultaneous_hands_and_controllers_meta as *const ()
        }
        // Vive tracker
        "xrEnumerateViveTrackerPathsHTCX" => xr_enumerate_vive_tracker_paths_htcx as *const (),
        // Face, facial, social eye, & body tracking
        "xrCreateFaceTracker2FB" => xr_create_face_tracker2_fb as *const (),
        "xrDestroyFaceTracker2FB" => xr_destroy_face_tracker2_fb as *const (),
        "xrGetFaceExpressionWeights2FB" => xr_get_face_expression_weights2_fb as *const (),
        "xrCreateFacialTrackerHTC" => xr_create_facial_tracker_htc as *const (),
        "xrDestroyFacialTrackerHTC" => xr_destroy_facial_tracker_htc as *const (),
        "xrGetFacialExpressionsHTC" => xr_get_facial_expressions_htc as *const (),
        "xrCreateEyeTrackerFB" => xr_create_eye_tracker_fb as *const (),
        "xrDestroyEyeTrackerFB" => xr_destroy_eye_tracker_fb as *const (),
        "xrGetEyeGazesFB" => xr_get_eye_gazes_fb as *const (),
        "xrCreateBodyTrackerFB" => xr_create_body_tracker_fb as *const (),
        "xrDestroyBodyTrackerFB" => xr_destroy_body_tracker_fb as *const (),
        "xrLocateBodyJointsFB" => xr_locate_body_joints_fb as *const (),
        "xrGetBodySkeletonFB" => xr_get_body_skeleton_fb as *const (),
        _ => return None,
    };
    // SAFETY: every entry is an `extern "system"` function; the loader casts it back to the
    // signature named by `name` before calling it.
    Some(unsafe { std::mem::transmute::<*const (), xr::pfn::VoidFunction>(ptr) })
}

fn with_runtime<T>(f: impl FnOnce(&mut Runtime) -> T) -> Result<T, xr::Result> {
    let mut guard = runtime().lock().unwrap_or_else(|error| error.into_inner());
    let Some(runtime) = guard.as_mut() else {
        return Err(xr::Result::ERROR_HANDLE_INVALID);
    };
    Ok(f(runtime))
}

fn qpc_freq() -> i64 {
    unsafe {
        let mut freq = 0;
        windows::Win32::System::Performance::QueryPerformanceFrequency(&mut freq).ok();
        freq.max(1)
    }
}

fn qpc_now() -> i64 {
    unsafe {
        let mut counter = 0;
        windows::Win32::System::Performance::QueryPerformanceCounter(&mut counter).ok();
        counter
    }
}

fn write_array(dst: &mut [c_char], text: &str) {
    let bytes = text.as_bytes();
    let n = bytes.len().min(dst.len().saturating_sub(1));
    for (slot, byte) in dst.iter_mut().zip(bytes.iter().take(n)) {
        *slot = *byte as c_char;
    }
    if let Some(slot) = dst.get_mut(n) {
        *slot = 0;
    }
}

const EXTENSIONS: &[(&str, u32)] = &[
    // Graphics APIs
    (D3D11_EXTENSION, 9),
    (D3D12_EXTENSION, 9),
    (VULKAN_EXTENSION, 8),
    (VULKAN2_EXTENSION, 2),
    (OPENGL_EXTENSION, 10),
    (HEADLESS_EXTENSION, 2),
    ("XR_KHR_swapchain_usage_input_attachment_bit", 3),
    // Timing, Core 1.1, & Spaces
    ("XR_KHR_win32_convert_performance_counter_time", 1),
    ("XR_KHR_locate_spaces", 1),
    ("XR_KHR_maintenance1", 1),
    ("XR_EXT_local_floor", 1),
    ("XR_EXT_uuid", 1),
    ("XR_MSFT_unbounded_reference_space", 1),
    // Composition & Rendering
    ("XR_KHR_composition_layer_depth", 6),
    ("XR_KHR_composition_layer_cylinder", 4),
    ("XR_KHR_composition_layer_equirect", 3),
    ("XR_KHR_composition_layer_equirect2", 1),
    ("XR_KHR_composition_layer_cube", 8),
    ("XR_KHR_composition_layer_color_scale_bias", 5),
    ("XR_FB_composition_layer_alpha_blend", 2),
    ("XR_FB_composition_layer_image_layout", 1),
    ("XR_EXT_composition_layer_inverted_alpha", 1),
    ("XR_KHR_visibility_mask", 2),
    ("XR_FB_display_refresh_rate", 1),
    ("XR_FB_color_space", 3),
    // Input, Controllers, Presence, & Trackers
    ("XR_BD_controller_interaction", 2),
    ("XR_EXT_palm_pose", 3),
    ("XR_META_touch_controller_plus", 1),
    ("XR_FB_touch_controller_pro", 1),
    ("XR_FB_touch_controller_proximity", 1),
    ("XR_EXT_dpad_binding", 1),
    ("XR_KHR_binding_modification", 1),
    ("XR_VALVE_analog_threshold", 2),
    ("XR_EXT_active_action_set_priority", 1),
    ("XR_EXT_user_presence", 1),
    ("XR_EXT_hp_mixed_reality_controller", 1),
    ("XR_EXT_samsung_odyssey_controller", 1),
    ("XR_HTC_vive_cosmos_controller_interaction", 1),
    ("XR_HTC_vive_focus3_controller_interaction", 2),
    ("XR_ML_ml2_controller_interaction", 1),
    ("XR_HTCX_vive_tracker_interaction", 3),
    // Hand Tracking & Hand Interaction
    (HAND_TRACKING_EXTENSION, 4),
    ("XR_EXT_hand_interaction", 1),
    ("XR_MSFT_hand_interaction", 1),
    ("XR_EXT_hand_tracking_data_source", 1),
    ("XR_FB_hand_tracking_aim", 2),
    ("XR_EXT_hand_joints_motion_range", 1),
    ("XR_META_simultaneous_hands_and_controllers", 1),
    // Eye, Face, & Body Tracking
    (EYE_GAZE_EXTENSION, 2),
    ("XR_FB_eye_tracking_social", 1),
    ("XR_FB_face_tracking2", 1),
    ("XR_HTC_facial_tracking", 3),
    ("XR_FB_body_tracking", 1),
    ("XR_META_body_tracking_full_body", 1),
    // Diagnostics
    ("XR_EXT_debug_utils", 5),
];

const D3D11_EXTENSION: &str = "XR_KHR_D3D11_enable";
const D3D12_EXTENSION: &str = "XR_KHR_D3D12_enable";
const VULKAN_EXTENSION: &str = "XR_KHR_vulkan_enable";
const VULKAN2_EXTENSION: &str = "XR_KHR_vulkan_enable2";
const OPENGL_EXTENSION: &str = "XR_KHR_opengl_enable";
const HEADLESS_EXTENSION: &str = "XR_MND_headless";
const EYE_GAZE_EXTENSION: &str = "XR_EXT_eye_gaze_interaction";
const HAND_TRACKING_EXTENSION: &str = "XR_EXT_hand_tracking";
const EYE_GAZE_PROFILE: &str = "/interaction_profiles/ext/eye_gaze_interaction";
const EYES_USER_PATH: &str = "/user/eyes_ext";

fn is_gaze_path(path: &str) -> bool {
    path.starts_with(EYES_USER_PATH)
}

fn extension_supported(name: &str) -> bool {
    EXTENSIONS.iter().any(|(supported, _)| *supported == name)
}

unsafe extern "system" fn xr_enumerate_instance_extension_properties(
    _layer_name: *const c_char,
    capacity: u32,
    count: *mut u32,
    properties: *mut xr::ExtensionProperties,
) -> xr::Result {
    if count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    unsafe { *count = EXTENSIONS.len() as u32 };
    if capacity == 0 || properties.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < EXTENSIONS.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    for (index, (name, version)) in EXTENSIONS.iter().enumerate() {
        let slot = unsafe { &mut *properties.add(index) };
        slot.ty = xr::StructureType::EXTENSION_PROPERTIES;
        write_array(&mut slot.extension_name, name);
        slot.extension_version = *version;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_enumerate_api_layer_properties(
    _capacity: u32,
    count: *mut u32,
    _properties: *mut xr::ApiLayerProperties,
) -> xr::Result {
    if count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    unsafe { *count = 0 };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_create_instance(
    info: *const xr::InstanceCreateInfo,
    instance: *mut xr::Instance,
) -> xr::Result {
    if info.is_null() || instance.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    if info.ty != xr::StructureType::INSTANCE_CREATE_INFO {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let requested = xr::Version::from_raw(info.application_info.api_version.into_raw());
    if requested.major() != 1 {
        return xr::Result::ERROR_API_VERSION_UNSUPPORTED;
    }
    let mut enabled_extensions = HashSet::new();
    if info.enabled_extension_count > 0 {
        if info.enabled_extension_names.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
        for index in 0..info.enabled_extension_count {
            let name_ptr = unsafe { *info.enabled_extension_names.add(index as usize) };
            if name_ptr.is_null() {
                return xr::Result::ERROR_VALIDATION_FAILURE;
            }
            let Ok(name) = unsafe { CStr::from_ptr(name_ptr) }.to_str() else {
                return xr::Result::ERROR_EXTENSION_NOT_PRESENT;
            };
            if !extension_supported(name) {
                return xr::Result::ERROR_EXTENSION_NOT_PRESENT;
            }
            enabled_extensions.insert(name.to_owned());
        }
    }
    // Display and input startup both call xrCreateInstance. The second must not open another
    // pipe or launch another compositor.
    static CREATE_INSTANCE: Mutex<()> = Mutex::new(());
    let _create = CREATE_INSTANCE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if runtime()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_some()
    {
        return xr::Result::ERROR_LIMIT_REACHED;
    }
    let link = match CompositorLink::connect() {
        Ok(link) => link,
        Err(error) => {
            eprintln!("BALVR OpenXR: {error}");
            return xr::Result::ERROR_RUNTIME_UNAVAILABLE;
        }
    };
    let link_eye_gaze = link.ack.eye_gaze;
    let link_face_tracking = link.ack.face_tracking;
    let link_body_tracking = link.ack.body_tracking;
    let link_passthrough = link.ack.passthrough;
    let offered_refresh_rates = if link.ack.offered_refresh_rates.is_empty() {
        vec![link.ack.refresh_hz.max(1.0)]
    } else {
        link.ack.offered_refresh_rates.clone()
    };
    let mut guard = runtime().lock().unwrap_or_else(|error| error.into_inner());
    if guard.is_some() {
        return xr::Result::ERROR_LIMIT_REACHED;
    }
    *guard = Some(Runtime {
        eye_w: link.ack.eye_w.max(1),
        eye_h: link.ack.eye_h.max(1),
        adapter_luid: link.ack.adapter_luid,
        refresh_hz: link.ack.refresh_hz,
        offered_refresh_rates,
        link: Arc::new(Mutex::new(link)),
        session: None,
        action_sets: HashSet::new(),
        action_set_priorities: HashMap::new(),
        actions: HashMap::new(),
        paths: HashMap::new(),
        path_by_string: HashMap::new(),
        next_id: 10,
        events: VecDeque::new(),
        qpc_origin: qpc_now(),
        qpc_freq: qpc_freq(),
        bindings: Vec::new(),
        dpad_bindings: Vec::new(),
        analog_thresholds: Vec::new(),
        cached_left_profile: None,
        cached_right_profile: None,
        grip: [None; 2],
        aim: [None; 2],
        controllers_target_time: 0,
        left_skeleton: None,
        right_skeleton: None,
        prev_left_skeleton: None,
        prev_right_skeleton: None,
        prev_skeleton_time: 0,
        curr_skeleton_time: 0,
        enabled_extensions,
        graphics_requirements_queried: false,
        vulkan_instance: None,
        eye_gaze_supported: link_eye_gaze,
        face_tracking_supported: link_face_tracking,
        body_tracking_supported: link_body_tracking,
        passthrough_supported: link_passthrough,
        gaze: None,
        eyes_social: [PoseMsg::INVALID; 2],
        face_expressions: FaceExpressionsMsg::default(),
        body_skeleton: None,
        vive_trackers: Vec::new(),
        vive_tracker_event_storage: Vec::new(),
        play_area_bounds: None,
        user_present: true,
        last_recenter_epoch: 0,
        debug_utils: DebugUtilsState::default(),
        buttons: HashMap::new(),
        sync_keys: HashSet::new(),
        logged_extra_layers: false,
    });
    unsafe { *instance = xr::Instance::from_raw(INSTANCE_ID) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_destroy_instance(instance: xr::Instance) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    let link = {
        let guard = runtime().lock().unwrap_or_else(|error| error.into_inner());
        guard.as_ref().map(|runtime| Arc::clone(&runtime.link))
    };
    if let Some(link) = link {
        link.lock()
            .unwrap_or_else(|error| error.into_inner())
            .shutdown()
            .ok();
    }
    *runtime().lock().unwrap_or_else(|error| error.into_inner()) = None;
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_instance_properties(
    instance: xr::Instance,
    properties: *mut xr::InstanceProperties,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || properties.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let properties = unsafe { &mut *properties };
    properties.ty = xr::StructureType::INSTANCE_PROPERTIES;
    write_array(&mut properties.runtime_name, "BALVR OpenXR");
    properties.runtime_version = xr::Version::from_raw(xr::CURRENT_API_VERSION);
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_result_to_string(
    _instance: xr::Instance,
    result: xr::Result,
    buffer: *mut c_char,
) -> xr::Result {
    if buffer.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let fallback;
    let text = match result.to_xr_string() {
        Some(name) => name,
        None => {
            fallback = if result.0 >= 0 {
                format!("XR_UNKNOWN_SUCCESS_{}", result.0)
            } else {
                format!("XR_UNKNOWN_FAILURE_{}", result.0)
            };
            &fallback
        }
    };
    // XR_MAX_RESULT_STRING_SIZE is 64
    let mut small = [0 as c_char; 64];
    write_array(&mut small, text);
    unsafe { std::ptr::copy_nonoverlapping(small.as_ptr(), buffer, small.len()) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_structure_type_to_string(
    _instance: xr::Instance,
    ty: xr::StructureType,
    buffer: *mut c_char,
) -> xr::Result {
    if buffer.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let fallback;
    let text = match ty.to_xr_string() {
        Some(name) => name,
        None => {
            fallback = format!("XR_UNKNOWN_STRUCTURE_TYPE_{}", ty.0);
            &fallback
        }
    };
    let mut small = [0 as c_char; 64];
    write_array(&mut small, text);
    unsafe { std::ptr::copy_nonoverlapping(small.as_ptr(), buffer, small.len()) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_system(
    instance: xr::Instance,
    info: *const xr::SystemGetInfo,
    system_id: *mut xr::SystemId,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || info.is_null() || system_id.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    if info.form_factor != xr::FormFactor::HEAD_MOUNTED_DISPLAY {
        return xr::Result::ERROR_FORM_FACTOR_UNAVAILABLE;
    }
    unsafe { *system_id = xr::SystemId::from_raw(1) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_system_properties(
    instance: xr::Instance,
    system_id: xr::SystemId,
    properties: *mut xr::SystemProperties,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || properties.is_null() || system_id.into_raw() != 1 {
        return xr::Result::ERROR_SYSTEM_INVALID;
    }
    let properties = unsafe { &mut *properties };
    properties.ty = xr::StructureType::SYSTEM_PROPERTIES;
    properties.system_id = system_id;
    properties.vendor_id = 0x4241_4C56;
    write_array(&mut properties.system_name, "BALVR");
    properties.graphics_properties.max_swapchain_image_width = 8192;
    properties.graphics_properties.max_swapchain_image_height = 8192;
    properties.graphics_properties.max_layer_count = 16;
    properties.tracking_properties.orientation_tracking = xr::TRUE;
    properties.tracking_properties.position_tracking = xr::TRUE;
    let (
        supports_gaze,
        supports_hand_tracking,
        supports_face,
        supports_body,
        supports_user_presence,
        supports_simultaneous,
        color_space,
    ) = with_runtime(|runtime| {
        (
            runtime.gaze_available(),
            runtime.has_ext(HAND_TRACKING_EXTENSION),
            runtime.face_tracking_supported,
            runtime.body_tracking_supported,
            runtime.has_ext("XR_EXT_user_presence"),
            runtime.has_ext("XR_META_simultaneous_hands_and_controllers"),
            runtime
                .session
                .as_ref()
                .map_or(xr::COLOR_SPACE_REC709_FB, |s| s.color_space),
        )
    })
    .unwrap_or((
        false,
        false,
        false,
        false,
        false,
        false,
        xr::COLOR_SPACE_REC709_FB,
    ));
    let mut next = properties.next as *mut xr::BaseOutStructure;
    while !next.is_null() {
        let structure = unsafe { &mut *next };
        if structure.ty == xr::StructureType::SYSTEM_EYE_GAZE_INTERACTION_PROPERTIES_EXT {
            let gaze = unsafe { &mut *(next as *mut xr::SystemEyeGazeInteractionPropertiesEXT) };
            gaze.supports_eye_gaze_interaction = if supports_gaze { xr::TRUE } else { xr::FALSE };
        } else if structure.ty == xr::StructureType::SYSTEM_HAND_TRACKING_PROPERTIES_EXT {
            let hand = unsafe { &mut *(next as *mut xr::SystemHandTrackingPropertiesEXT) };
            hand.supports_hand_tracking = if supports_hand_tracking {
                xr::TRUE
            } else {
                xr::FALSE
            };
        } else if structure.ty == xr::StructureType::SYSTEM_USER_PRESENCE_PROPERTIES_EXT {
            let pres = unsafe { &mut *(next as *mut xr::SystemUserPresencePropertiesEXT) };
            pres.supports_user_presence = if supports_user_presence {
                xr::TRUE
            } else {
                xr::FALSE
            };
        } else if structure.ty == xr::StructureType::SYSTEM_COLOR_SPACE_PROPERTIES_FB {
            let cs = unsafe { &mut *(next as *mut xr::SystemColorSpacePropertiesFB) };
            cs.color_space = color_space;
        } else if structure.ty
            == xr::StructureType::SYSTEM_SIMULTANEOUS_HANDS_AND_CONTROLLERS_PROPERTIES_META
        {
            let sim = unsafe {
                &mut *(next as *mut xr::SystemSimultaneousHandsAndControllersPropertiesMETA)
            };
            sim.supports_simultaneous_hands_and_controllers = if supports_simultaneous {
                xr::TRUE
            } else {
                xr::FALSE
            };
        } else if structure.ty == xr::StructureType::SYSTEM_FACE_TRACKING_PROPERTIES2_FB {
            let face = unsafe { &mut *(next as *mut xr::SystemFaceTrackingProperties2FB) };
            face.supports_visual_face_tracking = if supports_face { xr::TRUE } else { xr::FALSE };
            face.supports_audio_face_tracking = xr::FALSE;
        } else if structure.ty == xr::StructureType::SYSTEM_FACIAL_TRACKING_PROPERTIES_HTC {
            let htc = unsafe { &mut *(next as *mut xr::SystemFacialTrackingPropertiesHTC) };
            htc.support_eye_facial_tracking = if supports_face { xr::TRUE } else { xr::FALSE };
            htc.support_lip_facial_tracking = if supports_face { xr::TRUE } else { xr::FALSE };
        } else if structure.ty == xr::StructureType::SYSTEM_EYE_TRACKING_PROPERTIES_FB {
            let eye = unsafe { &mut *(next as *mut xr::SystemEyeTrackingPropertiesFB) };
            eye.supports_eye_tracking = if supports_gaze { xr::TRUE } else { xr::FALSE };
        } else if structure.ty == xr::StructureType::SYSTEM_BODY_TRACKING_PROPERTIES_FB {
            let body = unsafe { &mut *(next as *mut xr::SystemBodyTrackingPropertiesFB) };
            body.supports_body_tracking = if supports_body { xr::TRUE } else { xr::FALSE };
        }
        next = structure.next;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_enumerate_view_configurations(
    instance: xr::Instance,
    system_id: xr::SystemId,
    capacity: u32,
    count: *mut u32,
    configs: *mut xr::ViewConfigurationType,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    unsafe { *count = 1 };
    if capacity == 0 || configs.is_null() {
        return xr::Result::SUCCESS;
    }
    unsafe { *configs = xr::ViewConfigurationType::PRIMARY_STEREO };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_view_configuration_properties(
    instance: xr::Instance,
    system_id: xr::SystemId,
    view_type: xr::ViewConfigurationType,
    properties: *mut xr::ViewConfigurationProperties,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 || properties.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if view_type != xr::ViewConfigurationType::PRIMARY_STEREO {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    let properties = unsafe { &mut *properties };
    properties.ty = xr::StructureType::VIEW_CONFIGURATION_PROPERTIES;
    properties.view_configuration_type = view_type;
    properties.fov_mutable = xr::FALSE;
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_enumerate_view_configuration_views(
    instance: xr::Instance,
    system_id: xr::SystemId,
    view_type: xr::ViewConfigurationType,
    capacity: u32,
    count: *mut u32,
    views: *mut xr::ViewConfigurationView,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if view_type != xr::ViewConfigurationType::PRIMARY_STEREO {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    unsafe { *count = 2 };
    if capacity == 0 || views.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < 2 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    let (eye_w, eye_h) =
        with_runtime(|runtime| (runtime.eye_w, runtime.eye_h)).unwrap_or((1440, 1584));
    for index in 0..2 {
        let view = unsafe { &mut *views.add(index) };
        view.ty = xr::StructureType::VIEW_CONFIGURATION_VIEW;
        view.recommended_image_rect_width = eye_w;
        view.max_image_rect_width = eye_w.max(4096);
        view.recommended_image_rect_height = eye_h;
        view.max_image_rect_height = eye_h.max(4096);
        view.recommended_swapchain_sample_count = 1;
        view.max_swapchain_sample_count = 4;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_enumerate_environment_blend_modes(
    instance: xr::Instance,
    system_id: xr::SystemId,
    view_type: xr::ViewConfigurationType,
    capacity: u32,
    count: *mut u32,
    modes: *mut xr::EnvironmentBlendMode,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if view_type != xr::ViewConfigurationType::PRIMARY_STEREO {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    let passthrough = with_runtime(|runtime| runtime.passthrough_supported).unwrap_or(false);
    let supported_count = if passthrough { 2u32 } else { 1u32 };
    unsafe { *count = supported_count };
    if capacity == 0 || modes.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < supported_count {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    unsafe {
        *modes = xr::EnvironmentBlendMode::OPAQUE;
        if passthrough {
            *modes.add(1) = xr::EnvironmentBlendMode::ALPHA_BLEND;
        }
    }
    xr::Result::SUCCESS
}

enum GraphicsBinding {
    D3D11(*mut c_void),
    D3D12(*mut c_void, *mut c_void),
    Vulkan(*const xr::GraphicsBindingVulkanKHR),
    OpenGL(*const xr::GraphicsBindingOpenGLWin32KHR),
}

fn find_graphics_binding(next: *const c_void) -> Option<GraphicsBinding> {
    let mut cursor = next;
    while !cursor.is_null() {
        let header = unsafe { &*(cursor as *const xr::BaseInStructure) };
        if header.ty == xr::StructureType::GRAPHICS_BINDING_D3D11_KHR {
            let binding = unsafe { &*(cursor as *const xr::GraphicsBindingD3D11KHR) };
            return Some(GraphicsBinding::D3D11(binding.device));
        }
        if header.ty == xr::StructureType::GRAPHICS_BINDING_D3D12_KHR {
            let binding = unsafe { &*(cursor as *const xr::GraphicsBindingD3D12KHR) };
            return Some(GraphicsBinding::D3D12(binding.device, binding.queue));
        }
        if header.ty == xr::StructureType::GRAPHICS_BINDING_VULKAN_KHR {
            return Some(GraphicsBinding::Vulkan(
                cursor as *const xr::GraphicsBindingVulkanKHR,
            ));
        }
        if header.ty == xr::StructureType::GRAPHICS_BINDING_OPENGL_WIN32_KHR {
            return Some(GraphicsBinding::OpenGL(
                cursor as *const xr::GraphicsBindingOpenGLWin32KHR,
            ));
        }
        cursor = header.next;
    }
    None
}

unsafe extern "system" fn xr_create_session(
    instance: xr::Instance,
    info: *const xr::SessionCreateInfo,
    session: *mut xr::Session,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || info.is_null() || session.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    if info.system_id.into_raw() != 1 {
        return xr::Result::ERROR_SYSTEM_INVALID;
    }
    let binding = find_graphics_binding(info.next);
    let (adapter_luid, headless_enabled, reqs_queried, d3d12_ext, vk_ext, gl_ext) =
        match with_runtime(|runtime| {
            (
                runtime.adapter_luid,
                runtime.has_ext(HEADLESS_EXTENSION),
                runtime.graphics_requirements_queried,
                runtime.has_ext(D3D12_EXTENSION),
                runtime.has_ext(VULKAN_EXTENSION) || runtime.has_ext(VULKAN2_EXTENSION),
                runtime.has_ext(OPENGL_EXTENSION),
            )
        }) {
            Ok(v) => v,
            Err(err) => return err,
        };
    let device = match binding {
        None => {
            if headless_enabled {
                SessionDevice::Headless
            } else {
                return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
            }
        }
        Some(b) => {
            if !reqs_queried {
                return xr::Result::ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING;
            }
            match b {
                GraphicsBinding::D3D11(dev) => match GpuDevice::from_raw(dev) {
                    Some(d) => SessionDevice::D3D11(d),
                    None => return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID,
                },
                GraphicsBinding::D3D12(dev, queue) => {
                    if !d3d12_ext {
                        return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
                    }
                    match D3D12Device::from_raw(dev, queue) {
                        Some(d) => SessionDevice::D3D12(d),
                        None => return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID,
                    }
                }
                GraphicsBinding::Vulkan(ptr) => {
                    if !vk_ext {
                        return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
                    }
                    match VulkanDevice::from_binding(unsafe { &*ptr }, adapter_luid) {
                        Ok(d) => SessionDevice::Vulkan(d),
                        Err(err) => {
                            eprintln!("BALVR OpenXR Vulkan binding failed: {err}");
                            return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
                        }
                    }
                }
                GraphicsBinding::OpenGL(ptr) => {
                    if !gl_ext {
                        return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
                    }
                    match OpenGLDevice::from_binding(unsafe { &*ptr }, adapter_luid) {
                        Ok(d) => SessionDevice::OpenGL(d),
                        Err(err) => {
                            eprintln!("BALVR OpenXR OpenGL binding failed: {err}");
                            return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
                        }
                    }
                }
            }
        }
    };
    let device_luid = device.adapter_luid();
    let result = with_runtime(|runtime| {
        if runtime.session.is_some() {
            return xr::Result::ERROR_LIMIT_REACHED;
        }
        if runtime.adapter_luid != 0
            && let Some(luid) = device_luid
            && luid != runtime.adapter_luid
        {
            eprintln!(
                "BALVR OpenXR: device adapter LUID {luid:#x} does not match compositor LUID {:#x}",
                runtime.adapter_luid
            );
            return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
        }
        runtime.session = Some(SessionRec::new(device, runtime.refresh_hz));
        runtime.push_event(RuntimeEvent::SessionState(xr::SessionState::IDLE));
        runtime.push_event(RuntimeEvent::SessionState(xr::SessionState::READY));
        xr::Result::SUCCESS
    });
    if result == Ok(xr::Result::SUCCESS) {
        unsafe { *session = xr::Session::from_raw(SESSION_ID) };
    }
    result.unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_destroy_session(session: xr::Session) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    let Ok(Some((link, swapchains))) = with_runtime(|runtime| {
        let session = runtime.session.take()?;
        runtime.events.clear();
        runtime.debug_utils.session_labels.clear();
        Some((Arc::clone(&runtime.link), session.swapchains))
    }) else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let mut link = link.lock().unwrap_or_else(|error| error.into_inner());
    for chain in swapchains.into_values() {
        if let Some(handles) = shared_handles(&chain.images)
            && link.release_images(&handles).is_err()
        {
            return xr::Result::ERROR_RUNTIME_FAILURE;
        }
    }
    xr::Result::SUCCESS
}

fn profile_priority(path: &str) -> u32 {
    if path.contains("meta/touch_controller_plus") || path.contains("facebook/touch_controller_pro")
    {
        105
    } else if path.contains("oculus/touch") {
        100
    } else if path.contains("bytedance/pico4") || path.contains("bytedance/pico_neo3") {
        90
    } else if path.contains("valve/index") {
        80
    } else if path.contains("htc/vive_focus3") || path.contains("htc/vive_cosmos") {
        75
    } else if path.contains("htc/vive_tracker") {
        72
    } else if path.contains("htc/vive") {
        70
    } else if path.contains("hp/mixed_reality")
        || path.contains("samsung/odyssey")
        || path.contains("microsoft/motion_controller")
        || path.contains("ml/ml2_controller")
    {
        65
    } else if path.contains("ext/hand_interaction") || path.contains("microsoft/hand_interaction") {
        62
    } else if path.contains("khr/simple") {
        60
    } else {
        50
    }
}

fn scalar_candidate_hashes(path: &str) -> Vec<u64> {
    let hash = balvr_common::hash_string;
    let mut out = Vec::with_capacity(6);
    let mut push_unique = |candidate: &str| {
        let id = hash(candidate);
        if !out.contains(&id) {
            out.push(id);
        }
    };
    push_unique(path);
    push_unique(&format!("{path}/value"));
    push_unique(&format!("{path}/click"));
    if let Some(base) = path.strip_suffix("/click") {
        push_unique(&format!("{base}/value"));
    } else if let Some(base) = path.strip_suffix("/value") {
        push_unique(&format!("{base}/click"));
    }
    if let Some(prefix) = path.strip_suffix("/input/select/click") {
        push_unique(&format!("{prefix}/input/trigger/value"));
        push_unique(&format!("{prefix}/input/trigger/click"));
    } else if path == "/user/hand/right/input/menu/click" {
        push_unique("/user/hand/right/input/system/click");
    }
    out
}

fn pose_from_xr(pose: xr::Posef) -> balvr_common::Pose {
    let q = Quat::from_xyzw(
        pose.orientation.x,
        pose.orientation.y,
        pose.orientation.z,
        pose.orientation.w,
    );
    let orientation = if q.is_finite() && q.length_squared() > f32::EPSILON {
        q.normalize()
    } else {
        Quat::IDENTITY
    };
    let p = Vec3::new(pose.position.x, pose.position.y, pose.position.z);
    let position = if p.is_finite() { p } else { Vec3::ZERO };
    balvr_common::Pose {
        orientation,
        position,
    }
}

fn yaw_only_orientation(q: Quat) -> Quat {
    let forward = q * Vec3::NEG_Z;
    let flat = Vec3::new(forward.x, 0.0, forward.z);
    if flat.length_squared() < 1e-6 {
        return Quat::IDENTITY;
    }
    let yaw = (-flat.x).atan2(-flat.z);
    Quat::from_rotation_y(yaw)
}

fn relative_pose_and_velocity(
    space_pose: balvr_common::Pose,
    space_lin_vel: Vec3,
    space_ang_vel: Vec3,
    base_pose: balvr_common::Pose,
    base_lin_vel: Vec3,
    base_ang_vel: Vec3,
) -> (balvr_common::Pose, Vec3, Vec3) {
    let base_inv = base_pose.inverse();
    let rel_pose = base_inv * space_pose;
    let inv_q = base_inv.orientation;
    let rel_ang = inv_q * (space_ang_vel - base_ang_vel);
    let rel_lin = inv_q
        * (space_lin_vel
            - base_lin_vel
            - base_ang_vel.cross(space_pose.position - base_pose.position));
    (rel_pose, rel_lin, rel_ang)
}

impl Runtime {
    fn active_session(&self) -> Result<&SessionRec, xr::Result> {
        self.session
            .as_ref()
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)
    }

    fn active_session_mut(&mut self) -> Result<&mut SessionRec, xr::Result> {
        self.session
            .as_mut()
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)
    }

    fn tracking_at(&self, display_time: xr::Time) -> EyeViews {
        self.session
            .as_ref()
            .and_then(|session| {
                session
                    .tracking
                    .iter()
                    .rev()
                    .find(|(time, _)| *time == display_time.as_nanos())
                    .or_else(|| session.tracking.back())
            })
            .map_or_else(
                || EyeViews {
                    head: PoseMsg::IDENTITY,
                    head_linear_vel: [0.0; 3],
                    head_angular_vel: [0.0; 3],
                    eyes: [eye_offset(0), eye_offset(1)],
                    fov: [default_fov_angles(); 2],
                    stamp_ns: 0,
                },
                |(_, views)| *views,
            )
    }

    fn qpc_to_time(&self, counter: i64) -> i64 {
        let delta = counter as i128 - self.qpc_origin as i128;
        let freq = (self.qpc_freq.max(1)) as i128;
        ((delta * 1_000_000_000) / freq).clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    fn time_to_qpc(&self, time_ns: i64) -> i64 {
        let ticks = (time_ns as i128 * self.qpc_freq as i128) / 1_000_000_000;
        (self.qpc_origin as i128 + ticks).clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn has_ext(&self, name: &str) -> bool {
        self.enabled_extensions.contains(name)
    }

    fn push_event(&mut self, event: RuntimeEvent) {
        if self.events.len() >= MAX_PENDING_EVENTS {
            if let Some(RuntimeEvent::EventsLost { count }) = self.events.back_mut() {
                *count = count.saturating_add(1);
            } else {
                self.events.pop_back();
                self.events.push_back(RuntimeEvent::EventsLost { count: 1 });
            }
            return;
        }
        self.events.push_back(event);
    }

    fn apply_controllers(&mut self, msg: crate::protocol::ControllersMsg) {
        let now = self.qpc_to_time(qpc_now());
        self.grip = [
            TrackedMotion::from_msg(msg.left, msg.left_linear_vel, msg.left_angular_vel),
            TrackedMotion::from_msg(msg.right, msg.right_linear_vel, msg.right_angular_vel),
        ];
        self.aim = [
            TrackedMotion::from_msg(
                msg.left_aim,
                msg.left_aim_linear_vel,
                msg.left_aim_angular_vel,
            ),
            TrackedMotion::from_msg(
                msg.right_aim,
                msg.right_aim_linear_vel,
                msg.right_aim_angular_vel,
            ),
        ];
        let age_ns = i64::try_from(msg.snapshot_age_ns)
            .unwrap_or(0)
            .clamp(0, 100_000_000);
        let latency_ns = i64::try_from(msg.latency_ns)
            .unwrap_or(0)
            .clamp(0, 250_000_000);
        self.controllers_target_time = now.saturating_sub(age_ns).saturating_add(latency_ns);
        self.prev_left_skeleton = self.left_skeleton;
        self.prev_right_skeleton = self.right_skeleton;
        self.prev_skeleton_time = self.curr_skeleton_time;
        self.curr_skeleton_time = now;
        self.left_skeleton = msg.left_skeleton;
        self.right_skeleton = msg.right_skeleton;
        self.gaze = msg.gaze.valid.then_some(GazeSample {
            pose: msg.gaze,
            time: now,
        });
        self.eyes_social = msg.eyes_social;
        self.face_expressions = FaceExpressionsMsg {
            fb: msg.face_fb,
            arkit52: msg.face_arkit52,
            htc_eye: msg.face_htc_eye,
            htc_lip: msg.face_htc_lip,
        };
        self.body_skeleton = msg.body_joints.map(|joints| BodySkeletonMsg {
            joints,
            confidence: msg.body_confidence,
        });
        if msg.play_area_bounds.is_some() {
            self.play_area_bounds = msg.play_area_bounds;
        }
        if msg.user_present != self.user_present {
            self.user_present = msg.user_present;
            if self.has_ext("XR_EXT_user_presence") {
                self.push_event(RuntimeEvent::UserPresenceChanged {
                    is_present: msg.user_present,
                });
            }
        }
        if msg.recenter_epoch != 0 && msg.recenter_epoch != self.last_recenter_epoch {
            self.last_recenter_epoch = msg.recenter_epoch;
            if let Some(session) = self.session.as_mut() {
                session.local_origin = None;
            }
            for space_type in [
                xr::ReferenceSpaceType::LOCAL,
                xr::ReferenceSpaceType::LOCAL_FLOOR,
                xr::ReferenceSpaceType::STAGE,
            ] {
                self.push_event(RuntimeEvent::ReferenceSpaceChangePending {
                    space_type,
                    change_time: now,
                });
            }
        }
        // Update Vive trackers and emit connected events for newly discovered trackers.
        let prev_count = self.vive_trackers.len();
        let mut next_trackers = Vec::with_capacity(msg.trackers.len());
        for (idx, (role_id, pose, linear_vel, angular_vel)) in msg.trackers.into_iter().enumerate()
        {
            let persistent_path = format!("/devices/htc/vive_tracker_balvr_{idx}");
            let role_path = vive_tracker_role_path(role_id).to_owned();
            if idx >= prev_count && self.has_ext("XR_HTCX_vive_tracker_interaction") {
                let p_id = self.intern_path(&persistent_path);
                let r_id = self.intern_path(&role_path);
                self.push_event(RuntimeEvent::ViveTrackerConnected {
                    persistent_path: p_id,
                    role_path: r_id,
                });
            }
            next_trackers.push(ViveTrackerRec {
                persistent_path,
                role_path,
                pose,
                linear_vel,
                angular_vel,
            });
        }
        self.vive_trackers = next_trackers;
        self.buttons.clear();
        self.buttons.extend(msg.buttons);
    }

    fn gaze_available(&self) -> bool {
        self.has_ext(EYE_GAZE_EXTENSION) && self.eye_gaze_supported
    }

    fn intern_path(&mut self, path: &str) -> u64 {
        if let Some(id) = self.path_by_string.get(path) {
            return *id;
        }
        let id = self.alloc_id();
        self.paths.insert(id, path.to_owned());
        self.path_by_string.insert(path.to_owned(), id);
        id
    }

    /// Chooses the highest-priority interaction profile actually suggested by the app for the
    /// given top-level user path (e.g. `/user/hand/left`).
    fn active_hand_profile(&self, top_level_prefix: &str) -> Option<u64> {
        let mut best: Option<(u32, u64)> = None;
        for binding in &self.bindings {
            if !binding.path.starts_with(top_level_prefix) {
                continue;
            }
            let Some(profile_path) = self.paths.get(&binding.profile) else {
                continue;
            };
            let priority = profile_priority(profile_path);
            if best.is_none_or(|(best_prio, _)| priority > best_prio) {
                best = Some((priority, binding.profile));
            }
        }
        best.map(|(_, profile)| profile)
    }

    fn refresh_active_profiles(&mut self) {
        self.cached_left_profile = self.active_hand_profile("/user/hand/left");
        self.cached_right_profile = self.active_hand_profile("/user/hand/right");
    }

    /// Yields all active bindings matching `(action, subaction)` on the cached active profile(s).
    fn active_bindings(&self, action: u64, subaction: u64) -> impl Iterator<Item = &Binding> {
        let subaction_str = self.paths.get(&subaction).map(String::as_str).unwrap_or("");
        let left_profile = self.cached_left_profile;
        let right_profile = self.cached_right_profile;
        let gaze_available = self.gaze_available();
        self.bindings.iter().filter(move |binding| {
            if binding.action != action {
                return false;
            }
            if !subaction_str.is_empty() && !binding.path.starts_with(subaction_str) {
                return false;
            }
            if is_gaze_path(&binding.path) {
                return gaze_available;
            }
            let preferred = if binding.path.starts_with("/user/hand/left") {
                left_profile
            } else if binding.path.starts_with("/user/hand/right") {
                right_profile
            } else {
                None
            };
            preferred.is_none_or(|p| p == binding.profile)
        })
    }

    fn active_action_set_priority(&self, action: u64, subaction: u64) -> Option<u32> {
        let rec = self.actions.get(&action)?;
        let ActionSetState::Attached { active, .. } = &self.session.as_ref()?.action_set_state
        else {
            return None;
        };
        active
            .iter()
            .filter(|&&(set_id, active_sub, _)| {
                set_id == rec.action_set
                    && (active_sub == 0 || subaction == 0 || active_sub == subaction)
            })
            .map(|&(_, _, prio)| prio)
            .max()
    }

    fn is_action_set_active(&self, action: u64, subaction: u64) -> bool {
        if !self.actions.contains_key(&action) {
            return true;
        }
        self.active_action_set_priority(action, subaction).is_some()
    }

    fn scalar(&self, binding: &Binding) -> f32 {
        // Virtual D-pad binding (`XR_EXT_dpad_binding`)
        if let Some((base, dir)) = parse_dpad_binding_path(&binding.path) {
            let h = balvr_common::hash_string;
            let x = self
                .buttons
                .get(&h(&format!("{base}/x")))
                .copied()
                .unwrap_or(0.0);
            let y = self
                .buttons
                .get(&h(&format!("{base}/y")))
                .copied()
                .unwrap_or(0.0);
            let force = self
                .buttons
                .get(&h(&format!("{base}/click")))
                .or_else(|| self.buttons.get(&h(&format!("{base}/force"))))
                .copied();
            let cfg = self.dpad_bindings.iter().find(|d| {
                d.profile == binding.profile
                    && self
                        .paths
                        .get(&d.binding_path_id)
                        .is_some_and(|p| p == base)
            });
            let was_active = self
                .session
                .as_ref()
                .and_then(|s| s.last_input.get(&(binding.action, 0)))
                .is_some_and(|&(px, _, _)| px > 0.5);
            return if eval_dpad_direction(dir, x, y, force, was_active, cfg) {
                1.0
            } else {
                0.0
            };
        }
        // Hand interaction pinch / grasp (`XR_EXT_hand_interaction` / `XR_MSFT_hand_interaction`)
        if binding.path.contains("/pinch_ext/")
            || binding.path.contains("/grasp_ext/")
            || binding.path.contains("/input/select/")
        {
            let is_right = binding.path.contains("/right");
            let skel = if is_right {
                self.right_skeleton
            } else {
                self.left_skeleton
            };
            if let Some(joints) = skel {
                let head = glam_pose(self.tracking_at(xr::Time::from_nanos(0)).head);
                if let Some(hi) = compute_hand_interaction(&joints, head, is_right) {
                    if binding.path.contains("/pinch_ext/") {
                        return hi.pinch_index;
                    } else if binding.path.contains("/grasp_ext/") {
                        return hi.grasp_value;
                    }
                }
            }
        }
        binding
            .scalar
            .iter()
            .find_map(|id| self.buttons.get(id))
            .copied()
            .unwrap_or(0.0)
    }

    fn vector(&self, binding: &Binding) -> (f32, f32) {
        let [x, y] = binding
            .vector
            .map(|id| self.buttons.get(&id).copied().unwrap_or(0.0));
        (x, y)
    }

    /// Evaluates all actions at `xrSyncActions` time so `changed_since_last_sync` remains
    /// constant across multiple `xrGetActionState*` reads in the same frame.
    fn sync_action_states(&mut self) {
        let now = self.qpc_to_time(qpc_now());
        let mut keys = std::mem::take(&mut self.sync_keys);
        keys.clear();
        for (&action_id, rec) in &self.actions {
            keys.insert((action_id, 0));
            for &sub in &rec.subaction_paths {
                keys.insert((action_id, sub));
            }
        }
        let left_sub = self.path_by_string.get("/user/hand/left").copied();
        let right_sub = self.path_by_string.get("/user/hand/right").copied();
        for binding in &self.bindings {
            keys.insert((binding.action, 0));
            if binding.path.starts_with("/user/hand/left") {
                if let Some(sub) = left_sub {
                    keys.insert((binding.action, sub));
                }
            } else if binding.path.starts_with("/user/hand/right")
                && let Some(sub) = right_sub
            {
                keys.insert((binding.action, sub));
            }
        }
        // Track highest active priority per bound input path so higher-priority action sets
        // suppress lower-priority actions sharing the same physical input.
        let mut winning_priority_by_path: HashMap<u64, u32> = HashMap::new();
        for binding in &self.bindings {
            if let Some(prio) = self.active_action_set_priority(binding.action, 0) {
                winning_priority_by_path
                    .entry(binding.path_id)
                    .and_modify(|p| *p = (*p).max(prio))
                    .or_insert(prio);
            }
        }
        let mut next_synced = self
            .session
            .as_mut()
            .map(|s| std::mem::take(&mut s.synced_inputs))
            .unwrap_or_default();
        next_synced.clear();
        next_synced.reserve(keys.len());
        for &(action, subaction) in &keys {
            let mut active = false;
            let (x, y) = if let Some(my_prio) = self.active_action_set_priority(action, subaction) {
                let action_type = self.actions.get(&action).map(|a| a.action_type);
                if action_type == Some(ActionType::Vector2fInput) {
                    let mut best = (0.0f32, 0.0f32);
                    let mut best_len2 = -1.0f32;
                    for binding in self.active_bindings(action, subaction) {
                        if winning_priority_by_path
                            .get(&binding.path_id)
                            .is_some_and(|&win| win > my_prio)
                        {
                            continue;
                        }
                        active = true;
                        let (vx, vy) = self.vector(binding);
                        let len2 = vx * vx + vy * vy;
                        if len2 > best_len2 {
                            best_len2 = len2;
                            best = (vx, vy);
                        }
                    }
                    best
                } else {
                    let mut max_val = 0.0f32;
                    let mut best_cfg: Option<&AnalogThresholdConfig> = None;
                    for binding in self.active_bindings(action, subaction) {
                        if winning_priority_by_path
                            .get(&binding.path_id)
                            .is_some_and(|&win| win > my_prio)
                        {
                            continue;
                        }
                        active = true;
                        let v = self.scalar(binding);
                        if v.abs() > max_val.abs() {
                            max_val = v;
                            best_cfg = self.analog_thresholds.iter().find(|t| {
                                t.profile == binding.profile
                                    && t.action == binding.action
                                    && t.binding_path_id == binding.path_id
                            });
                        }
                    }
                    if active {
                        // Quantize boolean inputs before change detection so sub-threshold analog
                        // jitter never flips `changed_since_last_sync`.
                        if action_type == Some(ActionType::BooleanInput) {
                            let was_active = self
                                .session
                                .as_ref()
                                .and_then(|s| s.last_input.get(&(action, subaction)))
                                .is_some_and(|&(px, _, _)| px > 0.5);
                            let pressed = eval_analog_threshold(max_val, was_active, best_cfg);
                            (if pressed { 1.0 } else { 0.0 }, 0.0)
                        } else {
                            (max_val, 0.0)
                        }
                    } else {
                        (0.0, 0.0)
                    }
                }
            } else {
                (0.0, 0.0)
            };
            let prev = self
                .session
                .as_ref()
                .and_then(|s| s.last_input.get(&(action, subaction)))
                .copied();
            let changed = match prev {
                Some((px, py, _)) => (px - x).abs() > 0.001 || (py - y).abs() > 0.001,
                None => x.abs() > 0.001 || y.abs() > 0.001,
            };
            let last_change_time = if changed {
                if let Some(session) = self.session.as_mut() {
                    session.last_input.insert((action, subaction), (x, y, now));
                }
                now
            } else {
                prev.map_or(now, |(_, _, time)| time)
            };
            next_synced.insert(
                (action, subaction),
                SyncedInput {
                    x,
                    y,
                    changed,
                    last_change_time,
                    active,
                },
            );
        }
        if let Some(session) = self.session.as_mut() {
            session.synced_inputs = next_synced;
        }
        self.sync_keys = keys;
    }

    /// None while the action is unbound, inactive, or untracked.
    fn action_pose_and_vel(&self, action: u64, subaction: u64) -> Option<(PoseMsg, Vec3, Vec3)> {
        let binding = self.active_bindings(action, subaction).next()?;
        let path = &binding.path;
        if is_gaze_path(path) {
            return self
                .gaze_available()
                .then_some(self.gaze)
                .flatten()
                .map(|gaze| (gaze.pose, Vec3::ZERO, Vec3::ZERO));
        }
        // Vive tracker pose (`XR_HTCX_vive_tracker_interaction`)
        if path.starts_with("/user/vive_tracker_htcx") {
            let tracker = self
                .vive_trackers
                .iter()
                .find(|t| path.starts_with(&t.role_path) || path.starts_with(&t.persistent_path))
                .or_else(|| self.vive_trackers.first())?;
            if !tracker.pose.valid {
                return None;
            }
            return Some((
                tracker.pose,
                Vec3::from_array(tracker.linear_vel),
                Vec3::from_array(tracker.angular_vel),
            ));
        }
        let hand = usize::from(path.contains("/right"));
        let is_right = hand == 1;
        // Hand interaction poses (`XR_EXT_hand_interaction` / `XR_MSFT_hand_interaction`)
        if path.contains("/pinch_ext/") || path.contains("/poke_ext/") {
            let skel = if is_right {
                self.right_skeleton
            } else {
                self.left_skeleton
            }?;
            let head = glam_pose(self.tracking_at(xr::Time::from_nanos(0)).head);
            let hi = compute_hand_interaction(&skel, head, is_right)?;
            let pose = if path.contains("/poke_ext/") {
                hi.poke_pose
            } else {
                hi.pinch_pose
            };
            return Some((msg_from_glam(pose), Vec3::ZERO, Vec3::ZERO));
        }
        // Palm pose (`XR_EXT_palm_pose` / OpenXR 1.1)
        if path.contains("/palm") {
            if let Some(skel) = if is_right {
                self.right_skeleton
            } else {
                self.left_skeleton
            } && skel[0].valid
            {
                return Some((skel[0], Vec3::ZERO, Vec3::ZERO));
            }
            let grip = self.grip[hand]?;
            let (palm_pose, palm_lin, palm_ang) =
                fallback_palm_pose_and_vel(grip.pose, grip.linear_vel, grip.angular_vel);
            return Some((msg_from_glam(palm_pose), palm_lin, palm_ang));
        }
        if path.contains("aim") {
            if let Some(aim) = self.aim[hand] {
                return Some((aim.pose, aim.linear_vel, aim.angular_vel));
            }
            if let Some(skel) = if is_right {
                self.right_skeleton
            } else {
                self.left_skeleton
            } {
                let head = glam_pose(self.tracking_at(xr::Time::from_nanos(0)).head);
                if let Some(hi) = compute_hand_interaction(&skel, head, is_right) {
                    return Some((msg_from_glam(hi.aim_pose), Vec3::ZERO, Vec3::ZERO));
                }
            }
        }
        let grip = self.grip[hand]?;
        if path.contains("aim") {
            Some(fallback_aim_pose_and_vel(
                grip.pose,
                grip.linear_vel,
                grip.angular_vel,
            ))
        } else {
            Some((grip.pose, grip.linear_vel, grip.angular_vel))
        }
    }

    /// Returns `(pose, linear_vel, angular_vel, flags, gaze_time)` in STAGE space.
    #[allow(clippy::type_complexity)]
    fn space_in_stage(
        &self,
        space_id: u64,
        time: xr::Time,
    ) -> Result<
        Option<(
            balvr_common::Pose,
            Vec3,
            Vec3,
            xr::SpaceLocationFlags,
            Option<i64>,
        )>,
        xr::Result,
    > {
        let session = self.active_session()?;
        let Some(rec) = session.spaces.get(&space_id) else {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        };
        let tracked = xr::SpaceLocationFlags::ORIENTATION_VALID
            | xr::SpaceLocationFlags::POSITION_VALID
            | xr::SpaceLocationFlags::ORIENTATION_TRACKED
            | xr::SpaceLocationFlags::POSITION_TRACKED;
        let posed =
            xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID;
        match rec.kind {
            SpaceKind::Reference(xr::ReferenceSpaceType::VIEW) => {
                let tracking = self.tracking_at(time);
                let head = glam_pose(tracking.head);
                let lin = Vec3::from_array(tracking.head_linear_vel);
                let ang = Vec3::from_array(tracking.head_angular_vel);
                let pose = head * rec.offset;
                let offset_lin = lin + ang.cross(head.orientation * rec.offset.position);
                Ok(Some((pose, offset_lin, ang, tracked, None)))
            }
            SpaceKind::Reference(xr::ReferenceSpaceType::LOCAL) => {
                let origin = session.local_origin.unwrap_or(balvr_common::Pose::IDENTITY);
                Ok(Some((
                    origin * rec.offset,
                    Vec3::ZERO,
                    Vec3::ZERO,
                    posed,
                    None,
                )))
            }
            SpaceKind::Reference(xr::ReferenceSpaceType::LOCAL_FLOOR) => {
                let origin = session
                    .local_origin
                    .map(|p| balvr_common::Pose {
                        position: Vec3::new(p.position.x, 0.0, p.position.z),
                        orientation: p.orientation,
                    })
                    .unwrap_or(balvr_common::Pose::IDENTITY);
                Ok(Some((
                    origin * rec.offset,
                    Vec3::ZERO,
                    Vec3::ZERO,
                    posed,
                    None,
                )))
            }
            SpaceKind::Reference(_) => Ok(Some((rec.offset, Vec3::ZERO, Vec3::ZERO, posed, None))),
            SpaceKind::Action { action, subaction } => {
                let is_gaze = self.is_gaze_action(action, subaction);
                let Some((pose_msg, lin, ang)) = self.action_pose_and_vel(action, subaction) else {
                    return Ok(None);
                };
                let mut base = glam_pose(pose_msg);
                if !is_gaze {
                    base = extrapolate_action_pose(
                        base,
                        lin,
                        ang,
                        self.controllers_target_time,
                        time.as_nanos(),
                    );
                }
                let pose = base * rec.offset;
                let offset_lin = lin + ang.cross(base.orientation * rec.offset.position);
                let gaze_time = is_gaze.then(|| self.gaze.map(|g| g.time)).flatten();
                Ok(Some((pose, offset_lin, ang, tracked, gaze_time)))
            }
        }
    }

    fn is_gaze_action(&self, action: u64, subaction: u64) -> bool {
        self.active_bindings(action, subaction)
            .any(|binding| is_gaze_path(&binding.path))
    }

    fn bound_sources(&self, action: u64) -> Vec<u64> {
        self.active_bindings(action, 0)
            .map(|binding| binding.path_id)
            .collect()
    }

    fn haptic_messages(
        &self,
        action: u64,
        subaction: u64,
        duration_ns: i64,
        frequency: f32,
        amplitude: f32,
    ) -> Vec<HapticsMsg> {
        let mut hands = [false; 2];
        for binding in self.active_bindings(action, subaction) {
            let hand = usize::from(binding.path.contains("/right"));
            hands[hand] = true;
        }
        let mut out = Vec::new();
        for (hand, active) in hands.into_iter().enumerate() {
            if active {
                out.push(HapticsMsg {
                    hand: hand as u8,
                    duration_ns,
                    frequency,
                    amplitude,
                });
            }
        }
        out
    }
}

unsafe extern "system" fn xr_begin_session(
    session: xr::Session,
    info: *const xr::SessionBeginInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    if info.primary_view_configuration_type != xr::ViewConfigurationType::PRIMARY_STEREO {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    with_runtime(|runtime| {
        let Some(session) = runtime.session.as_mut() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        if session.phase.is_running() {
            return xr::Result::ERROR_SESSION_RUNNING;
        }
        session.phase = SessionPhase::Running {
            frame_deadline: None,
            frame: FrameCycle::Idle,
        };
        session.tracking.clear();
        runtime
            .events
            .push_back(RuntimeEvent::SessionState(xr::SessionState::SYNCHRONIZED));
        runtime
            .events
            .push_back(RuntimeEvent::SessionState(xr::SessionState::VISIBLE));
        runtime
            .events
            .push_back(RuntimeEvent::SessionState(xr::SessionState::FOCUSED));
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_end_session(session: xr::Session) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    with_runtime(|runtime| {
        let Some(session) = runtime.session.as_mut() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        match session.phase {
            SessionPhase::Idle => return xr::Result::ERROR_SESSION_NOT_RUNNING,
            SessionPhase::Running { .. } => return xr::Result::ERROR_SESSION_NOT_STOPPING,
            SessionPhase::Stopping { .. } => {
                session.phase = SessionPhase::Idle;
            }
        }
        runtime
            .events
            .push_back(RuntimeEvent::SessionState(xr::SessionState::IDLE));
        runtime
            .events
            .push_back(RuntimeEvent::SessionState(xr::SessionState::EXITING));
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_request_exit_session(session: xr::Session) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    with_runtime(|runtime| {
        let Some(session) = runtime.session.as_mut() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        match session.phase {
            SessionPhase::Idle => return xr::Result::ERROR_SESSION_NOT_RUNNING,
            SessionPhase::Running {
                frame_deadline,
                frame,
            } => {
                session.phase = SessionPhase::Stopping {
                    frame_deadline,
                    frame,
                };
                runtime
                    .events
                    .push_back(RuntimeEvent::SessionState(xr::SessionState::VISIBLE));
                runtime
                    .events
                    .push_back(RuntimeEvent::SessionState(xr::SessionState::SYNCHRONIZED));
                runtime
                    .events
                    .push_back(RuntimeEvent::SessionState(xr::SessionState::STOPPING));
            }
            SessionPhase::Stopping { .. } => {}
        }
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_poll_event(
    instance: xr::Instance,
    event: *mut xr::EventDataBuffer,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || event.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let Some(pending) = with_runtime(|runtime| runtime.events.pop_front())
        .ok()
        .flatten()
    else {
        return xr::Result::EVENT_UNAVAILABLE;
    };
    let state = match pending {
        RuntimeEvent::SessionState(state) => state,
        RuntimeEvent::ProfileChanged => {
            let data = xr::EventDataInteractionProfileChanged {
                ty: xr::StructureType::EVENT_DATA_INTERACTION_PROFILE_CHANGED,
                next: std::ptr::null(),
                session: xr::Session::from_raw(SESSION_ID),
            };
            unsafe {
                std::ptr::write_unaligned(
                    event as *mut xr::EventDataInteractionProfileChanged,
                    data,
                );
            }
            return xr::Result::SUCCESS;
        }
        RuntimeEvent::ReferenceSpaceChangePending {
            space_type,
            change_time,
        } => {
            let data = xr::EventDataReferenceSpaceChangePending {
                ty: xr::StructureType::EVENT_DATA_REFERENCE_SPACE_CHANGE_PENDING,
                next: std::ptr::null(),
                session: xr::Session::from_raw(SESSION_ID),
                reference_space_type: space_type,
                change_time: xr::Time::from_nanos(change_time),
                pose_valid: xr::TRUE,
                pose_in_previous_space: pose_from_msg(PoseMsg::IDENTITY),
            };
            unsafe {
                std::ptr::write_unaligned(
                    event as *mut xr::EventDataReferenceSpaceChangePending,
                    data,
                );
            }
            return xr::Result::SUCCESS;
        }
        RuntimeEvent::InstanceLossPending { loss_time } => {
            let data = xr::EventDataInstanceLossPending {
                ty: xr::StructureType::EVENT_DATA_INSTANCE_LOSS_PENDING,
                next: std::ptr::null(),
                loss_time: xr::Time::from_nanos(loss_time),
            };
            unsafe {
                std::ptr::write_unaligned(event as *mut xr::EventDataInstanceLossPending, data);
            }
            return xr::Result::SUCCESS;
        }
        RuntimeEvent::EventsLost { count } => {
            let data = xr::EventDataEventsLost {
                ty: xr::StructureType::EVENT_DATA_EVENTS_LOST,
                next: std::ptr::null(),
                lost_event_count: count,
            };
            unsafe {
                std::ptr::write_unaligned(event as *mut xr::EventDataEventsLost, data);
            }
            return xr::Result::SUCCESS;
        }
        RuntimeEvent::DisplayRefreshRateChanged { from_hz, to_hz } => {
            let data = xr::EventDataDisplayRefreshRateChangedFB {
                ty: xr::StructureType::EVENT_DATA_DISPLAY_REFRESH_RATE_CHANGED_FB,
                next: std::ptr::null(),
                from_display_refresh_rate: from_hz,
                to_display_refresh_rate: to_hz,
            };
            unsafe {
                std::ptr::write_unaligned(
                    event as *mut xr::EventDataDisplayRefreshRateChangedFB,
                    data,
                );
            }
            return xr::Result::SUCCESS;
        }
        RuntimeEvent::VisibilityMaskChanged { view_index } => {
            let data = xr::EventDataVisibilityMaskChangedKHR {
                ty: xr::StructureType::EVENT_DATA_VISIBILITY_MASK_CHANGED_KHR,
                next: std::ptr::null(),
                session: xr::Session::from_raw(SESSION_ID),
                view_configuration_type: xr::ViewConfigurationType::PRIMARY_STEREO,
                view_index,
            };
            unsafe {
                std::ptr::write_unaligned(
                    event as *mut xr::EventDataVisibilityMaskChangedKHR,
                    data,
                );
            }
            return xr::Result::SUCCESS;
        }
        RuntimeEvent::UserPresenceChanged { is_present } => {
            let data = xr::EventDataUserPresenceChangedEXT {
                ty: xr::StructureType::EVENT_DATA_USER_PRESENCE_CHANGED_EXT,
                next: std::ptr::null(),
                session: xr::Session::from_raw(SESSION_ID),
                is_user_present: if is_present { xr::TRUE } else { xr::FALSE },
            };
            unsafe {
                std::ptr::write_unaligned(event as *mut xr::EventDataUserPresenceChangedEXT, data);
            }
            return xr::Result::SUCCESS;
        }
        RuntimeEvent::ViveTrackerConnected {
            persistent_path,
            role_path,
        } => {
            let ptr = with_runtime(|runtime| {
                let boxed = Box::new(xr::ViveTrackerPathsHTCX {
                    ty: xr::StructureType::VIVE_TRACKER_PATHS_HTCX,
                    next: std::ptr::null_mut(),
                    persistent_path: xr::Path::from_raw(persistent_path),
                    role_path: xr::Path::from_raw(role_path),
                });
                let raw =
                    (&*boxed as *const xr::ViveTrackerPathsHTCX) as *mut xr::ViveTrackerPathsHTCX;
                if runtime.vive_tracker_event_storage.len() > 64 {
                    runtime.vive_tracker_event_storage.remove(0);
                }
                runtime.vive_tracker_event_storage.push(boxed);
                raw
            })
            .unwrap_or(std::ptr::null_mut());
            let data = xr::EventDataViveTrackerConnectedHTCX {
                ty: xr::StructureType::EVENT_DATA_VIVE_TRACKER_CONNECTED_HTCX,
                next: std::ptr::null(),
                paths: ptr,
            };
            unsafe {
                std::ptr::write_unaligned(
                    event as *mut xr::EventDataViveTrackerConnectedHTCX,
                    data,
                );
            }
            return xr::Result::SUCCESS;
        }
    };
    let time = with_runtime(|runtime| runtime.qpc_to_time(qpc_now())).unwrap_or(0);
    let data = xr::EventDataSessionStateChanged {
        ty: xr::StructureType::EVENT_DATA_SESSION_STATE_CHANGED,
        next: std::ptr::null(),
        session: xr::Session::from_raw(SESSION_ID),
        state,
        time: xr::Time::from_nanos(time),
    };
    unsafe {
        std::ptr::write_unaligned(event as *mut xr::EventDataSessionStateChanged, data);
    }
    xr::Result::SUCCESS
}

fn glam_pose(pose: PoseMsg) -> balvr_common::Pose {
    balvr_common::Pose {
        position: balvr_common::glam::Vec3::new(pose.px, pose.py, pose.pz),
        orientation: balvr_common::glam::Quat::from_xyzw(pose.qx, pose.qy, pose.qz, pose.qw),
    }
}

fn msg_from_glam(pose: balvr_common::Pose) -> PoseMsg {
    PoseMsg {
        valid: true,
        px: pose.position.x,
        py: pose.position.y,
        pz: pose.position.z,
        qx: pose.orientation.x,
        qy: pose.orientation.y,
        qz: pose.orientation.z,
        qw: pose.orientation.w,
    }
}

/// Shifts a controller pose from `target_time_ns` (the OpenXR time it was predicted to) to the
/// exact `query_time_ns` requested by `xrLocateSpace`. Out-of-window or unset timestamps return
/// `pose` unchanged, and deltas are clamped to +/-50 ms so bad timestamps cannot launch a hand.
fn extrapolate_action_pose(
    pose: balvr_common::Pose,
    lin: Vec3,
    ang: Vec3,
    target_time_ns: i64,
    query_time_ns: i64,
) -> balvr_common::Pose {
    const MAX_WINDOW_NS: i64 = 250_000_000;
    const MAX_DELTA_S: f32 = 0.050;
    if target_time_ns <= 0 || query_time_ns <= 0 {
        return pose;
    }
    let delta_ns = query_time_ns.saturating_sub(target_time_ns);
    if delta_ns == 0 || delta_ns.abs() > MAX_WINDOW_NS {
        return pose;
    }
    let dt_s = (delta_ns as f32 * 1e-9).clamp(-MAX_DELTA_S, MAX_DELTA_S);
    balvr_common::Pose {
        orientation: (Quat::from_scaled_axis(ang * dt_s) * pose.orientation).normalize(),
        position: pose.position + lin * dt_s,
    }
}

/// Fallback `grip -> aim` transform used only when an older headset client does not stream the
/// hardware OpenXR `/input/aim/pose`. Shifts forward toward the trigger/pointer tip and pitches
/// gently downward, updating linear velocity with the rigid-body lever-arm term.
fn fallback_aim_pose_and_vel(pose: PoseMsg, lin: Vec3, ang: Vec3) -> (PoseMsg, Vec3, Vec3) {
    let offset = balvr_common::Pose {
        orientation: balvr_common::glam::Quat::from_rotation_x(-15.0_f32.to_radians()),
        position: balvr_common::glam::Vec3::new(0.0, 0.0, -0.055),
    };
    let grip = glam_pose(pose);
    let aim_lin = lin + ang.cross(grip.orientation * offset.position);
    (msg_from_glam(grip * offset), aim_lin, ang)
}

fn pose_from_msg(pose: PoseMsg) -> xr::Posef {
    xr::Posef {
        orientation: xr::Quaternionf {
            x: pose.qx,
            y: pose.qy,
            z: pose.qz,
            w: pose.qw,
        },
        position: xr::Vector3f {
            x: pose.px,
            y: pose.py,
            z: pose.pz,
        },
    }
}

fn eye_offset(index: usize) -> PoseMsg {
    let mut pose = PoseMsg::IDENTITY;
    pose.px = if index == 0 { -0.032 } else { 0.032 };
    pose
}

fn default_fov_angles() -> [f32; 4] {
    [-0.9, 0.9, 0.95, -0.95]
}

fn fov_from_angles(angles: [f32; 4]) -> xr::Fovf {
    xr::Fovf {
        angle_left: angles[0],
        angle_right: angles[1],
        angle_up: angles[2],
        angle_down: angles[3],
    }
}

fn eyes_separated(eyes: [PoseMsg; 2]) -> bool {
    let dx = eyes[0].px - eyes[1].px;
    let dy = eyes[0].py - eyes[1].py;
    let dz = eyes[0].pz - eyes[1].pz;
    dx * dx + dy * dy + dz * dz > 0.0004
}

fn tracked_flags() -> xr::ViewStateFlags {
    xr::ViewStateFlags::ORIENTATION_VALID
        | xr::ViewStateFlags::POSITION_VALID
        | xr::ViewStateFlags::ORIENTATION_TRACKED
        | xr::ViewStateFlags::POSITION_TRACKED
}

unsafe extern "system" fn xr_locate_views(
    session: xr::Session,
    info: *const xr::ViewLocateInfo,
    state: *mut xr::ViewState,
    capacity: u32,
    count: *mut u32,
    views: *mut xr::View,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || state.is_null() || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    if info.view_configuration_type != xr::ViewConfigurationType::PRIMARY_STEREO {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    unsafe { *count = 2 };
    let located = with_runtime(|runtime| {
        let base = runtime.space_in_stage(info.space.into_raw(), info.display_time)?;
        #[cfg(debug_assertions)]
        if let Some(session) = runtime.session.as_ref()
            && !session.tracking.is_empty()
            && !session
                .tracking
                .iter()
                .any(|(time, _)| *time == info.display_time.as_nanos())
        {
            crate::ipc::trace_runtime(&format!(
                "[JUMP-DIAG] xrLocateViews missed display_time={} (tracking len={}, newest={})",
                info.display_time.as_nanos(),
                session.tracking.len(),
                session.tracking.back().map_or(0, |(t, _)| *t),
            ));
        }
        let tracking = runtime.tracking_at(info.display_time);
        Ok((base, tracking.head, tracking.eyes, tracking.fov))
    })
    .and_then(|result| result);
    let (base, head, eye_pose, eye_fov) = match located {
        Ok(data) => data,
        Err(error) => return error,
    };
    let view_state = unsafe { &mut *state };
    view_state.ty = xr::StructureType::VIEW_STATE;
    let Some((base_pose, _, _, _, _)) = base else {
        view_state.view_state_flags = xr::ViewStateFlags::EMPTY;
        return xr::Result::SUCCESS;
    };
    view_state.view_state_flags = tracked_flags();
    if capacity == 0 || views.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < 2 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    let base_inv = base_pose.inverse();
    let head_pose = glam_pose(head);
    for index in 0..2 {
        let view = unsafe { &mut *views.add(index) };
        view.ty = xr::StructureType::VIEW;
        view.fov = fov_from_angles(eye_fov[index]);
        let eye_in_base = base_inv * (head_pose * glam_pose(eye_pose[index]));
        view.pose = pose_from_msg(msg_from_glam(eye_in_base));
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_enumerate_reference_spaces(
    session: xr::Session,
    capacity: u32,
    count: *mut u32,
    spaces: *mut xr::ReferenceSpaceType,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    const SPACES: [xr::ReferenceSpaceType; 5] = [
        xr::ReferenceSpaceType::VIEW,
        xr::ReferenceSpaceType::LOCAL,
        xr::ReferenceSpaceType::STAGE,
        xr::ReferenceSpaceType::LOCAL_FLOOR,
        xr::ReferenceSpaceType::UNBOUNDED_MSFT,
    ];
    unsafe { *count = SPACES.len() as u32 };
    if capacity == 0 || spaces.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < SPACES.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    unsafe { std::ptr::copy_nonoverlapping(SPACES.as_ptr(), spaces, SPACES.len()) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_create_reference_space(
    session: xr::Session,
    info: *const xr::ReferenceSpaceCreateInfo,
    space: *mut xr::Space,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || space.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    let kind = match info.reference_space_type {
        xr::ReferenceSpaceType::VIEW
        | xr::ReferenceSpaceType::LOCAL
        | xr::ReferenceSpaceType::STAGE
        | xr::ReferenceSpaceType::LOCAL_FLOOR
        | xr::ReferenceSpaceType::UNBOUNDED_MSFT => SpaceKind::Reference(info.reference_space_type),
        other => {
            crate::ipc::trace_runtime(&format!("rejected reference space {}", other.0));
            return xr::Result::ERROR_REFERENCE_SPACE_UNSUPPORTED;
        }
    };
    let offset = pose_from_xr(info.pose_in_reference_space);
    let id = with_runtime(|runtime| {
        if runtime.session.is_none() {
            return 0;
        }
        let id = runtime.alloc_id();
        runtime
            .session
            .as_mut()
            .unwrap()
            .spaces
            .insert(id, SpaceRec { kind, offset });
        id
    })
    .unwrap_or(0);
    if id == 0 {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    unsafe { *space = xr::Space::from_raw(id) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_reference_space_bounds_rect(
    session: xr::Session,
    space_type: xr::ReferenceSpaceType,
    bounds: *mut xr::Extent2Df,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || bounds.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if space_type != xr::ReferenceSpaceType::STAGE
        && space_type != xr::ReferenceSpaceType::LOCAL_FLOOR
    {
        return xr::Result::SPACE_BOUNDS_UNAVAILABLE;
    }
    let [width, height] = with_runtime(|runtime| runtime.play_area_bounds)
        .ok()
        .flatten()
        .unwrap_or([2.0, 2.0]);
    unsafe {
        *bounds = xr::Extent2Df { width, height };
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_create_action_space(
    session: xr::Session,
    info: *const xr::ActionSpaceCreateInfo,
    space: *mut xr::Space,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || space.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    let offset = pose_from_xr(info.pose_in_action_space);
    let id = with_runtime(|runtime| {
        if runtime.session.is_none() {
            return 0;
        }
        let id = runtime.alloc_id();
        runtime.session.as_mut().unwrap().spaces.insert(
            id,
            SpaceRec {
                kind: SpaceKind::Action {
                    action: info.action.into_raw(),
                    subaction: info.subaction_path.into_raw(),
                },
                offset,
            },
        );
        id
    })
    .unwrap_or(0);
    if id == 0 {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    unsafe { *space = xr::Space::from_raw(id) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_locate_space(
    space: xr::Space,
    base: xr::Space,
    time: xr::Time,
    location: *mut xr::SpaceLocation,
) -> xr::Result {
    if location.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let located = with_runtime(|runtime| {
        let space_stage = runtime.space_in_stage(space.into_raw(), time)?;
        let base_stage = runtime.space_in_stage(base.into_raw(), time)?;
        Ok((space_stage, base_stage))
    })
    .and_then(|result| result);
    let (space_stage, base_stage) = match located {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    let location = unsafe { &mut *location };
    location.ty = xr::StructureType::SPACE_LOCATION;
    let (flags, pose, lin_vel, ang_vel, vel_valid, gaze_time) = match (space_stage, base_stage) {
        (
            Some((s_pose, s_lin, s_ang, s_flags, gaze_time)),
            Some((b_pose, b_lin, b_ang, b_flags, _)),
        ) => {
            let (rel_pose, rel_lin, rel_ang) =
                relative_pose_and_velocity(s_pose, s_lin, s_ang, b_pose, b_lin, b_ang);
            let combined_flags = xr::SpaceLocationFlags(s_flags.0 | b_flags.0);
            (
                combined_flags,
                pose_from_msg(msg_from_glam(rel_pose)),
                rel_lin,
                rel_ang,
                true,
                gaze_time,
            )
        }
        _ => (
            xr::SpaceLocationFlags::EMPTY,
            pose_from_msg(PoseMsg::IDENTITY),
            Vec3::ZERO,
            Vec3::ZERO,
            false,
            None,
        ),
    };
    location.location_flags = flags;
    location.pose = pose;
    let mut next = location.next as *mut xr::BaseOutStructure;
    while !next.is_null() {
        let structure = unsafe { &mut *next };
        if structure.ty == xr::StructureType::EYE_GAZE_SAMPLE_TIME_EXT {
            if let Some(gaze_time) = gaze_time {
                let sample = unsafe { &mut *(next as *mut xr::EyeGazeSampleTimeEXT) };
                sample.time = xr::Time::from_nanos(gaze_time);
            }
        } else if structure.ty == xr::StructureType::SPACE_VELOCITY {
            let velocity = unsafe { &mut *(next as *mut xr::SpaceVelocity) };
            if vel_valid {
                velocity.velocity_flags =
                    xr::SpaceVelocityFlags::LINEAR_VALID | xr::SpaceVelocityFlags::ANGULAR_VALID;
                velocity.linear_velocity = xr::Vector3f {
                    x: lin_vel.x,
                    y: lin_vel.y,
                    z: lin_vel.z,
                };
                velocity.angular_velocity = xr::Vector3f {
                    x: ang_vel.x,
                    y: ang_vel.y,
                    z: ang_vel.z,
                };
            } else {
                velocity.velocity_flags = xr::SpaceVelocityFlags::EMPTY;
                velocity.linear_velocity = xr::Vector3f {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                };
                velocity.angular_velocity = xr::Vector3f {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                };
            }
        }
        next = structure.next;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_destroy_space(space: xr::Space) -> xr::Result {
    with_runtime(|runtime| {
        if let Some(session) = runtime.session.as_mut() {
            session.spaces.remove(&space.into_raw());
        }
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

const SWAPCHAIN_FORMATS: [i64; 12] = [
    29, // DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
    91, // DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
    28, // DXGI_FORMAT_R8G8B8A8_UNORM
    87, // DXGI_FORMAT_B8G8R8A8_UNORM
    10, // DXGI_FORMAT_R16G16B16A16_FLOAT
    11, // DXGI_FORMAT_R16G16B16A16_UNORM
    24, // DXGI_FORMAT_R10G10B10A2_UNORM
    26, // DXGI_FORMAT_R11G11B10_FLOAT
    40, // DXGI_FORMAT_D32_FLOAT
    45, // DXGI_FORMAT_D24_UNORM_S8_UINT
    20, // DXGI_FORMAT_D32_FLOAT_S8X24_UINT
    55, // DXGI_FORMAT_D16_UNORM
];

unsafe extern "system" fn xr_enumerate_swapchain_formats(
    session: xr::Session,
    capacity: u32,
    count: *mut u32,
    formats: *mut i64,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let list = with_runtime(|runtime| {
        runtime
            .session
            .as_ref()
            .map_or(&SWAPCHAIN_FORMATS[..], |s| s.device.swapchain_formats())
    })
    .unwrap_or(&SWAPCHAIN_FORMATS[..]);
    unsafe { *count = list.len() as u32 };
    if capacity == 0 || formats.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < list.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(list.as_ptr(), formats, list.len());
    };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_create_swapchain(
    session: xr::Session,
    info: *const xr::SwapchainCreateInfo,
    swapchain: *mut xr::Swapchain,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || swapchain.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    let static_image = (info.create_flags & xr::SWAPCHAIN_CREATE_STATIC_IMAGE_BIT) != 0;
    // GPU work stays outside the runtime mutex. The frame thread may be waiting on that mutex
    // while this call runs on the render thread.
    let device = with_runtime(|runtime| {
        runtime
            .session
            .as_ref()
            .map(|session| (session.device.share(), Arc::clone(&runtime.link)))
    });
    let (device, link) = match device {
        Ok(Some(device)) => device,
        Ok(None) => return xr::Result::ERROR_HANDLE_INVALID,
        Err(error) => return error,
    };
    let created = device.create_images(
        info.width,
        info.height,
        info.format,
        info.sample_count,
        info.face_count,
        info.array_size,
        info.mip_count,
        info.usage_flags,
        static_image,
    );
    let images = match created {
        Ok(images) => images,
        Err(error) => {
            eprintln!("BALVR OpenXR swapchain: {error}");
            return xr::Result::ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED;
        }
    };
    let handles = shared_handles(&images);
    let mut link = handles
        .as_ref()
        .map(|_| link.lock().unwrap_or_else(|error| error.into_inner()));
    if let (Some(link), Some(handles)) = (&mut link, &handles)
        && let Err(error) = link.share_images(handles)
    {
        eprintln!("BALVR OpenXR: registering swapchain images failed: {error}");
        return xr::Result::ERROR_RUNTIME_FAILURE;
    }
    let id = with_runtime(|runtime| {
        if runtime.session.is_none() {
            return 0;
        }
        let id = runtime.alloc_id();
        let width = images
            .first()
            .map(SwapchainImage::width)
            .unwrap_or(info.width);
        let height = images
            .first()
            .map(SwapchainImage::height)
            .unwrap_or(info.height);
        runtime.session.as_mut().unwrap().swapchains.insert(
            id,
            SwapchainRec {
                images,
                acquired: VecDeque::new(),
                mode: if static_image {
                    SwapchainMode::Static { acquired: false }
                } else {
                    SwapchainMode::Dynamic { next_index: 0 }
                },
                wait_state: ImageWaitState::Idle,
                last_released: None,
                width,
                height,
                array_size: info.array_size.max(1),
            },
        );
        id
    })
    .unwrap_or(0);
    if id == 0 {
        if let (Some(link), Some(handles)) = (&mut link, &handles) {
            let _ = link.release_images(handles);
        }
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    unsafe { *swapchain = xr::Swapchain::from_raw(id) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_destroy_swapchain(swapchain: xr::Swapchain) -> xr::Result {
    let Ok(Some((chain, link))) = with_runtime(|runtime| {
        let chain = runtime
            .session
            .as_mut()?
            .swapchains
            .remove(&swapchain.into_raw())?;
        Some((chain, Arc::clone(&runtime.link)))
    }) else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    if let Some(handles) = shared_handles(&chain.images)
        && link
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .release_images(&handles)
            .is_err()
    {
        return xr::Result::ERROR_RUNTIME_FAILURE;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_enumerate_swapchain_images(
    swapchain: xr::Swapchain,
    capacity: u32,
    count: *mut u32,
    images: *mut xr::SwapchainImageBaseHeader,
) -> xr::Result {
    if count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let enumerated = with_runtime(|runtime| {
        runtime
            .session
            .as_ref()
            .and_then(|s| s.swapchains.get(&swapchain.into_raw()))
            .map(|chain| {
                let api = chain
                    .images
                    .first()
                    .map_or(SwapchainImageApi::D3D11, SwapchainImage::api);
                let entries = chain
                    .images
                    .iter()
                    .map(|image| (image.texture_ptr(), image.vk_image(), image.gl_texture()))
                    .collect::<Vec<_>>();
                (api, entries)
            })
    });
    let Ok(Some((api, entries))) = enumerated else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    unsafe { *count = entries.len() as u32 };
    if capacity == 0 || images.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < entries.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    match api {
        SwapchainImageApi::D3D12 => {
            let stride = std::mem::size_of::<xr::SwapchainImageD3D12KHR>();
            for (index, &(texture, _, _)) in entries.iter().enumerate() {
                let image = unsafe {
                    &mut *((images as *mut u8).add(index * stride)
                        as *mut xr::SwapchainImageD3D12KHR)
                };
                image.ty = xr::StructureType::SWAPCHAIN_IMAGE_D3D12_KHR;
                image.texture = texture;
            }
        }
        SwapchainImageApi::D3D11 => {
            let stride = std::mem::size_of::<xr::SwapchainImageD3D11KHR>();
            for (index, &(texture, _, _)) in entries.iter().enumerate() {
                let image = unsafe {
                    &mut *((images as *mut u8).add(index * stride)
                        as *mut xr::SwapchainImageD3D11KHR)
                };
                image.ty = xr::StructureType::SWAPCHAIN_IMAGE_D3D11_KHR;
                image.texture = texture;
            }
        }
        SwapchainImageApi::Vulkan => {
            let stride = std::mem::size_of::<xr::SwapchainImageVulkanKHR>();
            for (index, &(_, vk_image, _)) in entries.iter().enumerate() {
                let image = unsafe {
                    &mut *((images as *mut u8).add(index * stride)
                        as *mut xr::SwapchainImageVulkanKHR)
                };
                image.ty = xr::StructureType::SWAPCHAIN_IMAGE_VULKAN_KHR;
                image.image = vk_image;
            }
        }
        SwapchainImageApi::OpenGL => {
            let stride = std::mem::size_of::<xr::SwapchainImageOpenGLKHR>();
            for (index, &(_, _, gl_tex)) in entries.iter().enumerate() {
                let image = unsafe {
                    &mut *((images as *mut u8).add(index * stride)
                        as *mut xr::SwapchainImageOpenGLKHR)
                };
                image.ty = xr::StructureType::SWAPCHAIN_IMAGE_OPENGL_KHR;
                image.image = gl_tex;
            }
        }
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_acquire_swapchain_image(
    swapchain: xr::Swapchain,
    _info: *const xr::SwapchainImageAcquireInfo,
    index: *mut u32,
) -> xr::Result {
    if index.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    with_runtime(|runtime| {
        let Some(chain) = runtime
            .session
            .as_mut()
            .and_then(|s| s.swapchains.get_mut(&swapchain.into_raw()))
        else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        let next = match &mut chain.mode {
            SwapchainMode::Static { acquired: true } => {
                return xr::Result::ERROR_CALL_ORDER_INVALID;
            }
            SwapchainMode::Static { acquired } => {
                if chain.images.is_empty() {
                    return xr::Result::ERROR_CALL_ORDER_INVALID;
                }
                *acquired = true;
                0
            }
            SwapchainMode::Dynamic { next_index } => {
                let Some(next) = pick_swapchain_image(
                    chain.images.len() as u32,
                    next_index,
                    &chain.acquired,
                    chain.last_released,
                ) else {
                    return xr::Result::ERROR_CALL_ORDER_INVALID;
                };
                next
            }
        };
        chain.acquired.push_back(next);
        unsafe { *index = next };
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_wait_swapchain_image(
    swapchain: xr::Swapchain,
    info: *const xr::SwapchainImageWaitInfo,
) -> xr::Result {
    let timeout_ns = if info.is_null() {
        1_000_000_000
    } else {
        unsafe { (*info).timeout.as_nanos() }
    };
    let timeout_ms = if timeout_ns == xr::Duration::INFINITE.as_nanos() {
        u32::MAX
    } else {
        (timeout_ns.max(0) as u64)
            .div_ceil(1_000_000)
            .min(u32::MAX as u64 - 1) as u32
    };
    let handle = swapchain.into_raw();
    let (index, waiter) = match with_runtime(|runtime| {
        let chain = runtime
            .active_session_mut()?
            .swapchains
            .get_mut(&handle)
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)?;
        let index = chain
            .acquired
            .front()
            .copied()
            .ok_or(xr::Result::ERROR_CALL_ORDER_INVALID)?;
        if chain.wait_state != ImageWaitState::Idle {
            return Err(xr::Result::ERROR_CALL_ORDER_INVALID);
        }
        chain.wait_state = ImageWaitState::Waiting { index };
        Ok((index, chain.images[index as usize].waiter()))
    })
    .and_then(|result| result)
    {
        Ok(wait) => wait,
        Err(error) => return error,
    };
    let acquired = waiter.acquire(timeout_ms);
    with_runtime(|runtime| {
        let Some(chain) = runtime
            .session
            .as_mut()
            .and_then(|s| s.swapchains.get_mut(&handle))
        else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        if chain.wait_state != (ImageWaitState::Waiting { index }) {
            return xr::Result::ERROR_CALL_ORDER_INVALID;
        }
        match acquired {
            Ok(true) => {
                if chain.images[index as usize].on_wait_ready().is_err() {
                    chain.wait_state = ImageWaitState::Idle;
                    return xr::Result::ERROR_RUNTIME_FAILURE;
                }
                chain.wait_state = ImageWaitState::Ready { index };
                if chain.last_released == Some(index) {
                    chain.last_released = None;
                }
                xr::Result::SUCCESS
            }
            Ok(false) => {
                chain.wait_state = ImageWaitState::Idle;
                xr::Result::TIMEOUT_EXPIRED
            }
            Err(()) => {
                chain.wait_state = ImageWaitState::Idle;
                xr::Result::ERROR_RUNTIME_FAILURE
            }
        }
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_release_swapchain_image(
    swapchain: xr::Swapchain,
    _info: *const xr::SwapchainImageReleaseInfo,
) -> xr::Result {
    let handle = swapchain.into_raw();
    let (index, device) = match with_runtime(|runtime| {
        let session = runtime.active_session_mut()?;
        let chain = session
            .swapchains
            .get_mut(&handle)
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)?;
        let ImageWaitState::Ready { index } = chain.wait_state else {
            return Err(xr::Result::ERROR_CALL_ORDER_INVALID);
        };
        chain.wait_state = ImageWaitState::Releasing { index };
        Ok((
            index,
            chain.images[0]
                .shared_handle()
                .map(|_| session.device.share()),
        ))
    })
    .and_then(|result| result)
    {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    // Publish the application's queued rendering before handing the keyed mutex to the reader.
    if let Some(device) = device {
        device.flush_before_release();
    }
    with_runtime(|runtime| {
        let Some(chain) = runtime
            .session
            .as_mut()
            .and_then(|s| s.swapchains.get_mut(&handle))
        else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        if chain.wait_state != (ImageWaitState::Releasing { index }) {
            return xr::Result::ERROR_CALL_ORDER_INVALID;
        }
        if chain.acquired.front().copied() != Some(index) {
            chain.wait_state = ImageWaitState::Idle;
            return xr::Result::ERROR_CALL_ORDER_INVALID;
        }
        if chain.images[index as usize].release().is_err() {
            chain.wait_state = ImageWaitState::Ready { index };
            return xr::Result::ERROR_RUNTIME_FAILURE;
        }
        chain.acquired.pop_front();
        chain.wait_state = ImageWaitState::Idle;
        chain.last_released = Some(index);
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_wait_frame(
    session: xr::Session,
    _info: *const xr::FrameWaitInfo,
    state: *mut xr::FrameState,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let (deadline, wait_timer) = match with_runtime(|runtime| {
        let session = runtime
            .session
            .as_mut()
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)?;
        if !session.phase.is_running() {
            return Err(xr::Result::ERROR_SESSION_NOT_RUNNING);
        }
        Ok((
            session.phase.frame_deadline(),
            Arc::clone(&session.wait_timer),
        ))
    })
    .and_then(|result| result)
    {
        Ok(pacing) => pacing,
        Err(error) => return error,
    };
    if let Some(delay) = deadline.and_then(|target| target.checked_duration_since(Instant::now())) {
        wait_timer.sleep_for(delay);
    }
    // No runtime or pipe lock was held while sleeping. Sample tracking right after the deadline.
    let Ok(Ok(paced)) = call_pipe(|link| link.wait_frame()) else {
        return xr::Result::ERROR_RUNTIME_FAILURE;
    };
    let after_wait = Instant::now();
    let period_ns = paced.period_ns.clamp(1, 1_000_000_000);
    let Ok(Some((time, exit_requested))) = with_runtime(|runtime| {
        let now = runtime.qpc_to_time(qpc_now());
        let session = runtime
            .session
            .as_mut()
            .filter(|session| session.phase.is_running())?;
        let exit_requested = session.phase.is_stopping();
        let period = Duration::from_nanos(period_ns as u64);
        session.frame_period = period;
        session.phase.set_frame_deadline(Some(next_frame_deadline(
            after_wait,
            period,
            paced.next_vsync_ns,
            deadline,
        )));
        let next_hz = 1_000_000_000.0 / period_ns as f32;
        if (next_hz - runtime.refresh_hz).abs() > 0.5
            && runtime.has_ext("XR_FB_display_refresh_rate")
        {
            let from_hz = runtime.refresh_hz;
            runtime.refresh_hz = next_hz;
            runtime.push_event(RuntimeEvent::DisplayRefreshRateChanged {
                from_hz,
                to_hz: next_hz,
            });
        } else {
            runtime.refresh_hz = next_hz;
        }
        if runtime
            .session
            .as_ref()
            .is_some_and(|s| s.local_origin.is_none())
        {
            let head = glam_pose(paced.views.head);
            if head.position.length_squared() > 1e-4
                && let Some(session) = runtime.session.as_mut()
            {
                session.local_origin = Some(balvr_common::Pose {
                    position: head.position,
                    orientation: yaw_only_orientation(head.orientation),
                });
            }
        }
        let mut views = paced.views;
        if !eyes_separated(views.eyes) {
            let last = runtime.tracking_at(xr::Time::from_nanos(0));
            views.eyes = last.eyes;
            views.fov = last.fov;
        }
        let session = runtime.session.as_mut()?;
        let time = now.saturating_add(paced.latency_ns.max(0));
        let time = session
            .tracking
            .back()
            .map_or(time, |(last, _)| time.max(last.saturating_add(1)));
        if session.tracking.len() == TRACKING_HISTORY_CAPACITY {
            session.tracking.pop_front();
        }
        session.tracking.push_back((time, views));
        Some((time, exit_requested))
    }) else {
        return xr::Result::ERROR_SESSION_NOT_RUNNING;
    };
    let frame_state = unsafe { &mut *state };
    frame_state.ty = xr::StructureType::FRAME_STATE;
    frame_state.predicted_display_time = xr::Time::from_nanos(time);
    frame_state.predicted_display_period = xr::Duration::from_nanos(period_ns);
    frame_state.should_render = if paced.should_render && !exit_requested {
        xr::TRUE
    } else {
        xr::FALSE
    };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_begin_frame(
    session: xr::Session,
    _info: *const xr::FrameBeginInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    with_runtime(|runtime| {
        let Some(session) = runtime.session.as_mut() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        session.phase.begin_frame()
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

fn uv_bounds(rect: xr::Rect2Di, width: u32, height: u32) -> [f32; 4] {
    if rect.extent.width <= 0 || rect.extent.height <= 0 || width == 0 || height == 0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let u0 = rect.offset.x as f32 / width as f32;
    let v0 = rect.offset.y as f32 / height as f32;
    let u1 = (rect.offset.x + rect.extent.width) as f32 / width as f32;
    let v1 = (rect.offset.y + rect.extent.height) as f32 / height as f32;
    [u0, v0, u1, v1]
}

fn extract_layer_extras(next: *const c_void) -> ([f32; 4], [f32; 4], [i32; 4], bool) {
    let mut color_scale = [1.0f32; 4];
    let mut color_bias = [0.0f32; 4];
    let mut blend_factors = [-1i32; 4];
    let mut vertical_flip = false;
    let mut cursor = next;
    while !cursor.is_null() {
        let header = unsafe { &*(cursor as *const xr::BaseInStructure) };
        if header.ty == xr::StructureType::COMPOSITION_LAYER_COLOR_SCALE_BIAS_KHR {
            let csb = unsafe { &*(cursor as *const xr::CompositionLayerColorScaleBiasKHR) };
            color_scale = [
                csb.color_scale.r,
                csb.color_scale.g,
                csb.color_scale.b,
                csb.color_scale.a,
            ];
            color_bias = [
                csb.color_bias.r,
                csb.color_bias.g,
                csb.color_bias.b,
                csb.color_bias.a,
            ];
        } else if header.ty == xr::StructureType::COMPOSITION_LAYER_ALPHA_BLEND_FB {
            let ab = unsafe { &*(cursor as *const xr::CompositionLayerAlphaBlendFB) };
            blend_factors = [
                ab.src_factor_color,
                ab.dst_factor_color,
                ab.src_factor_alpha,
                ab.dst_factor_alpha,
            ];
        } else if header.ty == xr::StructureType::COMPOSITION_LAYER_IMAGE_LAYOUT_FB {
            let layout = unsafe { &*(cursor as *const xr::CompositionLayerImageLayoutFB) };
            vertical_flip =
                (layout.flags & xr::COMPOSITION_LAYER_IMAGE_LAYOUT_VERTICAL_FLIP_BIT_FB) != 0;
        }
        cursor = header.next;
    }
    (color_scale, color_bias, blend_factors, vertical_flip)
}

fn find_depth_info(next: *const c_void) -> Option<(u64, [f32; 4])> {
    let mut cursor = next;
    while !cursor.is_null() {
        let header = unsafe { &*(cursor as *const xr::BaseInStructure) };
        if header.ty == xr::StructureType::COMPOSITION_LAYER_DEPTH_INFO_KHR {
            let depth = unsafe { &*(cursor as *const xr::CompositionLayerDepthInfoKHR) };
            return Some((
                depth.sub_image.swapchain.into_raw(),
                [depth.min_depth, depth.max_depth, depth.near_z, depth.far_z],
            ));
        }
        cursor = header.next;
    }
    None
}

fn flip_uv_v(mut bounds: [f32; 4], flip: bool) -> [f32; 4] {
    if flip {
        bounds.swap(1, 3);
    }
    bounds
}

unsafe extern "system" fn xr_end_frame(
    session: xr::Session,
    info: *const xr::FrameEndInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    if info.environment_blend_mode != xr::EnvironmentBlendMode::OPAQUE
        && info.environment_blend_mode != xr::EnvironmentBlendMode::ALPHA_BLEND
    {
        return xr::Result::ERROR_ENVIRONMENT_BLEND_MODE_UNSUPPORTED;
    }
    let end_res = with_runtime(|runtime| {
        let Some(session) = runtime.session.as_mut() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        session.phase.end_frame()
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID);
    if end_res != xr::Result::SUCCESS {
        return end_res;
    }
    if info.layer_count == 0 || info.layers.is_null() {
        return xr::Result::SUCCESS;
    }
    let link = match with_runtime(|runtime| Arc::clone(&runtime.link)) {
        Ok(link) => link,
        Err(error) => return error,
    };
    // Keep submissions ordered with image deregistration on the same pipe.
    let mut link = link.lock().unwrap_or_else(|error| error.into_inner());
    const MAX_FENCE_ALLOCS: usize = 64;
    let prepared = with_runtime(|runtime| -> Result<Option<(Submit, [(u64, u32); MAX_FENCE_ALLOCS], usize)>, xr::Result> {
        #[cfg(debug_assertions)]
        if let Some(session) = runtime.session.as_ref()
            && !session.tracking.is_empty()
            && !session
                .tracking
                .iter()
                .any(|(time, _)| *time == info.display_time.as_nanos())
        {
            crate::ipc::trace_runtime(&format!(
                "[JUMP-DIAG] xrEndFrame missed display_time={} (tracking len={}, newest={})",
                info.display_time.as_nanos(),
                session.tracking.len(),
                session.tracking.back().map_or(0, |(t, _)| *t),
            ));
        }
        let tracking = runtime.tracking_at(info.display_time);
        let head_inv = glam_pose(tracking.head).inverse();
        let mut projections = Vec::with_capacity(1);
        let mut quads = Vec::new();
        let mut skipped_unsupported = false;
        #[derive(Clone, Copy, Default)]
        struct FenceAlloc {
            chain_id: u64,
            image_index: u32,
            wait: u64,
            signal: u64,
        }
        // Deduplicate fence signal allocation when the same swapchain image appears multiple
        // times in one xrEndFrame (e.g. single-pass stereo array or side-by-side texture).
        // Up to 16 projection layers (2 eyes each) + 16 quad layers = 48 distinct images max.
        let mut fence_alloc = [FenceAlloc::default(); MAX_FENCE_ALLOCS];
        let mut fence_alloc_len = 0usize;
        let build_result: Result<bool, xr::Result> = (|| {
            let mut get_fence_sync = |swapchains: &mut HashMap<u64, SwapchainRec>,
                                      chain_id: u64,
                                      image_index: u32|
             -> (u64, u64) {
                for alloc in &fence_alloc[..fence_alloc_len] {
                    if alloc.chain_id == chain_id && alloc.image_index == image_index {
                        return (alloc.wait, alloc.signal);
                    }
                }
                let Some(chain) = swapchains.get_mut(&chain_id) else {
                    return (0, 0);
                };
                let is_static = chain.mode.is_static();
                let (wait, signal) = chain.images[image_index as usize].prepare_submit(is_static);
                if signal > 0 && fence_alloc_len < fence_alloc.len() {
                    fence_alloc[fence_alloc_len] = FenceAlloc {
                        chain_id,
                        image_index,
                        wait,
                        signal,
                    };
                    fence_alloc_len += 1;
                }
                (wait, signal)
            };

            for index in 0..info.layer_count {
                let candidate = unsafe { *info.layers.add(index as usize) };
                if candidate.is_null() {
                    continue;
                }
                let ty = unsafe { &*candidate }.ty;
                if ty == xr::StructureType::COMPOSITION_LAYER_PROJECTION {
                    if projections.len() >= 16 {
                        continue;
                    }
                    let projection =
                        unsafe { &*(candidate as *const xr::CompositionLayerProjection) };
                    if projection.view_count == 0 || projection.views.is_null() {
                        return Err(xr::Result::ERROR_LAYER_INVALID);
                    }
                    let left = unsafe { &*projection.views };
                    let right = if projection.view_count > 1 {
                        unsafe { &*projection.views.add(1) }
                    } else {
                        left
                    };
                    #[cfg(debug_assertions)]
                    if projections.is_empty()
                        && let Ok(Some((proj_space_stage, _, _, _, _))) =
                            runtime.space_in_stage(projection.space.into_raw(), info.display_time)
                    {
                        use balvr_common::glam::EulerRot;

                        let expected_l = glam_pose(tracking.head) * glam_pose(tracking.eyes[0]);
                        let submitted_l = proj_space_stage * pose_from_xr(left.pose);
                        let ang_deg = expected_l
                            .orientation
                            .angle_between(submitted_l.orientation)
                            .to_degrees();
                        let pos_m = expected_l.position.distance(submitted_l.position);
                        let fov_diff = (left.fov.angle_left - tracking.fov[0][0])
                            .abs()
                            .max((left.fov.angle_right - tracking.fov[0][1]).abs())
                            .max((left.fov.angle_up - tracking.fov[0][2]).abs())
                            .max((left.fov.angle_down - tracking.fov[0][3]).abs());
                        if ang_deg > 0.5 || pos_m > 0.01 || fov_diff > 0.005 {
                            let dq = (expected_l.orientation.inverse() * submitted_l.orientation)
                                .normalize();
                            let (yaw, pitch, roll) = dq.to_euler(EulerRot::YXZ);
                            crate::ipc::trace_runtime(&format!(
                                "[JUMP-DIAG] xrEndFrame view mismatch: ang={:.2}deg (pitch={:+.2} yaw={:+.2} roll={:+.2}) pos={:.3}m fov_diff={:.4}rad display_time={} stamp_ns={}",
                                ang_deg,
                                pitch.to_degrees(),
                                yaw.to_degrees(),
                                roll.to_degrees(),
                                pos_m,
                                fov_diff,
                                info.display_time.as_nanos(),
                                tracking.stamp_ns,
                            ));
                        }
                    }
                    let left_chain_id = left.sub_image.swapchain.into_raw();
                    let right_chain_id = right.sub_image.swapchain.into_raw();
                    let (left_index, left_handle, left_w, left_h, left_arr) = {
                        let chain = runtime
                            .active_session()?
                            .swapchains
                            .get(&left_chain_id)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        let idx = chain.last_released.ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        let handle = chain
                            .images
                            .get(idx as usize)
                            .and_then(SwapchainImage::shared_handle)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        (idx, handle, chain.width, chain.height, chain.array_size)
                    };
                    let (right_index, right_handle, right_w, right_h, right_arr) = {
                        let chain = runtime
                            .active_session()?
                            .swapchains
                            .get(&right_chain_id)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        let idx = chain.last_released.ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        let handle = chain
                            .images
                            .get(idx as usize)
                            .and_then(SwapchainImage::shared_handle)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        (idx, handle, chain.width, chain.height, chain.array_size)
                    };
                    let (left_fence_wait, left_fence_signal) = {
                        let session = runtime.active_session_mut()?;
                        get_fence_sync(&mut session.swapchains, left_chain_id, left_index)
                    };
                    let (right_fence_wait, right_fence_signal) = {
                        let session = runtime.active_session_mut()?;
                        get_fence_sync(&mut session.swapchains, right_chain_id, right_index)
                    };
                    if projections.is_empty() {
                        static LOGGED_SUBMIT: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !LOGGED_SUBMIT.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            crate::ipc::trace_runtime(&format!(
                                "submit layers {} views {} swapchains {}/{} arrays {}/{} slices {}/{} rects {}x{} {}x{}",
                                info.layer_count,
                                projection.view_count,
                                left_chain_id,
                                right_chain_id,
                                left_arr,
                                right_arr,
                                left.sub_image.image_array_index,
                                right.sub_image.image_array_index,
                                left.sub_image.image_rect.extent.width,
                                left.sub_image.image_rect.extent.height,
                                right.sub_image.image_rect.extent.width,
                                right.sub_image.image_rect.extent.height,
                            ));
                        }
                    }
                    let (color_scale, color_bias, blend_factors, v_flip) =
                        extract_layer_extras(projection.next);
                    let (left_depth_handle, depth_range) = find_depth_info(left.next)
                        .map(|(cid, range)| {
                            let h = runtime
                                .session
                                .as_ref()
                                .and_then(|s| s.swapchains.get(&cid))
                                .and_then(|c| {
                                    c.last_released.and_then(|idx| {
                                        c.images
                                            .get(idx as usize)
                                            .and_then(SwapchainImage::shared_handle)
                                    })
                                })
                                .unwrap_or(0);
                            (h, range)
                        })
                        .unwrap_or((0, [0.0, 1.0, 0.1, 100.0]));
                    let right_depth_handle = find_depth_info(right.next)
                        .and_then(|(cid, _)| {
                            runtime
                                .session
                                .as_ref()
                                .and_then(|s| s.swapchains.get(&cid))
                                .and_then(|c| {
                                    c.last_released.and_then(|idx| {
                                        c.images
                                            .get(idx as usize)
                                            .and_then(SwapchainImage::shared_handle)
                                    })
                                })
                        })
                        .unwrap_or(0);
                    projections.push(ProjectionLayerMsg {
                        z_order: index,
                        left_handle,
                        right_handle,
                        left_fence_wait,
                        left_fence_signal,
                        right_fence_wait,
                        right_fence_signal,
                        left_slice: left.sub_image.image_array_index,
                        right_slice: right.sub_image.image_array_index,
                        left_bounds: flip_uv_v(
                            uv_bounds(left.sub_image.image_rect, left_w, left_h),
                            v_flip,
                        ),
                        right_bounds: flip_uv_v(
                            uv_bounds(right.sub_image.image_rect, right_w, right_h),
                            v_flip,
                        ),
                        left_pose: msg_from_glam(pose_from_xr(left.pose)),
                        right_pose: msg_from_glam(pose_from_xr(right.pose)),
                        left_fov: [
                            left.fov.angle_left,
                            left.fov.angle_right,
                            left.fov.angle_up,
                            left.fov.angle_down,
                        ],
                        right_fov: [
                            right.fov.angle_left,
                            right.fov.angle_right,
                            right.fov.angle_up,
                            right.fov.angle_down,
                        ],
                        color_scale,
                        color_bias,
                        blend_factors,
                        left_depth_handle,
                        right_depth_handle,
                        depth_range,
                        layer_flags: projection.layer_flags,
                    });
                } else if ty == xr::StructureType::COMPOSITION_LAYER_QUAD {
                    if quads.len() >= 16 {
                        continue;
                    }
                    let quad = unsafe { &*(candidate as *const xr::CompositionLayerQuad) };
                    if quad.size.width <= 0.0 || quad.size.height <= 0.0 {
                        continue;
                    }
                    let Some((space_stage, _, _, _, _)) =
                        runtime.space_in_stage(quad.space.into_raw(), info.display_time)?
                    else {
                        continue;
                    };
                    let chain_id = quad.sub_image.swapchain.into_raw();
                    let (image_index, handle, chain_w, chain_h) = {
                        let chain = runtime
                            .active_session()?
                            .swapchains
                            .get(&chain_id)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        let Some(idx) = chain.last_released else {
                            continue;
                        };
                        let handle = chain
                            .images
                            .get(idx as usize)
                            .and_then(SwapchainImage::shared_handle)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        (idx, handle, chain.width, chain.height)
                    };
                    let (fence_wait, fence_signal) = {
                        let session = runtime.active_session_mut()?;
                        get_fence_sync(&mut session.swapchains, chain_id, image_index)
                    };
                    let (color_scale, color_bias, blend_factors, v_flip) =
                        extract_layer_extras(quad.next);
                    let quad_in_stage = space_stage * pose_from_xr(quad.pose);
                    let pose_in_head = msg_from_glam(head_inv * quad_in_stage);
                    let eye_visibility = match quad.eye_visibility {
                        1 => 1,
                        2 => 2,
                        _ => 0,
                    };
                    quads.push(QuadLayerMsg {
                        z_order: index,
                        kind: QUAD_KIND_QUAD,
                        handle,
                        fence_wait,
                        fence_signal,
                        slice: quad.sub_image.image_array_index,
                        bounds: flip_uv_v(
                            uv_bounds(quad.sub_image.image_rect, chain_w, chain_h),
                            v_flip,
                        ),
                        pose_in_head,
                        size: [quad.size.width, quad.size.height],
                        extra: [0.0; 4],
                        color_scale,
                        color_bias,
                        blend_factors,
                        eye_visibility,
                        layer_flags: quad.layer_flags,
                    });
                } else if ty == xr::StructureType::COMPOSITION_LAYER_CYLINDER_KHR {
                    if quads.len() >= 16 {
                        continue;
                    }
                    let cyl = unsafe { &*(candidate as *const xr::CompositionLayerCylinderKHR) };
                    if cyl.radius <= 0.0 || cyl.central_angle <= 0.0 || cyl.aspect_ratio <= 0.0 {
                        continue;
                    }
                    let Some((space_stage, _, _, _, _)) =
                        runtime.space_in_stage(cyl.space.into_raw(), info.display_time)?
                    else {
                        continue;
                    };
                    let chain_id = cyl.sub_image.swapchain.into_raw();
                    let (image_index, handle, chain_w, chain_h) = {
                        let chain = runtime
                            .active_session()?
                            .swapchains
                            .get(&chain_id)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        let Some(idx) = chain.last_released else {
                            continue;
                        };
                        let handle = chain
                            .images
                            .get(idx as usize)
                            .and_then(SwapchainImage::shared_handle)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        (idx, handle, chain.width, chain.height)
                    };
                    let (fence_wait, fence_signal) = {
                        let session = runtime.active_session_mut()?;
                        get_fence_sync(&mut session.swapchains, chain_id, image_index)
                    };
                    let (color_scale, color_bias, blend_factors, v_flip) =
                        extract_layer_extras(cyl.next);
                    let cyl_pose = pose_from_xr(cyl.pose);
                    // Approximate equivalent quad center at front of cylinder (`-Z * radius`)
                    // while preserving exact cylinder parameters in `extra`.
                    let arc_w = cyl.radius * cyl.central_angle;
                    let arc_h = arc_w / cyl.aspect_ratio.max(1e-4);
                    let front_offset = balvr_common::Pose {
                        orientation: Quat::IDENTITY,
                        position: Vec3::new(0.0, 0.0, -cyl.radius),
                    };
                    let pose_in_head = msg_from_glam(head_inv * (space_stage * cyl_pose * front_offset));
                    quads.push(QuadLayerMsg {
                        z_order: index,
                        kind: QUAD_KIND_CYLINDER,
                        handle,
                        fence_wait,
                        fence_signal,
                        slice: cyl.sub_image.image_array_index,
                        bounds: flip_uv_v(
                            uv_bounds(cyl.sub_image.image_rect, chain_w, chain_h),
                            v_flip,
                        ),
                        pose_in_head,
                        size: [arc_w, arc_h],
                        extra: [cyl.radius, cyl.central_angle, cyl.aspect_ratio, 0.0],
                        color_scale,
                        color_bias,
                        blend_factors,
                        eye_visibility: match cyl.eye_visibility {
                            1 => 1,
                            2 => 2,
                            _ => 0,
                        },
                        layer_flags: cyl.layer_flags,
                    });
                } else if ty == xr::StructureType::COMPOSITION_LAYER_EQUIRECT2_KHR
                    || ty == xr::StructureType::COMPOSITION_LAYER_EQUIRECT_KHR
                {
                    if quads.len() >= 16 {
                        continue;
                    }
                    let (
                        next_ptr,
                        layer_flags,
                        space,
                        eye_vis,
                        sub_image,
                        pose,
                        extra,
                    ) = if ty == xr::StructureType::COMPOSITION_LAYER_EQUIRECT2_KHR {
                        let eq = unsafe { &*(candidate as *const xr::CompositionLayerEquirect2KHR) };
                        (
                            eq.next,
                            eq.layer_flags,
                            eq.space,
                            eq.eye_visibility,
                            eq.sub_image,
                            eq.pose,
                            [
                                eq.radius,
                                eq.central_horizontal_angle,
                                eq.upper_vertical_angle,
                                eq.lower_vertical_angle,
                            ],
                        )
                    } else {
                        let eq = unsafe { &*(candidate as *const xr::CompositionLayerEquirectKHR) };
                        (
                            eq.next,
                            eq.layer_flags,
                            eq.space,
                            eq.eye_visibility,
                            eq.sub_image,
                            eq.pose,
                            [
                                eq.radius,
                                std::f32::consts::TAU * eq.scale.x.abs().max(0.01),
                                std::f32::consts::FRAC_PI_2 * eq.scale.y.abs().max(0.01),
                                -std::f32::consts::FRAC_PI_2 * eq.scale.y.abs().max(0.01),
                            ],
                        )
                    };
                    let Some((space_stage, _, _, _, _)) =
                        runtime.space_in_stage(space.into_raw(), info.display_time)?
                    else {
                        continue;
                    };
                    let chain_id = sub_image.swapchain.into_raw();
                    let (image_index, handle, chain_w, chain_h) = {
                        let chain = runtime
                            .active_session()?
                            .swapchains
                            .get(&chain_id)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        let Some(idx) = chain.last_released else {
                            continue;
                        };
                        let handle = chain
                            .images
                            .get(idx as usize)
                            .and_then(SwapchainImage::shared_handle)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        (idx, handle, chain.width, chain.height)
                    };
                    let (fence_wait, fence_signal) = {
                        let session = runtime.active_session_mut()?;
                        get_fence_sync(&mut session.swapchains, chain_id, image_index)
                    };
                    let (color_scale, color_bias, blend_factors, v_flip) =
                        extract_layer_extras(next_ptr);
                    let pose_in_head =
                        msg_from_glam(head_inv * (space_stage * pose_from_xr(pose)));
                    quads.push(QuadLayerMsg {
                        z_order: index,
                        kind: QUAD_KIND_EQUIRECT2,
                        handle,
                        fence_wait,
                        fence_signal,
                        slice: sub_image.image_array_index,
                        bounds: flip_uv_v(
                            uv_bounds(sub_image.image_rect, chain_w, chain_h),
                            v_flip,
                        ),
                        pose_in_head,
                        size: [extra[0].max(1.0) * 2.0, extra[0].max(1.0) * 2.0],
                        extra,
                        color_scale,
                        color_bias,
                        blend_factors,
                        eye_visibility: match eye_vis {
                            1 => 1,
                            2 => 2,
                            _ => 0,
                        },
                        layer_flags,
                    });
                } else if ty == xr::StructureType::COMPOSITION_LAYER_CUBE_KHR {
                    if quads.len() >= 16 {
                        continue;
                    }
                    let cube = unsafe { &*(candidate as *const xr::CompositionLayerCubeKHR) };
                    let Some((space_stage, _, _, _, _)) =
                        runtime.space_in_stage(cube.space.into_raw(), info.display_time)?
                    else {
                        continue;
                    };
                    let chain_id = cube.swapchain.into_raw();
                    let (image_index, handle) = {
                        let chain = runtime
                            .active_session()?
                            .swapchains
                            .get(&chain_id)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        let Some(idx) = chain.last_released else {
                            continue;
                        };
                        let handle = chain
                            .images
                            .get(idx as usize)
                            .and_then(SwapchainImage::shared_handle)
                            .ok_or(xr::Result::ERROR_LAYER_INVALID)?;
                        (idx, handle)
                    };
                    let (fence_wait, fence_signal) = {
                        let session = runtime.active_session_mut()?;
                        get_fence_sync(&mut session.swapchains, chain_id, image_index)
                    };
                    let (color_scale, color_bias, blend_factors, _v_flip) =
                        extract_layer_extras(cube.next);
                    let cube_pose = balvr_common::Pose {
                        orientation: pose_from_xr(xr::Posef {
                            orientation: cube.orientation,
                            position: xr::Vector3f {
                                x: 0.0,
                                y: 0.0,
                                z: 0.0,
                            },
                        })
                        .orientation,
                        position: Vec3::ZERO,
                    };
                    let pose_in_head = msg_from_glam(head_inv * (space_stage * cube_pose));
                    quads.push(QuadLayerMsg {
                        z_order: index,
                        kind: QUAD_KIND_CUBE,
                        handle,
                        fence_wait,
                        fence_signal,
                        slice: cube.image_array_index,
                        bounds: [0.0, 0.0, 1.0, 1.0],
                        pose_in_head,
                        size: [2.0, 2.0],
                        extra: [0.0; 4],
                        color_scale,
                        color_bias,
                        blend_factors,
                        eye_visibility: match cube.eye_visibility {
                            1 => 1,
                            2 => 2,
                            _ => 0,
                        },
                        layer_flags: cube.layer_flags,
                    });
                } else {
                    skipped_unsupported = true;
                }
            }
            Ok(skipped_unsupported)
        })();
        if let Err(err) = build_result {
            // Roll back any D3D12 fence allocations made before the mid-frame error.
            if let Some(session) = runtime.session.as_mut() {
                for alloc in &fence_alloc[..fence_alloc_len] {
                    if let Some(chain) = session.swapchains.get_mut(&alloc.chain_id)
                        && let Some(image) = chain.images.get_mut(alloc.image_index as usize)
                    {
                        image.rollback_submit();
                    }
                }
            }
            return Err(err);
        }
        if skipped_unsupported && !runtime.logged_extra_layers {
            runtime.logged_extra_layers = true;
            eprintln!(
                "BALVR OpenXR: skipping unsupported non-projection/non-quad layer(s) in xrEndFrame"
            );
        }
        if projections.is_empty() && quads.is_empty() {
            return Ok(None);
        }
        let mut rollbacks = [(0u64, 0u32); MAX_FENCE_ALLOCS];
        for (dst, alloc) in rollbacks
            .iter_mut()
            .zip(&fence_alloc[..fence_alloc_len])
        {
            *dst = (alloc.chain_id, alloc.image_index);
        }
        Ok(Some((
            Submit {
                time_ns: i64::try_from(tracking.stamp_ns).unwrap_or(i64::MAX),
                pose: tracking.head,
                environment_blend_mode: info.environment_blend_mode.0,
                projections,
                quads,
            },
            rollbacks,
            fence_alloc_len,
        )))
    })
    .and_then(|result| result);
    let (submit, rollbacks, rollbacks_len) = match prepared {
        Ok(Some(triple)) => triple,
        Ok(None) => return xr::Result::SUCCESS,
        Err(error) => return error,
    };
    let rollbacks = &rollbacks[..rollbacks_len];
    let rollback_fences = |rollbacks: &[(u64, u32)]| {
        if rollbacks.is_empty() {
            return;
        }
        let _ = with_runtime(|runtime| {
            if let Some(session) = runtime.session.as_mut() {
                for &(chain_id, img_idx) in rollbacks {
                    if let Some(chain) = session.swapchains.get_mut(&chain_id)
                        && let Some(image) = chain.images.get_mut(img_idx as usize)
                    {
                        image.rollback_submit();
                    }
                }
            }
        });
    };
    match link.submit(&submit) {
        Ok(true) => xr::Result::SUCCESS,
        Ok(false) => {
            rollback_fences(&rollbacks);
            eprintln!("BALVR OpenXR: compositor dropped a frame");
            xr::Result::SUCCESS
        }
        Err(error) => {
            rollback_fences(&rollbacks);
            eprintln!("BALVR OpenXR: submit failed: {error}");
            xr::Result::ERROR_RUNTIME_FAILURE
        }
    }
}

unsafe extern "system" fn xr_string_to_path(
    instance: xr::Instance,
    string: *const c_char,
    path: *mut xr::Path,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || string.is_null() || path.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let Ok(text) = unsafe { CStr::from_ptr(string) }.to_str() else {
        return xr::Result::ERROR_PATH_INVALID;
    };
    if !text.starts_with('/') {
        return xr::Result::ERROR_PATH_INVALID;
    }
    let id = with_runtime(|runtime| {
        if let Some(id) = runtime.path_by_string.get(text) {
            return *id;
        }
        let id = runtime.alloc_id();
        runtime.paths.insert(id, text.to_owned());
        runtime.path_by_string.insert(text.to_owned(), id);
        id
    })
    .unwrap_or(0);
    if id == 0 {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    unsafe { *path = xr::Path::from_raw(id) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_path_to_string(
    instance: xr::Instance,
    path: xr::Path,
    capacity: u32,
    count: *mut u32,
    buffer: *mut c_char,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let Some(text) = with_runtime(|runtime| runtime.paths.get(&path.into_raw()).cloned())
        .ok()
        .flatten()
    else {
        return xr::Result::ERROR_PATH_INVALID;
    };
    unsafe { *count = text.len() as u32 + 1 };
    if capacity == 0 || buffer.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < text.len() as u32 + 1 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    let mut bytes = vec![0; capacity as usize];
    write_array(&mut bytes, &text);
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, capacity as usize) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_create_action_set(
    instance: xr::Instance,
    info: *const xr::ActionSetCreateInfo,
    action_set: *mut xr::ActionSet,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || info.is_null() || action_set.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let priority = unsafe { (*info).priority };
    let id = with_runtime(|runtime| {
        let id = runtime.alloc_id();
        runtime.action_sets.insert(id);
        runtime.action_set_priorities.insert(id, priority);
        id
    })
    .unwrap_or(0);
    if id == 0 {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    unsafe { *action_set = xr::ActionSet::from_raw(id) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_destroy_action_set(action_set: xr::ActionSet) -> xr::Result {
    let set_id = action_set.into_raw();
    with_runtime(|runtime| {
        if !runtime.action_sets.remove(&set_id) {
            return xr::Result::ERROR_HANDLE_INVALID;
        }
        runtime.action_set_priorities.remove(&set_id);
        if let Some(session) = runtime.session.as_mut()
            && let ActionSetState::Attached { attached, active } = &mut session.action_set_state
        {
            attached.remove(&set_id);
            active.retain(|&(id, _, _)| id != set_id);
        }
        let removed_actions: HashSet<u64> = runtime
            .actions
            .iter()
            .filter_map(|(&id, rec)| (rec.action_set == set_id).then_some(id))
            .collect();
        runtime
            .actions
            .retain(|id, _| !removed_actions.contains(id));
        runtime
            .bindings
            .retain(|b| !removed_actions.contains(&b.action));
        runtime.refresh_active_profiles();
        if let Some(session) = runtime.session.as_mut() {
            session
                .synced_inputs
                .retain(|(a, _), _| !removed_actions.contains(a));
            session
                .last_input
                .retain(|(a, _), _| !removed_actions.contains(a));
        }
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_create_action(
    action_set: xr::ActionSet,
    info: *const xr::ActionCreateInfo,
    action: *mut xr::Action,
) -> xr::Result {
    if info.is_null() || action.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    if info.count_subaction_paths > 0 && info.subaction_paths.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let set_id = action_set.into_raw();
    let mut subaction_paths = Vec::with_capacity(info.count_subaction_paths as usize);
    for index in 0..info.count_subaction_paths as usize {
        let p = unsafe { *info.subaction_paths.add(index) }.into_raw();
        subaction_paths.push(p);
    }
    let result = with_runtime(|runtime| {
        if !runtime.action_sets.contains(&set_id) {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        }
        let id = runtime.alloc_id();
        runtime.actions.insert(
            id,
            ActionRec {
                action_set: set_id,
                action_type: ActionType::from_raw(info.action_type),
                subaction_paths,
            },
        );
        Ok(id)
    })
    .and_then(|r| r);
    match result {
        Ok(id) => {
            unsafe { *action = xr::Action::from_raw(id) };
            xr::Result::SUCCESS
        }
        Err(error) => error,
    }
}

unsafe extern "system" fn xr_destroy_action(action: xr::Action) -> xr::Result {
    let action_id = action.into_raw();
    with_runtime(|runtime| {
        if runtime.actions.remove(&action_id).is_none() {
            return xr::Result::ERROR_HANDLE_INVALID;
        }
        runtime.bindings.retain(|b| b.action != action_id);
        runtime.refresh_active_profiles();
        if let Some(session) = runtime.session.as_mut() {
            session.synced_inputs.retain(|(a, _), _| *a != action_id);
            session.last_input.retain(|(a, _), _| *a != action_id);
        }
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_suggest_interaction_profile_bindings(
    instance: xr::Instance,
    info: *const xr::InteractionProfileSuggestedBinding,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || info.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    let info = unsafe { &*info };
    if info.count_suggested_bindings > 0 && info.suggested_bindings.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let profile = info.interaction_profile.into_raw();
    // Parse optional `XR_KHR_binding_modification` chain (`XR_EXT_dpad_binding`,
    // `XR_VALVE_analog_threshold`).
    let mut new_dpads = Vec::new();
    let mut new_thresholds = Vec::new();
    let mut cursor = info.next;
    while !cursor.is_null() {
        let header = unsafe { &*(cursor as *const xr::BaseInStructure) };
        if header.ty == xr::StructureType::BINDING_MODIFICATIONS_KHR {
            let mods = unsafe { &*(cursor as *const xr::BindingModificationsKHR) };
            if !mods.binding_modifications.is_null() {
                for i in 0..mods.binding_modification_count as usize {
                    let mod_ptr = unsafe { *mods.binding_modifications.add(i) };
                    if mod_ptr.is_null() {
                        continue;
                    }
                    let mod_ty = unsafe { &*mod_ptr }.ty;
                    if mod_ty == xr::StructureType::INTERACTION_PROFILE_DPAD_BINDING_EXT {
                        let dpad =
                            unsafe { &*(mod_ptr as *const xr::InteractionProfileDpadBindingEXT) };
                        new_dpads.push(DpadBindingConfig {
                            profile,
                            action_set: dpad.action_set.into_raw(),
                            binding_path_id: dpad.binding.into_raw(),
                            force_threshold: dpad.force_threshold,
                            force_threshold_released: dpad.force_threshold_released,
                            center_region: dpad.center_region,
                            wedge_angle: dpad.wedge_angle,
                            is_sticky: dpad.is_sticky == xr::TRUE,
                        });
                    } else if mod_ty
                        == xr::StructureType::INTERACTION_PROFILE_ANALOG_THRESHOLD_VALVE
                    {
                        let th = unsafe {
                            &*(mod_ptr as *const xr::InteractionProfileAnalogThresholdVALVE)
                        };
                        new_thresholds.push(AnalogThresholdConfig {
                            profile,
                            action: th.action.into_raw(),
                            binding_path_id: th.binding.into_raw(),
                            on_threshold: th.on_threshold,
                            off_threshold: th.off_threshold,
                        });
                    }
                }
            }
        }
        cursor = header.next;
    }
    with_runtime(|runtime| {
        let gaze_profile = runtime
            .paths
            .get(&profile)
            .is_some_and(|path| path == EYE_GAZE_PROFILE);
        if gaze_profile && !runtime.has_ext(EYE_GAZE_EXTENSION) {
            return xr::Result::ERROR_PATH_UNSUPPORTED;
        }
        runtime
            .bindings
            .retain(|binding| binding.profile != profile);
        runtime.dpad_bindings.retain(|d| d.profile != profile);
        runtime.dpad_bindings.extend(new_dpads);
        runtime.analog_thresholds.retain(|t| t.profile != profile);
        runtime.analog_thresholds.extend(new_thresholds);
        for index in 0..info.count_suggested_bindings as usize {
            let suggested = unsafe { &*info.suggested_bindings.add(index) };
            let path_id = suggested.binding.into_raw();
            let path = runtime.paths.get(&path_id).cloned().unwrap_or_default();
            let hash = balvr_common::hash_string;
            let scalar = scalar_candidate_hashes(&path);
            let base = path
                .strip_suffix("/x")
                .or_else(|| path.strip_suffix("/y"))
                .unwrap_or(&path);
            let vector = [hash(&format!("{base}/x")), hash(&format!("{base}/y"))];
            runtime.bindings.push(Binding {
                profile,
                action: suggested.action.into_raw(),
                path_id,
                path,
                scalar,
                vector,
            });
        }
        runtime.refresh_active_profiles();
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_attach_session_action_sets(
    session: xr::Session,
    info: *const xr::SessionActionSetsAttachInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    if info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    if info.count_action_sets > 0 && info.action_sets.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let mut sets = Vec::with_capacity(info.count_action_sets as usize);
    for index in 0..info.count_action_sets as usize {
        sets.push(unsafe { *info.action_sets.add(index) }.into_raw());
    }
    with_runtime(|runtime| {
        let Some(session) = runtime.session.as_ref() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        if matches!(session.action_set_state, ActionSetState::Attached { .. }) {
            return xr::Result::ERROR_ACTIONSETS_ALREADY_ATTACHED;
        }
        for &set_id in &sets {
            if !runtime.action_sets.contains(&set_id) {
                return xr::Result::ERROR_HANDLE_INVALID;
            }
        }
        runtime.session.as_mut().unwrap().action_set_state = ActionSetState::Attached {
            attached: sets.into_iter().collect(),
            active: Vec::new(),
        };
        // The suggested profiles are current from here on.
        if !runtime.bindings.is_empty() {
            runtime.events.push_back(RuntimeEvent::ProfileChanged);
        }
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_get_current_interaction_profile(
    session: xr::Session,
    top_level: xr::Path,
    state: *mut xr::InteractionProfileState,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let profile = with_runtime(|runtime| {
        let top = runtime
            .paths
            .get(&top_level.into_raw())
            .map(String::as_str)
            .unwrap_or("");
        if top == EYES_USER_PATH {
            let gaze_bound = runtime
                .bindings
                .iter()
                .any(|binding| is_gaze_path(&binding.path));
            return if gaze_bound && runtime.gaze_available() {
                runtime.intern_path(EYE_GAZE_PROFILE)
            } else {
                0
            };
        }
        if !top.contains("hand") {
            return 0;
        }
        runtime.active_hand_profile(top).unwrap_or(0)
    })
    .unwrap_or(0);
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::INTERACTION_PROFILE_STATE;
    state.interaction_profile = xr::Path::from_raw(profile);
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_sync_actions(
    session: xr::Session,
    info: *const xr::ActionsSyncInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    if info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    if info.count_active_action_sets > 0 && info.active_action_sets.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let mut priority_overrides: HashMap<u64, u32> = HashMap::new();
    let mut cursor = info.next;
    while !cursor.is_null() {
        let header = unsafe { &*(cursor as *const xr::BaseInStructure) };
        if header.ty == xr::StructureType::ACTIVE_ACTION_SET_PRIORITIES_EXT {
            let prios = unsafe { &*(cursor as *const xr::ActiveActionSetPrioritiesEXT) };
            if !prios.action_set_priorities.is_null() {
                for i in 0..prios.action_set_priority_count as usize {
                    let entry = unsafe { *prios.action_set_priorities.add(i) };
                    priority_overrides.insert(entry.action_set.into_raw(), entry.priority_override);
                }
            }
        }
        cursor = header.next;
    }
    let mut active_sets = Vec::with_capacity(info.count_active_action_sets as usize);
    for index in 0..info.count_active_action_sets as usize {
        let entry = unsafe { *info.active_action_sets.add(index) };
        active_sets.push((entry.action_set.into_raw(), entry.subaction_path.into_raw()));
    }
    let valid = with_runtime(|runtime| {
        let Some(session) = runtime.session.as_ref() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        match &session.action_set_state {
            ActionSetState::Detached => {
                if !active_sets.is_empty() {
                    return xr::Result::ERROR_ACTIONSET_NOT_ATTACHED;
                }
            }
            ActionSetState::Attached { attached, .. } => {
                for &(set_id, _) in &active_sets {
                    if !attached.contains(&set_id) {
                        return xr::Result::ERROR_ACTIONSET_NOT_ATTACHED;
                    }
                }
            }
        }
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID);
    if valid != xr::Result::SUCCESS {
        return valid;
    }
    let controllers = call_pipe(|link| link.controllers())
        .ok()
        .and_then(Result::ok);
    with_runtime(|runtime| {
        let resolved: Vec<(u64, u64, u32)> = active_sets
            .into_iter()
            .map(|(set_id, sub)| {
                let prio = priority_overrides
                    .get(&set_id)
                    .copied()
                    .or_else(|| runtime.action_set_priorities.get(&set_id).copied())
                    .unwrap_or(0);
                (set_id, sub, prio)
            })
            .collect();
        if let Some(session) = runtime.session.as_mut()
            && let ActionSetState::Attached { active, .. } = &mut session.action_set_state
        {
            *active = resolved;
        }
        if let Some(msg) = controllers {
            runtime.apply_controllers(msg);
        }
        runtime.sync_action_states();
    })
    .ok();
    xr::Result::SUCCESS
}

fn action_query(info: *const xr::ActionStateGetInfo) -> Result<(u64, u64), xr::Result> {
    if info.is_null() {
        return Err(xr::Result::ERROR_VALIDATION_FAILURE);
    }
    let info = unsafe { &*info };
    Ok((info.action.into_raw(), info.subaction_path.into_raw()))
}

unsafe extern "system" fn xr_get_action_state_boolean(
    session: xr::Session,
    info: *const xr::ActionStateGetInfo,
    state: *mut xr::ActionStateBoolean,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let Ok((action, subaction)) = action_query(info) else {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    };
    let synced = with_runtime(|runtime| {
        runtime
            .session
            .as_ref()
            .and_then(|s| s.synced_inputs.get(&(action, subaction)))
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default();
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_BOOLEAN;
    state.current_state = if synced.active && synced.x > 0.5 {
        xr::TRUE
    } else {
        xr::FALSE
    };
    state.changed_since_last_sync = if synced.changed { xr::TRUE } else { xr::FALSE };
    state.last_change_time = xr::Time::from_nanos(synced.last_change_time);
    state.is_active = if synced.active { xr::TRUE } else { xr::FALSE };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_action_state_float(
    session: xr::Session,
    info: *const xr::ActionStateGetInfo,
    state: *mut xr::ActionStateFloat,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let Ok((action, subaction)) = action_query(info) else {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    };
    let synced = with_runtime(|runtime| {
        runtime
            .session
            .as_ref()
            .and_then(|s| s.synced_inputs.get(&(action, subaction)))
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default();
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_FLOAT;
    state.current_state = if synced.active { synced.x } else { 0.0 };
    state.changed_since_last_sync = if synced.changed { xr::TRUE } else { xr::FALSE };
    state.last_change_time = xr::Time::from_nanos(synced.last_change_time);
    state.is_active = if synced.active { xr::TRUE } else { xr::FALSE };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_action_state_vector2f(
    session: xr::Session,
    info: *const xr::ActionStateGetInfo,
    state: *mut xr::ActionStateVector2f,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let Ok((action, subaction)) = action_query(info) else {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    };
    let synced = with_runtime(|runtime| {
        runtime
            .session
            .as_ref()
            .and_then(|s| s.synced_inputs.get(&(action, subaction)))
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default();
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_VECTOR2F;
    state.current_state = if synced.active {
        xr::Vector2f {
            x: synced.x,
            y: synced.y,
        }
    } else {
        xr::Vector2f { x: 0.0, y: 0.0 }
    };
    state.changed_since_last_sync = if synced.changed { xr::TRUE } else { xr::FALSE };
    state.last_change_time = xr::Time::from_nanos(synced.last_change_time);
    state.is_active = if synced.active { xr::TRUE } else { xr::FALSE };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_action_state_pose(
    session: xr::Session,
    info: *const xr::ActionStateGetInfo,
    state: *mut xr::ActionStatePose,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let Ok((action, subaction)) = action_query(info) else {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    };
    // The gaze stays active while the eyes are closed; only its pose is not valid then.
    let active = with_runtime(|runtime| {
        runtime.is_action_set_active(action, subaction)
            && runtime.active_bindings(action, subaction).next().is_some()
    })
    .unwrap_or(false);
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_POSE;
    state.is_active = if active { xr::TRUE } else { xr::FALSE };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_enumerate_bound_sources_for_action(
    session: xr::Session,
    info: *const xr::BoundSourcesForActionEnumerateInfo,
    capacity: u32,
    count: *mut u32,
    sources: *mut xr::Path,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let action = unsafe { &*info }.action.into_raw();
    let bound = with_runtime(|runtime| runtime.bound_sources(action)).unwrap_or_default();
    unsafe { *count = bound.len() as u32 };
    if capacity == 0 || sources.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < bound.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    for (index, path) in bound.into_iter().enumerate() {
        unsafe { *sources.add(index) = xr::Path::from_raw(path) };
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_input_source_localized_name(
    session: xr::Session,
    info: *const xr::InputSourceLocalizedNameGetInfo,
    capacity: u32,
    count: *mut u32,
    buffer: *mut c_char,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    let (path_str, active_profile) = with_runtime(|runtime| {
        let path = runtime
            .paths
            .get(&info.source_path.into_raw())
            .cloned()
            .unwrap_or_default();
        let profile_id = if path.starts_with("/user/hand/left") {
            runtime.cached_left_profile
        } else if path.starts_with("/user/hand/right") {
            runtime.cached_right_profile
        } else {
            None
        };
        let profile = profile_id.and_then(|id| runtime.paths.get(&id).cloned());
        (path, profile)
    })
    .unwrap_or_default();
    let name = if path_str.is_empty() {
        "BALVR".to_owned()
    } else {
        format_localized_source_name(&path_str, active_profile.as_deref(), info.which_components)
    };
    let required = name.len() as u32 + 1;
    unsafe { *count = required };
    if capacity == 0 || buffer.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < required {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    let mut bytes = vec![0; capacity as usize];
    write_array(&mut bytes, &name);
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, capacity as usize) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_apply_haptic_feedback(
    session: xr::Session,
    info: *const xr::HapticActionInfo,
    haptic: *const xr::HapticBaseHeader,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || haptic.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    let info = unsafe { &*info };
    let header = unsafe { &*haptic };
    if header.ty == xr::StructureType::HAPTIC_VIBRATION {
        let vibration = unsafe { &*(haptic as *const xr::HapticVibration) };
        let duration_ns = if vibration.duration.as_nanos() < 0 {
            100_000_000
        } else {
            vibration.duration.as_nanos()
        };
        let messages = with_runtime(|runtime| {
            runtime.haptic_messages(
                info.action.into_raw(),
                info.subaction_path.into_raw(),
                duration_ns,
                vibration.frequency,
                vibration.amplitude,
            )
        })
        .unwrap_or_default();
        for message in messages {
            if let Ok(Err(error)) = call_pipe(|link| link.haptics(&message)) {
                eprintln!("BALVR OpenXR: haptics: {error}");
            }
        }
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_stop_haptic_feedback(
    session: xr::Session,
    info: *const xr::HapticActionInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    let info = unsafe { &*info };
    let messages = with_runtime(|runtime| {
        runtime.haptic_messages(
            info.action.into_raw(),
            info.subaction_path.into_raw(),
            0,
            0.0,
            0.0,
        )
    })
    .unwrap_or_default();
    for message in messages {
        if let Ok(Err(error)) = call_pipe(|link| link.haptics(&message)) {
            eprintln!("BALVR OpenXR: stop haptics: {error}");
        }
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_d3d11_graphics_requirements_khr(
    instance: xr::Instance,
    system_id: xr::SystemId,
    requirements: *mut xr::GraphicsRequirementsD3D11KHR,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 || requirements.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let luid = with_runtime(|runtime| {
        runtime.graphics_requirements_queried = true;
        runtime.adapter_luid
    })
    .unwrap_or(0);
    let requirements = unsafe { &mut *requirements };
    requirements.ty = xr::StructureType::GRAPHICS_REQUIREMENTS_D3D11_KHR;
    requirements.adapter_luid = luid_from_u64(luid);
    requirements.min_feature_level = 0xb000; // D3D_FEATURE_LEVEL_11_0
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_d3d12_graphics_requirements_khr(
    instance: xr::Instance,
    system_id: xr::SystemId,
    requirements: *mut xr::GraphicsRequirementsD3D12KHR,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 || requirements.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let luid = with_runtime(|runtime| {
        runtime.graphics_requirements_queried = true;
        runtime.adapter_luid
    })
    .unwrap_or(0);
    let requirements = unsafe { &mut *requirements };
    requirements.ty = xr::StructureType::GRAPHICS_REQUIREMENTS_D3D12_KHR;
    requirements.adapter_luid = luid_from_u64(luid);
    requirements.min_feature_level = 0xb000; // D3D_FEATURE_LEVEL_11_0
    xr::Result::SUCCESS
}

fn luid_from_u64(value: u64) -> xr::Luid {
    xr::Luid {
        low_part: value as u32,
        high_part: (value >> 32) as i32,
    }
}

unsafe extern "system" fn xr_convert_win32_performance_counter_to_time_khr(
    instance: xr::Instance,
    counter: *const i64,
    time: *mut xr::Time,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || counter.is_null() || time.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let counter = unsafe { *counter };
    let nanos = with_runtime(|runtime| runtime.qpc_to_time(counter)).unwrap_or(0);
    unsafe { *time = xr::Time::from_nanos(nanos) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_convert_time_to_win32_performance_counter_khr(
    instance: xr::Instance,
    time: xr::Time,
    counter: *mut i64,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || counter.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let qpc = with_runtime(|runtime| runtime.time_to_qpc(time.as_nanos())).unwrap_or(0);
    unsafe { *counter = qpc };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_visibility_mask_khr(
    session: xr::Session,
    view_configuration_type: xr::ViewConfigurationType,
    view_index: u32,
    _visibility_mask_type: i32,
    visibility_mask: *mut xr::VisibilityMaskKHR,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || visibility_mask.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if view_configuration_type != xr::ViewConfigurationType::PRIMARY_STEREO || view_index >= 2 {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let mask = unsafe { &mut *visibility_mask };
    mask.ty = xr::StructureType::VISIBILITY_MASK_KHR;
    // Empty mask signals full rectangular visibility without a hidden-area stencil.
    mask.vertex_count_output = 0;
    mask.index_count_output = 0;
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_enumerate_display_refresh_rates_fb(
    session: xr::Session,
    capacity: u32,
    count: *mut u32,
    rates: *mut f32,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let offered = with_runtime(|runtime| {
        if runtime.offered_refresh_rates.is_empty() {
            vec![runtime.refresh_hz]
        } else {
            runtime.offered_refresh_rates.clone()
        }
    })
    .unwrap_or_else(|_| vec![90.0]);
    unsafe { *count = offered.len() as u32 };
    if capacity == 0 || rates.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < offered.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    unsafe { std::ptr::copy_nonoverlapping(offered.as_ptr(), rates, offered.len()) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_display_refresh_rate_fb(
    session: xr::Session,
    rate: *mut f32,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || rate.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let current = with_runtime(|runtime| runtime.refresh_hz).unwrap_or(90.0);
    unsafe { *rate = current };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_request_display_refresh_rate_fb(
    session: xr::Session,
    rate: f32,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || !rate.is_finite() || rate < 0.0 {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let supported = with_runtime(|runtime| {
        if rate == 0.0 || runtime.offered_refresh_rates.is_empty() {
            true
        } else {
            runtime
                .offered_refresh_rates
                .iter()
                .any(|&offered| (offered - rate).abs() < 0.5)
        }
    })
    .unwrap_or(false);
    if !supported {
        return xr::Result::ERROR_DISPLAY_REFRESH_RATE_UNSUPPORTED_FB;
    }
    match call_pipe(|link| link.request_refresh_rate(rate)) {
        Ok(Ok(true)) => {
            if rate > 0.0 {
                with_runtime(|runtime| {
                    let prev = runtime.refresh_hz;
                    runtime.refresh_hz = rate;
                    if (prev - rate).abs() > 0.5 && runtime.has_ext("XR_FB_display_refresh_rate") {
                        runtime.push_event(RuntimeEvent::DisplayRefreshRateChanged {
                            from_hz: prev,
                            to_hz: rate,
                        });
                    }
                })
                .ok();
            }
            xr::Result::SUCCESS
        }
        Ok(Ok(false)) => xr::Result::ERROR_DISPLAY_REFRESH_RATE_UNSUPPORTED_FB,
        Ok(Err(error)) => {
            eprintln!("BALVR OpenXR: request refresh rate failed: {error}");
            xr::Result::ERROR_RUNTIME_FAILURE
        }
        Err(error) => error,
    }
}

unsafe extern "system" fn xr_create_hand_tracker_ext(
    session: xr::Session,
    info: *const xr::HandTrackerCreateInfoEXT,
    hand_tracker: *mut xr::HandTrackerEXT,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || hand_tracker.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    let Some(hand) = HandSide::from_raw(info.hand) else {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    };
    if info.hand_joint_set != 0 {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let result = with_runtime(|runtime| {
        if !runtime.has_ext(HAND_TRACKING_EXTENSION) {
            return Err(xr::Result::ERROR_FUNCTION_UNSUPPORTED);
        }
        if runtime.session.is_none() {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        }
        let id = runtime.alloc_id();
        runtime
            .session
            .as_mut()
            .unwrap()
            .hand_trackers
            .insert(id, HandTrackerRec { hand });
        Ok(id)
    })
    .and_then(|r| r);
    match result {
        Ok(id) => {
            unsafe { *hand_tracker = xr::HandTrackerEXT::from_raw(id) };
            xr::Result::SUCCESS
        }
        Err(error) => error,
    }
}

unsafe extern "system" fn xr_destroy_hand_tracker_ext(
    hand_tracker: xr::HandTrackerEXT,
) -> xr::Result {
    with_runtime(|runtime| {
        if runtime
            .session
            .as_mut()
            .and_then(|s| s.hand_trackers.remove(&hand_tracker.into_raw()))
            .is_some()
        {
            xr::Result::SUCCESS
        } else {
            xr::Result::ERROR_HANDLE_INVALID
        }
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_locate_hand_joints_ext(
    hand_tracker: xr::HandTrackerEXT,
    locate_info: *const xr::HandJointsLocateInfoEXT,
    locations: *mut xr::HandJointLocationsEXT,
) -> xr::Result {
    if locate_info.is_null() || locations.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let locate_info = unsafe { &*locate_info };
    let locations = unsafe { &mut *locations };
    if locations.joint_count < 26 || locations.joint_locations.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let located = with_runtime(|runtime| {
        let Some(rec) = runtime
            .active_session()?
            .hand_trackers
            .get(&hand_tracker.into_raw())
        else {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        };
        let base = runtime.space_in_stage(locate_info.base_space.into_raw(), locate_info.time)?;
        let (skeleton, prev_skeleton, is_right) = match rec.hand {
            HandSide::Left => (runtime.left_skeleton, runtime.prev_left_skeleton, false),
            HandSide::Right => (runtime.right_skeleton, runtime.prev_right_skeleton, true),
        };
        let head = glam_pose(runtime.tracking_at(locate_info.time).head);
        let dt_s = if runtime.prev_skeleton_time > 0
            && runtime.curr_skeleton_time > runtime.prev_skeleton_time
        {
            (runtime.curr_skeleton_time - runtime.prev_skeleton_time) as f32 * 1e-9
        } else {
            0.0
        };
        let curr_time = runtime.curr_skeleton_time;
        Ok((
            base,
            skeleton,
            prev_skeleton,
            is_right,
            head,
            dt_s,
            curr_time,
        ))
    })
    .and_then(|r| r);
    let (base, skeleton, prev_skeleton, is_right, head, dt_s, curr_time) = match located {
        Ok(data) => data,
        Err(error) => return error,
    };
    locations.ty = xr::StructureType::HAND_JOINT_LOCATIONS_EXT;
    let tracked = xr::SpaceLocationFlags::ORIENTATION_VALID
        | xr::SpaceLocationFlags::POSITION_VALID
        | xr::SpaceLocationFlags::ORIENTATION_TRACKED
        | xr::SpaceLocationFlags::POSITION_TRACKED;
    let vels = match (&prev_skeleton, &skeleton) {
        (Some(prev), Some(curr)) => compute_hand_joint_velocities(prev, curr, dt_s),
        _ => [(Vec3::ZERO, Vec3::ZERO, false); 26],
    };
    match (base, skeleton) {
        (Some((base_pose, base_lin, base_ang, _, _)), Some(joints)) => {
            let base_inv = base_pose.inverse();
            locations.is_active = xr::TRUE;
            for (index, joint) in joints.iter().enumerate() {
                let slot = unsafe { &mut *locations.joint_locations.add(index) };
                if joint.valid {
                    let mut stage_pose = glam_pose(*joint);
                    let (j_lin, j_ang, v_ok) = vels[index];
                    if v_ok && curr_time > 0 && locate_info.time.as_nanos() > 0 {
                        stage_pose = extrapolate_action_pose(
                            stage_pose,
                            j_lin,
                            j_ang,
                            curr_time,
                            locate_info.time.as_nanos(),
                        );
                    }
                    let rel = base_inv * stage_pose;
                    slot.location_flags = tracked;
                    slot.pose = pose_from_msg(msg_from_glam(rel));
                    slot.radius = HAND_JOINT_RADII_M[index];
                } else {
                    slot.location_flags = xr::SpaceLocationFlags::EMPTY;
                    slot.pose = pose_from_msg(PoseMsg::IDENTITY);
                    slot.radius = 0.0;
                }
            }
            // Populate optional chained output structures (`HandJointVelocitiesEXT`,
            // `HandTrackingAimStateFB`, `HandTrackingDataSourceStateEXT`).
            let mut next = locations.next as *mut xr::BaseOutStructure;
            while !next.is_null() {
                let st = unsafe { &mut *next };
                if st.ty == xr::StructureType::HAND_JOINT_VELOCITIES_EXT {
                    let hv = unsafe { &mut *(next as *mut xr::HandJointVelocitiesEXT) };
                    if !hv.joint_velocities.is_null() && hv.joint_count >= 26 {
                        for index in 0..26 {
                            let out = unsafe { &mut *hv.joint_velocities.add(index) };
                            let (j_lin, j_ang, v_ok) = vels[index];
                            if joints[index].valid && v_ok {
                                let (_, rel_lin, rel_ang) = relative_pose_and_velocity(
                                    glam_pose(joints[index]),
                                    j_lin,
                                    j_ang,
                                    base_pose,
                                    base_lin,
                                    base_ang,
                                );
                                out.velocity_flags = xr::SpaceVelocityFlags::LINEAR_VALID
                                    | xr::SpaceVelocityFlags::ANGULAR_VALID;
                                out.linear_velocity = xr::Vector3f {
                                    x: rel_lin.x,
                                    y: rel_lin.y,
                                    z: rel_lin.z,
                                };
                                out.angular_velocity = xr::Vector3f {
                                    x: rel_ang.x,
                                    y: rel_ang.y,
                                    z: rel_ang.z,
                                };
                            } else {
                                out.velocity_flags = xr::SpaceVelocityFlags::EMPTY;
                                out.linear_velocity = xr::Vector3f {
                                    x: 0.0,
                                    y: 0.0,
                                    z: 0.0,
                                };
                                out.angular_velocity = xr::Vector3f {
                                    x: 0.0,
                                    y: 0.0,
                                    z: 0.0,
                                };
                            }
                        }
                    }
                } else if st.ty == xr::StructureType::HAND_TRACKING_AIM_STATE_FB {
                    let aim = unsafe { &mut *(next as *mut xr::HandTrackingAimStateFB) };
                    if let Some(hi) = compute_hand_interaction(&joints, head, is_right) {
                        let mut status = xr::HAND_TRACKING_AIM_COMPUTED_BIT_FB;
                        if hi.aim_valid {
                            status |= xr::HAND_TRACKING_AIM_VALID_BIT_FB;
                        }
                        if hi.pinch_index > 0.75 {
                            status |= xr::HAND_TRACKING_AIM_INDEX_PINCHING_BIT_FB;
                        }
                        if hi.pinch_middle > 0.75 {
                            status |= xr::HAND_TRACKING_AIM_MIDDLE_PINCHING_BIT_FB;
                        }
                        if hi.pinch_ring > 0.75 {
                            status |= xr::HAND_TRACKING_AIM_RING_PINCHING_BIT_FB;
                        }
                        if hi.pinch_little > 0.75 {
                            status |= xr::HAND_TRACKING_AIM_LITTLE_PINCHING_BIT_FB;
                        }
                        if hi.system_gesture {
                            status |= xr::HAND_TRACKING_AIM_SYSTEM_GESTURE_BIT_FB;
                        }
                        if is_right {
                            status |= xr::HAND_TRACKING_AIM_DOMINANT_HAND_BIT_FB;
                        }
                        aim.status = status;
                        aim.aim_pose = pose_from_msg(msg_from_glam(base_inv * hi.aim_pose));
                        aim.pinch_strength_index = hi.pinch_index;
                        aim.pinch_strength_middle = hi.pinch_middle;
                        aim.pinch_strength_ring = hi.pinch_ring;
                        aim.pinch_strength_little = hi.pinch_little;
                    } else {
                        aim.status = 0;
                    }
                } else if st.ty == xr::StructureType::HAND_TRACKING_DATA_SOURCE_STATE_EXT {
                    let ds = unsafe { &mut *(next as *mut xr::HandTrackingDataSourceStateEXT) };
                    ds.is_active = xr::TRUE;
                    ds.data_source = xr::HAND_TRACKING_DATA_SOURCE_UNOBSTRUCTED_EXT;
                }
                next = st.next;
            }
        }
        _ => {
            locations.is_active = xr::FALSE;
            for index in 0..26usize {
                let slot = unsafe { &mut *locations.joint_locations.add(index) };
                slot.location_flags = xr::SpaceLocationFlags::EMPTY;
                slot.pose = pose_from_msg(PoseMsg::IDENTITY);
                slot.radius = 0.0;
            }
            let mut next = locations.next as *mut xr::BaseOutStructure;
            while !next.is_null() {
                let st = unsafe { &mut *next };
                if st.ty == xr::StructureType::HAND_TRACKING_DATA_SOURCE_STATE_EXT {
                    let ds = unsafe { &mut *(next as *mut xr::HandTrackingDataSourceStateEXT) };
                    ds.is_active = xr::FALSE;
                } else if st.ty == xr::StructureType::HAND_TRACKING_AIM_STATE_FB {
                    let aim = unsafe { &mut *(next as *mut xr::HandTrackingAimStateFB) };
                    aim.status = 0;
                }
                next = st.next;
            }
        }
    }
    xr::Result::SUCCESS
}

// ============================================================================
// OpenXR 1.1 Core (`xrLocateSpaces`) & Extension Entry Points
// ============================================================================

unsafe extern "system" fn xr_locate_spaces(
    session: xr::Session,
    locate_info: *const xr::SpacesLocateInfo,
    space_locations: *mut xr::SpaceLocations,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || locate_info.is_null() || space_locations.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*locate_info };
    let locs = unsafe { &mut *space_locations };
    if info.space_count > 0 && (info.spaces.is_null() || locs.locations.is_null()) {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if locs.location_count < info.space_count {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let mut vel_out: *mut xr::SpaceVelocities = std::ptr::null_mut();
    let mut next = locs.next as *mut xr::BaseOutStructure;
    while !next.is_null() {
        let st = unsafe { &mut *next };
        if st.ty == xr::StructureType::SPACE_VELOCITIES {
            vel_out = next as *mut xr::SpaceVelocities;
            break;
        }
        next = st.next;
    }
    for i in 0..info.space_count as usize {
        let space = unsafe { *info.spaces.add(i) };
        let mut single_vel = xr::SpaceVelocity {
            ty: xr::StructureType::SPACE_VELOCITY,
            next: std::ptr::null_mut(),
            velocity_flags: xr::SpaceVelocityFlags::EMPTY,
            linear_velocity: xr::Vector3f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            angular_velocity: xr::Vector3f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
        };
        let mut single_loc = xr::SpaceLocation {
            ty: xr::StructureType::SPACE_LOCATION,
            next: if vel_out.is_null() {
                std::ptr::null_mut()
            } else {
                (&mut single_vel as *mut xr::SpaceVelocity).cast()
            },
            location_flags: xr::SpaceLocationFlags::EMPTY,
            pose: pose_from_msg(PoseMsg::IDENTITY),
        };
        let res = unsafe { xr_locate_space(space, info.base_space, info.time, &mut single_loc) };
        if res != xr::Result::SUCCESS {
            return res;
        }
        unsafe {
            *locs.locations.add(i) = xr::SpaceLocationData {
                location_flags: single_loc.location_flags,
                pose: single_loc.pose,
            };
        }
        if !vel_out.is_null() {
            let v = unsafe { &mut *vel_out };
            if !v.velocities.is_null() && (i as u32) < v.velocity_count {
                unsafe {
                    *v.velocities.add(i) = xr::SpaceVelocityData {
                        velocity_flags: single_vel.velocity_flags,
                        linear_velocity: single_vel.linear_velocity,
                        angular_velocity: single_vel.angular_velocity,
                    };
                }
            }
        }
    }
    xr::Result::SUCCESS
}

// --- Vulkan (`XR_KHR_vulkan_enable` / `XR_KHR_vulkan_enable2`) ---

fn write_string_buffer(
    text: &str,
    capacity: u32,
    count: *mut u32,
    buffer: *mut c_char,
) -> xr::Result {
    if count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let required = text.len() as u32 + 1;
    unsafe { *count = required };
    if capacity == 0 || buffer.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < required {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    let mut bytes = vec![0 as c_char; capacity as usize];
    write_array(&mut bytes, text);
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, capacity as usize) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_vulkan_instance_extensions_khr(
    instance: xr::Instance,
    system_id: xr::SystemId,
    capacity: u32,
    count: *mut u32,
    buffer: *mut c_char,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    write_string_buffer(VULKAN_INSTANCE_EXTENSIONS, capacity, count, buffer)
}

unsafe extern "system" fn xr_get_vulkan_device_extensions_khr(
    instance: xr::Instance,
    system_id: xr::SystemId,
    capacity: u32,
    count: *mut u32,
    buffer: *mut c_char,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    write_string_buffer(VULKAN_DEVICE_EXTENSIONS, capacity, count, buffer)
}

unsafe extern "system" fn xr_get_vulkan_graphics_device_khr(
    instance: xr::Instance,
    system_id: xr::SystemId,
    vk_instance: *mut c_void,
    vk_physical_device: *mut *mut c_void,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID
        || system_id.into_raw() != 1
        || vk_instance.is_null()
        || vk_physical_device.is_null()
    {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let luid = with_runtime(|runtime| {
        runtime.vulkan_instance = Some(vk_instance as usize);
        runtime.adapter_luid
    })
    .unwrap_or(0);
    match crate::vulkan::get_physical_device_by_luid(vk_instance, luid) {
        Ok(dev) => {
            unsafe { *vk_physical_device = dev };
            xr::Result::SUCCESS
        }
        Err(err) => {
            eprintln!("BALVR OpenXR: xrGetVulkanGraphicsDeviceKHR: {err}");
            xr::Result::ERROR_RUNTIME_FAILURE
        }
    }
}

unsafe extern "system" fn xr_get_vulkan_graphics_device2_khr(
    instance: xr::Instance,
    info: *const xr::VulkanGraphicsDeviceGetInfoKHR,
    vk_physical_device: *mut *mut c_void,
) -> xr::Result {
    if info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    unsafe {
        xr_get_vulkan_graphics_device_khr(
            instance,
            info.system_id,
            info.vulkan_instance,
            vk_physical_device,
        )
    }
}

unsafe extern "system" fn xr_get_vulkan_graphics_requirements_khr(
    instance: xr::Instance,
    system_id: xr::SystemId,
    requirements: *mut xr::GraphicsRequirementsVulkanKHR,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 || requirements.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let _ = with_runtime(|runtime| runtime.graphics_requirements_queried = true);
    let req = unsafe { &mut *requirements };
    req.ty = xr::StructureType::GRAPHICS_REQUIREMENTS_VULKAN_KHR;
    req.min_api_version_supported = xr::Version::from_raw((1u64 << 48) | (1u64 << 32)); // Vulkan 1.1
    req.max_api_version_supported = xr::Version::from_raw((1u64 << 48) | (4u64 << 32)); // Vulkan 1.4
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_create_vulkan_instance_khr(
    instance: xr::Instance,
    info: *const xr::VulkanInstanceCreateInfoKHR,
    vk_instance: *mut *mut c_void,
    vk_result: *mut i32,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let res = unsafe { crate::vulkan::create_vulkan_instance(&*info, vk_instance, vk_result) };
    if res == xr::Result::SUCCESS && !vk_result.is_null() && !vk_instance.is_null() {
        let vk_res = unsafe { *vk_result };
        let inst = unsafe { *vk_instance };
        if vk_res == 0 && !inst.is_null() {
            let _ = with_runtime(|runtime| {
                runtime.vulkan_instance = Some(inst as usize);
            });
        }
    }
    res
}

unsafe extern "system" fn xr_create_vulkan_device_khr(
    instance: xr::Instance,
    info: *const xr::VulkanDeviceCreateInfoKHR,
    vk_device: *mut *mut c_void,
    vk_result: *mut i32,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let vk_instance = with_runtime(|runtime| runtime.vulkan_instance.unwrap_or(0) as *mut c_void)
        .unwrap_or(std::ptr::null_mut());
    unsafe { crate::vulkan::create_vulkan_device(vk_instance, &*info, vk_device, vk_result) }
}

// --- OpenGL (`XR_KHR_opengl_enable`) ---

unsafe extern "system" fn xr_get_opengl_graphics_requirements_khr(
    instance: xr::Instance,
    system_id: xr::SystemId,
    requirements: *mut xr::GraphicsRequirementsOpenGLKHR,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 || requirements.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let _ = with_runtime(|runtime| runtime.graphics_requirements_queried = true);
    let req = unsafe { &mut *requirements };
    req.ty = xr::StructureType::GRAPHICS_REQUIREMENTS_OPENGL_KHR;
    req.min_api_version_supported = xr::Version::from_raw((4u64 << 48) | (3u64 << 32)); // OpenGL 4.3
    req.max_api_version_supported = xr::Version::from_raw((4u64 << 48) | (6u64 << 32)); // OpenGL 4.6
    xr::Result::SUCCESS
}

// --- Color space (`XR_FB_color_space`) ---

const SUPPORTED_COLOR_SPACES: [i32; 4] = [
    xr::COLOR_SPACE_REC709_FB,
    xr::COLOR_SPACE_REC2020_FB,
    xr::COLOR_SPACE_QUEST_FB,
    xr::COLOR_SPACE_P3_FB,
];

unsafe extern "system" fn xr_enumerate_color_spaces_fb(
    session: xr::Session,
    capacity: u32,
    count: *mut u32,
    color_spaces: *mut i32,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    unsafe { *count = SUPPORTED_COLOR_SPACES.len() as u32 };
    if capacity == 0 || color_spaces.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < SUPPORTED_COLOR_SPACES.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(
            SUPPORTED_COLOR_SPACES.as_ptr(),
            color_spaces,
            SUPPORTED_COLOR_SPACES.len(),
        );
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_set_color_space_fb(
    session: xr::Session,
    color_space: i32,
) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    if !SUPPORTED_COLOR_SPACES.contains(&color_space) && color_space != xr::COLOR_SPACE_UNMANAGED_FB
    {
        return xr::Result::ERROR_COLOR_SPACE_UNSUPPORTED_FB;
    }
    with_runtime(|runtime| {
        let Some(session) = runtime.session.as_mut() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        session.color_space = color_space;
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

// --- Debug utils (`XR_EXT_debug_utils`) ---

unsafe extern "system" fn xr_set_debug_utils_object_name_ext(
    instance: xr::Instance,
    info: *const xr::DebugUtilsObjectNameInfoEXT,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    let name = unsafe { crate::debug_utils::cstr_opt(info.object_name) };
    with_runtime(|runtime| {
        runtime
            .debug_utils
            .set_object_name(info.object_type, info.object_handle, name);
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_create_debug_utils_messenger_ext(
    instance: xr::Instance,
    info: *const xr::DebugUtilsMessengerCreateInfoEXT,
    messenger: *mut xr::DebugUtilsMessengerEXT,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || info.is_null() || messenger.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
    let Some(callback) = info.user_callback else {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    };
    let id = with_runtime(|runtime| {
        let id = runtime.alloc_id();
        runtime.debug_utils.messengers.insert(
            id,
            DebugMessengerRec {
                severities: info.message_severities,
                types: info.message_types,
                callback,
                user_data: info.user_data as usize,
            },
        );
        id
    })
    .unwrap_or(0);
    if id == 0 {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    unsafe { *messenger = xr::DebugUtilsMessengerEXT::from_raw(id) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_destroy_debug_utils_messenger_ext(
    messenger: xr::DebugUtilsMessengerEXT,
) -> xr::Result {
    with_runtime(|runtime| {
        if runtime
            .debug_utils
            .messengers
            .remove(&messenger.into_raw())
            .is_some()
        {
            xr::Result::SUCCESS
        } else {
            xr::Result::ERROR_HANDLE_INVALID
        }
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_submit_debug_utils_message_ext(
    instance: xr::Instance,
    severity: u64,
    types: u64,
    callback_data: *const xr::DebugUtilsMessengerCallbackDataEXT,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || callback_data.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let (callbacks, labels) = match with_runtime(|runtime| {
        (
            runtime.debug_utils.matching_messengers(severity, types),
            runtime.debug_utils.session_label_cstrings(),
        )
    }) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    if callbacks.is_empty() {
        return xr::Result::SUCCESS;
    }
    let orig = unsafe { &*callback_data };
    let mut xr_labels: Vec<xr::DebugUtilsLabelEXT> = labels
        .iter()
        .map(|s| xr::DebugUtilsLabelEXT {
            ty: xr::StructureType::DEBUG_UTILS_LABEL_EXT,
            next: std::ptr::null(),
            label_name: s.as_ptr(),
        })
        .collect();
    let enriched = xr::DebugUtilsMessengerCallbackDataEXT {
        session_label_count: if orig.session_label_count > 0 {
            orig.session_label_count
        } else {
            xr_labels.len() as u32
        },
        session_labels: if orig.session_label_count > 0 {
            orig.session_labels
        } else if xr_labels.is_empty() {
            std::ptr::null_mut()
        } else {
            xr_labels.as_mut_ptr()
        },
        ..*orig
    };
    for (cb, user_data) in callbacks {
        unsafe {
            cb(severity, types, &enriched, user_data);
        }
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_session_begin_debug_utils_label_region_ext(
    session: xr::Session,
    label_info: *const xr::DebugUtilsLabelEXT,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || label_info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let label =
        unsafe { crate::debug_utils::cstr_opt((*label_info).label_name) }.unwrap_or_default();
    with_runtime(|runtime| {
        runtime.debug_utils.push_label(label);
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_session_end_debug_utils_label_region_ext(
    session: xr::Session,
) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    with_runtime(|runtime| {
        runtime.debug_utils.pop_label();
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_session_insert_debug_utils_label_ext(
    session: xr::Session,
    label_info: *const xr::DebugUtilsLabelEXT,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || label_info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    xr::Result::SUCCESS
}

// --- Simultaneous hands & controllers (`XR_META_simultaneous_hands_and_controllers`) ---

unsafe extern "system" fn xr_resume_simultaneous_hands_and_controllers_meta(
    session: xr::Session,
    info: *const xr::SimultaneousHandsAndControllersTrackingResumeInfoMETA,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    with_runtime(|runtime| {
        let Some(session) = runtime.session.as_mut() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        session.simultaneous_hands_active = true;
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_pause_simultaneous_hands_and_controllers_meta(
    session: xr::Session,
    info: *const xr::SimultaneousHandsAndControllersTrackingPauseInfoMETA,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    with_runtime(|runtime| {
        let Some(session) = runtime.session.as_mut() else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        session.simultaneous_hands_active = false;
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

// --- Vive tracker (`XR_HTCX_vive_tracker_interaction`) ---

unsafe extern "system" fn xr_enumerate_vive_tracker_paths_htcx(
    instance: xr::Instance,
    capacity: u32,
    count: *mut u32,
    paths: *mut xr::ViveTrackerPathsHTCX,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let list = with_runtime(|runtime| {
        let mut out = Vec::with_capacity(runtime.vive_trackers.len());
        let trackers: Vec<(String, String)> = runtime
            .vive_trackers
            .iter()
            .map(|t| (t.persistent_path.clone(), t.role_path.clone()))
            .collect();
        for (p, r) in trackers {
            let p_id = runtime.intern_path(&p);
            let r_id = runtime.intern_path(&r);
            out.push((p_id, r_id));
        }
        out
    })
    .unwrap_or_default();
    unsafe { *count = list.len() as u32 };
    if capacity == 0 || paths.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < list.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    for (idx, (p_id, r_id)) in list.into_iter().enumerate() {
        let slot = unsafe { &mut *paths.add(idx) };
        slot.ty = xr::StructureType::VIVE_TRACKER_PATHS_HTCX;
        slot.persistent_path = xr::Path::from_raw(p_id);
        slot.role_path = xr::Path::from_raw(r_id);
    }
    xr::Result::SUCCESS
}

// --- Face tracking (`XR_FB_face_tracking2`) ---

unsafe extern "system" fn xr_create_face_tracker2_fb(
    session: xr::Session,
    info: *const xr::FaceTrackerCreateInfo2FB,
    face_tracker: *mut xr::FaceTracker2FB,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || face_tracker.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let result = with_runtime(|runtime| {
        if !runtime.has_ext("XR_FB_face_tracking2") {
            return Err(xr::Result::ERROR_FUNCTION_UNSUPPORTED);
        }
        if runtime.session.is_none() {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        }
        let id = runtime.alloc_id();
        runtime.session.as_mut().unwrap().face_trackers.insert(id);
        Ok(id)
    })
    .and_then(|r| r);
    match result {
        Ok(id) => {
            unsafe { *face_tracker = xr::FaceTracker2FB::from_raw(id) };
            xr::Result::SUCCESS
        }
        Err(err) => err,
    }
}

unsafe extern "system" fn xr_destroy_face_tracker2_fb(
    face_tracker: xr::FaceTracker2FB,
) -> xr::Result {
    with_runtime(|runtime| {
        if runtime
            .session
            .as_mut()
            .is_some_and(|s| s.face_trackers.remove(&face_tracker.into_raw()))
        {
            xr::Result::SUCCESS
        } else {
            xr::Result::ERROR_HANDLE_INVALID
        }
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_get_face_expression_weights2_fb(
    face_tracker: xr::FaceTracker2FB,
    expression_info: *const xr::FaceExpressionInfo2FB,
    expression_weights: *mut xr::FaceExpressionWeights2FB,
) -> xr::Result {
    if expression_info.is_null() || expression_weights.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let out = unsafe { &mut *expression_weights };
    let data = with_runtime(|runtime| {
        if !runtime
            .active_session()?
            .face_trackers
            .contains(&face_tracker.into_raw())
        {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        }
        Ok((
            runtime.face_expressions.to_fb70(),
            runtime.qpc_to_time(qpc_now()),
        ))
    })
    .and_then(|r| r);
    let (weights, now) = match data {
        Ok(v) => v,
        Err(err) => return err,
    };
    out.ty = xr::StructureType::FACE_EXPRESSION_WEIGHTS2_FB;
    out.data_source = xr::FACE_TRACKING_DATA_SOURCE2_VISUAL_FB;
    out.time = xr::Time::from_nanos(now);
    if let Some(w) = weights {
        out.is_valid = xr::TRUE;
        out.is_eye_following_blendshapes_valid = xr::TRUE;
        if !out.weights.is_null() {
            let n = (out.weight_count as usize).min(w.len());
            unsafe { std::ptr::copy_nonoverlapping(w.as_ptr(), out.weights, n) };
        }
        if !out.confidences.is_null() {
            let n = (out.confidence_count as usize).min(xr::FACE_CONFIDENCE2_COUNT_FB);
            for i in 0..n {
                unsafe { *out.confidences.add(i) = 1.0 };
            }
        }
    } else {
        out.is_valid = xr::FALSE;
        out.is_eye_following_blendshapes_valid = xr::FALSE;
    }
    xr::Result::SUCCESS
}

// --- Facial tracking (`XR_HTC_facial_tracking`) ---

unsafe extern "system" fn xr_create_facial_tracker_htc(
    session: xr::Session,
    info: *const xr::FacialTrackerCreateInfoHTC,
    facial_tracker: *mut xr::FacialTrackerHTC,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || facial_tracker.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let ty = unsafe { (*info).facial_tracking_type };
    if ty != xr::FACIAL_TRACKING_TYPE_EYE_DEFAULT_HTC
        && ty != xr::FACIAL_TRACKING_TYPE_LIP_DEFAULT_HTC
    {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let result = with_runtime(|runtime| {
        if !runtime.has_ext("XR_HTC_facial_tracking") {
            return Err(xr::Result::ERROR_FUNCTION_UNSUPPORTED);
        }
        if runtime.session.is_none() {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        }
        let id = runtime.alloc_id();
        runtime
            .session
            .as_mut()
            .unwrap()
            .facial_trackers
            .insert(id, ty);
        Ok(id)
    })
    .and_then(|r| r);
    match result {
        Ok(id) => {
            unsafe { *facial_tracker = xr::FacialTrackerHTC::from_raw(id) };
            xr::Result::SUCCESS
        }
        Err(err) => err,
    }
}

unsafe extern "system" fn xr_destroy_facial_tracker_htc(
    facial_tracker: xr::FacialTrackerHTC,
) -> xr::Result {
    with_runtime(|runtime| {
        if runtime
            .session
            .as_mut()
            .and_then(|s| s.facial_trackers.remove(&facial_tracker.into_raw()))
            .is_some()
        {
            xr::Result::SUCCESS
        } else {
            xr::Result::ERROR_HANDLE_INVALID
        }
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_get_facial_expressions_htc(
    facial_tracker: xr::FacialTrackerHTC,
    expressions: *mut xr::FacialExpressionsHTC,
) -> xr::Result {
    if expressions.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let out = unsafe { &mut *expressions };
    let data = with_runtime(|runtime| {
        let Some(&ty) = runtime
            .active_session()?
            .facial_trackers
            .get(&facial_tracker.into_raw())
        else {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        };
        let values: Option<Vec<f32>> = if ty == xr::FACIAL_TRACKING_TYPE_EYE_DEFAULT_HTC {
            runtime.face_expressions.to_htc_eye().map(|a| a.to_vec())
        } else {
            runtime.face_expressions.to_htc_lip().map(|a| a.to_vec())
        };
        Ok((values, runtime.qpc_to_time(qpc_now())))
    })
    .and_then(|r| r);
    let (values, now) = match data {
        Ok(v) => v,
        Err(err) => return err,
    };
    out.ty = xr::StructureType::FACIAL_EXPRESSIONS_HTC;
    out.sample_time = xr::Time::from_nanos(now);
    if let Some(v) = values {
        out.is_active = xr::TRUE;
        if !out.expression_weightings.is_null() {
            let n = (out.expression_count as usize).min(v.len());
            unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), out.expression_weightings, n) };
        }
    } else {
        out.is_active = xr::FALSE;
    }
    xr::Result::SUCCESS
}

// --- Social eye tracking (`XR_FB_eye_tracking_social`) ---

unsafe extern "system" fn xr_create_eye_tracker_fb(
    session: xr::Session,
    info: *const xr::EyeTrackerCreateInfoFB,
    eye_tracker: *mut xr::EyeTrackerFB,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || eye_tracker.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let result = with_runtime(|runtime| {
        if !runtime.has_ext("XR_FB_eye_tracking_social") {
            return Err(xr::Result::ERROR_FUNCTION_UNSUPPORTED);
        }
        if runtime.session.is_none() {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        }
        let id = runtime.alloc_id();
        runtime.session.as_mut().unwrap().eye_trackers.insert(id);
        Ok(id)
    })
    .and_then(|r| r);
    match result {
        Ok(id) => {
            unsafe { *eye_tracker = xr::EyeTrackerFB::from_raw(id) };
            xr::Result::SUCCESS
        }
        Err(err) => err,
    }
}

unsafe extern "system" fn xr_destroy_eye_tracker_fb(eye_tracker: xr::EyeTrackerFB) -> xr::Result {
    with_runtime(|runtime| {
        if runtime
            .session
            .as_mut()
            .is_some_and(|s| s.eye_trackers.remove(&eye_tracker.into_raw()))
        {
            xr::Result::SUCCESS
        } else {
            xr::Result::ERROR_HANDLE_INVALID
        }
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_get_eye_gazes_fb(
    eye_tracker: xr::EyeTrackerFB,
    gaze_info: *const xr::EyeGazesInfoFB,
    eye_gazes: *mut xr::EyeGazesFB,
) -> xr::Result {
    if gaze_info.is_null() || eye_gazes.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*gaze_info };
    let out = unsafe { &mut *eye_gazes };
    let data = with_runtime(|runtime| {
        if !runtime
            .active_session()?
            .eye_trackers
            .contains(&eye_tracker.into_raw())
        {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        }
        let base = runtime.space_in_stage(info.base_space.into_raw(), info.time)?;
        let head = glam_pose(runtime.tracking_at(info.time).head);
        Ok((
            base,
            head,
            runtime.eyes_social,
            runtime.qpc_to_time(qpc_now()),
        ))
    })
    .and_then(|r| r);
    let (base, head, eyes, now) = match data {
        Ok(v) => v,
        Err(err) => return err,
    };
    out.ty = xr::StructureType::EYE_GAZES_FB;
    out.time = xr::Time::from_nanos(now);
    let base_inv = base.map(|(p, _, _, _, _)| p.inverse());
    for i in 0..xr::EYE_POSITION_COUNT_FB {
        if let Some(inv) = base_inv
            && eyes[i].valid
        {
            let rel = inv * (head * glam_pose(eyes[i]));
            out.gaze[i] = xr::EyeGazeFB {
                is_valid: xr::TRUE,
                gaze_pose: pose_from_msg(msg_from_glam(rel)),
                gaze_confidence: 1.0,
            };
        } else {
            out.gaze[i] = xr::EyeGazeFB {
                is_valid: xr::FALSE,
                gaze_pose: pose_from_msg(PoseMsg::IDENTITY),
                gaze_confidence: 0.0,
            };
        }
    }
    xr::Result::SUCCESS
}

// --- Body tracking (`XR_FB_body_tracking` / `XR_META_body_tracking_full_body`) ---

unsafe extern "system" fn xr_create_body_tracker_fb(
    session: xr::Session,
    info: *const xr::BodyTrackerCreateInfoFB,
    body_tracker: *mut xr::BodyTrackerFB,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() || body_tracker.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let joint_set = unsafe { (*info).body_joint_set };
    let result = with_runtime(|runtime| {
        if !runtime.has_ext("XR_FB_body_tracking")
            && !runtime.has_ext("XR_META_body_tracking_full_body")
        {
            return Err(xr::Result::ERROR_FUNCTION_UNSUPPORTED);
        }
        if runtime.session.is_none() {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        }
        let id = runtime.alloc_id();
        runtime
            .session
            .as_mut()
            .unwrap()
            .body_trackers
            .insert(id, joint_set);
        Ok(id)
    })
    .and_then(|r| r);
    match result {
        Ok(id) => {
            unsafe { *body_tracker = xr::BodyTrackerFB::from_raw(id) };
            xr::Result::SUCCESS
        }
        Err(err) => err,
    }
}

unsafe extern "system" fn xr_destroy_body_tracker_fb(
    body_tracker: xr::BodyTrackerFB,
) -> xr::Result {
    with_runtime(|runtime| {
        if runtime
            .session
            .as_mut()
            .and_then(|s| s.body_trackers.remove(&body_tracker.into_raw()))
            .is_some()
        {
            xr::Result::SUCCESS
        } else {
            xr::Result::ERROR_HANDLE_INVALID
        }
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_locate_body_joints_fb(
    body_tracker: xr::BodyTrackerFB,
    locate_info: *const xr::BodyJointsLocateInfoFB,
    locations: *mut xr::BodyJointLocationsFB,
) -> xr::Result {
    if locate_info.is_null() || locations.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*locate_info };
    let out = unsafe { &mut *locations };
    let data = with_runtime(|runtime| {
        if !runtime
            .active_session()?
            .body_trackers
            .contains_key(&body_tracker.into_raw())
        {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        }
        let base = runtime.space_in_stage(info.base_space.into_raw(), info.time)?;
        Ok((
            base,
            runtime.body_skeleton.clone(),
            runtime.qpc_to_time(qpc_now()),
        ))
    })
    .and_then(|r| r);
    let (base, skel, now) = match data {
        Ok(v) => v,
        Err(err) => return err,
    };
    out.ty = xr::StructureType::BODY_JOINT_LOCATIONS_FB;
    out.time = xr::Time::from_nanos(now);
    out.skeleton_changed_count = 1;
    let tracked = xr::SpaceLocationFlags::ORIENTATION_VALID
        | xr::SpaceLocationFlags::POSITION_VALID
        | xr::SpaceLocationFlags::ORIENTATION_TRACKED
        | xr::SpaceLocationFlags::POSITION_TRACKED;
    match (base, skel) {
        (Some((base_pose, _, _, _, _)), Some(body)) => {
            let base_inv = base_pose.inverse();
            out.is_active = xr::TRUE;
            out.confidence = body.confidence;
            if !out.joint_locations.is_null() {
                let n = out.joint_count as usize;
                for i in 0..n {
                    let slot = unsafe { &mut *out.joint_locations.add(i) };
                    if let Some(j) = body.joints.get(i).filter(|j| j.valid) {
                        slot.location_flags = tracked;
                        slot.pose = pose_from_msg(msg_from_glam(base_inv * glam_pose(*j)));
                    } else {
                        slot.location_flags = xr::SpaceLocationFlags::EMPTY;
                        slot.pose = pose_from_msg(PoseMsg::IDENTITY);
                    }
                }
            }
        }
        _ => {
            out.is_active = xr::FALSE;
            out.confidence = 0.0;
            if !out.joint_locations.is_null() {
                for i in 0..out.joint_count as usize {
                    let slot = unsafe { &mut *out.joint_locations.add(i) };
                    slot.location_flags = xr::SpaceLocationFlags::EMPTY;
                    slot.pose = pose_from_msg(PoseMsg::IDENTITY);
                }
            }
        }
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_body_skeleton_fb(
    body_tracker: xr::BodyTrackerFB,
    skeleton: *mut xr::BodySkeletonFB,
) -> xr::Result {
    if skeleton.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let out = unsafe { &mut *skeleton };
    let joint_set = match with_runtime(|runtime| {
        runtime
            .active_session()?
            .body_trackers
            .get(&body_tracker.into_raw())
            .copied()
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)
    })
    .and_then(|r| r)
    {
        Ok(js) => js,
        Err(err) => return err,
    };
    let expected = if joint_set == xr::BODY_JOINT_SET_FULL_BODY_META {
        xr::FULL_BODY_JOINT_COUNT_META
    } else {
        xr::BODY_JOINT_COUNT_FB
    };
    out.ty = xr::StructureType::BODY_SKELETON_FB;
    if !out.joints.is_null() {
        let n = (out.joint_count as usize).min(expected);
        for i in 0..n {
            unsafe {
                *out.joints.add(i) = xr::BodySkeletonJointFB {
                    joint: i as i32,
                    parent_joint: if i == 0 { -1 } else { (i - 1) as i32 },
                    pose: pose_from_msg(PoseMsg::IDENTITY),
                };
            }
        }
    }
    xr::Result::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swapchain_acquire_rotates_round_robin_across_all_three_images() {
        let mut next_index = 0;
        let mut acquired = VecDeque::new();
        let mut last_released = None;
        let mut seen = Vec::new();
        for _ in 0..6 {
            let idx = pick_swapchain_image(3, &mut next_index, &acquired, last_released).unwrap();
            acquired.push_back(idx);
            seen.push(idx);
            let released = acquired.pop_front().unwrap();
            last_released = Some(released);
        }
        assert_eq!(seen, vec![0, 1, 2, 0, 1, 2]);
    }

    #[test]
    fn frame_deadline_phase_locks_to_headset_vsync() {
        let now = Instant::now();
        let period = Duration::from_nanos(11_111_111); // 90 Hz

        // Normal wakeup just after VSync: ~10.8 ms until next VSync -> schedule at now + 10.8 ms.
        let d = next_frame_deadline(now, period, 10_800_000, None);
        assert_eq!(d.duration_since(now), Duration::from_nanos(10_800_000));

        // Slightly early wakeup (0.3 ms before VSync): skip tiny remainder and target next VSync.
        let d = next_frame_deadline(now, period, 300_000, None);
        assert_eq!(
            d.duration_since(now),
            Duration::from_nanos(300_000) + period
        );

        // Offset < period / 2 (e.g. 3.0 ms after a stall): skip to nearest tick to now + period
        // rather than firing two frames < 3.7 ms apart.
        let d = next_frame_deadline(now, period, 3_000_000, None);
        assert_eq!(
            d.duration_since(now),
            Duration::from_nanos(3_000_000) + period
        );

        // Offset > period normalizes modulo period before choosing the nearest tick.
        let d = next_frame_deadline(now, period, 11_111_111 + 8_000_000, None);
        assert_eq!(d.duration_since(now), Duration::from_nanos(8_000_000));

        // No headset VSync info: advance steadily by period from previous deadline.
        let prev = now - Duration::from_millis(1);
        let d = next_frame_deadline(now, period, 0, Some(prev));
        assert_eq!(d, prev + period);
    }

    #[test]
    fn relative_pose_and_velocity_handles_stage_in_view_and_action_in_action() {
        let head = balvr_common::Pose {
            orientation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
            position: Vec3::new(1.0, 1.6, -2.0),
        };
        let (stage_in_view, rel_lin, rel_ang) = relative_pose_and_velocity(
            balvr_common::Pose::IDENTITY,
            Vec3::ZERO,
            Vec3::ZERO,
            head,
            Vec3::new(0.0, 0.0, -1.0),
            Vec3::ZERO,
        );
        let expected = head.inverse();
        assert!((stage_in_view.position - expected.position).length() < 1e-5);
        assert!(stage_in_view.orientation.dot(expected.orientation).abs() > 0.9999);
        let expected_lin = head.orientation.inverse() * Vec3::new(0.0, 0.0, 1.0);
        assert!((rel_lin - expected_lin).length() < 1e-5);
        assert!(rel_ang.length() < 1e-5);

        let left = balvr_common::Pose {
            orientation: Quat::IDENTITY,
            position: Vec3::new(-0.3, 1.0, -0.5),
        };
        let right = balvr_common::Pose {
            orientation: Quat::IDENTITY,
            position: Vec3::new(0.3, 1.0, -0.5),
        };
        let (right_in_left, _, _) =
            relative_pose_and_velocity(right, Vec3::ZERO, Vec3::ZERO, left, Vec3::ZERO, Vec3::ZERO);
        assert!((right_in_left.position - Vec3::new(0.6, 0.0, 0.0)).length() < 1e-5);
    }

    #[test]
    fn yaw_only_orientation_strips_pitch_and_roll() {
        let q =
            Quat::from_rotation_y(0.7) * Quat::from_rotation_x(0.4) * Quat::from_rotation_z(-0.3);
        let yaw_only = yaw_only_orientation(q);
        // Up vector must stay strictly vertical (+Y).
        let up = yaw_only * Vec3::Y;
        assert!((up - Vec3::Y).length() < 1e-5);
        // Horizontal forward direction must match the original forward's XZ projection.
        let orig_fwd = q * Vec3::NEG_Z;
        let orig_flat = Vec3::new(orig_fwd.x, 0.0, orig_fwd.z).normalize();
        let new_fwd = yaw_only * Vec3::NEG_Z;
        assert!((new_fwd - orig_flat).length() < 1e-4);
    }

    #[test]
    fn scalar_candidate_hashes_cover_click_value_and_select_aliases() {
        let hash = balvr_common::hash_string;
        let trigger_click = scalar_candidate_hashes("/user/hand/left/input/trigger/click");
        assert!(trigger_click.contains(&hash("/user/hand/left/input/trigger/click")));
        assert!(trigger_click.contains(&hash("/user/hand/left/input/trigger/value")));

        let squeeze_click = scalar_candidate_hashes("/user/hand/right/input/squeeze/click");
        assert!(squeeze_click.contains(&hash("/user/hand/right/input/squeeze/value")));

        let select_click = scalar_candidate_hashes("/user/hand/left/input/select/click");
        assert!(select_click.contains(&hash("/user/hand/left/input/trigger/value")));
    }

    #[test]
    fn profile_priority_ranks_touch_pico_and_simple_profiles() {
        assert!(
            profile_priority("/interaction_profiles/oculus/touch_controller")
                > profile_priority("/interaction_profiles/bytedance/pico4_controller")
        );
        assert!(
            profile_priority("/interaction_profiles/bytedance/pico4_controller")
                > profile_priority("/interaction_profiles/khr/simple_controller")
        );
    }

    #[test]
    fn fallback_aim_pose_applies_offset_and_lever_arm_velocity() {
        let (aim, lin, ang) =
            fallback_aim_pose_and_vel(PoseMsg::IDENTITY, Vec3::ZERO, Vec3::new(0.0, 10.0, 0.0));
        assert!(aim.valid);
        assert!((aim.pz - (-0.055)).abs() < 1e-5);
        // (0, 10, 0) x (0, 0, -0.055) = (-0.55, 0, 0)
        assert!(lin.abs_diff_eq(Vec3::new(-0.55, 0.0, 0.0), 1e-4));
        assert_eq!(ang, Vec3::new(0.0, 10.0, 0.0));
    }

    #[test]
    fn extrapolate_action_pose_shifts_to_requested_time_and_guards_outliers() {
        let base = balvr_common::Pose {
            orientation: Quat::IDENTITY,
            position: Vec3::new(0.0, 1.0, 0.0),
        };
        let lin = Vec3::new(2.0, 0.0, 0.0);
        let ang = Vec3::new(0.0, 10.0, 0.0);
        let target = 1_000_000_000i64;

        // Exact match: unchanged.
        let same = extrapolate_action_pose(base, lin, ang, target, target);
        assert!(same.position.abs_diff_eq(base.position, 1e-6));

        // +10 ms forward: +0.02 m X, +0.1 rad Y.
        let forward = extrapolate_action_pose(base, lin, ang, target, target + 10_000_000);
        assert!(
            forward
                .position
                .abs_diff_eq(Vec3::new(0.02, 1.0, 0.0), 1e-5)
        );
        let (axis, angle) = forward.orientation.to_axis_angle();
        assert!(axis.abs_diff_eq(Vec3::Y, 1e-4));
        assert!((angle - 0.1).abs() < 1e-4);

        // -5 ms backward: -0.01 m X.
        let back = extrapolate_action_pose(base, lin, ang, target, target - 5_000_000);
        assert!(back.position.abs_diff_eq(Vec3::new(-0.01, 1.0, 0.0), 1e-5));

        // +100 ms gets clamped to +50 ms (+0.10 m X).
        let clamped = extrapolate_action_pose(base, lin, ang, target, target + 100_000_000);
        assert!(
            clamped
                .position
                .abs_diff_eq(Vec3::new(0.10, 1.0, 0.0), 1e-5)
        );

        // Out-of-window synthetic timestamp (e.g., 1 ns) returns base unchanged.
        let outlier = extrapolate_action_pose(base, lin, ang, target, 1);
        assert!(outlier.position.abs_diff_eq(base.position, 1e-6));
    }

    #[test]
    fn xr_result_and_structure_type_strings_match_khronos_names() {
        assert_eq!(xr::Result::SUCCESS.to_xr_string(), Some("XR_SUCCESS"));
        assert_eq!(
            xr::Result::FRAME_DISCARDED.to_xr_string(),
            Some("XR_FRAME_DISCARDED")
        );
        assert_eq!(
            xr::Result::ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING.to_xr_string(),
            Some("XR_ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING")
        );
        assert_eq!(
            xr::Result::ERROR_EXTENSION_DEPENDENCY_NOT_ENABLED.to_xr_string(),
            Some("XR_ERROR_EXTENSION_DEPENDENCY_NOT_ENABLED")
        );
        assert_eq!(
            xr::StructureType::SPACES_LOCATE_INFO.to_xr_string(),
            Some("XR_TYPE_SPACES_LOCATE_INFO")
        );
        assert_eq!(
            xr::StructureType::COMPOSITION_LAYER_CYLINDER_KHR.to_xr_string(),
            Some("XR_TYPE_COMPOSITION_LAYER_CYLINDER_KHR")
        );
        assert_eq!(
            xr::StructureType::FACE_EXPRESSION_WEIGHTS2_FB.to_xr_string(),
            Some("XR_TYPE_FACE_EXPRESSION_WEIGHTS2_FB")
        );
    }

    #[test]
    fn all_openxr_1_1_and_extension_entry_points_resolve() {
        let required = [
            "xrLocateSpaces",
            "xrLocateSpacesKHR",
            "xrGetVulkanInstanceExtensionsKHR",
            "xrGetVulkanDeviceExtensionsKHR",
            "xrGetVulkanGraphicsDeviceKHR",
            "xrGetVulkanGraphicsRequirementsKHR",
            "xrCreateVulkanInstanceKHR",
            "xrGetVulkanGraphicsDevice2KHR",
            "xrCreateVulkanDeviceKHR",
            "xrGetVulkanGraphicsRequirements2KHR",
            "xrGetOpenGLGraphicsRequirementsKHR",
            "xrEnumerateColorSpacesFB",
            "xrSetColorSpaceFB",
            "xrSetDebugUtilsObjectNameEXT",
            "xrCreateDebugUtilsMessengerEXT",
            "xrDestroyDebugUtilsMessengerEXT",
            "xrSubmitDebugUtilsMessageEXT",
            "xrSessionBeginDebugUtilsLabelRegionEXT",
            "xrSessionEndDebugUtilsLabelRegionEXT",
            "xrSessionInsertDebugUtilsLabelEXT",
            "xrResumeSimultaneousHandsAndControllersTrackingMETA",
            "xrPauseSimultaneousHandsAndControllersTrackingMETA",
            "xrEnumerateViveTrackerPathsHTCX",
            "xrCreateFaceTracker2FB",
            "xrDestroyFaceTracker2FB",
            "xrGetFaceExpressionWeights2FB",
            "xrCreateFacialTrackerHTC",
            "xrDestroyFacialTrackerHTC",
            "xrGetFacialExpressionsHTC",
            "xrCreateEyeTrackerFB",
            "xrDestroyEyeTrackerFB",
            "xrGetEyeGazesFB",
            "xrCreateBodyTrackerFB",
            "xrDestroyBodyTrackerFB",
            "xrLocateBodyJointsFB",
            "xrGetBodySkeletonFB",
        ];
        for name in required {
            assert!(lookup(name).is_some(), "missing entry point {name}");
        }
    }

    #[test]
    fn dpad_binding_and_analog_threshold_hysteresis_work() {
        use crate::input_ext::DpadDirection;

        assert_eq!(
            parse_dpad_binding_path("/user/hand/left/input/thumbstick/dpad_up"),
            Some(("/user/hand/left/input/thumbstick", DpadDirection::Up))
        );
        assert!(eval_dpad_direction(
            DpadDirection::Up,
            0.0,
            0.9,
            None,
            false,
            None
        ));
        assert!(!eval_dpad_direction(
            DpadDirection::Down,
            0.0,
            0.9,
            None,
            false,
            None
        ));
        assert!(eval_dpad_direction(
            DpadDirection::Center,
            0.1,
            0.1,
            None,
            false,
            None
        ));

        let th = AnalogThresholdConfig {
            profile: 1,
            action: 2,
            binding_path_id: 3,
            on_threshold: 0.7,
            off_threshold: 0.3,
        };
        assert!(!eval_analog_threshold(0.6, false, Some(&th)));
        assert!(eval_analog_threshold(0.75, false, Some(&th)));
        assert!(eval_analog_threshold(0.4, true, Some(&th)));
        assert!(!eval_analog_threshold(0.2, true, Some(&th)));
    }

    #[test]
    fn localized_input_source_name_respects_component_bits() {
        let full = format_localized_source_name(
            "/user/hand/left/input/trigger/value",
            Some("/interaction_profiles/meta/touch_controller_plus"),
            xr::INPUT_SOURCE_LOCALIZED_NAME_USER_PATH_BIT
                | xr::INPUT_SOURCE_LOCALIZED_NAME_INTERACTION_PROFILE_BIT
                | xr::INPUT_SOURCE_LOCALIZED_NAME_COMPONENT_BIT,
        );
        assert_eq!(full, "Left Hand Meta Touch Plus Controller Trigger");

        let comp_only = format_localized_source_name(
            "/user/hand/right/input/palm_ext/pose",
            Some("/interaction_profiles/oculus/touch_controller"),
            xr::INPUT_SOURCE_LOCALIZED_NAME_COMPONENT_BIT,
        );
        assert_eq!(comp_only, "Palm Pose");
    }

    #[test]
    fn hand_interaction_and_velocities_derive_from_26_joint_skeleton() {
        let mut skel = [PoseMsg::IDENTITY; 26];
        skel[0].py = 1.0;
        skel[0].pz = -0.4;
        skel[5].py = 1.0;
        skel[5].pz = -0.45;
        skel[10].py = 1.0;
        skel[10].pz = -0.46; // 1 cm from thumb tip -> full pinch
        let head = balvr_common::Pose {
            position: Vec3::new(0.0, 1.6, 0.0),
            orientation: Quat::IDENTITY,
        };
        let hi = compute_hand_interaction(&skel, head, true).unwrap();
        assert!(hi.aim_valid);
        assert!(hi.pinch_index > 0.95);

        let mut next = skel;
        next[0].px = 0.02;
        let vels = compute_hand_joint_velocities(&skel, &next, 0.01);
        assert!(vels[0].2);
        assert!((vels[0].0.x - 2.0).abs() < 1e-4);
        assert!(HAND_JOINT_RADII_M[0] > HAND_JOINT_RADII_M[10]);
    }

    #[test]
    fn face_expression_cross_mapping_works() {
        let mut ak = vec![0.0f32; 52];
        ak[0] = 0.8; // eyeBlinkLeft -> FB EYES_CLOSED_L (12)
        ak[17] = 0.6; // jawOpen -> FB JAW_DROP (24)
        let msg = FaceExpressionsMsg {
            arkit52: Some(ak),
            ..Default::default()
        };
        let fb70 = msg.to_fb70().unwrap();
        assert!((fb70[12] - 0.8).abs() < 1e-5);
        assert!((fb70[24] - 0.6).abs() < 1e-5);
        let htc_eye = msg.to_htc_eye().unwrap();
        assert!((htc_eye[0] - 0.8).abs() < 1e-5);
        let htc_lip = msg.to_htc_lip().unwrap();
        assert!((htc_lip[3] - 0.6).abs() < 1e-5);
    }

    #[test]
    fn vive_tracker_role_mapping_and_debug_utils_work() {
        assert_eq!(
            vive_tracker_role_path(balvr_common::hash_string("/user/waist")),
            "/user/vive_tracker_htcx/role/waist"
        );
        assert_eq!(
            vive_tracker_role_path(balvr_common::hash_string("/user/foot/left")),
            "/user/vive_tracker_htcx/role/left_foot"
        );
        let mut dbg = DebugUtilsState::default();
        dbg.set_object_name(1, 42, Some("MainSession".to_owned()));
        assert_eq!(
            dbg.object_names.get(&(1, 42)).map(String::as_str),
            Some("MainSession")
        );
        dbg.push_label("RenderPass".to_owned());
        assert_eq!(dbg.session_labels, vec!["RenderPass"]);
        dbg.pop_label();
        assert!(dbg.session_labels.is_empty());
    }
}
