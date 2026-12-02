use ash::vk;
use balvr_common::glam::UVec2;
use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_char, c_void},
    mem,
    path::PathBuf,
    slice,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};

/// Number of in-flight command buffers / dynamic UBO slices in the ring.
/// Sized to 8 so VR + in-VR desktop overlay + menu + ray passes never wrap within one frame.
pub(crate) const FRAME_RING: usize = 8;

/// Heap-pinned snapshot of the `VkInstanceCreateInfo` and `VkDeviceCreateInfo` (plus all backing
/// extension strings, queue infos, and `pNext` feature structs) used to create the shared
/// `VkDevice`. Kept alive inside `Arc<VulkanCore>` so Granite's external-device
/// `get_existing_create_info()` pointers remain valid for the entire lifetime of `pyrowave_device`.
///
/// The struct is boxed BEFORE its internal pointers are wired, so moving the `Box` never
/// invalidates any self-referential pointer.
pub(crate) struct PyroCreateInfoBacking {
    pub _inst_exts: Vec<CString>,
    pub _inst_ext_ptrs: Vec<*const c_char>,
    pub _dev_exts: Vec<CString>,
    pub _dev_ext_ptrs: Vec<*const c_char>,
    pub app_info: vk::ApplicationInfo<'static>,
    pub queue_priorities: [f32; 2],
    pub actual_queue_info: vk::DeviceQueueCreateInfo<'static>,
    pub pyro_queue_info: vk::DeviceQueueCreateInfo<'static>,
    pub features2: vk::PhysicalDeviceFeatures2<'static>,
    pub ycbcr_features: vk::PhysicalDeviceSamplerYcbcrConversionFeatures<'static>,
    pub fdm_features: vk::PhysicalDeviceFragmentDensityMapFeaturesEXT<'static>,
    pub vk11_features: vk::PhysicalDeviceVulkan11Features<'static>,
    pub vk12_features: vk::PhysicalDeviceVulkan12Features<'static>,
    pub vk13_features: vk::PhysicalDeviceVulkan13Features<'static>,
    pub float16_int8_features: vk::PhysicalDeviceShaderFloat16Int8Features<'static>,
    pub storage_16bit_features: vk::PhysicalDevice16BitStorageFeatures<'static>,
    pub storage_8bit_features: vk::PhysicalDevice8BitStorageFeatures<'static>,
    pub subgroup_size_control_features: vk::PhysicalDeviceSubgroupSizeControlFeatures<'static>,
    pub sync2_features: vk::PhysicalDeviceSynchronization2Features<'static>,
    pub host_query_reset_features: vk::PhysicalDeviceHostQueryResetFeatures<'static>,
    pub instance_create_info: vk::InstanceCreateInfo<'static>,
    pub actual_device_create_info: vk::DeviceCreateInfo<'static>,
    pub pyro_device_create_info: vk::DeviceCreateInfo<'static>,
}

// Read-only after creation; Vulkan create-info pointers target fields inside the same Box.
unsafe impl Send for PyroCreateInfoBacking {}
unsafe impl Sync for PyroCreateInfoBacking {}

/// Core Vulkan handles shared across all native Vulkan renderers via `Arc<VulkanCore>`.
/// Destroying `device` and `instance` happens strictly after all renderers and caches have
/// released their references.
pub(crate) struct VulkanCore {
    pub entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical_device: vk::PhysicalDevice,
    pub device: ash::Device,
    /// Primary OpenXR / graphics queue (`queue_index = 0`).
    pub queue: vk::Queue,
    /// Dedicated secondary queue (`queue_index = 1`) in `queue_family_index` for PyroWave decode,
    /// when the physical device exposes `>= 2` queues in the graphics family.
    pub pyro_queue: Option<vk::Queue>,
    /// Set to `1` if PyroWave's dedicated queue ever timed out during teardown so subsequent
    /// teardowns and process exit avoid `vkDeviceWaitIdle` and fall back to standalone decode.
    pub pyro_queue_leaked: Arc<AtomicU8>,
    pub pyro_backing: Box<PyroCreateInfoBacking>,
    pub queue_family_index: u32,
    pub queue_index: u32,
    pub memory_properties: vk::PhysicalDeviceMemoryProperties,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub supports_ahb: bool,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub supports_ycbcr_conversion: bool,
    pub supports_fragment_density_map: bool,
    /// `Some(texel_size)` when the device supports app-authored non-subsampled fragment density
    /// maps (`R8G8_UNORM` optimal tiling + `TRANSFER_DST`).
    pub app_fdm_texel_size: Option<vk::Extent2D>,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub supports_sync_fd_semaphore: bool,
    #[cfg(unix)]
    pub sem_fd_fn: Option<ash::khr::external_semaphore_fd::Device>,
    pub max_anisotropy: f32,
    pub timestamp_period_ns: f32,
    pub timestamp_valid_bits: u32,
    pub min_ubo_alignment: u64,
    pub pipeline_cache: Option<vk::PipelineCache>,
    pub pipeline_cache_path: Mutex<Option<PathBuf>>,
}

