use super::{
    DecodedFrame, GraphicsContext, MAX_PUSH_CONSTANTS_SIZE, PanelSwapchainImage,
    ahb::{AhbLayoutKey, PreparedImport},
    desktop::{InlinePassthroughRectPipelines, PassthroughRectDraw, eye_view_projection},
    staging::{FovealInset, StagingRenderer, picture_scale_from_size},
    vk_util::{
        DynamicUboRing, FRAME_RING, StagedOptimalFdmImage, as_bytes, cmd_image_barrier,
        consume_sync_fd_into_semaphore, create_fdm_image_view_2d, create_image_2d,
        create_image_view_2d, create_linear_clamp_sampler, create_shader_module, main_entry_name,
    },
};
use ash::vk::{self, Handle as _};
use balvr_common::{
    BalvrFoveatedEncodingParams, ViewParams,
    glam::{Mat4, UVec2, Vec2, Vec3, Vec4},
};
use balvr_session::{PassthroughMode, UpscalingConfig};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    mem,
    rc::Rc,
    time::{Duration, Instant},
};

pub(crate) const FOVEATION_EYE_UNIFORM_VEC4_COUNT: usize = 5;
pub(crate) const FOVEATION_UNIFORM_VEC4_COUNT: usize = 1 + FOVEATION_EYE_UNIFORM_VEC4_COUNT * 2;
const FOVEATION_UNIFORM_SIZE: usize = FOVEATION_UNIFORM_VEC4_COUNT * mem::size_of::<Vec4>();

const STREAM_DIRECT_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/stream_direct_vertex.vert.spv"));
const STREAM_DIRECT_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/stream_direct_fragment.frag.spv"));
const STREAM_DIRECT_INSET_FRAG_SPV: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/stream_direct_inset_fragment.frag.spv"
));
const STREAM_STAGED_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/stream_staged_vertex.vert.spv"));
const STREAM_STAGED_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/stream_staged_fragment.frag.spv"));

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum DirectPassthroughSpec {
    NoneOrBlend,
    RgbChromaKey,
    HsvChromaKey,
    Flashlight,
}

