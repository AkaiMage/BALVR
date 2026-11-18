//! Desktop sessions: decoded pictures copied into the quad layers' swapchains, and the overlay
//! with the panel menus and controller rays.

use super::{
    GraphicsContext, ck,
    staging::{create_program, picture_fragment_shader, picture_scale},
    stream::{FOVEATION_EYE_UNIFORM_VEC4_COUNT, foveated_encoding_data},
};
use crate::GL_TEXTURE_EXTERNAL_OES;
use balvr_common::{
    BalvrFoveatedEncodingParams, Fov, Pose, ViewParams,
    glam::{Mat4, UVec2, Vec2, Vec3, Vec4},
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
#[derive(Clone, Copy, Debug, PartialEq)]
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

const GL_TIME_ELAPSED_EXT: u32 = 0x88BF;
const GL_GPU_DISJOINT_EXT: u32 = 0x8FBB;
/// Queries in flight per pass. Results are read several runs late, so reading never stalls, and a
/// pass can run several times in one frame.
const TIMER_DEPTH: usize = 16;

/// GPU time of named passes, averaged per frame and logged every few seconds. Does nothing
/// without `GL_EXT_disjoint_timer_query`.
pub struct GpuPassTimer {
    context: Rc<GraphicsContext>,
    passes: Vec<TimedPass>,
    frames: u32,
    since: std::time::Instant,
}

struct TimedPass {
    name: &'static str,
    queries: [gl::Query; TIMER_DEPTH],
    in_flight: [bool; TIMER_DEPTH],
    next: usize,
    total_ns: u64,
    /// Times this pass ran since the last log.
    runs: u32,
    /// `begin` started a query that `end` has not closed.
    active: bool,
}

impl GpuPassTimer {
    pub fn new(context: Rc<GraphicsContext>, names: &[&'static str]) -> Self {
        let gl = &context.gl_context;
        context.make_current();
        let supported = gl
            .supported_extensions()
            .contains("GL_EXT_disjoint_timer_query");
        let passes = if supported {
            names
                .iter()
                .filter_map(|&name| {
                    let mut queries = Vec::with_capacity(TIMER_DEPTH);
                    for _ in 0..TIMER_DEPTH {
                        queries.push(unsafe { gl.create_query() }.ok()?);
                    }
                    Some(TimedPass {
                        name,
                        queries: queries.try_into().ok()?,
                        in_flight: [false; TIMER_DEPTH],
                        next: 0,
                        total_ns: 0,
                        runs: 0,
                        active: false,
                    })
                })
                .collect()
        } else {
            balvr_common::info!("Desktop GPU timing unavailable: no GL_EXT_disjoint_timer_query");
            Vec::new()
        };
        Self {
            context,
            passes,
            frames: 0,
            since: std::time::Instant::now(),
        }
    }

    /// Starts timing pass `index`. Passes must not overlap. Makes this context current first: the
    /// query belongs to whichever context is current.
    pub fn begin(&mut self, index: usize) {
        let gl = &self.context.gl_context;
        let Some(pass) = self.passes.get_mut(index) else {
            return;
        };
        self.context.make_current();
        let slot = pass.next;
        if pass.in_flight[slot] {
            // Still unfinished after TIMER_DEPTH frames: skip this run rather than wait.
            let ready = unsafe {
                gl.get_query_parameter_u32(pass.queries[slot], gl::QUERY_RESULT_AVAILABLE)
            } != 0;
            if !ready {
                return;
            }
            let disjoint = unsafe { gl.get_parameter_i32(GL_GPU_DISJOINT_EXT) } != 0;
            let ns = unsafe { gl.get_query_parameter_u32(pass.queries[slot], gl::QUERY_RESULT) };
            if !disjoint {
                pass.total_ns += u64::from(ns);
                pass.runs += 1;
            }
            pass.in_flight[slot] = false;
        }
        unsafe { gl.begin_query(GL_TIME_ELAPSED_EXT, pass.queries[slot]) };
        pass.in_flight[slot] = true;
        pass.active = true;
        pass.next = (slot + 1) % TIMER_DEPTH;
    }

    pub fn end(&mut self, index: usize) {
        let Some(pass) = self.passes.get_mut(index) else {
            return;
        };
        if pass.active {
            self.context.make_current();
            unsafe { self.context.gl_context.end_query(GL_TIME_ELAPSED_EXT) };
            pass.active = false;
        }
    }

    /// Counts a frame and logs the averages every five seconds.
    pub fn end_frame(&mut self) {
        self.frames += 1;
        if self.passes.is_empty() || self.since.elapsed().as_secs() < 5 {
            return;
        }
        let report = self
            .passes
            .iter()
            .map(|pass| {
                let per_run = pass.total_ns as f64 / f64::from(pass.runs.max(1)) / 1e6;
                let per_frame = pass.total_ns as f64 / f64::from(self.frames.max(1)) / 1e6;
                format!(
                    "{} {per_run:.2} ms x {} runs ({per_frame:.2} ms per frame)",
                    pass.name, pass.runs
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        balvr_common::info!("Desktop GPU over {} frames: {report}", self.frames);
        for pass in &mut self.passes {
            pass.total_ns = 0;
            pass.runs = 0;
        }
        self.frames = 0;
        self.since = std::time::Instant::now();
    }
}

impl Drop for GpuPassTimer {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();
        for pass in &self.passes {
            for query in pass.queries {
                unsafe { gl.delete_query(query) };
            }
        }
    }
}

/// One stream's picture: a texture the panel pass samples, with a framebuffer to copy decoded
/// pictures into. Only this client reads it, so it is one texture rather than an OpenXR
/// swapchain of several. GL orders the copy after the last frame's reads.
pub struct DesktopPictureTarget {
    context: Rc<GraphicsContext>,
    texture: gl::Texture,
    framebuffer: gl::Framebuffer,
    size: UVec2,
    /// The texture has a mip chain, marked dirty on copy and rebuilt before a visible panel reads it.
    mipmapped: bool,
    mips_dirty: Cell<bool>,
}

impl DesktopPictureTarget {
    /// A `size` texture of GL internal `format`, with `mip_levels` levels.
    pub fn new(context: Rc<GraphicsContext>, size: UVec2, format: u32, mip_levels: u32) -> Self {
        let gl = &context.gl_context;
        context.make_current();

        unsafe {
            let texture = ck!(gl.create_texture().unwrap());
            ck!(gl.bind_texture(gl::TEXTURE_2D, Some(texture)));
            let max_levels = size.max_element().max(1).ilog2() + 1;
            let levels = mip_levels.clamp(1, max_levels);
            ck!(gl.tex_storage_2d(
                gl::TEXTURE_2D,
                levels as i32,
                format,
                size.x as i32,
                size.y as i32,
            ));
            ck!(gl.bind_texture(gl::TEXTURE_2D, None));
            let framebuffer = ck!(gl.create_framebuffer().unwrap());
            ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(framebuffer)));
            ck!(gl.framebuffer_texture_2d(
                gl::DRAW_FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                Some(texture),
                0,
            ));
            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None));

            Self {
                context,
                texture,
                framebuffer,
                size,
                mipmapped: levels > 1,
                mips_dirty: Cell::new(false),
            }
        }
    }

    pub fn gl_texture(&self) -> u32 {
        self.texture.0.get()
    }

    pub fn mipmapped(&self) -> bool {
        self.mipmapped
    }

    pub fn has_dirty_mipmaps(&self) -> bool {
        self.mipmapped && self.mips_dirty.get()
    }

    /// Rebuilds the mip chain when level 0 has been written since the last build.
    pub fn ensure_mipmaps(&self) {
        if !self.mipmapped || !self.mips_dirty.replace(false) {
            return;
        }
        let gl = &self.context.gl_context;
        self.context.make_current();
        unsafe {
            ck!(gl.active_texture(gl::TEXTURE0));
            ck!(gl.bind_texture(gl::TEXTURE_2D, Some(self.texture)));
            ck!(gl.generate_mipmap(gl::TEXTURE_2D));
            ck!(gl.bind_texture(gl::TEXTURE_2D, None));
        }
    }
}

