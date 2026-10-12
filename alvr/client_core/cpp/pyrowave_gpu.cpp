// GPU PyroWave decode for the Quest.
//
// The inverse wavelet runs on the Adreno, then a fragment pass converts full-range
// BT.709 YUV 4:4:4 into an AHardwareBuffer. GLES samples that buffer. Nothing is
// read back to the CPU.
//
// Pyrowave submits the decode on its graphics queue and signals a semaphore,
// which flushes Granite's queued command buffer. This thread is the only user
// of that device. A timeline wait runs before the color pass when the driver
// provides one. Android 10's loader does not export vkWaitSemaphores, so that
// call is resolved with vkGetDeviceProcAddr. Without it, a binary semaphore
// both flushes the decode and stalls the color pass.

#include <android/hardware_buffer.h>
#include <android/log.h>

#include <vulkan/vulkan.h>
#include <pyrowave/pyrowave.h>

#include <cstdio>
#include <cstdint>
#include <cstring>
#include <new>

#include "pyrowave_yuv_spv.h"

namespace {

constexpr int kMaxBuffers = 4;
constexpr uint64_t kTimeoutNs = 1000000000ull;

struct Plane {
    VkImage image = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkImageView view = VK_NULL_HANDLE;
};

struct OutputTarget {
    AHardwareBuffer* buffer = nullptr;
    VkImage image = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkImageView view = VK_NULL_HANDLE;
    VkFramebuffer framebuffer = VK_NULL_HANDLE;
    bool released = false;
};

struct PyroGpu {
    pyrowave_device pyro = nullptr;
    pyrowave_decoder decoder = nullptr;
    VkPhysicalDevice physical = VK_NULL_HANDLE;
    VkDevice device = VK_NULL_HANDLE;
    VkQueue queue = VK_NULL_HANDLE;
    uint32_t family = 0;
    bool fragment = false;
    int width = 0;
    int height = 0;
    VkImageLayout decode_layout = VK_IMAGE_LAYOUT_UNDEFINED;
    bool yuv_ready = false;

    VkCommandPool command_pool = VK_NULL_HANDLE;
    VkCommandBuffer command = VK_NULL_HANDLE;
    VkFence fence = VK_NULL_HANDLE;
    VkSemaphore timeline = VK_NULL_HANDLE;
    uint64_t timeline_value = 0;
    // Null on loaders that have neither vkWaitSemaphores nor vkWaitSemaphoresKHR.
    PFN_vkWaitSemaphores wait_semaphores = nullptr;

    VkRenderPass render_pass = VK_NULL_HANDLE;
    VkPipeline pipeline = VK_NULL_HANDLE;
    VkPipelineLayout pipeline_layout = VK_NULL_HANDLE;
    VkDescriptorSetLayout set_layout = VK_NULL_HANDLE;
    VkDescriptorPool descriptor_pool = VK_NULL_HANDLE;
    VkDescriptorSet descriptor_set = VK_NULL_HANDLE;
    VkShaderModule shader = VK_NULL_HANDLE;

    Plane planes[3];
    pyrowave_image_view pyro_views[3] = {};
    OutputTarget outputs[kMaxBuffers];
    int output_count = 0;

