//! Desktop sessions: decoded pictures copied into the quad layers' swapchains, and the overlay
//! with the panel menus and controller rays.

use super::{
    GraphicsContext, ck,
    staging::{create_program, picture_fragment_shader, picture_scale},
};
use crate::GL_TEXTURE_EXTERNAL_OES;
use balvr_common::{
    Fov, Pose, ViewParams,
    glam::{Mat4, UVec2, Vec3},
};
use glow::{self as gl, HasContext};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    iter,
    num::NonZeroU32,
    rc::Rc,
};
use wgpu::{
    BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, BlendState, Color, ColorTargetState,
    ColorWrites, Device, FragmentState, LoadOp, PipelineCompilationOptions,
    PipelineLayoutDescriptor, PrimitiveState, PrimitiveTopology, PushConstantRange, Queue,
    RenderPass, RenderPassColorAttachment, RenderPassDescriptor, RenderPipeline,
    RenderPipelineDescriptor, SamplerBindingType, ShaderStages, StoreOp, Texture, TextureFormat,
    TextureSampleType, TextureView, TextureViewDimension, VertexState, include_wgsl,
};

/// A flat rectangle in the room, such as a dimmed desktop or a menu control.
#[derive(Clone, Copy, Debug)]
pub struct MenuQuad {
    pub center: Vec3,
    /// Center to the right edge.
    pub right: Vec3,
    /// Center to the top edge.
    pub up: Vec3,
    /// Rounded fill corner radius in meters. Ignored for labels.
    pub corner_radius: f32,
    /// Straight alpha. Drawing premultiplies it.
    pub color: [f32; 4],
    /// Draw text from the label atlas in this color instead of a flat fill.
    pub label: bool,
    /// Top and bottom of this line in the label atlas. Ignored unless `label`.
    pub label_span: [f32; 2],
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

/// The GL textures of one stream's swapchain, each with a framebuffer to copy pictures into.
pub struct DesktopPictureTarget {
    context: Rc<GraphicsContext>,
    textures: Vec<gl::Texture>,
    framebuffers: Vec<gl::Framebuffer>,
    size: UVec2,
    /// The textures have a full mip chain, rebuilt after every copy.
    mipmapped: bool,
}

impl DesktopPictureTarget {
    /// `textures` are the swapchain's GL images, `size` pixels with level 0 the picture.
    pub fn new(
        context: Rc<GraphicsContext>,
        textures: &[u32],
        size: UVec2,
        mipmapped: bool,
    ) -> Self {
        let gl = &context.gl_context;
        context.make_current();

        let textures = textures
            .iter()
            .map(|&texture| gl::NativeTexture(NonZeroU32::new(texture).unwrap()))
            .collect::<Vec<_>>();
        let framebuffers = textures
            .iter()
            .map(|&texture| unsafe {
                let framebuffer = ck!(gl.create_framebuffer().unwrap());
                ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(framebuffer)));
                ck!(gl.framebuffer_texture_2d(
                    gl::DRAW_FRAMEBUFFER,
                    gl::COLOR_ATTACHMENT0,
                    gl::TEXTURE_2D,
                    Some(texture),
                    0,
                ));
                framebuffer
            })
            .collect();
        unsafe { ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None)) };

        Self {
            context,
            textures,
            framebuffers,
            size,
            mipmapped,
        }
    }
}

impl Drop for DesktopPictureTarget {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();

        unsafe {
            for framebuffer in &self.framebuffers {
                ck!(gl.delete_framebuffer(*framebuffer));
            }
        }
    }
}

/// Copies decoded desktop pictures into swapchain images, upright for OpenXR, converted like the
/// VR stream's staging and stream passes so the colors match.
pub struct DesktopPictureBlitter {
    context: Rc<GraphicsContext>,
    program: gl::Program,
    picture_scale_uloc: gl::UniformLocation,
    surface_texture: gl::Texture,
    logged_padded_buffer: Cell<Option<UVec2>>,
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
        let gl = &context.gl_context;
        context.make_current();

        let mut defines = Vec::new();
        if srgb_correction {
            defines.push("SRGB_TO_LINEAR".to_owned());
        }
        if encoding_gamma != 0.0 {
            defines.push(format!("ENCODING_GAMMA {encoding_gamma:?}"));
        }
        let program = create_program(
            gl,
            include_str!("../resources/desktop_blit_vertex.glsl"),
            &picture_fragment_shader(gl, "The desktop copy", fix_limited_range, &defines),
        );

