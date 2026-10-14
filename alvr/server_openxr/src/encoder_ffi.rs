#![cfg(windows)]

use crate::settings_bridge::bindings;
use alvr_common::{Pose, ViewParams};
use alvr_server_core::ServerCoreContext;
use alvr_session::CodecType;
use std::{
    collections::VecDeque,
    ffi::{CStr, c_char},
    sync::LazyLock,
    time::Duration,
};

pub static CONTEXT: LazyLock<alvr_common::parking_lot::RwLock<Option<ServerCoreContext>>> =
    LazyLock::new(|| alvr_common::parking_lot::RwLock::new(None));

pub static LOCAL_VIEW_PARAMS: LazyLock<alvr_common::parking_lot::RwLock<[ViewParams; 2]>> =
    LazyLock::new(|| alvr_common::parking_lot::RwLock::new([ViewParams::DUMMY; 2]));

pub static HEAD_POSE: LazyLock<alvr_common::parking_lot::Mutex<Pose>> =
    LazyLock::new(|| alvr_common::parking_lot::Mutex::new(Pose::IDENTITY));

pub static HEAD_POSE_QUEUE: LazyLock<alvr_common::parking_lot::Mutex<VecDeque<(Duration, Pose)>>> =
    LazyLock::new(|| alvr_common::parking_lot::Mutex::new(VecDeque::new()));

static SHADERS_READY: std::sync::Once = std::sync::Once::new();

static FRAME_RENDER_VS_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/FrameRenderVS.cso");
static FRAME_RENDER_PS_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/FrameRenderPS.cso");
static QUAD_SHADER_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/QuadVertexShader.cso");
static COMPRESS_AXIS_ALIGNED_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/CompressAxisAlignedPixelShader.cso");
static COLOR_CORRECTION_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/ColorCorrectionPixelShader.cso");
static RGBTOYUV420_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/rgbtoyuv420.cso");

#[unsafe(no_mangle)]
pub static mut FRAME_RENDER_VS_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut FRAME_RENDER_VS_CSO_LEN: u32 = 0;
#[unsafe(no_mangle)]
pub static mut FRAME_RENDER_PS_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut FRAME_RENDER_PS_CSO_LEN: u32 = 0;
#[unsafe(no_mangle)]
pub static mut QUAD_SHADER_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut QUAD_SHADER_CSO_LEN: u32 = 0;
#[unsafe(no_mangle)]
pub static mut COMPRESS_AXIS_ALIGNED_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut COMPRESS_AXIS_ALIGNED_CSO_LEN: u32 = 0;
#[unsafe(no_mangle)]
pub static mut COLOR_CORRECTION_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut COLOR_CORRECTION_CSO_LEN: u32 = 0;
#[unsafe(no_mangle)]
pub static mut RGBTOYUV420_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut RGBTOYUV420_CSO_LEN: u32 = 0;

#[unsafe(no_mangle)]
pub static mut g_sessionPath: *const c_char = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut g_driverRootDir: *const c_char = std::ptr::null();

pub fn prepare_native(session_path: &str, driver_root: &str) {
    SHADERS_READY.call_once(|| unsafe {
        FRAME_RENDER_VS_CSO_PTR = FRAME_RENDER_VS_CSO.as_ptr();
        FRAME_RENDER_VS_CSO_LEN = FRAME_RENDER_VS_CSO.len() as u32;
        FRAME_RENDER_PS_CSO_PTR = FRAME_RENDER_PS_CSO.as_ptr();
        FRAME_RENDER_PS_CSO_LEN = FRAME_RENDER_PS_CSO.len() as u32;
        QUAD_SHADER_CSO_PTR = QUAD_SHADER_CSO.as_ptr();
        QUAD_SHADER_CSO_LEN = QUAD_SHADER_CSO.len() as u32;
        COMPRESS_AXIS_ALIGNED_CSO_PTR = COMPRESS_AXIS_ALIGNED_CSO.as_ptr();
        COMPRESS_AXIS_ALIGNED_CSO_LEN = COMPRESS_AXIS_ALIGNED_CSO.len() as u32;
        COLOR_CORRECTION_CSO_PTR = COLOR_CORRECTION_CSO.as_ptr();
        COLOR_CORRECTION_CSO_LEN = COLOR_CORRECTION_CSO.len() as u32;
        RGBTOYUV420_CSO_PTR = RGBTOYUV420_CSO.as_ptr();
        RGBTOYUV420_CSO_LEN = RGBTOYUV420_CSO.len() as u32;
    });
    let session = std::ffi::CString::new(session_path).unwrap();
    let root = std::ffi::CString::new(driver_root).unwrap();
    unsafe {
        g_sessionPath = session.into_raw();
        g_driverRootDir = root.into_raw();
    }
}

