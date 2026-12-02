#include "VkContext.h"

#include "balvr_server/Logger.h"
#include "balvr_server/Utils.h"

#include <algorithm>
#include <cstring>
#include <set>

#ifdef _WIN32
#include "shared/amf/public/include/core/Context.h"
#include "shared/amf/public/include/core/Factory.h"
#include <pyrowave/pyrowave.h>
#else
#include <dlfcn.h>
#endif

namespace balvr::vk {

namespace {

template <typename Fn>
void loadProc(PFN_vkGetInstanceProcAddr getProc, VkInstance inst, const char* name, Fn& out) {
    out = reinterpret_cast<Fn>(getProc(inst, name));
}

template <typename Fn>
void loadDevProc(PFN_vkGetDeviceProcAddr getProc, VkDevice dev, const char* name, Fn& out) {
    out = reinterpret_cast<Fn>(getProc(dev, name));
}

#ifdef _WIN32
void pyrowaveLockCb(void* userdata) {
    static_cast<VkContext*>(userdata)->LockPyrowaveQueue();
}
void pyrowaveUnlockCb(void* userdata) {
    static_cast<VkContext*>(userdata)->UnlockPyrowaveQueue();
}
#endif

} // namespace

VkContext::VkContext(uint64_t adapterLuid) {
    LoadLoader();

    m_instExtStorage = {
        VK_KHR_GET_PHYSICAL_DEVICE_PROPERTIES_2_EXTENSION_NAME,
        VK_KHR_EXTERNAL_MEMORY_CAPABILITIES_EXTENSION_NAME,
        VK_KHR_EXTERNAL_SEMAPHORE_CAPABILITIES_EXTENSION_NAME,
    };
    m_instExtPtrs.clear();
    for (const auto& ext : m_instExtStorage) {
        m_instExtPtrs.push_back(ext.c_str());
    }

    m_appInfo = {};
    m_appInfo.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    m_appInfo.pApplicationName = "BALVR";
    m_appInfo.applicationVersion = VK_MAKE_VERSION(1, 0, 0);
    m_appInfo.pEngineName = "BALVR";
    m_appInfo.engineVersion = VK_MAKE_VERSION(1, 0, 0);
    m_appInfo.apiVersion = VK_API_VERSION_1_3;

    m_instanceCreateInfo = {};
    m_instanceCreateInfo.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    m_instanceCreateInfo.pApplicationInfo = &m_appInfo;
    m_instanceCreateInfo.enabledExtensionCount = static_cast<uint32_t>(m_instExtPtrs.size());
    m_instanceCreateInfo.ppEnabledExtensionNames = m_instExtPtrs.data();

    VkResult vr = m_fn.createInstance(&m_instanceCreateInfo, nullptr, &m_instance);
    if (vr != VK_SUCCESS) {
        throw MakeException("VkContext: vkCreateInstance failed (%d)", static_cast<int>(vr));
    }
    LoadInstanceFuncs();

    uint32_t pdCount = 0;
    vr = m_fn.enumeratePhysicalDevices(m_instance, &pdCount, nullptr);
    if (vr != VK_SUCCESS || pdCount == 0) {
        throw MakeException("VkContext: no Vulkan physical devices found (%d)", static_cast<int>(vr));
    }
    std::vector<VkPhysicalDevice> pds(pdCount);
    m_fn.enumeratePhysicalDevices(m_instance, &pdCount, pds.data());

    // Match by LUID if provided, otherwise prefer a discrete GPU.
    VkPhysicalDevice discreteFallback = VK_NULL_HANDLE;
    for (VkPhysicalDevice pd : pds) {
        VkPhysicalDeviceIDProperties idProps{};
        idProps.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
        VkPhysicalDeviceProperties2 props2{};
        props2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        props2.pNext = &idProps;
        m_fn.getPhysicalDeviceProperties2(pd, &props2);

        uint64_t pdLuid = 0;
        if (idProps.deviceLUIDValid) {
            std::memcpy(&pdLuid, idProps.deviceLUID, sizeof(pdLuid));
        }
        if (adapterLuid != 0 && idProps.deviceLUIDValid && pdLuid == adapterLuid) {
            m_physDev = pd;
            m_adapterLuid = pdLuid;
            m_vendorId = props2.properties.vendorID;
            m_deviceName = props2.properties.deviceName;
            break;
        }
        if (discreteFallback == VK_NULL_HANDLE
            && props2.properties.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU) {
            discreteFallback = pd;
        }
    }
    if (m_physDev == VK_NULL_HANDLE) {
        m_physDev = (discreteFallback != VK_NULL_HANDLE) ? discreteFallback : pds[0];
        VkPhysicalDeviceIDProperties idProps{};
        idProps.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
        VkPhysicalDeviceProperties2 props2{};
        props2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        props2.pNext = &idProps;
        m_fn.getPhysicalDeviceProperties2(m_physDev, &props2);
        if (idProps.deviceLUIDValid) {
            std::memcpy(&m_adapterLuid, idProps.deviceLUID, sizeof(m_adapterLuid));
        }
        m_vendorId = props2.properties.vendorID;
        m_deviceName = props2.properties.deviceName;
    }

    m_fn.getPhysicalDeviceMemoryProperties(m_physDev, &m_memProps);

    // Enumerate available device extensions.
    uint32_t availCount = 0;
    m_fn.enumerateDeviceExtensionProperties(m_physDev, nullptr, &availCount, nullptr);
    std::vector<VkExtensionProperties> availExts(availCount);
    m_fn.enumerateDeviceExtensionProperties(m_physDev, nullptr, &availCount, availExts.data());
    std::set<std::string> availSet;
    for (const auto& e : availExts) {
        availSet.insert(e.extensionName);
    }

    auto addExtIfAvail = [&](const char* name) -> bool {
        if (!availSet.count(name)) {
            return false;
        }
        for (const auto& existing : m_devExtStorage) {
            if (existing == name) {
                return true;
            }
        }
        m_devExtStorage.emplace_back(name);
        return true;
    };

    if (!addExtIfAvail(VK_KHR_PUSH_DESCRIPTOR_EXTENSION_NAME)) {
        throw MakeException("VkContext: GPU missing VK_KHR_push_descriptor");
    }
#ifdef _WIN32
    if (!addExtIfAvail(VK_KHR_EXTERNAL_MEMORY_WIN32_EXTENSION_NAME)
        || !addExtIfAvail(VK_KHR_EXTERNAL_SEMAPHORE_WIN32_EXTENSION_NAME)) {
        throw MakeException("VkContext: GPU missing Win32 external memory/semaphore extensions");
    }
#else
    addExtIfAvail(VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME);
    addExtIfAvail(VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME);
    addExtIfAvail(VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME);
#endif
    const bool hasGlobalPriority = addExtIfAvail(VK_KHR_GLOBAL_PRIORITY_EXTENSION_NAME)
        || addExtIfAvail(VK_EXT_GLOBAL_PRIORITY_EXTENSION_NAME);

    // On AMD Windows GPUs, include AMF's required device extensions so AMFContext1::InitVulkan
    // can share this exact VkDevice zero-copy.
    if (IsAmd()) {
        std::vector<std::string> amfExts;
        QueryAmfRequiredExtensions(amfExts);
        if (!amfExts.empty()) {
            for (const auto& e : amfExts) {
                addExtIfAvail(e.c_str());
            }
            m_hasAmfExtensions = true;
        }
    }

    m_devExtPtrs.clear();
    for (const auto& e : m_devExtStorage) {
        m_devExtPtrs.push_back(e.c_str());
    }

    // Inspect queue families.
    uint32_t qfCount = 0;
    m_fn.getPhysicalDeviceQueueFamilyProperties(m_physDev, &qfCount, nullptr);
    std::vector<VkQueueFamilyProperties> qfs(qfCount);
    m_fn.getPhysicalDeviceQueueFamilyProperties(m_physDev, &qfCount, qfs.data());

    for (uint32_t i = 0; i < qfCount; ++i) {
        if ((qfs[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) && m_graphicsFamily == UINT32_MAX) {
            m_graphicsFamily = i;
        }
        if ((qfs[i].queueFlags & VK_QUEUE_COMPUTE_BIT)
            && !(qfs[i].queueFlags & VK_QUEUE_GRAPHICS_BIT)
            && m_computeFamily == UINT32_MAX) {
            m_computeFamily = i;
        }
    }
    if (m_graphicsFamily == UINT32_MAX) {
        throw MakeException("VkContext: no graphics queue family");
    }
    if (m_computeFamily == UINT32_MAX) {
        m_computeFamily = m_graphicsFamily;
    }

    // Query supported features so we only enable what the GPU actually supports.
    VkPhysicalDeviceVulkan13Features avail13{};
    avail13.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES;
    VkPhysicalDeviceVulkan12Features avail12{};
    avail12.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES;
    avail12.pNext = &avail13;
    VkPhysicalDeviceVulkan11Features avail11{};
    avail11.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_1_FEATURES;
    avail11.pNext = &avail12;
    VkPhysicalDeviceFeatures2 avail2{};
    avail2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
    avail2.pNext = &avail11;
    m_fn.getPhysicalDeviceFeatures2(m_physDev, &avail2);

    m_feats13 = {};
    m_feats13.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES;
    m_feats13.synchronization2 = avail13.synchronization2;
    m_feats13.subgroupSizeControl = avail13.subgroupSizeControl;
    m_feats13.computeFullSubgroups = avail13.computeFullSubgroups;

    m_feats12 = {};
    m_feats12.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES;
    m_feats12.pNext = &m_feats13;
    m_feats12.timelineSemaphore = avail12.timelineSemaphore;
    m_feats12.storageBuffer8BitAccess = avail12.storageBuffer8BitAccess;
    m_feats12.shaderFloat16 = avail12.shaderFloat16;

    m_feats11 = {};
    m_feats11.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_1_FEATURES;
    m_feats11.pNext = &m_feats12;
    m_feats11.samplerYcbcrConversion = avail11.samplerYcbcrConversion;

    m_feats2 = {};
    m_feats2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
    m_feats2.pNext = &m_feats11;
    m_feats2.features.shaderInt16 = avail2.features.shaderInt16;
    m_feats2.features.samplerAnisotropy = avail2.features.samplerAnisotropy;

    if (!m_feats13.synchronization2 || !m_feats12.timelineSemaphore) {
        throw MakeException("VkContext: GPU missing Vulkan 1.3 synchronization2 or timelineSemaphore");
    }

    // Build queue create infos. On AMD with AMF extensions we include all queue families so
    // AMF can access the internal VCN encode/transfer families on the shared VkDevice, and we
    // allocate a 3rd compute queue (when available) for AMF's internal compute work.
    m_queuePriorities = { 1.0f, 1.0f, 1.0f };
    m_computePriorityInfo = {};
    m_computePriorityInfo.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_GLOBAL_PRIORITY_CREATE_INFO_KHR;

    auto buildQueueInfos = [&](bool attachPriority, VkQueueGlobalPriorityKHR prio) {
        m_queueCreateInfos.clear();
        m_computePriorityInfo.globalPriority = prio;
        for (uint32_t i = 0; i < qfCount; ++i) {
            const bool isGfx = (i == m_graphicsFamily);
            const bool isComp = (i == m_computeFamily);
            if (!m_hasAmfExtensions && !isGfx && !isComp) {
                continue;
            }
            if (qfs[i].queueCount == 0) {
                continue;
            }
            VkDeviceQueueCreateInfo q{};
            q.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
            q.queueFamilyIndex = i;
            if (isComp) {
                const uint32_t desired = m_hasAmfExtensions ? 3u : 2u;
                q.queueCount = (std::min)(qfs[i].queueCount, desired);
            } else {
                q.queueCount = 1;
            }
            q.pQueuePriorities = m_queuePriorities.data();
            if (attachPriority && isComp) {
                q.pNext = &m_computePriorityInfo;
            }
            m_queueCreateInfos.push_back(q);
        }
    };

    const VkQueueGlobalPriorityKHR priorityLadder[] = {
        VK_QUEUE_GLOBAL_PRIORITY_REALTIME_KHR,
        VK_QUEUE_GLOBAL_PRIORITY_HIGH_KHR,
        VK_QUEUE_GLOBAL_PRIORITY_MEDIUM_KHR,
    };

    vr = VK_ERROR_INITIALIZATION_FAILED;
    if (hasGlobalPriority) {
        for (VkQueueGlobalPriorityKHR prio : priorityLadder) {
            buildQueueInfos(true, prio);
            m_deviceCreateInfo = {};
            m_deviceCreateInfo.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
            m_deviceCreateInfo.pNext = &m_feats2;
            m_deviceCreateInfo.queueCreateInfoCount = static_cast<uint32_t>(m_queueCreateInfos.size());
            m_deviceCreateInfo.pQueueCreateInfos = m_queueCreateInfos.data();
            m_deviceCreateInfo.enabledExtensionCount = static_cast<uint32_t>(m_devExtPtrs.size());
            m_deviceCreateInfo.ppEnabledExtensionNames = m_devExtPtrs.data();
            vr = m_fn.createDevice(m_physDev, &m_deviceCreateInfo, nullptr, &m_device);
            if (vr == VK_SUCCESS) {
                m_computeGlobalPriority = prio;
                break;
            }
        }
    }
    if (vr != VK_SUCCESS) {
        buildQueueInfos(false, VK_QUEUE_GLOBAL_PRIORITY_MEDIUM_KHR);
        m_deviceCreateInfo = {};
        m_deviceCreateInfo.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
        m_deviceCreateInfo.pNext = &m_feats2;
        m_deviceCreateInfo.queueCreateInfoCount = static_cast<uint32_t>(m_queueCreateInfos.size());
        m_deviceCreateInfo.pQueueCreateInfos = m_queueCreateInfos.data();
        m_deviceCreateInfo.enabledExtensionCount = static_cast<uint32_t>(m_devExtPtrs.size());
        m_deviceCreateInfo.ppEnabledExtensionNames = m_devExtPtrs.data();
        vr = m_fn.createDevice(m_physDev, &m_deviceCreateInfo, nullptr, &m_device);
        m_computeGlobalPriority = VK_QUEUE_GLOBAL_PRIORITY_MEDIUM_KHR;
    }
    if (vr != VK_SUCCESS) {
        throw MakeException("VkContext: vkCreateDevice failed (%d)", static_cast<int>(vr));
    }

    LoadDeviceFuncs();

    m_fn.getDeviceQueue(m_device, m_graphicsFamily, 0, &m_graphicsQueue);
    m_renderComputeQueueIndex = 0;
    m_fn.getDeviceQueue(m_device, m_computeFamily, 0, &m_renderComputeQueue);
    if (qfs[m_computeFamily].queueCount >= 2) {
        m_pyrowaveComputeQueueIndex = 1;
        m_fn.getDeviceQueue(m_device, m_computeFamily, 1, &m_pyrowaveComputeQueue);
    } else {
        m_pyrowaveComputeQueueIndex = 0;
        m_pyrowaveComputeQueue = m_renderComputeQueue;
    }
    m_amfComputeQueueIndex
        = (m_hasAmfExtensions && qfs[m_computeFamily].queueCount >= 3) ? 2u : 0u;

    Info(
        "VkContext ready on %s (vendor 0x%04x): compute QF %u (%s, %s priority), "
        "AMF interop %s, distinct PyroWave queue %s\n",
        m_deviceName.c_str(),
        m_vendorId,
        m_computeFamily,
        (m_computeFamily != m_graphicsFamily) ? "async compute" : "shared graphics",
        ComputeGlobalPriorityName(),
        m_hasAmfExtensions ? "enabled" : "off",
        HasDistinctPyrowaveQueue() ? "yes" : "no"
    );
}

VkContext::~VkContext() {
    if (m_device != VK_NULL_HANDLE) {
        m_fn.deviceWaitIdle(m_device);
        m_fn.destroyDevice(m_device, nullptr);
        m_device = VK_NULL_HANDLE;
    }
    if (m_instance != VK_NULL_HANDLE) {
        m_fn.destroyInstance(m_instance, nullptr);
        m_instance = VK_NULL_HANDLE;
    }
#ifdef _WIN32
    if (m_vkModule) {
        FreeLibrary(m_vkModule);
        m_vkModule = nullptr;
    }
#else
    if (m_vkModule) {
        dlclose(m_vkModule);
        m_vkModule = nullptr;
    }
#endif
}

const char* VkContext::ComputeGlobalPriorityName() const {
    switch (m_computeGlobalPriority) {
    case VK_QUEUE_GLOBAL_PRIORITY_REALTIME_KHR:
        return "realtime";
    case VK_QUEUE_GLOBAL_PRIORITY_HIGH_KHR:
        return "high";
    case VK_QUEUE_GLOBAL_PRIORITY_LOW_KHR:
        return "low";
    default:
        return "medium";
    }
}

void VkContext::LoadLoader() {
#ifdef _WIN32
    m_vkModule = LoadLibraryA("vulkan-1.dll");
    if (!m_vkModule) {
        throw MakeException("VkContext: failed to load vulkan-1.dll");
    }
    m_fn.getInstanceProcAddr = reinterpret_cast<PFN_vkGetInstanceProcAddr>(
        GetProcAddress(m_vkModule, "vkGetInstanceProcAddr")
    );
#else
    m_vkModule = dlopen("libvulkan.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!m_vkModule) {
        throw MakeException("VkContext: failed to load libvulkan.so.1");
    }
    m_fn.getInstanceProcAddr
        = reinterpret_cast<PFN_vkGetInstanceProcAddr>(dlsym(m_vkModule, "vkGetInstanceProcAddr"));
#endif
    if (!m_fn.getInstanceProcAddr) {
        throw MakeException("VkContext: vkGetInstanceProcAddr not found");
    }
    loadProc(m_fn.getInstanceProcAddr, nullptr, "vkCreateInstance", m_fn.createInstance);
}

void VkContext::LoadInstanceFuncs() {
    auto g = m_fn.getInstanceProcAddr;
    loadProc(g, m_instance, "vkGetDeviceProcAddr", m_fn.getDeviceProcAddr);
    loadProc(g, m_instance, "vkDestroyInstance", m_fn.destroyInstance);
    loadProc(g, m_instance, "vkEnumeratePhysicalDevices", m_fn.enumeratePhysicalDevices);
    loadProc(g, m_instance, "vkGetPhysicalDeviceProperties", m_fn.getPhysicalDeviceProperties);
    loadProc(g, m_instance, "vkGetPhysicalDeviceProperties2", m_fn.getPhysicalDeviceProperties2);
    loadProc(g, m_instance, "vkGetPhysicalDeviceMemoryProperties", m_fn.getPhysicalDeviceMemoryProperties);
    loadProc(g, m_instance, "vkGetPhysicalDeviceQueueFamilyProperties", m_fn.getPhysicalDeviceQueueFamilyProperties);
    loadProc(g, m_instance, "vkEnumerateDeviceExtensionProperties", m_fn.enumerateDeviceExtensionProperties);
    loadProc(g, m_instance, "vkGetPhysicalDeviceFeatures2", m_fn.getPhysicalDeviceFeatures2);
    loadProc(g, m_instance, "vkCreateDevice", m_fn.createDevice);
}

void VkContext::LoadDeviceFuncs() {
    auto g = m_fn.getDeviceProcAddr;
    loadDevProc(g, m_device, "vkDestroyDevice", m_fn.destroyDevice);
    loadDevProc(g, m_device, "vkGetDeviceQueue", m_fn.getDeviceQueue);
    loadDevProc(g, m_device, "vkDeviceWaitIdle", m_fn.deviceWaitIdle);
    loadDevProc(g, m_device, "vkQueueSubmit", m_fn.queueSubmit);
    loadDevProc(g, m_device, "vkQueueSubmit2", m_fn.queueSubmit2);
    loadDevProc(g, m_device, "vkQueueWaitIdle", m_fn.queueWaitIdle);
    loadDevProc(g, m_device, "vkCreateCommandPool", m_fn.createCommandPool);
    loadDevProc(g, m_device, "vkDestroyCommandPool", m_fn.destroyCommandPool);
    loadDevProc(g, m_device, "vkResetCommandPool", m_fn.resetCommandPool);
    loadDevProc(g, m_device, "vkAllocateCommandBuffers", m_fn.allocateCommandBuffers);
    loadDevProc(g, m_device, "vkFreeCommandBuffers", m_fn.freeCommandBuffers);
    loadDevProc(g, m_device, "vkBeginCommandBuffer", m_fn.beginCommandBuffer);
    loadDevProc(g, m_device, "vkEndCommandBuffer", m_fn.endCommandBuffer);
    loadDevProc(g, m_device, "vkResetCommandBuffer", m_fn.resetCommandBuffer);
    loadDevProc(g, m_device, "vkCmdBindPipeline", m_fn.cmdBindPipeline);
    loadDevProc(g, m_device, "vkCmdPushConstants", m_fn.cmdPushConstants);
    loadDevProc(g, m_device, "vkCmdPushDescriptorSetKHR", m_fn.cmdPushDescriptorSetKHR);
    loadDevProc(g, m_device, "vkCmdDispatch", m_fn.cmdDispatch);
    loadDevProc(g, m_device, "vkCmdPipelineBarrier2", m_fn.cmdPipelineBarrier2);
    loadDevProc(g, m_device, "vkCmdCopyImageToBuffer", m_fn.cmdCopyImageToBuffer);
    loadDevProc(g, m_device, "vkCmdCopyImage", m_fn.cmdCopyImage);
    loadDevProc(g, m_device, "vkCreateShaderModule", m_fn.createShaderModule);
    loadDevProc(g, m_device, "vkDestroyShaderModule", m_fn.destroyShaderModule);
    loadDevProc(g, m_device, "vkCreateDescriptorSetLayout", m_fn.createDescriptorSetLayout);
    loadDevProc(g, m_device, "vkDestroyDescriptorSetLayout", m_fn.destroyDescriptorSetLayout);
    loadDevProc(g, m_device, "vkCreatePipelineLayout", m_fn.createPipelineLayout);
    loadDevProc(g, m_device, "vkDestroyPipelineLayout", m_fn.destroyPipelineLayout);
    loadDevProc(g, m_device, "vkCreateComputePipelines", m_fn.createComputePipelines);
    loadDevProc(g, m_device, "vkDestroyPipeline", m_fn.destroyPipeline);
    loadDevProc(g, m_device, "vkCreateSampler", m_fn.createSampler);
    loadDevProc(g, m_device, "vkDestroySampler", m_fn.destroySampler);
    loadDevProc(g, m_device, "vkCreateImage", m_fn.createImage);
    loadDevProc(g, m_device, "vkDestroyImage", m_fn.destroyImage);
    loadDevProc(g, m_device, "vkGetImageMemoryRequirements", m_fn.getImageMemoryRequirements);
    loadDevProc(g, m_device, "vkCreateImageView", m_fn.createImageView);
    loadDevProc(g, m_device, "vkDestroyImageView", m_fn.destroyImageView);
    loadDevProc(g, m_device, "vkCreateBuffer", m_fn.createBuffer);
    loadDevProc(g, m_device, "vkDestroyBuffer", m_fn.destroyBuffer);
    loadDevProc(g, m_device, "vkGetBufferMemoryRequirements", m_fn.getBufferMemoryRequirements);
    loadDevProc(g, m_device, "vkAllocateMemory", m_fn.allocateMemory);
    loadDevProc(g, m_device, "vkFreeMemory", m_fn.freeMemory);
    loadDevProc(g, m_device, "vkBindImageMemory", m_fn.bindImageMemory);
    loadDevProc(g, m_device, "vkBindBufferMemory", m_fn.bindBufferMemory);
    loadDevProc(g, m_device, "vkMapMemory", m_fn.mapMemory);
    loadDevProc(g, m_device, "vkUnmapMemory", m_fn.unmapMemory);
    loadDevProc(g, m_device, "vkCreateSemaphore", m_fn.createSemaphore);
    loadDevProc(g, m_device, "vkDestroySemaphore", m_fn.destroySemaphore);
    loadDevProc(g, m_device, "vkWaitSemaphores", m_fn.waitSemaphores);
    loadDevProc(g, m_device, "vkSignalSemaphore", m_fn.signalSemaphore);
    loadDevProc(g, m_device, "vkGetSemaphoreCounterValue", m_fn.getSemaphoreCounterValue);
    loadDevProc(g, m_device, "vkCreateFence", m_fn.createFence);
    loadDevProc(g, m_device, "vkDestroyFence", m_fn.destroyFence);
    loadDevProc(g, m_device, "vkWaitForFences", m_fn.waitForFences);
    loadDevProc(g, m_device, "vkResetFences", m_fn.resetFences);
#ifdef _WIN32
    loadDevProc(g, m_device, "vkGetMemoryWin32HandleKHR", m_fn.getMemoryWin32HandleKHR);
    loadDevProc(g, m_device, "vkGetMemoryWin32HandlePropertiesKHR", m_fn.getMemoryWin32HandlePropertiesKHR);
    loadDevProc(g, m_device, "vkImportSemaphoreWin32HandleKHR", m_fn.importSemaphoreWin32HandleKHR);
    loadDevProc(g, m_device, "vkGetSemaphoreWin32HandleKHR", m_fn.getSemaphoreWin32HandleKHR);
#endif
}

void VkContext::QueryAmfRequiredExtensions(std::vector<std::string>& outExts) {
#ifdef _WIN32
    HMODULE amfDll = LoadLibraryW(AMF_DLL_NAME);
    if (!amfDll) {
        return;
    }
    auto initFn = reinterpret_cast<AMFInit_Fn>(GetProcAddress(amfDll, AMF_INIT_FUNCTION_NAME));
    if (initFn) {
        amf::AMFFactory* factory = nullptr;
        if (initFn(AMF_FULL_VERSION, &factory) == AMF_OK && factory) {
            amf::AMFContextPtr ctx;
            if (factory->CreateContext(&ctx) == AMF_OK && ctx) {
                amf::AMFContext1Ptr ctx1(ctx);
                if (ctx1) {
                    amf_size count = 0;
                    if (ctx1->GetVulkanDeviceExtensions(&count, nullptr) == AMF_OK && count > 0) {
                        std::vector<const char*> ptrs(count);
                        if (ctx1->GetVulkanDeviceExtensions(&count, ptrs.data()) == AMF_OK) {
                            for (const char* p : ptrs) {
                                if (p) {
                                    outExts.emplace_back(p);
                                }
                            }
                        }
                    }
                }
                ctx->Terminate();
            }
        }
    }
    FreeLibrary(amfDll);
#else
    (void)outExts;
#endif
}

uint32_t VkContext::FindMemoryType(uint32_t typeBits, VkMemoryPropertyFlags required) const {
    for (uint32_t i = 0; i < m_memProps.memoryTypeCount; ++i) {
        if ((typeBits & (1u << i))
            && (m_memProps.memoryTypes[i].propertyFlags & required) == required) {
            return i;
        }
    }
    throw MakeException("VkContext: no matching Vulkan memory type (bits=0x%x req=0x%x)", typeBits, required);
}

VkImageResource VkContext::CreateImage2D(
    uint32_t width,
    uint32_t height,
    VkFormat format,
    VkFormat sampleFormat,
    VkImageUsageFlags usage,
    bool mutableFormat,
    bool exportWin32Nt
) const {
    VkImageResource res{};
    res.format = format;
    res.sampleFormat = (sampleFormat != VK_FORMAT_UNDEFINED) ? sampleFormat : format;
    res.width = width;
    res.height = height;

    VkImageCreateInfo ici{};
    ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
    if (mutableFormat || res.sampleFormat != res.format) {
        ici.flags |= VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT;
    }
    ici.imageType = VK_IMAGE_TYPE_2D;
    ici.format = format;
    ici.extent = { width, height, 1 };
    ici.mipLevels = 1;
    ici.arrayLayers = 1;
    ici.samples = VK_SAMPLE_COUNT_1_BIT;
    ici.tiling = VK_IMAGE_TILING_OPTIMAL;
    ici.usage = usage;
    ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

#ifdef _WIN32
    VkExternalMemoryImageCreateInfo emici{};
    if (exportWin32Nt) {
        emici.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
        emici.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_WIN32_BIT;
        ici.pNext = &emici;
    }
#else
    (void)exportWin32Nt;
#endif

    VkResult vr = m_fn.createImage(m_device, &ici, nullptr, &res.image);
    if (vr != VK_SUCCESS) {
        throw MakeException("VkContext: vkCreateImage(%ux%u fmt=%d) failed (%d)", width, height, (int)format, (int)vr);
    }

    VkMemoryRequirements req{};
    m_fn.getImageMemoryRequirements(m_device, res.image, &req);
    res.memorySize = req.size;

    VkMemoryAllocateInfo mai{};
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.allocationSize = req.size;
    mai.memoryTypeIndex = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);

    VkMemoryDedicatedAllocateInfo ded{};
    ded.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
    ded.image = res.image;
    mai.pNext = &ded;

#ifdef _WIN32
    VkExportMemoryAllocateInfo emai{};
    if (exportWin32Nt) {
        emai.sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO;
        emai.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_WIN32_BIT;
        emai.pNext = &ded;
        mai.pNext = &emai;
    }
#endif

    vr = m_fn.allocateMemory(m_device, &mai, nullptr, &res.memory);
    if (vr != VK_SUCCESS) {
        DestroyImage(res);
        throw MakeException("VkContext: vkAllocateMemory for image failed (%d)", (int)vr);
    }
    vr = m_fn.bindImageMemory(m_device, res.image, res.memory, 0);
    if (vr != VK_SUCCESS) {
        DestroyImage(res);
        throw MakeException("VkContext: vkBindImageMemory failed (%d)", (int)vr);
    }

    if (usage & VK_IMAGE_USAGE_SAMPLED_BIT) {
        VkImageViewUsageCreateInfo viewUsage{};
        viewUsage.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_USAGE_CREATE_INFO;
        viewUsage.usage = VK_IMAGE_USAGE_SAMPLED_BIT;
        VkImageViewCreateInfo vci{};
        vci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        vci.pNext = &viewUsage;
        vci.image = res.image;
        vci.viewType = VK_IMAGE_VIEW_TYPE_2D;
        vci.format = res.sampleFormat;
        vci.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 };
        vr = m_fn.createImageView(m_device, &vci, nullptr, &res.sampleView);
        if (vr != VK_SUCCESS) {
            DestroyImage(res);
            throw MakeException("VkContext: sample ImageView failed (%d)", (int)vr);
        }
    }