impl VulkanCore {
    pub fn find_memory_type(
        &self,
        type_bits: u32,
        required_flags: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        let props = &self.memory_properties;
        for i in 0..props.memory_type_count {
            if (type_bits & (1 << i)) != 0
                && props.memory_types[i as usize]
                    .property_flags
                    .contains(required_flags)
            {
                return Some(i);
            }
        }
        None
    }

    pub fn align_ubo_offset(&self, size: u64) -> u64 {
        let align = self.min_ubo_alignment.max(256);
        (size + align - 1) & !(align - 1)
    }

    /// Waits for all work on the primary OpenXR / graphics queue (`queue 0`) to finish.
    /// Intentionally uses `vkQueueWaitIdle` instead of `vkDeviceWaitIdle` so a stall on a
    /// secondary queue (e.g. PyroWave `queue 1`) can never deadlock renderer teardown.
    pub fn wait_idle(&self) {
        unsafe {
            let _ = self.device.queue_wait_idle(self.queue);
        }
    }

    pub fn get_instance_proc_addr_ptr(&self) -> *const c_void {
        self.entry.static_fn().get_instance_proc_addr as *const c_void
    }

    pub fn pipeline_cache_handle(&self) -> vk::PipelineCache {
        self.pipeline_cache.unwrap_or(vk::PipelineCache::null())
    }

    pub fn load_pipeline_cache(&self, path: PathBuf) {
        if let Some(cache) = self.pipeline_cache
            && let Ok(bytes) = std::fs::read(&path)
            && !bytes.is_empty()
        {
            let info = vk::PipelineCacheCreateInfo::default().initial_data(&bytes);
            if let Ok(loaded) = unsafe { self.device.create_pipeline_cache(&info, None) } {
                let _ = unsafe { self.device.merge_pipeline_caches(cache, &[loaded]) };
                unsafe {
                    self.device.destroy_pipeline_cache(loaded, None);
                }
            }
        }
        *self.pipeline_cache_path.lock().unwrap() = Some(path);
    }

    pub fn save_pipeline_cache(&self) {
        let Some(cache) = self.pipeline_cache else {
            return;
        };
        let Some(path) = self.pipeline_cache_path.lock().unwrap().clone() else {
            return;
        };
        if let Ok(data) = unsafe { self.device.get_pipeline_cache_data(cache) }
            && !data.is_empty()
        {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, data);
        }
    }
}

