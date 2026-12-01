use super::GraphicsContext;
use crate::{
    DecodedFrame,
    ahb::AhbLayoutKey,
    vk_util::{
        FRAME_RING, as_bytes, cmd_image_barrier, create_image_view_2d, create_shader_module,
        main_entry_name,
    },
};
use ash::vk;
use balvr_common::{
    glam::{IVec2, UVec2, Vec2},
    info, warn,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    rc::Rc,
    time::{Duration, Instant},
};

const INSET_COLOR_CHECK_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) const FLAG_FIX_LIMITED_RANGE: u32 = 1 << 0;
pub(crate) const FLAG_SRGB_TO_LINEAR: u32 = 1 << 1;
pub(crate) const FLAG_ENCODING_GAMMA: u32 = 1 << 2;
pub(crate) const FLAG_YCBCR_IDENTITY: u32 = 1 << 3;
pub(crate) const FLAG_TEN_BIT_YUV: u32 = 1 << 4;
pub(crate) const FLAG_POLY_TRANSFER: u32 = 1 << 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub(crate) struct StagingFragSpec {
    pub fix_limited_range: u32,
    pub srgb_to_linear: u32,
    pub encoding_gamma: u32,
    pub ycbcr_identity: u32,
    pub ten_bit_yuv: u32,
    pub poly_transfer: u32,
    pub poly_dark_quad: u32,
}