        unsafe {
            // This is an external surface and storage should not be initialized
            let surface_texture = ck!(gl.create_texture().unwrap());
            let picture_scale_uloc =
                ck!(gl.get_uniform_location(program, "picture_scale")).unwrap();

            Self {
                context,
                program,
                picture_scale_uloc,
                surface_texture,
                logged_padded_buffer: Cell::new(None),
            }
        }
    }

    /// Copies `buffer` into image `index` of `target` and rebuilds that image's mip chain.
    ///
    /// # Safety
    /// `buffer` must be a decoded AHardwareBuffer holding a picture of `target`'s size.
    pub unsafe fn blit(&self, buffer: *mut c_void, target: &DesktopPictureTarget, index: usize) {
        let gl = &self.context.gl_context;
        self.context.make_current();

        let size = target.size.as_ivec2();
        let picture_scale =
            unsafe { picture_scale(buffer, target.size, &self.logged_padded_buffer) };
        unsafe {
            self.context
                .render_ahardwarebuffer_using_texture(buffer, self.surface_texture, || {
                    ck!(gl.use_program(Some(self.program)));
                    ck!(gl.bind_framebuffer(
                        gl::DRAW_FRAMEBUFFER,
                        Some(target.framebuffers[index])
                    ));
                    ck!(gl.viewport(0, 0, size.x, size.y));
                    ck!(gl.disable(gl::SCISSOR_TEST));
                    ck!(gl.disable(gl::STENCIL_TEST));
                    ck!(gl.disable(gl::DEPTH_TEST));
                    ck!(gl.disable(gl::BLEND));
                    ck!(gl.active_texture(gl::TEXTURE0));
                    ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(self.surface_texture)));
                    ck!(gl.bind_sampler(0, None));
                    ck!(gl.uniform_2_f32(
                        Some(&self.picture_scale_uloc),
                        picture_scale.x,
                        picture_scale.y
                    ));
                    ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                });

            if target.mipmapped {
                ck!(gl.active_texture(gl::TEXTURE0));
                ck!(gl.bind_texture(gl::TEXTURE_2D, Some(target.textures[index])));
                ck!(gl.generate_mipmap(gl::TEXTURE_2D));
                ck!(gl.bind_texture(gl::TEXTURE_2D, None));
            }
            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None));
        }
    }
}

impl Drop for DesktopPictureBlitter {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();

        unsafe {
            ck!(gl.delete_program(self.program));
            ck!(gl.delete_texture(self.surface_texture));
        }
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

pub struct DesktopOverlayView {
    pub swapchain_index: u32,
    pub view_params: ViewParams,
}

/// Draws controller rays into a transparent projection layer, and the panel menu into its own
/// swapchain. The swapchains get straight alpha: Pico composites a premultiplied layer as if it
/// were straight.
pub struct DesktopOverlayRenderer {
    context: Rc<GraphicsContext>,
    format: TextureFormat,
    render_targets: [Vec<TextureView>; 2],
    /// Premultiplied drawing target for the eye overlay, resolved to straight alpha.
    premultiplied_view: TextureView,
    resolve_pipeline: RenderPipeline,
    resolve_layout: BindGroupLayout,
    resolve_bind_group: BindGroup,
    pointer_pipeline: RenderPipeline,
    menu_pipeline: RenderPipeline,
    label_pipeline: RenderPipeline,
    label_layout: BindGroupLayout,
    label_bind_group: RefCell<BindGroup>,
    label_lines: RefCell<Vec<String>>,
    /// Menu texture views, recreated when the panel's pixel size changes.
    menu_views: RefCell<Option<MenuViews>>,
}

struct MenuViews {
    targets: Vec<TextureView>,
    paint_view: TextureView,
    bind_group: BindGroup,
}

impl DesktopOverlayRenderer {
    pub fn new(
        context: Rc<GraphicsContext>,
        view_resolution: UVec2,
        swapchain_textures: [Vec<u32>; 2],
        target_format: u32,
    ) -> Self {
        let device = &context.device;
        let target_format = super::gl_format_to_wgpu(target_format);

        let render_targets = swapchain_textures.map(|textures| {
            super::create_gl_swapchain(device, &textures, view_resolution, target_format)
        });

        let premultiplied = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("desktop overlay"),
            size: wgpu::Extent3d {
                width: view_resolution.x,
                height: view_resolution.y,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let premultiplied_view = premultiplied.create_view(&Default::default());
        let (resolve_pipeline, resolve_layout) = resolve_pipeline(device, target_format);
        let resolve_bind_group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("desktop overlay resolve"),
            layout: &resolve_layout,
            entries: &[BindGroupEntry {
                binding: 0,
                resource: BindingResource::TextureView(&premultiplied_view),
            }],
        });