impl Drop for VulkanCore {
    fn drop(&mut self) {
        self.save_pipeline_cache();
        unsafe {
            if self.pyro_queue_leaked.load(Ordering::Acquire) != 0 {
                // PyroWave's dedicated queue hung during an earlier teardown; drain our primary
                // queue only and let the OS reclaim the device on exit rather than hanging in
                // vkDeviceWaitIdle.
                let _ = self.device.queue_wait_idle(self.queue);
                return;
            }
            let _ = self.device.device_wait_idle();
            if let Some(cache) = self.pipeline_cache {
                self.device.destroy_pipeline_cache(cache, None);
            }
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CmdSlotState {
    Idle,
    InFlight,
}

struct CmdSlot {
    cmd: vk::CommandBuffer,
    aux_cmd: vk::CommandBuffer,
    fence: vk::Fence,
    state: CmdSlotState,
}

/// Ring of reusable command buffers and fences for short raw-Vulkan submissions on the shared
/// graphics queue. Waiting only on the slot from `FRAME_RING` submissions ago avoids CPU stalls in
/// steady state while keeping all temporary/dynamic GPU resources safe to overwrite.
pub(crate) struct CmdRing {
    device: ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    slots: [CmdSlot; FRAME_RING],
    cursor: usize,
    submit_gen: u64,
}

impl CmdRing {
    pub fn new(device: ash::Device, queue: vk::Queue, queue_family_index: u32) -> Self {
        unsafe {
            let pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(queue_family_index),
                    None,
                )
                .expect("vkCreateCommandPool failed");
            let cmds_vec = device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count((FRAME_RING * 2) as u32),
                )
                .expect("vkAllocateCommandBuffers failed");
            let slots: [CmdSlot; FRAME_RING] = std::array::from_fn(|i| {
                let fence = device
                    .create_fence(
                        &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                        None,
                    )
                    .expect("vkCreateFence failed");
                CmdSlot {
                    cmd: cmds_vec[i],
                    aux_cmd: cmds_vec[FRAME_RING + i],
                    fence,
                    state: CmdSlotState::Idle,
                }
            });
            Self {
                device,
                queue,
                pool,
                slots,
                cursor: 0,
                submit_gen: 0,
            }
        }
    }

    /// Returns the monotonic generation id that will be assigned to the next submission.
    pub fn next_submit_gen(&self) -> u64 {
        self.submit_gen + 1
    }

    /// Records commands into the next ring slot and submits to the shared graphics queue.
    /// `f` receives `(cmd, slot_index)` so callers with ring-indexed resources (like dynamic UBOs)
    /// can stay synchronized with the fence.
    pub fn record_and_submit<R>(&mut self, f: impl FnOnce(vk::CommandBuffer, usize) -> R) -> R {
        self.record_and_submit_with_waits(&[], &[], f)
    }

    /// Like `record_and_submit`, but also waits on `wait_semaphores` at `wait_stages` on the GPU
    /// (used for `VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT` async decoder acquire fences).
    pub fn record_and_submit_with_waits<R>(
        &mut self,
        wait_semaphores: &[vk::Semaphore],
        wait_stages: &[vk::PipelineStageFlags],
        f: impl FnOnce(vk::CommandBuffer, usize) -> R,
    ) -> R {
        debug_assert_eq!(wait_semaphores.len(), wait_stages.len());
        let slot_idx = self.cursor;
        self.cursor = (self.cursor + 1) % FRAME_RING;
        self.submit_gen += 1;
        let slot = &mut self.slots[slot_idx];
        let cmd = slot.cmd;
        let fence = slot.fence;

        unsafe {
            if slot.state == CmdSlotState::InFlight {
                self.device
                    .wait_for_fences(&[fence], true, u64::MAX)
                    .expect("vkWaitForFences failed");
                slot.state = CmdSlotState::Idle;
            }
            self.device
                .reset_fences(&[fence])
                .expect("vkResetFences failed");
            self.device
                .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                .expect("vkResetCommandBuffer failed");
            self.device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .expect("vkBeginCommandBuffer failed");

            let result = f(cmd, slot_idx);

            self.device
                .end_command_buffer(cmd)
                .expect("vkEndCommandBuffer failed");
            let cmds = [cmd];
            let mut submit = vk::SubmitInfo::default().command_buffers(&cmds);
            if !wait_semaphores.is_empty() {
                submit = submit
                    .wait_semaphores(wait_semaphores)
                    .wait_dst_stage_mask(wait_stages);
            }
            self.device
                .queue_submit(self.queue, &[submit], fence)
                .expect("vkQueueSubmit failed");
            slot.state = CmdSlotState::InFlight;
            result
        }
    }

    /// Records two sequential command buffers within the same ring slot and submits them in two
    /// separate `vkQueueSubmit` calls with independent wait semaphores. The first submission is
    /// kicked to the GPU immediately (with no fence) so it can overlap with producer work that
    /// feeds the second submission; the ring slot's fence is signaled by the second submission
    /// (which, per Vulkan 1.1 §7.4, covers all earlier submissions on the same queue).
    pub fn record_and_submit_split<R>(
        &mut self,
        first_waits: &[vk::Semaphore],
        first_stages: &[vk::PipelineStageFlags],
        second_waits: &[vk::Semaphore],
        second_stages: &[vk::PipelineStageFlags],
        record_first: impl FnOnce(vk::CommandBuffer, usize),
        record_second: impl FnOnce(vk::CommandBuffer, usize) -> R,
    ) -> R {
        debug_assert_eq!(first_waits.len(), first_stages.len());
        debug_assert_eq!(second_waits.len(), second_stages.len());
        let slot_idx = self.cursor;
        self.cursor = (self.cursor + 1) % FRAME_RING;
        self.submit_gen += 1;
        let slot = &mut self.slots[slot_idx];
        let cmd_first = slot.cmd;
        let cmd_second = slot.aux_cmd;
        let fence = slot.fence;

        unsafe {
            if slot.state == CmdSlotState::InFlight {
                self.device
                    .wait_for_fences(&[fence], true, u64::MAX)
                    .expect("vkWaitForFences failed");
                slot.state = CmdSlotState::Idle;
            }
            self.device
                .reset_fences(&[fence])
                .expect("vkResetFences failed");

            // Submission 1: main eyes (waits only on main decoder SYNC_FDs).
            self.device
                .reset_command_buffer(cmd_first, vk::CommandBufferResetFlags::empty())
                .expect("vkResetCommandBuffer failed");
            self.device
                .begin_command_buffer(
                    cmd_first,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .expect("vkBeginCommandBuffer failed");
            record_first(cmd_first, slot_idx);
            self.device
                .end_command_buffer(cmd_first)
                .expect("vkEndCommandBuffer failed");
            let first_cmds = [cmd_first];
            let mut submit_first = vk::SubmitInfo::default().command_buffers(&first_cmds);
            if !first_waits.is_empty() {
                submit_first = submit_first
                    .wait_semaphores(first_waits)
                    .wait_dst_stage_mask(first_stages);
            }
            self.device
                .queue_submit(self.queue, &[submit_first], vk::Fence::null())
                .expect("vkQueueSubmit (first) failed");

            // Submission 2: standalone inset quads (waits only on inset/PyroWave semaphore).
            self.device
                .reset_command_buffer(cmd_second, vk::CommandBufferResetFlags::empty())
                .expect("vkResetCommandBuffer failed");
            self.device
                .begin_command_buffer(
                    cmd_second,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .expect("vkBeginCommandBuffer failed");
            let result = record_second(cmd_second, slot_idx);
            self.device
                .end_command_buffer(cmd_second)
                .expect("vkEndCommandBuffer failed");
            let second_cmds = [cmd_second];
            let mut submit_second = vk::SubmitInfo::default().command_buffers(&second_cmds);
            if !second_waits.is_empty() {
                submit_second = submit_second
                    .wait_semaphores(second_waits)
                    .wait_dst_stage_mask(second_stages);
            }
            self.device
                .queue_submit(self.queue, &[submit_second], fence)
                .expect("vkQueueSubmit (second) failed");

            slot.state = CmdSlotState::InFlight;
            result
        }
    }

    /// Submits and waits synchronously on the fence (used for debug readbacks or teardown).
    pub fn record_submit_and_wait<R>(
        &mut self,
        f: impl FnOnce(vk::CommandBuffer, usize) -> R,
    ) -> R {
        let slot_idx = self.cursor;
        let result = self.record_and_submit(f);
        unsafe {
            self.device
                .wait_for_fences(&[self.slots[slot_idx].fence], true, u64::MAX)
                .expect("vkWaitForFences failed");
        }
        self.slots[slot_idx].state = CmdSlotState::Idle;
        result
    }

    pub fn wait_all(&mut self) {
        let active: Vec<vk::Fence> = self
            .slots
            .iter()
            .filter_map(|slot| (slot.state == CmdSlotState::InFlight).then_some(slot.fence))
            .collect();
        if !active.is_empty() {
            unsafe {
                let _ = self.device.wait_for_fences(&active, true, u64::MAX);
            }
            for slot in &mut self.slots {
                slot.state = CmdSlotState::Idle;
            }
        }
    }
}

impl Drop for CmdRing {
    fn drop(&mut self) {
        self.wait_all();
        unsafe {
            for slot in &self.slots {
                self.device.destroy_fence(slot.fence, None);
            }
            self.device.destroy_command_pool(self.pool, None);
        }
    }
}

/// Host-visible persistently mapped dynamic uniform buffer partitioned into `FRAME_RING` regions.
pub(crate) struct DynamicUboRing {
    device: ash::Device,
    pub buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u8,
    slot_size: u64,
    stride: u64,
    pub set_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    pub descriptor_set: vk::DescriptorSet,
    cursors: RefCell<[u64; FRAME_RING]>,
}

impl DynamicUboRing {
    pub fn new(core: &VulkanCore, max_draws_per_slot: u64, max_struct_bytes: u64) -> Self {
        let stride = core.align_ubo_offset(max_struct_bytes);
        let slot_size = stride * max_draws_per_slot;
        let total_size = slot_size * FRAME_RING as u64;

        unsafe {
            let buffer = core
                .device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(total_size)
                        .usage(vk::BufferUsageFlags::UNIFORM_BUFFER)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
                .expect("vkCreateBuffer (UBO ring) failed");
            let req = core.device.get_buffer_memory_requirements(buffer);
            let mem_type = core
                .find_memory_type(
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .expect("No HOST_VISIBLE|HOST_COHERENT memory type");
            let memory = core
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(mem_type),
                    None,
                )
                .expect("vkAllocateMemory (UBO ring) failed");
            core.device
                .bind_buffer_memory(buffer, memory, 0)
                .expect("vkBindBufferMemory failed");
            let mapped = core
                .device
                .map_memory(memory, 0, total_size, vk::MemoryMapFlags::empty())
                .expect("vkMapMemory failed") as *mut u8;

            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)];
            let set_layout = core
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .expect("vkCreateDescriptorSetLayout (UBO) failed");
            let pool_sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC,
                descriptor_count: 1,
            }];
            let desc_pool = core
                .device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(1)
                        .pool_sizes(&pool_sizes),
                    None,
                )
                .expect("vkCreateDescriptorPool (UBO) failed");
            let layouts = [set_layout];
            let descriptor_set = core
                .device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(&layouts),
                )
                .expect("vkAllocateDescriptorSets (UBO) failed")[0];

            let buf_info = [vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .offset(0)
                .range(stride)];
            let write = [vk::WriteDescriptorSet::default()
                .dst_set(descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .buffer_info(&buf_info)];
            core.device.update_descriptor_sets(&write, &[]);

            Self {
                device: core.device.clone(),
                buffer,
                memory,
                mapped,
                slot_size,
                stride,
                set_layout,
                desc_pool,
                descriptor_set,
                cursors: RefCell::new([0; FRAME_RING]),
            }
        }
    }

    pub fn reset_slot(&self, slot: usize) {
        self.cursors.borrow_mut()[slot] = 0;
    }

    /// Writes `value` into the next aligned slot for `frame_slot`, returning the dynamic offset.
    pub fn write<T: Copy>(&self, frame_slot: usize, value: &T) -> u32 {
        let size = mem::size_of::<T>() as u64;
        assert!(size <= self.stride, "UBO struct exceeds ring stride");
        let mut cursors = self.cursors.borrow_mut();
        let local_off = cursors[frame_slot];
        if local_off + self.stride > self.slot_size {
            // Wrap safely if a single submission exceeds expected draw count.
            cursors[frame_slot] = 0;
        }
        let local_off = cursors[frame_slot];
        cursors[frame_slot] = local_off + self.stride;
        let offset = frame_slot as u64 * self.slot_size + local_off;
        unsafe {
            let src = slice::from_raw_parts((value as *const T).cast::<u8>(), size as usize);
            std::ptr::copy_nonoverlapping(
                src.as_ptr(),
                self.mapped.add(offset as usize),
                src.len(),
            );
        }
        offset as u32
    }
}

