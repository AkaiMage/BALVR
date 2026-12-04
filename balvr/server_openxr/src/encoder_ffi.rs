#![cfg(windows)]

use crate::settings_bridge::bindings;
use balvr_common::{ViewParams, debug, error, info, openxr_session::ColorCorrectionSnapshot, warn};
use balvr_session::CodecType;
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::{CStr, CString, c_char},
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub static FRAME_VIEWS: LazyLock<
    balvr_common::parking_lot::Mutex<VecDeque<(Duration, [ViewParams; 2])>>,
> = LazyLock::new(|| balvr_common::parking_lot::Mutex::new(VecDeque::with_capacity(360)));

static FOVEATION_CENTERS: LazyLock<
    balvr_common::parking_lot::Mutex<VecDeque<(u64, [[f32; 2]; 2])>>,
> = LazyLock::new(|| balvr_common::parking_lot::Mutex::new(VecDeque::new()));

// Eye-tracked centers the driver computed for each tracking stamp, which is also the frame's
// target timestamp. FFR asks for them by that timestamp before compressing the frame.
pub static EYE_TRACKED_CENTERS: LazyLock<
    balvr_common::parking_lot::Mutex<VecDeque<(u64, [[f32; 2]; 2])>>,
> = LazyLock::new(|| balvr_common::parking_lot::Mutex::new(VecDeque::new()));

/// Present and compose instants recorded for each submitted frame timestamp so `VideoSend` can
/// pass elapsed offsets to the driver session before `report_frame_encoded` runs.
#[derive(Clone, Copy)]
struct FrameTiming {
    timestamp_ns: u64,
    present_at: Option<Instant>,
    composed_at: Option<Instant>,
}

static FRAME_TIMINGS: LazyLock<balvr_common::parking_lot::Mutex<VecDeque<FrameTiming>>> =
    LazyLock::new(|| balvr_common::parking_lot::Mutex::new(VecDeque::with_capacity(360)));

/// Adaptive bitrate's share for the foveal inset, or its setting, from the driver's latest
/// snapshot. Zero keeps the bitrate the inset encoder started with.
pub static FOVEAL_INSET_BITRATE_BPS: AtomicU64 = AtomicU64::new(0);

/// Number of active VR video encoders consuming `GetDynamicEncoderParams` per frame (2 for
/// per-eye AMF, 1 for single-picture encoders).
pub static ACTIVE_ENCODERS_PER_FRAME: AtomicU8 = AtomicU8::new(1);

#[derive(Clone, Copy)]
enum LiveColorCorrection {
    /// No snapshot has arrived from `vrserver` yet; fall back to local `balvr_server_core`.
    Unreceived,
    /// Authoritative slider state pushed from `vrserver` (`None` = disabled).
    Received(Option<ColorCorrectionSnapshot>),
}

/// Live color-correction sliders pushed from `vrserver`'s `SessionSnapshot`.
static LIVE_COLOR_CORRECTION: balvr_common::parking_lot::Mutex<LiveColorCorrection> =
    balvr_common::parking_lot::Mutex::new(LiveColorCorrection::Unreceived);

#[allow(dead_code)]
pub fn update_color_correction(config: Option<ColorCorrectionSnapshot>) {
    *LIVE_COLOR_CORRECTION.lock() = LiveColorCorrection::Received(config);
}

static VR_OCCLUSION_QUADS: balvr_common::parking_lot::Mutex<
    Vec<balvr_common::openxr_session::VrOcclusionQuad>,
> = balvr_common::parking_lot::Mutex::new(Vec::new());

#[allow(dead_code)]
pub fn update_vr_occlusion_quads(quads: &[balvr_common::openxr_session::VrOcclusionQuad]) {
    let mut dst = VR_OCCLUSION_QUADS.lock();
    dst.clear();
    dst.extend(quads.iter().take(4).copied());
}

static VR_PC_OVERLAY_QUADS: balvr_common::parking_lot::Mutex<
    Vec<balvr_common::openxr_session::VrPcOverlayQuad>,
> = balvr_common::parking_lot::Mutex::new(Vec::new());