impl DirectPassthroughSpec {
    fn to_spec_constants(self) -> (u32, u32) {
        match self {
            Self::NoneOrBlend => (0, 0),
            Self::RgbChromaKey => (1, 0),
            Self::HsvChromaKey => (2, 0),
            Self::Flashlight => (0, 1),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DirectMainSpec {
    per_eye: u32,
    enable_ffe: u32,
    srgb_to_linear: u32,
    encoding_gamma: u32,
    ycbcr_identity: u32,
    ten_bit_yuv: u32,
    fix_limited_range: u32,
    passthrough: DirectPassthroughSpec,
    poly_transfer: u32,
    tone_shaping: u32,
    dither: u32,
    poly_dark_cubic: u32,
    eigengrau: u32,
    inv_transport_toe: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum InsetBlendMode {
    StandaloneQuad,
    BlendedOverMain { opaque_cutout: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DirectInsetSpec {
    enable_ffe: u32,
    srgb_to_linear: u32,
    encoding_gamma: u32,
    poly_transfer: u32,
    tone_shaping: u32,
    dither: u32,
    eigengrau: u32,
    blend_mode: InsetBlendMode,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct DirectFfeEye {
    pub(crate) bounds: [f32; 4],
    pub(crate) center: [f32; 4],
    pub(crate) left_arg: [f32; 4],
    pub(crate) left_out: [f32; 4],
    pub(crate) right_arg: [f32; 4],
    pub(crate) right_out: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DirectStreamUniforms {
    reprojection_transform: [f32; 16],
    ffe_bounds: [f32; 4],
    ffe_center: [f32; 4],
    ffe_left_arg: [f32; 4],
    ffe_left_out: [f32; 4],
    ffe_right_arg: [f32; 4],
    ffe_right_out: [f32; 4],
    transfer_poly_0: [f32; 4],
    transfer_poly_1: [f32; 4],
    ck_channel0: [f32; 4],
    ck_channel1: [f32; 4],
    ck_channel2: [f32; 4],
    main_and_inset_scale: [f32; 4],
    inset_rect: [f32; 4],
    inset_params: [f32; 4],
    quad_uv_rect: [f32; 4],
    meta: [u32; 4],
    tone_params: [f32; 4],
    eigengrau_params: [f32; 4],
}

const _: () = assert!(mem::size_of::<DirectStreamUniforms>() == 352);

pub struct StreamViewParams {
    pub swapchain_index: u32,
    pub input_view_params: ViewParams,
    pub output_view_params: ViewParams,
}

/// A round passthrough hole in one eye's framebuffer. The center is in pixels,
/// origin top-left, matching `@builtin(position)`.
#[derive(Clone, Copy, Debug)]
pub struct FlashlightHole {
    pub center_px: Vec2,
    pub radius_px: f32,
    pub feather_px: f32,
}

/// Returns true when `StreamRenderer` will use the single-pass zero-copy native Vulkan path
/// (which supports `XR_FB_foveation_vulkan` fragment density map attachments). SGSR upscaling
/// (`textureGather`) and Chroma 4:2:0 preview (`texelFetch`) cannot sample `VkSamplerYcbcrConversion`
/// images directly under the Vulkan spec, so they use the two-pass staged native Vulkan path.
pub fn stream_uses_direct_vulkan(
    upscaling: &Option<UpscalingConfig>,
    chroma_420_preview: bool,
) -> bool {
    upscaling.is_none() && !chroma_420_preview
}

pub struct StreamRenderer {
    backend: StreamBackend,
}

enum StreamBackend {
    Direct(Box<DirectStreamBackend>),
    Staged(Box<StagedStreamBackend>),
}

impl StreamRenderer {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        context: Rc<GraphicsContext>,
        base_view_resolution: UVec2,
        target_view_resolution: UVec2,
        swapchain_images: [Vec<PanelSwapchainImage>; 2],
        target_format: i64,
        foveated_encoding: Option<BalvrFoveatedEncodingParams>,
        enable_srgb_correction: bool,
        fix_limited_range: bool,
        ten_bit: bool,
        encoding_gamma: f32,
        upscaling: Option<UpscalingConfig>,
        chroma_420_preview: bool,
        app_fdm_level: Option<u8>,
    ) -> Self {
        if stream_uses_direct_vulkan(&upscaling, chroma_420_preview) {
            Self {
                backend: StreamBackend::Direct(Box::new(DirectStreamBackend::new(
                    context,
                    base_view_resolution,
                    target_view_resolution,
                    swapchain_images,
                    target_format,
                    foveated_encoding,
                    enable_srgb_correction,
                    fix_limited_range,
                    ten_bit,
                    encoding_gamma,
                    app_fdm_level,
                ))),
            }
        } else {
            let swapchain_textures =
                swapchain_images.map(|imgs| imgs.into_iter().map(|img| img.color_image).collect());
            Self {
                backend: StreamBackend::Staged(Box::new(StagedStreamBackend::new(
                    context,
                    base_view_resolution,
                    target_view_resolution,
                    swapchain_textures,
                    target_format,
                    foveated_encoding,
                    enable_srgb_correction,
                    fix_limited_range,
                    ten_bit,
                    encoding_gamma,
                    upscaling,
                    chroma_420_preview,
                ))),
            }
        }
    }

    /// Hide the retained stereo image until the next complete frame arrives.
    ///
    /// Subsequent renders clear both output views black until a complete frame arrives.
    pub fn reset_frame(&self) {
        match &self.backend {
            StreamBackend::Direct(d) => d.reset_frame(),
            StreamBackend::Staged(s) => s.reset_frame(),
        }
    }

    /// Runtime foveation centers must already be encoder-aligned. `None` uses the negotiated centers.
    /// Only complete stereo input replaces the retained frame: both frames for `per_eye`, or frame 0
    /// otherwise. Partial input and `[None, None]` reuse the previous complete image.
    /// Until a complete image arrives (including after `reset_frame`), both views are black.
    /// `foveal_inset` is drawn only together with a complete image of the same frame.
    #[expect(clippy::too_many_arguments)]
    pub fn render(
        &self,
        frames: [Option<DecodedFrame>; 2],
        per_eye: bool,
        foveal_inset: Option<FovealInset>,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        flashlight: [[Option<FlashlightHole>; 2]; 2],
        foveation_center_shifts: Option<[Vec2; 2]>,
        fdm_centers_ndc: Option<[Vec2; 2]>,
        inset_quad_targets: Option<([u64; 2], u32)>,
        tone_params: [f32; 4],
        eigengrau_params: [f32; 4],
        passthrough_rects: &[PassthroughRectDraw],
        eye_views: &[ViewParams; 2],
    ) -> Option<[[f32; 4]; 2]> {
        match &self.backend {
            StreamBackend::Direct(d) => d.render(
                frames,
                per_eye,
                foveal_inset,
                view_params,
                passthrough,
                flashlight,
                foveation_center_shifts,
                fdm_centers_ndc,
                inset_quad_targets,
                tone_params,
                eigengrau_params,
                passthrough_rects,
                eye_views,
            ),
            StreamBackend::Staged(s) => {
                s.render(
                    frames,
                    per_eye,
                    foveal_inset,
                    view_params,
                    passthrough,
                    flashlight,
                    foveation_center_shifts,
                    fdm_centers_ndc,
                    tone_params[3],
                    passthrough_rects,
                    eye_views,
                );
                None
            }
        }
    }
}

// ============================================================================
// Single-pass zero-copy native Vulkan stream renderer (+ XR_FB_foveation_vulkan)
// ============================================================================

#[derive(Debug)]
struct DirectEyeSlot {
    color_view: vk::ImageView,
    /// Single-attachment (`color_view`) framebuffer for `render_pass_plain` /
    /// `render_pass_plain_noclear`. Also used for clear-only frames (before the first video frame
    /// arrives) so we never submit a 0-draw FDM render pass — Adreno 650's `vulkan.kona.so`
    /// dereferences `NULL + 0x10` in `vkEndCommandBuffer` when an FDM render pass has an empty
    /// draw list.
    plain_framebuffer: vk::Framebuffer,
}

#[derive(Debug)]
struct DirectEyeTarget {
    render_pass_plain: vk::RenderPass,
    render_pass_plain_noclear: vk::RenderPass,
    slots: Vec<DirectEyeSlot>,
}

#[derive(Debug, Clone, Copy)]
struct FdmRenderPasses {
    clear: vk::RenderPass,
    noclear: vk::RenderPass,
}

#[derive(Debug)]
struct RuntimeFdmSlot {
    fdm_view: vk::ImageView,
    fdm_framebuffer: vk::Framebuffer,
}

#[derive(Clone, Copy)]
struct UploadedFdmKey {
    center: Vec2,
    standalone_quad: bool,
    effective_level: u8,
    cutout_hash: u64,
}

struct AppFdmState {
    level: u8,
    images: [[StagedOptimalFdmImage; FRAME_RING]; 2],
    framebuffers: [Vec<[vk::Framebuffer; FRAME_RING]>; 2],
    /// Last uploaded gaze center UV and standalone-quad flag per `(eye, ring_slot)` so
    /// stationary/fixed FDM skips redundant staging fills, DMA copies, and barriers.
    uploaded: [[Option<UploadedFdmKey>; FRAME_RING]; 2],
    logged_dynamic_update: bool,
}

enum DirectFdmMode {
    Disabled,
    Runtime {
        passes: [Option<FdmRenderPasses>; 2],
        slots: [Vec<Option<RuntimeFdmSlot>>; 2],
    },
    App {
        passes: [FdmRenderPasses; 2],
        state: RefCell<AppFdmState>,
    },
}

impl DirectFdmMode {
    fn passes_for(&self, eye: usize, slot: usize) -> Option<FdmRenderPasses> {
        match self {
            Self::Disabled => None,
            Self::Runtime { passes, slots } => {
                if slots[eye].get(slot).and_then(Option::as_ref).is_some() {
                    passes[eye]
                } else {
                    None
                }
            }
            Self::App { passes, .. } => Some(passes[eye]),
        }
    }

    fn runtime_framebuffer(&self, eye: usize, slot: usize) -> Option<vk::Framebuffer> {
        match self {
            Self::Runtime { slots, .. } => slots[eye][slot].as_ref().map(|s| s.fdm_framebuffer),
            Self::Disabled | Self::App { .. } => None,
        }
    }
}

struct DirectCachedPipeline {
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

#[derive(Clone)]
enum RetainedStereoFrame {
    SideBySide(DecodedFrame),
    PerEye([DecodedFrame; 2]),
}

#[derive(Clone)]
struct RetainedDirectFrame {
    stereo: RetainedStereoFrame,
    foveal_inset: Option<FovealInset>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SlotTiming {
    #[default]
    None,
    MainOnly,
    MainAndQuad,
}

#[derive(Default)]
struct DirectSlotResources {
    frames: [Option<DecodedFrame>; 3],
    wait_semaphores: [vk::Semaphore; 3],
    wait_semaphore_count: usize,
    timing: SlotTiming,
}

struct DirectGpuTimer {
    pool: vk::QueryPool,
    period_ms: f64,
    mask: u64,
    window_start: Instant,
    samples: u32,
    sum_ms: f64,
    sum_main_ms: f64,
    sum_quad_ms: f64,
    quad_samples: u32,
    max_ms: f64,
}

type TransferPoly = ([f32; 4], [f32; 4], f32);

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputQuantization {
    Sdr8Bit,
    HdrFloat16,
}

#[derive(Clone, Copy)]
enum EncodingGamma {
    Identity,
    Custom(f32),
}

impl EncodingGamma {
    fn from_raw(raw: f32) -> Self {
        if raw == 0.0 || (raw - 1.0).abs() < 1e-6 {
            Self::Identity
        } else {
            Self::Custom(raw)
        }
    }

    fn is_custom(self) -> bool {
        matches!(self, Self::Custom(_))
    }

    fn as_shader_f32(self) -> f32 {
        match self {
            Self::Identity => 0.0,
            Self::Custom(g) => g,
        }
    }

    fn as_fit_f32(self) -> f32 {
        match self {
            Self::Identity => 1.0,
            Self::Custom(g) => g,
        }
    }
}

#[derive(Clone, Copy)]
enum ToePolyCache {
    Uncached,
    Fitted { toe_k: f32, poly: TransferPoly },
    FallbackExact { toe_k: f32 },
}

#[derive(Clone, Copy)]
enum ResolvedMainTransfer {
    Exact {
        srgb_correction: bool,
        gamma: EncodingGamma,
    },
    Polynomial {
        poly: TransferPoly,
        dark_cubic: bool,
    },
}

enum MainTransferMode {
    Exact {
        srgb_correction: bool,
        gamma: EncodingGamma,
    },
    Polynomial {
        gamma: EncodingGamma,
        base: TransferPoly,
        toe_cache: Cell<ToePolyCache>,
    },
}

impl MainTransferMode {
    fn new(srgb_correction: bool, gamma: EncodingGamma, quantization: OutputQuantization) -> Self {
        if srgb_correction
            && quantization == OutputQuantization::Sdr8Bit
            && let Some(base) = fit_srgb_gamma_toe_polynomial(gamma.as_fit_f32(), 0.0)
        {
            return Self::Polynomial {
                gamma,
                base,
                toe_cache: Cell::new(ToePolyCache::Uncached),
            };
        }
        Self::Exact {
            srgb_correction,
            gamma,
        }
    }

    fn resolve(&self, toe_k: f32) -> ResolvedMainTransfer {
        match self {
            Self::Exact {
                srgb_correction,
                gamma,
            } => ResolvedMainTransfer::Exact {
                srgb_correction: *srgb_correction,
                gamma: *gamma,
            },
            Self::Polynomial {
                gamma,
                base,
                toe_cache,
            } => {
                if toe_k <= 1e-4 {
                    return ResolvedMainTransfer::Polynomial {
                        poly: *base,
                        dark_cubic: gamma.is_custom(),
                    };
                }
                let cached = toe_cache.get();
                let next = match cached {
                    ToePolyCache::Fitted { toe_k: k, .. }
                    | ToePolyCache::FallbackExact { toe_k: k }
                        if (toe_k - k).abs() <= 0.002 =>
                    {
                        cached
                    }
                    _ => {
                        let fitted = match fit_srgb_gamma_toe_polynomial(gamma.as_fit_f32(), toe_k)
                        {
                            Some(poly) => ToePolyCache::Fitted { toe_k, poly },
                            None => ToePolyCache::FallbackExact { toe_k },
                        };
                        toe_cache.set(fitted);
                        fitted
                    }
                };
                match next {
                    ToePolyCache::Fitted { poly, .. } => ResolvedMainTransfer::Polynomial {
                        poly,
                        dark_cubic: true,
                    },
                    ToePolyCache::Uncached | ToePolyCache::FallbackExact { .. } => {
                        ResolvedMainTransfer::Exact {
                            srgb_correction: true,
                            gamma: *gamma,
                        }
                    }
                }
            }
        }
    }
}

struct DirectFoveationCache {
    config: BalvrFoveatedEncodingParams,
    uniforms: [Vec4; FOVEATION_UNIFORM_VEC4_COUNT],
    precomputed_ffe: [DirectFfeEye; 2],
    last_center_shifts: Option<[Vec2; 2]>,
}

impl DirectFoveationCache {
    fn new(config: BalvrFoveatedEncodingParams) -> Self {
        let uniforms = foveated_encoding_data(&config, config.center_shifts.map(Vec2::from_array));
        let precomputed_ffe = precompute_ffe_eyes(&uniforms);
        Self {
            config,
            uniforms,
            precomputed_ffe,
            last_center_shifts: None,
        }
    }

    fn update_center_shifts(&mut self, foveation_center_shifts: Option<[Vec2; 2]>) {
        if self.last_center_shifts != foveation_center_shifts {
            let center_shifts = foveation_center_shifts
                .unwrap_or_else(|| self.config.center_shifts.map(Vec2::from_array));
            let uniforms = foveated_encoding_data(&self.config, center_shifts);
            self.precomputed_ffe = precompute_ffe_eyes(&uniforms);
            self.uniforms = uniforms;
            self.last_center_shifts = foveation_center_shifts;
        }
    }
}

struct DirectStreamBackend {
    context: Rc<GraphicsContext>,
    color_format: vk::Format,
    target_resolution: UVec2,
    encoded_view_resolution: UVec2,
    eyes: [DirectEyeTarget; 2],
    inset_quad_fbs: RefCell<HashMap<(u64, u32), (vk::ImageView, vk::Framebuffer)>>,
    passthrough_rect_pipes: RefCell<HashMap<vk::RenderPass, InlinePassthroughRectPipelines>>,
    fdm: DirectFdmMode,
    vert_module: vk::ShaderModule,
    frag_module: vk::ShaderModule,
    inset_frag_module: vk::ShaderModule,
    ffe_index_buffer: vk::Buffer,
    ffe_index_memory: vk::DeviceMemory,
    ubo_ring: DynamicUboRing,
    main_pipelines: RefCell<HashMap<(AhbLayoutKey, DirectMainSpec, bool), DirectCachedPipeline>>,
    inset_pipelines: RefCell<HashMap<(AhbLayoutKey, DirectInsetSpec, bool), DirectCachedPipeline>>,
    foveation: Option<RefCell<DirectFoveationCache>>,
    enable_srgb_correction: bool,
    output_quantization: OutputQuantization,
    fix_limited_range: bool,
    encoding_gamma: EncodingGamma,
    main_transfer: MainTransferMode,
    inset_transfer_poly: Option<TransferPoly>,
    retained_frame: RefCell<Option<RetainedDirectFrame>>,
    slot_resources: RefCell<[DirectSlotResources; FRAME_RING]>,
    semaphore_pool: RefCell<Vec<vk::Semaphore>>,
    gpu_timer: Option<RefCell<DirectGpuTimer>>,
    logged_padded_main: Cell<Option<UVec2>>,
    logged_padded_inset: Cell<Option<UVec2>>,
    frame_counter: Cell<u32>,
}

fn create_direct_render_pass(
    device: &ash::Device,
    color_format: vk::Format,
    fdm_layout: Option<vk::ImageLayout>,
    load_op: vk::AttachmentLoadOp,
) -> vk::RenderPass {
    let color_att = vk::AttachmentDescription::default()
        .format(color_format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(load_op)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let fdm_img_layout = fdm_layout.unwrap_or(vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT);
    let fdm_att = vk::AttachmentDescription::default()
        .format(vk::Format::R8G8_UNORM)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::LOAD)
        .store_op(vk::AttachmentStoreOp::DONT_CARE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(fdm_img_layout)
        .final_layout(fdm_img_layout);

    let atts_plain = [color_att];
    let atts_fdm = [color_att, fdm_att];
    let color_refs = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    }];
    let subpasses = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_refs)];
    let dependencies = [vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];

    let mut fdm_rp_info = vk::RenderPassFragmentDensityMapCreateInfoEXT::default()
        .fragment_density_map_attachment(vk::AttachmentReference {
            attachment: 1,
            layout: fdm_img_layout,
        });
    let mut rp_info = vk::RenderPassCreateInfo::default()
        .attachments(if fdm_layout.is_some() {
            &atts_fdm
        } else {
            &atts_plain
        })
        .subpasses(&subpasses)
        .dependencies(&dependencies);
    if fdm_layout.is_some() {
        rp_info = rp_info.push_next(&mut fdm_rp_info);
    }
    unsafe {
        device
            .create_render_pass(&rp_info, None)
            .expect("vkCreateRenderPass (DirectStreamBackend) failed")
    }
}

/// Exact `R8G8_UNORM` density values guaranteed to satisfy `d <= 1/rate` under strict Vulkan
/// fragment density map quantization (`128/255 = 0.502 > 0.5` and `64/255 = 0.251 > 0.25` can
/// round up to finer rates on mobile drivers).
const FDM_DENSITY_1X1: u8 = 255;
const FDM_DENSITY_2X2: u8 = 127;
const FDM_DENSITY_4X4: u8 = 63;

fn ffe_eye_center_uv(eye: &DirectFfeEye, view_idx: usize) -> Vec2 {
    let cx_raw = 0.5 * (eye.bounds[0] + eye.bounds[2]);
    let cx = if view_idx == 1 { 1.0 - cx_raw } else { cx_raw };
    let cy = 0.5 * (eye.bounds[1] + eye.bounds[3]);
    Vec2::new(cx.clamp(0.0, 1.0), cy.clamp(0.0, 1.0))
}

fn ndc_to_fdm_uv(center_ndc: Vec2) -> Vec2 {
    Vec2::new(
        0.5 + 0.5 * center_ndc.x.clamp(-1.0, 1.0),
        0.5 - 0.5 * center_ndc.y.clamp(-1.0, 1.0),
    )
}

/// Fills a tightly packed `R8G8_UNORM` fragment density map with a circular eye-tracked
/// `1x1 / 2x2 / 4x4` profile centered on `center_uv` (`(0,0)` top-left .. `(1,1)` bottom-right).
/// When `standalone_quad` is true, the foveal center is rendered on a dedicated per-eye OpenXR
/// quad (with an inner octagon cutout on `VR_PROJ`), so `VR_PROJ` can step down to `2x2` / `4x4`
/// sooner outside the inset feather ring.
pub(crate) fn fill_radial_fdm(
    dst: &mut [u8],
    size: UVec2,
    center_uv: Vec2,
    level: u8,
    standalone_quad: bool,
) {
    let w = size.x as usize;
    let h = size.y as usize;
    let (r_full, r_half, outer_val) = if standalone_quad {
        match level {
            1 => (0.24f32, 2.0f32, FDM_DENSITY_2X2),
            2 => (0.18f32, 0.34f32, FDM_DENSITY_4X4),
            // High + standalone OpenXR foveal quad: covers the 512px feather ring (r <= 0.10)
            // with +40% margin, then steps to 2x2 / 4x4 (~13.5% shaded fragments on VR_PROJ).
            3 => (0.14f32, 0.28f32, FDM_DENSITY_4X4),
            // Passthrough-boosted High: tighter outer rings while mrservice shares the GPU.
            _ => (0.12f32, 0.24f32, FDM_DENSITY_4X4),
        }
    } else {
        match level {
            // Low: ~32% 1x1, rest 2x2 (~49% shaded fragments).
            1 => (0.32f32, 2.0f32, FDM_DENSITY_2X2),
            // Medium: ~21% 1x1, ~40% 2x2, ~39% 4x4 (~34% shaded fragments).
            2 => (0.26f32, 0.44f32, FDM_DENSITY_4X4),
            // High: ~15% 1x1 (~46 deg circle centered on pupil, wider than the 320px foveal inset),
            // ~26% 2x2, ~59% 4x4 (~25% shaded fragments).
            3 => (0.22f32, 0.36f32, FDM_DENSITY_4X4),
            // Passthrough-boosted High: keeps the foveal gaze circle 1x1 sharp while cutting
            // peripheral VR fragment shading (~17% fragments) to offset mrservice + 2-layer ATW.
            _ => (0.16f32, 0.28f32, FDM_DENSITY_4X4),
        }
    };
    let r_full_sq = r_full * r_full;
    let r_half_sq = r_half * r_half;
    let inv_w = 1.0 / w.max(1) as f32;
    let inv_h = 1.0 / h.max(1) as f32;
    for y in 0..h {
        let dy = (y as f32 + 0.5) * inv_h - center_uv.y;
        let dy2 = dy * dy;
        let row = &mut dst[y * w * 2..(y + 1) * w * 2];
        for x in 0..w {
            let dx = (x as f32 + 0.5) * inv_w - center_uv.x;
            let dist2 = dx * dx + dy2;
            let val = if dist2 <= r_full_sq {
                FDM_DENSITY_1X1
            } else if dist2 <= r_half_sq {
                FDM_DENSITY_2X2
            } else {
                outer_val
            };
            row[x * 2] = val;
            row[x * 2 + 1] = val;
        }
    }
}

/// Projected convex UV quad (CCW) of a fully opaque passthrough cutout whose interior pixels are
/// guaranteed to be zeroed to `(0, 0, 0, 0)`, so VR + inline-inset shading can drop to 4x4 FDM.
#[derive(Clone, Copy)]
struct ProjectedFdmCutout {
    edges: [(Vec2, Vec2); 4], // (origin_uv, inward_unit_normal)
    min_uv: Vec2,
    max_uv: Vec2,
}

fn project_opaque_cutouts_for_fdm(
    rects: &[PassthroughRectDraw],
    view_proj: Mat4,
) -> (Vec<ProjectedFdmCutout>, u64) {
    const WORLD_INSET_M: f32 = 0.025;
    let mut out = Vec::new();
    let mut hash: u64 = 0xcbf29ce484222325;
    let mix = |h: &mut u64, v: f32| {
        let q = (v * 80.0).round() as i32 as u64;
        *h ^= q;
        *h = h.wrapping_mul(0x100000001b3);
    };
    for rect in rects {
        if rect.cutout_weight < 0.99 {
            continue;
        }
        let half_w = rect.right.length();
        let half_h = rect.up.length();
        if half_w <= WORLD_INSET_M + 0.01 || half_h <= WORLD_INSET_M + 0.01 {
            continue;
        }
        let rx = rect.right * ((half_w - WORLD_INSET_M) / half_w);
        let ry = rect.up * ((half_h - WORLD_INSET_M) / half_h);
        let corners_world = [
            rect.center - rx - ry,
            rect.center + rx - ry,
            rect.center + rx + ry,
            rect.center - rx + ry,
        ];
        let mut uv = [Vec2::ZERO; 4];
        let mut all_front = true;
        for (i, p) in corners_world.iter().enumerate() {
            let c = view_proj * p.extend(1.0);
            if c.w <= 0.05 {
                all_front = false;
                break;
            }
            let inv_w = 1.0 / c.w;
            uv[i] = Vec2::new(c.x * inv_w * 0.5 + 0.5, c.y * inv_w * 0.5 + 0.5);
        }
        if !all_front {
            continue;
        }
        let area2 =
            (uv[1] - uv[0]).perp_dot(uv[2] - uv[0]) + (uv[2] - uv[0]).perp_dot(uv[3] - uv[0]);
        if area2.abs() < 1e-6 {
            continue;
        }
        if area2 < 0.0 {
            uv.reverse();
        }
        let mut min_uv = Vec2::splat(f32::INFINITY);
        let mut max_uv = Vec2::splat(f32::NEG_INFINITY);
        let mut edges = [(Vec2::ZERO, Vec2::ZERO); 4];
        for i in 0..4 {
            let a = uv[i];
            let b = uv[(i + 1) % 4];
            min_uv = min_uv.min(a);
            max_uv = max_uv.max(a);
            let e = b - a;
            let n = Vec2::new(-e.y, e.x).normalize_or_zero();
            edges[i] = (a, n);
            mix(&mut hash, a.x);
            mix(&mut hash, a.y);
        }
        if max_uv.x <= 0.0 || min_uv.x >= 1.0 || max_uv.y <= 0.0 || min_uv.y >= 1.0 {
            continue;
        }
        out.push(ProjectedFdmCutout {
            edges,
            min_uv,
            max_uv,
        });
    }
    if out.is_empty() {
        hash = 0;
    }
    (out, hash)
}

fn stamp_opaque_cutouts_fdm(dst: &mut [u8], size: UVec2, cutouts: &[ProjectedFdmCutout]) {
    if cutouts.is_empty() {
        return;
    }
    let w = size.x as usize;
    let h = size.y as usize;
    let inv_w = 1.0 / w.max(1) as f32;
    let inv_h = 1.0 / h.max(1) as f32;
    // Stay 1.5 FDM tiles strictly inside the projected cutout so border/feather tiles remain crisp.
    let margin_uv = 1.5 / (size.x.min(size.y).max(1) as f32);
    for quad in cutouts {
        let x0 = ((quad.min_uv.x * w as f32).floor() as isize).clamp(0, w as isize) as usize;
        let x1 = ((quad.max_uv.x * w as f32).ceil() as isize).clamp(0, w as isize) as usize;
        let y0 = ((quad.min_uv.y * h as f32).floor() as isize).clamp(0, h as isize) as usize;
        let y1 = ((quad.max_uv.y * h as f32).ceil() as isize).clamp(0, h as isize) as usize;
        for y in y0..y1 {
            let py = (y as f32 + 0.5) * inv_h;
            let row = &mut dst[y * w * 2..(y + 1) * w * 2];
            for x in x0..x1 {
                let p = Vec2::new((x as f32 + 0.5) * inv_w, py);
                if quad.edges.iter().all(|&(a, n)| (p - a).dot(n) >= margin_uv) {
                    row[x * 2] = FDM_DENSITY_4X4;
                    row[x * 2 + 1] = FDM_DENSITY_4X4;
                }
            }
        }
    }
}

impl DirectStreamBackend {
    #[expect(clippy::too_many_arguments)]
    fn new(
        context: Rc<GraphicsContext>,
        base_view_resolution: UVec2,
        target_view_resolution: UVec2,
        swapchain_images: [Vec<PanelSwapchainImage>; 2],
        target_format: i64,
        foveated_encoding: Option<BalvrFoveatedEncodingParams>,
        enable_srgb_correction: bool,
        fix_limited_range: bool,
        _ten_bit: bool,
        encoding_gamma: f32,
        app_fdm_level: Option<u8>,
    ) -> Self {
        let core = context.vk_core();
        let device = &core.device;
        let color_format = vk::Format::from_raw(target_format as i32);

        let encoded_view_resolution = foveated_encoding
            .as_ref()
            .map(|config| UVec2::from_array(config.encoded_view_resolution))
            .unwrap_or(base_view_resolution);
        let foveation =
            foveated_encoding.map(|config| RefCell::new(DirectFoveationCache::new(config)));
        let output_quantization = if color_format == vk::Format::R16G16B16A16_SFLOAT {
            OutputQuantization::HdrFloat16
        } else {
            OutputQuantization::Sdr8Bit
        };
        let encoding_gamma = EncodingGamma::from_raw(encoding_gamma);
        let main_transfer =
            MainTransferMode::new(enable_srgb_correction, encoding_gamma, output_quantization);
        // The PyroWave 4:4:4 foveal inset is encoded in unwarped sRGB (encoding_gamma is applied
        // only in rgb_to_yuv.comp for the main H.264/HEVC stream), so it always uses gamma 1.0.
        let inset_transfer_poly =
            if enable_srgb_correction && output_quantization == OutputQuantization::Sdr8Bit {
                fit_srgb_gamma_toe_polynomial(1.0, 0.0)
            } else {
                None
            };

        let has_runtime_fdm = core.supports_fragment_density_map
            && swapchain_images
                .iter()
                .any(|eye| eye.iter().any(|img| img.foveation_image != 0));
        let use_app_fdm = if !has_runtime_fdm {
            core.app_fdm_texel_size
                .zip(app_fdm_level.filter(|&lvl| lvl > 0))
        } else {
            None
        };
        let use_app_fdm_level = use_app_fdm.map(|(_, lvl)| lvl);

        let mut app_fdm_images: Option<[[StagedOptimalFdmImage; FRAME_RING]; 2]> =
            use_app_fdm.map(|(texel_size, _)| {
                let fdm_w = target_view_resolution.x.div_ceil(texel_size.width.max(1));
                let fdm_h = target_view_resolution.y.div_ceil(texel_size.height.max(1));
                let size = UVec2::new(fdm_w.max(1), fdm_h.max(1));
                let imgs: [[StagedOptimalFdmImage; FRAME_RING]; 2] = std::array::from_fn(|_| {
                    std::array::from_fn(|_| StagedOptimalFdmImage::new(core, size))
                });

                // Pre-initialize every OPTIMAL FDM image to 1x1 (255) on the GPU and wait for
                // completion BEFORE any render pass ever references them. Adreno 650's
                // `vulkan.kona.so` reads static FDM images on the CPU inside `vkEndCommandBuffer`
                // (before the command buffer's own `vkCmdCopyBufferToImage` has executed); if the
                // freshly-allocated DEVICE_LOCAL memory is all zeros (0x00), the driver culls all
                // bins and dereferences `NULL + 0x10` when sorting the empty bin list!
                let subresource = vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                };
                let mut pre_barriers = [vk::ImageMemoryBarrier::default(); 2 * FRAME_RING];
                let mut post_barriers = [vk::ImageMemoryBarrier::default(); 2 * FRAME_RING];
                let mut copy_pairs = [(vk::Buffer::null(), vk::Image::null()); 2 * FRAME_RING];
                for eye in 0..2 {
                    for slot in 0..FRAME_RING {
                        let idx = eye * FRAME_RING + slot;
                        let fdm_img = &imgs[eye][slot];
                        copy_pairs[idx] = (fdm_img.staging_buffer, fdm_img.image);
                        pre_barriers[idx] = vk::ImageMemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::empty())
                            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                            .old_layout(vk::ImageLayout::UNDEFINED)
                            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                            .image(fdm_img.image)
                            .subresource_range(subresource);
                        post_barriers[idx] = vk::ImageMemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                            .dst_access_mask(vk::AccessFlags::FRAGMENT_DENSITY_MAP_READ_EXT)
                            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                            .new_layout(vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT)
                            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                            .image(fdm_img.image)
                            .subresource_range(subresource);
                    }
                }
                let region = [vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                    image_extent: vk::Extent3D {
                        width: size.x,
                        height: size.y,
                        depth: 1,
                    },
                }];
                context
                    .cmd_ring
                    .borrow_mut()
                    .record_submit_and_wait(|cmd, _| unsafe {
                        device.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::TOP_OF_PIPE,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &pre_barriers,
                        );
                        for &(src_buf, dst_img) in &copy_pairs {
                            device.cmd_copy_buffer_to_image(
                                cmd,
                                src_buf,
                                dst_img,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                &region,
                            );
                        }
                        device.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::PipelineStageFlags::FRAGMENT_DENSITY_PROCESS_EXT,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &post_barriers,
                        );
                    });

                imgs
            });

        let mut eyes = Vec::with_capacity(2);
        let mut app_fdm_passes: [Option<FdmRenderPasses>; 2] = [None, None];
        let mut app_fdm_framebuffers: [Vec<[vk::Framebuffer; FRAME_RING]>; 2] =
            [Vec::new(), Vec::new()];
        let mut runtime_fdm_passes: [Option<FdmRenderPasses>; 2] = [None, None];
        let mut runtime_fdm_slots: [Vec<Option<RuntimeFdmSlot>>; 2] = [Vec::new(), Vec::new()];
        let mut any_fdm = false;
        let mut fdm_size = UVec2::ZERO;
        for (eye_idx, eye_images) in swapchain_images.into_iter().enumerate() {
            let render_pass_plain =
                create_direct_render_pass(device, color_format, None, vk::AttachmentLoadOp::CLEAR);
            let render_pass_plain_noclear = create_direct_render_pass(
                device,
                color_format,
                None,
                vk::AttachmentLoadOp::DONT_CARE,
            );
            let eye_has_runtime_fdm = use_app_fdm_level.is_none()
                && core.supports_fragment_density_map
                && eye_images.iter().any(|img| img.foveation_image != 0);
            let fdm_passes = if use_app_fdm_level.is_some() || eye_has_runtime_fdm {
                any_fdm = true;
                if fdm_size == UVec2::ZERO {
                    if let Some(ref imgs) = app_fdm_images {
                        fdm_size = imgs[0][0].size;
                    } else if let Some(img) = eye_images.iter().find(|img| img.foveation_image != 0)
                    {
                        fdm_size = img.foveation_size;
                    }
                }
                let layout = vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT;
                Some(FdmRenderPasses {
                    clear: create_direct_render_pass(
                        device,
                        color_format,
                        Some(layout),
                        vk::AttachmentLoadOp::CLEAR,
                    ),
                    noclear: create_direct_render_pass(
                        device,
                        color_format,
                        Some(layout),
                        vk::AttachmentLoadOp::DONT_CARE,
                    ),
                })
            } else {
                None
            };
            if use_app_fdm_level.is_some() {
                app_fdm_passes[eye_idx] = fdm_passes;
            } else if eye_has_runtime_fdm {
                runtime_fdm_passes[eye_idx] = fdm_passes;
            }

            let mut slots = Vec::with_capacity(eye_images.len());
            for img in eye_images {
                let color_view = create_image_view_2d(
                    device,
                    vk::Image::from_raw(img.color_image),
                    color_format,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    1,
                );
                let atts_plain = [color_view];
                let plain_framebuffer = unsafe {
                    device
                        .create_framebuffer(
                            &vk::FramebufferCreateInfo::default()
                                .render_pass(render_pass_plain)
                                .attachments(&atts_plain)
                                .width(target_view_resolution.x)
                                .height(target_view_resolution.y)
                                .layers(1),
                            None,
                        )
                        .expect("vkCreateFramebuffer (DirectStreamBackend plain) failed")
                };
                if let Some(ref fdm_imgs) = app_fdm_images {
                    let rp = fdm_passes.unwrap().clear;
                    let ring_fbs = std::array::from_fn(|ring_slot| {
                        let atts = [color_view, fdm_imgs[eye_idx][ring_slot].view];
                        unsafe {
                            device
                                .create_framebuffer(
                                    &vk::FramebufferCreateInfo::default()
                                        .render_pass(rp)
                                        .attachments(&atts)
                                        .width(target_view_resolution.x)
                                        .height(target_view_resolution.y)
                                        .layers(1),
                                    None,
                                )
                                .expect("vkCreateFramebuffer (DirectStreamBackend app FDM) failed")
                        }
                    });
                    app_fdm_framebuffers[eye_idx].push(ring_fbs);
                } else if let Some(passes) = fdm_passes
                    && img.foveation_image != 0
                {
                    let fdm_view =
                        create_fdm_image_view_2d(core, vk::Image::from_raw(img.foveation_image));
                    let atts_fdm = [color_view, fdm_view];
                    let fdm_framebuffer = unsafe {
                        device
                            .create_framebuffer(
                                &vk::FramebufferCreateInfo::default()
                                    .render_pass(passes.clear)
                                    .attachments(&atts_fdm)
                                    .width(target_view_resolution.x)
                                    .height(target_view_resolution.y)
                                    .layers(1),
                                None,
                            )
                            .expect("vkCreateFramebuffer (DirectStreamBackend FDM) failed")
                    };
                    runtime_fdm_slots[eye_idx].push(Some(RuntimeFdmSlot {
                        fdm_view,
                        fdm_framebuffer,
                    }));
                } else if eye_has_runtime_fdm {
                    runtime_fdm_slots[eye_idx].push(None);
                }
                slots.push(DirectEyeSlot {
                    color_view,
                    plain_framebuffer,
                });
            }
            eyes.push(DirectEyeTarget {
                render_pass_plain,
                render_pass_plain_noclear,
                slots,
            });
        }

        let fdm = match (use_app_fdm_level, app_fdm_images.take()) {
            (Some(level), Some(images)) => DirectFdmMode::App {
                passes: [app_fdm_passes[0].unwrap(), app_fdm_passes[1].unwrap()],
                state: RefCell::new(AppFdmState {
                    level,
                    images,
                    framebuffers: app_fdm_framebuffers,
                    uploaded: [[None; FRAME_RING]; 2],
                    logged_dynamic_update: false,
                }),
            },
            _ if any_fdm => DirectFdmMode::Runtime {
                passes: runtime_fdm_passes,
                slots: runtime_fdm_slots,
            },
            _ => DirectFdmMode::Disabled,
        };

        let vert_module = create_shader_module(device, STREAM_DIRECT_VERT_SPV);
        let frag_module = create_shader_module(device, STREAM_DIRECT_FRAG_SPV);
        let inset_frag_module = create_shader_module(device, STREAM_DIRECT_INSET_FRAG_SPV);

        // Up to 4 draws (2 eyes x (main + foveal inset)) per frame in the ring.
        let ubo_ring = DynamicUboRing::new(core, 4, mem::size_of::<DirectStreamUniforms>() as u64);

        // Static u16 index buffer for the 33x33 FFE mesh (1,156 unique vertices vs 6,534
        // unindexed = 5.65x fewer VS invocations/eye):
        //   Range A [0..6534): full 33x33 grid (draw_mode == 1)
        //   Range B [6534..13182): 33x33 grid minus center cell (16,16) + 120 16-gon cutout verts
        const FFE_N_WING: u16 = 16;
        const FFE_N_CELLS: u16 = FFE_N_WING * 2 + 1; // 33
        const FFE_N_VERTS_AXIS: u16 = FFE_N_CELLS + 1; // 34
        const FFE_GRID_UNIQUE_VERTS: u16 = FFE_N_VERTS_AXIS * FFE_N_VERTS_AXIS; // 1156
        const FFE_CUTOUT_VERTS: u16 = 40 * 3; // 120 (8 frame tris + 32 16-gon ring tris)
        let mut ffe_indices = Vec::with_capacity(
            (FFE_N_CELLS as usize * FFE_N_CELLS as usize * 6) * 2 + FFE_CUTOUT_VERTS as usize,
        );
        let push_grid = |out: &mut Vec<u16>, skip_center: bool| {
            for cy in 0..FFE_N_CELLS {
                for cx in 0..FFE_N_CELLS {
                    if skip_center && cx == FFE_N_WING && cy == FFE_N_WING {
                        continue;
                    }
                    let v00 = cy * FFE_N_VERTS_AXIS + cx;
                    let v10 = v00 + 1;
                    let v01 = v00 + FFE_N_VERTS_AXIS;
                    let v11 = v01 + 1;
                    out.extend_from_slice(&[v00, v10, v11, v00, v11, v01]);
                }
            }
        };
        push_grid(&mut ffe_indices, false);
        push_grid(&mut ffe_indices, true);
        for i in 0..FFE_CUTOUT_VERTS {
            ffe_indices.push(FFE_GRID_UNIQUE_VERTS + i);
        }
        let ffe_index_bytes = (ffe_indices.len() * mem::size_of::<u16>()) as u64;
        let (ffe_index_buffer, ffe_index_memory) = unsafe {
            let buffer = device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(ffe_index_bytes)
                        .usage(vk::BufferUsageFlags::INDEX_BUFFER)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
                .expect("vkCreateBuffer (FFE index buffer) failed");
            let req = device.get_buffer_memory_requirements(buffer);
            let mem_type = core
                .find_memory_type(
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL
                        | vk::MemoryPropertyFlags::HOST_VISIBLE
                        | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .or_else(|| {
                    core.find_memory_type(
                        req.memory_type_bits,
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )
                })
                .expect("No HOST_VISIBLE|HOST_COHERENT memory type for FFE index buffer");
            let memory = device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(mem_type),
                    None,
                )
                .expect("vkAllocateMemory (FFE index buffer) failed");
            device
                .bind_buffer_memory(buffer, memory, 0)
                .expect("vkBindBufferMemory (FFE index buffer) failed");
            let ptr = device
                .map_memory(memory, 0, ffe_index_bytes, vk::MemoryMapFlags::empty())
                .expect("vkMapMemory (FFE index buffer) failed") as *mut u16;
            std::ptr::copy_nonoverlapping(ffe_indices.as_ptr(), ptr, ffe_indices.len());
            device.unmap_memory(memory);
            (buffer, memory)
        };

        // Gate per-frame Vulkan timestamp queries behind `BALVR_DIRECT_GPU_TIMER` because
        // `BOTTOM_OF_PIPE` timestamps force an Adreno 650 `CP_WAIT_FOR_IDLE` pipeline drain
        // every frame.
        let gpu_timer = if std::env::var_os("BALVR_DIRECT_GPU_TIMER").is_some()
            && core.timestamp_valid_bits > 0
            && core.timestamp_period_ns > 0.0
        {
            let pool = unsafe {
                device.create_query_pool(
                    &vk::QueryPoolCreateInfo::default()
                        .query_type(vk::QueryType::TIMESTAMP)
                        .query_count((FRAME_RING * 4) as u32),
                    None,
                )
            }
            .ok();
            pool.map(|pool| {
                let mask = if core.timestamp_valid_bits >= 64 {
                    u64::MAX
                } else {
                    (1u64 << core.timestamp_valid_bits) - 1
                };
                RefCell::new(DirectGpuTimer {
                    pool,
                    period_ms: core.timestamp_period_ns as f64 / 1_000_000.0,
                    mask,
                    window_start: Instant::now(),
                    samples: 0,
                    sum_ms: 0.0,
                    sum_main_ms: 0.0,
                    sum_quad_ms: 0.0,
                    quad_samples: 0,
                    max_ms: 0.0,
                })
            })
        } else {
            None
        };

        let fdm_mode = if let Some(lvl) = use_app_fdm_level {
            format!("app-optimal-L{lvl}")
        } else if any_fdm {
            "runtime".to_owned()
        } else {
            "off".to_owned()
        };
        balvr_common::info!(
            "Direct single-pass Vulkan StreamRenderer initialized ({}x{}, encoded={}x{}, FDM={} ({}x{}), SyncFD={}, polyTransfer={}, gpuTimer={})",
            target_view_resolution.x,
            target_view_resolution.y,
            encoded_view_resolution.x,
            encoded_view_resolution.y,
            fdm_mode,
            fdm_size.x,
            fdm_size.y,
            core.supports_sync_fd_semaphore,
            matches!(main_transfer, MainTransferMode::Polynomial { .. }),
            gpu_timer.is_some(),
        );

        Self {
            context,
            target_resolution: target_view_resolution,
            encoded_view_resolution,
            color_format,
            eyes: eyes.try_into().unwrap(),
            fdm,
            vert_module,
            frag_module,
            inset_frag_module,
            ffe_index_buffer,
            ffe_index_memory,
            ubo_ring,
            main_pipelines: RefCell::new(HashMap::new()),
            inset_pipelines: RefCell::new(HashMap::new()),
            inset_quad_fbs: RefCell::new(HashMap::new()),
            passthrough_rect_pipes: RefCell::new(HashMap::new()),
            foveation,
            enable_srgb_correction,
            output_quantization,
            fix_limited_range,
            encoding_gamma,
            main_transfer,
            inset_transfer_poly,
            retained_frame: RefCell::new(None),
            slot_resources: RefCell::new(std::array::from_fn(|_| DirectSlotResources::default())),
            semaphore_pool: RefCell::new(Vec::with_capacity(FRAME_RING * 3)),
            gpu_timer,
            logged_padded_main: Cell::new(None),
            logged_padded_inset: Cell::new(None),
            frame_counter: Cell::new(0),
        }
    }

    fn reset_frame(&self) {
        self.context.wait_idle();
        *self.retained_frame.borrow_mut() = None;
        self.context.clear_ahb_cache();
    }

    fn get_or_create_main_pipeline(
        &self,
        main_key: AhbLayoutKey,
        main_set_layout: vk::DescriptorSetLayout,
        spec: DirectMainSpec,
        render_pass: vk::RenderPass,
        uses_fdm: bool,
    ) -> (vk::PipelineLayout, vk::Pipeline) {
        let cache_key = (main_key, spec, uses_fdm);
        if let Some(existing) = self.main_pipelines.borrow().get(&cache_key) {
            return (existing.layout, existing.pipeline);
        }

        let device = self.context.ash_device();
        let set_layouts = [main_set_layout, self.ubo_ring.set_layout];
        let layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts),
                    None,
                )
                .expect("vkCreatePipelineLayout (DirectStreamBackend main) failed")
        };

        let (passthrough_mode, flashlight) = spec.passthrough.to_spec_constants();
        let spec_vals = [
            spec.per_eye,
            spec.enable_ffe,
            spec.srgb_to_linear,
            spec.encoding_gamma,
            spec.ycbcr_identity,
            spec.ten_bit_yuv,
            spec.fix_limited_range,
            passthrough_mode,
            flashlight,
            spec.poly_transfer,
            spec.tone_shaping,
            spec.dither,
            spec.poly_dark_cubic,
            spec.eigengrau,
            spec.inv_transport_toe,
        ];
        let spec_entries: [vk::SpecializationMapEntry; 15] =
            std::array::from_fn(|i| vk::SpecializationMapEntry {
                constant_id: i as u32,
                offset: (i * mem::size_of::<u32>()) as u32,
                size: mem::size_of::<u32>(),
            });
        let spec_bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                spec_vals.as_ptr().cast::<u8>(),
                mem::size_of_val(&spec_vals),
            )
        };
        let spec_info = vk::SpecializationInfo::default()
            .map_entries(&spec_entries)
            .data(spec_bytes);

        let entry = main_entry_name();
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(self.vert_module)
                .name(entry),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(self.frag_module)
                .name(entry)
                .specialization_info(&spec_info),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_attachments = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(false)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let color_blend =
            vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);

        let pipe_info = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic)
            .layout(layout)
            .render_pass(render_pass)
            .subpass(0)];

        let pipeline = unsafe {
            device
                .create_graphics_pipelines(
                    self.context.vk_core().pipeline_cache_handle(),
                    &pipe_info,
                    None,
                )
                .expect("vkCreateGraphicsPipelines (DirectStreamBackend main) failed")[0]
        };

        self.main_pipelines
            .borrow_mut()
            .insert(cache_key, DirectCachedPipeline { layout, pipeline });
        (layout, pipeline)
    }

    fn get_or_create_inset_pipeline(
        &self,
        inset_key: AhbLayoutKey,
        inset_set_layout: vk::DescriptorSetLayout,
        spec: DirectInsetSpec,
        render_pass: vk::RenderPass,
        uses_fdm: bool,
    ) -> (vk::PipelineLayout, vk::Pipeline) {
        let cache_key = (inset_key, spec, uses_fdm);
        if let Some(existing) = self.inset_pipelines.borrow().get(&cache_key) {
            return (existing.layout, existing.pipeline);
        }

        let device = self.context.ash_device();
        let set_layouts = [inset_set_layout, self.ubo_ring.set_layout];
        let layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts),
                    None,
                )
                .expect("vkCreatePipelineLayout (DirectStreamBackend inset) failed")
        };

        let spec_vals = [
            spec.enable_ffe,
            spec.srgb_to_linear,
            spec.encoding_gamma,
            spec.poly_transfer,
            spec.tone_shaping,
            spec.dither,
            spec.eigengrau,
        ];
        let spec_entries: [vk::SpecializationMapEntry; 7] =
            std::array::from_fn(|i| vk::SpecializationMapEntry {
                constant_id: i as u32,
                offset: (i * mem::size_of::<u32>()) as u32,
                size: mem::size_of::<u32>(),
            });
        let spec_bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                spec_vals.as_ptr().cast::<u8>(),
                mem::size_of_val(&spec_vals),
            )
        };
        let spec_info = vk::SpecializationInfo::default()
            .map_entries(&spec_entries)
            .data(spec_bytes);

        let entry = main_entry_name();
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(self.vert_module)
                .name(entry),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(self.inset_frag_module)
                .name(entry)
                .specialization_info(&spec_info),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let (blend_enable, src_alpha, dst_alpha) = match spec.blend_mode {
            InsetBlendMode::StandaloneQuad => (false, vk::BlendFactor::ZERO, vk::BlendFactor::ONE),
            InsetBlendMode::BlendedOverMain {
                opaque_cutout: true,
            } => (
                true,
                vk::BlendFactor::ONE,
                vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            ),
            InsetBlendMode::BlendedOverMain {
                opaque_cutout: false,
            } => (true, vk::BlendFactor::ZERO, vk::BlendFactor::ONE),
        };
        let blend_attachments = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(blend_enable)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(src_alpha)
            .dst_alpha_blend_factor(dst_alpha)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let color_blend =
            vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);

        let pipe_info = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic)
            .layout(layout)
            .render_pass(render_pass)
            .subpass(0)];

        let pipeline = unsafe {
            device
                .create_graphics_pipelines(
                    self.context.vk_core().pipeline_cache_handle(),
                    &pipe_info,
                    None,
                )
                .expect("vkCreateGraphicsPipelines (DirectStreamBackend inset) failed")[0]
        };

        self.inset_pipelines
            .borrow_mut()
            .insert(cache_key, DirectCachedPipeline { layout, pipeline });
        (layout, pipeline)
    }

    fn get_or_create_inset_quad_fb(&self, image_raw: u64, size: u32) -> vk::Framebuffer {
        let key = (image_raw, size);
        if let Some(&(_, fb)) = self.inset_quad_fbs.borrow().get(&key) {
            return fb;
        }
        let device = self.context.ash_device();
        let view = create_image_view_2d(
            device,
            vk::Image::from_raw(image_raw),
            self.color_format,
            vk::ImageAspectFlags::COLOR,
            0,
            1,
        );
        let atts = [view];
        let fb = unsafe {
            device
                .create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(self.eyes[0].render_pass_plain)
                        .attachments(&atts)
                        .width(size)
                        .height(size)
                        .layers(1),
                    None,
                )
                .expect("vkCreateFramebuffer (DirectStreamBackend inset quad) failed")
        };
        self.inset_quad_fbs.borrow_mut().insert(key, (view, fb));
        fb
    }

    #[expect(clippy::too_many_arguments)]
    fn render(
        &self,
        frames: [Option<DecodedFrame>; 2],
        per_eye: bool,
        foveal_inset: Option<FovealInset>,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        flashlight: [[Option<FlashlightHole>; 2]; 2],
        foveation_center_shifts: Option<[Vec2; 2]>,
        fdm_centers_ndc: Option<[Vec2; 2]>,
        inset_quad_targets: Option<([u64; 2], u32)>,
        tone_params: [f32; 4],
        eigengrau_params: [f32; 4],
        passthrough_rects: &[PassthroughRectDraw],
        eye_views: &[ViewParams; 2],
    ) -> Option<[[f32; 4]; 2]> {
        let next_stereo = if per_eye {
            match frames {
                [Some(l), Some(r)] if !l.is_null() && !r.is_null() => {
                    Some(RetainedStereoFrame::PerEye([l, r]))
                }
                _ => None,
            }
        } else {
            match frames {
                [Some(sbs), _] if !sbs.is_null() => Some(RetainedStereoFrame::SideBySide(sbs)),
                _ => None,
            }
        };
        if let Some(stereo) = next_stereo {
            *self.retained_frame.borrow_mut() = Some(RetainedDirectFrame {
                stereo,
                foveal_inset,
            });
        }

        let (foveation_data, precomputed_ffe) = if let Some(ref fov_cell) = self.foveation {
            let mut fov = fov_cell.borrow_mut();
            fov.update_center_shifts(foveation_center_shifts);
            (Some(fov.uniforms), fov.precomputed_ffe)
        } else {
            (None, [DirectFfeEye::default(); 2])
        };

        #[derive(Clone, Copy)]
        struct InsetMeta {
            origins: [UVec2; 2],
            size: u32,
            edge_fade: f32,
        }

        let active_ref = self.retained_frame.borrow();
        let core = self.context.vk_core();
        let device = &core.device;

        // Collect async decoder acquire fences -> Vulkan binary wait semaphores (GPU-side wait,
        // zero CPU blocking!) and pin all sampled DecodedFrames until this command buffer's fence
        // signals (max 3: 2 eyes + 1 foveal inset, inline on stack with zero heap allocations).
        // Keep main-eye waits separate from the foveal-inset wait so standalone OpenXR quad passes
        // can be submitted independently, letting main eyes render in parallel with PyroWave.
        let mut main_wait_semaphores = [vk::Semaphore::null(); 3];
        let mut main_wait_count = 0usize;
        let mut inset_wait_semaphores = [vk::Semaphore::null(); 1];
        let mut inset_wait_count = 0usize;
        let mut pooled_semaphores = [vk::Semaphore::null(); 3];
        let mut pooled_count = 0usize;
        let wait_stages = [vk::PipelineStageFlags::FRAGMENT_SHADER; 3];
        let mut pinned_frames: [Option<DecodedFrame>; 3] = [None, None, None];
        let mut pinned_count = 0usize;

        let mut eye_imports: [Option<PreparedImport>; 2] = [None, None];
        let mut inset_import: Option<(InsetMeta, PreparedImport)> = None;
        let mut active_per_eye = per_eye;

        if let Some(ref retained) = *active_ref {
            active_per_eye = matches!(retained.stereo, RetainedStereoFrame::PerEye(_));

            let mut sem_pool = self.semaphore_pool.borrow_mut();
            let mut attach_frame_sync = |frame: &DecodedFrame, is_inset: bool| {
                pinned_frames[pinned_count] = Some(frame.clone());
                pinned_count += 1;
                let sem = if let Some(sem) = frame.take_acquire_semaphore() {
                    Some(sem)
                } else if let Some(fd) = frame.take_acquire_fence_fd()
                    && let Some(sem) = consume_sync_fd_into_semaphore(core, fd, &mut sem_pool)
                {
                    pooled_semaphores[pooled_count] = sem;
                    pooled_count += 1;
                    Some(sem)
                } else {
                    None
                };
                if let Some(sem) = sem {
                    if is_inset {
                        inset_wait_semaphores[inset_wait_count] = sem;
                        inset_wait_count += 1;
                    } else {
                        main_wait_semaphores[main_wait_count] = sem;
                        main_wait_count += 1;
                    }
                }
            };

            let mut cache = self.context.ahb_cache.borrow_mut();
            match &retained.stereo {
                RetainedStereoFrame::PerEye(eye_frames) => {
                    for (eye, frame) in eye_frames.iter().enumerate() {
                        attach_frame_sync(frame, false);
                        let buffer = frame.as_ptr();
                        if let Some(imported) =
                            unsafe { cache.import(buffer, self.fix_limited_range, false) }
                        {
                            let scale = picture_scale_from_size(
                                imported.size,
                                self.encoded_view_resolution,
                                &self.logged_padded_main,
                            );
                            eye_imports[eye] = Some(PreparedImport::from_ahb(imported, scale));
                        }
                    }
                }
                RetainedStereoFrame::SideBySide(frame) => {
                    attach_frame_sync(frame, false);
                    let buffer = frame.as_ptr();
                    let picture = self.encoded_view_resolution * UVec2::new(2, 1);
                    if let Some(imported) =
                        unsafe { cache.import(buffer, self.fix_limited_range, false) }
                    {
                        let scale = picture_scale_from_size(
                            imported.size,
                            picture,
                            &self.logged_padded_main,
                        );
                        let prepared = PreparedImport::from_ahb(imported, scale);
                        eye_imports = [Some(prepared), Some(prepared)];
                    }
                }
            }

            if let Some(ref inset) = retained.foveal_inset
                && !inset.frame.is_null()
                && inset.size > 0
            {
                attach_frame_sync(&inset.frame, true);
                let inset_picture = UVec2::new(inset.size * 2, inset.size);
                // Direct eye pass samples the inset with LINEAR filtering (half-texel clamped in
                // shader so the side-by-side seam never bleeds).
                let inset_meta = InsetMeta {
                    origins: inset.origins,
                    size: inset.size,
                    edge_fade: inset.edge_fade,
                };
                if let Some(native) = inset.frame.native_vk() {
                    let (desc_set, layout_key, set_layout) =
                        cache.import_native_vk(native.view, false);
                    let inset_scale = picture_scale_from_size(
                        native.size,
                        inset_picture,
                        &self.logged_padded_inset,
                    );
                    inset_import = Some((
                        inset_meta,
                        PreparedImport::from_native_vk(
                            native.image,
                            desc_set,
                            layout_key,
                            set_layout,
                            inset_scale,
                        ),
                    ));
                } else if let Some(imported) =
                    unsafe { cache.import(inset.frame.as_ptr(), false, false) }
                {
                    let inset_scale = picture_scale_from_size(
                        imported.size,
                        inset_picture,
                        &self.logged_padded_inset,
                    );
                    inset_import =
                        Some((inset_meta, PreparedImport::from_ahb(imported, inset_scale)));
                }
            }
        }
        drop(active_ref);

        let eye_passthrough = [
            resolve_eye_passthrough(passthrough, flashlight[0]),
            resolve_eye_passthrough(passthrough, flashlight[1]),
        ];

        #[derive(Clone, Copy)]
        enum InsetDelivery {
            None,
            InlineInMainPass,
            StandaloneQuad {
                fbs: [vk::Framebuffer; 2],
                size: u32,
            },
        }
        let inset_delivery = match (inset_import.is_some(), inset_quad_targets) {
            (false, _) => InsetDelivery::None,
            (true, Some((imgs, size))) => InsetDelivery::StandaloneQuad {
                fbs: [
                    self.get_or_create_inset_quad_fb(imgs[0], size),
                    self.get_or_create_inset_quad_fb(imgs[1], size),
                ],
                size,
            },
            (true, None) => InsetDelivery::InlineInMainPass,
        };
        let use_standalone_quad = matches!(inset_delivery, InsetDelivery::StandaloneQuad { .. });

        // Pre-resolve specialized pipelines before taking `cmd_ring` lock.
        let mut eye_main_pipes: [Option<(vk::PipelineLayout, vk::Pipeline)>; 2] = [None, None];
        let mut eye_inset_pipes: [Option<(vk::PipelineLayout, vk::Pipeline)>; 2] = [None, None];
        let toe_k = tone_params[3].clamp(0.0, 1.0);
        let resolved_main_transfer = self.main_transfer.resolve(toe_k);
        let (
            main_srgb_spec,
            main_gamma_spec,
            poly_transfer,
            poly_dark_cubic,
            inv_transport_toe,
            active_main_poly,
        ) = match resolved_main_transfer {
            ResolvedMainTransfer::Exact {
                srgb_correction,
                gamma,
            } => (
                u32::from(srgb_correction),
                u32::from(gamma.is_custom()),
                0u32,
                0u32,
                u32::from(toe_k > 1e-4),
                None,
            ),
            ResolvedMainTransfer::Polynomial { poly, dark_cubic } => {
                (1u32, 0u32, 1u32, u32::from(dark_cubic), 0u32, Some(poly))
            }
        };
        let tone_shaping =
            u32::from(tone_params[0].clamp(0.0, 0.1) > 0.0 || tone_params[1].clamp(0.0, 0.5) > 0.0);
        let dither_eligible =
            self.output_quantization == OutputQuantization::Sdr8Bit && self.enable_srgb_correction;
        let dither = u32::from(tone_params[2] > 0.0 && dither_eligible);
        let eigengrau_strength = eigengrau_params[0].clamp(0.0, 0.20);
        let eigengrau = u32::from(eigengrau_strength > 0.0);
        let srgb_to_lin = |s: f32| -> f32 {
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        let strength_lin = srgb_to_lin(eigengrau_strength);
        let ceiling_lin = srgb_to_lin(eigengrau_params[1].clamp(0.02, 0.5)).max(1e-5);
        let resolved_eigengrau_params = [
            strength_lin,
            1.0 / ceiling_lin,
            eigengrau_params[2].clamp(0.0, 1.0),
            1.0 / eigengrau_params[3].clamp(1.0, 4.0),
        ];
        let frame_phase = self.frame_counter.get().wrapping_add(1);
        self.frame_counter.set(frame_phase);
        let ffe_enabled = self.foveation.is_some();
        for view_idx in 0..2 {
            let slot_idx = view_params[view_idx].swapchain_index as usize;
            let fdm_passes = self.fdm.passes_for(view_idx, slot_idx);
            let uses_fdm = fdm_passes.is_some();
            let rp = fdm_passes
                .map(|p| p.clear)
                .unwrap_or(self.eyes[view_idx].render_pass_plain);
            let pt = eye_passthrough[view_idx];
            if let Some(imp) = eye_imports[view_idx] {
                let main_spec = DirectMainSpec {
                    per_eye: u32::from(active_per_eye),
                    enable_ffe: u32::from(ffe_enabled),
                    srgb_to_linear: main_srgb_spec,
                    encoding_gamma: main_gamma_spec,
                    ycbcr_identity: 0,
                    ten_bit_yuv: 0,
                    fix_limited_range: u32::from(
                        imp.color_space.needs_limited_range_fix() && self.fix_limited_range,
                    ),
                    passthrough: pt.spec(),
                    poly_transfer,
                    tone_shaping,
                    dither,
                    poly_dark_cubic,
                    eigengrau,
                    inv_transport_toe,
                };
                eye_main_pipes[view_idx] = Some(self.get_or_create_main_pipeline(
                    imp.layout_key,
                    imp.set_layout,
                    main_spec,
                    rp,
                    uses_fdm,
                ));
            }
            if let Some((_, inset_imp)) = inset_import {
                let (blend_mode, inset_rp, inset_fdm) = match inset_delivery {
                    InsetDelivery::StandaloneQuad { .. } => (
                        InsetBlendMode::StandaloneQuad,
                        self.eyes[0].render_pass_plain_noclear,
                        false,
                    ),
                    InsetDelivery::InlineInMainPass | InsetDelivery::None => (
                        InsetBlendMode::BlendedOverMain {
                            opaque_cutout: pt.is_opaque(),
                        },
                        rp,
                        uses_fdm,
                    ),
                };
                let inset_spec = DirectInsetSpec {
                    enable_ffe: u32::from(ffe_enabled),
                    srgb_to_linear: u32::from(self.enable_srgb_correction),
                    encoding_gamma: 0,
                    poly_transfer: u32::from(self.inset_transfer_poly.is_some()),
                    tone_shaping,
                    dither,
                    eigengrau,
                    blend_mode,
                };
                eye_inset_pipes[view_idx] = Some(self.get_or_create_inset_pipeline(
                    inset_imp.layout_key,
                    inset_imp.set_layout,
                    inset_spec,
                    inset_rp,
                    inset_fdm,
                ));
            }
        }

        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: self.target_resolution.x as f32,
            height: self.target_resolution.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: self.target_resolution.x,
                height: self.target_resolution.y,
            },
        }];
        let clear_values = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            },
        }];

        let (transfer_poly_0, transfer_poly_1, main_poly_thresh) =
            active_main_poly.unwrap_or(([0.0; 4], [0.0; 4], 0.04045));
        let (inset_poly_0, inset_poly_1, inset_poly_thresh) = self
            .inset_transfer_poly
            .unwrap_or(([0.0; 4], [0.0; 4], 0.04045));
        let resolved_inset_tone_params = [
            tone_params[0].clamp(0.0, 0.1),
            tone_params[1].clamp(0.0, 0.5),
            if tone_params[2] > 0.0 && dither_eligible {
                0.5 / 255.0
            } else {
                0.0
            },
            inset_poly_thresh,
        ];
        let resolved_main_tone_params = [
            resolved_inset_tone_params[0],
            resolved_inset_tone_params[1],
            resolved_inset_tone_params[2],
            if poly_transfer != 0 {
                main_poly_thresh
            } else {
                toe_k
            },
        ];

        // Precompute exact unpadded inset output-space UV rects once per eye so both the main-eye
        // 8-gon cutout and the foveal inset pass (in-pass 24-gon or standalone OpenXR quad) reuse
        // the same geometry without duplicating `inset_output_uv_rect`.
        let zero_foveation = [Vec4::ZERO; FOVEATION_UNIFORM_VEC4_COUNT];
        let inset_geoms: [Option<(Vec2, Vec2, [f32; 4], f32, u32)>; 2] =
            std::array::from_fn(|view_idx| {
                let (inset, ..) = inset_import.as_ref()?;
                eye_inset_pipes[view_idx]?;
                let enc_size = self.encoded_view_resolution.as_vec2();
                let origin_uv = inset.origins[view_idx].as_vec2() / enc_size;
                let size_uv = Vec2::splat(inset.size as f32) / enc_size;
                let quad_uv = inset_output_uv_rect(
                    ffe_enabled,
                    foveation_data.as_ref().unwrap_or(&zero_foveation),
                    view_idx,
                    origin_uv,
                    origin_uv + size_uv,
                );
                Some((origin_uv, size_uv, quad_uv, inset.edge_fade, inset.size))
            });

        if !use_standalone_quad && inset_wait_count > 0 {
            main_wait_semaphores[main_wait_count] = inset_wait_semaphores[0];
            main_wait_count += 1;
        }

        let record_main = |cmd: vk::CommandBuffer, ring_slot: usize| {
            // `cmd_ring` has already waited on `fences[ring_slot]`, so all frames, semaphores,
            // and GPU timestamps from `FRAME_RING` submits ago are ready.
            self.ubo_ring.reset_slot(ring_slot);
            let next_timing = match (self.gpu_timer.is_some(), use_standalone_quad) {
                (false, _) => SlotTiming::None,
                (true, false) => SlotTiming::MainOnly,
                (true, true) => SlotTiming::MainAndQuad,
            };
            let prev_timing = {
                let mut slots = self.slot_resources.borrow_mut();
                let old = mem::replace(
                    &mut slots[ring_slot],
                    DirectSlotResources {
                        frames: pinned_frames,
                        wait_semaphores: pooled_semaphores,
                        wait_semaphore_count: pooled_count,
                        timing: next_timing,
                    },
                );
                // Fence for `ring_slot` has signaled, so temporary SYNC_FD payloads are
                // automatically discarded and the VkSemaphores are clean to recycle.
                self.semaphore_pool
                    .borrow_mut()
                    .extend_from_slice(&old.wait_semaphores[..old.wait_semaphore_count]);
                drop(old.frames);
                old.timing
            };

            if let Some(ref timer_cell) = self.gpu_timer {
                let mut timer = timer_cell.borrow_mut();
                let base_q = (ring_slot * 4) as u32;
                if prev_timing != SlotTiming::None {
                    let prev_had_quad_timing = prev_timing == SlotTiming::MainAndQuad;
                    let mut ts = [0u64; 4];
                    let query_slice = if prev_had_quad_timing {
                        &mut ts[..4]
                    } else {
                        &mut ts[..2]
                    };
                    let ok = unsafe {
                        device.get_query_pool_results(
                            timer.pool,
                            base_q,
                            query_slice,
                            vk::QueryResultFlags::TYPE_64,
                        )
                    }
                    .is_ok();
                    if ok {
                        let main_ticks = ts[1].wrapping_sub(ts[0]) & timer.mask;
                        let main_ms = main_ticks as f64 * timer.period_ms;
                        let quad_ms = if prev_had_quad_timing {
                            let quad_ticks = ts[3].wrapping_sub(ts[2]) & timer.mask;
                            quad_ticks as f64 * timer.period_ms
                        } else {
                            0.0
                        };
                        let total_ms = main_ms + quad_ms;
                        if main_ms >= 0.0 && quad_ms >= 0.0 && total_ms < 200.0 {
                            timer.samples += 1;
                            timer.sum_ms += total_ms;
                            timer.sum_main_ms += main_ms;
                            if prev_had_quad_timing {
                                timer.sum_quad_ms += quad_ms;
                                timer.quad_samples += 1;
                            }
                            timer.max_ms = timer.max_ms.max(total_ms);
                        }
                    }
                    if timer.window_start.elapsed() >= Duration::from_secs(5) && timer.samples > 0 {
                        if timer.quad_samples > 0 {
                            balvr_common::info!(
                                "Direct VR stream GPU over {} frames: {:.2} ms avg (main {:.2} ms, quad {:.2} ms, max {:.2} ms)",
                                timer.samples,
                                timer.sum_ms / timer.samples as f64,
                                timer.sum_main_ms / timer.samples as f64,
                                timer.sum_quad_ms / timer.quad_samples as f64,
                                timer.max_ms,
                            );
                        } else {
                            balvr_common::info!(
                                "Direct VR stream GPU over {} frames: {:.2} ms avg (max {:.2} ms)",
                                timer.samples,
                                timer.sum_ms / timer.samples as f64,
                                timer.max_ms,
                            );
                        }
                        timer.window_start = Instant::now();
                        timer.samples = 0;
                        timer.sum_ms = 0.0;
                        timer.sum_main_ms = 0.0;
                        timer.sum_quad_ms = 0.0;
                        timer.quad_samples = 0;
                        timer.max_ms = 0.0;
                    }
                }
                unsafe {
                    device.cmd_reset_query_pool(cmd, timer.pool, base_q, 2);
                    device.cmd_write_timestamp(
                        cmd,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        timer.pool,
                        base_q,
                    );
                }
            }

            // Transition / make visible external AHB images in one batched barrier before any
            // render pass begins. `src_stage = FRAGMENT_SHADER` chains after the
            // `FRAGMENT_SHADER` external `SYNC_FD` semaphore waits so texture cache
            // invalidation happens after writes complete on the producer queue.
            // When `split_quad_submit` is active, the inset image is transitioned in the second
            // command buffer after its own semaphore wait.
            let mut image_barriers = [vk::ImageMemoryBarrier::default(); 3];
            let mut barrier_count = 0usize;
            for (eye, imp) in eye_imports.iter().enumerate() {
                if let Some(imp) = *imp {
                    if !active_per_eye && eye == 1 {
                        continue;
                    }
                    image_barriers[barrier_count] = imp.to_shader_read_barrier();
                    barrier_count += 1;
                }
            }
            if !use_standalone_quad && let Some((_, inset_imp)) = inset_import {
                image_barriers[barrier_count] = inset_imp.to_shader_read_barrier();
                barrier_count += 1;
            }
            if barrier_count > 0 {
                unsafe {
                    device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &image_barriers[..barrier_count],
                    );
                }
            }

            // Update per-eye app-driven OPTIMAL FDM images for this `ring_slot` (whose fence
            // has already signaled) via a tiny 12.8 KB staging copy into
            // `FRAGMENT_DENSITY_MAP_OPTIMAL_EXT` layout before binning/rasterization.
            // Skip when neither eye has a draw (clear-only startup frames use the plain
            // render pass to avoid an Adreno 650 `vulkan.kona.so` SIGSEGV on 0-draw FDM).
            let has_any_draw =
                (0..2).any(|i| eye_imports[i].is_some() && eye_main_pipes[i].is_some());
            let mut app_fdm_fbs: [Option<vk::Framebuffer>; 2] = [None, None];
            if has_any_draw
                && let DirectFdmMode::App {
                    state: ref app_fdm_cell,
                    ..
                } = self.fdm
            {
                let mut app_fdm = app_fdm_cell.borrow_mut();
                let level = app_fdm.level;
                let mut centers_uv = [Vec2::splat(0.5); 2];
                for (view_idx, center_uv) in centers_uv.iter_mut().enumerate() {
                    *center_uv = if ffe_enabled {
                        ffe_eye_center_uv(&precomputed_ffe[view_idx], view_idx)
                    } else {
                        ndc_to_fdm_uv(fdm_centers_ndc.unwrap_or([Vec2::ZERO; 2])[view_idx])
                    };
                }
                if !app_fdm.logged_dynamic_update
                    && let Some(shifts) = foveation_center_shifts
                    && (shifts[0].length_squared() > 1e-4 || shifts[1].length_squared() > 1e-4)
                {
                    app_fdm.logged_dynamic_update = true;
                    balvr_common::info!(
                        "App-driven eye-tracked FDM updated to dynamic gaze: \
                             L shift=({:.2},{:.2}) center_uv=({:.2},{:.2}), \
                             R shift=({:.2},{:.2}) center_uv=({:.2},{:.2})",
                        shifts[0].x,
                        shifts[0].y,
                        centers_uv[0].x,
                        centers_uv[0].y,
                        shifts[1].x,
                        shifts[1].y,
                        centers_uv[1].x,
                        centers_uv[1].y,
                    );
                }
                let mut pre_barriers = [vk::ImageMemoryBarrier::default(); 2];
                let mut post_barriers = [vk::ImageMemoryBarrier::default(); 2];
                let mut copy_pairs = [(vk::Buffer::null(), vk::Image::null(), UVec2::ZERO); 2];
                let mut dirty_count = 0usize;
                let subresource = vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                };
                for (view_idx, vp) in view_params.iter().enumerate() {
                    app_fdm_fbs[view_idx] = Some(
                        app_fdm.framebuffers[view_idx][vp.swapchain_index as usize][ring_slot],
                    );
                    let center = centers_uv[view_idx];
                    let size = app_fdm.images[view_idx][ring_slot].size;
                    // Skip redundant DMA copies + TRANSFER -> FRAGMENT_DENSITY_PROCESS_EXT stalls
                    // when gaze jitter is smaller than half an FDM texel (~16 px at 80x80).
                    let half_texel = 0.5 / size.x.max(1) as f32;
                    let dirty_thresh_sq = half_texel * half_texel;
                    let effective_level = if passthrough.is_some() {
                        level.saturating_add(1).min(4)
                    } else {
                        level
                    };
                    let (fdm_cutouts, cutout_hash) = if passthrough_rects.is_empty() {
                        (Vec::new(), 0u64)
                    } else {
                        project_opaque_cutouts_for_fdm(
                            passthrough_rects,
                            eye_view_projection(&eye_views[view_idx]),
                        )
                    };
                    if app_fdm.uploaded[view_idx][ring_slot].is_some_and(|prev| {
                        prev.standalone_quad == use_standalone_quad
                            && prev.effective_level == effective_level
                            && prev.cutout_hash == cutout_hash
                            && prev.center.distance_squared(center) < dirty_thresh_sq
                    }) {
                        continue;
                    }
                    app_fdm.uploaded[view_idx][ring_slot] = Some(UploadedFdmKey {
                        center,
                        standalone_quad: use_standalone_quad,
                        effective_level,
                        cutout_hash,
                    });
                    let fdm_img = &mut app_fdm.images[view_idx][ring_slot];
                    let byte_len = (size.x as usize) * (size.y as usize) * 2;
                    if byte_len <= 16384 {
                        // Fill in cached L1 stack memory, then burst-copy into WC staging buffer.
                        let mut scratch = [0u8; 16384];
                        fill_radial_fdm(
                            &mut scratch[..byte_len],
                            size,
                            center,
                            effective_level,
                            use_standalone_quad,
                        );
                        stamp_opaque_cutouts_fdm(&mut scratch[..byte_len], size, &fdm_cutouts);
                        unsafe {
                            fdm_img
                                .staging_slice_mut()
                                .copy_from_slice(&scratch[..byte_len]);
                        }
                    } else {
                        unsafe {
                            let slice = fdm_img.staging_slice_mut();
                            fill_radial_fdm(
                                slice,
                                size,
                                center,
                                effective_level,
                                use_standalone_quad,
                            );
                            stamp_opaque_cutouts_fdm(slice, size, &fdm_cutouts);
                        }
                    }
                    copy_pairs[dirty_count] = (fdm_img.staging_buffer, fdm_img.image, size);
                    pre_barriers[dirty_count] = vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::empty())
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(fdm_img.image)
                        .subresource_range(subresource);
                    post_barriers[dirty_count] = vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::FRAGMENT_DENSITY_MAP_READ_EXT)
                        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .new_layout(vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(fdm_img.image)
                        .subresource_range(subresource);
                    dirty_count += 1;
                }
                if dirty_count > 0 {
                    unsafe {
                        device.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::TOP_OF_PIPE,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &pre_barriers[..dirty_count],
                        );
                        for &(src_buf, dst_img, size) in &copy_pairs[..dirty_count] {
                            let region = [vk::BufferImageCopy {
                                buffer_offset: 0,
                                buffer_row_length: 0,
                                buffer_image_height: 0,
                                image_subresource: vk::ImageSubresourceLayers {
                                    aspect_mask: vk::ImageAspectFlags::COLOR,
                                    mip_level: 0,
                                    base_array_layer: 0,
                                    layer_count: 1,
                                },
                                image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                                image_extent: vk::Extent3D {
                                    width: size.x,
                                    height: size.y,
                                    depth: 1,
                                },
                            }];
                            device.cmd_copy_buffer_to_image(
                                cmd,
                                src_buf,
                                dst_img,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                &region,
                            );
                        }
                        device.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::PipelineStageFlags::FRAGMENT_DENSITY_PROCESS_EXT,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &post_barriers[..dirty_count],
                        );
                    }
                }
            }

            for (view_idx, vp) in view_params.iter().enumerate() {
                let slot_idx = vp.swapchain_index as usize;
                let eye_slot = &self.eyes[view_idx].slots[slot_idx];
                let has_draw =
                    eye_imports[view_idx].is_some() && eye_main_pipes[view_idx].is_some();
                let is_identity_reproj =
                    view_params_eq(vp.input_view_params, vp.output_view_params);
                let full_opaque_draw = has_draw && is_identity_reproj;
                // Never begin an FDM render pass with 0 draws: Adreno 650's `vulkan.kona.so`
                // dereferences `NULL + 0x10` in `vkEndCommandBuffer` on an empty FDM draw list.
                let fdm_passes = if has_draw {
                    self.fdm.passes_for(view_idx, slot_idx)
                } else {
                    None
                };
                let (render_pass, framebuffer) = if let Some(passes) = fdm_passes {
                    let rp = if full_opaque_draw {
                        passes.noclear
                    } else {
                        passes.clear
                    };
                    let fb = app_fdm_fbs[view_idx]
                        .or_else(|| self.fdm.runtime_framebuffer(view_idx, slot_idx))
                        .unwrap_or(eye_slot.plain_framebuffer);
                    (rp, fb)
                } else {
                    let rp = if full_opaque_draw {
                        self.eyes[view_idx].render_pass_plain_noclear
                    } else {
                        self.eyes[view_idx].render_pass_plain
                    };
                    (rp, eye_slot.plain_framebuffer)
                };
                let rp_clear_values: &[vk::ClearValue] =
                    if full_opaque_draw { &[] } else { &clear_values };
                let rp_begin = vk::RenderPassBeginInfo::default()
                    .render_pass(render_pass)
                    .framebuffer(framebuffer)
                    .render_area(scissor[0])
                    .clear_values(rp_clear_values);

                unsafe {
                    device.cmd_begin_render_pass(cmd, &rp_begin, vk::SubpassContents::INLINE);
                }

                if let (Some(main_imp), Some((pipe_layout, pipeline))) =
                    (eye_imports[view_idx], eye_main_pipes[view_idx])
                {
                    let main_set = main_imp.descriptor_set;
                    let main_scale = main_imp.scale;
                    let transform = if is_identity_reproj {
                        Mat4::from_scale(Vec3::new(2.0, 2.0, 1.0))
                    } else {
                        compute_reprojection_transform(vp.input_view_params, vp.output_view_params)
                    };
                    let ffe_eye = precomputed_ffe[view_idx];

                    let pt = eye_passthrough[view_idx];
                    let flags = u32::from(ffe_enabled)
                        | (u32::from(active_per_eye) << 1)
                        | ((frame_phase & 0xFFFF) << 8);

                    let inset_geom = inset_geoms[view_idx];

                    let (x_lo, x_hi, y_lo, y_hi) = if ffe_enabled {
                        if view_idx == 1 {
                            (
                                1.0 - ffe_eye.bounds[2],
                                1.0 - ffe_eye.bounds[0],
                                ffe_eye.bounds[1],
                                ffe_eye.bounds[3],
                            )
                        } else {
                            (
                                ffe_eye.bounds[0],
                                ffe_eye.bounds[2],
                                ffe_eye.bounds[1],
                                ffe_eye.bounds[3],
                            )
                        }
                    } else {
                        (0.0, 1.0, 0.0, 1.0)
                    };

                    enum MainEyeDraw {
                        FullscreenQuad,
                        FfeMesh,
                        CutoutQuad { rect: [f32; 4], radius: f32 },
                        CutoutFfeMesh { rect: [f32; 4], radius: f32 },
                    }
                    let cutout = inset_geom.and_then(|(_, _, q, edge_fade, _)| {
                        let can_cutout = pt.is_opaque()
                            && edge_fade < 0.85
                            && q[0] >= x_lo + 1e-4
                            && q[2] <= x_hi - 1e-4
                            && q[1] >= y_lo + 1e-4
                            && q[3] <= y_hi - 1e-4
                            && (q[2] - q[0]) > 1e-3
                            && (q[3] - q[1]) > 1e-3;
                        // Slightly more conservative inset when the foveal inset is a separate
                        // OpenXR quad so ATW bilinear filtering never exposes a seam.
                        let safety = if use_standalone_quad { 0.95 } else { 0.96 };
                        can_cutout.then_some((q, (1.0 - edge_fade) * safety))
                    });
                    let main_draw = match (cutout, ffe_enabled) {
                        (Some((rect, radius)), true) => MainEyeDraw::CutoutFfeMesh { rect, radius },
                        (Some((rect, radius)), false) => MainEyeDraw::CutoutQuad { rect, radius },
                        (None, true) => MainEyeDraw::FfeMesh,
                        (None, false) => MainEyeDraw::FullscreenQuad,
                    };
                    let (main_draw_mode, main_quad_rect, cutout_r) = match main_draw {
                        MainEyeDraw::FullscreenQuad => (0u32, [0.0, 0.0, 1.0, 1.0], 0.0),
                        MainEyeDraw::FfeMesh => (1u32, [0.0, 0.0, 1.0, 1.0], 0.0),
                        MainEyeDraw::CutoutQuad { rect, radius }
                        | MainEyeDraw::CutoutFfeMesh { rect, radius } => (2u32, rect, radius),
                    };

                    // Draw #1: Indexed vertex-mesh FFE main eye (1,156 unique grid verts, zero
                    // per-pixel sqrt/FFE branches, and watertight 16-gon inset cutout).
                    let pt_gpu = pt.pack_gpu();
                    let main_ubo = DirectStreamUniforms {
                        reprojection_transform: transform.to_cols_array(),
                        ffe_bounds: ffe_eye.bounds,
                        ffe_center: ffe_eye.center,
                        ffe_left_arg: ffe_eye.left_arg,
                        ffe_left_out: ffe_eye.left_out,
                        ffe_right_arg: ffe_eye.right_arg,
                        ffe_right_out: ffe_eye.right_out,
                        transfer_poly_0,
                        transfer_poly_1,
                        ck_channel0: pt_gpu.ck0.to_array(),
                        ck_channel1: pt_gpu.ck1.to_array(),
                        ck_channel2: pt_gpu.ck2.to_array(),
                        main_and_inset_scale: [main_scale.x, main_scale.y, 1.0, 1.0],
                        inset_rect: [0.0, 0.0, 1.0, 1.0],
                        inset_params: [
                            cutout_r,
                            0.0,
                            self.encoding_gamma.as_shader_f32(),
                            pt_gpu.blend_alpha,
                        ],
                        quad_uv_rect: main_quad_rect,
                        meta: [view_idx as u32, pt_gpu.mode, main_draw_mode, flags],
                        tone_params: resolved_main_tone_params,
                        eigengrau_params: resolved_eigengrau_params,
                    };
                    let main_ubo_offset = self.ubo_ring.write(ring_slot, &main_ubo);

                    const FFE_FULL_INDICES: u32 = 33 * 33 * 6; // 6534
                    const FFE_CUTOUT_FIRST_INDEX: u32 = FFE_FULL_INDICES;
                    const CUTOUT_VERTS: u32 = 40 * 3; // 120 (8 frame tris + 32 16-gon ring tris)
                    const FFE_CUTOUT_INDICES: u32 = (33 * 33 - 1) * 6 + CUTOUT_VERTS; // 6648
                    unsafe {
                        device.cmd_set_viewport(cmd, 0, &viewport);
                        device.cmd_set_scissor(cmd, 0, &scissor);
                        device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                        device.cmd_bind_descriptor_sets(
                            cmd,
                            vk::PipelineBindPoint::GRAPHICS,
                            pipe_layout,
                            0,
                            &[main_set, self.ubo_ring.descriptor_set],
                            &[main_ubo_offset],
                        );
                        match main_draw {
                            MainEyeDraw::FullscreenQuad => device.cmd_draw(cmd, 6, 1, 0, 0),
                            MainEyeDraw::CutoutQuad { .. } => {
                                device.cmd_draw(cmd, CUTOUT_VERTS, 1, 0, 0)
                            }
                            MainEyeDraw::FfeMesh => {
                                device.cmd_bind_index_buffer(
                                    cmd,
                                    self.ffe_index_buffer,
                                    0,
                                    vk::IndexType::UINT16,
                                );
                                device.cmd_draw_indexed(cmd, FFE_FULL_INDICES, 1, 0, 0, 0);
                            }
                            MainEyeDraw::CutoutFfeMesh { .. } => {
                                device.cmd_bind_index_buffer(
                                    cmd,
                                    self.ffe_index_buffer,
                                    0,
                                    vk::IndexType::UINT16,
                                );
                                device.cmd_draw_indexed(
                                    cmd,
                                    FFE_CUTOUT_INDICES,
                                    1,
                                    FFE_CUTOUT_FIRST_INDEX,
                                    0,
                                    0,
                                );
                            }
                        }
                    }

                    // Draw #2: 2-ring 24-gon circular foveal 4:4:4 inset blended directly in
                    // GMEM tile memory (zero corner waste, zero `discard`, zero per-pixel FFE).
                    // Skipped when rendering into dedicated per-eye OpenXR quad swapchains.
                    if matches!(inset_delivery, InsetDelivery::InlineInMainPass)
                        && let (
                            Some((_, inset_imp)),
                            Some((inset_pipe_layout, inset_pipeline)),
                            Some((origin_uv, size_uv, quad_uv, edge_fade, inset_size)),
                        ) = (inset_import, eye_inset_pipes[view_idx], inset_geom)
                    {
                        let inset_set = &inset_imp.descriptor_set;
                        let inset_scale = inset_imp.scale;
                        let (inset_draw_mode, inset_vert_count) = if edge_fade > 0.0 {
                            (3u32, 72 * 3) // 24 inner + 48 outer ring tris
                        } else {
                            (4u32, 6u32)
                        };
                        let inset_ubo = DirectStreamUniforms {
                            reprojection_transform: transform.to_cols_array(),
                            ffe_bounds: ffe_eye.bounds,
                            ffe_center: ffe_eye.center,
                            ffe_left_arg: ffe_eye.left_arg,
                            ffe_left_out: ffe_eye.left_out,
                            ffe_right_arg: ffe_eye.right_arg,
                            ffe_right_out: ffe_eye.right_out,
                            transfer_poly_0: inset_poly_0,
                            transfer_poly_1: inset_poly_1,
                            ck_channel0: [0.0; 4],
                            ck_channel1: [0.0; 4],
                            ck_channel2: [0.0; 4],
                            main_and_inset_scale: [
                                main_scale.x,
                                main_scale.y,
                                inset_scale.x,
                                inset_scale.y,
                            ],
                            inset_rect: [origin_uv.x, origin_uv.y, size_uv.x, size_uv.y],
                            inset_params: [
                                edge_fade,
                                0.5 / inset_size as f32,
                                1.0,
                                pt_gpu.blend_alpha,
                            ],
                            quad_uv_rect: quad_uv,
                            meta: [view_idx as u32, 0, inset_draw_mode, flags],
                            tone_params: resolved_inset_tone_params,
                            eigengrau_params: resolved_eigengrau_params,
                        };
                        let inset_ubo_offset = self.ubo_ring.write(ring_slot, &inset_ubo);
                        unsafe {
                            device.cmd_bind_pipeline(
                                cmd,
                                vk::PipelineBindPoint::GRAPHICS,
                                inset_pipeline,
                            );
                            device.cmd_bind_descriptor_sets(
                                cmd,
                                vk::PipelineBindPoint::GRAPHICS,
                                inset_pipe_layout,
                                0,
                                &[*inset_set, self.ubo_ring.descriptor_set],
                                &[inset_ubo_offset],
                            );
                            device.cmd_draw(cmd, inset_vert_count, 1, 0, 0);
                        }
                    }
                }

                if !passthrough_rects.is_empty() {
                    let mut pipes = self.passthrough_rect_pipes.borrow_mut();
                    let pipe = pipes.entry(render_pass).or_insert_with(|| {
                        InlinePassthroughRectPipelines::new(
                            device,
                            self.context.core.pipeline_cache_handle(),
                            render_pass,
                        )
                    });
                    let vp = eye_view_projection(&eye_views[view_idx]).to_cols_array();
                    unsafe {
                        pipe.record(device, cmd, vp, passthrough_rects);
                    }
                }

                unsafe {
                    device.cmd_end_render_pass(cmd);
                }
            }

            if let Some(ref timer_cell) = self.gpu_timer {
                let timer = timer_cell.borrow();
                let base_q = (ring_slot * 4) as u32;
                unsafe {
                    device.cmd_write_timestamp(
                        cmd,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        timer.pool,
                        base_q + 1,
                    );
                }
            }
        };

        let rendered_quad_uvs = if let InsetDelivery::StandaloneQuad {
            fbs: quad_fbs,
            size: quad_size,
        } = inset_delivery
        {
            let record_quad = |cmd: vk::CommandBuffer, ring_slot: usize| {
                let mut quad_uvs: [Option<[f32; 4]>; 2] = [None, None];
                if let Some(ref timer_cell) = self.gpu_timer {
                    let timer = timer_cell.borrow();
                    let base_q = (ring_slot * 4) as u32;
                    unsafe {
                        device.cmd_reset_query_pool(cmd, timer.pool, base_q + 2, 2);
                        device.cmd_write_timestamp(
                            cmd,
                            vk::PipelineStageFlags::TOP_OF_PIPE,
                            timer.pool,
                            base_q + 2,
                        );
                    }
                }

                if let Some((_, inset_imp)) = inset_import {
                    let barrier = [inset_imp.to_shader_read_barrier()];
                    unsafe {
                        device.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::FRAGMENT_SHADER,
                            vk::PipelineStageFlags::FRAGMENT_SHADER,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &barrier,
                        );
                    }
                }

                if let Some((_, inset_imp)) = inset_import {
                    let inset_set = &inset_imp.descriptor_set;
                    let inset_scale = inset_imp.scale;
                    let flags = u32::from(ffe_enabled)
                        | (u32::from(active_per_eye) << 1)
                        | ((frame_phase & 0xFFFF) << 8);
                    let quad_scissor = [vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D {
                            width: quad_size,
                            height: quad_size,
                        },
                    }];
                    let quad_viewport = [vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: quad_size as f32,
                        height: quad_size as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }];
                    for view_idx in 0..2 {
                        let (
                            Some((inset_pipe_layout, inset_pipeline)),
                            Some((origin_uv, size_uv, quad_uv, edge_fade, inset_size)),
                        ) = (eye_inset_pipes[view_idx], inset_geoms[view_idx])
                        else {
                            continue;
                        };
                        quad_uvs[view_idx] = Some(quad_uv);
                        let ffe_eye = precomputed_ffe[view_idx];
                        let in_ffe_center = if ffe_enabled {
                            let (x_lo, x_hi) = if view_idx == 1 {
                                (1.0 - ffe_eye.bounds[2], 1.0 - ffe_eye.bounds[0])
                            } else {
                                (ffe_eye.bounds[0], ffe_eye.bounds[2])
                            };
                            quad_uv[0] >= x_lo + 1e-4
                                && quad_uv[2] <= x_hi - 1e-4
                                && quad_uv[1] >= ffe_eye.bounds[1] + 1e-4
                                && quad_uv[3] <= ffe_eye.bounds[3] - 1e-4
                        } else {
                            true
                        };
                        let (quad_draw_mode, quad_verts) = if in_ffe_center {
                            (6u32, 3u32)
                        } else {
                            (5u32, 8 * 8 * 6)
                        };
                        let quad_ubo = DirectStreamUniforms {
                            reprojection_transform: Mat4::IDENTITY.to_cols_array(),
                            ffe_bounds: ffe_eye.bounds,
                            ffe_center: ffe_eye.center,
                            ffe_left_arg: ffe_eye.left_arg,
                            ffe_left_out: ffe_eye.left_out,
                            ffe_right_arg: ffe_eye.right_arg,
                            ffe_right_out: ffe_eye.right_out,
                            transfer_poly_0: inset_poly_0,
                            transfer_poly_1: inset_poly_1,
                            ck_channel0: [0.0; 4],
                            ck_channel1: [0.0; 4],
                            ck_channel2: [0.0; 4],
                            main_and_inset_scale: [1.0, 1.0, inset_scale.x, inset_scale.y],
                            inset_rect: [origin_uv.x, origin_uv.y, size_uv.x, size_uv.y],
                            inset_params: [edge_fade, 0.5 / inset_size as f32, 1.0, 1.0],
                            quad_uv_rect: quad_uv,
                            meta: [view_idx as u32, 0, quad_draw_mode, flags],
                            tone_params: resolved_inset_tone_params,
                            eigengrau_params: resolved_eigengrau_params,
                        };
                        let quad_ubo_offset = self.ubo_ring.write(ring_slot, &quad_ubo);
                        let quad_rp_begin = vk::RenderPassBeginInfo::default()
                            .render_pass(self.eyes[0].render_pass_plain_noclear)
                            .framebuffer(quad_fbs[view_idx])
                            .render_area(quad_scissor[0]);
                        unsafe {
                            device.cmd_begin_render_pass(
                                cmd,
                                &quad_rp_begin,
                                vk::SubpassContents::INLINE,
                            );
                            device.cmd_set_viewport(cmd, 0, &quad_viewport);
                            device.cmd_set_scissor(cmd, 0, &quad_scissor);
                            device.cmd_bind_pipeline(
                                cmd,
                                vk::PipelineBindPoint::GRAPHICS,
                                inset_pipeline,
                            );
                            device.cmd_bind_descriptor_sets(
                                cmd,
                                vk::PipelineBindPoint::GRAPHICS,
                                inset_pipe_layout,
                                0,
                                &[*inset_set, self.ubo_ring.descriptor_set],
                                &[quad_ubo_offset],
                            );
                            device.cmd_draw(cmd, quad_verts, 1, 0, 0);
                            device.cmd_end_render_pass(cmd);
                        }
                    }
                }

                if let Some(ref timer_cell) = self.gpu_timer {
                    let timer = timer_cell.borrow();
                    let base_q = (ring_slot * 4) as u32;
                    unsafe {
                        device.cmd_write_timestamp(
                            cmd,
                            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                            timer.pool,
                            base_q + 3,
                        );
                    }
                }
                quad_uvs
            };
            self.context.cmd_ring.borrow_mut().record_and_submit_split(
                &main_wait_semaphores[..main_wait_count],
                &wait_stages[..main_wait_count],
                &inset_wait_semaphores[..inset_wait_count],
                &wait_stages[..inset_wait_count],
                record_main,
                record_quad,
            )
        } else {
            self.context
                .cmd_ring
                .borrow_mut()
                .record_and_submit_with_waits(
                    &main_wait_semaphores[..main_wait_count],
                    &wait_stages[..main_wait_count],
                    record_main,
                );
            [None, None]
        };

        match rendered_quad_uvs {
            [Some(l), Some(r)] => Some([l, r]),
            _ => None,
        }
    }
}

