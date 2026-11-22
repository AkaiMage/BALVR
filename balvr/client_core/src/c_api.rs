#![expect(dead_code)]

use crate::{
    ClientCapabilities, ClientCoreContext, ClientCoreEvent, storage,
    video_decoder::{self, VideoDecoderConfig, VideoDecoderSource},
};
use balvr_common::{
    BalvrCodecType, BalvrFov, BalvrFoveatedEncodingParams, BalvrPose, BalvrQuat, BalvrViewParams,
    DeviceMotion, Pose, ViewParams,
    anyhow::Result,
    debug, error,
    glam::{UVec2, Vec2, Vec3},
    info,
    parking_lot::Mutex,
    warn,
};
use balvr_graphics::{
    DecodedFrame, GraphicsContext, HandData, LobbyRenderer, LobbyViewParams, PanelSwapchainImage,
    SDR_FORMAT_VK, StreamRenderer, StreamViewParams,
};
use balvr_packets::{ButtonEntry, ButtonValue, ClientStreamConfig, FaceData, TrackingData};
use balvr_session::{CodecType, MediacodecPropType, MediacodecProperty, UpscalingConfig};
use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_char, c_void},
    ptr,
    rc::Rc,
    slice,
    time::{Duration, Instant},
};

static CLIENT_CORE_CONTEXT: Mutex<Option<ClientCoreContext>> = Mutex::new(None);
static HUD_MESSAGE: Mutex<String> = Mutex::new(String::new());
static SETTINGS: Mutex<String> = Mutex::new(String::new());
static SERVER_VERSION: Mutex<String> = Mutex::new(String::new());
static DECODER_CONFIG_BUFFER: Mutex<Vec<u8>> = Mutex::new(vec![]);

// Core interface:

#[repr(C)]
pub struct BalvrClientCapabilities {
    default_view_width: u32,
    default_view_height: u32,
    max_view_width: u32,
    max_view_height: u32,
    refresh_rates: *const f32,
    refresh_rates_count: u64,
    foveated_encoding: bool,
    encoder_high_profile: bool,
    encoder_10_bits: bool,
    encoder_av1: bool,
    prefer_10bit: bool,
    preferred_encoding_gamma: f32,
    prefer_hdr: bool,
}

#[repr(u8)]
pub enum BalvrEvent {
    HudMessageUpdated,
    StreamingStarted {
        view_width: u32,
        view_height: u32,
        refresh_rate_hint: f32,
        encoding_gamma: f32,
        enable_foveated_encoding: bool,
        foveated_encoding: BalvrFoveatedEncodingParams,
        enable_hdr: bool,
    },
    StreamingStopped,
    Haptics {
        device_id: u64,
        duration_s: f32,
        frequency: f32,
        amplitude: f32,
    },
    /// Note: All subsequent DecoderConfig events should be ignored until reconnection
    DecoderConfig {
        codec: BalvrCodecType,
    },
    // Unimplemented
    RealTimeConfig {},
    /// The stream moved to a new refresh rate while connected.
    RefreshRateChanged {
        refresh_rate: f32,
    },
}

#[repr(C)]
pub struct BalvrVideoFrameData {
    callback_context: *mut c_void,
    timestamp_ns: u64,
    buffer_ptr: *const u8,
    buffer_size: u64,
    /// 0 is the left eye or a side-by-side frame. 1 is the right eye.
    eye_index: u8,
}

#[repr(C)]
pub struct BalvrVideoFrameMetadata {
    view_params: [BalvrViewParams; 2],
    /// False when no new centers are available; reuse the previous centers in that case.
    has_foveation_centers: bool,
    /// Encoder-aligned center shifts, in left/right eye and X/Y order.
    foveation_center_shifts: [[f32; 2]; 2],
}

#[repr(C)]
#[derive(Clone, Default)]
pub struct BalvrDeviceMotion {
    device_id: u64,
    pose: BalvrPose,
    linear_velocity: [f32; 3],
    angular_velocity: [f32; 3],
}

#[allow(dead_code)]
#[repr(C)]
pub enum BalvrButtonValue {
    Binary(bool),
    Scalar(f32),
}