    if (usage & VK_IMAGE_USAGE_STORAGE_BIT) {
        VkImageViewUsageCreateInfo viewUsage{};
        viewUsage.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_USAGE_CREATE_INFO;
        viewUsage.usage = VK_IMAGE_USAGE_STORAGE_BIT | (usage & VK_IMAGE_USAGE_SAMPLED_BIT);
        VkImageViewCreateInfo vci{};
        vci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        vci.pNext = &viewUsage;
        vci.image = res.image;
        vci.viewType = VK_IMAGE_VIEW_TYPE_2D;
        vci.format = res.format;
        vci.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 };
        vr = m_fn.createImageView(m_device, &vci, nullptr, &res.storageView);
        if (vr != VK_SUCCESS) {
            DestroyImage(res);
            throw MakeException("VkContext: storage ImageView failed (%d)", (int)vr);
        }
    }

#ifdef _WIN32
    if (exportWin32Nt && m_fn.getMemoryWin32HandleKHR) {
        VkMemoryGetWin32HandleInfoKHR ghi{};
        ghi.sType = VK_STRUCTURE_TYPE_MEMORY_GET_WIN32_HANDLE_INFO_KHR;
        ghi.memory = res.memory;
        ghi.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_WIN32_BIT;
        vr = m_fn.getMemoryWin32HandleKHR(m_device, &ghi, &res.exportedNtHandle);
        if (vr != VK_SUCCESS) {
            DestroyImage(res);
            throw MakeException("VkContext: vkGetMemoryWin32HandleKHR failed (%d)", (int)vr);
        }
    }
