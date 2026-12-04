//! D3D12 swapchain images shared with the D3D11 compositor process via NT shared handles and
//! `ID3D12Fence` / `ID3D11Fence` GPU synchronization.

use std::{
    ffi::c_void,
    mem::ManuallyDrop,
    num::NonZeroU64,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::Arc,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{GENERIC_ALL, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Graphics::{
            Direct3D12::{
                D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
                D3D12_FENCE_FLAG_SHARED, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_FLAG_SHARED,
                D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_MEMORY_POOL_UNKNOWN,
                D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
                D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
                D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_DEPTH_WRITE,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_RESOLVE_SOURCE,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATES,
                D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_TEXTURE_LAYOUT_UNKNOWN,
                ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Device,
                ID3D12DeviceChild, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Resource,
            },
            Dxgi::Common::{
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
        },
        System::Threading::{CreateEventW, WaitForSingleObject},
    },
    core::{Interface, PCWSTR},
};

use crate::xr_api as xr;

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

fn record_transition(
    list: &ID3D12GraphicsCommandList,
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    if before == after {
        return;
    }
    let mut barriers = [D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(resource.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }];
    unsafe {
        list.ResourceBarrier(&barriers);
        ManuallyDrop::drop(&mut (*barriers[0].Anonymous.Transition).pResource);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirectBarrierState {
    AppState,
    Common,
}

enum ResourceLayout {
    Direct {
        wait_alloc: ID3D12CommandAllocator,
        wait_list: ID3D12GraphicsCommandList,
        state: DirectBarrierState,
    },
    MsaaResolve {
        resolve_texture: ID3D12Resource,
        resolve_format: DXGI_FORMAT,
        array_size: u32,
    },
}

#[derive(Clone, Copy)]
enum FenceOwnership {
    Unused,
    AppOwned {
        wait_fence: Option<NonZeroU64>,
    },
    Released {
        release_fence: NonZeroU64,
    },
    CompositorInFlight {
        release_fence: Option<NonZeroU64>,
        done_fence: NonZeroU64,
        prev_done_fence: Option<NonZeroU64>,
    },
}

impl FenceOwnership {
    fn wait_target(self) -> u64 {
        match self {
            Self::Unused | Self::AppOwned { .. } => 0,
            Self::Released { release_fence } => release_fence.get(),
            Self::CompositorInFlight { done_fence, .. } => done_fence.get(),
        }
    }

    fn release_fence(self) -> Option<NonZeroU64> {
        match self {
            Self::Unused | Self::AppOwned { .. } => None,
            Self::Released { release_fence } => Some(release_fence),
            Self::CompositorInFlight { release_fence, .. } => release_fence,
        }
    }

    fn drop_wait_target(self) -> u64 {
        match self {
            Self::Unused => 0,
            Self::AppOwned { wait_fence } => wait_fence.map_or(0, NonZeroU64::get),
            Self::Released { release_fence } => release_fence.get(),
            Self::CompositorInFlight { release_fence, .. } => {
                release_fence.map_or(0, NonZeroU64::get)
            }
        }
    }
}

fn wait_for_fence(
    fence: &ID3D12Fence,
    raw_event: HANDLE,
    expected: u64,
    timeout_ms: u32,
) -> Result<bool, ()> {
    let deadline = if timeout_ms == u32::MAX {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(u64::from(timeout_ms)))
    };
    loop {
        let completed = unsafe { fence.GetCompletedValue() };
        if completed == u64::MAX {
            return Err(());
        }
        if completed >= expected {
            return Ok(true);
        }
        let remaining_ms = match deadline {
            None => u32::MAX,
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    return Ok(false);
                }
                dl.saturating_duration_since(now)
                    .as_millis()
                    .min(u128::from(u32::MAX - 1)) as u32
            }
        };
        if unsafe { fence.SetEventOnCompletion(expected, raw_event) }.is_err() {
            return Err(());
        }
        let res = unsafe { WaitForSingleObject(raw_event, remaining_ms) };
        if res == WAIT_OBJECT_0 {
            // Re-check GetCompletedValue() in case a stale auto-reset signal from an earlier
            // timed-out wait woke WaitForSingleObject before `expected` was reached.
            continue;
        } else if res == WAIT_TIMEOUT {
            let completed = unsafe { fence.GetCompletedValue() };
            if completed == u64::MAX {
                return Err(());
            }
            return Ok(completed >= expected);
        } else {
            return Err(());
        }
    }
}