impl Drop for DesktopPictureTarget {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();

        unsafe {
            ck!(gl.delete_framebuffer(self.framebuffer));
            ck!(gl.delete_texture(self.texture));
        }
    }
}

/// Copies decoded desktop pictures into stream textures, upright, converted like the VR stream's
/// staging and stream passes so the colors match.
pub struct DesktopPictureBlitter {
    context: Rc<GraphicsContext>,
    program: gl::Program,
    picture_scale_uloc: gl::UniformLocation,
    foveated: FoveatedBlit,
    surface_texture: gl::Texture,
    logged_padded_buffer: Cell<Option<UVec2>>,
}

/// The copy that un-squeezes a foveated picture into its full-size target.
struct FoveatedBlit {
    program: gl::Program,
    picture_scale_uloc: gl::UniformLocation,
    foveation_uloc: gl::UniformLocation,
    foveated_picture_scale_uloc: gl::UniformLocation,
    views_uloc: gl::UniformLocation,
    view_inset_uloc: gl::UniformLocation,
    /// The params, views and center the uniforms hold. GL keeps a program's uniforms, so they
    /// are written again only when a frame was squeezed differently from the last one copied.
    uploaded: Cell<Option<(BalvrFoveatedEncodingParams, UVec2, Vec2)>>,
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
        defines.push("DESKTOP_FOVEATION".to_owned());
        let foveated_program = create_program(
            gl,
            include_str!("../resources/desktop_blit_vertex.glsl"),
            &picture_fragment_shader(gl, "The foveated desktop copy", fix_limited_range, &defines),
        );

        unsafe {
            // This is an external surface and storage should not be initialized
            let surface_texture = ck!(gl.create_texture().unwrap());
            let picture_scale_uloc =
                ck!(gl.get_uniform_location(program, "picture_scale")).unwrap();
            let foveated = FoveatedBlit {
                program: foveated_program,
                picture_scale_uloc: ck!(gl.get_uniform_location(foveated_program, "picture_scale"))
                    .unwrap(),
                foveation_uloc: ck!(gl.get_uniform_location(foveated_program, "foveation"))
                    .unwrap(),
                foveated_picture_scale_uloc: ck!(
                    gl.get_uniform_location(foveated_program, "foveated_picture_scale")
                )
                .unwrap(),
                views_uloc: ck!(gl.get_uniform_location(foveated_program, "views")).unwrap(),
                view_inset_uloc: ck!(gl.get_uniform_location(foveated_program, "view_inset"))
                    .unwrap(),
                uploaded: Cell::new(None),
            };

            Self {
                context,
                program,
                picture_scale_uloc,
                foveated,
                surface_texture,
                logged_padded_buffer: Cell::new(None),
            }
        }
    }

    /// Copies `buffer` into `target` and rebuilds its mip chain. With `foveation`, the buffer
    /// holds the picture's views, each squeezed by those params around that center, and is
    /// un-squeezed to `target`'s size.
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
        let gl = &self.context.gl_context;
        self.context.make_current();

        let size = target.size.as_ivec2();
        // The whole decoded picture, every view's tile, so the padding crop is the buffer's.
        let decoded = foveation.map_or(target.size, |foveation| {
            foveation.views * UVec2::from_array(foveation.params.encoded_view_resolution)
        });
        let picture_scale = unsafe { picture_scale(buffer, decoded, &self.logged_padded_buffer) };
        unsafe {
            self.context
                .render_ahardwarebuffer_using_texture(buffer, self.surface_texture, || {
                    if let Some(FoveatedFrame {
                        params,
                        views,
                        center,
                    }) = foveation
                    {
                        let foveated = &self.foveated;
                        ck!(gl.use_program(Some(foveated.program)));
                        // The vertex uv stays the full picture's; the fragment squeezes it, then
                        // crops the decoder padding.
                        ck!(gl.uniform_2_f32(Some(&foveated.picture_scale_uloc), 1.0, 1.0));
                        ck!(gl.uniform_2_f32(
                            Some(&foveated.foveated_picture_scale_uloc),
                            picture_scale.x,
                            picture_scale.y
                        ));
                        if foveated.uploaded.get() != Some((*params, views, center)) {
                            foveated.uploaded.set(Some((*params, views, center)));
                            // One view: eye 0's uniforms, after the common vec4. Every view was
                            // squeezed alike around the same center.
                            let uniforms = foveated_encoding_data(params, [center, center]);
                            let values = uniforms[..1 + FOVEATION_EYE_UNIFORM_VEC4_COUNT]
                                .iter()
                                .flat_map(|value| value.to_array())
                                .collect::<Vec<_>>();
                            ck!(gl.uniform_4_f32_slice(Some(&foveated.foveation_uloc), &values));
                            let views = views.max(UVec2::ONE);
                            ck!(gl.uniform_2_f32(
                                Some(&foveated.views_uloc),
                                views.x as f32,
                                views.y as f32
                            ));
                            // Half an encoded texel of a view's tile, on the axes with a
                            // neighbour tile to bleed from. A single view samples as it always
                            // did.
                            let view = UVec2::from_array(params.encoded_view_resolution)
                                .max(UVec2::ONE)
                                .as_vec2();
                            let inset =
                                Vec2::select(views.cmpgt(UVec2::ONE), 0.5 / view, Vec2::ZERO);
                            ck!(gl.uniform_2_f32(
                                Some(&foveated.view_inset_uloc),
                                inset.x,
                                inset.y
                            ));
                        }
                    } else {
                        ck!(gl.use_program(Some(self.program)));
                        ck!(gl.uniform_2_f32(
                            Some(&self.picture_scale_uloc),
                            picture_scale.x,
                            picture_scale.y
                        ));
                    }
                    ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(target.framebuffer)));
                    ck!(gl.invalidate_framebuffer(gl::DRAW_FRAMEBUFFER, &[gl::COLOR_ATTACHMENT0]));
                    ck!(gl.viewport(0, 0, size.x, size.y));
                    ck!(gl.disable(gl::SCISSOR_TEST));
                    ck!(gl.disable(gl::STENCIL_TEST));
                    ck!(gl.disable(gl::DEPTH_TEST));
                    ck!(gl.disable(gl::BLEND));
                    ck!(gl.active_texture(gl::TEXTURE0));
                    ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(self.surface_texture)));
                    ck!(gl.bind_sampler(0, None));
                    ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                });

            if target.mipmapped {
                target.mips_dirty.set(true);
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
            ck!(gl.delete_program(self.foveated.program));
            ck!(gl.delete_texture(self.surface_texture));
        }
    }
}