impl Drop for DynamicUboRing {
    fn drop(&mut self) {
        unsafe {
            self.device.unmap_memory(self.memory);
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_buffer(self.buffer, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

pub(crate) fn create_shader_module(device: &ash::Device, spv_bytes: &[u8]) -> vk::ShaderModule {
    assert_eq!(
        spv_bytes.len() % 4,
        0,
        "SPIR-V byte length must be a multiple of 4"
    );
    let words: Vec<u32> = spv_bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_le_bytes(chunk.try_into().unwrap()))
        .collect();
    unsafe {
        device
            .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
            .expect("vkCreateShaderModule failed")
    }
}

pub(crate) fn main_entry_name() -> &'static CStr {
    c"main"
}

pub(crate) fn as_bytes<T: Copy>(value: &T) -> &[u8] {
    unsafe { slice::from_raw_parts((value as *const T).cast::<u8>(), mem::size_of::<T>()) }
}

pub(crate) fn create_image_2d(
    core: &VulkanCore,
    size: UVec2,
    format: vk::Format,
    mip_levels: u32,
    usage: vk::ImageUsageFlags,
) -> (vk::Image, vk::DeviceMemory) {
    unsafe {
        let image = core
            .device
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D {
                        width: size.x,
                        height: size.y,
                        depth: 1,
                    })
                    .mip_levels(mip_levels)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(usage)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )
            .expect("vkCreateImage failed");
        let req = core.device.get_image_memory_requirements(image);
        let mem_type = core
            .find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                core.find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
            .expect("No suitable memory type for image");
        let memory = core
            .device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_type),
                None,
            )
            .expect("vkAllocateMemory (image) failed");
        core.device
            .bind_image_memory(image, memory, 0)
            .expect("vkBindImageMemory failed");
        (image, memory)
    }
}