#endif
    return res;
}

void VkContext::DestroyImage(VkImageResource& res) const {
#ifdef _WIN32
    if (res.exportedNtHandle) {
        CloseHandle(res.exportedNtHandle);
        res.exportedNtHandle = nullptr;
    }
#endif
    for (VkImageView v : res.arraySliceViews) {
        if (v != VK_NULL_HANDLE && v != res.sampleView) {
            m_fn.destroyImageView(m_device, v, nullptr);
        }
    }
    res.arraySliceViews.clear();
    if (res.storageView != VK_NULL_HANDLE) {
        m_fn.destroyImageView(m_device, res.storageView, nullptr);
        res.storageView = VK_NULL_HANDLE;
    }
    if (res.sampleView != VK_NULL_HANDLE) {
        m_fn.destroyImageView(m_device, res.sampleView, nullptr);
        res.sampleView = VK_NULL_HANDLE;
    }
    if (res.image != VK_NULL_HANDLE) {
        m_fn.destroyImage(m_device, res.image, nullptr);
        res.image = VK_NULL_HANDLE;
    }
    if (res.memory != VK_NULL_HANDLE) {
        m_fn.freeMemory(m_device, res.memory, nullptr);
        res.memory = VK_NULL_HANDLE;
    }
    res.layout = VK_IMAGE_LAYOUT_UNDEFINED;
}