/// Camera far enough that a 2 cm menu offset does not shift pixels, and close enough that the
/// panel fills the view.
const MENU_CAMERA_M: f32 = 1000.0;
const GL_TEXTURE_MAX_ANISOTROPY_EXT: u32 = 0x84FE;
const GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT: u32 = 0x84FF;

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
        for point in clip_to_near_plane(&corners) {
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
fn clip_to_near_plane(corners: &[Vec3; 4]) -> Vec<Vec3> {
    const NEAR: f32 = 0.05;
    let mut output = Vec::with_capacity(5);
    let mut previous = corners[3];
    let mut previous_in = previous.z <= -NEAR;
    for &current in corners {
        let current_in = current.z <= -NEAR;
        if current_in != previous_in {
            let denom = current.z - previous.z;
            if denom.abs() > 1e-6 {
                let t = ((-NEAR - previous.z) / denom).clamp(0.0, 1.0);
                output.push(previous + (current - previous) * t);
            }
        }
        if current_in {
            output.push(current);
        }
        previous = current;
        previous_in = current_in;
    }
    output
}
/// OpenGL view-projection for an eye that looks down -Z. Nearer points have a smaller clip z.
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
        Vec4::new(0.0, 2.0 * NEAR / (up - down), 0.0, 0.0),
        Vec4::new(
            (right + left) / (right - left),
            (up + down) / (up - down),
            -(FAR + NEAR) / (FAR - NEAR),
            -1.0,
        ),
        Vec4::new(0.0, 0.0, -2.0 * FAR * NEAR / (FAR - NEAR), 0.0),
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

/// One panel rectangle sampled from a stream texture.
pub struct PanelSurface {
    /// Per eye (0 left, 1 right): what that eye samples. A flat panel names the same texture
    /// twice; a 3D CRT panel has a CRT drawn from each eye's view.
    pub texture: [u32; 2],
    /// Per eye, [u0, v0, u1, v1] of `texture[eye]` from its top left. Where the two differ,
    /// each eye's sampling stays inside its own rect, so a view never shows its neighbour's edge.
    pub uv: [[f32; 4]; 2],
    /// Per eye: the picture `texture[eye]` replaced, laid out alike, which a stream arriving
    /// slower than the display fades from. Read only while `blend` is under 1.
    pub previous: [u32; 2],
    /// Weight of `texture` against `previous`: 1 shows `texture` alone, at one texture read.
    pub blend: f32,
    pub center: Vec3,
    pub right: Vec3,
    pub up: Vec3,
    pub mipmapped: bool,
    pub color: PanelColor,
    /// The texture has premultiplied alpha, as a `CrtTarget` does. Its transparent pixels are
    /// left out, so whatever is behind the panel shows there.
    pub cutout: bool,
    /// Drawn after the other panels and blended over them where this surface is nearer, so a
    /// partial-alpha texel (the keyboard's shadow) darkens a panel instead of replacing it.
    /// `cutout` must be set: the shader writes straight alpha, which is what the blend uses.
    /// Needs a stencil buffer; without one the surface is drawn like any other cutout.
    pub blend_over: bool,
    /// Arc from the center to each side edge, in radians. 0 is flat. The width stays the arc
    /// length and the edges come toward the viewer. Matches `surface_offset` in the client and
    /// `curve` in `panel_geometry.glsl`.
    pub curve: f32,
    /// Multiplies the picture. 1 leaves it. Below 1 darkens a curved panel whose menu is open.
    pub shade: f32,
}

/// Draws panel rectangles into an eye swapchain with a depth buffer, so a diagonal cross shows
/// the nearer surface per pixel instead of one card covering the other. Draws controller rays
/// over them, so the rays need no layer of their own.
pub struct PanelGeometry {
    context: Rc<GraphicsContext>,
    plain: PanelProgram,
    /// Panels whose `PanelSurface::cutout` is set.
    cutout: PanelProgram,
    pointer: PointerProgram,
    fbo: gl::Framebuffer,
    depth: gl::Renderbuffer,
    depth_size: Cell<UVec2>,
    /// The depth buffer is `DEPTH24_STENCIL8`, so a `blend_over` surface can tell panel pixels
    /// from empty ones.
    depth_stencil: Cell<bool>,
    logged_incomplete: Cell<bool>,
    /// `GL_EXT_texture_filter_anisotropic` limit, or 1 when the extension is absent.
    anisotropy: f32,
}

/// `panel_geometry_fragment.glsl`, built with `define` set.
fn panel_fragment(define: Option<&str>) -> String {
    let source = include_str!("../resources/panel_geometry_fragment.glsl");
    match define {
        // The define has to follow the `#version` line.
        Some(define) => {
            let (version, rest) = source.split_once('\n').unwrap();
            format!("{version}\n#define {define}\n{rest}")
        }
        None => source.to_string(),
    }
}

/// One build of `panel_geometry_fragment.glsl` for the panel pass. Only the cutout build can
/// discard, so plain panels keep the GPU's early depth test.
struct PanelProgram {
    program: gl::Program,
    view_proj: gl::UniformLocation,
    center: gl::UniformLocation,
    right_edge: gl::UniformLocation,
    up_edge: gl::UniformLocation,
    uv_rect: gl::UniformLocation,
    /// The eye's rect in GL texture coordinates, min then max, that sampling stays inside.
    uv_clamp: gl::UniformLocation,
    /// Brightness, contrast, saturation, gamma: `PanelColor` without sharpening.
    tone: gl::UniformLocation,
    /// Plain build: sharpening strength, and `sharpen_fovea` for the eye being drawn.
    sharpening: Option<gl::UniformLocation>,
    fovea: Option<gl::UniformLocation>,
    blend: gl::UniformLocation,
    /// Half-angle of the panel's arc. 0 draws the rectangle.
    curve: gl::UniformLocation,
    shade: gl::UniformLocation,
}

impl PanelProgram {
    unsafe fn new(gl: &gl::Context, cutout: bool) -> Self {
        let program = super::staging::create_program(
            gl,
            include_str!("../resources/panel_geometry.glsl"),
            &panel_fragment(cutout.then_some("CUTOUT")),
        );
        unsafe {
            let required = |name: &str| ck!(gl.get_uniform_location(program, name)).unwrap();
            let this = Self {
                program,
                view_proj: required("view_proj"),
                center: required("center"),
                right_edge: required("right_edge"),
                up_edge: required("up_edge"),
                uv_rect: required("uv_rect"),
                uv_clamp: required("uv_clamp"),
                tone: required("tone"),
                sharpening: (!cutout).then(|| required("sharpening")),
                fovea: (!cutout).then(|| required("fovea")),
                blend: required("blend"),
                curve: required("curve"),
                shade: required("shade"),
            };
            ck!(gl.use_program(Some(program)));
            if let Some(picture) = gl.get_uniform_location(program, "picture") {
                gl.uniform_1_i32(Some(&picture), 0);
            }
            if let Some(previous) = gl.get_uniform_location(program, "previous") {
                gl.uniform_1_i32(Some(&previous), 1);
            }
            this
        }
    }
}

/// A panel's CRT, drawn by `CrtBaker` when its picture or settings change rather than for each
/// eye pixel every frame. The panel pass samples it like a picture: mipmaps filter the scanlines
/// and the mask away where the panel is too small to show them, and its premultiplied alpha cuts
/// the tube out of the panel.
pub struct CrtTarget {
    context: Rc<GraphicsContext>,
    texture: gl::Texture,
    framebuffer: gl::Framebuffer,
    size: UVec2,
    mipmapped: bool,
}

impl CrtTarget {
    /// The size `crt` is drawn at for a panel `aspect` times as wide as it is tall: three pixels
    /// a line, enough for a beam's profile, and no more than 1440 lines of pixels in all.
    pub fn size_for(crt: &CrtEffect, aspect: f32) -> UVec2 {
        let height = (crt.lines * 3.0).clamp(256.0, 1440.0);
        let width = (height * aspect).clamp(64.0, 2560.0);
        UVec2::new(width.round() as u32 & !1, height.round() as u32 & !1)
    }

    /// `size_for` held to at most `max_long_side` on its longer edge. Once capped below 2.5 pixels
    /// per scanline, where partial `scan_fade` would beat against non-integer line pitch, height
    /// steps straight to `1.5 * lines` so scanlines fade cleanly out and the bake takes one tap.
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

    /// A `size` texture of GL internal `format`, with up to `mip_levels` levels.
    pub fn new(context: Rc<GraphicsContext>, size: UVec2, format: u32, mip_levels: u32) -> Self {
        let gl = &context.gl_context;
        context.make_current();
        let max_levels = size.max_element().max(1).ilog2() + 1;
        let levels = mip_levels.clamp(1, max_levels);
        unsafe {
            let texture = ck!(gl.create_texture().unwrap());
            ck!(gl.bind_texture(gl::TEXTURE_2D, Some(texture)));
            ck!(gl.tex_storage_2d(
                gl::TEXTURE_2D,
                levels as i32,
                format,
                size.x as i32,
                size.y as i32,
            ));
            ck!(gl.bind_texture(gl::TEXTURE_2D, None));
            let framebuffer = ck!(gl.create_framebuffer().unwrap());
            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, Some(framebuffer)));
            ck!(gl.framebuffer_texture_2d(
                gl::FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                Some(texture),
                0,
            ));
            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None));
            Self {
                context,
                texture,
                framebuffer,
                size,
                mipmapped: levels > 1,
            }
        }
    }

    pub fn mipmapped(&self) -> bool {
        self.mipmapped
    }

    pub fn gl_texture(&self) -> u32 {
        self.texture.0.get()
    }

    pub fn size(&self) -> UVec2 {
        self.size
    }
}