/// Allocates a tile-transient 2D image preferring `LAZILY_ALLOCATED` memory (0 DRAM bytes on
/// tile-based mobile GPUs like Adreno GMEM), falling back to `DEVICE_LOCAL` if unavailable.
pub(crate) fn create_transient_image_2d(
    core: &VulkanCore,
    size: UVec2,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
) -> (vk::Image, vk::DeviceMemory) {
    unsafe {
        let image = core
            .device
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D {
                        width: size.x,
                        height: size.y,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(usage | vk::ImageUsageFlags::TRANSIENT_ATTACHMENT)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )
            .expect("vkCreateImage (transient) failed");
        let req = core.device.get_image_memory_requirements(image);
        let mem_type = core
            .find_memory_type(
                req.memory_type_bits,
                vk::MemoryPropertyFlags::LAZILY_ALLOCATED,
            )
            .or_else(|| {
                core.find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            })
            .or_else(|| {
                core.find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
            .expect("No suitable memory type for transient image");
        let memory = core
            .device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_type),
                None,
            )
            .expect("vkAllocateMemory (transient image) failed");
        core.device
            .bind_image_memory(image, memory, 0)
            .expect("vkBindImageMemory (transient image) failed");
        (image, memory)
    }
}

/// Uploads tightly packed RGBA8 pixels into mip 0 of `image` via a short-lived staging buffer,
/// transitioning `UNDEFINED -> TRANSFER_DST_OPTIMAL -> SHADER_READ_ONLY_OPTIMAL`.
pub(crate) fn upload_rgba8_image_2d(
    core: &VulkanCore,
    cmd_ring: &mut CmdRing,
    image: vk::Image,
    size: UVec2,
    pixels: &[u8],
) {
    let byte_len = (size.x as u64) * (size.y as u64) * 4;
    debug_assert_eq!(pixels.len() as u64, byte_len);
    let device = &core.device;
    unsafe {
        let staging_buf = device
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(byte_len)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
            .expect("vkCreateBuffer (upload staging) failed");
        let req = device.get_buffer_memory_requirements(staging_buf);
        let mem_type = core
            .find_memory_type(
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .expect("No HOST_VISIBLE|HOST_COHERENT memory type for upload staging");
        let staging_mem = device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_type),
                None,
            )
            .expect("vkAllocateMemory (upload staging) failed");
        device
            .bind_buffer_memory(staging_buf, staging_mem, 0)
            .expect("vkBindBufferMemory (upload staging) failed");
        let ptr = device
            .map_memory(staging_mem, 0, byte_len, vk::MemoryMapFlags::empty())
            .expect("vkMapMemory (upload staging) failed") as *mut u8;
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), ptr, pixels.len());
        device.unmap_memory(staging_mem);

        cmd_ring.record_submit_and_wait(|cmd, _| {
            cmd_image_barrier(
                device,
                cmd,
                image,
                vk::ImageAspectFlags::COLOR,
                0,
                1,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
            );
            let region = vk::BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                image_extent: vk::Extent3D {
                    width: size.x,
                    height: size.y,
                    depth: 1,
                },
            };
            device.cmd_copy_buffer_to_image(
                cmd,
                staging_buf,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
            cmd_image_barrier(
                device,
                cmd,
                image,
                vk::ImageAspectFlags::COLOR,
                0,
                1,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            );
        });

        device.destroy_buffer(staging_buf, None);
        device.free_memory(staging_mem, None);
    }
}

