use super::{
    GraphicsContext, MAX_PUSH_CONSTANTS_SIZE,
    staging::{FovealInset, StagingRenderer},
};
use balvr_common::{
    BalvrFoveatedEncodingParams, Fov, Pose, ViewParams,
    glam::{Mat4, UVec2, Vec2, Vec3, Vec4},
};
use balvr_session::{PassthroughMode, UpscalingConfig};
use std::{cell::Cell, ffi::c_void, iter, mem, rc::Rc};
use wgpu::{
    BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, Buffer, BufferBindingType,
    BufferDescriptor, BufferUsages, Color, ColorTargetState, ColorWrites, FragmentState, LoadOp,
    PipelineCompilationOptions, PipelineLayoutDescriptor, PrimitiveState, PrimitiveTopology,
    PushConstantRange, RenderPass, RenderPassColorAttachment, RenderPassDescriptor, RenderPipeline,
    RenderPipelineDescriptor, SamplerBindingType, SamplerDescriptor, ShaderStages, StoreOp,
    TextureSampleType, TextureView, TextureViewDescriptor, TextureViewDimension, VertexState,
    include_wgsl,
};

const FLOAT_SIZE: u32 = mem::size_of::<f32>() as u32;
const U32_SIZE: u32 = mem::size_of::<u32>() as u32;
const VEC4_SIZE: u32 = mem::size_of::<Vec4>() as u32;
const TRANSFORM_SIZE: u32 = mem::size_of::<Mat4>() as u32;

const TRANSFORM_CONST_OFFSET: u32 = 0;
const VIEW_INDEX_CONST_OFFSET: u32 = TRANSFORM_SIZE;
const PASSTHROUGH_MODE_OFFSET: u32 = VIEW_INDEX_CONST_OFFSET + U32_SIZE;
const ALPHA_CONST_OFFSET: u32 = PASSTHROUGH_MODE_OFFSET + U32_SIZE;
const FLASHLIGHT_FLAG_OFFSET: u32 = ALPHA_CONST_OFFSET + FLOAT_SIZE;
const CK_CHANNEL0_CONST_OFFSET: u32 = FLASHLIGHT_FLAG_OFFSET + U32_SIZE;
const CK_CHANNEL1_CONST_OFFSET: u32 = CK_CHANNEL0_CONST_OFFSET + VEC4_SIZE;
const CK_CHANNEL2_CONST_OFFSET: u32 = CK_CHANNEL1_CONST_OFFSET + VEC4_SIZE;
const PUSH_CONSTANTS_SIZE: u32 = CK_CHANNEL2_CONST_OFFSET + VEC4_SIZE;
const FOVEATION_EYE_UNIFORM_VEC4_COUNT: usize = 5;
const FOVEATION_UNIFORM_VEC4_COUNT: usize = 1 + FOVEATION_EYE_UNIFORM_VEC4_COUNT * 2;
const FOVEATION_UNIFORM_SIZE: usize = FOVEATION_UNIFORM_VEC4_COUNT * mem::size_of::<Vec4>();
const _: () = assert!(
    PUSH_CONSTANTS_SIZE <= MAX_PUSH_CONSTANTS_SIZE,
    "Push constants size exceeds the maximum size"
);

/// Depth of the reprojection quad. A panel this far in front of `view_params_for_panel`'s camera
/// is the rectangle the user sees.
pub const STREAM_QUAD_DEPTH: f32 = 1000.0;

/// View that places one flat rectangle of `width` by `height` meters on `panel`.
///
/// `panel.position` is the center. `panel.orientation` looks along -Z, and that direction is
/// through the rectangle toward the far side, so a viewer looking the same way sees the picture.
pub fn view_params_for_panel(panel: Pose, width: f32, height: f32) -> ViewParams {
    let half_w = (width * 0.5 / STREAM_QUAD_DEPTH).atan();
    let half_h = (height * 0.5 / STREAM_QUAD_DEPTH).atan();
    // The camera is STREAM_QUAD_DEPTH behind the panel. A quaternion 1e-5 off unit length would
    // move the drawn picture about 2 cm off the panel, so it must be exactly a rotation.
    let orientation = panel.orientation.normalize();
    ViewParams {
        pose: Pose {
            orientation,
            position: panel.position + orientation * Vec3::new(0.0, 0.0, STREAM_QUAD_DEPTH),
        },
        fov: Fov {
            left: -half_w,
            right: half_w,
            up: half_h,
            down: -half_h,
        },
    }
}

pub struct StreamViewParams {
    pub swapchain_index: u32,
    pub input_view_params: ViewParams,
    pub output_view_params: ViewParams,
}

/// A flat rectangle in the room, such as a dimmed desktop or a menu control.
#[derive(Clone, Copy, Debug)]
pub struct MenuQuad {
    pub center: Vec3,
    /// Center to the right edge.
    pub right: Vec3,
    /// Center to the top edge.
    pub up: Vec3,
    /// Straight alpha. Drawing premultiplies it.
    pub color: [f32; 4],
    /// Draw text from the label atlas in this color instead of a flat fill.
    pub label: bool,
    /// Top and bottom of this line in the label atlas. Ignored unless `label`.
    pub label_span: [f32; 2],
}

