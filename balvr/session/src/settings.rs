use balvr_common::{
    BALVR_VERSION, DebugGroupsConfig, DebugGroupsConfigDefault, LogSeverity, LogSeverityDefault,
    LogSeverityDefaultVariant,
};
use balvr_system_info::{ClientFlavor, ClientFlavorDefault, ClientFlavorDefaultVariant};
use bytemuck::{Pod, Zeroable};
use serde::{Deserialize, Serialize};
use settings_schema::{
    ArrayDefault, DictionaryDefault, OptionalDefault, SettingsSchema, Switch, SwitchDefault,
    VectorDefault,
};

include!(concat!(env!("OUT_DIR"), "/openvr_property_keys.rs"));

pub enum OpenvrPropType {
    Bool,
    Float,
    Int32,
    Uint64,
    Vector3,
    Double,
    String,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Debug)]
pub struct OpenvrProperty {
    pub key: OpenvrPropKey,
    pub value: String,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(gui = "button_group")]
pub enum FrameSize {
    Scale(#[schema(gui(slider(min = 0.25, max = 2.0, step = 0.01)))] f32),

    Absolute {
        #[schema(gui(slider(min = 32, max = 8192, step = 32)))]
        width: u32,
        #[schema(gui(slider(min = 32, max = 8192, step = 32)))]
        height: Option<u32>,
    },
}

#[repr(u32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum EncoderQualityPreset {
    Quality = 0,
    Balanced = 1,
    Speed = 2,
}

#[repr(u32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum EncoderQualityPresetNvidia {
    P1 = 1,
    P2 = 2,
    P3 = 3,
    P4 = 4,
    P5 = 5,
    P6 = 6,
    P7 = 7,
}

#[repr(u32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum NvencTuningPreset {
    HighQuality = 1,
    LowLatency = 2,
    UltraLowLatency = 3,
    Lossless = 4,
}

#[repr(u32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum NvencMultiPass {
    Disabled = 0,
    #[schema(strings(display_name = "1/4 resolution"))]
    QuarterResolution = 1,
    FullResolution = 2,
}

#[repr(u32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum NvencAdaptiveQuantizationMode {
    Disabled = 0,
    Spatial = 1,
    Temporal = 2,
}

#[repr(u8)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[schema(gui = "button_group")]
pub enum RateControlMode {
    #[schema(strings(display_name = "CBR"))]
    Cbr = 0,
    #[schema(strings(display_name = "VBR"))]
    Vbr = 1,
}

#[repr(u8)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[schema(gui = "button_group")]
pub enum EntropyCoding {
    #[schema(strings(display_name = "CAVLC"))]
    Cavlc = 1,
    #[schema(strings(display_name = "CABAC"))]
    Cabac = 0,
}

#[repr(u8)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[schema(gui = "button_group")]
pub enum PyrowaveChroma {
    #[schema(strings(display_name = "4:2:0"))]
    Yuv420 = 0,
    #[schema(strings(display_name = "4:4:4"))]
    Yuv444 = 1,
}

/// Except for preset, the value of these fields is not applied if == -1 (flag)
#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(collapsible)]
pub struct NvencConfig {
    #[schema(strings(
        help = "P1 is the fastest preset and P7 is the preset that produces better quality. P6 and P7 are too slow to be usable."
    ))]
    #[schema(flag = "stream-restart")]
    pub quality_preset: EncoderQualityPresetNvidia,
    #[schema(flag = "stream-restart")]
    pub tuning_preset: NvencTuningPreset,
    #[schema(strings(
        help = "Reduce compression artifacts at the cost of small performance penalty"
    ))]
    #[schema(flag = "stream-restart")]
    pub multi_pass: NvencMultiPass,
    #[schema(strings(
        help = r#"Spatial: Helps reduce color banding, but high-complexity scenes might look worse.
Temporal: Helps improve overall encoding quality, very small trade-off in speed."#
    ))]
    #[schema(flag = "stream-restart")]
    pub adaptive_quantization_mode: NvencAdaptiveQuantizationMode,
    #[schema(flag = "stream-restart")]
    pub low_delay_key_frame_scale: i64,
    #[schema(flag = "stream-restart")]
    pub refresh_rate: i64,
    #[schema(flag = "stream-restart")]
    pub enable_intra_refresh: bool,
    #[schema(flag = "stream-restart")]
    pub intra_refresh_period: i64,
    #[schema(flag = "stream-restart")]
    pub intra_refresh_count: i64,
    #[schema(flag = "stream-restart")]
    pub max_num_ref_frames: i64,
    #[schema(flag = "stream-restart")]
    pub gop_length: i64,
    #[schema(flag = "stream-restart")]
    pub p_frame_strategy: i64,
    #[schema(flag = "stream-restart")]
    pub rate_control_mode: i64,
    #[schema(flag = "stream-restart")]
    pub rc_buffer_size: i64,
    #[schema(flag = "stream-restart")]
    pub rc_initial_delay: i64,
    #[schema(flag = "stream-restart")]
    pub rc_max_bitrate: i64,
    #[schema(flag = "stream-restart")]
    pub rc_average_bitrate: i64,
    #[schema(flag = "stream-restart")]
    pub enable_weighted_prediction: bool,
}

/// AMF usage preset. Numeric values match the H.264/HEVC enums; AV1 is mapped in the encoder.
#[repr(u32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfUsage {
    Transcoding = 0,
    #[schema(strings(display_name = "Ultra low latency"))]
    UltraLowLatency = 1,
    #[schema(strings(display_name = "Low latency"))]
    LowLatency = 2,
    Webcam = 3,
    #[schema(strings(display_name = "High quality"))]
    HighQuality = 4,
    #[schema(strings(display_name = "Low latency high quality"))]
    LowLatencyHighQuality = 5,
}

/// AMF-specific rate control. `Default` keeps the shared CBR / latency-constrained VBR choice.
#[repr(u32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfRateControlMethod {
    #[schema(strings(
        display_name = "Default",
        help = "Use the shared rate control setting: CBR, or latency-constrained VBR."
    ))]
    Default = 0,
    #[schema(strings(display_name = "Constant QP"))]
    ConstantQp = 1,
    #[schema(strings(display_name = "CBR"))]
    Cbr = 2,
    #[schema(strings(display_name = "Peak constrained VBR"))]
    PeakConstrainedVbr = 3,
    #[schema(strings(display_name = "Latency constrained VBR"))]
    LatencyConstrainedVbr = 4,
    #[schema(strings(display_name = "Quality VBR"))]
    QualityVbr = 5,
    #[schema(strings(display_name = "High quality VBR"))]
    HighQualityVbr = 6,
    #[schema(strings(display_name = "High quality CBR"))]
    HighQualityCbr = 7,
}

/// -1 leaves the driver or BALVR default. 0 is off, 1 is on.
#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfToggle {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    Off = 0,
    On = 1,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfLevel {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    Low = 0,
    Medium = 1,
    High = 2,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfLtrMode {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    #[schema(strings(display_name = "Reset unused"))]
    ResetUnused = 0,
    #[schema(strings(display_name = "Keep unused"))]
    KeepUnused = 1,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfHevcTier {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    Main = 0,
    High = 1,
}

/// Overrides the shared quality preset. `Default` keeps that shared setting.
#[repr(u32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfQualityPreset {
    #[schema(strings(display_name = "Default"))]
    Default = 0,
    Balanced = 1,
    Speed = 2,
    Quality = 3,
    #[schema(strings(display_name = "High quality"))]
    HighQuality = 4,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfHeaderInsertion {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    None = 0,
    #[schema(strings(display_name = "GOP aligned"))]
    GopAligned = 1,
    #[schema(strings(display_name = "IDR / keyframe aligned"))]
    IdrOrKeyAligned = 2,
    #[schema(strings(display_name = "Suppressed"))]
    Suppressed = 3,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfActivity {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    #[schema(strings(display_name = "Luma only"))]
    Luma = 0,
    #[schema(strings(display_name = "YUV"))]
    Yuv = 1,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfPaqMode {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    None = 0,
    #[schema(strings(display_name = "CAQ"))]
    Caq = 1,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfTaqMode {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    None = 0,
    #[schema(strings(display_name = "Mode 1"))]
    Mode1 = 1,
    #[schema(strings(display_name = "Mode 2"))]
    Mode2 = 2,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfHmqbMode {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    None = 0,
    Auto = 1,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfAv1Latency {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    None = 0,
    #[schema(strings(display_name = "Power saving real time"))]
    PowerSavingRealTime = 1,
    #[schema(strings(display_name = "Real time"))]
    RealTime = 2,
    #[schema(strings(display_name = "Lowest latency"))]
    LowestLatency = 3,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfAv1Alignment {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    #[schema(strings(display_name = "64x16 only"))]
    Only64x16 = 1,
    #[schema(strings(display_name = "64x16, 1080p coded as 1082"))]
    Coded1082 = 2,
    #[schema(strings(display_name = "No restrictions"))]
    NoRestrictions = 3,
    #[schema(strings(display_name = "8x2 only"))]
    Only8x2 = 4,
}

#[repr(i32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmfAv1IntraRefresh {
    #[schema(strings(display_name = "Default"))]
    Default = -1,
    Disabled = 0,
    #[schema(strings(display_name = "GOP aligned"))]
    GopAligned = 1,
    Continuous = 2,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[schema(collapsible)]
pub struct AmfEncoderOptions {
    #[schema(strings(
        display_name = "Pre-encode",
        help = "Pre-encode assisted rate control. Default leaves the usage preset. Off = 0, On = 1."
    ))]
    #[schema(flag = "stream-restart")]
    pub preencode: AmfToggle,
    #[schema(strings(
        display_name = "QVBR quality level",
        help = "Quality target for Quality VBR, from 1 to 51. -1 leaves the driver default (23)."
    ))]
    #[schema(flag = "stream-restart")]
    pub qvbr_quality_level: i64,
    #[schema(strings(
        display_name = "VBV buffer (hundredths of a frame)",
        help = "How many hundredths of a frame of bitrate to allow in the VBV buffer. 110 is 1.10 frames. -1 keeps BALVR's formula (1.10 frames, or 1.20 for AV1 at startup)."
    ))]
    #[schema(flag = "stream-restart")]
    pub vbv_buffer_hundredths: i64,
    #[schema(strings(
        display_name = "Initial VBV fullness",
        help = "0 is empty and 64 is full. -1 leaves the driver default (64)."
    ))]
    #[schema(flag = "stream-restart")]
    pub initial_vbv_fullness: i64,
    #[schema(strings(
        display_name = "Peak bitrate percent",
        help = "Peak bitrate as a percent of the current target. -1 keeps the peak equal to the target."
    ))]
    #[schema(flag = "stream-restart")]
    pub peak_bitrate_percent: i64,
    #[schema(strings(
        display_name = "Min QP",
        help = "H.264 minimum QP, also used for HEVC I and P when the per-frame limits below are -1. Range 0-51. -1 leaves the default. Not used for AV1."
    ))]
    #[schema(flag = "stream-restart")]
    pub min_qp: i64,
    #[schema(strings(
        display_name = "Max QP",
        help = "H.264 maximum QP, also used for HEVC I and P when the per-frame limits below are -1. Range 0-51. -1 leaves the default."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_qp: i64,
    #[schema(strings(display_name = "HEVC min QP (I)", help = "Range 0-51. -1 uses Min QP."))]
    #[schema(flag = "stream-restart")]
    pub min_qp_i: i64,
    #[schema(strings(display_name = "HEVC max QP (I)", help = "Range 0-51. -1 uses Max QP."))]
    #[schema(flag = "stream-restart")]
    pub max_qp_i: i64,
    #[schema(strings(display_name = "HEVC min QP (P)", help = "Range 0-51. -1 uses Min QP."))]
    #[schema(flag = "stream-restart")]
    pub min_qp_p: i64,
    #[schema(strings(display_name = "HEVC max QP (P)", help = "Range 0-51. -1 uses Max QP."))]
    #[schema(flag = "stream-restart")]
    pub max_qp_p: i64,
    #[schema(strings(
        display_name = "QP (I)",
        help = "Constant-QP I-frame quantizer, 0-51. -1 leaves the default. AV1 uses the Q index settings instead."
    ))]
    #[schema(flag = "stream-restart")]
    pub qp_i: i64,
    #[schema(strings(
        display_name = "QP (P)",
        help = "Constant-QP P-frame quantizer, 0-51. -1 leaves the default."
    ))]
    #[schema(flag = "stream-restart")]
    pub qp_p: i64,
    #[schema(strings(
        display_name = "QP (B)",
        help = "H.264 constant-QP B-frame quantizer, 0-51. -1 leaves the default. B frames add latency."
    ))]
    #[schema(flag = "stream-restart")]
    pub qp_b: i64,
    #[schema(strings(
        display_name = "Max access-unit size",
        help = "Maximum compressed frame size in bits. 0 means no limit. -1 leaves the default. AV1 maps this to the max compressed frame size."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_au_size: i64,
    #[schema(strings(
        display_name = "GOP size",
        help = "Distance between automatic keyframes. 0 keeps a single keyframe at the start, which is BALVR's behavior when this is -1. H.264 uses this as the IDR period."
    ))]
    #[schema(flag = "stream-restart")]
    pub gop_size: i64,
    #[schema(strings(
        display_name = "HEVC GOPs per IDR",
        help = "How many GOPs to encode before inserting an IDR. 0 disables periodic IDRs. -1 keeps BALVR's default of 0."
    ))]
    #[schema(flag = "stream-restart")]
    pub hevc_gops_per_idr: i64,
    #[schema(strings(
        display_name = "Intra period",
        help = "H.264 and AV1 intra period in frames. 0 leaves intra frames to the GOP setting. -1 does not change the driver value."
    ))]
    #[schema(flag = "stream-restart")]
    pub intra_period: i64,
    #[schema(strings(
        display_name = "Max reference frames",
        help = "-1 keeps BALVR's default of 0. Raising this can improve quality and increase latency."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_ref_frames: i64,
    #[schema(strings(
        display_name = "Intra refresh size",
        help = "H.264 macroblocks or HEVC 64x64 CTBs refreshed per slot. -1 leaves the usage default. AV1 uses the stripes setting."
    ))]
    #[schema(flag = "stream-restart")]
    pub intra_refresh_size: i64,
    #[schema(strings(
        display_name = "Slices / tiles per frame",
        help = "H.264 and HEVC slices, or AV1 tiles. -1 or 1 sends one packet per frame. Above 1, AMD encodes that many slices. GPUs that support slice output send each slice while the rest of the frame is still encoding. Others packetize the slices once the frame is finished. The headset assembles them before decode. AV1 tiles stay in one packet."
    ))]
    #[schema(flag = "stream-restart")]
    pub slices_per_frame: i64,
    #[schema(strings(
        display_name = "H.264 header spacing",
        help = "Frames between SPS/PPS insertions, 0-1000. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub header_insertion_spacing: i64,
    #[schema(strings(
        display_name = "HEVC/AV1 header insertion",
        help = "When to insert VPS/SPS/PPS or the AV1 sequence header."
    ))]
    #[schema(flag = "stream-restart")]
    pub header_insertion_mode: AmfHeaderInsertion,
    #[schema(strings(
        display_name = "B-frame pattern",
        help = "H.264 and AV1 B-frame count. -1 keeps BALVR's default of 0. B frames add latency and many headsets decode them poorly."
    ))]
    #[schema(flag = "stream-restart")]
    pub b_pic_pattern: i64,
    #[schema(strings(
        display_name = "B-frame delta QP",
        help = "H.264 only. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub b_pic_delta_qp: i64,
    #[schema(strings(
        display_name = "Reference B-frame delta QP",
        help = "H.264 only. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub ref_b_pic_delta_qp: i64,
    #[schema(strings(
        display_name = "Max consecutive B frames",
        help = "H.264 and AV1. -1 leaves the driver default."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_consecutive_b_frames: i64,
    #[schema(strings(display_name = "B frames as references", help = "H.264 only."))]
    #[schema(flag = "stream-restart")]
    pub b_reference: AmfToggle,
    #[schema(strings(
        display_name = "Max long-term references",
        help = "Maximum number of LTR frames. -1 leaves the usage default, usually 0."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_ltr_frames: i64,
    #[schema(strings(display_name = "LTR mode"))]
    #[schema(flag = "stream-restart")]
    pub ltr_mode: AmfLtrMode,
    #[schema(strings(
        display_name = "Profile level",
        help = "Raw AMF level for the active codec. -1 picks the highest level both the GPU and the Pico 4 Enterprise decoder (6.1) support, and leaves AV1 alone. Each stream's bitrate is held to what the level allows. H.264 uses 42 for 4.2. HEVC uses 120 for 4.0, 123 for 4.1, 150 for 5.0, 186 for 6.2. AV1 uses 0 for level 2.0 through 23 for level 7.3."
    ))]
    #[schema(flag = "stream-restart")]
    pub profile_level: i64,
    #[schema(strings(display_name = "HEVC tier"))]
    #[schema(flag = "stream-restart")]
    pub hevc_tier: AmfHevcTier,
    #[schema(strings(
        display_name = "Input queue size",
        help = "HEVC and AV1 encoder input queue. -1 leaves the default of 16. Lower values can reduce latency."
    ))]
    #[schema(flag = "stream-restart")]
    pub input_queue_size: i64,
    #[schema(strings(
        display_name = "Encoder instance",
        help = "Hardware encoder instance index. -1 leaves the driver choice."
    ))]
    #[schema(flag = "stream-restart")]
    pub encoder_instance: i64,
    #[schema(strings(
        display_name = "Max temporal layers",
        help = "SVC temporal layers the encoder may use. Values above 1 can break headset decoders. -1 leaves the default of 1."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_temporal_layers: i64,
    #[schema(strings(
        display_name = "Temporal layers",
        help = "Active temporal layer count. Values above 1 can break headset decoders. -1 leaves the default of 1."
    ))]
    #[schema(flag = "stream-restart")]
    pub num_temporal_layers: i64,
    #[schema(strings(
        display_name = "Deblocking filter",
        help = "On enables the in-loop deblocking filter. Default leaves the usage preset."
    ))]
    #[schema(flag = "stream-restart")]
    pub deblocking: AmfToggle,
    #[schema(strings(
        display_name = "Enforce HRD",
        help = "On makes the encoder obey the hypothetical reference decoder buffer model."
    ))]
    #[schema(flag = "stream-restart")]
    pub enforce_hrd: AmfToggle,
    #[schema(strings(
        display_name = "Skip frames",
        help = "Lets rate control skip frames when the bitrate budget is exhausted. Skipping frames is usually wrong for VR."
    ))]
    #[schema(flag = "stream-restart")]
    pub skip_frame: AmfToggle,
    #[schema(strings(
        display_name = "Low latency mode",
        help = "H.264 and HEVC internal low-latency mode."
    ))]
    #[schema(flag = "stream-restart")]
    pub low_latency_mode: AmfToggle,
    #[schema(strings(
        display_name = "Half-pixel motion",
        help = "H.264 and HEVC half-pixel motion estimation."
    ))]
    #[schema(flag = "stream-restart")]
    pub half_pixel: AmfToggle,
    #[schema(strings(
        display_name = "Quarter-pixel motion",
        help = "H.264 and HEVC quarter-pixel motion estimation."
    ))]
    #[schema(flag = "stream-restart")]
    pub quarter_pixel: AmfToggle,
    #[schema(strings(display_name = "Adaptive mini GOP", help = "H.264 and AV1."))]
    #[schema(flag = "stream-restart")]
    pub adaptive_mini_gop: AmfToggle,
    #[schema(strings(
        display_name = "SmartAccess Video",
        help = "Enables AMD SmartAccess Video on systems that support it."
    ))]
    #[schema(flag = "stream-restart")]
    pub smart_access_video: AmfToggle,
    #[schema(strings(
        display_name = "Multi VCN encode",
        help = "HEVC and AV1 only. Lets the driver split encode work across video-core instances. Default leaves the driver setting."
    ))]
    #[schema(flag = "stream-restart")]
    pub multi_hw_instance: AmfToggle,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[schema(collapsible)]
