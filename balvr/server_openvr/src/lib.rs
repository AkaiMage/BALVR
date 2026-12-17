#[cfg(test)]
mod center_roi_map_tests;
mod foveated_encoding;
mod graphics;
#[cfg(windows)]
mod openxr_session;
mod props;
mod tracking;
mod vsync;

#[allow(
    non_camel_case_types,
    non_upper_case_globals,
    dead_code,
    non_snake_case,
    clippy::unseparated_literal_suffix
)]
mod bindings {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}
use bindings::*;

use balvr_common::{
    BUTTON_INFO, HAND_LEFT_ID, HAND_RIGHT_ID, HAND_TRACKER_LEFT_ID, HAND_TRACKER_RIGHT_ID, HEAD_ID,
    Pose, ViewParams, error,
    glam::{EulerRot, Quat},
    parking_lot::{Mutex, RwLock},
    settings_schema::Switch,
    warn,
};
use balvr_filesystem as afs;
use balvr_packets::{ButtonValue, Haptics};
use balvr_server_core::{
    HandType, ServerCoreContext, ServerCoreEvent, ServerNegotiatedStreamingConfig,
};

use balvr_session::{BodyTrackingSinkConfig, CodecType, ControllersEmulationMode};
use foveated_encoding::EyeTrackedFoveation;
use std::{
    collections::{HashMap, VecDeque},
    ffi::{CString, OsStr, c_char, c_void},
    ptr,
    sync::{LazyLock, Once, mpsc},
    thread,
    time::{Duration, Instant},
};

const FOVEATION_CENTER_HISTORY_CAPACITY: usize = 360;

static SERVER_CORE_CONTEXT: RwLock<Option<ServerCoreContext>> = RwLock::new(None);
static LOCAL_VIEW_PARAMS: RwLock<[ViewParams; 2]> = RwLock::new([ViewParams::DUMMY; 2]);
pub(crate) static BUTTONS: LazyLock<Mutex<HashMap<u64, f32>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
#[derive(Clone, Copy)]
pub(crate) struct LiveStream {
    pub eye_w: u32,
    pub eye_h: u32,
    pub emulated_w: u32,
    pub emulated_h: u32,
    pub refresh: f32,
    pub codec: i32,
    pub h264_profile: i32,
    pub use_10bit: bool,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    // Client decoder limits for the codec; 0 when unknown.
    pub decoder_max_level: u32,
    pub decoder_high_tier: bool,
    pub decoder_max_bitrate: u64,
    pub foveated: Option<balvr_common::BalvrFoveatedEncodingParams>,
    /// Side of each eye's foveal inset square; 0 when the headset gets no inset.
    pub foveal_inset_size: u32,
}
impl LiveStream {
    pub const fn empty() -> Self {
        Self {
            eye_w: 0,
            eye_h: 0,
            emulated_w: 0,
            emulated_h: 0,
            refresh: 72.0,
            codec: 3,
            h264_profile: 0,
            use_10bit: false,
            encoding_gamma: 1.0,
            enable_hdr: false,
            decoder_max_level: 0,
            decoder_high_tier: false,
            decoder_max_bitrate: 0,
            foveated: None,
            foveal_inset_size: 0,
        }
    }
}
pub(crate) struct ConnectedSession {
    pub negotiated: ServerNegotiatedStreamingConfig,
    pub live: LiveStream,
    pub eye_tracked_foveation: Option<EyeTrackedFoveation>,
}
pub(crate) enum StreamingSession {
    Disconnected,
    Connected(Box<ConnectedSession>),
}
pub(crate) static STREAMING_SESSION: Mutex<StreamingSession> =
    Mutex::new(StreamingSession::Disconnected);
enum DynamicParamDelivery {
    Idle,
    Pending {
        bitrate_bps: u64,
        framerate: f32,
        remaining: u8,
    },
}
static DYNAMIC_PARAMS: Mutex<DynamicParamDelivery> = Mutex::new(DynamicParamDelivery::Idle);
static HEAD_POSE_QUEUE: Mutex<VecDeque<(Duration, Pose)>> = Mutex::new(VecDeque::new());
static FOVEATION_CENTER_QUEUE: Mutex<VecDeque<(Duration, [[f32; 2]; 2])>> =
    Mutex::new(VecDeque::new());
struct TransportToeHistory {
    queue: Mutex<VecDeque<(Duration, f32)>>,
    has_active: std::sync::atomic::AtomicBool,
}

impl TransportToeHistory {
    const fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            has_active: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn clear(&self) {
        let mut queue = self.queue.lock();
        queue.clear();
        self.has_active
            .store(false, std::sync::atomic::Ordering::Release);
    }

