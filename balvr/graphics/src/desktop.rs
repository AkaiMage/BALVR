//! Desktop sessions: decoded pictures copied into stream textures, CRT baking, curved panel
//! geometry with optional Vulkan fragment-density-map foveation, and the native Vulkan overlay
//! with panel menus and controller rays.

use super::{
    DecodedFrame, GraphicsContext,
    ahb::{AhbLayoutKey, PreparedImport},
    staging::{
        BlitPushConstants, FLAG_ENCODING_GAMMA, FLAG_FIX_LIMITED_RANGE, FLAG_POLY_TRANSFER,
        FLAG_SRGB_TO_LINEAR, STAGING_FRAG_SPV, StagingFragSpec, picture_scale_from_size,
    },
    stream::{
        FlashlightHole, fill_radial_fdm, fit_srgb_gamma_polynomial, foveated_encoding_data,
        precompute_ffe_eyes,
    },
    vk_util::{
        DynamicUboRing, FRAME_RING, StagedOptimalFdmImage, as_bytes, cmd_generate_mipmaps,
        cmd_image_barrier, consume_sync_fd_into_semaphore, create_fdm_image_view_2d,
        create_image_2d, create_image_view_2d, create_linear_clamp_sampler, create_shader_module,
        create_transient_image_2d, main_entry_name, upload_rgba8_image_2d,
    },
};
use ash::vk::{self, Handle as _};
use balvr_common::{
    BalvrFoveatedEncodingParams, Fov, Pose, ViewParams,
    glam::{Mat4, UVec2, Vec2, Vec3, Vec4},
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    rc::Rc,
};

const DESKTOP_BLIT_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/desktop_blit_vertex.vert.spv"));
const DESKTOP_BLIT_FOVEATED_VERT_SPV: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/desktop_blit_foveated_vertex.vert.spv"
));
const CRT_BAKE_VERT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/crt_bake.vert.spv"));
const CRT_BAKE_FRAG_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/crt_bake.frag.spv"));
const PANEL_VERT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/panel_geometry.vert.spv"));
const PANEL_PLAIN_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/panel_geometry_plain.frag.spv"));
const PANEL_CUTOUT_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/panel_geometry_cutout.frag.spv"));
const POINTER_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/pointer_geometry.vert.spv"));
const POINTER_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/pointer_geometry.frag.spv"));
const DARK_ROOM_FLASHLIGHT_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/dark_room_flashlight.vert.spv"));
const DARK_ROOM_FLASHLIGHT_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/dark_room_flashlight.frag.spv"));
const PASSTHROUGH_RECT_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/passthrough_rect.vert.spv"));
const PASSTHROUGH_RECT_CUTOUT_FRAG_SPV: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/passthrough_rect_cutout.frag.spv"
));
const PASSTHROUGH_RECT_GLASS_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/passthrough_rect_glass.frag.spv"));
const OVERLAY_MENU_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/overlay_menu_vertex.vert.spv"));
const OVERLAY_MENU_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/overlay_menu_fragment.frag.spv"));
const OVERLAY_LABEL_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/overlay_label_vertex.vert.spv"));
const OVERLAY_LABEL_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/overlay_label_fragment.frag.spv"));
const OVERLAY_POINTER_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/overlay_pointer_vertex.vert.spv"));
const OVERLAY_POINTER_FRAG_SPV: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/overlay_pointer_fragment.frag.spv"
));
const OVERLAY_RESOLVE_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/overlay_resolve_vertex.vert.spv"));
const OVERLAY_RESOLVE_FRAG_SPV: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/overlay_resolve_fragment.frag.spv"
));

/// What a `MenuQuad` draws: either a rounded solid fill or a text line from the label atlas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MenuQuadKind {
    Fill {
        /// Rounded fill corner radius in meters.
        corner_radius: f32,
    },
    Label {
        /// Top and bottom of this line in the label atlas.
        span: [f32; 2],
    },
}

/// A flat rectangle in the room, such as a dimmed desktop or a menu control.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MenuQuad {
    pub center: Vec3,
    /// Center to the right edge.
    pub right: Vec3,
    /// Center to the top edge.
    pub up: Vec3,
    /// Straight alpha. Drawing premultiplies it.
    pub color: [f32; 4],
    pub kind: MenuQuadKind,
}

impl MenuQuad {
    pub fn is_label(&self) -> bool {
        matches!(self.kind, MenuQuadKind::Label { .. })
    }

    pub fn set_corner_radius(&mut self, corner_radius: f32) {
        self.kind = MenuQuadKind::Fill { corner_radius };
    }
}

/// A controller ray and, when it meets the desktop, a ring at the hit.
#[derive(Clone, Copy, Debug)]
pub struct PointerRay {
    pub origin: Vec3,
    pub end: Vec3,
    pub hit: bool,
    pub pressed: bool,
    pub right: bool,
}

/// Queries in flight per pass. Results are read several runs late, so reading never stalls, and a
/// pass can run several times in one frame.
const TIMER_DEPTH: usize = 16;

/// GPU time of named passes using Vulkan timestamp queries, averaged per frame and logged every
/// five seconds.
pub struct GpuPassTimer(Option<ActiveGpuPassTimer>);

struct ActiveGpuPassTimer {
    context: Rc<GraphicsContext>,
    pool: vk::QueryPool,
    passes: Vec<TimedPass>,
    frames: u32,
    since: std::time::Instant,
}

/// Tracks whether a per-frame Vulkan descriptor/UBO ring slot has already been reset for the
/// current command-buffer submission (`submit_gen`), eliminating `0` sentinel generations.
struct PerSubmitSlotReset(Cell<Option<u64>>);

impl PerSubmitSlotReset {
    fn new() -> Self {
        Self(Cell::new(None))
    }

    fn take_needs_reset(&self, submit_gen: u64) -> bool {
        self.0.replace(Some(submit_gen)) != Some(submit_gen)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum QuerySlotState {
    #[default]
    Idle,
    InFlight,
}

struct TimedPass {
    name: &'static str,
    base_query: u32,
    slots: [QuerySlotState; TIMER_DEPTH],
    next: usize,
    total_ns: u64,
    runs: u32,
    recording_slot: Option<usize>,
}

impl GpuPassTimer {
    pub fn new(context: Rc<GraphicsContext>, names: &[&'static str]) -> Self {
        let core = context.vk_core();
        let supported =
            core.timestamp_valid_bits > 0 && core.timestamp_period_ns > 0.0 && !names.is_empty();
        if !supported {
            balvr_common::info!("Desktop GPU timing unavailable: no Vulkan queue timestamps");
            return Self(None);
        }
        let total_queries = (names.len() * TIMER_DEPTH * 2) as u32;
        let pool = unsafe {
            core.device
                .create_query_pool(
                    &vk::QueryPoolCreateInfo::default()
                        .query_type(vk::QueryType::TIMESTAMP)
                        .query_count(total_queries),
                    None,
                )
                .ok()
        };
        let Some(pool) = pool else {
            return Self(None);
        };
        let passes = names
            .iter()
            .enumerate()
            .map(|(idx, &name)| TimedPass {
                name,
                base_query: (idx * TIMER_DEPTH * 2) as u32,
                slots: [QuerySlotState::Idle; TIMER_DEPTH],
                next: 0,
                total_ns: 0,
                runs: 0,
                recording_slot: None,
            })
            .collect();
        Self(Some(ActiveGpuPassTimer {
            context,
            pool,
            passes,
            frames: 0,
            since: std::time::Instant::now(),
        }))
    }

    pub fn begin(&mut self, index: usize) {
        let Some(active) = &mut self.0 else {
            return;
        };
        let context = Rc::clone(&active.context);
        context.cmd_ring.borrow_mut().record_and_submit(|cmd, _| {
            active.cmd_begin(cmd, index);
        });
    }

    pub fn end(&mut self, index: usize) {
        let Some(active) = &mut self.0 else {
            return;
        };
        let context = Rc::clone(&active.context);
        context.cmd_ring.borrow_mut().record_and_submit(|cmd, _| {
            active.cmd_end(cmd, index);
        });
    }

    pub(crate) fn cmd_begin(&mut self, cmd: vk::CommandBuffer, index: usize) {
        if let Some(active) = &mut self.0 {
            active.cmd_begin(cmd, index);
        }
    }

    pub(crate) fn cmd_end(&mut self, cmd: vk::CommandBuffer, index: usize) {
        if let Some(active) = &mut self.0 {
            active.cmd_end(cmd, index);
        }
    }

    pub fn end_frame(&mut self) {
        let Some(active) = &mut self.0 else {
            return;
        };
        active.frames += 1;
        if active.since.elapsed().as_secs() < 5 {
            return;
        }
        let report = active
            .passes
            .iter()
            .map(|pass| {
                let per_run = pass.total_ns as f64 / f64::from(pass.runs.max(1)) / 1e6;
                let per_frame = pass.total_ns as f64 / f64::from(active.frames.max(1)) / 1e6;
                format!(
                    "{} {per_run:.2} ms x {} runs ({per_frame:.2} ms per frame)",
                    pass.name, pass.runs
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        balvr_common::info!("Desktop GPU over {} frames: {report}", active.frames);
        for pass in &mut active.passes {
            pass.total_ns = 0;
            pass.runs = 0;
        }
        active.frames = 0;
        active.since = std::time::Instant::now();
    }
}

impl ActiveGpuPassTimer {
    fn cmd_begin(&mut self, cmd: vk::CommandBuffer, index: usize) {
        let Some(pass) = self.passes.get_mut(index) else {
            return;
        };
        if pass.recording_slot.is_some() {
            return;
        }
        let slot = pass.next;
        let start_q = pass.base_query + (slot * 2) as u32;
        let core = self.context.vk_core();

        match pass.slots[slot] {
            QuerySlotState::InFlight => {
                let mut results = [0u64; 2];
                let ready = unsafe {
                    core.device.get_query_pool_results(
                        self.pool,
                        start_q,
                        &mut results,
                        vk::QueryResultFlags::TYPE_64,
                    )
                };
                if ready.is_err() {
                    return;
                }
                let mask = if core.timestamp_valid_bits >= 64 {
                    u64::MAX
                } else {
                    (1u64 << core.timestamp_valid_bits) - 1
                };
                let delta = results[1].wrapping_sub(results[0]) & mask;
                let ns = (delta as f64 * f64::from(core.timestamp_period_ns)) as u64;
                pass.total_ns += ns;
                pass.runs += 1;
                pass.slots[slot] = QuerySlotState::Idle;
            }
            QuerySlotState::Idle => {}
        }

        let device = &core.device;
        unsafe {
            device.cmd_reset_query_pool(cmd, self.pool, start_q, 2);
            device.cmd_write_timestamp(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                self.pool,
                start_q,
            );
        }
        pass.recording_slot = Some(slot);
        pass.next = (slot + 1) % TIMER_DEPTH;
    }

    fn cmd_end(&mut self, cmd: vk::CommandBuffer, index: usize) {
        let Some(pass) = self.passes.get_mut(index) else {
            return;
        };
        let Some(slot) = pass.recording_slot.take() else {
            return;
        };
        let end_q = pass.base_query + (slot * 2 + 1) as u32;
        let device = self.context.ash_device();
        unsafe {
            device.cmd_write_timestamp(
                cmd,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                self.pool,
                end_q,
            );
        }
        pass.slots[slot] = QuerySlotState::InFlight;
    }
}

impl Drop for ActiveGpuPassTimer {
    fn drop(&mut self) {
        self.context.wait_idle();
        unsafe {
            self.context
                .ash_device()
                .destroy_query_pool(self.pool, None);
        }
    }
}

fn create_color_only_render_pass(device: &ash::Device, format: vk::Format) -> vk::RenderPass {
    let attachments = [vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::DONT_CARE)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let color_refs = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    }];
    let subpasses = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_refs)];
    let dependencies = [vk::SubpassDependency::default()
        .src_subpass(0)
        .dst_subpass(vk::SUBPASS_EXTERNAL)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::FRAGMENT_SHADER | vk::PipelineStageFlags::TRANSFER)
        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::TRANSFER_READ)];
    unsafe {
        device
            .create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachments)
                    .subpasses(&subpasses)
                    .dependencies(&dependencies),
                None,
            )
            .expect("vkCreateRenderPass (color-only) failed")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MipState {
    SingleLevel,
    Clean(u32),
    Dirty(u32),
}

/// One stream's picture: a Vulkan image the panel pass samples, with a framebuffer to copy decoded
/// pictures into.
pub struct DesktopPictureTarget {
    context: Rc<GraphicsContext>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    sample_view: vk::ImageView,
    mip0_view: vk::ImageView,
    render_pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
    format: vk::Format,
    size: UVec2,
    mips: Cell<MipState>,
}

impl DesktopPictureTarget {
    /// A `size` image of Vulkan `format` (`i64`), with up to `mip_levels` levels.
    pub fn new(context: Rc<GraphicsContext>, size: UVec2, format: i64, mip_levels: u32) -> Self {
        let vk_format = vk::Format::from_raw(format as i32);
        let max_levels = size.max_element().max(1).ilog2() + 1;
        let levels = mip_levels.clamp(1, max_levels);
        let core = context.vk_core();
        let (image, memory) = create_image_2d(
            core,
            size,
            vk_format,
            levels,
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST,
        );
        let sample_view = create_image_view_2d(
            &core.device,
            image,
            vk_format,
            vk::ImageAspectFlags::COLOR,
            0,
            levels,
        );
        let mip0_view = create_image_view_2d(
            &core.device,
            image,
            vk_format,
            vk::ImageAspectFlags::COLOR,
            0,
            1,
        );
        let render_pass = create_color_only_render_pass(&core.device, vk_format);
        let views = [mip0_view];
        let framebuffer = unsafe {
            core.device
                .create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(render_pass)
                        .attachments(&views)
                        .width(size.x)
                        .height(size.y)
                        .layers(1),
                    None,
                )
                .expect("vkCreateFramebuffer (DesktopPictureTarget) failed")
        };

        Self {
            context,
            image,
            memory,
            sample_view,
            mip0_view,
            render_pass,
            framebuffer,
            format: vk_format,
            size,
            mips: Cell::new(if levels > 1 {
                MipState::Clean(levels)
            } else {
                MipState::SingleLevel
            }),
        }
    }

    /// Raw `VkImage` handle (`u64`) for passing to `DesktopOverlayRenderer::set_targets`.
    pub fn vk_image(&self) -> u64 {
        self.image.as_raw()
    }

    /// Raw `VkImageView` handle (`u64`) covering all mip levels for sampling in `PanelGeometry`.
    pub fn sample_view(&self) -> u64 {
        self.sample_view.as_raw()
    }

    pub fn size(&self) -> UVec2 {
        self.size
    }

    pub fn mipmapped(&self) -> bool {
        !matches!(self.mips.get(), MipState::SingleLevel)
    }

    pub fn has_dirty_mipmaps(&self) -> bool {
        matches!(self.mips.get(), MipState::Dirty(_))
    }

    pub(crate) fn mark_mips_dirty(&self) {
        if let MipState::Clean(levels) = self.mips.get() {
            self.mips.set(MipState::Dirty(levels));
        }
    }

    /// Rebuilds the mip chain via hardware `vkCmdBlitImage` when level 0 has been written.
    pub fn ensure_mipmaps(&self) {
        if !self.has_dirty_mipmaps() {
            return;
        }
        let context = Rc::clone(&self.context);
        context.cmd_ring.borrow_mut().record_and_submit(|cmd, _| {
            self.record_ensure_mipmaps(cmd);
        });
    }

    pub(crate) fn record_ensure_mipmaps(&self, cmd: vk::CommandBuffer) {
        let MipState::Dirty(levels) = self.mips.get() else {
            return;
        };
        self.mips.set(MipState::Clean(levels));
        unsafe {
            cmd_generate_mipmaps(
                self.context.ash_device(),
                cmd,
                self.image,
                self.size,
                levels,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            );
        }
    }
}

impl Drop for DesktopPictureTarget {
    fn drop(&mut self) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            device.destroy_framebuffer(self.framebuffer, None);
            device.destroy_render_pass(self.render_pass, None);
            device.destroy_image_view(self.mip0_view, None);
            device.destroy_image_view(self.sample_view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FoveatedBlitUbo {
    ffe_bounds: [f32; 4],
    ffe_center: [f32; 4],
    ffe_left_arg: [f32; 4],
    ffe_left_out: [f32; 4],
    ffe_right_arg: [f32; 4],
    ffe_right_out: [f32; 4],
    clamp_bounds: [f32; 4],
    grid_scale: [f32; 4],
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BlitterPipeKey {
    format: vk::Format,
    ahb_layout: AhbLayoutKey,
    foveated: bool,
    spec: StagingFragSpec,
}

struct CachedBlitPipe {
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

/// Copies decoded desktop pictures into stream textures, upright, converted like the VR stream's
/// staging and stream passes so the colors match.
pub struct DesktopPictureBlitter {
    context: Rc<GraphicsContext>,
    vert_module: vk::ShaderModule,
    foveated_vert_module: vk::ShaderModule,
    frag_module: vk::ShaderModule,
    foveation_ubo: DynamicUboRing,
    pipelines: RefCell<HashMap<BlitterPipeKey, CachedBlitPipe>>,
    fix_limited_range: bool,
    srgb_correction: bool,
    encoding_gamma: f32,
    transfer_poly: Option<([f32; 4], [f32; 4])>,
    logged_padded_buffer: Cell<Option<UVec2>>,
    last_reset_gen: PerSubmitSlotReset,
}

/// How a foveated desktop picture was squeezed: `params` describe one view, `views` (across,
/// down) are tiled in the buffer like the views of the picture, and every view was squeezed
/// around `center`, an aligned center shift.
#[derive(Clone, Copy)]
pub struct FoveatedFrame<'a> {
    pub params: &'a BalvrFoveatedEncodingParams,
    pub views: UVec2,
    pub center: Vec2,
}

impl DesktopPictureBlitter {
    /// `srgb_correction`: the targets encode to sRGB on write, so the copy writes linear light.
    /// `encoding_gamma` then raises it to that power; 0 leaves it.
    pub fn new(
        context: Rc<GraphicsContext>,
        fix_limited_range: bool,
        srgb_correction: bool,
        encoding_gamma: f32,
    ) -> Self {
        let device = context.ash_device();
        let vert_module = create_shader_module(device, DESKTOP_BLIT_VERT_SPV);
        let foveated_vert_module = create_shader_module(device, DESKTOP_BLIT_FOVEATED_VERT_SPV);
        let frag_module = create_shader_module(device, STAGING_FRAG_SPV);
        let foveation_ubo = DynamicUboRing::new(
            context.vk_core(),
            16,
            std::mem::size_of::<FoveatedBlitUbo>() as u64,
        );
        let transfer_poly = if srgb_correction {
            fit_srgb_gamma_polynomial(encoding_gamma)
        } else {
            None
        };

        Self {
            context,
            vert_module,
            foveated_vert_module,
            frag_module,
            foveation_ubo,
            pipelines: RefCell::new(HashMap::new()),
            fix_limited_range,
            srgb_correction,
            encoding_gamma,
            transfer_poly,
            logged_padded_buffer: Cell::new(None),
            last_reset_gen: PerSubmitSlotReset::new(),
        }
    }

    fn get_or_create_pipeline(
        &self,
        target: &DesktopPictureTarget,
        ahb_layout: AhbLayoutKey,
        ahb_set_layout: vk::DescriptorSetLayout,
        foveated: bool,
        spec: StagingFragSpec,
    ) -> (vk::PipelineLayout, vk::Pipeline) {
        let key = BlitterPipeKey {
            format: target.format,
            ahb_layout,
            foveated,
            spec,
        };
        if let Some(p) = self.pipelines.borrow().get(&key) {
            return (p.layout, p.pipeline);
        }

        let device = self.context.ash_device();
        let set_layouts_plain = [ahb_set_layout];
        let set_layouts_fov = [ahb_set_layout, self.foveation_ubo.set_layout];
        let set_layouts: &[vk::DescriptorSetLayout] = if foveated {
            &set_layouts_fov
        } else {
            &set_layouts_plain
        };
        let push_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: std::mem::size_of::<BlitPushConstants>() as u32,
        }];
        let layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(set_layouts)
                        .push_constant_ranges(&push_ranges),
                    None,
                )
                .expect("vkCreatePipelineLayout (DesktopPictureBlitter) failed")
        };