pub struct AmfPreAnalysisOptions {
    #[schema(strings(
        display_name = "Lookahead depth",
        help = "Frames of lookahead. 0 disables lookahead. Larger values add latency. -1 leaves the default of 0."
    ))]
    #[schema(flag = "stream-restart")]
    pub lookahead_depth: i64,
    #[schema(strings(display_name = "Scene change detection"))]
    #[schema(flag = "stream-restart")]
    pub scene_change_detection: AmfToggle,
    #[schema(strings(display_name = "Scene change sensitivity"))]
    #[schema(flag = "stream-restart")]
    pub scene_change_sensitivity: AmfLevel,
    #[schema(strings(display_name = "Static scene detection"))]
    #[schema(flag = "stream-restart")]
    pub static_scene_detection: AmfToggle,
    #[schema(strings(display_name = "Static scene sensitivity"))]
    #[schema(flag = "stream-restart")]
    pub static_scene_sensitivity: AmfLevel,
    #[schema(strings(display_name = "Frame SAD"))]
    #[schema(flag = "stream-restart")]
    pub frame_sad: AmfToggle,
    #[schema(strings(display_name = "Activity calculation"))]
    #[schema(flag = "stream-restart")]
    pub activity_type: AmfActivity,
    #[schema(strings(display_name = "Automatic long-term references"))]
    #[schema(flag = "stream-restart")]
    pub ltr: AmfToggle,
    #[schema(strings(display_name = "Perceptual AQ"))]
    #[schema(flag = "stream-restart")]
    pub paq_mode: AmfPaqMode,
    #[schema(strings(display_name = "Temporal AQ"))]
    #[schema(flag = "stream-restart")]
    pub taq_mode: AmfTaqMode,
    #[schema(strings(display_name = "High-motion boost mode"))]
    #[schema(flag = "stream-restart")]
    pub high_motion_quality_boost_mode: AmfHmqbMode,
    #[schema(strings(display_name = "CAQ strength"))]
    #[schema(flag = "stream-restart")]
    pub caq_strength: AmfLevel,
    #[schema(strings(
        display_name = "QP after scene change",
        help = "Base QP used on the frame after a scene change, 0-51. -1 lets pre-analysis choose."
    ))]
    #[schema(flag = "stream-restart")]
    pub initial_qp_after_scene_change: i64,
    #[schema(strings(
        display_name = "Max QP before skip",
        help = "Static scenes insert a skip only when the previous frame's average QP is at or below this value, 0-51. -1 leaves the default of 35."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_qp_before_force_skip: i64,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[schema(collapsible)]
pub struct AmfAv1Options {
    #[schema(strings(display_name = "Encoding latency mode"))]
    #[schema(flag = "stream-restart")]
    pub latency_mode: AmfAv1Latency,
    #[schema(strings(
        display_name = "CDEF",
        help = "Constrained directional enhancement filter. Default leaves the usage preset. Off disables it, On uses the encoder default strength."
    ))]
    #[schema(flag = "stream-restart")]
    pub cdef: AmfToggle,
    #[schema(strings(
        display_name = "AQ mode",
        help = "Default follows the shared VBAQ/CAQ switch. None and CAQ override that switch."
    ))]
    #[schema(flag = "stream-restart")]
    pub aq_mode: AmfPaqMode,
    #[schema(strings(display_name = "Screen content tools"))]
    #[schema(flag = "stream-restart")]
    pub screen_content_tools: AmfToggle,
    #[schema(strings(
        display_name = "Palette mode",
        help = "Used only when screen content tools are enabled."
    ))]
    #[schema(flag = "stream-restart")]
    pub palette_mode: AmfToggle,
    #[schema(strings(
        display_name = "Force integer motion vectors",
        help = "Used only when screen content tools are enabled."
    ))]
    #[schema(flag = "stream-restart")]
    pub force_integer_mv: AmfToggle,
    #[schema(strings(display_name = "Error resilient mode"))]
    #[schema(flag = "stream-restart")]
    pub error_resilient_mode: AmfToggle,
    #[schema(strings(display_name = "CDF update"))]
    #[schema(flag = "stream-restart")]
    pub cdf_update: AmfToggle,
    #[schema(strings(display_name = "CDF frame-end update"))]
    #[schema(flag = "stream-restart")]
    pub cdf_frame_end_update: AmfToggle,
    #[schema(strings(display_name = "Alignment"))]
    #[schema(flag = "stream-restart")]
    pub alignment: AmfAv1Alignment,
    #[schema(strings(display_name = "Intra refresh"))]
    #[schema(flag = "stream-restart")]
    pub intra_refresh_mode: AmfAv1IntraRefresh,
    #[schema(strings(
        display_name = "Intra refresh stripes",
        help = "Stripe count while intra refresh is enabled. -1 leaves the driver value."
    ))]
    #[schema(flag = "stream-restart")]
    pub intra_refresh_stripes: i64,
    #[schema(strings(
        display_name = "Min Q index (intra)",
        help = "Range 1-255. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub min_q_index_intra: i64,
    #[schema(strings(
        display_name = "Max Q index (intra)",
        help = "Range 1-255. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_q_index_intra: i64,
    #[schema(strings(
        display_name = "Min Q index (inter)",
        help = "Range 1-255. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub min_q_index_inter: i64,
    #[schema(strings(
        display_name = "Max Q index (inter)",
        help = "Range 1-255. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_q_index_inter: i64,
    #[schema(strings(
        display_name = "Q index (intra)",
        help = "Constant-quality intra Q index, 1-255. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub q_index_intra: i64,
    #[schema(strings(
        display_name = "Q index (inter)",
        help = "Constant-quality inter Q index, 1-255. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub q_index_inter: i64,
    #[schema(strings(
        display_name = "Min Q index (B)",
        help = "Range 1-255. Used by AV1 B frames on newer AMD hardware. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub min_q_index_inter_b: i64,
    #[schema(strings(
        display_name = "Max Q index (B)",
        help = "Range 1-255. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub max_q_index_inter_b: i64,
    #[schema(strings(
        display_name = "Q index (B)",
        help = "Constant-quality B-frame Q index, 1-255. B frames add latency. -1 leaves the usage default."
    ))]
    #[schema(flag = "stream-restart")]
    pub q_index_inter_b: i64,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[schema(collapsible)]
pub struct AmfConfig {
    #[schema(
        strings(
            display_name = "Enable High-Motion Quality Boost",
            help = r#"Enables high motion quality boost mode.
Allows the encoder to perform pre-analysis the motion of the video and use the information for better encoding"#
        ),
        flag = "stream-restart"
    )]
    pub enable_hmqb: bool,
    #[schema(flag = "stream-restart")]
    pub use_preproc: bool,
    #[schema(gui(slider(min = 0, max = 10)))]
    #[schema(flag = "stream-restart")]
    pub preproc_sigma: u32,
    #[schema(gui(slider(min = 0, max = 10)))]
    #[schema(flag = "stream-restart")]
    pub preproc_tor: u32,
    #[schema(
        strings(
            display_name = "Enable Pre-analysis",
            help = r#"Enables pre-analysis during encoding. This will likely result in reduced performance, but may increase quality.
Does not work with the "Reduce color banding" option, requires enabling "Use preproc""#
        ),
        flag = "stream-restart"
    )]
    pub enable_pre_analysis: bool,
    #[schema(strings(
        display_name = "Enable adaptive filter",
        help = "Turns on the pre-processor adaptive filter while \"Use preproc\" is enabled. Strength and sensitivity apply to that filter."
    ))]
    #[schema(flag = "stream-restart")]
    pub enable_adaptive_filter: bool,
    #[schema(strings(
        display_name = "Center bitrate priority",
        help = "Gives the full-resolution center of each eye more of the bitrate and the edges less. The map follows the foveation center, and with eye tracking the gaze. The total bitrate stays what Adaptive or Constant bitrate sets. H.264 and HEVC."
    ))]
    #[schema(flag = "stream-restart")]
    pub center_bitrate_priority: bool,
    #[schema(strings(
        display_name = "Usage",
        help = "Baseline encoder preset. Ultra low latency matches BALVR's previous behavior. Options below still override the preset."
    ))]
    #[schema(flag = "stream-restart")]
    pub usage: AmfUsage,
    #[schema(strings(
        display_name = "Quality preset",
        help = "Default keeps the shared encoder quality preset. High quality is slower than Quality."
    ))]
    #[schema(flag = "stream-restart")]
    pub quality_preset: AmfQualityPreset,
    #[schema(strings(
        display_name = "Rate control method",
        help = "Default uses the shared CBR/VBR setting. Constant QP uses the QP values in Encoder options."
    ))]
    #[schema(flag = "stream-restart")]
    pub rate_control_method: AmfRateControlMethod,
    #[schema(strings(
        display_name = "Encoder options",
        help = "Static AMF encoder overrides. Numeric values are ignored when set to -1, which keeps BALVR's current behavior or the driver default. On/off options use Default, Off, and On."
    ))]
    #[schema(flag = "stream-restart")]
    pub encoder: AmfEncoderOptions,
    #[schema(strings(
        display_name = "Pre-analysis options",
        help = "Applied to the encoder pre-analysis module. These have an effect when pre-analysis is enabled."
    ))]
    #[schema(flag = "stream-restart")]
    pub pre_analysis_options: AmfPreAnalysisOptions,
    #[schema(strings(display_name = "AV1 options"))]
    #[schema(flag = "stream-restart")]
    pub av1: AmfAv1Options,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(collapsible)]
pub struct SoftwareEncodingConfig {
    #[schema(strings(
        display_name = "Force software encoding",
        help = "Forces the encoder to use CPU instead of GPU"
    ))]
    #[schema(flag = "stream-restart")]
    pub force_software_encoding: bool,

    #[schema(strings(display_name = "Encoder thread count"))]
    #[schema(flag = "stream-restart")]
    pub thread_count: u32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(collapsible)]
pub struct HDRConfig {
    #[schema(strings(
        display_name = "Enable HDR",
        help = "If the client has no preference, enables compositing VR layers to an RGBA float16 framebuffer, and doing sRGB/YUV conversions in shader code."
    ))]
    #[schema(flag = "stream-restart")]
    pub enable: Option<bool>,

    #[schema(strings(
        display_name = "Force HDR sRGB Correction",
        help = "Forces sRGB correction on all composited SteamVR layers. Useful if an HDR-injected game is too dark."
    ))]
    #[schema(flag = "stream-restart")]
    pub force_hdr_srgb_correction: bool,

    #[schema(strings(
        display_name = "Clamp HDR extended range",
        help = "Clamps HDR extended range to 0.0~1.0, useful if you only want HDR to reduce banding."
    ))]
    #[schema(flag = "stream-restart")]
    pub clamp_hdr_extended_range: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(collapsible)]
pub struct EncoderConfig {
    #[schema(flag = "stream-restart")]
    #[schema(strings(
        display_name = "Quality preset",
        help = "Controls overall quality preset of the encoder. Works only on Windows AMD AMF, Linux VAAPI (AMD/Intel)."
    ))]
    pub quality_preset: EncoderQualityPreset,

    #[schema(
        strings(
            display_name = "Enable VBAQ/CAQ",
            help = "Enables Variance Based Adaptive Quantization on h264 and HEVC, and Content Adaptive Quantization on AV1. Gives smooth areas such as snow or sky more bits, so gradients next to detailed content don't break into bands or blocks."
        ),
        flag = "stream-restart"
    )]
    pub enable_vbaq: bool,

    #[schema(strings(help = r#"CBR: Constant BitRate mode. This is recommended.
VBR: Variable BitRate mode. Not recommended because it may throw off the adaptive bitrate algorithm."#))]
    #[schema(flag = "stream-restart")]
    pub rate_control_mode: RateControlMode,

    #[schema(strings(
        display_name = "h264: Profile",
        help = "Whenever possible, attempts to use this profile. May increase compatibility with varying mobile devices. Only has an effect for h264. Doesn't affect NVENC on Windows."
    ))]
    #[schema(flag = "stream-restart")]
    pub h264_profile: H264Profile,

    #[schema(strings(help = r#"CAVLC algorithm is recommended.
CABAC produces better compression but it's significantly slower and may lead to runaway latency"#))]
    #[schema(flag = "stream-restart")]
    pub entropy_coding: EntropyCoding,

    #[schema(strings(
        help = r#"In CBR mode, this makes sure the bitrate does not fall below the assigned value. This is mostly useful for debugging."#
    ))]
    #[schema(flag = "stream-restart")]
    pub filler_data: bool,

    #[schema(strings(
        display_name = "10-bit encoding",
        help = "Sets the encoder to use 10 bits per channel instead of 8, if the client has no preference. Does not work on Linux with Nvidia"
    ))]
    #[schema(flag = "stream-restart")]
    pub use_10bit: Option<bool>,

    #[schema(strings(
        display_name = "Encoding Gamma",
        help = "To prioritize darker pixels at the expense of potentially additional banding in midtones, set to 2.2. To allow the encoder to decide priority on its own, set to 1.0."
    ))]
    #[schema(flag = "stream-restart")]
    pub encoding_gamma: Option<f32>,

    #[schema(strings(display_name = "HDR"))]
    #[schema(flag = "stream-restart")]
    pub hdr: HDRConfig,

    #[schema(strings(display_name = "NVENC"))]
    #[schema(flag = "stream-restart")]
    pub nvenc: NvencConfig,

    #[schema(strings(display_name = "AMF"))]
    #[schema(flag = "stream-restart")]
    pub amf: AmfConfig,

    #[schema(strings(display_name = "Software (CPU) encoding"))]
    pub software: SoftwareEncodingConfig,

    #[schema(strings(
        display_name = "PyroWave chroma",
        help = "4:2:0 sends color at half resolution on each axis. 4:4:4 sends full-resolution color, which keeps colored edges and small colored text sharp, but costs bits and client decode time."
    ))]
    #[schema(flag = "stream-restart")]
    pub pyrowave_chroma: PyrowaveChroma,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum MediacodecPropType {
    Float,
    Int32,
    Int64,
    String,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MediacodecProperty {
    #[schema(strings(display_name = "Type"))]
    pub ty: MediacodecPropType,
    pub value: String,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
pub struct EncoderLatencyLimiter {
    #[schema(strings(
        help = "Allowed percentage of frame interval to allocate for video encoding"
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0.3, max = 1.0, step = 0.01)))]
    pub max_saturation_multiplier: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(collapsible)]
pub struct DecoderLatencyLimiter {
    #[schema(strings(
        display_name = "Maximum decoder latency",
        help = "When the decoder latency goes above this threshold, the bitrate will be reduced"
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 1, max = 50)), suffix = "ms")]
    pub max_decoder_latency_ms: u64,

    #[schema(strings(
        display_name = "latency overstep",
        help = "Number of consecutive frames above the threshold to trigger a bitrate reduction"
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 1, max = 100)), suffix = " frames")]
    pub latency_overstep_frames: usize,

    #[schema(strings(
        help = "Controls how much the bitrate is reduced when the decoder latency goes above the threshold"
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0.5, max = 1.0)))]
    pub latency_overstep_multiplier: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(gui = "button_group")]
