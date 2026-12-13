use crate::{
    frame_pairing::{FovealInsetSlot, FovealInsetVerdict, StereoFrameGate},
    graphics::{self, ProjectionLayerAlphaConfig, ProjectionLayerBuilder},
    interaction::{self, InteractionContext, InteractionSourcesConfig},
};
use balvr_client_core::{
    ClientCoreContext, VideoFrameMetadata,
    video_decoder::{self, FrameAt, VideoDecoderConfig, VideoDecoderSource},
};
use balvr_common::{
    BalvrFoveatedEncodingParams, DETACHED_CONTROLLER_LEFT_ID, DETACHED_CONTROLLER_RIGHT_ID, Fov,
    HAND_LEFT_ID, HAND_LEFT_OPENXR_AIM_ID, HAND_LEFT_OPENXR_GRIP_ID, HAND_RIGHT_ID,
    HAND_RIGHT_OPENXR_AIM_ID, HAND_RIGHT_OPENXR_GRIP_ID, HEAD_ID, Pose, RelaxedAtomic, ViewParams,
    anyhow::{Result, anyhow},
    error,
    glam::{EulerRot, Mat4, Quat, UVec2, Vec2, Vec3},
    info,
    parking_lot::{Condvar, Mutex, RwLock},
    warn,
};
use balvr_graphics::{
    FlashlightHole, FovealInset, GraphicsContext, StreamRenderer, StreamViewParams,
};
use balvr_packets::{FOVEAL_INSET_INDEX, RealTimeConfig, TrackingData, VrStreamConfig};
use balvr_session::{
    ClientToneMappingConfig, ClientsideFoveationConfig, ClientsideFoveationLevel,
    ClientsideFoveationMode, ClientsidePostProcessingConfig, CodecType, MediacodecProperty,
    PassthroughMode, UpscalingConfig,
};
use balvr_system_info::Platform;
use openxr as xr;
use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const DECODER_MAX_TIMEOUT_MULTIPLIER: f32 = 0.8;
/// Minimum post-poll headroom reserved for staging/unpack GPU work (~4.2–5.5 ms at 2560x2560)
/// so empty/repeated refreshes when server FPS < display Hz don't burn 8.9 ms polling and push
/// `FrmCpu + FrmGpu` past one refresh interval (`VsyncDelay = 2`, +11 ms latency at 90 Hz).
const POLL_RENDER_HEADROOM: Duration = Duration::from_micros(6_000);
const POLL_MIN_FRACTION: f32 = 0.25;
/// Extra poll grace granted only when one eye of a per-eye pair is already decoded
/// (`has_unpaired_candidate()`) and we are waiting for its matching eye to finish, while still
/// keeping at least `POLL_UNPAIRED_MIN_RENDER_HEADROOM` for client staging/unpack.
const POLL_UNPAIRED_GRACE: Duration = Duration::from_micros(2_000);
const POLL_UNPAIRED_MIN_RENDER_HEADROOM: Duration = Duration::from_micros(4_000);

fn frame_poll_timeout(frame_interval: Duration) -> Duration {
    let max_timeout =
        Duration::from_secs_f32(frame_interval.as_secs_f32() * DECODER_MAX_TIMEOUT_MULTIPLIER);
    let min_timeout = Duration::from_secs_f32(frame_interval.as_secs_f32() * POLL_MIN_FRACTION);
    frame_interval
        .saturating_sub(POLL_RENDER_HEADROOM)
        .clamp(min_timeout, max_timeout)
}

fn frame_poll_unpaired_timeout(frame_interval: Duration) -> Duration {
    let base = frame_poll_timeout(frame_interval);
    let max_timeout =
        Duration::from_secs_f32(frame_interval.as_secs_f32() * DECODER_MAX_TIMEOUT_MULTIPLIER);
    let headroom_cap = frame_interval.saturating_sub(POLL_UNPAIRED_MIN_RENDER_HEADROOM);
    (base + POLL_UNPAIRED_GRACE)
        .min(headroom_cap)
        .min(max_timeout)
        .max(base)
}
/// Headroom reserved before the next VSync when late-latching in strict zero-buffer mode
/// (`max_buffering_frames <= 0.0`). Client render takes ~1.2–2.0 ms on standalone headsets;
/// reserving 7.0 ms leaves ~5.0 ms of compositor/skew margin while shifting submission ~4.1 ms
/// closer to scanout at 90 Hz so fresher frames land in the same `predicted_display_time`.
const LATE_LATCH_RENDER_HEADROOM: Duration = Duration::from_micros(7_000);
const LATE_LATCH_MAX_FRACTION: f32 = 0.40;
/// Small foveal 4:4:4 insets (<= 256 px) with async Vulkan SyncFD PyroWave decode + vertex-mesh
/// FFE keep client render well within 6.2 ms headroom (~4.9 ms late-latch at 90 Hz).
const LATE_LATCH_MAX_INSET_SIZE: u32 = 256;
const LATE_LATCH_INSET_RENDER_HEADROOM: Duration = Duration::from_micros(6_200);
const LATE_LATCH_INSET_MAX_FRACTION: f32 = 0.40;
/// Medium/large foveal 4:4:4 insets (257..=640 px) with Direct Vulkan + vertex-mesh FFE
/// + eye-tracked FDM + shared-device PyroWave + standalone per-eye OpenXR quad layers;
/// reserve 7.4 ms headroom (~3.7 ms late-latch at 90 Hz) for lower MTP with zero late frames.
const LATE_LATCH_MEDIUM_INSET_MAX_SIZE: u32 = 640;
const LATE_LATCH_MEDIUM_INSET_RENDER_HEADROOM: Duration = Duration::from_micros(7_400);
const LATE_LATCH_MEDIUM_INSET_MAX_FRACTION: f32 = 0.35;
const PER_EYE_REPORT_INTERVAL: Duration = Duration::from_secs(5);

fn late_latch_delay(frame_interval: Duration, foveal_inset_size: Option<u32>) -> Option<Duration> {
    let (headroom, max_fraction) = match foveal_inset_size {
        None => (LATE_LATCH_RENDER_HEADROOM, LATE_LATCH_MAX_FRACTION),
        Some(size) if size <= LATE_LATCH_MAX_INSET_SIZE => (
            LATE_LATCH_INSET_RENDER_HEADROOM,
            LATE_LATCH_INSET_MAX_FRACTION,
        ),
        Some(size) if size <= LATE_LATCH_MEDIUM_INSET_MAX_SIZE => (
            LATE_LATCH_MEDIUM_INSET_RENDER_HEADROOM,
            LATE_LATCH_MEDIUM_INSET_MAX_FRACTION,
        ),
        Some(_) => return None,
    };
    let headroom_budget = frame_interval.saturating_sub(headroom);
    let max_delay = Duration::from_secs_f32(frame_interval.as_secs_f32() * max_fraction);
    let delay = headroom_budget.min(max_delay);
    (!delay.is_zero()).then_some(delay)
}
/// With nothing decoded by the inset decoder for this long, pairs are presented without an
/// inset instead of waiting.
const FOVEAL_INSET_STALL_TIMEOUT: Duration = Duration::from_millis(500);

struct EyeSkewStats {
    frames: u32,
    received_sum: f32,
    received_max: f32,
    decoded_sum: f32,
    decoded_max: f32,
    bytes_sum: [usize; 2],
    bytes_max: [usize; 2],
}

/// Counts complete stereo updates, repeats, and candidates withheld from presentation.
/// Network/decode skew is measured on committed pairs, never on independently displayed eyes.
struct PerEyeReport {
    start: Instant,
    frames: u32,
    updated: u32,
    repeated: u32,
    waiting: u32,
    withheld: u32,
    last_skew_timestamp: Option<Duration>,
    skew: Option<EyeSkewStats>,
}

impl PerEyeReport {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            frames: 0,
            updated: 0,
            repeated: 0,
            waiting: 0,
            withheld: 0,
            last_skew_timestamp: None,
            skew: None,
        }
    }

    fn record(
        &mut self,
        core: &ClientCoreContext,
        timestamp: Option<Duration>,
        updated: bool,
        withheld: bool,
    ) {
        self.frames += 1;
        if timestamp.is_none() {
            self.waiting += 1;
        } else if updated {
            self.updated += 1;
        } else {
            self.repeated += 1;
        }
        self.withheld += u32::from(withheld);

        if let Some(timestamp) = timestamp
            && self.last_skew_timestamp != Some(timestamp)
            && let Some(skew) = core.eye_skew(timestamp)
        {
            self.last_skew_timestamp = Some(timestamp);
            match &mut self.skew {
                Some(stats) => {
                    stats.frames += 1;
                    stats.received_sum += skew.received;
                    stats.received_max = stats.received_max.max(skew.received);
                    stats.decoded_sum += skew.decoded;
                    stats.decoded_max = stats.decoded_max.max(skew.decoded);
                    for eye in 0..2 {
                        stats.bytes_sum[eye] += skew.bytes[eye];
                        stats.bytes_max[eye] = stats.bytes_max[eye].max(skew.bytes[eye]);
                    }
                }
                None => {
                    self.skew = Some(EyeSkewStats {
                        frames: 1,
                        received_sum: skew.received,
                        received_max: skew.received,
                        decoded_sum: skew.decoded,
                        decoded_max: skew.decoded,
                        bytes_sum: skew.bytes,
                        bytes_max: skew.bytes,
                    });
                }
            }
        }

        let elapsed = self.start.elapsed();
        if elapsed < PER_EYE_REPORT_INTERVAL {
            return;
        }
        let mut message = format!(
            "Stereo presentation over {:.0} s: {} refreshes, {} new matched pairs, {} repeated \
            pairs, {} waiting for first pair; mismatched candidates withheld on {} refreshes.",
            elapsed.as_secs_f32(),
            self.frames,
            self.updated,
            self.repeated,
            self.waiting,
            self.withheld,
        );
        if let Some(stats) = &self.skew {
            let count = stats.frames as f32;
            let kb = |bytes: usize| bytes as f32 / 1000.0;
            message += &format!(
                " Right eye arrived {:.1} ms after the left on average (worst {:.1} ms) and \
                finished decoding {:.1} ms after it (worst {:.1} ms). Frames averaged {:.0} KB \
                left and {:.0} KB right (largest {:.0} KB and {:.0} KB).",
                stats.received_sum / count * 1000.0,
                stats.received_max * 1000.0,
                stats.decoded_sum / count * 1000.0,
                stats.decoded_max * 1000.0,
                kb(stats.bytes_sum[0]) / count,
                kb(stats.bytes_sum[1]) / count,
                kb(stats.bytes_max[0]),
                kb(stats.bytes_max[1]),
            );
        }
        if self.withheld > 0 || self.waiting > 0 {
            warn!("{message}");
        } else {
            info!("{message}");
        }
        *self = Self::new();
    }
}

/// Inset decodes, written by the inset decoder thread.
#[derive(Default)]
struct FovealInsetDecodes {
    decoded: u32,
    latency_sum: Duration,
    latency_count: u32,
}

/// Counts what happened to new pairs while insets are on: shown with their inset, held for a
/// refresh because the inset was not decoded yet, dropped because it was lost, or shown without
/// one because the inset stream stalled.
struct FovealInsetReport {
    start: Instant,
    shown: u32,
    held: u32,
    lost: u32,
    stalled: u32,
    /// Calls that blocked on the inset decoder, and the total time blocked.
    waited: u32,
    wait_sum: Duration,
}