    fn record(&self, timestamp: Duration, toe_k: f32) {
        let clamped = toe_k.clamp(0.0, 1.0);
        if clamped <= 1e-4 && !self.has_active.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let mut queue = self.queue.lock();
        if clamped > 1e-4 {
            self.has_active
                .store(true, std::sync::atomic::Ordering::Release);
        }
        queue.push_back((timestamp, clamped));
        while queue.len() > FOVEATION_CENTER_HISTORY_CAPACITY {
            queue.pop_front();
        }
        if clamped <= 1e-4 && queue.iter().all(|(_, k)| *k <= 1e-4) {
            queue.clear();
            self.has_active
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }

    fn lookup(&self, timestamp: Duration) -> f32 {
        if !self.has_active.load(std::sync::atomic::Ordering::Acquire) {
            return 0.0;
        }
        self.queue
            .lock()
            .iter()
            .rev()
            .find(|(ts, _)| *ts == timestamp)
            .map_or(0.0, |(_, k)| *k)
    }
}

static TRANSPORT_TOE_HISTORY: TransportToeHistory = TransportToeHistory::new();
static EVENT_LOOP_HANDLE: Mutex<Option<thread::JoinHandle<()>>> = Mutex::new(None);
static IDLE_INIT_HANDLE: Mutex<Option<thread::JoinHandle<()>>> = Mutex::new(None);
static FACTORY_INIT_DATA: Mutex<Option<FactoryInitData>> = Mutex::new(None);

struct FactoryInitData {
    filesystem_layout: afs::Layout,
    early_hmd_initialization: bool,
}

fn ffi_amf_settings(amf: &balvr_session::AmfConfig) -> FfiAmfSettings {
    let encoder = &amf.encoder;
    let pa = &amf.pre_analysis_options;
    let av1 = &amf.av1;
    FfiAmfSettings {
        usage: amf.usage as u32,
        qualityPreset: amf.quality_preset as u32,
        rateControlMethod: amf.rate_control_method as u32,
        preencode: encoder.preencode as i64,
        qvbrQualityLevel: encoder.qvbr_quality_level,
        vbvBufferHundredths: encoder.vbv_buffer_hundredths,
        initialVbvFullness: encoder.initial_vbv_fullness,
        peakBitratePercent: encoder.peak_bitrate_percent,
        minQp: encoder.min_qp,
        maxQp: encoder.max_qp,
        minQpI: encoder.min_qp_i,
        maxQpI: encoder.max_qp_i,
        minQpP: encoder.min_qp_p,
        maxQpP: encoder.max_qp_p,
        qpI: encoder.qp_i,
        qpP: encoder.qp_p,
        qpB: encoder.qp_b,
        maxAuSize: encoder.max_au_size,
        gopSize: encoder.gop_size,
        hevcGopsPerIdr: encoder.hevc_gops_per_idr,
        intraPeriod: encoder.intra_period,
        maxRefFrames: encoder.max_ref_frames,
        intraRefreshSize: encoder.intra_refresh_size,
        slicesPerFrame: encoder.slices_per_frame,
        headerInsertionSpacing: encoder.header_insertion_spacing,
        headerInsertionMode: encoder.header_insertion_mode as i64,
        bPicPattern: encoder.b_pic_pattern,
        bPicDeltaQp: encoder.b_pic_delta_qp,
        refBPicDeltaQp: encoder.ref_b_pic_delta_qp,
        maxConsecutiveBFrames: encoder.max_consecutive_b_frames,
        bReference: encoder.b_reference as i64,
        maxLtrFrames: encoder.max_ltr_frames,
        ltrMode: encoder.ltr_mode as i64,
        profileLevel: encoder.profile_level,
        hevcTier: encoder.hevc_tier as i64,
        inputQueueSize: encoder.input_queue_size,
        encoderInstance: encoder.encoder_instance,
        maxTemporalLayers: encoder.max_temporal_layers,
        numTemporalLayers: encoder.num_temporal_layers,
        deblocking: encoder.deblocking as i64,
        enforceHrd: encoder.enforce_hrd as i64,
        skipFrame: encoder.skip_frame as i64,
        lowLatencyMode: encoder.low_latency_mode as i64,
        halfPixel: encoder.half_pixel as i64,
        quarterPixel: encoder.quarter_pixel as i64,
        adaptiveMiniGop: encoder.adaptive_mini_gop as i64,
        smartAccessVideo: encoder.smart_access_video as i64,
        multiHwInstance: encoder.multi_hw_instance as i64,
        paLookaheadDepth: pa.lookahead_depth,
        paSceneChangeDetection: pa.scene_change_detection as i64,
        paSceneChangeSensitivity: pa.scene_change_sensitivity as i64,
        paStaticSceneDetection: pa.static_scene_detection as i64,
        paStaticSceneSensitivity: pa.static_scene_sensitivity as i64,
        paFrameSad: pa.frame_sad as i64,
        paActivityType: pa.activity_type as i64,
        paLtr: pa.ltr as i64,
        paPaqMode: pa.paq_mode as i64,
        paTaqMode: pa.taq_mode as i64,
        paHmqbMode: pa.high_motion_quality_boost_mode as i64,
        paCaqStrength: pa.caq_strength as i64,
        paInitialQpAfterSceneChange: pa.initial_qp_after_scene_change,
        paMaxQpBeforeForceSkip: pa.max_qp_before_force_skip,
        av1LatencyMode: av1.latency_mode as i64,
        av1CdefMode: av1.cdef as i64,
        av1AqMode: av1.aq_mode as i64,
        av1ScreenContentTools: av1.screen_content_tools as i64,
        av1PaletteMode: av1.palette_mode as i64,
        av1ForceIntegerMv: av1.force_integer_mv as i64,
        av1ErrorResilientMode: av1.error_resilient_mode as i64,
        av1CdfUpdate: av1.cdf_update as i64,
        av1CdfFrameEndUpdate: av1.cdf_frame_end_update as i64,
        av1AlignmentMode: av1.alignment as i64,
        av1IntraRefreshMode: av1.intra_refresh_mode as i64,
        av1IntraRefreshStripes: av1.intra_refresh_stripes,
        av1MinQIndexIntra: av1.min_q_index_intra,
        av1MaxQIndexIntra: av1.max_q_index_intra,
        av1MinQIndexInter: av1.min_q_index_inter,
        av1MaxQIndexInter: av1.max_q_index_inter,
        av1QIndexIntra: av1.q_index_intra,
        av1QIndexInter: av1.q_index_inter,
        av1MinQIndexInterB: av1.min_q_index_inter_b,
        av1MaxQIndexInterB: av1.max_q_index_inter_b,
        av1QIndexInterB: av1.q_index_inter_b,
        enableAdaptiveFilter: amf.enable_adaptive_filter,
        centerBitratePriority: amf.center_bitrate_priority,
    }
}

fn make_settings(negotiated: Option<&ServerNegotiatedStreamingConfig>) -> Settings {
    let settings = balvr_server_core::settings();
    let video = &settings.video;
    let nvenc = &video.encoder_config.nvenc;
    let amf = &video.encoder_config.amf;
    let hdr = &video.encoder_config.hdr;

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

    let (
        enable_color_correction,
        brightness,
        contrast,
        saturation,
        gamma,
        sharpening,
        red,
        green,
        blue,
    ) = if let Switch::Enabled(config) = &video.color_correction {
        (
            true,
            config.brightness,
            config.contrast,
            config.saturation,
            usable_gamma(config.gamma),
            config.sharpening,
            config.red,
            config.green,
            config.blue,
        )
    } else {
        (false, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0)
    };

    // Resolution and refresh rate come from negotiation; fall back to persisted steamvr_hmd_init_config.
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
            (
                openvr.eye_resolution_width * 2,
                openvr.eye_resolution_height,
                openvr.target_eye_resolution_width * 2,
                openvr.target_eye_resolution_height,
                openvr.refresh_rate as i32,
            )
        };

    // Encoder params determined by negotiation; default to zero before any client connects.
    let (codec, h264_profile, use_10bit_encoder, encoding_gamma, enable_hdr) =
        if let Some(n) = negotiated {
            (
                n.codec as i32,
                n.h264_profile as i32,
                n.use_10bit_encoder,
                n.encoding_gamma as f64,
                n.enable_hdr,
            )
        } else {
            (0, 0, false, 0.0, false)
        };
    let decoder_limits = negotiated.and_then(|n| n.decoder_limits);

    // The vsync grid runs at the rate the driver is told about, set here so the announcer never
    // has to read a setting back across the boundary.
    vsync::set_refresh_rate(refresh_rate as f32);