impl StagingFragSpec {
    pub(crate) fn spec_vals(&self) -> [u32; 7] {
        [
            self.fix_limited_range,
            self.srgb_to_linear,
            self.encoding_gamma,
            self.ycbcr_identity,
            self.ten_bit_yuv,
            self.poly_transfer,
            self.poly_dark_quad,
        ]
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct BlitPushConstants {
    pub view_idx: i32,
    pub per_eye: i32,
    pub picture_scale: [f32; 2],
    pub edge_fade: f32,
    pub encoding_gamma: f32,
    pub flags: u32,
    pub _pad: u32,
    pub transfer_poly_0: [f32; 4],
    pub transfer_poly_1: [f32; 4],
}

pub(crate) const STAGING_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/staging_vertex.vert.spv"));
pub(crate) const STAGING_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/staging_fragment.frag.spv"));
pub(crate) const STAGING_INSET_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/staging_inset_fragment.frag.spv"));

/// Part of `buffer` covered by a decoded picture of size `picture`, which starts at the buffer's
/// top-left corner: encoders pad the coded size on the right and bottom. 1 on each axis when the
/// buffer is the picture's size or its size is unknown. A new padded size is logged once, through
/// `logged`.
///
/// # Safety
/// `buffer` must be a decoded AHardwareBuffer.
pub(crate) fn picture_scale_from_size(
    buffer_size: UVec2,
    picture: UVec2,
    logged: &Cell<Option<UVec2>>,
) -> Vec2 {
    if buffer_size == picture || buffer_size.x < picture.x || buffer_size.y < picture.y {
        return Vec2::ONE;
    }
    if logged.get() != Some(buffer_size) {
        logged.set(Some(buffer_size));
        info!(
            "Decoded buffer is {}x{} for a {}x{} picture; sampling only the picture",
            buffer_size.x, buffer_size.y, picture.x, picture.y
        );
    }
    picture.as_vec2() / buffer_size.as_vec2()
}

pub(crate) unsafe fn picture_scale(
    buffer: *mut c_void,
    picture: UVec2,
    logged: &Cell<Option<UVec2>>,
) -> Vec2 {
    let Some(buffer_size) = (unsafe { crate::hardware_buffer_size(buffer) }) else {
        return Vec2::ONE;
    };
    picture_scale_from_size(buffer_size, picture, logged)
}

/// Foveal 4:4:4 inset: one `2 * size` x `size` picture holding each eye's `size` x `size`
/// square side by side, left eye first. `origins` are the top-left corners of those squares in
/// each eye's decoded picture (origin top-left, in decoded pixels).
#[derive(Clone)]
pub struct FovealInset {
    pub frame: super::DecodedFrame,
    pub origins: [UVec2; 2],
    pub size: u32,
    /// Fraction of the radius over which the inset fades into the H.264 picture; 0 draws the
    /// whole square.
    pub edge_fade: f32,
}

/// Whether the inset pixel at `index` (row-major in a `size` x `size` square) is drawn at full
/// strength, by the same radial weight as `staging_inset_fragment.glsl`.
fn inset_full_strength(index: usize, size: usize, edge_fade: f32) -> bool {
    if edge_fade <= 0.0 {
        return true;
    }
    let local = Vec2::new(
        ((index % size) as f32 + 0.5) / size as f32,
        ((index / size) as f32 + 0.5) / size as f32,
    );
    (local - 0.5).length() * 2.0 <= 1.0 - edge_fade
}

struct CachedPipeline {
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

pub struct StagingRenderer {
    context: Rc<GraphicsContext>,
    staging_images: [vk::Image; 2],
    staging_views: [vk::ImageView; 2],
    framebuffers: [vk::Framebuffer; 2],
    render_pass: vk::RenderPass,
    vert_module: vk::ShaderModule,
    frag_module: vk::ShaderModule,
    inset_frag_module: vk::ShaderModule,
    /// Full-frame pipelines keyed by `(AhbLayoutKey, StagingFragSpec)`.
    pipelines: RefCell<HashMap<(AhbLayoutKey, StagingFragSpec), CachedPipeline>>,
    /// Foveal inset pipelines keyed by `AhbLayoutKey`.
    inset_pipelines: RefCell<HashMap<AhbLayoutKey, CachedPipeline>>,
    viewport_size: UVec2,
    fix_limited_range: bool,
    ten_bit: bool,
    /// Diagnostic readback that compares H.264/HEVC pixels against PyroWave 4:4:4 inset pixels.
    inset_color_check: bool,
    last_inset_color_check: Cell<Option<Instant>>,
    /// Buffer size last reported as larger than the picture, so it is logged once.
    logged_padded_buffer: Cell<Option<UVec2>>,
    /// Per-ring-slot foveal inset leases kept alive until the slot's fence signals (avoids
    /// synchronous `wait_all()` GPU stalls when sampling PyroWave native images).
    slot_insets: RefCell<[Option<FovealInset>; FRAME_RING]>,
    /// Per-ring-slot decoded main-frame (`AImage`/`AHardwareBuffer`) leases kept alive until the
    /// slot's fence signals so MediaCodec cannot recycle a buffer while the GPU is sampling it.
    slot_frames: RefCell<[[Option<DecodedFrame>; 2]; FRAME_RING]>,
}

impl StagingRenderer {
    pub fn new(
        context: Rc<GraphicsContext>,
        staging_images: [vk::Image; 2],
        staging_format: vk::Format,
        view_resolution: UVec2,
        fix_limited_range: bool,
        ten_bit: bool,
        inset_color_check: bool,
    ) -> Self {
        let device = context.ash_device();

        let attachments = [vk::AttachmentDescription::default()
            .format(staging_format)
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
        let render_pass = unsafe {
            device
                .create_render_pass(
                    &vk::RenderPassCreateInfo::default()
                        .attachments(&attachments)
                        .subpasses(&subpasses)
                        .dependencies(&dependencies),
                    None,
                )
                .expect("vkCreateRenderPass (staging) failed")
        };

        let mut staging_views = Vec::with_capacity(2);
        let mut framebuffers = Vec::with_capacity(2);
        for &image in &staging_images {
            let view = create_image_view_2d(
                device,
                image,
                staging_format,
                vk::ImageAspectFlags::COLOR,
                0,
                1,
            );
            let view_slice = [view];
            let fb = unsafe {
                device
                    .create_framebuffer(
                        &vk::FramebufferCreateInfo::default()
                            .render_pass(render_pass)
                            .attachments(&view_slice)
                            .width(view_resolution.x)
                            .height(view_resolution.y)
                            .layers(1),
                        None,
                    )
                    .expect("vkCreateFramebuffer (staging) failed")
            };
            staging_views.push(view);
            framebuffers.push(fb);
        }

        let vert_module = create_shader_module(device, STAGING_VERT_SPV);
        let frag_module = create_shader_module(device, STAGING_FRAG_SPV);
        let inset_frag_module = create_shader_module(device, STAGING_INSET_FRAG_SPV);

        Self {
            context,
            staging_images,
            staging_views: staging_views.try_into().unwrap(),
            framebuffers: framebuffers.try_into().unwrap(),
            render_pass,
            vert_module,
            frag_module,
            inset_frag_module,
            pipelines: RefCell::new(HashMap::new()),
            inset_pipelines: RefCell::new(HashMap::new()),
            viewport_size: view_resolution,
            fix_limited_range,
            ten_bit,
            inset_color_check,
            last_inset_color_check: Cell::new(None),
            logged_padded_buffer: Cell::new(None),
            slot_insets: RefCell::new([const { None }; FRAME_RING]),
            slot_frames: RefCell::new([const { [None, None] }; FRAME_RING]),
        }
    }

    /// Releases all retained frame/inset leases after ensuring the GPU has finished reading them.
    pub fn clear_slots(&self) {
        self.context.wait_idle();
        for slot in self.slot_insets.borrow_mut().iter_mut() {
            *slot = None;
        }
        for slot in self.slot_frames.borrow_mut().iter_mut() {
            *slot = [None, None];
        }
    }

    fn get_or_create_pipeline(
        &self,
        key: AhbLayoutKey,
        set_layout: vk::DescriptorSetLayout,
        spec: Option<StagingFragSpec>,
    ) -> (vk::PipelineLayout, vk::Pipeline) {
        let inset = spec.is_none();
        if let Some(frag_spec) = spec {
            if let Some(existing) = self.pipelines.borrow().get(&(key, frag_spec)) {
                return (existing.layout, existing.pipeline);
            }
        } else if let Some(existing) = self.inset_pipelines.borrow().get(&key) {
            return (existing.layout, existing.pipeline);
        }

        let device = self.context.ash_device();
        let set_layouts = [set_layout];
        let push_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: std::mem::size_of::<BlitPushConstants>() as u32,
        }];
        let layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&set_layouts)
                        .push_constant_ranges(&push_ranges),
                    None,
                )
                .expect("vkCreatePipelineLayout (staging) failed")
        };

