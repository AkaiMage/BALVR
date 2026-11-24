mod ahb;
mod desktop;
mod lobby;
mod staging;
mod stream;
mod vk_util;

pub use desktop::*;
pub use lobby::*;
pub use staging::FovealInset;
pub use stream::*;

use ahb::AhbImportCache;
use ash::vk::{self, Handle as _};
use balvr_common::{
    DeviceMotion, Fov, Pose,
    glam::{Mat4, UVec2, Vec4},
};
use std::{
    any::Any,
    cell::RefCell,
    collections::HashSet,
    ffi::{CStr, CString, c_char, c_void},
    fmt, ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};
use vk_util::{CmdRing, PyroCreateInfoBacking, VulkanCore};

pub const SDR_FORMAT_VK: vk::Format = vk::Format::R8G8B8A8_UNORM;
pub const MAX_PUSH_CONSTANTS_SIZE: u32 = 128;

struct SyncFdGuard(std::sync::atomic::AtomicI32);

impl Drop for SyncFdGuard {
    fn drop(&mut self) {
        let fd = *self.0.get_mut();
        if fd >= 0 {
            #[cfg(unix)]
            {
                unsafe extern "C" {
                    fn close(fd: i32) -> i32;
                }
                unsafe {
                    let _ = close(fd);
                }
            }
            #[cfg(not(unix))]
            let _ = fd;
        }
    }
}

/// Same-device native Vulkan image (`VkImage` + `VkImageView` in `SHADER_READ_ONLY_OPTIMAL`)
/// produced by an intra-device decoder (e.g. PyroWave on a dedicated queue of the shared
/// `VkDevice`), avoiding `AHardwareBuffer` allocation/import and `SYNC_FD` kernel syscalls.
#[derive(Clone, Copy, Debug)]
pub struct NativeVulkanImage {
    pub image: vk::Image,
    pub view: vk::ImageView,
    pub size: UVec2,
}

struct AcquireSemaphoreGuard {
    semaphore: std::sync::atomic::AtomicU64,
    consumed: Arc<AtomicBool>,
}

#[derive(Clone)]
enum DecodedFrameBacking {
    Null,
    Ahb {
        buffer: std::ptr::NonNull<c_void>,
        lease: Option<Arc<dyn Any + Send + Sync>>,
        acquire_fence: Option<Arc<SyncFdGuard>>,
    },
    NativeVulkan {
        image: NativeVulkanImage,
        _lease: Arc<dyn Any + Send + Sync>,
        acquire_semaphore: Option<Arc<AcquireSemaphoreGuard>>,
    },
}

/// A decoded video frame (`AHardwareBuffer*` or same-device `NativeVulkanImage`) together with an
/// optional RAII lease that keeps the backing `AImage` / PyroWave pool buffer pinned against
/// decoder reuse, plus an optional acquire sync primitive (`SYNC_FD` or intra-device `VkSemaphore`).
#[derive(Clone)]
pub struct DecodedFrame {
    backing: DecodedFrameBacking,
}

unsafe impl Send for DecodedFrame {}
unsafe impl Sync for DecodedFrame {}

impl fmt::Debug for DecodedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.backing {
            DecodedFrameBacking::Null => f.debug_struct("DecodedFrame::Null").finish(),
            DecodedFrameBacking::Ahb {
                buffer,
                lease,
                acquire_fence,
            } => f
                .debug_struct("DecodedFrame::Ahb")
                .field("buffer", &buffer.as_ptr())
                .field("has_lease", &lease.is_some())
                .field("has_fence", &acquire_fence.is_some())
                .finish(),
            DecodedFrameBacking::NativeVulkan {
                image,
                acquire_semaphore,
                ..
            } => f
                .debug_struct("DecodedFrame::NativeVulkan")
                .field("size", &image.size)
                .field("has_semaphore", &acquire_semaphore.is_some())
                .finish(),
        }
    }
}

impl DecodedFrame {
    /// Wraps a raw buffer pointer with no backing lease or fence (used in unit tests and C API).
    pub fn from_raw(buffer: *mut c_void) -> Self {
        let backing = match std::ptr::NonNull::new(buffer) {
            Some(buffer) => DecodedFrameBacking::Ahb {
                buffer,
                lease: None,
                acquire_fence: None,
            },
            None => DecodedFrameBacking::Null,
        };
        Self { backing }
    }

    /// Wraps a decoded `AHardwareBuffer*` with a backing lease and optional Android `SYNC_FD`.
    /// Ownership of `acquire_fence_fd` transfers to `DecodedFrame`, which closes it on drop if
    /// never imported into Vulkan.
    pub fn with_lease(
        buffer: *mut c_void,
        lease: Arc<dyn Any + Send + Sync>,
        acquire_fence_fd: Option<i32>,
    ) -> Self {
        let acquire_fence = acquire_fence_fd
            .filter(|&fd| fd >= 0)
            .map(|fd| Arc::new(SyncFdGuard(std::sync::atomic::AtomicI32::new(fd))));
        let backing = match std::ptr::NonNull::new(buffer) {
            Some(buffer) => DecodedFrameBacking::Ahb {
                buffer,
                lease: Some(lease),
                acquire_fence,
            },
            None => DecodedFrameBacking::Null,
        };
        Self { backing }
    }