struct SharedSync {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    fence_handle: OwnedHandle,
    event: Arc<OwnedHandle>,
    release_alloc: ID3D12CommandAllocator,
    release_list: ID3D12GraphicsCommandList,
    shared: OwnedHandle,
    layout: ResourceLayout,
    app_state: D3D12_RESOURCE_STATES,
    fence_value: u64,
    ownership: FenceOwnership,
}

pub struct D3D12Image {
    texture: ID3D12Resource,
    sync: Option<SharedSync>,
    pub width: u32,
    pub height: u32,
}

unsafe impl Send for D3D12Image {}

impl Drop for D3D12Image {
    fn drop(&mut self) {
        if let Some(sync) = &self.sync {
            let target = sync.ownership.drop_wait_target();
            if target > 0 {
                let raw_event = HANDLE(sync.event.as_raw_handle());
                let _ = wait_for_fence(&sync.fence, raw_event, target, 500);
            }
        }
    }
}

impl D3D12Image {
    pub fn texture_ptr(&self) -> *mut c_void {
        self.texture.as_raw() as *mut c_void
    }

    pub fn shared_handle(&self) -> Option<u64> {
        self.sync
            .as_ref()
            .map(|sync| sync.shared.as_raw_handle() as usize as u64)
    }

    pub fn fence_handle(&self) -> Option<u64> {
        self.sync
            .as_ref()
            .map(|sync| sync.fence_handle.as_raw_handle() as usize as u64)
    }

    /// Snapshot of the fence and target value to wait on after the runtime lock is dropped.
    pub fn waiter(&self) -> D3D12ImageWait {
        let pending = self.sync.as_ref().and_then(|sync| {
            let expected = sync.ownership.wait_target();
            (expected > 0).then(|| PendingFenceWait {
                fence: sync.fence.clone(),
                event: Arc::clone(&sync.event),
                expected,
            })
        });
        D3D12ImageWait(pending)
    }

    /// Called once `D3D12ImageWait::wait` completes. Transitions a 1x color image back from
    /// `COMMON` to the OpenXR-required app resource state (e.g. `RENDER_TARGET`).
    pub fn on_wait_ready(&mut self) -> windows::core::Result<()> {
        let Some(sync) = &mut self.sync else {
            return Ok(());
        };
        let submitted_barrier = match &mut sync.layout {
            ResourceLayout::Direct {
                wait_alloc,
                wait_list,
                state,
            } if *state == DirectBarrierState::Common => {
                unsafe {
                    wait_alloc.Reset()?;
                    wait_list.Reset(&*wait_alloc, None)?;
                    record_transition(
                        wait_list,
                        &self.texture,
                        D3D12_RESOURCE_STATE_COMMON,
                        sync.app_state,
                    );
                    wait_list.Close()?;
                    let cmd: ID3D12CommandList = wait_list.cast()?;
                    sync.queue.ExecuteCommandLists(&[Some(cmd)]);
                }
                *state = DirectBarrierState::AppState;
                true
            }
            _ => false,
        };
        let wait_fence = if submitted_barrier {
            sync.fence_value += 1;
            unsafe { sync.queue.Signal(&sync.fence, sync.fence_value)? };
            NonZeroU64::new(sync.fence_value)
        } else {
            None
        };
        sync.ownership = FenceOwnership::AppOwned { wait_fence };
        Ok(())
    }

