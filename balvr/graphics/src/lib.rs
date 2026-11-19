mod desktop;
mod lobby;
mod staging;
mod stream;

pub use desktop::*;
pub use lobby::*;
pub use staging::FovealInset;
pub use stream::*;

use balvr_common::{
    DeviceMotion, Fov, Pose,
    glam::{Mat4, UVec2, Vec4},
};
use glow::{self as gl, HasContext};
use khronos_egl as egl;
use std::{ffi::c_void, ptr};
use wgpu::{
    Device, Extent3d, Instance, Queue, Texture, TextureDescriptor, TextureDimension, TextureFormat,
    TextureUsages, TextureView,
};

pub const SDR_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;
pub const SDR_FORMAT_GL: u32 = gl::RGBA8;
pub const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
pub const MAX_PUSH_CONSTANTS_SIZE: u32 = 128;

type CreateImageFn = unsafe extern "C" fn(
    egl::EGLDisplay,
    egl::EGLContext,
    egl::Enum,
    egl::EGLClientBuffer,
    *const egl::Int,
) -> egl::EGLImage;
type DestroyImageFn = unsafe extern "C" fn(egl::EGLDisplay, egl::EGLImage) -> egl::Boolean;
type GetNativeClientBufferFn = unsafe extern "C" fn(*const c_void) -> egl::EGLClientBuffer;
type ImageTargetTexture2DFn = unsafe extern "C" fn(egl::Enum, egl::EGLImage);

pub struct HandData {
    pub grip_motion: Option<DeviceMotion>,
    /// Un-offset OpenXR `/input/grip/pose` straight from the headset runtime (without SteamVR's
    /// controller pose offset workaround).
    pub raw_grip_motion: Option<DeviceMotion>,
    /// Un-offset OpenXR `/input/aim/pose` straight from the headset runtime, with rigid-body
    /// lever-arm velocity derived from `raw_grip_motion`.
    pub raw_aim_motion: Option<DeviceMotion>,
    pub detached_grip_motion: Option<DeviceMotion>,
    pub skeleton_joints: Option<[Pose; 26]>,
}

/// Logs a pending GL error and returns whether there was none. Debug builds abort on errors so
/// they surface immediately; release builds keep running.
pub fn check_error(gl: &gl::Context, message_context: &str) -> bool {
    let err = unsafe { gl.get_error() };
    if err != glow::NO_ERROR {
        balvr_common::error!("gl error {message_context} -> {err}");
        if cfg!(debug_assertions) {
            std::process::abort();
        }
        return false;
    }
    true
}

macro_rules! ck {
    ($gl_ctx:ident.$($gl_cmd:tt)*) => {{
        let res = $gl_ctx.$($gl_cmd)*;

        #[cfg(debug_assertions)]
        crate::check_error(&$gl_ctx, &format!("{}:{}: {}", file!(), line!(), stringify!($($gl_cmd)*)));

        res
    }};
}
pub(crate) use ck;

/// Size in pixels of an AHardwareBuffer. A decoded buffer can be larger than the picture: the
/// decoder allocates the coded size, and the stream's cropping (e.g. HEVC's conformance window)
/// is not part of the buffer. None off Android, for a null buffer or a buffer without a size.
///
/// # Safety
/// `buffer` must be null or a valid AHardwareBuffer.
pub unsafe fn hardware_buffer_size(buffer: *const c_void) -> Option<UVec2> {
    #[cfg(target_os = "android")]
    {
        #[repr(C)]
        struct AHardwareBufferDesc {
            width: u32,
            height: u32,
            layers: u32,
            format: u32,
            usage: u64,
            stride: u32,
            rfu0: u32,
            rfu1: u64,
        }
        #[link(name = "android")]
        unsafe extern "C" {
            fn AHardwareBuffer_describe(buffer: *const c_void, desc: *mut AHardwareBufferDesc);
        }
        if buffer.is_null() {
            return None;
        }
        let mut desc = AHardwareBufferDesc {
            width: 0,
            height: 0,
            layers: 0,
            format: 0,
            usage: 0,
            stride: 0,
            rfu0: 0,
            rfu1: 0,
        };
        // Safety: the caller passes a valid AHardwareBuffer; null is handled above.
        unsafe { AHardwareBuffer_describe(buffer, &mut desc) };
        (desc.width > 0 && desc.height > 0).then(|| UVec2::new(desc.width, desc.height))
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = buffer;
        None
    }
}