unsafe extern "C" {
    fn alvr_openxr_settings_size() -> u32;
    fn alvr_openxr_encoder_init(settings: *const bindings::Settings, out_luid: *mut u64) -> bool;
    fn alvr_openxr_encoder_shutdown();
    fn alvr_openxr_encoder_insert_idr();
    pub fn alvr_openxr_encoder_submit(
        left_handle: u64,
        right_handle: u64,
        left_fov: *const f32,
        right_fov: *const f32,
        left_bounds: *const f32,
        right_bounds: *const f32,
        head_pose: *const f32,
        presentation_time: u64,
        target_timestamp_ns: u64,
    ) -> bool;
}

pub fn start_encoder(settings: &bindings::Settings) -> Option<u64> {
    let native = unsafe { alvr_openxr_settings_size() } as usize;
    let rust = std::mem::size_of::<bindings::Settings>();
    if native != rust {
        eprintln!(
            "ALVR OpenXR: Settings layout mismatch (C++ {native} bytes, Rust {rust} bytes); encoder disabled"
        );
        return None;
    }
    let mut luid = 0u64;
    let ok = unsafe { alvr_openxr_encoder_init(settings, &mut luid) };
    if !ok {
        eprintln!("ALVR OpenXR: encoder failed to start");
        return None;
    }
    Some(luid)
}

pub fn stop_encoder() {
    unsafe { alvr_openxr_encoder_shutdown() };
}

pub fn request_idr() {
    unsafe { alvr_openxr_encoder_insert_idr() };
}

#[unsafe(no_mangle)]
extern "C" fn RequestIDR() {
    request_idr();
}

pub fn remember_pose(timestamp_ns: u64, pose: Pose) {
    let mut queue = HEAD_POSE_QUEUE.lock();
    queue.push_back((Duration::from_nanos(timestamp_ns), pose));
    while queue.len() > 360 {
        queue.pop_front();
    }
}

fn c_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
}