        let spec_vals = spec.spec_vals();
        let spec_entries: [vk::SpecializationMapEntry; 8] =
            std::array::from_fn(|i| vk::SpecializationMapEntry {
                constant_id: i as u32,
                offset: (i * std::mem::size_of::<u32>()) as u32,
                size: std::mem::size_of::<u32>(),
            });
        let spec_bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                spec_vals.as_ptr().cast::<u8>(),
                std::mem::size_of_val(&spec_vals),
            )
        };
        let spec_info = vk::SpecializationInfo::default()
            .map_entries(&spec_entries)
            .data(spec_bytes);

        let entry = main_entry_name();
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(if foveated {
                    self.foveated_vert_module
                } else {
                    self.vert_module
                })
                .name(entry),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(self.frag_module)
                .name(entry)
                .specialization_info(&spec_info),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly =
            vk::PipelineInputAssemblyStateCreateInfo::default().topology(if foveated {
                vk::PrimitiveTopology::TRIANGLE_LIST
            } else {
                vk::PrimitiveTopology::TRIANGLE_STRIP
            });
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
            .render_pass(target.render_pass)
            .subpass(0)];

        let pipeline = unsafe {
            device
                .create_graphics_pipelines(
                    self.context.vk_core().pipeline_cache_handle(),
                    &pipe_info,
                    None,
                )
                .expect("vkCreateGraphicsPipelines (DesktopPictureBlitter) failed")[0]
        };
        self.pipelines
            .borrow_mut()
            .insert(key, CachedBlitPipe { layout, pipeline });
        (layout, pipeline)
    }

    /// Copies `buffer` into `target` and marks its mip chain dirty.
    ///
    /// # Safety
    /// `buffer` must be a decoded AHardwareBuffer holding a picture of `target`'s size, or of
    /// `views` × `encoded_view_resolution` with `foveation`.
    pub unsafe fn blit(
        &self,
        buffer: *mut c_void,
        target: &DesktopPictureTarget,
        foveation: Option<FoveatedFrame<'_>>,
    ) {
        let context = Rc::clone(&self.context);
        let mut ring = context.cmd_ring.borrow_mut();
        let submit_gen = ring.next_submit_gen();
        ring.record_and_submit(|cmd, slot| unsafe {
            self.record_blit(
                cmd,
                slot,
                submit_gen,
                buffer,
                target,
                foveation,
                vk::PipelineStageFlags::TOP_OF_PIPE,
            );
        });
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) unsafe fn record_blit(
        &self,
        cmd: vk::CommandBuffer,
        slot: usize,
        submit_gen: u64,
        buffer: *mut c_void,
        target: &DesktopPictureTarget,
        foveation: Option<FoveatedFrame<'_>>,
        ahb_src_stage: vk::PipelineStageFlags,
    ) {
        if buffer.is_null() {
            return;
        }
        let decoded = foveation.map_or(target.size, |foveation| {
            foveation.views * UVec2::from_array(foveation.params.encoded_view_resolution)
        });
        let prepared = {
            let mut cache = self.context.ahb_cache.borrow_mut();
            let Some(imported) = (unsafe { cache.import(buffer, self.fix_limited_range, false) })
            else {
                return;
            };
            let scale = picture_scale_from_size(imported.size, decoded, &self.logged_padded_buffer);
            PreparedImport::from_ahb(imported, scale)
        };
        let ahb_set = prepared.descriptor_set;
        let ahb_layout_key = prepared.layout_key;
        let ahb_set_layout = prepared.set_layout;
        let scale = prepared.scale;

        let mut flags = 0u32;
        if self.fix_limited_range && prepared.color_space.needs_limited_range_fix() {
            flags |= FLAG_FIX_LIMITED_RANGE;
        }
        let use_poly =
            self.transfer_poly.is_some() && target.format != vk::Format::R16G16B16A16_SFLOAT;
        let (transfer_poly_0, transfer_poly_1) = if use_poly {
            flags |= FLAG_POLY_TRANSFER;
            self.transfer_poly.unwrap()
        } else {
            if self.srgb_correction {
                flags |= FLAG_SRGB_TO_LINEAR;
            }
            if self.encoding_gamma != 0.0 {
                flags |= FLAG_ENCODING_GAMMA;
            }
            ([0.0; 4], [0.0; 4])
        };
        let enc_gamma_is_identity =
            self.encoding_gamma == 0.0 || (self.encoding_gamma - 1.0).abs() < 1e-6;
        let spec = StagingFragSpec {
            fix_limited_range: u32::from((flags & FLAG_FIX_LIMITED_RANGE) != 0),
            srgb_to_linear: u32::from((flags & FLAG_SRGB_TO_LINEAR) != 0),
            encoding_gamma: u32::from((flags & FLAG_ENCODING_GAMMA) != 0),
            ycbcr_identity: 0,
            ten_bit_yuv: 0,
            poly_transfer: u32::from(use_poly),
            poly_dark_quad: u32::from(use_poly && !enc_gamma_is_identity),
            inv_transport_toe: 0,
        };

        let (pipe_layout, pipeline) = self.get_or_create_pipeline(
            target,
            ahb_layout_key,
            ahb_set_layout,
            foveation.is_some(),
            spec,
        );

        let fov_ubo_data = foveation.map(
            |FoveatedFrame {
                 params,
                 views,
                 center,
             }| {
                let uniforms = foveated_encoding_data(params, [center, center]);
                let ffe = precompute_ffe_eyes(&uniforms)[0];
                let view_ratio = uniforms[0].truncate();
                let views_clamped = views.max(UVec2::ONE).as_vec2();
                let view_res = UVec2::from_array(params.encoded_view_resolution)
                    .max(UVec2::ONE)
                    .as_vec2();
                let inset = Vec2::select(
                    views.max(UVec2::ONE).cmpgt(UVec2::ONE),
                    0.5 / view_res,
                    Vec2::ZERO,
                );
                let grid_inv_scale = scale / views_clamped;
                FoveatedBlitUbo {
                    ffe_bounds: ffe.bounds,
                    ffe_center: ffe.center,
                    ffe_left_arg: ffe.left_arg,
                    ffe_left_out: ffe.left_out,
                    ffe_right_arg: ffe.right_arg,
                    ffe_right_out: ffe.right_out,
                    clamp_bounds: [
                        inset.x,
                        inset.y,
                        view_ratio.x - inset.x,
                        view_ratio.y - inset.y,
                    ],
                    grid_scale: [
                        views_clamped.x,
                        views_clamped.y,
                        grid_inv_scale.x,
                        grid_inv_scale.y,
                    ],
                }
            },
        );

        let device = self.context.ash_device();
        let vp = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: target.size.x as f32,
            height: target.size.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: target.size.x,
                height: target.size.y,
            },
        }];
        let pc = BlitPushConstants {
            view_idx: 0,
            per_eye: 0,
            picture_scale: if foveation.is_some() {
                [1.0, 1.0]
            } else {
                [scale.x, scale.y]
            },
            edge_fade: 0.0,
            encoding_gamma: self.encoding_gamma,
            flags,
            transport_toe_k: 0.0,
            transfer_poly_0,
            transfer_poly_1,
        };

        unsafe {
            cmd_image_barrier(
                device,
                cmd,
                prepared.image,
                vk::ImageAspectFlags::COLOR,
                0,
                1,
                prepared.old_layout,
                prepared.new_layout,
                vk::AccessFlags::empty(),
                vk::AccessFlags::SHADER_READ,
                ahb_src_stage,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            );

            device.cmd_begin_render_pass(
                cmd,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(target.render_pass)
                    .framebuffer(target.framebuffer)
                    .render_area(scissor[0]),
                vk::SubpassContents::INLINE,
            );
            device.cmd_set_viewport(cmd, 0, &vp);
            device.cmd_set_scissor(cmd, 0, &scissor);
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                pipe_layout,
                0,
                &[ahb_set],
                &[],
            );
            if let Some(ubo) = &fov_ubo_data {
                if self.last_reset_gen.take_needs_reset(submit_gen) {
                    self.foveation_ubo.reset_slot(slot);
                }
                let dyn_off = self.foveation_ubo.write(slot, ubo);
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    pipe_layout,
                    1,
                    &[self.foveation_ubo.descriptor_set],
                    &[dyn_off],
                );
            }
            device.cmd_push_constants(
                cmd,
                pipe_layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                as_bytes(&pc),
            );
            let vert_count = if let Some(fov) = foveation {
                let tiles = (fov.views.x.max(1)) * (fov.views.y.max(1));
                tiles * 33 * 33 * 6
            } else {
                4
            };
            device.cmd_draw(cmd, vert_count, 1, 0, 0);
            device.cmd_end_render_pass(cmd);
        }

        target.mark_mips_dirty();
    }
}

impl Drop for DesktopPictureBlitter {
    fn drop(&mut self) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            for (_, p) in self.pipelines.borrow_mut().drain() {
                device.destroy_pipeline(p.pipeline, None);
                device.destroy_pipeline_layout(p.layout, None);
            }
            device.destroy_shader_module(self.vert_module, None);
            device.destroy_shader_module(self.foveated_vert_module, None);
            device.destroy_shader_module(self.frag_module, None);
        }
        self.context.clear_ahb_cache();
    }
}

/// Camera far enough that a 2 cm menu offset does not shift pixels, and close enough that the
/// panel fills the view.
const MENU_CAMERA_M: f32 = 1000.0;

/// View that frames `panel`'s rectangle, so a texture rendered with it is the panel's picture.
pub fn view_params_for_panel(panel: Pose, width: f32, height: f32) -> ViewParams {
    let half_w = (width * 0.5 / MENU_CAMERA_M).atan();
    let half_h = (height * 0.5 / MENU_CAMERA_M).atan();
    ViewParams {
        pose: Pose {
            orientation: panel.orientation,
            position: panel.position + panel.orientation * Vec3::new(0.0, 0.0, MENU_CAMERA_M),
        },
        fov: Fov {
            left: -half_w,
            right: half_w,
            up: half_h,
            down: -half_h,
        },
    }
}

/// One eye of the panel projection. The swapchain region matches the FOV aspect, and the FOV
/// covers only the panels, so the distortion pass downsamples a dense image instead of a full-view one.
pub struct PanelLayerFrame {
    pub view: ViewParams,
    pub origin: UVec2,
    pub size: UVec2,
}

/// Frustum that covers the visible part of the panels. Corners behind the eye are clipped to
/// the near plane so an oblique panel is not reduced to the corners that happen to be in front.
/// The image is always the full swapchain: a partial rect is what the compositor was clipping.
pub fn panel_layer_frame(
    eye: &ViewParams,
    panels: &[PanelSurface],
    swapchain: UVec2,
) -> Option<PanelLayerFrame> {
    if swapchain.x < 16 || swapchain.y < 16 {
        return None;
    }
    let to_eye = Mat4::from_rotation_translation(eye.pose.orientation, eye.pose.position).inverse();
    let mut left = f32::MAX;
    let mut right = f32::MIN;
    let mut down = f32::MAX;
    let mut up = f32::MIN;
    let mut visible = false;
    for panel in panels {
        let corners = [
            panel.center - panel.right - panel.up,
            panel.center + panel.right - panel.up,
            panel.center + panel.right + panel.up,
            panel.center - panel.right + panel.up,
        ]
        .map(|corner| to_eye.transform_point3(corner));
        let (clipped, clipped_len) = clip_to_near_plane(&corners);
        for &point in &clipped[..clipped_len] {
            if point.z > -0.02 {
                continue;
            }
            left = left.min(point.x.atan2(-point.z));
            right = right.max(point.x.atan2(-point.z));
            down = down.min(point.y.atan2(-point.z));
            up = up.max(point.y.atan2(-point.z));
            visible = true;
        }
    }
    if !visible {
        return None;
    }
    const MARGIN: f32 = 0.05;
    left = (left - MARGIN).max(eye.fov.left);
    right = (right + MARGIN).min(eye.fov.right);
    down = (down - MARGIN).max(eye.fov.down);
    up = (up + MARGIN).min(eye.fov.up);
    if right - left < 0.02 || up - down < 0.02 {
        return None;
    }
    // Match the square swapchain by widening the short axis, staying inside the eye. A partial
    // image rect is not submitted: the runtime was treating that as a smaller window and clipping.
    let swap_aspect = swapchain.x as f32 / swapchain.y as f32;
    let span_x = right.tan() - left.tan();
    let span_y = up.tan() - down.tan();
    if span_x > 0.0 && span_y > 0.0 {
        let aspect = span_x / span_y;
        if aspect < swap_aspect {
            let half = span_y * swap_aspect * 0.5;
            let mid = (left.tan() + right.tan()) * 0.5;
            left = (mid - half).atan().max(eye.fov.left);
            right = (mid + half).atan().min(eye.fov.right);
        } else if aspect > swap_aspect {
            let half = span_x / swap_aspect * 0.5;
            let mid = (down.tan() + up.tan()) * 0.5;
            down = (mid - half).atan().max(eye.fov.down);
            up = (mid + half).atan().min(eye.fov.up);
        }
    }
    Some(PanelLayerFrame {
        view: ViewParams {
            pose: eye.pose,
            fov: Fov {
                left,
                right,
                up,
                down,
            },
        },
        origin: UVec2::ZERO,
        size: swapchain,
    })
}

/// Keeps the part of a panel quad in front of the eye, including the points where an edge
/// crosses the near plane. Those points are what stops an oblique panel from being clipped.
fn clip_to_near_plane(corners: &[Vec3; 4]) -> ([Vec3; 5], usize) {
    const NEAR: f32 = 0.05;
    let mut output = [Vec3::ZERO; 5];
    let mut len = 0usize;
    let mut previous = corners[3];
    let mut previous_in = previous.z <= -NEAR;
    for &current in corners {
        let current_in = current.z <= -NEAR;
        if current_in != previous_in {
            let denom = current.z - previous.z;
            if denom.abs() > 1e-6 && len < output.len() {
                let t = ((-NEAR - previous.z) / denom).clamp(0.0, 1.0);
                output[len] = previous + (current - previous) * t;
                len += 1;
            }
        }
        if current_in && len < output.len() {
            output[len] = current;
            len += 1;
        }
        previous = current;
        previous_in = current_in;
    }
    (output, len)
}
/// Vulkan view-projection for an eye that looks down -Z. Clip Y points down (row 0 = top), and
/// clip Z maps `[NEAR, FAR]` to `[0, 1]` so nearer points have smaller clip Z.
pub fn eye_view_projection(eye: &ViewParams) -> Mat4 {
    const NEAR: f32 = 0.05;
    const FAR: f32 = 100.0;
    let view = Mat4::from_rotation_translation(eye.pose.orientation, eye.pose.position).inverse();
    let left = NEAR * eye.fov.left.tan();
    let right = NEAR * eye.fov.right.tan();
    let up = NEAR * eye.fov.up.tan();
    let down = NEAR * eye.fov.down.tan();
    let proj = Mat4::from_cols(
        Vec4::new(2.0 * NEAR / (right - left), 0.0, 0.0, 0.0),
        Vec4::new(0.0, -2.0 * NEAR / (up - down), 0.0, 0.0),
        Vec4::new(
            (right + left) / (right - left),
            -(up + down) / (up - down),
            -FAR / (FAR - NEAR),
            -1.0,
        ),
        Vec4::new(0.0, 0.0, -FAR * NEAR / (FAR - NEAR), 0.0),
    );
    proj * view
}

/// Sharpening runs at full strength within this angle of the gaze and fades out by
/// `SHARPEN_OUTER_DEG`. Outside it a sharpened panel costs no extra texture reads.
const SHARPEN_INNER_DEG: f32 = 8.0;
const SHARPEN_OUTER_DEG: f32 = 12.0;

/// Where sharpening applies in an eye buffer of `viewport` pixels: the gaze `target` in window
/// coordinates (`gl_FragCoord`), then the full-strength and the zero radius in pixels. All zero
/// when the target is behind the eye, which turns sharpening off.
pub fn sharpen_fovea(eye: &ViewParams, target: Vec3, viewport: UVec2) -> [f32; 4] {
    let clip = eye_view_projection(eye) * target.extend(1.0);
    if clip.w <= 1e-4 {
        return [0.0; 4];
    }
    let ndc = clip.truncate() / clip.w;
    let size = viewport.as_vec2();
    // Pixels per unit of tangent across the view, the same scale the projection uses.
    let focal = size.x / (eye.fov.right.tan() - eye.fov.left.tan());
    [
        (ndc.x * 0.5 + 0.5) * size.x,
        (ndc.y * 0.5 + 0.5) * size.y,
        SHARPEN_INNER_DEG.to_radians().tan() * focal,
        SHARPEN_OUTER_DEG.to_radians().tan() * focal,
    ]
}

/// Per-panel picture correction. `PanelColor::default()` leaves the picture as decoded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelColor {
    /// Added to every channel in display (sRGB) space. 0 leaves it.
    pub brightness: f32,
    /// Scales the distance from mid-grey in display space. 1 leaves it.
    pub contrast: f32,
    /// 0 is greyscale, 1 leaves it, above 1 is stronger color.
    pub saturation: f32,
    /// Above 1 brightens the mid-tones, below 1 darkens them. Black and white stay.
    pub gamma: f32,
    /// Unsharp-mask strength over one display pixel. 0 is off and skips its texture reads.
    pub sharpening: f32,
}

impl Default for PanelColor {
    fn default() -> Self {
        Self {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            sharpening: 0.0,
        }
    }
}

/// A look drawn over a panel's picture. `None` draws the picture as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PanelEffect {
    #[default]
    None,
    Crt(CrtEffect),
}

/// A cathode ray tube: the picture drawn as scanlines through a phosphor mask, on a curved tube.
/// Every strength runs from 0, off, to 1. Outside the tube the panel is transparent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrtEffect {
    /// Scanlines from top to bottom. The picture is resampled to this many lines, so fewer lines
    /// look like an older, lower resolution set. The lines show only where each one is a few
    /// display pixels tall: more lines need a bigger or closer panel.
    pub lines: f32,
    /// How dark the gaps between scanlines are. Bright lines widen and fill their gap.
    pub scanlines: f32,
    /// Red, green and blue stripes of an aperture grille, one triad per two picture columns.
    pub mask: f32,
    /// How far the tube bulges. The picture's edges curve away and its corners round off.
    pub curvature: f32,
    /// Light bleeding from bright areas into their surroundings.
    pub glow: f32,
    /// Darkening toward the tube's edges.
    pub vignette: f32,
}

impl Default for CrtEffect {
    fn default() -> Self {
        Self {
            lines: 240.0,
            scanlines: 0.6,
            mask: 0.3,
            curvature: 0.3,
            glow: 0.2,
            vignette: 0.3,
        }
    }
}

/// One swapchain image target for `PanelGeometry::draw`, optionally paired with an
/// `XR_FB_foveation_vulkan` fragment density map image.
#[derive(Clone, Copy, Debug)]
pub struct PanelSwapchainImage {
    pub color_image: u64,
    /// Raw `VkImage` handle (`0` when swapchain foveation is not active).
    pub foveation_image: u64,
    pub foveation_size: UVec2,
}

/// How a `PanelSurface` composites against the background and other panels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PanelCompositing {
    /// Fully opaque surface.
    Opaque,
    /// Straight-alpha translucent surface (`opacity` in `0.0..1.0`).
    Translucent { opacity: f32 },
    /// Premultiplied-alpha cutout surface (CRT, menu, keyboard, watch, toast). When `blend_over`
    /// is true, drawn after other panels and blended over them (using stencil when available).
    Cutout { blend_over: bool, opacity: f32 },
}

impl PanelCompositing {
    pub fn is_cutout(self) -> bool {
        matches!(self, Self::Cutout { .. })
    }

    pub fn is_blend_over(self) -> bool {
        matches!(
            self,
            Self::Cutout {
                blend_over: true,
                ..
            }
        )
    }

    pub fn opacity(self) -> f32 {
        match self {
            Self::Opaque => 1.0,
            Self::Translucent { opacity } | Self::Cutout { opacity, .. } => opacity.clamp(0.0, 1.0),
        }
    }
}

/// Previous-frame fade state for a slow desktop stream (`weight` in `0.0..1.0`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelFrameBlend {
    /// Per eye: the `VkImageView` (`sample_view()`) that `texture[eye]` replaced.
    pub previous: [u64; 2],
    /// Weight of `texture` against `previous` (`0.0` = all previous, `1.0` = all current).
    pub weight: f32,
}