fn projection_from_fov(fov: Fov) -> Mat4 {
    const NEAR: f32 = 0.1;

    let tanl = f32::tan(fov.left);
    let tanr = f32::tan(fov.right);
    let tanu = f32::tan(fov.up);
    let tand = f32::tan(fov.down);
    let a = 2.0 / (tanr - tanl);
    let b = 2.0 / (tanu - tand);
    let c = (tanr + tanl) / (tanr - tanl);
    let d = (tanu + tand) / (tanu - tand);

    // note: for wgpu compatibility, the b and d components should be flipped. Maybe a bug in the
    // viewport handling in wgpu?
    Mat4::from_cols(
        Vec4::new(a, 0.0, c, 0.0),
        Vec4::new(0.0, -b, -d, 0.0),
        Vec4::new(0.0, 0.0, -1.0, -NEAR),
        Vec4::new(0.0, 0.0, -1.0, 0.0),
    )
    .transpose()
}

pub fn choose_swapchain_format(supported_formats: &[u32], enable_hdr: bool) -> u32 {
    // Priority-sorted list of swapchain formats we'll accept--
    let mut app_supported_swapchain_formats = vec![gl::SRGB8_ALPHA8, gl::RGBA8];

    // float16 is required for HDR output. However, float16 swapchains
    // have a high perf cost, so only use these if HDR is enabled.
    if enable_hdr {
        app_supported_swapchain_formats.insert(0, gl::RGBA16F);
    }

    for format in app_supported_swapchain_formats {
        if supported_formats.contains(&format) {
            return format;
        }
    }

    // If we can't enumerate, default to a required format
    gl::RGBA8
}

pub fn gl_format_to_wgpu(format: u32) -> TextureFormat {
    match format {
        gl::SRGB8_ALPHA8 => TextureFormat::Rgba8UnormSrgb,
        gl::RGBA8 => TextureFormat::Rgba8Unorm,
        gl::RGBA16F => TextureFormat::Rgba16Float,
        _ => panic!("Unsupported GL format: {format}"),
    }
}

