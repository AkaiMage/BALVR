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
use ash::vk;
use balvr_common::parking_lot::Mutex;
use balvr_common::{
    DeviceMotion, Fov, Pose,
    glam::{Mat4, UVec2, Vec4},
};
use std::{
    any::Any,
    cell::RefCell,
    collections::HashSet,
    ffi::{CStr, CString, c_char, c_void},
    fmt,
    sync::Arc,
};
use vk_util::{CmdRing, VulkanCore};
use wgpu::{
    Device, DeviceDescriptor, Extent3d, Features, Instance, InstanceFlags, Limits, MemoryHints,
    Queue, Texture, TextureDescriptor, TextureDimension, TextureFormat, TextureUsages, TextureView,
    Trace,
};

pub const SDR_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;
pub const SDR_FORMAT_VK: vk::Format = vk::Format::R8G8B8A8_UNORM;
pub const MAX_PUSH_CONSTANTS_SIZE: u32 = 128;

struct SyncFdGuard(Mutex<Option<i32>>);

impl Drop for SyncFdGuard {
    fn drop(&mut self) {
        if let Some(fd) = self.0.get_mut().take() {
            #[cfg(unix)]
            if fd >= 0 {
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

/// A decoded video frame (`AHardwareBuffer*`) together with an optional RAII lease that keeps the
/// backing `AImage` / PyroWave pool buffer pinned against decoder reuse, plus an optional Android
/// `SYNC_FD` acquire fence from `AImageReader_acquireNextImageAsync`.
#[derive(Clone)]
pub struct DecodedFrame {
    buffer: *mut c_void,
    lease: Option<Arc<dyn Any + Send + Sync>>,
    acquire_fence: Option<Arc<SyncFdGuard>>,
}

unsafe impl Send for DecodedFrame {}
unsafe impl Sync for DecodedFrame {}

impl fmt::Debug for DecodedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedFrame")
            .field("buffer", &self.buffer)
            .field("has_lease", &self.lease.is_some())
            .field("has_fence", &self.acquire_fence.is_some())
            .finish()
    }
}

impl DecodedFrame {
    /// Wraps a raw buffer pointer with no backing lease or fence (used in unit tests and C API).
    pub fn from_raw(buffer: *mut c_void) -> Self {
        Self {
            buffer,
            lease: None,
            acquire_fence: None,
        }
    }

    /// Wraps a decoded `AHardwareBuffer*` with a backing lease and optional Android `SYNC_FD`.
    /// Ownership of `acquire_fence_fd` transfers to `DecodedFrame`, which closes it on drop if
    /// never imported into Vulkan.
    pub fn with_lease(
        buffer: *mut c_void,
        lease: Arc<dyn Any + Send + Sync>,
        acquire_fence_fd: Option<i32>,
    ) -> Self {
        Self {
            buffer,
            lease: Some(lease),
            acquire_fence: acquire_fence_fd
                .filter(|&fd| fd >= 0)
                .map(|fd| Arc::new(SyncFdGuard(Mutex::new(Some(fd))))),
        }
    }

    pub fn as_ptr(&self) -> *mut c_void {
        self.buffer
    }

    pub fn is_null(&self) -> bool {
        self.buffer.is_null()
    }

    /// Atomically takes ownership of the acquire `SYNC_FD` (at most once across clones).
    pub fn take_acquire_fence_fd(&self) -> Option<i32> {
        self.acquire_fence.as_ref()?.0.lock().take()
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

/// Standard right-handed WebGPU/WGSL infinite-far perspective projection from asymmetric OpenXR FOV.
/// On Vulkan, `wgpu-hal` flips the viewport height so WGSL clip +Y lands at Vulkan row 0 (top),
/// matching OpenXR's Vulkan swapchain orientation directly without an extra Y flip.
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

pub fn vk_format_to_wgpu(format: i64) -> TextureFormat {
    match vk::Format::from_raw(format as i32) {
        vk::Format::R8G8B8A8_SRGB => TextureFormat::Rgba8UnormSrgb,
        vk::Format::R8G8B8A8_UNORM => TextureFormat::Rgba8Unorm,
        vk::Format::R16G16B16A16_SFLOAT => TextureFormat::Rgba16Float,
        other => panic!("Unsupported Vulkan swapchain format: {other:?}"),
    }
}

pub fn wgpu_format_to_vk(format: TextureFormat) -> vk::Format {
    match format {
        TextureFormat::Rgba8UnormSrgb => vk::Format::R8G8B8A8_SRGB,
        TextureFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
        TextureFormat::Rgba16Float => vk::Format::R16G16B16A16_SFLOAT,
        other => panic!("Unsupported wgpu format: {other:?}"),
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

fn create_texture_from_vk(
    device: &Device,
    vk_image: u64,
    resolution: UVec2,
    format: TextureFormat,
) -> Texture {
    use ash::vk::Handle as _;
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
        let hal_texture = hal::vulkan::Device::texture_from_raw(
            vk::Image::from_raw(vk_image),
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
            // OpenXR (or DesktopPictureTarget) owns the VkImage lifetime.
            Some(Box::new(|| ())),
        );

        device.create_texture_from_hal::<api::Vulkan>(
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

/// Wraps OpenXR Vulkan swapchain `VkImage` handles (`u64`) into `wgpu::TextureView`s.
pub fn create_vk_swapchain(
    device: &Device,
    vk_images: &[u64],
    resolution: UVec2,
    format: TextureFormat,
) -> Vec<TextureView> {
    vk_images
        .iter()
        .map(|&vk_img| {
            create_texture_from_vk(device, vk_img, resolution, format)
                .create_view(&Default::default())
        })
        .collect()
}

/// Shared Vulkan + `wgpu` (Vulkan backend) graphics context.
///
/// Field declaration order is significant for Drop safety: `wgpu` handles and Vulkan sub-caches
/// drop BEFORE `core: Arc<VulkanCore>` destroys the `VkDevice` and `VkInstance`.
pub struct GraphicsContext {
    queue: Queue,
    device: Device,
    _adapter: wgpu::Adapter,
    _instance: Instance,
    ahb_cache: RefCell<AhbImportCache>,
    cmd_ring: RefCell<CmdRing>,
    core: Arc<VulkanCore>,
}

impl GraphicsContext {
    pub fn new_vulkan(hooks: VulkanInitHooks<'_>) -> Result<Self, String> {
        use wgpu::hal::{self, api};

        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| format!("Failed to load Vulkan loader: {e}"))?;

        let loader_version = unsafe { entry.try_enumerate_instance_version() }
            .map_err(|e| format!("vkEnumerateInstanceVersion failed: {e:?}"))?
            .unwrap_or(vk::API_VERSION_1_0);
        let api_version = loader_version
            .min(hooks.api_version)
            .max(vk::API_VERSION_1_1);

        let flags = if cfg!(debug_assertions) {
            InstanceFlags::DEBUG | InstanceFlags::VALIDATION
        } else {
            InstanceFlags::empty()
        };

        let wgpu_inst_exts = hal::vulkan::Instance::desired_extensions(&entry, api_version, flags)
            .map_err(|e| format!("wgpu desired_extensions failed: {e}"))?;

        // Merge wgpu-desired + OpenXR-required instance extensions without duplicates.
        let mut seen_inst_exts = HashSet::<CString>::new();
        let mut all_inst_exts = Vec::<CString>::new();
        for &ext in &wgpu_inst_exts {
            let owned = ext.to_owned();
            if seen_inst_exts.insert(owned.clone()) {
                all_inst_exts.push(owned);
            }
        }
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

        let android_sdk_version = android_api_level();

        // Wrap the externally created VkInstance in wgpu-hal (ownership remains with VulkanCore).
        let hal_instance = unsafe {
            hal::vulkan::Instance::from_raw(
                entry.clone(),
                vk_instance.clone(),
                api_version,
                android_sdk_version,
                None,
                wgpu_inst_exts.clone(),
                flags,
                false,
                Some(Box::new(|| ())),
            )
            .map_err(|e| format!("wgpu hal::vulkan::Instance::from_raw failed: {e}"))?
        };

        let exposed_adapter = hal_instance
            .expose_adapter(physical_device)
            .ok_or_else(|| "wgpu rejected the OpenXR Vulkan physical device".to_owned())?;

        let required_features = Features::PUSH_CONSTANTS;
        let wgpu_dev_exts = exposed_adapter
            .adapter
            .required_device_extensions(required_features);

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
        for &ext in &wgpu_dev_exts {
            push_dev_ext(ext);
        }
        for ext in &hooks.extra_device_extensions {
            push_dev_ext(ext.as_c_str());
        }

        // Android AHardwareBuffer + YCbCr + Fragment Density Map + SyncFD semaphore exts.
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
        let supports_anisotropy = {
            let mut avail_feats2 = vk::PhysicalDeviceFeatures2::default()
                .push_next(&mut avail_ycbcr_feat)
                .push_next(&mut avail_fdm_feat);
            unsafe {
                vk_instance.get_physical_device_features2(physical_device, &mut avail_feats2);
            }
            avail_feats2.features.sampler_anisotropy == vk::TRUE
        };
        let supports_ycbcr_conversion = avail_ycbcr_feat.sampler_ycbcr_conversion == vk::TRUE;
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

        // Select a graphics queue family.
        let queue_families =
            unsafe { vk_instance.get_physical_device_queue_family_properties(physical_device) };
        let (queue_family_index, queue_family_props) = queue_families
            .iter()
            .enumerate()
            .find(|(_, props)| props.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .ok_or_else(|| "No Vulkan graphics queue family found".to_owned())?;
        let queue_family_index = queue_family_index as u32;
        let queue_index = 0u32;

        let queue_priorities = [1.0f32];
        let queue_create_infos = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&queue_priorities)];
        let dev_ext_ptrs: Vec<*const c_char> = all_dev_exts.iter().map(|s| s.as_ptr()).collect();

        let mut enabled_features = exposed_adapter
            .adapter
            .physical_device_features(&wgpu_dev_exts, required_features);

        let mut enable_ycbcr = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default()
            .sampler_ycbcr_conversion(supports_ycbcr_conversion);
        let mut enable_fdm = vk::PhysicalDeviceFragmentDensityMapFeaturesEXT::default()
            .fragment_density_map(supports_fragment_density_map)
            .fragment_density_map_non_subsampled_images(supports_fdm_non_subsampled);

        let mut device_create_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_create_infos)
            .enabled_extension_names(&dev_ext_ptrs);
        device_create_info = enabled_features.add_to_device_create(device_create_info);
        if supports_ycbcr_conversion {
            device_create_info = device_create_info.push_next(&mut enable_ycbcr);
        }
        if supports_fragment_density_map {
            device_create_info = device_create_info.push_next(&mut enable_fdm);
        }

        let raw_vk_device =
            (hooks.create_device)(&entry, &vk_instance, physical_device, &device_create_info)?;
        let vk_device = unsafe { ash::Device::load(vk_instance.fp_v1_0(), raw_vk_device) };
        let vk_queue = unsafe { vk_device.get_device_queue(queue_family_index, queue_index) };

        let entry_fallback = entry.clone();
        let vk_instance_fallback = vk_instance.clone();
        #[cfg(unix)]
        let sem_fd_fn = supports_sync_fd_semaphore
            .then(|| ash::khr::external_semaphore_fd::Device::new(&vk_instance, &vk_device));
        let pipeline_cache = unsafe {
            vk_device
                .create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None)
                .unwrap_or(vk::PipelineCache::null())
        };
        let core = Arc::new(VulkanCore {
            _entry: entry,
            instance: vk_instance,
            physical_device,
            device: vk_device.clone(),
            _queue: vk_queue,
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

        let open_device = unsafe {
            let core_guard = Arc::clone(&core);
            exposed_adapter
                .adapter
                .device_from_raw(
                    vk_device.clone(),
                    Some(Box::new(move || drop(core_guard))),
                    &wgpu_dev_exts,
                    required_features,
                    &MemoryHints::Performance,
                    queue_family_index,
                    queue_index,
                )
                .map_err(|e| format!("wgpu device_from_raw failed: {e}"))?
        };

        // Some mobile Vulkan 1.1 drivers (e.g. Adreno 650 driver 0682.0 on Android 10)
        // advertise VK_KHR_timeline_semaphore and report timelineSemaphore=VK_TRUE, yet
        // fail vkCreateSemaphore(TIMELINE) with VK_INCOMPLETE. Probe fence creation and,
        // if it fails, re-wrap the same VkInstance/VkDevice without
        // VK_KHR_get_physical_device_properties2 so wgpu-hal cleanly falls back to FencePool.
        let fence_ok = unsafe {
            use wgpu::hal::Device as _;
            match open_device.device.create_fence() {
                Ok(fence) => {
                    open_device.device.destroy_fence(fence);
                    true
                }
                Err(e) => {
                    balvr_common::warn!(
                        "Vulkan wgpu fence probe failed ({e:?}; driver likely advertises broken VK_KHR_timeline_semaphore); falling back to FencePool"
                    );
                    false
                }
            }
        };
        let (hal_instance, exposed_adapter, open_device) = if fence_ok {
            (hal_instance, exposed_adapter, open_device)
        } else {
            drop(open_device);
            drop(exposed_adapter);
            drop(hal_instance);

            let mut fallback_inst_exts = wgpu_inst_exts;
            fallback_inst_exts
                .retain(|&ext| ext != ash::khr::get_physical_device_properties2::NAME);
            let hal_instance = unsafe {
                hal::vulkan::Instance::from_raw(
                    entry_fallback,
                    vk_instance_fallback,
                    api_version,
                    android_sdk_version,
                    None,
                    fallback_inst_exts,
                    flags,
                    false,
                    Some(Box::new(|| ())),
                )
                .map_err(|e| format!("wgpu fallback hal::vulkan::Instance::from_raw failed: {e}"))?
            };
            let exposed_adapter =
                hal_instance
                    .expose_adapter(physical_device)
                    .ok_or_else(|| {
                        "wgpu fallback rejected the OpenXR Vulkan physical device".to_owned()
                    })?;
            let fallback_dev_exts = exposed_adapter
                .adapter
                .required_device_extensions(required_features);
            let core_guard = Arc::clone(&core);
            let open_device = unsafe {
                exposed_adapter
                    .adapter
                    .device_from_raw(
                        vk_device.clone(),
                        Some(Box::new(move || drop(core_guard))),
                        &fallback_dev_exts,
                        required_features,
                        &MemoryHints::Performance,
                        queue_family_index,
                        queue_index,
                    )
                    .map_err(|e| format!("wgpu fallback device_from_raw failed: {e}"))?
            };
            (hal_instance, exposed_adapter, open_device)
        };

        let wgpu_instance = unsafe { Instance::from_hal::<api::Vulkan>(hal_instance) };
        let wgpu_adapter = unsafe { wgpu_instance.create_adapter_from_hal(exposed_adapter) };
        let (device, queue) = unsafe {
            wgpu_adapter
                .create_device_from_hal(
                    open_device,
                    &DeviceDescriptor {
                        label: Some("BALVR Vulkan"),
                        required_features,
                        required_limits: Limits {
                            max_push_constant_size: MAX_PUSH_CONSTANTS_SIZE,
                            ..wgpu_adapter.limits()
                        },
                        memory_hints: MemoryHints::Performance,
                        trace: Trace::Off,
                    },
                )
                .map_err(|e| format!("wgpu create_device_from_hal failed: {e}"))?
        };

        let dev_name = unsafe { CStr::from_ptr(phys_props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        balvr_common::info!(
            "Vulkan initialized: {} (API {}.{}.{}, AHB={}, YCbCr={}, FDM={}, appFDM={} ({}x{}), SyncFD={}, maxAniso={:.1})",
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
            max_anisotropy,
        );

        let cmd_ring = CmdRing::new(vk_device, vk_queue, queue_family_index);
        let ahb_cache = AhbImportCache::new(Arc::clone(&core));

        Ok(Self {
            queue,
            device,
            _adapter: wgpu_adapter,
            _instance: wgpu_instance,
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

fn android_api_level() -> u32 {
    #[cfg(target_os = "android")]
    {
        unsafe extern "C" {
            fn android_get_device_api_level() -> i32;
        }
        unsafe { android_get_device_api_level().max(28) as u32 }
    }
    #[cfg(not(target_os = "android"))]
    {
        0
    }
}