pub enum BitrateMode {
    #[schema(strings(display_name = "Constant"))]
    ConstantMbps(#[schema(gui(slider(min = 5, max = 1000, logarithmic)), suffix = "Mbps")] u64),

    #[schema(collapsible)]
    Adaptive {
        #[schema(strings(
            help = "Percentage of network bandwidth to allocate for video transmission"
        ))]
        #[schema(flag = "real-time")]
        #[schema(gui(slider(min = 0.5, max = 5.0, step = 0.01)))]
        saturation_multiplier: f32,

        #[schema(strings(display_name = "Maximum bitrate"))]
        #[schema(flag = "real-time")]
        #[schema(gui(slider(min = 1, max = 1000, logarithmic)), suffix = "Mbps")]
        max_throughput_mbps: Switch<u64>,

        #[schema(strings(display_name = "Minimum bitrate"))]
        #[schema(flag = "real-time")]
        #[schema(gui(slider(min = 1, max = 100, logarithmic)), suffix = "Mbps")]
        min_throughput_mbps: Switch<u64>,

        #[schema(strings(display_name = "Maximum network latency"))]
        #[schema(flag = "real-time")]
        #[schema(gui(slider(min = 1, max = 50)), suffix = "ms")]
        max_network_latency_ms: Switch<u64>,

        #[schema(flag = "real-time")]
        encoder_latency_limiter: Switch<EncoderLatencyLimiter>,

        #[schema(strings(
            help = "Currently there is a bug where the decoder latency keeps rising when above a certain bitrate"
        ))]
        #[schema(flag = "real-time")]
        decoder_latency_limiter: Switch<DecoderLatencyLimiter>,
    },
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
pub struct BitrateAdaptiveFramerateConfig {
    #[schema(strings(
        display_name = "FPS reset threshold multiplier",
        help = "If the framerate changes more than this factor, trigger a parameters update",
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 1.0, max = 3.0, step = 0.1)))]
    pub framerate_reset_threshold_multiplier: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(collapsible)]
pub struct BitrateConfig {
    #[schema(flag = "real-time")]
    pub mode: BitrateMode,

    #[schema(strings(
        help = "Ensure that the specified bitrate value is respected regardless of the framerate"
    ))]
    #[schema(flag = "real-time")]
    pub adapt_to_framerate: Switch<BitrateAdaptiveFramerateConfig>,

    #[schema(strings(help = "Controls the smoothness during calculations"))]
    pub history_size: usize,

    #[schema(strings(
        help = "When this is enabled, an IDR frame is requested after the bitrate is changed.
This has an effect only on AMD GPUs."
    ))]
    #[schema(flag = "stream-restart")]
    pub image_corruption_fix: bool,
}

#[repr(u8)]
#[derive(SettingsSchema, Serialize, Deserialize, Copy, Clone, PartialEq)]
pub enum ClientsideFoveationLevel {
    Low = 1,
    Medium = 2,
    High = 3,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
pub enum ClientsideFoveationMode {
    Static { level: ClientsideFoveationLevel },
    Dynamic { max_level: ClientsideFoveationLevel },
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
pub struct ClientsideFoveationConfig {
    pub mode: ClientsideFoveationMode,

    #[schema(strings(display_name = "Foveation offset"))]
    #[schema(gui(slider(min = -45.0, max = 45.0, step = 0.1)), suffix = "°")]
    pub vertical_offset_deg: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(collapsible)]
pub struct FoveatedEncodingConfig {
    #[schema(strings(help = "Force enable on smartphone clients"))]
    pub force_enable: bool,

    #[schema(strings(
        display_name = "Center region size",
        help = "Width and height, in X/Y order"
    ))]
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)))]
    #[schema(flag = "stream-restart")]
    pub center_size: [f32; 2],

    #[schema(strings(
        display_name = "Center shift",
        help = "Horizontal and vertical shift, in X/Y order. Used for fixed foveated encoding and when eye tracking is unavailable. Eye-tracking centers replace this shift rather than adding to it."
    ))]
    #[schema(gui(slider(min = -1.0, max = 1.0, step = 0.01)))]
    #[schema(flag = "stream-restart")]
    pub center_shift: [f32; 2],

    #[schema(strings(help = "Horizontal and vertical compression ratios, in X/Y order"))]
    #[schema(gui(slider(min = 1.0, max = 10.0, step = 1.0)))]
    #[schema(flag = "stream-restart")]
    pub edge_ratio: [f32; 2],
}

#[repr(C)]
#[derive(SettingsSchema, Clone, Copy, Serialize, Deserialize, Pod, Zeroable)]
pub struct ColorCorrectionConfig {
    // Linear offset. 0.01 already lifts black to about 11% gray, so the old ±1 span was
    // almost entirely "the picture is gone".
    #[schema(strings(
        help = "0 leaves the image unchanged. Added in linear light, so this mostly lifts or crushes shadows."
    ))]
    #[schema(gui(slider(min = -0.05, max = 0.05, step = 0.001)))]
    #[schema(flag = "real-time")]
    #[schema(flag = "live-preview")]
    pub brightness: f32,

    // Shader contrast is (value + 1) around mid gray. ±0.1 already clips or washes shadows.
    #[schema(strings(
        help = "0 leaves the image unchanged. Positive increases contrast. The ends are a strong grade."
    ))]
    #[schema(gui(slider(min = -0.1, max = 0.1, step = 0.001)))]
    #[schema(flag = "real-time")]
    #[schema(flag = "live-preview")]
    pub contrast: f32,

    // Shader saturation is (value + 1): 0 is unchanged, 1 is twice the color, -1 is gray.
    // 5 is six times the color.
    #[schema(strings(
        help = "0 leaves colors unchanged. Positive is more vivid, negative is closer to gray. The high end is a very strong grade."
    ))]
    #[schema(gui(slider(min = -1.0, max = 5.0, step = 0.005)))]
    #[schema(flag = "real-time")]
    #[schema(flag = "live-preview")]
    pub saturation: f32,

    // pow(color, 1/gamma). 1 is unchanged. The old minimum of 0 made 0.01 a black frame.
    #[schema(strings(help = "1 leaves the image unchanged. Lower darkens, higher brightens."))]
    #[schema(gui(slider(min = 0.5, max = 2.0, step = 0.005)))]
    #[schema(flag = "real-time")]
    #[schema(flag = "live-preview")]
    pub gamma: f32,

    // Unsharp amount. Past about 1.5 the halos take over; the old maximum was 5.
    #[schema(strings(help = "0 is off. Positive sharpens edges, negative softens them."))]
    #[schema(gui(slider(min = -0.5, max = 1.5, step = 0.005)))]
    #[schema(flag = "real-time")]
    #[schema(flag = "live-preview")]
    pub sharpening: f32,

    // Channel gains, applied after contrast and saturation and before gamma. 1 is unchanged.
    #[schema(strings(
        display_name = "Red",
        help = "1 leaves red unchanged. Multiplies the red channel. The ends are a strong grade."
    ))]
    #[schema(gui(slider(min = 0.5, max = 2.0, step = 0.005)))]
    #[schema(flag = "real-time")]
    #[schema(flag = "live-preview")]
    pub red: f32,

    #[schema(strings(
        display_name = "Green",
        help = "1 leaves green unchanged. Multiplies the green channel. The ends are a strong grade."
    ))]
    #[schema(gui(slider(min = 0.5, max = 2.0, step = 0.005)))]
    #[schema(flag = "real-time")]
    #[schema(flag = "live-preview")]
    pub green: f32,

    #[schema(strings(
        display_name = "Blue",
        help = "1 leaves blue unchanged. Multiplies the blue channel. The ends are a strong grade."
    ))]
    #[schema(gui(slider(min = 0.5, max = 2.0, step = 0.005)))]
    #[schema(flag = "real-time")]
    #[schema(flag = "live-preview")]
    pub blue: f32,
}

#[repr(u8)]
#[derive(SettingsSchema, Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq, Default)]
#[schema(gui = "button_group")]
pub enum CodecType {
    #[default]
    #[schema(strings(display_name = "H.264"))]
    H264 = 0,
    #[schema(strings(display_name = "HEVC"))]
    Hevc = 1,
    #[schema(strings(display_name = "AV1"))]
    AV1 = 2,
    #[schema(strings(display_name = "Pyrowave"))]
    Pyrowave = 3,
}

#[repr(u8)]
#[derive(SettingsSchema, Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq)]
#[schema(gui = "button_group")]
pub enum H264Profile {
    #[schema(strings(display_name = "High"))]
    High = 0,
    #[schema(strings(display_name = "Main"))]
    Main = 1,
    #[schema(strings(display_name = "Baseline"))]
    Baseline = 2,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct RgbChromaKeyConfig {
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0, max = 255)))]
    pub red: u8,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0, max = 255)))]
    pub green: u8,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0, max = 255)))]
    pub blue: u8,

    #[schema(strings(help = "The threshold is applied per-channel"))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 1, max = 255)))]
    pub distance_threshold: u8,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0.01, max = 1.0, step = 0.01)))]
    pub feathering: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct HsvChromaKeyConfig {
    #[schema(strings(display_name = "Hue start max"), suffix = "°")]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -179.0, max = 539.0, step = 1.0)))]
    pub hue_start_max_deg: f32,

    #[schema(strings(display_name = "Hue start min"), suffix = "°")]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -179.0, max = 539.0, step = 1.0)))]
    pub hue_start_min_deg: f32,

    #[schema(strings(display_name = "Hue end min"), suffix = "°")]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -179.0, max = 539.0, step = 1.0)))]
    pub hue_end_min_deg: f32,

    #[schema(strings(display_name = "Hue end max"), suffix = "°")]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -179.0, max = 539.0, step = 1.0)))]
    pub hue_end_max_deg: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -0.5, max = 1.5, step = 0.01)))]
    pub saturation_start_max: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -0.5, max = 1.5, step = 0.01)))]
    pub saturation_start_min: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -0.5, max = 1.5, step = 0.01)))]
    pub saturation_end_min: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -0.5, max = 1.5,step = 0.01)))]
    pub saturation_end_max: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -0.5, max = 1.5, step = 0.01)))]
    pub value_start_max: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -0.5, max = 1.5, step = 0.01)))]
    pub value_start_min: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -0.5, max = 1.5, step = 0.01)))]
    pub value_end_min: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -0.5, max = 1.5, step = 0.01)))]
    pub value_end_max: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Debug)]
#[schema(gui = "button_group")]
pub enum PassthroughMode {
    Blend {
        #[schema(strings(
            help = "Enabling this will adapt transparency based on the brightness of each pixel.
This is a similar effect to AR glasses."
        ))]
        #[schema(flag = "real-time")]
        premultiplied_alpha: bool,

        #[schema(flag = "real-time")]
        #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)))]
        threshold: f32,
    },

    #[schema(strings(display_name = "RGB Chroma Key"))]
    RgbChromaKey(#[schema(flag = "real-time")] RgbChromaKeyConfig),

    #[schema(strings(display_name = "HSV Chroma Key"))]
    HsvChromaKey(#[schema(flag = "real-time")] HsvChromaKeyConfig),
}

#[repr(u8)]
#[derive(SettingsSchema, Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq)]
#[schema(gui = "button_group")]
pub enum ClientsidePostProcessingSuperSamplingMode {
    Disabled = 0,
    Normal = 1 << 0,
    Quality = 1 << 1,
}

#[repr(u8)]
#[derive(SettingsSchema, Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq)]
#[schema(gui = "button_group")]
pub enum ClientsidePostProcessingSharpeningMode {
    Disabled = 0,
    Normal = 1 << 2,
    Quality = 1 << 3,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ClientsidePostProcessingConfig {
    #[schema(strings(
        help = "Reduce flicker for high contrast edges.\nUseful when the input resolution is high compared to the headset display"
    ))]
    pub super_sampling: ClientsidePostProcessingSuperSamplingMode,
    #[schema(strings(
        help = "Improve clarity of high contrast edges and counteract blur.\nUseful when the input resolution is low compared to the headset display"
    ))]
    pub sharpening: ClientsidePostProcessingSharpeningMode,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct UpscalingConfig {
    #[schema(strings(
        help = "Improves visual quality by using the edge direction to upscale at a slight performance loss"
    ))]
    pub edge_direction: bool,
    #[schema(gui(slider(min = 1.0, max = 16.0, step = 1.0)))]
    pub edge_threshold: f32,
    #[schema(gui(slider(min = 1.0, max = 2.0, step = 0.01)))]
    pub edge_sharpness: f32,
    #[schema(gui(slider(min = 1.0, max = 3.0, step = 0.01)))]
    #[schema(strings(
        help = "Dimensional resolution multiplier, high values will cause performance issues with weaker headset hardware or higher resolutions"
    ))]
    pub upscale_factor: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, PartialEq, Clone, Debug)]
pub struct PicoColorBoostConfig {
    #[schema(
        strings(
            display_name = "Saturation boost",
            help = "Linear-RGB Rec.709 saturation multiplier applied in Pico's compositor Mode 2 (1.0 = stock, 1.20 = subtle, 1.30 = balanced, 1.35 = recommended, 1.40 = strong)."
        ),
        flag = "real-time",
        gui(slider(min = 1.0, max = 1.6, step = 0.01)),
        suffix = "x"
    )]
    pub saturation_boost: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, PartialEq, Clone, Debug)]
pub struct ClientToneMappingConfig {
    #[schema(
        strings(
            display_name = "Shadow toe crush",
            help = "Smoothly deepens near-black shadows (0.00 = off, 0.015 = subtle, 0.03 = strong) without hard-clipping."
        ),
        flag = "real-time",
        gui(slider(min = 0.0, max = 0.06, step = 0.005))
    )]
    pub toe_strength: f32,

    #[schema(
        strings(
            display_name = "Highlight shoulder",
            help = "Gently rolls off top highlights (0.00 = off, 0.15 = subtle) so wide-gamut boosts do not hard-clip brights."
        ),
        flag = "real-time",
        gui(slider(min = 0.0, max = 0.4, step = 0.02))
    )]
    pub shoulder_strength: f32,

    #[schema(
        strings(
            display_name = "8-bit swapchain dithering",
            help = "Adds sub-LSB triangular-PDF Interleaved Gradient Noise before writing to the 8-bit sRGB swapchain to hide dark gradient banding."
        ),
        flag = "real-time"
    )]
    pub dither: bool,

    #[schema(
        strings(
            display_name = "Eigengrau (retinal dark noise) strength",
            help = "Adds subtle, binocularly uncorrelated temporal dark noise in near-black regions to break up flat LCD backlight bleed (0.000 = off, 0.030-0.060 = subtle)."
        ),
        flag = "real-time",
        gui(slider(min = 0.0, max = 0.15, step = 0.005))
    )]
    pub eigengrau_strength: f32,

    #[schema(
        strings(
            display_name = "Eigengrau shadow ceiling",
            help = "sRGB luminance where retinal dark noise smoothly fades to zero (0.18 = deep shadows only)."
        ),
        flag = "real-time",
        gui(slider(min = 0.05, max = 0.40, step = 0.01))
    )]
    pub eigengrau_ceiling: f32,

    #[schema(
        strings(
            display_name = "Eigengrau chromaticity",
            help = "Blends between pure achromatic luma noise (0.0) and independent per-channel RGB retinal noise (1.0)."
        ),
        flag = "real-time",
        gui(slider(min = 0.0, max = 1.0, step = 0.05))
    )]
    pub eigengrau_chroma: f32,

    #[schema(
        strings(
            display_name = "Eigengrau grain size",
            help = "Spatial scale of the retinal noise in swapchain pixels (1.0 = native pixel fine grain, 2.0 = softer receptive-field grain)."
        ),
        flag = "real-time",
        gui(slider(min = 1.0, max = 4.0, step = 0.5)),
        suffix = " px"
    )]
    pub eigengrau_grain_size: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, PartialEq, Clone, Debug)]
pub struct TransportToeConfig {
    #[schema(
        strings(
            display_name = "Toe strength",
            help = "Stretches dark sRGB shadows before 10-bit HEVC/H.264 encoding via s + k*s*(1-s)^2 and inverts it frame-accurately on the headset. Boosts dark precision up to ~2x while keeping bright saturated colors near 1x slope."
        ),
        flag = "real-time",
        gui(slider(min = 0.0, max = 1.0, step = 0.05))
    )]
    pub strength: f32,

    #[schema(
        strings(
            display_name = "Adaptive to scene brightness",
            help = "Automatically scales toe strength up to full strength in dark scenes and smoothly relaxes it toward 0 in bright scenes, synced per-frame in the video header."
        ),
        flag = "real-time"
    )]
    pub adaptive: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct VideoConfig {
    #[schema(flag = "real-time")]
    pub passthrough: Switch<PassthroughMode>,

    pub bitrate: BitrateConfig,

    #[schema(strings(
        help = "HEVC may provide better visual fidelity at the cost of increased encoder latency"
    ))]
    #[schema(flag = "stream-restart")]
    pub preferred_codec: CodecType,

    #[schema(strings(
        notice = r"Disabling foveated encoding may result in significantly higher encode/decode times and stuttering, or even crashing.