/// One panel rectangle sampled from a stream texture (`VkImageView` handles as `u64`).
pub struct PanelSurface {
    /// Per eye (0 left, 1 right): `VkImageView` (`sample_view()`) that eye samples.
    pub texture: [u64; 2],
    /// Per eye (0 left, 1 right): pixel dimensions of `texture[eye]`.
    pub texture_size: [UVec2; 2],
    /// Per eye, [u0, v0, u1, v1] of `texture[eye]` from its top left. Where the two differ,
    /// each eye's sampling stays inside its own rect, so a view never shows its neighbour's edge.
    pub uv: [[f32; 4]; 2],
    /// Optional previous-frame fade (`None` when showing `texture` alone at one texture read).
    pub frame_blend: Option<PanelFrameBlend>,
    pub center: Vec3,
    pub right: Vec3,
    pub up: Vec3,
    pub mipmapped: bool,
    pub color: PanelColor,
    pub compositing: PanelCompositing,
    /// Arc from the center to each side edge, in radians. 0 is flat. The width stays the arc
    /// length and the edges come toward the viewer. Matches `surface_offset` in the client and
    /// `curve` in `panel_geometry.glsl`.
    pub curve: f32,
    /// Multiplies the picture. 1 leaves it. Below 1 darkens a curved panel whose menu is open.
    pub shade: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CrtUbo {
    uv_rect: [f32; 4],
    tone: [f32; 4],
    crt_beam: [f32; 4],
    crt_tube: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PanelUbo {
    view_proj: [f32; 16],
    center_curve: [f32; 4],
    right_blend: [f32; 4],
    up_shade: [f32; 4],
    uv_rect: [f32; 4],
    uv_clamp: [f32; 4],
    tone: [f32; 4],
    fovea: [f32; 4],
    extra: [f32; 4],
    opacity_pad: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PointerUbo {
    view_proj: [f32; 16],
    ray_start: [f32; 4],
    ray_end: [f32; 4],
    eye: [f32; 4],
    color: [f32; 4],
    straight_output: u32,
    _pad: [u32; 3],
}

/// A panel's CRT, drawn by `CrtBaker` when its picture or settings change rather than for each
/// eye pixel every frame.
pub struct CrtTarget {
    context: Rc<GraphicsContext>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    sample_view: vk::ImageView,
    mip0_view: vk::ImageView,
    render_pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
    format: vk::Format,
    size: UVec2,
    mip_levels: u32,
}

impl CrtTarget {
    /// The size `crt` is drawn at for a panel `aspect` times as wide as it is tall: three pixels
    /// a line, enough for a beam's profile, and no more than 1440 lines of pixels in all.
    pub fn size_for(crt: &CrtEffect, aspect: f32) -> UVec2 {
        let height = (crt.lines * 3.0).clamp(256.0, 1440.0);
        let width = (height * aspect).clamp(64.0, 2560.0);
        UVec2::new(width.round() as u32 & !1, height.round() as u32 & !1)
    }

    /// `size_for` held to at most `max_long_side` on its longer edge.
    pub fn size_for_capped(crt: &CrtEffect, aspect: f32, max_long_side: u32) -> UVec2 {
        let full = Self::size_for(crt, aspect);
        let full_long = full.max_element();
        if max_long_side >= full_long || full_long == 0 {
            return full;
        }
        let scale = max_long_side as f32 / full_long as f32;
        let mut height = full.y as f32 * scale;
        let unaliased = crt.lines * 1.5;
        if height < crt.lines * 2.5 && height > unaliased {
            height = unaliased;
        }
        height = height.clamp(64.0, 1440.0);
        let width = (height * aspect).clamp(64.0, 2560.0);
        UVec2::new(width.round() as u32 & !1, height.round() as u32 & !1)
    }

    /// A `size` Vulkan image of `format` (`i64`), with up to `mip_levels` levels.
    pub fn new(context: Rc<GraphicsContext>, size: UVec2, format: i64, mip_levels: u32) -> Self {
        let vk_format = vk::Format::from_raw(format as i32);
        let max_levels = size.max_element().max(1).ilog2() + 1;
        let levels = mip_levels.clamp(1, max_levels);
        let core = context.vk_core();
        let (image, memory) = create_image_2d(
            core,
            size,
            vk_format,
            levels,
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST,
        );
        let sample_view = create_image_view_2d(
            &core.device,
            image,
            vk_format,
            vk::ImageAspectFlags::COLOR,
            0,
            levels,
        );
        let mip0_view = create_image_view_2d(
            &core.device,
            image,
            vk_format,
            vk::ImageAspectFlags::COLOR,
            0,
            1,
        );
        let render_pass = create_color_only_render_pass(&core.device, vk_format);
        let views = [mip0_view];
        let framebuffer = unsafe {
            core.device
                .create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(render_pass)
                        .attachments(&views)
                        .width(size.x)
                        .height(size.y)
                        .layers(1),
                    None,
                )
                .expect("vkCreateFramebuffer (CrtTarget) failed")
        };
        Self {
            context,
            image,
            memory,
            sample_view,
            mip0_view,
            render_pass,
            framebuffer,
            format: vk_format,
            size,
            mip_levels: levels,
        }
    }

    pub fn mipmapped(&self) -> bool {
        self.mip_levels > 1
    }

    pub fn sample_view(&self) -> u64 {
        self.sample_view.as_raw()
    }

    pub fn size(&self) -> UVec2 {
        self.size
    }
}

impl Drop for CrtTarget {
    fn drop(&mut self) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            device.destroy_framebuffer(self.framebuffer, None);
            device.destroy_render_pass(self.render_pass, None);
            device.destroy_image_view(self.mip0_view, None);
            device.destroy_image_view(self.sample_view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// Draws `CrtEffect`s into `CrtTarget`s.
pub struct CrtBaker {
    context: Rc<GraphicsContext>,
    vert_module: vk::ShaderModule,
    frag_module: vk::ShaderModule,
    ubo_ring: DynamicUboRing,
    tex_set_layout: vk::DescriptorSetLayout,
    desc_pools: [vk::DescriptorPool; FRAME_RING],
    sampler_mip: vk::Sampler,
    sampler_linear: vk::Sampler,
    pipeline_layout: vk::PipelineLayout,
    pipelines: RefCell<HashMap<vk::Format, vk::Pipeline>>,
    last_reset_gen: PerSubmitSlotReset,
}

impl CrtBaker {
    pub fn new(context: Rc<GraphicsContext>) -> Self {
        let device = context.ash_device();
        let vert_module = create_shader_module(device, CRT_BAKE_VERT_SPV);
        let frag_module = create_shader_module(device, CRT_BAKE_FRAG_SPV);
        let ubo_ring =
            DynamicUboRing::new(context.vk_core(), 32, std::mem::size_of::<CrtUbo>() as u64);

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
                .expect("vkCreateDescriptorSetLayout (CrtBaker) failed")
        };
        let set_layouts = [ubo_ring.set_layout, tex_set_layout];
        let pipeline_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts),
                    None,
                )
                .expect("vkCreatePipelineLayout (CrtBaker) failed")
        };

        let sampler_mip = unsafe {
            device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .mipmap_mode(vk::SamplerMipmapMode::LINEAR)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .max_lod(vk::LOD_CLAMP_NONE),
                    None,
                )
                .expect("vkCreateSampler (CrtBaker mip) failed")
        };
        let sampler_linear = unsafe {
            device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .max_lod(0.0),
                    None,
                )
                .expect("vkCreateSampler (CrtBaker linear) failed")
        };

        let desc_pools = std::array::from_fn(|_| {
            let pool_sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 32,
            }];
            unsafe {
                device
                    .create_descriptor_pool(
                        &vk::DescriptorPoolCreateInfo::default()
                            .max_sets(32)
                            .pool_sizes(&pool_sizes),
                        None,
                    )
                    .expect("vkCreateDescriptorPool (CrtBaker) failed")
            }
        });

        Self {
            context,
            vert_module,
            frag_module,
            ubo_ring,
            tex_set_layout,
            desc_pools,
            sampler_mip,
            sampler_linear,
            pipeline_layout,
            pipelines: RefCell::new(HashMap::new()),
            last_reset_gen: PerSubmitSlotReset::new(),
        }
    }

    fn get_or_create_pipeline(&self, target: &CrtTarget) -> vk::Pipeline {
        if let Some(&pipe) = self.pipelines.borrow().get(&target.format) {
            return pipe;
        }
        let device = self.context.ash_device();
        let entry = main_entry_name();
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(self.vert_module)
                .name(entry),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(self.frag_module)
                .name(entry),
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
            .layout(self.pipeline_layout)
            .render_pass(target.render_pass)
            .subpass(0)];

        let pipeline = unsafe {
            device
                .create_graphics_pipelines(
                    self.context.vk_core().pipeline_cache_handle(),
                    &pipe_info,
                    None,
                )
                .expect("vkCreateGraphicsPipelines (CrtBaker) failed")[0]
        };
        self.pipelines.borrow_mut().insert(target.format, pipeline);
        pipeline
    }

    /// Draws `crt` over the `uv` part of `picture` into `target`, the picture corrected by `color`
    /// first, then rebuilds the target's mipmaps.
    pub fn bake(
        &self,
        target: &CrtTarget,
        picture: &DesktopPictureTarget,
        uv: [f32; 4],
        color: &PanelColor,
        crt: &CrtEffect,
    ) {
        let context = Rc::clone(&self.context);
        let mut ring = context.cmd_ring.borrow_mut();
        let submit_gen = ring.next_submit_gen();
        ring.record_and_submit(|cmd, slot| {
            self.record_bake(cmd, slot, submit_gen, target, picture, uv, color, crt);
        });
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn record_bake(
        &self,
        cmd: vk::CommandBuffer,
        slot: usize,
        submit_gen: u64,
        target: &CrtTarget,
        picture: &DesktopPictureTarget,
        uv: [f32; 4],
        color: &PanelColor,
        crt: &CrtEffect,
    ) {
        let reset_slot = self.last_reset_gen.take_needs_reset(submit_gen);
        picture.record_ensure_mipmaps(cmd);
        let pipeline = self.get_or_create_pipeline(target);
        let device = self.context.ash_device();
        let aspect = target.size.x as f32 / target.size.y.max(1) as f32;
        let ubo = CrtUbo {
            uv_rect: uv,
            tone: [
                color.brightness,
                color.contrast,
                color.saturation,
                color.gamma,
            ],
            crt_beam: [crt.lines, crt.scanlines, crt.mask, crt.curvature],
            crt_tube: [crt.glow, crt.vignette, aspect, 0.0],
        };
        let sampler = if picture.mipmapped() {
            self.sampler_mip
        } else {
            self.sampler_linear
        };
        let vp = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: target.size.x as f32,
            height: target.size.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: target.size.x,
                height: target.size.y,
            },
        }];

        unsafe {
            let pool = self.desc_pools[slot];
            if reset_slot {
                device
                    .reset_descriptor_pool(pool, vk::DescriptorPoolResetFlags::empty())
                    .expect("vkResetDescriptorPool (CrtBaker) failed");
                self.ubo_ring.reset_slot(slot);
            }
            let layouts = [self.tex_set_layout];
            let tex_set = device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(pool)
                        .set_layouts(&layouts),
                )
                .expect("vkAllocateDescriptorSets (CrtBaker) failed")[0];
            let img_info = [vk::DescriptorImageInfo::default()
                .sampler(sampler)
                .image_view(picture.sample_view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let write = [vk::WriteDescriptorSet::default()
                .dst_set(tex_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&img_info)];
            device.update_descriptor_sets(&write, &[]);

            let ubo_off = self.ubo_ring.write(slot, &ubo);

            device.cmd_begin_render_pass(
                cmd,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(target.render_pass)
                    .framebuffer(target.framebuffer)
                    .render_area(scissor[0]),
                vk::SubpassContents::INLINE,
            );
            device.cmd_set_viewport(cmd, 0, &vp);
            device.cmd_set_scissor(cmd, 0, &scissor);
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[self.ubo_ring.descriptor_set],
                &[ubo_off],
            );
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                1,
                &[tex_set],
                &[],
            );
            device.cmd_draw(cmd, 3, 1, 0, 0);
            device.cmd_end_render_pass(cmd);

            if target.mip_levels > 1 {
                cmd_generate_mipmaps(
                    device,
                    cmd,
                    target.image,
                    target.size,
                    target.mip_levels,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                );
            }
        }
    }
}

impl Drop for CrtBaker {
    fn drop(&mut self) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            for (_, pipe) in self.pipelines.borrow_mut().drain() {
                device.destroy_pipeline(pipe, None);
            }
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            for pool in self.desc_pools {
                device.destroy_descriptor_pool(pool, None);
            }
            device.destroy_descriptor_set_layout(self.tex_set_layout, None);
            device.destroy_sampler(self.sampler_mip, None);
            device.destroy_sampler(self.sampler_linear, None);
            device.destroy_shader_module(self.vert_module, None);
            device.destroy_shader_module(self.frag_module, None);
        }
    }
}

/// A 3D passthrough rectangle to punch through VR/Dark Room and/or draw as frosted glass/outline.
#[derive(Clone, Copy, Debug)]
pub struct PassthroughRectDraw {
    pub center: Vec3,
    pub right: Vec3,
    pub up: Vec3,
    pub cutout_weight: f32,
    pub glass_weight: f32,
    pub outline_weight: f32,
    pub highlighted: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct PassthroughRectPush {
    pub vp: [f32; 16],
    pub center_halfw: [f32; 4],
    pub right_halfh: [f32; 4],
    pub up_cutout: [f32; 4],
    pub glass_outline: [f32; 4],
}

/// Lightweight inline pipelines for drawing 3D passthrough rectangles directly inside an existing
/// color-only render pass (such as `StreamDirect` / `StreamStaged`), avoiding a separate GMEM
/// load/store pass or depth attachment on mobile GPUs.
pub(crate) struct InlinePassthroughRectPipelines {
    layout: vk::PipelineLayout,
    cutout: vk::Pipeline,
    glass: vk::Pipeline,
}

impl InlinePassthroughRectPipelines {
    pub(crate) fn new(
        device: &ash::Device,
        pipeline_cache: vk::PipelineCache,
        render_pass: vk::RenderPass,
    ) -> Self {
        let push_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: std::mem::size_of::<PassthroughRectPush>() as u32,
        }];
        let layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&push_ranges),
                    None,
                )
                .expect("vkCreatePipelineLayout (InlinePassthroughRect) failed")
        };
        let vs = create_shader_module(device, PASSTHROUGH_RECT_VERT_SPV);
        let cutout_fs = create_shader_module(device, PASSTHROUGH_RECT_CUTOUT_FRAG_SPV);
        let glass_fs = create_shader_module(device, PASSTHROUGH_RECT_GLASS_FRAG_SPV);

        let entry = c"main";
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
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);

        let make_pipe = |fs: vk::ShaderModule, blend: vk::PipelineColorBlendAttachmentState| {
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(vs)
                    .name(entry),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(fs)
                    .name(entry),
            ];
            let blend_attachments = [blend];
            let color_blend =
                vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
            let info = vk::GraphicsPipelineCreateInfo::default()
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
                .subpass(0);
            unsafe {
                device
                    .create_graphics_pipelines(pipeline_cache, &[info], None)
                    .expect("vkCreateGraphicsPipelines (InlinePassthroughRect) failed")[0]
            }
        };

        let cutout = make_pipe(
            cutout_fs,
            vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::ZERO)
                .dst_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE)
                .alpha_blend_op(vk::BlendOp::MIN)
                .color_write_mask(vk::ColorComponentFlags::RGBA),
        );
        let glass = make_pipe(
            glass_fs,
            vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD)
                .color_write_mask(vk::ColorComponentFlags::RGBA),
        );

        unsafe {
            device.destroy_shader_module(vs, None);
            device.destroy_shader_module(cutout_fs, None);
            device.destroy_shader_module(glass_fs, None);
        }

        Self {
            layout,
            cutout,
            glass,
        }
    }

    pub(crate) unsafe fn record(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        view_proj: [f32; 16],
        rects: &[PassthroughRectDraw],
    ) {
        if rects.is_empty() {
            return;
        }
        if rects.iter().any(|r| r.cutout_weight > 1e-4) {
            unsafe {
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.cutout);
                for rect in rects.iter().filter(|r| r.cutout_weight > 1e-4) {
                    let push = PassthroughRectPush {
                        vp: view_proj,
                        center_halfw: [
                            rect.center.x,
                            rect.center.y,
                            rect.center.z,
                            rect.right.length(),
                        ],
                        right_halfh: [rect.right.x, rect.right.y, rect.right.z, rect.up.length()],
                        up_cutout: [rect.up.x, rect.up.y, rect.up.z, rect.cutout_weight],
                        glass_outline: [0.0; 4],
                    };
                    device.cmd_push_constants(
                        cmd,
                        self.layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        as_bytes(&push),
                    );
                    device.cmd_draw(cmd, 6, 1, 0, 0);
                }
            }
        }
        if rects
            .iter()
            .any(|r| r.glass_weight > 1e-4 || r.outline_weight > 1e-4)
        {
            unsafe {
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.glass);
                for rect in rects
                    .iter()
                    .filter(|r| r.glass_weight > 1e-4 || r.outline_weight > 1e-4)
                {
                    let push = PassthroughRectPush {
                        vp: view_proj,
                        center_halfw: [
                            rect.center.x,
                            rect.center.y,
                            rect.center.z,
                            rect.right.length(),
                        ],
                        right_halfh: [rect.right.x, rect.right.y, rect.right.z, rect.up.length()],
                        up_cutout: [rect.up.x, rect.up.y, rect.up.z, rect.cutout_weight],
                        glass_outline: [
                            rect.glass_weight,
                            rect.outline_weight,
                            if rect.highlighted { 1.0 } else { 0.0 },
                            0.0,
                        ],
                    };
                    device.cmd_push_constants(
                        cmd,
                        self.layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        as_bytes(&push),
                    );
                    device.cmd_draw(cmd, 6, 1, 0, 0);
                }
            }
        }
    }

    pub(crate) fn destroy(&self, device: &ash::Device) {
        unsafe {
            device.destroy_pipeline(self.cutout, None);
            device.destroy_pipeline(self.glass, None);
            device.destroy_pipeline_layout(self.layout, None);
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DarkRoomFlashlightPush {
    hole0: [f32; 4],
    hole1: [f32; 4],
    viewport_px: [f32; 2],
}

/// `[0]` = fast path (no frame blending, neutral tone),
/// `[1]` = frame blending + neutral tone,
/// `[2]` = general (frame blending + tone adjustment).
type PanelPipeVariants = [vk::Pipeline; 3];

enum PanelModePipelines {
    Standalone {
        plain_write_stencil: PanelPipeVariants,
        cutout_no_stencil: PanelPipeVariants,
        cutout_write_stencil: PanelPipeVariants,
        cutout_blend_over_empty: PanelPipeVariants,
        cutout_blend_over_panel: PanelPipeVariants,
        pointer_over_panels: vk::Pipeline,
        pointer_over_empty: vk::Pipeline,
        dark_room_flashlight: vk::Pipeline,
    },
    CompositeOverExisting {
        plain_blend_existing: PanelPipeVariants,
        cutout_blend_existing: PanelPipeVariants,
        pointer_over_existing: vk::Pipeline,
    },
}

struct PanelPipelineSet {
    render_pass: vk::RenderPass,
    plain_no_stencil: PanelPipeVariants,
    passthrough_cutout: vk::Pipeline,
    passthrough_glass: vk::Pipeline,
    mode: PanelModePipelines,
}

impl PanelPipelineSet {
    fn destroy(&self, device: &ash::Device) {
        unsafe {
            for pipe in self.plain_no_stencil {
                device.destroy_pipeline(pipe, None);
            }
            device.destroy_pipeline(self.passthrough_cutout, None);
            device.destroy_pipeline(self.passthrough_glass, None);
            match &self.mode {
                PanelModePipelines::Standalone {
                    plain_write_stencil,
                    cutout_no_stencil,
                    cutout_write_stencil,
                    cutout_blend_over_empty,
                    cutout_blend_over_panel,
                    pointer_over_panels,
                    pointer_over_empty,
                    dark_room_flashlight,
                } => {
                    for group in [
                        plain_write_stencil,
                        cutout_no_stencil,
                        cutout_write_stencil,
                        cutout_blend_over_empty,
                        cutout_blend_over_panel,
                    ] {
                        for &pipe in group {
                            device.destroy_pipeline(pipe, None);
                        }
                    }
                    device.destroy_pipeline(*pointer_over_panels, None);
                    device.destroy_pipeline(*pointer_over_empty, None);
                    device.destroy_pipeline(*dark_room_flashlight, None);
                }
                PanelModePipelines::CompositeOverExisting {
                    plain_blend_existing,
                    cutout_blend_existing,
                    pointer_over_existing,
                } => {
                    for group in [plain_blend_existing, cutout_blend_existing] {
                        for &pipe in group {
                            device.destroy_pipeline(pipe, None);
                        }
                    }
                    device.destroy_pipeline(*pointer_over_existing, None);
                }
            }
            device.destroy_render_pass(self.render_pass, None);
        }
    }
}

struct DepthAttachment {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    size: UVec2,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PanelFbKey {
    color_image: u64,
    foveation_image: Option<u64>,
    size: UVec2,
}

struct CachedPanelFb {
    color_view: vk::ImageView,
    fdm_view: Option<vk::ImageView>,
    framebuffer: vk::Framebuffer,
}

struct PanelAppFdm {
    swapchain_size: UVec2,
    images: [[StagedOptimalFdmImage; FRAME_RING]; 2],
    slot_centers: [[Option<Vec2>; FRAME_RING]; 2],
}

enum PanelFdm {
    Disabled,
    Runtime(PanelPipelineSet),
    App {
        pipelines: PanelPipelineSet,
        level: u8,
        state: RefCell<Option<PanelAppFdm>>,
    },
}

impl PanelFdm {
    fn pipelines(&self) -> Option<&PanelPipelineSet> {
        match self {
            Self::Disabled => None,
            Self::Runtime(set) | Self::App { pipelines: set, .. } => Some(set),
        }
    }
}

/// Backdrop configuration for `PanelGeometry` standalone eye passes.
#[derive(Clone, Copy)]
pub enum PanelBackdrop {
    /// Transparent background (for system passthrough behind panels, or compositing over VR).
    Transparent,
    /// Opaque dark room background with optional per-eye hand flashlight holes.
    DarkRoom {
        flashlights: [[Option<FlashlightHole>; 2]; 2],
    },
}

#[derive(Clone, Copy)]
enum EyePanelBackdrop {
    Transparent,
    DarkRoom {
        flashlights: [Option<FlashlightHole>; 2],
    },
}

/// Draws curved panel rectangles into an eye Vulkan swapchain with a depth/stencil buffer and
/// optional Vulkan fragment density map (runtime or app-driven eye-tracked), then draws controller
/// rays over them.
pub struct PanelGeometry {
    context: Rc<GraphicsContext>,
    color_format: vk::Format,
    depth_format: vk::Format,
    has_stencil: bool,
    panel_ubo: DynamicUboRing,
    pointer_ubo: DynamicUboRing,
    tex_set_layout: vk::DescriptorSetLayout,
    desc_pools: [vk::DescriptorPool; FRAME_RING],
    sampler_mip: vk::Sampler,
    sampler_linear: vk::Sampler,
    panel_layout: vk::PipelineLayout,
    pointer_layout: vk::PipelineLayout,
    flashlight_layout: vk::PipelineLayout,
    passthrough_rect_layout: vk::PipelineLayout,
    plain_set: PanelPipelineSet,
    fdm: PanelFdm,
    depth: RefCell<Option<DepthAttachment>>,
    framebuffers: RefCell<HashMap<PanelFbKey, CachedPanelFb>>,
}

fn pick_depth_format(instance: &ash::Instance, phys: vk::PhysicalDevice) -> (vk::Format, bool) {
    let candidates = [
        (vk::Format::D24_UNORM_S8_UINT, true),
        (vk::Format::D32_SFLOAT_S8_UINT, true),
        (vk::Format::D16_UNORM_S8_UINT, true),
        (vk::Format::D24_UNORM_S8_UINT, false),
        (vk::Format::D32_SFLOAT, false),
        (vk::Format::D16_UNORM, false),
    ];
    for (fmt, stencil) in candidates {
        let props = unsafe { instance.get_physical_device_format_properties(phys, fmt) };
        if props
            .optimal_tiling_features
            .contains(vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT)
        {
            return (fmt, stencil);
        }
    }
    (vk::Format::D16_UNORM, false)
}

#[allow(clippy::too_many_arguments)]
fn build_panel_pipeline_set(
    device: &ash::Device,
    pipeline_cache: vk::PipelineCache,
    color_format: vk::Format,
    depth_format: vk::Format,
    has_stencil: bool,
    with_fdm: bool,
    load_existing: bool,
    panel_layout: vk::PipelineLayout,
    pointer_layout: vk::PipelineLayout,
    flashlight_layout: vk::PipelineLayout,
    passthrough_rect_layout: vk::PipelineLayout,
    panel_vs: vk::ShaderModule,
    panel_plain_fs: vk::ShaderModule,
    panel_cutout_fs: vk::ShaderModule,
    pointer_vs: vk::ShaderModule,
    pointer_fs: vk::ShaderModule,
    flashlight_vs: vk::ShaderModule,
    flashlight_fs: vk::ShaderModule,
    passthrough_vs: vk::ShaderModule,
    passthrough_cutout_fs: vk::ShaderModule,
    passthrough_glass_fs: vk::ShaderModule,
) -> PanelPipelineSet {
    let color_att = vk::AttachmentDescription::default()
        .format(color_format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(if load_existing {
            vk::AttachmentLoadOp::LOAD
        } else {
            vk::AttachmentLoadOp::CLEAR
        })
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(if load_existing {
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL
        } else {
            vk::ImageLayout::UNDEFINED
        })
        .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let depth_att = vk::AttachmentDescription::default()
        .format(depth_format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::DONT_CARE)
        .stencil_load_op(if has_stencil {
            vk::AttachmentLoadOp::CLEAR
        } else {
            vk::AttachmentLoadOp::DONT_CARE
        })
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
    let fdm_att = vk::AttachmentDescription::default()
        .format(vk::Format::R8G8_UNORM)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::LOAD)
        .store_op(vk::AttachmentStoreOp::DONT_CARE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT)
        .final_layout(vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT);

    let atts_plain = [color_att, depth_att];
    let atts_fdm = [color_att, depth_att, fdm_att];
    let color_refs = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    }];
    let depth_ref = vk::AttachmentReference {
        attachment: 1,
        layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
    };
    let subpasses = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_refs)
        .depth_stencil_attachment(&depth_ref)];
    let dependencies = [vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
                | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
        )
        .dst_stage_mask(
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS,
        )
        .src_access_mask(if load_existing {
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE
        } else {
            vk::AccessFlags::empty()
        })
        .dst_access_mask(
            vk::AccessFlags::COLOR_ATTACHMENT_READ
                | vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
        )];

    let mut fdm_rp_info = vk::RenderPassFragmentDensityMapCreateInfoEXT::default()
        .fragment_density_map_attachment(vk::AttachmentReference {
            attachment: 2,
            layout: vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT,
        });
    let mut rp_info = vk::RenderPassCreateInfo::default()
        .attachments(if with_fdm { &atts_fdm } else { &atts_plain })
        .subpasses(&subpasses)
        .dependencies(&dependencies);
    if with_fdm {
        rp_info = rp_info.push_next(&mut fdm_rp_info);
    }
    let render_pass = unsafe {
        device
            .create_render_pass(&rp_info, None)
            .expect("vkCreateRenderPass (PanelGeometry) failed")
    };

    let entry = main_entry_name();
    let make_pipe_spec = |vs: vk::ShaderModule,
                          fs: vk::ShaderModule,
                          layout: vk::PipelineLayout,
                          depth_stencil: vk::PipelineDepthStencilStateCreateInfo<'_>,
                          blend: vk::PipelineColorBlendAttachmentState,
                          spec_vals: Option<[u32; 2]>| {
        let spec_data = spec_vals.unwrap_or([0, 0]);
        let spec_entries: [vk::SpecializationMapEntry; 2] =
            std::array::from_fn(|i| vk::SpecializationMapEntry {
                constant_id: i as u32,
                offset: (i * std::mem::size_of::<u32>()) as u32,
                size: std::mem::size_of::<u32>(),
            });
        let spec_bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                spec_data.as_ptr().cast::<u8>(),
                std::mem::size_of_val(&spec_data),
            )
        };
        let spec_info = vk::SpecializationInfo::default()
            .map_entries(&spec_entries)
            .data(spec_bytes);
        let mut frag_stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs)
            .name(entry);
        if spec_vals.is_some() {
            frag_stage = frag_stage.specialization_info(&spec_info);
        }
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vs)
                .name(entry),
            frag_stage,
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
        let blend_attachments = [blend];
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
            .depth_stencil_state(&depth_stencil)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic)
            .layout(layout)
            .render_pass(render_pass)
            .subpass(0)];
        unsafe {
            device
                .create_graphics_pipelines(pipeline_cache, &pipe_info, None)
                .expect("vkCreateGraphicsPipelines (PanelGeometry) failed")[0]
        }
    };
    let make_pipe = |vs, fs, layout, depth_stencil, blend| {
        make_pipe_spec(vs, fs, layout, depth_stencil, blend, None)
    };
    let make_panel_variants = |vs, fs, layout, depth_stencil, blend| -> PanelPipeVariants {
        [
            make_pipe_spec(vs, fs, layout, depth_stencil, blend, Some([0, 0])),
            make_pipe_spec(vs, fs, layout, depth_stencil, blend, Some([1, 0])),
            make_pipe_spec(vs, fs, layout, depth_stencil, blend, Some([1, 1])),
        ]
    };

    let no_blend = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(false)
        .color_write_mask(vk::ColorComponentFlags::RGBA);
    let blend_over_panel_state = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA);

    let ds_plain = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::LESS);

    let stencil_replace_1 = vk::StencilOpState::default()
        .fail_op(vk::StencilOp::KEEP)
        .depth_fail_op(vk::StencilOp::KEEP)
        .pass_op(vk::StencilOp::REPLACE)
        .compare_op(vk::CompareOp::ALWAYS)
        .compare_mask(0xFF)
        .write_mask(0xFF)
        .reference(1);
    let ds_write_stencil = ds_plain
        .stencil_test_enable(has_stencil)
        .front(stencil_replace_1)
        .back(stencil_replace_1);

    let stencil_eq = |reference: u32| {
        vk::StencilOpState::default()
            .fail_op(vk::StencilOp::KEEP)
            .depth_fail_op(vk::StencilOp::KEEP)
            .pass_op(vk::StencilOp::KEEP)
            .compare_op(vk::CompareOp::EQUAL)
            .compare_mask(0xFF)
            .write_mask(0x00)
            .reference(reference)
    };
    let ds_stencil_0 = ds_plain
        .stencil_test_enable(has_stencil)
        .front(stencil_eq(0))
        .back(stencil_eq(0));
    let ds_stencil_1 = ds_plain
        .stencil_test_enable(has_stencil)
        .front(stencil_eq(1))
        .back(stencil_eq(1));

    let pointer_blend_add = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ONE)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA);
    let pointer_blend_max = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ONE)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::MAX)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::MAX)
        .color_write_mask(vk::ColorComponentFlags::RGBA);

    let ds_pointer_panels = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(false)
        .depth_compare_op(vk::CompareOp::GREATER);
    let ds_pointer_empty = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(false)
        .depth_compare_op(vk::CompareOp::EQUAL);
    let ds_no_depth = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(false)
        .depth_write_enable(false);

    let mode = if load_existing {
        PanelModePipelines::CompositeOverExisting {
            plain_blend_existing: make_panel_variants(
                panel_vs,
                panel_plain_fs,
                panel_layout,
                ds_plain,
                blend_over_panel_state,
            ),
            cutout_blend_existing: make_panel_variants(
                panel_vs,
                panel_cutout_fs,
                panel_layout,
                ds_plain,
                blend_over_panel_state,
            ),
            pointer_over_existing: make_pipe(
                pointer_vs,
                pointer_fs,
                pointer_layout,
                ds_no_depth,
                pointer_blend_add,
            ),
        }
    } else {
        PanelModePipelines::Standalone {
            plain_write_stencil: make_panel_variants(
                panel_vs,
                panel_plain_fs,
                panel_layout,
                ds_write_stencil,
                no_blend,
            ),
            cutout_no_stencil: make_panel_variants(
                panel_vs,
                panel_cutout_fs,
                panel_layout,
                ds_plain,
                no_blend,
            ),
            cutout_write_stencil: make_panel_variants(
                panel_vs,
                panel_cutout_fs,
                panel_layout,
                ds_write_stencil,
                no_blend,
            ),
            cutout_blend_over_empty: make_panel_variants(
                panel_vs,
                panel_cutout_fs,
                panel_layout,
                ds_stencil_0,
                no_blend,
            ),
            cutout_blend_over_panel: make_panel_variants(
                panel_vs,
                panel_cutout_fs,
                panel_layout,
                ds_stencil_1,
                blend_over_panel_state,
            ),
            pointer_over_panels: make_pipe(
                pointer_vs,
                pointer_fs,
                pointer_layout,
                ds_pointer_panels,
                pointer_blend_add,
            ),
            pointer_over_empty: make_pipe(
                pointer_vs,
                pointer_fs,
                pointer_layout,
                ds_pointer_empty,
                pointer_blend_max,
            ),
            dark_room_flashlight: make_pipe(
                flashlight_vs,
                flashlight_fs,
                flashlight_layout,
                vk::PipelineDepthStencilStateCreateInfo::default()
                    .depth_test_enable(false)
                    .depth_write_enable(false),
                vk::PipelineColorBlendAttachmentState::default()
                    .blend_enable(false)
                    .color_write_mask(vk::ColorComponentFlags::A),
            ),
        }
    };

    let passthrough_cutout_blend = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ZERO)
        .dst_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE)
        .alpha_blend_op(vk::BlendOp::MIN)
        .color_write_mask(vk::ColorComponentFlags::RGBA);
    let passthrough_glass_blend = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA);

    PanelPipelineSet {
        render_pass,
        plain_no_stencil: make_panel_variants(
            panel_vs,
            panel_plain_fs,
            panel_layout,
            ds_plain,
            no_blend,
        ),
        passthrough_cutout: make_pipe(
            passthrough_vs,
            passthrough_cutout_fs,
            passthrough_rect_layout,
            vk::PipelineDepthStencilStateCreateInfo::default()
                .depth_test_enable(false)
                .depth_write_enable(false),
            passthrough_cutout_blend,
        ),
        passthrough_glass: make_pipe(
            passthrough_vs,
            passthrough_glass_fs,
            passthrough_rect_layout,
            vk::PipelineDepthStencilStateCreateInfo::default()
                .depth_test_enable(true)
                .depth_write_enable(false)
                .depth_compare_op(vk::CompareOp::LESS_OR_EQUAL),
            passthrough_glass_blend,
        ),
        mode,
    }
}

