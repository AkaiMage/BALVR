#![cfg(windows)]

use crate::settings_bridge::bindings;
use balvr_common::{BalvrFoveatedEncodingParams, Pose, ViewParams};
use balvr_session::CodecType;
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::{CStr, c_char},
    sync::{Arc, LazyLock},
    time::Duration,
};

pub static LOCAL_VIEW_PARAMS: LazyLock<balvr_common::parking_lot::RwLock<[ViewParams; 2]>> =
    LazyLock::new(|| balvr_common::parking_lot::RwLock::new([ViewParams::DUMMY; 2]));

pub static HEAD_POSE: LazyLock<balvr_common::parking_lot::Mutex<Pose>> =
    LazyLock::new(|| balvr_common::parking_lot::Mutex::new(Pose::IDENTITY));

pub static HEAD_POSE_QUEUE: LazyLock<balvr_common::parking_lot::Mutex<VecDeque<(Duration, Pose)>>> =
    LazyLock::new(|| balvr_common::parking_lot::Mutex::new(VecDeque::new()));

static FOVEATION_CENTERS: LazyLock<
    balvr_common::parking_lot::Mutex<VecDeque<(u64, [[f32; 2]; 2])>>,
> = LazyLock::new(|| balvr_common::parking_lot::Mutex::new(VecDeque::new()));

// Eye-tracked centers the driver computed for each tracking stamp, which is also the frame's
// target timestamp. FFR asks for them by that timestamp before compressing the frame.
static EYE_TRACKED_CENTERS: LazyLock<
    balvr_common::parking_lot::Mutex<VecDeque<(u64, [[f32; 2]; 2])>>,
> = LazyLock::new(|| balvr_common::parking_lot::Mutex::new(VecDeque::new()));

static SHADERS_READY: std::sync::Once = std::sync::Once::new();

/// Where desktop stream output goes. Encoders call the output callbacks on the capture thread
/// while a desktop stream is current; VR output never reaches this.
pub trait DesktopSink: Send + Sync {
    fn video(
        &self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        foveation_center: Option<[f32; 2]>,
        nal: Vec<u8>,
    );
    fn decoder_config(&self, stream: u8, codec: CodecType, config_nal: Vec<u8>);
}

static DESKTOP_SINK: LazyLock<balvr_common::parking_lot::Mutex<Option<Arc<dyn DesktopSink>>>> =
    LazyLock::new(|| balvr_common::parking_lot::Mutex::new(None));

pub fn set_desktop_sink(sink: Option<Arc<dyn DesktopSink>>) {
    *DESKTOP_SINK.lock() = sink;
}

fn desktop_sink() -> Option<Arc<dyn DesktopSink>> {
    DESKTOP_SINK.lock().clone()
}

/// Bitrate and rate one desktop stream is meant to encode at, and what its encoder was given.
#[derive(Default)]
struct DesktopStreamRate {
    target: (u64, f32),
    /// None until the stream's current encoder got anything.
    sent: Option<(u64, f32)>,
}

static DESKTOP_RATES: LazyLock<
    balvr_common::parking_lot::Mutex<BTreeMap<u8, DesktopStreamRate>>,
> = LazyLock::new(|| balvr_common::parking_lot::Mutex::new(BTreeMap::new()));

/// Parameter sets (SPS and PPS, with VPS for HEVC) taken off the front of a desktop stream's
/// frame, put back by `VideoSend` for that frame. A key frame that carries its own lets the
/// headset's decoder follow a size change in place, as it follows the stream's first one.
static DESKTOP_PARAMETER_SETS: LazyLock<balvr_common::parking_lot::Mutex<BTreeMap<u8, Vec<u8>>>> =
    LazyLock::new(|| balvr_common::parking_lot::Mutex::new(BTreeMap::new()));

