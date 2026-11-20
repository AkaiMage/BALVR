use super::{GraphicsContext, ck};
use crate::GL_TEXTURE_EXTERNAL_OES;
use balvr_common::{
    glam::{IVec2, UVec2, Vec2},
    info, warn,
};
use glow::{self as gl, HasContext};
use std::{
    cell::Cell,
    ffi::c_void,
    rc::Rc,
    time::{Duration, Instant},
};

const INSET_COLOR_CHECK_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) fn create_program(
    gl: &gl::Context,
    vertex_shader_source: &str,
    fragment_shader_source: &str,
) -> gl::Program {
    unsafe {
        let vertex_shader = ck!(gl.create_shader(gl::VERTEX_SHADER).unwrap());
        ck!(gl.shader_source(vertex_shader, vertex_shader_source));
        ck!(gl.compile_shader(vertex_shader));
        if !gl.get_shader_compile_status(vertex_shader) {
            panic!(
                "Failed to compile vertex shader: {}",
                gl.get_shader_info_log(vertex_shader)
            );
        }

        let fragment_shader = ck!(gl.create_shader(gl::FRAGMENT_SHADER).unwrap());
        ck!(gl.shader_source(fragment_shader, fragment_shader_source));
        ck!(gl.compile_shader(fragment_shader));
        if !gl.get_shader_compile_status(fragment_shader) {
            panic!(
                "Failed to compile fragment shader: {}",
                gl.get_shader_info_log(fragment_shader)
            );
        }

        let program = ck!(gl.create_program().unwrap());
        ck!(gl.attach_shader(program, vertex_shader));
        ck!(gl.attach_shader(program, fragment_shader));
        ck!(gl.link_program(program));
        if !gl.get_program_link_status(program) {
            panic!(
                "Failed to link program: {}",
                gl.get_program_info_log(program)
            );
        }

        ck!(gl.delete_shader(vertex_shader));
        ck!(gl.delete_shader(fragment_shader));

        program
    }
}

/// The staging fragment shader with the YCbCr conversion defines and `extra_defines` added after
/// its first line. Logs how `label` converts the decoded YCbCr.
pub(crate) fn picture_fragment_shader(
    gl: &gl::Context,
    label: &str,
    // The decoded picture is full-range BT.709 YCbCr that the driver converts to RGB as
    // limited range, clipping below 16 and above 235.
    fix_limited_range: bool,
    extra_defines: &[String],
) -> String {
    // Measured on the Pico 4 Enterprise (Adreno 650): sampled as RGB, even with the
    // limited-range fix, shadows below 16 and highlights above 235 clip and saturated colors
    // lose up to 20 of 255 levels. Sampling the raw YCbCr and converting it here is exact.
    let yuv_target = fix_limited_range && gl.supported_extensions().contains("GL_EXT_YUV_target");
    if fix_limited_range {
        info!(
            "{label} converts the decoded YCbCr {}",
            if yuv_target {
                "itself (GL_EXT_YUV_target)"
            } else {
                "through the driver with the limited-range fix"
            }
        );
    }

    let mut defines = Vec::new();
    if yuv_target {
        defines.push("#define YUV_TARGET".to_owned());
    } else if fix_limited_range {
        defines.push("#define FIX_LIMITED_RANGE".to_owned());
    }
    defines.extend(
        extra_defines
            .iter()
            .map(|define| format!("#define {define}")),
    );

    let mut lines: Vec<&str> = include_str!("../resources/staging_fragment.glsl")
        .lines()
        .collect();
    let header;
    if !defines.is_empty() {
        header = format!("#line 0 1\n{}", defines.join("\n"));
        lines.insert(1, &header);
    }
    lines.join("\n")
}