If you want to reduce the amount of pixelation on the edges, increase the center region width and height.
For eye-tracked foveation, enable Headset > Face tracking > Sink > Eye-tracked foveated encoding."
    ))]
    #[schema(flag = "stream-restart")]
    pub foveated_encoding: Switch<FoveatedEncodingConfig>,

    #[schema(strings(
        help = "Brightness, contrast, saturation, gamma, sharpening, and the red, green, and blue channel gains apply on the next frame. Turning color correction on or off rebuilds the composition pass. SteamVR stays open."
    ))]
    #[schema(flag = "stream-restart")]
    pub color_correction: Switch<ColorCorrectionConfig>,

    #[schema(strings(
        help = "Removes a game's dither and film grain before the frame is encoded. Grain changes on every frame, and the encoder spends its bitrate on it: in grainy dark scenes, such as Beat Saber's, the picture then comes out soft. Each pixel is averaged with its neighbors that differ from it by no more than the threshold, and only where the area looks like grain, whose brightness steps are independent from pixel to pixel; faint real texture is smooth over a pixel or more and is left alone. Edges and anything with more contrast than the threshold are never averaged. Runs before color correction, whose sharpening would amplify the grain."
    ))]
    #[schema(flag = "stream-restart")]
    pub grain_filter: Switch<GrainFilterConfig>,

    #[schema(
        strings(
            display_name = "Maximum buffering",
            help = "Increasing this value will help reduce stutter but it will increase latency. At 0, the decoder always drains to the newest picture immediately for minimum latency."
        ),
        gui(slider(min = 0.0, max = 10.0, step = 0.1, logarithmic)),
        suffix = " frames"
    )]
    pub max_buffering_frames: f32,

    #[schema(gui(slider(min = 0.50, max = 0.99, step = 0.01)))]
    pub buffering_history_weight: f32,

    #[schema(strings(
        help = r"Enforces server-side frame pacing to match the headset's refresh rate. It shouldn't be disabled except in certain circumstances when you know the VR game will not meet the target framerate."
    ))]
    #[schema(flag = "real-time")]
    pub enforce_server_frame_pacing: bool,

    #[cfg_attr(not(target_os = "linux"), schema(flag = "hidden"))]
    #[schema(strings(
        display_name = "AMDGPU high-performance clock mode",
        help = "Linux only. Sets AMDGPU power_dpm_force_performance_level to 'high' while SteamVR is running (when writable by your user) and restores the previous mode on exit. Prevents GPU and VA-API encoder downclocking under light/foveated GPU load."
    ))]
    #[schema(flag = "steamvr-restart")]
    pub linux_amdgpu_high_dpm: bool,

    #[schema(flag = "stream-restart")]
    pub encoder_config: EncoderConfig,

    #[schema(strings(
        help = "Attempts to use a software decoder on the device. Slow, but may work around broken codecs."
    ))]
    pub force_software_decoder: bool,

    pub mediacodec_extra_options: Vec<(String, MediacodecProperty)>,

    #[schema(strings(
        help = "Resolution used for encoding and decoding. Relative to a single eye view."
    ))]
    #[schema(flag = "steamvr-restart")]
    pub transcoding_view_resolution: FrameSize,

    #[schema(strings(
        help = "This is the resolution that SteamVR will use as default for the game rendering. Relative to a single eye view."
    ))]
    #[schema(flag = "steamvr-restart")]
    pub emulated_headset_view_resolution: FrameSize,

    #[schema(strings(display_name = "Preferred FPS"))]
    #[schema(gui(slider(min = 60.0, max = 240.0)), suffix = "Hz")]
    pub preferred_fps: f32,

    #[schema(strings(
        display_name = "Graphics adapter",
        help = "GPU that encodes the stream. Pick the same card SteamVR is using. A mismatch on a PC with both an AMD and an NVIDIA card makes encoding fail. Changing this restarts SteamVR."
    ))]
    #[schema(flag = "steamvr-restart")]
    pub adapter_index: u32,

    #[schema(strings(
        display_name = "Client-side foveation",
        help = "Shades the edges of the stream on the headset at a lower rate. Where the runtime supports it, as on Pico 4 Enterprise, the full-rate region follows the eyes; elsewhere it stays at the lens center."
    ))]
    pub clientside_foveation: Switch<ClientsideFoveationConfig>,

    #[schema(strings(
        display_name = "Client-side post-processing",
        help = "Hardware optimized algorithms, available on Quest and Pico headsets"
    ))]
    #[schema(flag = "real-time")]
    pub clientside_post_processing: Switch<ClientsidePostProcessingConfig>,

    #[schema(strings(
        display_name = "Pico wide-gamut color boost",
        help = "On rooted Pico 4 / 4 Pro / 4 Enterprise headsets, applies a linear-RGB saturation boost via Pico's compositor Mode 2 while BALVR is open and restores your previous color mode on pause or exit. Eye Protection mode is left untouched. Applies live."
    ))]
    #[schema(flag = "real-time")]
    pub pico_color_boost: Switch<PicoColorBoostConfig>,

    #[schema(strings(
        display_name = "Client-side tone shaping & dithering",
        help = "Post-decode headset shader options: smooth near-black toe crush, soft highlight shoulder roll-off, and sub-LSB sRGB dithering. Applies live."
    ))]
    #[schema(flag = "real-time")]
    pub client_tone_mapping: Switch<ClientToneMappingConfig>,

    #[schema(strings(
        display_name = "Dark-shadow transport toe",
        help = "Applies a bright-preserving sRGB toe-lift curve before HEVC/H.264 encoding (with optional per-frame scene-brightness adaptation) and inverts it frame-accurately on the headset. Applies live."
    ))]
    #[schema(flag = "real-time")]
    pub transport_toe: Switch<TransportToeConfig>,

    #[schema(strings(help = "Snapdragon Game Super Resolution client-side upscaling"))]
    pub upscaling: Switch<UpscalingConfig>,

    #[schema(strings(
        display_name = "4:2:0 chroma preview",
        help = "Debug comparison: the right half of each eye shows the stream with its color reduced to 4:2:0 on the client, the left half is unchanged. Only meaningful with a 4:4:4 stream (PyroWave chroma 4:4:4)."
    ))]
    pub chroma_420_preview: bool,

    #[schema(strings(
        display_name = "Foveal 4:4:4 inset",
        help = "Sends a square from the center of each eye a second time as PyroWave 4:4:4 and draws it over the H.264 picture, for full-resolution color where you look. Needs foveated encoding and H.264/HEVC. A frame is only shown together with its inset: while the inset is late the previous frame stays on screen, and a frame whose inset was lost is skipped. Only when no inset has decoded for half a second are frames shown without one."
    ))]
    #[schema(flag = "stream-restart")]
    pub foveal_chroma_inset: Switch<FovealChromaInsetConfig>,

    /// Wi-Fi values of the bandwidth settings above. The dashboard shows them in place of those
    /// settings when its USB / Wi-Fi selector is on Wi-Fi, so the section itself is hidden.
    #[schema(flag = "hidden")]
    #[schema(strings(
        display_name = "Wi-Fi",
        help = "Used instead of the settings of the same name while the headset streams over Wi-Fi, including the Wi-Fi fallback after the cable is unplugged."
    ))]
    pub wireless: VideoLinkConfig,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(collapsible)]
pub struct GrainFilterConfig {
    #[schema(strings(
        help = "Largest difference between a pixel and a neighbor that is averaged into it, in 8-bit levels of linear light, per channel. Beat Saber's grain is about one level."
    ))]
    #[schema(gui(slider(min = 0.5, max = 4.0, step = 0.25)))]
    #[schema(flag = "stream-restart")]
    pub threshold: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(collapsible)]
pub struct FovealChromaInsetConfig {
    #[schema(strings(
        help = "Side of the square per eye, in encoded pixels. Clamped to the sharp center of the foveated frame and rounded down to an even size."
    ))]
    #[schema(gui(slider(min = 128, max = 1024, step = 32)), suffix = "px")]
    #[schema(flag = "stream-restart")]
    pub size: u32,

    #[schema(strings(
        help = "The inset's bitrate. With Adaptive bitrate and \"Follow Adaptive bitrate\" on, this is the most it uses."
    ))]
    #[schema(gui(slider(min = 20, max = 600, step = 10)), suffix = "Mbps")]
    #[schema(flag = "stream-restart")]
    pub bitrate_mbps: u32,

    #[schema(strings(
        display_name = "Follow Adaptive bitrate",
        help = "With Adaptive bitrate, the inset shares the measured link with the H.264 picture: it takes what is left once the picture reaches its maximum, at least a quarter of the link and at most the bitrate above. Off keeps the inset at its bitrate, and Adaptive gives the picture what the inset leaves."
    ))]
    #[schema(flag = "stream-restart")]
    pub follow_adaptive_bitrate: bool,

    #[schema(strings(
        help = "Fades the inset into the H.264 picture instead of drawing a hard-edged square. 0 draws the whole square; above 0 the inset is a disc that starts fading at this fraction of its radius from the edge, so 0.5 keeps the inner half of the radius at full strength. Applies from the next connection."
    ))]
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.05)))]
    pub edge_fade: f32,

    #[schema(strings(
        display_name = "Standalone OpenXR quad layer",
        help = "Submit the foveal inset as separate per-eye OpenXR quad layers for 1:1 sharpness through ATW. Turning this off blends the inset directly into the main projection pass in tile memory, saving ~0.9 ms client GPU and ~7% GPU load at the cost of one extra bilinear resample."
    ))]
    #[schema(flag = "stream-restart")]
    pub standalone_quad_layer: bool,
}

/// How the headset reaches the streamer. Each link has its own bandwidth settings.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StreamLink {
    /// USB, through adb port forwarding.
    Usb,
    Wifi,
}

impl StreamLink {
    pub fn from_wired(wired: bool) -> Self {
        if wired { Self::Usb } else { Self::Wifi }
    }
}

/// The Wi-Fi values of the VR settings that set how much the stream sends. Over Wi-Fi each field
/// replaces the `VideoConfig` field of the same name.
#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct VideoLinkConfig {
    #[schema(strings(display_name = "Preferred FPS"))]
    #[schema(gui(slider(min = 60.0, max = 240.0)), suffix = "Hz")]
    pub preferred_fps: f32,

    pub bitrate: BitrateConfig,

    #[schema(strings(
        help = "HEVC may provide better visual fidelity at the cost of increased encoder latency"
    ))]
    #[schema(flag = "stream-restart")]
    pub preferred_codec: CodecType,

    #[schema(flag = "stream-restart")]
    pub foveated_encoding: Switch<FoveatedEncodingConfig>,

    #[schema(flag = "stream-restart")]
    pub encoder_config: EncoderConfig,

    #[schema(strings(display_name = "Foveal 4:4:4 inset"))]
    #[schema(flag = "stream-restart")]
    pub foveal_chroma_inset: Switch<FovealChromaInsetConfig>,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(gui = "button_group")]
pub enum CustomAudioDeviceConfig {
    #[schema(strings(display_name = "By name (substring)"))]
    NameSubstring(String),
    #[schema(strings(display_name = "By index"))]
    Index(usize),
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct AudioBufferingConfig {
    #[schema(strings(
        display_name = "Average buffering",
        help = "Target audio jitter buffer. Lower values (15-20 ms) cut audio lag for rhythm games over USB; higher values (40-60 ms) prevent crackles over Wi-Fi."
    ))]
    #[schema(gui(slider(min = 0, max = 200)), suffix = "ms")]
    pub average_buffering_ms: u64,

    #[schema(strings(
        display_name = "Batch size",
        help = "Playback callback chunk and cross-fade duration. 4-5 ms works well over USB; 10 ms is safer over Wi-Fi."
    ))]
    #[schema(gui(slider(min = 1, max = 20)), suffix = "ms")]
    pub batch_ms: u64,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct GameAudioLinkConfig {
    pub buffering: AudioBufferingConfig,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct GameAudioConfig {
    #[cfg_attr(target_os = "linux", schema(flag = "hidden"))]
    pub device: Option<CustomAudioDeviceConfig>,

    #[cfg_attr(target_os = "linux", schema(flag = "hidden"))]
    #[schema(strings(display_name = "Mute desktop audio when streaming"))]
    pub mute_when_streaming: bool,

    pub buffering: AudioBufferingConfig,

    #[schema(flag = "hidden")]
    pub wireless: GameAudioLinkConfig,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub enum MicrophoneDevicesConfig {
    Automatic,
    #[schema(strings(display_name = "Steam Streaming Microphone"))]
    SteamStreamingMicrophone,
    #[schema(strings(display_name = "Virtual Audio Cable"))]
    VAC,
    #[schema(strings(display_name = "VB Cable"))]
    VBCable,
    #[schema(strings(display_name = "VoiceMeeter"))]
    VoiceMeeter,
    #[schema(strings(display_name = "VoiceMeeter Aux"))]
    VoiceMeeterAux,
    #[schema(strings(display_name = "VoiceMeeter VAIO3"))]
    VoiceMeeterVaio3,
    Custom {
        #[schema(strings(help = "This device is used by BALVR to output microphone audio"))]
        sink: CustomAudioDeviceConfig,
        #[schema(strings(help = "This device is set in SteamVR as the default microphone"))]
        source: CustomAudioDeviceConfig,
    },
}

// Note: sample rate is a free parameter for microphone, because both server and client supports
// resampling. In contrary, for game audio, the server does not support resampling.
#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct MicrophoneConfig {
    #[cfg_attr(target_os = "linux", schema(flag = "hidden"))]
    pub devices: MicrophoneDevicesConfig,

    pub buffering: AudioBufferingConfig,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct AudioConfig {
    #[schema(strings(display_name = "Headset speaker"))]
    pub game_audio: Switch<GameAudioConfig>,

    #[cfg_attr(
        windows,
        schema(strings(
            display_name = "Headset microphone",
            notice = r"Uses BALVR's built-in virtual USB headset automatically when usbip-win2 is installed, or falls back to Steam Streaming Microphone / VB-CABLE / Virtual Audio Cable"
        ))
    )]
    #[cfg_attr(not(windows), schema(strings(display_name = "Headset microphone")))]
    pub microphone: Switch<MicrophoneConfig>,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub enum HeadsetEmulationMode {
    #[schema(strings(display_name = "Rift S"))]
    RiftS,
    #[schema(strings(display_name = "Quest 1"))]
    Quest1,
    #[schema(strings(display_name = "Quest 2"))]
    Quest2,
    #[schema(strings(display_name = "Quest Pro"))]
    QuestPro,
    #[schema(strings(display_name = "Pico 4"))]
    Pico4,
    Vive,
    Custom {
        serial_number: String,
    },
}

#[derive(SettingsSchema, Serialize, Deserialize, PartialEq, Clone)]
pub enum PerformanceLevel {
    #[schema(strings(display_name = "Power Saving"))]
    PowerSavings,
    #[schema(strings(display_name = "Sustained Low"))]
    SustainedLow,
    #[schema(strings(display_name = "Sustained High"))]
    SustainedHigh,
    #[schema(flag = "hidden")]
    Boost,
}

#[derive(SettingsSchema, Serialize, Deserialize, PartialEq, Clone)]
pub struct PerformanceLevelConfig {
    #[schema(flag = "real-time")]
    #[schema(strings(
        display_name = "CPU",
        help = "Headset CPU performance hint. Disabling this applies Sustained High on the running client."
    ))]
    pub cpu: Switch<PerformanceLevel>,
    #[schema(flag = "real-time")]
    #[schema(strings(
        display_name = "GPU",
        help = "Headset GPU performance hint. Disabling this applies Sustained High on the running client."
    ))]
    pub gpu: Switch<PerformanceLevel>,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
pub enum FaceTrackingSourcesConfig {
    PreferEyeTrackingOnly,
    PreferFullFaceTracking,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub enum SocialPresenceSinkConfig {
    #[schema(strings(
        display_name = "VRChat OSC",
        help = "Eye gaze and eyelids via /tracking/eye/*, plus native face tracking via /tracking/face/v1 (Unified Expressions, PICO/BD face tracking only)"
    ))]
    VrchatOsc { port: u16 },
    #[schema(strings(display_name = "VRCFaceTracking"))]
    VrcFaceTracking,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct OscPort {
    pub port: u16,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct FaceTrackingConfig {
    pub sources: FaceTrackingSourcesConfig,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct EyeTrackingConfig {
    #[schema(strings(
        display_name = "Eye-tracked foveated encoding",
        help = "Use the selected eye tracking input to move the foveation center. Requires Video > Foveated encoding to be enabled. Turn this off to keep fixed foveated encoding. Works with face tracking off."
    ))]
    #[schema(flag = "stream-restart")]
    pub foveated_encoding: bool,
    #[schema(strings(
        display_name = "Eye gaze for games",
        help = "Give games the headset's eye gaze through XR_EXT_eye_gaze_interaction, for eye-tracked foveated rendering (for example Quad-Views-Foveated or OpenXR Toolkit) and gaze input. Covers SteamVR games, which need SteamVR 2.12 or newer, and games on BALVR's own OpenXR runtime. Needs a headset with eye tracking. Works with face tracking off."
    ))]
    #[schema(flag = "steamvr-restart")]
    pub game_eye_gaze: bool,
    #[cfg_attr(not(target_os = "linux"), schema(flag = "hidden"))]
    #[schema(strings(
        display_name = "Dynamic Foveated Rendering (DXVK VRS)",
        help = "Linux only. Publishes live per-eye gaze to /dev/shm/vrchat_dfr_gaze (GAZ2 v1) and automatically applies/restores the bundled dxvk-gaze-vrs patch and Proton user_settings.py when SteamVR launches and exits. Disable in-game MSAA for VRS to activate."
    ))]
    pub linux_dfr_vrs: bool,
    #[cfg_attr(not(target_os = "linux"), schema(flag = "hidden"))]
    #[schema(strings(
        display_name = "DFR gaze-area anti-aliasing",
        help = "Linux only. Edge-directed subpixel anti-aliasing fused into the 1:1 foveal gaze center when Dynamic Foveated Rendering (DXVK VRS) is enabled (0 = off). Replaces in-game MSAA with zero VRAM overhead and no temporal ghosting."
    ))]
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.05)))]
    pub linux_gaze_aa: f32,
    #[schema(strings(
        display_name = "Gaze pitch offset",
        help = "Vertical trim applied to the reported eye gaze in degrees (positive shifts gaze upward). Use this if eye-tracked foveation or the foveal inset sits slightly above or below where you look even after headset calibration. Takes effect immediately."
    ))]
    #[schema(gui(slider(min = -10.0, max = 10.0, step = 0.5)), suffix = "°")]
    pub gaze_pitch_offset_deg: f32,
    #[schema(strings(
        display_name = "Gaze yaw offset",
        help = "Horizontal trim applied to the reported eye gaze in degrees (positive shifts gaze to the right). Takes effect immediately."
    ))]
    #[schema(gui(slider(min = -10.0, max = 10.0, step = 0.5)), suffix = "°")]
    pub gaze_yaw_offset_deg: f32,
    #[schema(strings(
        display_name = "OSC override",
        help = "Use external combined gaze received over OSC/UDP on localhost instead of headset eye directions. This input is shared by foveated encoding, eye gaze for games and social output. Turn this off to use headset eye tracking."
    ))]
    pub osc_override: Switch<OscPort>,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct BodyTrackingMetaConfig {
    pub prefer_full_body: bool,
    #[schema(strings(help = "Prefer active upper body tracking, Quest 3 only"))]
    pub prefer_high_fidelity: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
#[schema(gui = "button_group")]
pub enum BodyTrackingBDConfig {
    #[schema(strings(display_name = "Body Tracking"))]
    BodyTracking {
        #[schema(strings(
            help = "Improves accuracy of the tracking at the cost of higher latency."
        ))]
        high_accuracy: bool,
        #[schema(strings(
            help = "Open Pico's calibration app when connected motion trackers have not been calibrated, including trackers connected during a stream."
        ))]
        prompt_calibration_on_start: bool,
    },

    #[schema(strings(display_name = "Object Tracking"))]
    ObjectTracking,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq)]