pub(crate) fn create_linear_clamp_sampler(device: &ash::Device) -> vk::Sampler {
    unsafe {
        device
            .create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )
            .expect("vkCreateSampler failed")
    }
}

pub(crate) fn create_image_view_2d(
    device: &ash::Device,
    image: vk::Image,
    format: vk::Format,
    aspect: vk::ImageAspectFlags,
    base_mip: u32,
    mip_count: u32,
) -> vk::ImageView {
    unsafe {
        device
            .create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: aspect,
                        base_mip_level: base_mip,
                        level_count: mip_count,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )
            .expect("vkCreateImageView failed")
    }
}

/// Creates a `VkImageView` for a `VK_EXT_fragment_density_map` attachment with static
/// binning-time flags (`empty()`).
pub(crate) fn create_fdm_image_view_2d(core: &VulkanCore, image: vk::Image) -> vk::ImageView {
    unsafe {
        core.device
            .create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8G8_UNORM)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )
            .expect("vkCreateImageView (FDM) failed")
    }
}

/// App-owned `OPTIMAL` `R8G8_UNORM` `VK_EXT_fragment_density_map` image paired with a persistently
/// mapped `HOST_VISIBLE | HOST_COHERENT` staging buffer (`12.8 KB` at `80x80`).
/// Used on GPUs supporting `fragmentDensityMapNonSubsampledImages` to drive exact eye-tracked
/// hardware foveation directly in `FRAGMENT_DENSITY_MAP_OPTIMAL_EXT` layout on plain OpenXR
/// swapchains without runtime subsampling or `VK_QCOM_fragment_density_map_offset` driver bugs.
pub(crate) struct StagedOptimalFdmImage {
    pub image: vk::Image,
    pub image_memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub staging_buffer: vk::Buffer,
    pub staging_memory: vk::DeviceMemory,
    pub mapped: *mut u8,
    pub size: UVec2,
}