fn gaze_to_fdm_uv(eye: &ViewParams, gaze: Vec3) -> Vec2 {
    let clip = eye_view_projection(eye) * gaze.extend(1.0);
    if clip.w <= 1e-4 {
        return Vec2::splat(0.5);
    }
    let ndc = clip.truncate() / clip.w;
    Vec2::new(
        (ndc.x * 0.5 + 0.5).clamp(0.0, 1.0),
        (ndc.y * 0.5 + 0.5).clamp(0.0, 1.0),
    )
}

/// Computes a 64-pixel tile-aligned screen-space bounding rect for all `panels` and `pointers` in
/// `eye` view-projection space. Returns `None` if nothing overlaps the eye viewport, or the full
/// `swapchain` rect if any vertex crosses the near plane.
fn overlay_screen_bounds(
    view_proj: Mat4,
    viewport: UVec2,
    swapchain: UVec2,
    panels: &[PanelSurface],
    pointers: &[PointerRay],
    passthrough_rects: &[PassthroughRectDraw],
) -> Option<vk::Rect2D> {
    let full = vk::Rect2D {
        offset: vk::Offset2D { x: 0, y: 0 },
        extent: vk::Extent2D {
            width: swapchain.x,
            height: swapchain.y,
        },
    };
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;

    let mut include = |p: Vec3| -> bool {
        let clip = view_proj * p.extend(1.0);
        if clip.w <= 0.05 {
            return false;
        }
        let inv_w = 1.0 / clip.w;
        let sx = (clip.x * inv_w * 0.5 + 0.5) * viewport.x as f32;
        let sy = (clip.y * inv_w * 0.5 + 0.5) * viewport.y as f32;
        min_x = min_x.min(sx);
        min_y = min_y.min(sy);
        max_x = max_x.max(sx);
        max_y = max_y.max(sy);
        true
    };

    for panel in panels {
        let normal = panel.right.cross(panel.up).normalize_or_zero();
        // Sample a 3x3 grid on the panel (with curve sagitta bulge on edges) so curved panels
        // never clip at their midpoints.
        let bulge = if panel.curve.abs() > 1e-4 {
            let half_w = panel.right.length();
            let half_angle = panel.curve * 0.5;
            if half_angle.abs() > 1e-4 {
                half_w * (1.0 - half_angle.cos()) / half_angle.abs()
            } else {
                0.0
            }
        } else {
            0.0
        };
        for &u in &[-1.0_f32, 0.0, 1.0] {
            for &v in &[-1.0_f32, 0.0, 1.0] {
                let p = panel.center + panel.right * u + panel.up * v;
                if !include(p) {
                    return Some(full);
                }
                if bulge > 0.0 && (!include(p + normal * bulge) || !include(p - normal * bulge)) {
                    return Some(full);
                }
            }
        }
    }
    for ptr in pointers {
        if !include(ptr.origin) || !include(ptr.end) {
            return Some(full);
        }
    }
    for rect in passthrough_rects {
        let corners = [
            view_proj * (rect.center - rect.right - rect.up).extend(1.0),
            view_proj * (rect.center + rect.right - rect.up).extend(1.0),
            view_proj * (rect.center + rect.right + rect.up).extend(1.0),
            view_proj * (rect.center - rect.right + rect.up).extend(1.0),
        ];
        const NEAR_W: f32 = 0.05;
        // Clip the 4-vertex polygon against clip.w >= NEAR_W so rectangles behind the head are
        // culled completely (0 ms GPU) and rectangles partially crossing the near plane stay
        // tightly bounded instead of falling back to full-screen GMEM load/store.
        for i in 0..4 {
            let a = corners[i];
            let b = corners[(i + 1) % 4];
            let a_in = a.w >= NEAR_W;
            let b_in = b.w >= NEAR_W;
            let mut push_clip = |c: Vec4| {
                let inv_w = 1.0 / c.w;
                let sx = (c.x * inv_w * 0.5 + 0.5) * viewport.x as f32;
                let sy = (c.y * inv_w * 0.5 + 0.5) * viewport.y as f32;
                min_x = min_x.min(sx);
                min_y = min_y.min(sy);
                max_x = max_x.max(sx);
                max_y = max_y.max(sy);
            };
            if a_in {
                push_clip(a);
            }
            if a_in != b_in {
                let t = (NEAR_W - a.w) / (b.w - a.w);
                push_clip(a + (b - a) * t);
            }
        }
    }

    if !min_x.is_finite() {
        return None;
    }
    // Pad slightly for ray width / anti-aliased edges and snap outward to 64-px Adreno tiles.
    const PAD: f32 = 16.0;
    const TILE: u32 = 64;
    let x0 = ((min_x - PAD).floor().max(0.0) as u32).min(swapchain.x);
    let y0 = ((min_y - PAD).floor().max(0.0) as u32).min(swapchain.y);
    let x1 = ((max_x + PAD).ceil().max(0.0) as u32).min(swapchain.x);
    let y1 = ((max_y + PAD).ceil().max(0.0) as u32).min(swapchain.y);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let ax0 = (x0 / TILE) * TILE;
    let ay0 = (y0 / TILE) * TILE;
    let ax1 = x1.div_ceil(TILE).saturating_mul(TILE).min(swapchain.x);
    let ay1 = y1.div_ceil(TILE).saturating_mul(TILE).min(swapchain.y);
    Some(vk::Rect2D {
        offset: vk::Offset2D {
            x: ax0 as i32,
            y: ay0 as i32,
        },
        extent: vk::Extent2D {
            width: ax1.saturating_sub(ax0),
            height: ay1.saturating_sub(ay0),
        },
    })
}

