use balvr_common::settings_schema::Switch;
use balvr_server_core::DecoderLimits;
use balvr_session::{BitrateConfig, ColorCorrectionConfig, EncoderConfig};

#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    clippy::all
)]
pub mod bindings {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

fn ffi_amf_settings(amf: &balvr_session::AmfConfig) -> bindings::FfiAmfSettings {
    let encoder = &amf.encoder;
    let pa = &amf.pre_analysis_options;
    let av1 = &amf.av1;
    bindings::FfiAmfSettings {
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
        h264PlusMbps: amf.h264_plus_mbps,
        hevcPlusMbps: amf.hevc_plus_mbps,
    }
}

/// Picture format the client negotiated.
pub struct PictureFormat {
    pub codec: i32,
    pub h264_profile: i32,
    pub use_10bit_encoder: bool,
    pub encoding_gamma: f64,
    pub enable_hdr: bool,
    pub decoder_limits: Option<DecoderLimits>,
}

/// Encoder knobs, color correction, and picture format. The picture size and rate, foveation,
/// and the SteamVR device fields are left to the caller.
pub fn encoder_settings(
    encoder: &EncoderConfig,
    bitrate: &BitrateConfig,
    color_correction: &Switch<ColorCorrectionConfig>,
    adapter_index: u32,
    minimum_idr_interval_ms: u64,
    format: PictureFormat,
) -> bindings::Settings {
    let nvenc = &encoder.nvenc;
    let amf = &encoder.amf;
    let hdr = &encoder.hdr;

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
    ) = if let Switch::Enabled(config) = color_correction {
        (
            true,
            config.brightness,
            config.contrast,
            config.saturation,
            if config.gamma.is_finite() && config.gamma >= 0.05 {
                config.gamma
            } else {
                1.0
            },
            config.sharpening,
            config.red,
            config.green,
            config.blue,
        )
    } else {
        (false, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 1.0)
    };

    bindings::Settings {
        m_nAdapterIndex: adapter_index as i32,
        m_enableColorCorrection: enable_color_correction,
        m_brightness: brightness,
        m_contrast: contrast,
        m_saturation: saturation,
        m_gamma: gamma,
        m_sharpening: sharpening,
        m_red: red,
        m_green: green,
        m_blue: blue,
        m_codec: format.codec,
        m_h264Profile: format.h264_profile,
        m_use10bitEncoder: format.use_10bit_encoder,
        m_encodingGamma: format.encoding_gamma,
        m_enableHdr: format.enable_hdr,
        m_decoderMaxLevel: format.decoder_limits.map_or(0, |l| l.max_level),
        m_decoderHighTier: format.decoder_limits.is_some_and(|l| l.high_tier),
        m_decoderMaxBitrate: format.decoder_limits.map_or(0, |l| l.max_bitrate_bps),
        m_forceHdrSrgbCorrection: hdr.force_hdr_srgb_correction,
        m_clampHdrExtendedRange: hdr.clamp_hdr_extended_range,
        m_enableAmfPreAnalysis: amf.enable_pre_analysis,
        m_enableVbaq: encoder.enable_vbaq,
        m_enableAmfHmqb: amf.enable_hmqb,
        m_useAmfPreproc: amf.use_preproc,
        m_amfPreProcSigma: amf.preproc_sigma,
        m_amfPreProcTor: amf.preproc_tor,
        m_amf: ffi_amf_settings(amf),
        m_encoderQualityPreset: encoder.quality_preset as u32,
        m_amdBitrateCorruptionFix: bitrate.image_corruption_fix,
        m_nvencQualityPreset: nvenc.quality_preset as u32,
        m_rateControlMode: encoder.rate_control_mode as u32,
        m_fillerData: encoder.filler_data,
        m_entropyCoding: encoder.entropy_coding as u32,
        m_forceSwEncoding: encoder.software.force_software_encoding,
        m_swThreadCount: encoder.software.thread_count,
        m_pyrowaveChroma: encoder.pyrowave_chroma as u32,
        // The foveal inset is not built here.
        m_fovealInsetSize: 0,
        m_fovealInsetBitrateMbps: 0,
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
        m_minimumIdrIntervalMs: minimum_idr_interval_ms,
        ..Default::default()
    }
}
