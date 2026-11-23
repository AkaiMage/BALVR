use super::{
    GraphicsContext, HandData, MAX_PUSH_CONSTANTS_SIZE, SDR_FORMAT_VK,
    vk_util::{
        as_bytes, create_image_2d, create_image_view_2d, create_linear_clamp_sampler,
        create_shader_module, main_entry_name, upload_rgba8_image_2d,
    },
};
use ash::vk::{self, Handle as _};
use balvr_common::{
    BodySkeleton, DeviceMotion, ViewParams,
    glam::{IVec2, Mat4, Quat, UVec2, Vec3},
};
use glyph_brush_layout::{
    FontId, GlyphPositioner, HorizontalAlign, Layout, SectionGeometry, SectionText, VerticalAlign,
    ab_glyph::{Font, FontRef, ScaleFont},
};
use std::{f32::consts::FRAC_PI_2, mem, rc::Rc};

const LOBBY_QUAD_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_quad_vertex.vert.spv"));
const LOBBY_QUAD_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_quad_fragment.frag.spv"));
const LOBBY_LINE_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_line_vertex.vert.spv"));
const LOBBY_LINE_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_line_fragment.frag.spv"));

#[repr(C)]
#[derive(Clone, Copy)]
struct QuadPushConstants {
    transform: [f32; 16],
    object_type: u32,
    floor_side: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LinePushConstants {
    transform: [f32; 16],
    color: u32,
}

const QUAD_PUSH_CONSTANTS_SIZE: u32 = mem::size_of::<QuadPushConstants>() as u32;
const LINE_PUSH_CONSTANTS_SIZE: u32 = mem::size_of::<LinePushConstants>() as u32;
const _: () = assert!(
    QUAD_PUSH_CONSTANTS_SIZE <= MAX_PUSH_CONSTANTS_SIZE
        && LINE_PUSH_CONSTANTS_SIZE <= MAX_PUSH_CONSTANTS_SIZE,
    "Push constants size exceeds the maximum size"
);

const FLOOR_SIDE: f32 = 300.0;
const HUD_DIST: f32 = 5.0;
const HUD_SIDE: f32 = 3.5;
const HUD_TEXTURE_SIDE: usize = 1024;
const FONT_SIZE: f32 = 50.0;

const FAST_BORDER_OFFSETS: [IVec2; 8] = [
    IVec2::new(0, -3),
    IVec2::new(2, -2),
    IVec2::new(3, 0),
    IVec2::new(2, 2),
    IVec2::new(0, 3),
    IVec2::new(-2, 2),
    IVec2::new(-3, 0),
    IVec2::new(-2, -2),
];
const MAX_BORDER_OFFSET: i32 = 3;

const HAND_SKELETON_BONES: [(usize, usize); 19] = [
    // Thumb
    (2, 3),
    (3, 4),
    (4, 5),
    // Index
    (6, 7),
    (7, 8),
    (8, 9),
    (9, 10),
    // Middle
    (11, 12),
    (12, 13),
    (13, 14),
    (14, 15),
    // Ring
    (16, 17),
    (17, 18),
    (18, 19),
    (19, 20),
    // Pinky
    (21, 22),
    (22, 23),
    (23, 24),
    (24, 25),
];

const BODY_JOINT_RELATIONS_FB: [(usize, usize); 30] = [
    // Spine
    (1, 2),
    (2, 3),
    (3, 4),
    (4, 5),
    (5, 6),
    (6, 7),
    // Left arm
    (5, 8),
    (8, 9),
    (9, 10),
    (10, 11),
    (11, 12),
    // Right arm
    (5, 13),
    (13, 14),
    (14, 15),
    (15, 16),
    (16, 17),
    // Left leg
    (1, 18),
    (18, 19),
    (19, 20),
    (20, 21),
    (21, 22),
    (22, 23),
    (23, 24),
    // Right leg
    (1, 25),
    (25, 26),
    (26, 27),
    (27, 28),
    (28, 29),
    (29, 30),
    (30, 31),
];

const BODY_JOINT_RELATIONS_BD: [(usize, usize); 23] = [
    // Left leg
    (0, 1),
    (1, 4),
    (4, 7),
    (7, 10),
    // Right leg
    (0, 2),
    (2, 5),
    (5, 8),
    (8, 11),
    // Spine
    (0, 3),
    (3, 6),
    (6, 9),
    (9, 12),
    (12, 15),
    // Left arm
    (9, 13),
    (13, 16),
    (16, 18),
    (18, 20),
    (20, 22),
    // Right arm
    (9, 14),
    (14, 17),
    (17, 19),
    (19, 21),
    (21, 23),
];

#[allow(clippy::too_many_arguments)]
fn create_lobby_pipeline(
    device: &ash::Device,
    pipeline_cache: vk::PipelineCache,
    render_pass: vk::RenderPass,
    set_layouts: &[vk::DescriptorSetLayout],
    push_constants_size: u32,
    vert_module: vk::ShaderModule,
    frag_module: vk::ShaderModule,
    topology: vk::PrimitiveTopology,
) -> (vk::PipelineLayout, vk::Pipeline) {
    let push_ranges = [vk::PushConstantRange {
        stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
        offset: 0,
        size: push_constants_size,
    }];
    let layout = unsafe {
        device
            .create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(set_layouts)
                    .push_constant_ranges(&push_ranges),
                None,
            )
            .expect("vkCreatePipelineLayout (lobby) failed")
    };

