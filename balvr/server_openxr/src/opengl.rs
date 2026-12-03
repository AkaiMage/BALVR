//! `XR_KHR_opengl_enable` backend using `WGL_NV_DX_interop2` to share D3D11 textures with OpenGL.

use std::{
    ffi::{c_char, c_void},
    sync::Arc,
};

use windows::{
    Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA},
    core::PCSTR,
};

use crate::{
    d3d11::{GpuDevice, ImageWait, SharedImage},
    vulkan::create_d3d11_device_for_luid,
    xr_api as xr,
};

/// Supported OpenGL internal formats enumerated by `xrEnumerateSwapchainFormats`.
pub const OPENGL_SWAPCHAIN_FORMATS: [i64; 10] = [
    0x8C43, // GL_SRGB8_ALPHA8
    0x8058, // GL_RGBA8
    0x881A, // GL_RGBA16F
    0x805B, // GL_RGBA16
    0x8059, // GL_RGB10_A2
    0x8C3A, // GL_R11F_G11F_B10F
    0x8CAC, // GL_DEPTH_COMPONENT32F
    0x88F0, // GL_DEPTH24_STENCIL8
    0x8CAD, // GL_DEPTH32F_STENCIL8
    0x81A5, // GL_DEPTH_COMPONENT16
];

pub fn gl_format_to_dxgi(gl_format: i64) -> Option<i64> {
    Some(match gl_format {
        0x8C43 => 29, // GL_SRGB8_ALPHA8 -> DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        0x8058 => 28, // GL_RGBA8 -> DXGI_FORMAT_R8G8B8A8_UNORM
        0x881A => 10, // GL_RGBA16F -> DXGI_FORMAT_R16G16B16A16_FLOAT
        0x805B => 11, // GL_RGBA16 -> DXGI_FORMAT_R16G16B16A16_UNORM
        0x8059 => 24, // GL_RGB10_A2 -> DXGI_FORMAT_R10G10B10A2_UNORM
        0x8C3A => 26, // GL_R11F_G11F_B10F -> DXGI_FORMAT_R11G11B10_FLOAT
        0x8CAC => 40, // GL_DEPTH_COMPONENT32F -> DXGI_FORMAT_D32_FLOAT
        0x88F0 => 45, // GL_DEPTH24_STENCIL8 -> DXGI_FORMAT_D24_UNORM_S8_UINT
        0x8CAD => 20, // GL_DEPTH32F_STENCIL8 -> DXGI_FORMAT_D32_FLOAT_S8X24_UINT
        0x81A5 => 55, // GL_DEPTH_COMPONENT16 -> DXGI_FORMAT_D16_UNORM
        _ => return None,
    })
}

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_2D_ARRAY: u32 = 0x8C1A;
const GL_TEXTURE_2D_MULTISAMPLE: u32 = 0x9100;
const GL_TEXTURE_CUBE_MAP: u32 = 0x8513;
const WGL_ACCESS_READ_WRITE_NV: u32 = 0x0001;

type PfnWglGetProcAddress = unsafe extern "system" fn(*const c_char) -> *const c_void;
type PfnGlGenTextures = unsafe extern "system" fn(i32, *mut u32);
type PfnGlDeleteTextures = unsafe extern "system" fn(i32, *const u32);
type PfnGlFinish = unsafe extern "system" fn();
type PfnWglDxOpenDeviceNV = unsafe extern "system" fn(*mut c_void) -> *mut c_void;
type PfnWglDxCloseDeviceNV = unsafe extern "system" fn(*mut c_void) -> i32;
type PfnWglDxRegisterObjectNV =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32) -> *mut c_void;
type PfnWglDxUnregisterObjectNV = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
type PfnWglDxLockObjectsNV = unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> i32;
type PfnWglDxUnlockObjectsNV = unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> i32;

struct GlFns {
    gl_gen_textures: PfnGlGenTextures,
    gl_delete_textures: PfnGlDeleteTextures,
    gl_finish: PfnGlFinish,
    dx_close_device: PfnWglDxCloseDeviceNV,
    dx_register_object: PfnWglDxRegisterObjectNV,
    dx_unregister_object: PfnWglDxUnregisterObjectNV,
    dx_lock_objects: PfnWglDxLockObjectsNV,
    dx_unlock_objects: PfnWglDxUnlockObjectsNV,
    dx_device_handle: *mut c_void,
}