pub struct BodyTrackingSourcesConfig {
    pub meta: BodyTrackingMetaConfig,
    pub bd: BodyTrackingBDConfig,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub enum BodyTrackingSinkConfig {
    #[schema(strings(display_name = "Fake Vive Trackers"))]
    FakeViveTracker,
    #[schema(strings(display_name = "VRChat Body OSC"))]
    VrchatBodyOsc { port: u16 },
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct BodyTrackingConfig {
    pub sources: BodyTrackingSourcesConfig,
    pub sink: BodyTrackingSinkConfig,
    #[schema(strings(help = "Turn this off to temporarily pause tracking."))]
    #[schema(flag = "real-time")]
    pub tracked: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct VMCConfig {
    pub host: String,
    pub port: u16,
    #[schema(strings(help = "Turn this off to temporarily pause sending data."))]
    #[schema(flag = "real-time")]
    pub publish: bool,
    #[schema(flag = "real-time")]
    pub orientation_correction: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub enum ControllersEmulationMode {
    #[schema(strings(display_name = "Rift S Touch"))]
    RiftSTouch,
    #[schema(strings(display_name = "Quest 1 Touch"))]
    Quest1Touch,
    #[schema(strings(display_name = "Quest 2 Touch"))]
    Quest2Touch,
    #[schema(strings(display_name = "Quest 3 Touch Plus"))]
    Quest3Plus,
    #[schema(strings(display_name = "Quest Pro"))]
    QuestPro,
    #[schema(strings(display_name = "Pico 4"))]
    Pico4,
    #[schema(strings(display_name = "PSVR2 Sense Controller"))]
    PSVR2Sense,
    #[schema(strings(display_name = "Valve Index"))]
    ValveIndex,
    #[schema(strings(display_name = "Vive Wand"))]
    ViveWand,
    #[schema(strings(display_name = "Vive Tracker"))]
    ViveTracker,
    Custom {
        serial_number: String,
        button_set: Vec<String>,
    },
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy)]
pub struct HysteresisThreshold {
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)))]
    pub value: f32,
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)))]
    pub deviation: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy)]
pub struct BinaryToScalarStates {
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)))]
    pub off: f32,
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)))]
    pub on: f32,
}

// Remaps 0..1 to custom range
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy)]
pub struct Range {
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)))]
    pub min: f32,
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)))]
    pub max: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub enum ButtonMappingType {
    Passthrough,
    HysteresisThreshold(HysteresisThreshold),
    BinaryToScalar(BinaryToScalarStates),
    Remap(Range),
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct ButtonBindingTarget {
    pub destination: String,
    pub mapping_type: ButtonMappingType,
    pub binary_conditions: Vec<String>,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct AutomaticButtonMappingConfig {
    pub click_threshold: HysteresisThreshold,
    pub touch_threshold: HysteresisThreshold,
    pub force_threshold: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct HandTrackingInteractionConfig {
    #[schema(flag = "real-time")]
    pub only_touch: bool,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = "How close the tips of your fingers need to be to register a pinch click."
    ))]
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)), suffix = "cm")]
    pub pinch_touch_distance: f32,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = "How close together the tips of your fingers need to be to start registering a pinch trigger pull."
    ))]
    #[schema(gui(slider(min = 0.0, max = 2.5, step = 0.025)), suffix = "cm")]
    pub pinch_trigger_distance: f32,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = "How close to your palm the tips of your fingers need to be to register a curl click."
    ))]
    #[schema(gui(slider(min = 0.0, max = 5.0)), suffix = "cm")]
    pub curl_touch_distance: f32,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = "How close to your palm the tips of your fingers need to be to start registering a trigger pull."
    ))]
    #[schema(gui(slider(min = 0.0, max = 10.0)), suffix = "cm")]
    pub curl_trigger_distance: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0.0, max = 100.0)), suffix = "%")]
    pub joystick_deadzone: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -5.0, max = 5.0)), suffix = "cm")]
    pub joystick_offset_horizontal: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = -5.0, max = 5.0)), suffix = "cm")]
    pub joystick_offset_vertical: f32,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = "The radius of motion of the joystick. The joystick can be controlled if the thumb is within 2x this range."
    ))]
    #[schema(gui(slider(min = 0.0, max = 5.0)), suffix = "cm")]
    pub joystick_range: f32,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = "How long the gesture must be continuously held before it is activated."
    ))]
    #[schema(gui(slider(min = 0, max = 1000)), suffix = "ms")]
    pub activation_delay: u32,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = "How long the gesture must be continuously released before it is deactivated."
    ))]
    #[schema(gui(slider(min = 0, max = 1000)), suffix = "ms")]
    pub deactivation_delay: u32,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = "How long the after the gesture has been deactivated before it can be activated again."
    ))]
    #[schema(gui(slider(min = 0, max = 1000)), suffix = "ms")]
    pub repeat_delay: u32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct HapticsConfig {
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0.0, max = 5.0, step = 0.1)))]
    pub intensity_multiplier: f32,

    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)))]
    pub amplitude_curve: f32,

    #[schema(strings(display_name = "Minimum duration"))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0.0, max = 0.1, step = 0.001)), suffix = "s")]
    pub min_duration_s: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct HandSkeletonConfig {
    #[schema(flag = "stream-restart")]
    #[schema(strings(
        display_name = "SteamVR input 2.0",
        help = r"Enabling this will use separate tracker objects with the full skeletal tracking level when hand tracking is detected. This is required for VRChat hand tracking."
    ))]
    pub steamvr_input_2_0: bool,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = r"Predict hand skeleton to make it less floaty. It may make hands too jittery."
    ))]
    pub predict: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct ControllersConfig {
    #[schema(strings(help = "Turning this off will make the controllers appear powered off."))]
    #[schema(flag = "real-time")]
    pub tracked: bool,

    #[schema(flag = "stream-restart")]
    #[schema(strings(
        help = "Enabling this passes skeletal hand data (finger tracking) to SteamVR."
    ))]
    pub hand_skeleton: Switch<HandSkeletonConfig>,

    #[schema(flag = "real-time")]
    #[schema(strings(
        help = "Enabling this allows using hand gestures to emulate controller inputs."
    ))]
    pub hand_tracking_interaction: Switch<HandTrackingInteractionConfig>,

    #[schema(strings(
        display_name = "Prediction",
        help = r"Higher values make the controllers track smoother.
Technically, this is the time (counted in frames) between pose submitted to SteamVR and the corresponding virtual vsync happens.
Currently this cannot be reliably estimated automatically. The correct value should be 2 but 3 is default for smoother tracking at the cost of slight lag."
    ))]
    #[schema(gui(slider(min = 1.0, max = 10.0, logarithmic)), suffix = "frames")]
    pub steamvr_pipeline_frames: f32,

    #[schema(flag = "real-time")]
    pub haptics: Switch<HapticsConfig>,

    #[schema(flag = "steamvr-restart")]
    pub emulation_mode: ControllersEmulationMode,

    #[schema(flag = "steamvr-restart")]
    #[schema(strings(display_name = "Extra OpenVR properties"))]
    pub extra_openvr_props: Vec<OpenvrProperty>,

    #[schema(flag = "real-time")]
    #[schema(strings(
        display_name = "Controller prediction scale",
        help = "Multiplier on controller prediction relative to head motion-to-photon latency. Lowering to 0.5-0.8 reduces swing overshoot in fast rhythm games like Beat Saber."
    ))]
    #[schema(gui(slider(min = 0.0, max = 1.2, step = 0.05)))]
    pub prediction_scale: f32,

    #[schema(flag = "real-time")]
    #[schema(strings(
        display_name = "Max controller prediction",
        help = "Upper bound on controller prediction horizon. Capping at 25-35 ms prevents saber wobble during latency spikes."
    ))]
    #[schema(gui(slider(min = 0, max = 100, step = 5)), suffix = "ms")]
    pub max_prediction_ms: u64,

    #[schema(flag = "real-time")]
    #[schema(strings(
        display_name = "Swing reversal damping",
        help = "Damps controller extrapolation when decelerating or reversing direction during fast wrist snaps (cuts Beat Saber overshoot without adding lag on steady swings)."
    ))]
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.05)))]
    pub swing_reversal_damping: f32,

    #[schema(flag = "real-time")]
    // note: logarithmic scale seems to be glitchy for this control
    #[schema(gui(slider(min = 0.0, max = 1.0, step = 0.01)), suffix = "m/s")]
    pub linear_velocity_cutoff: f32,

    #[schema(flag = "real-time")]
    // note: logarithmic scale seems to be glitchy for this control
    #[schema(gui(slider(min = 0.0, max = 100.0, step = 1.0)), suffix = "°/s")]
    pub angular_velocity_cutoff: f32,

    #[schema(flag = "real-time")]
    #[schema(strings(help = "Right controller offset is mirrored horizontally"))]
    // note: logarithmic scale seems to be glitchy for this control
    #[schema(gui(slider(min = -0.5, max = 0.5, step = 0.001)), suffix = "m")]
    pub left_controller_position_offset: [f32; 3],

    #[schema(flag = "real-time")]
    #[schema(strings(help = "Right controller offset is mirrored horizontally"))]
    #[schema(gui(slider(min = -180.0, max = 180.0, step = 1.0)), suffix = "°")]
    pub left_controller_rotation_offset: [f32; 3],

    #[schema(flag = "real-time")]
    #[schema(strings(help = "Right controller offset is mirrored horizontally"))]
    // note: logarithmic scale seems to be glitchy for this control
    #[schema(gui(slider(min = -0.5, max = 0.5, step = 0.001)), suffix = "m")]
    pub left_hand_tracking_position_offset: [f32; 3],

    #[schema(flag = "real-time")]
    #[schema(strings(help = "Right controller offset is mirrored horizontally"))]
    #[schema(gui(slider(min = -180.0, max = 180.0, step = 1.0)), suffix = "°")]
    pub left_hand_tracking_rotation_offset: [f32; 3],

    #[schema(strings(help = "List of OpenXR-syle paths"))]
    pub button_mappings: Option<Vec<(String, Vec<ButtonBindingTarget>)>>,

    pub button_mapping_config: AutomaticButtonMappingConfig,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub enum RecenteringMode {
    Stage,
    LocalFloor,
    Local {
        #[schema(gui(slider(min = 0.0, max = 3.0)), suffix = "m")]
        view_height: f32,
    },
    Tilted {
        #[schema(gui(slider(min = 0.0, max = 3.0)), suffix = "m")]
        view_height: f32,
    },
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy)]
pub struct MultimodalTracking {
    pub enabled: bool,

    #[schema(flag = "stream-restart")]
    #[schema(strings(
        display_name = "Map non-held controllers to SteamVR trackers",
        help = "Non-held controllers are mapped to left and right feet.
This will be configurable in the future."
    ))]
    pub detached_controllers_steamvr_sink: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct HeadsetConfig {
    #[schema(strings(
        help = r"Stage: the playspace origin is determined by the room-scale guardian setup.
Local floor: the origin is on the floor and resets when long pressing the recentering button.
Local: the origin resets when long pressing the recentering button, and is calculated as an offset from the current head position.
Tilted: the world gets tilted when long pressing the recentering button. This is useful for using VR while laying down."
    ))]
    #[schema(flag = "real-time")]
    pub recentering_mode: RecenteringMode,

    #[schema(flag = "steamvr-restart")]
    pub controllers: Switch<ControllersConfig>,

    #[schema(flag = "steamvr-restart")]
    pub emulation_mode: HeadsetEmulationMode,

    #[schema(strings(
        help = r#"Power Savings might increase latency or reduce framerate consistency but decreases temperatures and improves battery life.
Sustained Low provides consistent framerates but might increase latency if necessary.
Sustained High provides consistent framerates but increases temperature.
This is mainly for Quest headsets, mileage may vary on other devices."#
    ))]
    pub performance_level: PerformanceLevelConfig,

    #[schema(flag = "steamvr-restart")]
    #[schema(strings(display_name = "Extra OpenVR properties"))]
    pub extra_openvr_props: Vec<OpenvrProperty>,

    #[schema(flag = "steamvr-restart")]
    pub tracking_ref_only: bool,

    #[schema(flag = "steamvr-restart")]
    pub enable_vive_tracker_proxy: bool,

    #[schema(strings(
        help = "Eye gaze for foveated encoding and SteamVR games. Separate from face tracking, so either works without the other."
    ))]
    pub eye_tracking: EyeTrackingConfig,

    pub face_tracking: Switch<FaceTrackingConfig>,

    #[schema(strings(
        display_name = "Social presence",
        help = "Forward eye and face tracking to another application. Eye gaze and eyelids go out with face tracking off; face expressions need face tracking."
    ))]
    pub social_presence: Switch<SocialPresenceSinkConfig>,

    #[schema(flag = "stream-restart")]
    #[schema(strings(
        help = r"Track hand skeleton while holding controllers. This will reduce hand tracking frequency to 30Hz.
Because of runtime limitations, this option is ignored when body tracking is active."
    ))]
    pub multimodal_tracking: Switch<MultimodalTracking>,

    #[schema(flag = "stream-restart")]
    #[schema(strings(
        help = "Pico Motion Trackers paired in the headset are picked up automatically while this is on. They appear in SteamVR the first time they are tracked, without restarting SteamVR."
    ))]
    pub body_tracking: Switch<BodyTrackingConfig>,

    #[schema(flag = "stream-restart")]
    #[schema(strings(display_name = "VMC"))]
    pub vmc: Switch<VMCConfig>,

    #[schema(strings(
        help = "Maximum prediction for head and controllers. Used to avoid too much jitter during loading."
    ))]
    #[schema(gui(slider(min = 0, max = 200, step = 5)), suffix = "ms")]
    pub max_prediction_ms: u64,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy)]
#[schema(gui = "button_group")]
pub enum SocketProtocol {
    #[schema(strings(display_name = "UDP"))]
    Udp,
    #[schema(strings(display_name = "TCP"))]
    Tcp,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct DiscoveryConfig {
    #[cfg_attr(target_os = "linux", schema(flag = "hidden"))]
    #[schema(strings(
        help = "Allow untrusted clients to connect without confirmation. This is not recommended for security reasons."
    ))]
    pub auto_trust_clients: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, Default)]
pub enum SocketBufferSize {
    #[default]
    Default,
    Maximum,
    Custom(#[schema(suffix = "B")] u32),
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, Default)]
pub struct SocketBufferConfig {
    #[schema(strings(display_name = "Send size"))]
    pub send_size_bytes: SocketBufferSize,
    #[schema(strings(display_name = "Receive size"))]
    pub recv_size_bytes: SocketBufferSize,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct WiredClientAutoLaunchConfig {
    #[schema(strings(
        help = "Delay in seconds to wait after booting the headset before trying to launch the client."
    ))]
    pub boot_delay: u32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct ConnectionConfig {
    #[schema(strings(
        help = r#"UDP: Faster, but less stable than TCP. Try this if your network is well optimized and free of interference.
TCP: Slower than UDP, but more stable. Pick this if you experience video or audio stutters with UDP."#
    ))]
    pub stream_protocol: SocketProtocol,

    pub client_discovery: Switch<DiscoveryConfig>,

    #[schema(strings(
        help = r#"Which release type of client should BALVR look for when establishing a wired connection."#
    ))]
    pub wired_client_type: ClientFlavor,

    #[schema(strings(
        help = r#"Wether BALVR should try to automatically launch the client when establishing a wired connection."#
    ))]
    pub wired_client_autolaunch: Switch<WiredClientAutoLaunchConfig>,

    #[cfg_attr(
        windows,
        schema(strings(
            help = "If on_connect.bat exists alongside session.json, it will be run on headset connect. Env var ACTION will be set to `connect`."
        ))
    )]
    #[cfg_attr(
        not(windows),
        schema(strings(
            help = "If on_connect.sh exists alongside session.json, it will be run on headset connect. Env var ACTION will be set to `connect`."
        ))
    )]
    pub enable_on_connect_script: bool,

    #[cfg_attr(
        windows,
        schema(strings(
            help = "If on_disconnect.bat exists alongside session.json, it will be run on headset disconnect. Env var ACTION will be set to `disconnect`."
        ))
    )]
    #[cfg_attr(
        not(windows),
        schema(strings(
            help = "If on_disconnect.sh exists alongside session.json, it will be run on headset disconnect. Env var ACTION will be set to `disconnect`."
        ))
    )]
    #[schema(flag = "real-time")]
    pub enable_on_disconnect_script: bool,

    #[schema(strings(
        display_name = "Allow untrusted HTTP",
        help = "Allow cross-origin browser requests to control BALVR settings remotely."
    ))]
    pub allow_untrusted_http: bool,

    #[schema(flag = "steamvr-restart")]
    #[schema(strings(
        display_name = "Allow remote dashboard access",
        help = "Serve the dashboard on all network interfaces instead of localhost only. \
                Anyone who can reach this machine can then control BALVR, as the web server \
                has no authentication."
    ))]
    pub allow_remote_dashboard: bool,

    #[schema(strings(
        help = r#"If the client, server or the network discarded one packet, discard packets until a IDR packet is found."#
    ))]
    pub avoid_video_glitching: bool,

    #[schema(gui(slider(min = 1024, max = 65507, logarithmic)), suffix = "B")]
    pub packet_size: i32,

    pub stream_port: u16,
    pub web_server_port: u16,

    #[schema(strings(display_name = "Local OSC port"))]
    pub osc_local_port: u16,

    pub server_buffer_config: SocketBufferConfig,
    pub client_buffer_config: SocketBufferConfig,

    #[schema(strings(
        help = r#"The server discards video packets if it can't push them to the network.