#[allow(dead_code)]
pub fn update_vr_pc_overlay_quads(quads: &[balvr_common::openxr_session::VrPcOverlayQuad]) {
    let mut dst = VR_PC_OVERLAY_QUADS.lock();
    dst.clear();
    dst.extend(quads.iter().take(8).copied());
}

static NATIVE_INIT: OnceLock<(CString, CString)> = OnceLock::new();

/// Where desktop stream output goes. Encoders call the output callbacks on the capture thread
/// while a desktop stream is current; VR output never reaches this.
pub trait DesktopSink: Send + Sync {
    fn alloc_payload(&self, data: &[u8]) -> Vec<u8> {
        data.to_vec()
    }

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

pub static DESKTOP_SINK: LazyLock<balvr_common::parking_lot::Mutex<Option<Arc<dyn DesktopSink>>>> =
    LazyLock::new(|| balvr_common::parking_lot::Mutex::new(None));

fn desktop_sink() -> Option<Arc<dyn DesktopSink>> {
    DESKTOP_SINK.lock().clone()
}

/// Bitrate and rate one desktop stream is meant to encode at, and whether its encoder received it.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default)]
pub enum DesktopStreamRate {
    #[default]
    Unset,
    Pending {
        bitrate_bps: u64,
        framerate: f32,
    },
    Sent {
        bitrate_bps: u64,
        framerate: f32,
    },
}

impl DesktopStreamRate {
    pub fn set_target(&mut self, bitrate_bps: u64, framerate: f32) {
        if bitrate_bps == 0 || !framerate.is_finite() || framerate <= 0.0 {
            return;
        }
        if matches!(
            *self,
            Self::Sent {
                bitrate_bps: b,
                framerate: f
            } if b == bitrate_bps && f == framerate
        ) {
            return;
        }
        *self = Self::Pending {
            bitrate_bps,
            framerate,
        };
    }

    pub fn take_pending(&mut self) -> Option<(u64, f32)> {
        match *self {
            Self::Pending {
                bitrate_bps,
                framerate,
            } => {
                *self = Self::Sent {
                    bitrate_bps,
                    framerate,
                };
                Some((bitrate_bps, framerate))
            }
            Self::Unset | Self::Sent { .. } => None,
        }
    }
}

pub static DESKTOP_RATES: LazyLock<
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
static GRAIN_FILTER_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/GrainFilterPixelShader.cso");
static GRAIN_LUMA_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/GrainLumaPixelShader.cso");
static GRAIN_MASK_CSO: &[u8] =
    include_bytes!("../../server_openvr/cpp/platform/win32/GrainMaskPixelShader.cso");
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
pub static mut GRAIN_FILTER_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut GRAIN_FILTER_CSO_LEN: u32 = 0;
#[unsafe(no_mangle)]
pub static mut GRAIN_LUMA_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut GRAIN_LUMA_CSO_LEN: u32 = 0;
#[unsafe(no_mangle)]
pub static mut GRAIN_MASK_CSO_PTR: *const u8 = std::ptr::null();
#[unsafe(no_mangle)]
pub static mut GRAIN_MASK_CSO_LEN: u32 = 0;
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
    NATIVE_INIT.get_or_init(|| unsafe {
        let session = CString::new(session_path).expect("NUL in session path");
        let root = CString::new(driver_root).expect("NUL in driver root");
        g_sessionPath = session.as_ptr();
        g_driverRootDir = root.as_ptr();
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
        GRAIN_FILTER_CSO_PTR = GRAIN_FILTER_CSO.as_ptr();
        GRAIN_FILTER_CSO_LEN = GRAIN_FILTER_CSO.len() as u32;
        GRAIN_LUMA_CSO_PTR = GRAIN_LUMA_CSO.as_ptr();
        GRAIN_LUMA_CSO_LEN = GRAIN_LUMA_CSO.len() as u32;
        GRAIN_MASK_CSO_PTR = GRAIN_MASK_CSO.as_ptr();
        GRAIN_MASK_CSO_LEN = GRAIN_MASK_CSO.len() as u32;
        RGBTOYUV420_CSO_PTR = RGBTOYUV420_CSO.as_ptr();
        RGBTOYUV420_CSO_LEN = RGBTOYUV420_CSO.len() as u32;
        RGB_TO_NV12_CSO_PTR = RGB_TO_NV12_CSO.as_ptr();
        RGB_TO_NV12_CSO_LEN = RGB_TO_NV12_CSO.len() as u32;
        (session, root)
    });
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
    fn balvr_openxr_encoder_insert_idr();
    fn balvr_desktop_frame_foveation_center(
        timestamp_ns: u64,
        shift_x: *mut f32,
        shift_y: *mut f32,
    ) -> bool;
    fn balvr_desktop_current_stream() -> i32;
    fn balvr_desktop_current_insert_idr();
}