impl FovealInsetReport {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            shown: 0,
            held: 0,
            lost: 0,
            stalled: 0,
            waited: 0,
            wait_sum: Duration::ZERO,
        }
    }

    /// Call on every refresh; `outcome` is set only when a complete pair was considered, with
    /// the time spent waiting for its inset.
    fn record(
        &mut self,
        outcome: Option<(FovealInsetVerdict, Duration)>,
        decodes: &Mutex<FovealInsetDecodes>,
    ) {
        if let Some((verdict, waited)) = outcome {
            match verdict {
                FovealInsetVerdict::Draw => self.shown += 1,
                FovealInsetVerdict::Wait => self.held += 1,
                FovealInsetVerdict::Lost => self.lost += 1,
                FovealInsetVerdict::Stalled => self.stalled += 1,
            }
            if !waited.is_zero() {
                self.waited += 1;
                self.wait_sum += waited;
            }
        }

        let elapsed = self.start.elapsed();
        if elapsed < PER_EYE_REPORT_INTERVAL {
            return;
        }
        let decodes = std::mem::take(&mut *decodes.lock());
        let latency = if decodes.latency_count > 0 {
            format!(
                "{:.1} ms",
                decodes.latency_sum.as_secs_f32() * 1000.0 / decodes.latency_count as f32
            )
        } else {
            "n/a".into()
        };
        let wait = if self.waited > 0 {
            format!(
                "{:.1} ms",
                self.wait_sum.as_secs_f32() * 1000.0 / self.waited as f32
            )
        } else {
            "n/a".into()
        };
        let message = format!(
            "Foveal inset over {:.0} s: {} decoded (receive to decoded {latency} on average), \
            {} pairs shown with their inset; {} refreshes held a pair for its inset; {} waits \
            ({wait} on average); {} pairs dropped because their inset was lost; {} pairs shown \
            without inset because no inset decoded for {} ms.",
            elapsed.as_secs_f32(),
            decodes.decoded,
            self.shown,
            self.held,
            self.waited,
            self.lost,
            self.stalled,
            FOVEAL_INSET_STALL_TIMEOUT.as_millis(),
        );
        if self.lost > 0 || self.stalled > 0 {
            warn!("{message}");
        } else {
            info!("{message}");
        }
        *self = Self::new();
    }
}

/// The 16-byte PyroWave config for a `2 * size` x `size` 4:4:4 inset: `PWV1`, then width,
/// height and chroma mode (1 = 4:4:4) as little-endian `u32`.
fn foveal_inset_decoder_config(size: u32) -> Vec<u8> {
    let mut config = b"PWV1".to_vec();
    for value in [2 * size, size, 1] {
        config.extend_from_slice(&value.to_le_bytes());
    }
    config
}

/// Keep a frame timestamp only when it is close to the current vsync. A
/// timestamp that does not survive the OpenXR time round trip is submitted as
/// the vsync time instead of a negative or out-of-range XrTime.
fn presentation_time(frame_timestamp: Duration, vsync_time: Duration) -> Duration {
    let window = Duration::from_millis(500);
    let earliest = vsync_time.saturating_sub(window);
    let latest = vsync_time.saturating_add(window);
    if frame_timestamp < earliest || frame_timestamp > latest {
        vsync_time
    } else {
        frame_timestamp
    }
}

pub struct ParsedStreamConfig {
    pub view_resolution: UVec2,
    pub refresh_rate_hint: f32,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    pub passthrough: Option<PassthroughMode>,
    pub foveated_encoding_config: Option<BalvrFoveatedEncodingParams>,
    pub clientside_foveation_config: Option<ClientsideFoveationConfig>,
    pub clientside_post_processing: Option<ClientsidePostProcessingConfig>,
    pub client_tone_mapping: Option<ClientToneMappingConfig>,
    pub upscaling: Option<UpscalingConfig>,
    pub chroma_420_preview: bool,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub decoder_options: Vec<(String, MediacodecProperty)>,
    pub interaction_sources: InteractionSourcesConfig,
    pub codec: CodecType,
    pub use_10bit: bool,
    pub per_eye_streams: bool,
    /// Side of each eye's foveal inset square. None when the server sends no inset.
    pub foveal_inset_size: Option<u32>,
    /// Fraction of the inset's radius over which it fades into the H.264 picture.
    pub foveal_inset_edge_fade: f32,
    /// When true, submit the foveal inset as separate per-eye OpenXR quad layers instead of
    /// blending directly into the main projection pass in GMEM.
    pub foveal_inset_standalone_quad: bool,
}

impl ParsedStreamConfig {
    pub fn new(config: &VrStreamConfig) -> Self {
        Self {
            view_resolution: config.negotiated_config.view_resolution,
            refresh_rate_hint: config.negotiated_config.refresh_rate_hint,
            encoding_gamma: config.negotiated_config.encoding_gamma,
            enable_hdr: config.negotiated_config.enable_hdr,
            passthrough: config.settings.video.passthrough.as_option().cloned(),
            foveated_encoding_config: config.negotiated_config.foveated_encoding,
            clientside_foveation_config: config
                .settings
                .video
                .clientside_foveation
                .as_option()
                .cloned(),
            clientside_post_processing: config
                .settings
                .video
                .clientside_post_processing
                .as_option()
                .cloned(),
            client_tone_mapping: config
                .settings
                .video
                .client_tone_mapping
                .as_option()
                .cloned(),
            upscaling: config.settings.video.upscaling.as_option().cloned(),
            chroma_420_preview: config.settings.video.chroma_420_preview,
            force_software_decoder: config.settings.video.force_software_decoder,
            max_buffering_frames: config.settings.video.max_buffering_frames,
            buffering_history_weight: config.settings.video.buffering_history_weight,
            decoder_options: config.settings.video.mediacodec_extra_options.clone(),
            interaction_sources: InteractionSourcesConfig::new(&config.settings),
            codec: config.settings.video.preferred_codec,
            use_10bit: !matches!(
                config.settings.video.preferred_codec,
                CodecType::H264 | CodecType::Pyrowave
            ) && config
                .settings
                .video
                .encoder_config
                .use_10bit
                .unwrap_or(false),
            per_eye_streams: config.negotiated_config.per_eye_streams,
            foveal_inset_size: config.negotiated_config.foveal_inset_size,
            foveal_inset_edge_fade: config
                .settings
                .video
                .foveal_chroma_inset
                .as_option()
                .map_or(0.0, |inset| inset.edge_fade.clamp(0.0, 1.0)),
            foveal_inset_standalone_quad: config
                .settings
                .video
                .foveal_chroma_inset
                .as_option()
                .is_none_or(|inset| inset.standalone_quad_layer),
        }
    }
}

/// Shared event-driven wakeup notified whenever any eye decoder delivers a new decoded image,
/// eliminating 500 us sleep polling in per-eye render waits.
#[derive(Default)]
struct FrameWakeup {
    generation: Mutex<u64>,
    condvar: Condvar,
}

impl FrameWakeup {
    fn notify(&self) {
        let mut generation = self.generation.lock();
        *generation = generation.wrapping_add(1);
        self.condvar.notify_all();
    }

    fn generation(&self) -> u64 {
        *self.generation.lock()
    }

    fn wait_since(&self, seen: u64, deadline: Instant) {
        let mut generation = self.generation.lock();
        while *generation == seen {
            if self
                .condvar
                .wait_until(&mut generation, deadline)
                .timed_out()
            {
                break;
            }
        }
    }
}

#[derive(Default)]
struct JumpDiagState {
    prev_output_orient: Option<Quat>,
    prev_headset_orient: Option<Quat>,
    prev_fov: Option<[Fov; 2]>,
    prev_shifts: Option<[[f32; 2]; 2]>,
    ever_had_shifts: bool,
    last_atw_log: Option<Instant>,
}

pub struct StreamContext {
    core_context: Arc<ClientCoreContext>,
    xr_session: xr::Session<xr::Vulkan>,
    interaction_context: Arc<RwLock<InteractionContext>>,
    stage_reference_space: Arc<xr::Space>,
    view_reference_space: Arc<xr::Space>,
    /// Declared before `swapchains` so Vulkan image views, framebuffers, and in-flight GPU work
    /// finish and release before `xrDestroySwapchain` destroys the underlying `VkImage`s.
    renderer: StreamRenderer,
    swapchains: [xr::Swapchain<xr::Vulkan>; 2],
    swapchain_images: [Vec<balvr_graphics::PanelSwapchainImage>; 2],
    /// Dedicated per-eye `CompositionLayerQuad` swapchains for the PyroWave 4:4:4 foveal inset
    /// (declared after `renderer` so cached framebuffers/views drop before `xrDestroySwapchain`).
    inset_quad_swapchains: Option<([xr::Swapchain<xr::Vulkan>; 2], [Vec<u64>; 2], u32)>,
    last_good_video_frame_metadata: VideoFrameMetadata,
    input_thread: crate::ManagedThread,
    /// The refresh rate the input thread paces itself by, as `f32` bits. Changes while streaming.
    refresh_rate: Arc<AtomicU32>,
    config: ParsedStreamConfig,
    /// Capture-button hold plus left/right trigger. A user-facing passthrough circle on each hand.
    flashlights_active: [Arc<RelaxedAtomic>; 2],
    hand_grips: Arc<Mutex<[Option<Pose>; 2]>>,
    target_view_resolution: UVec2,
    decoders: [Option<(VideoDecoderConfig, VideoDecoderSource)>; 2],
    frame_wakeup: Arc<FrameWakeup>,
    use_custom_reprojection: bool,
    // Decoder candidates may differ; only complete pairs reach the persistent GPU staging image.
    frame_gate: StereoFrameGate,
    foveal_inset: Option<FovealInsetPipeline>,
    per_eye_report: PerEyeReport,
    jump_diag: JumpDiagState,
    /// Last eye-tracked FDM centers in NDC when app-driven eye-tracked FDM is active.
    eye_tracked_fdm: Option<[Vec2; 2]>,
    pending_submit_report: Option<(Duration, Duration)>,
    /// Real PC game FPS (counts `has_next_frame` incoming VR frames, NOT 90 Hz headset display).
    game_fps_window: Instant,
    game_fps_frames: u32,
    game_fps: u32,
}

struct FovealInsetPipeline {
    size: u32,
    decoder: VideoDecoderSource,
    slot: FovealInsetSlot,
    /// Last dequeue of a decoded inset, or the inset decoder's creation.
    last_decoded: Instant,
    decodes: Arc<Mutex<FovealInsetDecodes>>,
    report: FovealInsetReport,
}

enum PreparedFramePayload {
    Retained {
        timestamp: Duration,
    },
    Fresh {
        timestamp: Duration,
        frames: [Option<balvr_graphics::DecodedFrame>; 2],
        foveal_inset: Option<FovealInset>,
    },
}

/// Decoded stereo frame + matched foveal inset prepared between `xrWaitFrame` and `xrBeginFrame`
/// so late-latch / decoder-poll sleep is excluded from the runtime's `[xrBeginFrame, xrEndFrame]`
/// CPU frame-time window.
pub struct PreparedVrFrame {
    payload: PreparedFramePayload,
    frame_metadata: VideoFrameMetadata,
    per_eye: bool,
    foveal_inset_outcome: Option<(FovealInsetVerdict, Duration)>,
}