This could happen on TCP. A IDR frame is requested in this case."#
    ))]
    pub max_queued_server_video_frames: usize,

    #[schema(suffix = " frames")]
    pub statistics_history_size: usize,

    #[schema(strings(display_name = "Minimum IDR interval"))]
    #[schema(flag = "stream-restart")]
    #[schema(gui(slider(min = 5, max = 1000, step = 5)), suffix = "ms")]
    pub minimum_idr_interval_ms: u64,

    #[schema(strings(display_name = "DSCP (packet prio hints)"))]
    pub dscp: Option<DscpTos>,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy)]
#[repr(u8)]
#[schema(gui = "button_group")]
pub enum DropProbability {
    // AF drop precedence, placed at DSCP bits 1-2. Serialized by variant name, not value.
    Low = 1,
    Medium = 2,
    High = 3,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy)]
pub enum DscpTos {
    BestEffort,

    ClassSelector(#[schema(gui(slider(min = 1, max = 7)))] u8),

    AssuredForwarding {
        #[schema(gui(slider(min = 1, max = 4)))]
        class: u8,
        drop_probability: DropProbability,
    },

    ExpeditedForwarding,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct RawEventsConfig {
    #[schema(flag = "real-time")]
    pub hide_spammy_events: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct LoggingConfig {
    #[schema(strings(help = "Notification tips teach you how to use BALVR"))]
    pub show_notification_tip: bool,

    #[schema(strings(help = "This applies only to certain error or warning messages."))]
    #[schema(flag = "stream-restart")]
    pub prefer_backtrace: bool,

    #[schema(flag = "real-time")]
    pub notification_level: LogSeverity,

    pub client_log_report_level: Switch<LogSeverity>,

    #[schema(flag = "real-time")]
    pub show_raw_events: Switch<RawEventsConfig>,

    #[schema(strings(help = "Write logs into the session_log.txt file."))]
    pub log_to_disk: bool,

    #[schema(flag = "real-time")]
    pub log_tracking: bool,

    #[schema(flag = "real-time")]
    #[schema(strings(
        display_name = "Record controller tracking trace",
        help = "Records raw 270 Hz controller poses, velocities, and motion-to-photon latency to tracking_trace.csv in the BALVR log directory for offline prediction tuning. Toggle on before a Beat Saber song and off right after."
    ))]
    pub record_tracking_trace: bool,

    #[schema(flag = "real-time")]
    pub log_button_presses: bool,

    #[schema(flag = "real-time")]
    pub log_haptics: bool,

    #[cfg_attr(not(debug_assertions), schema(flag = "hidden"))]
    #[schema(strings(help = "These settings enable extra spammy logs for debugging purposes."))]
    pub debug_groups: DebugGroupsConfig,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct SteamvrLauncher {
    #[schema(strings(
        display_name = "Open and close SteamVR automatically",
        help = "Launches SteamVR automatically when the BALVR dashboard is opened, and closes it when the dashboard is closed."
    ))]
    pub open_close_steamvr_with_dashboard: bool,

    #[cfg_attr(
        windows,
        schema(strings(help = "Directly start the VR server, bypassing Steam. \
                Will run start_server.bat if it exists alongside session.json, and try to automatically find SteamVR otherwise."))
    )]
    #[cfg_attr(
        not(windows),
        schema(strings(help = "Directly start the VR server, bypassing Steam. \
                Will run start_server.sh if it exists alongside session.json, and try to automatically find SteamVR otherwise."))
    )]
    pub direct_launch: bool,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct RollingVideoFilesConfig {
    #[schema(strings(display_name = "Duration"))]
    #[schema(suffix = "s")]
    pub duration_s: u64,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct CaptureConfig {
    #[schema(strings(display_name = "Start video recording at client connection"))]
    pub startup_video_recording: bool,

    pub rolling_video_files: Switch<RollingVideoFilesConfig>,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct NewVersionPopupConfig {
    pub hide_while_version: String,
}

#[repr(u8)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[schema(gui = "button_group")]
pub enum GameWindowMode {
    Off = 0,
    #[schema(strings(display_name = "Shrink (320×180)"))]
    Shrink = 1,
    Minimize = 2,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct ExtraConfig {
    #[schema(strings(display_name = "SteamVR Launcher"))]
    pub steamvr_launcher: SteamvrLauncher,
    pub capture: CaptureConfig,
    pub logging: LoggingConfig,

    #[schema(strings(
        display_name = "VR game window",
        help = "Optionally shrinks or minimizes the active VR game's desktop mirror window to save VRAM and DWM/GPU overhead. Shrink keeps the window focusable for keyboard, mouse, and HOTAS input; Minimize saves the most but may pause or mute some games. Restores the original window when set back to Off."
    ))]
    #[schema(flag = "real-time")]
    pub game_window_mode: GameWindowMode,

    #[schema(
        strings(help = "Linear and angular velocity multiplier for debug purposes.
It does not update in real time.")
    )]
    pub velocities_multiplier: f32,

    pub open_setup_wizard: bool,
    pub new_version_popup: Switch<NewVersionPopupConfig>,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct Settings {
    pub video: VideoConfig,
    pub audio: AudioConfig,
    pub headset: HeadsetConfig,
    pub connection: ConnectionConfig,
    pub extra: ExtraConfig,
}

/// Settings every streamer shares: transport and logging.
#[derive(Serialize, Deserialize, Clone)]
pub struct AppSettings {
    pub connection: ConnectionConfig,
    pub extra: ExtraConfig,
}

impl Settings {
    pub fn app(&self) -> AppSettings {
        AppSettings {
            connection: self.connection.clone(),
            extra: self.extra.clone(),
        }
    }

    /// The settings a stream over `link` uses. Over Wi-Fi, `video.wireless` replaces the video
    /// fields of the same name.
    pub fn for_link(mut self, link: StreamLink) -> Self {
        if link == StreamLink::Wifi {
            let wireless = self.video.wireless.clone();
            self.video.preferred_fps = wireless.preferred_fps;
            self.video.bitrate = wireless.bitrate;
            self.video.preferred_codec = wireless.preferred_codec;
            self.video.foveated_encoding = wireless.foveated_encoding;
            self.video.encoder_config = wireless.encoder_config;
            self.video.foveal_chroma_inset = wireless.foveal_chroma_inset;
            if let Switch::Enabled(audio) = &mut self.audio.game_audio {
                audio.buffering = audio.wireless.buffering.clone();
            }
        }
        self
    }
}

/// How the sources the headset shows become encoded pictures.
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[schema(gui = "button_group")]
pub enum DesktopStreamLayout {
    /// Every shown source shares one picture of this size, each at its own aspect.
    #[schema(strings(display_name = "Shared"))]
    Shared {
        #[schema(gui(slider(min = 640, max = 4096, step = 16)), suffix = "px")]
        width: u32,
        #[schema(gui(slider(min = 360, max = 4096, step = 16)), suffix = "px")]
        height: u32,
    },
    /// Each shown source gets its own picture. `long_side` is its longer edge in pixels.
    #[schema(strings(display_name = "Per source"))]
    PerSource {
        #[schema(strings(display_name = "Long side"))]
        #[schema(gui(slider(min = 640, max = 4096, step = 16)), suffix = "px")]
        long_side: u32,
    },
}

/// How the desktop bitrate leans toward the panel being looked at.
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub struct DesktopFocusBitrateConfig {
    #[schema(strings(
        help = "Each source looked at less recently gets this much of the bitrate per pixel of the one before it. At 0.5 the source being looked at gets about half the bitrate, the one before it a quarter, and so on. 1 splits the bitrate by picture size alone."
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0.05, max = 1.0, step = 0.05)))]
    pub falloff: f32,

    #[schema(strings(
        display_name = "Look time",
        help = "How long the eyes, or the head without eye tracking, stay on a panel before it gets the most bitrate. A click or scroll on a panel moves it first right away. Shorter follows glances; longer keeps a glance from taking the bitrate."
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0, max = 2000, step = 50)), suffix = "ms")]
    pub look_time_ms: u64,

    #[schema(strings(
        display_name = "Minimum per picture",
        help = "Every picture keeps at least this much, however long ago it was looked at."
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 0, max = 100)), suffix = "Mbps")]
    pub min_bitrate_mbps: u64,

    #[schema(strings(
        display_name = "Lend unused bitrate",
        help = "A picture that is not the one looked at and uses well under its share, because little on it moves, keeps twice what it uses. The rest goes to the source being looked at and to pictures using their whole share. It gets its share back once it uses most of what it keeps."
    ))]
    #[schema(flag = "real-time")]
    pub lend_unused: bool,

    #[schema(strings(
        display_name = "Background frame rate",
        help = "Most frames per second for every source but the one looked at most recently, which runs at the headset's rate. The encoder works through every picture in turn, so this leaves more of it for the source you are looking at. Any source is encoded only when it changed."
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 5.0, max = 120.0, step = 5.0)), suffix = " fps")]
    pub background_fps: f32,

    #[schema(strings(
        display_name = "Pause out of view",
        help = "A source with no panel in the headset's view is not encoded and takes no bitrate. It is encoded again as one of its panels comes within 20° of the view's edge, so it is up to date when it comes into sight."
    ))]
    #[schema(flag = "real-time")]
    pub pause_out_of_view: bool,

    #[schema(strings(
        display_name = "Gaze falloff",
        help = "A source whose nearest panel is this far from where the eyes look gets half the bitrate per pixel, on top of the look order. Twice as far gets a third, and so on. The head direction stands in without eye tracking."
    ))]
    #[schema(flag = "real-time")]
    #[schema(gui(slider(min = 5.0, max = 90.0, step = 5.0)), suffix = "°")]
    pub gaze_halving_deg: f32,
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[schema(collapsible)]
pub struct DesktopFoveationConfig {
    #[schema(strings(
        display_name = "Center region size",
        help = "Largest width and height of the full-resolution region, as fractions of each picture, in X/Y order. It moves to where the eyes rest. With eye tracking it is also no larger than about 24° of the panel, so it shrinks on a large panel."
    ))]
    #[schema(gui(slider(min = 0.1, max = 0.9, step = 0.05)))]
    pub center_size: [f32; 2],

    #[schema(strings(
        help = "How many times fewer pixels the picture keeps outside the center region, across and down, in X/Y order"
    ))]
    #[schema(gui(slider(min = 1.0, max = 6.0, step = 0.5)))]
    pub edge_ratio: [f32; 2],
}

/// Picture, codec, and decoder choices for the desktop streams.
#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct DesktopPictureConfig {
    #[schema(strings(
        help = "One shown source fills this picture. Each further source gets its own picture at this long side, so a third window is not squeezed into a slice. Per source always gives each source its own picture at the long side. Changing this reconnects the headset."
    ))]
    #[schema(flag = "stream-restart")]
    pub layout: DesktopStreamLayout,

    #[schema(strings(
        help = "HEVC may provide better visual fidelity at the cost of increased encoder latency."
    ))]
    #[schema(flag = "stream-restart")]
    pub codec: CodecType,

    #[schema(strings(display_name = "Preferred FPS"))]
    #[schema(gui(slider(min = 60.0, max = 240.0)), suffix = "Hz")]
    pub preferred_fps: f32,

    pub bitrate: BitrateConfig,

    #[schema(strings(
        display_name = "Focus bitrate",
        help = "With more than one picture, the source being looked at gets the most bitrate and the full frame rate, and sources looked at less recently get less. Off splits the bitrate by picture size and runs every source at the headset's rate."
    ))]
    pub focus_bitrate: Switch<DesktopFocusBitrateConfig>,

    #[schema(strings(
        display_name = "Foveated encoding",
        help = "Needs eye tracking. Each picture keeps full resolution in a region around where the eyes rest on it and fewer pixels farther out, and the headset restores its size, so far fewer pixels are encoded, sent and decoded. The region moves only when the eyes near its edge; each move encodes the whole picture again. Without eye tracking the region stays in the middle. Changing this reconnects the headset."
    ))]
    #[schema(flag = "stream-restart")]
    pub foveation: Switch<DesktopFoveationConfig>,

    #[schema(flag = "stream-restart")]
    pub encoder_config: EncoderConfig,

    #[schema(strings(
        help = "Brightness, contrast, saturation, gamma, sharpening, and the channel gains apply on the next frame. Turning color correction on or off rebuilds the composition pass."
    ))]
    #[schema(flag = "stream-restart")]
    pub color_correction: Switch<ColorCorrectionConfig>,

    #[schema(strings(
        help = "The headset filters each panel through mipmaps and, where the runtime supports it, layer super-sampling, so text does not shimmer when a panel is smaller than its picture. Costs a little headset GPU time. Changing this reconnects the headset."
    ))]
    #[schema(flag = "stream-restart")]
    pub antialiasing: bool,

    #[schema(strings(
        display_name = "Frame blending",
        help = "A panel whose picture arrives much slower than the headset's rate, such as one not looked at, held to the background frame rate, fades from its previous picture to each new one over the time between them, so its motion reads smoother in the corner of the eye. It shows each picture about one of its frames late, and keeps a second copy of the picture. Changing this reconnects the headset."
    ))]
    #[schema(flag = "stream-restart")]
    pub frame_blending: bool,

    #[cfg_attr(not(target_os = "windows"), schema(flag = "hidden"))]
    #[schema(strings(
        display_name = "Graphics adapter",
        help = "GPU that encodes the streams. On a PC with both an AMD and an NVIDIA card, pick the card the monitor is plugged into."
    ))]
    #[schema(flag = "stream-restart")]
    pub adapter_index: u32,

    #[schema(
        strings(
            display_name = "Maximum buffering",
            help = "Increasing this value will help reduce stutter but it will increase latency. At 0 the newest decoded picture is always shown."
        ),
        gui(slider(min = 0.0, max = 10.0, step = 0.1, logarithmic)),
        suffix = " frames"
    )]
    pub max_buffering_frames: f32,

    #[schema(gui(slider(min = 0.50, max = 0.99, step = 0.01)))]
    pub buffering_history_weight: f32,

    #[schema(strings(
        help = "Attempts to use a software decoder on the device. Slow, but may work around broken codecs."
    ))]
    pub force_software_decoder: bool,

    pub mediacodec_extra_options: Vec<(String, MediacodecProperty)>,

    /// Wi-Fi values of the bandwidth settings above. The dashboard shows them in place of those
    /// settings when its USB / Wi-Fi selector is on Wi-Fi, so the section itself is hidden.
    #[schema(flag = "hidden")]
    #[schema(strings(
        display_name = "Wi-Fi",
        help = "Used instead of the settings of the same name while the headset streams over Wi-Fi, including the Wi-Fi fallback after the cable is unplugged."
    ))]
    pub wireless: DesktopPictureLinkConfig,
}

/// The Wi-Fi values of the desktop settings that set how much the streams send. Over Wi-Fi each
/// field replaces the `DesktopPictureConfig` field of the same name.
#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
#[schema(collapsible)]
pub struct DesktopPictureLinkConfig {
    #[schema(strings(
        help = "HEVC may provide better visual fidelity at the cost of increased encoder latency."
    ))]
    #[schema(flag = "stream-restart")]
    pub codec: CodecType,

    #[schema(strings(display_name = "Preferred FPS"))]
    #[schema(gui(slider(min = 60.0, max = 240.0)), suffix = "Hz")]
    pub preferred_fps: f32,

    pub bitrate: BitrateConfig,

    #[schema(strings(display_name = "Focus bitrate"))]
    pub focus_bitrate: Switch<DesktopFocusBitrateConfig>,

    #[schema(strings(display_name = "Foveated encoding"))]
    #[schema(flag = "stream-restart")]
    pub foveation: Switch<DesktopFoveationConfig>,

    #[schema(flag = "stream-restart")]
    pub encoder_config: EncoderConfig,
}

/// Settings for a desktop session. VR uses `Settings`; neither reads the other.
#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub struct DesktopSettings {
    #[schema(strings(display_name = "Picture"))]
    pub picture: DesktopPictureConfig,

    pub audio: AudioConfig,
}