pub fn settings_layout_matches() -> bool {
    let native = unsafe { balvr_openxr_settings_size() } as usize;
    let rust = std::mem::size_of::<bindings::Settings>();
    if native != rust {
        error!(
            "BALVR OpenXR: Settings layout mismatch (C++ {native} bytes, Rust {rust} bytes); encoder disabled"
        );
    }
    native == rust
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
    error!("OpenXR: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogWarn(string_ptr: *const c_char) {
    warn!("OpenXR: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogInfo(string_ptr: *const c_char) {
    info!("OpenXR: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogDebug(string_ptr: *const c_char) {
    debug!("OpenXR: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogEncoder(string_ptr: *const c_char) {
    debug!("OpenXR encoder: {}", c_string(string_ptr));
}
#[unsafe(no_mangle)]
extern "C" fn LogPeriodically(_tag: *const c_char, string_ptr: *const c_char) {
    debug!("OpenXR: {}", c_string(string_ptr));
}

#[unsafe(no_mangle)]
extern "C" fn SetVideoConfigNals(buffer_ptr: *const u8, len: i32, codec: i32) {
    if len < 0 || (len > 0 && buffer_ptr.is_null()) {
        return;
    }
    let codec = match codec {
        0 => CodecType::H264,
        1 => CodecType::Hevc,
        3 => CodecType::Pyrowave,
        _ => CodecType::AV1,
    };
    let buffer = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(buffer_ptr, len as usize) }
    };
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
                None => sink.alloc_payload(buffer),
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
    let Some((global_view_params, centers)) = frame_views(timestamp_ns) else {
        warn!("OpenXR: dropping encoded frame without a pose");
        return;
    };
    let (present_offset_ns, composed_offset_ns) = frame_timing_offsets(timestamp_ns);

    if !crate::session_link::send_video(
        timestamp_ns,
        present_offset_ns,
        composed_offset_ns,
        is_idr,
        is_frame_complete,
        eye_index,
        global_view_params,
        centers,
        buffer,
    ) {
        warn!("OpenXR: driver session did not take the frame");
    }
}

fn frame_timing_offsets(timestamp_ns: u64) -> (u64, u64) {
    let now = Instant::now();
    let timings = FRAME_TIMINGS.lock();
    let Some(timing) = timings
        .iter()
        .rev()
        .find(|entry| entry.timestamp_ns == timestamp_ns)
    else {
        return (0, 0);
    };
    let composed_ns = timing
        .composed_at
        .map_or(0, |at| now.saturating_duration_since(at).as_nanos())
        .min(u64::MAX as u128) as u64;
    let present_ns = timing
        .present_at
        .map_or(composed_ns, |at| {
            now.saturating_duration_since(at)
                .as_nanos()
                .min(u64::MAX as u128) as u64
        })
        .max(composed_ns);
    (present_ns, composed_ns)
}

/// The views the frame with this timestamp was rendered for, and the centers it was packed
/// around.
fn frame_views(timestamp_ns: u64) -> Option<([ViewParams; 2], Option<[[f32; 2]; 2]>)> {
    let timestamp = Duration::from_nanos(timestamp_ns);
    let views = FRAME_VIEWS
        .lock()
        .iter()
        .rev()
        .find_map(|(ts, views)| (*ts == timestamp).then_some(*views))?;
    let centers = FOVEATION_CENTERS
        .lock()
        .iter()
        .rev()
        .find_map(|(ts, centers)| (*ts == timestamp_ns).then_some(*centers));
    Some((views, centers))
}

#[unsafe(no_mangle)]
extern "C" fn InsetVideoSend(
    timestamp_ns: u64,
    buffer_ptr: *mut u8,
    len: i32,
    left_x: u16,
    left_y: u16,
    right_x: u16,
    right_y: u16,
) {
    if buffer_ptr.is_null() && len != 0 || len < 0 {
        return;
    }
    let nal = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(buffer_ptr, len as usize) }
    };
    let Some((views, centers)) = frame_views(timestamp_ns) else {
        warn!("OpenXR: dropping foveal inset without a pose");
        return;
    };
    let inset = balvr_common::openxr_session::InsetFrame {
        timestamp_ns,
        views,
        centers,
        origins: [[left_x, left_y], [right_x, right_y]],
        nal,
    };
    if !crate::session_link::send_inset(inset) {
        warn!("OpenXR: driver session did not take the foveal inset");
    }
}