impl StreamContext {
    pub fn new(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::Vulkan>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        config: ParsedStreamConfig,
        max_view_resolution: UVec2,
    ) -> Result<StreamContext> {
        interaction_ctx
            .write()
            .select_sources(&config.interaction_sources);

        let xr_exts = xr_session.instance().exts();

        if xr_exts.fb_display_refresh_rate.is_some()
            && let Err(error) = xr_session.request_display_refresh_rate(config.refresh_rate_hint)
        {
            // The session can be visible without input focus. Failing this
            // request must not kill the render thread.
            error!("Failed to request display refresh rate: {error:?}");
        }

        enum FoveationSetup {
            Disabled,
            AppFdm { level: u8, eye_tracked: bool },
            SwapchainFoveation { profile: xr::FoveationProfileFB },
        }

        let use_direct_vulkan =
            balvr_graphics::stream_uses_direct_vulkan(&config.upscaling, config.chroma_420_preview);
        let foveation_setup = if use_direct_vulkan
            && let Some(fov_cfg) = &config.clientside_foveation_config
        {
            let (cfg_level, dynamic) = match fov_cfg.mode {
                ClientsideFoveationMode::Static { level } => (level, false),
                ClientsideFoveationMode::Dynamic { max_level } => (max_level, true),
            };
            let (app_level, level_name) = match cfg_level {
                ClientsideFoveationLevel::Low => (1u8, "Low"),
                ClientsideFoveationLevel::Medium => (2u8, "Medium"),
                ClientsideFoveationLevel::High => (3u8, "High"),
            };
            // Prefer app-driven linear Vulkan FDM on plain swapchains when the GPU supports
            // `fragmentDensityMapNonSubsampledImages` + `LINEAR` FDM tiling: it locks the 1x1
            // full-rate region frame-for-frame to dynamic FFE / eye gaze without subsampling
            // artifacts or runtime center-locked FDM bugs.
            if gfx_ctx.supports_app_fdm()
                && (config.foveated_encoding_config.is_some()
                    || xr_exts.meta_foveation_eye_tracked.is_some())
            {
                info!(
                    "Stream using app-driven eye-tracked Vulkan FDM (level={level_name}, \
                     source={})",
                    if config.foveated_encoding_config.is_some() {
                        "dynamic-FFE"
                    } else {
                        "XR_META_foveation_eye_tracked"
                    }
                );
                FoveationSetup::AppFdm {
                    level: app_level,
                    eye_tracked: xr_exts.meta_foveation_eye_tracked.is_some(),
                }
            } else if gfx_ctx.supports_fragment_density_map()
                && xr_exts.fb_swapchain_update_state.is_some()
                && xr_exts.fb_foveation.is_some()
                && xr_exts.fb_foveation_configuration.is_some()
                && xr_exts.fb_foveation_vulkan.is_some()
            {
                let level = match cfg_level {
                    ClientsideFoveationLevel::Low => xr::FoveationLevelFB::LOW,
                    ClientsideFoveationLevel::Medium => xr::FoveationLevelFB::MEDIUM,
                    ClientsideFoveationLevel::High => xr::FoveationLevelFB::HIGH,
                };
                // Eye-tracked swapchain foveation moves the full-rate region with the gaze, matching
                // the stream's own sharp region. Fixed foveation would shade the gaze at low rate
                // whenever the eyes leave the lens center.
                if let Some(profile) = crate::graphics::create_eye_tracked_foveation_profile(
                    &xr_session,
                    level,
                    dynamic,
                ) {
                    info!("Stream swapchain Vulkan foveation follows the eyes");
                    FoveationSetup::SwapchainFoveation { profile }
                } else {
                    let profile = xr_session
                        .create_foveation_profile(Some(xr::FoveationLevelProfile {
                            level,
                            vertical_offset: fov_cfg.vertical_offset_deg,
                            dynamic: xr::FoveationDynamicFB::from_raw(dynamic as i32),
                        }))
                        .ok();
                    if let Some(profile) = profile {
                        warn!(
                            "Stream swapchain Vulkan foveation fell back to FIXED center-locked \
                             foveation (level={level:?}, dynamic={dynamic}); peripheral shading \
                             will not follow eye gaze"
                        );
                        FoveationSetup::SwapchainFoveation { profile }
                    } else {
                        FoveationSetup::Disabled
                    }
                }
            } else if gfx_ctx.supports_app_fdm() {
                warn!(
                    "Stream app-driven Vulkan FDM fell back to FIXED center-locked radial \
                     foveation (level={level_name}): neither FFE nor XR_META_foveation_eye_tracked \
                     is available"
                );
                FoveationSetup::AppFdm {
                    level: app_level,
                    eye_tracked: false,
                }
            } else {
                FoveationSetup::Disabled
            }
        } else {
            FoveationSetup::Disabled
        };

        let foveation_profile = match &foveation_setup {
            FoveationSetup::SwapchainFoveation { profile } => Some(profile),
            _ => None,
        };
        let app_fdm_level = match foveation_setup {
            FoveationSetup::AppFdm { level, .. } => Some(level),
            _ => None,
        };
        let query_eye_tracked_fdm = matches!(
            foveation_setup,
            FoveationSetup::AppFdm {
                eye_tracked: true,
                ..
            }
        ) && config.foveated_encoding_config.is_none();

        let requested_view_resolution = balvr_graphics::compute_target_view_resolution(
            config.view_resolution,
            &config.upscaling,
        );
        // Upscale is a factor on the view size. 2560 with a factor of 3 asks for 7680 per eye,
        // past what the runtime accepts for a swapchain. Shrink both axes by the same ratio so
        // the upscaler keeps the stream's aspect ratio.
        let target_view_resolution =
            balvr_graphics::fit_view_resolution(requested_view_resolution, max_view_resolution);
        let upscale = config
            .upscaling
            .as_ref()
            .map(|upscaling| upscaling.upscale_factor)
            .unwrap_or(1.0);
        if target_view_resolution != requested_view_resolution {
            warn!(
                "Stream swapchain reduced from {}x{} to {}x{} per eye: view {}x{} with upscale \
                 {upscale} exceeds the headset maximum of {}x{}",
                requested_view_resolution.x,
                requested_view_resolution.y,
                target_view_resolution.x,
                target_view_resolution.y,
                config.view_resolution.x,
                config.view_resolution.y,
                max_view_resolution.x,
                max_view_resolution.y,
            );
        } else {
            info!(
                "Stream swapchain is {}x{} per eye (view {}x{}, upscale {upscale})",
                target_view_resolution.x,
                target_view_resolution.y,
                config.view_resolution.x,
                config.view_resolution.y,
            );
        }
        let format = graphics::swapchain_format(&xr_session, config.enable_hdr)
            .map_err(|error| anyhow!("{error:?}"))?;

        let (swapchain_left, foveated_left) = graphics::create_swapchain_foveated(
            &xr_session,
            &gfx_ctx,
            target_view_resolution,
            format,
            foveation_profile,
        )
        .map_err(|error| anyhow!("{error:?}"))?;
        let (swapchain_right, foveated_right) = graphics::create_swapchain_foveated(
            &xr_session,
            &gfx_ctx,
            target_view_resolution,
            format,
            foveation_profile,
        )
        .map_err(|error| anyhow!("{error:?}"))?;
        let swapchain_images = [
            graphics::enumerate_panel_swapchain_images(&swapchain_left, foveated_left)
                .map_err(|error| anyhow!("{error:?}"))?,
            graphics::enumerate_panel_swapchain_images(&swapchain_right, foveated_right)
                .map_err(|error| anyhow!("{error:?}"))?,
        ];
        let swapchains = [swapchain_left, swapchain_right];

        let inset_quad_swapchains = if config.foveal_inset_standalone_quad
            && use_direct_vulkan
            && let Some(inset_size) = config.foveal_inset_size
            && inset_size > 0
        {
            match (
                graphics::create_quad_swapchain(&xr_session, UVec2::splat(inset_size), format),
                graphics::create_quad_swapchain(&xr_session, UVec2::splat(inset_size), format),
            ) {
                (Ok(sc_l), Ok(sc_r)) => match (sc_l.enumerate_images(), sc_r.enumerate_images()) {
                    (Ok(imgs_l), Ok(imgs_r)) => {
                        info!(
                            "Created per-eye OpenXR Quad swapchains for PyroWave 4:4:4 foveal inset ({inset_size}x{inset_size})"
                        );
                        Some(([sc_l, sc_r], [imgs_l, imgs_r], inset_size))
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        warn!(
                            "Failed to enumerate foveal inset quad swapchain images ({e:?}); falling back to VR_PROJ inset blit"
                        );
                        None
                    }
                },
                (Err(e), _) | (_, Err(e)) => {
                    warn!(
                        "Failed to create foveal inset quad swapchains ({e:?}); falling back to VR_PROJ inset blit"
                    );
                    None
                }
            }
        } else {
            None
        };

        let renderer = StreamRenderer::new(
            gfx_ctx,
            config.view_resolution,
            target_view_resolution,
            swapchain_images.clone(),
            format,
            config.foveated_encoding_config,
            !((core_ctx.platform().is_pico()
                || (core_ctx.platform() == Platform::SamsungGalaxyXR))
                && config.enable_hdr),
            // Full-range SDR YCbCr that the driver converts as limited range. Staging samples
            // the raw YCbCr when it can. PyroWave uploads full-range RGB and needs neither.
            core_ctx.platform() != Platform::SamsungGalaxyXR
                && !config.enable_hdr
                && config.codec != CodecType::Pyrowave,
            config.use_10bit,
            config.encoding_gamma,
            config.upscaling.clone(),
            config.chroma_420_preview,
            app_fdm_level,
        );

        {
            let int_ctx = interaction_ctx.read();
            core_ctx.send_active_interaction_profile(
                *HAND_LEFT_ID,
                int_ctx.hands_interaction[0].controllers_profile_id,
                int_ctx.hands_interaction[0].input_ids.clone(),
            );
            core_ctx.send_active_interaction_profile(
                *HAND_RIGHT_ID,
                int_ctx.hands_interaction[1].controllers_profile_id,
                int_ctx.hands_interaction[1].input_ids.clone(),
            );
        }

        let stage_reference_space = Arc::new(
            interaction::get_reference_space(&xr_session, xr::ReferenceSpaceType::STAGE)
                .map_err(|error| anyhow!("{error:?}"))?,
        );
        let view_reference_space = Arc::new(
            interaction::get_reference_space(&xr_session, xr::ReferenceSpaceType::VIEW)
                .map_err(|error| anyhow!("{error:?}"))?,
        );

        let frame_gate = StereoFrameGate::new(config.per_eye_streams);
        let mut this = StreamContext {
            use_custom_reprojection: core_ctx.platform().is_yvr(),
            core_context: core_ctx,
            xr_session,
            interaction_context: interaction_ctx,
            stage_reference_space,
            view_reference_space,
            swapchains,
            swapchain_images,
            inset_quad_swapchains,
            last_good_video_frame_metadata: VideoFrameMetadata {
                view_params: [ViewParams::DUMMY; 2],
                foveation_center_shifts: None,
                transport_toe_k: 0.0,
            },
            input_thread: crate::ManagedThread::new("stream input"),
            refresh_rate: Arc::new(AtomicU32::new(config.refresh_rate_hint.to_bits())),
            config,
            target_view_resolution,
            renderer,
            decoders: [None, None],
            frame_wakeup: Arc::new(FrameWakeup::default()),
            frame_gate,
            foveal_inset: None,
            per_eye_report: PerEyeReport::new(),
            jump_diag: JumpDiagState::default(),
            eye_tracked_fdm: query_eye_tracked_fdm.then_some([Vec2::ZERO; 2]),
            pending_submit_report: None,
            flashlights_active: [
                Arc::new(RelaxedAtomic::new(false)),
                Arc::new(RelaxedAtomic::new(false)),
            ],
            hand_grips: Arc::new(Mutex::new([None, None])),
            game_fps_window: Instant::now(),
            game_fps_frames: 0,
            game_fps: 0,
        };

        this.update_reference_space();

        Ok(this)
    }

    pub fn uses_passthrough(&self) -> bool {
        self.config.passthrough.is_some()
    }

    pub fn enable_hdr(&self) -> bool {
        self.config.enable_hdr
    }

