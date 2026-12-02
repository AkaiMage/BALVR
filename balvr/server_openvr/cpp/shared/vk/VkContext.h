#pragma once

#include <cstdint>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <dxgiformat.h>
#define VK_USE_PLATFORM_WIN32_KHR
#endif

#include <vulkan/vulkan.h>

struct pyrowave_device_opaque;
typedef struct pyrowave_device_opaque* pyrowave_device;

namespace balvr::vk {

// Dynamic Vulkan function table so Windows builds do not depend on vulkan-1.lib.
struct VkFuncs {
    PFN_vkGetInstanceProcAddr getInstanceProcAddr = nullptr;
    PFN_vkGetDeviceProcAddr getDeviceProcAddr = nullptr;
    PFN_vkCreateInstance createInstance = nullptr;
    PFN_vkDestroyInstance destroyInstance = nullptr;
    PFN_vkEnumeratePhysicalDevices enumeratePhysicalDevices = nullptr;
    PFN_vkGetPhysicalDeviceProperties getPhysicalDeviceProperties = nullptr;
    PFN_vkGetPhysicalDeviceProperties2 getPhysicalDeviceProperties2 = nullptr;
    PFN_vkGetPhysicalDeviceMemoryProperties getPhysicalDeviceMemoryProperties = nullptr;
    PFN_vkGetPhysicalDeviceQueueFamilyProperties getPhysicalDeviceQueueFamilyProperties = nullptr;
    PFN_vkEnumerateDeviceExtensionProperties enumerateDeviceExtensionProperties = nullptr;
    PFN_vkGetPhysicalDeviceFeatures2 getPhysicalDeviceFeatures2 = nullptr;
    PFN_vkCreateDevice createDevice = nullptr;
    PFN_vkDestroyDevice destroyDevice = nullptr;
    PFN_vkGetDeviceQueue getDeviceQueue = nullptr;
    PFN_vkDeviceWaitIdle deviceWaitIdle = nullptr;
    PFN_vkQueueSubmit queueSubmit = nullptr;
    PFN_vkQueueSubmit2 queueSubmit2 = nullptr;
    PFN_vkQueueWaitIdle queueWaitIdle = nullptr;
    PFN_vkCreateCommandPool createCommandPool = nullptr;
    PFN_vkDestroyCommandPool destroyCommandPool = nullptr;
    PFN_vkResetCommandPool resetCommandPool = nullptr;
    PFN_vkAllocateCommandBuffers allocateCommandBuffers = nullptr;
    PFN_vkFreeCommandBuffers freeCommandBuffers = nullptr;
    PFN_vkBeginCommandBuffer beginCommandBuffer = nullptr;
    PFN_vkEndCommandBuffer endCommandBuffer = nullptr;
    PFN_vkResetCommandBuffer resetCommandBuffer = nullptr;
    PFN_vkCmdBindPipeline cmdBindPipeline = nullptr;
    PFN_vkCmdPushConstants cmdPushConstants = nullptr;
    PFN_vkCmdPushDescriptorSetKHR cmdPushDescriptorSetKHR = nullptr;
    PFN_vkCmdDispatch cmdDispatch = nullptr;
    PFN_vkCmdPipelineBarrier2 cmdPipelineBarrier2 = nullptr;
    PFN_vkCmdCopyImageToBuffer cmdCopyImageToBuffer = nullptr;
    PFN_vkCmdCopyImage cmdCopyImage = nullptr;
    PFN_vkCreateShaderModule createShaderModule = nullptr;
    PFN_vkDestroyShaderModule destroyShaderModule = nullptr;
    PFN_vkCreateDescriptorSetLayout createDescriptorSetLayout = nullptr;
    PFN_vkDestroyDescriptorSetLayout destroyDescriptorSetLayout = nullptr;
    PFN_vkCreatePipelineLayout createPipelineLayout = nullptr;
    PFN_vkDestroyPipelineLayout destroyPipelineLayout = nullptr;
    PFN_vkCreateComputePipelines createComputePipelines = nullptr;
    PFN_vkDestroyPipeline destroyPipeline = nullptr;
    PFN_vkCreateSampler createSampler = nullptr;
    PFN_vkDestroySampler destroySampler = nullptr;
    PFN_vkCreateImage createImage = nullptr;
    PFN_vkDestroyImage destroyImage = nullptr;
    PFN_vkGetImageMemoryRequirements getImageMemoryRequirements = nullptr;
    PFN_vkCreateImageView createImageView = nullptr;
    PFN_vkDestroyImageView destroyImageView = nullptr;
    PFN_vkCreateBuffer createBuffer = nullptr;
    PFN_vkDestroyBuffer destroyBuffer = nullptr;
    PFN_vkGetBufferMemoryRequirements getBufferMemoryRequirements = nullptr;
    PFN_vkAllocateMemory allocateMemory = nullptr;
    PFN_vkFreeMemory freeMemory = nullptr;
    PFN_vkBindImageMemory bindImageMemory = nullptr;
    PFN_vkBindBufferMemory bindBufferMemory = nullptr;
    PFN_vkMapMemory mapMemory = nullptr;
    PFN_vkUnmapMemory unmapMemory = nullptr;
    PFN_vkCreateSemaphore createSemaphore = nullptr;
    PFN_vkDestroySemaphore destroySemaphore = nullptr;
    PFN_vkWaitSemaphores waitSemaphores = nullptr;
    PFN_vkSignalSemaphore signalSemaphore = nullptr;
    PFN_vkGetSemaphoreCounterValue getSemaphoreCounterValue = nullptr;
    PFN_vkCreateFence createFence = nullptr;
    PFN_vkDestroyFence destroyFence = nullptr;
    PFN_vkWaitForFences waitForFences = nullptr;
    PFN_vkResetFences resetFences = nullptr;
#ifdef _WIN32
    PFN_vkGetMemoryWin32HandleKHR getMemoryWin32HandleKHR = nullptr;
    PFN_vkGetMemoryWin32HandlePropertiesKHR getMemoryWin32HandlePropertiesKHR = nullptr;
    PFN_vkImportSemaphoreWin32HandleKHR importSemaphoreWin32HandleKHR = nullptr;
    PFN_vkGetSemaphoreWin32HandleKHR getSemaphoreWin32HandleKHR = nullptr;
#endif
};

struct VkImageResource {
    VkImage image = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkDeviceSize memorySize = 0;
    VkImageView sampleView = VK_NULL_HANDLE;
    VkImageView storageView = VK_NULL_HANDLE;
    // Per-array-slice 2D views for imported Texture2DArray swapchains (slice 0 == sampleView).
    std::vector<VkImageView> arraySliceViews;
    VkFormat format = VK_FORMAT_UNDEFINED;
    VkFormat sampleFormat = VK_FORMAT_UNDEFINED;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t arrayLayers = 1;
    VkImageLayout layout = VK_IMAGE_LAYOUT_UNDEFINED;
#ifdef _WIN32
    HANDLE exportedNtHandle = nullptr;
#endif