#[unsafe(no_mangle)]
extern "C" fn GetFovealInsetBitrateBps() -> u64 {
    FOVEAL_INSET_BITRATE_BPS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
extern "C" fn HapticsSend(_path: u64, _duration_s: f32, _frequency: f32, _amplitude: f32) {}

#[unsafe(no_mangle)]
extern "C" fn ShutdownRuntime() {}

#[unsafe(no_mangle)]
extern "C" fn PathStringToHash(path: *const c_char) -> u64 {
    balvr_common::hash_string(&c_string(path))
}

fn record_frame_timing(timestamp_ns: u64, offset_ns: u64, is_composed: bool) {
    let at = Instant::now()
        .checked_sub(Duration::from_nanos(offset_ns))
        .unwrap_or_else(Instant::now);
    let mut timings = FRAME_TIMINGS.lock();
    if let Some(entry) = timings
        .iter_mut()
        .rev()
        .find(|entry| entry.timestamp_ns == timestamp_ns)
    {
        if is_composed {
            entry.composed_at = Some(at);
        } else {
            entry.present_at = Some(at);
        }
        return;
    }
    if timings.len() >= 360 {
        timings.pop_front();
    }
    timings.push_back(FrameTiming {
        timestamp_ns,
        present_at: (!is_composed).then_some(at),
        composed_at: is_composed.then_some(at),
    });
}

#[unsafe(no_mangle)]
extern "C" fn ReportPresent(timestamp_ns: u64, offset_ns: u64) {
    record_frame_timing(timestamp_ns, offset_ns, false);
}

#[unsafe(no_mangle)]
extern "C" fn ReportComposed(timestamp_ns: u64, offset_ns: u64) {
    record_frame_timing(timestamp_ns, offset_ns, true);
}

/// Snapshots already push fresh bitrate and frame rate every frame. Only fall back to an
/// explicit `ENCODER_PARAMS` pipe poll if no snapshot has updated `DYNAMIC_PARAMS` for this long.
const PARAMS_REFRESH: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
enum DeliveryState {
    Unsent,
    Delivering { params: (u64, f32), remaining: u8 },
    Delivered { params: (u64, f32) },
}

pub struct DynamicParams {
    /// Last bitrate and frame rate resolved, for when the driver cannot be asked.
    resolved: Option<(u64, f32)>,
    /// When `resolved` was last refreshed. None until something was resolved.
    resolved_at: Option<Instant>,
    delivery: DeliveryState,
}

impl DynamicParams {
    #[allow(dead_code)]
    pub fn reset_for_new_encoder(&mut self) {
        self.resolved_at = None;
        self.delivery = DeliveryState::Unsent;
    }
}

pub static DYNAMIC_PARAMS: balvr_common::parking_lot::Mutex<DynamicParams> =
    balvr_common::parking_lot::Mutex::new(DynamicParams {
        resolved: None,
        resolved_at: None,
        delivery: DeliveryState::Unsent,
    });

/// Feeds the latest bitrate and frame rate from a `SessionSnapshot` into `DYNAMIC_PARAMS`,
/// avoiding redundant `ENCODER_PARAMS` pipe round trips.
#[allow(dead_code)]
pub fn update_dynamic_params(bitrate_bps: u64, framerate: f32) {
    if bitrate_bps == 0 || !framerate.is_finite() || framerate <= 0.0 {
        return;
    }
    let mut state = DYNAMIC_PARAMS.lock();
    state.resolved = Some((bitrate_bps, framerate));
    state.resolved_at = Some(Instant::now());
}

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
        fallback_refresh_hz(settings.video.preferred_fps),
    )
}