    pub fn wants_passthrough_layer(&self) -> bool {
        self.flashlights_active[0].value()
            || self.flashlights_active[1].value()
            || self.uses_passthrough()
    }

    pub fn set_flashlight(&mut self, right: bool, enabled: bool) {
        self.flashlights_active[usize::from(right)].set(enabled);
    }

    pub fn toggle_flashlight(&mut self, right: bool) -> bool {
        let idx = usize::from(right);
        let next = !self.flashlights_active[idx].value();
        self.flashlights_active[idx].set(next);
        next
    }

    fn effective_passthrough(&self, extra_cutout: bool) -> Option<PassthroughMode> {
        if extra_cutout || self.flashlights_active[0].value() || self.flashlights_active[1].value()
        {
            Some(match &self.config.passthrough {
                Some(PassthroughMode::Blend {
                    threshold,
                    premultiplied_alpha,
                }) => PassthroughMode::Blend {
                    threshold: *threshold,
                    premultiplied_alpha: *premultiplied_alpha,
                },
                _ => PassthroughMode::Blend {
                    premultiplied_alpha: true,
                    threshold: 0.0,
                },
            })
        } else {
            self.config.passthrough.clone()
        }
    }

    pub fn update_reference_space(&mut self) {
        let stage_reference_space =
            match interaction::get_reference_space(&self.xr_session, xr::ReferenceSpaceType::STAGE)
            {
                Ok(space) => Arc::new(space),
                Err(error) => {
                    error!("Failed to recreate the stage reference space: {error:?}");
                    return;
                }
            };
        let view_reference_space = match interaction::get_reference_space(
            &self.xr_session,
            xr::ReferenceSpaceType::VIEW,
        ) {
            Ok(space) => Arc::new(space),
            Err(error) => {
                error!("Failed to recreate the view reference space: {error:?}");
                return;
            }
        };

        self.input_thread.stop();
        self.stage_reference_space = stage_reference_space;
        self.view_reference_space = view_reference_space;

        self.core_context.send_playspace(
            self.xr_session
                .reference_space_bounds_rect(xr::ReferenceSpaceType::STAGE)
                .ok()
                .flatten()
                .map(|a| Vec2::new(a.width, a.height)),
        );

        self.input_thread.restart({
            let core_ctx = Arc::clone(&self.core_context);
            let xr_session = self.xr_session.clone();
            let interaction_ctx = Arc::clone(&self.interaction_context);
            let stage_reference_space = Arc::clone(&self.stage_reference_space);
            let view_reference_space = Arc::clone(&self.view_reference_space);
            let refresh_rate = Arc::clone(&self.refresh_rate);
            let flashlights_active = [
                Arc::clone(&self.flashlights_active[0]),
                Arc::clone(&self.flashlights_active[1]),
            ];
            let hand_grips = Arc::clone(&self.hand_grips);
            move |running| {
                balvr_client_core::raise_input_thread_priority();
                stream_input_loop(
                    &core_ctx,
                    xr_session,
                    &interaction_ctx,
                    &stage_reference_space,
                    &view_reference_space,
                    refresh_rate,
                    running,
                    flashlights_active,
                    hand_grips,
                )
            }
        });
    }

    pub fn maybe_initialize_decoder(&mut self, codec: CodecType, config_nal: Vec<u8>) {
        let new_config = VideoDecoderConfig {
            codec,
            force_software_decoder: self.config.force_software_decoder,
            max_buffering_frames: self.config.max_buffering_frames,
            buffering_history_weight: self.config.buffering_history_weight,
            options: self.config.decoder_options.clone(),
            config_buffer: config_nal,
        };

        if self.decoders[0]
            .as_ref()
            .is_some_and(|(config, _)| *config == new_config)
        {
            return;
        }

        // Flush GPU work, retained frame leases, and cached native VkImageView descriptors BEFORE
        // dropping/recreating decoders so new decoder VkImageView handles cannot collide with
        // stale cache entries.
        self.renderer.reset_frame();
        let core = Arc::clone(&self.core_context);
        let (mut sink, source) = video_decoder::create_decoder(new_config.clone(), {
            let ctx = Arc::clone(&core);
            let wakeup = Arc::clone(&self.frame_wakeup);
            move |maybe_timestamp: Result<Duration>| {
                wakeup.notify();
                match maybe_timestamp {
                    Ok(timestamp) => ctx.report_eye_frame_decoded(timestamp, 0),
                    Err(e) => ctx.report_fatal_decoder_error(&e.to_string()),
                }
            }
        });
        self.decoders[0] = Some((new_config.clone(), source));
        self.frame_gate = StereoFrameGate::new(self.config.per_eye_streams);
        self.last_good_video_frame_metadata = VideoFrameMetadata {
            view_params: [ViewParams::DUMMY; 2],
            foveation_center_shifts: None,
            transport_toe_k: 0.0,
        };
        self.per_eye_report = PerEyeReport::new();

        // The inset needs no server config. It lives and dies with the H.264 decoders.
        let (mut foveal_inset_sink, foveal_inset_pipeline) = match self.config.foveal_inset_size {
            Some(size) => {
                let decodes = Arc::new(Mutex::new(FovealInsetDecodes::default()));
                let inset_config = VideoDecoderConfig {
                    codec: CodecType::Pyrowave,
                    force_software_decoder: false,
                    options: Vec::new(),
                    config_buffer: foveal_inset_decoder_config(size),
                    ..new_config.clone()
                };
                let (sink, source) = video_decoder::create_decoder(inset_config, {
                    let ctx = Arc::clone(&core);
                    let decodes = Arc::clone(&decodes);
                    let wakeup = Arc::clone(&self.frame_wakeup);
                    move |maybe_timestamp: Result<Duration>| {
                        wakeup.notify();
                        match maybe_timestamp {
                            Ok(timestamp) => {
                                ctx.report_frame_decoded(timestamp);
                                let latency = ctx.report_foveal_inset_decoded(timestamp);
                                let mut decodes = decodes.lock();
                                decodes.decoded += 1;
                                if let Some(latency) = latency {
                                    decodes.latency_sum += latency;
                                    decodes.latency_count += 1;
                                }
                            }
                            // The H.264 pair is complete without the inset; keep streaming.
                            Err(e) => error!("Foveal inset decoder failed: {e}"),
                        }
                    }
                });
                (
                    Some(sink),
                    Some(FovealInsetPipeline {
                        size,
                        decoder: source,
                        slot: FovealInsetSlot::new(),
                        last_decoded: Instant::now(),
                        decodes,
                        report: FovealInsetReport::new(),
                    }),
                )
            }
            None => (None, None),
        };
        self.foveal_inset = foveal_inset_pipeline;

        if self.config.per_eye_streams {
            let (mut sink_right, source_right) =
                video_decoder::create_decoder(new_config.clone(), {
                    let ctx = Arc::clone(&core);
                    let wakeup = Arc::clone(&self.frame_wakeup);
                    move |maybe_timestamp: Result<Duration>| {
                        wakeup.notify();
                        match maybe_timestamp {
                            Ok(timestamp) => ctx.report_eye_frame_decoded(timestamp, 1),
                            Err(e) => ctx.report_fatal_decoder_error(&e.to_string()),
                        }
                    }
                });
            self.decoders[1] = Some((new_config, source_right));
            self.core_context.set_decoder_input_callback(Box::new(
                move |timestamp, eye_index, buffer| match eye_index {
                    0 => sink.push_nal(timestamp, buffer),
                    FOVEAL_INSET_INDEX => foveal_inset_sink
                        .as_mut()
                        .is_some_and(|sink| sink.push_nal(timestamp, buffer)),
                    _ => sink_right.push_nal(timestamp, buffer),
                },
            ));
        } else {
            self.decoders[1] = None;
            self.core_context.set_decoder_input_callback(Box::new(
                move |timestamp, eye_index, buffer| {
                    if eye_index == FOVEAL_INSET_INDEX {
                        foveal_inset_sink
                            .as_mut()
                            .is_some_and(|sink| sink.push_nal(timestamp, buffer))
                    } else {
                        sink.push_nal(timestamp, buffer)
                    }
                },
            ));
        }
    }

    pub fn update_real_time_config(&mut self, config: &RealTimeConfig) {
        self.config.passthrough = config.passthrough.clone();
        self.config.clientside_post_processing = config.clientside_post_processing.clone();
        self.config.client_tone_mapping = config.client_tone_mapping.clone();
    }

    /// Moves the display and the input polling to a new refresh rate without restarting the
    /// stream. The server switches its own pacing and encoder to the same rate.
    pub fn set_refresh_rate(&mut self, refresh_rate: f32) {
        if !valid_refresh_rate(refresh_rate) {
            error!("Ignoring invalid refresh rate {refresh_rate}");
            return;
        }

        self.config.refresh_rate_hint = refresh_rate;
        self.refresh_rate
            .store(refresh_rate.to_bits(), Ordering::Relaxed);

        if self
            .xr_session
            .instance()
            .exts()
            .fb_display_refresh_rate
            .is_some()
            && let Err(error) = self.xr_session.request_display_refresh_rate(refresh_rate)
        {
            error!("Failed to request display refresh rate {refresh_rate}: {error:?}");
        }
    }

    /// The server falls back to one side-by-side picture on eye 0 when it cannot encode each
    /// eye separately. That picture is about twice as wide as one eye's.
    fn is_side_by_side(&self, buffer: *mut std::ffi::c_void) -> bool {
        let eye_width = self
            .config
            .foveated_encoding_config
            .map_or(self.config.view_resolution.x, |config| {
                config.encoded_view_resolution[0]
            });
        // Safety: `buffer` is the decoder's AHardwareBuffer, valid until its next frame.
        unsafe { balvr_graphics::hardware_buffer_size(buffer) }
            .is_some_and(|size| size.x >= eye_width.saturating_mul(3) / 2)
    }

    /// Whether the complete pair at `timestamp` can be presented, its decoded inset when it
    /// can be drawn, and how long this call blocked on the inset decoder. None when insets are
    /// off.
    ///
    /// An inset not decoded yet is waited for until `poll_deadline`, unless the decoder has
    /// produced nothing for `FOVEAL_INSET_STALL_TIMEOUT`. The inset is taken from the decoder
    /// once and kept in `FovealInsetSlot` until its pair is presented.
    fn take_foveal_inset(
        &mut self,
        timestamp: Duration,
        poll_deadline: Instant,
    ) -> Option<(FovealInsetVerdict, Option<FovealInset>, Duration)> {
        let pipeline = self.foveal_inset.as_mut()?;
        let mut waited = Duration::ZERO;
        let mut superseded = false;
        if pipeline.slot.matching(timestamp).is_none() {
            let mut frame = pipeline.decoder.wait_frame_at(timestamp, Duration::ZERO);
            if matches!(frame, FrameAt::Pending)
                && pipeline.last_decoded.elapsed() < FOVEAL_INSET_STALL_TIMEOUT
                && let Some(timeout) = poll_deadline.checked_duration_since(Instant::now())
            {
                let wait_start = Instant::now();
                frame = pipeline.decoder.wait_frame_at(timestamp, timeout);
                waited = wait_start.elapsed();
            }
            match frame {
                FrameAt::Ready(buffer) => {
                    pipeline.slot.push(timestamp, buffer);
                    pipeline.last_decoded = Instant::now();
                }
                FrameAt::Superseded => {
                    // Do not refresh `last_decoded` here: if the main decoder lags
                    // the inset decoder by more than `READY_HOLD` frames continuously (e.g.
                    // high-bitrate HEVC saturation), refreshing it would defeat the 500 ms
                    // stall fallback, permanently freezing presentation and starving Adaptive
                    // Bitrate of decoder-latency reports.
                    superseded = true;
                }
                FrameAt::Pending => (),
            }
        }

        let origins = self.core_context.foveal_inset_origins(timestamp);
        let inset = pipeline
            .slot
            .matching(timestamp)
            .zip(origins)
            .map(|(frame, origins)| FovealInset {
                frame,
                origins: origins.map(|[x, y]| UVec2::new(x.into(), y.into())),
                size: pipeline.size,
                edge_fade: self.config.foveal_inset_edge_fade,
            });
        superseded |= origins.is_none() && self.core_context.foveal_inset_received_after(timestamp);
        let verdict = FovealInsetVerdict::new(
            inset.is_some(),
            pipeline.last_decoded.elapsed() >= FOVEAL_INSET_STALL_TIMEOUT,
            superseded,
        );
        Some((verdict, inset, waited))
    }