        let label_layout = label_layout(device);
        let label_lines = vec!["Duplicate Panel".to_owned()];
        let label_bind_group = label_bind_group(device, &context.queue, &label_layout, &label_lines);

        let pointer_pipeline = pointer_pipeline(device, target_format);
        let menu_pipeline = menu_pipeline(device, target_format);
        let label_pipeline = label_pipeline(device, &label_layout, target_format);
        Self {
            context,
            format: target_format,
            render_targets,
            premultiplied_view,
            resolve_pipeline,
            resolve_layout,
            resolve_bind_group,
            pointer_pipeline,
            menu_pipeline,
            label_pipeline,
            label_layout,
            label_bind_group: RefCell::new(label_bind_group),
            label_lines: RefCell::new(label_lines),
            menu_views: RefCell::new(None),
        }
    }

    /// Replace the menu text. Each line is one row, top to bottom, matching `MenuQuad::label_span`.
    pub fn set_menu_labels(&self, lines: &[String]) {
        if lines.is_empty() || *self.label_lines.borrow() == lines {
            return;
        }
        *self.label_bind_group.borrow_mut() = label_bind_group(
            &self.context.device,
            &self.context.queue,
            &self.label_layout,
            lines,
        );
        *self.label_lines.borrow_mut() = lines.to_vec();
    }

    /// Points menu rendering at `gl_textures`, each `resolution` pixels.
    pub fn set_menu_swapchain(&self, gl_textures: &[u32], resolution: UVec2) {
        if resolution.x == 0 || resolution.y == 0 || gl_textures.is_empty() {
            return;
        }
        let device = &self.context.device;
        let targets = super::create_gl_swapchain(device, gl_textures, resolution, self.format);
        let paint = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("desktop menu"),
            size: wgpu::Extent3d {
                width: resolution.x,
                height: resolution.y,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let paint_view = paint.create_view(&Default::default());
        let bind_group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("desktop menu resolve"),
            layout: &self.resolve_layout,
            entries: &[BindGroupEntry {
                binding: 0,
                resource: BindingResource::TextureView(&paint_view),
            }],
        });
        *self.menu_views.borrow_mut() = Some(MenuViews {
            targets,
            paint_view,
            bind_group,
        });
    }

    /// Draws `menu` so `view` fills swapchain image `image_index`.
    pub fn render_menu(&self, image_index: u32, view: &ViewParams, menu: &[MenuQuad]) {
        let framed = self.menu_views.borrow();
        let Some(framed) = framed.as_ref() else {
            return;
        };
        let Some(target) = framed.targets.get(image_index as usize) else {
            return;
        };
        if menu.is_empty() {
            return;
        }

        let mut encoder = self
            .context
            .device
            .create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("desktop menu"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &framed.paint_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: LoadOp::Clear(Color::TRANSPARENT),
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            let label_bind_group = self.label_bind_group.borrow();
            for quad in menu {
                if quad.label {
                    pass.set_pipeline(&self.label_pipeline);
                    pass.set_bind_group(0, &*label_bind_group, &[]);
                } else {
                    pass.set_pipeline(&self.menu_pipeline);
                }
                draw_menu(&mut pass, view, quad);
            }
        }
        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("desktop menu resolve"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: LoadOp::Clear(Color::TRANSPARENT),
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.resolve_pipeline);
            pass.set_bind_group(0, &framed.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.context.queue.submit(iter::once(encoder.finish()));
    }

    /// Draws `menu` and then `pointers` over a transparent background in each eye.
    pub fn render(
        &self,
        views: [DesktopOverlayView; 2],
        menu: &[MenuQuad],
        pointers: &[PointerRay],
    ) {
        let mut encoder = self
            .context
            .device
            .create_command_encoder(&Default::default());

        for (view_idx, view) in views.iter().enumerate() {
            {
                let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                    label: Some("desktop overlay"),
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: &self.premultiplied_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: LoadOp::Clear(Color::TRANSPARENT),
                            store: StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                if !menu.is_empty() {
                    let label_bind_group = self.label_bind_group.borrow();
                    for quad in menu {
                        if quad.label {
                            pass.set_pipeline(&self.label_pipeline);
                            pass.set_bind_group(0, &*label_bind_group, &[]);
                        } else {
                            pass.set_pipeline(&self.menu_pipeline);
                        }
                        draw_menu(&mut pass, &view.view_params, quad);
                    }
                }
                if !pointers.is_empty() {
                    pass.set_pipeline(&self.pointer_pipeline);
                    for ray in pointers {
                        draw_pointer(&mut pass, &view.view_params, ray);
                    }
                }
            }

            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("desktop overlay resolve"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &self.render_targets[view_idx][view.swapchain_index as usize],
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: LoadOp::Clear(Color::TRANSPARENT),
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.resolve_pipeline);
            pass.set_bind_group(0, &self.resolve_bind_group, &[]);
            pass.draw(0..3, 0..1);
        }

        self.context.queue.submit(iter::once(encoder.finish()));
    }
}