VkYuvImageResource VkContext::CreateMultiplanarYuvImage(
    uint32_t width, uint32_t height, bool tenBit
) const {
    VkYuvImageResource res{};
    res.width = width;
    res.height = height;
    res.tenBit = tenBit;
    res.format = tenBit ? VK_FORMAT_G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16
                        : VK_FORMAT_G8_B8R8_2PLANE_420_UNORM;

    VkImageCreateInfo ici{};
    ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
    ici.flags = VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT;
    ici.imageType = VK_IMAGE_TYPE_2D;
    ici.format = res.format;
    ici.extent = { width, height, 1 };
    ici.mipLevels = 1;
    ici.arrayLayers = 1;
    ici.samples = VK_SAMPLE_COUNT_1_BIT;
    ici.tiling = VK_IMAGE_TILING_OPTIMAL;
    ici.usage = VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT
        | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;
    ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

    VkResult vr = m_fn.createImage(m_device, &ici, nullptr, &res.image);
    if (vr != VK_SUCCESS) {
        throw MakeException(
            "VkContext: CreateMultiplanarYuvImage(%ux%u %s) failed (%d)",
            width,
            height,
            tenBit ? "P010" : "NV12",
            (int)vr
        );
    }

    VkMemoryRequirements req{};
    m_fn.getImageMemoryRequirements(m_device, res.image, &req);
    res.memorySize = req.size;

    VkMemoryDedicatedAllocateInfo ded{};
    ded.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
    ded.image = res.image;
    VkMemoryAllocateInfo mai{};
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.pNext = &ded;
    mai.allocationSize = req.size;
    mai.memoryTypeIndex = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);

    vr = m_fn.allocateMemory(m_device, &mai, nullptr, &res.memory);
    if (vr != VK_SUCCESS || m_fn.bindImageMemory(m_device, res.image, res.memory, 0) != VK_SUCCESS) {
        DestroyYuvImage(res);
        throw MakeException("VkContext: multiplanar YUV memory alloc/bind failed");
    }

    VkImageViewUsageCreateInfo storageUsage{};
    storageUsage.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_USAGE_CREATE_INFO;
    storageUsage.usage = VK_IMAGE_USAGE_STORAGE_BIT;

    VkImageViewCreateInfo yvci{};
    yvci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
    yvci.pNext = &storageUsage;
    yvci.image = res.image;
    yvci.viewType = VK_IMAGE_VIEW_TYPE_2D;
    yvci.format = tenBit ? VK_FORMAT_R16_UNORM : VK_FORMAT_R8_UNORM;
    yvci.subresourceRange = { VK_IMAGE_ASPECT_PLANE_0_BIT, 0, 1, 0, 1 };
    if (m_fn.createImageView(m_device, &yvci, nullptr, &res.yStorageView) != VK_SUCCESS) {
        DestroyYuvImage(res);
        throw MakeException("VkContext: Y plane storage view failed");
    }

    VkImageViewCreateInfo uvStorageCi = yvci;
    uvStorageCi.format = tenBit ? VK_FORMAT_R16G16_UNORM : VK_FORMAT_R8G8_UNORM;
    uvStorageCi.subresourceRange = { VK_IMAGE_ASPECT_PLANE_1_BIT, 0, 1, 0, 1 };
    if (m_fn.createImageView(m_device, &uvStorageCi, nullptr, &res.uvStorageView) != VK_SUCCESS) {
        DestroyYuvImage(res);
        throw MakeException("VkContext: UV plane storage view failed");
    }

    VkImageViewUsageCreateInfo sampleUsage{};
    sampleUsage.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_USAGE_CREATE_INFO;
    sampleUsage.usage = VK_IMAGE_USAGE_SAMPLED_BIT;
    VkImageViewCreateInfo uvSampleCi = uvStorageCi;
    uvSampleCi.pNext = &sampleUsage;
    if (m_fn.createImageView(m_device, &uvSampleCi, nullptr, &res.uvSampleView) != VK_SUCCESS) {
        DestroyYuvImage(res);
        throw MakeException("VkContext: UV plane sample view failed");
    }

    return res;
}