    VkImageView SliceView(uint32_t slice) const {
        if (slice < arraySliceViews.size() && arraySliceViews[slice] != VK_NULL_HANDLE) {
            return arraySliceViews[slice];
        }
        return sampleView;
    }
};

struct VkYuvImageResource {
    enum class Ownership : uint8_t { Owned, External };

    VkImage image = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkDeviceSize memorySize = 0;
    VkImageView yStorageView = VK_NULL_HANDLE;
    VkImageView uvStorageView = VK_NULL_HANDLE;
    VkImageView uvSampleView = VK_NULL_HANDLE;
    VkFormat format = VK_FORMAT_UNDEFINED;
    uint32_t width = 0;
    uint32_t height = 0;
    bool tenBit = false;
    Ownership ownership = Ownership::Owned;
    VkImageLayout layout = VK_IMAGE_LAYOUT_UNDEFINED;
};

struct VkBufferResource {
    VkBuffer buffer = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkDeviceSize size = 0;
    void* mapped = nullptr;
};

class VkContext {
public:
    // adapterLuid == 0 picks the first discrete/available Vulkan physical device.
    explicit VkContext(uint64_t adapterLuid = 0);
    ~VkContext();

    VkContext(const VkContext&) = delete;
    VkContext& operator=(const VkContext&) = delete;