/// Use the persisted headset rate before the first reply from the driver.
fn fallback_refresh_hz(requested: f32) -> f32 {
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
    let needs_refresh = {
        let state = DYNAMIC_PARAMS.lock();
        state
            .resolved_at
            .is_none_or(|at| at.elapsed() >= PARAMS_REFRESH)
    };
    if needs_refresh {
        // Perform fallback pipe I/O without holding `DYNAMIC_PARAMS`.
        let fetched = crate::session_link::encoder_params();
        let mut state = DYNAMIC_PARAMS.lock();
        if state
            .resolved_at
            .is_none_or(|at| at.elapsed() >= PARAMS_REFRESH)
        {
            state.resolved = Some(fetched.or(state.resolved).unwrap_or_else(session_bitrate));
            state.resolved_at = Some(Instant::now());
        }
    }
    let mut state = DYNAMIC_PARAMS.lock();
    let Some(resolved) = state.resolved else {
        return bindings::FfiDynamicEncoderParams::default();
    };
    let needs_delivery = match state.delivery {
        DeliveryState::Unsent => true,
        DeliveryState::Delivering { params, .. } | DeliveryState::Delivered { params } => {
            params != resolved
        }
    };
    if needs_delivery {
        state.delivery = DeliveryState::Delivering {
            params: resolved,
            remaining: ACTIVE_ENCODERS_PER_FRAME.load(Ordering::Relaxed).max(1),
        };
    }
    match state.delivery {
        DeliveryState::Delivering { params, remaining } => {
            state.delivery = if remaining > 1 {
                DeliveryState::Delivering {
                    params,
                    remaining: remaining - 1,
                }
            } else {
                DeliveryState::Delivered { params }
            };
            bindings::FfiDynamicEncoderParams {
                updated: 1,
                bitrate_bps: params.0,
                framerate: params.1,
            }
        }
        DeliveryState::Unsent | DeliveryState::Delivered { .. } => {
            bindings::FfiDynamicEncoderParams::default()
        }
    }
}

/// A desktop stream has one encoder, so a new target is handed out once.
fn desktop_stream_params(stream: u8) -> bindings::FfiDynamicEncoderParams {
    let mut rates = DESKTOP_RATES.lock();
    let Some(rate) = rates.get_mut(&stream) else {
        return bindings::FfiDynamicEncoderParams::default();
    };
    match rate.take_pending() {
        Some((bitrate_bps, framerate)) => bindings::FfiDynamicEncoderParams {
            updated: 1,
            bitrate_bps,
            framerate,
        },
        None => bindings::FfiDynamicEncoderParams::default(),
    }
}