/// One decoded picture placed in the room. `uv` is its region of the shared frame.
#[derive(Clone, Copy)]
pub struct StreamPanel {
    pub view: ViewParams,
    pub uv: [f32; 4],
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

/// A round passthrough hole in one eye's framebuffer. The center is in pixels,
/// origin top-left, matching `@builtin(position)`.
#[derive(Clone, Copy, Debug)]
pub struct FlashlightHole {
    pub center_px: Vec2,
    pub radius_px: f32,
    pub feather_px: f32,
}

#[derive(Debug)]
struct ViewObjects {
    bind_group: BindGroup,
    render_target: Vec<TextureView>,
    depth_view: TextureView,
    _depth: wgpu::Texture,
}

pub struct StreamRenderer {
    context: Rc<GraphicsContext>,
    staging_renderer: StagingRenderer,
    pipeline: RenderPipeline,
    views_objects: [ViewObjects; 2],
    foveated_encoding: Option<BalvrFoveatedEncodingParams>,
    foveation_buffer: Buffer,
    pointer_pipeline: RenderPipeline,
    menu_pipeline: RenderPipeline,
    label_pipeline: RenderPipeline,
    label_layout: wgpu::BindGroupLayout,
    label_bind_group: std::cell::RefCell<BindGroup>,
    label_texture: std::cell::RefCell<wgpu::Texture>,
    label_lines: std::cell::RefCell<Vec<String>>,
    last_foveation_center_shifts: Cell<Option<[Vec2; 2]>>,
    has_staged_frame: Cell<bool>,
}

impl StreamRenderer {
    #[expect(clippy::too_many_arguments)]
    #[cfg_attr(any(target_os = "macos", target_os = "ios"), expect(unused))]
    pub fn new(
        context: Rc<GraphicsContext>,
        base_view_resolution: UVec2,
        target_view_resolution: UVec2,
        swapchain_textures: [Vec<u32>; 2],
        target_format: u32,
        foveated_encoding: Option<BalvrFoveatedEncodingParams>,
        enable_srgb_correction: bool,
        fix_limited_range: bool,
        encoding_gamma: f32,
        upscaling: Option<UpscalingConfig>,
        chroma_420_preview: bool,
    ) -> Self {
        let device = &context.device;

        let target_format = super::gl_format_to_wgpu(target_format);

        let bind_group_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: true },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let shader_module = device.create_shader_module(include_wgsl!("../resources/stream.wgsl"));

        let mut constants = vec![];

        constants.extend([
            ("ENABLE_SRGB_CORRECTION", enable_srgb_correction.into()),
            ("ENCODING_GAMMA", encoding_gamma.into()),
        ]);

        let (staging_resolution, initial_foveation_uniforms) =
            if let Some(config) = &foveated_encoding {
                (
                    UVec2::from_array(config.encoded_view_resolution),
                    foveated_encoding_data(config, config.center_shifts.map(Vec2::from_array)),
                )
            } else {
                (
                    base_view_resolution,
                    [Vec4::ZERO; FOVEATION_UNIFORM_VEC4_COUNT],
                )
            };

        constants.push(("ENABLE_FFE", foveated_encoding.is_some().into()));
        constants.push(("CHROMA_420_PREVIEW", chroma_420_preview.into()));