impl PanelGeometry {
    pub fn new(
        context: Rc<GraphicsContext>,
        target_format: i64,
        app_fdm_level: Option<u8>,
        load_existing: bool,
    ) -> Self {
        let core = context.vk_core();
        let device = &core.device;
        let color_format = vk::Format::from_raw(target_format as i32);
        let (depth_format, has_stencil) = pick_depth_format(&core.instance, core.physical_device);

        let panel_ubo = DynamicUboRing::new(core, 128, std::mem::size_of::<PanelUbo>() as u64);
        let pointer_ubo = DynamicUboRing::new(core, 32, std::mem::size_of::<PointerUbo>() as u64);

        let tex_bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let tex_set_layout = unsafe {
            device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&tex_bindings),
                    None,
                )
                .expect("vkCreateDescriptorSetLayout (PanelGeometry) failed")
        };

        let panel_set_layouts = [panel_ubo.set_layout, tex_set_layout];
        let panel_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&panel_set_layouts),
                    None,
                )
                .expect("vkCreatePipelineLayout (PanelGeometry) failed")
        };
        let pointer_set_layouts = [pointer_ubo.set_layout];
        let pointer_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&pointer_set_layouts),
                    None,
                )
                .expect("vkCreatePipelineLayout (PointerGeometry) failed")
        };
        let flashlight_push_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: std::mem::size_of::<DarkRoomFlashlightPush>() as u32,
        }];
        let flashlight_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .push_constant_ranges(&flashlight_push_ranges),
                    None,
                )
                .expect("vkCreatePipelineLayout (DarkRoomFlashlight) failed")
        };
        let passthrough_rect_push_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: std::mem::size_of::<PassthroughRectPush>() as u32,
        }];
        let passthrough_rect_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .push_constant_ranges(&passthrough_rect_push_ranges),
                    None,
                )
                .expect("vkCreatePipelineLayout (PassthroughRect) failed")
        };

        // Cap mipmapped anisotropy at 8x (halves worst-case texture taps on oblique panels vs 16x);
        // apply a -1.0 LOD bias so 2x2 box-filtered mipmaps + OpenXR compositor resampling don't
        // over-blur desktop text (must match `PANEL_MIP_LOD_BIAS` in panel_geometry_fragment.glsl).
        // Keep non-mipmapped linear sampler anisotropy off (redundant without mip levels).
        const PANEL_MIP_LOD_BIAS: f32 = -1.0;
        let max_aniso = core.max_anisotropy.min(8.0);
        let aniso_enable = max_aniso > 1.0;
        let sampler_mip = unsafe {
            device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .mipmap_mode(vk::SamplerMipmapMode::LINEAR)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .mip_lod_bias(PANEL_MIP_LOD_BIAS)
                        .anisotropy_enable(aniso_enable)
                        .max_anisotropy(max_aniso)
                        .max_lod(vk::LOD_CLAMP_NONE),
                    None,
                )
                .expect("vkCreateSampler (PanelGeometry mip) failed")
        };
        let sampler_linear = unsafe {
            device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .anisotropy_enable(false)
                        .max_lod(0.0),
                    None,
                )
                .expect("vkCreateSampler (PanelGeometry linear) failed")
        };

        let desc_pools = std::array::from_fn(|_| {
            let pool_sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 256,
            }];
            unsafe {
                device
                    .create_descriptor_pool(
                        &vk::DescriptorPoolCreateInfo::default()
                            .max_sets(128)
                            .pool_sizes(&pool_sizes),
                        None,
                    )
                    .expect("vkCreateDescriptorPool (PanelGeometry) failed")
            }
        });

        let panel_vs = create_shader_module(device, PANEL_VERT_SPV);
        let panel_plain_fs = create_shader_module(device, PANEL_PLAIN_FRAG_SPV);
        let panel_cutout_fs = create_shader_module(device, PANEL_CUTOUT_FRAG_SPV);
        let pointer_vs = create_shader_module(device, POINTER_VERT_SPV);
        let pointer_fs = create_shader_module(device, POINTER_FRAG_SPV);
        let flashlight_vs = create_shader_module(device, DARK_ROOM_FLASHLIGHT_VERT_SPV);
        let flashlight_fs = create_shader_module(device, DARK_ROOM_FLASHLIGHT_FRAG_SPV);
        let passthrough_vs = create_shader_module(device, PASSTHROUGH_RECT_VERT_SPV);
        let passthrough_cutout_fs = create_shader_module(device, PASSTHROUGH_RECT_CUTOUT_FRAG_SPV);
        let passthrough_glass_fs = create_shader_module(device, PASSTHROUGH_RECT_GLASS_FRAG_SPV);

        let plain_set = build_panel_pipeline_set(
            device,
            core.pipeline_cache_handle(),
            color_format,
            depth_format,
            has_stencil,
            false,
            load_existing,
            panel_layout,
            pointer_layout,
            flashlight_layout,
            passthrough_rect_layout,
            panel_vs,
            panel_plain_fs,
            panel_cutout_fs,
            pointer_vs,
            pointer_fs,
            flashlight_vs,
            flashlight_fs,
            passthrough_vs,
            passthrough_cutout_fs,
            passthrough_glass_fs,
        );
        let fdm_set = core.supports_fragment_density_map.then(|| {
            build_panel_pipeline_set(
                device,
                core.pipeline_cache_handle(),
                color_format,
                depth_format,
                has_stencil,
                true,
                load_existing,
                panel_layout,
                pointer_layout,
                flashlight_layout,
                passthrough_rect_layout,
                panel_vs,
                panel_plain_fs,
                panel_cutout_fs,
                pointer_vs,
                pointer_fs,
                flashlight_vs,
                flashlight_fs,
                passthrough_vs,
                passthrough_cutout_fs,
                passthrough_glass_fs,
            )
        });
        core.save_pipeline_cache();

        unsafe {
            device.destroy_shader_module(panel_vs, None);
            device.destroy_shader_module(panel_plain_fs, None);
            device.destroy_shader_module(panel_cutout_fs, None);
            device.destroy_shader_module(pointer_vs, None);
            device.destroy_shader_module(pointer_fs, None);
            device.destroy_shader_module(flashlight_vs, None);
            device.destroy_shader_module(flashlight_fs, None);
            device.destroy_shader_module(passthrough_vs, None);
            device.destroy_shader_module(passthrough_cutout_fs, None);
            device.destroy_shader_module(passthrough_glass_fs, None);
        }

        let fdm = match (
            fdm_set,
            core.app_fdm_texel_size
                .and_then(|_| app_fdm_level.filter(|&lvl| lvl > 0)),
        ) {
            (Some(pipelines), Some(level)) => PanelFdm::App {
                pipelines,
                level,
                state: RefCell::new(None),
            },
            (Some(pipelines), None) => PanelFdm::Runtime(pipelines),
            (None, _) => PanelFdm::Disabled,
        };

        Self {
            context,
            color_format,
            depth_format,
            has_stencil,
            panel_ubo,
            pointer_ubo,
            tex_set_layout,
            desc_pools,
            sampler_mip,
            sampler_linear,
            panel_layout,
            pointer_layout,
            flashlight_layout,
            passthrough_rect_layout,
            plain_set,
            fdm,
            depth: RefCell::new(None),
            framebuffers: RefCell::new(HashMap::new()),
        }
    }

    fn ensure_depth(&self, size: UVec2) -> vk::ImageView {
        let mut depth_slot = self.depth.borrow_mut();
        if let Some(existing) = depth_slot.as_ref()
            && existing.size == size
        {
            return existing.view;
        }
        if let Some(old) = depth_slot.take() {
            self.context.wait_idle();
            self.clear_framebuffers();
            let device = self.context.ash_device();
            unsafe {
                device.destroy_image_view(old.view, None);
                device.destroy_image(old.image, None);
                device.free_memory(old.memory, None);
            }
        }
        let core = self.context.vk_core();
        // Depth/stencil is cleared on load and discarded on store (`DONT_CARE`), so mark it
        // tile-transient + `LAZILY_ALLOCATED` (saves ~26.2 MB DRAM per PanelGeometry at 2560x2560
        // on Adreno GMEM and avoids DRAM depth backing).
        let (image, memory) = create_transient_image_2d(
            core,
            size,
            self.depth_format,
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT
                | vk::ImageUsageFlags::TRANSIENT_ATTACHMENT,
        );
        let aspect = if self.has_stencil {
            vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL
        } else {
            vk::ImageAspectFlags::DEPTH
        };
        let view = create_image_view_2d(&core.device, image, self.depth_format, aspect, 0, 1);
        *depth_slot = Some(DepthAttachment {
            image,
            memory,
            view,
            size,
        });
        view
    }

    fn clear_framebuffers(&self) {
        let device = self.context.ash_device();
        for (_, fb) in self.framebuffers.borrow_mut().drain() {
            unsafe {
                device.destroy_framebuffer(fb.framebuffer, None);
                device.destroy_image_view(fb.color_view, None);
                if let Some(fdm_view) = fb.fdm_view {
                    device.destroy_image_view(fdm_view, None);
                }
            }
        }
    }

    fn get_or_create_framebuffer(
        &self,
        color_image: u64,
        foveation_image: Option<u64>,
        size: UVec2,
        depth_view: vk::ImageView,
        render_pass: vk::RenderPass,
    ) -> vk::Framebuffer {
        let key = PanelFbKey {
            color_image,
            foveation_image,
            size,
        };
        if let Some(fb) = self.framebuffers.borrow().get(&key) {
            return fb.framebuffer;
        }
        let device = self.context.ash_device();
        let color_view = create_image_view_2d(
            device,
            vk::Image::from_raw(color_image),
            self.color_format,
            vk::ImageAspectFlags::COLOR,
            0,
            1,
        );
        let fdm_view = foveation_image
            .map(|raw| create_fdm_image_view_2d(self.context.vk_core(), vk::Image::from_raw(raw)));
        let atts_plain = [color_view, depth_view];
        let atts_fdm = [
            color_view,
            depth_view,
            fdm_view.unwrap_or(vk::ImageView::null()),
        ];
        let attachments: &[vk::ImageView] = if fdm_view.is_some() {
            &atts_fdm
        } else {
            &atts_plain
        };
        let framebuffer = unsafe {
            device
                .create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(render_pass)
                        .attachments(attachments)
                        .width(size.x)
                        .height(size.y)
                        .layers(1),
                    None,
                )
                .expect("vkCreateFramebuffer (PanelGeometry) failed")
        };
        self.framebuffers.borrow_mut().insert(
            key,
            CachedPanelFb {
                color_view,
                fdm_view,
                framebuffer,
            },
        );
        framebuffer
    }

    fn ensure_app_fdm(&self, state: &RefCell<Option<PanelAppFdm>>, swapchain_size: UVec2) {
        let mut slot = state.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|fdm| fdm.swapchain_size == swapchain_size)
        {
            return;
        }
        if let Some(mut old) = slot.take() {
            self.context.wait_idle();
            self.clear_framebuffers();
            let device = self.context.ash_device();
            for eye in &mut old.images {
                for img in eye {
                    unsafe { img.destroy(device) };
                }
            }
        }
        let core = self.context.vk_core();
        let Some(texel_size) = core.app_fdm_texel_size else {
            return;
        };
        let fdm_w = swapchain_size.x.div_ceil(texel_size.width.max(1)).max(1);
        let fdm_h = swapchain_size.y.div_ceil(texel_size.height.max(1)).max(1);
        let fdm_size = UVec2::new(fdm_w, fdm_h);
        let images = std::array::from_fn(|_| {
            std::array::from_fn(|_| StagedOptimalFdmImage::new(core, fdm_size))
        });
        *slot = Some(PanelAppFdm {
            swapchain_size,
            images,
            slot_centers: [[None; FRAME_RING]; 2],
        });
    }

    /// Clears `target`, then draws `panels` and `pointers` over them from `eye`.
    #[expect(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        target: PanelSwapchainImage,
        swapchain: UVec2,
        viewport: UVec2,
        eye: &ViewParams,
        eye_index: usize,
        gaze: Vec3,
        panels: &[PanelSurface],
        pointers: &[PointerRay],
    ) {
        if swapchain.x == 0 || swapchain.y == 0 || viewport.x == 0 || viewport.y == 0 {
            return;
        }
        let fdm_image = (target.foveation_image != 0).then_some(target.foveation_image);
        let context = Rc::clone(&self.context);
        context
            .cmd_ring
            .borrow_mut()
            .record_and_submit(|cmd, slot| {
                unsafe {
                    self.context
                        .ash_device()
                        .reset_descriptor_pool(
                            self.desc_pools[slot],
                            vk::DescriptorPoolResetFlags::empty(),
                        )
                        .expect("vkResetDescriptorPool (PanelGeometry) failed");
                }
                self.panel_ubo.reset_slot(slot);
                self.pointer_ubo.reset_slot(slot);
                self.record_draw_eye(
                    cmd,
                    slot,
                    target.color_image,
                    fdm_image,
                    swapchain,
                    viewport,
                    eye,
                    eye_index,
                    gaze,
                    panels,
                    pointers,
                    EyePanelBackdrop::Transparent,
                    &[],
                );
            });
    }

    /// Uploads per-eye app-driven eye-tracked FDM (when enabled) and records BOTH eye passes into
    /// one command buffer without intermediate submits.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn record_draw_eyes(
        &self,
        cmd: vk::CommandBuffer,
        slot: usize,
        targets: [PanelSwapchainImage; 2],
        swapchain: UVec2,
        viewport: UVec2,
        eyes: &[ViewParams; 2],
        gaze: Vec3,
        panels: &[PanelSurface],
        pointers: &[PointerRay],
        backdrop: PanelBackdrop,
        passthrough_rects: &[PassthroughRectDraw],
    ) {
        if swapchain.x == 0 || swapchain.y == 0 || viewport.x == 0 || viewport.y == 0 {
            return;
        }
        let device = self.context.ash_device();
        let mut fdm_images: [Option<u64>; 2] =
            targets.map(|t| (t.foveation_image != 0).then_some(t.foveation_image));
        if let PanelFdm::App {
            level, ref state, ..
        } = self.fdm
            && fdm_images[0].is_none()
            && fdm_images[1].is_none()
        {
            self.ensure_app_fdm(state, swapchain);
            let mut app_fdm_ref = state.borrow_mut();
            let app_fdm = app_fdm_ref.as_mut().unwrap();
            let subresource = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let mut pre_barriers = [vk::ImageMemoryBarrier::default(); 2];
            let mut post_barriers = [vk::ImageMemoryBarrier::default(); 2];
            let mut copy_pairs = [(vk::Buffer::null(), vk::Image::null(), UVec2::ZERO); 2];
            let mut dirty_count = 0usize;
            for eye in 0..2 {
                let center_uv = gaze_to_fdm_uv(&eyes[eye], gaze);
                let fdm_img = &mut app_fdm.images[eye][slot];
                let size = fdm_img.size;
                fdm_images[eye] = Some(fdm_img.image.as_raw());
                let dirty = app_fdm.slot_centers[eye][slot]
                    .is_none_or(|prev| prev.distance_squared(center_uv) >= 1e-12);
                if !dirty {
                    continue;
                }
                app_fdm.slot_centers[eye][slot] = Some(center_uv);
                unsafe {
                    fill_radial_fdm(fdm_img.staging_slice_mut(), size, center_uv, level, false);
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

        // Reset this ring slot's descriptor pool and UBO sub-allocators ONCE before drawing either
        // eye so an eye-0 early return (e.g. off-screen overlay bounds in `load_existing` mode)
        // never leaks descriptor sets into eye 1.
        let device = self.context.ash_device();
        unsafe {
            device
                .reset_descriptor_pool(self.desc_pools[slot], vk::DescriptorPoolResetFlags::empty())
                .expect("vkResetDescriptorPool (PanelGeometry) failed");
            self.panel_ubo.reset_slot(slot);
            self.pointer_ubo.reset_slot(slot);
        }

        for eye in 0..2 {
            let eye_backdrop = match backdrop {
                PanelBackdrop::Transparent => EyePanelBackdrop::Transparent,
                PanelBackdrop::DarkRoom { flashlights } => EyePanelBackdrop::DarkRoom {
                    flashlights: flashlights[eye],
                },
            };
            self.record_draw_eye(
                cmd,
                slot,
                targets[eye].color_image,
                fdm_images[eye],
                swapchain,
                viewport,
                &eyes[eye],
                eye,
                gaze,
                panels,
                pointers,
                eye_backdrop,
                passthrough_rects,
            );
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn record_draw_eye(
        &self,
        cmd: vk::CommandBuffer,
        slot: usize,
        color_image: u64,
        foveation_image: Option<u64>,
        swapchain: UVec2,
        viewport: UVec2,
        eye: &ViewParams,
        eye_index: usize,
        gaze: Vec3,
        panels: &[PanelSurface],
        pointers: &[PointerRay],
        backdrop: EyePanelBackdrop,
        passthrough_rects: &[PassthroughRectDraw],
    ) {
        let (pipes, active_fdm_image) = match (foveation_image, self.fdm.pipelines()) {
            (Some(raw), Some(fdm_pipes)) => (fdm_pipes, Some(raw)),
            _ => (&self.plain_set, None),
        };
        let is_composite_over =
            matches!(pipes.mode, PanelModePipelines::CompositeOverExisting { .. });
        debug_assert!(
            !(is_composite_over && matches!(backdrop, EyePanelBackdrop::DarkRoom { .. })),
            "DarkRoom backdrop is only valid in Standalone PanelGeometry mode"
        );
        let depth_view = self.ensure_depth(swapchain);
        let framebuffer = self.get_or_create_framebuffer(
            color_image,
            active_fdm_image,
            swapchain,
            depth_view,
            pipes.render_pass,
        );

        let view_proj_mat = eye_view_projection(eye);
        let view_proj = view_proj_mat.to_cols_array();
        let fovea = sharpen_fovea(eye, gaze, viewport);
        let has_blend_over = panels.iter().any(|p| p.compositing.is_blend_over());
        let use_stencil = has_blend_over && self.has_stencil;

        // When compositing over an existing VR swapchain (`CompositeOverExisting`), restrict the
        // Vulkan `render_area` to the tile-aligned screen-space bounds of visible panels and
        // pointers so Adreno's tile-based GPU only loads/stores the touched GMEM tiles.
        let render_area = if is_composite_over {
            let Some(bounds) = overlay_screen_bounds(
                view_proj_mat,
                viewport,
                swapchain,
                panels,
                pointers,
                passthrough_rects,
            ) else {
                return;
            };
            bounds
        } else {
            vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D {
                    width: swapchain.x,
                    height: swapchain.y,
                },
            }
        };

        let vp = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: viewport.x as f32,
            height: viewport.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [render_area];
        let is_dark_room = matches!(backdrop, EyePanelBackdrop::DarkRoom { .. });
        let clear_values = [
            vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: if is_dark_room {
                        [0.008, 0.011, 0.020, 1.0]
                    } else {
                        [0.0, 0.0, 0.0, 0.0]
                    },
                },
            },
            vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 1.0,
                    stencil: 0,
                },
            },
        ];

        let device = self.context.ash_device();
        unsafe {
            let desc_pool = self.desc_pools[slot];

            device.cmd_begin_render_pass(
                cmd,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(pipes.render_pass)
                    .framebuffer(framebuffer)
                    .render_area(scissor[0])
                    .clear_values(&clear_values),
                vk::SubpassContents::INLINE,
            );
            device.cmd_set_viewport(cmd, 0, &vp);
            device.cmd_set_scissor(cmd, 0, &scissor);

            if let (
                PanelModePipelines::Standalone {
                    dark_room_flashlight,
                    ..
                },
                EyePanelBackdrop::DarkRoom { flashlights },
            ) = (&pipes.mode, backdrop)
                && (flashlights[0].is_some() || flashlights[1].is_some())
            {
                let pack = |h: Option<FlashlightHole>| match h {
                    Some(h) => [h.center_px.x, h.center_px.y, h.radius_px, h.feather_px],
                    None => [0.0; 4],
                };
                let push = DarkRoomFlashlightPush {
                    hole0: pack(flashlights[0]),
                    hole1: pack(flashlights[1]),
                    viewport_px: [viewport.x as f32, viewport.y as f32],
                };
                device.cmd_bind_pipeline(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    *dark_room_flashlight,
                );
                device.cmd_push_constants(
                    cmd,
                    self.flashlight_layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    as_bytes(&push),
                );
                device.cmd_draw(cmd, 3, 1, 0, 0);
            }

            // Punch 3D passthrough rectangle cutouts into the alpha channel (VR eye swapchain or
            // Desktop Dark Room background) using MIN blend so overlapping cutouts compose cleanly.
            if (is_dark_room || is_composite_over)
                && passthrough_rects.iter().any(|r| r.cutout_weight > 1e-4)
            {
                device.cmd_bind_pipeline(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    pipes.passthrough_cutout,
                );
                for rect in passthrough_rects.iter().filter(|r| r.cutout_weight > 1e-4) {
                    let push = PassthroughRectPush {
                        vp: view_proj,
                        center_halfw: [
                            rect.center.x,
                            rect.center.y,
                            rect.center.z,
                            rect.right.length(),
                        ],
                        right_halfh: [rect.right.x, rect.right.y, rect.right.z, rect.up.length()],
                        up_cutout: [rect.up.x, rect.up.y, rect.up.z, rect.cutout_weight],
                        glass_outline: [0.0; 4],
                    };
                    device.cmd_push_constants(
                        cmd,
                        self.passthrough_rect_layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        as_bytes(&push),
                    );
                    device.cmd_draw(cmd, 6, 1, 0, 0);
                }
            }

            let draw_one_panel = |panel: &PanelSurface, variants: PanelPipeVariants| {
                let blend = panel
                    .frame_blend
                    .filter(|b| b.weight < 1.0 && b.previous[eye_index] != 0);
                let tone_active = panel.color.brightness != 0.0
                    || panel.color.contrast != 1.0
                    || panel.color.saturation != 1.0
                    || panel.color.gamma != 1.0;
                let pipeline = if tone_active {
                    variants[2]
                } else if blend.is_some() {
                    variants[1]
                } else {
                    variants[0]
                };
                let pic_view = vk::ImageView::from_raw(panel.texture[eye_index]);
                let prev_view = match blend {
                    Some(b) => vk::ImageView::from_raw(b.previous[eye_index]),
                    None => pic_view,
                };
                let sampler = if panel.mipmapped {
                    self.sampler_mip
                } else {
                    self.sampler_linear
                };

                let layouts = [self.tex_set_layout];
                let tex_set = device
                    .allocate_descriptor_sets(
                        &vk::DescriptorSetAllocateInfo::default()
                            .descriptor_pool(desc_pool)
                            .set_layouts(&layouts),
                    )
                    .expect("vkAllocateDescriptorSets (PanelGeometry) failed")[0];
                let pic_info = [vk::DescriptorImageInfo::default()
                    .sampler(sampler)
                    .image_view(pic_view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                let prev_info = [vk::DescriptorImageInfo::default()
                    .sampler(sampler)
                    .image_view(prev_view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                let writes = [
                    vk::WriteDescriptorSet::default()
                        .dst_set(tex_set)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&pic_info),
                    vk::WriteDescriptorSet::default()
                        .dst_set(tex_set)
                        .dst_binding(1)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&prev_info),
                ];
                device.update_descriptor_sets(&writes, &[]);

                let [u0, v0, u1, v1] = panel.uv[eye_index];
                let tex_size = panel.texture_size[eye_index].max(UVec2::ONE).as_vec2();
                let half_texel = Vec2::splat(0.5) / tex_size;
                let (raw_lo, raw_hi) =
                    if panel.texture[0] == panel.texture[1] && panel.uv[0] == panel.uv[1] {
                        (Vec2::splat(-1.0), Vec2::splat(2.0))
                    } else {
                        (
                            Vec2::new(u0.min(u1), v0.min(v1)),
                            Vec2::new(u0.max(u1), v0.max(v1)),
                        )
                    };
                let mid = (raw_lo + raw_hi) * 0.5;
                let lo = (raw_lo + half_texel).min(mid);
                let hi = (raw_hi - half_texel).max(lo);
                let columns = if panel.curve > 0.0001 { 32u32 } else { 1u32 };
                let ubo = PanelUbo {
                    view_proj,
                    center_curve: [panel.center.x, panel.center.y, panel.center.z, panel.curve],
                    right_blend: [
                        panel.right.x,
                        panel.right.y,
                        panel.right.z,
                        blend.map_or(1.0, |b| b.weight),
                    ],
                    up_shade: [panel.up.x, panel.up.y, panel.up.z, panel.shade],
                    uv_rect: [u0, v0, u1, v1],
                    uv_clamp: [lo.x, lo.y, hi.x, hi.y],
                    tone: [
                        panel.color.brightness,
                        panel.color.contrast,
                        panel.color.saturation,
                        panel.color.gamma,
                    ],
                    fovea,
                    extra: [
                        panel.color.sharpening,
                        1.0 / columns as f32,
                        tex_size.x,
                        tex_size.y,
                    ],
                    opacity_pad: [panel.compositing.opacity(), 0.0, 0.0, 0.0],
                };
                let dyn_off = self.panel_ubo.write(slot, &ubo);

                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.panel_layout,
                    0,
                    &[self.panel_ubo.descriptor_set],
                    &[dyn_off],
                );
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.panel_layout,
                    1,
                    &[tex_set],
                    &[],
                );
                device.cmd_draw(cmd, columns * 6, 1, 0, 0);
            };

            match &pipes.mode {
                PanelModePipelines::CompositeOverExisting {
                    plain_blend_existing,
                    cutout_blend_existing,
                    ..
                } => {
                    // Single-layer VR compositing: VR game pixels are already in the color buffer,
                    // so opaque panels write directly while translucent/cutout surfaces blend over them.
                    for panel in panels.iter().filter(|p| !p.compositing.is_blend_over()) {
                        let pipe = match panel.compositing {
                            PanelCompositing::Opaque => pipes.plain_no_stencil,
                            PanelCompositing::Translucent { .. } => *plain_blend_existing,
                            PanelCompositing::Cutout { .. } => *cutout_blend_existing,
                        };
                        draw_one_panel(panel, pipe);
                    }
                    for panel in panels.iter().filter(|p| p.compositing.is_blend_over()) {
                        draw_one_panel(panel, *cutout_blend_existing);
                    }
                }
                PanelModePipelines::Standalone {
                    plain_write_stencil,
                    cutout_no_stencil,
                    cutout_write_stencil,
                    cutout_blend_over_empty,
                    cutout_blend_over_panel,
                    ..
                } => {
                    for panel in panels.iter().filter(|p| !p.compositing.is_blend_over()) {
                        let pipe = match (panel.compositing, use_stencil) {
                            (PanelCompositing::Cutout { .. }, false) => *cutout_no_stencil,
                            (PanelCompositing::Cutout { .. }, true) => *cutout_write_stencil,
                            (_, false) => pipes.plain_no_stencil,
                            (_, true) => *plain_write_stencil,
                        };
                        draw_one_panel(panel, pipe);
                    }

                    if has_blend_over {
                        if use_stencil {
                            for panel in panels.iter().filter(|p| p.compositing.is_blend_over()) {
                                draw_one_panel(panel, *cutout_blend_over_empty);
                            }
                            for panel in panels.iter().filter(|p| p.compositing.is_blend_over()) {
                                draw_one_panel(panel, *cutout_blend_over_panel);
                            }
                        } else {
                            for panel in panels.iter().filter(|p| p.compositing.is_blend_over()) {
                                draw_one_panel(panel, *cutout_no_stencil);
                            }
                        }
                    }
                }
            }

            if passthrough_rects
                .iter()
                .any(|r| r.glass_weight > 1e-4 || r.outline_weight > 1e-4)
            {
                device.cmd_bind_pipeline(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    pipes.passthrough_glass,
                );
                for rect in passthrough_rects
                    .iter()
                    .filter(|r| r.glass_weight > 1e-4 || r.outline_weight > 1e-4)
                {
                    let push = PassthroughRectPush {
                        vp: view_proj,
                        center_halfw: [
                            rect.center.x,
                            rect.center.y,
                            rect.center.z,
                            rect.right.length(),
                        ],
                        right_halfh: [rect.right.x, rect.right.y, rect.right.z, rect.up.length()],
                        up_cutout: [rect.up.x, rect.up.y, rect.up.z, rect.cutout_weight],
                        glass_outline: [
                            rect.glass_weight,
                            rect.outline_weight,
                            if rect.highlighted { 1.0 } else { 0.0 },
                            0.0,
                        ],
                    };
                    device.cmd_push_constants(
                        cmd,
                        self.passthrough_rect_layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        as_bytes(&push),
                    );
                    device.cmd_draw(cmd, 6, 1, 0, 0);
                }
            }

            if !pointers.is_empty() {
                let pointer_passes: &[(vk::Pipeline, u32)] = match &pipes.mode {
                    PanelModePipelines::CompositeOverExisting {
                        pointer_over_existing,
                        ..
                    } => &[(*pointer_over_existing, 0u32)],
                    PanelModePipelines::Standalone {
                        pointer_over_panels,
                        pointer_over_empty,
                        ..
                    } => &[(*pointer_over_panels, 0u32), (*pointer_over_empty, 1u32)],
                };
                for &(pipeline, straight) in pointer_passes {
                    device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                    for ray in pointers {
                        let (_, [start, end, eye_pos, color]) = pointer_params(eye, ray);
                        let ubo = PointerUbo {
                            view_proj,
                            ray_start: start,
                            ray_end: end,
                            eye: eye_pos,
                            color,
                            straight_output: straight,
                            _pad: [0; 3],
                        };
                        let dyn_off = self.pointer_ubo.write(slot, &ubo);
                        device.cmd_bind_descriptor_sets(
                            cmd,
                            vk::PipelineBindPoint::GRAPHICS,
                            self.pointer_layout,
                            0,
                            &[self.pointer_ubo.descriptor_set],
                            &[dyn_off],
                        );
                        if ray.hit {
                            device.cmd_draw(cmd, POINTER_RING, 1, POINTER_RIBBON, 0);
                        }
                        device.cmd_draw(cmd, POINTER_RIBBON, 1, 0, 0);
                    }
                }
            }

            device.cmd_end_render_pass(cmd);
        }
    }
}

impl Drop for PanelGeometry {
    fn drop(&mut self) {
        self.context.wait_idle();
        self.clear_framebuffers();
        let device = self.context.ash_device();
        match &mut self.fdm {
            PanelFdm::Disabled => {}
            PanelFdm::Runtime(pipes) => {
                pipes.destroy(device);
            }
            PanelFdm::App {
                pipelines, state, ..
            } => {
                if let Some(mut app_fdm) = state.get_mut().take() {
                    for eye in &mut app_fdm.images {
                        for img in eye {
                            unsafe { img.destroy(device) };
                        }
                    }
                }
                pipelines.destroy(device);
            }
        }
        if let Some(depth) = self.depth.borrow_mut().take() {
            unsafe {
                device.destroy_image_view(depth.view, None);
                device.destroy_image(depth.image, None);
                device.free_memory(depth.memory, None);
            }
        }
        self.plain_set.destroy(device);
        unsafe {
            device.destroy_pipeline_layout(self.panel_layout, None);
            device.destroy_pipeline_layout(self.pointer_layout, None);
            device.destroy_pipeline_layout(self.flashlight_layout, None);
            device.destroy_pipeline_layout(self.passthrough_rect_layout, None);
            for pool in self.desc_pools {
                device.destroy_descriptor_pool(pool, None);
            }
            device.destroy_descriptor_set_layout(self.tex_set_layout, None);
            device.destroy_sampler(self.sampler_mip, None);
            device.destroy_sampler(self.sampler_linear, None);
        }
    }
}

#[derive(Default)]
struct DesktopSlotResources {
    frames: Vec<DecodedFrame>,
    wait_semaphores: Vec<vk::Semaphore>,
}

/// Records an entire desktop frame's native Vulkan passes (keyboard barrier, decoded picture
/// blits, mipmap generation, CRT bakes, eye-tracked FDM upload, and both panel eye passes) into
/// ONE command buffer and ONE `vkQueueSubmit`, waiting on decoder `SYNC_FD` fences on the GPU and
/// pinning `DecodedFrame` leases until the ring slot's fence signals.
pub struct DesktopFrameBatcher {
    context: Rc<GraphicsContext>,
    slot_resources: RefCell<[DesktopSlotResources; FRAME_RING]>,
    semaphore_pool: RefCell<Vec<vk::Semaphore>>,
    wait_semaphores: RefCell<Vec<vk::Semaphore>>,
    wait_stages: RefCell<Vec<vk::PipelineStageFlags>>,
}