/// Evaluates the 1D FFE unsqueeze curve (output UV -> encoded UV, before `view_idx == 1` flip).
#[cfg(test)]
#[expect(clippy::too_many_arguments)]
fn ffe_unsqueeze_axis(
    u: f32,
    view_ratio: f32,
    edge_ratio: f32,
    c1: f32,
    c2: f32,
    lo_bound: f32,
    hi_bound: f32,
    a_left: f32,
    b_left: f32,
    a_right: f32,
    b_right: f32,
    c_right: f32,
) -> f32 {
    let squeezed = if u < lo_bound {
        (-b_left + (b_left * b_left + 4.0 * a_left * u).max(0.0).sqrt()) / (2.0 * a_left)
    } else if u > hi_bound {
        (-b_right
            + (b_right * b_right - 4.0 * (c_right - a_right * u))
                .max(0.0)
                .sqrt())
            / (2.0 * a_right)
    } else {
        (u - c1) * edge_ratio / c2
    };
    squeezed * view_ratio
}

/// Exact O(1) inverse of the 1D FFE unsqueeze curve (encoded UV -> output eye UV, before
/// `view_idx == 1` flip) so Draw #2's quad tightly bounds the foveal inset without CPU `sqrt()`s.
#[expect(clippy::too_many_arguments)]
fn invert_ffe_axis(
    target_enc: f32,
    view_ratio: f32,
    edge_ratio: f32,
    c1: f32,
    c2: f32,
    lo_bound: f32,
    hi_bound: f32,
    a_left: f32,
    b_left: f32,
    a_right: f32,
    b_right: f32,
    c_right: f32,
) -> f32 {
    let s = safe_div(target_enc, view_ratio).clamp(0.0, 1.0);
    let s_lo = safe_div((lo_bound - c1) * edge_ratio, c2);
    let s_hi = safe_div((hi_bound - c1) * edge_ratio, c2);
    let u = if s < s_lo {
        a_left * s * s + b_left * s
    } else if s > s_hi {
        a_right * s * s + b_right * s + safe_div(c_right, a_right)
    } else {
        c1 + safe_div(s * c2, edge_ratio)
    };
    u.clamp(0.0, 1.0)
}