        let foveation_buffer = device.create_buffer(&BufferDescriptor {
            label: Some("stream foveation uniforms"),
            size: FOVEATION_UNIFORM_SIZE as u64,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        context.queue.write_buffer(
            &foveation_buffer,
            0,
            &foveation_uniform_bytes(&initial_foveation_uniforms),
        );

        if foveated_encoding.is_none() {
            debug_assert_eq!(staging_resolution, base_view_resolution);
        }

        if let Some(upscaling) = upscaling {
            constants.extend([
                ("ENABLE_UPSCALING", true.into()),
                (
                    "UPSCALE_USE_EDGE_DIRECTION",
                    upscaling.edge_direction.into(),
                ),
                (
                    "UPSCALE_EDGE_THRESHOLD",
                    (upscaling.edge_threshold / 255.0).into(),
                ),
                ("UPSCALE_EDGE_SHARPNESS", upscaling.edge_sharpness.into()),
            ]);
        };

        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: None,
            // Note: Layout cannot be inferred because of a bug with push constants
            layout: Some(&device.create_pipeline_layout(&PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[&bind_group_layout],
                push_constant_ranges: &[PushConstantRange {
                    stages: ShaderStages::VERTEX_FRAGMENT,
                    range: 0..PUSH_CONSTANTS_SIZE,
                }],
            })),
            vertex: VertexState {
                module: &shader_module,
                entry_point: None,
                compilation_options: PipelineCompilationOptions {
                    constants: &constants,
                    zero_initialize_workgroup_memory: false,
                },
                buffers: &[],
            },
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            // The nearer picture wins per pixel. Sorting each eye on its own flips which panel
            // is in front, so the two eyes disagree where the pictures cross.
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth24Plus,
                depth_write_enabled: true,
                depth_compare: wgpu::CompareFunction::Less,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: Default::default(),
            fragment: Some(FragmentState {
                module: &shader_module,
                entry_point: None,
                compilation_options: PipelineCompilationOptions {
                    constants: &constants,
                    zero_initialize_workgroup_memory: false,
                },
                targets: &[Some(ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let mut view_objects = vec![];
        let mut staging_textures_gl = vec![];
        let mut staging_init_encoder = device.create_command_encoder(&Default::default());
        for target_swapchain in &swapchain_textures {
            let staging_texture = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: staging_resolution.x,
                    height: staging_resolution.y,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                // The decoded picture is already gamma-encoded RGB. An sRGB staging texture
                // would encode it a second time in 8 bits and keep only 183 of 256 levels,
                // 31 of 64 in the brightest quarter. The stream pass reads it as stored.
                format: target_format.remove_srgb_suffix(),
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let staging_view = staging_texture.create_view(&TextureViewDescriptor::default());
            // Initialize through wgpu once, before raw GLES uploads. Otherwise its first
            // sampling operation lazily zeroes the texture and erases the first stereo pair.
            {
                let _clear_pass = staging_init_encoder.begin_render_pass(&RenderPassDescriptor {
                    label: Some("initialize stream staging"),
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: &staging_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: LoadOp::Clear(Color::BLACK),
                            store: StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            }

            let bind_group = device.create_bind_group(&BindGroupDescriptor {
                label: None,
                layout: &bind_group_layout,
                entries: &[
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(&staging_view),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Sampler(&sampler),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: foveation_buffer.as_entire_binding(),
                    },
                ],
            });

            let render_target = super::create_gl_swapchain(
                device,
                target_swapchain,
                target_view_resolution,
                target_format,
            );

            let depth = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("stream depth"),
                size: wgpu::Extent3d {
                    width: target_view_resolution.x,
                    height: target_view_resolution.y,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth24Plus,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let depth_view = depth.create_view(&TextureViewDescriptor::default());
            view_objects.push(ViewObjects {
                bind_group,
                render_target,
                depth_view,
                _depth: depth,
            });

            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            {
                let staging_texture_gl = unsafe {
                    staging_texture.as_hal::<wgpu::hal::api::Gles, _, _>(|tex| {
                        let wgpu::hal::gles::TextureInner::Texture { raw, .. } = tex.unwrap().inner
                        else {
                            panic!("invalid texture type");
                        };
                        raw
                    })
                };
                staging_textures_gl.push(staging_texture_gl);
            }
        }
        context
            .queue
            .submit(iter::once(staging_init_encoder.finish()));

        let staging_renderer = StagingRenderer::new(
            Rc::clone(&context),
            staging_textures_gl.try_into().unwrap(),
            staging_resolution,
            fix_limited_range,
            target_format != wgpu::TextureFormat::Rgba16Float,
        );

        let pointer_pipeline = pointer_pipeline(device, target_format);
        let menu_pipeline = menu_pipeline(device, target_format);
        let (label_pipeline, label_layout, label_bind_group, label_texture) =
            label_resources(device, &context.queue, target_format);
        Self {
            context,
            staging_renderer,
            pipeline,
            views_objects: view_objects.try_into().unwrap(),
            foveated_encoding,
            foveation_buffer,
            pointer_pipeline,
            menu_pipeline,
            label_pipeline,
            label_layout,
            label_bind_group: std::cell::RefCell::new(label_bind_group),
            label_texture: std::cell::RefCell::new(label_texture),
            label_lines: std::cell::RefCell::new(vec!["Duplicate Panel".to_string()]),
            last_foveation_center_shifts: Cell::new(None),
            has_staged_frame: Cell::new(false),
        }
    }

    /// Hide the staged stereo image until the next complete frame is uploaded.
    ///
    /// This only invalidates availability; it does not allocate or clear staging textures.
    /// Subsequent renders clear both output views black until a complete frame arrives.
    /// Replace the menu text. Each line is one row, top to bottom, matching `MenuQuad::label_span`.
    pub fn set_menu_labels(&self, lines: &[String]) {
        if lines.is_empty() || *self.label_lines.borrow() == lines {
            return;
        }
        let (pixels, width, height) = menu_label_atlas(lines);
        let device = &self.context.device;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("desktop menu labels"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.context.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&Default::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let bind_group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("desktop menu labels"),
            layout: &self.label_layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(&sampler),
                },
            ],
        });
        *self.label_bind_group.borrow_mut() = bind_group;
        *self.label_texture.borrow_mut() = texture;
        *self.label_lines.borrow_mut() = lines.to_vec();
    }

    pub fn reset_frame(&self) {
        self.has_staged_frame.set(false);
    }

    /// Runtime foveation centers must already be encoder-aligned. `None` uses the negotiated centers.
    /// Only complete stereo input is staged: both buffers for `per_eye`, or buffer 0 otherwise.
    /// Partial input and `[null; 2]` reuse the previous complete image without another upload.
    /// Repeated input must retain that image's input poses and foveation metadata.
    /// Until a complete image is staged (including after `reset_frame`), both views are black.
    /// `foveal_inset` is drawn only together with a complete image of the same frame.
    /// `panels` draws that same picture once per view. Depth keeps the nearer surface, in both
    /// eyes. An empty slice draws `input_view_params` once.
    ///
    /// # Safety
    /// Each non-null entry of `hardware_buffers` must point at an ANativeWindowBuffer.
    /// `per_eye` uses one buffer per eye. Otherwise buffer 0 is a side-by-side frame.
    pub fn render(
        &self,
        hardware_buffers: [*mut c_void; 2],
        per_eye: bool,
        foveal_inset: Option<FovealInset>,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        flashlight: [Option<FlashlightHole>; 2],
        foveation_center_shifts: Option<[Vec2; 2]>,
        transparent_background: bool,
        pointers: &[PointerRay],
        menu: &[MenuQuad],
        panels: &[StreamPanel],
    ) {
        if !hardware_buffers[0].is_null() && (!per_eye || !hardware_buffers[1].is_null()) {
            self.staging_renderer
                .render(hardware_buffers, per_eye, foveal_inset);
            self.has_staged_frame.set(true);
        }

        if let Some(config) = &self.foveated_encoding
            && self.last_foveation_center_shifts.get() != foveation_center_shifts
        {
            let center_shifts = foveation_center_shifts
                .unwrap_or_else(|| config.center_shifts.map(Vec2::from_array));
            let uniforms = foveated_encoding_data(config, center_shifts);
            self.context.queue.write_buffer(
                &self.foveation_buffer,
                0,
                &foveation_uniform_bytes(&uniforms),
            );
            self.last_foveation_center_shifts
                .set(foveation_center_shifts);
        }

        let mut encoder = self
            .context
            .device
            .create_command_encoder(&Default::default());

        for (view_idx, view_params) in view_params.iter().enumerate() {
            let color_view = &self.views_objects[view_idx].render_target
                [view_params.swapchain_index as usize];
            {
                let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: color_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: LoadOp::Clear(if transparent_background {
                                Color::TRANSPARENT
                            } else {
                                Color::BLACK
                            }),
                            store: StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &self.views_objects[view_idx].depth_view,
                        depth_ops: Some(wgpu::Operations {
                            load: LoadOp::Clear(1.0),
                            store: StoreOp::Discard,
                        }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });

                if !self.has_staged_frame.get() {
                    continue;
                }

                let picture_views = if panels.is_empty() {
                    vec![StreamPanel {
                        view: view_params.input_view_params,
                        uv: [0.0, 0.0, 1.0, 1.0],
                    }]
                } else {
                    panels.to_vec()
                };

                render_pass.set_pipeline(&self.pipeline);
                render_pass.set_push_constants(
                    ShaderStages::VERTEX_FRAGMENT,
                    VIEW_INDEX_CONST_OFFSET,
                    &(view_idx as u32).to_le_bytes(),
                );
                render_pass.set_bind_group(0, &self.views_objects[view_idx].bind_group, &[]);
                set_passthrough_push_constants(&mut render_pass, passthrough);
                set_flashlight_hole(&mut render_pass, flashlight[view_idx], passthrough);
                for picture in &picture_views {
                    set_uv_rect(&mut render_pass, picture.uv);
                    let transform =
                        reprojection_transform(picture.view, view_params.output_view_params);
                    let transform_bytes = transform
                        .to_cols_array()
                        .iter()
                        .flat_map(|v| v.to_le_bytes())
                        .collect::<Vec<u8>>();
                    render_pass.set_push_constants(
                        ShaderStages::VERTEX_FRAGMENT,
                        TRANSFORM_CONST_OFFSET,
                        &transform_bytes,
                    );
                    render_pass.draw(0..4, 0..1);
                }
            }

            if !self.has_staged_frame.get() || (menu.is_empty() && pointers.is_empty()) {
                continue;
            }

            let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: color_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if !menu.is_empty() {
                let label_bind = self.label_bind_group.borrow();
                for quad in menu {
                    if quad.label {
                        render_pass.set_pipeline(&self.label_pipeline);
                        render_pass.set_bind_group(0, &*label_bind, &[]);
                    } else {
                        render_pass.set_pipeline(&self.menu_pipeline);
                    }
                    draw_menu(&mut render_pass, &view_params.output_view_params, quad);
                }
            }
            if !pointers.is_empty() {
                render_pass.set_pipeline(&self.pointer_pipeline);
                for ray in pointers {
                    draw_pointer(
                        &mut render_pass,
                        &view_params.output_view_params,
                        ray,
                    );
                }
            }
        }

        self.context.queue.submit(iter::once(encoder.finish()));
    }
}

const LABEL_WIDTH: u32 = 512;
const LABEL_HEIGHT: u32 = 96;
const LABEL_FONT_PX: f32 = 40.0;

const LABEL_ROW_HEIGHT: u32 = 64;

fn menu_label_atlas(lines: &[String]) -> (Vec<u8>, u32, u32) {
    use glyph_brush_layout::{
        FontId, GlyphPositioner, HorizontalAlign, Layout, SectionGeometry, SectionText,
        VerticalAlign,
        ab_glyph::{Font, FontRef, ScaleFont},
    };

    let width = LABEL_WIDTH;
    let height = LABEL_ROW_HEIGHT * lines.len().max(1) as u32;
    let font =
        FontRef::try_from_slice(include_bytes!("../resources/Ubuntu-Medium.ttf")).unwrap();
    let mut buffer = vec![0u8; (width * height * 4) as usize];
    let scaled = font.as_scaled(LABEL_FONT_PX);
    for (index, line) in lines.iter().enumerate() {
        let glyphs = Layout::default()
            .h_align(HorizontalAlign::Center)
            .v_align(VerticalAlign::Center)
            .calculate_glyphs(
                &[&font],
                &SectionGeometry {
                    screen_position: (
                        width as f32 * 0.5,
                        index as f32 * LABEL_ROW_HEIGHT as f32 + LABEL_ROW_HEIGHT as f32 * 0.5,
                    ),
                    ..Default::default()
                },
                &[SectionText {
                    text: line,
                    scale: LABEL_FONT_PX.into(),
                    font_id: FontId(0),
                }],
            );
        for glyph in glyphs {
            let Some(outlined) = scaled.outline_glyph(glyph.glyph) else {
                continue;
            };
            let bounds = outlined.px_bounds();
            outlined.draw(|x, y, alpha| {
                let x = x as i32 + bounds.min.x as i32;
                let y = y as i32 + bounds.min.y as i32;
                if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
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

fn raster_duplicate_label() -> Vec<u8> {
    use glyph_brush_layout::{
        FontId, GlyphPositioner, HorizontalAlign, Layout, SectionGeometry, SectionText,
        VerticalAlign,
        ab_glyph::{Font, FontRef, ScaleFont},
    };

    let font =
        FontRef::try_from_slice(include_bytes!("../resources/Ubuntu-Medium.ttf")).unwrap();
    let glyphs = Layout::default()
        .h_align(HorizontalAlign::Center)
        .v_align(VerticalAlign::Center)
        .calculate_glyphs(
            &[&font],
            &SectionGeometry {
                screen_position: (LABEL_WIDTH as f32 * 0.5, LABEL_HEIGHT as f32 * 0.5),
                ..Default::default()
            },
            &[SectionText {
                text: "Duplicate Panel",
                scale: LABEL_FONT_PX.into(),
                font_id: FontId(0),
            }],
        );
    let scaled = font.as_scaled(LABEL_FONT_PX);
    let mut buffer = vec![0u8; (LABEL_WIDTH * LABEL_HEIGHT * 4) as usize];
    for glyph in glyphs {
        let Some(outlined) = scaled.outline_glyph(glyph.glyph) else {
            continue;
        };
        let bounds = outlined.px_bounds();
        outlined.draw(|x, y, alpha| {
            let x = x as i32 + bounds.min.x as i32;
            let y = y as i32 + bounds.min.y as i32;
            if x < 0 || y < 0 || x >= LABEL_WIDTH as i32 || y >= LABEL_HEIGHT as i32 {
                return;
            }
            let coord = ((y as u32 * LABEL_WIDTH + x as u32) * 4) as usize;
            let value = (alpha * 255.0) as u8;
            buffer[coord] = 255;
            buffer[coord + 1] = 255;
            buffer[coord + 2] = 255;
            buffer[coord + 3] = buffer[coord + 3].max(value);
        });
    }
    buffer
}

fn label_resources(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
) -> (
    RenderPipeline,
    wgpu::BindGroupLayout,
    BindGroup,
    wgpu::Texture,
) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("duplicate panel label"),
        size: wgpu::Extent3d {
            width: LABEL_WIDTH,
            height: LABEL_HEIGHT,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &raster_duplicate_label(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(LABEL_WIDTH * 4),
            rows_per_image: Some(LABEL_HEIGHT),
        },
        wgpu::Extent3d {
            width: LABEL_WIDTH,
            height: LABEL_HEIGHT,
            depth_or_array_layers: 1,
        },
    );
    let view = texture.create_view(&Default::default());
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("duplicate panel label"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
        label: Some("duplicate panel label"),
        entries: &[
            BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Texture {
                    sample_type: TextureSampleType::Float { filterable: true },
                    view_dimension: TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            BindGroupLayoutEntry {
                binding: 1,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Sampler(SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });
    let bind_group = device.create_bind_group(&BindGroupDescriptor {
        label: Some("duplicate panel label"),
        layout: &layout,
        entries: &[
            BindGroupEntry {
                binding: 0,
                resource: BindingResource::TextureView(&view),
            },
            BindGroupEntry {
                binding: 1,
                resource: BindingResource::Sampler(&sampler),
            },
        ],
    });
    let shader = device.create_shader_module(include_wgsl!("../resources/label.wgsl"));
    let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some("duplicate panel label"),
        layout: Some(&device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[PushConstantRange {
                stages: ShaderStages::VERTEX_FRAGMENT,
                range: 0..128,
            }],
        })),
        vertex: VertexState {
            module: &shader,
            entry_point: None,
            compilation_options: PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: PrimitiveState {
            topology: PrimitiveTopology::TriangleList,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(FragmentState {
            module: &shader,
            entry_point: None,
            compilation_options: PipelineCompilationOptions::default(),
            targets: &[Some(ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: ColorWrites::ALL,
            })],
        }),
        multiview: None,
        cache: None,
    });
    (pipeline, layout, bind_group, texture)
}

fn menu_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> RenderPipeline {
    let shader = device.create_shader_module(include_wgsl!("../resources/menu.wgsl"));
    device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some("desktop menu"),
        layout: Some(&device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[],
            push_constant_ranges: &[PushConstantRange {
                stages: ShaderStages::VERTEX_FRAGMENT,
                range: 0..128,
            }],
        })),
        vertex: VertexState {
            module: &shader,
            entry_point: None,
            compilation_options: PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: PrimitiveState {
            topology: PrimitiveTopology::TriangleList,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(FragmentState {
            module: &shader,
            entry_point: None,
            compilation_options: PipelineCompilationOptions::default(),
            targets: &[Some(ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: ColorWrites::ALL,
            })],
        }),
        multiview: None,
        cache: None,
    })
}

fn draw_menu(pass: &mut RenderPass, eye: &ViewParams, quad: &MenuQuad) {
    let view = Mat4::from_rotation_translation(eye.pose.orientation, eye.pose.position).inverse();
    let view_proj = super::projection_from_fov(eye.fov) * view;
    let mut bytes = Vec::with_capacity(128);
    bytes.extend(
        view_proj
            .to_cols_array()
            .iter()
            .flat_map(|value| value.to_le_bytes()),
    );
    for value in [quad.center.x, quad.center.y, quad.center.z, quad.label_span[0]] {
        bytes.extend(value.to_le_bytes());
    }
    for value in [quad.right.x, quad.right.y, quad.right.z, quad.label_span[1]] {
        bytes.extend(value.to_le_bytes());
    }
    for value in [quad.up.x, quad.up.y, quad.up.z, 0.0] {
        bytes.extend(value.to_le_bytes());
    }
    let alpha = quad.color[3];
    for value in [
        quad.color[0] * alpha,
        quad.color[1] * alpha,
        quad.color[2] * alpha,
        alpha,
    ] {
        bytes.extend(value.to_le_bytes());
    }
    pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, 0, &bytes);
    pass.draw(0..6, 0..1);
}

fn pointer_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> RenderPipeline {
    let shader = device.create_shader_module(include_wgsl!("../resources/pointer.wgsl"));
    device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some("desktop pointer"),
        layout: Some(&device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[],
            push_constant_ranges: &[PushConstantRange {
                stages: ShaderStages::VERTEX_FRAGMENT,
                range: 0..128,
            }],
        })),
        vertex: VertexState {
            module: &shader,
            entry_point: None,
            compilation_options: PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: PrimitiveState {
            topology: PrimitiveTopology::TriangleList,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(FragmentState {
            module: &shader,
            entry_point: None,
            compilation_options: PipelineCompilationOptions::default(),
            targets: &[Some(ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: ColorWrites::ALL,
            })],
        }),
        multiview: None,
        cache: None,
    })
}