pub struct DesktopFrameRecorder {
    cmd: vk::CommandBuffer,
    slot: usize,
    submit_gen: u64,
}

impl DesktopFrameBatcher {
    pub fn new(context: Rc<GraphicsContext>) -> Self {
        Self {
            context,
            slot_resources: RefCell::new(std::array::from_fn(|_| DesktopSlotResources::default())),
            semaphore_pool: RefCell::new(Vec::with_capacity(FRAME_RING * 4)),
            wait_semaphores: RefCell::new(Vec::with_capacity(8)),
            wait_stages: RefCell::new(Vec::with_capacity(8)),
        }
    }

    pub fn submit_frame(
        &self,
        decoded_frames: Vec<DecodedFrame>,
        f: impl FnOnce(&mut DesktopFrameRecorder),
    ) {
        let core = self.context.vk_core();
        let mut wait_semaphores = self.wait_semaphores.borrow_mut();
        let mut wait_stages = self.wait_stages.borrow_mut();
        wait_semaphores.clear();
        wait_stages.clear();
        {
            let mut sem_pool = self.semaphore_pool.borrow_mut();
            for frame in &decoded_frames {
                if let Some(fd) = frame.take_acquire_fence_fd()
                    && let Some(sem) = consume_sync_fd_into_semaphore(core, fd, &mut sem_pool)
                {
                    wait_semaphores.push(sem);
                    wait_stages.push(vk::PipelineStageFlags::FRAGMENT_SHADER);
                }
            }
        }

        let mut ring = self.context.cmd_ring.borrow_mut();
        let submit_gen = ring.next_submit_gen();
        ring.record_and_submit_with_waits(&wait_semaphores, &wait_stages, |cmd, slot| {
            // `record_and_submit_with_waits` waited on `fences[slot]`, so old frames and
            // temporary SYNC_FD semaphores from `FRAME_RING` submits ago can be recycled.
            {
                let mut slots = self.slot_resources.borrow_mut();
                let slot_res = &mut slots[slot];
                self.semaphore_pool
                    .borrow_mut()
                    .extend(slot_res.wait_semaphores.drain(..));
                slot_res.wait_semaphores.extend_from_slice(&wait_semaphores);
                slot_res.frames = decoded_frames;
            }
            let mut rec = DesktopFrameRecorder {
                cmd,
                slot,
                submit_gen,
            };
            f(&mut rec);
        });
    }
}

impl Drop for DesktopFrameBatcher {
    fn drop(&mut self) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            for slot in self.slot_resources.get_mut() {
                for sem in slot.wait_semaphores.drain(..) {
                    device.destroy_semaphore(sem, None);
                }
                slot.frames.clear();
            }
            for sem in self.semaphore_pool.get_mut().drain(..) {
                device.destroy_semaphore(sem, None);
            }
        }
    }
}

impl DesktopFrameRecorder {
    pub fn timer_begin(&mut self, timer: &mut GpuPassTimer, index: usize) {
        timer.cmd_begin(self.cmd, index);
    }

    pub fn timer_end(&mut self, timer: &mut GpuPassTimer, index: usize) {
        timer.cmd_end(self.cmd, index);
    }

    /// # Safety
    /// `buffer` must be a valid decoded AHardwareBuffer pinned for this frame's `submit_frame`.
    pub unsafe fn blit(
        &mut self,
        blitter: &DesktopPictureBlitter,
        buffer: *mut c_void,
        target: &DesktopPictureTarget,
        foveation: Option<FoveatedFrame<'_>>,
    ) {
        unsafe {
            blitter.record_blit(
                self.cmd,
                self.slot,
                self.submit_gen,
                buffer,
                target,
                foveation,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            );
        }
    }

    pub fn ensure_mipmaps(&mut self, target: &DesktopPictureTarget) {
        target.record_ensure_mipmaps(self.cmd);
    }

    /// Copies mip 0 of `src` (`SHADER_READ_ONLY_OPTIMAL`) directly into an acquired OpenXR quad
    /// swapchain image (`dst_vk_image`), leaving `src` back in `SHADER_READ_ONLY_OPTIMAL` and
    /// `dst` in `COLOR_ATTACHMENT_OPTIMAL` ready for `xrReleaseSwapchainImage`.
    pub fn copy_to_quad_swapchain(&mut self, src: &DesktopPictureTarget, dst_vk_image: u64) {
        let device = src.context.ash_device();
        let dst = vk::Image::from_raw(dst_vk_image);
        let size = src.size;
        let subresource = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let pre = [
            vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_READ)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(src.image)
                .subresource_range(subresource),
            vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(dst)
                .subresource_range(subresource),
        ];
        let region = [vk::ImageCopy {
            src_subresource: vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            src_offset: vk::Offset3D::default(),
            dst_subresource: vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            dst_offset: vk::Offset3D::default(),
            extent: vk::Extent3D {
                width: size.x,
                height: size.y,
                depth: 1,
            },
        }];
        let post = [
            vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(src.image)
                .subresource_range(subresource),
            vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(dst)
                .subresource_range(subresource),
        ];
        unsafe {
            device.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::FRAGMENT_SHADER | vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &pre,
            );
            device.cmd_copy_image(
                self.cmd,
                src.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                dst,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
            device.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER
                    | vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &post,
            );
        }
    }

    pub fn bake_crt(
        &mut self,
        baker: &CrtBaker,
        target: &CrtTarget,
        picture: &DesktopPictureTarget,
        uv: [f32; 4],
        color: &PanelColor,
        crt: &CrtEffect,
    ) {
        baker.record_bake(
            self.cmd,
            self.slot,
            self.submit_gen,
            target,
            picture,
            uv,
            color,
            crt,
        );
    }

    pub fn mask_quad_swapchain(
        &mut self,
        masker: &QuadPlaneMasker,
        src: &DesktopPictureTarget,
        dst_vk_image: u64,
        size: UVec2,
        params: QuadMaskParams,
    ) {
        masker.record_mask(
            self.cmd,
            self.slot,
            self.submit_gen,
            src,
            dst_vk_image,
            size,
            params,
        );
    }

    #[expect(clippy::too_many_arguments)]
    pub fn draw_panel_eyes(
        &mut self,
        geometry: &PanelGeometry,
        targets: [PanelSwapchainImage; 2],
        swapchain: UVec2,
        viewport: UVec2,
        eyes: &[ViewParams; 2],
        gaze: Vec3,
        panels: &[PanelSurface],
        pointers: &[PointerRay],
        backdrop: PanelBackdrop,
        passthrough_rects: &[PassthroughRectDraw],
    ) {
        geometry.record_draw_eyes(
            self.cmd,
            self.slot,
            targets,
            swapchain,
            viewport,
            eyes,
            gaze,
            panels,
            pointers,
            backdrop,
            passthrough_rects,
        );
    }
}

pub struct DesktopOverlayView {
    pub swapchain_index: u32,
    pub view_params: ViewParams,
}

/// Draws controller rays into a transparent projection layer while the menu is open (otherwise
/// `PanelGeometry` draws them into the panel layer), and the panel menu into its own swapchain.
/// The virtual keyboard is drawn premultiplied into a texture the panel pass samples, so it
/// shares the panels' depth. Quad-layer swapchains get straight alpha: Pico composites a
/// premultiplied layer as if it were straight.
///
/// Straight-alpha targets use a single 2-subpass Vulkan render pass with a tile-transient
/// `LAZILY_ALLOCATED` premultiplied attachment (0 DRAM bytes on Adreno GMEM): Subpass 0 renders
/// premultiplied quads/labels/pointers and Subpass 1 resolves to straight alpha via `subpassLoad`.
pub struct DesktopOverlayRenderer {
    context: Rc<GraphicsContext>,
    format: vk::Format,
    view_resolution: UVec2,
    render_pass_resolved: vk::RenderPass,
    render_pass_premultiplied: vk::RenderPass,
    menu_vert: vk::ShaderModule,
    menu_frag: vk::ShaderModule,
    label_vert: vk::ShaderModule,
    label_frag: vk::ShaderModule,
    pointer_vert: vk::ShaderModule,
    pointer_frag: vk::ShaderModule,
    resolve_vert: vk::ShaderModule,
    resolve_frag: vk::ShaderModule,
    label_set_layout: vk::DescriptorSetLayout,
    resolve_set_layout: vk::DescriptorSetLayout,
    label_sampler: vk::Sampler,
    menu_pipeline_layout: vk::PipelineLayout,
    menu_pipeline_resolved: vk::Pipeline,
    menu_pipeline_premul: vk::Pipeline,
    label_pipeline_layout: vk::PipelineLayout,
    label_pipeline_resolved: vk::Pipeline,
    label_pipeline_premul: vk::Pipeline,
    pointer_pipeline_layout: vk::PipelineLayout,
    pointer_pipeline: vk::Pipeline,
    resolve_pipeline_layout: vk::PipelineLayout,
    resolve_pipeline: vk::Pipeline,
    /// Shared tile-transient premultiplied scratch attachment for the eye overlay (2-subpass GMEM).
    eye_transient: TransientResolveAttachment,
    eye_views: [Vec<vk::ImageView>; 2],
    eye_framebuffers: [Vec<vk::Framebuffer>; 2],
    /// Indexed by `OverlaySurface`.
    surfaces: [SurfaceState; 4],
}

/// Push-constant payload (96 bytes) for `QuadPlaneMasker`: up to 3 flat half-space clip planes
/// plus an optional cylinder half-space clip (supporting flat↔flat, flat↔curved, and curved↔curved
/// 3D intersections on native OpenXR Quads/Cylinders).
#[derive(Clone, Copy, Debug)]
pub struct QuadMaskParams {
    pub planes: [[f32; 4]; 3],
    pub cyl_x: [f32; 4],
    pub cyl_y: [f32; 4],
    /// `[cyl_radius, cyl_sign (+1 inside, -1 outside, 0 unused), cyl_bias, self_curve]`
    pub cyl_params: [f32; 4],
}

impl QuadMaskParams {
    pub fn differs_from(&self, other: &Self) -> bool {
        let diff4 = |a: [f32; 4], b: [f32; 4]| {
            (0..4).any(|k| a[k].is_nan() || b[k].is_nan() || (a[k] - b[k]).abs() > 1e-4)
        };
        (0..3).any(|i| diff4(self.planes[i], other.planes[i]))
            || diff4(self.cyl_x, other.cyl_x)
            || diff4(self.cyl_y, other.cyl_y)
            || diff4(self.cyl_params, other.cyl_params)
    }
}

/// Copies a desktop panel texture into an OpenXR `CompositionLayerQuad` / `CylinderKHR` swapchain
/// while masking `alpha = 0` on the far side of intersecting panel planes/cylinders (with 1-pixel
/// anti-aliasing), enabling exact 3D diagonal intersections between native OpenXR layers.
pub struct QuadPlaneMasker {
    context: Rc<GraphicsContext>,
    format: vk::Format,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    sampler: vk::Sampler,
    desc_pools: [vk::DescriptorPool; FRAME_RING],
    framebuffers: RefCell<HashMap<(u64, UVec2), (vk::ImageView, vk::Framebuffer)>>,
    last_reset_gen: PerSubmitSlotReset,
}

impl QuadPlaneMasker {
    pub fn new(context: Rc<GraphicsContext>, target_format: i64) -> Self {
        let core = context.vk_core();
        let device = &core.device;
        let format = vk::Format::from_raw(target_format as i32);

        let att = [vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::DONT_CARE)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let color_ref = [vk::AttachmentReference {
            attachment: 0,
            layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        }];
        let subpass = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color_ref)];
        let dep = [vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::FRAGMENT_SHADER)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags::SHADER_READ)
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
        let render_pass = unsafe {
            device
                .create_render_pass(
                    &vk::RenderPassCreateInfo::default()
                        .attachments(&att)
                        .subpasses(&subpass)
                        .dependencies(&dep),
                    None,
                )
                .expect("vkCreateRenderPass (QuadPlaneMasker) failed")
        };

        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let set_layout = unsafe {
            device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .expect("vkCreateDescriptorSetLayout (QuadPlaneMasker) failed")
        };
        let push_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: 96,
        }];
        let layouts = [set_layout];
        let pipeline_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&layouts)
                        .push_constant_ranges(&push_ranges),
                    None,
                )
                .expect("vkCreatePipelineLayout (QuadPlaneMasker) failed")
        };

        let vs = create_shader_module(
            device,
            include_bytes!(concat!(env!("OUT_DIR"), "/quad_plane_mask.vert.spv")),
        );
        let fs = create_shader_module(
            device,
            include_bytes!(concat!(env!("OUT_DIR"), "/quad_plane_mask.frag.spv")),
        );
        let entry = c"main";
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vs)
                .name(entry),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fs)
                .name(entry),
        ];
        let vi = vk::PipelineVertexInputStateCreateInfo::default();
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let vp_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rast = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_att = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(false)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dyn_ci = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
        let pipe_ci = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vp_state)
            .rasterization_state(&rast)
            .multisample_state(&ms)
            .color_blend_state(&blend)
            .dynamic_state(&dyn_ci)
            .layout(pipeline_layout)
            .render_pass(render_pass)
            .subpass(0)];
        let pipeline = unsafe {
            let p = device
                .create_graphics_pipelines(vk::PipelineCache::null(), &pipe_ci, None)
                .expect("vkCreateGraphicsPipelines (QuadPlaneMasker) failed")[0];
            device.destroy_shader_module(vs, None);
            device.destroy_shader_module(fs, None);
            p
        };

        let sampler = unsafe {
            device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                    None,
                )
                .expect("vkCreateSampler (QuadPlaneMasker) failed")
        };

        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 8,
        }];
        let desc_pools = std::array::from_fn(|_| unsafe {
            device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(8)
                        .pool_sizes(&pool_sizes),
                    None,
                )
                .expect("vkCreateDescriptorPool (QuadPlaneMasker) failed")
        });

        Self {
            context,
            format,
            render_pass,
            set_layout,
            pipeline_layout,
            pipeline,
            sampler,
            desc_pools,
            framebuffers: RefCell::new(HashMap::new()),
            last_reset_gen: PerSubmitSlotReset::new(),
        }
    }

    pub fn evict_images(&self, images: &[u64]) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        let mut fbs = self.framebuffers.borrow_mut();
        fbs.retain(|&(img, _), &mut (view, fb)| {
            if images.contains(&img) {
                unsafe {
                    device.destroy_framebuffer(fb, None);
                    device.destroy_image_view(view, None);
                }
                false
            } else {
                true
            }
        });
    }

    fn get_or_create_fb(&self, dst_vk_image: u64, size: UVec2) -> vk::Framebuffer {
        let key = (dst_vk_image, size);
        if let Some(&(_, fb)) = self.framebuffers.borrow().get(&key) {
            return fb;
        }
        let device = self.context.ash_device();
        let view = create_image_view_2d(
            device,
            vk::Image::from_raw(dst_vk_image),
            self.format,
            vk::ImageAspectFlags::COLOR,
            0,
            1,
        );
        let atts = [view];
        let fb = unsafe {
            device
                .create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(self.render_pass)
                        .attachments(&atts)
                        .width(size.x)
                        .height(size.y)
                        .layers(1),
                    None,
                )
                .expect("vkCreateFramebuffer (QuadPlaneMasker) failed")
        };
        self.framebuffers.borrow_mut().insert(key, (view, fb));
        fb
    }

    #[expect(clippy::too_many_arguments)]
    fn record_mask(
        &self,
        cmd: vk::CommandBuffer,
        slot: usize,
        submit_gen: u64,
        src: &DesktopPictureTarget,
        dst_vk_image: u64,
        size: UVec2,
        params: QuadMaskParams,
    ) {
        let reset_slot = self.last_reset_gen.take_needs_reset(submit_gen);
        let device = self.context.ash_device();
        let fb = self.get_or_create_fb(dst_vk_image, size);
        let pool = self.desc_pools[slot];
        let layouts = [self.set_layout];
        let vp = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: size.x as f32,
            height: size.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: size.x,
                height: size.y,
            },
        }];
        let mut push_bytes = [0u8; 96];
        let vals = params
            .planes
            .into_iter()
            .flatten()
            .chain(params.cyl_x)
            .chain(params.cyl_y)
            .chain(params.cyl_params);
        for (chunk, val) in push_bytes.chunks_exact_mut(4).zip(vals) {
            chunk.copy_from_slice(&val.to_le_bytes());
        }
        unsafe {
            if reset_slot {
                device
                    .reset_descriptor_pool(pool, vk::DescriptorPoolResetFlags::empty())
                    .expect("vkResetDescriptorPool (QuadPlaneMasker) failed");
            }
            let set = device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(pool)
                        .set_layouts(&layouts),
                )
                .expect("vkAllocateDescriptorSets (QuadPlaneMasker) failed")[0];
            let img_info = [vk::DescriptorImageInfo {
                sampler: self.sampler,
                image_view: src.sample_view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            let writes = [vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&img_info)];
            device.update_descriptor_sets(&writes, &[]);

            device.cmd_begin_render_pass(
                cmd,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(self.render_pass)
                    .framebuffer(fb)
                    .render_area(scissor[0]),
                vk::SubpassContents::INLINE,
            );
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            device.cmd_set_viewport(cmd, 0, &vp);
            device.cmd_set_scissor(cmd, 0, &scissor);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[set],
                &[],
            );
            device.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                &push_bytes,
            );
            device.cmd_draw(cmd, 3, 1, 0, 0);
            device.cmd_end_render_pass(cmd);
        }
    }
}

impl Drop for QuadPlaneMasker {
    fn drop(&mut self) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            for (_, (view, fb)) in self.framebuffers.get_mut().drain() {
                device.destroy_framebuffer(fb, None);
                device.destroy_image_view(view, None);
            }
            for pool in self.desc_pools {
                device.destroy_descriptor_pool(pool, None);
            }
            device.destroy_sampler(self.sampler, None);
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_render_pass(self.render_pass, None);
        }
    }
}

/// A flat overlay drawn from `MenuQuad`s, rendered into a premultiplied texture the panel pass draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlaySurface {
    /// A panel's menu, the Quick Menu, or a video's control bar.
    Menu = 0,
    Keyboard = 1,
    /// Glanceable Wrist Watch HUD.
    Watch = 2,
    /// Floating Windows Toast Notification banner.
    Toast = 3,
}

/// Tile-transient `LAZILY_ALLOCATED` premultiplied color attachment + input-attachment descriptor
/// set for Subpass 1 `subpassLoad` straight-alpha resolve.
struct TransientResolveAttachment {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    desc_pool: vk::DescriptorPool,
    desc_set: vk::DescriptorSet,
}

impl TransientResolveAttachment {
    fn new(
        core: &super::vk_util::VulkanCore,
        resolution: UVec2,
        format: vk::Format,
        resolve_set_layout: vk::DescriptorSetLayout,
    ) -> Self {
        let device = &core.device;
        let (image, memory) = create_transient_image_2d(
            core,
            resolution,
            format,
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::INPUT_ATTACHMENT,
        );
        let view = create_image_view_2d(device, image, format, vk::ImageAspectFlags::COLOR, 0, 1);
        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::INPUT_ATTACHMENT,
            descriptor_count: 1,
        }];
        let desc_pool = unsafe {
            device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(1)
                        .pool_sizes(&pool_sizes),
                    None,
                )
                .expect("vkCreateDescriptorPool (overlay resolve) failed")
        };
        let layouts = [resolve_set_layout];
        let desc_set = unsafe {
            device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(&layouts),
                )
                .expect("vkAllocateDescriptorSets (overlay resolve) failed")[0]
        };
        let img_info = [vk::DescriptorImageInfo {
            sampler: vk::Sampler::null(),
            image_view: view,
            image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        }];
        let writes = [vk::WriteDescriptorSet::default()
            .dst_set(desc_set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::INPUT_ATTACHMENT)
            .image_info(&img_info)];
        unsafe {
            device.update_descriptor_sets(&writes, &[]);
        }
        Self {
            image,
            memory,
            view,
            desc_pool,
            desc_set,
        }
    }

    unsafe fn destroy(&self, device: &ash::Device) {
        unsafe {
            device.destroy_descriptor_pool(self.desc_pool, None);
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

struct LabelAtlas {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    desc_pool: vk::DescriptorPool,
    desc_set: vk::DescriptorSet,
}

impl LabelAtlas {
    fn new(
        context: &GraphicsContext,
        set_layout: vk::DescriptorSetLayout,
        sampler: vk::Sampler,
        lines: &[String],
        style: LabelStyle,
    ) -> Self {
        let (pixels, width, height) = label_atlas(lines, style);
        let size = UVec2::new(width, height);
        let core = context.vk_core();
        let device = &core.device;
        let (image, memory) = create_image_2d(
            core,
            size,
            vk::Format::R8G8B8A8_UNORM,
            1,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        );
        upload_rgba8_image_2d(
            core,
            &mut context.cmd_ring.borrow_mut(),
            image,
            size,
            &pixels,
        );
        let view = create_image_view_2d(
            device,
            image,
            vk::Format::R8G8B8A8_UNORM,
            vk::ImageAspectFlags::COLOR,
            0,
            1,
        );
        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 1,
        }];
        let desc_pool = unsafe {
            device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(1)
                        .pool_sizes(&pool_sizes),
                    None,
                )
                .expect("vkCreateDescriptorPool (overlay label) failed")
        };
        let layouts = [set_layout];
        let desc_set = unsafe {
            device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(&layouts),
                )
                .expect("vkAllocateDescriptorSets (overlay label) failed")[0]
        };
        let img_info = [vk::DescriptorImageInfo {
            sampler,
            image_view: view,
            image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        }];
        let writes = [vk::WriteDescriptorSet::default()
            .dst_set(desc_set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&img_info)];
        unsafe {
            device.update_descriptor_sets(&writes, &[]);
        }
        Self {
            image,
            memory,
            view,
            desc_pool,
            desc_set,
        }
    }

    unsafe fn destroy(&self, device: &ash::Device) {
        unsafe {
            device.destroy_descriptor_pool(self.desc_pool, None);
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SurfaceAlphaMode {
    Premultiplied,
    #[allow(dead_code)]
    Resolved,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundOverlayPipeline {
    None,
    Menu,
    Label,
}

/// One surface's text and the images it is drawn into.
struct SurfaceState {
    style: LabelStyle,
    /// Drawn premultiplied straight into its target, for the panel pass's cutout program,
    /// instead of resolved to straight alpha for a quad layer.
    alpha_mode: SurfaceAlphaMode,
    label_atlas: RefCell<LabelAtlas>,
    label_lines: RefCell<Vec<String>>,
    /// Target views and framebuffers, recreated when the surface's pixel size changes.
    targets: RefCell<SurfaceTargets>,
}

enum SurfaceTargets {
    Unbound,
    Premultiplied {
        resolution: UVec2,
        target_views: Vec<vk::ImageView>,
        framebuffers: Vec<vk::Framebuffer>,
    },
    Resolved {
        resolution: UVec2,
        target_views: Vec<vk::ImageView>,
        framebuffers: Vec<vk::Framebuffer>,
        transient: TransientResolveAttachment,
    },
}

impl SurfaceTargets {
    unsafe fn destroy(self, device: &ash::Device) {
        match self {
            Self::Unbound => {}
            Self::Premultiplied {
                target_views,
                framebuffers,
                ..
            } => unsafe {
                for fb in framebuffers {
                    device.destroy_framebuffer(fb, None);
                }
                for view in target_views {
                    device.destroy_image_view(view, None);
                }
            },
            Self::Resolved {
                target_views,
                framebuffers,
                transient,
                ..
            } => unsafe {
                for fb in framebuffers {
                    device.destroy_framebuffer(fb, None);
                }
                for view in target_views {
                    device.destroy_image_view(view, None);
                }
                transient.destroy(device);
            },
        }
    }
}

fn create_overlay_resolved_render_pass(device: &ash::Device, format: vk::Format) -> vk::RenderPass {
    let attachments = [
        // Attachment 0: tile-transient premultiplied scratch (cleared in GMEM, never stored).
        vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::DONT_CARE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
        // Attachment 1: straight-alpha OpenXR swapchain target (overwritten by Subpass 1 resolve).
        vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::DONT_CARE)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL),
    ];
    let subpass0_color = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    }];
    let subpass1_input = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    }];
    let subpass1_color = [vk::AttachmentReference {
        attachment: 1,
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    }];
    let subpasses = [
        vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&subpass0_color),
        vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .input_attachments(&subpass1_input)
            .color_attachments(&subpass1_color),
    ];
    let dependencies = [
        vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(
                vk::PipelineStageFlags::FRAGMENT_SHADER
                    | vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            )
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(
                vk::AccessFlags::INPUT_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            )
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
            .dependency_flags(vk::DependencyFlags::BY_REGION),
        vk::SubpassDependency::default()
            .src_subpass(0)
            .dst_subpass(1)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::FRAGMENT_SHADER)
            .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
            .dst_access_mask(vk::AccessFlags::INPUT_ATTACHMENT_READ)
            .dependency_flags(vk::DependencyFlags::BY_REGION),
        vk::SubpassDependency::default()
            .src_subpass(1)
            .dst_subpass(vk::SUBPASS_EXTERNAL)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::BOTTOM_OF_PIPE)
            .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
            .dst_access_mask(vk::AccessFlags::empty())
            .dependency_flags(vk::DependencyFlags::BY_REGION),
    ];
    unsafe {
        device
            .create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachments)
                    .subpasses(&subpasses)
                    .dependencies(&dependencies),
                None,
            )
            .expect("vkCreateRenderPass (overlay resolved) failed")
    }
}

