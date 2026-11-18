//! D3D11 swapchain images shared with the compositor process.

use std::{
    ffi::c_void,
    mem::ManuallyDrop,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};

use windows::{
    Win32::{
        Foundation::{S_OK, WAIT_TIMEOUT},
        Graphics::{
            Direct3D11::{
                D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC},
                DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIKeyedMutex,
                IDXGIResource1,
            },
        },
    },
    core::Interface,
};

pub struct SharedImage {
    texture: ID3D11Texture2D,
    keyed: Option<IDXGIKeyedMutex>,
    shared: Option<OwnedHandle>,
    pub width: u32,
    pub height: u32,
}

impl SharedImage {
    pub fn texture_ptr(&self) -> *mut c_void {
        // The application borrows the texture for the acquired index. The swapchain keeps the
        // owning reference, so the pointer handed to xrEnumerateSwapchainImages must not Release
        // on the app's copy.
        self.texture.as_raw() as *mut c_void
    }

    pub fn shared_handle(&self) -> Option<u64> {
        self.shared
            .as_ref()
            .map(|handle| handle.as_raw_handle() as usize as u64)
    }

    /// The image's keyed mutex, for waiting on after the runtime lock is dropped.
    pub fn waiter(&self) -> ImageWait {
        ImageWait(self.keyed.clone())
    }

    pub fn release(&self) -> windows::core::Result<()> {
        match &self.keyed {
            Some(keyed) => unsafe { keyed.ReleaseSync(0) },
            None => Ok(()),
        }
    }
}

pub struct ImageWait(Option<IDXGIKeyedMutex>);

impl ImageWait {
    /// Both the game and compositor acquire and release key 0. An image the compositor
    /// never reads is just as reusable as an image that was submitted.
    pub fn acquire(&self, timeout_ms: u32) -> Result<bool, ()> {
        let Some(keyed) = &self.0 else {
            return Ok(true);
        };
        // AcquireSync reports WAIT_TIMEOUT and WAIT_ABANDONED as success HRESULTs.
        let result = unsafe { (keyed.vtable().AcquireSync)(keyed.as_raw(), 0, timeout_ms) };
        if result == S_OK {
            Ok(true)
        } else if result.0 == WAIT_TIMEOUT.0 as i32 {
            Ok(false)
        } else {
            Err(())
        }
    }
}

pub struct GpuDevice {
    device: ID3D11Device,
}

unsafe impl Send for GpuDevice {}

impl GpuDevice {
    pub fn share(&self) -> Self {
        Self {
            device: self.device.clone(),
        }
    }

    pub fn from_raw(device: *mut c_void) -> Option<Self> {
        if device.is_null() {
            return None;
        }
        unsafe {
            let borrowed = ID3D11Device::from_raw(device as *mut _);
            let owned = borrowed.clone();
            let _keep_app_ref = ManuallyDrop::new(borrowed);
            Some(Self { device: owned })
        }
    }

    pub fn create_images(
        &self,
        width: u32,
        height: u32,
        format: i64,
        sample_count: u32,
        array_size: u32,
        mip_count: u32,
        depth: bool,
    ) -> Result<Vec<SharedImage>, String> {
        let sample_count = sample_count.max(1);
        let array_size = array_size.max(1);
        let mip_count = mip_count.max(1);
        let bind = if depth {
            D3D11_BIND_DEPTH_STENCIL.0 as u32
        } else {
            D3D11_BIND_SHADER_RESOURCE.0 as u32 | D3D11_BIND_RENDER_TARGET.0 as u32
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(1),
            Height: height.max(1),
            MipLevels: mip_count,
            ArraySize: array_size,
            Format: DXGI_FORMAT(format as i32),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: sample_count,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: if depth {
                0
            } else {
                D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32
                    | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32
            },
        };

        (0..3).map(|_| self.create_one(&desc, !depth)).collect()
    }

    fn create_one(&self, desc: &D3D11_TEXTURE2D_DESC, share: bool) -> Result<SharedImage, String> {
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(desc, None, Some(&mut texture)) }
            .map_err(|error| format!("CreateTexture2D failed: {error}"))?;
        let texture = texture.ok_or("CreateTexture2D returned null")?;

        let (shared, keyed) = if share {
            let resource: IDXGIResource1 = texture
                .cast()
                .map_err(|error| format!("IDXGIResource1: {error}"))?;
            let keyed: IDXGIKeyedMutex = texture
                .cast()
                .map_err(|error| format!("IDXGIKeyedMutex: {error}"))?;
            let handle = unsafe {
                resource.CreateSharedHandle(
                    None,
                    DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                    None,
                )
            }
            .map_err(|error| format!("CreateSharedHandle failed: {error}"))?;
            (
                Some(unsafe { OwnedHandle::from_raw_handle(handle.0) }),
                Some(keyed),
            )
        } else {
            (None, None)
        };
        Ok(SharedImage {
            texture,
            keyed,
            shared,
            width: desc.Width,
            height: desc.Height,
        })
    }

    pub fn flush(&self) {
        unsafe {
            if let Ok(context) = self.device.GetImmediateContext() {
                context.Flush();
            }
        }
    }
}