const POINTER_RIBBON: u32 = 6;
const POINTER_RING: u32 = 16 * 6;

fn draw_pointer(pass: &mut RenderPass, eye: &ViewParams, ray: &PointerRay) {
    let view = Mat4::from_rotation_translation(eye.pose.orientation, eye.pose.position).inverse();
    let view_proj = super::projection_from_fov(eye.fov) * view;
    let mut bytes = Vec::with_capacity(128);
    bytes.extend(
        view_proj
            .to_cols_array()
            .iter()
            .flat_map(|value| value.to_le_bytes()),
    );
    let half_width = if ray.pressed { 0.0045 } else { 0.0025 };
    for value in [ray.origin.x, ray.origin.y, ray.origin.z, half_width] {
        bytes.extend(value.to_le_bytes());
    }
    for value in [ray.end.x, ray.end.y, ray.end.z, 0.0] {
        bytes.extend(value.to_le_bytes());
    }
    let eye_pos = eye.pose.position;
    for value in [eye_pos.x, eye_pos.y, eye_pos.z, 1.0] {
        bytes.extend(value.to_le_bytes());
    }
    let color = if ray.pressed && ray.right {
        [1.0, 0.45, 0.1, 1.0]
    } else if ray.pressed {
        [0.3, 0.85, 1.0, 1.0]
    } else {
        [1.0, 1.0, 1.0, 0.92]
    };
    let color: [f32; 4] = [
        color[0] * color[3],
        color[1] * color[3],
        color[2] * color[3],
        color[3],
    ];
    for value in color {
        bytes.extend(value.to_le_bytes());
    }
    pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, 0, &bytes);
    let count = if ray.hit {
        POINTER_RIBBON + POINTER_RING
    } else {
        POINTER_RIBBON
    };
    pass.draw(0..count, 0..1);
}

