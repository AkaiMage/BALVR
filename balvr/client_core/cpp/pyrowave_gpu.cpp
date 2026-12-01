// GPU PyroWave decode for standalone Android headsets.
//
// 4:4:4 fragment: the final inverse-wavelet pass writes RGBA into the
// AHardwareBuffer. That fused target rejects 4:2:0. 4:2:0 fragment writes a
// full-size Y plane and half-size Cb/Cr planes, then record_rgb expands them
// into the same buffer. The compute path's iDWT writes three R8 planes, then
// a compute conversion writes that buffer. When VK_KHR_external_semaphore_fd
// supports SYNC_FD export, each submit signals an exportable semaphore and
// hands the sync_file FD straight to the Vulkan stream renderer for GPU-side
// synchronization without blocking the decode thread. Otherwise it falls back
// to waiting on the submit fence before publishing. Nothing is read back to
// the CPU.
//
// Queue-family ownership stays with this device. A release to
// VK_QUEUE_FAMILY_IGNORED deadlocks the next acquire when a decoded frame is
// dropped or the headset leaves VR before GLES samples it: the GPU waits for a
// foreign release that never happens, and vkDeviceWaitIdle never returns.
// pyro_gpu_destroy leaks this device if the submit fence does not signal, so
// the client can keep compositing instead of blocking until the process is
// killed. The CPU fence is the handoff. The decoder does not recycle a buffer
// GLES may still be sampling.

#include <android/hardware_buffer.h>
#include <android/log.h>

#include <vulkan/vulkan.h>
#include <pyrowave/pyrowave.h>

#include <chrono>
#include <cstdio>
#include <cstdint>
#include <cstring>
#include <new>

#include "pyrowave_yuv_spv.h"

namespace {

// Must stay >= POOL in balvr/client_core/src/video_decoder/pyrowave.rs (currently 11).
constexpr int kMaxBuffers = 12;
constexpr uint64_t kTimeoutNs = 1000000000ull;

struct Plane {
    VkImage image = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkImageView view = VK_NULL_HANDLE;
};

enum class SlotLayout {
    Undefined,
    SampleReady,
};

enum class SemState {
    Unsignaled,
    Signaled,
};

enum class HandoffMode {
    StandaloneCpuFence,
    StandaloneSyncFd,
    SharedSemaphore,
};

struct PendingStats {
    double push_ms = 0;
    double record_ms = 0;
    double submit_ms = 0;
};

struct PendingSubmit {
    enum class Kind {
        Idle,
        YuvPrepare,
        FrameDecode,
    };

    Kind kind = Kind::Idle;
    int output_index = 0;
    bool cached_cmd = false;
    PendingStats stats = {};

    bool is_pending() const { return kind != Kind::Idle; }
    void clear() { *this = PendingSubmit{}; }
};

struct OutputTarget {
    AHardwareBuffer* buffer = nullptr;
    VkImage image = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkImageView view = VK_NULL_HANDLE;
    VkFramebuffer framebuffer = VK_NULL_HANDLE;
    VkSemaphore ready_sem = VK_NULL_HANDLE;
    VkCommandBuffer cached_cmd = VK_NULL_HANDLE;
    uint64_t cached_gen = 0;
    SemState sem_state = SemState::Unsignaled;
    SlotLayout layout = SlotLayout::Undefined;
};

struct PyroSharedVk {
    void* get_instance_proc_addr;
    uint64_t instance;
    uint64_t physical_device;
    uint64_t device;
    uint64_t queue;
    uint32_t queue_family;
    uint32_t _pad;
    const void* instance_create_info;
    const void* device_create_info;
    uint8_t* leaked_flag;
};

struct PyroGpu {
    pyrowave_device pyro = nullptr;
    pyrowave_decoder decoder = nullptr;
    VkInstance instance = VK_NULL_HANDLE;
    VkPhysicalDevice physical = VK_NULL_HANDLE;
    VkDevice device = VK_NULL_HANDLE;
    VkQueue queue = VK_NULL_HANDLE;
    uint32_t family = 0;
    HandoffMode handoff = HandoffMode::StandaloneCpuFence;
    uint8_t* leaked_flag = nullptr;
    bool fragment = false;
    int width = 0;
    int height = 0;
    int chroma = PYROWAVE_CHROMA_SUBSAMPLING_444;
    VkImageLayout decode_layout = VK_IMAGE_LAYOUT_UNDEFINED;
    // ATTACHMENT_OPTIMAL needs synchronization2. The Pico 4 (Vulkan 1.1, Android 10)
    // lacks it and takes COLOR_ATTACHMENT_OPTIMAL. Granite resolves its own layouts the same way.
    VkImageLayout attachment_layout = VK_IMAGE_LAYOUT_UNDEFINED;
    bool yuv_ready = false;

    VkCommandPool command_pool = VK_NULL_HANDLE;
    VkCommandBuffer command = VK_NULL_HANDLE;
    VkFence fence = VK_NULL_HANDLE;
    VkSemaphore export_semaphore = VK_NULL_HANDLE;
    // The command buffer is still queued while pending.is_pending(). Resetting it,
    // or waiting for the device to go idle, sticks the decode thread until the process is killed.
    PendingSubmit pending = {};
    uint32_t cached_valid_mask = 0;
    uint64_t active_cached_gen = 0;
    double acc_push_ms = 0;
    double acc_record_ms = 0;
    double acc_submit_ms = 0;
    double acc_wait_ms = 0;
    double last_submit_ms = 0;
    double last_wait_ms = 0;
    double acc_wavelet_ms = 0;
    double acc_color_ms = 0;
    int acc_frames = 0;
    int acc_cached_hits = 0;
    VkQueryPool timestamps = VK_NULL_HANDLE;
    float timestamp_period = 0;
    uint32_t timestamp_bits = 0;

    VkRenderPass render_pass = VK_NULL_HANDLE;
    VkPipeline pipeline = VK_NULL_HANDLE;
    VkPipelineLayout pipeline_layout = VK_NULL_HANDLE;
    VkDescriptorSetLayout set_layout = VK_NULL_HANDLE;
    VkDescriptorPool descriptor_pool = VK_NULL_HANDLE;
    VkDescriptorSet descriptor_set = VK_NULL_HANDLE;
    VkShaderModule vert_shader = VK_NULL_HANDLE;
    VkShaderModule shader = VK_NULL_HANDLE;

    Plane planes[3];
    pyrowave_image_view pyro_views[3] = {};
    OutputTarget outputs[kMaxBuffers];
    int output_count = 0;