/// Part of `buffer` covered by a decoded picture of size `picture`, which starts at the buffer's
/// top-left corner: encoders pad the coded size on the right and bottom. 1 on each axis when the
/// buffer is the picture's size or its size is unknown. A new padded size is logged once, through
/// `logged`.
///
/// # Safety
/// `buffer` must be a decoded AHardwareBuffer.
pub(crate) unsafe fn picture_scale(
    buffer: *mut c_void,
    picture: UVec2,
    logged: &Cell<Option<UVec2>>,
) -> Vec2 {
    let Some(buffer_size) = (unsafe { crate::hardware_buffer_size(buffer) }) else {
        return Vec2::ONE;
    };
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

/// Foveal 4:4:4 inset: one `2 * size` x `size` picture holding each eye's `size` x `size`
/// square side by side, left eye first. `origins` are the top-left corners of those squares in
/// each eye's decoded picture (origin top-left, in decoded pixels).
#[derive(Clone, Copy)]
pub struct FovealInset {
    pub buffer: *mut c_void,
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

pub struct StagingRenderer {
    context: Rc<GraphicsContext>,
    program: gl::Program,
    view_idx_uloc: gl::UniformLocation,
    per_eye_uloc: gl::UniformLocation,
    picture_scale_uloc: gl::UniformLocation,
    surface_texture: gl::Texture,
    inset_program: gl::Program,
    inset_view_idx_uloc: gl::UniformLocation,
    inset_per_eye_uloc: gl::UniformLocation,
    inset_picture_scale_uloc: gl::UniformLocation,
    inset_edge_fade_uloc: gl::UniformLocation,
    inset_texture: gl::Texture,
    framebuffers: [gl::Framebuffer; 2],
    viewport_size: IVec2,
    /// The staging textures are 8-bit, so their pixels can be read back as RGBA bytes.
    inset_color_check: bool,
    last_inset_color_check: Cell<Option<Instant>>,
    /// Buffer size last reported as larger than the picture, so it is logged once.
    logged_padded_buffer: Cell<Option<UVec2>>,
}

impl StagingRenderer {
    pub fn new(
        context: Rc<GraphicsContext>,
        staging_textures: [gl::Texture; 2],
        view_resolution: UVec2,
        // The decoded picture is full-range BT.709 YCbCr that the driver converts to RGB as
        // limited range, clipping below 16 and above 235.
        fix_limited_range: bool,
        ten_bit: bool,
        inset_color_check: bool,
    ) -> Self {
        let gl = &context.gl_context;
        context.make_current();

        let mut extra_defines = Vec::new();
        if ten_bit {
            extra_defines.push("TEN_BIT_YUV".to_owned());
        }
        let program = create_program(
            gl,
            include_str!("../resources/staging_vertex.glsl"),
            &picture_fragment_shader(gl, "Staging", fix_limited_range, &extra_defines),
        );
        let inset_program = create_program(
            gl,
            include_str!("../resources/staging_vertex.glsl"),
            include_str!("../resources/staging_inset_fragment.glsl"),
        );

        unsafe {
            // This is an external surface and storage should not be initialized
            let surface_texture = ck!(gl.create_texture().unwrap());
            let inset_texture = ck!(gl.create_texture().unwrap());

            let mut framebuffers = vec![];
            for tex in staging_textures {
                let framebuffer = ck!(gl.create_framebuffer().unwrap());
                ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(framebuffer)));
                ck!(gl.framebuffer_texture_2d(
                    gl::DRAW_FRAMEBUFFER,
                    gl::COLOR_ATTACHMENT0,
                    gl::TEXTURE_2D,
                    Some(tex),
                    0,
                ));

                framebuffers.push(framebuffer);
            }

            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None));

            let view_idx_uloc = ck!(gl.get_uniform_location(program, "view_idx")).unwrap();
            let per_eye_uloc = ck!(gl.get_uniform_location(program, "per_eye")).unwrap();
            let picture_scale_uloc =
                ck!(gl.get_uniform_location(program, "picture_scale")).unwrap();
            let inset_view_idx_uloc =
                ck!(gl.get_uniform_location(inset_program, "view_idx")).unwrap();
            let inset_per_eye_uloc =
                ck!(gl.get_uniform_location(inset_program, "per_eye")).unwrap();
            let inset_picture_scale_uloc =
                ck!(gl.get_uniform_location(inset_program, "picture_scale")).unwrap();
            let inset_edge_fade_uloc =
                ck!(gl.get_uniform_location(inset_program, "edge_fade")).unwrap();

            Self {
                context,
                program,
                surface_texture,
                view_idx_uloc,
                per_eye_uloc,
                picture_scale_uloc,
                inset_program,
                inset_view_idx_uloc,
                inset_per_eye_uloc,
                inset_picture_scale_uloc,
                inset_edge_fade_uloc,
                inset_texture,
                framebuffers: framebuffers.try_into().unwrap(),
                viewport_size: view_resolution.as_ivec2(),
                inset_color_check,
                last_inset_color_check: Cell::new(None),
                logged_padded_buffer: Cell::new(None),
            }
        }
    }

    /// `foveal_inset` is drawn over both eyes after the full pictures are copied.
    #[allow(unused_variables)]
    pub fn render(
        &self,
        hardware_buffers: [*mut c_void; 2],
        per_eye: bool,
        foveal_inset: Option<FovealInset>,
    ) {
        let gl = &self.context.gl_context;
        self.context.make_current();

        unsafe {
            if per_eye {
                for eye in 0..2 {
                    let buffer = hardware_buffers[eye];
                    if buffer.is_null() {
                        continue;
                    }
                    let framebuffer = self.framebuffers[eye];
                    let picture_scale = picture_scale(
                        buffer,
                        self.viewport_size.as_uvec2(),
                        &self.logged_padded_buffer,
                    );
                    self.context.render_ahardwarebuffer_using_texture(
                        buffer,
                        self.surface_texture,
                        || {
                            ck!(gl.use_program(Some(self.program)));
                            ck!(gl.viewport(0, 0, self.viewport_size.x, self.viewport_size.y));
                            ck!(gl.disable(gl::SCISSOR_TEST));
                            ck!(gl.disable(gl::STENCIL_TEST));
                            ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(framebuffer)));
                            ck!(gl.active_texture(gl::TEXTURE0));
                            ck!(gl
                                .bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(self.surface_texture)));
                            ck!(gl.bind_sampler(0, None));
                            ck!(gl.uniform_1_i32(Some(&self.view_idx_uloc), eye as i32));
                            ck!(gl.uniform_1_i32(Some(&self.per_eye_uloc), 1));
                            ck!(gl.uniform_2_f32(
                                Some(&self.picture_scale_uloc),
                                picture_scale.x,
                                picture_scale.y
                            ));
                            ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                        },
                    );
                }
            } else if !hardware_buffers[0].is_null() {
                let picture = self.viewport_size.as_uvec2() * UVec2::new(2, 1);
                let picture_scale =
                    picture_scale(hardware_buffers[0], picture, &self.logged_padded_buffer);
                self.context.render_ahardwarebuffer_using_texture(
                    hardware_buffers[0],
                    self.surface_texture,
                    || {
                        ck!(gl.use_program(Some(self.program)));

                        ck!(gl.viewport(0, 0, self.viewport_size.x, self.viewport_size.y));
                        ck!(gl.disable(gl::SCISSOR_TEST));
                        ck!(gl.disable(gl::STENCIL_TEST));
                        ck!(gl.uniform_1_i32(Some(&self.per_eye_uloc), 0));
                        ck!(gl.uniform_2_f32(
                            Some(&self.picture_scale_uloc),
                            picture_scale.x,
                            picture_scale.y
                        ));

                        for (i, framebuffer) in self.framebuffers.iter().enumerate() {
                            ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(*framebuffer)));

                            ck!(gl.active_texture(gl::TEXTURE0));
                            ck!(gl
                                .bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(self.surface_texture)));
                            ck!(gl.bind_sampler(0, None));
                            ck!(gl.uniform_1_i32(Some(&self.view_idx_uloc), i as i32));
                            ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                        }
                    },
                )
            }
        };

        if let Some(inset) = foveal_inset {
            self.render_foveal_inset(inset);
        }
    }

    // The full copy draws a quad with uv = screen_uv * picture_scale, so FBO row r (GL window
    // coordinates, counted from the bottom) samples image row r of the decoded buffer, whose
    // row 0 is the top of the encoded picture. The staging texture therefore
    // stores encoded row y at FBO row y. The inset buffer has the same top-row-first layout,
    // so inset row j goes to FBO row origin.y + j: the viewport starts at the received
    // top-left origin unflipped. Its side-by-side uv mapping (per_eye = 0) selects the eye's
    // half, and with a size x size viewport every fragment lands on a texel center.
    #[allow(unused_variables)]
    fn render_foveal_inset(&self, inset: FovealInset) {
        let gl = &self.context.gl_context;
        let size = inset.size as i32;
        let check_colors = self.inset_color_check
            && self
                .last_inset_color_check
                .get()
                .is_none_or(|last| last.elapsed() >= INSET_COLOR_CHECK_INTERVAL);

        unsafe {
            self.context.render_ahardwarebuffer_using_texture(
                inset.buffer,
                self.inset_texture,
                || {
                    ck!(gl.use_program(Some(self.inset_program)));
                    ck!(gl.disable(gl::SCISSOR_TEST));
                    ck!(gl.disable(gl::STENCIL_TEST));
                    ck!(gl.active_texture(gl::TEXTURE0));
                    ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(self.inset_texture)));
                    ck!(gl.bind_sampler(0, None));
                    // Copied pixels must not blend with their neighbors.
                    ck!(gl.tex_parameter_i32(
                        GL_TEXTURE_EXTERNAL_OES,
                        gl::TEXTURE_MIN_FILTER,
                        gl::NEAREST as i32
                    ));
                    ck!(gl.tex_parameter_i32(
                        GL_TEXTURE_EXTERNAL_OES,
                        gl::TEXTURE_MAG_FILTER,
                        gl::NEAREST as i32
                    ));
                    ck!(gl.uniform_1_i32(Some(&self.inset_per_eye_uloc), 0));
                    // The inset buffer is exactly the inset picture.
                    ck!(gl.uniform_2_f32(Some(&self.inset_picture_scale_uloc), 1.0, 1.0));
                    ck!(gl.uniform_1_f32(Some(&self.inset_edge_fade_uloc), inset.edge_fade));
                    // The faded rim mixes with the H.264 picture; staging alpha stays 1.
                    ck!(gl.enable(gl::BLEND));
                    ck!(gl.blend_func_separate(
                        gl::SRC_ALPHA,
                        gl::ONE_MINUS_SRC_ALPHA,
                        gl::ZERO,
                        gl::ONE
                    ));
                    for (eye, framebuffer) in self.framebuffers.iter().enumerate() {
                        let origin = inset.origins[eye].as_ivec2();
                        let check = check_colors && eye == 0;
                        let h264 = check.then(|| read_rgba(gl, *framebuffer, origin, size));
                        ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(*framebuffer)));
                        ck!(gl.viewport(origin.x, origin.y, size, size));
                        ck!(gl.uniform_1_i32(Some(&self.inset_view_idx_uloc), eye as i32));
                        ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                        if let Some(h264) = h264 {
                            let drawn = read_rgba(gl, *framebuffer, origin, size);
                            log_inset_color_check(&h264, &drawn, size as usize, |index| {
                                inset_full_strength(index, size as usize, inset.edge_fade)
                            });
                        }
                    }
                    ck!(gl.disable(gl::BLEND));
                },
            );
        }
        // Re-arm only when something was drawn and checked.
        if check_colors && !inset.buffer.is_null() {
            self.last_inset_color_check.set(Some(Instant::now()));
        }
    }
}