VkYuvImageResource VkContext::WrapExternalMultiplanarYuvImage(
    VkImage image, uint32_t width, uint32_t height, bool tenBit
) const {
    VkYuvImageResource res{};
    res.image = image;
    res.width = width;
    res.height = height;
    res.tenBit = tenBit;
    res.ownership = VkYuvImageResource::Ownership::External;
    res.format = tenBit ? VK_FORMAT_G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16
                        : VK_FORMAT_G8_B8R8_2PLANE_420_UNORM;

    VkImageViewUsageCreateInfo storageUsage{};
    storageUsage.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_USAGE_CREATE_INFO;
    storageUsage.usage = VK_IMAGE_USAGE_STORAGE_BIT;

    VkImageViewCreateInfo yvci{};
    yvci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
    yvci.pNext = &storageUsage;
    yvci.image = res.image;
    yvci.viewType = VK_IMAGE_VIEW_TYPE_2D;
    yvci.format = tenBit ? VK_FORMAT_R16_UNORM : VK_FORMAT_R8_UNORM;
    yvci.subresourceRange = { VK_IMAGE_ASPECT_PLANE_0_BIT, 0, 1, 0, 1 };
    if (m_fn.createImageView(m_device, &yvci, nullptr, &res.yStorageView) != VK_SUCCESS) {
        DestroyYuvImage(res);
        throw MakeException("VkContext: external Y plane storage view failed");
    }

    VkImageViewCreateInfo uvStorageCi = yvci;
    uvStorageCi.format = tenBit ? VK_FORMAT_R16G16_UNORM : VK_FORMAT_R8G8_UNORM;
    uvStorageCi.subresourceRange = { VK_IMAGE_ASPECT_PLANE_1_BIT, 0, 1, 0, 1 };
    if (m_fn.createImageView(m_device, &uvStorageCi, nullptr, &res.uvStorageView) != VK_SUCCESS) {
        DestroyYuvImage(res);
        throw MakeException("VkContext: external UV plane storage view failed");
    }

    VkImageViewUsageCreateInfo sampleUsage{};
    sampleUsage.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_USAGE_CREATE_INFO;
    sampleUsage.usage = VK_IMAGE_USAGE_SAMPLED_BIT;
    VkImageViewCreateInfo uvSampleCi = uvStorageCi;
    uvSampleCi.pNext = &sampleUsage;
    if (m_fn.createImageView(m_device, &uvSampleCi, nullptr, &res.uvSampleView) != VK_SUCCESS) {
        DestroyYuvImage(res);
        throw MakeException("VkContext: external UV plane sample view failed");
    }

    return res;
}

