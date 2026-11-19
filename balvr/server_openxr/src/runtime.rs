//! OpenXR 1.0 subset used by a D3D11 application such as Khronos hello_xr.
//!
//! The DLL is loaded into the game. Tracking and encoded frames live in the compositor process.

use std::{
    collections::{HashMap, VecDeque},
    ffi::{CStr, c_char, c_void},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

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
    d3d11::{GpuDevice, SharedImage},
    ipc::CompositorLink,
    protocol::{EyeViews, HapticsMsg, PoseMsg, Submit},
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
}

#[derive(Clone, Copy)]
enum SpaceKind {
    Reference(xr::ReferenceSpaceType),
    Action { action: u64, subaction: u64 },
}

struct Binding {
    profile: u64,
    action: u64,
    path_id: u64,
    path: String,
    scalar: [u64; 3],
    vector: [u64; 2],
}

struct SwapchainRec {
    images: Vec<SharedImage>,
    acquired: VecDeque<u32>,
    next_index: u32,
    wait_state: ImageWaitState,
    last_released: Option<u32>,
    width: u32,
    height: u32,
    array_size: u32,
}

#[derive(PartialEq)]
enum ImageWaitState {
    Idle,
    Waiting,
    Ready,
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
        let mut offset = Duration::from_nanos(next_vsync_ns as u64);
        if offset > period * 2 {
            let period_ns = period.as_nanos().max(1);
            offset = Duration::from_nanos((offset.as_nanos() % period_ns) as u64);
        }
        // Waking slightly before VSync leaves a tiny remainder; target the following VSync so we
        // do not fire twice in the same frame slot.
        if offset < period / 4 {
            offset += period;
        }
        return now + offset;
    }
    match previous_deadline {
        Some(last) if last + period > now => last + period,
        _ => now + period,
    }
}

fn shared_handles(images: &[SharedImage]) -> Option<[u64; 3]> {
    let [first, second, third] = images else {
        return None;
    };
    Some([
        first.shared_handle()?,
        second.shared_handle()?,
        third.shared_handle()?,
    ])
}

struct SessionRec {
    device: GpuDevice,
    running: bool,
    exit_requested: bool,
    frame_period: Duration,
    frame_deadline: Option<Instant>,
    wait_timer: Arc<WaitTimer>,
}

struct Runtime {
    /// Pipe to the compositor. Clone the `Arc` and drop the runtime lock before any call that
    /// waits, so the render thread can still release swapchain images.
    link: Arc<Mutex<CompositorLink>>,
    session: Option<SessionRec>,
    spaces: HashMap<u64, SpaceRec>,
    swapchains: HashMap<u64, SwapchainRec>,
    paths: HashMap<u64, String>,
    path_by_string: HashMap<String, u64>,
    next_id: u64,
    events: VecDeque<xr::SessionState>,
    attached: bool,
    qpc_origin: i64,
    qpc_freq: i64,
    eye_w: u32,
    eye_h: u32,
    adapter_luid: u64,
    refresh_hz: f32,
    tracking: VecDeque<(i64, EyeViews)>,
    bindings: Vec<Binding>,
    left_pose: PoseMsg,
    right_pose: PoseMsg,
    /// The game enabled XR_EXT_eye_gaze_interaction.
    eye_gaze_extension: bool,
    /// The compositor may give games the eye gaze.
    eye_gaze_supported: bool,
    /// In the head's tracking space, -Z along the gaze. Not valid while the eyes are closed or
    /// untracked.
    gaze: PoseMsg,
    /// Runtime time the current gaze arrived. The pipe carries no sample time; the head pose that
    /// comes with the gaze is treated as sampled now in the same way.
    gaze_time: i64,
    /// An interaction profile became current, which the game hears from xrPollEvent.
    profile_changed: bool,
    buttons: HashMap<u64, f32>,
    last_input: HashMap<(u64, u64), (f32, f32, i64)>,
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
        "xrConvertWin32PerformanceCounterToTimeKHR" => {
            xr_convert_win32_performance_counter_to_time_khr as *const ()
        }
        "xrConvertTimeToWin32PerformanceCounterKHR" => {
            xr_convert_time_to_win32_performance_counter_khr as *const ()
        }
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
    ("XR_KHR_win32_convert_performance_counter_time", 1),
    ("XR_KHR_composition_layer_depth", 6),
    (EYE_GAZE_EXTENSION, 2),
];