/// Reads a `size` x `size` square of RGBA bytes from a staging framebuffer.
unsafe fn read_rgba(
    gl: &gl::Context,
    framebuffer: gl::Framebuffer,
    origin: IVec2,
    size: i32,
) -> Vec<u8> {
    let mut pixels = vec![0; (size * size * 4) as usize];
    unsafe {
        ck!(gl.bind_framebuffer(gl::READ_FRAMEBUFFER, Some(framebuffer)));
        ck!(gl.read_pixels(
            origin.x,
            origin.y,
            size,
            size,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            gl::PixelPackData::Slice(Some(&mut pixels)),
        ));
    }
    pixels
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

/// Compares the H.264 pixels under the inset with the inset pixels that replace them, per pixel
/// and per 8x8 block mean, and logs both affine fits `h264 = matrix * inset + offset`. A wrong
/// range or matrix in the H.264 path moves both fits off identity. Chroma detail lost to 4:2:0
/// moves only the per-pixel fit (gains below 1, cross terms), because block means keep it.
/// Pixels with a clipped channel and pixels where the inset is faded (`full_strength` false)
/// are left out, and so are blocks containing any of them. `size` is the square's side.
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

/// Solves `a * x = b` for three right-hand sides with Gauss-Jordan elimination and partial
/// pivoting. None when `a` is singular.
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
        let gl = &self.context.gl_context;
        self.context.make_current();

        unsafe {
            ck!(gl.delete_program(self.program));
            ck!(gl.delete_program(self.inset_program));
            ck!(gl.delete_texture(self.surface_texture));
            ck!(gl.delete_texture(self.inset_texture));
            for framebuffer in &self.framebuffers {
                ck!(gl.delete_framebuffer(*framebuffer));
            }
        }
    }
}