    /// Wraps a decoded same-device Vulkan image (`VkImage`/`VkImageView` in
    /// `SHADER_READ_ONLY_OPTIMAL`) and binary `VkSemaphore` signaled on the producer queue.
    /// `sem_consumed` is set to `true` when a consumer waits on `ready_semaphore` so the producer
    /// knows whether an unconsumed slot's binary semaphore must be recreated before reuse.
    pub fn with_native_vulkan(
        image_raw: u64,
        view_raw: u64,
        size: UVec2,
        ready_semaphore_raw: u64,
        sem_consumed: Arc<AtomicBool>,
        lease: Arc<dyn Any + Send + Sync>,
    ) -> Self {
        let ready_sem = vk::Semaphore::from_raw(ready_semaphore_raw);
        Self {
            backing: DecodedFrameBacking::NativeVulkan {
                image: NativeVulkanImage {
                    image: vk::Image::from_raw(image_raw),
                    view: vk::ImageView::from_raw(view_raw),
                    size,
                },
                _lease: lease,
                acquire_semaphore: (ready_sem != vk::Semaphore::null()).then(|| {
                    Arc::new(AcquireSemaphoreGuard {
                        semaphore: std::sync::atomic::AtomicU64::new(ready_semaphore_raw),
                        consumed: sem_consumed,
                    })
                }),
            },
        }
    }

    pub fn as_ptr(&self) -> *mut c_void {
        match &self.backing {
            DecodedFrameBacking::Ahb { buffer, .. } => buffer.as_ptr(),
            DecodedFrameBacking::Null | DecodedFrameBacking::NativeVulkan { .. } => ptr::null_mut(),
        }
    }

    pub fn native_vk(&self) -> Option<NativeVulkanImage> {
        match &self.backing {
            DecodedFrameBacking::NativeVulkan { image, .. } => Some(*image),
            DecodedFrameBacking::Null | DecodedFrameBacking::Ahb { .. } => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self.backing, DecodedFrameBacking::Null)
    }

    /// Atomically takes ownership of the acquire `SYNC_FD` (at most once across clones).
    pub fn take_acquire_fence_fd(&self) -> Option<i32> {
        let DecodedFrameBacking::Ahb {
            acquire_fence: Some(fence),
            ..
        } = &self.backing
        else {
            return None;
        };
        let fd = fence.0.swap(-1, Ordering::AcqRel);
        (fd >= 0).then_some(fd)
    }

    /// Atomically claims the intra-device binary `VkSemaphore` (at most once across clones) and
    /// marks it consumed so the producer knows it will be unsignaled by a queue wait.
    pub fn take_acquire_semaphore(&self) -> Option<vk::Semaphore> {
        let DecodedFrameBacking::NativeVulkan {
            acquire_semaphore: Some(guard),
            ..
        } = &self.backing
        else {
            return None;
        };
        let raw = guard.semaphore.swap(0, Ordering::AcqRel);
        if raw == 0 {
            return None;
        }
        guard.consumed.store(true, Ordering::Release);
        Some(vk::Semaphore::from_raw(raw))
    }

    /// Waits on and closes the acquire fence on the CPU (fallback for callers that don't import
    /// it into a Vulkan wait semaphore).
    pub fn wait_acquire_fence_cpu(&self) {
        if let Some(fd) = self.take_acquire_fence_fd() {
            #[cfg(unix)]
            vk_util::wait_and_close_sync_fd(fd);
            #[cfg(not(unix))]
            let _ = fd;
        }
    }
}

/// Shared Vulkan handles passed from `GraphicsContext` to `balvr_client_core`'s PyroWave decoder
/// so PyroWave shares the OpenXR `VkDevice` on a dedicated `VkQueue` (`queue 1`).
/// Holding this struct keeps `VulkanCore` and its `VkInstanceCreateInfo`/`VkDeviceCreateInfo`
/// backing storage alive for the lifetime of the PyroWave decoder.
#[derive(Clone)]
pub struct SharedVulkanForPyro {
    core: Arc<VulkanCore>,
}

impl SharedVulkanForPyro {
    pub fn get_instance_proc_addr(&self) -> *const c_void {
        self.core.get_instance_proc_addr_ptr()
    }

    pub fn instance_raw(&self) -> u64 {
        self.core.instance.handle().as_raw()
    }

    pub fn physical_device_raw(&self) -> u64 {
        self.core.physical_device.as_raw()
    }

    pub fn device_raw(&self) -> u64 {
        self.core.device.handle().as_raw()
    }

    pub fn pyro_queue_raw(&self) -> u64 {
        self.core.pyro_queue.map_or(0, |q| q.as_raw())
    }

    pub fn queue_family_index(&self) -> u32 {
        self.core.queue_family_index
    }