    let entry = main_entry_name();
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vert_module)
            .name(entry),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(frag_module)
            .name(entry),
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(topology);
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
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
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
            .create_graphics_pipelines(pipeline_cache, &pipe_info, None)
            .expect("vkCreateGraphicsPipelines (lobby) failed")[0]
    };

    (layout, pipeline)
}

pub struct LobbyViewParams {
    pub swapchain_index: u32,
    pub view_params: ViewParams,
}

pub struct LobbyRenderer {
    context: Rc<GraphicsContext>,
    view_resolution: UVec2,
    render_pass: vk::RenderPass,
    quad_vert: vk::ShaderModule,
    quad_frag: vk::ShaderModule,
    line_vert: vk::ShaderModule,
    line_frag: vk::ShaderModule,
    hud_set_layout: vk::DescriptorSetLayout,
    hud_desc_pool: vk::DescriptorPool,
    hud_desc_set: vk::DescriptorSet,
    hud_sampler: vk::Sampler,
    hud_image: vk::Image,
    hud_memory: vk::DeviceMemory,
    hud_view: vk::ImageView,
    quad_layout: vk::PipelineLayout,
    quad_pipeline: vk::Pipeline,
    line_layout: vk::PipelineLayout,
    line_pipeline: vk::Pipeline,
    swapchain_views: [Vec<vk::ImageView>; 2],
    framebuffers: [Vec<vk::Framebuffer>; 2],
}