    /// Transitions (or MSAA-resolves) the swapchain image into `COMMON` state for the D3D11
    /// compositor and signals the shared fence on the app's command queue.
    pub fn release(&mut self) -> windows::core::Result<()> {
        let Some(sync) = &mut self.sync else {
            return Ok(());
        };
        let transitioned_to_common = match &sync.layout {
            ResourceLayout::MsaaResolve {
                resolve_texture,
                resolve_format,
                array_size,
            } => {
                unsafe {
                    sync.release_alloc.Reset()?;
                    sync.release_list.Reset(&sync.release_alloc, None)?;
                }
                record_transition(
                    &sync.release_list,
                    &self.texture,
                    sync.app_state,
                    D3D12_RESOURCE_STATE_RESOLVE_SOURCE,
                );
                record_transition(
                    &sync.release_list,
                    resolve_texture,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_RESOLVE_DEST,
                );
                for slice in 0..*array_size {
                    unsafe {
                        sync.release_list.ResolveSubresource(
                            resolve_texture,
                            slice,
                            &self.texture,
                            slice,
                            *resolve_format,
                        );
                    }
                }
                record_transition(
                    &sync.release_list,
                    &self.texture,
                    D3D12_RESOURCE_STATE_RESOLVE_SOURCE,
                    sync.app_state,
                );
                record_transition(
                    &sync.release_list,
                    resolve_texture,
                    D3D12_RESOURCE_STATE_RESOLVE_DEST,
                    D3D12_RESOURCE_STATE_COMMON,
                );
                unsafe {
                    sync.release_list.Close()?;
                    let cmd: ID3D12CommandList = sync.release_list.cast()?;
                    sync.queue.ExecuteCommandLists(&[Some(cmd)]);
                }
                false
            }
            ResourceLayout::Direct { .. } if sync.app_state != D3D12_RESOURCE_STATE_COMMON => {
                unsafe {
                    sync.release_alloc.Reset()?;
                    sync.release_list.Reset(&sync.release_alloc, None)?;
                }
                record_transition(
                    &sync.release_list,
                    &self.texture,
                    sync.app_state,
                    D3D12_RESOURCE_STATE_COMMON,
                );
                unsafe {
                    sync.release_list.Close()?;
                    let cmd: ID3D12CommandList = sync.release_list.cast()?;
                    sync.queue.ExecuteCommandLists(&[Some(cmd)]);
                }
                true
            }
            ResourceLayout::Direct { .. } => false,
        };
        if transitioned_to_common && let ResourceLayout::Direct { state, .. } = &mut sync.layout {
            *state = DirectBarrierState::Common;
        }
        sync.fence_value += 1;
        unsafe { sync.queue.Signal(&sync.fence, sync.fence_value)? };
        if let Some(release_fence) = NonZeroU64::new(sync.fence_value) {
            sync.ownership = FenceOwnership::Released { release_fence };
        }
        Ok(())
    }

    /// Allocates `(wait_value, signal_value)` for `xrEndFrame`.
    pub fn prepare_submit(&mut self, is_static: bool) -> (u64, u64) {
        let Some(sync) = &mut self.sync else {
            return (0, 0);
        };
        let release_fence = sync.ownership.release_fence();
        let release_val = release_fence.map_or(0, NonZeroU64::get);
        if is_static {
            return (release_val, 0);
        }
        let prev_done_fence = match sync.ownership {
            FenceOwnership::CompositorInFlight { done_fence, .. } => Some(done_fence),
            _ => None,
        };
        sync.fence_value += 1;
        let done_fence = NonZeroU64::new(sync.fence_value).expect("fence_value > 0");
        sync.ownership = FenceOwnership::CompositorInFlight {
            release_fence,
            done_fence,
            prev_done_fence,
        };
        (release_val, done_fence.get())
    }

    /// Restores fence ownership if the compositor dropped the frame without signaling the fence.
    pub fn rollback_submit(&mut self) {
        if let Some(sync) = &mut self.sync
            && let FenceOwnership::CompositorInFlight {
                release_fence,
                prev_done_fence,
                ..
            } = sync.ownership
        {
            sync.ownership = if let Some(prev) = prev_done_fence {
                FenceOwnership::CompositorInFlight {
                    release_fence,
                    done_fence: prev,
                    prev_done_fence: None,
                }
            } else if let Some(release_fence) = release_fence {
                FenceOwnership::Released { release_fence }
            } else {
                FenceOwnership::Unused
            };
        }
    }
}

struct PendingFenceWait {
    fence: ID3D12Fence,
    event: Arc<OwnedHandle>,
    expected: u64,
}

pub struct D3D12ImageWait(Option<PendingFenceWait>);