    Settings {
        m_refreshRate: refresh_rate,
        m_renderWidth: render_width,
        m_renderHeight: render_height,
        m_recommendedTargetWidth: target_width as i32,
        m_recommendedTargetHeight: target_height as i32,
        m_nAdapterIndex: video.adapter_index as i32,
        m_enableFoveatedEncoding: foveated_encoding.is_some(),
        m_foveatedEncoding: FfiFoveatedEncodingParams {
            encodedViewResolution: foveation_params.encoded_view_resolution,
            viewRatio: foveation_params.view_ratio,
            centerSize: foveation_params.center_size,
            centerShifts: foveation_params.center_shifts,
            edgeRatio: foveation_params.edge_ratio,
        },
        m_enableColorCorrection: enable_color_correction,
        m_brightness: brightness,
        m_contrast: contrast,
        m_saturation: saturation,
        m_gamma: gamma,
        m_sharpening: sharpening,
        m_gazeAaStrength: if cfg!(target_os = "linux")
            && settings.headset.eye_tracking.linux_dfr_vrs
        {
            settings.headset.eye_tracking.linux_gaze_aa.clamp(0.0, 1.0)
        } else {
            0.0
        },
        m_red: red,
        m_green: green,
        m_blue: blue,
        m_grainFilterThreshold: video
            .grain_filter
            .as_option()
            .map_or(0.0, |filter| filter.threshold),
        m_codec: codec,
        m_h264Profile: h264_profile,
        m_use10bitEncoder: use_10bit_encoder,
        m_encodingGamma: encoding_gamma,
        m_enableHdr: enable_hdr,
        m_decoderMaxLevel: decoder_limits.map_or(0, |l| l.max_level),
        m_decoderHighTier: decoder_limits.is_some_and(|l| l.high_tier),
        m_decoderMaxBitrate: decoder_limits.map_or(0, |l| l.max_bitrate_bps),
        m_forceHdrSrgbCorrection: hdr.force_hdr_srgb_correction,
        m_clampHdrExtendedRange: hdr.clamp_hdr_extended_range,
        m_enableAmfPreAnalysis: amf.enable_pre_analysis,
        m_enableVbaq: video.encoder_config.enable_vbaq,
        m_enableAmfHmqb: amf.enable_hmqb,
        m_useAmfPreproc: amf.use_preproc,
        m_amfPreProcSigma: amf.preproc_sigma,
        m_amfPreProcTor: amf.preproc_tor,
        m_amf: ffi_amf_settings(amf),
        m_encoderQualityPreset: video.encoder_config.quality_preset as u32,
        m_amdBitrateCorruptionFix: video.bitrate.image_corruption_fix,
        m_nvencQualityPreset: nvenc.quality_preset as u32,
        m_rateControlMode: video.encoder_config.rate_control_mode as u32,
        m_fillerData: video.encoder_config.filler_data,
        m_entropyCoding: video.encoder_config.entropy_coding as u32,
        m_forceSwEncoding: video.encoder_config.software.force_software_encoding,
        m_swThreadCount: video.encoder_config.software.thread_count,
        m_pyrowaveChroma: video.encoder_config.pyrowave_chroma as u32,
        m_fovealInsetSize: negotiated.and_then(|n| n.foveal_inset_size).unwrap_or(0),
        m_fovealInsetBitrateMbps: video
            .foveal_chroma_inset
            .as_option()
            .map(|config| config.bitrate_mbps)
            .unwrap_or(0),
        m_nvencTuningPreset: nvenc.tuning_preset as u32,
        m_nvencMultiPass: nvenc.multi_pass as u32,
        m_nvencAdaptiveQuantizationMode: nvenc.adaptive_quantization_mode as u32,
        m_nvencLowDelayKeyFrameScale: nvenc.low_delay_key_frame_scale,
        m_nvencRefreshRate: nvenc.refresh_rate,
        m_nvencEnableIntraRefresh: nvenc.enable_intra_refresh,
        m_nvencIntraRefreshPeriod: nvenc.intra_refresh_period,
        m_nvencIntraRefreshCount: nvenc.intra_refresh_count,
        m_nvencMaxNumRefFrames: nvenc.max_num_ref_frames,
        m_nvencGopLength: nvenc.gop_length,
        m_nvencPFrameStrategy: nvenc.p_frame_strategy,
        m_nvencRateControlMode: nvenc.rate_control_mode,
        m_nvencRcBufferSize: nvenc.rc_buffer_size,
        m_nvencRcInitialDelay: nvenc.rc_initial_delay,
        m_nvencRcMaxBitrate: nvenc.rc_max_bitrate,
        m_nvencRcAverageBitrate: nvenc.rc_average_bitrate,
        m_nvencEnableWeightedPrediction: nvenc.enable_weighted_prediction,
        m_minimumIdrIntervalMs: settings.connection.minimum_idr_interval_ms,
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
    }
}