#[unsafe(no_mangle)]
extern "C" fn LogError(string_ptr: *const c_char) {
    eprintln!("ALVR OpenXR error: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogWarn(string_ptr: *const c_char) {
    eprintln!("ALVR OpenXR warn: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogInfo(string_ptr: *const c_char) {
    eprintln!("ALVR OpenXR: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogDebug(string_ptr: *const c_char) {
    eprintln!("ALVR OpenXR debug: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogEncoder(string_ptr: *const c_char) {
    eprintln!("ALVR OpenXR encoder: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogPeriodically(_tag: *const c_char, string_ptr: *const c_char) {
    eprintln!("ALVR OpenXR: {}", c_string(string_ptr));
}

#[unsafe(no_mangle)]
extern "C" fn SetVideoConfigNals(buffer_ptr: *const u8, len: i32, codec: i32) {
    if buffer_ptr.is_null() || len < 0 {
        return;
    }
    let codec = match codec {
        0 => CodecType::H264,
        1 => CodecType::Hevc,
        3 => CodecType::Pyrowave,
        _ => CodecType::AV1,
    };
    let buffer = unsafe { std::slice::from_raw_parts(buffer_ptr, len as usize) }.to_vec();
    if let Some(context) = &*CONTEXT.read() {
        context.set_video_config_nals(buffer, codec);
    }
}

#[unsafe(no_mangle)]
extern "C" fn VideoSend(timestamp_ns: u64, buffer_ptr: *mut u8, len: i32, is_idr: bool) {
    if buffer_ptr.is_null() || len < 0 {
        return;
    }
    let Some(context) = &*CONTEXT.read() else {
        return;
    };
    let timestamp = Duration::from_nanos(timestamp_ns);
    let Some(head_pose) = HEAD_POSE_QUEUE
        .lock()
        .iter()
        .find_map(|(ts, pose)| (*ts == timestamp).then_some(*pose))
    else {
        eprintln!("ALVR OpenXR: dropping encoded frame without a pose");
        return;
    };
    let local = *LOCAL_VIEW_PARAMS.read();
    let global_view_params = [
        ViewParams {
            pose: head_pose * local[0].pose,
            fov: local[0].fov,
        },
        ViewParams {
            pose: head_pose * local[1].pose,
            fov: local[1].fov,
        },
    ];
    let buffer = unsafe { std::slice::from_raw_parts(buffer_ptr, len as usize) }.to_vec();
    context.send_video_nal(timestamp, global_view_params, None, is_idr, buffer);
}

#[unsafe(no_mangle)]
extern "C" fn HapticsSend(_path: u64, _duration_s: f32, _frequency: f32, _amplitude: f32) {}

#[unsafe(no_mangle)]
extern "C" fn ShutdownRuntime() {}

#[unsafe(no_mangle)]
extern "C" fn PathStringToHash(path: *const c_char) -> u64 {
    alvr_common::hash_string(&c_string(path))
}

#[unsafe(no_mangle)]
extern "C" fn ReportPresent(_timestamp_ns: u64, _offset_ns: u64) {}

#[unsafe(no_mangle)]
extern "C" fn ReportComposed(timestamp_ns: u64, offset_ns: u64) {
    if let Some(context) = &*CONTEXT.read() {
        context.report_composed(
            Duration::from_nanos(timestamp_ns),
            Duration::from_nanos(offset_ns),
        );
    }
}

#[unsafe(no_mangle)]
extern "C" fn GetDynamicEncoderParams() -> bindings::FfiDynamicEncoderParams {
    if let Some(context) = &*CONTEXT.read()
        && let Some(params) = context.get_dynamic_encoder_params()
    {
        bindings::FfiDynamicEncoderParams {
            updated: 1,
            bitrate_bps: params.bitrate_bps as u64,
            framerate: params.framerate,
        }
    } else {
        bindings::FfiDynamicEncoderParams::default()
    }
}

#[unsafe(no_mangle)]
extern "C" fn GetColorCorrection() -> bindings::FfiColorCorrection {
    if let Some(config) = alvr_server_core::color_correction_config() {
        bindings::FfiColorCorrection {
            enabled: 1,
            brightness: config.brightness,
            contrast: config.contrast,
            saturation: config.saturation,
            gamma: config.gamma.max(0.05),
            sharpening: config.sharpening,
            red: config.red,
            green: config.green,
            blue: config.blue,
        }
    } else {
        bindings::FfiColorCorrection {
            enabled: 0,
            brightness: 0.0,
            contrast: 0.0,
            saturation: 0.0,
            gamma: 1.0,
            sharpening: 0.0,
            red: 1.0,
            green: 1.0,
            blue: 1.0,
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn GetEyeTrackedFoveationCenters(_timestamp_ns: u64) -> bindings::FfiFoveationCenters {
    bindings::FfiFoveationCenters::default()
}

#[unsafe(no_mangle)]
extern "C" fn ReportEncoderFoveationCenters(
    _timestamp_ns: u64,
    _left_x: f32,
    _left_y: f32,
    _right_x: f32,
    _right_y: f32,
) {
}

#[unsafe(no_mangle)]
extern "C" fn GetSerialNumber(_device_id: u64, out_string: *mut c_char) -> u64 {
    if !out_string.is_null() {
        unsafe { *out_string = 0 };
    }
    0
}

#[unsafe(no_mangle)]
extern "C" fn SetOpenvrProps(_instance: *mut std::ffi::c_void, _device_id: u64) {}
#[unsafe(no_mangle)]
extern "C" fn RegisterButtons(_instance: *mut std::ffi::c_void, _device_id: u64) {}
#[unsafe(no_mangle)]
extern "C" fn WaitForVSync() {
    std::thread::sleep(Duration::from_millis(8));
}
#[unsafe(no_mangle)]
extern "C" fn StartVsyncAnnouncer() {}
#[unsafe(no_mangle)]
extern "C" fn StopVsyncAnnouncer() {}
#[unsafe(no_mangle)]
extern "C" fn PaceAfterPresent(_throttle_frames: u32) {}
#[unsafe(no_mangle)]
extern "C" fn TakeSkippedVsyncs() -> u32 {
    0
}
#[unsafe(no_mangle)]
extern "C" fn DriverReadyIdle(_set_default_chaperone: bool) {}

pub fn pose_from_glam(pose: Pose) -> [f32; 7] {
    [
        pose.position.x,
        pose.position.y,
        pose.position.z,
        pose.orientation.x,
        pose.orientation.y,
        pose.orientation.z,
        pose.orientation.w,
    ]
}