impl StagedOptimalFdmImage {
    pub fn new(core: &VulkanCore, size: UVec2) -> Self {
        let byte_len = (size.x as usize) * (size.y as usize) * 2;
        let (image, image_memory) = create_image_2d(
            core,
            size,
            vk::Format::R8G8_UNORM,
            1,
            vk::ImageUsageFlags::FRAGMENT_DENSITY_MAP_EXT | vk::ImageUsageFlags::TRANSFER_DST,
        );
        let view = create_fdm_image_view_2d(core, image);
        let (staging_buffer, staging_memory, mapped) = unsafe {
            let buffer = core
                .device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(byte_len as u64)
                        .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
                .expect("vkCreateBuffer (FDM staging) failed");
            let req = core.device.get_buffer_memory_requirements(buffer);
            let mem_type = core
                .find_memory_type(
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .expect("No HOST_VISIBLE|HOST_COHERENT memory type for FDM staging buffer");
            let memory = core
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(mem_type),
                    None,
                )
                .expect("vkAllocateMemory (FDM staging) failed");
            core.device
                .bind_buffer_memory(buffer, memory, 0)
                .expect("vkBindBufferMemory (FDM staging) failed");
            let ptr = core
                .device
                .map_memory(memory, 0, byte_len as u64, vk::MemoryMapFlags::empty())
                .expect("vkMapMemory (FDM staging) failed") as *mut u8;
            slice::from_raw_parts_mut(ptr, byte_len).fill(255);
            (buffer, memory, ptr)
        };
        Self {
            image,
            image_memory,
            view,
            staging_buffer,
            staging_memory,
            mapped,
            size,
        }
    }

    pub unsafe fn staging_slice_mut(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.mapped, (self.size.x * self.size.y * 2) as usize) }
    }

    pub unsafe fn destroy(&mut self, device: &ash::Device) {
        unsafe {
            device.unmap_memory(self.staging_memory);
            device.destroy_buffer(self.staging_buffer, None);
            device.free_memory(self.staging_memory, None);
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.image_memory, None);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn cmd_image_barrier(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    aspect: vk::ImageAspectFlags,
    base_mip: u32,
    mip_count: u32,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: aspect,
            base_mip_level: base_mip,
            level_count: mip_count,
            base_array_layer: 0,
            layer_count: 1,
        })
        .src_access_mask(src_access)
        .dst_access_mask(dst_access);
    unsafe {
        device.cmd_pipeline_barrier(
            cmd,
            src_stage,
            dst_stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        );
    }
}