        let spec_vals = spec.unwrap_or_default().spec_vals();
        let spec_entries: [vk::SpecializationMapEntry; 7] =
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
        let mut frag_stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(if inset {
                self.inset_frag_module
            } else {
                self.frag_module
            })
            .name(entry);
        if spec.is_some() {
            frag_stage = frag_stage.specialization_info(&spec_info);
        }
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(self.vert_module)
                .name(entry),
            frag_stage,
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
        let blend_attachment = if inset {
            vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ZERO)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE)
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
            .render_pass(self.render_pass)
            .subpass(0)];

        let pipeline = unsafe {
            device
                .create_graphics_pipelines(self.context.vk_core().pipeline_cache, &pipe_info, None)
                .expect("vkCreateGraphicsPipelines (staging) failed")[0]
        };
        if let Some(frag_spec) = spec {
            self.pipelines
                .borrow_mut()
                .insert((key, frag_spec), CachedPipeline { layout, pipeline });
        } else {
            self.inset_pipelines
                .borrow_mut()
                .insert(key, CachedPipeline { layout, pipeline });
        }
        (layout, pipeline)
    }

    /// Stages the decoded picture(s) and optional PyroWave foveal inset into both staging images
    /// in a single Vulkan submission (blending the inset in tile memory before leaving the pass!).
    pub fn render(
        &self,
        frames: [Option<DecodedFrame>; 2],
        per_eye: bool,
        foveal_inset: Option<FovealInset>,
    ) {
        let hardware_buffers = [
            frames[0]
                .as_ref()
                .map_or(std::ptr::null_mut(), DecodedFrame::as_ptr),
            frames[1]
                .as_ref()
                .map_or(std::ptr::null_mut(), DecodedFrame::as_ptr),
        ];
        let device = self.context.ash_device();

        // Import main picture buffer(s).
        let mut eye_imports: [Option<(
            vk::Image,
            vk::DescriptorSet,
            AhbLayoutKey,
            vk::DescriptorSetLayout,
            bool,
            bool,
            bool,
            Vec2,
        )>; 2] = [None, None];

        {
            let mut cache = self.context.ahb_cache.borrow_mut();
            if per_eye {
                for eye in 0..2 {
                    let buffer = hardware_buffers[eye];
                    if buffer.is_null() {
                        continue;
                    }
                    let scale = unsafe {
                        picture_scale(buffer, self.viewport_size, &self.logged_padded_buffer)
                    };
                    if let Some(imported) =
                        unsafe { cache.import(buffer, self.fix_limited_range, false) }
                    {
                        let image = imported.image;
                        let desc_set = imported.descriptor_set;
                        let layout_key = imported.layout_key;
                        let shader_id = imported.shader_ycbcr_identity;
                        let is_ext = imported.is_external_yuv;
                        let first_use = !imported.transitioned;
                        imported.transitioned = true;
                        let set_layout = cache.get_profile(layout_key).unwrap().set_layout;
                        eye_imports[eye] = Some((
                            image, desc_set, layout_key, set_layout, shader_id, is_ext, first_use,
                            scale,
                        ));
                    }
                }
            } else if !hardware_buffers[0].is_null() {
                let buffer = hardware_buffers[0];
                let picture = self.viewport_size * UVec2::new(2, 1);
                let scale = unsafe { picture_scale(buffer, picture, &self.logged_padded_buffer) };
                if let Some(imported) =
                    unsafe { cache.import(buffer, self.fix_limited_range, false) }
                {
                    let image = imported.image;
                    let desc_set = imported.descriptor_set;
                    let layout_key = imported.layout_key;
                    let shader_id = imported.shader_ycbcr_identity;
                    let is_ext = imported.is_external_yuv;
                    let first_use = !imported.transitioned;
                    imported.transitioned = true;
                    let set_layout = cache.get_profile(layout_key).unwrap().set_layout;
                    for eye in 0..2 {
                        eye_imports[eye] = Some((
                            image,
                            desc_set,
                            layout_key,
                            set_layout,
                            shader_id,
                            is_ext,
                            first_use && eye == 0,
                            scale,
                        ));
                    }
                }
            }
        }

        if eye_imports[0].is_none() && eye_imports[1].is_none() {
            return;
        }

        // Import optional PyroWave foveal inset buffer (NEAREST filter, full-range RGB).
        let mut inset_wait_sem: Option<vk::Semaphore> = None;
        let inset_import = foveal_inset.and_then(|inset| {
            if inset.frame.is_null() || inset.size == 0 {
                return None;
            }
            let mut cache = self.context.ahb_cache.borrow_mut();
            if let Some(native) = inset.frame.native_vk() {
                inset_wait_sem = inset.frame.take_acquire_semaphore();
                let (desc_set, layout_key, set_layout) = cache.import_native_vk(native.view, true);
                Some((
                    inset,
                    native.image,
                    desc_set,
                    layout_key,
                    set_layout,
                    true,
                    false,
                ))
            } else {
                inset.frame.wait_acquire_fence_cpu();
                let imported = unsafe { cache.import(inset.frame.as_ptr(), false, true)? };
                let image = imported.image;
                let desc_set = imported.descriptor_set;
                let layout_key = imported.layout_key;
                let is_ext = imported.is_external_yuv;
                let first_use = !imported.transitioned;
                imported.transitioned = true;
                let set_layout = cache.get_profile(layout_key).unwrap().set_layout;
                Some((
                    inset, image, desc_set, layout_key, set_layout, is_ext, first_use,
                ))
            }
        });

        let check_colors = self.inset_color_check
            && inset_import.is_some()
            && self
                .last_inset_color_check
                .get()
                .is_none_or(|last| last.elapsed() >= INSET_COLOR_CHECK_INTERVAL);

        // Prepare pipelines before opening the command buffer.
        let eye_pipes: [Option<(vk::PipelineLayout, vk::Pipeline)>; 2] = [0, 1].map(|eye| {
            eye_imports[eye].map(|(_, _, key, set_layout, shader_id, is_ext, _, _)| {
                let spec = StagingFragSpec {
                    ycbcr_identity: u32::from(shader_id),
                    ten_bit_yuv: u32::from(shader_id && self.ten_bit),
                    fix_limited_range: u32::from(!shader_id && self.fix_limited_range && !is_ext),
                    ..Default::default()
                };
                self.get_or_create_pipeline(key, set_layout, Some(spec))
            })
        });
        let inset_pipe = inset_import
            .as_ref()
            .map(|(_, _, _, key, set_layout, _, _)| {
                self.get_or_create_pipeline(*key, *set_layout, None)
            });

        let full_vp = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: self.viewport_size.x as f32,
            height: self.viewport_size.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let full_scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: self.viewport_size.x,
                height: self.viewport_size.y,
            },
        }];

        // When debug inset color check triggers (once every 5s in debug builds), draw main picture
        // first, read back eye 0's inset square, then draw the inset and read back again.
        if check_colors {
            let (inset, inset_img, inset_set, _, _, inset_is_ext, inset_first) =
                inset_import.unwrap();
            let (inset_layout, inset_pipeline) = inset_pipe.unwrap();
            let h264 = {
                self.context
                    .cmd_ring
                    .borrow_mut()
                    .record_and_submit(|cmd, _| {
                        self.record_main_eyes(
                            device,
                            cmd,
                            &eye_imports,
                            &eye_pipes,
                            per_eye,
                            &full_vp,
                            &full_scissor,
                            None,
                        );
                    });
                self.read_rgba(
                    self.staging_images[0],
                    inset.origins[0].as_ivec2(),
                    inset.size,
                )
            };
            let wait_sems: Vec<vk::Semaphore> = inset_wait_sem.into_iter().collect();
            let wait_stages: Vec<vk::PipelineStageFlags> =
                vec![vk::PipelineStageFlags::FRAGMENT_SHADER; wait_sems.len()];
            self.context
                .cmd_ring
                .borrow_mut()
                .record_and_submit_with_waits(&wait_sems, &wait_stages, |cmd, _| {
                    self.record_main_eyes(
                        device,
                        cmd,
                        &eye_imports,
                        &eye_pipes,
                        per_eye,
                        &full_vp,
                        &full_scissor,
                        Some((
                            inset.clone(),
                            inset_img,
                            inset_set,
                            inset_is_ext,
                            inset_first,
                            inset_layout,
                            inset_pipeline,
                        )),
                    );
                });
            let drawn = self.read_rgba(
                self.staging_images[0],
                inset.origins[0].as_ivec2(),
                inset.size,
            );
            log_inset_color_check(&h264, &drawn, inset.size as usize, |index| {
                inset_full_strength(index, inset.size as usize, inset.edge_fade)
            });
            self.last_inset_color_check.set(Some(Instant::now()));
            return;
        }

        let inset_draw = inset_import.zip(inset_pipe).map(
            |((inset, img, set, _, _, is_ext, first), (layout, pipe))| {
                (inset, img, set, is_ext, first, layout, pipe)
            },
        );
        let mut wait_sems = [vk::Semaphore::null(); 1];
        let wait_stages = [vk::PipelineStageFlags::FRAGMENT_SHADER; 1];
        let wait_count = if let Some(sem) = inset_wait_sem {
            wait_sems[0] = sem;
            1
        } else {
            0
        };
        // Keep the `FovealInset` and main `DecodedFrame` leases pinned to this ring slot until its
        // fence signals on wrap, avoiding both a synchronous `wait_all()` stall and premature
        // `AImage` recycling while the GPU is still sampling the buffer.
        let keep_inset = inset_draw.as_ref().map(|d| d.0.clone());
        let mut keep_frames = Some(frames);
        self.context
            .cmd_ring
            .borrow_mut()
            .record_and_submit_with_waits(
                &wait_sems[..wait_count],
                &wait_stages[..wait_count],
                |cmd, ring_slot| {
                    self.slot_insets.borrow_mut()[ring_slot] = keep_inset;
                    self.slot_frames.borrow_mut()[ring_slot] =
                        keep_frames.take().unwrap_or([None, None]);
                    self.record_main_eyes(
                        device,
                        cmd,
                        &eye_imports,
                        &eye_pipes,
                        per_eye,
                        &full_vp,
                        &full_scissor,
                        inset_draw,
                    );
                },
            );
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn record_main_eyes(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        eye_imports: &[Option<(
            vk::Image,
            vk::DescriptorSet,
            AhbLayoutKey,
            vk::DescriptorSetLayout,
            bool,
            bool,
            bool,
            Vec2,
        )>; 2],
        eye_pipes: &[Option<(vk::PipelineLayout, vk::Pipeline)>; 2],
        per_eye: bool,
        full_vp: &[vk::Viewport; 1],
        full_scissor: &[vk::Rect2D; 1],
        inset_draw: Option<(
            FovealInset,
            vk::Image,
            vk::DescriptorSet,
            bool,
            bool,
            vk::PipelineLayout,
            vk::Pipeline,
        )>,
    ) {
        unsafe {
            // Barrier imported main AHB image(s) for fragment sampling.
            for eye in 0..2 {
                if let Some((img, _, _, _, _, is_ext, first_use, _)) = eye_imports[eye] {
                    if !per_eye && eye == 1 {
                        continue;
                    }
                    let target_layout = if is_ext {
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
                    } else {
                        vk::ImageLayout::GENERAL
                    };
                    let old_layout = if first_use {
                        vk::ImageLayout::UNDEFINED
                    } else {
                        target_layout
                    };
                    cmd_image_barrier(
                        device,
                        cmd,
                        img,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        1,
                        old_layout,
                        target_layout,
                        vk::AccessFlags::empty(),
                        vk::AccessFlags::SHADER_READ,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                    );
                }
            }
            if let Some((_, inset_img, _, is_ext, first_use, _, _)) = inset_draw {
                let target_layout = if is_ext {
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
                } else {
                    vk::ImageLayout::GENERAL
                };
                let old_layout = if first_use {
                    vk::ImageLayout::UNDEFINED
                } else {
                    target_layout
                };
                cmd_image_barrier(
                    device,
                    cmd,
                    inset_img,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    1,
                    old_layout,
                    target_layout,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_READ,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                );
            }

            // Render each eye in one render pass (full picture + foveal inset blended in tile memory).
            for eye in 0..2 {
                let Some((_, desc_set, _, _, shader_id, is_ext, _, scale)) = eye_imports[eye]
                else {
                    continue;
                };
                let Some((pipe_layout, pipeline)) = eye_pipes[eye] else {
                    continue;
                };

                device.cmd_begin_render_pass(
                    cmd,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(self.render_pass)
                        .framebuffer(self.framebuffers[eye])
                        .render_area(full_scissor[0]),
                    vk::SubpassContents::INLINE,
                );

                device.cmd_set_viewport(cmd, 0, full_vp);
                device.cmd_set_scissor(cmd, 0, full_scissor);
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    pipe_layout,
                    0,
                    &[desc_set],
                    &[],
                );

                let mut flags = 0u32;
                if shader_id {
                    flags |= FLAG_YCBCR_IDENTITY;
                    if self.ten_bit {
                        flags |= FLAG_TEN_BIT_YUV;
                    }
                } else if self.fix_limited_range && !is_ext {
                    // External YUV uses hardware YCBCR_709 + ITU_FULL directly.
                    flags |= FLAG_FIX_LIMITED_RANGE;
                }
                let pc = BlitPushConstants {
                    view_idx: eye as i32,
                    per_eye: i32::from(per_eye),
                    picture_scale: [scale.x, scale.y],
                    edge_fade: 0.0,
                    encoding_gamma: 0.0,
                    flags,
                    _pad: 0,
                    transfer_poly_0: [0.0; 4],
                    transfer_poly_1: [0.0; 4],
                };
                device.cmd_push_constants(
                    cmd,
                    pipe_layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    as_bytes(&pc),
                );
                device.cmd_draw(cmd, 4, 1, 0, 0);

                if let Some((ref inset, _, inset_set, _, _, inset_layout, inset_pipeline)) =
                    inset_draw
                {
                    let origin = inset.origins[eye];
                    let inset_vp = [vk::Viewport {
                        x: origin.x as f32,
                        y: origin.y as f32,
                        width: inset.size as f32,
                        height: inset.size as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }];
                    let inset_scissor = [vk::Rect2D {
                        offset: vk::Offset2D {
                            x: origin.x as i32,
                            y: origin.y as i32,
                        },
                        extent: vk::Extent2D {
                            width: inset.size,
                            height: inset.size,
                        },
                    }];
                    device.cmd_set_viewport(cmd, 0, &inset_vp);
                    device.cmd_set_scissor(cmd, 0, &inset_scissor);
                    device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, inset_pipeline);
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        inset_layout,
                        0,
                        &[inset_set],
                        &[],
                    );
                    let inset_pc = BlitPushConstants {
                        view_idx: eye as i32,
                        per_eye: 0,
                        picture_scale: [1.0, 1.0],
                        edge_fade: inset.edge_fade,
                        encoding_gamma: 0.0,
                        flags: 0,
                        _pad: 0,
                        transfer_poly_0: [0.0; 4],
                        transfer_poly_1: [0.0; 4],
                    };
                    device.cmd_push_constants(
                        cmd,
                        inset_layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        as_bytes(&inset_pc),
                    );
                    device.cmd_draw(cmd, 4, 1, 0, 0);
                }

                device.cmd_end_render_pass(cmd);
            }
        }
    }

    /// Debug-only synchronous readback of a `size x size` RGBA8 square from a staging image.
    fn read_rgba(&self, image: vk::Image, origin: IVec2, size: u32) -> Vec<u8> {
        let core = self.context.vk_core();
        let device = &core.device;
        let byte_len = (size as u64) * (size as u64) * 4;
        unsafe {
            let buf = device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(byte_len)
                        .usage(vk::BufferUsageFlags::TRANSFER_DST)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
                .expect("vkCreateBuffer (readback) failed");
            let req = device.get_buffer_memory_requirements(buf);
            let mem_type = core
                .find_memory_type(
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .expect("No HOST_VISIBLE memory for readback");
            let mem = device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(mem_type),
                    None,
                )
                .expect("vkAllocateMemory (readback) failed");
            device.bind_buffer_memory(buf, mem, 0).unwrap();

            self.context
                .cmd_ring
                .borrow_mut()
                .record_submit_and_wait(|cmd, _| {
                    cmd_image_barrier(
                        device,
                        cmd,
                        image,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        1,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::AccessFlags::SHADER_READ,
                        vk::AccessFlags::TRANSFER_READ,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::PipelineStageFlags::TRANSFER,
                    );
                    let copy = vk::BufferImageCopy::default()
                        .image_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .image_offset(vk::Offset3D {
                            x: origin.x,
                            y: origin.y,
                            z: 0,
                        })
                        .image_extent(vk::Extent3D {
                            width: size,
                            height: size,
                            depth: 1,
                        });
                    device.cmd_copy_image_to_buffer(
                        cmd,
                        image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        buf,
                        &[copy],
                    );
                    cmd_image_barrier(
                        device,
                        cmd,
                        image,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        1,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::AccessFlags::TRANSFER_READ,
                        vk::AccessFlags::SHADER_READ,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                    );
                });

            let ptr = device
                .map_memory(mem, 0, byte_len, vk::MemoryMapFlags::empty())
                .unwrap() as *const u8;
            let pixels = std::slice::from_raw_parts(ptr, byte_len as usize).to_vec();
            device.unmap_memory(mem);
            device.destroy_buffer(buf, None);
            device.free_memory(mem, None);
            pixels
        }
    }
}