/// The desktop stream whose encoder is running on this thread.
fn current_desktop_stream() -> Option<u8> {
    u8::try_from(unsafe { balvr_desktop_current_stream() }).ok()
}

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
static RGB_TO_NV12_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/RgbToNv12PixelShader.cso");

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
pub static mut RGB_TO_NV12_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut RGB_TO_NV12_CSO_LEN: u32 = 0;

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
        RGB_TO_NV12_CSO_PTR = RGB_TO_NV12_CSO.as_ptr();
        RGB_TO_NV12_CSO_LEN = RGB_TO_NV12_CSO.len() as u32;
    });
    let session = std::ffi::CString::new(session_path).unwrap();
    let root = std::ffi::CString::new(driver_root).unwrap();
    unsafe {
        g_sessionPath = session.into_raw();
        g_driverRootDir = root.into_raw();
    }
}

// Native libs from build.rs are recorded on the runtime rlib. This binary never references that
// rlib, so rustc drops them. Name the encoder and the libraries it calls into right here.
#[link(name = "balvr_openxr_encode", kind = "static")]
#[link(name = "vpl")]
#[link(name = "pyrowave-shared", kind = "dylib")]
#[link(name = "d3d11")]
#[link(name = "dxgi")]
#[link(name = "d3dcompiler")]
#[link(name = "dxguid")]
#[link(name = "windowscodecs")]
#[link(name = "ole32")]
#[link(name = "rpcrt4")]
unsafe extern "C" {
    fn balvr_openxr_settings_size() -> u32;
    fn balvr_openxr_device_init(settings: *const bindings::Settings, out_luid: *mut u64) -> bool;
    fn balvr_openxr_encoder_init(settings: *const bindings::Settings, out_luid: *mut u64) -> bool;
    fn balvr_openxr_encoder_shutdown();
    fn balvr_openxr_encoder_insert_idr();
    pub fn balvr_openxr_encoder_submit(
        left_handle: u64,
        right_handle: u64,
        left_slice: u32,
        right_slice: u32,
        left_fov: *const f32,
        right_fov: *const f32,
        left_bounds: *const f32,
        right_bounds: *const f32,
        head_pose: *const f32,
        presentation_time: u64,
        target_timestamp_ns: u64,
    ) -> bool;
    fn balvr_desktop_device_init(adapter_index: u32) -> bool;
    fn balvr_desktop_shutdown();
    fn balvr_desktop_outputs(out: *mut DesktopOutputDesc, capacity: u32) -> u32;
    fn balvr_desktop_session_create(
        settings: *const bindings::Settings,
        stream: u8,
        foveation: *const DesktopFoveation,
    ) -> *mut DesktopEncodeSession;
    fn balvr_desktop_session_destroy(session: *mut DesktopEncodeSession);
    fn balvr_desktop_session_insert_idr(session: *mut DesktopEncodeSession);
    fn balvr_desktop_session_set_foveation_center(
        session: *mut DesktopEncodeSession,
        shift_x: f32,
        shift_y: f32,
    );
    fn balvr_desktop_frame_foveation_center(
        timestamp_ns: u64,
        shift_x: *mut f32,
        shift_y: *mut f32,
    ) -> bool;
    fn balvr_desktop_current_stream() -> i32;
    fn balvr_desktop_current_insert_idr();
    fn balvr_desktop_encode(
        sessions: *const *mut DesktopEncodeSession,
        session_count: u32,
        regions: *const DesktopRegion,
        region_count: u32,
        timestamp_ns: u64,
        encoded: *mut u32,
    ) -> bool;
    fn balvr_desktop_watch_window(hwnd: u64);
    fn balvr_desktop_wait_frame(timeout_us: u32) -> bool;
    fn balvr_desktop_video_open(path: *const u16, adapter_index: u32) -> u32;
    fn balvr_desktop_video_close(id: u32);
    fn balvr_desktop_video_play(id: u32) -> bool;
    fn balvr_desktop_video_pause(id: u32) -> bool;
    fn balvr_desktop_video_seek(id: u32, seconds: f64) -> bool;
    fn balvr_desktop_video_volume(id: u32, volume: f32) -> bool;
    fn balvr_desktop_video_status(id: u32, out: *mut DesktopVideoStatus) -> bool;
}