    const VkFuncs& Fn() const { return m_fn; }
    VkInstance Instance() const { return m_instance; }
    VkPhysicalDevice PhysicalDevice() const { return m_physDev; }
    VkDevice Device() const { return m_device; }

    uint32_t VendorId() const { return m_vendorId; }
    uint64_t AdapterLuid() const { return m_adapterLuid; }
    const std::string& DeviceName() const { return m_deviceName; }
    bool IsAmd() const { return m_vendorId == 0x1002; }
    bool IsNvidia() const { return m_vendorId == 0x10de; }
    bool IsIntel() const { return m_vendorId == 0x8086; }
    bool HasAmfExtensions() const { return m_hasAmfExtensions; }

    uint32_t GraphicsQueueFamily() const { return m_graphicsFamily; }
    VkQueue GraphicsQueue() const { return m_graphicsQueue; }

    // Dedicated async compute queue family (or graphics family if GPU has no separate compute).
    uint32_t ComputeQueueFamily() const { return m_computeFamily; }
    // Q0: VkFrameRenderer (composite -> grain -> color -> FFR -> RGB-to-YUV).
    VkQueue RenderComputeQueue() const { return m_renderComputeQueue; }
    uint32_t RenderComputeQueueIndex() const { return m_renderComputeQueueIndex; }
    // Q1: PyroWave inset encoder (distinct queue when available, otherwise shared with mutex).
    VkQueue PyrowaveComputeQueue() const { return m_pyrowaveComputeQueue; }
    uint32_t PyrowaveComputeQueueIndex() const { return m_pyrowaveComputeQueueIndex; }
    // Q2: AMF internal compute work (distinct queue when GPU exposes 3+ compute queues).
    uint32_t AmfComputeQueueIndex() const { return m_amfComputeQueueIndex; }
    bool HasDistinctPyrowaveQueue() const {
        return m_pyrowaveComputeQueue != m_renderComputeQueue;
    }
    VkQueueGlobalPriorityKHR ComputeGlobalPriority() const { return m_computeGlobalPriority; }
    const char* ComputeGlobalPriorityName() const;

    // Serialize queue submissions when queues are shared. When PyroWave has a distinct compute
    // queue (Q1 != Q0), it uses its own mutex so Q1 submissions never contend with Q0.
    std::mutex& QueueMutex() { return m_queueMutex; }
    void LockQueues() { m_queueMutex.lock(); }
    void UnlockQueues() { m_queueMutex.unlock(); }
    void LockPyrowaveQueue() {
        (HasDistinctPyrowaveQueue() ? m_pyrowaveQueueMutex : m_queueMutex).lock();
    }
    void UnlockPyrowaveQueue() {
        (HasDistinctPyrowaveQueue() ? m_pyrowaveQueueMutex : m_queueMutex).unlock();
    }

    uint32_t FindMemoryType(uint32_t typeBits, VkMemoryPropertyFlags required) const;

    VkImageResource CreateImage2D(
        uint32_t width,
        uint32_t height,
        VkFormat format,
        VkFormat sampleFormat,
        VkImageUsageFlags usage,
        bool mutableFormat = false,
        bool exportWin32Nt = false
    ) const;
    void DestroyImage(VkImageResource& res) const;

    VkYuvImageResource CreateMultiplanarYuvImage(uint32_t width, uint32_t height, bool tenBit) const;
    // Creates plane storage/sample views for an externally-owned multiplanar NV12/P010 VkImage
    // (such as an AMF AllocSurface image); DestroyYuvImage respects Ownership::External.
    VkYuvImageResource WrapExternalMultiplanarYuvImage(
        VkImage image, uint32_t width, uint32_t height, bool tenBit
    ) const;
    void DestroyYuvImage(VkYuvImageResource& res) const;

    VkBufferResource CreateHostBuffer(VkDeviceSize size, VkBufferUsageFlags usage) const;
    void DestroyBuffer(VkBufferResource& res) const;