    PFN_vkGetAndroidHardwareBufferPropertiesANDROID get_ahb_props = nullptr;
};

void set_error(char* error, size_t error_len, const char* message) {
    if (error && error_len > 0) {
        std::snprintf(error, error_len, "%s", message);
    }
    __android_log_print(ANDROID_LOG_ERROR, "alvr", "PyroWave GPU: %s", message);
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

PFN_vkWaitSemaphores load_wait_semaphores(VkDevice device) {
    auto wait = reinterpret_cast<PFN_vkWaitSemaphores>(vkGetDeviceProcAddr(device, "vkWaitSemaphores"));
    if (!wait) {
        // Vulkan 1.1 loaders, including Android 10, only expose the extension name.
        wait = reinterpret_cast<PFN_vkWaitSemaphores>(vkGetDeviceProcAddr(device, "vkWaitSemaphoresKHR"));
    }
    return wait;
}

bool submit_and_wait(PyroGpu* gpu, char* error, size_t error_len, VkSemaphore wait_semaphore = VK_NULL_HANDLE) {
    VkResult result = vkEndCommandBuffer(gpu->command);
    if (result != VK_SUCCESS) {
        vkResetCommandBuffer(gpu->command, 0);
        set_error(error, error_len, "vkEndCommandBuffer failed");
        return false;
    }
    vkResetFences(gpu->device, 1, &gpu->fence);
    VkPipelineStageFlags wait_stage = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
    VkSubmitInfo submit = { VK_STRUCTURE_TYPE_SUBMIT_INFO };
    if (wait_semaphore != VK_NULL_HANDLE) {
        submit.waitSemaphoreCount = 1;
        submit.pWaitSemaphores = &wait_semaphore;
        submit.pWaitDstStageMask = &wait_stage;
    }
    submit.commandBufferCount = 1;
    submit.pCommandBuffers = &gpu->command;
    result = vkQueueSubmit(gpu->queue, 1, &submit, gpu->fence);
    if (result != VK_SUCCESS) {
        vkResetCommandBuffer(gpu->command, 0);
        set_error(error, error_len, "vkQueueSubmit failed");
        return false;
    }
    result = vkWaitForFences(gpu->device, 1, &gpu->fence, VK_TRUE, kTimeoutNs);
    vkResetCommandBuffer(gpu->command, 0);
    if (result != VK_SUCCESS) {
        vkDeviceWaitIdle(gpu->device);
        set_error(error, error_len, "color pass timed out");
        return false;
    }
    return true;
}

bool prepare_yuv(PyroGpu* gpu, char* error, size_t error_len) {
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
    if (!submit_and_wait(gpu, error, error_len)) {
        return false;
    }
    gpu->yuv_ready = true;
    return true;
}

bool create_plane(PyroGpu* gpu, Plane* plane, pyrowave_image_view* pyro_view, char* error, size_t error_len) {
    VkImageCreateInfo image_info = { VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO };
    image_info.imageType = VK_IMAGE_TYPE_2D;
    image_info.format = VK_FORMAT_R8_UNORM;
    image_info.extent = { (uint32_t)gpu->width, (uint32_t)gpu->height, 1 };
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
    pyro_view->width = (uint32_t)gpu->width;
    pyro_view->height = (uint32_t)gpu->height;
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
    if ((format_props.formatFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT) == 0) {
        set_error(error, error_len, "AHardwareBuffer cannot be a color attachment");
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
    image_info.usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_SAMPLED_BIT;
    image_info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    image_info.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    if (vkCreateImage(gpu->device, &image_info, nullptr, &output->image) != VK_SUCCESS) {
        set_error(error, error_len, "AHardwareBuffer image import failed");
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

    VkShaderModuleCreateInfo shader_info = { VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO };
    shader_info.codeSize = yuv_shader_spv_words * sizeof(uint32_t);
    shader_info.pCode = yuv_shader_spv;
    if (vkCreateShaderModule(gpu->device, &shader_info, nullptr, &gpu->shader) != VK_SUCCESS) {
        set_error(error, error_len, "YUV shader module failed");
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
    stages[0].module = gpu->shader;
    stages[0].pName = "vs_main";
    stages[1].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    stages[1].stage = VK_SHADER_STAGE_FRAGMENT_BIT;
    stages[1].module = gpu->shader;
    stages[1].pName = "fs_main";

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

bool write_rgb(PyroGpu* gpu, int buffer_index, VkSemaphore wait_semaphore, char* error, size_t error_len) {
    OutputTarget* output = &gpu->outputs[buffer_index];
    if (!begin_command(gpu, error, error_len)) {
        gpu->yuv_ready = false;
        return false;
    }

    VkPipelineStageFlags decode_stage = gpu->fragment
        ? VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT
        : VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
    VkAccessFlags decode_access = gpu->fragment
        ? VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT
        : VK_ACCESS_SHADER_WRITE_BIT;
    for (Plane& plane : gpu->planes) {
        barrier(
            gpu->command,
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

    if (!output->released) {
        barrier(
            gpu->command,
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
            gpu->command,
            output->image,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            0,
            VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            VK_QUEUE_FAMILY_FOREIGN_EXT,
            gpu->family
        );
    }

    VkRenderPassBeginInfo begin = { VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO };
    begin.renderPass = gpu->render_pass;
    begin.framebuffer = output->framebuffer;
    begin.renderArea.extent = { (uint32_t)gpu->width, (uint32_t)gpu->height };
    vkCmdBeginRenderPass(gpu->command, &begin, VK_SUBPASS_CONTENTS_INLINE);
    vkCmdBindPipeline(gpu->command, VK_PIPELINE_BIND_POINT_GRAPHICS, gpu->pipeline);
    vkCmdBindDescriptorSets(
        gpu->command, VK_PIPELINE_BIND_POINT_GRAPHICS, gpu->pipeline_layout, 0, 1, &gpu->descriptor_set, 0, nullptr
    );
    vkCmdDraw(gpu->command, 3, 1, 0, 0);
    vkCmdEndRenderPass(gpu->command);

    barrier(
        gpu->command,
        output->image,
        VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        VK_IMAGE_LAYOUT_GENERAL,
        VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
        0,
        VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
        VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
        gpu->family,
        VK_QUEUE_FAMILY_FOREIGN_EXT
    );
    for (Plane& plane : gpu->planes) {
        barrier(
            gpu->command,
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

    if (!submit_and_wait(gpu, error, error_len, wait_semaphore)) {
        gpu->yuv_ready = false;
        return false;
    }
    output->released = true;
    return true;
}

} // namespace

extern "C" {

void pyro_gpu_destroy(void* opaque) {
    auto* gpu = static_cast<PyroGpu*>(opaque);
    if (!gpu) {
        return;
    }
    if (gpu->device) {
        vkDeviceWaitIdle(gpu->device);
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
    if (gpu->timeline) {
        vkDestroySemaphore(gpu->device, gpu->timeline, nullptr);
    }
    if (gpu->decoder) {
        pyrowave_decoder_destroy(gpu->decoder);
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
    if (width <= 0 || height <= 0 || chroma != PYROWAVE_CHROMA_SUBSAMPLING_444) {
        set_error(error, error_len, "GPU decode requires a positive 4:4:4 frame");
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

    if (pyrowave_create_default_device(&gpu->pyro) != PYROWAVE_SUCCESS) {
        set_error(error, error_len, "create_default_device failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    pyrowave_device_get_vk_device_handles(gpu->pyro, nullptr, &gpu->physical, &gpu->device);
    if (pyrowave_device_set_queue_type(gpu->pyro, VK_QUEUE_GRAPHICS_BIT) != PYROWAVE_SUCCESS) {
        set_error(error, error_len, "graphics queue selection failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    gpu->fragment = pyrowave_decoder_device_prefers_fragment_path(gpu->pyro);
    gpu->decode_layout = gpu->fragment
        ? VK_IMAGE_LAYOUT_ATTACHMENT_OPTIMAL
        : VK_IMAGE_LAYOUT_GENERAL;
    gpu->get_ahb_props = reinterpret_cast<PFN_vkGetAndroidHardwareBufferPropertiesANDROID>(
        vkGetDeviceProcAddr(gpu->device, "vkGetAndroidHardwareBufferPropertiesANDROID")
    );
    if (!gpu->get_ahb_props) {
        set_error(error, error_len, "Android hardware buffer import is not enabled");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }

    uint32_t family_count = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu->physical, &family_count, nullptr);
    VkQueueFamilyProperties families[8];
    if (family_count > 8) {
        family_count = 8;
    }
    vkGetPhysicalDeviceQueueFamilyProperties(gpu->physical, &family_count, families);
    gpu->family = UINT32_MAX;
    for (uint32_t index = 0; index < family_count; ++index) {
        if (families[index].queueFlags & VK_QUEUE_GRAPHICS_BIT) {
            gpu->family = index;
            break;
        }
    }
    if (gpu->family == UINT32_MAX) {
        set_error(error, error_len, "no graphics queue");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }
    vkGetDeviceQueue(gpu->device, gpu->family, 0, &gpu->queue);

    pyrowave_decoder_create_info info = {};
    info.device = gpu->pyro;
    info.width = width;
    info.height = height;
    info.chroma = PYROWAVE_CHROMA_SUBSAMPLING_444;
    info.fragment_path = gpu->fragment;
    if (pyrowave_decoder_create(&info, &gpu->decoder) != PYROWAVE_SUCCESS) {
        set_error(error, error_len, "decoder_create failed");
        pyro_gpu_destroy(gpu);
        return nullptr;
    }

    for (int index = 0; index < 3; ++index) {
        if (!create_plane(gpu, &gpu->planes[index], &gpu->pyro_views[index], error, error_len)) {
            pyro_gpu_destroy(gpu);
            return nullptr;
        }
    }

    VkFormat format = VK_FORMAT_UNDEFINED;
    gpu->output_count = buffer_count;
    for (int index = 0; index < buffer_count; ++index) {
        gpu->outputs[index].buffer = static_cast<AHardwareBuffer*>(buffers[index]);
        VkFormat imported = VK_FORMAT_UNDEFINED;
        if (!import_buffer(gpu, &gpu->outputs[index], &imported, error, error_len)) {
            pyro_gpu_destroy(gpu);
            return nullptr;
        }
        format = imported;
    }
    if (!create_pipeline(gpu, format, error, error_len)) {
        pyro_gpu_destroy(gpu);
        return nullptr;
    }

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
    // Linking vkWaitSemaphores directly kills the process on Android 10: libvulkan.so
    // does not export that Vulkan 1.2 symbol, so the loader refuses the client library.
    gpu->wait_semaphores = load_wait_semaphores(gpu->device);
    if (gpu->wait_semaphores) {
        VkSemaphoreTypeCreateInfo timeline_type = { VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO };
        timeline_type.semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE;
        VkSemaphoreCreateInfo semaphore_info = { VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO };
        semaphore_info.pNext = &timeline_type;
        if (vkCreateSemaphore(gpu->device, &semaphore_info, nullptr, &gpu->timeline) != VK_SUCCESS) {
            gpu->wait_semaphores = nullptr;
        }
    }
    if (!gpu->wait_semaphores) {
        __android_log_print(
            ANDROID_LOG_INFO,
            "alvr",
            "PyroWave GPU: timeline wait is unavailable; flushing decode with a binary semaphore"
        );
    }

    __android_log_print(
        ANDROID_LOG_INFO,
        "alvr",
        "PyroWave GPU decoder ready: %dx%d 4:4:4, fragment path %d",
        width,
        height,
        gpu->fragment ? 1 : 0
    );
    return gpu;
}

int pyro_gpu_decode(
    void* opaque,
    const uint8_t* const* packets,
    const size_t* sizes,
    int packet_count,
    int buffer_index,
    char* error,
    size_t error_len
) {
    auto* gpu = static_cast<PyroGpu*>(opaque);
    if (!gpu || buffer_index < 0 || buffer_index >= gpu->output_count || packet_count <= 0) {
        set_error(error, error_len, "decode arguments are invalid");
        return -1;
    }
    if (!prepare_yuv(gpu, error, error_len)) {
        return -1;
    }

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

    // A one-shot binary semaphore flushes Granite when timeline waits do not exist.
    // value 0 is what makes pyrowave treat the semaphore as binary.
    VkSemaphore flush = gpu->timeline;
    VkSemaphore ephemeral = VK_NULL_HANDLE;
    uint64_t signal_value = 0;
    if (gpu->wait_semaphores) {
        signal_value = ++gpu->timeline_value;
    } else {
        VkSemaphoreCreateInfo semaphore_info = { VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO };
        if (vkCreateSemaphore(gpu->device, &semaphore_info, nullptr, &ephemeral) != VK_SUCCESS) {
            set_error(error, error_len, "binary semaphore creation failed");
            return -1;
        }
        flush = ephemeral;
    }

    pyrowave_gpu_buffers planes = {};
    for (int index = 0; index < 3; ++index) {
        planes.planes[index] = gpu->pyro_views[index];
    }
    pyrowave_gpu_sync_operation release = {};
    release.sync.semaphore = flush;
    release.sync.value = signal_value;
    if (pyrowave_decoder_decode_gpu_buffer(gpu->decoder, nullptr, &release, &planes) != PYROWAVE_SUCCESS) {
        if (ephemeral) {
            vkDestroySemaphore(gpu->device, ephemeral, nullptr);
        }
        gpu->yuv_ready = false;
        pyrowave_decoder_clear(gpu->decoder);
        set_error(error, error_len, "decode_gpu_buffer failed");
        return -1;
    }

    if (gpu->wait_semaphores) {
        VkSemaphoreWaitInfo wait = { VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO };
        wait.semaphoreCount = 1;
        wait.pSemaphores = &gpu->timeline;
        wait.pValues = &signal_value;
        VkResult waited = gpu->wait_semaphores(gpu->device, &wait, kTimeoutNs);
        if (waited != VK_SUCCESS) {
            vkDeviceWaitIdle(gpu->device);
            gpu->yuv_ready = false;
            set_error(error, error_len, "GPU decode timed out");
            return -1;
        }
    }

    bool wrote = write_rgb(gpu, buffer_index, ephemeral, error, error_len);
    if (ephemeral) {
        // The color submit waits on this semaphore. Destroy it only after that wait
        // has finished, or after the device is idle if the submit never landed.
        if (!wrote) {
            vkDeviceWaitIdle(gpu->device);
        }
        vkDestroySemaphore(gpu->device, ephemeral, nullptr);
    }
    return wrote ? 0 : -1;
}

} // extern "C"
