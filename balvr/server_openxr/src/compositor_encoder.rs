//! VR compositor side of the native encoder: the game's eyes, the device they are shared on, and
//! the settings their encoders start with.

use crate::{
    encoder_ffi::{DYNAMIC_PARAMS, EYE_TRACKED_CENTERS, HEAD_POSE_QUEUE, settings_layout_matches},
    settings_bridge::{PictureFormat, bindings, encoder_settings},
};
use balvr_common::{Pose, settings_schema::Switch};
use balvr_server_core::ServerNegotiatedStreamingConfig;
use balvr_session::{BodyTrackingSinkConfig, ControllersEmulationMode};
use std::{sync::LazyLock, time::Duration};

pub static HEAD_POSE: LazyLock<balvr_common::parking_lot::Mutex<Pose>> =
    LazyLock::new(|| balvr_common::parking_lot::Mutex::new(Pose::IDENTITY));

unsafe extern "C" {
    fn balvr_openxr_device_init(settings: *const bindings::Settings, out_luid: *mut u64) -> bool;
    fn balvr_openxr_encoder_init(settings: *const bindings::Settings, out_luid: *mut u64) -> bool;
    fn balvr_openxr_encoder_shutdown();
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

pub fn make_settings(negotiated: Option<&ServerNegotiatedStreamingConfig>) -> bindings::Settings {
    let settings = balvr_server_core::settings();
    let video = &settings.video;

    let (controllers_enabled, controller_is_tracker, use_separate_hand_trackers) =
        if let Switch::Enabled(config) = &settings.headset.controllers {
            (
                true,
                matches!(config.emulation_mode, ControllersEmulationMode::ViveTracker),
                config
                    .hand_skeleton
                    .as_option()
                    .is_some_and(|c| c.steamvr_input_2_0),
            )
        } else {
            (false, false, false)
        };

    let body_tracking_vive_enabled =
        if let Switch::Enabled(config) = &settings.headset.body_tracking {
            matches!(config.sink, BodyTrackingSinkConfig::FakeViveTracker)
        } else if let Switch::Enabled(config) = &settings.headset.multimodal_tracking {
            config.detached_controllers_steamvr_sink
        } else {
            false
        };

    let foveated_encoding = negotiated.and_then(|n| n.foveated_encoding);
    let foveation_params = foveated_encoding.unwrap_or_default();
    let enable_color_correction = matches!(video.color_correction, Switch::Enabled(_));

    let (render_width, render_height, target_width, target_height, refresh_rate) =
        if let Some(n) = negotiated {
            (
                n.transcoding_view_resolution.x * 2,
                n.transcoding_view_resolution.y,
                n.emulated_headset_view_resolution.x * 2,
                n.emulated_headset_view_resolution.y,
                n.refresh_rate as i32,
            )
        } else {
            let openvr = balvr_server_core::steamvr_hmd_init_config();
            let eye_w = openvr.eye_resolution_width.max(1440);
            let eye_h = openvr.eye_resolution_height.max(1584);
            (
                eye_w * 2,
                eye_h,
                openvr.target_eye_resolution_width.max(eye_w) * 2,
                openvr.target_eye_resolution_height.max(eye_h),
                // Zero only before any client has ever negotiated a rate. Any real rate,
                // including 60Hz, is used as persisted.
                if openvr.refresh_rate == 0 {
                    72
                } else {
                    openvr.refresh_rate as i32
                },
            )
        };

    let format = if let Some(n) = negotiated {
        PictureFormat {
            codec: n.codec as i32,
            h264_profile: n.h264_profile as i32,
            use_10bit_encoder: n.use_10bit_encoder,
            encoding_gamma: n.encoding_gamma as f64,
            enable_hdr: n.enable_hdr,
            decoder_limits: n.decoder_limits,
        }
    } else {
        PictureFormat {
            codec: 0,
            h264_profile: 0,
            use_10bit_encoder: false,
            encoding_gamma: 1.0,
            enable_hdr: false,
            decoder_limits: None,
        }
    };
    let (enable_hdr, use_10bit_encoder) = (format.enable_hdr, format.use_10bit_encoder);

    bindings::Settings {
        m_refreshRate: refresh_rate,
        m_renderWidth: render_width,
        m_renderHeight: render_height,
        m_recommendedTargetWidth: target_width as i32,
        m_recommendedTargetHeight: target_height as i32,
        m_enableFoveatedEncoding: foveated_encoding.is_some(),
        m_foveatedEncoding: bindings::FfiFoveatedEncodingParams {
            encodedViewResolution: foveation_params.encoded_view_resolution,
            viewRatio: foveation_params.view_ratio,
            centerSize: foveation_params.center_size,
            centerShifts: foveation_params.center_shifts,
            edgeRatio: foveation_params.edge_ratio,
        },
        m_enableViveTrackerProxy: settings.headset.enable_vive_tracker_proxy,
        m_trackingRefOnly: settings.headset.tracking_ref_only,
        m_enableControllers: controllers_enabled,
        m_controllerIsTracker: controller_is_tracker,
        m_enableBodyTrackingFakeVive: body_tracking_vive_enabled,
        m_useSeparateHandTrackers: use_separate_hand_trackers,
        m_streamGeneration: balvr_server_core::compute_stream_settings_hash(&settings),
        m_framePipelineGeneration: balvr_server_core::compute_frame_pipeline_hash(
            render_width,
            render_height,
            enable_hdr,
            use_10bit_encoder,
            enable_color_correction,
            &settings,
        ),
        ..encoder_settings(
            &video.encoder_config,
            &video.bitrate,
            &video.color_correction,
            video.adapter_index,
            settings.connection.minimum_idr_interval_ms,
            format,
        )
    }
}

pub fn eye_size(settings: &bindings::Settings) -> (u32, u32, f32) {
    let eye_w = (settings.m_renderWidth / 2).max(1) as u32;
    let eye_h = settings.m_renderHeight.max(1) as u32;
    let refresh = (settings.m_refreshRate as f32).max(1.0);
    (eye_w, eye_h, refresh)
}
