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
    ipc::CompositorLink,
    protocol::{
        EyeViews, HapticsMsg, PoseMsg, ProjectionLayerMsg, QuadLayerMsg, SharedImageHandle, Submit,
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

struct ActionRec {
    action_set: u64,
    #[allow(dead_code)]
    action_type: i32,
    #[allow(dead_code)]
    subaction_paths: Vec<u64>,
}

struct HandTrackerRec {
    /// 1 = left (`XR_HAND_LEFT_EXT`), 2 = right (`XR_HAND_RIGHT_EXT`).
    hand: i32,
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
}

impl SessionDevice {
    fn share(&self) -> Self {
        match self {
            Self::D3D11(dev) => Self::D3D11(dev.share()),
            Self::D3D12(dev) => Self::D3D12(dev.share()),
        }
    }

    fn adapter_luid(&self) -> Option<u64> {
        match self {
            Self::D3D11(dev) => dev.adapter_luid(),
            Self::D3D12(dev) => Some(dev.adapter_luid()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_images(
        &self,
        width: u32,
        height: u32,
        format: i64,
        sample_count: u32,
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
                    array_size,
                    mip_count,
                    usage,
                    static_image,
                )
                .map(|v| v.into_iter().map(SwapchainImage::D3D12).collect()),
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
}

impl SwapchainImage {
    fn width(&self) -> u32 {
        match self {
            Self::D3D11(img) => img.width,
            Self::D3D12(img) => img.width,
        }
    }

    fn height(&self) -> u32 {
        match self {
            Self::D3D11(img) => img.height,
            Self::D3D12(img) => img.height,
        }
    }

    fn is_d3d12(&self) -> bool {
        matches!(self, Self::D3D12(_))
    }

    fn texture_ptr(&self) -> *mut c_void {
        match self {
            Self::D3D11(img) => img.texture_ptr(),
            Self::D3D12(img) => img.texture_ptr(),
        }
    }

    fn shared_handle(&self) -> Option<u64> {
        match self {
            Self::D3D11(img) => img.shared_handle(),
            Self::D3D12(img) => img.shared_handle(),
        }
    }

    fn shared_entry(&self) -> Option<SharedImageHandle> {
        Some(SharedImageHandle {
            texture: self.shared_handle()?,
            fence: match self {
                Self::D3D11(_) => 0,
                Self::D3D12(img) => img.fence_handle().unwrap_or(0),
            },
        })
    }

    fn waiter(&self) -> ImageWaiter {
        match self {
            Self::D3D11(img) => ImageWaiter::D3D11(img.waiter()),
            Self::D3D12(img) => ImageWaiter::D3D12(img.waiter()),
        }
    }

    fn on_wait_ready(&mut self) -> windows::core::Result<()> {
        match self {
            Self::D3D11(_) => Ok(()),
            Self::D3D12(img) => img.on_wait_ready(),
        }
    }

    fn release(&mut self) -> windows::core::Result<()> {
        match self {
            Self::D3D11(img) => img.release(),
            Self::D3D12(img) => img.release(),
        }
    }

    fn prepare_submit(&mut self, is_static: bool) -> (u64, u64) {
        match self {
            Self::D3D11(_) => (0, 0),
            Self::D3D12(img) => img.prepare_submit(is_static),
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
enum RuntimeEvent {
    SessionState(xr::SessionState),
    ProfileChanged,
}

enum ActionSetState {
    Detached,
    Attached {
        attached: HashSet<u64>,
        active: Vec<(u64, u64)>,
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

enum SessionPhase {
    Idle,
    Running { frame_deadline: Option<Instant> },
    Stopping { frame_deadline: Option<Instant> },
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
            Self::Running { frame_deadline } | Self::Stopping { frame_deadline } => frame_deadline,
        }
    }

    fn set_frame_deadline(&mut self, deadline: Option<Instant>) {
        match self {
            Self::Idle => {}
            Self::Running { frame_deadline } | Self::Stopping { frame_deadline } => {
                *frame_deadline = deadline;
            }
        }
    }
}

struct SessionRec {
    device: SessionDevice,
    phase: SessionPhase,
    frame_period: Duration,
    wait_timer: Arc<WaitTimer>,
}

const TRACKING_HISTORY_CAPACITY: usize = 32;

struct Runtime {
    /// Pipe to the compositor. Clone the `Arc` and drop the runtime lock before any call that
    /// waits, so the render thread can still release swapchain images.
    link: Arc<Mutex<CompositorLink>>,
    session: Option<SessionRec>,
    spaces: HashMap<u64, SpaceRec>,
    swapchains: HashMap<u64, SwapchainRec>,
    hand_trackers: HashMap<u64, HandTrackerRec>,
    action_sets: HashSet<u64>,
    actions: HashMap<u64, ActionRec>,
    action_set_state: ActionSetState,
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
    tracking: VecDeque<(i64, EyeViews)>,
    /// Eye-level yaw-only origin captured on the first non-identity head pose for `LOCAL` space.
    local_origin: Option<balvr_common::Pose>,
    bindings: Vec<Binding>,
    cached_left_profile: Option<u64>,
    cached_right_profile: Option<u64>,
    left_pose: PoseMsg,
    left_linear_vel: [f32; 3],
    left_angular_vel: [f32; 3],
    right_pose: PoseMsg,
    right_linear_vel: [f32; 3],
    right_angular_vel: [f32; 3],
    left_aim_pose: PoseMsg,
    left_aim_linear_vel: [f32; 3],
    left_aim_angular_vel: [f32; 3],
    right_aim_pose: PoseMsg,
    right_aim_linear_vel: [f32; 3],
    right_aim_angular_vel: [f32; 3],
    /// OpenXR runtime time (nanoseconds) that the latest controller poses are already predicted to.
    controllers_target_time: i64,
    left_skeleton: Option<[PoseMsg; 26]>,
    right_skeleton: Option<[PoseMsg; 26]>,
    /// The game enabled XR_KHR_D3D12_enable.
    d3d12_extension: bool,
    /// The game enabled XR_EXT_eye_gaze_interaction.
    eye_gaze_extension: bool,
    /// The game enabled XR_EXT_hand_tracking.
    hand_tracking_extension: bool,
    /// The compositor may give games the eye gaze.
    eye_gaze_supported: bool,
    /// In the head's tracking space, -Z along the gaze. Not valid while the eyes are closed or
    /// untracked.
    gaze: PoseMsg,
    /// Runtime time the current gaze arrived. The pipe carries no sample time; the head pose that
    /// comes with the gaze is treated as sampled now in the same way.
    gaze_time: i64,
    buttons: HashMap<u64, f32>,
    last_input: HashMap<(u64, u64), (f32, f32, i64)>,
    synced_inputs: HashMap<(u64, u64), SyncedInput>,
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
    ("XR_KHR_D3D11_enable", 9),
    (D3D12_EXTENSION, 9),
    ("XR_KHR_win32_convert_performance_counter_time", 1),
    ("XR_KHR_composition_layer_depth", 6),
    ("XR_KHR_visibility_mask", 2),
    ("XR_EXT_local_floor", 1),
    (EYE_GAZE_EXTENSION, 2),
    (HAND_TRACKING_EXTENSION, 4),
    ("XR_FB_display_refresh_rate", 1),
    ("XR_BD_controller_interaction", 2),
];

const D3D12_EXTENSION: &str = "XR_KHR_D3D12_enable";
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
    let mut d3d12_extension = false;
    let mut eye_gaze_extension = false;
    let mut hand_tracking_extension = false;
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
            d3d12_extension |= name == D3D12_EXTENSION;
            eye_gaze_extension |= name == EYE_GAZE_EXTENSION;
            hand_tracking_extension |= name == HAND_TRACKING_EXTENSION;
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
        spaces: HashMap::new(),
        swapchains: HashMap::new(),
        hand_trackers: HashMap::new(),
        action_sets: HashSet::new(),
        actions: HashMap::new(),
        action_set_state: ActionSetState::Detached,
        paths: HashMap::new(),
        path_by_string: HashMap::new(),
        next_id: 10,
        events: VecDeque::new(),
        qpc_origin: qpc_now(),
        qpc_freq: qpc_freq(),
        tracking: VecDeque::with_capacity(TRACKING_HISTORY_CAPACITY),
        local_origin: None,
        bindings: Vec::new(),
        cached_left_profile: None,
        cached_right_profile: None,
        left_pose: PoseMsg::INVALID,
        left_linear_vel: [0.0; 3],
        left_angular_vel: [0.0; 3],
        right_pose: PoseMsg::INVALID,
        right_linear_vel: [0.0; 3],
        right_angular_vel: [0.0; 3],
        left_aim_pose: PoseMsg::INVALID,
        left_aim_linear_vel: [0.0; 3],
        left_aim_angular_vel: [0.0; 3],
        right_aim_pose: PoseMsg::INVALID,
        right_aim_linear_vel: [0.0; 3],
        right_aim_angular_vel: [0.0; 3],
        controllers_target_time: 0,
        left_skeleton: None,
        right_skeleton: None,
        d3d12_extension,
        eye_gaze_extension,
        hand_tracking_extension,
        eye_gaze_supported: link_eye_gaze,
        gaze: PoseMsg::INVALID,
        gaze_time: 0,
        buttons: HashMap::new(),
        last_input: HashMap::new(),
        synced_inputs: HashMap::new(),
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
    let text = format!("{result:?}");
    // XR_MAX_RESULT_STRING_SIZE is 64
    let mut small = [0 as c_char; 64];
    write_array(&mut small, &text);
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
    let text = format!("{ty:?}");
    let mut small = [0 as c_char; 64];
    write_array(&mut small, &text);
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
    let (supports_gaze, supports_hand_tracking) =
        with_runtime(|runtime| (runtime.gaze_available(), runtime.hand_tracking_extension))
            .unwrap_or((false, false));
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
    unsafe { *count = 1 };
    if capacity == 0 || modes.is_null() {
        return xr::Result::SUCCESS;
    }
    unsafe { *modes = xr::EnvironmentBlendMode::OPAQUE };
    xr::Result::SUCCESS
}

enum GraphicsBinding {
    D3D11(*mut c_void),
    D3D12(*mut c_void, *mut c_void),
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
    let Some(binding) = find_graphics_binding(info.next) else {
        return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
    };
    let is_d3d12 = matches!(binding, GraphicsBinding::D3D12(_, _));
    let device = match binding {
        GraphicsBinding::D3D11(dev) => GpuDevice::from_raw(dev).map(SessionDevice::D3D11),
        GraphicsBinding::D3D12(dev, queue) => {
            D3D12Device::from_raw(dev, queue).map(SessionDevice::D3D12)
        }
    };
    let Some(device) = device else {
        return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
    };
    let device_luid = device.adapter_luid();
    let result = with_runtime(|runtime| {
        if runtime.session.is_some() {
            return xr::Result::ERROR_LIMIT_REACHED;
        }
        if is_d3d12 && !runtime.d3d12_extension {
            return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
        }
        if runtime.adapter_luid != 0
            && let Some(luid) = device_luid
            && luid != runtime.adapter_luid
        {
            eprintln!(
                "BALVR OpenXR: {} device adapter LUID {luid:#x} does not match compositor LUID {:#x}",
                if is_d3d12 { "D3D12" } else { "D3D11" },
                runtime.adapter_luid
            );
            return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
        }
        runtime.session = Some(SessionRec {
            device,
            phase: SessionPhase::Idle,
            frame_period: Duration::from_nanos(
                (1_000_000_000.0 / runtime.refresh_hz.max(1.0)) as u64,
            ),
            wait_timer: Arc::new(WaitTimer::new()),
        });
        runtime
            .events
            .push_back(RuntimeEvent::SessionState(xr::SessionState::IDLE));
        runtime
            .events
            .push_back(RuntimeEvent::SessionState(xr::SessionState::READY));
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
        runtime.session.take()?;
        runtime.events.clear();
        runtime.tracking.clear();
        runtime.local_origin = None;
        runtime.action_set_state = ActionSetState::Detached;
        runtime.last_input.clear();
        runtime.synced_inputs.clear();
        runtime.hand_trackers.clear();
        Some((
            Arc::clone(&runtime.link),
            std::mem::take(&mut runtime.swapchains),
        ))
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
    if path.contains("oculus/touch") {
        100
    } else if path.contains("bytedance/pico4") || path.contains("bytedance/pico_neo3") {
        90
    } else if path.contains("valve/index") {
        80
    } else if path.contains("htc/vive") {
        70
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
    fn tracking_at(&self, display_time: xr::Time) -> EyeViews {
        self.tracking
            .iter()
            .rev()
            .find(|(time, _)| *time == display_time.as_nanos())
            .or_else(|| self.tracking.back())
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

    fn apply_controllers(&mut self, msg: crate::protocol::ControllersMsg) {
        let now = self.qpc_to_time(qpc_now());
        self.left_pose = msg.left;
        self.left_linear_vel = msg.left_linear_vel;
        self.left_angular_vel = msg.left_angular_vel;
        self.right_pose = msg.right;
        self.right_linear_vel = msg.right_linear_vel;
        self.right_angular_vel = msg.right_angular_vel;
        self.left_aim_pose = msg.left_aim;
        self.left_aim_linear_vel = msg.left_aim_linear_vel;
        self.left_aim_angular_vel = msg.left_aim_angular_vel;
        self.right_aim_pose = msg.right_aim;
        self.right_aim_linear_vel = msg.right_aim_linear_vel;
        self.right_aim_angular_vel = msg.right_aim_angular_vel;
        let age_ns = i64::try_from(msg.snapshot_age_ns)
            .unwrap_or(0)
            .clamp(0, 100_000_000);
        let latency_ns = i64::try_from(msg.latency_ns)
            .unwrap_or(0)
            .clamp(0, 250_000_000);
        self.controllers_target_time = now.saturating_sub(age_ns).saturating_add(latency_ns);
        self.left_skeleton = msg.left_skeleton;
        self.right_skeleton = msg.right_skeleton;
        if msg.gaze.valid {
            self.gaze_time = now;
        }
        self.gaze = msg.gaze;
        self.buttons.clear();
        self.buttons.extend(msg.buttons);
    }

    fn gaze_available(&self) -> bool {
        self.eye_gaze_extension && self.eye_gaze_supported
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

    fn is_action_set_active(&self, action: u64, subaction: u64) -> bool {
        let Some(rec) = self.actions.get(&action) else {
            return true;
        };
        let ActionSetState::Attached { active, .. } = &self.action_set_state else {
            return false;
        };
        if active.is_empty() {
            return false;
        }
        active.iter().any(|&(set_id, active_sub)| {
            set_id == rec.action_set
                && (active_sub == 0 || subaction == 0 || active_sub == subaction)
        })
    }

    fn scalar(&self, binding: &Binding) -> f32 {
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
        let mut next_synced = std::mem::take(&mut self.synced_inputs);
        next_synced.clear();
        next_synced.reserve(keys.len());
        for &(action, subaction) in &keys {
            let mut active = false;
            let (x, y) = if self.is_action_set_active(action, subaction) {
                let action_type = self
                    .actions
                    .get(&action)
                    .map(|a| a.action_type)
                    .unwrap_or(0);
                // 3 = XR_ACTION_TYPE_VECTOR2F_INPUT
                if action_type == 3 {
                    let mut best = (0.0f32, 0.0f32);
                    let mut best_len2 = -1.0f32;
                    for binding in self.active_bindings(action, subaction) {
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
                    for binding in self.active_bindings(action, subaction) {
                        active = true;
                        let v = self.scalar(binding);
                        if v.abs() > max_val.abs() {
                            max_val = v;
                        }
                    }
                    if active {
                        // 1 = XR_ACTION_TYPE_BOOLEAN_INPUT: quantize before change detection so
                        // sub-threshold analog jitter never flips `changed_since_last_sync`.
                        if action_type == 1 {
                            (if max_val > 0.5 { 1.0 } else { 0.0 }, 0.0)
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
            let prev = self.last_input.get(&(action, subaction)).copied();
            let changed = match prev {
                Some((px, py, _)) => (px - x).abs() > 0.001 || (py - y).abs() > 0.001,
                None => x.abs() > 0.001 || y.abs() > 0.001,
            };
            let last_change_time = if changed {
                self.last_input.insert((action, subaction), (x, y, now));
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
        self.synced_inputs = next_synced;
        self.sync_keys = keys;
    }

    /// None while the action is unbound, inactive, or untracked.
    fn action_pose_and_vel(&self, action: u64, subaction: u64) -> Option<(PoseMsg, Vec3, Vec3)> {
        let binding = self.active_bindings(action, subaction).next()?;
        let path = &binding.path;
        if is_gaze_path(path) {
            return Some((self.gaze, Vec3::ZERO, Vec3::ZERO))
                .filter(|(gaze, _, _)| gaze.valid && self.gaze_available());
        }
        let is_right = path.contains("/right");
        if path.contains("aim") {
            let (aim, aim_lin, aim_ang) = if is_right {
                (
                    self.right_aim_pose,
                    Vec3::from_array(self.right_aim_linear_vel),
                    Vec3::from_array(self.right_aim_angular_vel),
                )
            } else {
                (
                    self.left_aim_pose,
                    Vec3::from_array(self.left_aim_linear_vel),
                    Vec3::from_array(self.left_aim_angular_vel),
                )
            };
            if aim.valid {
                return Some((aim, aim_lin, aim_ang));
            }
        }
        let (pose, lin, ang) = if is_right {
            (
                self.right_pose,
                Vec3::from_array(self.right_linear_vel),
                Vec3::from_array(self.right_angular_vel),
            )
        } else {
            (
                self.left_pose,
                Vec3::from_array(self.left_linear_vel),
                Vec3::from_array(self.left_angular_vel),
            )
        };
        if !pose.valid {
            return None;
        }
        if path.contains("aim") {
            Some(fallback_aim_pose_and_vel(pose, lin, ang))
        } else {
            Some((pose, lin, ang))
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
        let Some(rec) = self.spaces.get(&space_id) else {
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
                let origin = self.local_origin.unwrap_or(balvr_common::Pose::IDENTITY);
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
                let gaze_time = is_gaze.then_some(self.gaze_time);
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
        };
        runtime.tracking.clear();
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
            SessionPhase::Running { frame_deadline } => {
                session.phase = SessionPhase::Stopping { frame_deadline };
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
        if !runtime.tracking.is_empty()
            && !runtime
                .tracking
                .iter()
                .any(|(time, _)| *time == info.display_time.as_nanos())
        {
            crate::ipc::trace_runtime(&format!(
                "[JUMP-DIAG] xrLocateViews missed display_time={} (tracking len={}, newest={})",
                info.display_time.as_nanos(),
                runtime.tracking.len(),
                runtime.tracking.back().map_or(0, |(t, _)| *t),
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
        let id = runtime.alloc_id();
        runtime.spaces.insert(id, SpaceRec { kind, offset });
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
    unsafe {
        *bounds = xr::Extent2Df {
            width: 2.0,
            height: 2.0,
        };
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
        let id = runtime.alloc_id();
        runtime.spaces.insert(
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
        runtime.spaces.remove(&space.into_raw());
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

const SWAPCHAIN_FORMATS: [i64; 10] = [
    29, // DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
    91, // DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
    28, // DXGI_FORMAT_R8G8B8A8_UNORM
    87, // DXGI_FORMAT_B8G8R8A8_UNORM
    10, // DXGI_FORMAT_R16G16B16A16_FLOAT
    24, // DXGI_FORMAT_R10G10B10A2_UNORM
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
    unsafe { *count = SWAPCHAIN_FORMATS.len() as u32 };
    if capacity == 0 || formats.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < SWAPCHAIN_FORMATS.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(SWAPCHAIN_FORMATS.as_ptr(), formats, SWAPCHAIN_FORMATS.len())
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
        runtime.swapchains.insert(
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
        let chain = runtime.swapchains.remove(&swapchain.into_raw())?;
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
    let textures = with_runtime(|runtime| {
        runtime.swapchains.get(&swapchain.into_raw()).map(|chain| {
            let is_d3d12 = chain.images.first().is_some_and(SwapchainImage::is_d3d12);
            let ptrs = chain
                .images
                .iter()
                .map(|image| image.texture_ptr())
                .collect::<Vec<_>>();
            (is_d3d12, ptrs)
        })
    });
    let Ok(Some((is_d3d12, textures))) = textures else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    unsafe { *count = textures.len() as u32 };
    if capacity == 0 || images.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < textures.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    if is_d3d12 {
        let stride = std::mem::size_of::<xr::SwapchainImageD3D12KHR>();
        for (index, texture) in textures.iter().enumerate() {
            let image = unsafe {
                &mut *((images as *mut u8).add(index * stride) as *mut xr::SwapchainImageD3D12KHR)
            };
            image.ty = xr::StructureType::SWAPCHAIN_IMAGE_D3D12_KHR;
            image.texture = *texture;
        }
    } else {
        let stride = std::mem::size_of::<xr::SwapchainImageD3D11KHR>();
        for (index, texture) in textures.iter().enumerate() {
            let image = unsafe {
                &mut *((images as *mut u8).add(index * stride) as *mut xr::SwapchainImageD3D11KHR)
            };
            image.ty = xr::StructureType::SWAPCHAIN_IMAGE_D3D11_KHR;
            image.texture = *texture;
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
        let Some(chain) = runtime.swapchains.get_mut(&swapchain.into_raw()) else {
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
        let Some(chain) = runtime.swapchains.get_mut(&handle) else {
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
        let chain = runtime
            .swapchains
            .get_mut(&handle)
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)?;
        let ImageWaitState::Ready { index } = chain.wait_state else {
            return Err(xr::Result::ERROR_CALL_ORDER_INVALID);
        };
        let session = runtime
            .session
            .as_ref()
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)?;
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
        let Some(chain) = runtime.swapchains.get_mut(&handle) else {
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
        runtime.refresh_hz = 1_000_000_000.0 / period_ns as f32;
        if runtime.local_origin.is_none() {
            let head = glam_pose(paced.views.head);
            if head.position.length_squared() > 1e-4 {
                runtime.local_origin = Some(balvr_common::Pose {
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
        let time = now.saturating_add(paced.latency_ns.max(0));
        let time = runtime
            .tracking
            .back()
            .map_or(time, |(last, _)| time.max(last.saturating_add(1)));
        if runtime.tracking.len() == TRACKING_HISTORY_CAPACITY {
            runtime.tracking.pop_front();
        }
        runtime.tracking.push_back((time, views));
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
        if runtime
            .session
            .as_ref()
            .is_some_and(|session| session.phase.is_running())
        {
            xr::Result::SUCCESS
        } else {
            xr::Result::ERROR_SESSION_NOT_RUNNING
        }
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

unsafe extern "system" fn xr_end_frame(
    session: xr::Session,
    info: *const xr::FrameEndInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let info = unsafe { &*info };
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
        if !runtime.tracking.is_empty()
            && !runtime
                .tracking
                .iter()
                .any(|(time, _)| *time == info.display_time.as_nanos())
        {
            crate::ipc::trace_runtime(&format!(
                "[JUMP-DIAG] xrEndFrame missed display_time={} (tracking len={}, newest={})",
                info.display_time.as_nanos(),
                runtime.tracking.len(),
                runtime.tracking.back().map_or(0, |(t, _)| *t),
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
                    let (left_fence_wait, left_fence_signal) =
                        get_fence_sync(&mut runtime.swapchains, left_chain_id, left_index);
                    let (right_fence_wait, right_fence_signal) =
                        get_fence_sync(&mut runtime.swapchains, right_chain_id, right_index);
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
                    projections.push(ProjectionLayerMsg {
                        left_handle,
                        right_handle,
                        left_fence_wait,
                        left_fence_signal,
                        right_fence_wait,
                        right_fence_signal,
                        left_slice: left.sub_image.image_array_index,
                        right_slice: right.sub_image.image_array_index,
                        left_bounds: uv_bounds(left.sub_image.image_rect, left_w, left_h),
                        right_bounds: uv_bounds(right.sub_image.image_rect, right_w, right_h),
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
                    let (fence_wait, fence_signal) =
                        get_fence_sync(&mut runtime.swapchains, chain_id, image_index);
                    let quad_in_stage = space_stage * pose_from_xr(quad.pose);
                    let pose_in_head = msg_from_glam(head_inv * quad_in_stage);
                    let eye_visibility = match quad.eye_visibility {
                        1 => 1,
                        2 => 2,
                        _ => 0,
                    };
                    quads.push(QuadLayerMsg {
                        handle,
                        fence_wait,
                        fence_signal,
                        slice: quad.sub_image.image_array_index,
                        bounds: uv_bounds(quad.sub_image.image_rect, chain_w, chain_h),
                        pose_in_head,
                        size: [quad.size.width, quad.size.height],
                        eye_visibility,
                        layer_flags: quad.layer_flags,
                    });
                } else {
                    skipped_unsupported = true;
                }
            }
            Ok(skipped_unsupported)
        })();
        if let Err(err) = build_result {
            // Roll back any D3D12 fence allocations made before the mid-frame error.
            for alloc in &fence_alloc[..fence_alloc_len] {
                if let Some(chain) = runtime.swapchains.get_mut(&alloc.chain_id)
                    && let Some(image) = chain.images.get_mut(alloc.image_index as usize)
                {
                    image.rollback_submit();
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
            for &(chain_id, img_idx) in rollbacks {
                if let Some(chain) = runtime.swapchains.get_mut(&chain_id)
                    && let Some(image) = chain.images.get_mut(img_idx as usize)
                {
                    image.rollback_submit();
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
    let id = with_runtime(|runtime| {
        let id = runtime.alloc_id();
        runtime.action_sets.insert(id);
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
        if let ActionSetState::Attached { attached, active } = &mut runtime.action_set_state {
            attached.remove(&set_id);
            active.retain(|&(id, _)| id != set_id);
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
        runtime
            .synced_inputs
            .retain(|(a, _), _| !removed_actions.contains(a));
        runtime
            .last_input
            .retain(|(a, _), _| !removed_actions.contains(a));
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
                action_type: info.action_type,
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
        runtime.synced_inputs.retain(|(a, _), _| *a != action_id);
        runtime.last_input.retain(|(a, _), _| *a != action_id);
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
    with_runtime(|runtime| {
        let gaze_profile = runtime
            .paths
            .get(&profile)
            .is_some_and(|path| path == EYE_GAZE_PROFILE);
        if gaze_profile && !runtime.eye_gaze_extension {
            return xr::Result::ERROR_PATH_UNSUPPORTED;
        }
        runtime
            .bindings
            .retain(|binding| binding.profile != profile);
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
        if matches!(runtime.action_set_state, ActionSetState::Attached { .. }) {
            return xr::Result::ERROR_ACTIONSETS_ALREADY_ATTACHED;
        }
        for &set_id in &sets {
            if !runtime.action_sets.contains(&set_id) {
                return xr::Result::ERROR_HANDLE_INVALID;
            }
        }
        runtime.action_set_state = ActionSetState::Attached {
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
    let mut active_sets = Vec::with_capacity(info.count_active_action_sets as usize);
    for index in 0..info.count_active_action_sets as usize {
        let entry = unsafe { *info.active_action_sets.add(index) };
        active_sets.push((entry.action_set.into_raw(), entry.subaction_path.into_raw()));
    }
    let valid = with_runtime(|runtime| {
        match &runtime.action_set_state {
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
        if let ActionSetState::Attached { active, .. } = &mut runtime.action_set_state {
            *active = active_sets;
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
            .synced_inputs
            .get(&(action, subaction))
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
            .synced_inputs
            .get(&(action, subaction))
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
            .synced_inputs
            .get(&(action, subaction))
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
    let path_str = with_runtime(|runtime| {
        runtime
            .paths
            .get(&info.source_path.into_raw())
            .cloned()
            .unwrap_or_default()
    })
    .unwrap_or_default();
    let name = if path_str.is_empty() {
        "BALVR".to_owned()
    } else {
        path_str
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
    let luid = with_runtime(|runtime| runtime.adapter_luid).unwrap_or(0);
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
    let luid = with_runtime(|runtime| runtime.adapter_luid).unwrap_or(0);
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
                with_runtime(|runtime| runtime.refresh_hz = rate).ok();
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
    if (info.hand != 1 && info.hand != 2) || info.hand_joint_set != 0 {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let result = with_runtime(|runtime| {
        if !runtime.hand_tracking_extension {
            return Err(xr::Result::ERROR_FUNCTION_UNSUPPORTED);
        }
        let id = runtime.alloc_id();
        runtime
            .hand_trackers
            .insert(id, HandTrackerRec { hand: info.hand });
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
            .hand_trackers
            .remove(&hand_tracker.into_raw())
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
        let Some(rec) = runtime.hand_trackers.get(&hand_tracker.into_raw()) else {
            return Err(xr::Result::ERROR_HANDLE_INVALID);
        };
        let base = runtime.space_in_stage(locate_info.base_space.into_raw(), locate_info.time)?;
        let skeleton = if rec.hand == 2 {
            runtime.right_skeleton
        } else {
            runtime.left_skeleton
        };
        Ok((base, skeleton))
    })
    .and_then(|r| r);
    let (base, skeleton) = match located {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    locations.ty = xr::StructureType::HAND_JOINT_LOCATIONS_EXT;
    let tracked = xr::SpaceLocationFlags::ORIENTATION_VALID
        | xr::SpaceLocationFlags::POSITION_VALID
        | xr::SpaceLocationFlags::ORIENTATION_TRACKED
        | xr::SpaceLocationFlags::POSITION_TRACKED;
    match (base, skeleton) {
        (Some((base_pose, _, _, _, _)), Some(joints)) => {
            let base_inv = base_pose.inverse();
            locations.is_active = xr::TRUE;
            for (index, joint) in joints.iter().enumerate() {
                let slot = unsafe { &mut *locations.joint_locations.add(index) };
                if joint.valid {
                    let rel = base_inv * glam_pose(*joint);
                    slot.location_flags = tracked;
                    slot.pose = pose_from_msg(msg_from_glam(rel));
                    slot.radius = 0.01;
                } else {
                    slot.location_flags = xr::SpaceLocationFlags::EMPTY;
                    slot.pose = pose_from_msg(PoseMsg::IDENTITY);
                    slot.radius = 0.0;
                }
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
}