fn create_overlay_premultiplied_render_pass(
    device: &ash::Device,
    format: vk::Format,
) -> vk::RenderPass {
    let attachments = [vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let color_refs = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    }];
    let subpasses = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_refs)];
    let dependencies = [
        vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::FRAGMENT_SHADER)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags::SHADER_READ)
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE),
        vk::SubpassDependency::default()
            .src_subpass(0)
            .dst_subpass(vk::SUBPASS_EXTERNAL)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::FRAGMENT_SHADER)
            .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ),
    ];
    unsafe {
        device
            .create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachments)
                    .subpasses(&subpasses)
                    .dependencies(&dependencies),
                None,
            )
            .expect("vkCreateRenderPass (overlay premultiplied) failed")
    }
}

#[allow(clippy::too_many_arguments)]
fn create_overlay_pipeline(
    device: &ash::Device,
    pipeline_cache: vk::PipelineCache,
    render_pass: vk::RenderPass,
    subpass: u32,
    layout: vk::PipelineLayout,
    vert: vk::ShaderModule,
    frag: vk::ShaderModule,
    premultiplied_blend: bool,
) -> vk::Pipeline {
    let entry = main_entry_name();
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vert)
            .name(entry),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(frag)
            .name(entry),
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
    let blend_attachment = if premultiplied_blend {
        vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)
    } else {
        vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(false)
            .color_write_mask(vk::ColorComponentFlags::RGBA)
    };
    let blend_attachments = [blend_attachment];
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
        .subpass(subpass)];
    unsafe {
        device
            .create_graphics_pipelines(pipeline_cache, &pipe_info, None)
            .expect("vkCreateGraphicsPipelines (overlay) failed")[0]
    }
}

impl DesktopOverlayRenderer {
    pub fn new(
        context: Rc<GraphicsContext>,
        view_resolution: UVec2,
        swapchain_textures: [Vec<u64>; 2],
        target_format: i64,
    ) -> Self {
        let core = context.vk_core();
        let device = &core.device;
        let format = vk::Format::from_raw(target_format as i32);

        let render_pass_resolved = create_overlay_resolved_render_pass(device, format);
        let render_pass_premultiplied = create_overlay_premultiplied_render_pass(device, format);

        let label_bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let label_set_layout = unsafe {
            device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&label_bindings),
                    None,
                )
                .expect("vkCreateDescriptorSetLayout (overlay label) failed")
        };
        let resolve_bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::INPUT_ATTACHMENT)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let resolve_set_layout = unsafe {
            device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&resolve_bindings),
                    None,
                )
                .expect("vkCreateDescriptorSetLayout (overlay resolve) failed")
        };
        let label_sampler = create_linear_clamp_sampler(device);

        let push_128 = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: 128,
        }];
        let menu_pipeline_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&push_128),
                    None,
                )
                .expect("vkCreatePipelineLayout (overlay menu) failed")
        };
        let label_set_layouts = [label_set_layout];
        let label_pipeline_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&label_set_layouts)
                        .push_constant_ranges(&push_128),
                    None,
                )
                .expect("vkCreatePipelineLayout (overlay label) failed")
        };
        let pointer_pipeline_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&push_128),
                    None,
                )
                .expect("vkCreatePipelineLayout (overlay pointer) failed")
        };
        let resolve_set_layouts = [resolve_set_layout];
        let resolve_pipeline_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&resolve_set_layouts),
                    None,
                )
                .expect("vkCreatePipelineLayout (overlay resolve) failed")
        };

        let menu_vert = create_shader_module(device, OVERLAY_MENU_VERT_SPV);
        let menu_frag = create_shader_module(device, OVERLAY_MENU_FRAG_SPV);
        let label_vert = create_shader_module(device, OVERLAY_LABEL_VERT_SPV);
        let label_frag = create_shader_module(device, OVERLAY_LABEL_FRAG_SPV);
        let pointer_vert = create_shader_module(device, OVERLAY_POINTER_VERT_SPV);
        let pointer_frag = create_shader_module(device, OVERLAY_POINTER_FRAG_SPV);
        let resolve_vert = create_shader_module(device, OVERLAY_RESOLVE_VERT_SPV);
        let resolve_frag = create_shader_module(device, OVERLAY_RESOLVE_FRAG_SPV);

        let menu_pipeline_resolved = create_overlay_pipeline(
            device,
            core.pipeline_cache_handle(),
            render_pass_resolved,
            0,
            menu_pipeline_layout,
            menu_vert,
            menu_frag,
            true,
        );
        let menu_pipeline_premul = create_overlay_pipeline(
            device,
            core.pipeline_cache_handle(),
            render_pass_premultiplied,
            0,
            menu_pipeline_layout,
            menu_vert,
            menu_frag,
            true,
        );
        let label_pipeline_resolved = create_overlay_pipeline(
            device,
            core.pipeline_cache_handle(),
            render_pass_resolved,
            0,
            label_pipeline_layout,
            label_vert,
            label_frag,
            true,
        );
        let label_pipeline_premul = create_overlay_pipeline(
            device,
            core.pipeline_cache_handle(),
            render_pass_premultiplied,
            0,
            label_pipeline_layout,
            label_vert,
            label_frag,
            true,
        );
        let pointer_pipeline = create_overlay_pipeline(
            device,
            core.pipeline_cache_handle(),
            render_pass_resolved,
            0,
            pointer_pipeline_layout,
            pointer_vert,
            pointer_frag,
            true,
        );
        let resolve_pipeline = create_overlay_pipeline(
            device,
            core.pipeline_cache_handle(),
            render_pass_resolved,
            1,
            resolve_pipeline_layout,
            resolve_vert,
            resolve_frag,
            false,
        );

        let eye_transient =
            TransientResolveAttachment::new(core, view_resolution, format, resolve_set_layout);
        let mut eye_views: [Vec<vk::ImageView>; 2] = [Vec::new(), Vec::new()];
        let mut eye_framebuffers: [Vec<vk::Framebuffer>; 2] = [Vec::new(), Vec::new()];
        for eye in 0..2 {
            for &raw_img in &swapchain_textures[eye] {
                let view = create_image_view_2d(
                    device,
                    vk::Image::from_raw(raw_img),
                    format,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    1,
                );
                let atts = [eye_transient.view, view];
                let fb = unsafe {
                    device
                        .create_framebuffer(
                            &vk::FramebufferCreateInfo::default()
                                .render_pass(render_pass_resolved)
                                .attachments(&atts)
                                .width(view_resolution.x)
                                .height(view_resolution.y)
                                .layers(1),
                            None,
                        )
                        .expect("vkCreateFramebuffer (overlay eye) failed")
                };
                eye_views[eye].push(view);
                eye_framebuffers[eye].push(fb);
            }
        }

        let surfaces = [
            (MENU_LABELS, SurfaceAlphaMode::Premultiplied),
            (KEY_LABELS, SurfaceAlphaMode::Premultiplied),
            (WATCH_LABELS, SurfaceAlphaMode::Premultiplied),
            (TOAST_LABELS, SurfaceAlphaMode::Premultiplied),
        ]
        .map(|(style, alpha_mode)| {
            let lines = vec![" ".to_owned()];
            let atlas = LabelAtlas::new(&context, label_set_layout, label_sampler, &lines, style);
            SurfaceState {
                style,
                alpha_mode,
                label_atlas: RefCell::new(atlas),
                label_lines: RefCell::new(lines),
                targets: RefCell::new(SurfaceTargets::Unbound),
            }
        });

        Self {
            context,
            format,
            view_resolution,
            render_pass_resolved,
            render_pass_premultiplied,
            menu_vert,
            menu_frag,
            label_vert,
            label_frag,
            pointer_vert,
            pointer_frag,
            resolve_vert,
            resolve_frag,
            label_set_layout,
            resolve_set_layout,
            label_sampler,
            menu_pipeline_layout,
            menu_pipeline_resolved,
            menu_pipeline_premul,
            label_pipeline_layout,
            label_pipeline_resolved,
            label_pipeline_premul,
            pointer_pipeline_layout,
            pointer_pipeline,
            resolve_pipeline_layout,
            resolve_pipeline,
            eye_transient,
            eye_views,
            eye_framebuffers,
            surfaces,
        }
    }

    /// Replace `surface`'s text. Each line is one row, top to bottom, matching
    /// `MenuQuad::label_span`.
    pub fn set_labels(&self, surface: OverlaySurface, lines: &[String]) {
        let state = &self.surfaces[surface as usize];
        if lines.is_empty() || *state.label_lines.borrow() == lines {
            return;
        }
        // `LabelAtlas::new` submits and waits on the shared graphics queue, guaranteeing prior
        // frames sampling the old atlas have completed before we destroy it.
        let new_atlas = LabelAtlas::new(
            &self.context,
            self.label_set_layout,
            self.label_sampler,
            lines,
            state.style,
        );
        // Drain in-flight overlay command buffers before destroying the previous label atlas.
        self.context.cmd_ring.borrow_mut().wait_all();
        let old_atlas = state.label_atlas.replace(new_atlas);
        unsafe {
            old_atlas.destroy(self.context.ash_device());
        }
        *state.label_lines.borrow_mut() = lines.to_vec();
    }

    /// Points `surface`'s rendering at `vk_images`, each `resolution` pixels: a quad layer's
    /// swapchain images, or for the keyboard the one texture the panel pass reads.
    pub fn set_targets(&self, surface: OverlaySurface, vk_images: &[u64], resolution: UVec2) {
        if resolution.x == 0 || resolution.y == 0 || vk_images.is_empty() {
            return;
        }
        let core = self.context.vk_core();
        let device = &core.device;
        let state = &self.surfaces[surface as usize];

        let mut target_views = Vec::with_capacity(vk_images.len());
        let mut framebuffers = Vec::with_capacity(vk_images.len());
        let next_targets = match state.alpha_mode {
            SurfaceAlphaMode::Resolved => {
                let transient = TransientResolveAttachment::new(
                    core,
                    resolution,
                    self.format,
                    self.resolve_set_layout,
                );
                for &raw_img in vk_images {
                    let view = create_image_view_2d(
                        device,
                        vk::Image::from_raw(raw_img),
                        self.format,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        1,
                    );
                    let atts = [transient.view, view];
                    let fb = unsafe {
                        device
                            .create_framebuffer(
                                &vk::FramebufferCreateInfo::default()
                                    .render_pass(self.render_pass_resolved)
                                    .attachments(&atts)
                                    .width(resolution.x)
                                    .height(resolution.y)
                                    .layers(1),
                                None,
                            )
                            .expect("vkCreateFramebuffer (overlay menu) failed")
                    };
                    target_views.push(view);
                    framebuffers.push(fb);
                }
                SurfaceTargets::Resolved {
                    resolution,
                    target_views,
                    framebuffers,
                    transient,
                }
            }
            SurfaceAlphaMode::Premultiplied => {
                for &raw_img in vk_images {
                    let view = create_image_view_2d(
                        device,
                        vk::Image::from_raw(raw_img),
                        self.format,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        1,
                    );
                    let atts = [view];
                    let fb = unsafe {
                        device
                            .create_framebuffer(
                                &vk::FramebufferCreateInfo::default()
                                    .render_pass(self.render_pass_premultiplied)
                                    .attachments(&atts)
                                    .width(resolution.x)
                                    .height(resolution.y)
                                    .layers(1),
                                None,
                            )
                            .expect("vkCreateFramebuffer (overlay keyboard) failed")
                    };
                    target_views.push(view);
                    framebuffers.push(fb);
                }
                SurfaceTargets::Premultiplied {
                    resolution,
                    target_views,
                    framebuffers,
                }
            }
        };

        let old_targets = state.targets.replace(next_targets);
        if !matches!(old_targets, SurfaceTargets::Unbound) {
            self.context.cmd_ring.borrow_mut().wait_all();
            unsafe {
                old_targets.destroy(device);
            }
        }
    }

    /// Draws `quads` on `surface` so `view` fills target image `image_index`.
    pub fn render_surface(
        &self,
        surface: OverlaySurface,
        image_index: u32,
        view: &ViewParams,
        quads: &[MenuQuad],
    ) {
        let state = &self.surfaces[surface as usize];
        let targets = state.targets.borrow();
        let (resolution, framebuffer, render_pass, menu_pipeline, label_pipeline, resolve_desc_set) =
            match &*targets {
                SurfaceTargets::Unbound => return,
                SurfaceTargets::Premultiplied {
                    resolution,
                    framebuffers,
                    ..
                } => {
                    let Some(&fb) = framebuffers.get(image_index as usize) else {
                        return;
                    };
                    (
                        *resolution,
                        fb,
                        self.render_pass_premultiplied,
                        self.menu_pipeline_premul,
                        self.label_pipeline_premul,
                        None,
                    )
                }
                SurfaceTargets::Resolved {
                    resolution,
                    framebuffers,
                    transient,
                    ..
                } => {
                    let Some(&fb) = framebuffers.get(image_index as usize) else {
                        return;
                    };
                    (
                        *resolution,
                        fb,
                        self.render_pass_resolved,
                        self.menu_pipeline_resolved,
                        self.label_pipeline_resolved,
                        Some(transient.desc_set),
                    )
                }
            };

        let device = self.context.ash_device();
        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: resolution.x as f32,
            height: resolution.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: resolution.x,
                height: resolution.y,
            },
        }];
        let clear_transparent = vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 0.0],
            },
        };
        let clear_values = [clear_transparent, clear_transparent];
        let label_desc_set = state.label_atlas.borrow().desc_set;
        let view_proj = view_projection(view).to_cols_array();

        self.context
            .cmd_ring
            .borrow_mut()
            .record_and_submit(|cmd, _| unsafe {
                device.cmd_begin_render_pass(
                    cmd,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(render_pass)
                        .framebuffer(framebuffer)
                        .render_area(scissor[0])
                        .clear_values(
                            &clear_values[..if resolve_desc_set.is_some() { 2 } else { 1 }],
                        ),
                    vk::SubpassContents::INLINE,
                );
                device.cmd_set_viewport(cmd, 0, &viewport);
                device.cmd_set_scissor(cmd, 0, &scissor);

                let mut bound = BoundOverlayPipeline::None;
                for quad in quads {
                    if quad.is_label() {
                        if bound != BoundOverlayPipeline::Label {
                            device.cmd_bind_pipeline(
                                cmd,
                                vk::PipelineBindPoint::GRAPHICS,
                                label_pipeline,
                            );
                            device.cmd_bind_descriptor_sets(
                                cmd,
                                vk::PipelineBindPoint::GRAPHICS,
                                self.label_pipeline_layout,
                                0,
                                &[label_desc_set],
                                &[],
                            );
                            bound = BoundOverlayPipeline::Label;
                        }
                        draw_menu_vk(device, cmd, self.label_pipeline_layout, &view_proj, quad);
                    } else {
                        if bound != BoundOverlayPipeline::Menu {
                            device.cmd_bind_pipeline(
                                cmd,
                                vk::PipelineBindPoint::GRAPHICS,
                                menu_pipeline,
                            );
                            bound = BoundOverlayPipeline::Menu;
                        }
                        draw_menu_vk(device, cmd, self.menu_pipeline_layout, &view_proj, quad);
                    }
                }

                if let Some(resolve_set) = resolve_desc_set {
                    device.cmd_next_subpass(cmd, vk::SubpassContents::INLINE);
                    device.cmd_bind_pipeline(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.resolve_pipeline,
                    );
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.resolve_pipeline_layout,
                        0,
                        &[resolve_set],
                        &[],
                    );
                    device.cmd_draw(cmd, 3, 1, 0, 0);
                }

                device.cmd_end_render_pass(cmd);
            });
    }

    /// Draws `menu` and then `pointers` over a transparent background in each eye.
    pub fn render(
        &self,
        views: [DesktopOverlayView; 2],
        menu: &[MenuQuad],
        pointers: &[PointerRay],
    ) {
        let device = self.context.ash_device();
        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: self.view_resolution.x as f32,
            height: self.view_resolution.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: self.view_resolution.x,
                height: self.view_resolution.y,
            },
        }];
        let clear_transparent = vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 0.0],
            },
        };
        let clear_values = [clear_transparent, clear_transparent];
        let label_desc_set = self.surfaces[OverlaySurface::Menu as usize]
            .label_atlas
            .borrow()
            .desc_set;

        self.context
            .cmd_ring
            .borrow_mut()
            .record_and_submit(|cmd, _| unsafe {
                for (view_idx, view) in views.iter().enumerate() {
                    device.cmd_begin_render_pass(
                        cmd,
                        &vk::RenderPassBeginInfo::default()
                            .render_pass(self.render_pass_resolved)
                            .framebuffer(
                                self.eye_framebuffers[view_idx][view.swapchain_index as usize],
                            )
                            .render_area(scissor[0])
                            .clear_values(&clear_values),
                        vk::SubpassContents::INLINE,
                    );
                    device.cmd_set_viewport(cmd, 0, &viewport);
                    device.cmd_set_scissor(cmd, 0, &scissor);

                    if !menu.is_empty() {
                        let view_proj = view_projection(&view.view_params).to_cols_array();
                        let mut bound = BoundOverlayPipeline::None;
                        for quad in menu {
                            if quad.is_label() {
                                if bound != BoundOverlayPipeline::Label {
                                    device.cmd_bind_pipeline(
                                        cmd,
                                        vk::PipelineBindPoint::GRAPHICS,
                                        self.label_pipeline_resolved,
                                    );
                                    device.cmd_bind_descriptor_sets(
                                        cmd,
                                        vk::PipelineBindPoint::GRAPHICS,
                                        self.label_pipeline_layout,
                                        0,
                                        &[label_desc_set],
                                        &[],
                                    );
                                    bound = BoundOverlayPipeline::Label;
                                }
                                draw_menu_vk(
                                    device,
                                    cmd,
                                    self.label_pipeline_layout,
                                    &view_proj,
                                    quad,
                                );
                            } else {
                                if bound != BoundOverlayPipeline::Menu {
                                    device.cmd_bind_pipeline(
                                        cmd,
                                        vk::PipelineBindPoint::GRAPHICS,
                                        self.menu_pipeline_resolved,
                                    );
                                    bound = BoundOverlayPipeline::Menu;
                                }
                                draw_menu_vk(
                                    device,
                                    cmd,
                                    self.menu_pipeline_layout,
                                    &view_proj,
                                    quad,
                                );
                            }
                        }
                    }

                    if !pointers.is_empty() {
                        device.cmd_bind_pipeline(
                            cmd,
                            vk::PipelineBindPoint::GRAPHICS,
                            self.pointer_pipeline,
                        );
                        for ray in pointers {
                            draw_pointer_vk(
                                device,
                                cmd,
                                self.pointer_pipeline_layout,
                                &view.view_params,
                                ray,
                            );
                        }
                    }

                    device.cmd_next_subpass(cmd, vk::SubpassContents::INLINE);
                    device.cmd_bind_pipeline(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.resolve_pipeline,
                    );
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.resolve_pipeline_layout,
                        0,
                        &[self.eye_transient.desc_set],
                        &[],
                    );
                    device.cmd_draw(cmd, 3, 1, 0, 0);

                    device.cmd_end_render_pass(cmd);
                }
            });
    }
}

