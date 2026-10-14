//! OpenXR 1.0 subset used by a D3D11 application such as Khronos hello_xr.
//!
//! The DLL is loaded into the game. Tracking and encoded frames live in the compositor process.

use std::{
    collections::{HashMap, VecDeque},
    ffi::{CStr, c_char, c_void},
    sync::{Mutex, OnceLock},
};

use crate::xr_api as xr;

use crate::{
    d3d11::{GpuDevice, SharedImage},
    ipc::CompositorLink,
    protocol::{PoseMsg, Submit},
};

const INSTANCE_ID: u64 = 1;
const SESSION_ID: u64 = 2;

static RUNTIME: OnceLock<Mutex<Option<Runtime>>> = OnceLock::new();

fn runtime() -> &'static Mutex<Option<Runtime>> {
    RUNTIME.get_or_init(|| Mutex::new(None))
}

struct SpaceRec {
    kind: SpaceKind,
}

#[derive(Clone, Copy)]
enum SpaceKind {
    Reference(xr::ReferenceSpaceType),
    Action,
}

struct SwapchainRec {
    images: Vec<SharedImage>,
    acquired: VecDeque<u32>,
    last_released: Option<u32>,
    width: u32,
    height: u32,
}

struct SessionRec {
    device: GpuDevice,
    running: bool,
}