unsafe impl Send for GlFns {}
unsafe impl Sync for GlFns {}

impl Drop for GlFns {
    fn drop(&mut self) {
        if !self.dx_device_handle.is_null() {
            unsafe {
                (self.dx_close_device)(self.dx_device_handle);
            }
        }
    }
}

pub struct OpenGLDevice {
    fns: Arc<GlFns>,
    d3d11: GpuDevice,
}

unsafe impl Send for OpenGLDevice {}

pub struct OpenGLImage {
    fns: Arc<GlFns>,
    gl_texture: u32,
    interop_handle: *mut c_void,
    locked: bool,
    d3d11_image: SharedImage,
    pub width: u32,
    pub height: u32,
}

unsafe impl Send for OpenGLImage {}

impl Drop for OpenGLImage {
    fn drop(&mut self) {
        unsafe {
            if self.locked && !self.interop_handle.is_null() {
                let mut h = self.interop_handle;
                let _ = (self.fns.dx_unlock_objects)(self.fns.dx_device_handle, 1, &mut h);
            }
            if !self.interop_handle.is_null() {
                let _ =
                    (self.fns.dx_unregister_object)(self.fns.dx_device_handle, self.interop_handle);
            }
            if self.gl_texture != 0 {
                (self.fns.gl_delete_textures)(1, &self.gl_texture);
            }
        }
    }
}

impl OpenGLImage {
    pub fn gl_texture(&self) -> u32 {
        self.gl_texture
    }

    pub fn shared_handle(&self) -> Option<u64> {
        self.d3d11_image.shared_handle()
    }

    pub fn waiter(&self) -> ImageWait {
        self.d3d11_image.waiter()
    }

    pub fn on_wait_ready(&mut self) -> windows::core::Result<()> {
        if !self.locked && !self.interop_handle.is_null() {
            let mut h = self.interop_handle;
            unsafe {
                (self.fns.dx_lock_objects)(self.fns.dx_device_handle, 1, &mut h);
            }
            self.locked = true;
        }
        Ok(())
    }

    pub fn release(&mut self) -> windows::core::Result<()> {
        unsafe {
            (self.fns.gl_finish)();
            if self.locked && !self.interop_handle.is_null() {
                let mut h = self.interop_handle;
                (self.fns.dx_unlock_objects)(self.fns.dx_device_handle, 1, &mut h);
                self.locked = false;
            }
        }
        self.d3d11_image.release()
    }
}