impl Drop for CrtTarget {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();
        unsafe {
            ck!(gl.delete_framebuffer(self.framebuffer));
            ck!(gl.delete_texture(self.texture));
        }
    }
}

/// Draws `CrtEffect`s into `CrtTarget`s.
pub struct CrtBaker {
    context: Rc<GraphicsContext>,
    program: gl::Program,
    uv_rect: gl::UniformLocation,
    tone: gl::UniformLocation,
    crt_beam: gl::UniformLocation,
    crt_tube: gl::UniformLocation,
}

impl CrtBaker {
    pub fn new(context: Rc<GraphicsContext>) -> Self {
        let gl = &context.gl_context;
        context.make_current();
        let program = super::staging::create_program(
            gl,
            include_str!("../resources/crt_bake.glsl"),
            &panel_fragment(Some("CRT")),
        );
        unsafe {
            let required = |name: &str| ck!(gl.get_uniform_location(program, name)).unwrap();
            let this = Self {
                uv_rect: required("uv_rect"),
                tone: required("tone"),
                crt_beam: required("crt_beam"),
                crt_tube: required("crt_tube"),
                context: Rc::clone(&context),
                program,
            };
            ck!(gl.use_program(Some(program)));
            if let Some(picture) = gl.get_uniform_location(program, "picture") {
                gl.uniform_1_i32(Some(&picture), 0);
            }
            this
        }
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
        let gl = &self.context.gl_context;
        self.context.make_current();
        let size = target.size.as_ivec2();
        unsafe {
            picture.ensure_mipmaps();
            ck!(gl.use_program(Some(self.program)));
            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, Some(target.framebuffer)));
            ck!(gl.invalidate_framebuffer(gl::FRAMEBUFFER, &[gl::COLOR_ATTACHMENT0]));
            ck!(gl.viewport(0, 0, size.x, size.y));
            ck!(gl.disable(gl::SCISSOR_TEST));
            ck!(gl.disable(gl::STENCIL_TEST));
            ck!(gl.disable(gl::DEPTH_TEST));
            ck!(gl.disable(gl::BLEND));
            ck!(gl.color_mask(true, true, true, true));
            ck!(gl.active_texture(gl::TEXTURE0));
            ck!(gl.bind_sampler(0, None));
            ck!(gl.bind_texture(gl::TEXTURE_2D, Some(picture.texture)));
            // The panel pass sets these per panel, so they can be anything here.
            let min = if picture.mipmapped {
                gl::LINEAR_MIPMAP_LINEAR
            } else {
                gl::LINEAR
            };
            ck!(gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, min as i32));
            ck!(gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::LINEAR as i32));
            ck!(gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as i32));
            ck!(gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as i32));
            let [u0, v0, u1, v1] = uv;
            ck!(gl.uniform_4_f32(Some(&self.uv_rect), u0, v0, u1, v1));
            ck!(gl.uniform_4_f32(
                Some(&self.tone),
                color.brightness,
                color.contrast,
                color.saturation,
                color.gamma,
            ));
            ck!(gl.uniform_4_f32(
                Some(&self.crt_beam),
                crt.lines,
                crt.scanlines,
                crt.mask,
                crt.curvature,
            ));
            let aspect = target.size.x as f32 / target.size.y.max(1) as f32;
            ck!(gl.uniform_3_f32(Some(&self.crt_tube), crt.glow, crt.vignette, aspect));
            ck!(gl.draw_arrays(gl::TRIANGLES, 0, 3));
            if target.mipmapped {
                ck!(gl.bind_texture(gl::TEXTURE_2D, Some(target.texture)));
                ck!(gl.generate_mipmap(gl::TEXTURE_2D));
                ck!(gl.bind_texture(gl::TEXTURE_2D, None));
            }
            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None));
        }
    }
}