impl DesktopSettings {
    /// The settings a desktop stream over `link` uses. Over Wi-Fi, `picture.wireless` replaces
    /// the picture fields of the same name.
    pub fn for_link(mut self, link: StreamLink) -> Self {
        if link == StreamLink::Wifi {
            let wireless = self.picture.wireless.clone();
            self.picture.codec = wireless.codec;
            self.picture.preferred_fps = wireless.preferred_fps;
            self.picture.bitrate = wireless.bitrate;
            self.picture.focus_bitrate = wireless.focus_bitrate;
            self.picture.foveation = wireless.foveation;
            self.picture.encoder_config = wireless.encoder_config;
            if let Switch::Enabled(audio) = &mut self.audio.game_audio {
                audio.buffering = audio.wireless.buffering.clone();
            }
        }
        self
    }
}

pub fn session_settings_default() -> SettingsDefault {
    let view_resolution = FrameSizeDefault {
        variant: FrameSizeDefaultVariant::Absolute,
        Scale: 1.0,
        Absolute: FrameSizeAbsoluteDefault {
            // The Pico 4's maximum view (OpenXR max_image_rect). Games render this size, so the
            // stream copies their pixels 1:1 instead of resampling them.
            width: 2560,
            height: OptionalDefault {
                set: false,
                content: 1072,
            },
        },
    };
    let default_custom_openvr_props = VectorDefault {
        gui_collapsed: true,
        element: OpenvrPropertyDefault {
            key: OpenvrPropKeyDefault {
                variant: OpenvrPropKeyDefaultVariant::TrackingSystemNameString,
            },
            value: "".into(),
        },
        content: vec![],
    };
    let socket_buffer = SocketBufferSizeDefault {
        Custom: 100000,
        variant: SocketBufferSizeDefaultVariant::Maximum,
    };
    let socket_buffer_config = SocketBufferConfigDefault {
        send_size_bytes: socket_buffer.clone(),
        recv_size_bytes: socket_buffer,
    };

    SettingsDefault {
        video: VideoConfigDefault {
            passthrough: SwitchDefault {
                enabled: false,
                content: PassthroughModeDefault {
                    variant: PassthroughModeDefaultVariant::Blend,
                    Blend: PassthroughModeBlendDefault {
                        premultiplied_alpha: true,
                        threshold: 0.5,
                    },
                    RgbChromaKey: RgbChromaKeyConfigDefault {
                        red: 0,
                        green: 255,
                        blue: 0,
                        distance_threshold: 85,
                        feathering: 0.05,
                    },
                    HsvChromaKey: HsvChromaKeyConfigDefault {
                        hue_start_max_deg: 70.0,
                        hue_start_min_deg: 80.0,
                        hue_end_min_deg: 160.0,
                        hue_end_max_deg: 170.0,
                        saturation_start_max: 0.2,
                        saturation_start_min: 0.3,
                        saturation_end_min: 1.0,
                        saturation_end_max: 1.1,
                        value_start_max: 0.0,
                        value_start_min: 0.1,
                        value_end_min: 1.0,
                        value_end_max: 1.1,
                    },
                },
            },
            clientside_post_processing: SwitchDefault {
                enabled: false,
                content: ClientsidePostProcessingConfigDefault {
                    super_sampling: ClientsidePostProcessingSuperSamplingModeDefault {
                        variant: ClientsidePostProcessingSuperSamplingModeDefaultVariant::Quality,
                    },
                    sharpening: ClientsidePostProcessingSharpeningModeDefault {
                        variant: ClientsidePostProcessingSharpeningModeDefaultVariant::Quality,
                    },
                },
            },
            pico_color_boost: SwitchDefault {
                enabled: true,
                content: PicoColorBoostConfigDefault {
                    saturation_boost: 1.35,
                },
            },
            client_tone_mapping: SwitchDefault {
                enabled: true,
                content: ClientToneMappingConfigDefault {
                    toe_strength: 0.0,
                    shoulder_strength: 0.0,
                    dither: true,
                    eigengrau_strength: 0.0,
                    eigengrau_ceiling: 0.15,
                    eigengrau_chroma: 0.15,
                    eigengrau_grain_size: 1.0,
                },
            },
            transport_toe: SwitchDefault {
                enabled: false,
                content: TransportToeConfigDefault {
                    strength: 0.75,
                    adaptive: true,
                },
            },
            upscaling: SwitchDefault {
                enabled: false,
                content: UpscalingConfigDefault {
                    edge_direction: true,
                    edge_threshold: 4.0,
                    edge_sharpness: 2.0,
                    upscale_factor: 1.5,
                },
            },
            chroma_420_preview: false,
            foveal_chroma_inset: SwitchDefault {
                enabled: true,
                content: foveal_chroma_inset_default(),
            },
            adapter_index: 0,
            transcoding_view_resolution: view_resolution.clone(),
            emulated_headset_view_resolution: view_resolution,
            preferred_fps: 90.,
            max_buffering_frames: 0.0,
            buffering_history_weight: 0.90,
            enforce_server_frame_pacing: true,
            linux_amdgpu_high_dpm: true,
            bitrate: bitrate_config_default(),
            preferred_codec: CodecTypeDefault {
                variant: CodecTypeDefaultVariant::Hevc,
            },
            encoder_config: encoder_config_default(),
            mediacodec_extra_options: mediacodec_extra_options_default(),
            foveated_encoding: foveated_encoding_default(),
            wireless: wireless_video_default(),
            clientside_foveation: SwitchDefault {
                enabled: true,
                content: ClientsideFoveationConfigDefault {
                    mode: ClientsideFoveationModeDefault {
                        Static: ClientsideFoveationModeStaticDefault {
                            level: ClientsideFoveationLevelDefault {
                                variant: ClientsideFoveationLevelDefaultVariant::High,
                            },
                        },
                        Dynamic: ClientsideFoveationModeDynamicDefault {
                            max_level: ClientsideFoveationLevelDefault {
                                variant: ClientsideFoveationLevelDefaultVariant::High,
                            },
                        },
                        variant: ClientsideFoveationModeDefaultVariant::Dynamic,
                    },
                    vertical_offset_deg: 0.0,
                },
            },
            force_software_decoder: false,
            color_correction: color_correction_default(),
            grain_filter: SwitchDefault {
                enabled: true,
                content: GrainFilterConfigDefault {
                    gui_collapsed: true,
                    threshold: 1.5,
                },
            },
        },
        audio: audio_config_default(),
        headset: HeadsetConfigDefault {
            emulation_mode: HeadsetEmulationModeDefault {
                Custom: HeadsetEmulationModeCustomDefault {
                    serial_number: "Unknown".into(),
                },
                variant: HeadsetEmulationModeDefaultVariant::Pico4,
            },
            performance_level: PerformanceLevelConfigDefault {
                cpu: SwitchDefault {
                    enabled: true,
                    content: PerformanceLevelDefault {
                        variant: PerformanceLevelDefaultVariant::SustainedHigh,
                    },
                },
                gpu: SwitchDefault {
                    enabled: true,
                    content: PerformanceLevelDefault {
                        variant: PerformanceLevelDefaultVariant::SustainedHigh,
                    },
                },
            },
            extra_openvr_props: default_custom_openvr_props.clone(),
            tracking_ref_only: false,
            enable_vive_tracker_proxy: false,
            eye_tracking: EyeTrackingConfigDefault {
                gui_collapsed: false,
                foveated_encoding: true,
                game_eye_gaze: true,
                linux_dfr_vrs: false,
                linux_gaze_aa: 0.75,
                gaze_pitch_offset_deg: 0.0,
                gaze_yaw_offset_deg: 0.0,
                osc_override: SwitchDefault {
                    enabled: false,
                    content: OscPortDefault { port: 9945 },
                },
            },
            face_tracking: SwitchDefault {
                enabled: true,
                content: FaceTrackingConfigDefault {
                    gui_collapsed: false,
                    sources: FaceTrackingSourcesConfigDefault {
                        variant: FaceTrackingSourcesConfigDefaultVariant::PreferFullFaceTracking,
                    },
                },
            },
            social_presence: SwitchDefault {
                enabled: true,
                content: SocialPresenceSinkConfigDefault {
                    VrchatOsc: SocialPresenceSinkConfigVrchatOscDefault { port: 9000 },
                    variant: SocialPresenceSinkConfigDefaultVariant::VrchatOsc,
                },
            },
            multimodal_tracking: SwitchDefault {
                enabled: false,
                content: MultimodalTrackingDefault {
                    enabled: true,
                    detached_controllers_steamvr_sink: false,
                },
            },
            body_tracking: SwitchDefault {
                enabled: true,
                content: BodyTrackingConfigDefault {
                    gui_collapsed: true,
                    sources: BodyTrackingSourcesConfigDefault {
                        meta: BodyTrackingMetaConfigDefault {
                            prefer_full_body: true,
                            prefer_high_fidelity: true,
                        },
                        bd: BodyTrackingBDConfigDefault {
                            BodyTracking: BodyTrackingBDConfigBodyTrackingDefault {
                                high_accuracy: true,
                                prompt_calibration_on_start: true,
                            },
                            variant: BodyTrackingBDConfigDefaultVariant::BodyTracking,
                        },
                    },
                    sink: BodyTrackingSinkConfigDefault {
                        VrchatBodyOsc: BodyTrackingSinkConfigVrchatBodyOscDefault { port: 9000 },
                        variant: BodyTrackingSinkConfigDefaultVariant::FakeViveTracker,
                    },
                    tracked: true,
                },
            },
            vmc: SwitchDefault {
                enabled: false,
                content: VMCConfigDefault {
                    gui_collapsed: true,
                    host: "127.0.0.1".into(),
                    port: 39539,
                    publish: true,
                    orientation_correction: true,
                },
            },
            controllers: SwitchDefault {
                enabled: true,
                content: ControllersConfigDefault {
                    gui_collapsed: false,
                    tracked: true,
                    hand_skeleton: SwitchDefault {
                        enabled: true,
                        content: HandSkeletonConfigDefault {
                            steamvr_input_2_0: true,
                            predict: true,
                        },
                    },
                    emulation_mode: ControllersEmulationModeDefault {
                        Custom: ControllersEmulationModeCustomDefault {
                            serial_number: "BALVR Controller".into(),
                            button_set: VectorDefault {
                                gui_collapsed: false,
                                element: "/user/hand/left/input/a/click".into(),
                                content: vec![],
                            },
                        },
                        variant: ControllersEmulationModeDefaultVariant::Pico4,
                    },
                    extra_openvr_props: default_custom_openvr_props,
                    button_mappings: OptionalDefault {
                        set: false,
                        content: DictionaryDefault {
                            gui_collapsed: false,
                            key: "/user/hand/left/input/a/click".into(),
                            value: VectorDefault {
                                gui_collapsed: false,
                                element: ButtonBindingTargetDefault {
                                    destination: "/user/hand/left/input/a/click".into(),
                                    mapping_type: ButtonMappingTypeDefault {
                                        HysteresisThreshold: HysteresisThresholdDefault {
                                            value: 0.5,
                                            deviation: 0.05,
                                        },
                                        BinaryToScalar: BinaryToScalarStatesDefault {
                                            off: 0.0,
                                            on: 1.0,
                                        },
                                        Remap: RangeDefault { min: 0.0, max: 1.0 },
                                        variant: ButtonMappingTypeDefaultVariant::Passthrough,
                                    },
                                    binary_conditions: VectorDefault {
                                        gui_collapsed: true,
                                        element: "/user/hand/left/input/trigger/touch".into(),
                                        content: vec![],
                                    },
                                },
                                content: vec![],
                            },
                            content: vec![],
                        },
                    },
                    button_mapping_config: AutomaticButtonMappingConfigDefault {
                        gui_collapsed: true,
                        click_threshold: HysteresisThresholdDefault {
                            value: 0.5,
                            deviation: 0.05,
                        },
                        touch_threshold: HysteresisThresholdDefault {
                            value: 0.1,
                            deviation: 0.05,
                        },
                        force_threshold: 0.8,
                    },
                    hand_tracking_interaction: SwitchDefault {
                        enabled: false,
                        content: HandTrackingInteractionConfigDefault {
                            only_touch: false,
                            pinch_touch_distance: 0.0,
                            pinch_trigger_distance: 0.25,
                            curl_touch_distance: 2.0,
                            curl_trigger_distance: 2.5,
                            joystick_deadzone: 40.0,
                            joystick_offset_horizontal: 0.0,
                            joystick_offset_vertical: 0.0,
                            joystick_range: 1.0,
                            repeat_delay: 100,
                            activation_delay: 50,
                            deactivation_delay: 100,
                        },
                    },
                    steamvr_pipeline_frames: 2.1,
                    prediction_scale: 1.0,
                    max_prediction_ms: 65,
                    swing_reversal_damping: 0.9,
                    linear_velocity_cutoff: 0.0,
                    angular_velocity_cutoff: 0.0,
                    left_controller_position_offset: ArrayDefault {
                        gui_collapsed: true,
                        content: [0.0, 0.0, -0.11],
                    },
                    left_controller_rotation_offset: ArrayDefault {
                        gui_collapsed: true,
                        content: [0.0; 3],
                    },
                    left_hand_tracking_position_offset: ArrayDefault {
                        gui_collapsed: true,
                        content: [0.04, -0.02, -0.13],
                    },
                    left_hand_tracking_rotation_offset: ArrayDefault {
                        gui_collapsed: true,
                        content: [0.0, -45.0, -90.0],
                    },
                    haptics: SwitchDefault {
                        enabled: true,
                        content: HapticsConfigDefault {
                            gui_collapsed: true,
                            intensity_multiplier: 1.0,
                            amplitude_curve: 1.0,
                            min_duration_s: 0.01,
                        },
                    },
                },
            },
            recentering_mode: RecenteringModeDefault {
                Local: RecenteringModeLocalDefault { view_height: 1.5 },
                Tilted: RecenteringModeTiltedDefault { view_height: 1.5 },
                variant: RecenteringModeDefaultVariant::LocalFloor,
            },
            max_prediction_ms: 100,
        },
        connection: ConnectionConfigDefault {
            stream_protocol: SocketProtocolDefault {
                variant: SocketProtocolDefaultVariant::Udp,
            },
            client_discovery: SwitchDefault {
                enabled: true,
                content: DiscoveryConfigDefault {
                    auto_trust_clients: cfg!(debug_assertions),
                },
            },
            wired_client_type: ClientFlavorDefault {
                Custom: "balvr.client".to_owned(),
                variant: if balvr_common::is_stable() {
                    ClientFlavorDefaultVariant::Store
                } else {
                    ClientFlavorDefaultVariant::Github
                },
            },
            wired_client_autolaunch: SwitchDefault {
                enabled: true,
                content: WiredClientAutoLaunchConfigDefault { boot_delay: 0 },
            },
            web_server_port: 8082,
            stream_port: 9944,
            osc_local_port: 9942,
            dscp: OptionalDefault {
                set: false,
                content: DscpTosDefault {
                    ClassSelector: 7,
                    AssuredForwarding: DscpTosAssuredForwardingDefault {
                        class: 4,
                        drop_probability: DropProbabilityDefault {
                            variant: DropProbabilityDefaultVariant::Low,
                        },
                    },
                    variant: DscpTosDefaultVariant::ExpeditedForwarding,
                },
            },
            server_buffer_config: socket_buffer_config.clone(),
            client_buffer_config: socket_buffer_config,
            max_queued_server_video_frames: 1024,
            avoid_video_glitching: false,
            minimum_idr_interval_ms: 100,
            enable_on_connect_script: false,
            enable_on_disconnect_script: false,
            allow_untrusted_http: false,
            allow_remote_dashboard: false,
            packet_size: 1400,
            statistics_history_size: 256,
        },
        extra: ExtraConfigDefault {
            logging: LoggingConfigDefault {
                client_log_report_level: SwitchDefault {
                    enabled: true,
                    content: LogSeverityDefault {
                        variant: LogSeverityDefaultVariant::Error,
                    },
                },
                log_to_disk: cfg!(debug_assertions),
                log_button_presses: false,
                log_tracking: false,
                record_tracking_trace: false,
                log_haptics: false,
                notification_level: LogSeverityDefault {
                    variant: if cfg!(debug_assertions) {
                        LogSeverityDefaultVariant::Info
                    } else {
                        LogSeverityDefaultVariant::Warning
                    },
                },
                show_raw_events: SwitchDefault {
                    enabled: false,
                    content: RawEventsConfigDefault {
                        hide_spammy_events: false,
                    },
                },
                prefer_backtrace: false,
                show_notification_tip: true,
                debug_groups: DebugGroupsConfigDefault {
                    server_impl: false,
                    client_impl: false,
                    server_core: false,
                    client_core: false,
                    connection: false,
                    sockets: false,
                    server_gfx: false,
                    client_gfx: false,
                    encoder: false,
                    decoder: false,
                },
            },
            steamvr_launcher: SteamvrLauncherDefault {
                open_close_steamvr_with_dashboard: false,
                direct_launch: true,
            },
            capture: CaptureConfigDefault {
                startup_video_recording: false,
                rolling_video_files: SwitchDefault {
                    enabled: false,
                    content: RollingVideoFilesConfigDefault { duration_s: 5 },
                },
            },
            game_window_mode: GameWindowModeDefault {
                variant: GameWindowModeDefaultVariant::Off,
            },
            velocities_multiplier: 1.0,
            open_setup_wizard: balvr_common::is_stable() || balvr_common::is_nightly(),
            new_version_popup: SwitchDefault {
                enabled: balvr_common::is_stable(),
                content: NewVersionPopupConfigDefault {
                    hide_while_version: BALVR_VERSION.to_string(),
                },
            },
        },
    }
}

