//! `XR_KHR_vulkan_enable` & `XR_KHR_vulkan_enable2` backend.
//!
//! Creates shared D3D11 NT-handle textures on the matching adapter LUID and imports them into the
//! application's `VkDevice` via `VK_KHR_external_memory_win32` (`D3D11_TEXTURE_BIT`), so the
//! compositor consumes Vulkan swapchains through the exact same zero-copy shared-handle path as
//! D3D11.

use std::{
    ffi::{CStr, CString, c_char, c_void},
    sync::Arc,
};

use windows::{
    Win32::{
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
                ID3D11Device,
            },
            Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
        },
        System::LibraryLoader::{GetProcAddress, LoadLibraryA},
    },
    core::PCSTR,
};

use crate::{
    d3d11::{GpuDevice, ImageWait, SharedImage},
    xr_api as xr,
};

pub const VULKAN_INSTANCE_EXTENSIONS: &str = "VK_KHR_external_memory_capabilities VK_KHR_external_semaphore_capabilities VK_KHR_get_physical_device_properties2";
pub const VULKAN_DEVICE_EXTENSIONS: &str = "VK_KHR_external_memory VK_KHR_external_memory_win32 VK_KHR_external_semaphore VK_KHR_external_semaphore_win32 VK_KHR_dedicated_allocation";

/// Supported `VkFormat` values enumerated by `xrEnumerateSwapchainFormats` for Vulkan sessions.
pub const VULKAN_SWAPCHAIN_FORMATS: [i64; 12] = [
    43,  // VK_FORMAT_R8G8B8A8_SRGB
    50,  // VK_FORMAT_B8G8R8A8_SRGB
    37,  // VK_FORMAT_R8G8B8A8_UNORM
    44,  // VK_FORMAT_B8G8R8A8_UNORM
    97,  // VK_FORMAT_R16G16B16A16_SFLOAT
    91,  // VK_FORMAT_R16G16B16A16_UNORM
    64,  // VK_FORMAT_A2B10G10R10_UNORM_PACK32
    122, // VK_FORMAT_B10G11R11_UFLOAT_PACK32
    126, // VK_FORMAT_D32_SFLOAT
    129, // VK_FORMAT_D24_UNORM_S8_UINT
    130, // VK_FORMAT_D32_SFLOAT_S8_UINT
    124, // VK_FORMAT_D16_UNORM
];

pub fn vk_format_to_dxgi(vk_format: i64) -> Option<i64> {
    Some(match vk_format {
        43 => 29,  // R8G8B8A8_UNORM_SRGB
        50 => 91,  // B8G8R8A8_UNORM_SRGB
        37 => 28,  // R8G8B8A8_UNORM
        44 => 87,  // B8G8R8A8_UNORM
        97 => 10,  // R16G16B16A16_FLOAT
        91 => 11,  // R16G16B16A16_UNORM
        64 => 24,  // R10G10B10A2_UNORM
        122 => 26, // R11G11B10_FLOAT
        126 => 40, // D32_FLOAT
        129 => 45, // D24_UNORM_S8_UINT
        130 => 20, // D32_FLOAT_S8X24_UINT
        124 => 55, // D16_UNORM
        _ => return None,
    })
}

pub fn create_d3d11_device_for_luid(target_luid: u64) -> Result<GpuDevice, String> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
    let mut chosen = None;
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let luid = (desc.AdapterLuid.LowPart as u64)
                | ((desc.AdapterLuid.HighPart as u32 as u64) << 32);
            if target_luid == 0 || luid == target_luid {
                chosen = Some(adapter);
                break;
            }
        }
    }
    let adapter =
        chosen.ok_or_else(|| format!("no DXGI adapter matching LUID {target_luid:#x}"))?;
    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
    let device = device.ok_or("D3D11CreateDevice returned null")?;
    let raw = windows::core::Interface::as_raw(&device);
    GpuDevice::from_raw(raw).ok_or_else(|| "GpuDevice::from_raw failed".to_owned())
}