fn reprojection_transform(input: ViewParams, output: ViewParams) -> Mat4 {
    let input_fov = input.fov;
    let tanl = f32::tan(input_fov.left);
    let tanr = f32::tan(input_fov.right);
    let tanu = f32::tan(input_fov.up);
    let tand = f32::tan(input_fov.down);

    let width = tanr - tanl;
    let height = tanu - tand;

    let output_mat4 =
        Mat4::from_translation(output.pose.position) * Mat4::from_quat(output.pose.orientation);
    let input_mat4 =
        Mat4::from_translation(input.pose.position) * Mat4::from_quat(input.pose.orientation);

    // The image is at z = -1.0, so we use tangents for the size.
    let model_mat =
        Mat4::from_translation(Vec3 {
            x: 0.0,
            y: 0.0,
            z: -STREAM_QUAD_DEPTH * 0.5,
        }) * Mat4::from_scale(Vec3::new(
            STREAM_QUAD_DEPTH,
            STREAM_QUAD_DEPTH,
            STREAM_QUAD_DEPTH * 0.5,
        )) * Mat4::from_translation(Vec3::new(width / 2.0 + tanl, height / 2.0 + tand, -1.0))
            * Mat4::from_scale(Vec3::new(width, height, 1.));
    let view_mat = output_mat4.inverse() * input_mat4;
    let proj_mat = super::projection_from_fov(output.fov);
    proj_mat * view_mat * model_mat
}

