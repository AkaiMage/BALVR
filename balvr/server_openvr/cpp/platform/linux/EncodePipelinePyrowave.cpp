#include "EncodePipelinePyrowave.h"

#include "BALVR-common/packet_types.h"
#include "balvr_server/Logger.h"
#include "balvr_server/Settings.h"
#include "balvr_server/bindings.h"

#include <algorithm>
#include <cstring>
#include <stdexcept>
#include <string>
#include <unistd.h>

#ifdef BALVR_HAS_PYROWAVE
#include <pyrowave/pyrowave.h>
#endif

namespace balvr {

namespace {

#ifdef BALVR_HAS_PYROWAVE
void checkPyrowave(pyrowave_result result, char const* what) {
    if (result != PYROWAVE_SUCCESS) {
        throw std::runtime_error(
            std::string("PyroWave ") + what + " failed (" + std::to_string((int)result) + ")"
        );
    }
}
#endif

size_t insetTargetBytes(uint64_t bitrateBps, int refreshRate) {
    double const rate = refreshRate > 0 ? (double)refreshRate : 90.0;
    double const bytes = (double)bitrateBps / (8.0 * rate);
    return (size_t)std::clamp(bytes, 8.0 * 1024.0, 8.0 * 1024.0 * 1024.0);
}

} // namespace

EncodePipelinePyrowave::EncodePipelinePyrowave(
    VkContext const& vkCtx,
    render::Output const& output,
    uint32_t width,
    uint32_t height,
    bool isInset
)
    : m_width(width)
    , m_height(height)
    , m_refreshRate(Settings_Instance()->m_refreshRate)
    , m_isInset(isInset) {
#ifndef BALVR_HAS_PYROWAVE
    (void)vkCtx;
    (void)output;
    throw std::runtime_error("PyroWave support was not compiled into this Linux build");
#else
    if (m_width == 0 || m_height == 0) {
        throw std::runtime_error("PyroWave resolution must be positive");
    }
    if ((m_width % 2) != 0 || (m_height % 2) != 0) {
        throw std::runtime_error("PyroWave resolution must be even");
    }
    if (Settings_Instance()->m_enableHdr) {
        throw std::runtime_error("PyroWave does not encode HDR frames");
    }
    if (output.drm.fd < 0 || output.drm.planes == 0) {
        throw std::runtime_error("PyroWave requires a valid DMA-BUF output image");
    }

    bool const chroma444
        = m_isInset || Settings_Instance()->m_pyrowaveChroma == PYROWAVE_CHROMA_SUBSAMPLING_444;

    // Match the exact GPU selected by VkContext via deviceUUID + driverUUID.
    VkPhysicalDeviceIDProperties idProps {};
    idProps.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
    VkPhysicalDeviceProperties2 props2 {};
    props2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
    props2.pNext = &idProps;
    vkGetPhysicalDeviceProperties2(vkCtx.physDev, &props2);

    pyrowave_uuid devUuid {};
    pyrowave_uuid drvUuid {};
    memcpy(devUuid.uuid, idProps.deviceUUID, VK_UUID_SIZE);
    memcpy(drvUuid.uuid, idProps.driverUUID, VK_UUID_SIZE);

    pyrowave_device pyroDevice = nullptr;
    auto devRes = pyrowave_create_device_by_compat(
        0, 0, &devUuid, &drvUuid, nullptr, VK_QUEUE_GLOBAL_PRIORITY_REALTIME, &pyroDevice
    );
    if (devRes != PYROWAVE_SUCCESS) {
        Warn("PyroWave create_device_by_compat failed (%d), falling back to default device", (int)devRes);
        checkPyrowave(pyrowave_create_default_device(&pyroDevice), "create_default_device");
    }
    m_device = pyroDevice;

    try {
        checkPyrowave(
            pyrowave_device_set_queue_type(pyroDevice, VK_QUEUE_COMPUTE_BIT), "set_queue_type"
        );

        pyrowave_encoder_create_info encoderInfo {};
        encoderInfo.device = pyroDevice;
        encoderInfo.width = (int)m_width;
        encoderInfo.height = (int)m_height;
        encoderInfo.chroma
            = chroma444 ? PYROWAVE_CHROMA_SUBSAMPLING_444 : PYROWAVE_CHROMA_SUBSAMPLING_420;
        pyrowave_encoder encoder = nullptr;
        checkPyrowave(pyrowave_encoder_create(&encoderInfo, &encoder), "encoder_create");
        m_encoder = encoder;

        int dupFd = dup(output.drm.fd);
        if (dupFd < 0) {
            throw std::runtime_error("PyroWave dup(drm.fd) failed");
        }

        std::vector<VkSubresourceLayout> planeLayouts(output.drm.planes);
        for (uint32_t i = 0; i < output.drm.planes; ++i) {
            planeLayouts[i] = {};
            planeLayouts[i].offset = output.drm.offsets[i];
            planeLayouts[i].rowPitch = output.drm.strides[i];
            // Spec requires size, arrayPitch (when arrayLayers==1), and depthPitch to be 0 on import.
            planeLayouts[i].size = 0;
            planeLayouts[i].arrayPitch = 0;
            planeLayouts[i].depthPitch = 0;
        }

        VkImageDrmFormatModifierExplicitCreateInfoEXT modInfo {};
        modInfo.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT;
        modInfo.drmFormatModifier = output.drm.modifier;
        modInfo.drmFormatModifierPlaneCount = output.drm.planes;
        modInfo.pPlaneLayouts = planeLayouts.data();

        VkImageCreateInfo imgCI {};
        imgCI.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        imgCI.pNext = &modInfo;
        imgCI.imageType = VK_IMAGE_TYPE_2D;
        imgCI.format = output.imageCI.format;
        imgCI.extent = { m_width, m_height, 1 };
        imgCI.mipLevels = 1;
        imgCI.arrayLayers = 1;
        imgCI.samples = VK_SAMPLE_COUNT_1_BIT;
        imgCI.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
        imgCI.usage = VK_IMAGE_USAGE_SAMPLED_BIT;
        imgCI.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        imgCI.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

        pyrowave_image_create_info imageInfo {};
        imageInfo.device = pyroDevice;
        imageInfo.external_handle = (pyrowave_os_handle)(uintptr_t)dupFd;
        imageInfo.handle_type = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        imageInfo.image_create_info = &imgCI;

        pyrowave_image pyroImage = nullptr;
        auto imgRes = pyrowave_image_create(&imageInfo, &pyroImage);
        if (imgRes != PYROWAVE_SUCCESS) {
            close(dupFd);
            checkPyrowave(imgRes, "image_create");
        }
        m_image = pyroImage;

        if (m_isInset) {
            m_insetBitrateBps
                = (uint64_t)Settings_Instance()->m_fovealInsetBitrateMbps * 1'000'000ULL;
            m_insetTargetBytes = insetTargetBytes(m_insetBitrateBps, m_refreshRate);
        } else {
            struct PyrowaveStreamConfig {
                char magic[4];
                uint32_t width;
                uint32_t height;
                uint32_t chroma;
            } streamConfig = {
                { 'P', 'W', 'V', '1' }, m_width, m_height, (uint32_t)encoderInfo.chroma
            };
            SetVideoConfigNals(
                reinterpret_cast<unsigned char const*>(&streamConfig),
                (int)sizeof(streamConfig),
                BALVR_CODEC_PYROWAVE
            );
        }

        char const* priority = "medium";
        switch (pyrowave_device_get_global_priority(pyroDevice)) {
        case VK_QUEUE_GLOBAL_PRIORITY_REALTIME:
            priority = "realtime";
            break;
        case VK_QUEUE_GLOBAL_PRIORITY_HIGH:
            priority = "high";
            break;
        case VK_QUEUE_GLOBAL_PRIORITY_LOW:
            priority = "low";
            break;
        default:
            break;
        }
        Info(
            "PyroWave %s ready (Linux DMA-BUF): %ux%u %s, async compute, queue priority %s",
            m_isInset ? "foveal inset encoder" : "encoder",
            m_width,
            m_height,
            chroma444 ? "4:4:4" : "4:2:0",
            priority
        );
    } catch (...) {
        if (m_encoder) {
            pyrowave_encoder_destroy((pyrowave_encoder)m_encoder);
            m_encoder = nullptr;
        }
        if (m_image) {
            pyrowave_image_destroy((pyrowave_image)m_image);
            m_image = nullptr;
        }
        if (m_device) {
            pyrowave_device_destroy((pyrowave_device)m_device);
            m_device = nullptr;
        }
        throw;
    }
#endif
}

EncodePipelinePyrowave::~EncodePipelinePyrowave() {
#ifdef BALVR_HAS_PYROWAVE
    if (m_encoder) {
        pyrowave_encoder_destroy((pyrowave_encoder)m_encoder);
        m_encoder = nullptr;
    }
    if (m_image) {
        pyrowave_image_destroy((pyrowave_image)m_image);
        m_image = nullptr;
    }
    if (m_device) {
        pyrowave_device_destroy((pyrowave_device)m_device);
        m_device = nullptr;
    }
#endif
}

int EncodePipelinePyrowave::GetCodec() { return BALVR_CODEC_PYROWAVE; }

void EncodePipelinePyrowave::SetParams(FfiDynamicEncoderParams params) {
    if (params.updated && params.bitrate_bps > 0) {
        m_bitrateBps = params.bitrate_bps;
        if (params.framerate > 1.0f) {
            m_framerate = params.framerate;
        }
    }
}

void EncodePipelinePyrowave::PushFrame(uint64_t targetTimestampNs, bool idr) {
    (void)idr;
    m_framedSize = 0;
    m_lastPts = targetTimestampNs;
#ifdef BALVR_HAS_PYROWAVE
    if (!m_encoder || !m_image) {
        return;
    }

    float const framerate = m_framerate > 1.0f ? m_framerate : (float)m_refreshRate;
    uint64_t const bitrate = m_bitrateBps != 0 ? m_bitrateBps : 30'000'000ULL;
    size_t targetBytes = (size_t)((double)bitrate / (8.0 * (double)framerate));
    targetBytes = std::clamp(targetBytes, size_t(64 * 1024), size_t(8 * 1024 * 1024));
    if (targetBytes != m_loggedTarget) {
        m_loggedTarget = targetBytes;
        Info(
            "PyroWave target %zu bytes (%.1f Mbps at %.1f fps)",
            targetBytes,
            (double)bitrate / 1e6,
            (double)framerate
        );
    }

    try {
        m_framedSize = encodeAndPacketize(targetBytes);
    } catch (std::exception const& e) {
        Error("PyroWave encode failed: %s", e.what());
        m_framedSize = 0;
    }
#endif
}

bool EncodePipelinePyrowave::GetEncoded(FramePacket& packet) {
    if (m_framedSize == 0) {
        return false;
    }
    packet.data = m_framed.data();
    packet.size = (int)m_framedSize;
    packet.pts = m_lastPts;
    packet.isIDR = true;
    m_framedSize = 0;
    return true;
}

void EncodePipelinePyrowave::TransmitInset(
    uint64_t targetTimestampNs, uint16_t const origins[2][2]
) {
#ifdef BALVR_HAS_PYROWAVE
    if (!m_isInset || !m_encoder || !m_image) {
        return;
    }

    uint64_t const adaptiveBps = GetFovealInsetBitrateBps();
    if (adaptiveBps != 0 && adaptiveBps != m_insetBitrateBps) {
        m_insetBitrateBps = adaptiveBps;
        m_insetTargetBytes = insetTargetBytes(m_insetBitrateBps, m_refreshRate);
    }

    auto const start = std::chrono::steady_clock::now();
    size_t size = 0;
    try {
        size = encodeAndPacketize(m_insetTargetBytes);
    } catch (std::exception const& e) {
        Error("PyroWave foveal inset encode failed: %s", e.what());
        return;
    }
    if (size == 0) {
        return;
    }
    double const encodeMs
        = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - start)
              .count();