impl Drop for CrtBaker {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();
        unsafe {
            ck!(gl.delete_program(self.program));
        }
    }
}

/// `pointer_geometry.glsl`, the GL port of `pointer.wgsl`.
struct PointerProgram {
    program: gl::Program,
    view_proj: gl::UniformLocation,
    start: gl::UniformLocation,
    end: gl::UniformLocation,
    eye: gl::UniformLocation,
    color: gl::UniformLocation,
    straight_output: gl::UniformLocation,
}

impl PanelGeometry {
    pub fn new(context: Rc<GraphicsContext>) -> Self {
        let gl = &context.gl_context;
        context.make_current();
        unsafe {
            let plain = PanelProgram::new(gl, false);
            let cutout = PanelProgram::new(gl, true);
            let pointer_program = super::staging::create_program(
                gl,
                include_str!("../resources/pointer_geometry.glsl"),
                include_str!("../resources/pointer_geometry_fragment.glsl"),
            );
            let pointer_uniform =
                |name: &str| ck!(gl.get_uniform_location(pointer_program, name)).unwrap();
            let pointer = PointerProgram {
                program: pointer_program,
                view_proj: pointer_uniform("view_proj"),
                start: pointer_uniform("ray_start"),
                end: pointer_uniform("ray_end"),
                eye: pointer_uniform("eye"),
                color: pointer_uniform("color"),
                straight_output: pointer_uniform("straight_output"),
            };
            let fbo = ck!(gl.create_framebuffer().unwrap());
            let depth = ck!(gl.create_renderbuffer().unwrap());
            let anisotropy = if gl
                .supported_extensions()
                .contains("GL_EXT_texture_filter_anisotropic")
            {
                gl.get_parameter_f32(GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT)
                    .clamp(1.0, 16.0)
            } else {
                1.0
            };
            Self {
                context,
                plain,
                cutout,
                pointer,
                fbo,
                depth,
                depth_size: Cell::new(UVec2::ZERO),
                depth_stencil: Cell::new(false),
                logged_incomplete: Cell::new(false),
                anisotropy,
            }
        }
    }