/// Least-squares fit `h264 = matrix * inset + offset` with the mean and RMS of `h264 - inset`.
#[derive(Default)]
struct ColorFit {
    xtx: [[f64; 4]; 4],
    xty: [[f64; 3]; 4],
    diff_sum: [f64; 3],
    diff_sq_sum: [f64; 3],
    count: u64,
}

impl ColorFit {
    fn add(&mut self, h264: [f64; 3], inset: [f64; 3]) {
        let x = [inset[0], inset[1], inset[2], 1.0];
        for row in 0..4 {
            for col in 0..4 {
                self.xtx[row][col] += x[row] * x[col];
            }
            for c in 0..3 {
                self.xty[row][c] += x[row] * h264[c];
            }
        }
        for c in 0..3 {
            let d = h264[c] - inset[c];
            self.diff_sum[c] += d;
            self.diff_sq_sum[c] += d * d;
        }
        self.count += 1;
    }

    fn describe(&self) -> String {
        let n = self.count as f64;
        let mean = self.diff_sum.map(|s| s / n);
        let rms = self.diff_sq_sum.map(|s| (s / n).sqrt());
        let fit = match solve_normal_equations(self.xtx, self.xty) {
            Some(fit) => {
                let row = |c: usize| {
                    format!(
                        "[{:.3} {:.3} {:.3}] {:+.1}",
                        fit[0][c], fit[1][c], fit[2][c], fit[3][c]
                    )
                };
                format!("R {}, G {}, B {}", row(0), row(1), row(2))
            }
            None => "too uniform to fit".into(),
        };
        format!(
            "H.264 minus inset mean R {:+.2} G {:+.2} B {:+.2}, RMS {:.2} {:.2} {:.2}; \
            fit H.264 = M * inset + offset: {fit}",
            mean[0], mean[1], mean[2], rms[0], rms[1], rms[2]
        )
    }
}