fn inset_output_uv_rect(
    ffe_enabled: bool,
    foveation: &[Vec4; FOVEATION_UNIFORM_VEC4_COUNT],
    view_idx: usize,
    enc_min: Vec2,
    enc_max: Vec2,
) -> [f32; 4] {
    if !ffe_enabled {
        return [
            enc_min.x.clamp(0.0, 1.0),
            enc_min.y.clamp(0.0, 1.0),
            enc_max.x.clamp(0.0, 1.0),
            enc_max.y.clamp(0.0, 1.0),
        ];
    }
    let view_ratio = foveation[0].truncate(); // xy
    let edge_ratio = Vec2::new(foveation[0].z, foveation[0].w);
    let base = 1 + view_idx * FOVEATION_EYE_UNIFORM_VEC4_COUNT;
    let c1 = Vec2::new(foveation[base].x, foveation[base].y);
    let c2 = Vec2::new(foveation[base].z, foveation[base].w);
    let lo_bound = Vec2::new(foveation[base + 1].x, foveation[base + 1].y);
    let hi_bound = Vec2::new(foveation[base + 1].z, foveation[base + 1].w);
    let a_left = Vec2::new(foveation[base + 2].x, foveation[base + 2].y);
    let b_left = Vec2::new(foveation[base + 2].z, foveation[base + 2].w);
    let a_right = Vec2::new(foveation[base + 3].x, foveation[base + 3].y);
    let b_right = Vec2::new(foveation[base + 3].z, foveation[base + 3].w);
    let c_right = Vec2::new(foveation[base + 4].x, foveation[base + 4].y);

    // For eye 1, the shader flips both input uv.x and output corrected_uv.x around 0.5.
    let (enc_x0, enc_x1) = if view_idx == 1 {
        (1.0 - enc_max.x, 1.0 - enc_min.x)
    } else {
        (enc_min.x, enc_max.x)
    };
    let u_x0 = invert_ffe_axis(
        enc_x0,
        view_ratio.x,
        edge_ratio.x,
        c1.x,
        c2.x,
        lo_bound.x,
        hi_bound.x,
        a_left.x,
        b_left.x,
        a_right.x,
        b_right.x,
        c_right.x,
    );
    let u_x1 = invert_ffe_axis(
        enc_x1,
        view_ratio.x,
        edge_ratio.x,
        c1.x,
        c2.x,
        lo_bound.x,
        hi_bound.x,
        a_left.x,
        b_left.x,
        a_right.x,
        b_right.x,
        c_right.x,
    );
    let (out_x0, out_x1) = if view_idx == 1 {
        (1.0 - u_x1, 1.0 - u_x0)
    } else {
        (u_x0, u_x1)
    };
    let out_y0 = invert_ffe_axis(
        enc_min.y,
        view_ratio.y,
        edge_ratio.y,
        c1.y,
        c2.y,
        lo_bound.y,
        hi_bound.y,
        a_left.y,
        b_left.y,
        a_right.y,
        b_right.y,
        c_right.y,
    );
    let out_y1 = invert_ffe_axis(
        enc_max.y,
        view_ratio.y,
        edge_ratio.y,
        c1.y,
        c2.y,
        lo_bound.y,
        hi_bound.y,
        a_left.y,
        b_left.y,
        a_right.y,
        b_right.y,
        c_right.y,
    );
    [
        out_x0.clamp(0.0, 1.0),
        out_y0.clamp(0.0, 1.0),
        out_x1.clamp(0.0, 1.0),
        out_y1.clamp(0.0, 1.0),
    ]
}