void VkContext::DestroyYuvImage(VkYuvImageResource& res) const {
    if (res.uvSampleView != VK_NULL_HANDLE) {
        m_fn.destroyImageView(m_device, res.uvSampleView, nullptr);
        res.uvSampleView = VK_NULL_HANDLE;
    }
    if (res.uvStorageView != VK_NULL_HANDLE) {
        m_fn.destroyImageView(m_device, res.uvStorageView, nullptr);
        res.uvStorageView = VK_NULL_HANDLE;
    }
    if (res.yStorageView != VK_NULL_HANDLE) {
        m_fn.destroyImageView(m_device, res.yStorageView, nullptr);
        res.yStorageView = VK_NULL_HANDLE;
    }
    if (res.ownership == VkYuvImageResource::Ownership::Owned) {
        if (res.image != VK_NULL_HANDLE) {
            m_fn.destroyImage(m_device, res.image, nullptr);
        }
        if (res.memory != VK_NULL_HANDLE) {
            m_fn.freeMemory(m_device, res.memory, nullptr);
        }
    }
    res.image = VK_NULL_HANDLE;
    res.memory = VK_NULL_HANDLE;
    res.memorySize = 0;
    res.layout = VK_IMAGE_LAYOUT_UNDEFINED;
}

VkBufferResource VkContext::CreateHostBuffer(VkDeviceSize size, VkBufferUsageFlags usage) const {
    VkBufferResource res{};
    res.size = size;

    VkBufferCreateInfo bci{};
    bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
    bci.size = size;
    bci.usage = usage;
    bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    if (m_fn.createBuffer(m_device, &bci, nullptr, &res.buffer) != VK_SUCCESS) {
        throw MakeException("VkContext: vkCreateBuffer failed");
    }

    VkMemoryRequirements req{};
    m_fn.getBufferMemoryRequirements(m_device, res.buffer, &req);
    VkMemoryAllocateInfo mai{};
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.allocationSize = req.size;
    mai.memoryTypeIndex = FindMemoryType(
        req.memoryTypeBits,
        VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT
    );
    if (m_fn.allocateMemory(m_device, &mai, nullptr, &res.memory) != VK_SUCCESS
        || m_fn.bindBufferMemory(m_device, res.buffer, res.memory, 0) != VK_SUCCESS
        || m_fn.mapMemory(m_device, res.memory, 0, size, 0, &res.mapped) != VK_SUCCESS) {
        DestroyBuffer(res);
        throw MakeException("VkContext: host buffer alloc/bind/map failed");
    }
    return res;
}