    /// Clears `color`, then draws `panels` and `pointers` over them from `eye`, which is eye
    /// `eye_index` (0 left, 1 right) of each panel's per-eye picture. `color` is a swapchain image
    /// of `size`. Sharpening applies around `gaze`, the point the eyes look at.
    #[expect(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        color: u32,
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
        let gl = &self.context.gl_context;
        self.context.make_current();
        unsafe {
            if self.depth_size.get() != swapchain {
                gl.bind_renderbuffer(gl::RENDERBUFFER, Some(self.depth));
                // Stencil marks panel pixels so a blended surface can darken them and still
                // write straight alpha where the eye buffer is empty.
                gl.renderbuffer_storage(
                    gl::RENDERBUFFER,
                    gl::DEPTH24_STENCIL8,
                    swapchain.x as i32,
                    swapchain.y as i32,
                );
                self.depth_size.set(swapchain);
                self.depth_stencil.set(true);
            }
            let color = gl::NativeTexture(NonZeroU32::new(color).unwrap());
            gl.bind_framebuffer(gl::FRAMEBUFFER, Some(self.fbo));
            gl.framebuffer_texture_2d(
                gl::FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                Some(color),
                0,
            );
            self.attach_depth(gl);
            let mut status = gl.check_framebuffer_status(gl::FRAMEBUFFER);
            if status != gl::FRAMEBUFFER_COMPLETE && self.depth_stencil.get() {
                while gl.get_error() != gl::NO_ERROR {}
                self.depth_stencil.set(false);
                gl.bind_renderbuffer(gl::RENDERBUFFER, Some(self.depth));
                gl.renderbuffer_storage(
                    gl::RENDERBUFFER,
                    gl::DEPTH_COMPONENT24,
                    swapchain.x as i32,
                    swapchain.y as i32,
                );
                self.attach_depth(gl);
                status = gl.check_framebuffer_status(gl::FRAMEBUFFER);
            }
            if status != gl::FRAMEBUFFER_COMPLETE {
                while gl.get_error() != gl::NO_ERROR {}
                self.depth_stencil.set(false);
                gl.bind_renderbuffer(gl::RENDERBUFFER, Some(self.depth));
                gl.renderbuffer_storage(
                    gl::RENDERBUFFER,
                    gl::DEPTH_COMPONENT16,
                    swapchain.x as i32,
                    swapchain.y as i32,
                );
                self.attach_depth(gl);
                let retry = gl.check_framebuffer_status(gl::FRAMEBUFFER);
                if retry != gl::FRAMEBUFFER_COMPLETE {
                    while gl.get_error() != gl::NO_ERROR {}
                    if !self.logged_incomplete.replace(true) {
                        balvr_common::error!(
                            "Panel eye framebuffer incomplete: {status:#x} then {retry:#x}"
                        );
                    }
                    gl.bind_framebuffer(gl::FRAMEBUFFER, None);
                    return;
                }
            }
            gl.viewport(0, 0, viewport.x as i32, viewport.y as i32);
            gl.disable(gl::SCISSOR_TEST);
            gl.disable(gl::BLEND);
            gl.disable(gl::CULL_FACE);
            gl.disable(gl::STENCIL_TEST);
            gl.color_mask(true, true, true, true);
            gl.enable(gl::DEPTH_TEST);
            gl.depth_func(gl::LESS);
            gl.depth_mask(true);
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            let mut clear = gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT;
            if self.depth_stencil.get() {
                gl.clear_stencil(0);
                clear |= gl::STENCIL_BUFFER_BIT;
            }
            gl.clear(clear);
            if !panels.is_empty() {
                self.draw_panels(eye, eye_index, sharpen_fovea(eye, gaze, viewport), panels);
            }
            if !pointers.is_empty() {
                self.draw_pointers(eye, pointers);
            }
            let depth_attachment = if self.depth_stencil.get() {
                gl::DEPTH_STENCIL_ATTACHMENT
            } else {
                gl::DEPTH_ATTACHMENT
            };
            gl.invalidate_framebuffer(gl::FRAMEBUFFER, &[depth_attachment]);
            gl.bind_framebuffer(gl::FRAMEBUFFER, None);
            gl.disable(gl::DEPTH_TEST);
        }
    }

    /// Binds the depth renderbuffer on the attachment its format uses.
    unsafe fn attach_depth(&self, gl: &gl::Context) {
        unsafe {
            gl.framebuffer_renderbuffer(
                gl::FRAMEBUFFER,
                gl::DEPTH_ATTACHMENT,
                gl::RENDERBUFFER,
                None,
            );
            gl.framebuffer_renderbuffer(
                gl::FRAMEBUFFER,
                gl::DEPTH_STENCIL_ATTACHMENT,
                gl::RENDERBUFFER,
                None,
            );
            let attachment = if self.depth_stencil.get() {
                gl::DEPTH_STENCIL_ATTACHMENT
            } else {
                gl::DEPTH_ATTACHMENT
            };
            gl.framebuffer_renderbuffer(
                gl::FRAMEBUFFER,
                attachment,
                gl::RENDERBUFFER,
                Some(self.depth),
            );
        }
    }

    /// Draws into the bound framebuffer with depth testing and writing on, each panel's
    /// `eye_index` picture. A `blend_over` surface is drawn after the others: where it is nearer
    /// it blends, and stencil keeps that blend off the empty pixels, which take its straight color.
    unsafe fn draw_panels(
        &self,
        eye: &ViewParams,
        eye_index: usize,
        fovea: [f32; 4],
        panels: &[PanelSurface],
    ) {
        let gl = &self.context.gl_context;
        unsafe {
            let view_proj = eye_view_projection(eye).to_cols_array();
            gl.active_texture(gl::TEXTURE0);
            // The menu pass leaves a sampler object bound. While it is bound, the texture's own
            // filter is ignored and the picture is a plain bilinear tap.
            gl.bind_sampler(0, None);
            gl.bind_sampler(1, None);
            let mut bound = None;
            let stencil = panels.iter().any(|panel| panel.blend_over) && self.depth_stencil.get();
            if stencil {
                gl.enable(gl::STENCIL_TEST);
                gl.stencil_mask(0xFF);
                gl.stencil_func(gl::ALWAYS, 1, 0xFF);
                gl.stencil_op(gl::KEEP, gl::KEEP, gl::REPLACE);
            }
            for panel in panels.iter().filter(|panel| !panel.blend_over) {
                self.draw_panel_quad(gl, &view_proj, &fovea, eye_index, panel, &mut bound);
            }
            if panels.iter().any(|panel| panel.blend_over) {
                if stencil {
                    // Empty pixels: straight color, so the compositor does not darken it again.
                    gl.stencil_mask(0x00);
                    gl.stencil_op(gl::KEEP, gl::KEEP, gl::KEEP);
                    gl.stencil_func(gl::EQUAL, 0, 0xFF);
                    for panel in panels.iter().filter(|panel| panel.blend_over) {
                        self.draw_panel_quad(gl, &view_proj, &fovea, eye_index, panel, &mut bound);
                    }
                    // Panel pixels: darken what is already there, and keep its alpha.
                    gl.enable(gl::BLEND);
                    gl.blend_func_separate(
                        gl::SRC_ALPHA,
                        gl::ONE_MINUS_SRC_ALPHA,
                        gl::ZERO,
                        gl::ONE,
                    );
                    gl.stencil_func(gl::EQUAL, 1, 0xFF);
                    for panel in panels.iter().filter(|panel| panel.blend_over) {
                        self.draw_panel_quad(gl, &view_proj, &fovea, eye_index, panel, &mut bound);
                    }
                    gl.disable(gl::BLEND);
                    gl.disable(gl::STENCIL_TEST);
                } else {
                    for panel in panels.iter().filter(|panel| panel.blend_over) {
                        self.draw_panel_quad(gl, &view_proj, &fovea, eye_index, panel, &mut bound);
                    }
                }
            }
            gl.active_texture(gl::TEXTURE1);
            gl.bind_texture(gl::TEXTURE_2D, None);
            gl.active_texture(gl::TEXTURE0);
            gl.bind_texture(gl::TEXTURE_2D, None);
        }
    }

    unsafe fn draw_panel_quad(
        &self,
        gl: &gl::Context,
        view_proj: &[f32],
        fovea: &[f32],
        eye_index: usize,
        panel: &PanelSurface,
        bound: &mut Option<bool>,
    ) {
        unsafe {
            let program = if panel.cutout {
                &self.cutout
            } else {
                &self.plain
            };
            if *bound != Some(panel.cutout) {
                gl.use_program(Some(program.program));
                gl.uniform_matrix_4_f32_slice(Some(&program.view_proj), false, view_proj);
                gl.uniform_4_f32_slice(program.fovea.as_ref(), fovea);
                *bound = Some(panel.cutout);
            }
            let min = if panel.mipmapped {
                gl::LINEAR_MIPMAP_LINEAR
            } else {
                gl::LINEAR
            };
            // A faded panel's previous picture goes to unit 1, filtered like the current
            // one, so the fade never changes how sharp it looks. Unit 0 is bound last; a
            // panel that does not fade binds only that one.
            let blended = panel.blend < 1.0;
            let units = [
                (gl::TEXTURE1, panel.previous[eye_index]),
                (gl::TEXTURE0, panel.texture[eye_index]),
            ];
            for &(unit, texture) in &units[usize::from(!blended)..] {
                let texture = gl::NativeTexture(NonZeroU32::new(texture).unwrap());
                gl.active_texture(unit);
                gl.bind_texture(gl::TEXTURE_2D, Some(texture));
                gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, min as i32);
                gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::LINEAR as i32);
                gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as i32);
                gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as i32);
                if self.anisotropy > 1.0 {
                    gl.tex_parameter_f32(
                        gl::TEXTURE_2D,
                        GL_TEXTURE_MAX_ANISOTROPY_EXT,
                        self.anisotropy,
                    );
                }
            }
            gl.uniform_1_f32(
                Some(&program.blend),
                if blended { panel.blend } else { 1.0 },
            );
            let (center, right, up) = (panel.center, panel.right, panel.up);
            gl.uniform_3_f32(Some(&program.center), center.x, center.y, center.z);
            gl.uniform_3_f32(Some(&program.right_edge), right.x, right.y, right.z);
            gl.uniform_3_f32(Some(&program.up_edge), up.x, up.y, up.z);
            let [u0, v0, u1, v1] = panel.uv[eye_index];
            gl.uniform_4_f32(Some(&program.uv_rect), u0, v0, u1, v1);
            // A panel showing both eyes the same picture samples as it always did. The eyes
            // of a 3D one each stay in their own view, in GL coordinates, where the picture's
            // top row is at v = 1. The shader insets it by half a texel.
            let [min_u, min_v, max_u, max_v] =
                if panel.texture[0] == panel.texture[1] && panel.uv[0] == panel.uv[1] {
                    [-1.0, -1.0, 2.0, 2.0]
                } else {
                    [u0.min(u1), 1.0 - v0.max(v1), u0.max(u1), 1.0 - v0.min(v1)]
                };
            gl.uniform_4_f32(Some(&program.uv_clamp), min_u, min_v, max_u, max_v);
            let color = &panel.color;
            gl.uniform_4_f32(
                Some(&program.tone),
                color.brightness,
                color.contrast,
                color.saturation,
                color.gamma,
            );
            gl.uniform_1_f32(program.sharpening.as_ref(), color.sharpening);
            gl.uniform_1_f32(Some(&program.curve), panel.curve);
            gl.uniform_1_f32(Some(&program.shade), panel.shade);
            gl.draw_arrays(gl::TRIANGLES, 0, 32 * 6);
        }
    }

    /// Draws the rays on top of everything in the bound framebuffer, whose pixels are panels
    /// (alpha 1, depth below 1) or empty (alpha 0, the cleared depth 1). The ray fragments sit at
    /// depth 1, so GREATER picks the panels, where premultiplied blending is exact, and EQUAL the
    /// empty pixels, which take the ray's straight color as the overlay's resolve pass did. MAX
    /// there keeps the stronger of overlapping ray pieces, such as a ring over the ribbon's end.
    unsafe fn draw_pointers(&self, eye: &ViewParams, pointers: &[PointerRay]) {
        let gl = &self.context.gl_context;
        let pointer = &self.pointer;
        unsafe {
            gl.use_program(Some(pointer.program));
            gl.uniform_matrix_4_f32_slice(
                Some(&pointer.view_proj),
                false,
                &eye_view_projection(eye).to_cols_array(),
            );
            gl.depth_mask(false);
            gl.enable(gl::BLEND);
            for (depth_func, equation, straight) in [
                (gl::GREATER, gl::FUNC_ADD, false),
                (gl::EQUAL, gl::MAX, true),
            ] {
                gl.depth_func(depth_func);
                gl.blend_equation(equation);
                gl.blend_func(gl::ONE, gl::ONE_MINUS_SRC_ALPHA);
                gl.uniform_1_i32(Some(&pointer.straight_output), i32::from(straight));
                for ray in pointers {
                    let (_, [start, end, eye_pos, color]) = pointer_params(eye, ray);
                    gl.uniform_4_f32_slice(Some(&pointer.start), &start);
                    gl.uniform_4_f32_slice(Some(&pointer.end), &end);
                    gl.uniform_4_f32_slice(Some(&pointer.eye), &eye_pos);
                    gl.uniform_4_f32_slice(Some(&pointer.color), &color);
                    gl.draw_arrays(gl::TRIANGLES, 0, pointer_vertex_count(ray) as i32);
                }
            }
            gl.blend_equation(gl::FUNC_ADD);
            gl.disable(gl::BLEND);
            gl.depth_func(gl::LESS);
            gl.depth_mask(true);
        }
    }
}