unsafe impl Send for D3D12ImageWait {}

impl D3D12ImageWait {
    pub fn wait(&self, timeout_ms: u32) -> Result<bool, ()> {
        let Some(pending) = &self.0 else {
            return Ok(true);
        };
        let raw_event = HANDLE(pending.event.as_raw_handle());
        wait_for_fence(&pending.fence, raw_event, pending.expected, timeout_ms)
    }
}

pub struct D3D12Device {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

unsafe impl Send for D3D12Device {}

impl D3D12Device {
    pub fn share(&self) -> Self {
        Self {
            device: self.device.clone(),
            queue: self.queue.clone(),
        }
    }

    pub fn from_raw(device: *mut c_void, queue: *mut c_void) -> Option<Self> {
        if device.is_null() || queue.is_null() {
            return None;
        }
        unsafe {
            let borrowed_dev = ID3D12Device::from_raw(device);
            let owned_dev = borrowed_dev.clone();
            let _keep_dev = ManuallyDrop::new(borrowed_dev);

            let borrowed_queue = ID3D12CommandQueue::from_raw(queue);
            let owned_queue = borrowed_queue.clone();
            let _keep_queue = ManuallyDrop::new(borrowed_queue);

            Some(Self {
                device: owned_dev,
                queue: owned_queue,
            })
        }
    }

    pub fn adapter_luid(&self) -> u64 {
        let luid = unsafe { self.device.GetAdapterLuid() };
        let low = luid.LowPart as u64;
        let high = (luid.HighPart as u32 as u64) << 32;
        low | high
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
    ) -> Result<Vec<D3D12Image>, String> {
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

        let mut flags = D3D12_RESOURCE_FLAG_NONE;
        if depth {
            flags |= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
        } else {
            if usage.contains(xr::SwapchainUsageFlags::COLOR_ATTACHMENT) || usage.0 == 0 {
                flags |= D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
            }
            if usage.contains(xr::SwapchainUsageFlags::UNORDERED_ACCESS) && sample_count == 1 {
                flags |= D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
            }
        }

        let app_state = if depth {
            D3D12_RESOURCE_STATE_DEPTH_WRITE
        } else if usage.contains(xr::SwapchainUsageFlags::COLOR_ATTACHMENT) || usage.0 == 0 {
            D3D12_RESOURCE_STATE_RENDER_TARGET
        } else if usage.contains(xr::SwapchainUsageFlags::UNORDERED_ACCESS) {
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS
        } else if usage.contains(xr::SwapchainUsageFlags::SAMPLED) {
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
        } else {
            D3D12_RESOURCE_STATE_COMMON
        };

        let requested = DXGI_FORMAT(format as i32);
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

        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: u64::from(width.max(1)),
            Height: height.max(1),
            DepthOrArraySize: array_size.min(u16::MAX as u32) as u16,
            MipLevels: mip_count.min(u16::MAX as u32) as u16,
            Format: texture_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: sample_count,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: flags,
        };

        let resolve_desc = msaa_color.then_some(D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: u64::from(width.max(1)),
            Height: height.max(1),
            DepthOrArraySize: array_size.min(u16::MAX as u32) as u16,
            MipLevels: 1,
            Format: requested,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        });