/// Side of the blocks whose means are compared as well as single pixels.
const COLOR_CHECK_BLOCK: usize = 8;

fn log_inset_color_check(
    h264: &[u8],
    inset: &[u8],
    size: usize,
    full_strength: impl Fn(usize) -> bool,
) {
    let usable = |index: usize| {
        let pixel = index * 4;
        full_strength(index)
            && h264[pixel..pixel + 3]
                .iter()
                .chain(&inset[pixel..pixel + 3])
                .all(|&v| v != 0 && v != 255)
    };
    let rgb = |pixels: &[u8], index: usize| {
        let pixel = index * 4;
        [0, 1, 2].map(|c| pixels[pixel + c] as f64)
    };

    let mut pixel_fit = ColorFit::default();
    for index in (0..size * size).filter(|&index| usable(index)) {
        pixel_fit.add(rgb(h264, index), rgb(inset, index));
    }
    if pixel_fit.count < 1000 {
        warn!(
            "Foveal inset color check: only {} unclipped pixels, skipped.",
            pixel_fit.count
        );
        return;
    }

    let mut block_fit = ColorFit::default();
    let blocks = size / COLOR_CHECK_BLOCK;
    for block in 0..blocks * blocks {
        let (bx, by) = (block % blocks, block / blocks);
        let indices = (0..COLOR_CHECK_BLOCK * COLOR_CHECK_BLOCK).map(|i| {
            (by * COLOR_CHECK_BLOCK + i / COLOR_CHECK_BLOCK) * size
                + bx * COLOR_CHECK_BLOCK
                + i % COLOR_CHECK_BLOCK
        });
        if !indices.clone().all(usable) {
            continue;
        }
        let mut sums = ([0.0; 3], [0.0; 3]);
        for index in indices {
            let (h, i) = (rgb(h264, index), rgb(inset, index));
            for c in 0..3 {
                sums.0[c] += h[c];
                sums.1[c] += i[c];
            }
        }
        let n = (COLOR_CHECK_BLOCK * COLOR_CHECK_BLOCK) as f64;
        block_fit.add(sums.0.map(|s| s / n), sums.1.map(|s| s / n));
    }

    warn!(
        "Foveal inset color check (left eye, 8-bit units). Per pixel ({} px): {}. Per {}x{} block \
        mean ({} blocks): {}.",
        pixel_fit.count,
        pixel_fit.describe(),
        COLOR_CHECK_BLOCK,
        COLOR_CHECK_BLOCK,
        block_fit.count,
        block_fit.describe(),
    );
}