    PFN_vkGetAndroidHardwareBufferPropertiesANDROID get_ahb_props = nullptr;
    PFN_vkGetSemaphoreFdKHR get_semaphore_fd = nullptr;
};

static_assert(kMaxBuffers <= 32, "cached_valid_mask requires kMaxBuffers <= 32");

inline bool is_slot_cached(const PyroGpu* gpu, int index) {
    return (gpu->cached_valid_mask & (uint32_t{1} << index)) != 0;
}

inline void set_slot_cached(PyroGpu* gpu, int index, bool valid) {
    const uint32_t bit = uint32_t{1} << index;
    if (valid) {
        gpu->cached_valid_mask |= bit;
    } else {
        gpu->cached_valid_mask &= ~bit;
    }
}

void log_queue_caps(VkPhysicalDevice physical, const VkQueueFamilyProperties* families, uint32_t family_count, uint32_t decode_family) {
    uint32_t extension_count = 0;
    vkEnumerateDeviceExtensionProperties(physical, nullptr, &extension_count, nullptr);
    bool khr_priority = false;
    bool ext_priority = false;
    if (extension_count > 0 && extension_count <= 1024) {
        auto* extensions = new (std::nothrow) VkExtensionProperties[extension_count];
        if (extensions &&
            vkEnumerateDeviceExtensionProperties(physical, nullptr, &extension_count, extensions) == VK_SUCCESS) {
            for (uint32_t index = 0; index < extension_count; ++index) {
                if (std::strcmp(extensions[index].extensionName, "VK_KHR_global_priority") == 0) {
                    khr_priority = true;
                } else if (std::strcmp(extensions[index].extensionName, "VK_EXT_global_priority") == 0) {
                    ext_priority = true;
                }
            }
        }
        delete[] extensions;
    }
    __android_log_print(
        ANDROID_LOG_INFO,
        "balvr",
        "PyroWave Vulkan priority extensions: KHR %d, EXT %d",
        khr_priority ? 1 : 0,
        ext_priority ? 1 : 0
    );
    for (uint32_t index = 0; index < family_count; ++index) {
        __android_log_print(
            ANDROID_LOG_INFO,
            "balvr",
            "PyroWave queue family %u flags 0x%x count %u timestamp bits %u%s",
            index,
            families[index].queueFlags,
            families[index].queueCount,
            families[index].timestampValidBits,
            index == decode_family ? " (decode)" : ""
        );
    }
}

void set_error(char* error, size_t error_len, const char* message) {
    if (error && error_len > 0) {
        std::snprintf(error, error_len, "%s", message);
    }
    __android_log_print(ANDROID_LOG_ERROR, "balvr", "PyroWave GPU: %s", message);
}

uint32_t memory_type(VkPhysicalDevice physical, uint32_t bits, VkMemoryPropertyFlags wanted) {
    VkPhysicalDeviceMemoryProperties props = {};
    vkGetPhysicalDeviceMemoryProperties(physical, &props);
    for (uint32_t index = 0; index < props.memoryTypeCount; ++index) {
        if ((bits & (1u << index)) && (props.memoryTypes[index].propertyFlags & wanted) == wanted) {
            return index;
        }
    }
    for (uint32_t index = 0; index < props.memoryTypeCount; ++index) {
        if (bits & (1u << index)) {
            return index;
        }
    }
    return UINT32_MAX;
}

void barrier(
    VkCommandBuffer command,
    VkImage image,
    VkImageLayout old_layout,
    VkImageLayout new_layout,
    VkAccessFlags src_access,
    VkAccessFlags dst_access,
    VkPipelineStageFlags src_stage,
    VkPipelineStageFlags dst_stage,
    uint32_t src_queue,
    uint32_t dst_queue
) {
    VkImageMemoryBarrier image_barrier = { VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER };
    image_barrier.srcAccessMask = src_access;
    image_barrier.dstAccessMask = dst_access;
    image_barrier.oldLayout = old_layout;
    image_barrier.newLayout = new_layout;
    image_barrier.srcQueueFamilyIndex = src_queue;
    image_barrier.dstQueueFamilyIndex = dst_queue;
    image_barrier.image = image;
    image_barrier.subresourceRange.aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
    image_barrier.subresourceRange.levelCount = 1;
    image_barrier.subresourceRange.layerCount = 1;
    vkCmdPipelineBarrier(
        command, src_stage, dst_stage, 0, 0, nullptr, 0, nullptr, 1, &image_barrier
    );
}

bool begin_command(PyroGpu* gpu, char* error, size_t error_len) {
    VkCommandBufferBeginInfo begin = { VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO };
    begin.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    VkResult result = vkBeginCommandBuffer(gpu->command, &begin);
    if (result != VK_SUCCESS) {
        set_error(error, error_len, "vkBeginCommandBuffer failed");
        return false;
    }
    return true;
}

bool is_fused_444(const PyroGpu* gpu) {
    return gpu->fragment && gpu->chroma == PYROWAVE_CHROMA_SUBSAMPLING_444;
}

VkImageLayout output_sample_layout(const PyroGpu* gpu) {
    return gpu->handoff == HandoffMode::SharedSemaphore
        ? VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL
        : VK_IMAGE_LAYOUT_GENERAL;
}

const char* handoff_mode_suffix(HandoffMode mode) {
    switch (mode) {
        case HandoffMode::SharedSemaphore:
            return " (shared VkDevice)";
        case HandoffMode::StandaloneSyncFd:
            return " (async SyncFD)";
        case HandoffMode::StandaloneCpuFence:
            return "";
    }
    return "";
}

void collect_completed_stats(PyroGpu* gpu, const PendingStats& stats, double wait_ms) {
    gpu->acc_push_ms += stats.push_ms;
    gpu->acc_record_ms += stats.record_ms;
    gpu->acc_submit_ms += stats.submit_ms;
    gpu->acc_wait_ms += wait_ms;
    if (gpu->timestamps) {
        const bool fused = is_fused_444(gpu);
        const uint32_t query_count = fused ? 2u : 3u;
        uint64_t samples[3] = {};
        VkResult stamped = vkGetQueryPoolResults(
            gpu->device,
            gpu->timestamps,
            0,
            query_count,
            query_count * sizeof(uint64_t),
            samples,
            sizeof(uint64_t),
            VK_QUERY_RESULT_64_BIT
        );
        uint64_t mask = gpu->timestamp_bits >= 64
            ? ~uint64_t{0}
            : (uint64_t{1} << gpu->timestamp_bits) - 1;
        if (stamped == VK_SUCCESS) {
            uint64_t start = samples[0] & mask;
            uint64_t wavelet_end = samples[1] & mask;
            double wavelet_ms = double((wavelet_end - start) & mask) * double(gpu->timestamp_period) / 1.0e6;
            double color_ms = 0.0;
            if (!fused) {
                uint64_t color_end = samples[2] & mask;
                color_ms = double((color_end - wavelet_end) & mask) * double(gpu->timestamp_period) / 1.0e6;
            }
            if (wavelet_ms >= 0.0 && wavelet_ms < 100.0 && color_ms >= 0.0 && color_ms < 100.0) {
                gpu->acc_wavelet_ms += wavelet_ms;
                gpu->acc_color_ms += color_ms;
            }
        }
    }
    gpu->acc_frames += 1;
    if (gpu->acc_frames >= 120) {
        double frames = gpu->acc_frames;
        __android_log_print(
            ANDROID_LOG_INFO,
            "balvr",
            "PyroWave decode split: push %.2f ms, record %.2f ms, submit %.2f ms, fence %.2f ms, wavelet %.2f ms, color %.2f ms, cached %d/%d%s",
            gpu->acc_push_ms / frames,
            gpu->acc_record_ms / frames,
            gpu->acc_submit_ms / frames,
            gpu->acc_wait_ms / frames,
            gpu->acc_wavelet_ms / frames,
            gpu->acc_color_ms / frames,
            gpu->acc_cached_hits,
            gpu->acc_frames,
            handoff_mode_suffix(gpu->handoff)
        );
        gpu->acc_push_ms = 0;
        gpu->acc_record_ms = 0;
        gpu->acc_submit_ms = 0;
        gpu->acc_wait_ms = 0;
        gpu->acc_wavelet_ms = 0;
        gpu->acc_color_ms = 0;
        gpu->acc_frames = 0;
        gpu->acc_cached_hits = 0;
    }
}

void complete_pending_submit(PyroGpu* gpu, double wait_ms) {
    const PendingSubmit done = gpu->pending;
    gpu->pending.clear();
    switch (done.kind) {
        case PendingSubmit::Kind::Idle:
            break;
        case PendingSubmit::Kind::YuvPrepare:
            vkResetCommandBuffer(gpu->command, 0);
            gpu->yuv_ready = true;
            break;
        case PendingSubmit::Kind::FrameDecode:
            collect_completed_stats(gpu, done.stats, wait_ms);
            if (!done.cached_cmd) {
                vkResetCommandBuffer(gpu->command, 0);
            }
            gpu->outputs[done.output_index].layout = SlotLayout::SampleReady;
            break;
    }
}

// Reclaims the single command buffer from a previous submit. In async SyncFD
// mode the previous decode normally finished several milliseconds ago, so the
// wait returns immediately and harvests its GPU timestamps.
bool reclaim_command(PyroGpu* gpu, char* error, size_t error_len) {
    if (!gpu->pending.is_pending()) {
        return true;
    }
    auto wait_started = std::chrono::steady_clock::now();
    const bool async_handoff = gpu->handoff != HandoffMode::StandaloneCpuFence;
    uint64_t timeout = async_handoff ? kTimeoutNs : 0;
    VkResult result = vkWaitForFences(gpu->device, 1, &gpu->fence, VK_TRUE, timeout);
    double wait_ms = std::chrono::duration<double, std::milli>(
        std::chrono::steady_clock::now() - wait_started
    ).count();
    if (result == VK_TIMEOUT) {
        set_error(
            error,
            error_len,
            async_handoff ? "decode timed out" : "decode is still running"
        );
        return false;
    }
    if (result != VK_SUCCESS) {
        set_error(error, error_len, "vkWaitForFences failed");
        return false;
    }
    complete_pending_submit(gpu, wait_ms);
    return true;
}

bool submit_and_wait(PyroGpu* gpu, PendingSubmit pending, char* error, size_t error_len) {
    VkResult result = vkEndCommandBuffer(gpu->command);
    if (result != VK_SUCCESS) {
        vkResetCommandBuffer(gpu->command, 0);
        set_error(error, error_len, "vkEndCommandBuffer failed");
        return false;
    }
    vkResetFences(gpu->device, 1, &gpu->fence);
    VkSubmitInfo submit = { VK_STRUCTURE_TYPE_SUBMIT_INFO };
    submit.commandBufferCount = 1;
    submit.pCommandBuffers = &gpu->command;
    auto submit_started = std::chrono::steady_clock::now();
    result = vkQueueSubmit(gpu->queue, 1, &submit, gpu->fence);
    gpu->last_submit_ms = std::chrono::duration<double, std::milli>(
        std::chrono::steady_clock::now() - submit_started
    ).count();
    if (result != VK_SUCCESS) {
        vkResetCommandBuffer(gpu->command, 0);
        set_error(error, error_len, "vkQueueSubmit failed");
        return false;
    }
    pending.stats.submit_ms = gpu->last_submit_ms;
    gpu->pending = pending;
    auto wait_started = std::chrono::steady_clock::now();
    result = vkWaitForFences(gpu->device, 1, &gpu->fence, VK_TRUE, kTimeoutNs);
    gpu->last_wait_ms = std::chrono::duration<double, std::milli>(
        std::chrono::steady_clock::now() - wait_started
    ).count();
    if (result != VK_SUCCESS) {
        // Leave the command buffer queued. vkDeviceWaitIdle never returns when
        // the queue is blocked, which is the black screen that lasts until the
        // app process is restarted.
        set_error(error, error_len, "decode timed out");
        return false;
    }
    complete_pending_submit(gpu, gpu->last_wait_ms);
    return true;
}

bool submit_async_sync_fd(
    PyroGpu* gpu,
    PendingSubmit pending,
    int* out_sync_fd,
    char* error,
    size_t error_len
) {
    VkResult result = vkEndCommandBuffer(gpu->command);
    if (result != VK_SUCCESS) {
        vkResetCommandBuffer(gpu->command, 0);
        set_error(error, error_len, "vkEndCommandBuffer failed");
        return false;
    }
    vkResetFences(gpu->device, 1, &gpu->fence);
    VkSubmitInfo submit = { VK_STRUCTURE_TYPE_SUBMIT_INFO };
    submit.commandBufferCount = 1;
    submit.pCommandBuffers = &gpu->command;
    submit.signalSemaphoreCount = 1;
    submit.pSignalSemaphores = &gpu->export_semaphore;

    auto submit_started = std::chrono::steady_clock::now();
    result = vkQueueSubmit(gpu->queue, 1, &submit, gpu->fence);
    if (result != VK_SUCCESS) {
        vkResetCommandBuffer(gpu->command, 0);
        set_error(error, error_len, "vkQueueSubmit failed");
        return false;
    }

    VkSemaphoreGetFdInfoKHR get_fd = { VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR };
    get_fd.semaphore = gpu->export_semaphore;
    get_fd.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
    int fd = -1;
    VkResult fd_res = gpu->get_semaphore_fd(gpu->device, &get_fd, &fd);
    gpu->last_submit_ms = std::chrono::duration<double, std::milli>(
        std::chrono::steady_clock::now() - submit_started
    ).count();
    pending.stats.submit_ms = gpu->last_submit_ms;
    gpu->pending = pending;

    if (fd_res == VK_SUCCESS) {
        if (out_sync_fd) {
            *out_sync_fd = fd;
        }
        return true;
    }

    // Export failed at runtime; fall back to synchronous fence wait and disable async export.
    __android_log_print(
        ANDROID_LOG_WARN,
        "balvr",
        "PyroWave vkGetSemaphoreFdKHR(SYNC_FD) failed (%d); falling back to CPU fence wait",
        (int)fd_res
    );
    gpu->handoff = HandoffMode::StandaloneCpuFence;
    auto wait_started = std::chrono::steady_clock::now();
    result = vkWaitForFences(gpu->device, 1, &gpu->fence, VK_TRUE, kTimeoutNs);
    gpu->last_wait_ms = std::chrono::duration<double, std::milli>(
        std::chrono::steady_clock::now() - wait_started
    ).count();
    if (result != VK_SUCCESS) {
        set_error(error, error_len, "decode timed out");
        return false;
    }
    complete_pending_submit(gpu, gpu->last_wait_ms);
    if (out_sync_fd) {
        *out_sync_fd = -1;
    }
    return true;
}

bool submit_shared_semaphore(
    PyroGpu* gpu,
    PendingSubmit pending,
    int prev_sem_consumed,
    VkCommandBuffer cmd,
    bool already_ended,
    uint64_t* out_semaphore,
    char* error,
    size_t error_len
) {
    VkResult result = VK_SUCCESS;
    if (!already_ended) {
        result = vkEndCommandBuffer(cmd);
        if (result != VK_SUCCESS) {
            vkResetCommandBuffer(cmd, 0);
            set_error(error, error_len, "vkEndCommandBuffer failed");
            return false;
        }
    }

    OutputTarget* out = &gpu->outputs[pending.output_index];
    if (out->sem_state == SemState::Signaled && !prev_sem_consumed) {
        // The previous decoded frame in this slot was evicted/dropped before queue 0 waited on
        // its binary semaphore, so recreate the semaphore cleanly before signaling it again.
        if (out->ready_sem != VK_NULL_HANDLE) {
            vkDestroySemaphore(gpu->device, out->ready_sem, nullptr);
            out->ready_sem = VK_NULL_HANDLE;
        }
        VkSemaphoreCreateInfo sem_info = { VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO };
        if (vkCreateSemaphore(gpu->device, &sem_info, nullptr, &out->ready_sem) != VK_SUCCESS) {
            if (!already_ended) {
                vkResetCommandBuffer(cmd, 0);
            }
            set_error(error, error_len, "vkCreateSemaphore (slot reset) failed");
            return false;
        }
        out->sem_state = SemState::Unsignaled;
    }

    vkResetFences(gpu->device, 1, &gpu->fence);
    VkSubmitInfo submit = { VK_STRUCTURE_TYPE_SUBMIT_INFO };
    submit.commandBufferCount = 1;
    submit.pCommandBuffers = &cmd;
    submit.signalSemaphoreCount = 1;
    submit.pSignalSemaphores = &out->ready_sem;

    auto submit_started = std::chrono::steady_clock::now();
    result = vkQueueSubmit(gpu->queue, 1, &submit, gpu->fence);
    gpu->last_submit_ms = std::chrono::duration<double, std::milli>(
        std::chrono::steady_clock::now() - submit_started
    ).count();
    if (result != VK_SUCCESS) {
        if (!already_ended) {
            vkResetCommandBuffer(cmd, 0);
        }
        set_error(error, error_len, "vkQueueSubmit (shared) failed");
        return false;
    }
    pending.stats.submit_ms = gpu->last_submit_ms;
    gpu->pending = pending;
    out->sem_state = SemState::Signaled;
    if (out_semaphore) {
        *out_semaphore = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(out->ready_sem));
    }
    return true;
}