impl Drop for DirectStreamBackend {
    fn drop(&mut self) {
        self.context.save_pipeline_cache();
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            for slot in self.slot_resources.get_mut() {
                for &sem in &slot.wait_semaphores[..slot.wait_semaphore_count] {
                    device.destroy_semaphore(sem, None);
                }
                slot.wait_semaphore_count = 0;
                slot.frames = [None, None, None];
            }
            for sem in self.semaphore_pool.get_mut().drain(..) {
                device.destroy_semaphore(sem, None);
            }
            if let Some(ref timer) = self.gpu_timer {
                device.destroy_query_pool(timer.borrow().pool, None);
            }
            device.destroy_buffer(self.ffe_index_buffer, None);
            device.free_memory(self.ffe_index_memory, None);
            for (_, cached) in self.main_pipelines.get_mut().drain() {
                device.destroy_pipeline(cached.pipeline, None);
                device.destroy_pipeline_layout(cached.layout, None);
            }
            for (_, cached) in self.inset_pipelines.get_mut().drain() {
                device.destroy_pipeline(cached.pipeline, None);
                device.destroy_pipeline_layout(cached.layout, None);
            }
            for (_, (view, fb)) in self.inset_quad_fbs.get_mut().drain() {
                device.destroy_framebuffer(fb, None);
                device.destroy_image_view(view, None);
            }
            match &mut self.fdm {
                DirectFdmMode::Disabled => {}
                DirectFdmMode::Runtime { passes, slots } => {
                    for eye_slots in slots {
                        for slot in eye_slots.iter().flatten() {
                            device.destroy_framebuffer(slot.fdm_framebuffer, None);
                            device.destroy_image_view(slot.fdm_view, None);
                        }
                    }
                    for p in passes.iter().flatten() {
                        device.destroy_render_pass(p.clear, None);
                        device.destroy_render_pass(p.noclear, None);
                    }
                }
                DirectFdmMode::App { passes, state } => {
                    let app_fdm = state.get_mut();
                    for eye_fbs in &app_fdm.framebuffers {
                        for ring_fbs in eye_fbs {
                            for &fb in ring_fbs {
                                device.destroy_framebuffer(fb, None);
                            }
                        }
                    }
                    for eye_imgs in &mut app_fdm.images {
                        for img in eye_imgs {
                            img.destroy(device);
                        }
                    }
                    for p in passes {
                        device.destroy_render_pass(p.clear, None);
                        device.destroy_render_pass(p.noclear, None);
                    }
                }
            }
            for pipe in self.passthrough_rect_pipes.get_mut().values() {
                pipe.destroy(device);
            }
            for eye in &self.eyes {
                for slot in &eye.slots {
                    device.destroy_framebuffer(slot.plain_framebuffer, None);
                    device.destroy_image_view(slot.color_view, None);
                }
                device.destroy_render_pass(eye.render_pass_plain, None);
                device.destroy_render_pass(eye.render_pass_plain_noclear, None);
            }
            device.destroy_shader_module(self.vert_module, None);
            device.destroy_shader_module(self.frag_module, None);
            device.destroy_shader_module(self.inset_frag_module, None);
        }
        self.context.clear_ahb_cache();
    }
}

