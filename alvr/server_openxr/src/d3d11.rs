//! D3D11 swapchain images shared with the compositor process.

use std::{ffi::c_void, mem::ManuallyDrop};

use windows::{
    Win32::{
        Foundation::{CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE},
        Graphics::{
            Direct3D11::{
                D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC},
                IDXGIKeyedMutex, IDXGIResource1, DXGI_SHARED_RESOURCE_READ,
                DXGI_SHARED_RESOURCE_WRITE,
            },
        },
        System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE},
    },
    core::Interface,
};

use crate::ipc::SendHandle;

pub struct SharedImage {
    texture: ID3D11Texture2D,
    keyed: Option<IDXGIKeyedMutex>,
    remote_handle: u64,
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

    pub fn remote_handle(&self) -> u64 {
        self.remote_handle
    }

    pub fn acquire(&self, timeout_ms: u32) -> bool {
        let Some(keyed) = &self.keyed else {
            return true;
        };
        unsafe { keyed.AcquireSync(0, timeout_ms).is_ok() }
    }

    pub fn release_for_compositor(&self) {
        if let Some(keyed) = &self.keyed {
            unsafe { keyed.ReleaseSync(1).ok() };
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
        compositor: &SendHandle,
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
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32
                | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
        };

        let mut images = Vec::with_capacity(3);
        for _ in 0..3 {
            images.push(self.create_one(&desc, compositor)?);
        }
        Ok(images)
    }

    fn create_one(
        &self,
        desc: &D3D11_TEXTURE2D_DESC,
        compositor: &SendHandle,
    ) -> Result<SharedImage, String> {
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(desc, None, Some(&mut texture)) }
            .map_err(|error| format!("CreateTexture2D failed: {error}"))?;
        let texture = texture.ok_or("CreateTexture2D returned null")?;

        let resource1: IDXGIResource1 = texture
            .cast()
            .map_err(|error| format!("IDXGIResource1: {error}"))?;
        let local = unsafe {
            resource1.CreateSharedHandle(
                None,
                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                None,
            )
        }
        .map_err(|error| format!("CreateSharedHandle failed: {error}"))?;

        let remote_handle = duplicate_to_process(local, compositor)?;
        drop(resource1);

        let keyed = texture.cast::<IDXGIKeyedMutex>().ok();
        Ok(SharedImage {
            texture,
            keyed,
            remote_handle,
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

fn duplicate_to_process(local: HANDLE, compositor: &SendHandle) -> Result<u64, String> {
    unsafe {
        let process = OpenProcess(PROCESS_DUP_HANDLE, false, compositor.pid)
            .map_err(|error| format!("OpenProcess({}) failed: {error}", compositor.pid))?;
        let mut remote = HANDLE(std::ptr::null_mut());
        let duplicated = DuplicateHandle(
            GetCurrentProcess(),
            local,
            process,
            &mut remote,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        );
        let _ = CloseHandle(local);
        let _ = CloseHandle(process);
        duplicated.map_err(|error| format!("DuplicateHandle failed: {error}"))?;
        Ok(remote.0 as usize as u64)
    }
}