unsafe fn wgl_fn<T>(wgl_get_proc: PfnWglGetProcAddress, name: &std::ffi::CStr) -> Option<T> {
    let ptr = unsafe { wgl_get_proc(name.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
}

impl OpenGLDevice {
    pub fn share(&self) -> Self {
        Self {
            fns: Arc::clone(&self.fns),
            d3d11: self.d3d11.share(),
        }
    }

    pub fn from_binding(
        binding: &xr::GraphicsBindingOpenGLWin32KHR,
        adapter_luid: u64,
    ) -> Result<Self, String> {
        if binding.h_dc.is_null() || binding.h_glrc.is_null() {
            return Err("null HDC/HGLRC in GraphicsBindingOpenGLWin32KHR".to_owned());
        }
        let opengl32 = unsafe { LoadLibraryA(PCSTR(c"opengl32.dll".as_ptr() as *const u8)) }
            .map_err(|e| format!("LoadLibraryA(opengl32.dll): {e}"))?;
        let get_gl = |name: &std::ffi::CStr| -> Result<*const c_void, String> {
            let p = unsafe { GetProcAddress(opengl32, PCSTR(name.as_ptr() as *const u8)) }
                .ok_or_else(|| format!("opengl32 missing {}", name.to_string_lossy()))?;
            Ok(p as *const c_void)
        };
        let wgl_get_proc: PfnWglGetProcAddress =
            unsafe { std::mem::transmute(get_gl(c"wglGetProcAddress")?) };
        let gl_gen_textures: PfnGlGenTextures =
            unsafe { std::mem::transmute(get_gl(c"glGenTextures")?) };
        let gl_delete_textures: PfnGlDeleteTextures =
            unsafe { std::mem::transmute(get_gl(c"glDeleteTextures")?) };
        let gl_finish: PfnGlFinish = unsafe { std::mem::transmute(get_gl(c"glFinish")?) };

        let dx_open_device: PfnWglDxOpenDeviceNV =
            unsafe { wgl_fn(wgl_get_proc, c"wglDXOpenDeviceNV") }
                .ok_or("WGL_NV_DX_interop2 (wglDXOpenDeviceNV) unavailable")?;
        let dx_close_device: PfnWglDxCloseDeviceNV =
            unsafe { wgl_fn(wgl_get_proc, c"wglDXCloseDeviceNV") }
                .ok_or("wglDXCloseDeviceNV unavailable")?;
        let dx_register_object: PfnWglDxRegisterObjectNV =
            unsafe { wgl_fn(wgl_get_proc, c"wglDXRegisterObjectNV") }
                .ok_or("wglDXRegisterObjectNV unavailable")?;
        let dx_unregister_object: PfnWglDxUnregisterObjectNV =
            unsafe { wgl_fn(wgl_get_proc, c"wglDXUnregisterObjectNV") }
                .ok_or("wglDXUnregisterObjectNV unavailable")?;
        let dx_lock_objects: PfnWglDxLockObjectsNV =
            unsafe { wgl_fn(wgl_get_proc, c"wglDXLockObjectsNV") }
                .ok_or("wglDXLockObjectsNV unavailable")?;
        let dx_unlock_objects: PfnWglDxUnlockObjectsNV =
            unsafe { wgl_fn(wgl_get_proc, c"wglDXUnlockObjectsNV") }
                .ok_or("wglDXUnlockObjectsNV unavailable")?;

        let d3d11 = create_d3d11_device_for_luid(adapter_luid)?;
        let dx_device_handle = unsafe { dx_open_device(d3d11.raw_device_ptr()) };
        if dx_device_handle.is_null() {
            return Err("wglDXOpenDeviceNV returned null".to_owned());
        }
        let fns = Arc::new(GlFns {
            gl_gen_textures,
            gl_delete_textures,
            gl_finish,
            dx_close_device,
            dx_register_object,
            dx_unregister_object,
            dx_lock_objects,
            dx_unlock_objects,
            dx_device_handle,
        });
        Ok(Self { fns, d3d11 })
    }

    pub fn adapter_luid(&self) -> Option<u64> {
        self.d3d11.adapter_luid()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_images(
        &self,
        width: u32,
        height: u32,
        gl_format: i64,
        sample_count: u32,
        face_count: u32,
        array_size: u32,
        mip_count: u32,
        usage: xr::SwapchainUsageFlags,
        static_image: bool,
    ) -> Result<Vec<OpenGLImage>, String> {
        let dxgi_format = gl_format_to_dxgi(gl_format)
            .ok_or_else(|| format!("unsupported OpenGL swapchain format {gl_format:#x}"))?;
        let d3d11_images = self.d3d11.create_images(
            width,
            height,
            dxgi_format,
            sample_count,
            face_count,
            array_size,
            mip_count,
            usage,
            static_image,
        )?;
        let target = if face_count == 6 {
            GL_TEXTURE_CUBE_MAP
        } else if sample_count > 1 {
            GL_TEXTURE_2D_MULTISAMPLE
        } else if array_size > 1 {
            GL_TEXTURE_2D_ARRAY
        } else {
            GL_TEXTURE_2D
        };
        let mut out = Vec::with_capacity(d3d11_images.len());
        for d3d11_img in d3d11_images {
            let mut gl_texture = 0u32;
            unsafe { (self.fns.gl_gen_textures)(1, &mut gl_texture) };
            let interop_handle = unsafe {
                (self.fns.dx_register_object)(
                    self.fns.dx_device_handle,
                    d3d11_img.texture_ptr(),
                    gl_texture,
                    target,
                    WGL_ACCESS_READ_WRITE_NV,
                )
            };
            if interop_handle.is_null() {
                unsafe { (self.fns.gl_delete_textures)(1, &gl_texture) };
                return Err("wglDXRegisterObjectNV failed".to_owned());
            }
            out.push(OpenGLImage {
                fns: Arc::clone(&self.fns),
                gl_texture,
                interop_handle,
                locked: false,
                width: d3d11_img.width,
                height: d3d11_img.height,
                d3d11_image: d3d11_img,
            });
        }
        Ok(out)
    }
}