#[unsafe(no_mangle)]
extern "C" fn GetColorCorrection() -> bindings::FfiColorCorrection {
    // Desktop streams own their own `balvr_server_core` session; VR compositor frames prefer live
    // dashboard sliders received from `vrserver` over the session pipe.
    let live = if current_desktop_stream().is_none() {
        *LIVE_COLOR_CORRECTION.lock()
    } else {
        LiveColorCorrection::Unreceived
    };
    let config = match live {
        LiveColorCorrection::Received(cc) => cc,
        LiveColorCorrection::Unreceived => {
            balvr_server_core::color_correction_config().map(|c| ColorCorrectionSnapshot {
                brightness: c.brightness,
                contrast: c.contrast,
                saturation: c.saturation,
                gamma: c.gamma,
                sharpening: c.sharpening,
                red: c.red,
                green: c.green,
                blue: c.blue,
            })
        }
    };
    if let Some(config) = config {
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
extern "C" fn GetVrOcclusionMask(timestamp_ns: u64) -> bindings::FfiVrOcclusionMask {
    let empty = bindings::FfiVrOcclusionMask {
        count: 0,
        quads: [bindings::FfiVrOcclusionQuad {
            position: [0.0; 3],
            orientation: [0.0, 0.0, 0.0, 1.0],
            size: [0.0; 2],
        }; 4],
        eyes: [bindings::FfiVrOcclusionEye {
            position: [0.0; 3],
            orientation: [0.0, 0.0, 0.0, 1.0],
            fov: [0.0; 4],
        }; 2],
    };
    let quads = {
        let guard = VR_OCCLUSION_QUADS.lock();
        if guard.is_empty() {
            return empty;
        }
        guard.clone()
    };
    let stamp = Duration::from_nanos(timestamp_ns);
    let Some(views) = FRAME_VIEWS
        .lock()
        .iter()
        .rev()
        .find_map(|(ts, views)| (*ts == stamp).then_some(*views))
    else {
        return empty;
    };
    let mut out = empty;
    let count = quads.len().min(4);
    out.count = count as u32;
    for (dst, src) in out.quads.iter_mut().zip(quads.iter().take(count)) {
        dst.position = src.position;
        dst.orientation = src.orientation;
        dst.size = src.size;
    }
    for (dst, view) in out.eyes.iter_mut().zip(views.iter()) {
        dst.position = view.pose.position.to_array();
        dst.orientation = view.pose.orientation.to_array();
        dst.fov = [view.fov.left, view.fov.right, view.fov.up, view.fov.down];
    }
    out
}

#[unsafe(no_mangle)]
extern "C" fn CloneHeadPoseForRecomposite(src_timestamp_ns: u64, dst_timestamp_ns: u64) -> bool {
    if VR_PC_OVERLAY_QUADS.lock().is_empty() {
        return false;
    }
    let src_ts = Duration::from_nanos(src_timestamp_ns);
    let dst_ts = Duration::from_nanos(dst_timestamp_ns);
    let mut views_q = FRAME_VIEWS.lock();
    let Some(views) = views_q
        .iter()
        .rev()
        .find_map(|(ts, v)| (*ts == src_ts).then_some(*v))
    else {
        return false;
    };
    views_q.push_back((dst_ts, views));
    if views_q.len() > 360 {
        views_q.pop_front();
    }
    true
}

#[unsafe(no_mangle)]
extern "C" fn GetVrPcOverlayQuads(timestamp_ns: u64) -> bindings::FfiVrPcOverlayMask {
    let empty = bindings::FfiVrPcOverlayMask {
        count: 0,
        quads: [bindings::FfiVrPcOverlayQuad {
            position: [0.0; 3],
            orientation: [0.0, 0.0, 0.0, 1.0],
            size: [0.0; 2],
            uv: [[0.0, 0.0, 1.0, 1.0]; 2],
            opacity: 1.0,
            curve: 0.0,
            sharedHandle: 0,
            width: 0,
            height: 0,
            dxgiFormat: 0,
        }; 8],
        eyes: [bindings::FfiVrOcclusionEye {
            position: [0.0; 3],
            orientation: [0.0, 0.0, 0.0, 1.0],
            fov: [0.0; 4],
        }; 2],
    };
    let quads = {
        let guard = VR_PC_OVERLAY_QUADS.lock();
        if guard.is_empty() {
            return empty;
        }
        guard.clone()
    };
    let stamp = Duration::from_nanos(timestamp_ns);
    let Some(views) = FRAME_VIEWS
        .lock()
        .iter()
        .rev()
        .find_map(|(ts, views)| (*ts == stamp).then_some(*views))
    else {
        return empty;
    };
    let mut out = empty;
    let count = quads.len().min(8);
    out.count = count as u32;
    for (dst, src) in out.quads.iter_mut().zip(quads.iter().take(count)) {
        dst.position = src.position;
        dst.orientation = src.orientation;
        dst.size = src.size;
        dst.uv = src.uv;
        dst.opacity = src.opacity;
        dst.curve = src.curve;
        dst.sharedHandle = src.shared_handle;
        dst.width = src.width;
        dst.height = src.height;
        dst.dxgiFormat = src.dxgi_format;
    }
    for (dst, view) in out.eyes.iter_mut().zip(views.iter()) {
        dst.position = view.pose.position.to_array();
        dst.orientation = view.pose.orientation.to_array();
        dst.fov = [view.fov.left, view.fov.right, view.fov.up, view.fov.down];
    }
    out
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
extern "C" fn GetTransportToeConfig(out_strength: *mut f32, out_adaptive: *mut bool) {
    if !out_strength.is_null() {
        unsafe { *out_strength = 0.0 };
    }
    if !out_adaptive.is_null() {
        unsafe { *out_adaptive = false };
    }
}

#[unsafe(no_mangle)]
extern "C" fn ReportEncoderTransportToe(_timestamp_ns: u64, _toe_k: f32) {}

#[unsafe(no_mangle)]
extern "C" fn GetSerialNumber(_device_id: u64, out_string: *mut c_char, out_capacity: u64) -> u64 {
    if !out_string.is_null() && out_capacity > 0 {
        unsafe { *out_string = 0 };
    }
    0
}

#[unsafe(no_mangle)]
extern "C" fn SetOpenvrProps(_instance: *mut std::ffi::c_void, _device_id: u64) {}
#[unsafe(no_mangle)]
extern "C" fn RegisterButtons(_instance: *mut std::ffi::c_void, _device_id: u64) {}
#[unsafe(no_mangle)]
extern "C" fn DriverReadyIdle(_set_default_chaperone: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_timing_offsets_preserve_present_before_composed() {
        FRAME_TIMINGS.lock().clear();
        assert_eq!(frame_timing_offsets(999), (0, 0));

        // Present 10ms ago, composed 4ms ago -> present_offset >= composed_offset.
        record_frame_timing(42, 10_000_000, false);
        record_frame_timing(42, 4_000_000, true);
        let (present_ns, composed_ns) = frame_timing_offsets(42);
        assert!(present_ns >= composed_ns);
        assert!(present_ns >= 10_000_000);
        assert!(composed_ns >= 4_000_000);
        assert!(present_ns - composed_ns >= 5_000_000);
    }

    #[test]
    fn dynamic_encoder_params_hands_out_once_per_active_encoder() {
        // Test single-encoder mode (NVENC / VPL / PyroWave / SW).
        ACTIVE_ENCODERS_PER_FRAME.store(1, Ordering::Relaxed);
        {
            let mut state = DYNAMIC_PARAMS.lock();
            state.resolved = Some((150_000_000, 90.0));
            state.resolved_at = Some(Instant::now());
            state.delivery = DeliveryState::Unsent;
        }
        let first = GetDynamicEncoderParams();
        assert_eq!(first.updated, 1);
        assert_eq!(first.bitrate_bps, 150_000_000);
        let second = GetDynamicEncoderParams();
        assert_eq!(second.updated, 0);

        // Test per-eye mode (2 AMF encoders).
        ACTIVE_ENCODERS_PER_FRAME.store(2, Ordering::Relaxed);
        {
            let mut state = DYNAMIC_PARAMS.lock();
            state.resolved = Some((200_000_000, 90.0));
            state.resolved_at = Some(Instant::now());
        }
        assert_eq!(GetDynamicEncoderParams().updated, 1);
        assert_eq!(GetDynamicEncoderParams().updated, 1);
        assert_eq!(GetDynamicEncoderParams().updated, 0);
    }

    #[test]
    fn live_color_correction_updates_immediately() {
        update_color_correction(Some(ColorCorrectionSnapshot {
            brightness: 0.15,
            contrast: 0.25,
            saturation: 0.35,
            gamma: 1.2,
            sharpening: 0.5,
            red: 1.0,
            green: 0.9,
            blue: 0.8,
        }));
        let cc = GetColorCorrection();
        assert_eq!(cc.enabled, 1);
        assert!((cc.brightness - 0.15).abs() < 1e-6);
        assert!((cc.gamma - 1.2).abs() < 1e-6);
        assert!((cc.blue - 0.8).abs() < 1e-6);

        update_color_correction(None);
        let disabled = GetColorCorrection();
        assert_eq!(disabled.enabled, 0);
        *LIVE_COLOR_CORRECTION.lock() = LiveColorCorrection::Unreceived;
    }
}