/// C++ `DesktopEncodeSession`: one desktop stream's composition pass and encoder.
#[repr(C)]
struct DesktopEncodeSession {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DesktopOutputDesc {
    pub index: u32,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// One source drawn into one desktop stream's picture.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesktopRegion {
    /// Index of the stream's encoder in the encoders passed to `encode_desktop_frame`.
    pub encoder: u32,
    /// `DESKTOP_MONITOR` with `id` the output index, `DESKTOP_WINDOW` with `id` the HWND, or
    /// `DESKTOP_VIDEO` with `id` an open video. A window is its own capture, so one covered by
    /// another window still shows its contents.
    pub kind: u32,
    pub id: u64,
    /// Where the source sits in the stream's picture: [u0, v0, u1, v1], origin top left.
    pub picture: [f32; 4],
}

pub const DESKTOP_MONITOR: u32 = 0;
pub const DESKTOP_WINDOW: u32 = 1;
pub const DESKTOP_VIDEO: u32 = 2;

pub fn desktop_outputs() -> Vec<DesktopOutputDesc> {
    let mut outputs = vec![DesktopOutputDesc::default(); 16];
    let count = unsafe { balvr_desktop_outputs(outputs.as_mut_ptr(), outputs.len() as u32) };
    outputs.truncate(count as usize);
    outputs
}

/// Opens the desktop streamer's D3D11 device on `adapter_index`, or the first adapter.
pub fn init_desktop_device(adapter_index: u32) -> bool {
    unsafe { balvr_desktop_device_init(adapter_index) }
}

/// Drops the captures and the device. Every `DesktopEncoder` must be dropped first.
pub fn shutdown_desktop() {
    DESKTOP_RATES.lock().clear();
    unsafe { balvr_desktop_shutdown() };
}

/// C++ `DesktopVideoStatus`: where one open video's playback is.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DesktopVideoStatus {
    /// Seconds; 0 while unknown or for an endless stream.
    pub duration: f64,
    pub position: f64,
    /// 0..1.
    pub volume: f32,
    /// Native picture size, 0 x 0 until the player knows it.
    pub width: u32,
    pub height: u32,
    pub playing: u32,
    pub ended: u32,
    /// 0, or why the file cannot play: an HRESULT, else a media engine error code.
    pub error: i32,
}

/// Starts playing `path` on the desktop device, opening that device on `adapter_index` when no
/// capture runs. Its audio plays on the PC's default output device. The id of the new video, or
/// `None` when no player could be made.
pub fn open_desktop_video(path: &std::path::Path, adapter_index: u32) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let id = unsafe { balvr_desktop_video_open(wide.as_ptr(), adapter_index) };
    (id != 0).then_some(id)
}

/// Stops and forgets an open video. Its frames stay valid for a capture already using them.
pub fn close_desktop_video(id: u32) {
    unsafe { balvr_desktop_video_close(id) };
}

/// False for a video that is not open or refused the call.
pub fn play_desktop_video(id: u32) -> bool {
    unsafe { balvr_desktop_video_play(id) }
}

pub fn pause_desktop_video(id: u32) -> bool {
    unsafe { balvr_desktop_video_pause(id) }
}

/// To `seconds` from the start.
pub fn seek_desktop_video(id: u32, seconds: f64) -> bool {
    unsafe { balvr_desktop_video_seek(id, seconds) }
}

/// 0..1.
pub fn set_desktop_video_volume(id: u32, volume: f32) -> bool {
    unsafe { balvr_desktop_video_volume(id, volume) }
}

/// `None` for a video that is not open.
pub fn desktop_video_status(id: u32) -> Option<DesktopVideoStatus> {
    let mut status = DesktopVideoStatus::default();
    unsafe { balvr_desktop_video_status(id, &mut status) }.then_some(status)
}

/// C++ `DesktopFoveation`: how a session squeezes its picture before encoding.
#[repr(C)]
struct DesktopFoveation {
    /// The whole encoded picture: the views laid out, each one view's encoded size.
    encoded_width: u32,
    encoded_height: u32,
    view_ratio: [f32; 2],
    center_size: [f32; 2],
    edge_ratio: [f32; 2],
    center_shift: [f32; 2],
    views: [u32; 2],
}

/// One desktop stream's encoder, at the picture size and rate in the settings it was built with.
pub struct DesktopEncoder {
    session: *mut DesktopEncodeSession,
    stream: u8,
}

