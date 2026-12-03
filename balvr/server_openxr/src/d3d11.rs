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
                D3D11_BIND_UNORDERED_ACCESS, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
                D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_RESOURCE_MISC_TEXTURECUBE,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_D16_UNORM,
                    DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT,
                    DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R8G8B8A8_TYPELESS,
                    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
                    DXGI_FORMAT_R10G10B10A2_TYPELESS, DXGI_FORMAT_R10G10B10A2_UNORM,
                    DXGI_FORMAT_R11G11B10_FLOAT, DXGI_FORMAT_R16_TYPELESS,
                    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16B16A16_TYPELESS,
                    DXGI_FORMAT_R16G16B16A16_UNORM, DXGI_FORMAT_R24G8_TYPELESS,
                    DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS, DXGI_SAMPLE_DESC,
                },
                DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIDevice,
                IDXGIKeyedMutex, IDXGIResource1,
            },
        },
    },
    core::Interface,
};

use crate::xr_api as xr;

struct ResolveTarget {
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    format: DXGI_FORMAT,
    array_size: u32,
}

struct SharedColorExport {
    keyed: IDXGIKeyedMutex,
    shared: OwnedHandle,
}

pub struct SharedImage {
    texture: ID3D11Texture2D,
    resolve: Option<ResolveTarget>,
    export: Option<SharedColorExport>,
    pub width: u32,
    pub height: u32,
}

unsafe impl Send for SharedImage {}

impl SharedImage {
    pub fn texture_ptr(&self) -> *mut c_void {
        // The application borrows the texture for the acquired index. The swapchain keeps the
        // owning reference, so the pointer handed to xrEnumerateSwapchainImages must not Release
        // on the app's copy.
        self.texture.as_raw() as *mut c_void
    }

    pub fn shared_handle(&self) -> Option<u64> {
        self.export
            .as_ref()
            .map(|export| export.shared.as_raw_handle() as usize as u64)
    }

    /// The image's keyed mutex, for waiting on after the runtime lock is dropped.
    pub fn waiter(&self) -> ImageWait {
        ImageWait(self.export.as_ref().map(|export| export.keyed.clone()))
    }

