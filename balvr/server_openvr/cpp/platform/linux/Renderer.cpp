#include "Renderer.hpp"

#include <algorithm>
#include <cmath>
#include <fcntl.h>
#include <optional>
#include <string>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>
#include <vulkan/vulkan_structs.hpp>

namespace balvr::render::detail {

RenderPipeline::RenderPipeline(
    VkContext const& ctx, vk::DescriptorSetLayout& layout, PipelineCreateInfo& pipelineCI
) {
    vk::ShaderModuleCreateInfo shaderCI {
        .codeSize = pipelineCI.shaderData.size(),
        .pCode = reinterpret_cast<u32 const*>(pipelineCI.shaderData.data()),
    };
    shader = ctx.dev.createShaderModule(shaderCI);

    // Every pass shares one push-constant range; shaders that do not declare
    // the block simply ignore it.
    vk::PushConstantRange pushRange {
        .stageFlags = vk::ShaderStageFlagBits::eCompute,
        .offset = 0,
        .size = sizeof(PushConstants),
    };
    vk::PipelineLayoutCreateInfo pipeLayoutCI {
        .setLayoutCount = 1,
        .pSetLayouts = &layout,
        .pushConstantRangeCount = 1,
        .pPushConstantRanges = &pushRange,
    };
    pipeLayout = ctx.dev.createPipelineLayout(pipeLayoutCI);

    vk::SpecializationInfo specInfo {
        .mapEntryCount = static_cast<u32>(pipelineCI.specs.size()),
        .pMapEntries = pipelineCI.specs.data(),
        .dataSize = pipelineCI.specData.size(),
        .pData = pipelineCI.specData.data(),
    };

    vk::PipelineShaderStageCreateInfo stageCI {
        .stage = vk::ShaderStageFlagBits::eCompute,
        .module = shader,
        .pName = "main",
        .pSpecializationInfo = not pipelineCI.specs.empty() ? &specInfo : nullptr,
    };
    vk::ComputePipelineCreateInfo pipeCI {
        .stage = stageCI,
        .layout = pipeLayout,
    };
    auto [result, pipes] = ctx.dev.createComputePipelines({}, pipeCI);

    assert(result == vk::Result::eSuccess);
    pipe = pipes[0];
};

void RenderPipeline::render(
    VkContext const& ctx,
    vk::CommandBuffer cmdBuf,
    vk::ImageView in,
    vk::ImageView out,
    vk::Extent2D outSize,
    void const* pushData,
    u32 pushBytes
) {
    cmdBuf.bindPipeline(vk::PipelineBindPoint::eCompute, pipe);
    cmdBuf.pushConstants(
        pipeLayout, vk::ShaderStageFlagBits::eCompute, 0, pushBytes, pushData
    );

    vk::DescriptorImageInfo descImgInfoIn {
        .imageView = in,
        .imageLayout = vk::ImageLayout::eShaderReadOnlyOptimal,
    };
    vk::DescriptorImageInfo descImgInfoOut {
        .imageView = out,
        .imageLayout = vk::ImageLayout::eGeneral,
    };

    vk::WriteDescriptorSet descWriteSets[2];
    descWriteSets[0] = {
        .dstBinding = 0,
        .descriptorCount = 1,
        .descriptorType = vk::DescriptorType::eCombinedImageSampler,
        .pImageInfo = &descImgInfoIn,
    };
    descWriteSets[1] = {
        .dstBinding = 1,
        .descriptorCount = 1,
        .descriptorType = vk::DescriptorType::eStorageImage,
        .pImageInfo = &descImgInfoOut,
    };
    cmdBuf.pushDescriptorSetKHR(
        vk::PipelineBindPoint::eCompute, pipeLayout, 0, descWriteSets, ctx.dispatch
    );

    cmdBuf.dispatch((outSize.width + 7) / 8, (outSize.height + 7) / 8, 1);
}

void RenderPipeline::destroy(VkContext const& ctx) {
    ctx.dev.destroy(pipe);
    ctx.dev.destroy(pipeLayout);
    ctx.dev.destroy(shader);
}

}

#ifndef DRM_FORMAT_INVALID
#define DRM_FORMAT_INVALID 0
#define fourcc_code(a, b, c, d)                                                                    \
    ((uint32_t)(a) | ((uint32_t)(b) << 8) | ((uint32_t)(c) << 16) | ((uint32_t)(d) << 24))
#define DRM_FORMAT_ARGB8888 fourcc_code('A', 'R', '2', '4')
#define DRM_FORMAT_ABGR8888 fourcc_code('A', 'B', '2', '4')
#define fourcc_mod_code(vendor, val) ((((uint64_t)vendor) << 56) | ((val) & 0x00ffffffffffffffULL))
#define DRM_FORMAT_MOD_INVALID fourcc_mod_code(0, ((1ULL << 56) - 1))
#define DRM_FORMAT_MOD_LINEAR fourcc_mod_code(0, 0)
#define DRM_FORMAT_MOD_VENDOR_AMD 0x02
#define AMD_FMT_MOD_DCC_SHIFT 13
#define AMD_FMT_MOD_DCC_MASK 0x1
#define IS_AMD_FMT_MOD(val) (((val) >> 56) == DRM_FORMAT_MOD_VENDOR_AMD)
#define AMD_FMT_MOD_GET(field, value)                                                              \
    (((value) >> AMD_FMT_MOD_##field##_SHIFT) & AMD_FMT_MOD_##field##_MASK)
#endif

static bool filter_modifier(uint64_t modifier) {
    if (IS_AMD_FMT_MOD(modifier)) {
        // DCC not supported as encode input
        if (AMD_FMT_MOD_GET(DCC, modifier)) {
            return false;
        }
    }
    return true;
}

#ifndef DRM_FORMAT_XRGB2101010
#define DRM_FORMAT_XRGB2101010 0x30335258u
#endif

static u32 to_drm_format(vk::Format format) {
    switch (format) {
    case vk::Format::eB8G8R8A8Unorm:
        return DRM_FORMAT_ARGB8888;
    case vk::Format::eR8G8B8A8Unorm:
        return DRM_FORMAT_ABGR8888;
    case vk::Format::eA2R10G10B10UnormPack32:
        return DRM_FORMAT_XRGB2101010;
    default:
        // assert(false);
        return DRM_FORMAT_INVALID;
    }
}

using namespace balvr;
using namespace balvr::render;

void PcOverlayTexture::destroy(VkContext const& ctx) {
    if (stagingMapped != nullptr && stagingMem) {
        ctx.dev.unmapMemory(stagingMem);
        stagingMapped = nullptr;
    }
    if (stagingBuf) {
        ctx.dev.destroy(stagingBuf);
        stagingBuf = VK_NULL_HANDLE;
    }
    if (stagingMem) {
        ctx.dev.free(stagingMem);
        stagingMem = VK_NULL_HANDLE;
    }
    if (gpuImage.image) {
        gpuImage.destroy(ctx);
        gpuImage = {};
    }
    for (auto& dbImg : dmabufImages) {
        if (dbImg.image) {
            dbImg.destroy(ctx);
            dbImg = {};
        }
    }
    // Unmap SHM after vkFreeMemory so VK_EXT_external_memory_host stays valid until freed.
    if (shmPtr != nullptr && shmPtr != MAP_FAILED) {
        munmap(shmPtr, shmLen);
        shmPtr = nullptr;
        shmLen = 0;
    }
    isDmabuf = false;
    activeDmabufIdx = 0;
    zeroCopyHostPtr = false;
    uploadedOnce = false;
    lastSeq = 0;
}

static int requestDmabufFd(u32 pid, u32 slot, u32 bufIdx) {
    int const sock = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (sock < 0) {
        return -1;
    }
    struct sockaddr_un addr {};
    addr.sun_family = AF_UNIX;
    std::string const path = "/tmp/balvr_pc_dmabuf_" + std::to_string(pid) + ".sock";
    if (path.size() >= sizeof(addr.sun_path)) {
        close(sock);
        return -1;
    }
    memcpy(addr.sun_path, path.c_str(), path.size() + 1);
    if (connect(sock, reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr)) != 0) {
        close(sock);
        return -1;
    }
    u32 const req[2] = { slot, bufIdx };
    if (send(sock, req, sizeof(req), MSG_NOSIGNAL) != static_cast<ssize_t>(sizeof(req))) {
        close(sock);
        return -1;
    }
    char status = 0;
    struct iovec iov {
        .iov_base = &status,
        .iov_len = 1,
    };
    union {
        char buf[CMSG_SPACE(sizeof(int))];
        struct cmsghdr align;
    } cmsgBuf {};
    struct msghdr msg {};
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsgBuf.buf;
    msg.msg_controllen = sizeof(cmsgBuf.buf);
    ssize_t const n = recvmsg(sock, &msg, MSG_CMSG_CLOEXEC);
    close(sock);
    if (n <= 0 || status != 'K') {
        return -1;
    }
    for (struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg); cmsg != nullptr;
         cmsg = CMSG_NXTHDR(&msg, cmsg)) {
        if (cmsg->cmsg_level == SOL_SOCKET && cmsg->cmsg_type == SCM_RIGHTS) {
            int fd = -1;
            memcpy(&fd, CMSG_DATA(cmsg), sizeof(fd));
            return fd;
        }
    }
    return -1;
}

u32 memoryTypeIndex(VkContext const& ctx, vk::MemoryPropertyFlags properties, u32 typeBits);

static Image importDmabufOverlayImage(
    VkContext const& ctx, int fd, u32 w, u32 h, u32 stride, u32 offset, u64 modifier
) {
    vk::SubresourceLayout planeLayout {
        .offset = offset,
        .size = 0,
        .rowPitch = stride,
        .arrayPitch = 0,
        .depthPitch = 0,
    };
    vk::ImageDrmFormatModifierExplicitCreateInfoEXT modCI {
        .drmFormatModifier = modifier,
        .drmFormatModifierPlaneCount = 1,
        .pPlaneLayouts = &planeLayout,
    };
    vk::ExternalMemoryImageCreateInfo extMemCI {
        .pNext = &modCI,
        .handleTypes = vk::ExternalMemoryHandleTypeFlagBits::eDmaBufEXT,
    };
    vk::ImageCreateInfo imgCI {
        .pNext = &extMemCI,
        .imageType = vk::ImageType::e2D,
        .format = vk::Format::eR8G8B8A8Unorm,
        .extent = { .width = w, .height = h, .depth = 1 },
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = vk::SampleCountFlagBits::e1,
        .tiling = vk::ImageTiling::eDrmFormatModifierEXT,
        .usage = vk::ImageUsageFlagBits::eSampled,
        .sharingMode = vk::SharingMode::eExclusive,
        .initialLayout = vk::ImageLayout::eUndefined,
    };

    Image img {};
    try {
        img.image = ctx.dev.createImage(imgCI);
        img.layout = vk::ImageLayout::eUndefined;

        vk::MemoryRequirements2 memReqs {};
        vk::ImageMemoryRequirementsInfo2 memReqInfo { .image = img.image };
        ctx.dev.getImageMemoryRequirements2(&memReqInfo, &memReqs);

        auto const fdProps = ctx.dev.getMemoryFdPropertiesKHR(
            vk::ExternalMemoryHandleTypeFlagBits::eDmaBufEXT, fd, ctx.dispatch
        );
        u32 const combinedBits
            = memReqs.memoryRequirements.memoryTypeBits & fdProps.memoryTypeBits;
        if (combinedBits == 0) {
            throw std::runtime_error("no compatible memory type for dmabuf overlay");
        }

        vk::ImportMemoryFdInfoKHR importInfo {
            .handleType = vk::ExternalMemoryHandleTypeFlagBits::eDmaBufEXT,
            .fd = fd,
        };
        vk::MemoryDedicatedAllocateInfo dedInfo {
            .pNext = &importInfo,
            .image = img.image,
        };
        vk::MemoryAllocateInfo allocInfo {
            .pNext = &dedInfo,
            .allocationSize = memReqs.memoryRequirements.size,
            .memoryTypeIndex
            = memoryTypeIndex(ctx, vk::MemoryPropertyFlags {}, combinedBits),
        };
        img.memory = ctx.dev.allocateMemory(allocInfo);
        fd = -1; // Vulkan now owns fd

        vk::BindImageMemoryInfo bindInfo {
            .image = img.image,
            .memory = img.memory,
            .memoryOffset = 0,
        };
        ctx.dev.bindImageMemory2(bindInfo);

        vk::ImageViewCreateInfo viewCI {
            .image = img.image,
            .viewType = vk::ImageViewType::e2D,
            .format = vk::Format::eR8G8B8A8Unorm,
            .subresourceRange {
                .aspectMask = vk::ImageAspectFlagBits::eColor,
                .baseMipLevel = 0,
                .levelCount = 1,
                .baseArrayLayer = 0,
                .layerCount = 1,
            },
        };
        img.view = ctx.dev.createImageView(viewCI);
        return img;
    } catch (...) {
        if (fd >= 0) {
            close(fd);
        }
        if (img.view) {
            ctx.dev.destroy(img.view);
        }
        if (img.image) {
            ctx.dev.destroy(img.image);
        }
        if (img.memory) {
            ctx.dev.free(img.memory);
        }
        throw;
    }
}