const LABEL_WIDTH: u32 = 640;
const LABEL_ROW_HEIGHT: u32 = 80;
const LABEL_FONT_PX: f32 = 28.0;
const LABEL_INSET: f32 = 24.0;

fn menu_label_atlas(lines: &[String]) -> (Vec<u8>, u32, u32) {
    use glyph_brush_layout::ab_glyph::{Font, FontRef, Glyph, ScaleFont, point};

    let width = LABEL_WIDTH;
    let height = LABEL_ROW_HEIGHT * lines.len().max(1) as u32;
    let font =
        FontRef::try_from_slice(include_bytes!("../resources/Ubuntu-Medium.ttf")).unwrap();
    let mut buffer = vec![0u8; (width * height * 4) as usize];
    let scaled = font.as_scaled(LABEL_FONT_PX);
    let available_width = width as f32 - LABEL_INSET * 2.0;
    let ellipsis = scaled.glyph_id('…');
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
            if advance + scaled.kern(id, ellipsis) + scaled.h_advance(ellipsis)
                <= available_width
            {
                ellipsis_end = offset + ch.len_utf8();
            }
            previous = Some(id);
        }
        if advance > available_width {
            text.truncate(ellipsis_end);
            text.push('…');
        }

        let row_top = index as u32 * LABEL_ROW_HEIGHT;
        let row_bottom = row_top + LABEL_ROW_HEIGHT;
        let baseline = row_top as f32
            + (LABEL_ROW_HEIGHT as f32 - scaled.height()) * 0.5
            + scaled.ascent();
        let mut x = LABEL_INSET;
        let mut previous = None;
        for ch in text.chars() {
            let id = scaled.glyph_id(ch);
            x += previous.map_or(0.0, |prev| scaled.kern(prev, id));
            let glyph = Glyph {
                id,
                scale: LABEL_FONT_PX.into(),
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
                if x < LABEL_INSET as i32
                    || x >= width as i32 - LABEL_INSET as i32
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

fn label_layout(device: &Device) -> BindGroupLayout {
    device.create_bind_group_layout(&BindGroupLayoutDescriptor {
        label: Some("desktop menu labels"),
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
    })
}

/// The label atlas for `lines`, bound for the label pipeline. The bind group keeps the texture.
fn label_bind_group(
    device: &Device,
    queue: &Queue,
    layout: &BindGroupLayout,
    lines: &[String],
) -> BindGroup {
    let (pixels, width, height) = menu_label_atlas(lines);
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture: Texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("desktop menu labels"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: TextureFormat::Rgba8Unorm,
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
        &pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        size,
    );
    let view = texture.create_view(&Default::default());
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("desktop menu labels"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    device.create_bind_group(&BindGroupDescriptor {
        label: Some("desktop menu labels"),
        layout,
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
    })
}

/// A pipeline drawing one shape from 128 bytes of push constants, premultiplied over the target.
fn overlay_pipeline(
    device: &Device,
    label: &str,
    shader: wgpu::ShaderModuleDescriptor<'_>,
    bind_group_layouts: &[&BindGroupLayout],
    format: TextureFormat,
) -> RenderPipeline {
    let shader = device.create_shader_module(shader);
    device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts,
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
                blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: ColorWrites::ALL,
            })],
        }),
        multiview: None,
        cache: None,
    })
}

fn label_pipeline(device: &Device, layout: &BindGroupLayout, format: TextureFormat) -> RenderPipeline {
    overlay_pipeline(
        device,
        "desktop menu label",
        include_wgsl!("../resources/label.wgsl"),
        &[layout],
        format,
    )
}