/// Generates mip levels `1..mip_levels` from mip 0 (which must currently be in
/// `SHADER_READ_ONLY_OPTIMAL` or `COLOR_ATTACHMENT_OPTIMAL`, indicated by `mip0_layout`), and
/// leaves ALL mip levels `0..mip_levels` in `SHADER_READ_ONLY_OPTIMAL`.
pub(crate) unsafe fn cmd_generate_mipmaps(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    size: UVec2,
    mip_levels: u32,
    mip0_layout: vk::ImageLayout,
) {
    if mip_levels <= 1 {
        if mip0_layout != vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL {
            unsafe {
                cmd_image_barrier(
                    device,
                    cmd,
                    image,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    1,
                    mip0_layout,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                );
            }
        }
        return;
    }

    unsafe {
        // Initial batched barrier: mip 0 -> TRANSFER_SRC_OPTIMAL, mips 1..N -> TRANSFER_DST_OPTIMAL.
        let (src_access, src_stage) = if mip0_layout == vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL {
            (
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            )
        } else {
            (
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE | vk::AccessFlags::SHADER_READ,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                    | vk::PipelineStageFlags::FRAGMENT_SHADER,
            )
        };
        let init_barriers = [
            vk::ImageMemoryBarrier::default()
                .old_layout(mip0_layout)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(src_access)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ),
            vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 1,
                    level_count: mip_levels - 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE),
        ];
        device.cmd_pipeline_barrier(
            cmd,
            src_stage,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &init_barriers,
        );

        let mut mip_w = size.x as i32;
        let mut mip_h = size.y as i32;

        for level in 1..mip_levels {
            let next_w = (mip_w / 2).max(1);
            let next_h = (mip_h / 2).max(1);

            let blit = vk::ImageBlit {
                src_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: level - 1,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                src_offsets: [
                    vk::Offset3D { x: 0, y: 0, z: 0 },
                    vk::Offset3D {
                        x: mip_w,
                        y: mip_h,
                        z: 1,
                    },
                ],
                dst_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: level,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                dst_offsets: [
                    vk::Offset3D { x: 0, y: 0, z: 0 },
                    vk::Offset3D {
                        x: next_w,
                        y: next_h,
                        z: 1,
                    },
                ],
            };
            device.cmd_blit_image(
                cmd,
                image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[blit],
                vk::Filter::LINEAR,
            );

            if level + 1 < mip_levels {
                cmd_image_barrier(
                    device,
                    cmd,
                    image,
                    vk::ImageAspectFlags::COLOR,
                    level,
                    1,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::TRANSFER_READ,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::TRANSFER,
                );
            }

            mip_w = next_w;
            mip_h = next_h;
        }

        // Final batched barrier: mips 0..N-1 (TRANSFER_SRC) + mip N-1 (TRANSFER_DST) -> SHADER_READ_ONLY.
        let final_barriers = [
            vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: mip_levels - 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                .dst_access_mask(vk::AccessFlags::SHADER_READ),
            vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: mip_levels - 1,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ),
        ];
        device.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &final_barriers,
        );
    }
}

/// Imports an Android `SYNC_FD` (from `AImageReader_acquireNextImageAsync` or PyroWave) into a
/// temporary Vulkan binary semaphore (reusing one from `pool` when available) so the GPU waits on
/// decoder completion without blocking the CPU or churning `vkCreateSemaphore`/`vkDestroySemaphore`.
///
/// Ownership of `fd` is ALWAYS consumed: on success Vulkan takes ownership of the FD; on failure
/// (or when `VK_KHR_external_semaphore_fd` is unavailable) we fall back to a brief CPU `poll` and
/// close the FD.
#[cfg(unix)]
pub(crate) fn consume_sync_fd_into_semaphore(
    core: &VulkanCore,
    fd: i32,
    pool: &mut Vec<vk::Semaphore>,
) -> Option<vk::Semaphore> {
    if fd < 0 {
        return None;
    }
    if let Some(sem_fd_fn) = core.sem_fd_fn.as_ref() {
        let semaphore = pool.pop().or_else(|| {
            unsafe {
                core.device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }
            .ok()
        });
        if let Some(semaphore) = semaphore {
            let import_info = vk::ImportSemaphoreFdInfoKHR::default()
                .semaphore(semaphore)
                .flags(vk::SemaphoreImportFlags::TEMPORARY)
                .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
                .fd(fd);
            if unsafe { sem_fd_fn.import_semaphore_fd(&import_info) }.is_ok() {
                // Spec: successful SYNC_FD import transfers FD ownership to Vulkan.
                return Some(semaphore);
            }
            pool.push(semaphore);
        }
    }
    wait_and_close_sync_fd(fd);
    None
}

#[cfg(unix)]
pub(crate) fn wait_and_close_sync_fd(fd: i32) {
    if fd < 0 {
        return;
    }
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    const POLLIN: i16 = 0x0001;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
        fn close(fd: i32) -> i32;
    }
    let mut pfd = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    unsafe {
        // Cap fallback CPU wait at 100 ms so a stuck decoder fence can never hang the render thread.
        let _ = poll(&mut pfd, 1, 100);
        let _ = close(fd);
    }
}

#[cfg(not(unix))]
#[allow(dead_code)]
pub(crate) fn consume_sync_fd_into_semaphore(
    _core: &VulkanCore,
    _fd: i32,
    _pool: &mut Vec<vk::Semaphore>,
) -> Option<vk::Semaphore> {
    None
}