static void quatRotate(float const q[4], float const v[3], float out[3]) {
    float const tx = 2.f * (q[1] * v[2] - q[2] * v[1]);
    float const ty = 2.f * (q[2] * v[0] - q[0] * v[2]);
    float const tz = 2.f * (q[0] * v[1] - q[1] * v[0]);
    out[0] = v[0] + q[3] * tx + (q[1] * tz - q[2] * ty);
    out[1] = v[1] + q[3] * ty + (q[2] * tx - q[0] * tz);
    out[2] = v[2] + q[3] * tz + (q[0] * ty - q[1] * tx);
}

u32 memoryTypeIndex(VkContext const& ctx, vk::MemoryPropertyFlags properties, u32 typeBits) {
    auto prop = ctx.physDev.getMemoryProperties();
    for (u32 i = 0; i < prop.memoryTypeCount; ++i) {
        if ((prop.memoryTypes[i].propertyFlags & properties) == properties && typeBits & (1 << i)) {
            return i;
        }
    }
    throw std::runtime_error("No matching memoryTypeIndex found");
}

// Create or import Image, depending on whether an fd is passed. viewFormat
// overrides the view's format; the image must be MUTABLE_FORMAT for that to
// be legal when it differs from imageCI.format.
inline Image createImage(
    VkContext const& ctx,
    vk::ImageCreateInfo imageCI,
    std::optional<int> fd = std::nullopt,
    std::optional<vk::Format> viewFormat = std::nullopt
) {
    vk::ExternalMemoryImageCreateInfo extMemImgCI {
        .handleTypes = vk::ExternalMemoryHandleTypeFlagBits::eOpaqueFd,
    };
    if (fd.has_value()) {
        extMemImgCI.pNext = imageCI.pNext;
        imageCI.pNext = &extMemImgCI;
    }

    Image img {
        .image = ctx.dev.createImage(imageCI),
        .layout = imageCI.initialLayout,
    };

    vk::MemoryDedicatedRequirements dedicatedReqs {};
    vk::MemoryRequirements2 memReqs {
        .pNext = &dedicatedReqs,
    };
    vk::ImageMemoryRequirementsInfo2 memReqInfo {
        .image = img.image,
    };
    ctx.dev.getImageMemoryRequirements2(&memReqInfo, &memReqs);

    vk::ImportMemoryFdInfoKHR importMemInfo {
        .handleType = vk::ExternalMemoryHandleTypeFlagBits::eOpaqueFd,
        .fd = fd.value_or(-1),
    };
    vk::MemoryDedicatedAllocateInfo memDedicatedInfo {
        .pNext = fd.has_value() ? &importMemInfo : nullptr,
        .image = img.image,
    };
    vk::MemoryAllocateInfo memAllocInfo {
        .pNext = &memDedicatedInfo,
        .allocationSize = memReqs.memoryRequirements.size,
        .memoryTypeIndex = memoryTypeIndex(
            ctx, vk::MemoryPropertyFlagBits::eDeviceLocal, memReqs.memoryRequirements.memoryTypeBits
        ),
    };
    img.memory = ctx.dev.allocateMemory(memAllocInfo);

    vk::BindImageMemoryInfo bindImgInfo {
        .image = img.image,
        .memory = img.memory,
        .memoryOffset = 0,
    };
    ctx.dev.bindImageMemory2(bindImgInfo);

    vk::ImageViewCreateInfo imgViewCI {
        .image = img.image,
        .viewType = vk::ImageViewType::e2D,
        .format = viewFormat.value_or(imageCI.format),
        .components {
            .r = vk::ComponentSwizzle::eIdentity,
            .g = vk::ComponentSwizzle::eIdentity,
            .b = vk::ComponentSwizzle::eIdentity,
            .a = vk::ComponentSwizzle::eIdentity,
        },
        .subresourceRange {
            .aspectMask = vk::ImageAspectFlagBits::eColor,
            .baseMipLevel = 0,
            .levelCount = imageCI.mipLevels,
            .baseArrayLayer = 0,
            .layerCount = imageCI.arrayLayers,
        },
    };
    img.view = ctx.dev.createImageView(imgViewCI);

    return img;
}

Output createOutputImage(
    VkContext const& ctx, vk::Extent2D extent, vk::Format format, HandleType handleType
) {
    Image img;
    Output out;

    vk::ImageCreateInfo imgCI {
        .imageType = vk::ImageType::e2D,
        .format = format,
        .extent = {
            .width = extent.width,
            .height = extent.height,
            .depth = 1,
        },
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = vk::SampleCountFlagBits::e1,
        .usage = vk::ImageUsageFlagBits::eStorage | vk::ImageUsageFlagBits::eSampled
            | vk::ImageUsageFlagBits::eTransferDst,
        .sharingMode = vk::SharingMode::eExclusive,
        .initialLayout = vk::ImageLayout::eUndefined,
    };

    img.layout = imgCI.initialLayout;

    vk::ExternalMemoryImageCreateInfo extImgCI {};

    // Lifetime
    std::vector<uint64_t> imageModifiers;

    // TODO: Actually import this
    bool haveDmaBuf = true;
    bool haveDrmModifiers = true;
    std::vector<vk::DrmFormatModifierPropertiesEXT> modProps;

    if (haveDrmModifiers && handleType == HandleType::DmaBuf) {
        imgCI.tiling = vk::ImageTiling::eDrmFormatModifierEXT;

        vk::DrmFormatModifierPropertiesListEXT modPropList {};
        vk::FormatProperties2 formatProps {
            .pNext = &modPropList,
        };
        ctx.physDev.getFormatProperties2(imgCI.format, &formatProps);

        modProps.resize(modPropList.drmFormatModifierCount);
        modPropList.pDrmFormatModifierProperties = modProps.data();
        ctx.physDev.getFormatProperties2(imgCI.format, &formatProps);

        for (auto& prop : modProps) {
            if (!filter_modifier(prop.drmFormatModifier)) {
                continue;
            }

            vk::PhysicalDeviceImageDrmFormatModifierInfoEXT modInfo {
                .drmFormatModifier = prop.drmFormatModifier,
                .sharingMode = imgCI.sharingMode,
                .queueFamilyIndexCount = imgCI.queueFamilyIndexCount,
                .pQueueFamilyIndices = imgCI.pQueueFamilyIndices,
            };
            vk::PhysicalDeviceImageFormatInfo2 formatInfo {
                .pNext = &modInfo,
                .format = imgCI.format,
                .type = imgCI.imageType,
                .tiling = imgCI.tiling,
                .usage = imgCI.usage,
                .flags = imgCI.flags,
            };
            vk::ImageFormatProperties2 imgFormatProps {
                .pNext = nullptr,
            };
            auto result = ctx.physDev.getImageFormatProperties2(&formatInfo, &imgFormatProps);
            if (result == vk::Result::eSuccess)
                imageModifiers.push_back(prop.drmFormatModifier);
        }

        extImgCI.handleTypes = vk::ExternalMemoryHandleTypeFlagBits::eDmaBufEXT;

        vk::ImageDrmFormatModifierListCreateInfoEXT modListCI {
            .pNext = &extImgCI,
            .drmFormatModifierCount = static_cast<u32>(imageModifiers.size()),
            .pDrmFormatModifiers = imageModifiers.data(),
        };

        imgCI.pNext = &modListCI;

        img.image = ctx.dev.createImage(imgCI);
    } else if (haveDmaBuf && handleType == HandleType::DmaBuf) {
        extImgCI.handleTypes = vk::ExternalMemoryHandleTypeFlagBits::eDmaBufEXT;
        imgCI.pNext = &extImgCI;
        imgCI.tiling = vk::ImageTiling::eLinear;

        img.image = ctx.dev.createImage(imgCI);
    } else if (handleType == HandleType::OpaqueFd) {
        extImgCI.handleTypes = vk::ExternalMemoryHandleTypeFlagBits::eOpaqueFd;
        imgCI.pNext = &extImgCI;
        imgCI.tiling = vk::ImageTiling::eOptimal;

        img.image = ctx.dev.createImage(imgCI);
    } else if (handleType == HandleType::None) {
        imgCI.tiling = vk::ImageTiling::eOptimal;

        img.image = ctx.dev.createImage(imgCI);
    }

    vk::MemoryDedicatedRequirements dedicatedReqs {};
    vk::MemoryRequirements2 memReqs {
        .pNext = &dedicatedReqs,
    };

    vk::ImageMemoryRequirementsInfo2 memReqInfo {
        .image = img.image,
    };
    ctx.dev.getImageMemoryRequirements2(&memReqInfo, &memReqs);

    vk::MemoryDedicatedAllocateInfo memDedicatedInfo {
        .image = img.image,
    };
    vk::ExportMemoryAllocateInfo memExportInfo {
        .handleTypes = extImgCI.handleTypes,
    };
    if (handleType != HandleType::None)
        memDedicatedInfo.pNext = &memExportInfo;

    vk::MemoryAllocateInfo memAllocInfo {
        .pNext = &memDedicatedInfo,
        .allocationSize = memReqs.memoryRequirements.size,
        .memoryTypeIndex = memoryTypeIndex(
            ctx, vk::MemoryPropertyFlagBits::eDeviceLocal, memReqs.memoryRequirements.memoryTypeBits
        ),
    };
    img.memory = ctx.dev.allocateMemory(memAllocInfo);

    vk::BindImageMemoryInfo bindImgInfo {
        .image = img.image,
        .memory = img.memory,
        .memoryOffset = 0,
    };
    ctx.dev.bindImageMemory2(bindImgInfo);

    // Only the dma-buf export produces a DRM descriptor; the opaque-fd path
    // leaves out.drm zeroed.
    if (handleType == HandleType::DmaBuf) {
        vk::MemoryGetFdInfoKHR memFdInfo {
            .memory = img.memory,
            .handleType = vk::ExternalMemoryHandleTypeFlagBits::eDmaBufEXT,
        };
        out.drm.fd = ctx.dev.getMemoryFdKHR(memFdInfo, ctx.dispatch);

        if (haveDrmModifiers) {
            auto imgDrmProps
                = ctx.dev.getImageDrmFormatModifierPropertiesEXT(img.image, ctx.dispatch);

            out.drm.modifier = imgDrmProps.drmFormatModifier;
            for (auto prop : modProps) {
                if (prop.drmFormatModifier == out.drm.modifier)
                    out.drm.planes = prop.drmFormatModifierPlaneCount;
            }
        } else {
            out.drm.modifier = DRM_FORMAT_MOD_INVALID;
            out.drm.planes = 1;
        }

        for (u32 i = 0; i < out.drm.planes; ++i) {
            vk::ImageSubresource subresource {
                .aspectMask = static_cast<vk::ImageAspectFlags>(
                    haveDrmModifiers ? VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT << i
                                     : VK_IMAGE_ASPECT_COLOR_BIT
                ),
            };
            auto layout = ctx.dev.getImageSubresourceLayout(img.image, subresource);
            out.drm.strides[i] = layout.rowPitch;
            out.drm.offsets[i] = layout.offset;
        }

        out.drm.format = to_drm_format(imgCI.format);
    }

    vk::ImageViewCreateInfo imgViewCI {
        .image = img.image,
        .viewType = vk::ImageViewType::e2D,
        .format = imgCI.format,
        .components {
            .r = vk::ComponentSwizzle::eIdentity,
            .g = vk::ComponentSwizzle::eIdentity,
            .b = vk::ComponentSwizzle::eIdentity,
            .a = vk::ComponentSwizzle::eIdentity,
        },
        .subresourceRange {
            .aspectMask = vk::ImageAspectFlagBits::eColor,
            .baseMipLevel = 0,
            .levelCount = imgCI.mipLevels,
            .baseArrayLayer = 0,
            .layerCount = imgCI.arrayLayers,
        },
    };
    img.view = ctx.dev.createImageView(imgViewCI);

    // out.semaphore = ctx.dev.createSemaphore({});

    out.imageCI = imgCI;
    out.size = memReqs.memoryRequirements.size;
    out.image = img;

    return out;
}