fn spawn_event_loop(events_receiver: mpsc::Receiver<ServerCoreEvent>) {
    let handle = thread::spawn(move || {
        if let Some(context) = &*SERVER_CORE_CONTEXT.read() {
            context.start_connection();
        }

        let mut last_resync = Instant::now();
        let mut steamvr_eye_gaze = tracking::SteamvrEyeGaze::default();
        let mut eye_tracking_report = tracking::EyeTrackingReport::default();
        let mut prev_sampled_head: Option<Quat> = None;
        let mut prev_predicted_head: Option<Quat> = None;
        let mut last_head_jump_log: Option<Instant> = None;
        let mut cached_tracking_settings_gen: u64 = 0;
        let mut cached_tracking_settings = (false, false, None, None);
        loop {
            let Ok(event) = events_receiver.recv() else {
                break;
            };

            match event {
                ServerCoreEvent::SetOpenvrProperty { device_id, prop } => {
                    props::set_openvr_prop(None, device_id, prop)
                }
                ServerCoreEvent::ClientConnected(config) => unsafe {
                    FOVEATION_CENTER_QUEUE.lock().clear();
                    TRANSPORT_TOE_HISTORY.clear();
                    *DYNAMIC_PARAMS.lock() = DynamicParamDelivery::Idle;
                    let eye_tracked_foveation = config
                        .foveated_encoding
                        .filter(|_| {
                            balvr_server_core::settings()
                                .headset
                                .eye_tracking
                                .foveated_encoding
                        })
                        .map(|params| {
                            EyeTrackedFoveation::new(params, config.transcoding_view_resolution)
                        });
                    let live = LiveStream {
                        eye_w: config.transcoding_view_resolution.x,
                        eye_h: config.transcoding_view_resolution.y,
                        emulated_w: config.emulated_headset_view_resolution.x,
                        emulated_h: config.emulated_headset_view_resolution.y,
                        refresh: config.refresh_rate,
                        codec: config.codec as i32,
                        h264_profile: config.h264_profile as i32,
                        use_10bit: config.use_10bit_encoder,
                        encoding_gamma: config.encoding_gamma,
                        enable_hdr: config.enable_hdr,
                        decoder_max_level: config.decoder_limits.map_or(0, |l| l.max_level),
                        decoder_high_tier: config.decoder_limits.is_some_and(|l| l.high_tier),
                        decoder_max_bitrate: config.decoder_limits.map_or(0, |l| l.max_bitrate_bps),
                        foveated: config.foveated_encoding,
                        foveal_inset_size: config.foveal_inset_size.unwrap_or(0),
                    };
                    *STREAMING_SESSION.lock() =
                        StreamingSession::Connected(Box::new(ConnectedSession {
                            negotiated: config.clone(),
                            live,
                            eye_tracked_foveation,
                        }));
                    if InitializeStreaming(make_settings(Some(&config))) {
                        RequestDriverResync();
                    } else {
                        SERVER_CORE_CONTEXT.write().take();

                        ShutdownSteamvr();
                    }
                },

                ServerCoreEvent::ClientDisconnected => unsafe {
                    *STREAMING_SESSION.lock() = StreamingSession::Disconnected;
                    *DYNAMIC_PARAMS.lock() = DynamicParamDelivery::Idle;
                    #[cfg(windows)]
                    openxr_session::clear_bitrate();
                    DeinitializeStreaming();
                    FOVEATION_CENTER_QUEUE.lock().clear();
                    TRANSPORT_TOE_HISTORY.clear();
                },
                ServerCoreEvent::StreamSettingsChanged => unsafe {
                    let config = match &*STREAMING_SESSION.lock() {
                        StreamingSession::Connected(session) => Some(session.negotiated.clone()),
                        StreamingSession::Disconnected => None,
                    };
                    if let Some(config) = config {
                        ApplyStreamSettings(make_settings(Some(&config)));
                    }
                },
                ServerCoreEvent::RefreshRateChanged(refresh_rate) => unsafe {
                    // The OpenXR compositor reads the rate from this snapshot and restarts its own
                    // encoder when it changes.
                    if let StreamingSession::Connected(session) = &mut *STREAMING_SESSION.lock() {
                        session.live.refresh = refresh_rate;
                    }
                    vsync::set_refresh_rate(refresh_rate);
                    ChangeStreamRefreshRate(refresh_rate);
                },
                ServerCoreEvent::Battery(info) => unsafe {
                    SetBattery(info.device_id, info.gauge_value, info.is_plugged)
                },
                ServerCoreEvent::PlayspaceSync(bounds) => unsafe {
                    SetChaperoneArea(bounds.x, bounds.y)
                },
                ServerCoreEvent::LocalViewParams(params) => unsafe {
                    warn!(
                        "[JUMP-DIAG] server LocalViewParams: L_fov={:?} R_fov={:?}",
                        params[0].fov, params[1].fov
                    );
                    *LOCAL_VIEW_PARAMS.write() = params;
                    if let StreamingSession::Connected(session) = &mut *STREAMING_SESSION.lock()
                        && let Some(foveation) = &mut session.eye_tracked_foveation
                    {
                        foveation.view_params = Some(params);
                    }

                    let ffi_params = [
                        tracking::to_ffi_view_params(params[0]),
                        tracking::to_ffi_view_params(params[1]),
                    ];
                    SetLocalViewParams(ffi_params.as_ptr());
                },
                ServerCoreEvent::Tracking { poll_timestamp } => {
                    let settings_gen = balvr_server_core::settings_generation();
                    if settings_gen != cached_tracking_settings_gen {
                        cached_tracking_settings = balvr_server_core::with_settings(|settings| {
                            let headset = &settings.headset;
                            let controllers = headset.controllers.as_option().filter(|c| c.tracked);
                            (
                                headset.body_tracking.enabled(),
                                headset
                                    .multimodal_tracking
                                    .as_option()
                                    .is_some_and(|c| c.detached_controllers_steamvr_sink),
                                controllers.map(|c| {
                                    (
                                        (
                                            c.left_controller_position_offset,
                                            c.left_controller_rotation_offset,
                                        ),
                                        tracking::ControllerPredictionConfig {
                                            scale: c.prediction_scale,
                                            max_prediction_ms: c.max_prediction_ms,
                                            swing_reversal_damping: c.swing_reversal_damping,
                                        },
                                    )
                                }),
                                controllers.and_then(|c| {
                                    c.hand_skeleton.as_option().map(|h| {
                                        let offsets = (
                                            c.left_hand_tracking_position_offset,
                                            c.left_hand_tracking_rotation_offset,
                                        );
                                        (offsets, h.steamvr_input_2_0, h.predict)
                                    })
                                }),
                            )
                        });
                        cached_tracking_settings_gen = settings_gen;
                    }
                    let (track_body, detached_controllers, controller_settings, hand_settings) =
                        cached_tracking_settings;

                    if let Some(context) = &*SERVER_CORE_CONTEXT.read() {
                        let motion_to_photon = context.get_motion_to_photon_latency();
                        let target_timestamp = poll_timestamp + motion_to_photon;
                        let controllers_pose_time_offset = context.get_tracker_pose_time_offset();

                        // Acquire tracking_manager.read() once for the entire tracking tick
                        // instead of 14-16 separate lock acquisitions.
                        let (
                            head_motion,
                            eye_sample,
                            ffi_left_controller_motion,
                            ffi_right_controller_motion,
                            ffi_left_hand_skeleton,
                            ffi_right_hand_skeleton,
                            use_separate_hand_trackers,
                            predict_hand_skeleton,
                            ffi_body_tracker_motions,
                            ffi_body_tracker_len,
                        ) = context.with_tracking_manager(|tm| {
                            let head_motion = tm.get_device_motion(*HEAD_ID, poll_timestamp);
                            let eye_sample = tm.get_eye_sample(poll_timestamp).unwrap_or_default();

                            let (ffi_left_controller_motion, ffi_right_controller_motion) =
                                if let Some((offsets, prediction)) = controller_settings {
                                    let build_ctrl = |id: u64| {
                                        tm.get_device_motion(id, poll_timestamp).map(|motion| {
                                            let accel = tm.get_device_acceleration_with_current(
                                                id,
                                                poll_timestamp,
                                                motion,
                                            );
                                            let motion = tracking::predict_controller_for_steamvr(
                                                motion,
                                                accel,
                                                motion_to_photon,
                                                controllers_pose_time_offset,
                                                prediction,
                                            );
                                            let motion = tracking::offset_controller_motion(
                                                offsets, id, motion,
                                            );
                                            tracking::to_ffi_motion(id, motion)
                                        })
                                    };
                                    (build_ctrl(*HAND_LEFT_ID), build_ctrl(*HAND_RIGHT_ID))
                                } else {
                                    (None, None)
                                };

                            let (
                                ffi_left_hand_skeleton,
                                ffi_right_hand_skeleton,
                                use_separate_hand_trackers,
                                predict_hand_skeleton,
                            ) = if let Some((offsets, separate, predict)) = hand_settings {
                                let left_hand_skeleton = tm
                                    .get_hand_skeleton(HandType::Left, poll_timestamp)
                                    .map(|s| {
                                        tracking::to_openvr_ffi_hand_skeleton(
                                            offsets,
                                            *HAND_LEFT_ID,
                                            s,
                                        )
                                    });
                                let right_hand_skeleton = tm
                                    .get_hand_skeleton(HandType::Right, poll_timestamp)
                                    .map(|s| {
                                        tracking::to_openvr_ffi_hand_skeleton(
                                            offsets,
                                            *HAND_RIGHT_ID,
                                            s,
                                        )
                                    });
                                (left_hand_skeleton, right_hand_skeleton, separate, predict)
                            } else {
                                (None, None, false, false)
                            };

                            let mut body_buf = [FfiDeviceMotion::default(); 8];
                            let mut body_len = 0usize;
                            if track_body || detached_controllers {
                                for &id in tracking::BODY_TRACKER_IDS.iter() {
                                    if body_len < body_buf.len()
                                        && let Some(motion) =
                                            tm.get_device_motion(id, poll_timestamp)
                                    {
                                        body_buf[body_len] = tracking::to_ffi_motion(id, motion);
                                        body_len += 1;
                                    }
                                }
                            }

                            (
                                head_motion,
                                eye_sample,
                                ffi_left_controller_motion,
                                ffi_right_controller_motion,
                                ffi_left_hand_skeleton,
                                ffi_right_hand_skeleton,
                                use_separate_hand_trackers,
                                predict_hand_skeleton,
                                body_buf,
                                body_len,
                            )
                        });

                        let predicted_head_motion = head_motion
                            .map(|motion| motion.predict(poll_timestamp, target_timestamp));
                        if let (Some(sampled), Some(predicted)) =
                            (head_motion, predicted_head_motion)
                        {
                            let sampled_step = prev_sampled_head.map_or(0.0, |prev| {
                                prev.angle_between(sampled.pose.orientation).to_degrees()
                            });
                            let pred_step = prev_predicted_head.map_or(0.0, |prev| {
                                prev.angle_between(predicted.pose.orientation).to_degrees()
                            });
                            if (sampled_step > 3.5 || (pred_step > 3.5 && sampled_step < 0.4))
                                && last_head_jump_log
                                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(50))
                            {
                                last_head_jump_log = Some(Instant::now());
                                let dq = prev_predicted_head.map_or(Quat::IDENTITY, |prev| {
                                    (prev.inverse() * predicted.pose.orientation).normalize()
                                });
                                let (yaw, pitch, roll) = dq.to_euler(EulerRot::YXZ);
                                warn!(
                                    "[JUMP-DIAG] server tracking: pred_step={:.2}deg (pitch={:+.2} yaw={:+.2} roll={:+.2}) sampled_step={:.2}deg mtp={:.1}ms ang_vel=({:+.1},{:+.1},{:+.1})deg/s",
                                    pred_step,
                                    pitch.to_degrees(),
                                    yaw.to_degrees(),
                                    roll.to_degrees(),
                                    sampled_step,
                                    motion_to_photon.as_secs_f64() * 1000.0,
                                    sampled.angular_velocity.x.to_degrees(),
                                    sampled.angular_velocity.y.to_degrees(),
                                    sampled.angular_velocity.z.to_degrees(),
                                );
                            }
                            prev_sampled_head = Some(sampled.pose.orientation);
                            prev_predicted_head = Some(predicted.pose.orientation);
                        }

                        if let StreamingSession::Connected(session) = &mut *STREAMING_SESSION.lock()
                            && let Some(foveation) = &mut session.eye_tracked_foveation
                        {
                            // The frame is rendered with the predicted head orientation.
                            let head_correction = head_motion.zip(predicted_head_motion).map_or(
                                Quat::IDENTITY,
                                |(sampled, predicted)| {
                                    predicted.pose.orientation.inverse() * sampled.pose.orientation
                                },
                            );
                            foveation.update(
                                poll_timestamp,
                                eye_sample,
                                head_correction,
                                Instant::now(),
                            );
                        }
                        unsafe { SetEyeGaze(steamvr_eye_gaze.update(eye_sample, Instant::now())) };
                        eye_tracking_report.note(&eye_sample, Instant::now());

                        let ffi_head_motion = predicted_head_motion.map(|motion| {
                            let mut head_pose_queue_lock = HEAD_POSE_QUEUE.lock();
                            head_pose_queue_lock.push_back((poll_timestamp, motion.pose));
                            while head_pose_queue_lock.len() > 360 {
                                head_pose_queue_lock.pop_front();
                            }

                            tracking::to_ffi_motion(*HEAD_ID, motion)
                        });

                        let ffi_left_hand_data = FfiHandData {
                            controllerMotion: if let Some(motion) = &ffi_left_controller_motion {
                                motion
                            } else {
                                ptr::null()
                            },
                            handSkeleton: if let Some(skeleton) = &ffi_left_hand_skeleton {
                                skeleton
                            } else {
                                ptr::null()
                            },
                            isHandTracker: use_separate_hand_trackers
                                && ffi_left_controller_motion.is_none()
                                && ffi_left_hand_skeleton.is_some(),
                            predictHandSkeleton: predict_hand_skeleton,
                        };
                        let ffi_right_hand_data = FfiHandData {
                            controllerMotion: if let Some(motion) = &ffi_right_controller_motion {
                                motion
                            } else {
                                ptr::null()
                            },
                            handSkeleton: if let Some(skeleton) = &ffi_right_hand_skeleton {
                                skeleton
                            } else {
                                ptr::null()
                            },
                            isHandTracker: use_separate_hand_trackers
                                && ffi_right_controller_motion.is_none()
                                && ffi_right_hand_skeleton.is_some(),
                            predictHandSkeleton: predict_hand_skeleton,
                        };

                        // There are two pairs of controllers/hand tracking devices registered in
                        // OpenVR, two lefts and two rights. If enabled with use_separate_hand_trackers,
                        // we select at runtime which device to use (selected for left and right hand
                        // independently. Selection is done by setting deviceIsConnected.
                        unsafe {
                            SetTracking(
                                poll_timestamp.as_nanos() as _,
                                controllers_pose_time_offset.as_secs_f32(),
                                ffi_head_motion
                                    .as_ref()
                                    .map_or(ptr::null(), |motion| motion),
                                ffi_left_hand_data,
                                ffi_right_hand_data,
                                ffi_body_tracker_motions.as_ptr(),
                                ffi_body_tracker_len as i32,
                            )
                        };
                    }
                }
                ServerCoreEvent::Buttons(entries) => {
                    let mut buttons_lock = BUTTONS.lock();
                    for entry in entries {
                        let value = match entry.value {
                            ButtonValue::Binary(value) => FfiButtonValue {
                                type_: FfiButtonType_BUTTON_TYPE_BINARY,
                                __bindgen_anon_1: FfiButtonValue__bindgen_ty_1 {
                                    binary: value.into(),
                                },
                            },

                            ButtonValue::Scalar(value) => FfiButtonValue {
                                type_: FfiButtonType_BUTTON_TYPE_SCALAR,
                                __bindgen_anon_1: FfiButtonValue__bindgen_ty_1 { scalar: value },
                            },
                        };
                        unsafe { SetButton(entry.path_id, value) };
                        buttons_lock.insert(
                            entry.path_id,
                            match entry.value {
                                ButtonValue::Binary(pressed) => f32::from(pressed),
                                ButtonValue::Scalar(value) => value,
                            },
                        );
                    }
                }
                ServerCoreEvent::RequestIDR => {
                    #[cfg(windows)]
                    openxr_session::note_idr();
                    unsafe { RequestIDR() }
                }
                ServerCoreEvent::GameRenderLatencyFeedback(game_latency) => {
                    if cfg!(target_os = "linux") && game_latency.as_secs_f32() > 0.25 {
                        let now = Instant::now();
                        if now.saturating_duration_since(last_resync).as_secs_f32() > 0.1 {
                            last_resync = now;
                            warn!("Desync detected. Attempting recovery.");
                            unsafe {
                                RequestDriverResync();
                            }
                        }
                    }
                }
                ServerCoreEvent::ShutdownPending | ServerCoreEvent::RestartPending => {
                    // Dropping the context
                    SERVER_CORE_CONTEXT.write().take();

                    // todo: send different HUD message for shutdown or restart
                    unsafe { ShutdownSteamvr() };
                }
                ServerCoreEvent::ProximityState(headset_is_worn) => unsafe {
                    SetProximityState(headset_is_worn)
                },
                ServerCoreEvent::DesktopClientConnected(_)
                | ServerCoreEvent::DesktopPointer(_)
                | ServerCoreEvent::DesktopScroll(_)
                | ServerCoreEvent::DesktopCursor(_)
                | ServerCoreEvent::DesktopSelect(_)
                | ServerCoreEvent::DesktopLook(_)
                | ServerCoreEvent::DesktopRequestIdr(_)
                | ServerCoreEvent::DesktopClosePanel(_)
                | ServerCoreEvent::DesktopDetail(_)
                | ServerCoreEvent::DesktopGaze(_)
                | ServerCoreEvent::DesktopOpenVideo(_)
                | ServerCoreEvent::DesktopPlayer(_)
                | ServerCoreEvent::DesktopKey(_) => {}
            }
        }

        unsafe { ShutdownOpenvrClient() };
    });
    *EVENT_LOOP_HANDLE.lock() = Some(handle);
}