    fn peek_newer_complete_timestamp(&self, current: Duration) -> Option<Duration> {
        let eye_ts = if self.frame_gate.per_eye() {
            let left = self.decoders[0]
                .as_ref()
                .and_then(|(_, source)| source.peek_latest_timestamp())?;
            let right = self.decoders[1]
                .as_ref()
                .and_then(|(_, source)| source.peek_latest_timestamp())?;
            (left == right && left > current).then_some(left)?
        } else {
            self.decoders[0]
                .as_ref()
                .and_then(|(_, source)| source.peek_latest_timestamp())
                .filter(|&ts| ts > current)?
        };
        if let Some(pipeline) = &self.foveal_inset {
            // PyroWave decodes in ~1-2 ms while MediaCodec takes ~11 ms, so `peek_latest_timestamp`
            // is often already T_{N+1} > eye_ts while T_N is still ready in `frames.ready`.
            pipeline.decoder.has_frame_at(eye_ts).then_some(eye_ts)
        } else {
            Some(eye_ts)
        }
    }

    /// Runs decoder polling, stereo pairing, late-latch sleep, and foveal-inset matching.
    /// Called between `xrWaitFrame` and `xrBeginFrame` so waiting on frames is excluded from the
    /// OpenXR runtime's `[xrBeginFrame, xrEndFrame]` CPU frame-time window.
    pub fn prepare_frame(
        &mut self,
        frame_interval: Duration,
        vsync_time: Duration,
    ) -> PreparedVrFrame {
        let render_start = Instant::now();
        let frame_poll_deadline = render_start + frame_poll_timeout(frame_interval);
        let unpaired_poll_deadline = render_start + frame_poll_unpaired_timeout(frame_interval);
        let zero_buffer_mode = self
            .decoders
            .iter()
            .flatten()
            .any(|(cfg, _)| cfg.max_buffering_frames <= 0.0);
        let active_inset_size = self.foveal_inset.as_ref().map(|p| p.size);
        let late_latch_deadline = zero_buffer_mode
            .then(|| late_latch_delay(frame_interval, active_inset_size))
            .flatten()
            .map(|delay| render_start + delay);
        let mut next_frame = None;
        let mut superseded_during_latch = false;
        loop {
            // A pair completed at the deadline (or retained after an XR acquisition failure)
            // is still usable. Check readiness before checking whether more polling is allowed.
            if let Some(frame_ts) = self.frame_gate.ready_timestamp() {
                if let Some(metadata) = self.core_context.video_frame_metadata(frame_ts) {
                    if let Some(latch_deadline) = late_latch_deadline
                        && !superseded_during_latch
                    {
                        // Strict zero-buffer late-latch: hold until `latch_deadline` so a fresher
                        // complete pair arriving right before compositor handoff can supersede the
                        // older ready pair (and let server VSync phase-lock target this later
                        // render start, trimming `vsync_queue` + `dec_q` without missing VSync).
                        let seen_generation = self.frame_wakeup.generation();
                        let now = Instant::now();
                        if now < frame_poll_deadline
                            && let Some(newer_ts) = self.peek_newer_complete_timestamp(frame_ts)
                            && self.core_context.video_frame_metadata(newer_ts).is_some()
                        {
                            self.frame_gate.discard_pending();
                            superseded_during_latch = true;
                            continue;
                        }
                        if now < latch_deadline {
                            self.frame_wakeup
                                .wait_since(seen_generation, latch_deadline);
                            continue;
                        }
                    }
                    if let Some(frame) = self.frame_gate.ready() {
                        next_frame = Some((frame, metadata));
                        break;
                    }
                }
                // Never unpack a new image with another frame's gaze centers or pose.
                self.frame_gate.discard_pending();
            }
            let active_poll_deadline = if self.frame_gate.has_unpaired_candidate() {
                unpaired_poll_deadline
            } else {
                frame_poll_deadline
            };
            if Instant::now() >= active_poll_deadline || self.decoders.iter().all(Option::is_none) {
                break;
            }

            let seen_generation = self.frame_wakeup.generation();
            let mut progressed = false;
            for eye in 0..2 {
                if !self.frame_gate.needs_frame(eye) {
                    continue;
                }
                let per_eye = self.frame_gate.per_eye();
                let frame = self.decoders[eye].as_mut().and_then(|(_, source)| {
                    if per_eye {
                        source.get_frame()
                    } else {
                        source.wait_frame(
                            active_poll_deadline.saturating_duration_since(Instant::now()),
                        )
                    }
                });
                if let Some((timestamp, frame)) = frame {
                    let is_sbs = if eye == 0 && self.frame_gate.needs_side_by_side_check() {
                        let sbs = self.is_side_by_side(frame.as_ptr());
                        if !sbs {
                            self.frame_gate.confirm_per_eye();
                        }
                        sbs
                    } else {
                        false
                    };
                    self.frame_gate.push(eye, timestamp, frame);
                    if is_sbs {
                        // A side-by-side picture already contains both eyes; the right decoder
                        // is unused in the server's fallback mode.
                        self.frame_gate.use_side_by_side();
                    }
                    progressed = true;
                }
            }
            if !progressed {
                let wait_deadline = if self.frame_gate.has_unpaired_candidate() {
                    unpaired_poll_deadline
                } else {
                    frame_poll_deadline
                };
                self.frame_wakeup.wait_since(seen_generation, wait_deadline);
            }
        }

        // A presented pair always carries its inset: one shown without it changes color visibly.
        // Until it can, the last presented image is reprojected.
        let mut foveal_inset = None;
        let mut foveal_inset_outcome = None;
        if let Some((ref frame, _)) = next_frame
            && let Some((verdict, inset, waited)) =
                self.take_foveal_inset(frame.timestamp, unpaired_poll_deadline)
        {
            match verdict {
                FovealInsetVerdict::Draw | FovealInsetVerdict::Stalled => foveal_inset = inset,
                FovealInsetVerdict::Wait => next_frame = None,
                FovealInsetVerdict::Lost => {
                    self.frame_gate.discard_pending();
                    next_frame = None;
                }
            }
            foveal_inset_outcome = Some((verdict, waited));
        }

        let (payload, frame_metadata, per_eye) = match next_frame {
            Some((frame, metadata)) => {
                let (frames, per_eye) = frame.frames.into_array_and_per_eye();
                (
                    PreparedFramePayload::Fresh {
                        timestamp: frame.timestamp,
                        frames,
                        foveal_inset,
                    },
                    VideoFrameMetadata {
                        foveation_center_shifts: metadata
                            .foveation_center_shifts
                            .or(self.last_good_video_frame_metadata.foveation_center_shifts),
                        ..metadata
                    },
                    per_eye,
                )
            }
            None => (
                PreparedFramePayload::Retained {
                    timestamp: self.frame_gate.presented().unwrap_or(vsync_time),
                },
                self.last_good_video_frame_metadata,
                self.frame_gate.per_eye(),
            ),
        };

        PreparedVrFrame {
            payload,
            frame_metadata,
            per_eye,
            foveal_inset_outcome,
        }
    }

    /// Flushes the deferred `report_submit` statistics packet after `xrEndFrame()` completes.
    pub fn flush_submit_report(&mut self) {
        if let Some((timestamp, vsync_queue)) = self.pending_submit_report.take() {
            self.core_context.report_submit(timestamp, vsync_queue);
        }
    }