    VkSemaphore CreateTimelineSemaphore(uint64_t initialValue = 0, bool exportWin32 = false) const;
    VkSemaphore CreateBinarySemaphore() const;

#ifdef _WIN32
    // Imports a D3D11/D3D12 shared texture (KMT handle for SteamVR, NT handle for OpenXR).
    // Does not take ownership of `handle` (caller keeps/closes it as appropriate).
    VkImageResource ImportWin32Image(
        HANDLE handle,
        bool isNtHandle,
        uint32_t width,
        uint32_t height,
        DXGI_FORMAT dxgiFormat,
        VkImageUsageFlags usage = VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
        uint32_t arrayLayers = 1,
        uint32_t mipLevels = 1
    ) const;

    // Imports a D3D11/D3D12 shared fence NT handle as a Vulkan timeline semaphore.
    VkSemaphore ImportWin32TimelineSemaphore(HANDLE ntHandle) const;

    // Exports a Win32 NT handle for a timeline semaphore created with exportWin32=true.
    HANDLE ExportWin32SemaphoreHandle(VkSemaphore sem) const;

    static void DxgiToVkFormats(DXGI_FORMAT dxgi, VkFormat& imageFmt, VkFormat& sampleFmt);
#endif

    // Creates a PyroWave device sharing this VkDevice and its async compute queue.
    // Returns nullptr if PyroWave device creation fails.
    pyrowave_device CreatePyrowaveDevice();

private:
    void LoadLoader();
    void LoadInstanceFuncs();
    void LoadDeviceFuncs();
    void QueryAmfRequiredExtensions(std::vector<std::string>& outExts);

#ifdef _WIN32
    HMODULE m_vkModule = nullptr;
#else
    void* m_vkModule = nullptr;
#endif
    VkFuncs m_fn{};

    VkInstance m_instance = VK_NULL_HANDLE;
    VkPhysicalDevice m_physDev = VK_NULL_HANDLE;
    VkDevice m_device = VK_NULL_HANDLE;
    VkPhysicalDeviceMemoryProperties m_memProps{};

    uint32_t m_vendorId = 0;
    uint64_t m_adapterLuid = 0;
    std::string m_deviceName;
    bool m_hasAmfExtensions = false;

    uint32_t m_graphicsFamily = UINT32_MAX;
    VkQueue m_graphicsQueue = VK_NULL_HANDLE;
    uint32_t m_computeFamily = UINT32_MAX;
    VkQueue m_renderComputeQueue = VK_NULL_HANDLE;
    uint32_t m_renderComputeQueueIndex = 0;
    VkQueue m_pyrowaveComputeQueue = VK_NULL_HANDLE;
    uint32_t m_pyrowaveComputeQueueIndex = 0;
    uint32_t m_amfComputeQueueIndex = 0;
    VkQueueGlobalPriorityKHR m_computeGlobalPriority = VK_QUEUE_GLOBAL_PRIORITY_MEDIUM_KHR;
    std::mutex m_queueMutex;
    std::mutex m_pyrowaveQueueMutex;

    // Persistent CreateInfo snapshots kept alive for pyrowave_create_device().
    VkApplicationInfo m_appInfo{};
    std::vector<std::string> m_instExtStorage;
    std::vector<const char*> m_instExtPtrs;
    VkInstanceCreateInfo m_instanceCreateInfo{};

    std::vector<std::string> m_devExtStorage;
    std::vector<const char*> m_devExtPtrs;
    std::vector<float> m_queuePriorities;
    VkDeviceQueueGlobalPriorityCreateInfoKHR m_computePriorityInfo{};
    std::vector<VkDeviceQueueCreateInfo> m_queueCreateInfos;
    VkPhysicalDeviceVulkan13Features m_feats13{};
    VkPhysicalDeviceVulkan12Features m_feats12{};
    VkPhysicalDeviceVulkan11Features m_feats11{};
    VkPhysicalDeviceFeatures2 m_feats2{};
    VkDeviceCreateInfo m_deviceCreateInfo{};
};

} // namespace balvr::vk