namespace balvr::render {

Renderer::Renderer(
    VkContext const& vkCtx,
    RendererCreateInfo const& createInfo,
    std::vector<PipelineCreateInfo> pipeCIs
) {
    eyeExtent = createInfo.inputEyeExtent;
    outExtent = createInfo.outputExtent;

    // The import must match how SteamVR created the image: its real format
    // and MUTABLE_FORMAT (passed in CreateSwapTextureSet), and no format list
    // since SteamVR's image has none. A list could let the driver choose a
    // different memory layout (e.g. compression) than the exporter did.
    // MUTABLE_FORMAT is what makes the UNORM view of an sRGB image legal.
    vk::Format inputFormat = createInfo.format;
    vk::Format unormFormat = createInfo.format;
    if (inputFormat == vk::Format::eR8G8B8A8Srgb)
        unormFormat = vk::Format::eR8G8B8A8Unorm;

    if (inputFormat == vk::Format::eB8G8R8A8Srgb)
        unormFormat = vk::Format::eB8G8R8A8Unorm;

    // TODO: Only put the usage flags for the images that need to have them
    vk::ImageCreateInfo inputImgCI {
        .flags = vk::ImageCreateFlagBits::eMutableFormat,
        .imageType = vk::ImageType::e2D,
        .format = inputFormat,

        .extent = {
            .width = eyeExtent.width,
            .height = eyeExtent.height,
            .depth = 1,
        },

        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = vk::SampleCountFlagBits::e1,
        .usage = vk::ImageUsageFlagBits::eTransferSrc
            | vk::ImageUsageFlagBits::eInputAttachment | vk::ImageUsageFlagBits::eSampled,
        .sharingMode = vk::SharingMode::eExclusive,
        .initialLayout = vk::ImageLayout::eUndefined,
    };

    for (int i = 0; i < ImageCount; ++i) {
        inputImages[i] = createImage(vkCtx, inputImgCI, createInfo.inputImgFds[i], unormFormat);
    }

    // Everything downstream is UNORM regardless of the input format: the
    // copy moves raw bytes, the shaders imageStore through rgba8, and the
    // encoder consumes raw bytes with no notion of sRGB.
    auto stagingImgCI = inputImgCI;
    stagingImgCI.flags = {};
    stagingImgCI.format = unormFormat;
    stagingFormat = unormFormat;
    stagingImgCI.extent.width = eyeExtent.width * 2;
    stagingImgCI.usage = inputImgCI.usage | vk::ImageUsageFlagBits::eTransferDst
        | vk::ImageUsageFlagBits::eStorage;

    // Only allocate stagingImgs[1] when there are multiple compute passes (non-foveated color
    // correction + quad/ffr); with foveation enabled, color is fused into ffr.comp so skipping
    // stagingImgs[1] saves ~52 MB of VRAM on 8 GB GPUs.
    usize const neededStaging = (pipeCIs.size() > 1) ? StagingImgCount : 1;
    for (usize i = 0; i < neededStaging; ++i) {
        stagingImgs[i] = createImage(vkCtx, stagingImgCI);
    }

    // VAAPI imports through DRM-PRIME and wants a dma-buf; NvEnc imports
    // through CUDA interop and wants an opaque fd.
    perEyeOutputs = createInfo.perEyeOutputs;
    bool can10Bit = createInfo.use10BitOutput
        && vkCtx.meta.feats.features.shaderStorageImageWriteWithoutFormat;
    if (can10Bit) {
        auto const fmtProps
            = vkCtx.physDev.getFormatProperties(vk::Format::eA2R10G10B10UnormPack32);
        can10Bit = static_cast<bool>(
            fmtProps.optimalTilingFeatures & vk::FormatFeatureFlagBits::eStorageImage
        );
    }
    auto const outputFormat
        = can10Bit ? vk::Format::eA2R10G10B10UnormPack32 : stagingImgCI.format;
    auto const outputHandleType
        = vkCtx.meta.vendor == Vendor::Nvidia ? HandleType::OpaqueFd : HandleType::DmaBuf;
    if (perEyeOutputs) {
        auto sbsImgCI = stagingImgCI;
        sbsImgCI.format = outputFormat;
        sbsImgCI.extent.width = createInfo.outputExtent.width;
        sbsImgCI.extent.height = createInfo.outputExtent.height;
        sbsImgCI.usage = vk::ImageUsageFlagBits::eStorage | vk::ImageUsageFlagBits::eTransferSrc;
        sbsOutput = createImage(vkCtx, sbsImgCI);

        vk::Extent2D const perEyeExtent {
            .width = createInfo.outputExtent.width / 2,
            .height = createInfo.outputExtent.height,
        };
        for (u32 e = 0; e < 2; ++e) {
            eyeOutputs[e]
                = createOutputImage(vkCtx, perEyeExtent, outputFormat, outputHandleType);
        }

        if (createInfo.fovealInsetSize > 0) {
            fovealInsetSize = createInfo.fovealInsetSize;
            vk::Extent2D const insetExtent {
                .width = fovealInsetSize * 2,
                .height = fovealInsetSize,
            };
            insetOutput = createOutputImage(
                vkCtx, insetExtent, outputFormat, HandleType::DmaBuf
            );
        }
    } else {
        output = createOutputImage(
            vkCtx, createInfo.outputExtent, outputFormat, outputHandleType
        );
    }

    vk::QueryPoolCreateInfo poolCI {
        .queryType = vk::QueryType::eTimestamp,
        .queryCount = 2,
    };
    timestampPool = vkCtx.dev.createQueryPool(poolCI);

    vk::CommandPoolCreateInfo cmdPoolCI {
        .flags = vk::CommandPoolCreateFlagBits::eResetCommandBuffer,
        .queueFamilyIndex = vkCtx.meta.queueFamily,
    };
    cmdPool = vkCtx.dev.createCommandPool(cmdPoolCI);

    vk::CommandBufferAllocateInfo cmdBufAllocInfo {
        .commandPool = cmdPool,
        .level = vk::CommandBufferLevel::ePrimary,
        .commandBufferCount = 1,
    };
    cmdBuf = vkCtx.dev.allocateCommandBuffers(cmdBufAllocInfo)[0];

    vk::SamplerCreateInfo samplerCI {
        .magFilter = vk::Filter::eLinear,
        .minFilter = vk::Filter::eLinear,
        .mipmapMode = vk::SamplerMipmapMode::eLinear,
        .addressModeU = vk::SamplerAddressMode::eRepeat,
        .addressModeV = vk::SamplerAddressMode::eRepeat,
        .addressModeW = vk::SamplerAddressMode::eRepeat,

        .anisotropyEnable = false,
        .maxAnisotropy = 1.f,

        .borderColor = vk::BorderColor::eFloatTransparentBlack,
    };
    sampler = vkCtx.dev.createSampler(samplerCI);

    vk::DescriptorSetLayoutBinding descBindings[2];
    descBindings[0] = {
        .binding = 0,
        .descriptorType = vk::DescriptorType::eCombinedImageSampler,
        .descriptorCount = 1,
        .stageFlags = vk::ShaderStageFlagBits::eCompute,
        .pImmutableSamplers = &sampler,
    };
    descBindings[1] = {
        .binding = 1,
        .descriptorType = vk::DescriptorType::eStorageImage,
        .descriptorCount = 1,
        .stageFlags = vk::ShaderStageFlagBits::eCompute,
    };

    vk::DescriptorSetLayoutCreateInfo descLayoutCI {
        .flags = vk::DescriptorSetLayoutCreateFlagBits::ePushDescriptorKHR,
        .bindingCount = 2,
        .pBindings = descBindings,
    };
    descLayout = vkCtx.dev.createDescriptorSetLayout(descLayoutCI);

    pipes.reserve(pipeCIs.size());
    for (auto& pipeCI : pipeCIs) {
        pipes.emplace_back(vkCtx, descLayout, pipeCI);
    }

    if (OVERLAY_PANEL_SHADER_COMP_SPV_PTR && OVERLAY_PANEL_SHADER_COMP_SPV_LEN > 0) {
        PipelineCreateInfo ovlCI {
            .shaderData = std::vector(
                OVERLAY_PANEL_SHADER_COMP_SPV_PTR,
                OVERLAY_PANEL_SHADER_COMP_SPV_PTR + OVERLAY_PANEL_SHADER_COMP_SPV_LEN
            ),
        };
        overlayPipe.emplace(vkCtx, descLayout, ovlCI);
    }
    if (EYE_BLIT_SHADER_COMP_SPV_PTR && EYE_BLIT_SHADER_COMP_SPV_LEN > 0) {
        PipelineCreateInfo blitCI {
            .shaderData = std::vector(
                EYE_BLIT_SHADER_COMP_SPV_PTR,
                EYE_BLIT_SHADER_COMP_SPV_PTR + EYE_BLIT_SHADER_COMP_SPV_LEN
            ),
        };
        eyeBlitPipe.emplace(vkCtx, descLayout, blitCI);
    }

    vk::SemaphoreTypeCreateInfo timelineCI {
        .semaphoreType = vk::SemaphoreType::eTimeline,
        .initialValue = 0,
    };
    vk::SemaphoreCreateInfo semCI {
        .pNext = &timelineCI,
    };
    // renderFinishedSem = vkCtx.dev.createSemaphore(semCI);

    fence = vkCtx.dev.createFence({});
}

void Renderer::render(VkContext& vkCtx, u32 leftIdx, u32 rightIdx, int const waitFds[2]) {
    renderInternal(vkCtx, leftIdx, rightIdx, waitFds, false);
}

void Renderer::recompositeOverlays(VkContext& vkCtx) {
    renderInternal(vkCtx, 0, 0, nullptr, true);
}

void Renderer::renderInternal(
    VkContext& vkCtx, u32 leftIdx, u32 rightIdx, int const waitFds[2], bool isRecomposite
) {
    if (isRecomposite && (!hasBaseVrScene || !baseVrSceneImg.image)) {
        return;
    }

    // Import the input writers' sync files as temporary binary semaphores;
    // the submission below waits on them at the transfer stage, so the eye
    // copies start exactly when the writes complete.
    vk::Semaphore importedSems[2] = {};
    u32 importedCount = 0;
    if (!isRecomposite && waitFds != nullptr) {
        for (int e = 0; e < 2; ++e) {
            if (waitFds[e] < 0) {
                continue;
            }
            vk::Semaphore sem = vkCtx.dev.createSemaphore({});
            vk::ImportSemaphoreFdInfoKHR importInfo {
                .semaphore = sem,
                .flags = vk::SemaphoreImportFlagBits::eTemporary,
                .handleType = vk::ExternalSemaphoreHandleTypeFlagBits::eSyncFd,
                .fd = waitFds[e],
            };
            if (vkCtx.dev.importSemaphoreFdKHR(&importInfo, vkCtx.dispatch)
                == vk::Result::eSuccess) {
                importedSems[importedCount++] = sem;
            } else {
                vkCtx.dev.destroy(sem);
                close(waitFds[e]);
            }
        }
    }

    vk::CommandBufferBeginInfo beginInfo {};
    cmdBuf.begin(beginInfo);

    cmdBuf.resetQueryPool(timestampPool, 0, 2);
    cmdBuf.writeTimestamp(vk::PipelineStageFlagBits::eTopOfPipe, timestampPool, 0);

    auto flushBarriers = [&](std::vector<vk::ImageMemoryBarrier>& barriers,
                             vk::PipelineStageFlags srcStage,
                             vk::PipelineStageFlags dstStage) {
        if (!barriers.empty()) {
            cmdBuf.pipelineBarrier(srcStage, dstStage, {}, {}, {}, barriers);
            barriers.clear();
        }
    };

    auto transitionImage = [&](Image& image,
                               vk::ImageLayout newLayout,
                               vk::AccessFlags srcAccessMask,
                               vk::AccessFlags dstAccessMask,
                               std::vector<vk::ImageMemoryBarrier>& barriers) {
        if (image.layout == newLayout) {
            return;
        }

        barriers.push_back(vk::ImageMemoryBarrier {
            .srcAccessMask = srcAccessMask,
            .dstAccessMask = dstAccessMask,
            .oldLayout = image.layout,
            .newLayout = newLayout,
            .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .image = image.image,
            .subresourceRange {
                .aspectMask = vk::ImageAspectFlagBits::eColor,
                .baseMipLevel = 0,
                .levelCount = 1,
                .baseArrayLayer = 0,
                .layerCount = 1,
            },
        });
        image.layout = newLayout;
    };

    auto& barriers = scratchBarriers;
    barriers.clear();
    Image* prev = nullptr;

    // Copy the left and right eye images (or the cached clean VR base scene on synthetic
    // 90 Hz overlay re-composite frames) into the first working image.
    Image* stageOut
        = pipes.empty() ? (perEyeOutputs ? &sbsOutput : &output.image) : &stagingImgs[0];
    vk::ImageSubresourceLayers subresLayout {
        .aspectMask = vk::ImageAspectFlagBits::eColor,
        .mipLevel = 0,
        .baseArrayLayer = 0,
        .layerCount = 1,
    };

    if (isRecomposite) {
        transitionImage(
            baseVrSceneImg,
            vk::ImageLayout::eGeneral,
            vk::AccessFlagBits::eNone,
            vk::AccessFlagBits::eTransferRead,
            barriers
        );
        transitionImage(
            *stageOut,
            vk::ImageLayout::eGeneral,
            vk::AccessFlagBits::eNone,
            vk::AccessFlagBits::eTransferWrite,
            barriers
        );
        flushBarriers(
            barriers,
            vk::PipelineStageFlagBits::eBottomOfPipe,
            vk::PipelineStageFlagBits::eTransfer
        );

        vk::ImageCopy2KHR baseCopy {
            .srcSubresource = subresLayout,
            .srcOffset = {},
            .dstSubresource = subresLayout,
            .dstOffset = {},
            .extent = {
                .width = eyeExtent.width * 2,
                .height = eyeExtent.height,
                .depth = 1,
            },
        };
        vk::CopyImageInfo2KHR baseCopyInfo {
            .srcImage = baseVrSceneImg.image,
            .srcImageLayout = baseVrSceneImg.layout,
            .dstImage = stageOut->image,
            .dstImageLayout = stageOut->layout,
            .regionCount = 1,
            .pRegions = &baseCopy,
        };
        cmdBuf.copyImage2KHR(baseCopyInfo, vkCtx.dispatch);
    } else {
        auto isUnitBounds = [](EyeBounds const& b) {
            return std::abs(b.uMin) < 1e-4f && std::abs(b.vMin) < 1e-4f
                && std::abs(b.uMax - 1.f) < 1e-4f && std::abs(b.vMax - 1.f) < 1e-4f;
        };
        auto isValidNonUnitBounds = [&](EyeBounds const& b) {
            return !isUnitBounds(b) && std::abs(b.uMax - b.uMin) > 1e-4f
                && std::abs(b.vMax - b.vMin) > 1e-4f;
        };
        bool const needComputeBlit = eyeBlitPipe.has_value()
            && (isValidNonUnitBounds(eyeBounds[0]) || isValidNonUnitBounds(eyeBounds[1]));

        transitionImage(
            inputImages[leftIdx],
            vk::ImageLayout::eGeneral,
            vk::AccessFlagBits::eNone,
            needComputeBlit ? (vk::AccessFlagBits::eTransferRead | vk::AccessFlagBits::eShaderRead)
                            : vk::AccessFlagBits::eTransferRead,
            barriers
        );
        transitionImage(
            inputImages[rightIdx],
            vk::ImageLayout::eGeneral,
            vk::AccessFlagBits::eNone,
            needComputeBlit ? (vk::AccessFlagBits::eTransferRead | vk::AccessFlagBits::eShaderRead)
                            : vk::AccessFlagBits::eTransferRead,
            barriers
        );
        transitionImage(
            *stageOut,
            vk::ImageLayout::eGeneral,
            vk::AccessFlagBits::eNone,
            needComputeBlit
                ? (vk::AccessFlagBits::eTransferWrite | vk::AccessFlagBits::eShaderWrite)
                : vk::AccessFlagBits::eTransferWrite,
            barriers
        );

        flushBarriers(
            barriers,
            vk::PipelineStageFlagBits::eBottomOfPipe,
            needComputeBlit
                ? (vk::PipelineStageFlagBits::eTransfer | vk::PipelineStageFlagBits::eComputeShader)
                : vk::PipelineStageFlagBits::eTransfer
        );

        struct EyeBlitPush {
            float bounds[4];
            int32_t dstOffset[2];
            int32_t eyeSize[2];
        };

        u32 const eyeSlots[2] = { leftIdx, rightIdx };
        for (u32 e = 0; e < 2; ++e) {
            auto const& b = eyeBounds[e];
            if (eyeBlitPipe.has_value() && isValidNonUnitBounds(b)) {
                EyeBlitPush push {
                    .bounds = { b.uMin, b.vMin, b.uMax, b.vMax },
                    .dstOffset = { static_cast<int32_t>(e * eyeExtent.width), 0 },
                    .eyeSize = {
                        static_cast<int32_t>(eyeExtent.width),
                        static_cast<int32_t>(eyeExtent.height),
                    },
                };
                eyeBlitPipe->render(
                    vkCtx,
                    cmdBuf,
                    inputImages[eyeSlots[e]].view,
                    stageOut->view,
                    eyeExtent,
                    &push,
                    sizeof(push)
                );
            } else {
                vk::ImageCopy2KHR copyRegion {
                    .srcSubresource = subresLayout,
                    .srcOffset = {},
                    .dstSubresource = subresLayout,
                    .dstOffset = { .x = static_cast<int32_t>(e * eyeExtent.width), .y = 0, .z = 0 },
                    .extent = {
                        .width = eyeExtent.width,
                        .height = eyeExtent.height,
                        .depth = 1,
                    },
                };
                vk::CopyImageInfo2KHR copyInfo {
                    .srcImage = inputImages[eyeSlots[e]].image,
                    .srcImageLayout = inputImages[eyeSlots[e]].layout,
                    .dstImage = stageOut->image,
                    .dstImageLayout = stageOut->layout,
                    .regionCount = 1,
                    .pRegions = &copyRegion,
                };
                cmdBuf.copyImage2KHR(copyInfo, vkCtx.dispatch);
            }
        }

        // Snapshot the clean pre-panel VR scene so EncodeWorker can re-composite fresh 90 Hz
        // PC overlay panel poses + captures when the VR game drops below display refresh rate.
        if (pcOverlayMask.count > 0 && overlayPipe.has_value()) {
            if (!baseVrSceneImg.image) {
                vk::ImageCreateInfo baseCI {
                    .imageType = vk::ImageType::e2D,
                    .format = stagingFormat,
                    .extent = {
                        .width = eyeExtent.width * 2,
                        .height = eyeExtent.height,
                        .depth = 1,
                    },
                    .mipLevels = 1,
                    .arrayLayers = 1,
                    .samples = vk::SampleCountFlagBits::e1,
                    .tiling = vk::ImageTiling::eOptimal,
                    .usage = vk::ImageUsageFlagBits::eTransferSrc
                        | vk::ImageUsageFlagBits::eTransferDst,
                    .sharingMode = vk::SharingMode::eExclusive,
                    .initialLayout = vk::ImageLayout::eUndefined,
                };
                baseVrSceneImg = createImage(vkCtx, baseCI);
            }
            barriers.push_back(vk::ImageMemoryBarrier {
                .srcAccessMask
                = vk::AccessFlagBits::eTransferWrite | vk::AccessFlagBits::eShaderWrite,
                .dstAccessMask = vk::AccessFlagBits::eTransferRead,
                .oldLayout = stageOut->layout,
                .newLayout = stageOut->layout,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = stageOut->image,
                .subresourceRange {
                    .aspectMask = vk::ImageAspectFlagBits::eColor,
                    .baseMipLevel = 0,
                    .levelCount = 1,
                    .baseArrayLayer = 0,
                    .layerCount = 1,
                },
            });
            transitionImage(
                baseVrSceneImg,
                vk::ImageLayout::eGeneral,
                vk::AccessFlagBits::eNone,
                vk::AccessFlagBits::eTransferWrite,
                barriers
            );
            flushBarriers(
                barriers,
                vk::PipelineStageFlagBits::eTransfer | vk::PipelineStageFlagBits::eComputeShader,
                vk::PipelineStageFlagBits::eTransfer
            );
            vk::ImageCopy2KHR snapCopy {
                .srcSubresource = subresLayout,
                .srcOffset = {},
                .dstSubresource = subresLayout,
                .dstOffset = {},
                .extent = {
                    .width = eyeExtent.width * 2,
                    .height = eyeExtent.height,
                    .depth = 1,
                },
            };
            vk::CopyImageInfo2KHR snapCopyInfo {
                .srcImage = stageOut->image,
                .srcImageLayout = stageOut->layout,
                .dstImage = baseVrSceneImg.image,
                .dstImageLayout = baseVrSceneImg.layout,
                .regionCount = 1,
                .pRegions = &snapCopy,
            };
            cmdBuf.copyImage2KHR(snapCopyInfo, vkCtx.dispatch);
            hasBaseVrScene = true;
            noOverlayFrames = 0;
        } else if (baseVrSceneImg.image && ++noOverlayFrames >= 90) {
            // Free the ~52 MB base scene snapshot once overlays have been hidden for ~1s so
            // VRAM-constrained VR games (e.g. VRChat on 8 GB GPUs) reclaim it immediately.
            baseVrSceneImg.destroy(vkCtx);
            baseVrSceneImg = {};
            hasBaseVrScene = false;
            noOverlayFrames = 0;
        }
    }

    prev = stageOut;

    u32 dfrOccludeCount[2] = { 0, 0 };
    float dfrOccludeRects[2][8][4] {};

    // Prune stale PC-composited overlay SHM textures whose handles are no longer active.
    // Safe here because render() waits on `fence` at the end of every frame.
    u32 const overlayCount = std::min<u32>(pcOverlayMask.count, 8u);
    if (!pcOverlayTextures.empty()) {
        for (auto it = pcOverlayTextures.begin(); it != pcOverlayTextures.end();) {
            bool active = false;
            for (u32 q = 0; q < overlayCount; ++q) {
                if (pcOverlayMask.quads[q].sharedHandle == it->first) {
                    active = true;
                    break;
                }
            }
            if (!active) {
                it->second.destroy(vkCtx);
                it = pcOverlayTextures.erase(it);
            } else {
                ++it;
            }
        }
    }

    // Composite PC-side VR overlay panels directly onto stageOut (before ffr.comp / inset copy)
    // so panels automatically get foveated encoding + 512x512 4:4:4 PyroWave foveal inset.
    if (overlayCount > 0 && overlayPipe.has_value()) {
        struct OverlayDrawItem {
            u32 quadIdx;
            PcOverlayTexture* tex;
            float distSq;
        };
        std::vector<OverlayDrawItem> drawList;
        drawList.reserve(overlayCount);
        std::vector<PcOverlayTexture*> uploadedTexs;
        uploadedTexs.reserve(overlayCount);

        float const headPos[3] = {
            0.5f * (pcOverlayMask.eyes[0].position[0] + pcOverlayMask.eyes[1].position[0]),
            0.5f * (pcOverlayMask.eyes[0].position[1] + pcOverlayMask.eyes[1].position[1]),
            0.5f * (pcOverlayMask.eyes[0].position[2] + pcOverlayMask.eyes[1].position[2]),
        };

        for (u32 q = 0; q < overlayCount; ++q) {
            auto const& quad = pcOverlayMask.quads[q];
            if (quad.sharedHandle == 0 || quad.size[0] <= 1e-4f || quad.size[1] <= 1e-4f
                || quad.opacity <= 0.001f) {
                continue;
            }

            auto it = pcOverlayTextures.find(quad.sharedHandle);
            if (it == pcOverlayTextures.end()) {
                u32 const pid = static_cast<u32>(quad.sharedHandle >> 32);
                u32 const slot = static_cast<u32>(quad.sharedHandle & 0xFFFFFFFFu);
                std::string const path
                    = "/dev/shm/balvr_pc_ovl_" + std::to_string(pid) + "_" + std::to_string(slot);
                int const fd = open(path.c_str(), O_RDONLY);
                if (fd < 0) {
                    continue;
                }
                struct stat st {};
                if (fstat(fd, &st) != 0 || st.st_size < 4096) {
                    close(fd);
                    continue;
                }
                usize const mapLen = static_cast<usize>(st.st_size);
                void* ptr = mmap(nullptr, mapLen, PROT_READ, MAP_SHARED, fd, 0);
                close(fd);
                if (ptr == MAP_FAILED) {
                    continue;
                }

                auto const* hdr = reinterpret_cast<u32 const*>(ptr);
                u32 const magic = hdr[0];
                u32 const w = hdr[2];
                u32 const h = hdr[3];
                u32 const stride = hdr[4];
                u32 const pxFmt = hdr[5];

                if (magic == 0x424F5644u) {
                    // 'BOVD': zero-copy VRAM DMA-BUF overlay!
                    if (w == 0 || h == 0 || w > 8192 || h > 8192) {
                        munmap(ptr, mapLen);
                        continue;
                    }
                    PcOverlayTexture tex {};
                    tex.handle = quad.sharedHandle;
                    tex.width = w;
                    tex.height = h;
                    tex.pixelFormat = pxFmt;
                    tex.shmPtr = ptr;
                    tex.shmLen = mapLen;
                    tex.isDmabuf = true;
                    Info("PC overlay texture %ux%u: zero-copy VRAM DMA-BUF\n", w, h);
                    it = pcOverlayTextures.emplace(quad.sharedHandle, std::move(tex)).first;
                } else {
                    u32 const slotStride = hdr[7];
                    if (magic != 0x424F5632u || w == 0 || h == 0 || w > 8192 || h > 8192
                        || stride != w * 4 || slotStride < static_cast<usize>(h) * stride
                        || 4096 + static_cast<usize>(slotStride) * 2 > mapLen) {
                        munmap(ptr, mapLen);
                        continue;
                    }

                    PcOverlayTexture tex {};
                    tex.handle = quad.sharedHandle;
                    tex.width = w;
                    tex.height = h;
                    tex.pixelFormat = pxFmt;
                    tex.slotStride = slotStride;
                    tex.shmPtr = ptr;
                    tex.shmLen = mapLen;

                    try {
                        // Prefer zero-copy VK_EXT_external_memory_host wrapping the page-aligned SHM
                        // mmap directly (eliminates 33 MB CPU memcpy per 4K desktop frame).
                        bool hostImported = false;
                        bool const hasHostExt = std::any_of(
                            vkCtx.meta.devExtensions.begin(),
                            vkCtx.meta.devExtensions.end(),
                            [](char const* ext) {
                                return std::string_view(ext)
                                    == VK_EXT_EXTERNAL_MEMORY_HOST_EXTENSION_NAME;
                            }
                        );
                        if (hasHostExt && (reinterpret_cast<uintptr_t>(ptr) % 4096) == 0
                            && (mapLen % 4096) == 0) {
                            try {
                                auto const hostProps = vkCtx.dev.getMemoryHostPointerPropertiesEXT(
                                    vk::ExternalMemoryHandleTypeFlagBits::eHostAllocationEXT,
                                    ptr,
                                    vkCtx.dispatch
                                );
                                vk::ExternalMemoryBufferCreateInfo extBufCI {
                                    .handleTypes
                                    = vk::ExternalMemoryHandleTypeFlagBits::eHostAllocationEXT,
                                };
                                vk::BufferCreateInfo bufCI {
                                    .pNext = &extBufCI,
                                    .size = mapLen,
                                    .usage = vk::BufferUsageFlagBits::eTransferSrc,
                                    .sharingMode = vk::SharingMode::eExclusive,
                                };
                                tex.stagingBuf = vkCtx.dev.createBuffer(bufCI);
                                auto const memReqs
                                    = vkCtx.dev.getBufferMemoryRequirements(tex.stagingBuf);
                                u32 const combinedBits
                                    = memReqs.memoryTypeBits & hostProps.memoryTypeBits;
                                if (combinedBits != 0) {
                                    vk::ImportMemoryHostPointerInfoEXT importInfo {
                                        .handleType
                                        = vk::ExternalMemoryHandleTypeFlagBits::eHostAllocationEXT,
                                        .pHostPointer = ptr,
                                    };
                                    vk::MemoryAllocateInfo allocInfo {
                                        .pNext = &importInfo,
                                        .allocationSize = mapLen,
                                        .memoryTypeIndex = memoryTypeIndex(
                                            vkCtx, vk::MemoryPropertyFlags {}, combinedBits
                                        ),
                                    };
                                    tex.stagingMem = vkCtx.dev.allocateMemory(allocInfo);
                                    vkCtx.dev.bindBufferMemory(tex.stagingBuf, tex.stagingMem, 0);
                                    tex.zeroCopyHostPtr = true;
                                    hostImported = true;
                                } else {
                                    vkCtx.dev.destroy(tex.stagingBuf);
                                    tex.stagingBuf = VK_NULL_HANDLE;
                                }
                            } catch (...) {
                                if (tex.stagingBuf) {
                                    vkCtx.dev.destroy(tex.stagingBuf);
                                    tex.stagingBuf = VK_NULL_HANDLE;
                                }
                                if (tex.stagingMem) {
                                    vkCtx.dev.free(tex.stagingMem);
                                    tex.stagingMem = VK_NULL_HANDLE;
                                }
                                tex.zeroCopyHostPtr = false;
                            }
                        }

                        if (!hostImported) {
                            vk::DeviceSize const bufSize = static_cast<vk::DeviceSize>(w) * h * 4;
                            vk::BufferCreateInfo bufCI {
                                .size = bufSize,
                                .usage = vk::BufferUsageFlagBits::eTransferSrc,
                                .sharingMode = vk::SharingMode::eExclusive,
                            };
                            tex.stagingBuf = vkCtx.dev.createBuffer(bufCI);
                            auto const memReqs
                                = vkCtx.dev.getBufferMemoryRequirements(tex.stagingBuf);
                            vk::MemoryAllocateInfo allocInfo {
                                .allocationSize = memReqs.size,
                                .memoryTypeIndex = memoryTypeIndex(
                                    vkCtx,
                                    vk::MemoryPropertyFlagBits::eHostVisible
                                        | vk::MemoryPropertyFlagBits::eHostCoherent,
                                    memReqs.memoryTypeBits
                                ),
                            };
                            tex.stagingMem = vkCtx.dev.allocateMemory(allocInfo);
                            vkCtx.dev.bindBufferMemory(tex.stagingBuf, tex.stagingMem, 0);
                            tex.stagingMapped = vkCtx.dev.mapMemory(tex.stagingMem, 0, bufSize);
                        }

                        vk::ImageCreateInfo imgCI {
                            .imageType = vk::ImageType::e2D,
                            .format = vk::Format::eR8G8B8A8Unorm,
                            .extent = { .width = w, .height = h, .depth = 1 },
                            .mipLevels = 1,
                            .arrayLayers = 1,
                            .samples = vk::SampleCountFlagBits::e1,
                            .tiling = vk::ImageTiling::eOptimal,
                            .usage = vk::ImageUsageFlagBits::eTransferDst
                                | vk::ImageUsageFlagBits::eSampled,
                            .sharingMode = vk::SharingMode::eExclusive,
                            .initialLayout = vk::ImageLayout::eUndefined,
                        };
                        tex.gpuImage = createImage(vkCtx, imgCI);
                        Info(
                            "PC overlay texture %ux%u: %s\n",
                            w,
                            h,
                            hostImported ? "zero-copy VK_EXT_external_memory_host"
                                         : "staging buffer"
                        );
                    } catch (...) {
                        tex.destroy(vkCtx);
                        continue;
                    }

                    it = pcOverlayTextures.emplace(quad.sharedHandle, std::move(tex)).first;
                }
            }

            PcOverlayTexture& tex = it->second;
            auto const* hdr = reinterpret_cast<u32 const*>(tex.shmPtr);
            u32 const seq1 = __atomic_load_n(&hdr[1], __ATOMIC_ACQUIRE);
            if (tex.isDmabuf) {
                if (seq1 != 0) {
                    u32 const bufIdx = __atomic_load_n(&hdr[6], __ATOMIC_RELAXED);
                    if (bufIdx < tex.dmabufImages.size()) {
                        if (!tex.dmabufImages[bufIdx].image) {
                            u32 const pid = static_cast<u32>(quad.sharedHandle >> 32);
                            u32 const slot = static_cast<u32>(quad.sharedHandle & 0xFFFFFFFFu);
                            int const fd = requestDmabufFd(pid, slot, bufIdx);
                            if (fd >= 0) {
                                u32 const stride = __atomic_load_n(&hdr[4], __ATOMIC_RELAXED);
                                u32 const offset = __atomic_load_n(&hdr[7], __ATOMIC_RELAXED);
                                u64 const mod = (static_cast<u64>(hdr[9]) << 32) | hdr[8];
                                try {
                                    tex.dmabufImages[bufIdx] = importDmabufOverlayImage(
                                        vkCtx, fd, tex.width, tex.height, stride, offset, mod
                                    );
                                } catch (std::exception const& e) {
                                    Error("DMA-BUF overlay import failed: %s\n", e.what());
                                }
                            }
                        }
                        if (tex.dmabufImages[bufIdx].image) {
                            if (tex.dmabufImages[bufIdx].layout
                                != vk::ImageLayout::eShaderReadOnlyOptimal) {
                                transitionImage(
                                    tex.dmabufImages[bufIdx],
                                    vk::ImageLayout::eShaderReadOnlyOptimal,
                                    vk::AccessFlagBits::eNone,
                                    vk::AccessFlagBits::eShaderRead,
                                    barriers
                                );
                                flushBarriers(
                                    barriers,
                                    vk::PipelineStageFlagBits::eTopOfPipe,
                                    vk::PipelineStageFlagBits::eComputeShader
                                );
                            }
                            tex.activeDmabufIdx = bufIdx;
                            tex.pixelFormat = __atomic_load_n(&hdr[5], __ATOMIC_RELAXED);
                            tex.lastSeq = seq1;
                            tex.uploadedOnce = true;
                        }
                    }
                }
            } else if (seq1 != 0 && seq1 != tex.lastSeq) {
                u32 const activeSlot = __atomic_load_n(&hdr[6], __ATOMIC_RELAXED) & 1u;
                tex.pixelFormat = __atomic_load_n(&hdr[5], __ATOMIC_RELAXED);
                usize const srcOff = 4096 + static_cast<usize>(activeSlot) * tex.slotStride;
                vk::DeviceSize copyOffset = 0;
                if (tex.zeroCopyHostPtr) {
                    copyOffset = srcOff;
                } else {
                    auto const* src = reinterpret_cast<u8 const*>(tex.shmPtr) + srcOff;
                    memcpy(tex.stagingMapped, src, static_cast<usize>(tex.width) * tex.height * 4);
                }
                transitionImage(
                    tex.gpuImage,
                    vk::ImageLayout::eTransferDstOptimal,
                    tex.uploadedOnce ? vk::AccessFlagBits::eShaderRead
                                     : vk::AccessFlagBits::eNone,
                    vk::AccessFlagBits::eTransferWrite,
                    barriers
                );
                flushBarriers(
                    barriers,
                    tex.uploadedOnce ? vk::PipelineStageFlagBits::eComputeShader
                                     : vk::PipelineStageFlagBits::eTopOfPipe,
                    vk::PipelineStageFlagBits::eTransfer
                );
                vk::BufferImageCopy region {
                    .bufferOffset = copyOffset,
                    .bufferRowLength = 0,
                    .bufferImageHeight = 0,
                    .imageSubresource = {
                        .aspectMask = vk::ImageAspectFlagBits::eColor,
                        .mipLevel = 0,
                        .baseArrayLayer = 0,
                        .layerCount = 1,
                    },
                    .imageOffset = { 0, 0, 0 },
                    .imageExtent = { tex.width, tex.height, 1 },
                };
                cmdBuf.copyBufferToImage(
                    tex.stagingBuf,
                    tex.gpuImage.image,
                    vk::ImageLayout::eTransferDstOptimal,
                    region
                );
                tex.lastSeq = seq1;
                tex.uploadedOnce = true;
                uploadedTexs.push_back(&tex);
            }

            if (tex.uploadedOnce) {
                float const dx = quad.position[0] - headPos[0];
                float const dy = quad.position[1] - headPos[1];
                float const dz = quad.position[2] - headPos[2];
                drawList.push_back({ q, &tex, dx * dx + dy * dy + dz * dz });
            }
        }

        if (!drawList.empty()) {
            std::sort(
                drawList.begin(),
                drawList.end(),
                [](OverlayDrawItem const& a, OverlayDrawItem const& b) {
                    return a.distSq > b.distSq;
                }
            );

            for (auto* tex : uploadedTexs) {
                transitionImage(
                    tex->gpuImage,
                    vk::ImageLayout::eShaderReadOnlyOptimal,
                    vk::AccessFlagBits::eTransferWrite,
                    vk::AccessFlagBits::eShaderRead,
                    barriers
                );
            }
            // Wait for eye copies (TransferWrite) to complete before compute read/write on stageOut.
            barriers.push_back(vk::ImageMemoryBarrier {
                .srcAccessMask = vk::AccessFlagBits::eTransferWrite,
                .dstAccessMask
                = vk::AccessFlagBits::eShaderRead | vk::AccessFlagBits::eShaderWrite,
                .oldLayout = stageOut->layout,
                .newLayout = stageOut->layout,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = stageOut->image,
                .subresourceRange {
                    .aspectMask = vk::ImageAspectFlagBits::eColor,
                    .baseMipLevel = 0,
                    .levelCount = 1,
                    .baseArrayLayer = 0,
                    .layerCount = 1,
                },
            });
            flushBarriers(
                barriers,
                vk::PipelineStageFlagBits::eTransfer,
                vk::PipelineStageFlagBits::eComputeShader
            );

            float const localU[3] = { 1.f, 0.f, 0.f };
            float const localV[3] = { 0.f, 1.f, 0.f };
            float const localN[3] = { 0.f, 0.f, 1.f };

            struct PanelBBox {
                u32 x0, y0, x1, y1;
            };
            PanelBBox waveBoxes[2][8] {};
            u32 waveCount[2] = { 0, 0 };

            for (usize i = 0; i < drawList.size(); ++i) {
                auto const& quad = pcOverlayMask.quads[drawList[i].quadIdx];
                auto* tex = drawList[i].tex;

                float worldU[3], worldV[3], worldN[3];
                quatRotate(quad.orientation, localU, worldU);
                quatRotate(quad.orientation, localV, worldV);
                quatRotate(quad.orientation, localN, worldN);

                OverlayPanelPush eyePush[2] {};
                PanelBBox eyeBox[2] {};
                bool eyeVisible[2] = { false, false };
                float eyeInscribed[2][4] {};
                bool eyeHasInscribed[2] = { false, false };
                bool overlapsWave = false;

                for (u32 e = 0; e < 2; ++e) {
                    auto const& ev = pcOverlayMask.eyes[e];
                    float const invEyeQ[4] = {
                        -ev.orientation[0],
                        -ev.orientation[1],
                        -ev.orientation[2],
                        ev.orientation[3],
                    };
                    float const relCenter[3] = {
                        quad.position[0] - ev.position[0],
                        quad.position[1] - ev.position[1],
                        quad.position[2] - ev.position[2],
                    };
                    float eyeC[3], eyeU[3], eyeV[3], eyeN[3];
                    quatRotate(invEyeQ, relCenter, eyeC);
                    quatRotate(invEyeQ, worldU, eyeU);
                    quatRotate(invEyeQ, worldV, eyeV);
                    quatRotate(invEyeQ, worldN, eyeN);

                    OverlayPanelPush& push = eyePush[e];
                    push.eyeTans[0] = std::tan(ev.fov[0]);
                    push.eyeTans[1] = std::tan(ev.fov[1]);
                    push.eyeTans[2] = std::tan(ev.fov[2]);
                    push.eyeTans[3] = std::tan(ev.fov[3]);
                    push.quadCenter[0] = eyeC[0];
                    push.quadCenter[1] = eyeC[1];
                    push.quadCenter[2] = eyeC[2];
                    push.quadCenter[3] = quad.curve;
                    push.quadAxisU[0] = eyeU[0] / quad.size[0];
                    push.quadAxisU[1] = eyeU[1] / quad.size[0];
                    push.quadAxisU[2] = eyeU[2] / quad.size[0];
                    push.quadAxisU[3] = quad.size[0];
                    push.quadAxisV[0] = eyeV[0] / quad.size[1];
                    push.quadAxisV[1] = eyeV[1] / quad.size[1];
                    push.quadAxisV[2] = eyeV[2] / quad.size[1];
                    push.quadAxisV[3] = quad.opacity;
                    push.quadNormal[0] = eyeN[0];
                    push.quadNormal[1] = eyeN[1];
                    push.quadNormal[2] = eyeN[2];
                    push.quadNormal[3] = (tex->pixelFormat == 0) ? 1.f : 0.f;
                    push.uvRect[0] = quad.uv[e][0];
                    push.uvRect[1] = quad.uv[e][1];
                    push.uvRect[2] = quad.uv[e][2];
                    push.uvRect[3] = quad.uv[e][3];
                    push.eyeIndex = e;
                    push.eyeWidth = eyeExtent.width;
                    push.eyeHeight = eyeExtent.height;

                    // Compute tight 2D screen-space bounding box for this eye so we only dispatch
                    // compute workgroups covering the panel (and skip off-screen panels entirely),
                    // plus the strictly inscribed UV rectangle (guaranteed inside tilted/curved
                    // quads) for DXVK DFR panel-occlusion VRS masking.
                    u32 minX = 0, minY = 0, maxX = eyeExtent.width, maxY = eyeExtent.height;
                    {
                        float const tanL = push.eyeTans[0];
                        float const tanR = push.eyeTans[1];
                        float const tanU = push.eyeTans[2];
                        float const tanD = push.eyeTans[3];
                        float const invW = 1.f / (tanR - tanL);
                        float const invH = 1.f / (tanD - tanU);
                        float fxMin = 1e9f, fyMin = 1e9f, fxMax = -1e9f, fyMax = -1e9f;
                        float leftMaxU = 0.f, rightMinU = 1.f, topMaxV = 0.f, botMinV = 1.f;
                        bool behindEye = false;

                        float const halfW = quad.size[0] * 0.5f;
                        float const halfH = quad.size[1] * 0.5f;
                        int const uSteps = (quad.curve > 1e-4f) ? 4 : 1;
                        float const radius
                            = (quad.curve > 1e-4f) ? (quad.size[0] / (2.f * quad.curve)) : 0.f;
                        for (int iu = 0; iu <= uSteps && !behindEye; ++iu) {
                            float const fu = -1.f + 2.f * (static_cast<float>(iu) / uSteps);
                            float pxU = 0.f, pxN = 0.f;
                            if (quad.curve > 1e-4f) {
                                float const theta = fu * quad.curve;
                                pxU = radius * std::sin(theta);
                                pxN = radius * (1.f - std::cos(theta));
                            } else {
                                pxU = fu * halfW;
                                pxN = 0.f;
                            }
                            for (int iv = -1; iv <= 1; iv += 2) {
                                float const pyV = static_cast<float>(iv) * halfH;
                                float const pt[3] = {
                                    eyeC[0] + eyeU[0] * pxU + eyeV[0] * pyV + eyeN[0] * pxN,
                                    eyeC[1] + eyeU[1] * pxU + eyeV[1] * pyV + eyeN[1] * pxN,
                                    eyeC[2] + eyeU[2] * pxU + eyeV[2] * pyV + eyeN[2] * pxN,
                                };
                                if (pt[2] >= -0.02f) {
                                    behindEye = true;
                                    break;
                                }
                                float const ndcX = pt[0] / -pt[2];
                                float const ndcY = pt[1] / -pt[2];
                                float const uEye = (ndcX - tanL) * invW;
                                float const vEye = (ndcY - tanU) * invH;
                                fxMin = std::min(fxMin, uEye * eyeExtent.width);
                                fxMax = std::max(fxMax, uEye * eyeExtent.width);
                                fyMin = std::min(fyMin, vEye * eyeExtent.height);
                                fyMax = std::max(fyMax, vEye * eyeExtent.height);
                                if (iu == 0) {
                                    leftMaxU = std::max(leftMaxU, uEye);
                                }
                                if (iu == uSteps) {
                                    rightMinU = std::min(rightMinU, uEye);
                                }
                                if (iv > 0) {
                                    topMaxV = std::max(topMaxV, vEye);
                                } else {
                                    botMinV = std::min(botMinV, vEye);
                                }
                            }
                        }
                        if (!behindEye) {
                            eyeInscribed[e][0] = leftMaxU;
                            eyeInscribed[e][1] = topMaxV;
                            eyeInscribed[e][2] = rightMinU;
                            eyeInscribed[e][3] = botMinV;
                            eyeHasInscribed[e] = (leftMaxU < rightMinU && topMaxV < botMinV);
                            if (fxMax <= 0.f || fyMax <= 0.f
                                || fxMin >= static_cast<float>(eyeExtent.width)
                                || fyMin >= static_cast<float>(eyeExtent.height)) {
                                continue;
                            }
                            minX = static_cast<u32>(std::clamp(
                                static_cast<int>(std::floor(fxMin)) - 2,
                                0,
                                static_cast<int>(eyeExtent.width)
                            ));
                            minY = static_cast<u32>(std::clamp(
                                static_cast<int>(std::floor(fyMin)) - 2,
                                0,
                                static_cast<int>(eyeExtent.height)
                            ));
                            maxX = static_cast<u32>(std::clamp(
                                static_cast<int>(std::ceil(fxMax)) + 2,
                                0,
                                static_cast<int>(eyeExtent.width)
                            ));
                            maxY = static_cast<u32>(std::clamp(
                                static_cast<int>(std::ceil(fyMax)) + 2,
                                0,
                                static_cast<int>(eyeExtent.height)
                            ));
                            if (minX >= maxX || minY >= maxY) {
                                continue;
                            }
                        }
                    }

                    push.bboxOrigin = (minX & 0xFFFFu) | ((minY & 0xFFFFu) << 16);
                    eyeBox[e] = { minX, minY, maxX, maxY };
                    eyeVisible[e] = true;
                    for (u32 w = 0; w < waveCount[e]; ++w) {
                        auto const& b = waveBoxes[e][w];
                        if (minX < b.x1 && maxX > b.x0 && minY < b.y1 && maxY > b.y0) {
                            overlapsWave = true;
                            break;
                        }
                    }
                }

                if (!eyeVisible[0] && !eyeVisible[1]) {
                    continue;
                }

                // Only stall the compute pipeline when this panel overlaps an earlier panel in the
                // current dispatch wave; non-overlapping panels run concurrently across all CUs.
                if (overlapsWave) {
                    vk::ImageMemoryBarrier rwBarrier {
                        .srcAccessMask = vk::AccessFlagBits::eShaderWrite,
                        .dstAccessMask
                        = vk::AccessFlagBits::eShaderRead | vk::AccessFlagBits::eShaderWrite,
                        .oldLayout = stageOut->layout,
                        .newLayout = stageOut->layout,
                        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                        .image = stageOut->image,
                        .subresourceRange {
                            .aspectMask = vk::ImageAspectFlagBits::eColor,
                            .baseMipLevel = 0,
                            .levelCount = 1,
                            .baseArrayLayer = 0,
                            .layerCount = 1,
                        },
                    };
                    cmdBuf.pipelineBarrier(
                        vk::PipelineStageFlagBits::eComputeShader,
                        vk::PipelineStageFlagBits::eComputeShader,
                        {},
                        {},
                        {},
                        rwBarrier
                    );
                    waveCount[0] = 0;
                    waveCount[1] = 0;
                }

                vk::ImageView const sampleView = tex->isDmabuf
                    ? tex->dmabufImages[tex->activeDmabufIdx].view
                    : tex->gpuImage.view;
                for (u32 e = 0; e < 2; ++e) {
                    if (!eyeVisible[e]) {
                        continue;
                    }
                    vk::Extent2D const dispatchExtent {
                        .width = eyeBox[e].x1 - eyeBox[e].x0,
                        .height = eyeBox[e].y1 - eyeBox[e].y0,
                    };
                    overlayPipe->render(
                        vkCtx,
                        cmdBuf,
                        sampleView,
                        stageOut->view,
                        dispatchExtent,
                        &eyePush[e],
                        sizeof(eyePush[e])
                    );
                    if (waveCount[e] < 8) {
                        waveBoxes[e][waveCount[e]++] = eyeBox[e];
                    }
                    // Record strictly inscribed opaque panel interiors (inset by >=3.5% UV to
                    // absorb the 48px VRS deadband + head rotation latency without ever bleeding
                    // 2x2 shading outside the panel border).
                    if (eyeHasInscribed[e] && quad.opacity >= 0.99f && dfrOccludeCount[e] < 8u) {
                        float u0 = std::clamp(eyeInscribed[e][0], 0.f, 1.f);
                        float v0 = std::clamp(eyeInscribed[e][1], 0.f, 1.f);
                        float u1 = std::clamp(eyeInscribed[e][2], 0.f, 1.f);
                        float v1 = std::clamp(eyeInscribed[e][3], 0.f, 1.f);
                        float const padU = std::max(0.035f, (u1 - u0) * 0.08f);
                        float const padV = std::max(0.035f, (v1 - v0) * 0.08f);
                        u0 += padU;
                        u1 -= padU;
                        v0 += padV;
                        v1 -= padV;
                        if (u1 - u0 > 0.02f && v1 - v0 > 0.02f) {
                            u32 const idx = dfrOccludeCount[e]++;
                            dfrOccludeRects[e][idx][0] = u0;
                            dfrOccludeRects[e][idx][1] = v0;
                            dfrOccludeRects[e][idx][2] = u1;
                            dfrOccludeRects[e][idx][3] = v1;
                        }
                    }
                }
            }
        }
    }

    publishDfrOccludeRects(dfrOccludeCount, dfrOccludeRects);

    PushConstants pushConstants {};
    memcpy(pushConstants.rotationQuat, warpParams.rotationQuat, sizeof(pushConstants.rotationQuat));
    memcpy(pushConstants.leftTans, warpParams.leftTans, sizeof(pushConstants.leftTans));
    memcpy(pushConstants.rightTans, warpParams.rightTans, sizeof(pushConstants.rightTans));
    memcpy(
        pushConstants.centerShiftLeft,
        foveationCenterShifts.left,
        sizeof(pushConstants.centerShiftLeft)
    );
    memcpy(
        pushConstants.centerShiftRight,
        foveationCenterShifts.right,
        sizeof(pushConstants.centerShiftRight)
    );
    pushConstants.warpEnabled = warpParams.enabled;
    pushConstants.colorEnabled = (!standaloneColorPass && colorCorrectionEnabled) ? 1u : 0u;
    pushConstants.brightness = colorCorrection.brightness;
    pushConstants.contrast = colorCorrection.contrast;
    pushConstants.saturation = colorCorrection.saturation;
    pushConstants.invGamma
        = (colorCorrection.gamma > 1e-4f) ? (1.f / colorCorrection.gamma) : 1.f;
    pushConstants.sharpening = colorCorrection.sharpening;
    pushConstants.red = colorCorrection.red;
    pushConstants.green = colorCorrection.green;
    pushConstants.blue = colorCorrection.blue;
    pushConstants.invEncodingGamma = (encodingGamma > 1e-4f) ? (1.f / encodingGamma) : 1.f;
    pushConstants.gazeAaStrength = gazeAaStrength;

    for (usize pipeIdx = 0; pipeIdx < pipes.size(); ++pipeIdx) {
        Image* finalTarget = perEyeOutputs ? &sbsOutput : &output.image;
        Image* nextOut = pipeIdx + 1 == pipes.size()
            ? finalTarget
            : &stagingImgs[(pipeIdx + 1) % StagingImgCount];
        vk::Extent2D targetExtent = pipeIdx + 1 == pipes.size() ? outExtent
                                                                : vk::Extent2D {
                                                                      .width = eyeExtent.width * 2,
                                                                      .height = eyeExtent.height,
                                                                  };

        transitionImage(
            *prev,
            vk::ImageLayout::eShaderReadOnlyOptimal,
            vk::AccessFlagBits::eTransferWrite | vk::AccessFlagBits::eShaderWrite,
            vk::AccessFlagBits::eShaderRead,
            barriers
        );
        transitionImage(
            *nextOut,
            vk::ImageLayout::eGeneral,
            vk::AccessFlagBits::eNone,
            vk::AccessFlagBits::eShaderWrite,
            barriers
        );

        flushBarriers(
            barriers,
            vk::PipelineStageFlagBits::eTransfer | vk::PipelineStageFlagBits::eComputeShader,
            vk::PipelineStageFlagBits::eComputeShader
        );

        // A standalone color.comp pass (only used when foveation is disabled) is always first.
        if (pipeIdx == 0 && standaloneColorPass) {
            pipes[pipeIdx].render(
                vkCtx,
                cmdBuf,
                prev->view,
                nextOut->view,
                targetExtent,
                &colorCorrection,
                sizeof(colorCorrection)
            );
        } else {
            pipes[pipeIdx].render(
                vkCtx,
                cmdBuf,
                prev->view,
                nextOut->view,
                targetExtent,
                &pushConstants,
                sizeof(pushConstants)
            );
        }
        prev = nextOut;
    }

    if (perEyeOutputs) {
        transitionImage(
            sbsOutput,
            vk::ImageLayout::eTransferSrcOptimal,
            vk::AccessFlagBits::eShaderWrite,
            vk::AccessFlagBits::eTransferRead,
            barriers
        );
        bool const copyInset = (fovealInsetSize > 0 && insetOriginsValid);
        for (u32 e = 0; e < 2; ++e) {
            transitionImage(
                eyeOutputs[e].image,
                vk::ImageLayout::eTransferDstOptimal,
                vk::AccessFlagBits::eNone,
                vk::AccessFlagBits::eTransferWrite,
                barriers
            );
        }
        if (copyInset) {
            transitionImage(
                insetOutput.image,
                vk::ImageLayout::eTransferDstOptimal,
                vk::AccessFlagBits::eNone,
                vk::AccessFlagBits::eTransferWrite,
                barriers
            );
        }
        flushBarriers(
            barriers,
            vk::PipelineStageFlagBits::eComputeShader,
            vk::PipelineStageFlagBits::eTransfer
        );

        u32 const eyeOutW = outExtent.width / 2;
        for (u32 e = 0; e < 2; ++e) {
            vk::ImageCopy2KHR region {
                .srcSubresource {
                    .aspectMask = vk::ImageAspectFlagBits::eColor,
                    .mipLevel = 0,
                    .baseArrayLayer = 0,
                    .layerCount = 1,
                },
                .srcOffset { .x = static_cast<int32_t>(e * eyeOutW), .y = 0, .z = 0 },
                .dstSubresource {
                    .aspectMask = vk::ImageAspectFlagBits::eColor,
                    .mipLevel = 0,
                    .baseArrayLayer = 0,
                    .layerCount = 1,
                },
                .dstOffset { .x = 0, .y = 0, .z = 0 },
                .extent { .width = eyeOutW, .height = outExtent.height, .depth = 1 },
            };
            vk::CopyImageInfo2KHR copyInfo {
                .srcImage = sbsOutput.image,
                .srcImageLayout = sbsOutput.layout,
                .dstImage = eyeOutputs[e].image.image,
                .dstImageLayout = eyeOutputs[e].image.layout,
                .regionCount = 1,
                .pRegions = &region,
            };
            cmdBuf.copyImage2KHR(copyInfo, vkCtx.dispatch);
        }

        if (copyInset) {
            vk::ImageCopy2KHR regions[2];
            for (u32 e = 0; e < 2; ++e) {
                regions[e] = {
                    .srcSubresource {
                        .aspectMask = vk::ImageAspectFlagBits::eColor,
                        .mipLevel = 0,
                        .baseArrayLayer = 0,
                        .layerCount = 1,
                    },
                    .srcOffset {
                        .x = static_cast<int32_t>(e * eyeOutW + insetOrigins[e].x),
                        .y = static_cast<int32_t>(insetOrigins[e].y),
                        .z = 0,
                    },
                    .dstSubresource {
                        .aspectMask = vk::ImageAspectFlagBits::eColor,
                        .mipLevel = 0,
                        .baseArrayLayer = 0,
                        .layerCount = 1,
                    },
                    .dstOffset { .x = static_cast<int32_t>(e * fovealInsetSize), .y = 0, .z = 0 },
                    .extent { .width = fovealInsetSize, .height = fovealInsetSize, .depth = 1 },
                };
            }
            vk::CopyImageInfo2KHR insetCopy {
                .srcImage = sbsOutput.image,
                .srcImageLayout = sbsOutput.layout,
                .dstImage = insetOutput.image.image,
                .dstImageLayout = insetOutput.image.layout,
                .regionCount = 2,
                .pRegions = regions,
            };
            cmdBuf.copyImage2KHR(insetCopy, vkCtx.dispatch);
        }

        for (u32 e = 0; e < 2; ++e) {
            transitionImage(
                eyeOutputs[e].image,
                vk::ImageLayout::eGeneral,
                vk::AccessFlagBits::eTransferWrite,
                vk::AccessFlagBits::eMemoryRead,
                barriers
            );
        }
        if (copyInset) {
            transitionImage(
                insetOutput.image,
                vk::ImageLayout::eGeneral,
                vk::AccessFlagBits::eTransferWrite,
                vk::AccessFlagBits::eMemoryRead,
                barriers
            );
        }
        flushBarriers(
            barriers,
            vk::PipelineStageFlagBits::eTransfer,
            vk::PipelineStageFlagBits::eBottomOfPipe
        );
    }

    cmdBuf.writeTimestamp(vk::PipelineStageFlagBits::eBottomOfPipe, timestampPool, 1);

    cmdBuf.end();

    // vk::TimelineSemaphoreSubmitInfo timelineInfo {
    //     .waitSemaphoreValueCount = 1,
    //     .pWaitSemaphoreValues = &waitValue,
    // };
    vk::PipelineStageFlags waitStages[2] = {
        vk::PipelineStageFlagBits::eTransfer,
        vk::PipelineStageFlagBits::eTransfer,
    };
    vk::SubmitInfo submitInfo {
        // .pNext = &timelineInfo,
        .waitSemaphoreCount = importedCount, .pWaitSemaphores = importedSems,
        .pWaitDstStageMask = waitStages,     .commandBufferCount = 1,
        .pCommandBuffers = &cmdBuf,
    };

    vkCtx.useQueue([&](auto& queue) { queue.submit(submitInfo, fence); });
    // The fence wait below also orders the destruction of the temporary
    // imported semaphores: the queue waits on them until the submission
    // finishes, so destroying them earlier would be a use after free.
    auto const waitRes = vkCtx.dev.waitForFences(fence, true, UINT64_MAX);
    if (waitRes != vk::Result::eSuccess) {
        for (u32 i = 0; i < importedCount; ++i) {
            vkCtx.dev.destroy(importedSems[i]);
        }
        throw std::runtime_error("Renderer waitForFences failed");
    }
    vkCtx.dev.resetFences(fence);

    for (u32 i = 0; i < importedCount; ++i) {
        vkCtx.dev.destroy(importedSems[i]);
    }
}

void Renderer::destroy(VkContext const& ctx) {
    // ctx.dev.destroy(renderFinishedSem);

    closeDfrOccludeShm();

    for (auto& [handle, tex] : pcOverlayTextures) {
        tex.destroy(ctx);
    }
    pcOverlayTextures.clear();

    if (overlayPipe.has_value()) {
        overlayPipe->destroy(ctx);
        overlayPipe.reset();
    }
    if (eyeBlitPipe.has_value()) {
        eyeBlitPipe->destroy(ctx);
        eyeBlitPipe.reset();
    }

    for (auto& pipe : pipes) {
        pipe.destroy(ctx);
    }

    ctx.dev.destroy(fence);
    ctx.dev.destroy(descLayout);
    ctx.dev.destroy(sampler);

    ctx.dev.destroy(cmdPool);
    ctx.dev.destroy(timestampPool);

    if (perEyeOutputs) {
        if (fovealInsetSize > 0) {
            insetOutput.destroy(ctx);
        }
        sbsOutput.destroy(ctx);
        for (u32 e = 0; e < 2; ++e) {
            eyeOutputs[e].destroy(ctx);
        }
    } else {
        output.destroy(ctx);
    }

    if (baseVrSceneImg.image) {
        baseVrSceneImg.destroy(ctx);
        baseVrSceneImg = {};
    }
    hasBaseVrScene = false;

    for (auto& img : stagingImgs) {
        if (img.image) {
            img.destroy(ctx);
            img = {};
        }
    }

    for (auto& img : inputImages) {
        img.destroy(ctx);
    }
}

void Renderer::publishDfrOccludeRects(u32 const count[2], float const rects[2][8][4]) {
    constexpr u32 kOccMagic = 0x3143434Fu; // "OCC1"
    constexpr u32 kOccVersion = 1u;
    constexpr usize kOccBytes = 72u * sizeof(u32);

    bool const anyNow = (count[0] > 0 || count[1] > 0);
    if (!anyNow && dfrOccludeWords == nullptr) {
        return;
    }

    bool changed = (count[0] != lastDfrOccludeCount[0] || count[1] != lastDfrOccludeCount[1]);
    for (u32 e = 0; !changed && e < 2; ++e) {
        for (u32 i = 0; !changed && i < count[e]; ++i) {
            for (u32 c = 0; c < 4; ++c) {
                if (std::abs(rects[e][i][c] - lastDfrOccludeRects[e][i][c]) >= 0.005f) {
                    changed = true;
                    break;
                }
            }
        }
    }
    if (!changed) {
        return;
    }

    if (dfrOccludeWords == nullptr) {
        int fd = ::open(
            "/dev/shm/vrchat_dfr_occlude", O_CREAT | O_RDWR | O_NOFOLLOW | O_CLOEXEC, 0600
        );
        if (fd < 0) {
            return;
        }
        if (::ftruncate(fd, static_cast<off_t>(kOccBytes)) != 0) {
            ::close(fd);
            return;
        }
        void* mapped = ::mmap(nullptr, kOccBytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (mapped == MAP_FAILED) {
            ::close(fd);
            return;
        }
        dfrOccludeFd = fd;
        dfrOccludeWords = static_cast<u32*>(mapped);
        __atomic_store_n(&dfrOccludeWords[2], 0u, __ATOMIC_SEQ_CST);
    }

    u32 const seq = (__atomic_load_n(&dfrOccludeWords[2], __ATOMIC_SEQ_CST) + 1u) | 1u;
    __atomic_store_n(&dfrOccludeWords[2], seq, __ATOMIC_SEQ_CST);
    __atomic_store_n(&dfrOccludeWords[0], kOccMagic, __ATOMIC_SEQ_CST);
    __atomic_store_n(&dfrOccludeWords[1], kOccVersion, __ATOMIC_SEQ_CST);
    __atomic_store_n(&dfrOccludeWords[3], count[0], __ATOMIC_SEQ_CST);
    __atomic_store_n(&dfrOccludeWords[4], count[1], __ATOMIC_SEQ_CST);
    __atomic_store_n(&dfrOccludeWords[5], 0u, __ATOMIC_SEQ_CST);
    __atomic_store_n(&dfrOccludeWords[6], 0u, __ATOMIC_SEQ_CST);
    __atomic_store_n(&dfrOccludeWords[7], 0u, __ATOMIC_SEQ_CST);
    for (u32 e = 0; e < 2; ++e) {
        u32 const base = 8u + e * 32u;
        for (u32 i = 0; i < count[e]; ++i) {
            for (u32 c = 0; c < 4; ++c) {
                u32 bits = 0u;
                memcpy(&bits, &rects[e][i][c], sizeof(u32));
                __atomic_store_n(&dfrOccludeWords[base + i * 4u + c], bits, __ATOMIC_SEQ_CST);
                lastDfrOccludeRects[e][i][c] = rects[e][i][c];
            }
        }
        lastDfrOccludeCount[e] = count[e];
    }
    __atomic_store_n(&dfrOccludeWords[2], seq + 1u, __ATOMIC_SEQ_CST);
}

void Renderer::closeDfrOccludeShm() {
    if (dfrOccludeWords != nullptr) {
        u32 const seq = (__atomic_load_n(&dfrOccludeWords[2], __ATOMIC_SEQ_CST) + 1u) | 1u;
        __atomic_store_n(&dfrOccludeWords[2], seq, __ATOMIC_SEQ_CST);
        __atomic_store_n(&dfrOccludeWords[3], 0u, __ATOMIC_SEQ_CST);
        __atomic_store_n(&dfrOccludeWords[4], 0u, __ATOMIC_SEQ_CST);
        __atomic_store_n(&dfrOccludeWords[2], seq + 1u, __ATOMIC_SEQ_CST);
        ::munmap(dfrOccludeWords, 72u * sizeof(u32));
        dfrOccludeWords = nullptr;
    }
    if (dfrOccludeFd >= 0) {
        ::close(dfrOccludeFd);
        dfrOccludeFd = -1;
    }
    lastDfrOccludeCount[0] = 0;
    lastDfrOccludeCount[1] = 0;
}

}