impl LobbyRenderer {
    pub fn new(
        context: Rc<GraphicsContext>,
        view_resolution: UVec2,
        swapchain_textures: [Vec<u64>; 2],
        initial_hud_message: &str,
    ) -> Self {
        let core = context.vk_core();
        let device = &core.device;

        let attachments = [vk::AttachmentDescription::default()
            .format(SDR_FORMAT_VK)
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
                .expect("vkCreateRenderPass (lobby) failed")
        };

        let (hud_image, hud_memory) = create_image_2d(
            core,
            UVec2::splat(HUD_TEXTURE_SIDE as u32),
            SDR_FORMAT_VK,
            1,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        );
        let hud_view = create_image_view_2d(
            device,
            hud_image,
            SDR_FORMAT_VK,
            vk::ImageAspectFlags::COLOR,
            0,
            1,
        );
        let hud_sampler = create_linear_clamp_sampler(device);

        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let hud_set_layout = unsafe {
            device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .expect("vkCreateDescriptorSetLayout (lobby) failed")
        };
        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 1,
        }];
        let hud_desc_pool = unsafe {
            device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(1)
                        .pool_sizes(&pool_sizes),
                    None,
                )
                .expect("vkCreateDescriptorPool (lobby) failed")
        };
        let set_layouts = [hud_set_layout];
        let hud_desc_set = unsafe {
            device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(hud_desc_pool)
                        .set_layouts(&set_layouts),
                )
                .expect("vkAllocateDescriptorSets (lobby) failed")[0]
        };
        let img_info = [vk::DescriptorImageInfo {
            sampler: hud_sampler,
            image_view: hud_view,
            image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        }];
        let writes = [vk::WriteDescriptorSet::default()
            .dst_set(hud_desc_set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&img_info)];
        unsafe {
            device.update_descriptor_sets(&writes, &[]);
        }

        let quad_vert = create_shader_module(device, LOBBY_QUAD_VERT_SPV);
        let quad_frag = create_shader_module(device, LOBBY_QUAD_FRAG_SPV);
        let line_vert = create_shader_module(device, LOBBY_LINE_VERT_SPV);
        let line_frag = create_shader_module(device, LOBBY_LINE_FRAG_SPV);

        let (quad_layout, quad_pipeline) = create_lobby_pipeline(
            device,
            core.pipeline_cache,
            render_pass,
            &[hud_set_layout],
            QUAD_PUSH_CONSTANTS_SIZE,
            quad_vert,
            quad_frag,
            vk::PrimitiveTopology::TRIANGLE_STRIP,
        );
        let (line_layout, line_pipeline) = create_lobby_pipeline(
            device,
            core.pipeline_cache,
            render_pass,
            &[],
            LINE_PUSH_CONSTANTS_SIZE,
            line_vert,
            line_frag,
            vk::PrimitiveTopology::LINE_LIST,
        );

        let mut swapchain_views: [Vec<vk::ImageView>; 2] = [Vec::new(), Vec::new()];
        let mut framebuffers: [Vec<vk::Framebuffer>; 2] = [Vec::new(), Vec::new()];
        for eye in 0..2 {
            for &raw_img in &swapchain_textures[eye] {
                let view = create_image_view_2d(
                    device,
                    vk::Image::from_raw(raw_img),
                    SDR_FORMAT_VK,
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
                                .width(view_resolution.x)
                                .height(view_resolution.y)
                                .layers(1),
                            None,
                        )
                        .expect("vkCreateFramebuffer (lobby) failed")
                };
                swapchain_views[eye].push(view);
                framebuffers[eye].push(fb);
            }
        }

        let this = Self {
            context,
            view_resolution,
            render_pass,
            quad_vert,
            quad_frag,
            line_vert,
            line_frag,
            hud_set_layout,
            hud_desc_pool,
            hud_desc_set,
            hud_sampler,
            hud_image,
            hud_memory,
            hud_view,
            quad_layout,
            quad_pipeline,
            line_layout,
            line_pipeline,
            swapchain_views,
            framebuffers,
        };

        this.update_hud_message(initial_hud_message);

        this
    }

    pub fn update_hud_message(&self, message: &str) {
        let ubuntu_font =
            FontRef::try_from_slice(include_bytes!("../resources/Ubuntu-Medium.ttf")).unwrap();

        let section_glyphs = Layout::default()
            .h_align(HorizontalAlign::Center)
            .v_align(VerticalAlign::Center)
            .calculate_glyphs(
                &[&ubuntu_font],
                &SectionGeometry {
                    screen_position: (
                        HUD_TEXTURE_SIDE as f32 / 2_f32,
                        HUD_TEXTURE_SIDE as f32 / 2_f32,
                    ),
                    ..Default::default()
                },
                &[SectionText {
                    text: message,
                    scale: FONT_SIZE.into(),
                    font_id: FontId(0),
                }],
            );

        let scaled_font = ubuntu_font.as_scaled(FONT_SIZE);

        let mut buffer = vec![0; HUD_TEXTURE_SIDE * HUD_TEXTURE_SIDE * 4];

        for section_glyph in section_glyphs {
            if let Some(outlined) = scaled_font.outline_glyph(section_glyph.glyph) {
                let bounds = outlined.px_bounds();

                outlined.draw(|x, y, alpha| {
                    let x = x as i32 + bounds.min.x as i32;
                    let y = y as i32 + bounds.min.y as i32;

                    if x >= MAX_BORDER_OFFSET
                        && y >= MAX_BORDER_OFFSET
                        && x < HUD_TEXTURE_SIDE as i32 - MAX_BORDER_OFFSET
                        && y < HUD_TEXTURE_SIDE as i32 - MAX_BORDER_OFFSET
                    {
                        let coord = (y as usize * HUD_TEXTURE_SIDE + x as usize) * 4;
                        let value = (alpha * 255.0) as u8;

                        buffer[coord] = value;
                        buffer[coord + 1] = value;
                        buffer[coord + 2] = value;

                        // Render opacity with border
                        for offset in &FAST_BORDER_OFFSETS {
                            let coord = ((y + offset.y) as usize * HUD_TEXTURE_SIDE
                                + (x + offset.x) as usize)
                                * 4;
                            buffer[coord + 3] = u8::max(buffer[coord + 3], value);
                        }
                    }
                });
            }
        }

        upload_rgba8_image_2d(
            self.context.vk_core(),
            &mut self.context.cmd_ring.borrow_mut(),
            self.hud_image,
            UVec2::splat(HUD_TEXTURE_SIDE as u32),
            &buffer,
        );
    }

    pub fn render(
        &self,
        view_params: [LobbyViewParams; 2],
        hand_data: [HandData; 2],
        body_skeleton: Option<BodySkeleton>,
        additional_motions: Vec<DeviceMotion>,
        render_background: bool,
        show_velocities: bool,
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
        let clear_values = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: if render_background {
                    [0.0, 0.0, 0.02, 1.0]
                } else {
                    [0.0, 0.0, 0.0, 0.0]
                },
            },
        }];

        self.context
            .cmd_ring
            .borrow_mut()
            .record_and_submit(|cmd, _| unsafe {
                for (view_idx, view_input) in view_params.iter().enumerate() {
                    let view = Mat4::from_rotation_translation(
                        view_input.view_params.pose.orientation,
                        view_input.view_params.pose.position,
                    )
                    .inverse();
                    let view_proj = super::projection_from_fov(view_input.view_params.fov) * view;

                    device.cmd_begin_render_pass(
                        cmd,
                        &vk::RenderPassBeginInfo::default()
                            .render_pass(self.render_pass)
                            .framebuffer(
                                self.framebuffers[view_idx][view_input.swapchain_index as usize],
                            )
                            .render_area(scissor[0])
                            .clear_values(&clear_values),
                        vk::SubpassContents::INLINE,
                    );
                    device.cmd_set_viewport(cmd, 0, &viewport);
                    device.cmd_set_scissor(cmd, 0, &scissor);

                    let draw_quad = |transform: Mat4, object_type: u32, floor_side: f32| {
                        let pc = QuadPushConstants {
                            transform: transform.to_cols_array(),
                            object_type,
                            floor_side,
                        };
                        device.cmd_push_constants(
                            cmd,
                            self.quad_layout,
                            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                            0,
                            as_bytes(&pc),
                        );
                        device.cmd_draw(cmd, 4, 1, 0, 0);
                    };

                    let draw_line = |transform: Mat4, color: [u8; 4]| {
                        let pc = LinePushConstants {
                            transform: transform.to_cols_array(),
                            color: u32::from_le_bytes(color),
                        };
                        device.cmd_push_constants(
                            cmd,
                            self.line_layout,
                            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                            0,
                            as_bytes(&pc),
                        );
                        device.cmd_draw(cmd, 2, 1, 0, 0);
                    };

                    // Draw geometry in back-to-front order (depth buffer is disabled).
                    device.cmd_bind_pipeline(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.quad_pipeline,
                    );
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.quad_layout,
                        0,
                        &[self.hud_desc_set],
                        &[],
                    );

                    if render_background {
                        let transform = view_proj
                            * Mat4::from_rotation_x(-FRAC_PI_2)
                            * Mat4::from_scale(Vec3::ONE * FLOOR_SIDE);
                        draw_quad(transform, 0, FLOOR_SIDE);
                    }

                    // Render HUD panels
                    for i in 0..4 {
                        let transform = Mat4::from_rotation_y(FRAC_PI_2 * i as f32)
                            * Mat4::from_translation(Vec3::new(0.0, HUD_SIDE / 2.0, -HUD_DIST))
                            * Mat4::from_scale(Vec3::ONE * HUD_SIDE);
                        draw_quad(view_proj * transform, 1, FLOOR_SIDE);
                    }

                    let draw_crosshair = |motion: &DeviceMotion, color: [u8; 4]| {
                        let hand_transform = Mat4::from_scale_rotation_translation(
                            Vec3::ONE * 0.2,
                            motion.pose.orientation,
                            motion.pose.position,
                        );
                        let segment_rotations = [
                            Mat4::IDENTITY,
                            Mat4::from_rotation_y(FRAC_PI_2),
                            Mat4::from_rotation_x(FRAC_PI_2),
                        ];
                        for rot in &segment_rotations {
                            let transform = hand_transform
                                * *rot
                                * Mat4::from_scale(Vec3::ONE * 0.5)
                                * Mat4::from_translation(Vec3::Z * 0.5);
                            draw_line(view_proj * transform, color);
                        }

                        if show_velocities {
                            let lin_len = motion.linear_velocity.length();
                            if lin_len > 1e-6 {
                                let transform = Mat4::from_scale_rotation_translation(
                                    Vec3::ONE * lin_len * 0.2,
                                    Quat::from_rotation_arc(
                                        -Vec3::Z,
                                        motion.linear_velocity / lin_len,
                                    ),
                                    motion.pose.position,
                                );
                                draw_line(view_proj * transform, [255, 0, 0, 255]);
                            }

                            let ang_len = motion.angular_velocity.length();
                            if ang_len > 1e-6 {
                                let transform = Mat4::from_scale_rotation_translation(
                                    Vec3::ONE * ang_len * 0.01,
                                    Quat::from_rotation_arc(
                                        -Vec3::Z,
                                        motion.angular_velocity / ang_len,
                                    ),
                                    motion.pose.position,
                                );
                                draw_line(view_proj * transform, [0, 255, 0, 255]);
                            }
                        }
                    };

                    // Render hands and body skeleton
                    device.cmd_bind_pipeline(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.line_pipeline,
                    );
                    for data in &hand_data {
                        if let Some(skeleton) = data.skeleton_joints {
                            for (joint1_idx, joint2_idx) in HAND_SKELETON_BONES {
                                let j1_pose = skeleton[joint1_idx];
                                let j2_pose = skeleton[joint2_idx];

                                let transform = Mat4::from_scale_rotation_translation(
                                    Vec3::ONE * Vec3::distance(j1_pose.position, j2_pose.position),
                                    j1_pose.orientation,
                                    j1_pose.position,
                                );
                                draw_line(view_proj * transform, [255, 255, 255, 255]);
                            }
                        }

                        if let Some(motion) = data.grip_motion {
                            draw_crosshair(&motion, [255, 255, 255, 255]);
                        }

                        if let Some(motion) = data.detached_grip_motion {
                            draw_crosshair(&motion, [50, 50, 50, 255]);
                        }
                    }

                    for motion in &additional_motions {
                        draw_crosshair(motion, [255, 255, 255, 255]);
                    }

                    if let Some(skeleton) = &body_skeleton {
                        let (joints, relations) = match skeleton {
                            BodySkeleton::Fb(skeleton) => {
                                let mut joints = skeleton.upper_body.to_vec();
                                if let Some(lower_body) = skeleton.lower_body {
                                    joints.extend(lower_body);
                                }
                                (joints, BODY_JOINT_RELATIONS_FB.as_slice())
                            }
                            BodySkeleton::Bd(joints) => {
                                (joints.0.to_vec(), BODY_JOINT_RELATIONS_BD.as_slice())
                            }
                        };

                        for (joint1_idx, joint2_idx) in relations {
                            if let (Some(Some(j1_pose)), Some(Some(j2_pose))) =
                                (joints.get(*joint1_idx), joints.get(*joint2_idx))
                            {
                                let delta = j2_pose.position - j1_pose.position;
                                let len = delta.length();
                                if len > 1e-6 {
                                    let transform = Mat4::from_scale_rotation_translation(
                                        Vec3::ONE * len,
                                        Quat::from_rotation_arc(-Vec3::Z, delta / len),
                                        j1_pose.position,
                                    );
                                    draw_line(view_proj * transform, [255, 255, 255, 255]);
                                }
                            }
                        }
                    }

                    device.cmd_end_render_pass(cmd);
                }
            });
    }
}

impl Drop for LobbyRenderer {
    fn drop(&mut self) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            for fbs in &self.framebuffers {
                for &fb in fbs {
                    device.destroy_framebuffer(fb, None);
                }
            }
            for views in &self.swapchain_views {
                for &view in views {
                    device.destroy_image_view(view, None);
                }
            }
            device.destroy_pipeline(self.quad_pipeline, None);
            device.destroy_pipeline_layout(self.quad_layout, None);
            device.destroy_pipeline(self.line_pipeline, None);
            device.destroy_pipeline_layout(self.line_layout, None);
            device.destroy_descriptor_pool(self.hud_desc_pool, None);
            device.destroy_descriptor_set_layout(self.hud_set_layout, None);
            device.destroy_sampler(self.hud_sampler, None);
            device.destroy_image_view(self.hud_view, None);
            device.destroy_image(self.hud_image, None);
            device.free_memory(self.hud_memory, None);
            device.destroy_shader_module(self.quad_vert, None);
            device.destroy_shader_module(self.quad_frag, None);
            device.destroy_shader_module(self.line_vert, None);
            device.destroy_shader_module(self.line_frag, None);
            device.destroy_render_pass(self.render_pass, None);
        }
    }
}