pub fn bitrate_config_default() -> BitrateConfigDefault {
    BitrateConfigDefault {
        gui_collapsed: false,
        mode: BitrateModeDefault {
            ConstantMbps: 1000,
            Adaptive: BitrateModeAdaptiveDefault {
                gui_collapsed: true,
                saturation_multiplier: 0.95,
                max_throughput_mbps: SwitchDefault {
                    enabled: false,
                    content: 100,
                },
                min_throughput_mbps: SwitchDefault {
                    enabled: false,
                    content: 5,
                },
                max_network_latency_ms: SwitchDefault {
                    enabled: false,
                    content: 8,
                },
                encoder_latency_limiter: SwitchDefault {
                    enabled: true,
                    content: EncoderLatencyLimiterDefault {
                        max_saturation_multiplier: 0.9,
                    },
                },
                decoder_latency_limiter: SwitchDefault {
                    enabled: true,
                    content: DecoderLatencyLimiterDefault {
                        gui_collapsed: false,
                        max_decoder_latency_ms: 30,
                        latency_overstep_frames: 90,
                        latency_overstep_multiplier: 0.99,
                    },
                },
            },
            variant: BitrateModeDefaultVariant::Adaptive,
        },
        adapt_to_framerate: SwitchDefault {
            enabled: false,
            content: BitrateAdaptiveFramerateConfigDefault {
                framerate_reset_threshold_multiplier: 2.0,
            },
        },
        history_size: 256,
        image_corruption_fix: false,
    }
}

fn amf_toggle() -> AmfToggleDefault {
    AmfToggleDefault {
        variant: AmfToggleDefaultVariant::Default,
    }
}

fn amf_level() -> AmfLevelDefault {
    AmfLevelDefault {
        variant: AmfLevelDefaultVariant::Default,
    }
}

pub fn encoder_config_default() -> EncoderConfigDefault {
    EncoderConfigDefault {
        gui_collapsed: false,
        rate_control_mode: RateControlModeDefault {
            variant: RateControlModeDefaultVariant::Cbr,
        },
        filler_data: false,
        h264_profile: H264ProfileDefault {
            variant: H264ProfileDefaultVariant::High,
        },
        entropy_coding: EntropyCodingDefault {
            variant: EntropyCodingDefaultVariant::Cavlc,
        },
        use_10bit: OptionalDefault {
            set: true,
            content: true,
        },
        encoding_gamma: OptionalDefault {
            set: false,
            content: 1.0,
        },
        hdr: HDRConfigDefault {
            gui_collapsed: true,
            enable: OptionalDefault {
                set: false,
                content: false,
            },
            force_hdr_srgb_correction: false,
            clamp_hdr_extended_range: false,
        },
        nvenc: NvencConfigDefault {
            gui_collapsed: true,
            quality_preset: EncoderQualityPresetNvidiaDefault {
                variant: EncoderQualityPresetNvidiaDefaultVariant::P3,
            },
            tuning_preset: NvencTuningPresetDefault {
                variant: NvencTuningPresetDefaultVariant::LowLatency,
            },
            multi_pass: NvencMultiPassDefault {
                variant: NvencMultiPassDefaultVariant::QuarterResolution,
            },
            adaptive_quantization_mode: NvencAdaptiveQuantizationModeDefault {
                variant: NvencAdaptiveQuantizationModeDefaultVariant::Spatial,
            },
            low_delay_key_frame_scale: -1,
            refresh_rate: -1,
            enable_intra_refresh: false,
            intra_refresh_period: -1,
            intra_refresh_count: -1,
            max_num_ref_frames: -1,
            gop_length: -1,
            p_frame_strategy: -1,
            rate_control_mode: -1,
            rc_buffer_size: -1,
            rc_initial_delay: -1,
            rc_max_bitrate: -1,
            rc_average_bitrate: -1,
            enable_weighted_prediction: false,
        },
        quality_preset: EncoderQualityPresetDefault {
            variant: EncoderQualityPresetDefaultVariant::Balanced,
        },
        enable_vbaq: true,
        amf: AmfConfigDefault {
            gui_collapsed: true,
            enable_pre_analysis: false,
            enable_hmqb: false,
            use_preproc: false,
            preproc_sigma: 4,
            preproc_tor: 7,
            enable_adaptive_filter: false,
            center_bitrate_priority: true,
            usage: AmfUsageDefault {
                variant: AmfUsageDefaultVariant::UltraLowLatency,
            },
            quality_preset: AmfQualityPresetDefault {
                variant: AmfQualityPresetDefaultVariant::Default,
            },
            rate_control_method: AmfRateControlMethodDefault {
                variant: AmfRateControlMethodDefaultVariant::Default,
            },
            encoder: AmfEncoderOptionsDefault {
                gui_collapsed: true,
                preencode: amf_toggle(),
                qvbr_quality_level: -1,
                vbv_buffer_hundredths: -1,
                initial_vbv_fullness: -1,
                peak_bitrate_percent: -1,
                min_qp: -1,
                max_qp: -1,
                min_qp_i: -1,
                max_qp_i: -1,
                min_qp_p: -1,
                max_qp_p: -1,
                qp_i: -1,
                qp_p: -1,
                qp_b: -1,
                max_au_size: -1,
                gop_size: -1,
                hevc_gops_per_idr: -1,
                intra_period: -1,
                max_ref_frames: -1,
                intra_refresh_size: -1,
                slices_per_frame: -1,
                header_insertion_spacing: -1,
                header_insertion_mode: AmfHeaderInsertionDefault {
                    variant: AmfHeaderInsertionDefaultVariant::Default,
                },
                b_pic_pattern: -1,
                b_pic_delta_qp: -1,
                ref_b_pic_delta_qp: -1,
                max_consecutive_b_frames: -1,
                b_reference: amf_toggle(),
                max_ltr_frames: -1,
                ltr_mode: AmfLtrModeDefault {
                    variant: AmfLtrModeDefaultVariant::Default,
                },
                profile_level: -1,
                hevc_tier: AmfHevcTierDefault {
                    variant: AmfHevcTierDefaultVariant::Default,
                },
                input_queue_size: -1,
                encoder_instance: -1,
                max_temporal_layers: -1,
                num_temporal_layers: -1,
                deblocking: amf_toggle(),
                enforce_hrd: amf_toggle(),
                skip_frame: amf_toggle(),
                low_latency_mode: amf_toggle(),
                half_pixel: amf_toggle(),
                quarter_pixel: amf_toggle(),
                adaptive_mini_gop: amf_toggle(),
                smart_access_video: amf_toggle(),
                multi_hw_instance: amf_toggle(),
            },
            pre_analysis_options: AmfPreAnalysisOptionsDefault {
                gui_collapsed: true,
                lookahead_depth: -1,
                scene_change_detection: amf_toggle(),
                scene_change_sensitivity: amf_level(),
                static_scene_detection: amf_toggle(),
                static_scene_sensitivity: amf_level(),
                frame_sad: amf_toggle(),
                activity_type: AmfActivityDefault {
                    variant: AmfActivityDefaultVariant::Default,
                },
                ltr: amf_toggle(),
                paq_mode: AmfPaqModeDefault {
                    variant: AmfPaqModeDefaultVariant::Default,
                },
                taq_mode: AmfTaqModeDefault {
                    variant: AmfTaqModeDefaultVariant::Default,
                },
                high_motion_quality_boost_mode: AmfHmqbModeDefault {
                    variant: AmfHmqbModeDefaultVariant::Default,
                },
                caq_strength: amf_level(),
                initial_qp_after_scene_change: -1,
                max_qp_before_force_skip: -1,
            },
            av1: AmfAv1OptionsDefault {
                gui_collapsed: true,
                latency_mode: AmfAv1LatencyDefault {
                    variant: AmfAv1LatencyDefaultVariant::Default,
                },
                cdef: amf_toggle(),
                aq_mode: AmfPaqModeDefault {
                    variant: AmfPaqModeDefaultVariant::Default,
                },
                screen_content_tools: amf_toggle(),
                palette_mode: amf_toggle(),
                force_integer_mv: amf_toggle(),
                error_resilient_mode: amf_toggle(),
                cdf_update: amf_toggle(),
                cdf_frame_end_update: amf_toggle(),
                alignment: AmfAv1AlignmentDefault {
                    variant: AmfAv1AlignmentDefaultVariant::Default,
                },
                intra_refresh_mode: AmfAv1IntraRefreshDefault {
                    variant: AmfAv1IntraRefreshDefaultVariant::Default,
                },
                intra_refresh_stripes: -1,
                min_q_index_intra: -1,
                max_q_index_intra: -1,
                min_q_index_inter: -1,
                max_q_index_inter: -1,
                q_index_intra: -1,
                q_index_inter: -1,
                min_q_index_inter_b: -1,
                max_q_index_inter_b: -1,
                q_index_inter_b: -1,
            },
        },
        software: SoftwareEncodingConfigDefault {
            gui_collapsed: true,
            force_software_encoding: false,
            thread_count: 0,
        },
        pyrowave_chroma: PyrowaveChromaDefault {
            variant: PyrowaveChromaDefaultVariant::Yuv444,
        },
    }
}

pub fn color_correction_default() -> SwitchDefault<ColorCorrectionConfigDefault> {
    SwitchDefault {
        enabled: true,
        content: ColorCorrectionConfigDefault {
            // Pico 4 grade from the current session. Neutral is brightness 0, contrast 0,
            // saturation 0, gamma 1. Sharpening 0 is off.
            brightness: 0.026,
            contrast: 0.06,
            saturation: 1.0,
            gamma: 1.2,
            sharpening: 0.8,
            red: 1.,
            green: 1.,
            blue: 1.,
        },
    }
}

pub fn mediacodec_extra_options_default() -> DictionaryDefault<MediacodecPropertyDefault> {
    fn int32_default(int32: i32) -> MediacodecPropertyDefault {
        MediacodecPropertyDefault {
            ty: MediacodecPropTypeDefault {
                variant: MediacodecPropTypeDefaultVariant::Int32,
            },
            value: int32.to_string(),
        }
    }
    DictionaryDefault {
        gui_collapsed: true,
        key: "".into(),
        value: int32_default(0),
        content: vec![
            ("operating-rate".into(), int32_default(i32::MAX)),
            ("priority".into(), int32_default(0)),
            // low-latency: only applicable on API level 30. Quest 1 and 2 might not be
            // cabable, since they are on level 29.
            // ("low-latency".into(), int32_default(1)), // Android smartphones crashes enabling this feature (https://github.com/PhoneVR-Developers/alvr-cardboard/issues/5)
            (
                "vendor.qti-ext-dec-low-latency.enable".into(),
                int32_default(1),
            ),
        ],
    }
}

pub fn audio_config_default() -> AudioConfigDefault {
    let default_custom_audio_device = CustomAudioDeviceConfigDefault {
        NameSubstring: "".into(),
        Index: 0,
        variant: CustomAudioDeviceConfigDefaultVariant::NameSubstring,
    };
    AudioConfigDefault {
        game_audio: SwitchDefault {
            enabled: true,
            content: GameAudioConfigDefault {
                gui_collapsed: true,
                device: OptionalDefault {
                    set: false,
                    content: default_custom_audio_device.clone(),
                },
                mute_when_streaming: true,
                buffering: AudioBufferingConfigDefault {
                    gui_collapsed: true,
                    average_buffering_ms: 20,
                    batch_ms: 5,
                },
                wireless: GameAudioLinkConfigDefault {
                    gui_collapsed: true,
                    buffering: AudioBufferingConfigDefault {
                        gui_collapsed: true,
                        average_buffering_ms: 50,
                        batch_ms: 10,
                    },
                },
            },
        },
        microphone: SwitchDefault {
            enabled: true,
            content: MicrophoneConfigDefault {
                gui_collapsed: true,
                devices: MicrophoneDevicesConfigDefault {
                    Custom: MicrophoneDevicesConfigCustomDefault {
                        source: default_custom_audio_device.clone(),
                        sink: default_custom_audio_device,
                    },
                    variant: MicrophoneDevicesConfigDefaultVariant::Automatic,
                },
                buffering: AudioBufferingConfigDefault {
                    gui_collapsed: true,
                    average_buffering_ms: 50,
                    batch_ms: 10,
                },
            },
        },
    }
}

fn foveal_chroma_inset_default() -> FovealChromaInsetConfigDefault {
    FovealChromaInsetConfigDefault {
        gui_collapsed: false,
        size: 512,
        bitrate_mbps: 400,
        follow_adaptive_bitrate: true,
        edge_fade: 0.3,
        standalone_quad_layer: true,
    }
}

fn foveated_encoding_default() -> SwitchDefault<FoveatedEncodingConfigDefault> {
    SwitchDefault {
        enabled: true,
        content: FoveatedEncodingConfigDefault {
            gui_collapsed: false,
            force_enable: false,
            center_size: ArrayDefault {
                gui_collapsed: false,
                content: [0.25, 0.25],
            },
            center_shift: ArrayDefault {
                gui_collapsed: false,
                content: [0.4, 0.1],
            },
            edge_ratio: ArrayDefault {
                gui_collapsed: false,
                content: [3., 6.],
            },
        },
    }
}

/// FFE defaults for Wi-Fi (no foveal inset, so keep a wider 1:1 center).
fn wireless_foveated_encoding_default() -> SwitchDefault<FoveatedEncodingConfigDefault> {
    SwitchDefault {
        enabled: true,
        content: FoveatedEncodingConfigDefault {
            gui_collapsed: false,
            force_enable: false,
            center_size: ArrayDefault {
                gui_collapsed: false,
                content: [0.4, 0.4],
            },
            center_shift: ArrayDefault {
                gui_collapsed: false,
                content: [0.4, 0.1],
            },
            edge_ratio: ArrayDefault {
                gui_collapsed: false,
                content: [3., 5.],
            },
        },
    }
}

/// Bitrate over Wi-Fi. `constant_mbps` is the value Constant starts at when picked: a Wi-Fi link
/// carries far less than USB.
fn wireless_bitrate_default(constant_mbps: u64) -> BitrateConfigDefault {
    BitrateConfigDefault {
        mode: BitrateModeDefault {
            ConstantMbps: constant_mbps,
            ..bitrate_config_default().mode
        },
        ..bitrate_config_default()
    }
}

/// VR over Wi-Fi: Adaptive bitrate and no foveal inset, whose second stream would take bandwidth
/// the picture needs. Everything else starts as it does over USB.
fn wireless_video_default() -> VideoLinkConfigDefault {
    VideoLinkConfigDefault {
        gui_collapsed: true,
        preferred_fps: 90.,
        bitrate: wireless_bitrate_default(200),
        preferred_codec: CodecTypeDefault {
            variant: CodecTypeDefaultVariant::Hevc,
        },
        foveated_encoding: wireless_foveated_encoding_default(),
        encoder_config: encoder_config_default(),
        foveal_chroma_inset: SwitchDefault {
            enabled: false,
            content: foveal_chroma_inset_default(),
        },
    }
}

fn desktop_focus_bitrate_default() -> SwitchDefault<DesktopFocusBitrateConfigDefault> {
    SwitchDefault {
        enabled: true,
        content: DesktopFocusBitrateConfigDefault {
            falloff: 0.4,
            look_time_ms: 300,
            min_bitrate_mbps: 10,
            lend_unused: true,
            background_fps: 30.,
            pause_out_of_view: true,
            gaze_halving_deg: 20.,
        },
    }
}

fn desktop_foveation_default() -> SwitchDefault<DesktopFoveationConfigDefault> {
    SwitchDefault {
        enabled: true,
        content: DesktopFoveationConfigDefault {
            gui_collapsed: true,
            center_size: ArrayDefault {
                gui_collapsed: false,
                content: [0.4, 0.5],
            },
            edge_ratio: ArrayDefault {
                gui_collapsed: false,
                content: [3., 3.],
            },
        },
    }
}

pub fn desktop_settings_default() -> DesktopSettingsDefault {
    DesktopSettingsDefault {
        picture: DesktopPictureConfigDefault {
            layout: DesktopStreamLayoutDefault {
                Shared: DesktopStreamLayoutSharedDefault {
                    width: 2560,
                    height: 1440,
                },
                PerSource: DesktopStreamLayoutPerSourceDefault { long_side: 2560 },
                variant: DesktopStreamLayoutDefaultVariant::Shared,
            },
            codec: CodecTypeDefault {
                variant: CodecTypeDefaultVariant::Hevc,
            },
            preferred_fps: 90.,
            // A desktop picture needs far less than a VR view, and the headset decoder's limit
            // per stream is lower still.
            bitrate: BitrateConfigDefault {
                mode: BitrateModeDefault {
                    ConstantMbps: 300,
                    ..bitrate_config_default().mode
                },
                ..bitrate_config_default()
            },
            focus_bitrate: desktop_focus_bitrate_default(),
            foveation: desktop_foveation_default(),
            encoder_config: encoder_config_default(),
            color_correction: color_correction_default(),
            antialiasing: true,
            frame_blending: true,
            adapter_index: 0,
            max_buffering_frames: 0.0,
            buffering_history_weight: 0.90,
            force_software_decoder: false,
            mediacodec_extra_options: mediacodec_extra_options_default(),
            wireless: DesktopPictureLinkConfigDefault {
                gui_collapsed: true,
                codec: CodecTypeDefault {
                    variant: CodecTypeDefaultVariant::Hevc,
                },
                preferred_fps: 90.,
                bitrate: wireless_bitrate_default(100),
                focus_bitrate: desktop_focus_bitrate_default(),
                foveation: desktop_foveation_default(),
                encoder_config: encoder_config_default(),
            },
        },
        audio: audio_config_default(),
    }
}