    pub fn instance_create_info_ptr(&self) -> *const c_void {
        (&self.core.pyro_backing.instance_create_info as *const vk::InstanceCreateInfo<'_>).cast()
    }

    pub fn device_create_info_ptr(&self) -> *const c_void {
        (&self.core.pyro_backing.pyro_device_create_info as *const vk::DeviceCreateInfo<'_>).cast()
    }

    pub fn leaked_flag_ptr(&self) -> *mut u8 {
        self.core.pyro_queue_leaked.as_ptr()
    }

    pub fn is_leaked(&self) -> bool {
        self.core.pyro_queue_leaked.load(Ordering::Acquire) != 0
    }
}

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

/// Callbacks supplied by OpenXR (`XR_KHR_vulkan_enable2` or legacy `XR_KHR_vulkan_enable`) to
/// create the shared Vulkan instance, physical device, and logical device.
pub struct VulkanInitHooks<'a> {
    /// Vulkan API version clamped to OpenXR's supported `[min, max]` range.
    pub api_version: u32,
    /// Extra Vulkan instance extensions required by legacy `XR_KHR_vulkan_enable`.
    pub extra_instance_extensions: Vec<CString>,
    /// Extra Vulkan device extensions required by legacy `XR_KHR_vulkan_enable`.
    pub extra_device_extensions: Vec<CString>,
    pub create_instance:
        &'a mut dyn FnMut(&ash::Entry, &vk::InstanceCreateInfo<'_>) -> Result<vk::Instance, String>,
    pub get_physical_device: &'a mut dyn FnMut(vk::Instance) -> Result<vk::PhysicalDevice, String>,
    pub create_device: &'a mut dyn FnMut(
        &ash::Entry,
        &ash::Instance,
        vk::PhysicalDevice,
        &vk::DeviceCreateInfo<'_>,
    ) -> Result<vk::Device, String>,
}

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

/// Standard right-handed infinite-far perspective projection from asymmetric OpenXR FOV
/// (clip +Y = up, Z in [0, 1]). Native Vulkan vertex shaders negate clip-space Y so +Y lands
/// at Vulkan row 0 (top), matching OpenXR's Vulkan swapchain orientation directly.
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

    Mat4::from_cols(
        Vec4::new(a, 0.0, c, 0.0),
        Vec4::new(0.0, b, d, 0.0),
        Vec4::new(0.0, 0.0, -1.0, -NEAR),
        Vec4::new(0.0, 0.0, -1.0, 0.0),
    )
    .transpose()
}

pub fn choose_swapchain_format(supported_formats: &[i64], enable_hdr: bool) -> i64 {
    let mut preferred = vec![
        vk::Format::R8G8B8A8_SRGB.as_raw() as i64,
        vk::Format::R8G8B8A8_UNORM.as_raw() as i64,
    ];

    // float16 is required for HDR output. However, float16 swapchains have a high perf cost, so
    // only use these if HDR is enabled.
    if enable_hdr {
        preferred.insert(0, vk::Format::R16G16B16A16_SFLOAT.as_raw() as i64);
    }

    for format in preferred {
        if supported_formats.contains(&format) {
            return format;
        }
    }

    vk::Format::R8G8B8A8_UNORM.as_raw() as i64
}

/// Shared native Vulkan graphics context.
///
/// Field declaration order is significant for Drop safety: Vulkan sub-caches and command rings
/// drop BEFORE `core: Arc<VulkanCore>` destroys the `VkDevice` and `VkInstance`.
pub struct GraphicsContext {
    mip_downsampler: RefCell<Option<desktop::MipDownsampler>>,
    ahb_cache: RefCell<AhbImportCache>,
    cmd_ring: RefCell<CmdRing>,
    core: Arc<VulkanCore>,
}

impl GraphicsContext {
    pub fn new_vulkan(hooks: VulkanInitHooks<'_>) -> Result<Self, String> {
        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| format!("Failed to load Vulkan loader: {e}"))?;

        let loader_version = unsafe { entry.try_enumerate_instance_version() }
            .map_err(|e| format!("vkEnumerateInstanceVersion failed: {e:?}"))?
            .unwrap_or(vk::API_VERSION_1_0);
        let api_version = loader_version
            .min(hooks.api_version)
            .max(vk::API_VERSION_1_1);