// Minimal Vulkan ABI types & constants for dynamic loading.
const VK_SUCCESS: i32 = 0;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: i32 = 1000059001;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES: i32 = 1000071004;
const VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO: i32 = 14;
const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO: i32 = 5;
const VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO: i32 = 1000072001;
const VK_STRUCTURE_TYPE_IMPORT_MEMORY_WIN32_HANDLE_INFO_KHR: i32 = 1000073000;
const VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO: i32 = 1000127000;
const VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_TEXTURE_BIT: u32 = 0x0000_0008;
const VK_IMAGE_TYPE_2D: i32 = 1;
const VK_IMAGE_TILING_OPTIMAL: i32 = 0;
const VK_SHARING_MODE_EXCLUSIVE: i32 = 0;
const VK_IMAGE_LAYOUT_UNDEFINED: i32 = 0;
const VK_IMAGE_CREATE_CUBE_COMPATIBLE_BIT: u32 = 0x10;
const VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT: u32 = 0x08;
const VK_IMAGE_USAGE_TRANSFER_SRC_BIT: u32 = 0x01;
const VK_IMAGE_USAGE_TRANSFER_DST_BIT: u32 = 0x02;
const VK_IMAGE_USAGE_SAMPLED_BIT: u32 = 0x04;
const VK_IMAGE_USAGE_STORAGE_BIT: u32 = 0x08;
const VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT: u32 = 0x10;
const VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT: u32 = 0x20;
const VK_IMAGE_USAGE_INPUT_ATTACHMENT_BIT: u32 = 0x80;

type VkResult = i32;
type VkInstance = *mut c_void;
type VkPhysicalDevice = *mut c_void;
type VkDevice = *mut c_void;
type VkQueue = *mut c_void;
type VkImage = u64;
type VkDeviceMemory = u64;

type PfnVkGetInstanceProcAddr =
    unsafe extern "system" fn(VkInstance, *const c_char) -> *const c_void;
type PfnVkGetDeviceProcAddr = unsafe extern "system" fn(VkDevice, *const c_char) -> *const c_void;
type PfnVkEnumeratePhysicalDevices =
    unsafe extern "system" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult;
type PfnVkGetPhysicalDeviceProperties2 = unsafe extern "system" fn(VkPhysicalDevice, *mut c_void);
type PfnVkGetPhysicalDeviceMemoryProperties =
    unsafe extern "system" fn(VkPhysicalDevice, *mut VkPhysicalDeviceMemoryProperties);
type PfnVkGetDeviceQueue = unsafe extern "system" fn(VkDevice, u32, u32, *mut VkQueue);
type PfnVkCreateImage = unsafe extern "system" fn(
    VkDevice,
    *const VkImageCreateInfo,
    *const c_void,
    *mut VkImage,
) -> VkResult;
type PfnVkDestroyImage = unsafe extern "system" fn(VkDevice, VkImage, *const c_void);
type PfnVkGetImageMemoryRequirements =
    unsafe extern "system" fn(VkDevice, VkImage, *mut VkMemoryRequirements);
type PfnVkAllocateMemory = unsafe extern "system" fn(
    VkDevice,
    *const VkMemoryAllocateInfo,
    *const c_void,
    *mut VkDeviceMemory,
) -> VkResult;
type PfnVkFreeMemory = unsafe extern "system" fn(VkDevice, VkDeviceMemory, *const c_void);
type PfnVkBindImageMemory =
    unsafe extern "system" fn(VkDevice, VkImage, VkDeviceMemory, u64) -> VkResult;
type PfnVkQueueWaitIdle = unsafe extern "system" fn(VkQueue) -> VkResult;
type PfnVkCreateInstance =
    unsafe extern "system" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult;
type PfnVkCreateDevice = unsafe extern "system" fn(
    VkPhysicalDevice,
    *const c_void,
    *const c_void,
    *mut VkDevice,
) -> VkResult;

#[repr(C)]
struct VkPhysicalDeviceIDProperties {
    s_type: i32,
    p_next: *mut c_void,
    device_uuid: [u8; 16],
    driver_uuid: [u8; 16],
    device_luid: [u8; 8],
    device_node_mask: u32,
    device_luid_valid: u32,
}

#[repr(C)]
struct VkPhysicalDeviceProperties2 {
    s_type: i32,
    p_next: *mut c_void,
    properties: [u8; 824],
}

#[repr(C)]
struct VkExtent3D {
    width: u32,
    height: u32,
    depth: u32,
}

#[repr(C)]
struct VkImageCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    image_type: i32,
    format: i32,
    extent: VkExtent3D,
    mip_levels: u32,
    array_layers: u32,
    samples: u32,
    tiling: i32,
    usage: u32,
    sharing_mode: i32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
    initial_layout: i32,
}