// ============================================================================
// Staged native Vulkan backend (SGSR upscaling / Chroma 4:2:0 preview)
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy)]
struct StagedPushConstants {
    reprojection_transform: [f32; 16],
    view_idx: u32,
    passthrough_mode: u32,
    blend_alpha: f32,
    flashlight: u32,
    ck_channel0: [f32; 4],
    ck_channel1: [f32; 4],
    ck_channel2: [f32; 4],
}

const _: () = assert!(
    mem::size_of::<StagedPushConstants>() as u32 <= MAX_PUSH_CONSTANTS_SIZE,
    "Staged push constants size exceeds the maximum size"
);

#[repr(C)]
#[derive(Clone, Copy)]
struct StagedSpecData {
    enable_srgb_correction: vk::Bool32,
    encoding_gamma: f32,
    enable_upscaling: vk::Bool32,
    upscale_use_edge_direction: vk::Bool32,
    upscale_edge_threshold: f32,
    upscale_edge_sharpness: f32,
    enable_ffe: vk::Bool32,
    chroma_420_preview: vk::Bool32,
}

struct StagedViewObjects {
    staging_image: vk::Image,
    staging_memory: vk::DeviceMemory,
    staging_view: vk::ImageView,
    desc_set: vk::DescriptorSet,
    swapchain_views: Vec<vk::ImageView>,
    framebuffers: Vec<vk::Framebuffer>,
}

struct StagedFoveationCache {
    config: BalvrFoveatedEncodingParams,
    bytes: [u8; FOVEATION_UNIFORM_SIZE],
    last_center_shifts: Option<[Vec2; 2]>,
}

impl StagedFoveationCache {
    fn new(config: BalvrFoveatedEncodingParams) -> Self {
        let uniforms = foveated_encoding_data(&config, config.center_shifts.map(Vec2::from_array));
        let bytes = foveation_uniform_bytes(&uniforms);
        Self {
            config,
            bytes,
            last_center_shifts: None,
        }
    }

    fn update_center_shifts(&mut self, foveation_center_shifts: Option<[Vec2; 2]>) {
        if self.last_center_shifts != foveation_center_shifts {
            let center_shifts = foveation_center_shifts
                .unwrap_or_else(|| self.config.center_shifts.map(Vec2::from_array));
            let uniforms = foveated_encoding_data(&self.config, center_shifts);
            self.bytes = foveation_uniform_bytes(&uniforms);
            self.last_center_shifts = foveation_center_shifts;
        }
    }
}

struct StagedStreamBackend {
    context: Rc<GraphicsContext>,
    target_resolution: UVec2,
    // Dropped first in `Drop` so `StagingRenderer` destroys its views/framebuffers before
    // `views_objects`'s `staging_image` handles are freed.
    staging_renderer: Option<StagingRenderer>,
    render_pass: vk::RenderPass,
    passthrough_rect_pipes: RefCell<Option<InlinePassthroughRectPipelines>>,
    vert_module: vk::ShaderModule,
    frag_module: vk::ShaderModule,
    tex_set_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    sampler: vk::Sampler,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    foveation_ring: DynamicUboRing,
    views_objects: [StagedViewObjects; 2],
    foveation: Option<RefCell<StagedFoveationCache>>,
    has_staged_frame: Cell<bool>,
}

impl StagedStreamBackend {
    #[expect(clippy::too_many_arguments)]
    fn new(
        context: Rc<GraphicsContext>,
        base_view_resolution: UVec2,
        target_view_resolution: UVec2,
        swapchain_textures: [Vec<u64>; 2],
        target_format: i64,
        foveated_encoding: Option<BalvrFoveatedEncodingParams>,
        enable_srgb_correction: bool,
        fix_limited_range: bool,
        ten_bit: bool,
        encoding_gamma: f32,
        upscaling: Option<UpscalingConfig>,
        chroma_420_preview: bool,
    ) -> Self {
        let core = context.vk_core();
        let device = &core.device;
        let target_vk_format = vk::Format::from_raw(target_format as i32);
        let staging_format_vk = match target_vk_format {
            vk::Format::R8G8B8A8_SRGB => vk::Format::R8G8B8A8_UNORM,
            other => other,
        };

        let staging_resolution = foveated_encoding
            .as_ref()
            .map(|config| UVec2::from_array(config.encoded_view_resolution))
            .unwrap_or(base_view_resolution);
        let foveation =
            foveated_encoding.map(|config| RefCell::new(StagedFoveationCache::new(config)));
        let foveation_ring = DynamicUboRing::new(core, 2, FOVEATION_UNIFORM_SIZE as u64);

        let attachments = [vk::AttachmentDescription::default()
            .format(target_vk_format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let color_refs = [vk::AttachmentReference {
            attachment: 0,
            layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        }];
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color_refs)];
        let dependencies = [vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
        let render_pass = unsafe {
            device
                .create_render_pass(
                    &vk::RenderPassCreateInfo::default()
                        .attachments(&attachments)
                        .subpasses(&subpasses)
                        .dependencies(&dependencies),
                    None,
                )
                .expect("vkCreateRenderPass (staged stream) failed")
        };

        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let tex_set_layout = unsafe {
            device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .expect("vkCreateDescriptorSetLayout (staged stream) failed")
        };
        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 2,
        }];
        let desc_pool = unsafe {
            device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(2)
                        .pool_sizes(&pool_sizes),
                    None,
                )
                .expect("vkCreateDescriptorPool (staged stream) failed")
        };
        let sampler = create_linear_clamp_sampler(device);

        let set_layouts = [tex_set_layout, foveation_ring.set_layout];
        let push_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: mem::size_of::<StagedPushConstants>() as u32,
        }];
        let pipeline_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&set_layouts)
                        .push_constant_ranges(&push_ranges),
                    None,
                )
                .expect("vkCreatePipelineLayout (staged stream) failed")
        };

        let vert_module = create_shader_module(device, STREAM_STAGED_VERT_SPV);
        let frag_module = create_shader_module(device, STREAM_STAGED_FRAG_SPV);

        let spec_data = StagedSpecData {
            enable_srgb_correction: vk::Bool32::from(enable_srgb_correction),
            encoding_gamma,
            enable_upscaling: vk::Bool32::from(upscaling.is_some()),
            upscale_use_edge_direction: vk::Bool32::from(
                upscaling.as_ref().map_or(true, |u| u.edge_direction),
            ),
            upscale_edge_threshold: upscaling
                .as_ref()
                .map_or(4.0 / 255.0, |u| u.edge_threshold / 255.0),
            upscale_edge_sharpness: upscaling.as_ref().map_or(2.0, |u| u.edge_sharpness),
            enable_ffe: vk::Bool32::from(foveated_encoding.is_some()),
            chroma_420_preview: vk::Bool32::from(chroma_420_preview),
        };
        let spec_entries = [
            vk::SpecializationMapEntry {
                constant_id: 0,
                offset: 0,
                size: 4,
            },
            vk::SpecializationMapEntry {
                constant_id: 1,
                offset: 4,
                size: 4,
            },
            vk::SpecializationMapEntry {
                constant_id: 2,
                offset: 8,
                size: 4,
            },
            vk::SpecializationMapEntry {
                constant_id: 3,
                offset: 12,
                size: 4,
            },
            vk::SpecializationMapEntry {
                constant_id: 4,
                offset: 16,
                size: 4,
            },
            vk::SpecializationMapEntry {
                constant_id: 5,
                offset: 20,
                size: 4,
            },
            vk::SpecializationMapEntry {
                constant_id: 6,
                offset: 24,
                size: 4,
            },
            vk::SpecializationMapEntry {
                constant_id: 7,
                offset: 28,
                size: 4,
            },
        ];
        let spec_info = vk::SpecializationInfo::default()
            .map_entries(&spec_entries)
            .data(as_bytes(&spec_data));

        let entry = main_entry_name();
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vert_module)
                .name(entry),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(frag_module)
                .name(entry)
                .specialization_info(&spec_info),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_attachments = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(false)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let color_blend =
            vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);

        let pipe_info = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic)
            .layout(pipeline_layout)
            .render_pass(render_pass)
            .subpass(0)];
        let pipeline = unsafe {
            device
                .create_graphics_pipelines(core.pipeline_cache_handle(), &pipe_info, None)
                .expect("vkCreateGraphicsPipelines (staged stream) failed")[0]
        };

        let alloc_layouts = [tex_set_layout, tex_set_layout];
        let desc_sets = unsafe {
            device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(&alloc_layouts),
                )
                .expect("vkAllocateDescriptorSets (staged stream) failed")
        };

        let mut views_objects = Vec::with_capacity(2);
        let mut staging_images = [vk::Image::null(); 2];
        for (eye, target_swapchain) in swapchain_textures.iter().enumerate() {
            let (staging_image, staging_memory) = create_image_2d(
                core,
                staging_resolution,
                staging_format_vk,
                1,
                vk::ImageUsageFlags::COLOR_ATTACHMENT
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::TRANSFER_DST,
            );
            let staging_view = create_image_view_2d(
                device,
                staging_image,
                staging_format_vk,
                vk::ImageAspectFlags::COLOR,
                0,
                1,
            );
            staging_images[eye] = staging_image;

            let img_info = [vk::DescriptorImageInfo {
                sampler,
                image_view: staging_view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            let write = [vk::WriteDescriptorSet::default()
                .dst_set(desc_sets[eye])
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&img_info)];
            unsafe {
                device.update_descriptor_sets(&write, &[]);
            }

            let mut swapchain_views = Vec::with_capacity(target_swapchain.len());
            let mut framebuffers = Vec::with_capacity(target_swapchain.len());
            for &raw_img in target_swapchain {
                let view = create_image_view_2d(
                    device,
                    vk::Image::from_raw(raw_img),
                    target_vk_format,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    1,
                );
                let att = [view];
                let fb = unsafe {
                    device
                        .create_framebuffer(
                            &vk::FramebufferCreateInfo::default()
                                .render_pass(render_pass)
                                .attachments(&att)
                                .width(target_view_resolution.x)
                                .height(target_view_resolution.y)
                                .layers(1),
                            None,
                        )
                        .expect("vkCreateFramebuffer (staged stream) failed")
                };
                swapchain_views.push(view);
                framebuffers.push(fb);
            }

            views_objects.push(StagedViewObjects {
                staging_image,
                staging_memory,
                staging_view,
                desc_set: desc_sets[eye],
                swapchain_views,
                framebuffers,
            });
        }

        // Clear both staging images to black and place them in SHADER_READ_ONLY_OPTIMAL.
        context
            .cmd_ring
            .borrow_mut()
            .record_and_submit(|cmd, _| unsafe {
                let clear = vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                };
                let range = vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                };
                for &img in &staging_images {
                    cmd_image_barrier(
                        device,
                        cmd,
                        img,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        1,
                        vk::ImageLayout::UNDEFINED,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::AccessFlags::empty(),
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::TRANSFER,
                    );
                    device.cmd_clear_color_image(
                        cmd,
                        img,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &clear,
                        &[range],
                    );
                    cmd_image_barrier(
                        device,
                        cmd,
                        img,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        1,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::AccessFlags::SHADER_READ,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                    );
                }
            });

        let staging_renderer = StagingRenderer::new(
            Rc::clone(&context),
            staging_images,
            staging_format_vk,
            staging_resolution,
            fix_limited_range,
            ten_bit,
            cfg!(debug_assertions) && target_vk_format != vk::Format::R16G16B16A16_SFLOAT,
        );

        Self {
            context,
            target_resolution: target_view_resolution,
            staging_renderer: Some(staging_renderer),
            render_pass,
            passthrough_rect_pipes: RefCell::new(None),
            vert_module,
            frag_module,
            tex_set_layout,
            desc_pool,
            sampler,
            pipeline_layout,
            pipeline,
            foveation_ring,
            views_objects: views_objects.try_into().ok().unwrap(),
            foveation,
            has_staged_frame: Cell::new(false),
        }
    }

    fn reset_frame(&self) {
        self.has_staged_frame.set(false);
        if let Some(staging) = self.staging_renderer.as_ref() {
            staging.clear_slots();
        }
        self.context.clear_ahb_cache();
    }

    #[expect(clippy::too_many_arguments)]
    fn render(
        &self,
        frames: [Option<DecodedFrame>; 2],
        per_eye: bool,
        foveal_inset: Option<FovealInset>,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        flashlight: [[Option<FlashlightHole>; 2]; 2],
        foveation_center_shifts: Option<[Vec2; 2]>,
        _fdm_centers_ndc: Option<[Vec2; 2]>,
        transport_toe_k: f32,
        passthrough_rects: &[PassthroughRectDraw],
        eye_views: &[ViewParams; 2],
    ) {
        let complete_input = frames[0].as_ref().is_some_and(|f| !f.is_null())
            && (!per_eye || frames[1].as_ref().is_some_and(|f| !f.is_null()));
        if complete_input {
            for f in frames.iter().flatten() {
                f.wait_acquire_fence_cpu();
            }
            if let Some(staging) = self.staging_renderer.as_ref() {
                staging.render(frames, per_eye, foveal_inset, transport_toe_k);
            }
            self.has_staged_frame.set(true);
        }

        let foveation_data = if let Some(ref fov_cell) = self.foveation {
            let mut fov = fov_cell.borrow_mut();
            fov.update_center_shifts(foveation_center_shifts);
            fov.bytes
        } else {
            [0u8; FOVEATION_UNIFORM_SIZE]
        };

        let device = self.context.ash_device();
        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: self.target_resolution.x as f32,
            height: self.target_resolution.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: self.target_resolution.x,
                height: self.target_resolution.y,
            },
        }];
        let clear_values = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            },
        }];
        let has_frame = self.has_staged_frame.get();
        let eye_passthrough = [
            resolve_eye_passthrough(passthrough, flashlight[0]),
            resolve_eye_passthrough(passthrough, flashlight[1]),
        ];

        self.context
            .cmd_ring
            .borrow_mut()
            .record_and_submit(|cmd, slot| unsafe {
                self.foveation_ring.reset_slot(slot);
                let ubo_offset = self.foveation_ring.write(slot, &foveation_data);

                for (view_idx, vp) in view_params.iter().enumerate() {
                    device.cmd_begin_render_pass(
                        cmd,
                        &vk::RenderPassBeginInfo::default()
                            .render_pass(self.render_pass)
                            .framebuffer(
                                self.views_objects[view_idx].framebuffers
                                    [vp.swapchain_index as usize],
                            )
                            .render_area(scissor[0])
                            .clear_values(&clear_values),
                        vk::SubpassContents::INLINE,
                    );

                    if has_frame {
                        let transform = compute_reprojection_transform(
                            vp.input_view_params,
                            vp.output_view_params,
                        );
                        let pt_gpu = eye_passthrough[view_idx].pack_gpu();
                        let pc = StagedPushConstants {
                            reprojection_transform: transform.to_cols_array(),
                            view_idx: view_idx as u32,
                            passthrough_mode: pt_gpu.mode,
                            blend_alpha: pt_gpu.blend_alpha,
                            flashlight: u32::from(pt_gpu.flashlight),
                            ck_channel0: pt_gpu.ck0.to_array(),
                            ck_channel1: pt_gpu.ck1.to_array(),
                            ck_channel2: pt_gpu.ck2.to_array(),
                        };

                        device.cmd_set_viewport(cmd, 0, &viewport);
                        device.cmd_set_scissor(cmd, 0, &scissor);
                        device.cmd_bind_pipeline(
                            cmd,
                            vk::PipelineBindPoint::GRAPHICS,
                            self.pipeline,
                        );
                        device.cmd_bind_descriptor_sets(
                            cmd,
                            vk::PipelineBindPoint::GRAPHICS,
                            self.pipeline_layout,
                            0,
                            &[
                                self.views_objects[view_idx].desc_set,
                                self.foveation_ring.descriptor_set,
                            ],
                            &[ubo_offset],
                        );
                        device.cmd_push_constants(
                            cmd,
                            self.pipeline_layout,
                            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                            0,
                            as_bytes(&pc),
                        );
                        device.cmd_draw(cmd, 4, 1, 0, 0);
                    }

                    if !passthrough_rects.is_empty() {
                        let mut pipes = self.passthrough_rect_pipes.borrow_mut();
                        let pipe = pipes.get_or_insert_with(|| {
                            InlinePassthroughRectPipelines::new(
                                device,
                                self.context.core.pipeline_cache_handle(),
                                self.render_pass,
                            )
                        });
                        let vp = eye_view_projection(&eye_views[view_idx]).to_cols_array();
                        pipe.record(device, cmd, vp, passthrough_rects);
                    }

                    device.cmd_end_render_pass(cmd);
                }
            });
    }
}