pub fn create_texture(device: &Device, resolution: UVec2, format: TextureFormat) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: None,
        size: Extent3d {
            width: resolution.x,
            height: resolution.y,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn create_texture_from_gles(
    device: &Device,
    texture: u32,
    resolution: UVec2,
    format: TextureFormat,
) -> Texture {
    use std::num::NonZeroU32;
    use wgpu::{
        TextureUses,
        hal::{self, MemoryFlags, api},
    };

    let size = Extent3d {
        width: resolution.x,
        height: resolution.y,
        depth_or_array_layers: 1,
    };

    unsafe {
        let hal_texture = device.as_hal::<api::Gles, _, _>(|device| {
            device.unwrap().texture_from_raw(
                NonZeroU32::new(texture).unwrap(),
                &hal::TextureDescriptor {
                    label: None,
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format,
                    usage: TextureUses::COLOR_TARGET,
                    memory_flags: MemoryFlags::empty(),
                    view_formats: vec![],
                },
                Some(Box::new(|| ())),
            )
        });

        device.create_texture_from_hal::<api::Gles>(
            hal_texture,
            &TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
        )
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn create_texture_from_gles(_: &Device, _: u32, _: UVec2, _: TextureFormat) -> Texture {
    unimplemented!()
}

// This is used to convert OpenXR swapchains to wgpu
pub fn create_gl_swapchain(
    device: &Device,
    gl_textures: &[u32],
    resolution: UVec2,
    format: TextureFormat,
) -> Vec<TextureView> {
    gl_textures
        .iter()
        .map(|gl_tex| {
            create_texture_from_gles(device, *gl_tex, resolution, format)
                .create_view(&Default::default())
        })
        .collect()
}

pub struct GraphicsContext {
    _instance: Instance,

    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    adapter: wgpu::Adapter,

    device: Device,
    queue: Queue,
    pub egl_display: egl::Display,
    pub egl_config: egl::Config,
    pub egl_context: egl::Context,
    pub gl_context: gl::Context,

    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    dummy_surface: egl::Surface,

    create_image: CreateImageFn,
    destroy_image: DestroyImageFn,
    get_native_client_buffer: GetNativeClientBufferFn,
    image_target_texture_2d: ImageTargetTexture2DFn,
}

impl GraphicsContext {
    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    pub fn new_gl() -> Self {
        use std::mem;
        use wgpu::{
            Backends, DeviceDescriptor, Features, InstanceDescriptor, InstanceFlags, Limits,
            MemoryHints, Trace, hal::api,
        };

        const CREATE_IMAGE_FN_STR: &str = "eglCreateImageKHR";
        const DESTROY_IMAGE_FN_STR: &str = "eglDestroyImageKHR";
        const GET_NATIVE_CLIENT_BUFFER_FN_STR: &str = "eglGetNativeClientBufferANDROID";
        const IMAGE_TARGET_TEXTURE_2D_FN_STR: &str = "glEGLImageTargetTexture2DOES";

        let flags = if cfg!(debug_assertions) {
            InstanceFlags::DEBUG | InstanceFlags::VALIDATION
        } else {
            InstanceFlags::empty()
        };

        let instance = Instance::new(&InstanceDescriptor {
            backends: Backends::GL,
            flags,
            ..Default::default()
        });

        let adapter = instance
            .enumerate_adapters(Backends::GL)
            .into_iter()
            .next()
            .expect("No OpenGL ES adapter available");
        let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
            label: None,
            required_features: Features::PUSH_CONSTANTS,
            required_limits: Limits {
                max_push_constant_size: MAX_PUSH_CONSTANTS_SIZE,
                ..adapter.limits()
            },
            memory_hints: MemoryHints::Performance,
            trace: Trace::Off,
        }))
        .unwrap();

        let raw_instance = unsafe { instance.as_hal::<api::Gles>() }.unwrap();

        let egl_display = raw_instance.raw_display();
        let egl_config = raw_instance.egl_config();

        let (
            egl_context,
            gl_context,
            dummy_surface,
            create_image,
            destroy_image,
            get_native_client_buffer,
            image_target_texture_2d,
        ) = unsafe {
            adapter.as_hal::<api::Gles, _, _>(|raw_adapter| {
                let adapter_context = raw_adapter.unwrap().adapter_context();
                let egl_instance = adapter_context.egl_instance().unwrap();

                let egl_context = egl::Context::from_ptr(adapter_context.raw_context());

                const PBUFFER_ATTRIBS: [i32; 5] = [egl::WIDTH, 16, egl::HEIGHT, 16, egl::NONE];
                let dummy_surface = egl_instance
                    .create_pbuffer_surface(egl_display, egl_config, &PBUFFER_ATTRIBS)
                    .unwrap();

                egl_instance
                    .make_current(
                        egl_display,
                        Some(dummy_surface),
                        Some(dummy_surface),
                        Some(egl_context),
                    )
                    .unwrap();

                let gl_context = gl::Context::from_loader_function(|fn_name| {
                    egl_instance
                        .get_proc_address(fn_name)
                        .map_or(ptr::null(), |f| f as *const c_void)
                });

                let get_fn_ptr = |fn_name| {
                    let ptr = egl_instance
                        .get_proc_address(fn_name)
                        .map_or(ptr::null(), |f| f as *const c_void);
                    // Transmuting a null pointer into a function pointer is undefined behavior.
                    assert!(
                        !ptr.is_null(),
                        "Missing EGL/GL extension function {fn_name}"
                    );
                    ptr
                };

                let create_image: CreateImageFn = mem::transmute(get_fn_ptr(CREATE_IMAGE_FN_STR));
                let destroy_image: DestroyImageFn =
                    mem::transmute(get_fn_ptr(DESTROY_IMAGE_FN_STR));
                let get_native_client_buffer: GetNativeClientBufferFn =
                    mem::transmute(get_fn_ptr(GET_NATIVE_CLIENT_BUFFER_FN_STR));
                let image_target_texture_2d: ImageTargetTexture2DFn =
                    mem::transmute(get_fn_ptr(IMAGE_TARGET_TEXTURE_2D_FN_STR));

                (
                    egl_context,
                    gl_context,
                    dummy_surface,
                    create_image,
                    destroy_image,
                    get_native_client_buffer,
                    image_target_texture_2d,
                )
            })
        };

        Self {
            _instance: instance,
            adapter,
            device,
            queue,
            egl_display,
            egl_config,
            egl_context,
            gl_context,
            dummy_surface,
            create_image,
            destroy_image,
            get_native_client_buffer,
            image_target_texture_2d,
        }
    }

    #[cfg(any(windows, target_os = "macos", target_os = "ios"))]
    pub fn new_gl() -> Self {
        unimplemented!()
    }

    pub fn make_current(&self) {
        #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
        unsafe {
            self.adapter
                .as_hal::<wgpu::hal::api::Gles, _, _>(|raw_adapter| {
                    let egl_instance = raw_adapter
                        .unwrap()
                        .adapter_context()
                        .egl_instance()
                        .unwrap();

                    egl_instance
                        .make_current(
                            self.egl_display,
                            Some(self.dummy_surface),
                            Some(self.dummy_surface),
                            Some(self.egl_context),
                        )
                        .unwrap();
                })
        };
    }

    /// Makes this context current and flushes its GL commands. wgpu draws on this context; a
    /// later read of the same texture has to follow them.
    pub fn flush_gl(&self) {
        self.make_current();
        #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
        unsafe {
            self.gl_context.flush();
        }
    }

    /// # Safety
    /// `buffer` must be a valid AHardwareBuffer.
    /// `texture` must be a valid GL texture.
    pub unsafe fn render_ahardwarebuffer_using_texture(
        &self,
        buffer: *const c_void,
        texture: gl::Texture,
        render_cb: impl FnOnce(),
    ) {
        const EGL_NATIVE_BUFFER_ANDROID: u32 = 0x3140;

        if !buffer.is_null() {
            let client_buffer = unsafe { (self.get_native_client_buffer)(buffer) };
            if client_buffer.is_null() {
                balvr_common::warn!("eglGetNativeClientBufferANDROID failed, skipping frame");
                return;
            }

            let image = unsafe {
                (self.create_image)(
                    self.egl_display.as_ptr(),
                    egl::NO_CONTEXT,
                    EGL_NATIVE_BUFFER_ANDROID,
                    client_buffer,
                    ptr::null(),
                )
            };
            if image.is_null() {
                balvr_common::warn!("eglCreateImageKHR failed, skipping frame");
                return;
            }

            // Drain any unrelated pending GL error before checking texture binding below.
            while unsafe { self.gl_context.get_error() } != glow::NO_ERROR {}

            unsafe {
                self.gl_context
                    .bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(texture))
            };
            let mut ok = check_error(&self.gl_context, "bind texture OES");

            if ok {
                unsafe { (self.image_target_texture_2d)(GL_TEXTURE_EXTERNAL_OES, image) };
                ok = check_error(&self.gl_context, "image_target_texture_2d");
            }

            if ok {
                render_cb();
            } else {
                balvr_common::warn!("Failed to bind decoder image, skipping frame");
            }

            unsafe { (self.destroy_image)(self.egl_display.as_ptr(), image) };
        }
    }
}

#[cfg(not(windows))]
impl Default for GraphicsContext {
    fn default() -> Self {
        Self::new_gl()
    }
}