bool prepare_yuv(PyroGpu* gpu, char* error, size_t error_len) {
    if (!reclaim_command(gpu, error, error_len)) {
        return false;
    }
    if (gpu->yuv_ready) {
        return true;
    }
    if (!begin_command(gpu, error, error_len)) {
        return false;
    }
    VkPipelineStageFlags dst_stage = gpu->fragment
        ? VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT
        : VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
    VkAccessFlags dst_access = gpu->fragment
        ? VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT
        : VK_ACCESS_SHADER_WRITE_BIT;
    for (Plane& plane : gpu->planes) {
        barrier(
            gpu->command,
            plane.image,
            VK_IMAGE_LAYOUT_UNDEFINED,
            gpu->decode_layout,
            0,
            dst_access,
            VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
            dst_stage,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    }
    PendingSubmit pending = {};
    pending.kind = PendingSubmit::Kind::YuvPrepare;
    return submit_and_wait(gpu, pending, error, error_len);
}

bool create_plane(
    PyroGpu* gpu,
    Plane* plane,
    pyrowave_image_view* pyro_view,
    int plane_width,
    int plane_height,
    char* error,
    size_t error_len
) {
    VkImageCreateInfo image_info = { VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO };
    image_info.imageType = VK_IMAGE_TYPE_2D;
    image_info.format = VK_FORMAT_R8_UNORM;
    image_info.extent = { (uint32_t)plane_width, (uint32_t)plane_height, 1 };
    image_info.mipLevels = 1;
    image_info.arrayLayers = 1;
    image_info.samples = VK_SAMPLE_COUNT_1_BIT;
    image_info.tiling = VK_IMAGE_TILING_OPTIMAL;
    image_info.usage = VK_IMAGE_USAGE_SAMPLED_BIT;
    image_info.usage |= gpu->fragment
        ? VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT
        : VK_IMAGE_USAGE_STORAGE_BIT;
    image_info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    image_info.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    if (vkCreateImage(gpu->device, &image_info, nullptr, &plane->image) != VK_SUCCESS) {
        set_error(error, error_len, "YUV image creation failed");
        return false;
    }

    VkMemoryRequirements requirements = {};
    vkGetImageMemoryRequirements(gpu->device, plane->image, &requirements);
    uint32_t type = memory_type(gpu->physical, requirements.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (type == UINT32_MAX) {
        set_error(error, error_len, "YUV image has no memory type");
        return false;
    }
    VkMemoryAllocateInfo allocate = { VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO };
    allocate.allocationSize = requirements.size;
    allocate.memoryTypeIndex = type;
    if (vkAllocateMemory(gpu->device, &allocate, nullptr, &plane->memory) != VK_SUCCESS) {
        set_error(error, error_len, "YUV image memory allocation failed");
        return false;
    }
    if (vkBindImageMemory(gpu->device, plane->image, plane->memory, 0) != VK_SUCCESS) {
        set_error(error, error_len, "YUV image memory bind failed");
        return false;
    }

    VkImageViewCreateInfo view_info = { VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO };
    view_info.image = plane->image;
    view_info.viewType = VK_IMAGE_VIEW_TYPE_2D;
    view_info.format = VK_FORMAT_R8_UNORM;
    view_info.subresourceRange.aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
    view_info.subresourceRange.levelCount = 1;
    view_info.subresourceRange.layerCount = 1;
    if (vkCreateImageView(gpu->device, &view_info, nullptr, &plane->view) != VK_SUCCESS) {
        set_error(error, error_len, "YUV image view creation failed");
        return false;
    }

    *pyro_view = {};
    pyro_view->image = plane->image;
    pyro_view->width = (uint32_t)plane_width;
    pyro_view->height = (uint32_t)plane_height;
    pyro_view->image_format = VK_FORMAT_R8_UNORM;
    pyro_view->view_format = VK_FORMAT_R8_UNORM;
    pyro_view->aspect = VK_IMAGE_ASPECT_COLOR_BIT;
    pyro_view->swizzle = VK_COMPONENT_SWIZZLE_IDENTITY;
    pyro_view->layout = gpu->decode_layout;
    return true;
}

bool import_buffer(PyroGpu* gpu, OutputTarget* output, VkFormat* format, char* error, size_t error_len) {
    VkAndroidHardwareBufferFormatPropertiesANDROID format_props = {
        VK_STRUCTURE_TYPE_ANDROID_HARDWARE_BUFFER_FORMAT_PROPERTIES_ANDROID
    };
    VkAndroidHardwareBufferPropertiesANDROID properties = {
        VK_STRUCTURE_TYPE_ANDROID_HARDWARE_BUFFER_PROPERTIES_ANDROID
    };
    properties.pNext = &format_props;
    if (gpu->get_ahb_props(gpu->device, output->buffer, &properties) != VK_SUCCESS) {
        set_error(error, error_len, "AHardwareBuffer properties query failed");
        return false;
    }
    if (format_props.format != VK_FORMAT_R8G8B8A8_UNORM) {
        set_error(error, error_len, "AHardwareBuffer is not RGBA8");
        return false;
    }
    const bool storage = !gpu->fragment;
    const VkFormatFeatureFlags needed = storage
        ? VK_FORMAT_FEATURE_STORAGE_IMAGE_BIT
        : VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT;
    if ((format_props.formatFeatures & needed) == 0) {
        set_error(
            error,
            error_len,
            storage ? "AHardwareBuffer cannot be a storage image" : "AHardwareBuffer cannot be a color attachment"
        );
        return false;
    }
    *format = format_props.format;

    VkExternalMemoryImageCreateInfo external = { VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO };
    external.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_ANDROID_HARDWARE_BUFFER_BIT_ANDROID;
    VkImageCreateInfo image_info = { VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO };
    image_info.pNext = &external;
    image_info.imageType = VK_IMAGE_TYPE_2D;
    image_info.format = format_props.format;
    image_info.extent = { (uint32_t)gpu->width, (uint32_t)gpu->height, 1 };
    image_info.mipLevels = 1;
    image_info.arrayLayers = 1;
    image_info.samples = VK_SAMPLE_COUNT_1_BIT;
    image_info.tiling = VK_IMAGE_TILING_OPTIMAL;
    image_info.usage = VK_IMAGE_USAGE_SAMPLED_BIT;
    image_info.usage |= storage
        ? VK_IMAGE_USAGE_STORAGE_BIT
        : VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    image_info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    image_info.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    if (vkCreateImage(gpu->device, &image_info, nullptr, &output->image) != VK_SUCCESS) {
        set_error(
            error,
            error_len,
            storage ? "AHardwareBuffer cannot be a storage image" : "AHardwareBuffer image import failed"
        );
        return false;
    }

    VkImportAndroidHardwareBufferInfoANDROID import = {
        VK_STRUCTURE_TYPE_IMPORT_ANDROID_HARDWARE_BUFFER_INFO_ANDROID
    };
    import.buffer = output->buffer;
    VkMemoryDedicatedAllocateInfo dedicated = { VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO };
    dedicated.pNext = &import;
    dedicated.image = output->image;
    uint32_t type = memory_type(gpu->physical, properties.memoryTypeBits, 0);
    if (type == UINT32_MAX) {
        set_error(error, error_len, "AHardwareBuffer has no memory type");
        return false;
    }
    VkMemoryAllocateInfo allocate = { VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO };
    allocate.pNext = &dedicated;
    allocate.allocationSize = properties.allocationSize;
    allocate.memoryTypeIndex = type;
    if (vkAllocateMemory(gpu->device, &allocate, nullptr, &output->memory) != VK_SUCCESS) {
        set_error(error, error_len, "AHardwareBuffer memory import failed");
        return false;
    }
    if (vkBindImageMemory(gpu->device, output->image, output->memory, 0) != VK_SUCCESS) {
        set_error(error, error_len, "AHardwareBuffer memory bind failed");
        return false;
    }

    VkImageViewCreateInfo view_info = { VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO };
    view_info.image = output->image;
    view_info.viewType = VK_IMAGE_VIEW_TYPE_2D;
    view_info.format = format_props.format;
    view_info.subresourceRange.aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
    view_info.subresourceRange.levelCount = 1;
    view_info.subresourceRange.layerCount = 1;
    if (vkCreateImageView(gpu->device, &view_info, nullptr, &output->view) != VK_SUCCESS) {
        set_error(error, error_len, "AHardwareBuffer image view failed");
        return false;
    }
    return true;
}

bool create_native_output(PyroGpu* gpu, OutputTarget* output, VkFormat* format, char* error, size_t error_len) {
    *format = VK_FORMAT_R8G8B8A8_UNORM;
    const bool storage = !gpu->fragment;
    VkImageCreateInfo image_info = { VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO };
    image_info.imageType = VK_IMAGE_TYPE_2D;
    image_info.format = VK_FORMAT_R8G8B8A8_UNORM;
    image_info.extent = { (uint32_t)gpu->width, (uint32_t)gpu->height, 1 };
    image_info.mipLevels = 1;
    image_info.arrayLayers = 1;
    image_info.samples = VK_SAMPLE_COUNT_1_BIT;
    image_info.tiling = VK_IMAGE_TILING_OPTIMAL;
    image_info.usage = VK_IMAGE_USAGE_SAMPLED_BIT;
    image_info.usage |= storage
        ? VK_IMAGE_USAGE_STORAGE_BIT
        : VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    image_info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    image_info.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    if (vkCreateImage(gpu->device, &image_info, nullptr, &output->image) != VK_SUCCESS) {
        set_error(error, error_len, "native output VkImage creation failed");
        return false;
    }

    VkMemoryRequirements requirements = {};
    vkGetImageMemoryRequirements(gpu->device, output->image, &requirements);
    uint32_t type = memory_type(gpu->physical, requirements.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (type == UINT32_MAX) {
        set_error(error, error_len, "native output image has no memory type");
        return false;
    }
    VkMemoryAllocateInfo allocate = { VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO };
    allocate.allocationSize = requirements.size;
    allocate.memoryTypeIndex = type;
    if (vkAllocateMemory(gpu->device, &allocate, nullptr, &output->memory) != VK_SUCCESS) {
        set_error(error, error_len, "native output image memory allocation failed");
        return false;
    }
    if (vkBindImageMemory(gpu->device, output->image, output->memory, 0) != VK_SUCCESS) {
        set_error(error, error_len, "native output image memory bind failed");
        return false;
    }

    VkImageViewCreateInfo view_info = { VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO };
    view_info.image = output->image;
    view_info.viewType = VK_IMAGE_VIEW_TYPE_2D;
    view_info.format = VK_FORMAT_R8G8B8A8_UNORM;
    view_info.subresourceRange.aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
    view_info.subresourceRange.levelCount = 1;
    view_info.subresourceRange.layerCount = 1;
    if (vkCreateImageView(gpu->device, &view_info, nullptr, &output->view) != VK_SUCCESS) {
        set_error(error, error_len, "native output image view creation failed");
        return false;
    }

    VkSemaphoreCreateInfo sem_info = { VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO };
    if (vkCreateSemaphore(gpu->device, &sem_info, nullptr, &output->ready_sem) != VK_SUCCESS) {
        set_error(error, error_len, "native output semaphore creation failed");
        return false;
    }
    output->sem_state = SemState::Unsignaled;
    return true;
}

bool create_pipeline(PyroGpu* gpu, VkFormat format, char* error, size_t error_len) {
    VkAttachmentDescription attachment = {};
    attachment.format = format;
    attachment.samples = VK_SAMPLE_COUNT_1_BIT;
    attachment.loadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
    attachment.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
    attachment.initialLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
    attachment.finalLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
    VkAttachmentReference reference = { 0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL };
    VkSubpassDescription subpass = {};
    subpass.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS;
    subpass.colorAttachmentCount = 1;
    subpass.pColorAttachments = &reference;
    VkSubpassDependency dependency = {};
    dependency.srcSubpass = VK_SUBPASS_EXTERNAL;
    dependency.dstSubpass = 0;
    dependency.srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
    dependency.dstStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
    dependency.dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
    VkRenderPassCreateInfo render_pass_info = { VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO };
    render_pass_info.attachmentCount = 1;
    render_pass_info.pAttachments = &attachment;
    render_pass_info.subpassCount = 1;
    render_pass_info.pSubpasses = &subpass;
    render_pass_info.dependencyCount = 1;
    render_pass_info.pDependencies = &dependency;
    if (vkCreateRenderPass(gpu->device, &render_pass_info, nullptr, &gpu->render_pass) != VK_SUCCESS) {
        set_error(error, error_len, "render pass creation failed");
        return false;
    }

    for (int index = 0; index < gpu->output_count; ++index) {
        VkFramebufferCreateInfo framebuffer_info = { VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO };
        framebuffer_info.renderPass = gpu->render_pass;
        framebuffer_info.attachmentCount = 1;
        framebuffer_info.pAttachments = &gpu->outputs[index].view;
        framebuffer_info.width = (uint32_t)gpu->width;
        framebuffer_info.height = (uint32_t)gpu->height;
        framebuffer_info.layers = 1;
        if (vkCreateFramebuffer(gpu->device, &framebuffer_info, nullptr, &gpu->outputs[index].framebuffer) != VK_SUCCESS) {
            set_error(error, error_len, "framebuffer creation failed");
            return false;
        }
    }

    VkDescriptorSetLayoutBinding bindings[3] = {};
    for (int index = 0; index < 3; ++index) {
        bindings[index].binding = (uint32_t)index;
        bindings[index].descriptorType = VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE;
        bindings[index].descriptorCount = 1;
        bindings[index].stageFlags = VK_SHADER_STAGE_FRAGMENT_BIT;
    }
    VkDescriptorSetLayoutCreateInfo set_info = { VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO };
    set_info.bindingCount = 3;
    set_info.pBindings = bindings;
    if (vkCreateDescriptorSetLayout(gpu->device, &set_info, nullptr, &gpu->set_layout) != VK_SUCCESS) {
        set_error(error, error_len, "descriptor set layout failed");
        return false;
    }

    VkShaderModuleCreateInfo vert_info = { VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO };
    vert_info.codeSize = yuv_vert_spv_words * sizeof(uint32_t);
    vert_info.pCode = yuv_vert_spv;
    if (vkCreateShaderModule(gpu->device, &vert_info, nullptr, &gpu->vert_shader) != VK_SUCCESS) {
        set_error(error, error_len, "YUV vertex shader module failed");
        return false;
    }

    VkShaderModuleCreateInfo shader_info = { VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO };
    shader_info.codeSize = yuv_frag_spv_words * sizeof(uint32_t);
    shader_info.pCode = yuv_frag_spv;
    if (vkCreateShaderModule(gpu->device, &shader_info, nullptr, &gpu->shader) != VK_SUCCESS) {
        set_error(error, error_len, "YUV fragment shader module failed");
        return false;
    }

    VkPipelineLayoutCreateInfo layout_info = { VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO };
    layout_info.setLayoutCount = 1;
    layout_info.pSetLayouts = &gpu->set_layout;
    if (vkCreatePipelineLayout(gpu->device, &layout_info, nullptr, &gpu->pipeline_layout) != VK_SUCCESS) {
        set_error(error, error_len, "pipeline layout failed");
        return false;
    }

    VkPipelineShaderStageCreateInfo stages[2] = {};
    stages[0].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    stages[0].stage = VK_SHADER_STAGE_VERTEX_BIT;
    stages[0].module = gpu->vert_shader;
    stages[0].pName = "main";
    stages[1].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    stages[1].stage = VK_SHADER_STAGE_FRAGMENT_BIT;
    stages[1].module = gpu->shader;
    stages[1].pName = "main";

    VkPipelineVertexInputStateCreateInfo vertex = { VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO };
    VkPipelineInputAssemblyStateCreateInfo assembly = { VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO };
    assembly.topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST;
    VkViewport viewport = { 0, 0, (float)gpu->width, (float)gpu->height, 0, 1 };
    VkRect2D scissor = { { 0, 0 }, { (uint32_t)gpu->width, (uint32_t)gpu->height } };
    VkPipelineViewportStateCreateInfo viewport_state = { VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO };
    viewport_state.viewportCount = 1;
    viewport_state.pViewports = &viewport;
    viewport_state.scissorCount = 1;
    viewport_state.pScissors = &scissor;
    VkPipelineRasterizationStateCreateInfo raster = { VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO };
    raster.polygonMode = VK_POLYGON_MODE_FILL;
    raster.cullMode = VK_CULL_MODE_NONE;
    raster.frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE;
    raster.lineWidth = 1;
    VkPipelineMultisampleStateCreateInfo multisample = { VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO };
    multisample.rasterizationSamples = VK_SAMPLE_COUNT_1_BIT;
    VkPipelineColorBlendAttachmentState blend_attachment = {};
    blend_attachment.colorWriteMask = VK_COLOR_COMPONENT_R_BIT | VK_COLOR_COMPONENT_G_BIT
        | VK_COLOR_COMPONENT_B_BIT | VK_COLOR_COMPONENT_A_BIT;
    VkPipelineColorBlendStateCreateInfo blend = { VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO };
    blend.attachmentCount = 1;
    blend.pAttachments = &blend_attachment;
    VkGraphicsPipelineCreateInfo pipeline_info = { VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO };
    pipeline_info.stageCount = 2;
    pipeline_info.pStages = stages;
    pipeline_info.pVertexInputState = &vertex;
    pipeline_info.pInputAssemblyState = &assembly;
    pipeline_info.pViewportState = &viewport_state;
    pipeline_info.pRasterizationState = &raster;
    pipeline_info.pMultisampleState = &multisample;
    pipeline_info.pColorBlendState = &blend;
    pipeline_info.layout = gpu->pipeline_layout;
    pipeline_info.renderPass = gpu->render_pass;
    if (vkCreateGraphicsPipelines(gpu->device, VK_NULL_HANDLE, 1, &pipeline_info, nullptr, &gpu->pipeline) != VK_SUCCESS) {
        set_error(error, error_len, "YUV pipeline creation failed");
        return false;
    }

    VkDescriptorPoolSize pool_size = { VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE, 3 };
    VkDescriptorPoolCreateInfo pool_info = { VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO };
    pool_info.maxSets = 1;
    pool_info.poolSizeCount = 1;
    pool_info.pPoolSizes = &pool_size;
    if (vkCreateDescriptorPool(gpu->device, &pool_info, nullptr, &gpu->descriptor_pool) != VK_SUCCESS) {
        set_error(error, error_len, "descriptor pool creation failed");
        return false;
    }
    VkDescriptorSetAllocateInfo allocate = { VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO };
    allocate.descriptorPool = gpu->descriptor_pool;
    allocate.descriptorSetCount = 1;
    allocate.pSetLayouts = &gpu->set_layout;
    if (vkAllocateDescriptorSets(gpu->device, &allocate, &gpu->descriptor_set) != VK_SUCCESS) {
        set_error(error, error_len, "descriptor set allocation failed");
        return false;
    }

    VkDescriptorImageInfo images[3] = {};
    VkWriteDescriptorSet writes[3] = {};
    for (int index = 0; index < 3; ++index) {
        images[index].imageView = gpu->planes[index].view;
        images[index].imageLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        writes[index].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
        writes[index].dstSet = gpu->descriptor_set;
        writes[index].dstBinding = (uint32_t)index;
        writes[index].descriptorCount = 1;
        writes[index].descriptorType = VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE;
        writes[index].pImageInfo = &images[index];
    }
    vkUpdateDescriptorSets(gpu->device, 3, writes, 0, nullptr);
    return true;
}

// The hardware buffer stays in this queue family. A foreign release deadlocks
// if GLES never samples. Fragment writes need the attachment layout. The compute
// conversion writes the same buffer as a storage image in GENERAL.
void barrier_output_for_wavelet(PyroGpu* gpu, VkCommandBuffer cmd, int buffer_index) {
    OutputTarget* output = &gpu->outputs[buffer_index];
    const bool fresh = output->layout == SlotLayout::Undefined;
    const VkImageLayout sample_layout = output_sample_layout(gpu);
    if (gpu->fragment) {
        barrier(
            cmd,
            output->image,
            fresh ? VK_IMAGE_LAYOUT_UNDEFINED : sample_layout,
            gpu->attachment_layout,
            0,
            VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            fresh ? VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT : VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    } else {
        barrier(
            cmd,
            output->image,
            fresh ? VK_IMAGE_LAYOUT_UNDEFINED : sample_layout,
            VK_IMAGE_LAYOUT_GENERAL,
            0,
            VK_ACCESS_SHADER_WRITE_BIT,
            fresh ? VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT : VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    }
}

void barrier_output_for_sample(PyroGpu* gpu, VkCommandBuffer cmd, int buffer_index) {
    const VkImageLayout sample_layout = output_sample_layout(gpu);
    if (gpu->fragment) {
        barrier(
            cmd,
            gpu->outputs[buffer_index].image,
            gpu->attachment_layout,
            sample_layout,
            VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            0,
            VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    } else {
        barrier(
            cmd,
            gpu->outputs[buffer_index].image,
            VK_IMAGE_LAYOUT_GENERAL,
            sample_layout,
            VK_ACCESS_SHADER_WRITE_BIT,
            0,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    }
}

void barrier_planes_for_color(
    PyroGpu* gpu,
    VkCommandBuffer cmd,
    VkAccessFlags src_access,
    VkAccessFlags dst_access
) {
    for (Plane& plane : gpu->planes) {
        barrier(
            cmd,
            plane.image,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_GENERAL,
            src_access,
            dst_access,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    }
}

// Samples the three R8 planes and stores RGBA. Recorded into the decode
// command buffer so the graphics queue is not involved.
void record_compute_color(PyroGpu* gpu, VkCommandBuffer cmd, int buffer_index) {
    barrier_planes_for_color(gpu, cmd, VK_ACCESS_SHADER_WRITE_BIT, VK_ACCESS_SHADER_READ_BIT);
    barrier_output_for_wavelet(gpu, cmd, buffer_index);

    VkDescriptorImageInfo infos[4] = {};
    VkWriteDescriptorSet writes[4] = {};
    for (int index = 0; index < 3; ++index) {
        infos[index].imageView = gpu->planes[index].view;
        infos[index].imageLayout = VK_IMAGE_LAYOUT_GENERAL;
        writes[index].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
        writes[index].dstSet = gpu->descriptor_set;
        writes[index].dstBinding = (uint32_t)index;
        writes[index].descriptorCount = 1;
        writes[index].descriptorType = VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE;
        writes[index].pImageInfo = &infos[index];
    }
    infos[3].imageView = gpu->outputs[buffer_index].view;
    infos[3].imageLayout = VK_IMAGE_LAYOUT_GENERAL;
    writes[3].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
    writes[3].dstSet = gpu->descriptor_set;
    writes[3].dstBinding = 3;
    writes[3].descriptorCount = 1;
    writes[3].descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE;
    writes[3].pImageInfo = &infos[3];
    vkUpdateDescriptorSets(gpu->device, 4, writes, 0, nullptr);

    vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, gpu->pipeline);
    vkCmdBindDescriptorSets(
        cmd,
        VK_PIPELINE_BIND_POINT_COMPUTE,
        gpu->pipeline_layout,
        0,
        1,
        &gpu->descriptor_set,
        0,
        nullptr
    );
    uint32_t groups_x = ((uint32_t)gpu->width + 7u) / 8u;
    uint32_t groups_y = ((uint32_t)gpu->height + 7u) / 8u;
    vkCmdDispatch(cmd, groups_x, groups_y, 1);

    barrier_planes_for_color(gpu, cmd, VK_ACCESS_SHADER_READ_BIT, VK_ACCESS_SHADER_WRITE_BIT);
}

// Expand full-size Y and half-size Cb/Cr into the RGBA hardware buffer.
// The fused wavelet cannot take that 4:2:0 target.
void record_rgb(PyroGpu* gpu, VkCommandBuffer cmd, int buffer_index) {
    OutputTarget* output = &gpu->outputs[buffer_index];

    VkPipelineStageFlags decode_stage = gpu->fragment
        ? VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT
        : VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
    VkAccessFlags decode_access = gpu->fragment
        ? VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT
        : VK_ACCESS_SHADER_WRITE_BIT;
    for (Plane& plane : gpu->planes) {
        barrier(
            cmd,
            plane.image,
            gpu->decode_layout,
            VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
            decode_access,
            VK_ACCESS_SHADER_READ_BIT,
            decode_stage,
            VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    }

    const VkImageLayout sample_layout = output_sample_layout(gpu);
    if (output->layout == SlotLayout::Undefined) {
        barrier(
            cmd,
            output->image,
            VK_IMAGE_LAYOUT_UNDEFINED,
            VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            0,
            VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    } else {
        barrier(
            cmd,
            output->image,
            sample_layout,
            VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            0,
            VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    }

    VkRenderPassBeginInfo begin = { VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO };
    begin.renderPass = gpu->render_pass;
    begin.framebuffer = output->framebuffer;
    begin.renderArea.extent = { (uint32_t)gpu->width, (uint32_t)gpu->height };
    vkCmdBeginRenderPass(cmd, &begin, VK_SUBPASS_CONTENTS_INLINE);
    vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, gpu->pipeline);
    vkCmdBindDescriptorSets(
        cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, gpu->pipeline_layout, 0, 1, &gpu->descriptor_set, 0, nullptr
    );
    vkCmdDraw(cmd, 3, 1, 0, 0);
    vkCmdEndRenderPass(cmd);

    barrier(
        cmd,
        output->image,
        VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        sample_layout,
        VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
        0,
        VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
        VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
        VK_QUEUE_FAMILY_IGNORED,
        VK_QUEUE_FAMILY_IGNORED
    );
    for (Plane& plane : gpu->planes) {
        barrier(
            cmd,
            plane.image,
            VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
            gpu->decode_layout,
            VK_ACCESS_SHADER_READ_BIT,
            decode_access,
            VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
            decode_stage,
            VK_QUEUE_FAMILY_IGNORED,
            VK_QUEUE_FAMILY_IGNORED
        );
    }
}

bool create_compute_color(PyroGpu* gpu, char* error, size_t error_len) {
    VkDescriptorSetLayoutBinding bindings[4] = {};
    for (int index = 0; index < 3; ++index) {
        bindings[index].binding = (uint32_t)index;
        bindings[index].descriptorType = VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE;
        bindings[index].descriptorCount = 1;
        bindings[index].stageFlags = VK_SHADER_STAGE_COMPUTE_BIT;
    }
    bindings[3].binding = 3;
    bindings[3].descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE;
    bindings[3].descriptorCount = 1;
    bindings[3].stageFlags = VK_SHADER_STAGE_COMPUTE_BIT;

    VkDescriptorSetLayoutCreateInfo set_info = { VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO };
    set_info.bindingCount = 4;
    set_info.pBindings = bindings;
    if (vkCreateDescriptorSetLayout(gpu->device, &set_info, nullptr, &gpu->set_layout) != VK_SUCCESS) {
        set_error(error, error_len, "compute descriptor set layout failed");
        return false;
    }

    VkPipelineLayoutCreateInfo layout_info = { VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO };
    layout_info.setLayoutCount = 1;
    layout_info.pSetLayouts = &gpu->set_layout;
    if (vkCreatePipelineLayout(gpu->device, &layout_info, nullptr, &gpu->pipeline_layout) != VK_SUCCESS) {
        set_error(error, error_len, "compute pipeline layout failed");
        return false;
    }

    VkShaderModuleCreateInfo shader_info = { VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO };
    shader_info.codeSize = color_compute_spv_words * sizeof(uint32_t);
    shader_info.pCode = color_compute_spv;
    if (vkCreateShaderModule(gpu->device, &shader_info, nullptr, &gpu->shader) != VK_SUCCESS) {
        set_error(error, error_len, "compute color shader failed");
        return false;
    }

    VkPipelineShaderStageCreateInfo stage = { VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO };
    stage.stage = VK_SHADER_STAGE_COMPUTE_BIT;
    stage.module = gpu->shader;
    stage.pName = "main";
    VkComputePipelineCreateInfo pipeline_info = { VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO };
    pipeline_info.stage = stage;
    pipeline_info.layout = gpu->pipeline_layout;
    if (vkCreateComputePipelines(gpu->device, VK_NULL_HANDLE, 1, &pipeline_info, nullptr, &gpu->pipeline) != VK_SUCCESS) {
        set_error(error, error_len, "compute color pipeline failed");
        return false;
    }

    VkDescriptorPoolSize pool_sizes[2] = {
        { VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE, 3 },
        { VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 1 },
    };
    VkDescriptorPoolCreateInfo pool_info = { VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO };
    pool_info.maxSets = 1;
    pool_info.poolSizeCount = 2;
    pool_info.pPoolSizes = pool_sizes;
    if (vkCreateDescriptorPool(gpu->device, &pool_info, nullptr, &gpu->descriptor_pool) != VK_SUCCESS) {
        set_error(error, error_len, "compute descriptor pool failed");
        return false;
    }
    VkDescriptorSetAllocateInfo allocate = { VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO };
    allocate.descriptorPool = gpu->descriptor_pool;
    allocate.descriptorSetCount = 1;
    allocate.pSetLayouts = &gpu->set_layout;
    if (vkAllocateDescriptorSets(gpu->device, &allocate, &gpu->descriptor_set) != VK_SUCCESS) {
        set_error(error, error_len, "compute descriptor set failed");
        return false;
    }
    return true;
}

void release_output_vulkan(PyroGpu* gpu, OutputTarget* output) {
    if (output->framebuffer) {
        vkDestroyFramebuffer(gpu->device, output->framebuffer, nullptr);
        output->framebuffer = VK_NULL_HANDLE;
    }
    if (output->view) {
        vkDestroyImageView(gpu->device, output->view, nullptr);
        output->view = VK_NULL_HANDLE;
    }
    if (output->image) {
        vkDestroyImage(gpu->device, output->image, nullptr);
        output->image = VK_NULL_HANDLE;
    }
    if (output->memory) {
        vkFreeMemory(gpu->device, output->memory, nullptr);
        output->memory = VK_NULL_HANDLE;
    }
    if (output->ready_sem) {
        vkDestroySemaphore(gpu->device, output->ready_sem, nullptr);
        output->ready_sem = VK_NULL_HANDLE;
    }
    output->sem_state = SemState::Unsignaled;
    output->layout = SlotLayout::Undefined;
}

// Drops a failed compute attempt so the fragment path can import the same buffers.
void release_decode_attempt(PyroGpu* gpu) {
    if (gpu->pipeline) {
        vkDestroyPipeline(gpu->device, gpu->pipeline, nullptr);
        gpu->pipeline = VK_NULL_HANDLE;
    }
    if (gpu->pipeline_layout) {
        vkDestroyPipelineLayout(gpu->device, gpu->pipeline_layout, nullptr);
        gpu->pipeline_layout = VK_NULL_HANDLE;
    }
    if (gpu->descriptor_pool) {
        vkDestroyDescriptorPool(gpu->device, gpu->descriptor_pool, nullptr);
        gpu->descriptor_pool = VK_NULL_HANDLE;
        gpu->descriptor_set = VK_NULL_HANDLE;
    }
    if (gpu->set_layout) {
        vkDestroyDescriptorSetLayout(gpu->device, gpu->set_layout, nullptr);
        gpu->set_layout = VK_NULL_HANDLE;
    }
    if (gpu->vert_shader) {
        vkDestroyShaderModule(gpu->device, gpu->vert_shader, nullptr);
        gpu->vert_shader = VK_NULL_HANDLE;
    }
    if (gpu->shader) {
        vkDestroyShaderModule(gpu->device, gpu->shader, nullptr);
        gpu->shader = VK_NULL_HANDLE;
    }
    if (gpu->render_pass) {
        vkDestroyRenderPass(gpu->device, gpu->render_pass, nullptr);
        gpu->render_pass = VK_NULL_HANDLE;
    }
    if (gpu->decoder) {
        pyrowave_decoder_destroy(gpu->decoder);
        gpu->decoder = nullptr;
    }
    for (OutputTarget& output : gpu->outputs) {
        release_output_vulkan(gpu, &output);
    }
    for (Plane& plane : gpu->planes) {
        if (plane.view) {
            vkDestroyImageView(gpu->device, plane.view, nullptr);
            plane.view = VK_NULL_HANDLE;
        }
        if (plane.image) {
            vkDestroyImage(gpu->device, plane.image, nullptr);
            plane.image = VK_NULL_HANDLE;
        }
        if (plane.memory) {
            vkFreeMemory(gpu->device, plane.memory, nullptr);
            plane.memory = VK_NULL_HANDLE;
        }
    }
    gpu->yuv_ready = false;
}

bool bind_queue(PyroGpu* gpu, bool fragment, uint32_t family, char* error, size_t error_len) {
    VkQueueFlagBits flags = fragment ? VK_QUEUE_GRAPHICS_BIT : VK_QUEUE_COMPUTE_BIT;
    if (pyrowave_device_set_queue_type(gpu->pyro, flags) != PYROWAVE_SUCCESS) {
        set_error(error, error_len, fragment ? "graphics queue selection failed" : "compute queue selection failed");
        return false;
    }
    gpu->fragment = fragment;
    gpu->family = family;
    gpu->decode_layout = fragment ? gpu->attachment_layout : VK_IMAGE_LAYOUT_GENERAL;
    gpu->queue = VK_NULL_HANDLE;
    vkGetDeviceQueue(gpu->device, family, 0, &gpu->queue);
    if (gpu->queue == VK_NULL_HANDLE) {
        set_error(error, error_len, "vkGetDeviceQueue failed");
        return false;
    }
    return true;
}

bool assemble_decoder(
    PyroGpu* gpu,
    void* const* buffers,
    int buffer_count,
    char* error,
    size_t error_len
) {
    VkFormat format = VK_FORMAT_UNDEFINED;
    gpu->output_count = buffer_count;
    for (int index = 0; index < buffer_count; ++index) {
        VkFormat imported = VK_FORMAT_UNDEFINED;
        if (gpu->handoff == HandoffMode::SharedSemaphore) {
            if (!create_native_output(gpu, &gpu->outputs[index], &imported, error, error_len)) {
                return false;
            }
        } else {
            gpu->outputs[index].buffer = static_cast<AHardwareBuffer*>(buffers[index]);
            if (!import_buffer(gpu, &gpu->outputs[index], &imported, error, error_len)) {
                return false;
            }
        }
        format = imported;
    }

    pyrowave_decoder_create_info info = {};
    info.device = gpu->pyro;
    info.width = gpu->width;
    info.height = gpu->height;
    info.chroma = static_cast<pyrowave_chroma_subsampling>(gpu->chroma);
    info.fragment_path = gpu->fragment;
    if (pyrowave_decoder_create(&info, &gpu->decoder) != PYROWAVE_SUCCESS) {
        set_error(error, error_len, "decoder_create failed");
        return false;
    }
    // Fused 4:4:4 fragment writes directly to the RGBA AHardwareBuffer; skip allocating unused
    // intermediate YUV planes, framebuffers, color-conversion pipeline, and frame-0 YUV flush.
    if (is_fused_444(gpu)) {
        gpu->yuv_ready = true;
        return true;
    }
    for (int index = 0; index < 3; ++index) {
        int plane_width = gpu->width;
        int plane_height = gpu->height;
        if (index != 0 && gpu->chroma == PYROWAVE_CHROMA_SUBSAMPLING_420) {
            plane_width /= 2;
            plane_height /= 2;
        }
        if (!create_plane(
                gpu, &gpu->planes[index], &gpu->pyro_views[index], plane_width, plane_height, error, error_len
            )) {
            return false;
        }
    }
    if (gpu->fragment) {
        return create_pipeline(gpu, format, error, error_len);
    }
    return create_compute_color(gpu, error, error_len);
}

} // namespace

extern "C" {

void pyro_gpu_destroy(void* opaque) {
    auto* gpu = static_cast<PyroGpu*>(opaque);
    if (!gpu) {
        return;
    }
    // A stuck queue never becomes idle. Granite's destructor calls
    // vkDeviceWaitIdle with no timeout, which is the black screen that lasts
    // until the process is killed. Leak the device and every object on it.
    if (gpu->pending.is_pending() && gpu->device != VK_NULL_HANDLE && gpu->fence != VK_NULL_HANDLE) {
        VkResult result = vkWaitForFences(gpu->device, 1, &gpu->fence, VK_TRUE, kTimeoutNs);
        if (result != VK_SUCCESS) {
            if (gpu->leaked_flag) {
                __atomic_store_n(gpu->leaked_flag, 1, __ATOMIC_RELEASE);
            }
            __android_log_print(
                ANDROID_LOG_ERROR,
                "balvr",
                "PyroWave decode fence did not signal; leaking PyroWave Vulkan state so rendering can continue"
            );
            return;
        }
    }
    if (gpu->handoff == HandoffMode::SharedSemaphore && gpu->queue != VK_NULL_HANDLE) {
        vkQueueWaitIdle(gpu->queue);
    }
    // Destroy the PyroWave decoder first so any cached VkImageViews/VkFramebuffers wrapping
    // gpu->outputs or gpu->planes are released before we destroy those VkImages.
    if (gpu->decoder) {
        pyrowave_decoder_destroy(gpu->decoder);
        gpu->decoder = nullptr;
    }
    if (gpu->pipeline) {
        vkDestroyPipeline(gpu->device, gpu->pipeline, nullptr);
    }
    if (gpu->pipeline_layout) {
        vkDestroyPipelineLayout(gpu->device, gpu->pipeline_layout, nullptr);
    }
    if (gpu->descriptor_pool) {
        vkDestroyDescriptorPool(gpu->device, gpu->descriptor_pool, nullptr);
    }
    if (gpu->set_layout) {
        vkDestroyDescriptorSetLayout(gpu->device, gpu->set_layout, nullptr);
    }
    if (gpu->vert_shader) {
        vkDestroyShaderModule(gpu->device, gpu->vert_shader, nullptr);
    }
    if (gpu->shader) {
        vkDestroyShaderModule(gpu->device, gpu->shader, nullptr);
    }
    for (OutputTarget& output : gpu->outputs) {
        if (output.framebuffer) {
            vkDestroyFramebuffer(gpu->device, output.framebuffer, nullptr);
        }
        if (output.view) {
            vkDestroyImageView(gpu->device, output.view, nullptr);
        }
        if (output.image) {
            vkDestroyImage(gpu->device, output.image, nullptr);
        }
        if (output.memory) {
            vkFreeMemory(gpu->device, output.memory, nullptr);
        }
        if (output.ready_sem) {
            vkDestroySemaphore(gpu->device, output.ready_sem, nullptr);
        }
    }
    if (gpu->render_pass) {
        vkDestroyRenderPass(gpu->device, gpu->render_pass, nullptr);
    }
    for (Plane& plane : gpu->planes) {
        if (plane.view) {
            vkDestroyImageView(gpu->device, plane.view, nullptr);
        }
        if (plane.image) {
            vkDestroyImage(gpu->device, plane.image, nullptr);
        }
        if (plane.memory) {
            vkFreeMemory(gpu->device, plane.memory, nullptr);
        }
    }
    if (gpu->command_pool) {
        vkDestroyCommandPool(gpu->device, gpu->command_pool, nullptr);
    }
    if (gpu->fence) {
        vkDestroyFence(gpu->device, gpu->fence, nullptr);
    }
    if (gpu->export_semaphore) {
        vkDestroySemaphore(gpu->device, gpu->export_semaphore, nullptr);
    }
    if (gpu->timestamps) {
        vkDestroyQueryPool(gpu->device, gpu->timestamps, nullptr);
    }
    if (gpu->pyro) {
        pyrowave_device_destroy(gpu->pyro);
    }
    delete gpu;
}

void* pyro_gpu_create(
    int width,
    int height,
    int chroma,
    void* const* buffers,
    int buffer_count,
    char* error,
    size_t error_len
) {
    if (width <= 0 || height <= 0) {
        set_error(error, error_len, "GPU decode requires a positive frame");
        return nullptr;
    }
    if (chroma == PYROWAVE_CHROMA_SUBSAMPLING_420) {
        if ((width % 2) != 0 || (height % 2) != 0) {
            set_error(error, error_len, "4:2:0 decode requires even width and height");
            return nullptr;
        }
    } else if (chroma != PYROWAVE_CHROMA_SUBSAMPLING_444) {
        set_error(error, error_len, "GPU decode chroma is not 4:2:0 or 4:4:4");
        return nullptr;
    }
    if (buffer_count <= 0 || buffer_count > kMaxBuffers) {
        set_error(error, error_len, "hardware buffer count is out of range");
        return nullptr;
    }

    auto* gpu = new (std::nothrow) PyroGpu();
    if (!gpu) {
        set_error(error, error_len, "out of memory");
        return nullptr;
    }
    gpu->width = width;
    gpu->height = height;
    gpu->chroma = chroma;

    // High is granted on this Quest (512). Realtime (1024) was granted too and
    // did not shorten the fence: the wavelet is ~5.4 ms, and the command buffer
    // still waits ~6 ms to start. Device creation falls back to medium if the
    // driver refuses high.
    if (pyrowave_create_device_by_compat(
            0, 0, nullptr, nullptr, nullptr, VK_QUEUE_GLOBAL_PRIORITY_HIGH, &gpu->pyro
        ) != PYROWAVE_SUCCESS) {
        set_error(error, error_len, "create_device failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    // reclaim_command() waits on gpu->fence before every decode, so the previous borrowed
    // command buffer is guaranteed finished on the GPU before the next frame starts recording.
    pyrowave_device_set_external_sync(gpu->pyro, true);
    pyrowave_device_get_vk_device_handles(gpu->pyro, &gpu->instance, &gpu->physical, &gpu->device);
    gpu->attachment_layout = pyrowave_device_get_attachment_layout(gpu->pyro);
    gpu->get_ahb_props = reinterpret_cast<PFN_vkGetAndroidHardwareBufferPropertiesANDROID>(
        vkGetDeviceProcAddr(gpu->device, "vkGetAndroidHardwareBufferPropertiesANDROID")
    );
    if (!gpu->get_ahb_props) {
        set_error(error, error_len, "Android hardware buffer import is not enabled");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    gpu->get_semaphore_fd = reinterpret_cast<PFN_vkGetSemaphoreFdKHR>(
        vkGetDeviceProcAddr(gpu->device, "vkGetSemaphoreFdKHR")
    );

    uint32_t family_count = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu->physical, &family_count, nullptr);
    VkQueueFamilyProperties families[8];
    if (family_count > 8) {
        family_count = 8;
    }
    vkGetPhysicalDeviceQueueFamilyProperties(gpu->physical, &family_count, families);
    uint32_t graphics_family = UINT32_MAX;
    uint32_t compute_family = UINT32_MAX;
    for (uint32_t index = 0; index < family_count; ++index) {
        VkQueueFlags flags = families[index].queueFlags;
        if ((flags & VK_QUEUE_GRAPHICS_BIT) && graphics_family == UINT32_MAX) {
            graphics_family = index;
        }
        if ((flags & VK_QUEUE_COMPUTE_BIT) && !(flags & VK_QUEUE_GRAPHICS_BIT) && compute_family == UINT32_MAX) {
            compute_family = index;
        }
    }
    if (graphics_family == UINT32_MAX) {
        set_error(error, error_len, "no graphics queue");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }

    // Shader throughput still prefers fragment on this Adreno. That preference
    // does not veto an async compute queue: the measured wait is the graphics
    // queue sitting behind the compositor, not the wavelet itself.
    bool prefers_fragment = pyrowave_decoder_device_prefers_fragment_path(gpu->pyro);
    __android_log_print(
        ANDROID_LOG_INFO,
        "balvr",
        "PyroWave device prefers fragment path: %d",
        prefers_fragment ? 1 : 0
    );

    // The compute color shader still samples chroma at full resolution. 4:2:0
    // stays on the fragment path, which expands half-size Cb/Cr in record_rgb.
    bool assembled = false;
    if (gpu->chroma != PYROWAVE_CHROMA_SUBSAMPLING_420 &&
        compute_family != UINT32_MAX &&
        bind_queue(gpu, false, compute_family, error, error_len) &&
        assemble_decoder(gpu, buffers, buffer_count, error, error_len)) {
        assembled = true;
        __android_log_print(
            ANDROID_LOG_INFO,
            "balvr",
            "PyroWave decode queue: async compute family %u",
            compute_family
        );
    } else if (compute_family != UINT32_MAX) {
        __android_log_print(
            ANDROID_LOG_WARN,
            "balvr",
            "PyroWave async compute setup failed (%s); using the fragment path",
            error && error[0] ? error : "unknown"
        );
        release_decode_attempt(gpu);
    }
    if (!assembled) {
        // No graphics-less compute family, or the hardware buffer cannot be a
        // storage image. Stay on the fragment path.
        //
        // A phase gate (record on the decode thread, then wait up to 12 ms for
        // the OpenXR render thread before vkQueueSubmit) was measured on this
        // Quest 3 and removed. 45 windows of 120 frames: fence mean 11.07 ms
        // (baseline 17.87), wavelet 6.92 (baseline 6.67), wait-before-wavelet
        // 4.15 (baseline 11.20). bench_latency decode mean rose to 28.74 ms
        // from 24.5 and total to 92.0 ms from 81.5, because that wait sits
        // inside the decode interval. Do not put it back.
        //
        // A double-buffered submit was measured and removed. Record N+1 while
        // N's fence was pending; submit N+1 if the render-thread ping arrived
        // during that fence, otherwise as soon as the fence signaled. 81 windows
        // of 120 frames: ping during fence 278, immediate 9442 (2.9%). Fence mean
        // 20.42 ms (baseline 17.87), wavelet 7.03 (baseline 6.67),
        // wait-before-wavelet 13.38 (baseline 11.20). At 920 Mbps, bench_latency
        // decode mean was 35.6 ms (24.5 at ~650 Mbps, 25.2 at ~930 Mbps) and
        // total 102.5. The next ping lands after this fence, so the overlap does
        // not fire. Do not put it back.
        if (!bind_queue(gpu, true, graphics_family, error, error_len) ||
            !assemble_decoder(gpu, buffers, buffer_count, error, error_len)) {
            pyro_gpu_destroy(gpu);
            return nullptr;
        }
        __android_log_print(
            ANDROID_LOG_INFO,
            "balvr",
            "PyroWave decode queue: fragment graphics family %u, phase gate off",
            graphics_family
        );
    }

    log_queue_caps(gpu->physical, families, family_count, gpu->family);
    gpu->timestamp_bits = families[gpu->family].timestampValidBits;
    VkPhysicalDeviceProperties device_props = {};
    vkGetPhysicalDeviceProperties(gpu->physical, &device_props);
    gpu->timestamp_period = device_props.limits.timestampPeriod;

    VkCommandPoolCreateInfo pool_info = { VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO };
    pool_info.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
    pool_info.queueFamilyIndex = gpu->family;
    if (vkCreateCommandPool(gpu->device, &pool_info, nullptr, &gpu->command_pool) != VK_SUCCESS) {
        set_error(error, error_len, "command pool creation failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    VkCommandBufferAllocateInfo command_info = { VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO };
    command_info.commandPool = gpu->command_pool;
    command_info.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
    command_info.commandBufferCount = 1;
    if (vkAllocateCommandBuffers(gpu->device, &command_info, &gpu->command) != VK_SUCCESS) {
        set_error(error, error_len, "command buffer allocation failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    VkFenceCreateInfo fence_info = { VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
    if (vkCreateFence(gpu->device, &fence_info, nullptr, &gpu->fence) != VK_SUCCESS) {
        set_error(error, error_len, "fence creation failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }

    if (gpu->get_semaphore_fd && gpu->instance != VK_NULL_HANDLE) {
        auto get_ext_sem_props = reinterpret_cast<PFN_vkGetPhysicalDeviceExternalSemaphoreProperties>(
            vkGetInstanceProcAddr(gpu->instance, "vkGetPhysicalDeviceExternalSemaphoreProperties")
        );
        if (!get_ext_sem_props) {
            get_ext_sem_props = reinterpret_cast<PFN_vkGetPhysicalDeviceExternalSemaphoreProperties>(
                vkGetInstanceProcAddr(gpu->instance, "vkGetPhysicalDeviceExternalSemaphorePropertiesKHR")
            );
        }
        bool exportable = false;
        if (get_ext_sem_props) {
            VkPhysicalDeviceExternalSemaphoreInfo ext_info = {
                VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_SEMAPHORE_INFO
            };
            ext_info.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
            VkExternalSemaphoreProperties ext_props = {
                VK_STRUCTURE_TYPE_EXTERNAL_SEMAPHORE_PROPERTIES
            };
            get_ext_sem_props(gpu->physical, &ext_info, &ext_props);
            exportable =
                (ext_props.externalSemaphoreFeatures & VK_EXTERNAL_SEMAPHORE_FEATURE_EXPORTABLE_BIT) != 0;
        }
        if (exportable) {
            VkExportSemaphoreCreateInfo export_info = { VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO };
            export_info.handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
            VkSemaphoreCreateInfo sem_info = { VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO };
            sem_info.pNext = &export_info;
            if (vkCreateSemaphore(gpu->device, &sem_info, nullptr, &gpu->export_semaphore) == VK_SUCCESS) {
                gpu->handoff = HandoffMode::StandaloneSyncFd;
            }
        }
    }

    if (gpu->timestamp_bits >= 36 && gpu->timestamp_period > 0.0f) {
        VkQueryPoolCreateInfo query_info = { VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO };
        query_info.queryType = VK_QUERY_TYPE_TIMESTAMP;
        query_info.queryCount = 3;
        if (vkCreateQueryPool(gpu->device, &query_info, nullptr, &gpu->timestamps) != VK_SUCCESS) {
            gpu->timestamps = VK_NULL_HANDLE;
        }
    }

    __android_log_print(
        ANDROID_LOG_INFO,
        "balvr",
        "PyroWave GPU decoder ready: %dx%d %s, %s path, family %u, phase gate off, queue priority %d, fused color %d, synchronization2 %d, syncFdExport %d",
        width,
        height,
        gpu->chroma == PYROWAVE_CHROMA_SUBSAMPLING_420 ? "4:2:0" : "4:4:4",
        gpu->fragment ? "fragment" : "compute",
        gpu->family,
        (int)pyrowave_device_get_global_priority(gpu->pyro),
        gpu->fragment && gpu->chroma == PYROWAVE_CHROMA_SUBSAMPLING_444 ? 1 : 0,
        gpu->attachment_layout == VK_IMAGE_LAYOUT_ATTACHMENT_OPTIMAL ? 1 : 0,
        gpu->handoff == HandoffMode::StandaloneSyncFd ? 1 : 0
    );
    return gpu;
}

void* pyro_gpu_create_shared(
    int width,
    int height,
    int chroma,
    int buffer_count,
    const PyroSharedVk* shared,
    uint64_t* out_images,
    uint64_t* out_views,
    char* error,
    size_t error_len
) {
    if (width <= 0 || height <= 0) {
        set_error(error, error_len, "GPU decode requires a positive frame");
        return nullptr;
    }
    if (chroma == PYROWAVE_CHROMA_SUBSAMPLING_420) {
        if ((width % 2) != 0 || (height % 2) != 0) {
            set_error(error, error_len, "4:2:0 decode requires even width and height");
            return nullptr;
        }
    } else if (chroma != PYROWAVE_CHROMA_SUBSAMPLING_444) {
        set_error(error, error_len, "GPU decode chroma is not 4:2:0 or 4:4:4");
        return nullptr;
    }
    if (buffer_count <= 0 || buffer_count > kMaxBuffers || !out_images || !out_views) {
        set_error(error, error_len, "shared output pool arguments are invalid");
        return nullptr;
    }
    if (!shared || !shared->get_instance_proc_addr || !shared->instance || !shared->physical_device ||
        !shared->device || !shared->queue || !shared->instance_create_info || !shared->device_create_info) {
        set_error(error, error_len, "shared Vulkan handles are incomplete");
        return nullptr;
    }

    auto* gpu = new (std::nothrow) PyroGpu();
    if (!gpu) {
        set_error(error, error_len, "out of memory");
        return nullptr;
    }
    gpu->width = width;
    gpu->height = height;
    gpu->chroma = chroma;
    gpu->handoff = HandoffMode::SharedSemaphore;
    gpu->leaked_flag = shared->leaked_flag;
    gpu->instance = reinterpret_cast<VkInstance>(static_cast<uintptr_t>(shared->instance));
    gpu->physical = reinterpret_cast<VkPhysicalDevice>(static_cast<uintptr_t>(shared->physical_device));
    gpu->device = reinterpret_cast<VkDevice>(static_cast<uintptr_t>(shared->device));
    gpu->queue = reinterpret_cast<VkQueue>(static_cast<uintptr_t>(shared->queue));
    gpu->family = shared->queue_family;

    pyrowave_device_create_queue_info qinfo = {};
    qinfo.queue = gpu->queue;
    qinfo.familyIndex = gpu->family;
    qinfo.index = 0;

    pyrowave_device_create_info create_info = {};
    create_info.GetInstanceProcAddr =
        reinterpret_cast<PFN_vkGetInstanceProcAddr>(shared->get_instance_proc_addr);
    create_info.instance = gpu->instance;
    create_info.physical_device = gpu->physical;
    create_info.device = gpu->device;
    create_info.instance_create_info =
        static_cast<const VkInstanceCreateInfo*>(shared->instance_create_info);
    create_info.device_create_info =
        static_cast<const VkDeviceCreateInfo*>(shared->device_create_info);
    create_info.queue_info = &qinfo;
    create_info.queue_info_count = 1;

    if (pyrowave_create_device(&create_info, &gpu->pyro) != PYROWAVE_SUCCESS) {
        set_error(error, error_len, "pyrowave_create_device (shared) failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    pyrowave_device_set_external_sync(gpu->pyro, true);
    gpu->attachment_layout = pyrowave_device_get_attachment_layout(gpu->pyro);

    if (pyrowave_device_set_queue_type(gpu->pyro, VK_QUEUE_GRAPHICS_BIT) != PYROWAVE_SUCCESS) {
        set_error(error, error_len, "shared graphics queue selection failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    gpu->fragment = true;
    gpu->decode_layout = gpu->attachment_layout;

    if (!assemble_decoder(gpu, nullptr, buffer_count, error, error_len)) {
        pyro_gpu_destroy(gpu);
        return nullptr;
    }

    uint32_t family_count = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu->physical, &family_count, nullptr);
    VkQueueFamilyProperties families[8] = {};
    if (family_count > 8) {
        family_count = 8;
    }
    vkGetPhysicalDeviceQueueFamilyProperties(gpu->physical, &family_count, families);
    if (gpu->family < family_count) {
        gpu->timestamp_bits = families[gpu->family].timestampValidBits;
    }
    VkPhysicalDeviceProperties device_props = {};
    vkGetPhysicalDeviceProperties(gpu->physical, &device_props);
    gpu->timestamp_period = device_props.limits.timestampPeriod;

    VkCommandPoolCreateInfo pool_info = { VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO };
    pool_info.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
    pool_info.queueFamilyIndex = gpu->family;
    if (vkCreateCommandPool(gpu->device, &pool_info, nullptr, &gpu->command_pool) != VK_SUCCESS) {
        set_error(error, error_len, "shared command pool creation failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    VkCommandBufferAllocateInfo command_info = { VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO };
    command_info.commandPool = gpu->command_pool;
    command_info.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
    command_info.commandBufferCount = 1;
    if (vkAllocateCommandBuffers(gpu->device, &command_info, &gpu->command) != VK_SUCCESS) {
        set_error(error, error_len, "shared command buffer allocation failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    if (is_fused_444(gpu) && buffer_count > 0 && buffer_count <= kMaxBuffers) {
        VkCommandBuffer cached_cmds[kMaxBuffers] = {};
        VkCommandBufferAllocateInfo cached_info = { VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO };
        cached_info.commandPool = gpu->command_pool;
        cached_info.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        cached_info.commandBufferCount = (uint32_t)buffer_count;
        if (vkAllocateCommandBuffers(gpu->device, &cached_info, cached_cmds) == VK_SUCCESS) {
            for (int i = 0; i < buffer_count; ++i) {
                gpu->outputs[i].cached_cmd = cached_cmds[i];
            }
        }
    }
    VkFenceCreateInfo fence_info = { VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
    if (vkCreateFence(gpu->device, &fence_info, nullptr, &gpu->fence) != VK_SUCCESS) {
        set_error(error, error_len, "shared fence creation failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }

    if (gpu->timestamp_bits >= 36 && gpu->timestamp_period > 0.0f) {
        VkQueryPoolCreateInfo query_info = { VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO };
        query_info.queryType = VK_QUERY_TYPE_TIMESTAMP;
        query_info.queryCount = 3;
        if (vkCreateQueryPool(gpu->device, &query_info, nullptr, &gpu->timestamps) != VK_SUCCESS) {
            gpu->timestamps = VK_NULL_HANDLE;
        }
    }

    for (int i = 0; i < buffer_count; ++i) {
        out_images[i] = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(gpu->outputs[i].image));
        out_views[i] = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(gpu->outputs[i].view));
    }

    __android_log_print(
        ANDROID_LOG_INFO,
        "balvr",
        "PyroWave GPU decoder ready (shared VkDevice): %dx%d %s, fragment path, family %u queue 1, fused color %d, synchronization2 %d",
        width,
        height,
        gpu->chroma == PYROWAVE_CHROMA_SUBSAMPLING_420 ? "4:2:0" : "4:4:4",
        gpu->family,
        is_fused_444(gpu) ? 1 : 0,
        gpu->attachment_layout == VK_IMAGE_LAYOUT_ATTACHMENT_OPTIMAL ? 1 : 0
    );
    return gpu;
}

int pyro_gpu_decode(
    void* opaque,
    const uint8_t* const* packets,
    const size_t* sizes,
    int packet_count,
    int buffer_index,
    int prev_sem_consumed,
    int* out_sync_fd,
    uint64_t* out_semaphore,
    char* error,
    size_t error_len
) {
    if (out_sync_fd) {
        *out_sync_fd = -1;
    }
    if (out_semaphore) {
        *out_semaphore = 0;
    }
    auto* gpu = static_cast<PyroGpu*>(opaque);
    if (!gpu || buffer_index < 0 || buffer_index >= gpu->output_count || packet_count <= 0) {
        set_error(error, error_len, "decode arguments are invalid");
        return -1;
    }
    if (!reclaim_command(gpu, error, error_len)) {
        return -1;
    }
    if (!prepare_yuv(gpu, error, error_len)) {
        return -1;
    }

    using clock = std::chrono::steady_clock;
    auto started = clock::now();
    pyrowave_decoder_clear(gpu->decoder);
    for (int index = 0; index < packet_count; ++index) {
        int result = pyrowave_decoder_push_packet(gpu->decoder, packets[index], sizes[index]);
        if (result != PYROWAVE_SUCCESS) {
            pyrowave_decoder_clear(gpu->decoder);
            set_error(error, error_len, "push_packet failed");
            return -1;
        }
    }
    if (!pyrowave_decoder_decode_is_ready(gpu->decoder, false)) {
        pyrowave_decoder_clear(gpu->decoder);
        set_error(error, error_len, "frame is missing packets");
        return -1;
    }
    auto pushed = clock::now();
    auto millis = [](clock::duration span) {
        return std::chrono::duration<double, std::milli>(span).count();
    };

    const bool fused = is_fused_444(gpu);
    OutputTarget* out = &gpu->outputs[buffer_index];

    const bool shared_handoff = gpu->handoff == HandoffMode::SharedSemaphore;
    const bool slot_ready = out->layout == SlotLayout::SampleReady;

    // Fast path (PW-3): on UMA with direct host upload and a previously recorded reusable command
    // buffer for this output slot, only copy the new payload + dequant offsets into host-mapped GPU
    // memory and replay the pre-recorded command buffer with zero Vulkan recording overhead.
    if (shared_handoff && fused && slot_ready && is_slot_cached(gpu, buffer_index) &&
        out->cached_cmd != VK_NULL_HANDLE) {
        uint64_t gen = 0;
        if (pyrowave_decoder_upload_host_only(gpu->decoder, &gen) == PYROWAVE_SUCCESS &&
            gen == out->cached_gen) {
            auto recorded = clock::now();
            PendingSubmit pending = {};
            pending.kind = PendingSubmit::Kind::FrameDecode;
            pending.output_index = buffer_index;
            pending.cached_cmd = true;
            pending.stats.push_ms = millis(pushed - started);
            pending.stats.record_ms = millis(recorded - pushed);
            if (!submit_shared_semaphore(
                    gpu, pending, prev_sem_consumed, out->cached_cmd, true,
                    out_semaphore, error, error_len
                )) {
                return -1;
            }
            gpu->acc_cached_hits += 1;
            return 0;
        }
        // Payload buffer grew or direct upload unavailable: invalidate all cached slot cmds
        // and pump Granite's frame context once so old descriptor pools can be reclaimed.
        gpu->cached_valid_mask = 0;
        gpu->active_cached_gen = 0;
        pyrowave_device_set_preserve_descriptors(gpu->pyro, false);
        pyrowave_device_next_frame(gpu->pyro);
    }

    const bool record_into_cache =
        shared_handoff && fused && slot_ready && out->cached_cmd != VK_NULL_HANDLE &&
        pyrowave_decoder_last_upload_was_direct(gpu->decoder);
    pyrowave_device_set_preserve_descriptors(gpu->pyro, record_into_cache || gpu->cached_valid_mask != 0);

    VkCommandBuffer cmd = VK_NULL_HANDLE;
    if (record_into_cache) {
        vkResetCommandBuffer(out->cached_cmd, 0);
        VkCommandBufferBeginInfo begin = { VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO };
        begin.flags = 0; // Reusable across frames.
        if (vkBeginCommandBuffer(out->cached_cmd, &begin) != VK_SUCCESS) {
            set_error(error, error_len, "vkBeginCommandBuffer (cached) failed");
            return -1;
        }
        cmd = out->cached_cmd;
    } else if (!begin_command(gpu, error, error_len)) {
        return -1;
    } else {
        cmd = gpu->command;
    }

    if (gpu->timestamps) {
        vkCmdResetQueryPool(cmd, gpu->timestamps, 0, fused ? 2 : 3);
        vkCmdWriteTimestamp(cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, gpu->timestamps, 0);
    }

    pyrowave_gpu_buffers planes = {};
    if (fused) {
        // The final fragment pass writes this buffer. It must already be in the attachment
        // layout, which is the layout Granite's render pass uses for a non-GENERAL target.
        barrier_output_for_wavelet(gpu, cmd, buffer_index);
        planes.planes[0].image = gpu->outputs[buffer_index].image;
        planes.planes[0].width = (uint32_t)gpu->width;
        planes.planes[0].height = (uint32_t)gpu->height;
        planes.planes[0].image_format = VK_FORMAT_R8G8B8A8_UNORM;
        planes.planes[0].view_format = VK_FORMAT_R8G8B8A8_UNORM;
        planes.planes[0].aspect = VK_IMAGE_ASPECT_COLOR_BIT;
        planes.planes[0].swizzle = VK_COMPONENT_SWIZZLE_IDENTITY;
        planes.planes[0].layout = gpu->attachment_layout;
    } else {
        // Fragment 4:2:0 writes these as color attachments (Cb and Cr are half
        // resolution) and record_rgb expands them. Compute writes them as
        // storage images and record_compute_color expands them.
        for (int plane = 0; plane < 3; ++plane) {
            planes.planes[plane] = gpu->pyro_views[plane];
        }
    }
    pyrowave_device_set_command_buffer(gpu->pyro, cmd);
    pyrowave_result decoded = pyrowave_decoder_decode_gpu_buffer(gpu->decoder, nullptr, nullptr, &planes);
    pyrowave_device_set_command_buffer(gpu->pyro, VK_NULL_HANDLE);
    if (decoded != PYROWAVE_SUCCESS) {
        vkResetCommandBuffer(cmd, 0);
        pyrowave_decoder_clear(gpu->decoder);
        set_error(error, error_len, "decode_gpu_buffer failed");
        return -1;
    }
    if (gpu->timestamps && !fused) {
        vkCmdWriteTimestamp(cmd, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, gpu->timestamps, 1);
    }
    if (gpu->fragment && gpu->chroma == PYROWAVE_CHROMA_SUBSAMPLING_420) {
        // record_rgb leaves the hardware buffer in GENERAL.
        record_rgb(gpu, cmd, buffer_index);
    } else if (!gpu->fragment) {
        record_compute_color(gpu, cmd, buffer_index);
    }

    // Hand the buffer to the Vulkan stream renderer in GENERAL.
    // record_rgb already did this transition.
    if (fused || !gpu->fragment) {
        barrier_output_for_sample(gpu, cmd, buffer_index);
    }
    if (gpu->timestamps) {
        vkCmdWriteTimestamp(
            cmd,
            VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            gpu->timestamps,
            fused ? 1 : 2
        );
    }

    auto recorded = clock::now();
    PendingSubmit pending = {};
    pending.kind = PendingSubmit::Kind::FrameDecode;
    pending.output_index = buffer_index;
    pending.cached_cmd = record_into_cache;
    pending.stats.push_ms = millis(pushed - started);
    pending.stats.record_ms = millis(recorded - pushed);

    switch (gpu->handoff) {
        case HandoffMode::SharedSemaphore:
            if (!submit_shared_semaphore(
                    gpu, pending, prev_sem_consumed, cmd, false,
                    out_semaphore, error, error_len
                )) {
                return -1;
            }
            if (record_into_cache && pyrowave_decoder_last_upload_was_direct(gpu->decoder)) {
                const uint64_t new_gen = pyrowave_decoder_get_buffer_generation(gpu->decoder);
                if (gpu->active_cached_gen != 0 && new_gen != gpu->active_cached_gen) {
                    for (int i = 0; i < gpu->output_count; ++i) {
                        if (gpu->outputs[i].cached_gen != new_gen) {
                            set_slot_cached(gpu, i, false);
                        }
                    }
                }
                gpu->active_cached_gen = new_gen;
                out->cached_gen = new_gen;
                set_slot_cached(gpu, buffer_index, true);
            }
            break;
        case HandoffMode::StandaloneSyncFd:
            if (!submit_async_sync_fd(gpu, pending, out_sync_fd, error, error_len)) {
                return -1;
            }
            break;
        case HandoffMode::StandaloneCpuFence:
            if (!submit_and_wait(gpu, pending, error, error_len)) {
                return -1;
            }
            break;
    }
    return 0;
}

} // extern "C"