impl Drop for PanelGeometry {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();
        unsafe {
            gl.delete_program(self.plain.program);
            gl.delete_program(self.cutout.program);
            gl.delete_program(self.pointer.program);
            gl.delete_framebuffer(self.fbo);
            gl.delete_renderbuffer(self.depth);
        }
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
    /// Indexed by `OverlaySurface`.
    surfaces: [SurfaceState; 2],
}

/// A flat overlay drawn from `MenuQuad`s. `Menu` is a quad layer; `Keyboard` is a texture the
/// panel pass draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlaySurface {
    /// A panel's menu, or a video's control bar.
    Menu = 0,
    Keyboard = 1,
}

/// One surface's text and the images it is drawn into.
struct SurfaceState {
    style: LabelStyle,
    /// Drawn premultiplied straight into its target, for the panel pass's cutout program,
    /// instead of resolved to straight alpha for a quad layer.
    premultiplied: bool,
    label_bind_group: RefCell<BindGroup>,
    label_lines: RefCell<Vec<String>>,
    /// Texture views, recreated when the surface's pixel size changes.
    views: RefCell<Option<MenuViews>>,
}

struct MenuViews {
    targets: Vec<TextureView>,
    /// The premultiplied texture drawn first and its resolve bind group, for a straight-alpha
    /// target. `None` for a surface drawn premultiplied straight into its target.
    paint: Option<(TextureView, BindGroup)>,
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
        let surfaces = [(MENU_LABELS, false), (KEY_LABELS, true)].map(|(style, premultiplied)| {
            let lines = vec![" ".to_owned()];
            SurfaceState {
                style,
                premultiplied,
                label_bind_group: RefCell::new(label_bind_group(
                    device,
                    &context.queue,
                    &label_layout,
                    &lines,
                    style,
                )),
                label_lines: RefCell::new(lines),
                views: RefCell::new(None),
            }
        });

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
        *state.label_bind_group.borrow_mut() = label_bind_group(
            &self.context.device,
            &self.context.queue,
            &self.label_layout,
            lines,
            state.style,
        );
        *state.label_lines.borrow_mut() = lines.to_vec();
    }

    /// Points `surface`'s rendering at `gl_textures`, each `resolution` pixels: a quad layer's
    /// swapchain images, or for the keyboard the one texture the panel pass reads.
    pub fn set_targets(&self, surface: OverlaySurface, gl_textures: &[u32], resolution: UVec2) {
        if resolution.x == 0 || resolution.y == 0 || gl_textures.is_empty() {
            return;
        }
        let device = &self.context.device;
        let state = &self.surfaces[surface as usize];
        let targets = super::create_gl_swapchain(device, gl_textures, resolution, self.format);
        let paint = (!state.premultiplied).then(|| {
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
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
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
            (paint_view, bind_group)
        });
        *state.views.borrow_mut() = Some(MenuViews { targets, paint });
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
        let framed = state.views.borrow();
        let Some(framed) = framed.as_ref() else {
            return;
        };
        let Some(target) = framed.targets.get(image_index as usize) else {
            return;
        };

        let mut encoder = self
            .context
            .device
            .create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("desktop menu"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: framed.paint.as_ref().map_or(target, |(paint, _)| paint),
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: LoadOp::Clear(Color::TRANSPARENT),
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            let label_bind_group = state.label_bind_group.borrow();
            for quad in quads {
                if quad.label {
                    pass.set_pipeline(&self.label_pipeline);
                    pass.set_bind_group(0, &*label_bind_group, &[]);
                } else {
                    pass.set_pipeline(&self.menu_pipeline);
                }
                draw_menu(&mut pass, view, quad);
            }
        }
        if let Some((_, resolve)) = &framed.paint {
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
            pass.set_bind_group(0, resolve, &[]);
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
                    let label_bind_group = self.surfaces[OverlaySurface::Menu as usize]
                        .label_bind_group
                        .borrow();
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
    style: LabelStyle,
) -> BindGroup {
    let (pixels, width, height) = label_atlas(lines, style);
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

fn label_pipeline(
    device: &Device,
    layout: &BindGroupLayout,
    format: TextureFormat,
) -> RenderPipeline {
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
        quad.center.x,
        quad.center.y,
        quad.center.z,
        quad.label_span[0],
        quad.right.x,
        quad.right.y,
        quad.right.z,
        quad.label_span[1],
        quad.up.x,
        quad.up.y,
        quad.up.z,
        quad.corner_radius,
        quad.color[0] * alpha,
        quad.color[1] * alpha,
        quad.color[2] * alpha,
        alpha,
    ]);
    for (dest, value) in bytes.chunks_exact_mut(4).zip(values) {
        dest.copy_from_slice(&value.to_le_bytes());
    }
    pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, 0, &bytes);
    pass.draw(0..6, 0..1);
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