        let image_count = if static_image { 1 } else { 3 };
        (0..image_count)
            .map(|_| self.create_one(&desc, resolve_desc.as_ref(), requested, app_state, !depth))
            .collect()
    }

    fn create_one(
        &self,
        desc: &D3D12_RESOURCE_DESC,
        resolve_desc: Option<&D3D12_RESOURCE_DESC>,
        resolve_format: DXGI_FORMAT,
        app_state: D3D12_RESOURCE_STATES,
        share: bool,
    ) -> Result<D3D12Image, String> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 0,
            VisibleNodeMask: 0,
        };
        let heap_flags = if share && resolve_desc.is_none() {
            D3D12_HEAP_FLAG_SHARED
        } else {
            D3D12_HEAP_FLAG_NONE
        };
        let mut texture: Option<ID3D12Resource> = None;
        unsafe {
            self.device.CreateCommittedResource(
                &heap,
                heap_flags,
                desc,
                app_state,
                None,
                &mut texture,
            )
        }
        .map_err(|error| format!("D3D12 CreateCommittedResource failed: {error}"))?;
        let texture = texture.ok_or("D3D12 CreateCommittedResource returned null")?;

        if !share {
            return Ok(D3D12Image {
                texture,
                sync: None,
                width: desc.Width as u32,
                height: desc.Height,
            });
        }

        let resolve_texture = if let Some(rdesc) = resolve_desc {
            let mut rtex: Option<ID3D12Resource> = None;
            unsafe {
                self.device.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_SHARED,
                    rdesc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut rtex,
                )
            }
            .map_err(|error| {
                format!("D3D12 CreateCommittedResource (MSAA resolve) failed: {error}")
            })?;
            Some(rtex.ok_or("D3D12 CreateCommittedResource (MSAA resolve) returned null")?)
        } else {
            None
        };

        let shared_resource = resolve_texture.as_ref().unwrap_or(&texture);
        let child: ID3D12DeviceChild = shared_resource
            .cast()
            .map_err(|error| format!("D3D12 ID3D12DeviceChild (resource): {error}"))?;
        let tex_handle = unsafe {
            self.device
                .CreateSharedHandle(&child, None, GENERIC_ALL.0, PCWSTR::null())
        }
        .map_err(|error| format!("D3D12 CreateSharedHandle (resource) failed: {error}"))?;
        let shared = unsafe { OwnedHandle::from_raw_handle(tex_handle.0) };

        let fence: ID3D12Fence = unsafe { self.device.CreateFence(0, D3D12_FENCE_FLAG_SHARED) }
            .map_err(|error| format!("D3D12 CreateFence failed: {error}"))?;
        let fence_child: ID3D12DeviceChild = fence
            .cast()
            .map_err(|error| format!("D3D12 ID3D12DeviceChild (fence): {error}"))?;
        let fence_nt = unsafe {
            self.device
                .CreateSharedHandle(&fence_child, None, GENERIC_ALL.0, PCWSTR::null())
        }
        .map_err(|error| format!("D3D12 CreateSharedHandle (fence) failed: {error}"))?;
        let fence_handle = unsafe { OwnedHandle::from_raw_handle(fence_nt.0) };

        let raw_event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|error| format!("CreateEventW failed: {error}"))?;
        let event = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw_event.0) });

        let layout = if let Some(resolve_texture) = resolve_texture {
            ResourceLayout::MsaaResolve {
                resolve_texture,
                resolve_format,
                array_size: u32::from(desc.DepthOrArraySize),
            }
        } else {
            let wait_alloc: ID3D12CommandAllocator = unsafe {
                self.device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            }
            .map_err(|error| format!("D3D12 CreateCommandAllocator (wait) failed: {error}"))?;
            let wait_list: ID3D12GraphicsCommandList = unsafe {
                self.device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &wait_alloc, None)
            }
            .map_err(|error| format!("D3D12 CreateCommandList (wait) failed: {error}"))?;
            unsafe { wait_list.Close() }
                .map_err(|error| format!("D3D12 wait_list.Close failed: {error}"))?;
            ResourceLayout::Direct {
                wait_alloc,
                wait_list,
                state: DirectBarrierState::AppState,
            }
        };

        let release_alloc: ID3D12CommandAllocator = unsafe {
            self.device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
        }
        .map_err(|error| format!("D3D12 CreateCommandAllocator (release) failed: {error}"))?;
        let release_list: ID3D12GraphicsCommandList = unsafe {
            self.device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &release_alloc, None)
        }
        .map_err(|error| format!("D3D12 CreateCommandList (release) failed: {error}"))?;
        unsafe { release_list.Close() }
            .map_err(|error| format!("D3D12 release_list.Close failed: {error}"))?;

        Ok(D3D12Image {
            texture,
            sync: Some(SharedSync {
                queue: self.queue.clone(),
                fence,
                fence_handle,
                event,
                release_alloc,
                release_list,
                shared,
                layout,
                app_state,
                fence_value: 0,
                ownership: FenceOwnership::Unused,
            }),
            width: desc.Width as u32,
            height: desc.Height,
        })
    }
}