impl DesktopEncoder {
    /// `settings` holds this stream's picture: `m_renderWidth`×`m_renderHeight` at `m_refreshRate`.
    /// With `foveation`, one view's squeeze, the picture's `views` are each squeezed alike and
    /// laid out the same way in the encoded picture.
    pub fn new(
        settings: &bindings::Settings,
        stream: u8,
        foveation: Option<&BalvrFoveatedEncodingParams>,
        views: [u8; 2],
    ) -> Option<Self> {
        if !settings_layout_matches() {
            return None;
        }
        let views = views.map(|count| u32::from(count.max(1)));
        let foveation = foveation.map(|params| DesktopFoveation {
            encoded_width: params.encoded_view_resolution[0] * views[0],
            encoded_height: params.encoded_view_resolution[1] * views[1],
            view_ratio: params.view_ratio,
            center_size: params.center_size,
            edge_ratio: params.edge_ratio,
            center_shift: params.center_shifts[0],
            views,
        });
        // A new encoder starts at its default bitrate until it is given one.
        DESKTOP_RATES.lock().entry(stream).or_default().sent = None;
        let session = unsafe {
            balvr_desktop_session_create(
                settings,
                stream,
                foveation.as_ref().map_or(std::ptr::null(), |foveation| foveation),
            )
        };
        (!session.is_null()).then_some(Self { session, stream })
    }

    pub fn stream(&self) -> u8 {
        self.stream
    }

    pub fn request_idr(&self) {
        unsafe { balvr_desktop_session_insert_idr(self.session) };
    }

    /// Moves the full-resolution region of a foveated stream: the aligned center shift per axis.
    /// The next frames are encoded with it, even of a still picture.
    pub fn set_foveation_center(&self, shift: [f32; 2]) {
        unsafe { balvr_desktop_session_set_foveation_center(self.session, shift[0], shift[1]) };
    }
}

impl Drop for DesktopEncoder {
    fn drop(&mut self) {
        unsafe { balvr_desktop_session_destroy(self.session) };
    }
}

/// Bitrate and rate `stream`'s encoder should run at. Each encoder is handed a change once.
pub fn set_desktop_stream_rate(stream: u8, bitrate_bps: u64, framerate: f32) {
    DESKTOP_RATES.lock().entry(stream).or_default().target = (bitrate_bps, framerate);
}

/// What one desktop encode call did.
pub struct DesktopEncodeOutcome {
    /// Every stream had a picture.
    pub every_stream: bool,
    /// Streams handed to their encoder. One whose sources did not change is skipped.
    pub encoded: u32,
}

/// Captures the sources once, then composes and encodes every encoder's picture. Output reaches
/// the desktop sink before this returns.
pub fn encode_desktop_frame(
    encoders: &[&DesktopEncoder],
    regions: &[DesktopRegion],
    timestamp_ns: u64,
) -> DesktopEncodeOutcome {
    if encoders.is_empty() {
        return DesktopEncodeOutcome {
            every_stream: false,
            encoded: 0,
        };
    }
    let sessions: Vec<*mut DesktopEncodeSession> =
        encoders.iter().map(|encoder| encoder.session).collect();
    let mut encoded = 0;
    let every_stream = unsafe {
        balvr_desktop_encode(
            sessions.as_ptr(),
            sessions.len() as u32,
            regions.as_ptr(),
            regions.len() as u32,
            timestamp_ns,
            &mut encoded,
        )
    };
    DesktopEncodeOutcome {
        every_stream,
        encoded,
    }
}

/// The window whose new frames end `wait_desktop_frame`. 0 watches none.
pub fn watch_desktop_window(hwnd: u64) {
    unsafe { balvr_desktop_watch_window(hwnd) };
}

/// Waits until the watched window delivers a frame, at most `timeout`. True when one arrived.
pub fn wait_desktop_frame(timeout: Duration) -> bool {
    let timeout_us = u32::try_from(timeout.as_micros()).unwrap_or(u32::MAX);
    unsafe { balvr_desktop_wait_frame(timeout_us) }
}