void VkContext::DestroyBuffer(VkBufferResource& res) const {
    if (res.mapped && res.memory != VK_NULL_HANDLE) {
        m_fn.unmapMemory(m_device, res.memory);
        res.mapped = nullptr;
    }
    if (res.buffer != VK_NULL_HANDLE) {
        m_fn.destroyBuffer(m_device, res.buffer, nullptr);
        res.buffer = VK_NULL_HANDLE;
    }
    if (res.memory != VK_NULL_HANDLE) {
        m_fn.freeMemory(m_device, res.memory, nullptr);
        res.memory = VK_NULL_HANDLE;
    }
}

VkSemaphore VkContext::CreateTimelineSemaphore(uint64_t initialValue, bool exportWin32) const {
    VkSemaphoreTypeCreateInfo tci{};
    tci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO;
    tci.semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE;
    tci.initialValue = initialValue;

#ifdef _WIN32
    VkExportSemaphoreCreateInfo esci{};
    if (exportWin32) {
        esci.sType = VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO;
        esci.handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D12_FENCE_BIT;
        tci.pNext = &esci;
    }
#else
    (void)exportWin32;
#endif

    VkSemaphoreCreateInfo sci{};
    sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
    sci.pNext = &tci;
    VkSemaphore sem = VK_NULL_HANDLE;
    if (m_fn.createSemaphore(m_device, &sci, nullptr, &sem) != VK_SUCCESS) {
        throw MakeException("VkContext: CreateTimelineSemaphore failed");
    }
    return sem;
}

VkSemaphore VkContext::CreateBinarySemaphore() const {
    VkSemaphoreCreateInfo sci{};
    sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
    VkSemaphore sem = VK_NULL_HANDLE;
    if (m_fn.createSemaphore(m_device, &sci, nullptr, &sem) != VK_SUCCESS) {
        throw MakeException("VkContext: CreateBinarySemaphore failed");
    }
    return sem;
}

#ifdef _WIN32
void VkContext::DxgiToVkFormats(DXGI_FORMAT dxgi, VkFormat& imageFmt, VkFormat& sampleFmt) {
    switch (dxgi) {
    case DXGI_FORMAT_R8G8B8A8_TYPELESS:
    case DXGI_FORMAT_R8G8B8A8_UNORM_SRGB:
        imageFmt = VK_FORMAT_R8G8B8A8_UNORM;
        sampleFmt = VK_FORMAT_R8G8B8A8_SRGB;
        return;
    case DXGI_FORMAT_R8G8B8A8_UNORM:
        imageFmt = VK_FORMAT_R8G8B8A8_UNORM;
        sampleFmt = VK_FORMAT_R8G8B8A8_UNORM;
        return;
    case DXGI_FORMAT_B8G8R8A8_TYPELESS:
    case DXGI_FORMAT_B8G8R8A8_UNORM_SRGB:
    case DXGI_FORMAT_B8G8R8X8_TYPELESS:
    case DXGI_FORMAT_B8G8R8X8_UNORM_SRGB:
        imageFmt = VK_FORMAT_B8G8R8A8_UNORM;
        sampleFmt = VK_FORMAT_B8G8R8A8_SRGB;
        return;
    case DXGI_FORMAT_B8G8R8A8_UNORM:
    case DXGI_FORMAT_B8G8R8X8_UNORM:
        imageFmt = VK_FORMAT_B8G8R8A8_UNORM;
        sampleFmt = VK_FORMAT_B8G8R8A8_UNORM;
        return;
    case DXGI_FORMAT_R16G16B16A16_TYPELESS:
    case DXGI_FORMAT_R16G16B16A16_FLOAT:
        imageFmt = VK_FORMAT_R16G16B16A16_SFLOAT;
        sampleFmt = VK_FORMAT_R16G16B16A16_SFLOAT;
        return;
    case DXGI_FORMAT_R10G10B10A2_TYPELESS:
    case DXGI_FORMAT_R10G10B10A2_UNORM:
        imageFmt = VK_FORMAT_A2B10G10R10_UNORM_PACK32;
        sampleFmt = VK_FORMAT_A2B10G10R10_UNORM_PACK32;
        return;
    default:
        imageFmt = VK_FORMAT_R8G8B8A8_UNORM;
        sampleFmt = VK_FORMAT_R8G8B8A8_SRGB;
        return;
    }
}