    pub fn render_prepared<'a, 'ov>(
        &'a mut self,
        prepared: PreparedVrFrame,
        vsync_time: Duration,
        overlay: Option<&'ov mut crate::desktop_stream::DesktopStreamContext>,
        passthrough_layer_active: bool,
    ) -> xr::Result<(
        ProjectionLayerBuilder<'a>,
        Option<[xr::CompositionLayerQuad<'a, xr::Vulkan>; 2]>,
        Option<crate::desktop_stream::DesktopFrame<'ov>>,
        Duration,
    )> {
        let PreparedVrFrame {
            payload,
            frame_metadata,
            per_eye,
            foveal_inset_outcome,
        } = prepared;
        let (timestamp, has_next_frame, frames, foveal_inset) = match payload {
            PreparedFramePayload::Fresh {
                timestamp,
                frames,
                foveal_inset,
            } => (timestamp, true, frames, foveal_inset),
            PreparedFramePayload::Retained { timestamp } => (timestamp, false, [None, None], None),
        };
        let xr_vsync_time = xr::Time::from_nanos(vsync_time.as_nanos() as _);
        let view_params = frame_metadata.view_params;
        let foveation_center_shifts = frame_metadata.foveation_center_shifts;

        let left_swapchain_idx = graphics::acquire_swapchain_image(&mut self.swapchains[0])?;
        let right_swapchain_idx = match graphics::acquire_swapchain_image(&mut self.swapchains[1]) {
            Ok(index) => index,
            Err(error) => {
                self.swapchains[0].release_image().ok();
                return Err(error);
            }
        };

        // The poses and FoVs we received from the PC runtime, which may differ and/or include
        // altered FoVs based on settings and view conversions done for canting.
        let input_view_params = view_params;
        let mut output_view_params = input_view_params;
        // Reproject a retained pair at the current vsync, not its old presentation time.
        // New frame timestamps outside the valid XrTime range also fall back to vsync.
        let mut openxr_display_time = if has_next_frame {
            let pt = presentation_time(timestamp, vsync_time);
            if pt != timestamp {
                warn!(
                    "[JUMP-DIAG] client render: presentation_time clamped ts={}ms vsync={}ms",
                    timestamp.as_millis(),
                    vsync_time.as_millis()
                );
            }
            pt
        } else {
            vsync_time
        };

        // (shinyquagsire23) I don't entirely trust runtimes to implement CompositionLayerProjectionView
        // correctly, but if we do trust them, avoid doing rotation ourselves. Otherwise, rerender.
        // Ex: YVR/PFDMR has issues with aspect ratio mismatches and passthrough compositing.
        if self.use_custom_reprojection {
            let (flags, maybe_views) = match self.xr_session.locate_views(
                xr::ViewConfigurationType::PRIMARY_STEREO,
                xr_vsync_time,
                &self.stage_reference_space,
            ) {
                Ok(views) => views,
                Err(error) => {
                    self.swapchains[0].release_image().ok();
                    self.swapchains[1].release_image().ok();
                    return Err(error);
                }
            };

            let current_headset_views = if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
                maybe_views
            } else {
                warn!("[JUMP-DIAG] client render: locate_views ORIENTATION_VALID=false");
                vec![crate::default_view(), crate::default_view()]
            };

            output_view_params = [
                ViewParams {
                    pose: crate::from_xr_pose(current_headset_views[0].pose),
                    fov: crate::from_xr_fov(current_headset_views[0].fov),
                },
                ViewParams {
                    pose: crate::from_xr_pose(current_headset_views[1].pose),
                    fov: crate::from_xr_fov(current_headset_views[1].fov),
                },
            ];

            openxr_display_time = vsync_time;

            if self.frame_gate.presented().is_some() || has_next_frame {
                let out_q = output_view_params[0].pose.orientation;
                let hmd_q = crate::from_xr_quat(current_headset_views[0].pose.orientation);
                let hmd_step_deg = self
                    .jump_diag
                    .prev_headset_orient
                    .map_or(0.0, |prev| prev.angle_between(hmd_q).to_degrees());
                let atw_dq = (hmd_q.inverse() * out_q).normalize();
                let atw_ang_deg = hmd_q.angle_between(out_q).to_degrees();
                let (atw_yaw, atw_pitch, atw_roll) = atw_dq.to_euler(EulerRot::YXZ);
                let vsync_minus_ts_ms =
                    (vsync_time.as_nanos() as i128 - timestamp.as_nanos() as i128) as f64 / 1e6;

                if let Some(prev_out_q) = self.jump_diag.prev_output_orient {
                    let out_jump_deg = prev_out_q.angle_between(out_q).to_degrees();
                    if has_next_frame
                        && vsync_minus_ts_ms.abs() < 200.0
                        && ((out_jump_deg > 3.5 && hmd_step_deg < 0.4)
                            || (out_jump_deg > 4.0 && out_jump_deg > hmd_step_deg * 3.0))
                    {
                        let dq = (prev_out_q.inverse() * out_q).normalize();
                        let (yaw, pitch, roll) = dq.to_euler(EulerRot::YXZ);
                        warn!(
                            "[JUMP-DIAG] client render: output_pose jump {:.2} deg (pitch={:+.2} yaw={:+.2} roll={:+.2}) new_frame={} hmd_step={:.2}deg atw_pitch={:+.2}deg vsync-ts={:+.1}ms shifts={:?}",
                            out_jump_deg,
                            pitch.to_degrees(),
                            yaw.to_degrees(),
                            roll.to_degrees(),
                            has_next_frame,
                            hmd_step_deg,
                            atw_pitch.to_degrees(),
                            vsync_minus_ts_ms,
                            foveation_center_shifts,
                        );
                    }
                }
                if atw_ang_deg > 4.0
                    && hmd_step_deg < 0.35
                    && has_next_frame
                    && vsync_minus_ts_ms.abs() < 200.0
                    && self
                        .jump_diag
                        .last_atw_log
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(50))
                {
                    self.jump_diag.last_atw_log = Some(Instant::now());
                    warn!(
                        "[JUMP-DIAG] client render: ATW mismatch {:.2} deg while still (pitch={:+.2} yaw={:+.2} roll={:+.2}) new_frame={} hmd_step={:.2}deg vsync-ts={:+.1}ms",
                        atw_ang_deg,
                        atw_pitch.to_degrees(),
                        atw_yaw.to_degrees(),
                        atw_roll.to_degrees(),
                        has_next_frame,
                        hmd_step_deg,
                        vsync_minus_ts_ms,
                    );
                }
                let cur_fov = [output_view_params[0].fov, output_view_params[1].fov];
                if let Some(prev_fov) = self.jump_diag.prev_fov
                    && prev_fov != cur_fov
                {
                    warn!(
                        "[JUMP-DIAG] client render: FOV changed L={:?}->{:?} R={:?}->{:?}",
                        prev_fov[0], cur_fov[0], prev_fov[1], cur_fov[1]
                    );
                }
                match foveation_center_shifts {
                    Some(shifts) => {
                        self.jump_diag.ever_had_shifts = true;
                        if let Some(prev_shifts) = self.jump_diag.prev_shifts
                            && (shifts[0][1] - prev_shifts[0][1]).abs() > 0.45
                        {
                            warn!(
                                "[JUMP-DIAG] client render: foveation_shift_y jump {:.3} -> {:.3} new_frame={}",
                                prev_shifts[0][1], shifts[0][1], has_next_frame
                            );
                        }
                        self.jump_diag.prev_shifts = Some(shifts);
                    }
                    None if self.jump_diag.ever_had_shifts => {
                        warn!(
                            "[JUMP-DIAG] client render: foveation_shifts became None (new_frame={})",
                            has_next_frame
                        );
                    }
                    None => {}
                }
                self.jump_diag.prev_output_orient = Some(out_q);
                self.jump_diag.prev_headset_orient = Some(hmd_q);
                self.jump_diag.prev_fov = Some(cur_fov);
            }
        }

        if has_next_frame {
            self.core_context.record_compositor_start(timestamp);
        }
        let vr_head_pose = Pose {
            position: (output_view_params[0].pose.position + output_view_params[1].pose.position)
                * 0.5,
            orientation: output_view_params[0]
                .pose
                .orientation
                .slerp(output_view_params[1].pose.orientation, 0.5),
        };
        let mut passthrough_rects = overlay
            .as_ref()
            .map(|ov| ov.tick_and_take_vr_passthrough_rects(vr_head_pose, &output_view_params))
            .unwrap_or_default();
        // Never punch an alpha=0 cutout before the OpenXR passthrough layer is actually live
        // (avoids a 1-frame black flash if the user turns rapidly toward a newly woken cutout).
        if !passthrough_layer_active {
            for r in &mut passthrough_rects {
                r.cutout_weight = 0.0;
            }
            passthrough_rects.retain(|r| r.glass_weight > 1e-4 || r.outline_weight > 1e-4);
        }
        let shape_cutout =
            passthrough_layer_active && passthrough_rects.iter().any(|r| r.cutout_weight > 1e-4);
        let passthrough = self.effective_passthrough(shape_cutout);
        let flashlight_on = [
            self.flashlights_active[0].value(),
            self.flashlights_active[1].value(),
        ];
        let flashlight = if flashlight_on[0] || flashlight_on[1] {
            let grips = *self.hand_grips.lock();
            std::array::from_fn(|view_idx| {
                std::array::from_fn(|hand_idx| {
                    if flashlight_on[hand_idx] {
                        grips[hand_idx].and_then(|pose| {
                            user_facing_circle(
                                output_view_params[view_idx],
                                pose.position,
                                self.target_view_resolution,
                            )
                        })
                    } else {
                        None
                    }
                })
            })
        } else {
            [[None, None], [None, None]]
        };
        let fdm_centers_ndc = self.eye_tracked_fdm.as_mut().map(|last| {
            if let Some(centers) = graphics::get_eye_tracked_foveation_centers(&self.xr_session) {
                *last = centers;
            }
            *last
        });
        let overlay_allows_inset_quads = overlay.as_deref().is_none_or(
            crate::desktop_stream::DesktopStreamContext::allows_standalone_foveal_inset_quads,
        );
        // Use dedicated per-eye OpenXR Quads for the PyroWave 4:4:4 foveal inset when passthrough,
        // custom reprojection, and VR_PROJ-drawn overlay UI are inactive and total OpenXR layers
        // stay <= 4 on Pico 4 (`VR_PROJ + 2 inset quads + <=1 desktop panel`).
        let want_inset_quads = passthrough.is_none()
            && overlay_allows_inset_quads
            && !self.use_custom_reprojection
            && self.inset_quad_swapchains.is_some();
        let acquired_inset_quads = if want_inset_quads
            && let Some((ref mut quad_scs, ref quad_imgs, quad_size)) = self.inset_quad_swapchains
        {
            match graphics::acquire_swapchain_image(&mut quad_scs[0]) {
                Ok(idx_l) => match graphics::acquire_swapchain_image(&mut quad_scs[1]) {
                    Ok(idx_r) => Some((
                        [quad_imgs[0][idx_l as usize], quad_imgs[1][idx_r as usize]],
                        quad_size,
                    )),
                    Err(e) => {
                        quad_scs[0].release_image().ok();
                        warn!("Failed to acquire right foveal inset quad image: {e:?}");
                        None
                    }
                },
                Err(e) => {
                    warn!("Failed to acquire left foveal inset quad image: {e:?}");
                    None
                }
            }
        } else {
            None
        };
        let mut tone_params = self
            .config
            .client_tone_mapping
            .as_ref()
            .map_or([0.0; 4], |cfg| {
                [
                    cfg.toe_strength,
                    cfg.shoulder_strength,
                    if cfg.dither { 1.0 } else { 0.0 },
                    0.0,
                ]
            });
        tone_params[3] = frame_metadata.transport_toe_k;
        let eigengrau_params = self
            .config
            .client_tone_mapping
            .as_ref()
            .map_or([0.0; 4], |cfg| {
                [
                    cfg.eigengrau_strength,
                    cfg.eigengrau_ceiling,
                    cfg.eigengrau_chroma,
                    cfg.eigengrau_grain_size,
                ]
            });
        let rendered_inset_quad_uvs = self.renderer.render(
            frames,
            per_eye,
            foveal_inset,
            [
                StreamViewParams {
                    swapchain_index: left_swapchain_idx,
                    input_view_params: input_view_params[0],
                    output_view_params: output_view_params[0],
                },
                StreamViewParams {
                    swapchain_index: right_swapchain_idx,
                    input_view_params: input_view_params[1],
                    output_view_params: output_view_params[1],
                },
            ],
            passthrough.as_ref(),
            flashlight,
            foveation_center_shifts.map(|centers| centers.map(Vec2::from_array)),
            fdm_centers_ndc,
            acquired_inset_quads,
            tone_params,
            eigengrau_params,
            &passthrough_rects,
            &output_view_params,
        );
        if acquired_inset_quads.is_some()
            && let Some((ref mut quad_scs, _, _)) = self.inset_quad_swapchains
        {
            let _ = quad_scs[0].release_image();
            let _ = quad_scs[1].release_image();
        }
        if has_next_frame {
            self.frame_gate.commit();
            if let Some(pipeline) = &mut self.foveal_inset {
                pipeline.slot.discard_through(timestamp);
            }
            self.last_good_video_frame_metadata = frame_metadata;
            self.game_fps_frames = self.game_fps_frames.saturating_add(1);
        }
        let game_fps_elapsed = self.game_fps_window.elapsed();
        if game_fps_elapsed >= Duration::from_secs(1) {
            self.game_fps =
                (self.game_fps_frames as f32 / game_fps_elapsed.as_secs_f32()).round() as u32;
            self.game_fps_frames = 0;
            self.game_fps_window = Instant::now();
        }
        if let Some(overlay) = overlay.as_deref() {
            overlay.set_live_fps(self.game_fps);
        }
        if per_eye {
            self.per_eye_report.record(
                &self.core_context,
                self.frame_gate.presented(),
                has_next_frame,
                self.frame_gate.has_unpaired_candidate(),
            );
        }
        if let Some(pipeline) = &mut self.foveal_inset {
            pipeline
                .report
                .record(foveal_inset_outcome, &pipeline.decodes);
        }

        let overlay_frame = if let Some(overlay) = overlay
            && overlay.should_render_overlay()
        {
            let targets = [
                balvr_graphics::PanelSwapchainImage {
                    color_image: self.swapchain_images[0][left_swapchain_idx as usize].color_image,
                    foveation_image: 0,
                    foveation_size: UVec2::ZERO,
                },
                balvr_graphics::PanelSwapchainImage {
                    color_image: self.swapchain_images[1][right_swapchain_idx as usize].color_image,
                    foveation_image: 0,
                    foveation_size: UVec2::ZERO,
                },
            ];
            Some(overlay.render_into_vr_targets(
                targets,
                self.target_view_resolution,
                output_view_params,
                vsync_time,
            )?)
        } else {
            None
        };

        let left_release = self.swapchains[0].release_image();
        let right_release = self.swapchains[1].release_image();
        left_release?;
        right_release?;