struct Runtime {
    link: CompositorLink,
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
    refresh_hz: f32,
    head: PoseMsg,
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
    let Ok(name) = (unsafe { CStr::from_ptr(name) }.to_str()) else {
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
    let ptr: unsafe extern "system" fn() = match name {
        "xrEnumerateInstanceExtensionProperties" => {
            unsafe { std::mem::transmute(xr_enumerate_instance_extension_properties as usize) }
        }
        "xrEnumerateApiLayerProperties" => unsafe {
            std::mem::transmute(xr_enumerate_api_layer_properties as usize)
        },
        "xrCreateInstance" => unsafe { std::mem::transmute(xr_create_instance as usize) },
        "xrDestroyInstance" => unsafe { std::mem::transmute(xr_destroy_instance as usize) },
        "xrGetInstanceProperties" => unsafe {
            std::mem::transmute(xr_get_instance_properties as usize)
        },
        "xrGetInstanceProcAddr" => unsafe {
            std::mem::transmute(xr_get_instance_proc_addr as usize)
        },
        "xrResultToString" => unsafe { std::mem::transmute(xr_result_to_string as usize) },
        "xrStructureTypeToString" => unsafe {
            std::mem::transmute(xr_structure_type_to_string as usize)
        },
        "xrGetSystem" => unsafe { std::mem::transmute(xr_get_system as usize) },
        "xrGetSystemProperties" => unsafe { std::mem::transmute(xr_get_system_properties as usize) },
        "xrEnumerateViewConfigurations" => unsafe {
            std::mem::transmute(xr_enumerate_view_configurations as usize)
        },
        "xrGetViewConfigurationProperties" => unsafe {
            std::mem::transmute(xr_get_view_configuration_properties as usize)
        },
        "xrEnumerateViewConfigurationViews" => unsafe {
            std::mem::transmute(xr_enumerate_view_configuration_views as usize)
        },
        "xrEnumerateEnvironmentBlendModes" => unsafe {
            std::mem::transmute(xr_enumerate_environment_blend_modes as usize)
        },
        "xrCreateSession" => unsafe { std::mem::transmute(xr_create_session as usize) },
        "xrDestroySession" => unsafe { std::mem::transmute(xr_destroy_session as usize) },
        "xrBeginSession" => unsafe { std::mem::transmute(xr_begin_session as usize) },
        "xrEndSession" => unsafe { std::mem::transmute(xr_end_session as usize) },
        "xrRequestExitSession" => unsafe { std::mem::transmute(xr_request_exit_session as usize) },
        "xrPollEvent" => unsafe { std::mem::transmute(xr_poll_event as usize) },
        "xrLocateViews" => unsafe { std::mem::transmute(xr_locate_views as usize) },
        "xrEnumerateReferenceSpaces" => unsafe {
            std::mem::transmute(xr_enumerate_reference_spaces as usize)
        },
        "xrCreateReferenceSpace" => unsafe { std::mem::transmute(xr_create_reference_space as usize) },
        "xrGetReferenceSpaceBoundsRect" => unsafe {
            std::mem::transmute(xr_get_reference_space_bounds_rect as usize)
        },
        "xrCreateActionSpace" => unsafe { std::mem::transmute(xr_create_action_space as usize) },
        "xrLocateSpace" => unsafe { std::mem::transmute(xr_locate_space as usize) },
        "xrDestroySpace" => unsafe { std::mem::transmute(xr_destroy_space as usize) },
        "xrEnumerateSwapchainFormats" => unsafe {
            std::mem::transmute(xr_enumerate_swapchain_formats as usize)
        },
        "xrCreateSwapchain" => unsafe { std::mem::transmute(xr_create_swapchain as usize) },
        "xrDestroySwapchain" => unsafe { std::mem::transmute(xr_destroy_swapchain as usize) },
        "xrEnumerateSwapchainImages" => unsafe {
            std::mem::transmute(xr_enumerate_swapchain_images as usize)
        },
        "xrAcquireSwapchainImage" => unsafe {
            std::mem::transmute(xr_acquire_swapchain_image as usize)
        },
        "xrWaitSwapchainImage" => unsafe { std::mem::transmute(xr_wait_swapchain_image as usize) },
        "xrReleaseSwapchainImage" => unsafe {
            std::mem::transmute(xr_release_swapchain_image as usize)
        },
        "xrWaitFrame" => unsafe { std::mem::transmute(xr_wait_frame as usize) },
        "xrBeginFrame" => unsafe { std::mem::transmute(xr_begin_frame as usize) },
        "xrEndFrame" => unsafe { std::mem::transmute(xr_end_frame as usize) },
        "xrStringToPath" => unsafe { std::mem::transmute(xr_string_to_path as usize) },
        "xrPathToString" => unsafe { std::mem::transmute(xr_path_to_string as usize) },
        "xrCreateActionSet" => unsafe { std::mem::transmute(xr_create_action_set as usize) },
        "xrDestroyActionSet" => unsafe { std::mem::transmute(xr_destroy_action_set as usize) },
        "xrCreateAction" => unsafe { std::mem::transmute(xr_create_action as usize) },
        "xrDestroyAction" => unsafe { std::mem::transmute(xr_destroy_action as usize) },
        "xrSuggestInteractionProfileBindings" => unsafe {
            std::mem::transmute(xr_suggest_interaction_profile_bindings as usize)
        },
        "xrAttachSessionActionSets" => unsafe {
            std::mem::transmute(xr_attach_session_action_sets as usize)
        },
        "xrGetCurrentInteractionProfile" => unsafe {
            std::mem::transmute(xr_get_current_interaction_profile as usize)
        },
        "xrSyncActions" => unsafe { std::mem::transmute(xr_sync_actions as usize) },
        "xrGetActionStateBoolean" => unsafe {
            std::mem::transmute(xr_get_action_state_boolean as usize)
        },
        "xrGetActionStateFloat" => unsafe { std::mem::transmute(xr_get_action_state_float as usize) },
        "xrGetActionStateVector2f" => unsafe {
            std::mem::transmute(xr_get_action_state_vector2f as usize)
        },
        "xrGetActionStatePose" => unsafe { std::mem::transmute(xr_get_action_state_pose as usize) },
        "xrEnumerateBoundSourcesForAction" => unsafe {
            std::mem::transmute(xr_enumerate_bound_sources_for_action as usize)
        },
        "xrGetInputSourceLocalizedName" => unsafe {
            std::mem::transmute(xr_get_input_source_localized_name as usize)
        },
        "xrApplyHapticFeedback" => unsafe { std::mem::transmute(xr_apply_haptic_feedback as usize) },
        "xrGetD3D11GraphicsRequirementsKHR" => unsafe {
            std::mem::transmute(xr_get_d3d11_graphics_requirements_khr as usize)
        },
        "xrConvertWin32PerformanceCounterToTimeKHR" => unsafe {
            std::mem::transmute(xr_convert_win32_performance_counter_to_time_khr as usize)
        },
        "xrConvertTimeToWin32PerformanceCounterKHR" => unsafe {
            std::mem::transmute(xr_convert_time_to_win32_performance_counter_khr as usize)
        },
        _ => return None,
    };
    Some(unsafe { std::mem::transmute(ptr) })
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
];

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
    if info.enabled_extension_count > 0 && !info.enabled_extension_names.is_null() {
        for index in 0..info.enabled_extension_count {
            let name_ptr = unsafe { *info.enabled_extension_names.add(index as usize) };
            let Ok(name) = (unsafe { CStr::from_ptr(name_ptr) }.to_str()) else {
                return xr::Result::ERROR_EXTENSION_NOT_PRESENT;
            };
            if !extension_supported(name) {
                return xr::Result::ERROR_EXTENSION_NOT_PRESENT;
            }
        }
    }
    let link = match CompositorLink::connect() {
        Ok(link) => link,
        Err(error) => {
            eprintln!("ALVR OpenXR: {error}");
            return xr::Result::ERROR_RUNTIME_UNAVAILABLE;
        }
    };
    let mut guard = runtime().lock().unwrap_or_else(|error| error.into_inner());
    if guard.is_some() {
        return xr::Result::ERROR_LIMIT_REACHED;
    }
    *guard = Some(Runtime {
        eye_w: link.ack.eye_w.max(1),
        eye_h: link.ack.eye_h.max(1),
        refresh_hz: if link.ack.refresh_hz > 1.0 {
            link.ack.refresh_hz
        } else {
            72.0
        },
        link,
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
        head: PoseMsg::IDENTITY,
    });
    unsafe { *instance = xr::Instance::from_raw(INSTANCE_ID) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_destroy_instance(instance: xr::Instance) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    let mut guard = runtime().lock().unwrap_or_else(|error| error.into_inner());
    if let Some(runtime) = guard.as_mut() {
        runtime.link.shutdown().ok();
    }
    *guard = None;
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
    write_array(&mut properties.runtime_name, "ALVR OpenXR");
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
    let mut array = [0 as c_char; 128];
    // XR_MAX_RESULT_STRING_SIZE is 64
    let mut small = [0 as c_char; 64];
    write_array(&mut small, &text);
    unsafe { std::ptr::copy_nonoverlapping(small.as_ptr(), buffer, small.len()) };
    let _ = array;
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
    properties.vendor_id = 0x414C_5652;
    write_array(&mut properties.system_name, "ALVR");
    properties.graphics_properties.max_swapchain_image_width = 8192;
    properties.graphics_properties.max_swapchain_image_height = 8192;
    properties.graphics_properties.max_layer_count = 16;
    properties.tracking_properties.orientation_tracking = xr::TRUE;
    properties.tracking_properties.position_tracking = xr::TRUE;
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
    let (eye_w, eye_h) = with_runtime(|runtime| (runtime.eye_w, runtime.eye_h))
        .unwrap_or((1440, 1584));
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
    with_runtime(|runtime| {
        runtime.session = None;
        runtime.swapchains.clear();
        runtime.running_clear();
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::SUCCESS)
}

impl Runtime {
    fn running_clear(&mut self) {
        if let Some(session) = &mut self.session {
            session.running = false;
        }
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

    fn refresh_head(&mut self) {
        if let Ok(pose) = self.link.locate_head() {
            self.head = pose;
        }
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
        runtime.running_clear();
        runtime.events.push_back(xr::SessionState::IDLE);
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_request_exit_session(session: xr::Session) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    with_runtime(|runtime| {
        runtime.events.push_back(xr::SessionState::EXITING);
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
    let Some(state) = (with_runtime(|runtime| runtime.events.pop_front()).ok().flatten()) else {
        return xr::Result::EVENT_UNAVAILABLE;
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

fn eye_pose(index: usize) -> xr::Posef {
    let x = if index == 0 { -0.032 } else { 0.032 };
    xr::Posef {
        orientation: xr::Quaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: xr::Vector3f { x, y: 0.0, z: 0.0 },
    }
}

fn default_fov() -> xr::Fovf {
    xr::Fovf {
        angle_left: -0.9,
        angle_right: 0.9,
        angle_up: 0.95,
        angle_down: -0.95,
    }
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
    let head = with_runtime(|runtime| {
        runtime.refresh_head();
        runtime.head
    })
    .unwrap_or(PoseMsg::IDENTITY);
    let view_state = unsafe { &mut *state };
    view_state.ty = xr::StructureType::VIEW_STATE;
    view_state.view_state_flags = tracked_flags();
    if capacity == 0 || views.is_null() {
        return xr::Result::SUCCESS;
    }
    if capacity < 2 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    let head_pose = pose_from_msg(head);
    for index in 0..2 {
        let view = unsafe { &mut *views.add(index) };
        view.ty = xr::StructureType::VIEW;
        view.fov = default_fov();
        let eye = eye_pose(index);
        view.pose = xr::Posef {
            orientation: head_pose.orientation,
            position: xr::Vector3f {
                x: head_pose.position.x + eye.position.x,
                y: head_pose.position.y,
                z: head_pose.position.z,
            },
        };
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
    const SPACES: [xr::ReferenceSpaceType; 3] = [
        xr::ReferenceSpaceType::VIEW,
        xr::ReferenceSpaceType::LOCAL,
        xr::ReferenceSpaceType::STAGE,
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
        | xr::ReferenceSpaceType::STAGE => SpaceKind::Reference(info.reference_space_type),
        _ => return xr::Result::ERROR_REFERENCE_SPACE_UNSUPPORTED,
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
    if space_type != xr::ReferenceSpaceType::STAGE {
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
    let id = with_runtime(|runtime| {
        let id = runtime.alloc_id();
        runtime.spaces.insert(
            id,
            SpaceRec {
                kind: SpaceKind::Action,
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
    _time: xr::Time,
    location: *mut xr::SpaceLocation,
) -> xr::Result {
    if location.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let located = with_runtime(|runtime| {
        runtime.refresh_head();
        let space = runtime.spaces.get(&space.into_raw()).map(|s| s.kind);
        let base = runtime.spaces.get(&base.into_raw()).map(|s| s.kind);
        let head = runtime.head;
        (space, base, head)
    });
    let Ok((space, base, head)) = located else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let location = unsafe { &mut *location };
    location.ty = xr::StructureType::SPACE_LOCATION;
    let identity = pose_from_msg(PoseMsg::IDENTITY);
    let (flags, pose) = match (space, base) {
        (Some(SpaceKind::Action), _) | (_, Some(SpaceKind::Action)) => {
            (xr::SpaceLocationFlags::EMPTY, identity)
        }
        (Some(SpaceKind::Reference(a)), Some(SpaceKind::Reference(b))) if a == b => (
            xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID,
            identity,
        ),
        (Some(SpaceKind::Reference(xr::ReferenceSpaceType::VIEW)), Some(_)) => (
            xr::SpaceLocationFlags::ORIENTATION_VALID
                | xr::SpaceLocationFlags::POSITION_VALID
                | xr::SpaceLocationFlags::ORIENTATION_TRACKED
                | xr::SpaceLocationFlags::POSITION_TRACKED,
            pose_from_msg(head),
        ),
        _ => (
            xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID,
            identity,
        ),
    };
    location.location_flags = flags;
    location.pose = pose;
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
    let depth = info.usage_flags.contains(xr::SwapchainUsageFlags::DEPTH_STENCIL_ATTACHMENT)
        && !info
            .usage_flags
            .contains(xr::SwapchainUsageFlags::COLOR_ATTACHMENT);
    let created = with_runtime(|runtime| {
        let Some(session) = runtime.session.as_ref() else {
            return Err("no session".to_string());
        };
        let compositor = runtime.link.compositor();
        session.device.create_images(
            info.width,
            info.height,
            info.format,
            info.sample_count,
            info.array_size,
            info.mip_count,
            depth,
            &compositor,
        )
    });
    let images = match created {
        Ok(Ok(images)) => images,
        Ok(Err(error)) => {
            eprintln!("ALVR OpenXR swapchain: {error}");
            return xr::Result::ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED;
        }
        Err(error) => return error,
    };
    let id = with_runtime(|runtime| {
        let id = runtime.alloc_id();
        let width = images.first().map(|image| image.width).unwrap_or(info.width);
        let height = images.first().map(|image| image.height).unwrap_or(info.height);
        runtime.swapchains.insert(
            id,
            SwapchainRec {
                images,
                acquired: VecDeque::new(),
                last_released: None,
                width,
                height,
            },
        );
        id
    })
    .unwrap_or(0);
    if id == 0 {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    unsafe { *swapchain = xr::Swapchain::from_raw(id) };
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_destroy_swapchain(swapchain: xr::Swapchain) -> xr::Result {
    with_runtime(|runtime| {
        runtime.swapchains.remove(&swapchain.into_raw());
        xr::Result::SUCCESS
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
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
        runtime
            .swapchains
            .get(&swapchain.into_raw())
            .map(|chain| {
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
        let next = (0..chain.images.len() as u32).find(|candidate| {
            !chain.acquired.contains(candidate) && chain.last_released != Some(*candidate)
        });
        let Some(next) = next.or_else(|| {
            (0..chain.images.len() as u32).find(|candidate| !chain.acquired.contains(candidate))
        }) else {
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
    let timeout_ms = if timeout_ns >= xr::Duration::INFINITE.as_nanos() {
        u32::MAX
    } else {
        (timeout_ns / 1_000_000).clamp(0, u32::MAX as i64) as u32
    };
    with_runtime(|runtime| {
        let Some(chain) = runtime.swapchains.get(&swapchain.into_raw()) else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        let Some(index) = chain.acquired.back().copied() else {
            return xr::Result::ERROR_CALL_ORDER_INVALID;
        };
        if chain.images[index as usize].acquire(timeout_ms) {
            xr::Result::SUCCESS
        } else {
            xr::Result::TIMEOUT_EXPIRED
        }
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_release_swapchain_image(
    swapchain: xr::Swapchain,
    _info: *const xr::SwapchainImageReleaseInfo,
) -> xr::Result {
    with_runtime(|runtime| {
        let Some(chain) = runtime.swapchains.get_mut(&swapchain.into_raw()) else {
            return xr::Result::ERROR_HANDLE_INVALID;
        };
        let Some(index) = chain.acquired.pop_front() else {
            return xr::Result::ERROR_CALL_ORDER_INVALID;
        };
        chain.images[index as usize].release_for_compositor();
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
    let paced = with_runtime(|runtime| runtime.link.wait_frame());
    let Ok(Ok(paced)) = paced else {
        return xr::Result::ERROR_RUNTIME_FAILURE;
    };
    let time = with_runtime(|runtime| {
        let now = runtime.qpc_to_time(qpc_now());
        now + paced.latency_ns.max(0)
    })
    .unwrap_or(0);
    let frame_state = unsafe { &mut *state };
    frame_state.ty = xr::StructureType::FRAME_STATE;
    frame_state.predicted_display_time = xr::Time::from_nanos(time);
    frame_state.predicted_display_period = xr::Duration::from_nanos(paced.period_ns.max(1));
    frame_state.should_render = if paced.should_render {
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
        if runtime.session.as_ref().is_some_and(|session| session.running) {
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
    let layer = unsafe { *info.layers };
    if layer.is_null() {
        return xr::Result::ERROR_LAYER_INVALID;
    }
    let header = unsafe { &*layer };
    if header.ty != xr::StructureType::COMPOSITION_LAYER_PROJECTION {
        // Quad layers arrive with real games. The first slice encodes the projection layer only.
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
    let submit = with_runtime(|runtime| {
        runtime.session.as_ref()?.device.flush();
        runtime.refresh_head();
        let left_chain = runtime.swapchains.get(&left.sub_image.swapchain.into_raw())?;
        let right_chain = runtime.swapchains.get(&right.sub_image.swapchain.into_raw())?;
        let left_index = left_chain.last_released?;
        let right_index = right_chain.last_released?;
        let left_image = &left_chain.images[left_index as usize];
        let right_image = &right_chain.images[right_index as usize];
        Some(Submit {
            time_ns: info.display_time.as_nanos(),
            left_handle: left_image.remote_handle(),
            right_handle: right_image.remote_handle(),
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
            left_bounds: uv_bounds(left.sub_image.image_rect, left_chain.width, left_chain.height),
            right_bounds: uv_bounds(
                right.sub_image.image_rect,
                right_chain.width,
                right_chain.height,
            ),
            pose: runtime.head,
        })
    });
    let Ok(Some(submit)) = submit else {
        return xr::Result::ERROR_LAYER_INVALID;
    };
    match with_runtime(|runtime| runtime.link.submit(&submit)) {
        Ok(Ok(true)) => xr::Result::SUCCESS,
        Ok(Ok(false)) => {
            eprintln!("ALVR OpenXR: compositor dropped a frame");
            xr::Result::SUCCESS
        }
        Ok(Err(error)) => {
            eprintln!("ALVR OpenXR: submit failed: {error}");
            xr::Result::ERROR_RUNTIME_FAILURE
        }
        Err(error) => error,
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
    let Ok(text) = (unsafe { CStr::from_ptr(string) }.to_str()) else {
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
    let Some(text) = (with_runtime(|runtime| runtime.paths.get(&path.into_raw()).cloned())
        .ok()
        .flatten())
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
    _info: *const xr::InteractionProfileSuggestedBinding,
) -> xr::Result {
    if instance.into_raw() != INSTANCE_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    xr::Result::SUCCESS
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
            xr::Result::SUCCESS
        }
    })
    .unwrap_or(xr::Result::ERROR_HANDLE_INVALID)
}

unsafe extern "system" fn xr_get_current_interaction_profile(
    session: xr::Session,
    _top_level: xr::Path,
    state: *mut xr::InteractionProfileState,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::INTERACTION_PROFILE_STATE;
    state.interaction_profile = xr::Path::NULL;
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_sync_actions(
    session: xr::Session,
    _info: *const xr::ActionsSyncInfo,
) -> xr::Result {
    if session.into_raw() != SESSION_ID {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_action_state_boolean(
    session: xr::Session,
    _info: *const xr::ActionStateGetInfo,
    state: *mut xr::ActionStateBoolean,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_BOOLEAN;
    state.current_state = xr::FALSE;
    state.is_active = xr::FALSE;
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_action_state_float(
    session: xr::Session,
    _info: *const xr::ActionStateGetInfo,
    state: *mut xr::ActionStateFloat,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_FLOAT;
    state.current_state = 0.0;
    state.is_active = xr::FALSE;
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_action_state_vector2f(
    session: xr::Session,
    _info: *const xr::ActionStateGetInfo,
    state: *mut xr::ActionStateVector2f,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_VECTOR2F;
    state.current_state = xr::Vector2f { x: 0.0, y: 0.0 };
    state.is_active = xr::FALSE;
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_get_action_state_pose(
    session: xr::Session,
    _info: *const xr::ActionStateGetInfo,
    state: *mut xr::ActionStatePose,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || state.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let state = unsafe { &mut *state };
    state.ty = xr::StructureType::ACTION_STATE_POSE;
    state.is_active = xr::FALSE;
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_enumerate_bound_sources_for_action(
    session: xr::Session,
    _info: *const xr::BoundSourcesForActionEnumerateInfo,
    _capacity: u32,
    count: *mut u32,
    _sources: *mut xr::Path,
) -> xr::Result {
    if session.into_raw() != SESSION_ID || count.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    unsafe { *count = 0 };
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
    let name = "ALVR";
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
    _info: *const xr::HapticActionInfo,
    _haptic: *const xr::HapticBaseHeader,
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
    if instance.into_raw() != INSTANCE_ID || system_id.into_raw() != 1 || requirements.is_null()
    {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let luid = with_runtime(|runtime| runtime.link.ack.adapter_luid).unwrap_or(0);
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