impl Drop for StagedStreamBackend {
    fn drop(&mut self) {
        self.context.wait_idle();
        // Drop `StagingRenderer` first so its views/framebuffers referencing `staging_image` are
        // destroyed before we destroy the staging images themselves.
        drop(self.staging_renderer.take());
        let device = self.context.ash_device();
        unsafe {
            if let Some(pipe) = self.passthrough_rect_pipes.get_mut().take() {
                pipe.destroy(device);
            }
            for view_obj in &self.views_objects {
                for &fb in &view_obj.framebuffers {
                    device.destroy_framebuffer(fb, None);
                }
                for &view in &view_obj.swapchain_views {
                    device.destroy_image_view(view, None);
                }
                device.destroy_image_view(view_obj.staging_view, None);
                device.destroy_image(view_obj.staging_image, None);
                device.free_memory(view_obj.staging_memory, None);
            }
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_pool(self.desc_pool, None);
            device.destroy_descriptor_set_layout(self.tex_set_layout, None);
            device.destroy_sampler(self.sampler, None);
            device.destroy_shader_module(self.vert_module, None);
            device.destroy_shader_module(self.frag_module, None);
            device.destroy_render_pass(self.render_pass, None);
        }
    }
}

// ============================================================================
// Shared math & parameter helpers
// ============================================================================

fn compute_reprojection_transform(input: ViewParams, output: ViewParams) -> Mat4 {
    let input_fov = input.fov;

    let tanl = f32::tan(input_fov.left);
    let tanr = f32::tan(input_fov.right);
    let tanu = f32::tan(input_fov.up);
    let tand = f32::tan(input_fov.down);

    let width = tanr - tanl;
    let height = tanu - tand;
    let quad_depth = 1000.0;

    let output_mat4 =
        Mat4::from_translation(output.pose.position) * Mat4::from_quat(output.pose.orientation);
    let input_mat4 =
        Mat4::from_translation(input.pose.position) * Mat4::from_quat(input.pose.orientation);

    // The image is at z = -1.0, so we use tangents for the size
    let model_mat = Mat4::from_translation(Vec3 {
        x: 0.0,
        y: 0.0,
        z: -quad_depth * 0.5,
    }) * Mat4::from_scale(Vec3::new(quad_depth, quad_depth, quad_depth * 0.5))
        * Mat4::from_translation(Vec3::new(width / 2.0 + tanl, height / 2.0 + tand, -1.0))
        * Mat4::from_scale(Vec3::new(width, height, 1.));
    let view_mat = output_mat4.inverse() * input_mat4;
    let proj_mat = super::projection_from_fov(output.fov);

    proj_mat * view_mat * model_mat
}

#[derive(Clone, Copy)]
enum ChromaKeySpace {
    Rgb,
    Hsv,
}

#[derive(Clone, Copy)]
enum ResolvedEyePassthrough {
    Opaque,
    Blend {
        alpha: f32,
    },
    ChromaKey {
        space: ChromaKeySpace,
        channels: [Vec4; 3],
    },
    Flashlight {
        blend_alpha: f32,
        holes: [Option<FlashlightHole>; 2],
    },
}

#[derive(Clone, Copy)]
struct PackedEyePassthrough {
    mode: u32,
    blend_alpha: f32,
    flashlight: bool,
    ck0: Vec4,
    ck1: Vec4,
    ck2: Vec4,
}

impl ResolvedEyePassthrough {
    fn is_opaque(self) -> bool {
        matches!(self, Self::Opaque)
    }

    fn spec(self) -> DirectPassthroughSpec {
        match self {
            Self::Opaque | Self::Blend { .. } => DirectPassthroughSpec::NoneOrBlend,
            Self::ChromaKey {
                space: ChromaKeySpace::Rgb,
                ..
            } => DirectPassthroughSpec::RgbChromaKey,
            Self::ChromaKey {
                space: ChromaKeySpace::Hsv,
                ..
            } => DirectPassthroughSpec::HsvChromaKey,
            Self::Flashlight { .. } => DirectPassthroughSpec::Flashlight,
        }
    }

    fn pack_gpu(self) -> PackedEyePassthrough {
        match self {
            Self::Opaque => PackedEyePassthrough {
                mode: 0,
                blend_alpha: 1.0,
                flashlight: false,
                ck0: Vec4::ZERO,
                ck1: Vec4::ZERO,
                ck2: Vec4::ZERO,
            },
            Self::Blend { alpha } => PackedEyePassthrough {
                mode: 0,
                blend_alpha: alpha,
                flashlight: false,
                ck0: Vec4::ZERO,
                ck1: Vec4::ZERO,
                ck2: Vec4::ZERO,
            },
            Self::ChromaKey { space, channels } => PackedEyePassthrough {
                mode: match space {
                    ChromaKeySpace::Rgb => 1,
                    ChromaKeySpace::Hsv => 2,
                },
                blend_alpha: 1.0,
                flashlight: false,
                ck0: channels[0],
                ck1: channels[1],
                ck2: channels[2],
            },
            Self::Flashlight { blend_alpha, holes } => {
                let hole_vec = |h: Option<FlashlightHole>| match h {
                    Some(hole) => Vec4::new(
                        hole.center_px.x,
                        hole.center_px.y,
                        hole.radius_px,
                        hole.feather_px,
                    ),
                    None => Vec4::ZERO,
                };
                PackedEyePassthrough {
                    mode: 0,
                    blend_alpha,
                    flashlight: true,
                    ck0: hole_vec(holes[0]),
                    ck1: hole_vec(holes[1]),
                    ck2: Vec4::ZERO,
                }
            }
        }
    }
}

fn resolve_eye_passthrough(
    config: Option<&PassthroughMode>,
    holes: [Option<FlashlightHole>; 2],
) -> ResolvedEyePassthrough {
    if holes[0].is_some() || holes[1].is_some() {
        let blend_alpha = match config {
            Some(PassthroughMode::Blend { threshold, .. }) => 1.0 - threshold,
            _ => 1.0,
        };
        return ResolvedEyePassthrough::Flashlight { blend_alpha, holes };
    }
    const DEG_TO_NORM: f32 = 1. / 360.;
    match config {
        None => ResolvedEyePassthrough::Opaque,
        Some(PassthroughMode::Blend { threshold, .. }) => {
            let alpha = 1.0 - threshold;
            if alpha >= 0.999 {
                ResolvedEyePassthrough::Opaque
            } else {
                ResolvedEyePassthrough::Blend { alpha }
            }
        }
        Some(PassthroughMode::RgbChromaKey(config)) => {
            let norm = |v| v as f32 / 255.;
            let red = norm(config.red);
            let green = norm(config.green);
            let blue = norm(config.blue);
            let thresh = norm(config.distance_threshold);
            let up_feather = 1. + config.feathering;
            let down_feather = 1. - config.feathering;
            let range_vec =
                thresh * Vec4::new(-up_feather, -down_feather, down_feather, up_feather);
            ResolvedEyePassthrough::ChromaKey {
                space: ChromaKeySpace::Rgb,
                channels: [red + range_vec, green + range_vec, blue + range_vec],
            }
        }
        Some(PassthroughMode::HsvChromaKey(config)) => ResolvedEyePassthrough::ChromaKey {
            space: ChromaKeySpace::Hsv,
            channels: [
                Vec4::new(
                    config.hue_start_max_deg,
                    config.hue_start_min_deg,
                    config.hue_end_min_deg,
                    config.hue_end_max_deg,
                ) * DEG_TO_NORM,
                Vec4::new(
                    config.saturation_start_max,
                    config.saturation_start_min,
                    config.saturation_end_min,
                    config.saturation_end_max,
                ),
                Vec4::new(
                    config.value_start_max,
                    config.value_start_min,
                    config.value_end_min,
                    config.value_end_max,
                ),
            ],
        },
    }
}

pub(crate) fn foveated_encoding_data(
    config: &BalvrFoveatedEncodingParams,
    center_shifts: [Vec2; 2],
) -> [Vec4; FOVEATION_UNIFORM_VEC4_COUNT] {
    let center_size_aligned = Vec2::from_array(config.center_size);
    let edge_ratio = Vec2::from_array(config.edge_ratio);
    let view_ratio_aligned = Vec2::from_array(config.view_ratio);

    let c0 = (1. - center_size_aligned) * 0.5;
    let c2 = (edge_ratio - 1.) * center_size_aligned + 1.;

    let mut uniforms = [Vec4::ZERO; FOVEATION_UNIFORM_VEC4_COUNT];
    let [common_uniform, eye_uniforms @ ..] = &mut uniforms;
    *common_uniform = Vec4::new(
        view_ratio_aligned.x,
        view_ratio_aligned.y,
        edge_ratio.x,
        edge_ratio.y,
    );

    for (uniforms, center_shift) in eye_uniforms
        .chunks_exact_mut(FOVEATION_EYE_UNIFORM_VEC4_COUNT)
        .zip(center_shifts)
    {
        let c1 = (edge_ratio - 1.) * c0 * (center_shift + 1.) / edge_ratio;
        let lo_bound = c0 * (center_shift + 1.);
        let hi_bound = c0 * (center_shift - 1.) + 1.;
        let lo_bound_c = c0 * (center_shift + 1.) / c2;
        let hi_bound_c = c0 * (center_shift - 1.) / c2 + 1.;

        let a_left = c2 * (1. - edge_ratio) / (edge_ratio * lo_bound_c);
        let b_left = (c1 + c2 * lo_bound_c) / lo_bound_c;

        let a_right = c2 * (edge_ratio - 1.) / (edge_ratio * (1. - hi_bound_c));
        let b_right = (c2 - edge_ratio * c1 - 2. * edge_ratio * c2
            + c2 * edge_ratio * (1. - hi_bound_c)
            + edge_ratio)
            / (edge_ratio * (1. - hi_bound_c));
        let c_right = (c2 * edge_ratio - c2) * (c1 - hi_bound_c + c2 * hi_bound_c)
            / (edge_ratio * (1. - hi_bound_c) * (1. - hi_bound_c));

        let [center, bounds, left, right, right_curve] = uniforms else {
            unreachable!("foveation eye uniform chunk must contain five vectors");
        };
        *center = Vec4::new(c1.x, c1.y, c2.x, c2.y);
        *bounds = Vec4::new(lo_bound.x, lo_bound.y, hi_bound.x, hi_bound.y);
        *left = Vec4::new(a_left.x, a_left.y, b_left.x, b_left.y);
        *right = Vec4::new(a_right.x, a_right.y, b_right.x, b_right.y);
        *right_curve = Vec4::new(c_right.x, c_right.y, 0.0, 0.0);
    }

    uniforms
}

fn foveation_uniform_bytes(
    uniforms: &[Vec4; FOVEATION_UNIFORM_VEC4_COUNT],
) -> [u8; FOVEATION_UNIFORM_SIZE] {
    let mut bytes = [0; FOVEATION_UNIFORM_SIZE];

    for (chunk, value) in bytes
        .chunks_exact_mut(mem::size_of::<f32>())
        .zip(uniforms.iter().flat_map(|value| value.to_array()))
    {
        chunk.copy_from_slice(&value.to_ne_bytes());
    }

    bytes
}

pub fn compute_target_view_resolution(
    resolution: UVec2,
    upscaling: &Option<UpscalingConfig>,
) -> UVec2 {
    let mut target_resolution = resolution.as_vec2();
    if let Some(upscaling) = upscaling {
        target_resolution *= upscaling.upscale_factor;
    }
    target_resolution.as_uvec2()
}

/// Shrinks `requested` to fit inside `max` with the same aspect ratio, like the server does when
/// it clamps the stream resolution.
pub fn fit_view_resolution(requested: UVec2, max: UVec2) -> UVec2 {
    if requested.x <= max.x && requested.y <= max.y {
        return requested;
    }

    let scale = f32::min(
        max.x as f32 / requested.x as f32,
        max.y as f32 / requested.y as f32,
    );
    (requested.as_vec2() * scale).as_uvec2().min(max)
}

fn view_params_eq(a: ViewParams, b: ViewParams) -> bool {
    a.pose.orientation == b.pose.orientation
        && a.pose.position == b.pose.position
        && a.fov.left == b.fov.left
        && a.fov.right == b.fov.right
        && a.fov.up == b.fov.up
        && a.fov.down == b.fov.down
}

fn safe_div(num: f32, den: f32) -> f32 {
    if den.abs() > 1e-12 { num / den } else { 0.0 }
}

/// Converts the canonical `foveated_encoding_data` vectors into division-free per-eye constants
/// with `view_size_ratio` folded directly into the FMA coefficients.
pub(crate) fn precompute_ffe_eyes(
    foveation: &[Vec4; FOVEATION_UNIFORM_VEC4_COUNT],
) -> [DirectFfeEye; 2] {
    let view_ratio = foveation[0].truncate();
    let edge_ratio = Vec2::new(foveation[0].z, foveation[0].w);

    std::array::from_fn(|view_idx| {
        let base = 1 + view_idx * FOVEATION_EYE_UNIFORM_VEC4_COUNT;
        let c1 = Vec2::new(foveation[base].x, foveation[base].y);
        let c2 = Vec2::new(foveation[base].z, foveation[base].w);
        let lo_bound = Vec2::new(foveation[base + 1].x, foveation[base + 1].y);
        let hi_bound = Vec2::new(foveation[base + 1].z, foveation[base + 1].w);
        let a_left = Vec2::new(foveation[base + 2].x, foveation[base + 2].y);
        let b_left = Vec2::new(foveation[base + 2].z, foveation[base + 2].w);
        let a_right = Vec2::new(foveation[base + 3].x, foveation[base + 3].y);
        let b_right = Vec2::new(foveation[base + 3].z, foveation[base + 3].w);
        let c_right = Vec2::new(foveation[base + 4].x, foveation[base + 4].y);

        let center_scale_x = safe_div(edge_ratio.x * view_ratio.x, c2.x);
        let center_scale_y = safe_div(edge_ratio.y * view_ratio.y, c2.y);
        let left_scale_x = safe_div(view_ratio.x, 2.0 * a_left.x);
        let left_scale_y = safe_div(view_ratio.y, 2.0 * a_left.y);
        let right_scale_x = safe_div(view_ratio.x, 2.0 * a_right.x);
        let right_scale_y = safe_div(view_ratio.y, 2.0 * a_right.y);

        DirectFfeEye {
            bounds: [lo_bound.x, lo_bound.y, hi_bound.x, hi_bound.y],
            center: [
                center_scale_x,
                center_scale_y,
                -c1.x * center_scale_x,
                -c1.y * center_scale_y,
            ],
            left_arg: [
                4.0 * a_left.x,
                4.0 * a_left.y,
                b_left.x * b_left.x,
                b_left.y * b_left.y,
            ],
            left_out: [
                left_scale_x,
                left_scale_y,
                -b_left.x * left_scale_x,
                -b_left.y * left_scale_y,
            ],
            right_arg: [
                4.0 * a_right.x,
                4.0 * a_right.y,
                b_right.x * b_right.x - 4.0 * c_right.x,
                b_right.y * b_right.y - 4.0 * c_right.y,
            ],
            right_out: [
                right_scale_x,
                right_scale_y,
                -b_right.x * right_scale_x,
                -b_right.y * right_scale_y,
            ],
        }
    })
}

fn solve_linear_system<const N: usize>(mut a: [[f64; N]; N], mut b: [f64; N]) -> [f64; N] {
    for col in 0..N {
        let mut pivot = col;
        let mut max_val = a[col][col].abs();
        for (row, a_row) in a.iter().enumerate().skip(col + 1) {
            if a_row[col].abs() > max_val {
                max_val = a_row[col].abs();
                pivot = row;
            }
        }
        a.swap(col, pivot);
        b.swap(col, pivot);

        let diag = a[col][col];
        for row in (col + 1)..N {
            let factor = a[row][col] / diag;
            for k in col..N {
                a[row][k] -= factor * a[col][k];
            }
            b[row] -= factor * b[col];
        }
    }

    let mut x = [0.0f64; N];
    for row in (0..N).rev() {
        let mut sum = b[row];
        for k in (row + 1)..N {
            sum -= a[row][k] * x[k];
        }
        x[row] = sum / a[row][row];
    }
    x
}

fn linear_to_srgb_f64(y: f64) -> f64 {
    let y = y.clamp(0.0, 1.0);
    if y <= 0.0031308 {
        12.92 * y
    } else {
        1.055 * y.powf(1.0 / 2.4) - 0.055
    }
}

/// Fits a piecewise zero-SFU polynomial approximation for `srgb_to_linear(c)^gamma` weighted by
/// the sRGB perceptual derivative, returning `Some((poly_0, poly_1))` only if the verified peak
/// 8-bit sRGB error across all 256 input codes is strictly below `0.5 LSB`:
/// - Bright (`c >= 0.04045`): degree-4 Horner polynomial `c0 + c*(c1 + c*(c2 + c*(c3 + c*c4)))`
/// - Dark (`c < 0.04045`): `c*(d1 + c*d2)` (exact zero at `c = 0`)
fn inv_transport_toe_f64(y: f64, k: f64) -> f64 {
    let y = y.clamp(0.0, 1.0);
    if k <= 1e-9 {
        return y;
    }
    let om0 = 1.0 - y;
    let mut s = y / (1.0 + k * om0 * om0);
    for _ in 0..8 {
        let om = 1.0 - s;
        let f = s + k * s * om * om - y;
        let df = 1.0 + k * om * (1.0 - 3.0 * s);
        s = (s - f / df).clamp(0.0, 1.0);
    }
    s
}