fn set_uv_rect(render_pass: &mut RenderPass, uv: [f32; 4]) {
    for (index, value) in uv.into_iter().enumerate() {
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            CK_CHANNEL2_CONST_OFFSET + index as u32 * FLOAT_SIZE,
            &value.to_le_bytes(),
        );
    }
}

fn set_flashlight_hole(
    render_pass: &mut RenderPass,
    hole: Option<FlashlightHole>,
    passthrough: Option<&PassthroughMode>,
) {
    let Some(hole) = hole else {
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            FLASHLIGHT_FLAG_OFFSET,
            &0u32.to_le_bytes(),
        );
        return;
    };
    // The hole reuses the chroma-key channel, so this draw cannot also chroma-key.
    render_pass.set_push_constants(
        ShaderStages::VERTEX_FRAGMENT,
        PASSTHROUGH_MODE_OFFSET,
        &0u32.to_le_bytes(),
    );
    let alpha = match passthrough {
        Some(PassthroughMode::Blend { threshold, .. }) => 1.0 - threshold,
        _ => 1.0,
    };
    render_pass.set_push_constants(
        ShaderStages::VERTEX_FRAGMENT,
        ALPHA_CONST_OFFSET,
        &alpha.to_le_bytes(),
    );
    render_pass.set_push_constants(
        ShaderStages::VERTEX_FRAGMENT,
        FLASHLIGHT_FLAG_OFFSET,
        &1u32.to_le_bytes(),
    );
    let packed = Vec4::new(
        hole.center_px.x,
        hole.center_px.y,
        hole.radius_px,
        hole.feather_px,
    );
    render_pass.set_push_constants(
        ShaderStages::VERTEX_FRAGMENT,
        CK_CHANNEL0_CONST_OFFSET,
        &packed.x.to_le_bytes(),
    );
    render_pass.set_push_constants(
        ShaderStages::VERTEX_FRAGMENT,
        CK_CHANNEL0_CONST_OFFSET + FLOAT_SIZE,
        &packed.y.to_le_bytes(),
    );
    render_pass.set_push_constants(
        ShaderStages::VERTEX_FRAGMENT,
        CK_CHANNEL0_CONST_OFFSET + 2 * FLOAT_SIZE,
        &packed.z.to_le_bytes(),
    );
    render_pass.set_push_constants(
        ShaderStages::VERTEX_FRAGMENT,
        CK_CHANNEL0_CONST_OFFSET + 3 * FLOAT_SIZE,
        &packed.w.to_le_bytes(),
    );
}