fn menu_pipeline(device: &Device, format: TextureFormat) -> RenderPipeline {
    overlay_pipeline(
        device,
        "desktop menu",
        include_wgsl!("../resources/menu.wgsl"),
        &[],
        format,
    )
}

fn pointer_pipeline(device: &Device, format: TextureFormat) -> RenderPipeline {
    overlay_pipeline(
        device,
        "desktop pointer",
        include_wgsl!("../resources/pointer.wgsl"),
        &[],
        format,
    )
}

fn resolve_pipeline(device: &Device, format: TextureFormat) -> (RenderPipeline, BindGroupLayout) {
    let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
        label: Some("desktop overlay resolve"),
        entries: &[BindGroupLayoutEntry {
            binding: 0,
            visibility: ShaderStages::FRAGMENT,
            ty: BindingType::Texture {
                sample_type: TextureSampleType::Float { filterable: false },
                view_dimension: TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        }],
    });
    let shader =
        device.create_shader_module(include_wgsl!("../resources/desktop_overlay_resolve.wgsl"));
    let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some("desktop overlay resolve"),
        layout: Some(&device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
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
                blend: None,
                write_mask: ColorWrites::ALL,
            })],
        }),
        multiview: None,
        cache: None,
    });
    (pipeline, layout)
}

fn view_projection(eye: &ViewParams) -> Mat4 {
    let view = Mat4::from_rotation_translation(eye.pose.orientation, eye.pose.position).inverse();
    super::projection_from_fov(eye.fov) * view
}

fn draw_menu(pass: &mut RenderPass, eye: &ViewParams, quad: &MenuQuad) {
    let mut bytes = [0u8; 128];
    let alpha = quad.color[3];
    let values = view_projection(eye).to_cols_array().into_iter().chain([
        quad.center.x, quad.center.y, quad.center.z, quad.label_span[0],
        quad.right.x, quad.right.y, quad.right.z, quad.label_span[1],
        quad.up.x, quad.up.y, quad.up.z, quad.corner_radius,
        quad.color[0] * alpha, quad.color[1] * alpha, quad.color[2] * alpha, alpha,
    ]);
    for (dest, value) in bytes.chunks_exact_mut(4).zip(values) {
        dest.copy_from_slice(&value.to_le_bytes());
    }
    pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, 0, &bytes);
    pass.draw(0..6, 0..1);
}

const POINTER_RIBBON: u32 = 6;
const POINTER_RING: u32 = 16 * 6;

fn draw_pointer(pass: &mut RenderPass, eye: &ViewParams, ray: &PointerRay) {
    let half_width = if ray.pressed { 0.0045 } else { 0.0025 };
    let eye_pos = eye.pose.position;
    let color = if ray.pressed && ray.right {
        [1.0, 0.45, 0.1, 1.0]
    } else if ray.pressed {
        [0.3, 0.85, 1.0, 1.0]
    } else {
        [1.0, 1.0, 1.0, 0.92]
    };
    let mut bytes = [0u8; 128];
    let values = view_projection(eye).to_cols_array().into_iter().chain([
        ray.origin.x, ray.origin.y, ray.origin.z, half_width,
        ray.end.x, ray.end.y, ray.end.z, 0.0,
        eye_pos.x, eye_pos.y, eye_pos.z, 1.0,
        color[0] * color[3], color[1] * color[3], color[2] * color[3], color[3],
    ]);
    for (dest, value) in bytes.chunks_exact_mut(4).zip(values) {
        dest.copy_from_slice(&value.to_le_bytes());
    }
    pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, 0, &bytes);
    let count = if ray.hit {
        POINTER_RIBBON + POINTER_RING
    } else {
        POINTER_RIBBON
    };
    pass.draw(0..count, 0..1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_shaders_build() {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let Some(adapter) = instance
            .enumerate_adapters(wgpu::Backends::all())
            .into_iter()
            .next()
        else {
            return;
        };
        let (device, queue) = pollster::block_on(adapter.request_device(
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
        let format = TextureFormat::Rgba8UnormSrgb;
        let _pointer = pointer_pipeline(&device, format);
        let _menu = menu_pipeline(&device, format);
        let layout = label_layout(&device);
        let _label = label_pipeline(&device, &layout, format);
        let _labels = label_bind_group(&device, &queue, &layout, &["Duplicate Panel".to_owned()]);
        let _resolve = resolve_pipeline(&device, format);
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
}