#[allow(dead_code)]
#[repr(u8)]
pub enum BalvrLogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_initialize_logging() {
    crate::init_logging();
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_path_string_to_id(path: *const c_char) -> u64 {
    balvr_common::hash_string(&unsafe { CStr::from_ptr(path) }.to_string_lossy())
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_log(level: BalvrLogLevel, message: *const c_char) {
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    match level {
        BalvrLogLevel::Error => error!("[BALVR NATIVE] {message}"),
        BalvrLogLevel::Warn => warn!("[BALVR NATIVE] {message}"),
        BalvrLogLevel::Info => info!("[BALVR NATIVE] {message}"),
        BalvrLogLevel::Debug => debug!("[BALVR NATIVE] {message}"),
    }
}

#[unsafe(no_mangle)]
#[cfg_attr(not(debug_assertions), expect(unused_variables))]
pub extern "C" fn balvr_dbg_client_impl(message: *const c_char) {
    balvr_common::dbg_client_impl!("{}", unsafe { CStr::from_ptr(message) }.to_string_lossy())
}

#[unsafe(no_mangle)]
#[cfg_attr(not(debug_assertions), expect(unused_variables))]
pub extern "C" fn balvr_dbg_decoder(message: *const c_char) {
    balvr_common::dbg_decoder!("{}", unsafe { CStr::from_ptr(message) }.to_string_lossy())
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_log_time(tag: *const c_char) {
    let tag = unsafe { CStr::from_ptr(tag) }.to_string_lossy();
    error!("[BALVR NATIVE] {tag}: {:?}", Instant::now());
}

fn string_to_c_str(buffer: *mut c_char, value: &str) -> u64 {
    // An interior NUL would make CString::new fail; never panic across FFI.
    let cstring = CString::new(value.replace('\0', "")).unwrap_or_default();
    if !buffer.is_null() {
        unsafe {
            ptr::copy_nonoverlapping(cstring.as_ptr(), buffer, cstring.as_bytes_with_nul().len());
        }
    }

    cstring.as_bytes_with_nul().len() as u64
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_mdns_service(service_buffer: *mut c_char) -> u64 {
    string_to_c_str(service_buffer, balvr_sockets::MDNS_SERVICE_TYPE)
}

/// To make sure the value is correct, call after balvr_initialize()
#[unsafe(no_mangle)]
pub extern "C" fn balvr_hostname(hostname_buffer: *mut c_char) -> u64 {
    string_to_c_str(hostname_buffer, &storage::Config::load().hostname)
}

/// To make sure the value is correct, call after balvr_initialize()
#[unsafe(no_mangle)]
pub extern "C" fn balvr_protocol_id(protocol_buffer: *mut c_char) -> u64 {
    string_to_c_str(protocol_buffer, &storage::Config::load().protocol_id)
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn balvr_try_get_permission(permission: *const c_char) {
    balvr_system_info::try_get_permission(&unsafe { CStr::from_ptr(permission) }.to_string_lossy());
}

/// NB: for android, `context` must be thread safe.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn balvr_initialize_android_context(java_vm: *mut c_void, context: *mut c_void) {
    unsafe { ndk_context::initialize_android_context(java_vm, context) };
}

/// On android, balvr_initialize_android_context() must be called first, then balvr_initialize().
#[unsafe(no_mangle)]
pub extern "C" fn balvr_initialize(capabilities: BalvrClientCapabilities) {
    let default_view_resolution = UVec2::new(
        capabilities.default_view_width,
        capabilities.default_view_height,
    );

    let max_view_resolution = UVec2::new(capabilities.max_view_width, capabilities.max_view_height);

    let refresh_rates = unsafe {
        slice::from_raw_parts(
            capabilities.refresh_rates,
            capabilities.refresh_rates_count as usize,
        )
    }
    .to_vec();

    let capabilities = ClientCapabilities {
        platform: balvr_system_info::platform(None, None),
        default_view_resolution,
        max_view_resolution,
        refresh_rates,
        foveated_encoding: capabilities.foveated_encoding,
        encoder_high_profile: capabilities.encoder_high_profile,
        encoder_10_bits: capabilities.encoder_10_bits,
        encoder_av1: capabilities.encoder_av1,
        prefer_10bit: capabilities.prefer_10bit,
        preferred_encoding_gamma: capabilities.preferred_encoding_gamma,
        prefer_hdr: capabilities.prefer_hdr,
    };

    *CLIENT_CORE_CONTEXT.lock() = Some(ClientCoreContext::new(capabilities, vec![]));
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_destroy() {
    *CLIENT_CORE_CONTEXT.lock() = None;

    #[cfg(target_os = "android")]
    unsafe {
        ndk_context::release_android_context()
    };
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_resume() {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.resume();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_pause() {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.pause();
    }
}

/// Returns true if there was a new event
#[unsafe(no_mangle)]
pub extern "C" fn balvr_poll_event(out_event: *mut BalvrEvent) -> bool {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock()
        && let Some(event) = context.poll_event()
    {
        let event = match event {
            ClientCoreEvent::UpdateHudMessage(message) => {
                *HUD_MESSAGE.lock() = message;

                BalvrEvent::HudMessageUpdated
            }
            ClientCoreEvent::StreamingStarted(stream_config) => {
                // This API streams VR only; desktop sessions are not reported.
                let ClientStreamConfig::Vr(stream_config) = *stream_config else {
                    return false;
                };
                *SETTINGS.lock() = serde_json::to_string(&stream_config.settings).unwrap();
                *SERVER_VERSION.lock() = stream_config.server_version.to_string();

                BalvrEvent::StreamingStarted {
                    view_width: stream_config.negotiated_config.view_resolution.x,
                    view_height: stream_config.negotiated_config.view_resolution.y,
                    refresh_rate_hint: stream_config.negotiated_config.refresh_rate_hint,
                    encoding_gamma: stream_config.negotiated_config.encoding_gamma,
                    enable_foveated_encoding: stream_config
                        .negotiated_config
                        .foveated_encoding
                        .is_some(),
                    foveated_encoding: stream_config
                        .negotiated_config
                        .foveated_encoding
                        .unwrap_or_default(),
                    enable_hdr: stream_config.negotiated_config.enable_hdr,
                }
            }
            ClientCoreEvent::StreamingStopped => BalvrEvent::StreamingStopped,
            ClientCoreEvent::Haptics {
                device_id,
                duration,
                frequency,
                amplitude,
            } => BalvrEvent::Haptics {
                device_id,
                duration_s: duration.as_secs_f32(),
                frequency,
                amplitude,
            },
            ClientCoreEvent::DecoderConfig { codec, config_nal } => {
                *DECODER_CONFIG_BUFFER.lock() = config_nal;

                BalvrEvent::DecoderConfig {
                    codec: match codec {
                        CodecType::H264 => BalvrCodecType::H264,
                        CodecType::Hevc => BalvrCodecType::Hevc,
                        CodecType::AV1 => BalvrCodecType::AV1,
                        CodecType::Pyrowave => BalvrCodecType::Pyrowave,
                    },
                }
            }
            ClientCoreEvent::RealTimeConfig(_) => BalvrEvent::RealTimeConfig {},
            ClientCoreEvent::RefreshRateChanged(refresh_rate) => {
                BalvrEvent::RefreshRateChanged { refresh_rate }
            }
            ClientCoreEvent::DesktopStreams(_)
            | ClientCoreEvent::DesktopDecoderConfig { .. }
            | ClientCoreEvent::DesktopShowSource(_)
            | ClientCoreEvent::DesktopPlayerStates(_) => {
                return false;
            }
        };

        unsafe { *out_event = event };

        true
    } else {
        false
    }
}

// Returns the length of the message. message_buffer can be null.
#[unsafe(no_mangle)]
pub extern "C" fn balvr_hud_message(message_buffer: *mut c_char) -> u64 {
    let cstring = CString::new(HUD_MESSAGE.lock().replace('\0', "")).unwrap_or_default();
    if !message_buffer.is_null() {
        unsafe {
            ptr::copy_nonoverlapping(
                cstring.as_ptr(),
                message_buffer,
                cstring.as_bytes_with_nul().len(),
            );
        }
    }

    cstring.as_bytes_with_nul().len() as u64
}

/// Settings will be updated after receiving StreamingStarted event
#[unsafe(no_mangle)]
pub extern "C" fn balvr_get_settings_json(out_buffer: *mut c_char) -> u64 {
    string_to_c_str(out_buffer, &SETTINGS.lock())
}

/// Will be updated after receiving StreamingStarted event
#[unsafe(no_mangle)]
pub extern "C" fn balvr_get_server_version(out_buffer: *mut c_char) -> u64 {
    string_to_c_str(out_buffer, &SERVER_VERSION.lock())
}

/// Returns the number of bytes of the decoder_buffer
#[unsafe(no_mangle)]
pub extern "C" fn balvr_get_decoder_config(out_buffer: *mut c_char) -> u64 {
    let buffer = DECODER_CONFIG_BUFFER.lock();

    let size = buffer.len();

    if !out_buffer.is_null() {
        unsafe { ptr::copy_nonoverlapping(buffer.as_ptr(), out_buffer.cast(), size) }
    }

    size as u64
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_send_battery(device_id: u64, gauge_value: f32, is_plugged: bool) {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.send_battery(device_id, gauge_value, is_plugged);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_send_playspace(width: f32, height: f32) {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.send_playspace(Some(Vec2::new(width, height)));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_send_active_interaction_profile(
    device_id: u64,
    profile_id: u64,
    input_ids_ptr: *const u64,
    input_ids_count: u64,
) {
    let input_ids = if !input_ids_ptr.is_null() {
        unsafe { slice::from_raw_parts(input_ids_ptr, input_ids_count as usize) }
    } else {
        &[]
    };

    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.send_active_interaction_profile(
            device_id,
            profile_id,
            input_ids.iter().cloned().collect(),
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_send_button(path_id: u64, value: BalvrButtonValue) {
    let value = match value {
        BalvrButtonValue::Binary(value) => ButtonValue::Binary(value),
        BalvrButtonValue::Scalar(value) => ButtonValue::Scalar(value),
    };

    // crate::send_buttons(vec![ButtonEntry { path_id, value }]);
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.send_buttons(vec![ButtonEntry { path_id, value }]);
    }
}

/// The view poses need to be in local space, as if the head is at the origin.
/// view_params: array of 2
#[unsafe(no_mangle)]
pub extern "C" fn balvr_send_view_params(view_params: *const BalvrViewParams) {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.send_view_params(unsafe {
            [
                balvr_common::from_capi_view_params(&(*view_params)),
                balvr_common::from_capi_view_params(&(*view_params.offset(1))),
            ]
        });
    }
}

/// hand_skeleton:
/// * outer ptr: array of 2 (can be null);
/// * inner ptr: array of 26 (can be null if hand is absent)
///
/// combined_eye_gaze: can be null if eye gaze is absent
#[unsafe(no_mangle)]
pub extern "C" fn balvr_send_tracking(
    poll_timestamp_ns: u64,
    device_motions: *const BalvrDeviceMotion,
    device_motions_count: u64,
    hand_skeletons: *const *const BalvrPose,
    combined_eye_gaze: *const BalvrQuat,
) {
    let mut raw_motions = vec![BalvrDeviceMotion::default(); device_motions_count as _];
    if !device_motions.is_null() {
        unsafe {
            ptr::copy_nonoverlapping(
                device_motions,
                raw_motions.as_mut_ptr(),
                device_motions_count as usize,
            );
        }
    } else {
        raw_motions.clear();
    }

    let device_motions = raw_motions
        .into_iter()
        .map(|motion| {
            (
                motion.device_id,
                DeviceMotion {
                    pose: balvr_common::from_capi_pose(&motion.pose),
                    linear_velocity: Vec3::from_slice(&motion.linear_velocity),
                    angular_velocity: Vec3::from_slice(&motion.angular_velocity),
                },
            )
        })
        .collect::<Vec<_>>();

    let hand_skeletons = if !hand_skeletons.is_null() {
        let hand_skeletons = unsafe { slice::from_raw_parts(hand_skeletons, 2) };
        let hand_skeletons = hand_skeletons
            .iter()
            .map(|&hand_skeleton| {
                (!hand_skeleton.is_null()).then(|| {
                    let hand_skeleton = unsafe { slice::from_raw_parts(hand_skeleton, 26) };

                    let mut array = [Pose::IDENTITY; 26];

                    for (pose, capi_pose) in array.iter_mut().zip(hand_skeleton.iter()) {
                        *pose = Pose {
                            orientation: balvr_common::from_capi_quat(&capi_pose.orientation),
                            position: Vec3::from_slice(&capi_pose.position),
                        };
                    }

                    array
                })
            })
            .collect::<Vec<_>>();

        [hand_skeletons[0], hand_skeletons[1]]
    } else {
        [None, None]
    };

    let eyes_combined = if !combined_eye_gaze.is_null() {
        Some(balvr_common::from_capi_quat(unsafe { &*combined_eye_gaze }))
    } else {
        None
    };

    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.send_tracking(&TrackingData {
            poll_timestamp: Duration::from_nanos(poll_timestamp_ns),
            device_motions,
            hand_skeletons,
            face: FaceData {
                eyes_combined,
                ..Default::default()
            },
            body: None,
        });
    }
}

/// Safety: `context` must be thread safe and valid until the StreamingStopped event.
#[unsafe(no_mangle)]
pub extern "C" fn balvr_set_decoder_input_callback(
    callback_context: *mut c_void,
    callback: extern "C" fn(BalvrVideoFrameData) -> bool,
) {
    struct CallbackContext(*mut c_void);
    unsafe impl Send for CallbackContext {}

    let callback_context = CallbackContext(callback_context);

    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.set_decoder_input_callback(Box::new(move |timestamp, eye_index, buffer| {
            // This API has no foveal inset support.
            if eye_index == balvr_packets::FOVEAL_INSET_INDEX {
                return false;
            }

            // Make sure to capture the struct itself instead of just the pointer to make the
            // borrow checker happy
            let callback_context = &callback_context;

            callback(BalvrVideoFrameData {
                callback_context: callback_context.0,
                timestamp_ns: timestamp.as_nanos() as u64,
                buffer_ptr: buffer.as_ptr(),
                buffer_size: buffer.len() as u64,
                eye_index,
            })
        }));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_report_frame_decoded(target_timestamp_ns: u64) {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.report_frame_decoded(Duration::from_nanos(target_timestamp_ns));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_report_fatal_decoder_error(message: *const c_char) {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.report_fatal_decoder_error(&unsafe { CStr::from_ptr(message) }.to_string_lossy());
    }
}

/// Returns false without writing output if no metadata matches the decoded frame.
/// In that case, the caller can display the new frame using its previous metadata.
/// If matched metadata has no centers, keep the previous centers, or use negotiated centers
/// if none have been received yet.
/// Reset cached metadata when a new stream starts.
/// `out_metadata` must point to writable storage for one BalvrVideoFrameMetadata.
#[unsafe(no_mangle)]
pub extern "C" fn balvr_report_compositor_start(
    target_timestamp_ns: u64,
    out_metadata: *mut BalvrVideoFrameMetadata,
) -> bool {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock()
        && let Some(metadata) =
            context.report_compositor_start(Duration::from_nanos(target_timestamp_ns))
    {
        // # Safety: the caller provides writable storage for one output struct.
        unsafe {
            *out_metadata = BalvrVideoFrameMetadata {
                view_params: metadata
                    .view_params
                    .map(|params| balvr_common::to_capi_view_params(&params)),
                has_foveation_centers: metadata.foveation_center_shifts.is_some(),
                foveation_center_shifts: metadata.foveation_center_shifts.unwrap_or_default(),
            };
        }

        true
    } else {
        false
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_report_submit(target_timestamp_ns: u64, vsync_queue_ns: u64) {
    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.report_submit(
            Duration::from_nanos(target_timestamp_ns),
            Duration::from_nanos(vsync_queue_ns),
        );
    }
}

// OpenGL-related interface

thread_local! {
    static GRAPHICS_CONTEXT: RefCell<Option<Rc<GraphicsContext>>> = const { RefCell::new(None) };
    static LOBBY_RENDERER: RefCell<Option<LobbyRenderer>> = const { RefCell::new(None) };
    static STREAM_RENDERER: RefCell<Option<StreamRenderer>> = const { RefCell::new(None) };
}

#[repr(C)]
pub struct BalvrLobbyViewParams {
    swapchain_index: u32,
    view_params: BalvrViewParams,
}

#[repr(C)]
pub struct BalvrStreamViewParams {
    swapchain_index: u32,
    reprojection_rotation: BalvrQuat,
    fov: BalvrFov,
}

#[repr(C)]
pub struct BalvrStreamConfig {
    view_resolution_width: u32,
    view_resolution_height: u32,
    swapchain_textures: *mut *const u32,
    swapchain_length: u32,
    enable_foveation: bool,
    /// Copy the server-aligned parameters from the StreamingStarted event.
    foveated_encoding: BalvrFoveatedEncodingParams,
    enable_upscaling: bool,
    upscaling_edge_direction: bool,
    upscaling_edge_threshold: f32,
    upscaling_edge_sharpness: f32,
    upscale_factor: f32,
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_initialize_opengl() {
    error!("balvr_initialize_opengl is unsupported: BALVR client now uses Vulkan");
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_destroy_opengl() {
    GRAPHICS_CONTEXT.set(None);
}

fn convert_swapchain_array(
    swapchain_textures: *mut *const u32,
    swapchain_length: u32,
) -> [Vec<u64>; 2] {
    let swapchain_length = swapchain_length as usize;
    let mut left_swapchain = vec![0u32; swapchain_length];
    unsafe {
        ptr::copy_nonoverlapping(
            *swapchain_textures,
            left_swapchain.as_mut_ptr(),
            swapchain_length,
        )
    };
    let mut right_swapchain = vec![0u32; swapchain_length];
    unsafe {
        ptr::copy_nonoverlapping(
            *swapchain_textures.offset(1),
            right_swapchain.as_mut_ptr(),
            swapchain_length,
        )
    };

    [
        left_swapchain.into_iter().map(u64::from).collect(),
        right_swapchain.into_iter().map(u64::from).collect(),
    ]
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_resume_opengl(
    preferred_view_width: u32,
    preferred_view_height: u32,
    swapchain_textures: *mut *const u32,
    swapchain_length: u32,
) {
    let Some(graphics_context) = GRAPHICS_CONTEXT.with_borrow(|c| c.clone()) else {
        error!("balvr_resume_opengl called before balvr_initialize_opengl");
        return;
    };
    LOBBY_RENDERER.set(Some(LobbyRenderer::new(
        graphics_context,
        UVec2::new(preferred_view_width, preferred_view_height),
        convert_swapchain_array(swapchain_textures, swapchain_length),
        "",
    )));
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_pause_opengl() {
    STREAM_RENDERER.set(None);
    LOBBY_RENDERER.set(None)
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_update_hud_message_opengl(message: *const c_char) {
    LOBBY_RENDERER.with_borrow(|renderer| {
        if let Some(renderer) = renderer {
            renderer.update_hud_message(&unsafe { CStr::from_ptr(message) }.to_string_lossy());
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_start_stream_opengl(config: BalvrStreamConfig) {
    let view_resolution = UVec2::new(config.view_resolution_width, config.view_resolution_height);
    let swapchain_textures =
        convert_swapchain_array(config.swapchain_textures, config.swapchain_length);
    let foveated_encoding = config.enable_foveation.then_some(config.foveated_encoding);
    let upscaling = config.enable_upscaling.then_some(UpscalingConfig {
        edge_direction: config.upscaling_edge_direction,
        edge_sharpness: config.upscaling_edge_sharpness,
        edge_threshold: config.upscaling_edge_threshold,
        upscale_factor: config.upscale_factor,
    });

    let Some(graphics_context) = GRAPHICS_CONTEXT.with_borrow(|c| c.clone()) else {
        error!("balvr_start_stream_opengl called before balvr_initialize_opengl");
        return;
    };
    let swapchain_images = swapchain_textures.map(|eye| {
        eye.into_iter()
            .map(|color_image| PanelSwapchainImage {
                color_image,
                foveation_image: 0,
                foveation_size: UVec2::ZERO,
            })
            .collect()
    });
    STREAM_RENDERER.set(Some(StreamRenderer::new(
        graphics_context,
        view_resolution,
        balvr_graphics::compute_target_view_resolution(view_resolution, &upscaling),
        swapchain_images,
        SDR_FORMAT_VK.as_raw() as i64,
        foveated_encoding,
        true,
        false, // TODO: limited range fix config
        false, // TODO: 10-bit config
        1.0,   // TODO: encoding gamma config
        upscaling,
        false,
        None,
    )));
}

// todo: support hands
#[unsafe(no_mangle)]
pub extern "C" fn balvr_render_lobby_opengl(
    view_inputs: *const BalvrLobbyViewParams,
    render_background: bool,
) {
    let view_inputs = unsafe {
        [
            LobbyViewParams {
                swapchain_index: (*view_inputs).swapchain_index,
                view_params: balvr_common::from_capi_view_params(&(*view_inputs).view_params),
            },
            LobbyViewParams {
                swapchain_index: (*view_inputs.offset(1)).swapchain_index,
                view_params: balvr_common::from_capi_view_params(
                    &(*view_inputs.offset(1)).view_params,
                ),
            },
        ]
    };

    LOBBY_RENDERER.with_borrow(|renderer| {
        if let Some(renderer) = renderer {
            renderer.render(
                view_inputs,
                [
                    HandData {
                        grip_motion: None,
                        raw_grip_motion: None,
                        raw_aim_motion: None,
                        detached_grip_motion: None,
                        skeleton_joints: None,
                    },
                    HandData {
                        grip_motion: None,
                        raw_grip_motion: None,
                        raw_aim_motion: None,
                        detached_grip_motion: None,
                        skeleton_joints: None,
                    },
                ],
                None,
                vec![],
                render_background,
                false,
            );
        }
    });
}

/// view_params: array of 2
/// Pass the matched frame's centers when available, otherwise reuse the previous centers.
/// Pass null to use negotiated centers before the first update or when FFR is off.
/// When reusing the staged image, also reuse that image's metadata.
/// Safety: `foveation_center_shifts` must be null or point to an initialized
/// `float[2][2]` array, in left/right eye and X/Y order, that remains valid for this call.
/// The centers must be encoder-aligned. They are copied; the pointer is not retained.
#[unsafe(no_mangle)]
pub extern "C" fn balvr_render_stream_opengl(
    hardware_buffer: *mut c_void,
    view_params: *const BalvrStreamViewParams,
    foveation_center_shifts: *const [[f32; 2]; 2],
) {
    STREAM_RENDERER.with_borrow(|renderer| {
        if let Some(renderer) = renderer {
            let left_params = unsafe { &*view_params };
            let right_params = unsafe { &*view_params.offset(1) };
            let frame = (!hardware_buffer.is_null()).then(|| {
                let held = LAST_CAPI_FRAME.lock().clone();
                held.filter(|f| f.as_ptr() == hardware_buffer)
                    .unwrap_or_else(|| DecodedFrame::from_raw(hardware_buffer))
            });
            renderer.render(
                [frame, None],
                false,
                None,
                [
                    StreamViewParams {
                        swapchain_index: left_params.swapchain_index,
                        input_view_params: ViewParams {
                            pose: Pose::IDENTITY,
                            fov: balvr_common::from_capi_fov(&left_params.fov),
                        },
                        output_view_params: ViewParams {
                            pose: Pose {
                                orientation: balvr_common::from_capi_quat(
                                    &left_params.reprojection_rotation,
                                ),
                                position: Vec3::ZERO,
                            },
                            fov: balvr_common::from_capi_fov(&left_params.fov),
                        },
                    },
                    StreamViewParams {
                        swapchain_index: right_params.swapchain_index,
                        input_view_params: ViewParams {
                            pose: Pose::IDENTITY,
                            fov: balvr_common::from_capi_fov(&right_params.fov),
                        },
                        output_view_params: ViewParams {
                            pose: Pose {
                                orientation: balvr_common::from_capi_quat(
                                    &right_params.reprojection_rotation,
                                ),
                                position: Vec3::ZERO,
                            },
                            fov: balvr_common::from_capi_fov(&right_params.fov),
                        },
                    },
                ],
                None,
                [None, None],
                // # Safety: the caller provides either null or a valid 2x2 centers array.
                unsafe { foveation_center_shifts.as_ref() }
                    .map(|centers| centers.map(Vec2::from_array)),
                None,
            );
        }
    });
}

// Decoder-related interface

static DECODER_SOURCE: Mutex<Option<VideoDecoderSource>> = Mutex::new(None);
static LAST_CAPI_FRAME: Mutex<Option<DecodedFrame>> = Mutex::new(None);

#[repr(u8)]
pub enum BalvrMediacodecPropType {
    Float,
    Int32,
    Int64,
    String,
}

#[repr(C)]
pub union BalvrMediacodecPropValue {
    float_: f32,
    int32: i32,
    int64: i64,
    string: *const c_char,
}

#[repr(C)]
pub struct BalvrMediacodecOption {
    key: *const c_char,
    ty: BalvrMediacodecPropType,
    value: BalvrMediacodecPropValue,
}

#[repr(C)]
pub struct BalvrDecoderConfig {
    codec: BalvrCodecType,
    force_software_decoder: bool,
    max_buffering_frames: f32,
    buffering_history_weight: f32,
    options: *const BalvrMediacodecOption,
    options_count: u64,
    config_buffer: *const u8,
    config_buffer_size: u64,
}

/// balvr_initialize() must be called before balvr_create_decoder
#[unsafe(no_mangle)]
pub extern "C" fn balvr_create_decoder(config: BalvrDecoderConfig) {
    let config = VideoDecoderConfig {
        codec: match config.codec {
            BalvrCodecType::H264 => CodecType::H264,
            BalvrCodecType::Hevc => CodecType::Hevc,
            BalvrCodecType::AV1 => CodecType::AV1,
            BalvrCodecType::Pyrowave => CodecType::Pyrowave,
        },
        force_software_decoder: config.force_software_decoder,
        max_buffering_frames: config.max_buffering_frames,
        buffering_history_weight: config.buffering_history_weight,
        options: if !config.options.is_null() {
            let options =
                unsafe { slice::from_raw_parts(config.options, config.options_count as usize) };
            options
                .iter()
                .map(|option| unsafe {
                    let key = CStr::from_ptr(option.key).to_string_lossy().into_owned();
                    let prop = match option.ty {
                        BalvrMediacodecPropType::Float => MediacodecProperty {
                            ty: MediacodecPropType::Float,
                            value: option.value.float_.to_string(),
                        },
                        BalvrMediacodecPropType::Int32 => MediacodecProperty {
                            ty: MediacodecPropType::Int32,
                            value: option.value.int32.to_string(),
                        },
                        BalvrMediacodecPropType::Int64 => MediacodecProperty {
                            ty: MediacodecPropType::Int64,
                            value: option.value.int64.to_string(),
                        },
                        BalvrMediacodecPropType::String => MediacodecProperty {
                            ty: MediacodecPropType::String,
                            value: CStr::from_ptr(option.value.string)
                                .to_string_lossy()
                                .into_owned(),
                        },
                    };

                    (key, prop)
                })
                .collect()
        } else {
            vec![]
        },
        config_buffer: unsafe {
            slice::from_raw_parts(config.config_buffer, config.config_buffer_size as usize).to_vec()
        },
    };

    let (mut sink, source) =
        video_decoder::create_decoder(config, |maybe_timestamp: Result<Duration>| {
            if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
                match maybe_timestamp {
                    Ok(timestamp) => context.report_frame_decoded(timestamp),
                    Err(e) => context.report_fatal_decoder_error(&e.to_string()),
                }
            }
        });

    *DECODER_SOURCE.lock() = Some(source);

    if let Some(context) = &*CLIENT_CORE_CONTEXT.lock() {
        context.set_decoder_input_callback(Box::new(move |timestamp, eye_index, buffer| {
            // This API has no foveal inset support.
            eye_index != balvr_packets::FOVEAL_INSET_INDEX && sink.push_nal(timestamp, buffer)
        }));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_destroy_decoder() {
    *LAST_CAPI_FRAME.lock() = None;
    *DECODER_SOURCE.lock() = None;
}

// Returns true if the timestamp and buffer has been written to
#[unsafe(no_mangle)]
pub extern "C" fn balvr_get_frame(
    out_timestamp_ns: *mut u64,
    out_buffer_ptr: *mut *mut c_void,
) -> bool {
    if let Some(source) = &mut *DECODER_SOURCE.lock()
        && let Some((timestamp, frame)) = source.get_frame()
    {
        frame.wait_acquire_fence_cpu();
        let buffer_ptr = frame.as_ptr();
        *LAST_CAPI_FRAME.lock() = Some(frame);
        unsafe {
            *out_timestamp_ns = timestamp.as_nanos() as u64;
            *out_buffer_ptr = buffer_ptr;
        }

        true
    } else {
        false
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn balvr_rotation_delta(source: BalvrQuat, destination: BalvrQuat) -> BalvrQuat {
    balvr_common::to_capi_quat(
        &(balvr_common::from_capi_quat(&source).inverse()
            * balvr_common::from_capi_quat(&destination)),
    )
}