        // Deduplicate OpenXR-required instance extensions.
        let mut seen_inst_exts = HashSet::<CString>::new();
        let mut all_inst_exts = Vec::<CString>::new();
        for ext in hooks.extra_instance_extensions {
            if seen_inst_exts.insert(ext.clone()) {
                all_inst_exts.push(ext);
            }
        }
        let inst_ext_ptrs: Vec<*const c_char> = all_inst_exts.iter().map(|s| s.as_ptr()).collect();

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"BALVR Client")
            .application_version(0)
            .engine_name(c"BALVR")
            .engine_version(0)
            .api_version(api_version);
        let instance_create_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&inst_ext_ptrs);

        let raw_vk_instance = (hooks.create_instance)(&entry, &instance_create_info)?;
        let vk_instance = unsafe { ash::Instance::load(entry.static_fn(), raw_vk_instance) };

        let physical_device = (hooks.get_physical_device)(raw_vk_instance)?;

        let avail_dev_exts: HashSet<CString> = unsafe {
            vk_instance
                .enumerate_device_extension_properties(physical_device)
                .map_err(|e| format!("vkEnumerateDeviceExtensionProperties failed: {e:?}"))?
                .into_iter()
                .filter_map(|prop| {
                    CStr::from_ptr(prop.extension_name.as_ptr())
                        .to_str()
                        .ok()
                        .and_then(|s| CString::new(s).ok())
                })
                .collect()
        };
        let has_dev_ext = |name: &CStr| avail_dev_exts.contains(name);

        let mut seen_dev_exts = HashSet::<CString>::new();
        let mut all_dev_exts = Vec::<CString>::new();
        let mut push_dev_ext = |name: &CStr| {
            let owned = name.to_owned();
            if seen_dev_exts.insert(owned.clone()) {
                all_dev_exts.push(owned);
            }
        };
        for ext in &hooks.extra_device_extensions {
            push_dev_ext(ext.as_c_str());
        }

        // Android AHardwareBuffer + YCbCr + Fragment Density Map + SyncFD semaphore + PyroWave exts.
        #[cfg_attr(not(target_os = "android"), allow(unused_mut))]
        let mut supports_ahb = false;
        let mut supports_fdm = false;
        let mut has_ext_sem_fd = false;
        #[cfg(target_os = "android")]
        {
            if has_dev_ext(ash::android::external_memory_android_hardware_buffer::NAME) {
                push_dev_ext(ash::android::external_memory_android_hardware_buffer::NAME);
                supports_ahb = true;
            }
        }
        for opt_ext in [
            ash::khr::sampler_ycbcr_conversion::NAME,
            ash::khr::external_memory::NAME,
            ash::khr::external_semaphore::NAME,
            ash::khr::dedicated_allocation::NAME,
            ash::khr::get_memory_requirements2::NAME,
            ash::khr::bind_memory2::NAME,
            ash::khr::maintenance1::NAME,
            ash::ext::queue_family_foreign::NAME,
            ash::khr::driver_properties::NAME,
            ash::khr::shader_subgroup_extended_types::NAME,
            ash::khr::create_renderpass2::NAME,
            ash::khr::image_format_list::NAME,
        ] {
            if has_dev_ext(opt_ext) {
                push_dev_ext(opt_ext);
            }
        }
        if has_dev_ext(ash::khr::external_semaphore_fd::NAME) {
            push_dev_ext(ash::khr::external_semaphore_fd::NAME);
            has_ext_sem_fd = true;
        }
        if has_dev_ext(ash::ext::fragment_density_map::NAME) {
            push_dev_ext(ash::ext::fragment_density_map::NAME);
            supports_fdm = true;
        }

        // Query physical device features & properties.
        let phys_props = unsafe { vk_instance.get_physical_device_properties(physical_device) };
        let memory_properties =
            unsafe { vk_instance.get_physical_device_memory_properties(physical_device) };
        let device_api_version = api_version.min(phys_props.api_version);

        // Optional PyroWave extensions for Vulkan 1.1 / 1.2 devices (promoted to core in 1.2/1.3).
        let has_float16_int8_ext = device_api_version < vk::API_VERSION_1_2
            && has_dev_ext(ash::khr::shader_float16_int8::NAME);
        let has_16bit_storage_ext =
            device_api_version < vk::API_VERSION_1_2 && has_dev_ext(ash::khr::_16bit_storage::NAME);
        let has_8bit_storage_ext =
            device_api_version < vk::API_VERSION_1_2 && has_dev_ext(ash::khr::_8bit_storage::NAME);
        let has_host_query_reset_ext = device_api_version < vk::API_VERSION_1_2
            && has_dev_ext(ash::ext::host_query_reset::NAME);
        let has_subgroup_size_control_ext = device_api_version < vk::API_VERSION_1_3
            && has_dev_ext(ash::ext::subgroup_size_control::NAME);
        let has_sync2_ext = device_api_version < vk::API_VERSION_1_3
            && has_dev_ext(ash::khr::synchronization2::NAME);
        if has_float16_int8_ext {
            push_dev_ext(ash::khr::shader_float16_int8::NAME);
        }
        if has_16bit_storage_ext {
            push_dev_ext(ash::khr::_16bit_storage::NAME);
        }
        if has_8bit_storage_ext {
            push_dev_ext(ash::khr::_8bit_storage::NAME);
        }
        if has_host_query_reset_ext {
            push_dev_ext(ash::ext::host_query_reset::NAME);
        }
        if has_subgroup_size_control_ext {
            push_dev_ext(ash::ext::subgroup_size_control::NAME);
        }
        if has_sync2_ext {
            push_dev_ext(ash::khr::synchronization2::NAME);
        }

        let supports_sync_fd_semaphore = if has_ext_sem_fd {
            let ext_sem_info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
                .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
            let mut ext_sem_props = vk::ExternalSemaphoreProperties::default();
            unsafe {
                vk_instance.get_physical_device_external_semaphore_properties(
                    physical_device,
                    &ext_sem_info,
                    &mut ext_sem_props,
                );
            }
            ext_sem_props
                .external_semaphore_features
                .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE)
        } else {
            false
        };

        let mut avail_ycbcr_feat = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default();
        let mut avail_fdm_feat = vk::PhysicalDeviceFragmentDensityMapFeaturesEXT::default();
        let mut avail_vk11_feat = vk::PhysicalDeviceVulkan11Features::default();
        let mut avail_vk12_feat = vk::PhysicalDeviceVulkan12Features::default();
        let mut avail_vk13_feat = vk::PhysicalDeviceVulkan13Features::default();
        let mut avail_f16i8_feat = vk::PhysicalDeviceShaderFloat16Int8Features::default();
        let mut avail_s16_feat = vk::PhysicalDevice16BitStorageFeatures::default();
        let mut avail_s8_feat = vk::PhysicalDevice8BitStorageFeatures::default();
        let mut avail_sgsc_feat = vk::PhysicalDeviceSubgroupSizeControlFeatures::default();
        let mut avail_sync2_feat = vk::PhysicalDeviceSynchronization2Features::default();
        let mut avail_hqr_feat = vk::PhysicalDeviceHostQueryResetFeatures::default();

        let avail_core_features = {
            let mut avail_feats2 = vk::PhysicalDeviceFeatures2::default();
            if device_api_version >= vk::API_VERSION_1_2 {
                avail_feats2 = avail_feats2
                    .push_next(&mut avail_vk11_feat)
                    .push_next(&mut avail_vk12_feat);
                if device_api_version >= vk::API_VERSION_1_3 {
                    avail_feats2 = avail_feats2.push_next(&mut avail_vk13_feat);
                }
            } else {
                avail_feats2 = avail_feats2.push_next(&mut avail_ycbcr_feat);
                if has_float16_int8_ext {
                    avail_feats2 = avail_feats2.push_next(&mut avail_f16i8_feat);
                }
                if has_16bit_storage_ext {
                    avail_feats2 = avail_feats2.push_next(&mut avail_s16_feat);
                }
                if has_8bit_storage_ext {
                    avail_feats2 = avail_feats2.push_next(&mut avail_s8_feat);
                }
                if has_host_query_reset_ext {
                    avail_feats2 = avail_feats2.push_next(&mut avail_hqr_feat);
                }
            }
            if has_subgroup_size_control_ext {
                avail_feats2 = avail_feats2.push_next(&mut avail_sgsc_feat);
            }
            if has_sync2_ext {
                avail_feats2 = avail_feats2.push_next(&mut avail_sync2_feat);
            }
            if supports_fdm {
                avail_feats2 = avail_feats2.push_next(&mut avail_fdm_feat);
            }
            unsafe {
                vk_instance.get_physical_device_features2(physical_device, &mut avail_feats2);
            }
            avail_feats2.features
        };

        let supports_anisotropy = avail_core_features.sampler_anisotropy == vk::TRUE;
        let supports_ycbcr_conversion = if device_api_version >= vk::API_VERSION_1_2 {
            avail_vk11_feat.sampler_ycbcr_conversion == vk::TRUE
        } else {
            avail_ycbcr_feat.sampler_ycbcr_conversion == vk::TRUE
        };
        let supports_fragment_density_map =
            supports_fdm && avail_fdm_feat.fragment_density_map == vk::TRUE;
        let supports_fdm_non_subsampled = supports_fragment_density_map
            && avail_fdm_feat.fragment_density_map_non_subsampled_images == vk::TRUE;
        let (supports_app_fdm, fdm_texel_size) = if supports_fdm_non_subsampled {
            let fmt_props = unsafe {
                vk_instance
                    .get_physical_device_format_properties(physical_device, vk::Format::R8G8_UNORM)
            };
            let optimal_ok = fmt_props.optimal_tiling_features.contains(
                vk::FormatFeatureFlags::FRAGMENT_DENSITY_MAP_EXT
                    | vk::FormatFeatureFlags::TRANSFER_DST,
            ) && unsafe {
                vk_instance.get_physical_device_image_format_properties(
                    physical_device,
                    vk::Format::R8G8_UNORM,
                    vk::ImageType::TYPE_2D,
                    vk::ImageTiling::OPTIMAL,
                    vk::ImageUsageFlags::FRAGMENT_DENSITY_MAP_EXT
                        | vk::ImageUsageFlags::TRANSFER_DST,
                    vk::ImageCreateFlags::empty(),
                )
            }
            .is_ok();
            let mut fdm_props = vk::PhysicalDeviceFragmentDensityMapPropertiesEXT::default();
            let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut fdm_props);
            unsafe {
                vk_instance.get_physical_device_properties2(physical_device, &mut props2);
            }
            let min_w = fdm_props.min_fragment_density_texel_size.width.max(1);
            let max_w = fdm_props.max_fragment_density_texel_size.width.max(min_w);
            let min_h = fdm_props.min_fragment_density_texel_size.height.max(1);
            let max_h = fdm_props.max_fragment_density_texel_size.height.max(min_h);
            let texel = vk::Extent2D {
                width: 32u32.clamp(min_w, max_w),
                height: 32u32.clamp(min_h, max_h),
            };
            (optimal_ok, texel)
        } else {
            (
                false,
                vk::Extent2D {
                    width: 32,
                    height: 32,
                },
            )
        };
        let max_anisotropy = if supports_anisotropy {
            phys_props.limits.max_sampler_anisotropy.clamp(1.0, 16.0)
        } else {
            1.0
        };

        // Select a graphics queue family; request a 2nd queue for dedicated PyroWave decode when
        // available (e.g. Adreno 650 exposes 3 queues in family 0).
        let queue_families =
            unsafe { vk_instance.get_physical_device_queue_family_properties(physical_device) };
        let (queue_family_index, queue_family_props) = queue_families
            .iter()
            .enumerate()
            .find(|(_, props)| props.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .ok_or_else(|| "No Vulkan graphics queue family found".to_owned())?;
        let queue_family_index = queue_family_index as u32;
        let queue_index = 0u32;
        let has_pyro_queue = queue_family_props.queue_count >= 2;
        let requested_queue_count: u32 = if has_pyro_queue { 2 } else { 1 };

        // Core features enabled for BALVR renderers + PyroWave decoder.
        let enabled_core_features = vk::PhysicalDeviceFeatures::default()
            .sampler_anisotropy(supports_anisotropy)
            .shader_int16(avail_core_features.shader_int16 == vk::TRUE)
            .shader_storage_image_extended_formats(
                avail_core_features.shader_storage_image_extended_formats == vk::TRUE,
            )
            .shader_storage_image_write_without_format(
                avail_core_features.shader_storage_image_write_without_format == vk::TRUE,
            )
            .shader_storage_image_read_without_format(
                avail_core_features.shader_storage_image_read_without_format == vk::TRUE,
            )
            .independent_blend(avail_core_features.independent_blend == vk::TRUE)
            .image_cube_array(avail_core_features.image_cube_array == vk::TRUE)
            .fragment_stores_and_atomics(
                avail_core_features.fragment_stores_and_atomics == vk::TRUE,
            );

        // Allocate create-info backing on the heap FIRST so all internal pointers remain stable
        // for the entire lifetime of `VulkanCore` (required by Granite's external-device init).
        let dev_ext_ptrs: Vec<*const c_char> = all_dev_exts.iter().map(|s| s.as_ptr()).collect();
        let mut backing = Box::new(PyroCreateInfoBacking {
            _inst_exts: all_inst_exts,
            _inst_ext_ptrs: inst_ext_ptrs,
            _dev_exts: all_dev_exts,
            _dev_ext_ptrs: dev_ext_ptrs,
            app_info: vk::ApplicationInfo::default()
                .application_name(c"BALVR Client")
                .application_version(0)
                .engine_name(c"BALVR")
                .engine_version(0)
                .api_version(api_version),
            queue_priorities: [1.0, 1.0],
            actual_queue_info: vk::DeviceQueueCreateInfo::default(),
            pyro_queue_info: vk::DeviceQueueCreateInfo::default(),
            features2: vk::PhysicalDeviceFeatures2::default().features(enabled_core_features),
            ycbcr_features: vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default()
                .sampler_ycbcr_conversion(supports_ycbcr_conversion),
            fdm_features: vk::PhysicalDeviceFragmentDensityMapFeaturesEXT::default()
                .fragment_density_map(supports_fragment_density_map)
                .fragment_density_map_non_subsampled_images(supports_fdm_non_subsampled),
            vk11_features: vk::PhysicalDeviceVulkan11Features::default()
                .sampler_ycbcr_conversion(supports_ycbcr_conversion)
                .storage_buffer16_bit_access(
                    avail_vk11_feat.storage_buffer16_bit_access == vk::TRUE,
                )
                .uniform_and_storage_buffer16_bit_access(
                    avail_vk11_feat.uniform_and_storage_buffer16_bit_access == vk::TRUE,
                )
                .storage_push_constant16(avail_vk11_feat.storage_push_constant16 == vk::TRUE),
            vk12_features: vk::PhysicalDeviceVulkan12Features::default()
                .storage_buffer8_bit_access(avail_vk12_feat.storage_buffer8_bit_access == vk::TRUE)
                .uniform_and_storage_buffer8_bit_access(
                    avail_vk12_feat.uniform_and_storage_buffer8_bit_access == vk::TRUE,
                )
                .storage_push_constant8(avail_vk12_feat.storage_push_constant8 == vk::TRUE)
                .shader_float16(avail_vk12_feat.shader_float16 == vk::TRUE)
                .shader_int8(avail_vk12_feat.shader_int8 == vk::TRUE)
                .host_query_reset(avail_vk12_feat.host_query_reset == vk::TRUE),
            vk13_features: vk::PhysicalDeviceVulkan13Features::default()
                .synchronization2(avail_vk13_feat.synchronization2 == vk::TRUE)
                .subgroup_size_control(avail_vk13_feat.subgroup_size_control == vk::TRUE)
                .compute_full_subgroups(avail_vk13_feat.compute_full_subgroups == vk::TRUE),
            float16_int8_features: vk::PhysicalDeviceShaderFloat16Int8Features::default()
                .shader_float16(avail_f16i8_feat.shader_float16 == vk::TRUE)
                .shader_int8(avail_f16i8_feat.shader_int8 == vk::TRUE),
            storage_16bit_features: vk::PhysicalDevice16BitStorageFeatures::default()
                .storage_buffer16_bit_access(avail_s16_feat.storage_buffer16_bit_access == vk::TRUE)
                .uniform_and_storage_buffer16_bit_access(
                    avail_s16_feat.uniform_and_storage_buffer16_bit_access == vk::TRUE,
                )
                .storage_push_constant16(avail_s16_feat.storage_push_constant16 == vk::TRUE),
            storage_8bit_features: vk::PhysicalDevice8BitStorageFeatures::default()
                .storage_buffer8_bit_access(avail_s8_feat.storage_buffer8_bit_access == vk::TRUE)
                .uniform_and_storage_buffer8_bit_access(
                    avail_s8_feat.uniform_and_storage_buffer8_bit_access == vk::TRUE,
                )
                .storage_push_constant8(avail_s8_feat.storage_push_constant8 == vk::TRUE),
            subgroup_size_control_features: vk::PhysicalDeviceSubgroupSizeControlFeatures::default(
            )
            .subgroup_size_control(avail_sgsc_feat.subgroup_size_control == vk::TRUE)
            .compute_full_subgroups(avail_sgsc_feat.compute_full_subgroups == vk::TRUE),
            sync2_features: vk::PhysicalDeviceSynchronization2Features::default()
                .synchronization2(avail_sync2_feat.synchronization2 == vk::TRUE),
            host_query_reset_features: vk::PhysicalDeviceHostQueryResetFeatures::default()
                .host_query_reset(avail_hqr_feat.host_query_reset == vk::TRUE),
            instance_create_info: vk::InstanceCreateInfo::default(),
            actual_device_create_info: vk::DeviceCreateInfo::default(),
            pyro_device_create_info: vk::DeviceCreateInfo::default(),
        });

        // Wire stable heap pointers inside `backing`.
        {
            let b = &mut *backing;
            b.instance_create_info.p_application_info = &b.app_info;
            b.instance_create_info.enabled_extension_count = b._inst_ext_ptrs.len() as u32;
            b.instance_create_info.pp_enabled_extension_names = if b._inst_ext_ptrs.is_empty() {
                ptr::null()
            } else {
                b._inst_ext_ptrs.as_ptr()
            };

            b.actual_queue_info.queue_family_index = queue_family_index;
            b.actual_queue_info.queue_count = requested_queue_count;
            b.actual_queue_info.p_queue_priorities = b.queue_priorities.as_ptr();

            // Expose ONLY 1 queue to Granite so Granite maps queue index 0 -> our dedicated
            // `pyro_queue` (`queue 1`) via `pyrowave_device_create_queue_info`.
            b.pyro_queue_info.queue_family_index = queue_family_index;
            b.pyro_queue_info.queue_count = 1;
            b.pyro_queue_info.p_queue_priorities = b.queue_priorities.as_ptr();

            // Build `pNext` chain starting at `b.features2` (Granite requires `features2` first).
            let mut tail: *mut *mut c_void = &mut b.features2.p_next;
            let mut append_next = |node: *mut c_void, node_pnext: *mut *mut c_void| unsafe {
                *node_pnext = ptr::null_mut();
                *tail = node;
                tail = node_pnext;
            };
            if device_api_version >= vk::API_VERSION_1_2 {
                append_next(
                    (&mut b.vk11_features as *mut vk::PhysicalDeviceVulkan11Features<'_>).cast(),
                    &mut b.vk11_features.p_next,
                );
                append_next(
                    (&mut b.vk12_features as *mut vk::PhysicalDeviceVulkan12Features<'_>).cast(),
                    &mut b.vk12_features.p_next,
                );
                if device_api_version >= vk::API_VERSION_1_3 {
                    append_next(
                        (&mut b.vk13_features as *mut vk::PhysicalDeviceVulkan13Features<'_>)
                            .cast(),
                        &mut b.vk13_features.p_next,
                    );
                }
            } else {
                if supports_ycbcr_conversion {
                    append_next(
                        (&mut b.ycbcr_features
                            as *mut vk::PhysicalDeviceSamplerYcbcrConversionFeatures<'_>)
                            .cast(),
                        &mut b.ycbcr_features.p_next,
                    );
                }
                if has_float16_int8_ext {
                    append_next(
                        (&mut b.float16_int8_features
                            as *mut vk::PhysicalDeviceShaderFloat16Int8Features<'_>)
                            .cast(),
                        &mut b.float16_int8_features.p_next,
                    );
                }
                if has_16bit_storage_ext {
                    append_next(
                        (&mut b.storage_16bit_features
                            as *mut vk::PhysicalDevice16BitStorageFeatures<'_>)
                            .cast(),
                        &mut b.storage_16bit_features.p_next,
                    );
                }
                if has_8bit_storage_ext {
                    append_next(
                        (&mut b.storage_8bit_features
                            as *mut vk::PhysicalDevice8BitStorageFeatures<'_>)
                            .cast(),
                        &mut b.storage_8bit_features.p_next,
                    );
                }
                if has_host_query_reset_ext {
                    append_next(
                        (&mut b.host_query_reset_features
                            as *mut vk::PhysicalDeviceHostQueryResetFeatures<'_>)
                            .cast(),
                        &mut b.host_query_reset_features.p_next,
                    );
                }
            }
            if has_subgroup_size_control_ext {
                append_next(
                    (&mut b.subgroup_size_control_features
                        as *mut vk::PhysicalDeviceSubgroupSizeControlFeatures<'_>)
                        .cast(),
                    &mut b.subgroup_size_control_features.p_next,
                );
            }
            if has_sync2_ext {
                append_next(
                    (&mut b.sync2_features as *mut vk::PhysicalDeviceSynchronization2Features<'_>)
                        .cast(),
                    &mut b.sync2_features.p_next,
                );
            }
            if supports_fragment_density_map {
                append_next(
                    (&mut b.fdm_features
                        as *mut vk::PhysicalDeviceFragmentDensityMapFeaturesEXT<'_>)
                        .cast(),
                    &mut b.fdm_features.p_next,
                );
            }

            let features2_ptr =
                (&b.features2 as *const vk::PhysicalDeviceFeatures2<'_>).cast::<c_void>();
            let dev_ext_ptr = if b._dev_ext_ptrs.is_empty() {
                ptr::null()
            } else {
                b._dev_ext_ptrs.as_ptr()
            };

            b.actual_device_create_info.p_next = features2_ptr;
            b.actual_device_create_info.queue_create_info_count = 1;
            b.actual_device_create_info.p_queue_create_infos = &b.actual_queue_info;
            b.actual_device_create_info.enabled_extension_count = b._dev_ext_ptrs.len() as u32;
            b.actual_device_create_info.pp_enabled_extension_names = dev_ext_ptr;
            b.actual_device_create_info.p_enabled_features = ptr::null();

            b.pyro_device_create_info.p_next = features2_ptr;
            b.pyro_device_create_info.queue_create_info_count = 1;
            b.pyro_device_create_info.p_queue_create_infos = &b.pyro_queue_info;
            b.pyro_device_create_info.enabled_extension_count = b._dev_ext_ptrs.len() as u32;
            b.pyro_device_create_info.pp_enabled_extension_names = dev_ext_ptr;
            b.pyro_device_create_info.p_enabled_features = ptr::null();
        }

        let raw_vk_device = (hooks.create_device)(
            &entry,
            &vk_instance,
            physical_device,
            &backing.actual_device_create_info,
        )?;
        let vk_device = unsafe { ash::Device::load(vk_instance.fp_v1_0(), raw_vk_device) };
        let vk_queue = unsafe { vk_device.get_device_queue(queue_family_index, queue_index) };
        let pyro_queue =
            has_pyro_queue.then(|| unsafe { vk_device.get_device_queue(queue_family_index, 1) });

        #[cfg(unix)]
        let sem_fd_fn = supports_sync_fd_semaphore
            .then(|| ash::khr::external_semaphore_fd::Device::new(&vk_instance, &vk_device));
        let pipeline_cache = unsafe {
            vk_device
                .create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None)
                .unwrap_or(vk::PipelineCache::null())
        };
        let core = Arc::new(VulkanCore {
            entry,
            instance: vk_instance,
            physical_device,
            device: vk_device.clone(),
            queue: vk_queue,
            pyro_queue,
            pyro_queue_leaked: Arc::new(AtomicU8::new(0)),
            pyro_backing: backing,
            queue_family_index,
            queue_index,
            memory_properties,
            supports_ahb,
            supports_ycbcr_conversion,
            supports_fragment_density_map,
            supports_app_fdm,
            fdm_texel_size,
            supports_sync_fd_semaphore,
            #[cfg(unix)]
            sem_fd_fn,
            max_anisotropy,
            timestamp_period_ns: phys_props.limits.timestamp_period,
            timestamp_valid_bits: queue_family_props.timestamp_valid_bits,
            min_ubo_alignment: phys_props.limits.min_uniform_buffer_offset_alignment.max(1),
            pipeline_cache,
            pipeline_cache_path: std::sync::Mutex::new(None),
        });

        let dev_name = unsafe { CStr::from_ptr(phys_props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        balvr_common::info!(
            "Vulkan initialized: {} (API {}.{}.{}, AHB={}, YCbCr={}, FDM={}, appFDM={} ({}x{}), SyncFD={}, pyroQueue={}, maxAniso={:.1})",
            dev_name,
            vk::api_version_major(api_version),
            vk::api_version_minor(api_version),
            vk::api_version_patch(api_version),
            supports_ahb,
            supports_ycbcr_conversion,
            supports_fragment_density_map,
            supports_app_fdm,
            fdm_texel_size.width,
            fdm_texel_size.height,
            supports_sync_fd_semaphore,
            pyro_queue.is_some(),
            max_anisotropy,
        );

        let cmd_ring = CmdRing::new(vk_device, vk_queue, queue_family_index);
        let ahb_cache = AhbImportCache::new(Arc::clone(&core));

        Ok(Self {
            mip_downsampler: RefCell::new(None),
            ahb_cache: RefCell::new(ahb_cache),
            cmd_ring: RefCell::new(cmd_ring),
            core,
        })
    }

    pub fn vk_instance(&self) -> vk::Instance {
        self.core.instance.handle()
    }

    pub fn vk_physical_device(&self) -> vk::PhysicalDevice {
        self.core.physical_device
    }

    pub fn vk_device(&self) -> vk::Device {
        self.core.device.handle()
    }

    pub fn vk_queue_family_index(&self) -> u32 {
        self.core.queue_family_index
    }

    pub fn vk_queue_index(&self) -> u32 {
        self.core.queue_index
    }

    pub fn supports_fragment_density_map(&self) -> bool {
        self.core.supports_fragment_density_map
    }

    pub fn supports_app_fdm(&self) -> bool {
        self.core.supports_app_fdm
    }

    /// Returns shared Vulkan handles for PyroWave when the device exposes a dedicated 2nd queue
    /// in the graphics queue family (so PyroWave shares the OpenXR `VkDevice` with zero queue
    /// contention and per-queue teardown isolation).
    pub fn shared_vulkan_for_pyro(&self) -> Option<SharedVulkanForPyro> {
        self.core.pyro_queue.map(|_| SharedVulkanForPyro {
            core: Arc::clone(&self.core),
        })
    }

    pub fn load_pipeline_cache(&self, path: std::path::PathBuf) {
        self.core.load_pipeline_cache(path);
    }

    pub fn save_pipeline_cache(&self) {
        self.core.save_pipeline_cache();
    }

    /// Waits for all in-flight Vulkan work on this device to finish.
    pub fn wait_idle(&self) {
        self.core.wait_idle();
    }

    /// Releases cached AHardwareBuffer imports (e.g. when a stream/decoder tears down).
    pub fn clear_ahb_cache(&self) {
        self.ahb_cache.borrow_mut().clear_entries();
    }

    pub(crate) fn vk_core(&self) -> &Arc<VulkanCore> {
        &self.core
    }

    pub(crate) fn ash_device(&self) -> &ash::Device {
        &self.core.device
    }
}