#[unsafe(export_name = "DriverReadyIdle")]
extern "C" fn driver_ready_idle(set_default_chap: bool) {
    let handle = thread::spawn(move || {
        unsafe { InitOpenvrClient() };

        if set_default_chap {
            // call this when inside a new thread. Calling this on the parent thread will crash SteamVR
            unsafe {
                SetChaperoneArea(2.0, 2.0);
            }
        }
    });
    *IDLE_INIT_HANDLE.lock() = Some(handle);
}

/// # Safety
/// `instance_ptr` is a valid pointer to a `TrackedDevice` instance
#[unsafe(export_name = "RegisterButtons")]
pub unsafe extern "C" fn register_buttons(instance_ptr: *mut c_void, device_id: u64) {
    let mapped_device_id = if device_id == *HAND_TRACKER_LEFT_ID {
        *HAND_LEFT_ID
    } else if device_id == *HAND_TRACKER_RIGHT_ID {
        *HAND_RIGHT_ID
    } else {
        device_id
    };

    for button_id in balvr_server_core::registered_button_set() {
        if let Some(info) = BUTTON_INFO.get(&button_id) {
            if info.device_id == mapped_device_id {
                unsafe { RegisterButton(instance_ptr, button_id) };
            }
        } else {
            error!("Cannot register unrecognized button ID {button_id}");
        }
    }
}