pub(crate) fn fit_srgb_gamma_polynomial(encoding_gamma: f32) -> Option<([f32; 4], [f32; 4])> {
    const THRESHOLD: f64 = 0.04045;
    if encoding_gamma < 0.0 || !encoding_gamma.is_finite() {
        return None;
    }
    let g = if encoding_gamma != 0.0 {
        encoding_gamma as f64
    } else {
        1.0
    };
    let d_srgb_dy = |y: f64| -> f64 {
        if y <= 0.0031308 {
            12.92
        } else {
            (1.055 / 2.4) * y.powf(1.0 / 2.4 - 1.0)
        }
    };
    let mut a5 = [[0.0f64; 5]; 5];
    let mut b5 = [0.0f64; 5];
    const BRIGHT_SAMPLES: usize = 256;
    for i in 0..BRIGHT_SAMPLES {
        let t = i as f64 / (BRIGHT_SAMPLES - 1) as f64;
        let c = THRESHOLD + (1.0 - THRESHOLD) * t;
        let y = ((c + 0.055) / 1.055).powf(2.4 * g);
        let w = d_srgb_dy(y).powi(2);
        let basis = [1.0, c, c * c, c * c * c, c * c * c * c];
        for r in 0..5 {
            b5[r] += w * basis[r] * y;
            for col in 0..5 {
                a5[r][col] += w * basis[r] * basis[col];
            }
        }
    }
    let bright = solve_linear_system(a5, b5);
    let (d1, d2) = if (g - 1.0).abs() < 1e-6 {
        (1.0 / 12.92, 0.0)
    } else {
        let mut a2 = [[0.0f64; 2]; 2];
        let mut b2 = [0.0f64; 2];
        const DARK_SAMPLES: usize = 64;
        for i in 1..=DARK_SAMPLES {
            let c = THRESHOLD * (i as f64 / DARK_SAMPLES as f64);
            let y = (c / 12.92).powf(g);
            let w = d_srgb_dy(y).powi(2);
            let basis = [c, c * c];
            for r in 0..2 {
                b2[r] += w * basis[r] * y;
                for col in 0..2 {
                    a2[r][col] += w * basis[r] * basis[col];
                }
            }
        }
        let dark = solve_linear_system(a2, b2);
        (dark[0], dark[1])
    };
    let p0 = [
        bright[0] as f32,
        bright[1] as f32,
        bright[2] as f32,
        bright[3] as f32,
    ];
    let p1 = [bright[4] as f32, d1 as f32, d2 as f32, 0.0];
    if p0.iter().chain(p1.iter()).any(|v| !v.is_finite()) {
        return None;
    }
    Some((p0, p1))
}

/// Fits a centered zero-SFU piecewise polynomial (`d3` dark on `[0, thresh)`, `b4` bright centered
/// at `t = c - thresh` on `[thresh, 1]`) for `srgb_to_linear(inv_toe(c, toe_k))^encoding_gamma`.
/// Folding `inv_toe` directly into the EOTF polynomial costs 0 extra GPU instructions on Adreno.
pub(crate) fn fit_srgb_gamma_toe_polynomial(
    encoding_gamma: f32,
    toe_k: f32,
) -> Option<([f32; 4], [f32; 4], f32)> {
    const BASE_THRESHOLD: f64 = 0.04045;
    if encoding_gamma < 0.0 || !encoding_gamma.is_finite() || !toe_k.is_finite() {
        return None;
    }
    let g = if encoding_gamma != 0.0 {
        encoding_gamma as f64
    } else {
        1.0
    };
    let k = (toe_k as f64).clamp(0.0, 1.0);
    let threshold = if k <= 1e-6 {
        BASE_THRESHOLD
    } else {
        (BASE_THRESHOLD + 0.46 * k).min(0.42)
    };

    let eval_exact = |c: f64| -> f64 {
        let s = inv_transport_toe_f64(c, k);
        if s < BASE_THRESHOLD {
            (s / 12.92).powf(g)
        } else {
            ((s + 0.055) / 1.055).powf(2.4 * g)
        }
    };

    let d_srgb_dy = |y: f64| -> f64 {
        if y <= 0.0031308 {
            12.92
        } else {
            (1.055 / 2.4) * y.powf(1.0 / 2.4 - 1.0)
        }
    };

    // Bright segment: weighted least squares over [threshold, 1.0], centered at t = c - threshold
    // to prevent FP16 cancellation on Adreno mediump.
    let mut a5 = [[0.0f64; 5]; 5];
    let mut b5 = [0.0f64; 5];
    const BRIGHT_SAMPLES: usize = 256;
    for i in 0..BRIGHT_SAMPLES {
        let u = i as f64 / (BRIGHT_SAMPLES - 1) as f64;
        let c = threshold + (1.0 - threshold) * u;
        let t = c - threshold;
        let y = eval_exact(c);
        let w = d_srgb_dy(y).powi(2);
        let t2 = t * t;
        let basis = [1.0, t, t2, t2 * t, t2 * t2];
        for r in 0..5 {
            b5[r] += w * basis[r] * y;
            for col in 0..5 {
                a5[r][col] += w * basis[r] * basis[col];
            }
        }
    }
    let bright = solve_linear_system(a5, b5);

    // Dark segment: c*(d1 + c*(d2 + c*d3)) over (0, threshold]. Exact when gamma == 1.0 and k == 0.
    let (d1, d2, d3) = if (g - 1.0).abs() < 1e-6 && k <= 1e-6 {
        (1.0 / 12.92, 0.0, 0.0)
    } else {
        let mut a3 = [[0.0f64; 3]; 3];
        let mut b3 = [0.0f64; 3];
        const DARK_SAMPLES: usize = 64;
        for i in 1..=DARK_SAMPLES {
            let c = threshold * (i as f64 / DARK_SAMPLES as f64);
            let y = eval_exact(c);
            let w = d_srgb_dy(y).powi(2);
            let basis = [c, c * c, c * c * c];
            for r in 0..3 {
                b3[r] += w * basis[r] * y;
                for col in 0..3 {
                    a3[r][col] += w * basis[r] * basis[col];
                }
            }
        }
        let dark = solve_linear_system(a3, b3);
        (dark[0], dark[1], dark[2])
    };

    let p0 = [
        bright[0] as f32,
        bright[1] as f32,
        bright[2] as f32,
        bright[3] as f32,
    ];
    let p1 = [bright[4] as f32, d1 as f32, d2 as f32, d3 as f32];
    let thresh_f32 = threshold as f32;
    if p0.iter().chain(p1.iter()).any(|v| !v.is_finite()) {
        return None;
    }

    // Self-validate against all 256 8-bit sRGB input values; reject if peak error >= 0.65 LSB.
    let max_allowed_lsb = if k > 1e-6 { 0.65 } else { 0.5 };
    for code in 0..=255u32 {
        let c = code as f32 / 255.0;
        let exact = eval_exact(c as f64);
        let approx = if c < thresh_f32 {
            c * c.mul_add(c.mul_add(p1[3], p1[2]), p1[1])
        } else {
            let t = c - thresh_f32;
            let mut p = p1[0];
            p = p.mul_add(t, p0[3]);
            p = p.mul_add(t, p0[2]);
            p = p.mul_add(t, p0[1]);
            p = p.mul_add(t, p0[0]);
            p
        }
        .max(0.0);
        let err_lsb =
            ((linear_to_srgb_f64(approx as f64) - linear_to_srgb_f64(exact)) * 255.0).abs();
        if err_lsb >= max_allowed_lsb {
            return None;
        }
    }

    Some((p0, p1, thresh_f32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quantize_fp16(x: f32) -> f32 {
        // Simulates IEEE 754 binary16 (mediump on Adreno) rounding for error verification.
        if x == 0.0 {
            return 0.0;
        }
        let bits = x.to_bits();
        let sign = bits >> 31;
        let exp = ((bits >> 23) & 0xff) as i32 - 127;
        let mant = bits & 0x7fffff;
        let (h_exp, h_mant) = if exp < -24 {
            (0u32, 0u32)
        } else if exp < -14 {
            let shift = (-14 - exp) as u32;
            let full = (1u32 << 23) | mant;
            let shifted = (full + (1 << (12 + shift))) >> (13 + shift);
            (0u32, shifted)
        } else if exp > 15 {
            (31u32, 0u32)
        } else {
            let rounded = mant + 0x1000;
            if rounded >= 0x800000 {
                ((exp + 16) as u32, 0)
            } else {
                ((exp + 15) as u32, rounded >> 13)
            }
        };
        let f_bits = if h_exp == 0 {
            if h_mant == 0 {
                sign << 31
            } else {
                let lz = h_mant.leading_zeros() - 21;
                let e = (127 - 14 - lz as i32) as u32;
                let m = (h_mant << (lz + 13)) & 0x7fffff;
                (sign << 31) | (e << 23) | m
            }
        } else if h_exp == 31 {
            (sign << 31) | (0xff << 23)
        } else {
            (sign << 31) | (((h_exp as i32 - 15 + 127) as u32) << 23) | (h_mant << 13)
        };
        f32::from_bits(f_bits)
    }

    #[test]
    fn transfer_polynomial_sub_half_lsb_across_gamma_range() {
        for &gamma in &[0.0f32, 0.85, 0.95, 1.0, 1.1, 1.2, 1.4, 1.5, 1.8] {
            let g = if gamma != 0.0 { gamma as f64 } else { 1.0 };
            let (p0, p1, thresh) = fit_srgb_gamma_toe_polynomial(gamma, 0.0)
                .unwrap_or_else(|| panic!("expected polynomial fit for gamma={gamma}"));
            let mut max_err_f32 = 0.0f64;
            let mut max_err_fp16 = 0.0f64;

            for code in 0..=255u32 {
                let c = code as f32 / 255.0;
                let c64 = c as f64;
                let exact = if c64 < 0.04045 {
                    (c64 / 12.92).powf(g)
                } else {
                    ((c64 + 0.055) / 1.055).powf(2.4 * g)
                };
                let exact_srgb = linear_to_srgb_f64(exact) * 255.0;

                let approx_f32 = if c < thresh {
                    c * c.mul_add(c.mul_add(p1[3], p1[2]), p1[1])
                } else {
                    let t = c - thresh;
                    let mut p = p1[0];
                    p = p.mul_add(t, p0[3]);
                    p = p.mul_add(t, p0[2]);
                    p = p.mul_add(t, p0[1]);
                    p = p.mul_add(t, p0[0]);
                    p
                }
                .max(0.0);
                max_err_f32 = max_err_f32
                    .max((linear_to_srgb_f64(approx_f32 as f64) * 255.0 - exact_srgb).abs());

                let ch = quantize_fp16(c);
                let thh = quantize_fp16(thresh);
                let approx_fp16 = if ch < thh {
                    let inner =
                        quantize_fp16(ch.mul_add(quantize_fp16(p1[3]), quantize_fp16(p1[2])));
                    quantize_fp16(ch * quantize_fp16(ch.mul_add(inner, quantize_fp16(p1[1]))))
                } else {
                    let th = quantize_fp16(ch - thh);
                    let mut p = quantize_fp16(p1[0]);
                    p = quantize_fp16(p.mul_add(th, quantize_fp16(p0[3])));
                    p = quantize_fp16(p.mul_add(th, quantize_fp16(p0[2])));
                    p = quantize_fp16(p.mul_add(th, quantize_fp16(p0[1])));
                    p = quantize_fp16(p.mul_add(th, quantize_fp16(p0[0])));
                    p
                }
                .max(0.0);
                max_err_fp16 = max_err_fp16
                    .max((linear_to_srgb_f64(approx_fp16 as f64) * 255.0 - exact_srgb).abs());
            }

            assert!(
                max_err_f32 < 0.5,
                "gamma={gamma}: f32 max sRGB error {max_err_f32:.4} LSB >= 0.5"
            );
            assert!(
                max_err_fp16 < 0.5,
                "gamma={gamma}: fp16 max sRGB error {max_err_fp16:.4} LSB >= 0.5"
            );
        }

        // Extreme low gamma falls back cleanly to exact pow() instead of introducing banding.
        assert!(fit_srgb_gamma_toe_polynomial(0.5, 0.0).is_none());
    }

    #[test]
    fn folded_transport_toe_polynomial_accurate_fp16() {
        for &toe_k in &[0.0f32, 0.25, 0.5, 0.75, 1.0] {
            let (p0, p1, thresh) = fit_srgb_gamma_toe_polynomial(1.0, toe_k)
                .unwrap_or_else(|| panic!("expected folded poly fit for toe_k={toe_k}"));
            let mut max_err_fp16 = 0.0f64;
            for code in 0..=255u32 {
                let c = code as f32 / 255.0;
                let s = inv_transport_toe_f64(c as f64, toe_k as f64);
                let exact_srgb = s * 255.0;
                let ch = quantize_fp16(c);
                let thh = quantize_fp16(thresh);
                let approx_fp16 = if ch < thh {
                    let inner =
                        quantize_fp16(ch.mul_add(quantize_fp16(p1[3]), quantize_fp16(p1[2])));
                    quantize_fp16(ch * quantize_fp16(ch.mul_add(inner, quantize_fp16(p1[1]))))
                } else {
                    let th = quantize_fp16(ch - thh);
                    let mut p = quantize_fp16(p1[0]);
                    p = quantize_fp16(p.mul_add(th, quantize_fp16(p0[3])));
                    p = quantize_fp16(p.mul_add(th, quantize_fp16(p0[2])));
                    p = quantize_fp16(p.mul_add(th, quantize_fp16(p0[1])));
                    p = quantize_fp16(p.mul_add(th, quantize_fp16(p0[0])));
                    p
                }
                .max(0.0);
                max_err_fp16 = max_err_fp16
                    .max((linear_to_srgb_f64(approx_fp16 as f64) * 255.0 - exact_srgb).abs());
            }
            let limit = if toe_k <= 0.75 { 0.5 } else { 0.7 };
            assert!(
                max_err_fp16 < limit,
                "toe_k={toe_k}: fp16 max sRGB error {max_err_fp16:.4} LSB >= {limit}"
            );
        }
    }

    #[test]
    fn precomputed_ffe_matches_canonical_formula() {
        let config = BalvrFoveatedEncodingParams {
            encoded_view_resolution: [1536, 1344],
            center_size: [0.4, 0.4],
            center_shifts: [[0.15, -0.1], [-0.15, 0.05]],
            edge_ratio: [3.0, 5.0],
            view_ratio: [1.0, 1.0],
        };
        let uniforms = foveated_encoding_data(&config, config.center_shifts.map(Vec2::from_array));
        let pre = precompute_ffe_eyes(&uniforms);
        let view_ratio = uniforms[0].truncate();
        let edge_ratio = Vec2::new(uniforms[0].z, uniforms[0].w);

        for view_idx in 0..2 {
            let base = 1 + view_idx * FOVEATION_EYE_UNIFORM_VEC4_COUNT;
            let c1 = Vec2::new(uniforms[base].x, uniforms[base].y);
            let c2 = Vec2::new(uniforms[base].z, uniforms[base].w);
            let lo = Vec2::new(uniforms[base + 1].x, uniforms[base + 1].y);
            let hi = Vec2::new(uniforms[base + 1].z, uniforms[base + 1].w);
            let a_l = Vec2::new(uniforms[base + 2].x, uniforms[base + 2].y);
            let b_l = Vec2::new(uniforms[base + 2].z, uniforms[base + 2].w);
            let a_r = Vec2::new(uniforms[base + 3].x, uniforms[base + 3].y);
            let b_r = Vec2::new(uniforms[base + 3].z, uniforms[base + 3].w);
            let c_r = Vec2::new(uniforms[base + 4].x, uniforms[base + 4].y);
            let eye = pre[view_idx];

            for i in 0..=200 {
                let u = i as f32 / 200.0;
                let ref_x = ffe_unsqueeze_axis(
                    u,
                    view_ratio.x,
                    edge_ratio.x,
                    c1.x,
                    c2.x,
                    lo.x,
                    hi.x,
                    a_l.x,
                    b_l.x,
                    a_r.x,
                    b_r.x,
                    c_r.x,
                );
                let fast_x = if u < eye.bounds[0] {
                    eye.left_arg[0]
                        .mul_add(u, eye.left_arg[2])
                        .sqrt()
                        .mul_add(eye.left_out[0], eye.left_out[2])
                } else if u > eye.bounds[2] {
                    eye.right_arg[0]
                        .mul_add(u, eye.right_arg[2])
                        .sqrt()
                        .mul_add(eye.right_out[0], eye.right_out[2])
                } else {
                    u.mul_add(eye.center[0], eye.center[2])
                };
                assert!(
                    (ref_x - fast_x).abs() < 1e-5,
                    "eye={view_idx} u={u}: ref_x={ref_x} fast_x={fast_x}"
                );
                let inv_x = invert_ffe_axis(
                    ref_x,
                    view_ratio.x,
                    edge_ratio.x,
                    c1.x,
                    c2.x,
                    lo.x,
                    hi.x,
                    a_l.x,
                    b_l.x,
                    a_r.x,
                    b_r.x,
                    c_r.x,
                );
                assert!(
                    (inv_x - u).abs() < 1e-5,
                    "eye={view_idx} u={u} enc={ref_x}: inv_x={inv_x}"
                );

                let ref_y = ffe_unsqueeze_axis(
                    u,
                    view_ratio.y,
                    edge_ratio.y,
                    c1.y,
                    c2.y,
                    lo.y,
                    hi.y,
                    a_l.y,
                    b_l.y,
                    a_r.y,
                    b_r.y,
                    c_r.y,
                );
                let fast_y = if u < eye.bounds[1] {
                    eye.left_arg[1]
                        .mul_add(u, eye.left_arg[3])
                        .sqrt()
                        .mul_add(eye.left_out[1], eye.left_out[3])
                } else if u > eye.bounds[3] {
                    eye.right_arg[1]
                        .mul_add(u, eye.right_arg[3])
                        .sqrt()
                        .mul_add(eye.right_out[1], eye.right_out[3])
                } else {
                    u.mul_add(eye.center[1], eye.center[3])
                };
                assert!(
                    (ref_y - fast_y).abs() < 1e-5,
                    "eye={view_idx} u={u}: ref_y={ref_y} fast_y={fast_y}"
                );
                let inv_y = invert_ffe_axis(
                    ref_y,
                    view_ratio.y,
                    edge_ratio.y,
                    c1.y,
                    c2.y,
                    lo.y,
                    hi.y,
                    a_l.y,
                    b_l.y,
                    a_r.y,
                    b_r.y,
                    c_r.y,
                );
                assert!(
                    (inv_y - u).abs() < 1e-5,
                    "eye={view_idx} u={u} enc={ref_y}: inv_y={inv_y}"
                );
            }
        }
    }

    #[test]
    fn radial_fdm_tracks_gaze_and_hits_hardware_power_of_two_rates() {
        let base_config = BalvrFoveatedEncodingParams {
            encoded_view_resolution: [1536, 1344],
            center_size: [0.4, 0.4],
            center_shifts: [[0.0, 0.0], [0.0, 0.0]],
            edge_ratio: [3.0, 5.0],
            view_ratio: [1.0, 1.0],
        };
        let shifted = [Vec2::new(0.45, -0.35), Vec2::new(-0.45, 0.35)];
        let uniforms = foveated_encoding_data(&base_config, shifted);
        let pre = precompute_ffe_eyes(&uniforms);
        let size = UVec2::new(80, 80);

        for view_idx in 0..2 {
            let center = ffe_eye_center_uv(&pre[view_idx], view_idx);
            let mut buf = vec![0u8; (size.x * size.y * 2) as usize];
            fill_radial_fdm(&mut buf, size, center, 3, false);

            // Exact gaze center must be 1x1 (255).
            let cx = ((center.x * size.x as f32) as usize).min(79);
            let cy = ((center.y * size.y as f32) as usize).min(79);
            assert_eq!(buf[(cy * 80 + cx) * 2], FDM_DENSITY_1X1);

            // Must produce all three strict hardware density tiers (1x1, 2x2 <= 0.5, 4x4 <= 0.25)
            // and keep effective fragment rate around ~25% at level 3.
            let mut c1 = 0usize;
            let mut c2 = 0usize;
            let mut c4 = 0usize;
            for px in buf.chunks_exact(2) {
                assert_eq!(px[0], px[1]);
                match px[0] {
                    FDM_DENSITY_1X1 => c1 += 1,
                    FDM_DENSITY_2X2 => c2 += 1,
                    FDM_DENSITY_4X4 => c4 += 1,
                    other => panic!("unexpected FDM density {other}"),
                }
            }
            assert!(c1 > 500 && c2 > 500 && c4 > 2000, "c1={c1} c2={c2} c4={c4}");
            let eff_rate = (c1 as f32 + c2 as f32 * 0.25 + c4 as f32 * 0.0625) / 6400.0;
            assert!(
                (0.18..=0.35).contains(&eff_rate),
                "unexpected effective fragment rate {eff_rate:.3}"
            );
        }

        // Shifting gaze moves the 1x1 center across the map.
        let c_a = ffe_eye_center_uv(&pre[0], 0);
        let uniforms_b = foveated_encoding_data(&base_config, [Vec2::new(-0.45, 0.35); 2]);
        let c_b = ffe_eye_center_uv(&precompute_ffe_eyes(&uniforms_b)[0], 0);
        assert!((c_a.x - c_b.x).abs() > 0.2);
        assert!((c_a.y - c_b.y).abs() > 0.2);
    }
}