impl Drop for DesktopOverlayRenderer {
    fn drop(&mut self) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            for surface in &self.surfaces {
                let targets = surface.targets.replace(SurfaceTargets::Unbound);
                targets.destroy(device);
                surface.label_atlas.borrow().destroy(device);
            }
            for fbs in &self.eye_framebuffers {
                for &fb in fbs {
                    device.destroy_framebuffer(fb, None);
                }
            }
            for views in &self.eye_views {
                for &view in views {
                    device.destroy_image_view(view, None);
                }
            }
            self.eye_transient.destroy(device);
            device.destroy_pipeline(self.menu_pipeline_resolved, None);
            device.destroy_pipeline(self.menu_pipeline_premul, None);
            device.destroy_pipeline_layout(self.menu_pipeline_layout, None);
            device.destroy_pipeline(self.label_pipeline_resolved, None);
            device.destroy_pipeline(self.label_pipeline_premul, None);
            device.destroy_pipeline_layout(self.label_pipeline_layout, None);
            device.destroy_pipeline(self.pointer_pipeline, None);
            device.destroy_pipeline_layout(self.pointer_pipeline_layout, None);
            device.destroy_pipeline(self.resolve_pipeline, None);
            device.destroy_pipeline_layout(self.resolve_pipeline_layout, None);
            device.destroy_sampler(self.label_sampler, None);
            device.destroy_descriptor_set_layout(self.label_set_layout, None);
            device.destroy_descriptor_set_layout(self.resolve_set_layout, None);
            device.destroy_shader_module(self.menu_vert, None);
            device.destroy_shader_module(self.menu_frag, None);
            device.destroy_shader_module(self.label_vert, None);
            device.destroy_shader_module(self.label_frag, None);
            device.destroy_shader_module(self.pointer_vert, None);
            device.destroy_shader_module(self.pointer_frag, None);
            device.destroy_shader_module(self.resolve_vert, None);
            device.destroy_shader_module(self.resolve_frag, None);
            device.destroy_render_pass(self.render_pass_resolved, None);
            device.destroy_render_pass(self.render_pass_premultiplied, None);
        }
    }
}

/// The shape of a surface's text atlas: one row per line.
#[derive(Clone, Copy, Debug)]
struct LabelStyle {
    width: u32,
    row_height: u32,
    font_px: f32,
    inset: f32,
    /// Centered in the row, rather than starting at the inset.
    centered: bool,
}

const MENU_LABELS: LabelStyle = LabelStyle {
    width: 640,
    row_height: 80,
    font_px: 28.0,
    inset: 24.0,
    centered: false,
};
const KEY_LABELS: LabelStyle = LabelStyle {
    width: 256,
    row_height: 64,
    font_px: 34.0,
    inset: 8.0,
    centered: true,
};
const WATCH_LABELS: LabelStyle = LabelStyle {
    width: 448,
    row_height: 76,
    font_px: 38.0,
    inset: 14.0,
    centered: true,
};
const TOAST_LABELS: LabelStyle = LabelStyle {
    width: 800,
    row_height: 64,
    font_px: 34.0,
    inset: 22.0,
    centered: false,
};
/// Width over height of one line of the keyboard's legends. A legend quad with this aspect shows
/// its text undistorted, centered on the quad.
pub const KEY_LABEL_ASPECT: f32 = KEY_LABELS.width as f32 / KEY_LABELS.row_height as f32;

fn label_atlas(lines: &[String], style: LabelStyle) -> (Vec<u8>, u32, u32) {
    use glyph_brush_layout::ab_glyph::{Font, FontRef, Glyph, ScaleFont, point};

    let width = style.width;
    let height = style.row_height * lines.len().max(1) as u32;
    let font = FontRef::try_from_slice(include_bytes!("../resources/Ubuntu-Medium.ttf")).unwrap();
    let mut buffer = vec![0u8; (width * height * 4) as usize];
    let scaled = font.as_scaled(style.font_px);
    let available_width = width as f32 - style.inset * 2.0;
    let ellipsis = scaled.glyph_id('…');
    let text_width = |text: &str| {
        let mut advance = 0.0;
        let mut previous = None;
        for ch in text.chars() {
            let id = scaled.glyph_id(ch);
            advance += previous.map_or(0.0, |prev| scaled.kern(prev, id));
            advance += scaled.h_advance(id);
            previous = Some(id);
        }
        advance
    };
    for (index, line) in lines.iter().enumerate() {
        // Menu labels are single-line, including titles supplied by desktop applications.
        let mut text: String = line
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let mut advance = 0.0;
        let mut previous = None;
        let mut ellipsis_end = 0;
        for (offset, ch) in text.char_indices() {
            let id = scaled.glyph_id(ch);
            advance += previous.map_or(0.0, |prev| scaled.kern(prev, id));
            advance += scaled.h_advance(id);
            if advance + scaled.kern(id, ellipsis) + scaled.h_advance(ellipsis) <= available_width {
                ellipsis_end = offset + ch.len_utf8();
            }
            previous = Some(id);
        }
        if advance > available_width {
            text.truncate(ellipsis_end);
            text.push('…');
        }

        let row_top = index as u32 * style.row_height;
        let row_bottom = row_top + style.row_height;
        let baseline =
            row_top as f32 + (style.row_height as f32 - scaled.height()) * 0.5 + scaled.ascent();
        let mut x = if style.centered {
            (width as f32 - text_width(&text)) * 0.5
        } else {
            style.inset
        };
        let mut previous = None;
        for ch in text.chars() {
            let id = scaled.glyph_id(ch);
            x += previous.map_or(0.0, |prev| scaled.kern(prev, id));
            let glyph = Glyph {
                id,
                scale: style.font_px.into(),
                position: point(x, baseline),
            };
            x += scaled.h_advance(id);
            previous = Some(id);
            let Some(outlined) = scaled.outline_glyph(glyph) else {
                continue;
            };
            let bounds = outlined.px_bounds();
            outlined.draw(|x, y, alpha| {
                let x = x as i32 + bounds.min.x as i32;
                let y = y as i32 + bounds.min.y as i32;
                if x < style.inset as i32
                    || x >= width as i32 - style.inset as i32
                    || y < row_top as i32
                    || y >= row_bottom as i32
                {
                    return;
                }
                let coord = ((y as u32 * width + x as u32) * 4) as usize;
                let value = (alpha * 255.0) as u8;
                buffer[coord] = 255;
                buffer[coord + 1] = 255;
                buffer[coord + 2] = 255;
                buffer[coord + 3] = buffer[coord + 3].max(value);
            });
        }
    }
    (buffer, width, height)
}

fn view_projection(eye: &ViewParams) -> Mat4 {
    let view = Mat4::from_rotation_translation(eye.pose.orientation, eye.pose.position).inverse();
    super::projection_from_fov(eye.fov) * view
}

unsafe fn draw_menu_vk(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    layout: vk::PipelineLayout,
    view_proj: &[f32; 16],
    quad: &MenuQuad,
) {
    let mut bytes = [0u8; 128];
    let alpha = quad.color[3];
    let (label_span, corner_radius) = match quad.kind {
        MenuQuadKind::Fill { corner_radius } => ([0.0, 1.0], corner_radius),
        MenuQuadKind::Label { span } => (span, 0.0),
    };
    let values = view_proj.iter().copied().chain([
        quad.center.x,
        quad.center.y,
        quad.center.z,
        label_span[0],
        quad.right.x,
        quad.right.y,
        quad.right.z,
        label_span[1],
        quad.up.x,
        quad.up.y,
        quad.up.z,
        corner_radius,
        quad.color[0] * alpha,
        quad.color[1] * alpha,
        quad.color[2] * alpha,
        alpha,
    ]);
    for (dest, value) in bytes.chunks_exact_mut(4).zip(values) {
        dest.copy_from_slice(&value.to_le_bytes());
    }
    unsafe {
        device.cmd_push_constants(
            cmd,
            layout,
            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            0,
            &bytes,
        );
        device.cmd_draw(cmd, 6, 1, 0, 0);
    }
}

const POINTER_RIBBON: u32 = 6;
const POINTER_RING: u32 = 6;

/// `ray`'s shader inputs from `eye`: view-projection, then start with the core half-width, end,
/// eye position, and the premultiplied color.
fn pointer_params(eye: &ViewParams, ray: &PointerRay) -> (Mat4, [[f32; 4]; 4]) {
    // Core half-width. The shader adds a soft fringe and a dark edge past this.
    let half_width = if ray.pressed { 0.0045 } else { 0.0032 };
    let eye_pos = eye.pose.position;
    let color = if ray.pressed && ray.right {
        [1.0, 0.45, 0.1, 1.0]
    } else if ray.pressed {
        [0.3, 0.85, 1.0, 1.0]
    } else {
        [1.0, 1.0, 1.0, 0.92]
    };
    (
        view_projection(eye),
        [
            [ray.origin.x, ray.origin.y, ray.origin.z, half_width],
            [ray.end.x, ray.end.y, ray.end.z, 0.0],
            [eye_pos.x, eye_pos.y, eye_pos.z, 1.0],
            [
                color[0] * color[3],
                color[1] * color[3],
                color[2] * color[3],
                color[3],
            ],
        ],
    )
}

unsafe fn draw_pointer_vk(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    layout: vk::PipelineLayout,
    eye: &ViewParams,
    ray: &PointerRay,
) {
    let (view_proj, vectors) = pointer_params(eye, ray);
    let mut bytes = [0u8; 128];
    let values = view_proj
        .to_cols_array()
        .into_iter()
        .chain(vectors.into_iter().flatten());
    for (dest, value) in bytes.chunks_exact_mut(4).zip(values) {
        dest.copy_from_slice(&value.to_le_bytes());
    }
    unsafe {
        device.cmd_push_constants(
            cmd,
            layout,
            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            0,
            &bytes,
        );
        if ray.hit {
            device.cmd_draw(cmd, POINTER_RING, 1, POINTER_RIBBON, 0);
        }
        device.cmd_draw(cmd, POINTER_RIBBON, 1, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_shaders_build() {
        const SPIRV_MAGIC: u32 = 0x0723_0203;
        for spv in [
            OVERLAY_MENU_VERT_SPV,
            OVERLAY_MENU_FRAG_SPV,
            OVERLAY_LABEL_VERT_SPV,
            OVERLAY_LABEL_FRAG_SPV,
            OVERLAY_POINTER_VERT_SPV,
            OVERLAY_POINTER_FRAG_SPV,
            OVERLAY_RESOLVE_VERT_SPV,
            OVERLAY_RESOLVE_FRAG_SPV,
        ] {
            assert!(spv.len() >= 20 && spv.len() % 4 == 0);
            let magic = u32::from_le_bytes(spv[0..4].try_into().unwrap());
            assert_eq!(magic, SPIRV_MAGIC);
        }
        for style in [MENU_LABELS, KEY_LABELS] {
            let (pixels, w, h) = label_atlas(&["Duplicate Panel".to_owned()], style);
            assert_eq!(pixels.len(), (w * h * 4) as usize);
            assert!(pixels.iter().any(|&b| b != 0));
        }
    }

    #[test]
    fn a_panel_camera_frames_the_rectangle() {
        let panel = Pose {
            orientation: balvr_common::glam::Quat::IDENTITY,
            position: Vec3::new(0.0, 1.6, -1.35),
        };
        let view = view_params_for_panel(panel, 1.28, 0.72);
        let forward = view.pose.position - panel.position;
        assert!((forward.length() - MENU_CAMERA_M).abs() < 1e-3);
        let half_w = (1.28 * 0.5 / MENU_CAMERA_M).atan();
        let half_h = (0.72 * 0.5 / MENU_CAMERA_M).atan();
        assert!((view.fov.right - half_w).abs() < 1e-6);
        assert!((view.fov.up - half_h).abs() < 1e-6);
        assert!((view.fov.left + half_w).abs() < 1e-6);
        assert!((view.fov.down + half_h).abs() < 1e-6);
    }

    #[test]
    fn a_closer_point_projects_in_front() {
        let eye = ViewParams {
            pose: Pose {
                orientation: balvr_common::glam::Quat::IDENTITY,
                position: Vec3::ZERO,
            },
            fov: Fov {
                left: -0.5,
                right: 0.5,
                up: 0.4,
                down: -0.4,
            },
        };
        let projection = eye_view_projection(&eye);
        let near = projection.project_point3(Vec3::new(0.0, 0.0, -0.8));
        let far = projection.project_point3(Vec3::new(0.0, 0.0, -2.4));
        assert!(near.z < far.z, "near {near:?} far {far:?}");
        assert!(near.z > 0.0 && far.z < 1.0);
    }

    #[test]
    fn the_sharpening_circle_sits_on_the_gaze_and_covers_its_angle() {
        let eye = ViewParams {
            pose: Pose {
                orientation: balvr_common::glam::Quat::IDENTITY,
                position: Vec3::ZERO,
            },
            fov: Fov {
                left: -0.9,
                right: 0.9,
                up: 0.9,
                down: -0.9,
            },
        };
        let viewport = UVec2::new(2000, 2000);
        let ahead = sharpen_fovea(&eye, Vec3::new(0.0, 0.0, -1.35), viewport);
        assert!((ahead[0] - 1000.0).abs() < 0.5 && (ahead[1] - 1000.0).abs() < 0.5);

        // A point at the outer angle to the right lands on the circle's edge.
        let edge_x = SHARPEN_OUTER_DEG.to_radians().tan() * 1.35;
        let edge = sharpen_fovea(&eye, Vec3::new(edge_x, 0.0, -1.35), viewport);
        assert!(
            (edge[0] - ahead[0] - ahead[3]).abs() < 1.0,
            "{ahead:?} {edge:?}"
        );
        assert!(ahead[2] < ahead[3]);

        // Up in the room is toward row 0 (top) in Vulkan window pixels (`gl_FragCoord.y`).
        let above = sharpen_fovea(&eye, Vec3::new(0.0, 0.3, -1.35), viewport);
        assert!(above[1] < ahead[1]);

        assert_eq!(
            sharpen_fovea(&eye, Vec3::new(0.0, 0.0, 1.0), viewport),
            [0.0; 4]
        );
    }

    #[test]
    fn a_panel_in_front_gets_a_tighter_layer_than_the_eye() {
        let eye = ViewParams {
            pose: Pose {
                orientation: balvr_common::glam::Quat::IDENTITY,
                position: Vec3::ZERO,
            },
            fov: Fov {
                left: -1.0,
                right: 1.0,
                up: 1.0,
                down: -1.0,
            },
        };
        let panel = PanelSurface {
            texture: [1; 2],
            texture_size: [UVec2::new(1920, 1080); 2],
            uv: [[0.0, 0.0, 1.0, 1.0]; 2],
            frame_blend: None,
            center: Vec3::new(0.0, 0.0, -1.5),
            right: Vec3::X * 0.4,
            up: Vec3::Y * 0.25,
            mipmapped: false,
            color: PanelColor::default(),
            compositing: PanelCompositing::Opaque,
            curve: 0.0,
            shade: 1.0,
        };
        let frame = panel_layer_frame(&eye, &[panel], UVec2::new(2560, 2560)).unwrap();
        assert!(frame.view.fov.right < 0.5, "{}", frame.view.fov.right);
        assert!(frame.view.fov.right > 0.2, "{}", frame.view.fov.right);
        let span_x = frame.view.fov.right.tan() - frame.view.fov.left.tan();
        let span_y = frame.view.fov.up.tan() - frame.view.fov.down.tan();
        let aspect = span_x / span_y;
        let pixels = frame.size.x as f32 / frame.size.y as f32;
        assert!((aspect - pixels).abs() < 0.05, "{aspect} vs {pixels}");
        assert_eq!(frame.size, UVec2::new(2560, 2560));
    }

    #[test]
    fn an_oblique_panel_keeps_the_visible_span() {
        let eye = ViewParams {
            pose: Pose {
                orientation: balvr_common::glam::Quat::IDENTITY,
                position: Vec3::ZERO,
            },
            fov: Fov {
                left: -1.0,
                right: 1.0,
                up: 0.8,
                down: -0.8,
            },
        };
        // The far corner is behind the eye. Skipping it used to shrink the frustum and clip the edge.
        let panel = PanelSurface {
            texture: [1; 2],
            texture_size: [UVec2::new(1920, 1080); 2],
            uv: [[0.0, 0.0, 1.0, 1.0]; 2],
            frame_blend: None,
            center: Vec3::new(0.2, 0.0, -0.3),
            right: Vec3::new(0.5, 0.0, 0.5),
            up: Vec3::Y * 0.2,
            mipmapped: false,
            color: PanelColor::default(),
            compositing: PanelCompositing::Opaque,
            curve: 0.0,
            shade: 1.0,
        };
        let frame = panel_layer_frame(&eye, &[panel], UVec2::new(2560, 2560)).unwrap();
        assert!(
            frame.view.fov.right > 0.7,
            "visible edge was clipped: {}",
            frame.view.fov.right
        );
    }

    #[test]
    fn a_capped_crt_target_keeps_full_pitch_until_scaled_and_skips_the_scanline_beat_band() {
        let crt = CrtEffect {
            lines: 390.0,
            scanlines: 0.6,
            mask: 0.3,
            curvature: 0.3,
            glow: 0.2,
            vignette: 0.3,
        };
        let aspect = 16.0 / 9.0;
        assert_eq!(CrtTarget::size_for(&crt, aspect), UVec2::new(2080, 1170));
        assert_eq!(
            CrtTarget::size_for_capped(&crt, aspect, 2560),
            UVec2::new(2080, 1170)
        );
        // Capping at 1280 would put height at 720 (~1.85 px/line, inside 1.5..2.5); it steps
        // straight down to <= 1.5 * 390 = 585 so scanlines fade cleanly without beating.
        let mid = CrtTarget::size_for_capped(&crt, aspect, 1280);
        assert_eq!(mid, UVec2::new(1040, 584));
        assert!(mid.y as f32 <= crt.lines * 1.5);
        assert_eq!(
            CrtTarget::size_for_capped(&crt, aspect, 960),
            UVec2::new(960, 540)
        );
    }

    #[test]
    fn foveated_blit_ubo_matches_reference_squeezed_uv() {
        let params = BalvrFoveatedEncodingParams {
            encoded_view_resolution: [1472, 960],
            view_ratio: [0.996, 0.992],
            center_size: [0.357, 0.5],
            center_shifts: [[0.0, 0.0]; 2],
            edge_ratio: [3.0, 3.0],
        };
        let scale = Vec2::new(0.98, 0.99);
        for views in [UVec2::new(1, 1), UVec2::new(2, 1)] {
            for sx in [-1.0_f32, -0.75, -0.25, 0.0, 0.4, 0.9, 1.0] {
                for sy in [-1.0_f32, -0.6, 0.0, 0.5, 1.0] {
                    let center = Vec2::new(sx, sy);
                    let uniforms = foveated_encoding_data(&params, [center, center]);
                    let ffe = precompute_ffe_eyes(&uniforms)[0];
                    let view_ratio = Vec2::new(uniforms[0].x, uniforms[0].y);
                    let edge_ratio = Vec2::new(uniforms[0].z, uniforms[0].w);
                    let c1 = Vec2::new(uniforms[1].x, uniforms[1].y);
                    let c2 = Vec2::new(uniforms[1].z, uniforms[1].w);
                    let lo_bound = Vec2::new(uniforms[2].x, uniforms[2].y);
                    let hi_bound = Vec2::new(uniforms[2].z, uniforms[2].w);
                    let a_left = Vec2::new(uniforms[3].x, uniforms[3].y);
                    let b_left = Vec2::new(uniforms[3].z, uniforms[3].w);
                    let a_right = Vec2::new(uniforms[4].x, uniforms[4].y);
                    let b_right = Vec2::new(uniforms[4].z, uniforms[4].w);
                    let c_right = Vec2::new(uniforms[5].x, uniforms[5].y);

                    let view_res = UVec2::from_array(params.encoded_view_resolution).as_vec2();
                    let inset = Vec2::select(views.cmpgt(UVec2::ONE), 0.5 / view_res, Vec2::ZERO);
                    let views_f = views.as_vec2();
                    let clamp_lo = inset;
                    let clamp_hi = view_ratio - inset;
                    let grid_inv_scale = scale / views_f;

                    for ix in 0..=20 {
                        for iy in 0..=20 {
                            let puv = Vec2::new(ix as f32 / 20.0, iy as f32 / 20.0);
                            let grid = puv * views_f;
                            let tile = grid.floor().min(views_f - Vec2::ONE);
                            let local = (grid - tile).clamp(Vec2::ZERO, Vec2::ONE);

                            // Reference (pre-Tier-2B)
                            let mut ref_sq = Vec2::ZERO;
                            for axis in 0..2 {
                                let u = local[axis];
                                ref_sq[axis] = if u < lo_bound[axis] {
                                    (-b_left[axis]
                                        + (b_left[axis] * b_left[axis] + 4.0 * a_left[axis] * u)
                                            .sqrt())
                                        / (2.0 * a_left[axis])
                                } else if u > hi_bound[axis] {
                                    (-b_right[axis]
                                        + (b_right[axis] * b_right[axis]
                                            - 4.0 * (c_right[axis] - a_right[axis] * u))
                                            .sqrt())
                                        / (2.0 * a_right[axis])
                                } else {
                                    (u - c1[axis]) * edge_ratio[axis] / c2[axis]
                                };
                            }
                            let ref_uv = (tile
                                + (ref_sq * view_ratio).clamp(inset, view_ratio - inset))
                                / views_f
                                * scale;

                            // New (FoveatedBlitUbo / staging_fragment.glsl)
                            let eval = |u: f32,
                                        lo_b: f32,
                                        hi_b: f32,
                                        cs: f32,
                                        cb: f32,
                                        la_m: f32,
                                        la_a: f32,
                                        lo_m: f32,
                                        lo_a: f32,
                                        ra_m: f32,
                                        ra_a: f32,
                                        ro_m: f32,
                                        ro_a: f32| {
                                if u < lo_b {
                                    (la_m * u + la_a).sqrt() * lo_m + lo_a
                                } else if u > hi_b {
                                    (ra_m * u + ra_a).sqrt() * ro_m + ro_a
                                } else {
                                    u * cs + cb
                                }
                            };
                            let sx_out = eval(
                                local.x,
                                ffe.bounds[0],
                                ffe.bounds[2],
                                ffe.center[0],
                                ffe.center[2],
                                ffe.left_arg[0],
                                ffe.left_arg[2],
                                ffe.left_out[0],
                                ffe.left_out[2],
                                ffe.right_arg[0],
                                ffe.right_arg[2],
                                ffe.right_out[0],
                                ffe.right_out[2],
                            );
                            let sy_out = eval(
                                local.y,
                                ffe.bounds[1],
                                ffe.bounds[3],
                                ffe.center[1],
                                ffe.center[3],
                                ffe.left_arg[1],
                                ffe.left_arg[3],
                                ffe.left_out[1],
                                ffe.left_out[3],
                                ffe.right_arg[1],
                                ffe.right_arg[3],
                                ffe.right_out[1],
                                ffe.right_out[3],
                            );
                            let new_uv = (tile
                                + Vec2::new(sx_out, sy_out).clamp(clamp_lo, clamp_hi))
                                * grid_inv_scale;

                            assert!(
                                ref_uv.is_finite() && new_uv.is_finite(),
                                "NaN/inf at views={views:?} center={center:?} uv={puv:?}: ref={ref_uv:?} new={new_uv:?}"
                            );
                            assert!(
                                (ref_uv - new_uv).abs().max_element() < 1e-5,
                                "mismatch at views={views:?} center={center:?} uv={puv:?}: ref={ref_uv:?} new={new_uv:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}