#[unsafe(export_name = "HapticsSend")]
extern "C" fn send_haptics(device_id: u64, duration_s: f32, frequency: f32, amplitude: f32) {
    if let Ok(duration) = Duration::try_from_secs_f32(duration_s)
        && let Some(context) = &*SERVER_CORE_CONTEXT.read()
    {
        context.send_haptics(Haptics {
            device_id,
            duration,
            frequency,
            amplitude,
        });
    }
}

#[unsafe(export_name = "SetGameWindowPid")]
extern "C" fn set_game_window_pid(pid: u32) {
    balvr_server_core::game_window::set_active_game_pid((pid != 0).then_some(pid));
}

#[unsafe(export_name = "ClearGameWindowPid")]
extern "C" fn clear_game_window_pid(pid: u32) {
    balvr_server_core::game_window::clear_active_game_pid(pid);
}

#[unsafe(export_name = "SetVideoConfigNals")]
extern "C" fn set_video_config_nals(buffer_ptr: *const u8, len: i32, codec: i32) {
    let codec = match codec {
        0 => CodecType::H264,
        1 => CodecType::Hevc,
        3 => CodecType::Pyrowave,
        _ => CodecType::AV1,
    };

    let config_buffer = if len == 0 {
        Vec::new()
    } else if len > 0 && !buffer_ptr.is_null() {
        unsafe { std::slice::from_raw_parts(buffer_ptr, len as usize) }.to_vec()
    } else {
        return;
    };

    if let Some(context) = &*SERVER_CORE_CONTEXT.read() {
        context.set_video_config_nals(config_buffer, codec);
    }
}

#[unsafe(export_name = "GetEyeTrackedFoveationCenters")]
extern "C" fn get_eye_tracked_foveation_centers(timestamp_ns: u64) -> FfiFoveationCenters {
    let centers = match &*STREAMING_SESSION.lock() {
        StreamingSession::Connected(session) => session
            .eye_tracked_foveation
            .as_ref()
            .and_then(|foveation| foveation.centers(Duration::from_nanos(timestamp_ns))),
        StreamingSession::Disconnected => None,
    };

    FfiFoveationCenters {
        valid: centers.is_some(),
        centerShifts: centers.unwrap_or_default(),
    }
}

#[unsafe(export_name = "GetVrOcclusionMask")]
extern "C" fn get_vr_occlusion_mask(timestamp_ns: u64) -> FfiVrOcclusionMask {
    let empty = FfiVrOcclusionMask {
        count: 0,
        quads: [FfiVrOcclusionQuad {
            position: [0.0; 3],
            orientation: [0.0, 0.0, 0.0, 1.0],
            size: [0.0; 2],
        }; 4],
        eyes: [FfiVrOcclusionEye {
            position: [0.0; 3],
            orientation: [0.0, 0.0, 0.0, 1.0],
            fov: [0.0; 4],
        }; 2],
    };
    if !balvr_server_core::has_vr_occlusion_quads() {
        return empty;
    }
    let Some((global_view_params, _)) = frame_view_params(Duration::from_nanos(timestamp_ns))
    else {
        return empty;
    };
    let quads = match &*SERVER_CORE_CONTEXT.read() {
        Some(context) => context.vr_occlusion_quads_recentered(),
        None => return empty,
    };
    if quads.is_empty() {
        return empty;
    }
    let mut out = empty;
    let count = quads.len().min(4);
    out.count = count as u32;
    for (dst, src) in out.quads.iter_mut().zip(quads.iter().take(count)) {
        dst.position = src.position;
        dst.orientation = src.orientation;
        dst.size = src.size;
    }
    for (dst, view) in out.eyes.iter_mut().zip(global_view_params.iter()) {
        dst.position = view.pose.position.to_array();
        dst.orientation = view.pose.orientation.to_array();
        dst.fov = [view.fov.left, view.fov.right, view.fov.up, view.fov.down];
    }
    out
}

#[unsafe(export_name = "CloneHeadPoseForRecomposite")]
extern "C" fn clone_head_pose_for_recomposite(
    src_timestamp_ns: u64,
    dst_timestamp_ns: u64,
) -> bool {
    if !balvr_server_core::has_vr_pc_overlay_panels() {
        return false;
    }
    let src_ts = Duration::from_nanos(src_timestamp_ns);
    let dst_ts = Duration::from_nanos(dst_timestamp_ns);
    let mut queue = HEAD_POSE_QUEUE.lock();
    let Some(pose) = queue
        .iter()
        .rev()
        .find_map(|(ts, p)| (*ts == src_ts).then_some(*p))
    else {
        return false;
    };
    queue.push_back((dst_ts, pose));
    while queue.len() > 360 {
        queue.pop_front();
    }
    true
}