fn pointer_vertex_count(ray: &PointerRay) -> u32 {
    if ray.hit {
        POINTER_RIBBON + POINTER_RING
    } else {
        POINTER_RIBBON
    }
}

fn draw_pointer(pass: &mut RenderPass, eye: &ViewParams, ray: &PointerRay) {
    let (view_proj, vectors) = pointer_params(eye, ray);
    let mut bytes = [0u8; 128];
    let values = view_proj
        .to_cols_array()
        .into_iter()
        .chain(vectors.into_iter().flatten());
    for (dest, value) in bytes.chunks_exact_mut(4).zip(values) {
        dest.copy_from_slice(&value.to_le_bytes());
    }
    pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, 0, &bytes);
    pass.draw(0..pointer_vertex_count(ray), 0..1);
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
            .find(|adapter| {
                adapter.features().contains(wgpu::Features::PUSH_CONSTANTS)
                    && adapter.limits().max_push_constant_size >= crate::MAX_PUSH_CONSTANTS_SIZE
            })
        else {
            return;
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: None,
            required_features: wgpu::Features::PUSH_CONSTANTS,
            required_limits: wgpu::Limits {
                max_push_constant_size: crate::MAX_PUSH_CONSTANTS_SIZE,
                ..adapter.limits()
            },
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
        }))
        .expect("device");
        let format = TextureFormat::Rgba8UnormSrgb;
        let _pointer = pointer_pipeline(&device, format);
        let _menu = menu_pipeline(&device, format);
        let layout = label_layout(&device);
        let _label = label_pipeline(&device, &layout, format);
        for style in [MENU_LABELS, KEY_LABELS] {
            let _labels = label_bind_group(
                &device,
                &queue,
                &layout,
                &["Duplicate Panel".to_owned()],
                style,
            );
        }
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
        assert!(near.z > -1.0 && far.z < 1.0);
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

        // Up in the room is up in window pixels, as gl_FragCoord counts.
        let above = sharpen_fovea(&eye, Vec3::new(0.0, 0.3, -1.35), viewport);
        assert!(above[1] > ahead[1]);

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
            uv: [[0.0, 0.0, 1.0, 1.0]; 2],
            previous: [1; 2],
            blend: 1.0,
            center: Vec3::new(0.0, 0.0, -1.5),
            right: Vec3::X * 0.4,
            up: Vec3::Y * 0.25,
            mipmapped: false,
            color: PanelColor::default(),
            cutout: false,
            blend_over: false,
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
            uv: [[0.0, 0.0, 1.0, 1.0]; 2],
            previous: [1; 2],
            blend: 1.0,
            center: Vec3::new(0.2, 0.0, -0.3),
            right: Vec3::new(0.5, 0.0, 0.5),
            up: Vec3::Y * 0.2,
            mipmapped: false,
            color: PanelColor::default(),
            cutout: false,
            blend_over: false,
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
}