fn set_passthrough_push_constants(render_pass: &mut RenderPass, config: Option<&PassthroughMode>) {
    const DEG_TO_NORM: f32 = 1. / 360.;

    fn set_u32(render_pass: &mut RenderPass, offset: u32, value: u32) {
        render_pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, offset, &value.to_le_bytes());
    }

    fn set_float(render_pass: &mut RenderPass, offset: u32, value: f32) {
        render_pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, offset, &value.to_le_bytes());
    }

    fn set_vec4(render_pass: &mut RenderPass, offset: u32, value: Vec4) {
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            offset,
            &value.x.to_le_bytes(),
        );
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            offset + FLOAT_SIZE,
            &value.y.to_le_bytes(),
        );
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            offset + 2 * FLOAT_SIZE,
            &value.z.to_le_bytes(),
        );
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            offset + 3 * FLOAT_SIZE,
            &value.w.to_le_bytes(),
        );
    }

    match config {
        None => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 0);
            set_float(render_pass, ALPHA_CONST_OFFSET, 1.);
            set_uv_rect(render_pass, [0.0, 0.0, 1.0, 1.0]);
        }
        Some(PassthroughMode::Blend { threshold, .. }) => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 0);
            set_float(render_pass, ALPHA_CONST_OFFSET, 1. - threshold);
            set_uv_rect(render_pass, [0.0, 0.0, 1.0, 1.0]);
        }
        Some(PassthroughMode::RgbChromaKey(config)) => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 1);

            let norm = |v| v as f32 / 255.;

            let red = norm(config.red);
            let green = norm(config.green);
            let blue = norm(config.blue);

            let thresh = norm(config.distance_threshold);

            let up_feather = 1. + config.feathering;
            let down_feather = 1. - config.feathering;

            let range_vec =
                thresh * Vec4::new(-up_feather, -down_feather, down_feather, up_feather);

            set_vec4(render_pass, CK_CHANNEL0_CONST_OFFSET, red + range_vec);
            set_vec4(render_pass, CK_CHANNEL1_CONST_OFFSET, green + range_vec);
            set_vec4(render_pass, CK_CHANNEL2_CONST_OFFSET, blue + range_vec);
        }
        Some(PassthroughMode::HsvChromaKey(config)) => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 2);

            set_vec4(
                render_pass,
                CK_CHANNEL0_CONST_OFFSET,
                Vec4::new(
                    config.hue_start_max_deg,
                    config.hue_start_min_deg,
                    config.hue_end_min_deg,
                    config.hue_end_max_deg,
                ) * DEG_TO_NORM,
            );

            set_vec4(
                render_pass,
                CK_CHANNEL1_CONST_OFFSET,
                Vec4::new(
                    config.saturation_start_max,
                    config.saturation_start_min,
                    config.saturation_end_min,
                    config.saturation_end_max,
                ),
            );

            set_vec4(
                render_pass,
                CK_CHANNEL2_CONST_OFFSET,
                Vec4::new(
                    config.value_start_max,
                    config.value_start_min,
                    config.value_end_min,
                    config.value_end_max,
                ),
            );
        }
    }
}