    pub fn release(&self) -> windows::core::Result<()> {
        if let Some(resolve) = &self.resolve {
            for slice in 0..resolve.array_size {
                unsafe {
                    resolve.context.ResolveSubresource(
                        &resolve.texture,
                        slice,
                        &self.texture,
                        slice,
                        resolve.format,
                    );
                }
            }
        }
        match &self.export {
            Some(export) => unsafe { export.keyed.ReleaseSync(0) },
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

fn typeless_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => {
            Some(DXGI_FORMAT_R8G8B8A8_TYPELESS)
        }
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => {
            Some(DXGI_FORMAT_B8G8R8A8_TYPELESS)
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16B16A16_UNORM => {
            Some(DXGI_FORMAT_R16G16B16A16_TYPELESS)
        }
        DXGI_FORMAT_R10G10B10A2_UNORM => Some(DXGI_FORMAT_R10G10B10A2_TYPELESS),
        DXGI_FORMAT_R11G11B10_FLOAT => Some(DXGI_FORMAT_R11G11B10_FLOAT),
        DXGI_FORMAT_D32_FLOAT => Some(DXGI_FORMAT_R32_TYPELESS),
        DXGI_FORMAT_D24_UNORM_S8_UINT => Some(DXGI_FORMAT_R24G8_TYPELESS),
        DXGI_FORMAT_D32_FLOAT_S8X24_UINT => Some(DXGI_FORMAT_R32G8X24_TYPELESS),
        DXGI_FORMAT_D16_UNORM => Some(DXGI_FORMAT_R16_TYPELESS),
        _ => None,
    }
}

fn is_srgb_format(format: DXGI_FORMAT) -> bool {
    matches!(
        format,
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
    )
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

    pub fn adapter_luid(&self) -> Option<u64> {
        let dxgi: IDXGIDevice = self.device.cast().ok()?;
        let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
        let desc = unsafe { adapter.GetDesc() }.ok()?;
        let low = desc.AdapterLuid.LowPart as u64;
        let high = (desc.AdapterLuid.HighPart as u32 as u64) << 32;
        Some(low | high)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_images(
        &self,
        width: u32,
        height: u32,
        format: i64,
        sample_count: u32,
        face_count: u32,
        array_size: u32,
        mip_count: u32,
        usage: xr::SwapchainUsageFlags,
        static_image: bool,
    ) -> Result<Vec<SharedImage>, String> {
        let sample_count = sample_count.max(1);
        let is_cube = face_count == 6;
        let array_size = array_size
            .max(1)
            .saturating_mul(if is_cube { 6 } else { 1 });
        let mip_count = if sample_count > 1 {
            1
        } else {
            mip_count.max(1)
        };
        let depth = usage.contains(xr::SwapchainUsageFlags::DEPTH_STENCIL_ATTACHMENT)
            && !usage.contains(xr::SwapchainUsageFlags::COLOR_ATTACHMENT);
        let msaa_color = !depth && sample_count > 1;

        let mut bind = 0u32;
        if depth {
            bind |= D3D11_BIND_DEPTH_STENCIL.0 as u32;
            if usage.contains(xr::SwapchainUsageFlags::SAMPLED) {
                bind |= D3D11_BIND_SHADER_RESOURCE.0 as u32;
            }
        } else {
            // The compositor always samples color swapchains as SRVs; keep RTV unless the app
            // exclusively requested non-RT usage such as pure UAV/sampled.
            bind |= D3D11_BIND_SHADER_RESOURCE.0 as u32;
            if usage.contains(xr::SwapchainUsageFlags::COLOR_ATTACHMENT) || usage.0 == 0 {
                bind |= D3D11_BIND_RENDER_TARGET.0 as u32;
            }
            if usage.contains(xr::SwapchainUsageFlags::UNORDERED_ACCESS) && sample_count == 1 {
                bind |= D3D11_BIND_UNORDERED_ACCESS.0 as u32;
            }
        }

        let requested = DXGI_FORMAT(format as i32);
        // Use a typeless underlying texture when the app requests mutable views, UAVs on sRGB
        // formats (forbidden by D3D11 on typed sRGB), or sampled depth swapchains.
        let need_typeless = usage.contains(xr::SwapchainUsageFlags::MUTABLE_FORMAT)
            || (depth && usage.contains(xr::SwapchainUsageFlags::SAMPLED))
            || (!depth
                && usage.contains(xr::SwapchainUsageFlags::UNORDERED_ACCESS)
                && is_srgb_format(requested));
        let texture_format = if need_typeless {
            typeless_format(requested).unwrap_or(requested)
        } else {
            requested
        };

        // D3D11 forbids SHARED_NTHANDLE / SHARED_KEYEDMUTEX on MSAA textures. For MSAA color
        // swapchains we hand the app a local MSAA texture and resolve into a 1x shared texture
        // in `release()`.
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(1),
            Height: height.max(1),
            MipLevels: mip_count,
            ArraySize: array_size,
            Format: texture_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: sample_count,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: {
                let mut misc = if depth || msaa_color {
                    0
                } else {
                    D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32
                        | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32
                };
                if is_cube {
                    misc |= D3D11_RESOURCE_MISC_TEXTURECUBE.0 as u32;
                }
                misc
            },
        };

        let resolve_desc = msaa_color.then_some(D3D11_TEXTURE2D_DESC {
            Width: width.max(1),
            Height: height.max(1),
            MipLevels: 1,
            ArraySize: array_size,
            Format: requested,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32 | D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32
                | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
        });

        let image_count = if static_image { 1 } else { 3 };
        (0..image_count)
            .map(|_| self.create_one(&desc, resolve_desc.as_ref(), requested, !depth))
            .collect()
    }

    fn create_one(
        &self,
        desc: &D3D11_TEXTURE2D_DESC,
        resolve_desc: Option<&D3D11_TEXTURE2D_DESC>,
        resolve_format: DXGI_FORMAT,
        share: bool,
    ) -> Result<SharedImage, String> {
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(desc, None, Some(&mut texture)) }
            .map_err(|error| format!("CreateTexture2D failed: {error}"))?;
        let texture = texture.ok_or("CreateTexture2D returned null")?;

        let resolve = if let Some(rdesc) = resolve_desc {
            let mut rtex = None;
            unsafe { self.device.CreateTexture2D(rdesc, None, Some(&mut rtex)) }
                .map_err(|error| format!("CreateTexture2D (MSAA resolve) failed: {error}"))?;
            let rtex = rtex.ok_or("CreateTexture2D (MSAA resolve) returned null")?;
            let context = unsafe { self.device.GetImmediateContext() }
                .map_err(|error| format!("GetImmediateContext failed: {error}"))?;
            Some(ResolveTarget {
                context,
                texture: rtex,
                format: resolve_format,
                array_size: rdesc.ArraySize,
            })
        } else {
            None
        };

        let shared_texture = resolve.as_ref().map_or(&texture, |r| &r.texture);
        let export = if share {
            let resource: IDXGIResource1 = shared_texture
                .cast()
                .map_err(|error| format!("IDXGIResource1: {error}"))?;
            let keyed: IDXGIKeyedMutex = shared_texture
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
            Some(SharedColorExport {
                keyed,
                shared: unsafe { OwnedHandle::from_raw_handle(handle.0) },
            })
        } else {
            None
        };
        Ok(SharedImage {
            texture,
            resolve,
            export,
            width: desc.Width,
            height: desc.Height,
        })
    }

    pub fn raw_device_ptr(&self) -> *mut c_void {
        self.device.as_raw()
    }

    pub fn flush(&self) {
        unsafe {
            if let Ok(context) = self.device.GetImmediateContext() {
                context.Flush();
            }
        }
    }
}