const EYE_GAZE_EXTENSION: &str = "XR_EXT_eye_gaze_interaction";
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
    let mut eye_gaze_extension = false;
    if info.enabled_extension_count > 0 && !info.enabled_extension_names.is_null() {
        for index in 0..info.enabled_extension_count {
            let name_ptr = unsafe { *info.enabled_extension_names.add(index as usize) };
            let Ok(name) = unsafe { CStr::from_ptr(name_ptr) }.to_str() else {
                return xr::Result::ERROR_EXTENSION_NOT_PRESENT;
            };
            if !extension_supported(name) {
                return xr::Result::ERROR_EXTENSION_NOT_PRESENT;
            }
            eye_gaze_extension |= name == EYE_GAZE_EXTENSION;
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
    let mut guard = runtime().lock().unwrap_or_else(|error| error.into_inner());
    if guard.is_some() {
        return xr::Result::ERROR_LIMIT_REACHED;
    }
    *guard = Some(Runtime {
        eye_w: link.ack.eye_w.max(1),
        eye_h: link.ack.eye_h.max(1),
        adapter_luid: link.ack.adapter_luid,
        refresh_hz: link.ack.refresh_hz,
        link: Arc::new(Mutex::new(link)),
        session: None,
        spaces: HashMap::new(),
        swapchains: HashMap::new(),
        paths: HashMap::new(),
        path_by_string: HashMap::new(),
        next_id: 10,
        events: VecDeque::new(),
        attached: false,
        qpc_origin: qpc_now(),
        qpc_freq: qpc_freq(),
        tracking: VecDeque::with_capacity(4),
        bindings: Vec::new(),
        left_pose: PoseMsg::IDENTITY,
        right_pose: PoseMsg::IDENTITY,
        eye_gaze_extension,
        eye_gaze_supported: link_eye_gaze,
        gaze: PoseMsg {
            valid: false,
            ..PoseMsg::IDENTITY
        },
        gaze_time: 0,
        profile_changed: false,
        buttons: HashMap::new(),
        last_input: HashMap::new(),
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
    let supports_gaze = with_runtime(|runtime| runtime.gaze_available()).unwrap_or(false);
    let mut next = properties.next as *mut xr::BaseOutStructure;
    while !next.is_null() {
        let structure = unsafe { &mut *next };
        if structure.ty == xr::StructureType::SYSTEM_EYE_GAZE_INTERACTION_PROPERTIES_EXT {
            let gaze = unsafe { &mut *(next as *mut xr::SystemEyeGazeInteractionPropertiesEXT) };
            gaze.supports_eye_gaze_interaction = if supports_gaze { xr::TRUE } else { xr::FALSE };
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
        view.max_swapchain_sample_count = 1;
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

fn find_d3d11_device(next: *const c_void) -> Option<*mut c_void> {
    let mut cursor = next;
    while !cursor.is_null() {
        let header = unsafe { &*(cursor as *const xr::BaseInStructure) };
        if header.ty == xr::StructureType::GRAPHICS_BINDING_D3D11_KHR {
            let binding = unsafe { &*(cursor as *const xr::GraphicsBindingD3D11KHR) };
            return Some(binding.device);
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
    let Some(device_ptr) = find_d3d11_device(info.next) else {
        return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
    };
    let Some(device) = GpuDevice::from_raw(device_ptr) else {
        return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
    };
    let result = with_runtime(|runtime| {
        if runtime.session.is_some() {
            return xr::Result::ERROR_LIMIT_REACHED;
        }
        runtime.session = Some(SessionRec {
            device,
            running: false,
            exit_requested: false,
            frame_period: Duration::from_nanos(
                (1_000_000_000.0 / runtime.refresh_hz.max(1.0)) as u64,
            ),
            frame_deadline: None,
            wait_timer: Arc::new(WaitTimer::new()),
        });
        runtime.events.push_back(xr::SessionState::IDLE);
        runtime.events.push_back(xr::SessionState::READY);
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
        runtime.attached = false;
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
                    eyes: [eye_offset(0), eye_offset(1)],
                    fov: [default_fov_angles(); 2],
                    stamp_ns: 0,
                },
                |(_, views)| *views,
            )
    }

    fn qpc_to_time(&self, counter: i64) -> i64 {
        ((counter - self.qpc_origin) as i128 * 1_000_000_000 / self.qpc_freq as i128) as i64
    }

    fn time_to_qpc(&self, time_ns: i64) -> i64 {
        self.qpc_origin + ((time_ns as i128 * self.qpc_freq as i128) / 1_000_000_000) as i64
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn apply_controllers(&mut self, msg: crate::protocol::ControllersMsg) {
        self.left_pose = msg.left;
        self.right_pose = msg.right;
        if msg.gaze.valid {
            self.gaze_time = self.qpc_to_time(qpc_now());
        }
        self.gaze = msg.gaze;
        self.buttons = msg.buttons.into_iter().collect();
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

    fn is_touch_profile(&self, profile: u64) -> bool {
        self.paths
            .get(&profile)
            .is_some_and(|path| path.contains("oculus/touch"))
    }

    fn binding(&self, action: u64, subaction: u64) -> Option<&Binding> {
        let subaction = self.paths.get(&subaction).map(String::as_str).unwrap_or("");
        let mut fallback = None;
        for binding in &self.bindings {
            if binding.action != action {
                continue;
            }
            if !subaction.is_empty() && !binding.path.starts_with(subaction) {
                continue;
            }
            if self.is_touch_profile(binding.profile) {
                return Some(binding);
            }
            fallback = Some(binding);
        }
        fallback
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

    fn note_input(&mut self, action: u64, subaction: u64, x: f32, y: f32) -> (bool, xr::Time) {
        let now = self.qpc_to_time(qpc_now());
        let key = (action, subaction);
        let changed = match self.last_input.get(&key) {
            Some((px, py, _)) => (px - x).abs() > 0.01 || (py - y).abs() > 0.01,
            None => x.abs() > 0.01 || y.abs() > 0.01,
        };
        let time = if changed {
            self.last_input.insert(key, (x, y, now));
            now
        } else {
            self.last_input
                .get(&key)
                .map(|(_, _, time)| *time)
                .unwrap_or(now)
        };
        (changed, xr::Time::from_nanos(time))
    }

    /// None while the action is unbound, or bound to the gaze and the eyes are closed or
    /// untracked.
    fn action_pose(&self, action: u64, subaction: u64) -> Option<PoseMsg> {
        let path = &self.binding(action, subaction)?.path;
        if is_gaze_path(path) {
            return Some(self.gaze).filter(|gaze| gaze.valid && self.gaze_available());
        }
        let pose = if path.contains("/right") {
            self.right_pose
        } else {
            self.left_pose
        };
        if path.contains("aim") {
            Some(aim_pose(pose))
        } else {
            Some(pose)
        }
    }

    fn is_gaze_action(&self, action: u64, subaction: u64) -> bool {
        self.binding(action, subaction)
            .is_some_and(|binding| is_gaze_path(&binding.path))
    }

    fn bound_sources(&self, action: u64) -> Vec<u64> {
        let touch: Vec<u64> = self
            .bindings
            .iter()
            .filter(|binding| binding.action == action && self.is_touch_profile(binding.profile))
            .map(|binding| binding.path_id)
            .collect();
        if !touch.is_empty() {
            return touch;
        }
        self.bindings
            .iter()
            .filter(|binding| binding.action == action)
            .map(|binding| binding.path_id)
            .collect()
    }

    fn haptic_message(
        &self,
        action: u64,
        subaction: u64,
        duration_ns: i64,
        frequency: f32,
        amplitude: f32,
    ) -> Option<HapticsMsg> {
        let path = &self.binding(action, subaction)?.path;
        Some(HapticsMsg {
            hand: u8::from(path.contains("/right")),
            duration_ns,
            frequency,
            amplitude,
        })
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
        if session.running {
            return xr::Result::ERROR_SESSION_RUNNING;
        }
        session.running = true;
        session.exit_requested = false;
        session.frame_deadline = None;
        runtime.tracking.clear();
        runtime.events.push_back(xr::SessionState::SYNCHRONIZED);
        runtime.events.push_back(xr::SessionState::VISIBLE);
        runtime.events.push_back(xr::SessionState::FOCUSED);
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
        if !session.running {
            return xr::Result::ERROR_SESSION_NOT_RUNNING;
        }
        if !session.exit_requested {
            return xr::Result::ERROR_SESSION_NOT_STOPPING;
        }
        session.running = false;
        runtime.events.push_back(xr::SessionState::IDLE);
        runtime.events.push_back(xr::SessionState::EXITING);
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
        if !session.running {
            return xr::Result::ERROR_SESSION_NOT_RUNNING;
        }
        if !session.exit_requested {
            session.exit_requested = true;
            runtime.events.push_back(xr::SessionState::VISIBLE);
            runtime.events.push_back(xr::SessionState::SYNCHRONIZED);
            runtime.events.push_back(xr::SessionState::STOPPING);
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
    enum Pending {
        State(xr::SessionState),
        ProfileChanged,
    }
    let Some(pending) = with_runtime(|runtime| {
        runtime.events.pop_front().map(Pending::State).or_else(|| {
            std::mem::take(&mut runtime.profile_changed).then_some(Pending::ProfileChanged)
        })
    })
    .ok()
    .flatten() else {
        return xr::Result::EVENT_UNAVAILABLE;
    };
    let state = match pending {
        Pending::State(state) => state,
        Pending::ProfileChanged => {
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

fn aim_pose(pose: PoseMsg) -> PoseMsg {
    let offset = balvr_common::Pose {
        orientation: balvr_common::glam::Quat::from_rotation_x(-40.0_f32.to_radians()),
        position: balvr_common::glam::Vec3::ZERO,
    };
    msg_from_glam(glam_pose(pose) * offset)
}

fn pose_in_space(base: PoseMsg, pose: PoseMsg) -> PoseMsg {
    msg_from_glam(glam_pose(base).inverse() * glam_pose(pose))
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

fn view_pose(head: PoseMsg, eye: PoseMsg, view_space: bool) -> xr::Posef {
    let eye = glam_pose(eye);
    // VIEW space is already at the head. STAGE and LOCAL need the tracked head pose, with the
    // eye offset in head space so turning doesn't slide the eyes along world X.
    let pose = if view_space {
        eye
    } else {
        glam_pose(head) * eye
    };
    pose_from_msg(msg_from_glam(pose))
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
    let (head, eye_pose, eye_fov, view_space) = with_runtime(|runtime| {
        let view_space = matches!(
            runtime
                .spaces
                .get(&info.space.into_raw())
                .map(|space| space.kind),
            Some(SpaceKind::Reference(xr::ReferenceSpaceType::VIEW))
        );
        let tracking = runtime.tracking_at(info.display_time);
        (tracking.head, tracking.eyes, tracking.fov, view_space)
    })
    .unwrap_or((
        PoseMsg::IDENTITY,
        [eye_offset(0), eye_offset(1)],
        [default_fov_angles(), default_fov_angles()],
        false,
    ));
    let view_state = unsafe { &mut *state };
    view_state.ty = xr::StructureType::VIEW_STATE;
    view_state.view_state_flags = tracked_flags();
    if capacity == 0 || views.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < 2 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    for index in 0..2 {
        let view = unsafe { &mut *views.add(index) };
        view.ty = xr::StructureType::VIEW;
        view.fov = fov_from_angles(eye_fov[index]);
        view.pose = view_pose(head, eye_pose[index], view_space);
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
    let id = with_runtime(|runtime| {
        let id = runtime.alloc_id();
        runtime.spaces.insert(id, SpaceRec { kind });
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
    let id = with_runtime(|runtime| {
        let id = runtime.alloc_id();
        runtime.spaces.insert(
            id,
            SpaceRec {
                kind: SpaceKind::Action {
                    action: info.action.into_raw(),
                    subaction: info.subaction_path.into_raw(),
                },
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
        let space_kind = runtime.spaces.get(&space.into_raw()).map(|s| s.kind);
        let base_kind = runtime.spaces.get(&base.into_raw()).map(|s| s.kind);
        let head = runtime.tracking_at(time).head;
        let (hand, gaze_time) = match space_kind {
            Some(SpaceKind::Action { action, subaction }) => {
                let pose = runtime.action_pose(action, subaction);
                let gaze_time = runtime
                    .is_gaze_action(action, subaction)
                    .then(|| pose.map_or(0, |_| runtime.gaze_time));
                (pose, gaze_time)
            }
            _ => (None, None),
        };
        (space_kind, base_kind, head, hand, gaze_time)
    });
    let Ok((space, base, head, hand, gaze_time)) = located else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let location = unsafe { &mut *location };
    location.ty = xr::StructureType::SPACE_LOCATION;
    let identity = pose_from_msg(PoseMsg::IDENTITY);
    let tracked = xr::SpaceLocationFlags::ORIENTATION_VALID
        | xr::SpaceLocationFlags::POSITION_VALID
        | xr::SpaceLocationFlags::ORIENTATION_TRACKED
        | xr::SpaceLocationFlags::POSITION_TRACKED;
    let posed = xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID;
    let (flags, pose) = match (space, base, hand) {
        (Some(SpaceKind::Action { .. }), _, None) => (xr::SpaceLocationFlags::EMPTY, identity),
        (
            Some(SpaceKind::Action { .. }),
            Some(SpaceKind::Reference(xr::ReferenceSpaceType::VIEW)),
            Some(hand),
        ) => (tracked, pose_from_msg(pose_in_space(head, hand))),
        (Some(SpaceKind::Action { .. }), _, Some(hand)) => (tracked, pose_from_msg(hand)),
        (Some(SpaceKind::Reference(a)), Some(SpaceKind::Reference(b)), _) if a == b => {
            (posed, identity)
        }
        (Some(SpaceKind::Reference(xr::ReferenceSpaceType::VIEW)), Some(_), _) => {
            (tracked, pose_from_msg(head))
        }
        _ => (posed, identity),
    };
    location.location_flags = flags;
    location.pose = pose;
    if let Some(gaze_time) = gaze_time {
        let mut next = location.next as *mut xr::BaseOutStructure;
        while !next.is_null() {
            let structure = unsafe { &mut *next };
            if structure.ty == xr::StructureType::EYE_GAZE_SAMPLE_TIME_EXT {
                let sample = unsafe { &mut *(next as *mut xr::EyeGazeSampleTimeEXT) };
                sample.time = xr::Time::from_nanos(gaze_time);
            }
            next = structure.next;
        }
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

const SWAPCHAIN_FORMATS: [i64; 6] = [
    29, // DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
    91, // DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
    28, // DXGI_FORMAT_R8G8B8A8_UNORM
    87, // DXGI_FORMAT_B8G8R8A8_UNORM
    10, // DXGI_FORMAT_R16G16B16A16_FLOAT
    40, // DXGI_FORMAT_D32_FLOAT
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
    let depth = info
        .usage_flags
        .contains(xr::SwapchainUsageFlags::DEPTH_STENCIL_ATTACHMENT)
        && !info
            .usage_flags
            .contains(xr::SwapchainUsageFlags::COLOR_ATTACHMENT);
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
        depth,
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
            .map(|image| image.width)
            .unwrap_or(info.width);
        let height = images
            .first()
            .map(|image| image.height)
            .unwrap_or(info.height);
        runtime.swapchains.insert(
            id,
            SwapchainRec {
                images,
                acquired: VecDeque::new(),
                next_index: 0,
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
            chain
                .images
                .iter()
                .map(|image| image.texture_ptr())
                .collect::<Vec<_>>()
        })
    });
    let Ok(Some(textures)) = textures else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    unsafe { *count = textures.len() as u32 };
    if capacity == 0 || images.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < textures.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    let stride = std::mem::size_of::<xr::SwapchainImageD3D11KHR>();
    for (index, texture) in textures.iter().enumerate() {
        let image = unsafe {
            &mut *((images as *mut u8).add(index * stride) as *mut xr::SwapchainImageD3D11KHR)
        };
        image.ty = xr::StructureType::SWAPCHAIN_IMAGE_D3D11_KHR;
        image.texture = *texture;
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
        let Some(next) = pick_swapchain_image(
            chain.images.len() as u32,
            &mut chain.next_index,
            &chain.acquired,
            chain.last_released,
        ) else {
            return xr::Result::ERROR_CALL_ORDER_INVALID;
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
        chain.wait_state = ImageWaitState::Waiting;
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
        match acquired {
            Ok(true) => {
                chain.wait_state = ImageWaitState::Ready;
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
    let device = match with_runtime(|runtime| {
        let chain = runtime
            .swapchains
            .get(&handle)
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)?;
        if chain.wait_state != ImageWaitState::Ready {
            return Err(xr::Result::ERROR_CALL_ORDER_INVALID);
        }
        let session = runtime
            .session
            .as_ref()
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)?;
        Ok(chain.images[0]
            .shared_handle()
            .map(|_| session.device.share()))
    })
    .and_then(|result| result)
    {
        Ok(device) => device,
        Err(error) => return error,
    };
    // Publish the application's queued rendering before handing the keyed mutex to the reader.
    if let Some(device) = device {
        device.flush();
    }
    with_runtime(|runtime| {
        let Some(chain) = runtime.swapchains.get_mut(&handle) else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        if chain.wait_state != ImageWaitState::Ready {
            return xr::Result::ERROR_CALL_ORDER_INVALID;
        }
        let Some(index) = chain.acquired.front().copied() else {
            return xr::Result::ERROR_CALL_ORDER_INVALID;
        };
        if chain.images[index as usize].release().is_err() {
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
        if !session.running {
            return Err(xr::Result::ERROR_SESSION_NOT_RUNNING);
        }
        Ok((session.frame_deadline, Arc::clone(&session.wait_timer)))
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
        let session = runtime.session.as_mut().filter(|session| session.running)?;
        let exit_requested = session.exit_requested;
        let period = Duration::from_nanos(period_ns as u64);
        session.frame_period = period;
        session.frame_deadline = Some(next_frame_deadline(
            after_wait,
            period,
            paced.next_vsync_ns,
            deadline,
        ));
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
        if runtime.tracking.len() == 4 {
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
            .is_some_and(|session| session.running)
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
    // SteamVR submits quads (dashboard, overlays) ahead of the projection layer. Encode the
    // last projection layer so a leading quad does not drop the game view.
    let mut layer = std::ptr::null();
    for index in 0..info.layer_count {
        let candidate = unsafe { *info.layers.add(index as usize) };
        if candidate.is_null() {
            continue;
        }
        if unsafe { &*candidate }.ty == xr::StructureType::COMPOSITION_LAYER_PROJECTION {
            layer = candidate;
        }
    }
    if layer.is_null() {
        return xr::Result::SUCCESS;
    }
    let projection = unsafe { &*(layer as *const xr::CompositionLayerProjection) };
    if projection.view_count == 0 || projection.views.is_null() {
        return xr::Result::ERROR_LAYER_INVALID;
    }
    let left = unsafe { &*projection.views };
    let right = if projection.view_count > 1 {
        unsafe { &*projection.views.add(1) }
    } else {
        left
    };
    let link = match with_runtime(|runtime| Arc::clone(&runtime.link)) {
        Ok(link) => link,
        Err(error) => return error,
    };
    // Keep submissions ordered with image deregistration on the same pipe.
    let mut link = link.lock().unwrap_or_else(|error| error.into_inner());
    let submit = with_runtime(|runtime| {
        if info.layer_count > 1 && !runtime.logged_extra_layers {
            runtime.logged_extra_layers = true;
            eprintln!(
                "BALVR OpenXR: encoding the projection layer from {} submitted layers",
                info.layer_count
            );
        }
        let left_chain = runtime
            .swapchains
            .get(&left.sub_image.swapchain.into_raw())?;
        let right_chain = runtime
            .swapchains
            .get(&right.sub_image.swapchain.into_raw())?;
        let left_index = left_chain.last_released?;
        let right_index = right_chain.last_released?;
        let left_image = left_chain.images.get(left_index as usize)?;
        let right_image = right_chain.images.get(right_index as usize)?;
        {
            static LOGGED_SUBMIT: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !LOGGED_SUBMIT.swap(true, std::sync::atomic::Ordering::Relaxed) {
                crate::ipc::trace_runtime(&format!(
                    "submit views {} swapchains {}/{} arrays {}/{} slices {}/{} rects {}x{} {}x{}",
                    projection.view_count,
                    left.sub_image.swapchain.into_raw(),
                    right.sub_image.swapchain.into_raw(),
                    left_chain.array_size,
                    right_chain.array_size,
                    left.sub_image.image_array_index,
                    right.sub_image.image_array_index,
                    left.sub_image.image_rect.extent.width,
                    left.sub_image.image_rect.extent.height,
                    right.sub_image.image_rect.extent.width,
                    right.sub_image.image_rect.extent.height,
                ));
            }
        }
        let tracking = runtime.tracking_at(info.display_time);
        Some(Submit {
            time_ns: i64::try_from(tracking.stamp_ns).unwrap_or(i64::MAX),
            left_handle: left_image.shared_handle()?,
            right_handle: right_image.shared_handle()?,
            left_slice: left.sub_image.image_array_index,
            right_slice: right.sub_image.image_array_index,
            left_bounds: uv_bounds(
                left.sub_image.image_rect,
                left_chain.width,
                left_chain.height,
            ),
            right_bounds: uv_bounds(
                right.sub_image.image_rect,
                right_chain.width,
                right_chain.height,
            ),
            pose: tracking.head,
        })
    });
    let Ok(Some(submit)) = submit else {
        return xr::Result::ERROR_LAYER_INVALID;
    };
    match link.submit(&submit) {
        Ok(true) => xr::Result::SUCCESS,
        Ok(false) => {
            eprintln!("BALVR OpenXR: compositor dropped a frame");
            xr::Result::SUCCESS
        }
        Err(error) => {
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
    _info: *const xr::ActionSetCreateInfo,
    action_set: *mut xr::ActionSet,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID || action_set.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let id = with_runtime(|runtime| runtime.alloc_id()).unwrap_or(0);
    if id == 0 {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    unsafe { *action_set = xr::ActionSet::from_raw(id) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_destroy_action_set(_action_set: xr::ActionSet) -> xr::Result {
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_create_action(
    _action_set: xr::ActionSet,
    _info: *const xr::ActionCreateInfo,
    action: *mut xr::Action,
) -> xr::Result {
    if action.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let id = with_runtime(|runtime| runtime.alloc_id()).unwrap_or(0);
    if id == 0 {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    unsafe { *action = xr::Action::from_raw(id) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_destroy_action(_action: xr::Action) -> xr::Result {
    xr::Result::SUCCESS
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
            let scalar = [
                hash(&path),
                hash(&format!("{path}/value")),
                hash(&format!("{path}/click")),
            ];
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
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_attach_session_action_sets(
    session: xr::Session,
    _info: *const xr::SessionActionSetsAttachInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    with_runtime(|runtime| {
        if runtime.attached {
            xr::Result::ERROR_ACTIONSETS_ALREADY_ATTACHED
        } else {
            runtime.attached = true;
            // The suggested profiles are current from here on.
            runtime.profile_changed = !runtime.bindings.is_empty();
            xr::Result::SUCCESS
        }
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
        runtime.intern_path(balvr_common::QUEST_CONTROLLER_PROFILE_PATH)
    })
    .unwrap_or(0);
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::INTERACTION_PROFILE_STATE;
    state.interaction_profile = xr::Path::from_raw(profile);
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_sync_actions(
    session: xr::Session,
    _info: *const xr::ActionsSyncInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    if let Ok(Ok(msg)) = call_pipe(|link| link.controllers()) {
        with_runtime(|runtime| runtime.apply_controllers(msg)).ok();
    }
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
    let (pressed, changed, time, active) = with_runtime(|runtime| {
        let Some(binding) = runtime.binding(action, subaction) else {
            return (false, false, xr::Time::from_nanos(0), false);
        };
        let pressed = runtime.scalar(binding) > 0.5;
        let (changed, time) = runtime.note_input(action, subaction, f32::from(pressed), 0.0);
        (pressed, changed, time, true)
    })
    .unwrap_or((false, false, xr::Time::from_nanos(0), false));
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_BOOLEAN;
    state.current_state = if pressed { xr::TRUE } else { xr::FALSE };
    state.changed_since_last_sync = if changed { xr::TRUE } else { xr::FALSE };
    state.last_change_time = time;
    state.is_active = if active { xr::TRUE } else { xr::FALSE };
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
    let (value, changed, time, active) = with_runtime(|runtime| {
        let Some(binding) = runtime.binding(action, subaction) else {
            return (0.0, false, xr::Time::from_nanos(0), false);
        };
        let value = runtime.scalar(binding);
        let (changed, time) = runtime.note_input(action, subaction, value, 0.0);
        (value, changed, time, true)
    })
    .unwrap_or((0.0, false, xr::Time::from_nanos(0), false));
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_FLOAT;
    state.current_state = value;
    state.changed_since_last_sync = if changed { xr::TRUE } else { xr::FALSE };
    state.last_change_time = time;
    state.is_active = if active { xr::TRUE } else { xr::FALSE };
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
    let (x, y, changed, time, active) = with_runtime(|runtime| {
        let Some(binding) = runtime.binding(action, subaction) else {
            return (0.0, 0.0, false, xr::Time::from_nanos(0), false);
        };
        let (x, y) = runtime.vector(binding);
        let (changed, time) = runtime.note_input(action, subaction, x, y);
        (x, y, changed, time, true)
    })
    .unwrap_or((0.0, 0.0, false, xr::Time::from_nanos(0), false));
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_VECTOR2F;
    state.current_state = xr::Vector2f { x, y };
    state.changed_since_last_sync = if changed { xr::TRUE } else { xr::FALSE };
    state.last_change_time = time;
    state.is_active = if active { xr::TRUE } else { xr::FALSE };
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
        runtime.binding(action, subaction).is_some()
            && (!runtime.is_gaze_action(action, subaction) || runtime.gaze_available())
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
    _info: *const xr::InputSourceLocalizedNameGetInfo,
    capacity: u32,
    count: *mut u32,
    buffer: *mut c_char,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let name = "BALVR";
    unsafe { *count = name.len() as u32 + 1 };
    if capacity == 0 || buffer.is_null() {
        return xr::Result::SUCCESS;
    }
    let mut bytes = vec![0; capacity as usize];
    write_array(&mut bytes, name);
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
        let message = with_runtime(|runtime| {
            runtime.haptic_message(
                info.action.into_raw(),
                info.subaction_path.into_raw(),
                duration_ns,
                vibration.frequency,
                vibration.amplitude,
            )
        })
        .ok()
        .flatten();
        if let Some(message) = message {
            if let Ok(Err(error)) = call_pipe(|link| link.haptics(&message)) {
                eprintln!("BALVR OpenXR: haptics: {error}");
            }
        }
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_stop_haptic_feedback(
    session: xr::Session,
    _info: *const xr::HapticActionInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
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

        // No headset VSync info: advance steadily by period from previous deadline.
        let prev = now - Duration::from_millis(1);
        let d = next_frame_deadline(now, period, 0, Some(prev));
        assert_eq!(d, prev + period);
    }
}