fn settings_layout_matches() -> bool {
    let native = unsafe { balvr_openxr_settings_size() } as usize;
    let rust = std::mem::size_of::<bindings::Settings>();
    if native != rust {
        eprintln!(
            "BALVR OpenXR: Settings layout mismatch (C++ {native} bytes, Rust {rust} bytes); encoder disabled"
        );
    }
    native == rust
}

pub fn prepare_device(settings: &bindings::Settings) -> Option<u64> {
    if !settings_layout_matches() {
        return None;
    }
    let mut luid = 0u64;
    let ok = unsafe { balvr_openxr_device_init(settings, &mut luid) };
    if !ok {
        eprintln!("BALVR OpenXR: graphics device failed to start");
        return None;
    }
    Some(luid)
}

pub fn start_encoder(settings: &bindings::Settings) -> Option<u64> {
    if !settings_layout_matches() {
        return None;
    }
    let mut luid = 0u64;
    // New encoders start at the encoder's default bitrate until they are given one.
    DYNAMIC_PARAMS.lock().sent = None;
    let ok = unsafe { balvr_openxr_encoder_init(settings, &mut luid) };
    if !ok {
        eprintln!("BALVR OpenXR: encoder failed to start");
        return None;
    }
    Some(luid)
}

pub fn stop_encoder() {
    unsafe { balvr_openxr_encoder_shutdown() };
}

pub fn request_idr() {
    unsafe { balvr_openxr_encoder_insert_idr() };
}

/// An encoder asks for a key frame: the desktop stream running on this thread, else VR.
#[unsafe(no_mangle)]
extern "C" fn RequestIDR() {
    if current_desktop_stream().is_some() {
        unsafe { balvr_desktop_current_insert_idr() };
    } else {
        request_idr();
    }
}

pub fn remember_pose(timestamp_ns: u64, pose: Pose) {
    let mut queue = HEAD_POSE_QUEUE.lock();
    queue.push_back((Duration::from_nanos(timestamp_ns), pose));
    while queue.len() > 360 {
        queue.pop_front();
    }
}

pub fn remember_eye_tracked_centers(timestamp_ns: u64, centers: [[f32; 2]; 2]) {
    let mut queue = EYE_TRACKED_CENTERS.lock();
    // The game reads several snapshots per frame, most with the same stamp.
    if queue.back().is_some_and(|(ts, _)| *ts == timestamp_ns) {
        return;
    }
    queue.push_back((timestamp_ns, centers));
    while queue.len() > 360 {
        queue.pop_front();
    }
}

fn c_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