fn solve_normal_equations(mut a: [[f64; 4]; 4], mut b: [[f64; 3]; 4]) -> Option<[[f64; 3]; 4]> {
    for col in 0..4 {
        let pivot = (col..4).max_by(|&r, &s| a[r][col].abs().total_cmp(&a[s][col].abs()))?;
        if a[pivot][col].abs() < 1e-9 {
            return None;
        }
        a.swap(col, pivot);
        b.swap(col, pivot);
        for row in 0..4 {
            if row == col {
                continue;
            }
            let factor = a[row][col] / a[col][col];
            for k in 0..4 {
                a[row][k] -= factor * a[col][k];
            }
            for c in 0..3 {
                b[row][c] -= factor * b[col][c];
            }
        }
    }
    for row in 0..4 {
        for c in 0..3 {
            b[row][c] /= a[row][row];
        }
    }
    Some(b)
}

impl Drop for StagingRenderer {
    fn drop(&mut self) {
        self.context.wait_idle();
        for slot in self.slot_insets.get_mut() {
            *slot = None;
        }
        for slot in self.slot_frames.get_mut() {
            *slot = [None, None];
        }
        let device = self.context.ash_device();
        unsafe {
            for (_, p) in self.pipelines.borrow_mut().drain() {
                device.destroy_pipeline(p.pipeline, None);
                device.destroy_pipeline_layout(p.layout, None);
            }
            for (_, p) in self.inset_pipelines.borrow_mut().drain() {
                device.destroy_pipeline(p.pipeline, None);
                device.destroy_pipeline_layout(p.layout, None);
            }
            device.destroy_shader_module(self.vert_module, None);
            device.destroy_shader_module(self.frag_module, None);
            device.destroy_shader_module(self.inset_frag_module, None);
            for fb in self.framebuffers {
                device.destroy_framebuffer(fb, None);
            }
            for view in self.staging_views {
                device.destroy_image_view(view, None);
            }
            device.destroy_render_pass(self.render_pass, None);
        }
        self.context.clear_ahb_cache();
    }
}