    if (!m_insetFirstLogged) {
        m_insetFirstLogged = true;
        Info(
            "Foveal inset (Linux DMA-BUF): S=%u, target %zu bytes (%.0f Mbps at %d Hz), first "
            "rects left (%u, %u) right (%u, %u) eye-local",
            m_height,
            m_insetTargetBytes,
            (double)m_insetBitrateBps / 1e6,
            m_refreshRate,
            origins[0][0],
            origins[0][1],
            origins[1][0],
            origins[1][1]
        );
    }

    InsetVideoSend(
        targetTimestampNs,
        m_framed.data(),
        (int)size,
        origins[0][0],
        origins[0][1],
        origins[1][0],
        origins[1][1]
    );
    reportInset(size, encodeMs);
#else
    (void)targetTimestampNs;
    (void)origins;
#endif
}

size_t EncodePipelinePyrowave::encodeAndPacketize(size_t targetBytes) {
#ifndef BALVR_HAS_PYROWAVE
    (void)targetBytes;
    return 0;
#else
    pyrowave_image_view view {};
    checkPyrowave(
        pyrowave_image_get_image_view(
            (pyrowave_image)m_image, VK_IMAGE_ASPECT_COLOR_BIT, VK_IMAGE_USAGE_SAMPLED_BIT, &view
        ),
        "get_image_view"
    );

    pyrowave_gpu_external_reference externalRef {};
    externalRef.image = (pyrowave_image)m_image;
    externalRef.queue_family_index = VK_QUEUE_FAMILY_EXTERNAL;

    pyrowave_gpu_sync_operation acquire {};
    acquire.images = &externalRef;
    acquire.num_images = 1;

    pyrowave_gpu_sync_operation release {};
    release.images = &externalRef;
    release.num_images = 1;

    pyrowave_scaled_encode_info scaling {};
    scaling.view = view;
    scaling.input_color_space = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
    scaling.output_color_space = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
    scaling.intermediate_plane_format = VK_FORMAT_R8_UNORM;
    scaling.ycbcr_chroma_midpoint = 128.0f / 255.0f;
    scaling.skip_dither = true;

    pyrowave_rate_control rateControl {};
    rateControl.maximum_bitstream_size = targetBytes;

    checkPyrowave(
        pyrowave_encoder_encode_gpu_scaled(
            (pyrowave_encoder)m_encoder, &acquire, &release, &scaling, &rateControl
        ),
        "encode_gpu_scaled"
    );

    size_t packetCount = 0;
    checkPyrowave(
        pyrowave_encoder_compute_num_packets((pyrowave_encoder)m_encoder, targetBytes, &packetCount),
        "compute_num_packets"
    );
    if (packetCount == 0) {
        Warn("PyroWave produced no packets");
        return 0;
    }

    if (packetCount == 1) {
        if (m_framed.size() < 4 + targetBytes) {
            m_framed.resize(4 + targetBytes);
        }
        pyrowave_packet packet {};
        size_t writtenPackets = 0;
        checkPyrowave(
            pyrowave_encoder_packetize(
                (pyrowave_encoder)m_encoder,
                &packet,
                targetBytes,
                &writtenPackets,
                m_framed.data() + 4,
                targetBytes
            ),
            "packetize"
        );
        if (writtenPackets != 1 || packet.offset + packet.size > targetBytes) {
            throw std::runtime_error("PyroWave packet exceeds bitstream buffer");
        }
        if (packet.offset != 0) {
            memmove(m_framed.data() + 4, m_framed.data() + 4 + packet.offset, packet.size);
        }
        uint32_t size = (uint32_t)packet.size;
        memcpy(m_framed.data(), &size, sizeof(size));
        return sizeof(size) + packet.size;
    }

    size_t const metaBytes = packetCount * sizeof(pyrowave_packet);
    if (m_packetMetaBuf.size() < metaBytes) {
        m_packetMetaBuf.resize(metaBytes);
    }
    auto* packets = reinterpret_cast<pyrowave_packet*>(m_packetMetaBuf.data());
    if (m_bitstream.size() < targetBytes) {
        m_bitstream.resize(targetBytes);
    }
    size_t writtenPackets = 0;
    checkPyrowave(
        pyrowave_encoder_packetize(
            (pyrowave_encoder)m_encoder,
            packets,
            targetBytes,
            &writtenPackets,
            m_bitstream.data(),
            targetBytes
        ),
        "packetize"
    );

    size_t totalFramed = 0;
    for (size_t i = 0; i < writtenPackets; ++i) {
        auto const& packet = packets[i];
        if (packet.offset + packet.size > targetBytes) {
            throw std::runtime_error("PyroWave packet exceeds bitstream buffer");
        }
        totalFramed += sizeof(uint32_t) + packet.size;
    }
    if (m_framed.size() < totalFramed) {
        m_framed.resize(totalFramed);
    }
    uint8_t* dst = m_framed.data();
    for (size_t i = 0; i < writtenPackets; ++i) {
        auto const& packet = packets[i];
        uint32_t const size = (uint32_t)packet.size;
        memcpy(dst, &size, sizeof(size));
        dst += sizeof(size);
        memcpy(dst, m_bitstream.data() + packet.offset, packet.size);
        dst += packet.size;
    }
    return totalFramed;
#endif
}

void EncodePipelinePyrowave::reportInset(size_t bytes, double encodeMs) {
    m_insetReport.frames++;
    m_insetReport.bytes += bytes;
    m_insetReport.encodeSumMs += encodeMs;
    m_insetReport.encodeMaxMs = std::max(m_insetReport.encodeMaxMs, encodeMs);

    double const elapsedS
        = std::chrono::duration<double>(std::chrono::steady_clock::now() - m_insetReport.start)
              .count();
    if (elapsedS < 5.0) {
        return;
    }
    Info(
        "Foveal inset over %.0f s: %d frames sent, %.0f bytes avg (target %zu), encode %.2f ms avg "
        "(worst %.2f ms)",
        elapsedS,
        m_insetReport.frames,
        (double)m_insetReport.bytes / m_insetReport.frames,
        m_insetTargetBytes,
        m_insetReport.encodeSumMs / m_insetReport.frames,
        m_insetReport.encodeMaxMs
    );
    m_insetReport = InsetReport {};
}

} // namespace balvr