fn foveated_encoding_data(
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

#[cfg(test)]
mod tests {
    use super::*;
    use balvr_common::glam::Quat;

    #[test]
    fn pointer_shader_builds() {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let Some(adapter) = instance
            .enumerate_adapters(wgpu::Backends::all())
            .into_iter()
            .next()
        else {
            return;
        };
        let (device, _queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: None,
                required_features: wgpu::Features::PUSH_CONSTANTS,
                required_limits: wgpu::Limits {
                    max_push_constant_size: crate::MAX_PUSH_CONSTANTS_SIZE,
                    ..adapter.limits()
                },
                memory_hints: wgpu::MemoryHints::Performance,
                trace: wgpu::Trace::Off,
            },
        ))
        .expect("device");
        let _pipeline = pointer_pipeline(&device, wgpu::TextureFormat::Rgba8Unorm);
        let _menu = menu_pipeline(&device, wgpu::TextureFormat::Rgba8Unorm);
        let (_label, _layout, _group, _texture) =
            label_resources(&device, &_queue, wgpu::TextureFormat::Rgba8Unorm);
    }

    #[test]
    fn duplicate_label_has_ink() {
        let pixels = raster_duplicate_label();
        assert!(pixels.chunks(4).any(|pixel| pixel[3] > 200));
    }

    #[test]
    fn panel_center_is_in_front_of_a_viewer_looking_the_same_way() {
        let panel = Pose {
            orientation: Quat::IDENTITY,
            position: Vec3::ZERO,
        };
        let input = view_params_for_panel(panel, 0.8, 0.45);
        let eye = ViewParams {
            pose: Pose {
                orientation: Quat::IDENTITY,
                position: Vec3::new(0.0, 0.0, 1.2),
            },
            fov: Fov {
                left: -0.8,
                right: 0.8,
                up: 0.8,
                down: -0.8,
            },
        };
        let transform = reprojection_transform(input, eye);
        let center = transform * Vec4::new(0.0, 0.0, 0.0, 1.0);
        let center_ndc = center.truncate() / center.w;
        assert!(center_ndc.x.abs() < 1e-3, "{center_ndc:?}");
        assert!(center_ndc.y.abs() < 1e-3, "{center_ndc:?}");

        let corner = transform * Vec4::new(0.5, 0.5, 0.0, 1.0);
        let corner_ndc = corner.truncate() / corner.w;
        assert!(
            (0.05..0.5).contains(&corner_ndc.x.abs()) && (0.05..0.5).contains(&corner_ndc.y.abs()),
            "{corner_ndc:?}"
        );
    }

    #[test]
    fn the_reprojected_quad_stays_on_the_panel_after_it_is_pushed_and_scaled() {
        let eye = ViewParams {
            pose: Pose {
                orientation: Quat::from_rotation_y(0.4),
                position: Vec3::new(0.03, 1.65, 0.05),
            },
            fov: Fov {
                left: -0.9,
                right: 1.1,
                up: 1.0,
                down: -0.95,
            },
        };
        let view = Mat4::from_rotation_translation(eye.pose.orientation, eye.pose.position).inverse();
        let view_proj = super::super::projection_from_fov(eye.fov) * view;
        let inv = view_proj.inverse();
        for (distance, width, height) in [
            (1.35_f32, 1.28_f32, 0.72_f32),
            (8.0, 12.0, 6.75),
            (0.25, 12.0, 6.75),
            (0.25, 1.28, 0.72),
        ] {
            let panel = Pose {
                orientation: Quat::from_rotation_y(-0.7),
                position: Vec3::new(0.1, 1.5, -distance),
            };
            let transform = reprojection_transform(view_params_for_panel(panel, width, height), eye);
            for (lx, ly) in [(0.0, 0.0), (0.5, 0.5), (-0.5, 0.5), (0.5, -0.5), (-0.5, -0.5)] {
                let clip = transform * Vec4::new(lx, ly, 0.0, 1.0);
                let world_h = inv * clip;
                let world = world_h.truncate() / world_h.w;
                let expected = panel.position
                    + panel.orientation * Vec3::new(lx * width, ly * height, 0.0);
                let err = (world - expected).length();
                assert!(
                    err < 1e-3,
                    "distance {distance} size {width}x{height} corner {lx},{ly} err {err} m"
                );
            }
        }
    }

    #[test]
    fn a_slightly_unnormalized_panel_orientation_does_not_move_the_picture() {
        // Composing poses every frame leaves the quaternion a little off unit length. The
        // camera sits STREAM_QUAD_DEPTH behind the panel, so that error must not reach it.
        let eye = ViewParams {
            pose: Pose {
                orientation: Quat::IDENTITY,
                position: Vec3::new(0.0, 1.6, 0.0),
            },
            fov: Fov {
                left: -0.9,
                right: 0.9,
                up: 0.9,
                down: -0.9,
            },
        };
        let view = Mat4::from_rotation_translation(eye.pose.orientation, eye.pose.position).inverse();
        let inv = (super::super::projection_from_fov(eye.fov) * view).inverse();
        let panel = Pose {
            orientation: Quat::from_rotation_y(0.3) * (1.0 + 1e-4),
            position: Vec3::new(0.0, 1.5, -1.0),
        };
        let transform = reprojection_transform(view_params_for_panel(panel, 1.28, 0.72), eye);
        let clip = transform * Vec4::new(0.0, 0.0, 0.0, 1.0);
        let world_h = inv * clip;
        let err = (world_h.truncate() / world_h.w - panel.position).length();
        assert!(err < 1e-3, "err {err} m");
    }
}