        // Defer `report_submit` (which acquires SharedWriter::writer + synchronous TCP write_all)
        // until after `xrEndFrame()` so the -16 render thread never contends with 270-360 Hz input
        // or mic threads inside `[xrBeginFrame, xrEndFrame]`.
        self.pending_submit_report = if has_next_frame
            && let Some(xr_now) = crate::xr_runtime_now(self.xr_session.instance())
        {
            Some((
                timestamp,
                vsync_time.saturating_sub(Duration::from_nanos(xr_now.as_nanos() as u64)),
            ))
        } else {
            None
        };

        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: self.target_view_resolution.x as _,
                height: self.target_view_resolution.y as _,
            },
        };

        let clientside_post_processing = self
            .xr_session
            .instance()
            .exts()
            .fb_composition_layer_settings
            .and(self.config.clientside_post_processing.clone());

        let layer = ProjectionLayerBuilder::new(
            &self.stage_reference_space,
            [
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[0].pose))
                    .fov(crate::to_xr_fov(output_view_params[0].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[0])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[1].pose))
                    .fov(crate::to_xr_fov(output_view_params[1].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[1])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
            ],
            self.effective_passthrough(shape_cutout)
                .map(|mode| ProjectionLayerAlphaConfig {
                    premultiplied: matches!(
                        mode,
                        PassthroughMode::Blend {
                            premultiplied_alpha: true,
                            ..
                        } | PassthroughMode::RgbChromaKey(_)
                            | PassthroughMode::HsvChromaKey(_)
                    ),
                }),
            clientside_post_processing,
        );

        let inset_quad_layers = if let (Some(quad_uvs), Some((quad_scs, _, quad_size))) =
            (rendered_inset_quad_uvs, &self.inset_quad_swapchains)
        {
            const QUAD_DEPTH_M: f32 = 10.0;
            let quad_rect = xr::Rect2Di {
                offset: xr::Offset2Di { x: 0, y: 0 },
                extent: xr::Extent2Di {
                    width: *quad_size as i32,
                    height: *quad_size as i32,
                },
            };
            let build_eye_quad = |eye: usize| {
                let vp = output_view_params[eye];
                let [u0, v0, u1, v1] = quad_uvs[eye];
                let tan_l = vp.fov.left.tan();
                let tan_r = vp.fov.right.tan();
                let tan_u = vp.fov.up.tan();
                let tan_d = vp.fov.down.tan();
                let x0 = QUAD_DEPTH_M * (tan_l + (tan_r - tan_l) * u0);
                let x1 = QUAD_DEPTH_M * (tan_l + (tan_r - tan_l) * u1);
                let y0 = QUAD_DEPTH_M * (tan_u + (tan_d - tan_u) * v0);
                let y1 = QUAD_DEPTH_M * (tan_u + (tan_d - tan_u) * v1);
                let local_center = Vec3::new(0.5 * (x0 + x1), 0.5 * (y0 + y1), -QUAD_DEPTH_M);
                let world_pose = Pose {
                    position: vp.pose.position + vp.pose.orientation * local_center,
                    orientation: vp.pose.orientation,
                };
                xr::CompositionLayerQuad::new()
                    .layer_flags(
                        xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA
                            | xr::CompositionLayerFlags::UNPREMULTIPLIED_ALPHA,
                    )
                    .space(&self.stage_reference_space)
                    .eye_visibility(if eye == 0 {
                        xr::EyeVisibility::LEFT
                    } else {
                        xr::EyeVisibility::RIGHT
                    })
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&quad_scs[eye])
                            .image_array_index(0)
                            .image_rect(quad_rect),
                    )
                    .pose(crate::to_xr_pose(world_pose))
                    .size(xr::Extent2Df {
                        width: (x1 - x0).abs().max(1e-4),
                        height: (y0 - y1).abs().max(1e-4),
                    })
            };
            Some([build_eye_quad(0), build_eye_quad(1)])
        } else {
            None
        };

        Ok((layer, inset_quad_layers, overlay_frame, openxr_display_time))
    }
}

/// Refresh rate used when the negotiated value is outside the range that can pace input.
const FALLBACK_REFRESH_RATE: f32 = 72.0;

pub(crate) fn valid_refresh_rate(rate: f32) -> bool {
    // Neither a sub-Hz display nor a display above 1000 Hz is supported.
    (1.0..=1000.0).contains(&rate)
}

/// The display frame interval for `refresh_rate` (`f32` bits). The initial rate comes from the
/// negotiated config unvalidated, and `Duration::from_secs_f32` panics on infinity.
pub(crate) fn input_frame_interval(refresh_rate: &AtomicU32) -> Duration {
    let rate = f32::from_bits(refresh_rate.load(Ordering::Relaxed));
    let rate = if valid_refresh_rate(rate) {
        rate
    } else {
        FALLBACK_REFRESH_RATE
    };
    Duration::from_secs_f32(1.0 / rate)
}

/// Advances the input loop's pacing deadline by a third of a frame. A deadline left behind by a
/// stall restarts from now instead of running unthrottled until it catches up.
pub(crate) fn sleep_until_next_input_poll(deadline: &mut Instant, frame_interval: Duration) {
    *deadline = (*deadline + frame_interval / 3).max(Instant::now());
    thread::sleep(deadline.saturating_duration_since(Instant::now()));
}

fn stream_input_loop(
    core_ctx: &ClientCoreContext,
    xr_session: xr::Session<xr::Vulkan>,
    interaction_ctx: &RwLock<InteractionContext>,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    refresh_rate: Arc<AtomicU32>,
    running: Arc<RelaxedAtomic>,
    flashlights_active: [Arc<RelaxedAtomic>; 2],
    hand_grips: Arc<Mutex<[Option<Pose>; 2]>>,
) {
    let mut last_controller_poses = [Pose::IDENTITY; 2];
    let mut last_palm_poses = [Pose::IDENTITY; 2];
    let mut last_view_params = [ViewParams::DUMMY; 2];
    let mut chord_gate = crate::capture_button::ChordGate::new();
    let mut prev_head_orient: Option<(Duration, Quat)> = None;
    let mut last_input_jump_log: Option<Instant> = None;
    let mut tick_count: u32 = 0;
    // Reused across 270-360 Hz tracking ticks to avoid per-tick Vec allocations.
    let mut tracking_data = TrackingData {
        poll_timestamp: Duration::ZERO,
        device_motions: Vec::with_capacity(16),
        hand_skeletons: [None, None],
        face: Default::default(),
        body: None,
    };
    let mut button_entries = Vec::with_capacity(16);

    let mut deadline = Instant::now();
    while running.value() {
        let frame_interval = input_frame_interval(&refresh_rate);
        let check_ipd = tick_count == 0 || tick_count.is_multiple_of(27);
        tick_count = tick_count.wrapping_add(1);
        let int_ctx_lock = interaction_ctx.read();
        // Streaming related inputs are updated here. Make sure every input poll is done in this
        // thread
        if let Err(e) = xr_session.sync_actions(&[(&int_ctx_lock.action_set).into()]) {
            // SESSION_NOT_FOCUSED while the session is still running used to
            // exit this thread permanently, so tracking never resumed.
            error!("Cannot sync actions: {e}");
            drop(int_ctx_lock);
            thread::sleep(frame_interval);
            continue;
        }

        let Some(now) = crate::xr_runtime_now(xr_session.instance()).map(crate::from_xr_time)
        else {
            error!("Cannot poll tracking: invalid time");
            drop(int_ctx_lock);
            thread::sleep(frame_interval);
            continue;
        };
        let int_ctx = &*int_ctx_lock;

        let target_time = now + core_ctx.get_total_prediction_offset();

        let Some((head_motion, local_views)) = interaction::get_head_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            view_reference_space,
            now,
            &last_view_params,
            check_ipd,
        ) else {
            // Tracking is routinely invalid (headset off, tracking lost): keep pacing.
            drop(int_ctx_lock);
            sleep_until_next_input_poll(&mut deadline, frame_interval);
            continue;
        };

        if let Some((prev_now, prev_q)) = prev_head_orient {
            let ang_deg = prev_q
                .angle_between(head_motion.pose.orientation)
                .to_degrees();
            let vel_deg_s = head_motion.angular_velocity.length().to_degrees();
            let dt_ms = now.saturating_sub(prev_now).as_secs_f64() * 1000.0;
            if dt_ms < 20.0
                && (ang_deg > 3.5 || (vel_deg_s > 90.0 && ang_deg < 0.20))
                && last_input_jump_log.is_none_or(|t| t.elapsed() >= Duration::from_millis(50))
            {
                last_input_jump_log = Some(Instant::now());
                let dq = (prev_q.inverse() * head_motion.pose.orientation).normalize();
                let (yaw, pitch, roll) = dq.to_euler(EulerRot::YXZ);
                warn!(
                    "[JUMP-DIAG] client input: head step={:.2}deg (pitch={:+.2} yaw={:+.2} roll={:+.2}) dt={:.1}ms ang_vel=({:+.1},{:+.1},{:+.1})deg/s",
                    ang_deg,
                    pitch.to_degrees(),
                    yaw.to_degrees(),
                    roll.to_degrees(),
                    dt_ms,
                    head_motion.angular_velocity.x.to_degrees(),
                    head_motion.angular_velocity.y.to_degrees(),
                    head_motion.angular_velocity.z.to_degrees(),
                );
            }
        }
        prev_head_orient = Some((now, head_motion.pose.orientation));

        if let Some(views) = local_views {
            warn!(
                "[JUMP-DIAG] client input: LocalViewParams updated L_fov={:?} R_fov={:?}",
                views[0].fov, views[1].fov
            );
            core_ctx.send_view_params(views);
            last_view_params = views;
        }

        let device_motions = &mut tracking_data.device_motions;
        device_motions.clear();

        device_motions.push((*HEAD_ID, head_motion));

        let multimodal_enabled = int_ctx.multimodal_hands_enabled();
        let skip_skeleton_if_grip = !multimodal_enabled;
        let left_hand_data = crate::interaction::get_hand_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            now,
            &int_ctx.hands_interaction[0],
            &mut last_controller_poses[0],
            &mut last_palm_poses[0],
            skip_skeleton_if_grip,
        );
        let right_hand_data = crate::interaction::get_hand_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            now,
            &int_ctx.hands_interaction[1],
            &mut last_controller_poses[1],
            &mut last_palm_poses[1],
            skip_skeleton_if_grip,
        );

        if flashlights_active[0].value() || flashlights_active[1].value() {
            let mut grips = hand_grips.lock();
            if flashlights_active[0].value() {
                grips[0] = left_hand_data
                    .grip_motion
                    .as_ref()
                    .map(|_| last_controller_poses[0]);
            }
            if flashlights_active[1].value() {
                grips[1] = right_hand_data
                    .grip_motion
                    .as_ref()
                    .map(|_| last_controller_poses[1]);
            }
        }
        crate::capture_button::set_left_trigger_down(interaction::trigger_pulled(
            &xr_session,
            &int_ctx.button_actions,
            false,
        ));
        crate::capture_button::set_right_trigger_down(interaction::right_trigger_pulled(
            &xr_session,
            &int_ctx.button_actions,
        ));
        crate::capture_button::set_primary_button_down(interaction::any_primary_clicked(
            &xr_session,
            &int_ctx.button_actions,
        ));
        crate::capture_button::set_secondary_button_down(interaction::any_secondary_clicked(
            &xr_session,
            &int_ctx.button_actions,
        ));
        crate::capture_button::set_grip_button_down(interaction::any_grip_squeezed(
            &xr_session,
            &int_ctx.button_actions,
        ));

        // Note: When multimodal input is enabled, we are sure that when free hands are used
        // (not holding controllers) the controller data is None.
        if (multimodal_enabled || left_hand_data.skeleton_joints.is_none())
            && let Some(motion) = left_hand_data.grip_motion
        {
            device_motions.push((*HAND_LEFT_ID, motion));
            if let Some(raw_grip) = left_hand_data.raw_grip_motion {
                device_motions.push((*HAND_LEFT_OPENXR_GRIP_ID, raw_grip));
            }
            if let Some(raw_aim) = left_hand_data.raw_aim_motion {
                device_motions.push((*HAND_LEFT_OPENXR_AIM_ID, raw_aim));
            }
        }
        if (multimodal_enabled || right_hand_data.skeleton_joints.is_none())
            && let Some(motion) = right_hand_data.grip_motion
        {
            device_motions.push((*HAND_RIGHT_ID, motion));
            if let Some(raw_grip) = right_hand_data.raw_grip_motion {
                device_motions.push((*HAND_RIGHT_OPENXR_GRIP_ID, raw_grip));
            }
            if let Some(raw_aim) = right_hand_data.raw_aim_motion {
                device_motions.push((*HAND_RIGHT_OPENXR_AIM_ID, raw_aim));
            }
        }

        if multimodal_enabled && let Some(detached_controller) = left_hand_data.detached_grip_motion
        {
            device_motions.push((*DETACHED_CONTROLLER_LEFT_ID, detached_controller));
        }
        if multimodal_enabled
            && let Some(detached_controller) = right_hand_data.detached_grip_motion
        {
            device_motions.push((*DETACHED_CONTROLLER_RIGHT_ID, detached_controller));
        }

        let face = interaction::get_face_data(
            &xr_session,
            core_ctx.platform(),
            &int_ctx.face_sources,
            stage_reference_space,
            view_reference_space,
            head_motion.pose.orientation,
            last_view_params.map(|view| view.pose.position),
            now,
        );

        let body = int_ctx
            .body_source
            .as_ref()
            .and_then(|source| interaction::get_body_skeleton(source, stage_reference_space, now));

        if let Some(source) = &int_ctx.body_source {
            interaction::append_bd_motion_trackers(source, now, device_motions);
        }

        interaction::update_buttons_into(&xr_session, &int_ctx.button_actions, &mut button_entries);
        drop(int_ctx_lock);

        // Even though the server is already adding the motion-to-photon latency, here we use
        // target_time as the poll_timestamp to compensate for the fact that video frames are sent
        // with the poll timestamp instead of the vsync time. This is to ensure correctness when
        // submitting frames to OpenXR. This won't cause any desync with the server because no time
        // sync step is performed between client and server.
        tracking_data.poll_timestamp = target_time;
        tracking_data.hand_skeletons = [
            left_hand_data.skeleton_joints,
            right_hand_data.skeleton_joints,
        ];
        tracking_data.face = face;
        tracking_data.body = body;
        core_ctx.send_tracking(&tracking_data);

        chord_gate.filter_in_place(
            crate::capture_button::is_held() || crate::capture_button::overlay_input_captured(),
            &mut button_entries,
        );
        if !button_entries.is_empty() {
            let to_send = button_entries.drain(..).collect();
            core_ctx.send_buttons(to_send);
        }

        sleep_until_next_input_poll(&mut deadline, frame_interval);
    }
}