#[repr(C)]
struct VkExternalMemoryImageCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
struct VkMemoryRequirements {
    size: u64,
    alignment: u64,
    memory_type_bits: u32,
}

#[repr(C)]
struct VkMemoryAllocateInfo {
    s_type: i32,
    p_next: *const c_void,
    allocation_size: u64,
    memory_type_index: u32,
}

#[repr(C)]
struct VkImportMemoryWin32HandleInfoKHR {
    s_type: i32,
    p_next: *const c_void,
    handle_type: u32,
    handle: *mut c_void,
    name: *const u16,
}

#[repr(C)]
struct VkMemoryDedicatedAllocateInfo {
    s_type: i32,
    p_next: *const c_void,
    image: VkImage,
    buffer: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryType {
    property_flags: u32,
    heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryHeap {
    size: u64,
    flags: u32,
}

#[repr(C)]
struct VkPhysicalDeviceMemoryProperties {
    memory_type_count: u32,
    memory_types: [VkMemoryType; 32],
    memory_heap_count: u32,
    memory_heaps: [VkMemoryHeap; 16],
}

#[repr(C)]
struct VkInstanceCreateInfoRaw {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    p_application_info: *const c_void,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
struct VkDeviceCreateInfoRaw {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    queue_create_info_count: u32,
    p_queue_create_infos: *const c_void,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
    p_enabled_features: *const c_void,
}

unsafe fn load_vk_proc<T>(name: &CStr) -> Option<T> {
    let module = unsafe { LoadLibraryA(PCSTR(c"vulkan-1.dll".as_ptr() as *const u8)) }.ok()?;
    let proc = unsafe { GetProcAddress(module, PCSTR(name.as_ptr() as *const u8)) }?;
    Some(unsafe { std::mem::transmute_copy(&proc) })
}

fn load_vk_get_instance_proc_addr() -> Option<PfnVkGetInstanceProcAddr> {
    unsafe { load_vk_proc(c"vkGetInstanceProcAddr") }
}

unsafe fn get_inst_fn<T>(
    get_proc: PfnVkGetInstanceProcAddr,
    instance: VkInstance,
    name: &CStr,
) -> Option<T> {
    let ptr = unsafe { get_proc(instance, name.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
}

unsafe fn get_dev_fn<T>(
    get_proc: PfnVkGetDeviceProcAddr,
    device: VkDevice,
    name: &CStr,
) -> Option<T> {
    let ptr = unsafe { get_proc(device, name.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
}

/// Finds the `VkPhysicalDevice` whose `deviceLUID` matches `adapter_luid`.
pub fn get_physical_device_by_luid(
    instance: *mut c_void,
    adapter_luid: u64,
) -> Result<*mut c_void, String> {
    if instance.is_null() {
        return Err("null VkInstance".to_owned());
    }
    let gipa = load_vk_get_instance_proc_addr()
        .ok_or_else(|| "vulkan-1.dll / vkGetInstanceProcAddr unavailable".to_owned())?;
    let enum_devs: PfnVkEnumeratePhysicalDevices =
        unsafe { get_inst_fn(gipa, instance, c"vkEnumeratePhysicalDevices") }
            .ok_or("vkEnumeratePhysicalDevices missing")?;
    let mut count = 0u32;
    let res = unsafe { enum_devs(instance, &mut count, std::ptr::null_mut()) };
    if res != VK_SUCCESS || count == 0 {
        return Err(format!(
            "vkEnumeratePhysicalDevices failed ({res}, count={count})"
        ));
    }
    let mut devs = vec![std::ptr::null_mut(); count as usize];
    let res = unsafe { enum_devs(instance, &mut count, devs.as_mut_ptr()) };
    if res != VK_SUCCESS {
        return Err(format!("vkEnumeratePhysicalDevices(list) failed ({res})"));
    }
    if adapter_luid == 0 {
        return Ok(devs[0]);
    }
    let get_props2: Option<PfnVkGetPhysicalDeviceProperties2> = unsafe {
        get_inst_fn(gipa, instance, c"vkGetPhysicalDeviceProperties2")
            .or_else(|| get_inst_fn(gipa, instance, c"vkGetPhysicalDeviceProperties2KHR"))
    };
    if let Some(get_props2) = get_props2 {
        let target_bytes = adapter_luid.to_le_bytes();
        for &dev in &devs {
            let mut id_props = VkPhysicalDeviceIDProperties {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES,
                p_next: std::ptr::null_mut(),
                device_uuid: [0; 16],
                driver_uuid: [0; 16],
                device_luid: [0; 8],
                device_node_mask: 0,
                device_luid_valid: 0,
            };
            let mut props2 = VkPhysicalDeviceProperties2 {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                p_next: (&mut id_props as *mut VkPhysicalDeviceIDProperties).cast(),
                properties: [0; 824],
            };
            unsafe {
                get_props2(
                    dev,
                    (&mut props2 as *mut VkPhysicalDeviceProperties2).cast(),
                )
            };
            if id_props.device_luid_valid != 0 && id_props.device_luid == target_bytes {
                return Ok(dev);
            }
        }
    }
    Ok(devs[0])
}

/// `xrCreateVulkanInstanceKHR` helper: merges required instance extensions and invokes `vkCreateInstance`.
pub unsafe fn create_vulkan_instance(
    info: &xr::VulkanInstanceCreateInfoKHR,
    out_instance: *mut *mut c_void,
    out_vk_result: *mut i32,
) -> xr::Result {
    if info.vulkan_create_info.is_null() || out_instance.is_null() || out_vk_result.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let gipa: PfnVkGetInstanceProcAddr = match info.pfn_get_instance_proc_addr {
        Some(f) => unsafe { std::mem::transmute(f) },
        None => match load_vk_get_instance_proc_addr() {
            Some(f) => f,
            None => return xr::Result::ERROR_RUNTIME_FAILURE,
        },
    };
    let Some(vk_create_instance): Option<PfnVkCreateInstance> =
        (unsafe { get_inst_fn(gipa, std::ptr::null_mut(), c"vkCreateInstance") })
    else {
        return xr::Result::ERROR_RUNTIME_FAILURE;
    };
    let orig = unsafe { &*(info.vulkan_create_info as *const VkInstanceCreateInfoRaw) };
    let mut exts: Vec<CString> = Vec::new();
    for i in 0..orig.enabled_extension_count as usize {
        let p = unsafe { *orig.pp_enabled_extension_names.add(i) };
        if !p.is_null()
            && let Ok(s) = unsafe { CStr::from_ptr(p) }.to_str()
            && let Ok(cs) = CString::new(s)
        {
            exts.push(cs);
        }
    }
    for req in VULKAN_INSTANCE_EXTENSIONS.split_whitespace() {
        if !exts.iter().any(|e| e.to_str() == Ok(req))
            && let Ok(cs) = CString::new(req)
        {
            exts.push(cs);
        }
    }
    let ext_ptrs: Vec<*const c_char> = exts.iter().map(|s| s.as_ptr()).collect();
    let patched = VkInstanceCreateInfoRaw {
        enabled_extension_count: ext_ptrs.len() as u32,
        pp_enabled_extension_names: ext_ptrs.as_ptr(),
        ..*orig
    };
    let vk_res = unsafe {
        vk_create_instance(
            (&patched as *const VkInstanceCreateInfoRaw).cast(),
            info.vulkan_allocator,
            out_instance,
        )
    };
    unsafe { *out_vk_result = vk_res };
    xr::Result::SUCCESS
}

/// `xrCreateVulkanDeviceKHR` helper: merges required device extensions and invokes `vkCreateDevice`.
pub unsafe fn create_vulkan_device(
    vk_instance: *mut c_void,
    info: &xr::VulkanDeviceCreateInfoKHR,
    out_device: *mut *mut c_void,
    out_vk_result: *mut i32,
) -> xr::Result {
    if info.vulkan_create_info.is_null()
        || info.vulkan_physical_device.is_null()
        || out_device.is_null()
        || out_vk_result.is_null()
    {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let gipa: PfnVkGetInstanceProcAddr = match info.pfn_get_instance_proc_addr {
        Some(f) => unsafe { std::mem::transmute(f) },
        None => match load_vk_get_instance_proc_addr() {
            Some(f) => f,
            None => return xr::Result::ERROR_RUNTIME_FAILURE,
        },
    };
    let vk_create_device: Option<PfnVkCreateDevice> = if !vk_instance.is_null() {
        unsafe { get_inst_fn(gipa, vk_instance, c"vkCreateDevice") }
    } else {
        None
    }
    .or_else(|| unsafe { load_vk_proc(c"vkCreateDevice") });
    let Some(vk_create_device) = vk_create_device else {
        return xr::Result::ERROR_RUNTIME_FAILURE;
    };
    let orig = unsafe { &*(info.vulkan_create_info as *const VkDeviceCreateInfoRaw) };
    let mut exts: Vec<CString> = Vec::new();
    for i in 0..orig.enabled_extension_count as usize {
        let p = unsafe { *orig.pp_enabled_extension_names.add(i) };
        if !p.is_null()
            && let Ok(s) = unsafe { CStr::from_ptr(p) }.to_str()
            && let Ok(cs) = CString::new(s)
        {
            exts.push(cs);
        }
    }
    for req in VULKAN_DEVICE_EXTENSIONS.split_whitespace() {
        if !exts.iter().any(|e| e.to_str() == Ok(req))
            && let Ok(cs) = CString::new(req)
        {
            exts.push(cs);
        }
    }
    let ext_ptrs: Vec<*const c_char> = exts.iter().map(|s| s.as_ptr()).collect();
    let patched = VkDeviceCreateInfoRaw {
        enabled_extension_count: ext_ptrs.len() as u32,
        pp_enabled_extension_names: ext_ptrs.as_ptr(),
        ..*orig
    };
    let vk_res = unsafe {
        vk_create_device(
            info.vulkan_physical_device,
            (&patched as *const VkDeviceCreateInfoRaw).cast(),
            info.vulkan_allocator,
            out_device,
        )
    };
    unsafe { *out_vk_result = vk_res };
    xr::Result::SUCCESS
}

struct VkFns {
    device: VkDevice,
    queue: VkQueue,
    mem_props: VkPhysicalDeviceMemoryProperties,
    create_image: PfnVkCreateImage,
    destroy_image: PfnVkDestroyImage,
    get_image_mem_reqs: PfnVkGetImageMemoryRequirements,
    allocate_memory: PfnVkAllocateMemory,
    free_memory: PfnVkFreeMemory,
    bind_image_memory: PfnVkBindImageMemory,
    queue_wait_idle: PfnVkQueueWaitIdle,
}

unsafe impl Send for VkFns {}
unsafe impl Sync for VkFns {}

pub struct VulkanDevice {
    fns: Arc<VkFns>,
    d3d11: GpuDevice,
}

unsafe impl Send for VulkanDevice {}

pub struct VulkanImage {
    fns: Arc<VkFns>,
    vk_image: VkImage,
    vk_memory: VkDeviceMemory,
    d3d11_image: SharedImage,
    pub width: u32,
    pub height: u32,
}

unsafe impl Send for VulkanImage {}

impl Drop for VulkanImage {
    fn drop(&mut self) {
        unsafe {
            if self.vk_image != 0 {
                (self.fns.destroy_image)(self.fns.device, self.vk_image, std::ptr::null());
            }
            if self.vk_memory != 0 {
                (self.fns.free_memory)(self.fns.device, self.vk_memory, std::ptr::null());
            }
        }
    }
}

impl VulkanImage {
    pub fn vk_image(&self) -> u64 {
        self.vk_image
    }

    pub fn shared_handle(&self) -> Option<u64> {
        self.d3d11_image.shared_handle()
    }

    pub fn waiter(&self) -> ImageWait {
        self.d3d11_image.waiter()
    }

    pub fn release(&self) -> windows::core::Result<()> {
        unsafe {
            let _ = (self.fns.queue_wait_idle)(self.fns.queue);
        }
        self.d3d11_image.release()
    }
}

impl VulkanDevice {
    pub fn share(&self) -> Self {
        Self {
            fns: Arc::clone(&self.fns),
            d3d11: self.d3d11.share(),
        }
    }

    pub fn from_binding(
        binding: &xr::GraphicsBindingVulkanKHR,
        adapter_luid: u64,
    ) -> Result<Self, String> {
        if binding.instance.is_null()
            || binding.physical_device.is_null()
            || binding.device.is_null()
        {
            return Err("null Vulkan handle in GraphicsBindingVulkanKHR".to_owned());
        }
        let gipa = load_vk_get_instance_proc_addr().ok_or("vulkan-1.dll unavailable")?;
        let get_dev_proc: PfnVkGetDeviceProcAddr =
            unsafe { get_inst_fn(gipa, binding.instance, c"vkGetDeviceProcAddr") }
                .ok_or("vkGetDeviceProcAddr missing")?;
        let get_mem_props: PfnVkGetPhysicalDeviceMemoryProperties = unsafe {
            get_inst_fn(
                gipa,
                binding.instance,
                c"vkGetPhysicalDeviceMemoryProperties",
            )
        }
        .ok_or("vkGetPhysicalDeviceMemoryProperties missing")?;
        let mut mem_props = VkPhysicalDeviceMemoryProperties {
            memory_type_count: 0,
            memory_types: [VkMemoryType {
                property_flags: 0,
                heap_index: 0,
            }; 32],
            memory_heap_count: 0,
            memory_heaps: [VkMemoryHeap { size: 0, flags: 0 }; 16],
        };
        unsafe { get_mem_props(binding.physical_device, &mut mem_props) };

        let get_queue: PfnVkGetDeviceQueue =
            unsafe { get_dev_fn(get_dev_proc, binding.device, c"vkGetDeviceQueue") }
                .ok_or("vkGetDeviceQueue missing")?;
        let mut queue = std::ptr::null_mut();
        unsafe {
            get_queue(
                binding.device,
                binding.queue_family_index,
                binding.queue_index,
                &mut queue,
            )
        };
        if queue.is_null() {
            return Err("vkGetDeviceQueue returned null".to_owned());
        }
        let fns = Arc::new(VkFns {
            device: binding.device,
            queue,
            mem_props,
            create_image: unsafe { get_dev_fn(get_dev_proc, binding.device, c"vkCreateImage") }
                .ok_or("vkCreateImage missing")?,
            destroy_image: unsafe { get_dev_fn(get_dev_proc, binding.device, c"vkDestroyImage") }
                .ok_or("vkDestroyImage missing")?,
            get_image_mem_reqs: unsafe {
                get_dev_fn(
                    get_dev_proc,
                    binding.device,
                    c"vkGetImageMemoryRequirements",
                )
            }
            .ok_or("vkGetImageMemoryRequirements missing")?,
            allocate_memory: unsafe {
                get_dev_fn(get_dev_proc, binding.device, c"vkAllocateMemory")
            }
            .ok_or("vkAllocateMemory missing")?,
            free_memory: unsafe { get_dev_fn(get_dev_proc, binding.device, c"vkFreeMemory") }
                .ok_or("vkFreeMemory missing")?,
            bind_image_memory: unsafe {
                get_dev_fn(get_dev_proc, binding.device, c"vkBindImageMemory")
            }
            .ok_or("vkBindImageMemory missing")?,
            queue_wait_idle: unsafe {
                get_dev_fn(get_dev_proc, binding.device, c"vkQueueWaitIdle")
            }
            .ok_or("vkQueueWaitIdle missing")?,
        });
        let d3d11 = create_d3d11_device_for_luid(adapter_luid)?;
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
        vk_format: i64,
        sample_count: u32,
        face_count: u32,
        array_size: u32,
        mip_count: u32,
        usage: xr::SwapchainUsageFlags,
        static_image: bool,
    ) -> Result<Vec<VulkanImage>, String> {
        let dxgi_format = vk_format_to_dxgi(vk_format)
            .ok_or_else(|| format!("unsupported Vulkan swapchain format {vk_format}"))?;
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
        let is_cube = face_count == 6;
        let effective_array = array_size
            .max(1)
            .saturating_mul(if is_cube { 6 } else { 1 });
        let samples = sample_count.max(1);
        let mip_levels = if samples > 1 { 1 } else { mip_count.max(1) };

        let mut vk_usage = 0u32;
        if usage.contains(xr::SwapchainUsageFlags::COLOR_ATTACHMENT) || usage.0 == 0 {
            vk_usage |= VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
        }
        if usage.contains(xr::SwapchainUsageFlags::DEPTH_STENCIL_ATTACHMENT) {
            vk_usage |= VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT;
        }
        if usage.contains(xr::SwapchainUsageFlags::SAMPLED) {
            vk_usage |= VK_IMAGE_USAGE_SAMPLED_BIT;
        }
        if usage.contains(xr::SwapchainUsageFlags::UNORDERED_ACCESS) {
            vk_usage |= VK_IMAGE_USAGE_STORAGE_BIT;
        }
        if usage.contains(xr::SwapchainUsageFlags::TRANSFER_SRC) {
            vk_usage |= VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
        }
        if usage.contains(xr::SwapchainUsageFlags::TRANSFER_DST) {
            vk_usage |= VK_IMAGE_USAGE_TRANSFER_DST_BIT;
        }
        if usage.contains(xr::SwapchainUsageFlags::INPUT_ATTACHMENT) {
            vk_usage |= VK_IMAGE_USAGE_INPUT_ATTACHMENT_BIT;
        }
        let mut vk_flags = 0u32;
        if is_cube {
            vk_flags |= VK_IMAGE_CREATE_CUBE_COMPATIBLE_BIT;
        }
        if usage.contains(xr::SwapchainUsageFlags::MUTABLE_FORMAT) {
            vk_flags |= VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT;
        }

        let mut out = Vec::with_capacity(d3d11_images.len());
        for d3d11_img in d3d11_images {
            let shared_handle = d3d11_img.shared_handle();
            let ext_info = VkExternalMemoryImageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
                p_next: std::ptr::null(),
                handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_TEXTURE_BIT,
            };
            let create_info = VkImageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                p_next: if shared_handle.is_some() {
                    (&ext_info as *const VkExternalMemoryImageCreateInfo).cast()
                } else {
                    std::ptr::null()
                },
                flags: vk_flags,
                image_type: VK_IMAGE_TYPE_2D,
                format: vk_format as i32,
                extent: VkExtent3D {
                    width: width.max(1),
                    height: height.max(1),
                    depth: 1,
                },
                mip_levels,
                array_layers: effective_array,
                samples,
                tiling: VK_IMAGE_TILING_OPTIMAL,
                usage: vk_usage,
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                queue_family_index_count: 0,
                p_queue_family_indices: std::ptr::null(),
                initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
            };
            let mut vk_image: VkImage = 0;
            let res = unsafe {
                (self.fns.create_image)(
                    self.fns.device,
                    &create_info,
                    std::ptr::null(),
                    &mut vk_image,
                )
            };
            if res != VK_SUCCESS || vk_image == 0 {
                return Err(format!("vkCreateImage failed ({res})"));
            }
            let mut mem_reqs = VkMemoryRequirements {
                size: 0,
                alignment: 0,
                memory_type_bits: 0,
            };
            unsafe { (self.fns.get_image_mem_reqs)(self.fns.device, vk_image, &mut mem_reqs) };
            let mem_type = (0..self.fns.mem_props.memory_type_count)
                .find(|&i| (mem_reqs.memory_type_bits & (1 << i)) != 0)
                .ok_or("no compatible Vulkan memory type")?;

            let dedicated = VkMemoryDedicatedAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
                p_next: std::ptr::null(),
                image: vk_image,
                buffer: 0,
            };
            let import = VkImportMemoryWin32HandleInfoKHR {
                s_type: VK_STRUCTURE_TYPE_IMPORT_MEMORY_WIN32_HANDLE_INFO_KHR,
                p_next: (&dedicated as *const VkMemoryDedicatedAllocateInfo).cast(),
                handle_type: VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_TEXTURE_BIT,
                handle: shared_handle.unwrap_or(0) as usize as *mut c_void,
                name: std::ptr::null(),
            };
            let alloc_info = VkMemoryAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                p_next: if shared_handle.is_some() {
                    (&import as *const VkImportMemoryWin32HandleInfoKHR).cast()
                } else {
                    (&dedicated as *const VkMemoryDedicatedAllocateInfo).cast()
                },
                allocation_size: mem_reqs.size,
                memory_type_index: mem_type,
            };
            let mut vk_memory: VkDeviceMemory = 0;
            let res = unsafe {
                (self.fns.allocate_memory)(
                    self.fns.device,
                    &alloc_info,
                    std::ptr::null(),
                    &mut vk_memory,
                )
            };
            if res != VK_SUCCESS || vk_memory == 0 {
                unsafe { (self.fns.destroy_image)(self.fns.device, vk_image, std::ptr::null()) };
                return Err(format!("vkAllocateMemory failed ({res})"));
            }
            let res =
                unsafe { (self.fns.bind_image_memory)(self.fns.device, vk_image, vk_memory, 0) };
            if res != VK_SUCCESS {
                unsafe {
                    (self.fns.destroy_image)(self.fns.device, vk_image, std::ptr::null());
                    (self.fns.free_memory)(self.fns.device, vk_memory, std::ptr::null());
                }
                return Err(format!("vkBindImageMemory failed ({res})"));
            }
            out.push(VulkanImage {
                fns: Arc::clone(&self.fns),
                vk_image,
                vk_memory,
                width: d3d11_img.width,
                height: d3d11_img.height,
                d3d11_image: d3d11_img,
            });
        }
        Ok(out)
    }
}