#[unsafe(no_mangle)]
extern "C" fn LogError(string_ptr: *const c_char) {
    eprintln!("BALVR OpenXR error: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogWarn(string_ptr: *const c_char) {
    eprintln!("BALVR OpenXR warn: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogInfo(string_ptr: *const c_char) {
    eprintln!("BALVR OpenXR: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogDebug(string_ptr: *const c_char) {
    eprintln!("BALVR OpenXR debug: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogEncoder(string_ptr: *const c_char) {
    eprintln!("BALVR OpenXR encoder: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogPeriodically(_tag: *const c_char, string_ptr: *const c_char) {
    eprintln!("BALVR OpenXR: {}", c_string(string_ptr));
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
    let buffer = unsafe { std::slice::from_raw_parts(buffer_ptr, len as usize) };
    let codec_id = match codec {
        CodecType::H264 => 0,
        CodecType::Hevc => 1,
        CodecType::Pyrowave => 3,
        CodecType::AV1 => 2,
    };
    if let Some(stream) = current_desktop_stream() {
        DESKTOP_PARAMETER_SETS
            .lock()
            .insert(stream, buffer.to_vec());
        if let Some(sink) = desktop_sink() {
            sink.decoder_config(stream, codec, buffer.to_vec());
        }
        return;
    }
    crate::session_link::config_nals(codec_id, buffer);
}

#[unsafe(no_mangle)]
extern "C" fn VideoSend(
    timestamp_ns: u64,
    buffer_ptr: *mut u8,
    len: i32,
    is_idr: bool,
    is_frame_complete: bool,
    eye_index: u8,
) {
    if buffer_ptr.is_null() && len != 0 || len < 0 {
        return;
    }
    let buffer = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(buffer_ptr, len as usize) }
    };
    if let Some(stream) = current_desktop_stream() {
        if let Some(sink) = desktop_sink() {
            // The frame that followed its parameter sets gets them back in front.
            let nal = match DESKTOP_PARAMETER_SETS.lock().remove(&stream) {
                Some(mut parameter_sets) => {
                    parameter_sets.extend_from_slice(buffer);
                    parameter_sets
                }
                None => buffer.to_vec(),
            };
            // The center this frame was squeezed around, for the headset to undo it.
            let mut center = [0.0f32; 2];
            let foveation_center = unsafe {
                balvr_desktop_frame_foveation_center(timestamp_ns, &mut center[0], &mut center[1])
            }
            .then_some(center);
            sink.video(
                stream,
                Duration::from_nanos(timestamp_ns),
                is_idr,
                is_frame_complete,
                foveation_center,
                nal,
            );
        }
        return;
    }
    let timestamp = Duration::from_nanos(timestamp_ns);
    let queue = HEAD_POSE_QUEUE.lock();
    let head_pose = queue
        .iter()
        .find_map(|(ts, pose)| (*ts == timestamp).then_some(*pose))
        .or_else(|| queue.back().map(|(_, pose)| *pose));
    drop(queue);
    let Some(head_pose) = head_pose else {
        eprintln!("BALVR OpenXR: dropping encoded frame without a pose");
        return;
    };
    let centers = FOVEATION_CENTERS
        .lock()
        .iter()
        .rev()
        .find_map(|(ts, centers)| (*ts == timestamp_ns).then_some(*centers));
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

    if !crate::session_link::send_video(
        timestamp_ns,
        is_idr,
        is_frame_complete,
        eye_index,
        global_view_params,
        centers,
        buffer,
    ) {
        eprintln!("BALVR OpenXR: driver session did not take the frame");
    }
}

#[unsafe(no_mangle)]
extern "C" fn InsetVideoSend(
    _timestamp_ns: u64,
    _buffer_ptr: *mut u8,
    _len: i32,
    _left_x: u16,
    _left_y: u16,
    _right_x: u16,
    _right_y: u16,
) {
    // The C++ encoder builds no inset here: Settings::m_fovealInsetSize is 0 in this runtime.
    eprintln!("BALVR OpenXR error: dropping foveal inset, this runtime does not support it");
}

#[unsafe(no_mangle)]
extern "C" fn GetFovealInsetBitrateBps() -> u64 {
    // No inset in this runtime, so it keeps its setting.
    0
}

#[unsafe(no_mangle)]
extern "C" fn HapticsSend(_path: u64, _duration_s: f32, _frequency: f32, _amplitude: f32) {}

#[unsafe(no_mangle)]
extern "C" fn ShutdownRuntime() {}

#[unsafe(no_mangle)]
extern "C" fn PathStringToHash(path: *const c_char) -> u64 {
    balvr_common::hash_string(&c_string(path))
}

#[unsafe(no_mangle)]
extern "C" fn ReportPresent(_timestamp_ns: u64, _offset_ns: u64) {}

#[unsafe(no_mangle)]
extern "C" fn ReportComposed(_timestamp_ns: u64, _offset_ns: u64) {
    // The driver records composed time when it accepts the frame on the shared session.
}

/// Each eye's encoder asks for its parameters on every frame. Applying them reconfigures the
/// encoder's rate control, so a change is handed out once per encoder, like the driver does.
const ENCODERS_PER_FRAME: u8 = 2;

struct DynamicParams {
    /// Last bitrate and frame rate resolved, for when the driver cannot be asked.
    resolved: (u64, f32),
    /// What the encoders were last given. None until the current encoders got anything.
    sent: Option<(u64, f32)>,
    /// Encoders still to be given `sent`.
    pending: u8,
}

static DYNAMIC_PARAMS: balvr_common::parking_lot::Mutex<DynamicParams> =
    balvr_common::parking_lot::Mutex::new(DynamicParams {
        resolved: (0, 0.0),
        sent: None,
        pending: 0,
    });

fn session_bitrate() -> (u64, f32) {
    let settings = balvr_server_core::settings();
    let mbps = match &settings.video.bitrate.mode {
        balvr_session::BitrateMode::ConstantMbps(mbps) => *mbps as f32,
        balvr_session::BitrateMode::Adaptive {
            max_throughput_mbps,
            min_throughput_mbps,
            ..
        } => match max_throughput_mbps {
            balvr_common::settings_schema::Switch::Enabled(max) => *max as f32,
            balvr_common::settings_schema::Switch::Disabled => match min_throughput_mbps {
                balvr_common::settings_schema::Switch::Enabled(min) => *min as f32,
                balvr_common::settings_schema::Switch::Disabled => 100.0,
            },
        },
    };
    (
        (mbps * 1_000_000.0) as u64,
        negotiated_refresh_hz(settings.video.preferred_fps),
    )
}

/// The rate the client agreed to, which can differ from `preferred_fps` when the client does not
/// support it. The driver holds the live value; the persisted init config is the fallback, and
/// the requested rate is the last resort before anything was ever negotiated.
fn negotiated_refresh_hz(requested: f32) -> f32 {
    if let Some(snapshot) = crate::session_link::snapshot()
        && snapshot.refresh_hz > 1.0
    {
        return snapshot.refresh_hz;
    }
    let persisted = balvr_server_core::steamvr_hmd_init_config().refresh_rate;
    if persisted > 1 {
        persisted as f32
    } else {
        requested.max(1.0)
    }
}

#[unsafe(no_mangle)]
extern "C" fn GetDynamicEncoderParams() -> bindings::FfiDynamicEncoderParams {
    if let Some(stream) = current_desktop_stream() {
        return desktop_stream_params(stream);
    }
    let queried = crate::session_link::encoder_params();
    let resolved = queried.unwrap_or_else(|| {
        let cached = DYNAMIC_PARAMS.lock().resolved;
        if cached.0 > 0 {
            cached
        } else {
            session_bitrate()
        }
    });
    if resolved.0 == 0 {
        return bindings::FfiDynamicEncoderParams::default();
    }
    let mut state = DYNAMIC_PARAMS.lock();
    state.resolved = resolved;
    if state.sent != Some(resolved) {
        state.sent = Some(resolved);
        state.pending = ENCODERS_PER_FRAME;
    }
    if state.pending == 0 {
        return bindings::FfiDynamicEncoderParams::default();
    }
    state.pending -= 1;
    bindings::FfiDynamicEncoderParams {
        updated: 1,
        bitrate_bps: resolved.0,
        framerate: resolved.1,
    }
}

/// A desktop stream has one encoder, so a new target is handed out once.
fn desktop_stream_params(stream: u8) -> bindings::FfiDynamicEncoderParams {
    let mut rates = DESKTOP_RATES.lock();
    let Some(rate) = rates.get_mut(&stream) else {
        return bindings::FfiDynamicEncoderParams::default();
    };
    if rate.target.0 == 0 || rate.sent == Some(rate.target) {
        return bindings::FfiDynamicEncoderParams::default();
    }
    rate.sent = Some(rate.target);
    bindings::FfiDynamicEncoderParams {
        updated: 1,
        bitrate_bps: rate.target.0,
        framerate: rate.target.1,
    }
}

#[unsafe(no_mangle)]
extern "C" fn GetColorCorrection() -> bindings::FfiColorCorrection {
    if let Some(config) = balvr_server_core::color_correction_config() {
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
extern "C" fn GetEyeTrackedFoveationCenters(timestamp_ns: u64) -> bindings::FfiFoveationCenters {
    let centers = EYE_TRACKED_CENTERS
        .lock()
        .iter()
        .rev()
        .find_map(|(ts, centers)| (*ts == timestamp_ns).then_some(*centers));
    bindings::FfiFoveationCenters {
        valid: centers.is_some(),
        centerShifts: centers.unwrap_or_default(),
    }
}

#[unsafe(no_mangle)]
extern "C" fn ReportEncoderFoveationCenters(
    timestamp_ns: u64,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
) {
    let mut queue = FOVEATION_CENTERS.lock();
    queue.push_back((timestamp_ns, [[left_x, left_y], [right_x, right_y]]));
    while queue.len() > 360 {
        queue.pop_front();
    }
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