const FLASHLIGHT_RADIUS_M: f32 = 0.10;
const FLASHLIGHT_OFFSET_M: f32 = 0.08;
const FLASHLIGHT_FEATHER_M: f32 = 0.015;

/// A screen-space circle at the hand, pulled slightly toward the eye so it sits in front of the
/// grip and always faces the user. `None` when the hand is behind the eye or in the face.
pub(crate) fn user_facing_circle(
    eye: ViewParams,
    hand: Vec3,
    view_size: UVec2,
) -> Option<FlashlightHole> {
    if view_size.x == 0 || view_size.y == 0 {
        return None;
    }
    let to_eye = eye.pose.position - hand;
    let distance = to_eye.length();
    if distance < 0.15 {
        return None;
    }
    let center = hand + to_eye / distance * FLASHLIGHT_OFFSET_M.min(distance * 0.35);
    let view = Mat4::from_rotation_translation(eye.pose.orientation, eye.pose.position)
        .inverse()
        .transform_point3(center);
    let forward = -view.z;
    if forward < 0.05 {
        return None;
    }
    let tan_l = eye.fov.left.tan();
    let tan_r = eye.fov.right.tan();
    let tan_u = eye.fov.up.tan();
    let tan_d = eye.fov.down.tan();
    let x_span = tan_r - tan_l;
    let y_span = tan_u - tan_d;
    if x_span.abs() < 1e-4 || y_span.abs() < 1e-4 {
        return None;
    }
    let ndc_x = ((view.x / forward) - tan_l) / x_span * 2.0 - 1.0;
    let ndc_y = ((view.y / forward) - tan_d) / y_span * 2.0 - 1.0;
    let width = view_size.x as f32;
    let height = view_size.y as f32;
    let focal_y = height / y_span;
    // On Vulkan, `@builtin(position).y` is 0 at the top of the eye (`ndc_y = +1`).
    Some(FlashlightHole {
        center_px: Vec2::new((ndc_x * 0.5 + 0.5) * width, (0.5 - ndc_y * 0.5) * height),
        radius_px: focal_y * (FLASHLIGHT_RADIUS_M / forward),
        feather_px: focal_y * (FLASHLIGHT_FEATHER_M / forward),
    })
}

#[cfg(test)]
mod flashlight_tests {
    use super::*;
    use balvr_common::{Fov, Pose};

    fn eye_at_origin() -> ViewParams {
        ViewParams {
            pose: Pose::IDENTITY,
            fov: Fov {
                left: -0.8,
                right: 0.8,
                up: 0.8,
                down: -0.8,
            },
        }
    }

    #[test]
    fn circle_sits_on_a_hand_in_front_and_hides_behind() {
        let size = UVec2::new(2000, 2000);
        let ahead = user_facing_circle(eye_at_origin(), Vec3::new(0.0, 0.0, -1.0), size).unwrap();
        assert!((ahead.center_px.x - 1000.0).abs() < 2.0);
        assert!((ahead.center_px.y - 1000.0).abs() < 2.0);
        assert!(ahead.radius_px > 50.0);

        let right = user_facing_circle(eye_at_origin(), Vec3::new(0.25, 0.0, -1.0), size).unwrap();
        assert!(right.center_px.x > ahead.center_px.x);

        let above = user_facing_circle(eye_at_origin(), Vec3::new(0.0, 0.25, -1.0), size).unwrap();
        assert!(above.center_px.y < ahead.center_px.y);

        let far = user_facing_circle(eye_at_origin(), Vec3::new(0.0, 0.0, -2.0), size).unwrap();
        assert!(far.radius_px < ahead.radius_px);

        assert!(user_facing_circle(eye_at_origin(), Vec3::new(0.0, 0.0, 1.0), size).is_none());
    }
}

#[cfg(test)]
mod input_pacing_tests {
    use super::*;

    #[test]
    fn negotiated_rate_cannot_disable_input_pacing() {
        let interval = |rate: f32| input_frame_interval(&AtomicU32::new(rate.to_bits()));
        for rate in [0.0, f32::MIN_POSITIVE, f32::MAX, f32::NAN, f32::INFINITY] {
            assert_eq!(interval(rate), interval(72.0));
        }
        assert!(interval(120.0) < interval(72.0));
    }

    #[test]
    fn frame_wakeup_returns_immediately_when_notified_before_wait() {
        let wakeup = FrameWakeup::default();
        let seen = wakeup.generation();
        wakeup.notify();
        let start = Instant::now();
        wakeup.wait_since(seen, start + Duration::from_secs(1));
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn frame_wakeup_wakes_blocked_waiter_promptly() {
        let wakeup = Arc::new(FrameWakeup::default());
        let seen = wakeup.generation();
        let notifier = Arc::clone(&wakeup);
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            notifier.notify();
        });
        let start = Instant::now();
        wakeup.wait_since(seen, start + Duration::from_secs(1));
        handle.join().unwrap();
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn late_latch_delay_leaves_render_headroom_across_refresh_rates() {
        let at_90 = late_latch_delay(Duration::from_micros(11_111), None).unwrap();
        assert!(at_90 >= Duration::from_millis(4) && at_90 <= Duration::from_micros(4_200));

        let at_120 = late_latch_delay(Duration::from_micros(8_333), None).unwrap();
        assert!(at_120 >= Duration::from_micros(1_200) && at_120 <= Duration::from_micros(1_500));

        let at_72 = late_latch_delay(Duration::from_micros(13_889), None).unwrap();
        assert!(at_72 >= Duration::from_micros(5_400) && at_72 <= Duration::from_micros(5_700));

        // Small inset (<= 256 px) uses 6.2 ms headroom, 0.40 cap (~4.44 ms at 90 Hz);
        // medium/large inset (257..=640 px) uses 7.4 ms headroom, 0.35 cap (~3.71 ms at 90 Hz,
        // ~0.93 ms at 120 Hz, ~4.86 ms at 72 Hz); > 640 px (768 px) disables it.
        let inset_90 = late_latch_delay(Duration::from_micros(11_111), Some(224)).unwrap();
        assert!(
            inset_90 >= Duration::from_micros(4_400) && inset_90 <= Duration::from_micros(4_500)
        );

        let inset_320_90 = late_latch_delay(Duration::from_micros(11_111), Some(320)).unwrap();
        assert!(
            inset_320_90 >= Duration::from_micros(3_650)
                && inset_320_90 <= Duration::from_micros(3_750)
        );
        let inset_320_120 = late_latch_delay(Duration::from_micros(8_333), Some(320)).unwrap();
        assert!(
            inset_320_120 >= Duration::from_micros(900)
                && inset_320_120 <= Duration::from_micros(1_000)
        );
        let inset_320_72 = late_latch_delay(Duration::from_micros(13_889), Some(320)).unwrap();
        assert!(
            inset_320_72 >= Duration::from_micros(4_800)
                && inset_320_72 <= Duration::from_micros(4_900)
        );

        assert!(late_latch_delay(Duration::from_micros(11_111), Some(768)).is_none());
    }

    #[test]
    fn frame_poll_timeout_preserves_single_vsync_headroom() {
        for interval_us in [13_889_u64, 11_111, 8_333] {
            let interval = Duration::from_micros(interval_us);
            let poll = frame_poll_timeout(interval);
            let latch = late_latch_delay(interval, None).unwrap();
            assert!(
                poll >= latch,
                "poll ({poll:?}) must be >= late_latch ({latch:?}) at {interval:?}"
            );
            if interval >= Duration::from_millis(10) {
                assert!(
                    interval - poll >= POLL_RENDER_HEADROOM,
                    "remaining headroom {:?} < {:?}",
                    interval - poll,
                    POLL_RENDER_HEADROOM
                );
            }
        }
    }

    #[test]
    fn unpaired_poll_timeout_grants_grace_while_preserving_render_headroom() {
        for interval_us in [13_889_u64, 11_111, 8_333, 6_944] {
            let interval = Duration::from_micros(interval_us);
            let base = frame_poll_timeout(interval);
            let unpaired = frame_poll_unpaired_timeout(interval);
            assert!(unpaired >= base);
            assert!(unpaired <= base + POLL_UNPAIRED_GRACE);
            assert!(
                interval - unpaired >= POLL_UNPAIRED_MIN_RENDER_HEADROOM,
                "unpaired headroom {:?} < {:?} at {interval:?}",
                interval - unpaired,
                POLL_UNPAIRED_MIN_RENDER_HEADROOM
            );
        }
        // At 90 Hz (11.11 ms), full 2.0 ms grace applies (5.11 ms -> 7.11 ms, leaving 4.0 ms).
        let at_90 = frame_poll_unpaired_timeout(Duration::from_micros(11_111));
        assert_eq!(at_90, Duration::from_micros(7_111));
    }
}