#[unsafe(export_name = "GetVrPcOverlayQuads")]
extern "C" fn get_vr_pc_overlay_quads(timestamp_ns: u64) -> FfiVrPcOverlayMask {
    let empty = FfiVrPcOverlayMask {
        count: 0,
        quads: [FfiVrPcOverlayQuad {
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
        eyes: [FfiVrOcclusionEye {
            position: [0.0; 3],
            orientation: [0.0, 0.0, 0.0, 1.0],
            fov: [0.0; 4],
        }; 2],
    };
    if !balvr_server_core::has_vr_pc_overlay_panels() {
        return empty;
    }
    let Some((global_view_params, _)) = frame_view_params(Duration::from_nanos(timestamp_ns))
    else {
        return empty;
    };
    let quads = match &*SERVER_CORE_CONTEXT.read() {
        Some(context) => context.vr_pc_overlay_quads_recentered(),
        None => return empty,
    };
    if quads.is_empty() {
        return empty;
    }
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
    for (dst, view) in out.eyes.iter_mut().zip(global_view_params.iter()) {
        dst.position = view.pose.position.to_array();
        dst.orientation = view.pose.orientation.to_array();
        dst.fov = [view.fov.left, view.fov.right, view.fov.up, view.fov.down];
    }
    out
}

#[unsafe(export_name = "ReportEncoderFoveationCenters")]
extern "C" fn report_encoder_foveation_centers(
    timestamp_ns: u64,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
) {
    let queue_mut = &mut *FOVEATION_CENTER_QUEUE.lock();
    queue_mut.push_back((
        Duration::from_nanos(timestamp_ns),
        [[left_x, left_y], [right_x, right_y]],
    ));
    while queue_mut.len() > FOVEATION_CENTER_HISTORY_CAPACITY {
        queue_mut.pop_front();
    }
}

#[unsafe(export_name = "GetTransportToeConfig")]
extern "C" fn get_transport_toe_config(out_strength: *mut f32, out_adaptive: *mut bool) {
    let (strength, adaptive) = balvr_server_core::cached_transport_toe_config();
    if !out_strength.is_null() {
        unsafe { *out_strength = strength };
    }
    if !out_adaptive.is_null() {
        unsafe { *out_adaptive = adaptive };
    }
}

#[unsafe(export_name = "ReportEncoderTransportToe")]
extern "C" fn report_encoder_transport_toe(timestamp_ns: u64, toe_k: f32) {
    TRANSPORT_TOE_HISTORY.record(Duration::from_nanos(timestamp_ns), toe_k);
}

#[unsafe(export_name = "VideoSend")]
extern "C" fn send_video(
    timestamp_ns: u64,
    buffer_ptr: *mut u8,
    len: i32,
    is_idr: bool,
    is_frame_complete: bool,
    eye_index: u8,
) {
    if let Some(context) = &*SERVER_CORE_CONTEXT.read() {
        let timestamp = Duration::from_nanos(timestamp_ns);
        let Some(buffer) = ffi_buffer(buffer_ptr, len) else {
            return;
        };
        let Some((global_view_params, foveation_center_shifts)) = frame_view_params(timestamp)
        else {
            // We can't submit the frame without its pose
            return;
        };
        let transport_toe_k = TRANSPORT_TOE_HISTORY.lookup(timestamp);

        context.send_video_nal(
            timestamp,
            global_view_params,
            foveation_center_shifts,
            transport_toe_k,
            is_idr,
            is_frame_complete,
            eye_index,
            context.alloc_video_payload(buffer),
        );
    }
}

#[unsafe(export_name = "InsetVideoSend")]
extern "C" fn send_foveal_inset(
    timestamp_ns: u64,
    buffer_ptr: *mut u8,
    len: i32,
    left_x: u16,
    left_y: u16,
    right_x: u16,
    right_y: u16,
) {
    if let Some(context) = &*SERVER_CORE_CONTEXT.read() {
        let timestamp = Duration::from_nanos(timestamp_ns);
        let Some(buffer) = ffi_buffer(buffer_ptr, len) else {
            return;
        };
        let Some((global_view_params, foveation_center_shifts)) = frame_view_params(timestamp)
        else {
            return;
        };

        context.send_foveal_inset(
            timestamp,
            global_view_params,
            foveation_center_shifts,
            [[left_x, left_y], [right_x, right_y]],
            context.alloc_video_payload(buffer),
        );
    }
}

fn ffi_buffer<'a>(buffer_ptr: *mut u8, len: i32) -> Option<&'a [u8]> {
    if len < 0 || (buffer_ptr.is_null() && len != 0) {
        None
    } else if len == 0 {
        Some(&[])
    } else {
        Some(unsafe { std::slice::from_raw_parts(buffer_ptr, len as usize) })
    }
}

/// View params and the encoder's foveation centers of the frame with this timestamp. None when
/// the head pose of the frame is no longer queued.
fn frame_view_params(timestamp: Duration) -> Option<([ViewParams; 2], Option<[[f32; 2]; 2]>)> {
    let head_pose = HEAD_POSE_QUEUE
        .lock()
        .iter()
        .rev()
        .find_map(|(ts, pose)| (*ts == timestamp).then_some(*pose))?;

    let local_views_params = LOCAL_VIEW_PARAMS.read();

    let global_view_params = [
        ViewParams {
            pose: head_pose * local_views_params[0].pose,
            fov: local_views_params[0].fov,
        },
        ViewParams {
            pose: head_pose * local_views_params[1].pose,
            fov: local_views_params[1].fov,
        },
    ];

    // Keep entries until eviction: an encoder may output multiple NALs for one frame.
    let foveation_center_shifts = FOVEATION_CENTER_QUEUE
        .lock()
        .iter()
        .rev()
        .find_map(|(frame_timestamp, centers)| (*frame_timestamp == timestamp).then_some(*centers));

    Some((global_view_params, foveation_center_shifts))
}

/// `pow(color, 1/gamma)` blows up at 0. The slider no longer offers that, but a saved
/// session can still hold it.
fn usable_gamma(gamma: f32) -> f32 {
    if gamma.is_finite() && gamma >= 0.05 {
        gamma
    } else {
        1.0
    }
}

#[unsafe(export_name = "GetColorCorrection")]
extern "C" fn get_color_correction() -> FfiColorCorrection {
    if let Some(config) = balvr_server_core::color_correction_config() {
        FfiColorCorrection {
            enabled: 1,
            brightness: config.brightness,
            contrast: config.contrast,
            saturation: config.saturation,
            gamma: usable_gamma(config.gamma),
            sharpening: config.sharpening,
            red: config.red,
            green: config.green,
            blue: config.blue,
        }
    } else {
        FfiColorCorrection {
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

#[unsafe(export_name = "GetDynamicEncoderParams")]
extern "C" fn get_dynamic_encoder_params() -> FfiDynamicEncoderParams {
    // Constant mode publishes one update. A second encoder session would otherwise
    // stay on the 30 Mbps AMF default, so hand that update to both sessions.
    let fresh = SERVER_CORE_CONTEXT
        .read()
        .as_ref()
        .and_then(|context| context.get_dynamic_encoder_params())
        .map(|params| (params.bitrate_bps as u64, params.framerate));

    if let Some((bitrate_bps, framerate)) = fresh {
        #[cfg(windows)]
        openxr_session::note_bitrate(bitrate_bps, framerate);
    }

    let mut delivery = DYNAMIC_PARAMS.lock();
    if let Some((bitrate_bps, framerate)) = fresh {
        *delivery = DynamicParamDelivery::Pending {
            bitrate_bps,
            framerate,
            remaining: 2,
        };
    }

    match *delivery {
        DynamicParamDelivery::Pending {
            bitrate_bps,
            framerate,
            remaining,
        } => {
            *delivery = if remaining > 1 {
                DynamicParamDelivery::Pending {
                    bitrate_bps,
                    framerate,
                    remaining: remaining - 1,
                }
            } else {
                DynamicParamDelivery::Idle
            };
            FfiDynamicEncoderParams {
                updated: 1,
                bitrate_bps,
                framerate,
            }
        }
        DynamicParamDelivery::Idle => FfiDynamicEncoderParams::default(),
    }
}

/// The foveal inset's bitrate when Adaptive bitrate sets it, 0 to keep the inset's setting.
#[unsafe(export_name = "GetFovealInsetBitrateBps")]
extern "C" fn get_foveal_inset_bitrate_bps() -> u64 {
    SERVER_CORE_CONTEXT
        .read()
        .as_ref()
        .and_then(|context| context.foveal_inset_bitrate_bps())
        .unwrap_or(0)
}

#[unsafe(export_name = "ReportComposed")]
extern "C" fn report_composed(timestamp_ns: u64, offset_ns: u64) {
    if let Some(context) = &*SERVER_CORE_CONTEXT.read() {
        context.report_composed(
            Duration::from_nanos(timestamp_ns),
            Duration::from_nanos(offset_ns),
        );
    }
}

#[unsafe(export_name = "ReportPresent")]
extern "C" fn report_present(timestamp_ns: u64, offset_ns: u64) {
    if let Some(context) = &*SERVER_CORE_CONTEXT.read() {
        context.report_present(
            Duration::from_nanos(timestamp_ns),
            Duration::from_nanos(offset_ns),
        );
    }
}

#[unsafe(export_name = "SetPreferredRefreshRate")]
extern "C" fn set_preferred_refresh_rate(refresh_rate: f32) {
    balvr_server_core::set_preferred_fps(refresh_rate);
}

/// Writes the refresh rates SteamVR's picker should list into `out` (at most `capacity`) and
/// returns how many were written.
#[unsafe(export_name = "GetOfferedRefreshRates")]
extern "C" fn get_offered_refresh_rates(out: *mut f32, capacity: u32) -> u32 {
    let rates = balvr_server_core::offered_refresh_rates();
    let count = rates.len().min(capacity as usize);
    if !out.is_null() {
        unsafe { std::ptr::copy_nonoverlapping(rates.as_ptr(), out, count) };
    }
    count as u32
}

#[unsafe(export_name = "WaitForVSync")]
extern "C" fn wait_for_vsync() {
    // Default 120Hz-ish wait if StatisticsManager isn't up.
    // We use 120Hz-ish so that SteamVR doesn't accidentally get
    // any weird ideas about our display Hz with its frame pacing.
    static PRE_HEADSET_STATS_WAIT_INTERVAL: Duration = Duration::from_millis(8);

    // NB: don't sleep while locking SERVER_DATA_MANAGER or SERVER_CORE_CONTEXT
    let sleep_duration = SERVER_CORE_CONTEXT
        .read()
        .as_ref()
        .and_then(|ctx| ctx.duration_until_next_vsync());

    if let Some(duration) = sleep_duration {
        if balvr_server_core::cached_enforce_server_frame_pacing() {
            thread::sleep(duration);
        } else {
            thread::yield_now();
        }
    } else {
        // StatsManager isn't up because the headset hasn't connected,
        // safety fallback to prevent deadlocking.
        thread::sleep(PRE_HEADSET_STATS_WAIT_INTERVAL);
    }
}

#[unsafe(export_name = "ShutdownRuntime")]
pub extern "C" fn shutdown_driver() {
    SERVER_CORE_CONTEXT.write().take();

    // join driver threads so the dll isn't unloaded while they're still running
    if let Some(handle) = EVENT_LOOP_HANDLE.lock().take() {
        handle.join().ok();
    }
    if let Some(handle) = IDLE_INIT_HANDLE.lock().take() {
        handle.join().ok();
    }
}

/// This is the SteamVR/OpenVR entry point
/// # Safety
#[unsafe(no_mangle)]
pub unsafe extern "C" fn HmdDriverFactory(
    interface_name: *const c_char,
    return_code: *mut i32,
) -> *mut c_void {
    let Ok(driver_dir) = balvr_server_io::get_driver_dir_from_registered() else {
        return ptr::null_mut();
    };
    let Some(filesystem_layout) =
        balvr_filesystem::filesystem_layout_from_openvr_driver_root_dir(&driver_dir)
    else {
        return ptr::null_mut();
    };

    // Process names only: new_all would also load CPU and per-process details.
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing(),
    );
    let dashboard_processes = system
        .processes_by_name(OsStr::new(&afs::dashboard_fname()))
        .collect::<Vec<_>>();

    // When there is already a BALVR dashboard running, initialize the HMD device early to
    // avoid buggy SteamVR behavior
    // defer heavy init to InitializeRuntime() so a factory probe
    // (e.g. steam.exe enumerating drivers) doesn't spawn threads
    *FACTORY_INIT_DATA.lock() = Some(FactoryInitData {
        filesystem_layout,
        early_hmd_initialization: !dashboard_processes.is_empty(),
    });

    unsafe { CppOpenvrEntryPoint(interface_name, return_code) }
}

#[unsafe(export_name = "LogError")]
unsafe extern "C" fn log_error(string_ptr: *const c_char) {
    let msg = unsafe { std::ffi::CStr::from_ptr(string_ptr) }.to_string_lossy();
    error!("{msg}");
}

#[unsafe(export_name = "LogWarn")]
unsafe extern "C" fn log_warn(string_ptr: *const c_char) {
    let msg = unsafe { std::ffi::CStr::from_ptr(string_ptr) }.to_string_lossy();
    warn!("{msg}");
}

#[unsafe(export_name = "LogInfo")]
unsafe extern "C" fn log_info(string_ptr: *const c_char) {
    let msg = unsafe { std::ffi::CStr::from_ptr(string_ptr) }.to_string_lossy();
    balvr_common::info!("{msg}");
}

#[unsafe(export_name = "LogDebug")]
unsafe extern "C" fn log_debug(string_ptr: *const c_char) {
    let msg = unsafe { std::ffi::CStr::from_ptr(string_ptr) }.to_string_lossy();
    balvr_common::dbg_server_impl!("{msg}");
}

#[unsafe(export_name = "LogEncoder")]
unsafe extern "C" fn log_encoder(string_ptr: *const c_char) {
    let msg = unsafe { std::ffi::CStr::from_ptr(string_ptr) }.to_string_lossy();
    balvr_common::dbg_encoder!("{msg}");
}

#[unsafe(export_name = "LogPeriodically")]
unsafe extern "C" fn log_periodically(tag_ptr: *const c_char, string_ptr: *const c_char) {
    const INTERVAL: Duration = Duration::from_secs(1);
    static LAST_LOGGED: LazyLock<Mutex<HashMap<String, Instant>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let tag = unsafe { std::ffi::CStr::from_ptr(tag_ptr) }.to_string_lossy();
    let now = Instant::now();
    let mut map = LAST_LOGGED.lock();
    let should_log = map
        .get(tag.as_ref())
        .is_none_or(|then| now.duration_since(*then) >= INTERVAL);
    if should_log {
        map.insert(tag.into_owned(), now);
        drop(map);
        let msg = unsafe { std::ffi::CStr::from_ptr(string_ptr) }.to_string_lossy();
        balvr_common::info!("{msg}");
    }
}

#[unsafe(export_name = "PathStringToHash")]
unsafe extern "C" fn path_string_to_hash(path: *const c_char) -> u64 {
    balvr_common::hash_string(&unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy())
}

#[unsafe(export_name = "GetSerialNumber")]
extern "C" fn get_serial_number(device_id: u64, out_str: *mut c_char, out_capacity: u64) -> u64 {
    props::get_serial_number(device_id, out_str, out_capacity)
}

#[unsafe(export_name = "SetOpenvrProps")]
extern "C" fn set_openvr_props(instance_ptr: *mut c_void, device_id: u64) {
    props::set_device_openvr_props(instance_ptr, device_id)
}

// called from DriverProvider::Init()
#[unsafe(export_name = "InitializeRuntime")]
pub extern "C" fn initialize_runtime() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let Some(init_data) = FACTORY_INIT_DATA.lock().take() else {
            return;
        };
        let filesystem_layout = init_data.filesystem_layout;

        balvr_server_core::initialize_environment(filesystem_layout.clone());

        let log_to_disk = balvr_server_core::settings().extra.logging.log_to_disk;

        balvr_server_core::init_logging(
            log_to_disk.then(|| filesystem_layout.session_log()),
            Some(filesystem_layout.crash_log()),
        );

        unsafe {
            g_sessionPath = CString::new(filesystem_layout.session().to_string_lossy().to_string())
                .unwrap()
                .into_raw();
            g_driverRootDir = CString::new(
                filesystem_layout
                    .openvr_driver_root_dir
                    .to_string_lossy()
                    .to_string(),
            )
            .unwrap()
            .into_raw();
        };

        graphics::initialize_shaders();

        unsafe {
            CppInit(init_data.early_hmd_initialization, make_settings(None));
        }

        let (context, events_receiver) = ServerCoreContext::new();

        *SERVER_CORE_CONTEXT.write() = Some(context);

        spawn_event_loop(events_receiver);
        // The OpenXR compositor submits into this session. It does not get its own socket.
        #[cfg(windows)]
        thread::spawn(openxr_session::serve);
    });
}