VkImageResource VkContext::ImportWin32Image(
    HANDLE handle,
    bool isNtHandle,
    uint32_t width,
    uint32_t height,
    DXGI_FORMAT dxgiFormat,
    VkImageUsageFlags usage,
    uint32_t arrayLayers,
    uint32_t mipLevels
) const {
    VkImageResource res{};
    DxgiToVkFormats(dxgiFormat, res.format, res.sampleFormat);
    res.width = width;
    res.height = height;
    res.arrayLayers = arrayLayers > 0 ? arrayLayers : 1;
    const uint32_t mips = mipLevels > 0 ? mipLevels : 1;

    const VkExternalMemoryHandleTypeFlagBits handleType = isNtHandle
        ? VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_TEXTURE_BIT
        : VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_TEXTURE_KMT_BIT;

    VkExternalMemoryImageCreateInfo emici{};
    emici.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
    emici.handleTypes = handleType;

    VkImageCreateInfo ici{};
    ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
    ici.pNext = &emici;
    if (res.sampleFormat != res.format) {
        ici.flags = VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT;
    }
    ici.imageType = VK_IMAGE_TYPE_2D;
    ici.format = res.format;
    ici.extent = { width, height, 1 };
    ici.mipLevels = mips;
    ici.arrayLayers = res.arrayLayers;
    ici.samples = VK_SAMPLE_COUNT_1_BIT;
    ici.tiling = VK_IMAGE_TILING_OPTIMAL;
    ici.usage = usage;
    ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

    VkResult vr = m_fn.createImage(m_device, &ici, nullptr, &res.image);
    if (vr != VK_SUCCESS) {
        throw MakeException("VkContext: ImportWin32Image vkCreateImage failed (%d)", (int)vr);
    }

    VkMemoryRequirements req{};
    m_fn.getImageMemoryRequirements(m_device, res.image, &req);
    res.memorySize = req.size;

    VkMemoryWin32HandlePropertiesKHR hprops{};
    hprops.sType = VK_STRUCTURE_TYPE_MEMORY_WIN32_HANDLE_PROPERTIES_KHR;
    vr = m_fn.getMemoryWin32HandlePropertiesKHR(m_device, handleType, handle, &hprops);
    if (vr != VK_SUCCESS) {
        DestroyImage(res);
        throw MakeException("VkContext: vkGetMemoryWin32HandlePropertiesKHR failed (%d)", (int)vr);
    }

    const uint32_t typeBits = req.memoryTypeBits & hprops.memoryTypeBits;
    if (typeBits == 0) {
        DestroyImage(res);
        throw MakeException("VkContext: no compatible memory type for imported Win32 image");
    }

    // Vulkan takes ownership of an NT handle on import, so duplicate it first to leave caller's
    // handle intact. KMT handles are global kernel names and must not be duplicated/closed.
    HANDLE importHandle = handle;
    if (isNtHandle) {
        if (!DuplicateHandle(
                GetCurrentProcess(),
                handle,
                GetCurrentProcess(),
                &importHandle,
                0,
                FALSE,
                DUPLICATE_SAME_ACCESS
            )) {
            DestroyImage(res);
            throw MakeException("VkContext: DuplicateHandle failed for NT texture");
        }
    }

    VkMemoryDedicatedAllocateInfo ded{};
    ded.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
    ded.image = res.image;

    VkImportMemoryWin32HandleInfoKHR imp{};
    imp.sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_WIN32_HANDLE_INFO_KHR;
    imp.pNext = &ded;
    imp.handleType = handleType;
    imp.handle = importHandle;

    VkMemoryAllocateInfo mai{};
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.pNext = &imp;
    mai.allocationSize = req.size;
    mai.memoryTypeIndex = FindMemoryType(typeBits, 0);

    vr = m_fn.allocateMemory(m_device, &mai, nullptr, &res.memory);
    if (vr != VK_SUCCESS) {
        if (isNtHandle) {
            CloseHandle(importHandle);
        }
        DestroyImage(res);
        throw MakeException("VkContext: ImportWin32Image vkAllocateMemory failed (%d)", (int)vr);
    }
    vr = m_fn.bindImageMemory(m_device, res.image, res.memory, 0);
    if (vr != VK_SUCCESS) {
        DestroyImage(res);
        throw MakeException("VkContext: ImportWin32Image vkBindImageMemory failed (%d)", (int)vr);
    }

    res.arraySliceViews.resize(res.arrayLayers, VK_NULL_HANDLE);
    for (uint32_t slice = 0; slice < res.arrayLayers; ++slice) {
        VkImageViewCreateInfo vci{};
        vci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        vci.image = res.image;
        vci.viewType = VK_IMAGE_VIEW_TYPE_2D;
        vci.format = res.sampleFormat;
        vci.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, slice, 1 };
        vr = m_fn.createImageView(m_device, &vci, nullptr, &res.arraySliceViews[slice]);
        if (vr != VK_SUCCESS) {
            DestroyImage(res);
            throw MakeException("VkContext: ImportWin32Image vkCreateImageView failed (%d)", (int)vr);
        }
    }
    res.sampleView = res.arraySliceViews[0];

    return res;
}

VkSemaphore VkContext::ImportWin32TimelineSemaphore(HANDLE ntHandle) const {
    HANDLE dup = nullptr;
    if (!DuplicateHandle(
            GetCurrentProcess(), ntHandle, GetCurrentProcess(), &dup, 0, FALSE, DUPLICATE_SAME_ACCESS
        )) {
        throw MakeException("VkContext: DuplicateHandle failed for Win32 fence");
    }

    VkSemaphore sem = CreateTimelineSemaphore(0, false);
    VkImportSemaphoreWin32HandleInfoKHR imp{};
    imp.sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_WIN32_HANDLE_INFO_KHR;
    imp.semaphore = sem;
    imp.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D12_FENCE_BIT;
    imp.handle = dup;
    VkResult vr = m_fn.importSemaphoreWin32HandleKHR(m_device, &imp);
    if (vr != VK_SUCCESS) {
        CloseHandle(dup);
        m_fn.destroySemaphore(m_device, sem, nullptr);
        throw MakeException("VkContext: vkImportSemaphoreWin32HandleKHR failed (%d)", (int)vr);
    }
    return sem;
}

HANDLE VkContext::ExportWin32SemaphoreHandle(VkSemaphore sem) const {
    VkSemaphoreGetWin32HandleInfoKHR ghi{};
    ghi.sType = VK_STRUCTURE_TYPE_SEMAPHORE_GET_WIN32_HANDLE_INFO_KHR;
    ghi.semaphore = sem;
    ghi.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D12_FENCE_BIT;
    HANDLE out = nullptr;
    VkResult vr = m_fn.getSemaphoreWin32HandleKHR(m_device, &ghi, &out);
    if (vr != VK_SUCCESS) {
        throw MakeException("VkContext: vkGetSemaphoreWin32HandleKHR failed (%d)", (int)vr);
    }
    return out;
}
#endif

pyrowave_device VkContext::CreatePyrowaveDevice() {
#ifdef _WIN32
    pyrowave_device_create_queue_info queues[2] = {
        { m_graphicsQueue, m_graphicsFamily, 0 },
        { m_pyrowaveComputeQueue, m_computeFamily, m_pyrowaveComputeQueueIndex },
    };
    const uint32_t queueCount
        = (m_computeFamily != m_graphicsFamily || m_pyrowaveComputeQueueIndex != 0) ? 2u : 1u;

    pyrowave_device_create_info info{};
    info.GetInstanceProcAddr = m_fn.getInstanceProcAddr;
    info.instance = m_instance;
    info.physical_device = m_physDev;
    info.device = m_device;
    info.instance_create_info = &m_instanceCreateInfo;
    info.device_create_info = &m_deviceCreateInfo;
    info.queue_info = queues;
    info.queue_info_count = queueCount;
    info.queue_lock_callback = pyrowaveLockCb;
    info.queue_unlock_callback = pyrowaveUnlockCb;
    info.userdata = this;

    pyrowave_device dev = nullptr;
    const pyrowave_result res = pyrowave_create_device(&info, &dev);
    if (res != PYROWAVE_SUCCESS) {
        Warn("VkContext: pyrowave_create_device(shared VkDevice) failed (%d)\n", (int)res);
        return nullptr;
    }
    return dev;
#else
    return nullptr;
#endif
}

} // namespace balvr::vk
