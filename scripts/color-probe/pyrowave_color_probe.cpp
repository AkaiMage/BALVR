// Encodes the same RGB patch grid as amf_color_probe.cpp the way BALVR's foveal inset encoder
// does (D3D11 RGBA8 texture shared with PyroWave, encode_gpu_scaled with sRGB in and out, 8-bit
// planes, chroma midpoint 128/255, no dither, 4:4:4) and decodes it back to Y, Cb, Cr planes, so
// the inset's conversion and coding can be compared with the patch colors.
//
// Build (x64 MSVC developer prompt, from the repository root):
//   cl /nologo /EHsc /std:c++17 /O2 /I deps/pyrowave/install/include/pyrowave
//      /I deps/pyrowave/Granite/third_party/khronos/vulkan-headers/include
//      scripts/color-probe/pyrowave_color_probe.cpp deps/pyrowave/install/lib/pyrowave-shared.lib
//      d3d11.lib dxgi.lib /Fe:pyrowave_color_probe.exe
// Run (libpyrowave-shared-1.dll next to the exe):
//   pyrowave_color_probe OUT.yuv444 [BYTES_PER_PIXEL]
// OUT.yuv444 holds the decoded 1024 x 1024 Y, Cb and Cr planes, one after the other. The
// bitstream budget defaults to 2.6 bytes per pixel, the inset's at 600 Mbps for 2 x 400 x 400.

#define WIN32_LEAN_AND_MEAN
#include <windows.h>

#include <d3d11_4.h>
#include <dxgi1_2.h>
#include <wrl/client.h>

#include <vulkan/vulkan.h>

#include "pyrowave.h"

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <random>
#include <vector>

using Microsoft::WRL::ComPtr;

constexpr int kSize = 1024;
constexpr int kPatch = 16;
constexpr int kGrid = kSize / kPatch;

#define CHECK_PYRO(call)                                                                           \
    do {                                                                                           \
        pyrowave_result r_ = (call);                                                               \
        if (r_ != PYROWAVE_SUCCESS) {                                                              \
            fprintf(stderr, "%s failed: %d\n", #call, (int)r_);                                    \
            return 1;                                                                              \
        }                                                                                          \
    } while (0)

#define CHECK_HR(call)                                                                             \
    do {                                                                                           \
        HRESULT hr_ = (call);                                                                      \
        if (FAILED(hr_)) {                                                                         \
            fprintf(stderr, "%s failed: 0x%08lx\n", #call, (unsigned long)hr_);                    \
            return 1;                                                                              \
        }                                                                                          \
    } while (0)

// Same patch colors as amf_color_probe.cpp with 16-pixel patches.
static std::vector<uint8_t> PatchColors() {
    std::vector<uint8_t> colors;
    auto add = [&](int r, int g, int b) {
        colors.push_back((uint8_t)r);
        colors.push_back((uint8_t)g);
        colors.push_back((uint8_t)b);
    };
    for (int v = 0; v < 256; v++) add(v, v, v);
    for (int v = 0; v < 256; v++) add(v, 0, 0);
    for (int v = 0; v < 256; v++) add(0, v, 0);
    for (int v = 0; v < 256; v++) add(0, 0, v);
    std::mt19937 rng(1234);
    while (colors.size() < (size_t)kGrid * kGrid * 3) add(rng() & 255, rng() & 255, rng() & 255);
    return colors;
}

int main(int argc, char** argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s OUT.yuv444 [BYTES_PER_PIXEL]\n", argv[0]);
        return 2;
    }
    const double bytesPerPixel = argc > 2 ? atof(argv[2]) : 2.6;
    const size_t budget = (size_t)(bytesPerPixel * kSize * kSize);

    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    CHECK_HR(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, 0, nullptr, 0,
                               D3D11_SDK_VERSION, &device, nullptr, &context));
    ComPtr<ID3D11Device5> device5;
    ComPtr<ID3D11DeviceContext4> context4;
    CHECK_HR(device.As(&device5));
    CHECK_HR(context.As(&context4));
    ComPtr<IDXGIDevice> dxgiDevice;
    CHECK_HR(device.As(&dxgiDevice));
    ComPtr<IDXGIAdapter> adapter;
    CHECK_HR(dxgiDevice->GetAdapter(&adapter));
    DXGI_ADAPTER_DESC adapterDesc = {};
    adapter->GetDesc(&adapterDesc);

    pyrowave_device pyroDevice = nullptr;
    CHECK_PYRO(pyrowave_create_device_by_compat(
        0, 0, nullptr, nullptr, reinterpret_cast<const pyrowave_luid*>(&adapterDesc.AdapterLuid),
        VK_QUEUE_GLOBAL_PRIORITY_MEDIUM, &pyroDevice));

    pyrowave_encoder_create_info encoderInfo = {};
    encoderInfo.device = pyroDevice;
    encoderInfo.width = kSize;
    encoderInfo.height = kSize;
    encoderInfo.chroma = PYROWAVE_CHROMA_SUBSAMPLING_444;
    pyrowave_encoder encoder = nullptr;
    CHECK_PYRO(pyrowave_encoder_create(&encoderInfo, &encoder));

    // The patch grid as RGBA8, the format the server copies the inset squares into.
    const std::vector<uint8_t> colors = PatchColors();
    std::vector<uint8_t> pixels((size_t)kSize * kSize * 4);
    for (int y = 0; y < kSize; y++) {
        for (int x = 0; x < kSize; x++) {
            const uint8_t* c = &colors[((y / kPatch) * kGrid + x / kPatch) * 3];
            uint8_t* p = &pixels[((size_t)y * kSize + x) * 4];
            p[0] = c[0];
            p[1] = c[1];
            p[2] = c[2];
            p[3] = 255;
        }
    }
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = kSize;
    desc.Height = kSize;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE;
    D3D11_SUBRESOURCE_DATA initial = {pixels.data(), kSize * 4, 0};
    ComPtr<ID3D11Texture2D> texture;
    CHECK_HR(device->CreateTexture2D(&desc, &initial, &texture));
    ComPtr<IDXGIResource1> resource;
    CHECK_HR(texture.As(&resource));
    HANDLE textureHandle = nullptr;
    CHECK_HR(resource->CreateSharedHandle(nullptr, GENERIC_ALL, nullptr, &textureHandle));

    VkImageCreateInfo imageCreateInfo = {VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO};
    imageCreateInfo.imageType = VK_IMAGE_TYPE_2D;
    imageCreateInfo.format = VK_FORMAT_R8G8B8A8_UNORM;
    imageCreateInfo.extent = {kSize, kSize, 1};
    imageCreateInfo.mipLevels = 1;
    imageCreateInfo.arrayLayers = 1;
    imageCreateInfo.samples = VK_SAMPLE_COUNT_1_BIT;
    imageCreateInfo.tiling = VK_IMAGE_TILING_OPTIMAL;
    imageCreateInfo.usage = VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    imageCreateInfo.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    pyrowave_image_create_info imageInfo = {};
    imageInfo.device = pyroDevice;
    imageInfo.external_handle = (pyrowave_os_handle)textureHandle;
    imageInfo.handle_type = VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_TEXTURE_BIT;
    imageInfo.image_create_info = &imageCreateInfo;
    pyrowave_image image = nullptr;
    CHECK_PYRO(pyrowave_image_create(&imageInfo, &image));

    // The server hands the texture over with a shared D3D11 fence; do the same.
    ComPtr<ID3D11Fence> fence;
    CHECK_HR(device5->CreateFence(0, D3D11_FENCE_FLAG_SHARED, IID_PPV_ARGS(&fence)));
    HANDLE fenceHandle = nullptr;
    CHECK_HR(fence->CreateSharedHandle(nullptr, GENERIC_ALL, nullptr, &fenceHandle));
    pyrowave_sync_object_create_info syncInfo = {};
    syncInfo.device = pyroDevice;
    syncInfo.external_handle = (pyrowave_os_handle)fenceHandle;
    syncInfo.handle_type = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D11_FENCE_BIT;
    syncInfo.semaphore_type = VK_SEMAPHORE_TYPE_TIMELINE;
    pyrowave_sync_object sync = nullptr;
    CHECK_PYRO(pyrowave_sync_object_create(&syncInfo, &sync));
    CHECK_HR(context4->Signal(fence.Get(), 1));
    context->Flush();

    pyrowave_image_view view = {};
    CHECK_PYRO(pyrowave_image_get_image_view(image, VK_IMAGE_ASPECT_COLOR_BIT,
                                             VK_IMAGE_USAGE_SAMPLED_BIT, &view));
    pyrowave_gpu_external_reference externalRef = {};
    externalRef.image = image;
    externalRef.queue_family_index = VK_QUEUE_FAMILY_EXTERNAL;
    pyrowave_gpu_sync_operation acquire = {};
    acquire.images = &externalRef;
    acquire.num_images = 1;
    acquire.sync.semaphore = pyrowave_sync_object_get_semaphore(sync);
    acquire.sync.value = 1;
    pyrowave_gpu_sync_operation release = {};
    release.sync.semaphore = acquire.sync.semaphore;
    release.sync.value = 2;

    // VideoEncoderPyrowave::Encode.
    pyrowave_scaled_encode_info scaling = {};
    scaling.view = view;
    scaling.input_color_space = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
    scaling.output_color_space = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
    scaling.intermediate_plane_format = VK_FORMAT_R8_UNORM;
    scaling.ycbcr_chroma_midpoint = 128.0f / 255.0f;
    scaling.skip_dither = true;
    pyrowave_rate_control rateControl = {};
    rateControl.maximum_bitstream_size = budget;
    CHECK_PYRO(pyrowave_encoder_encode_gpu_scaled(encoder, &acquire, &release, &scaling,
                                                  &rateControl));

    size_t packetCount = 0;
    CHECK_PYRO(pyrowave_encoder_compute_num_packets(encoder, budget, &packetCount));
    std::vector<pyrowave_packet> packets(packetCount);
    std::vector<uint8_t> bitstream(budget);
    size_t written = 0;
    CHECK_PYRO(pyrowave_encoder_packetize(encoder, packets.data(), budget, &written,
                                          bitstream.data(), bitstream.size()));
    size_t totalBytes = 0;
    for (size_t i = 0; i < written; i++) totalBytes += packets[i].size;

    pyrowave_decoder_create_info decoderInfo = {};
    decoderInfo.device = pyroDevice;
    decoderInfo.width = kSize;
    decoderInfo.height = kSize;
    decoderInfo.chroma = PYROWAVE_CHROMA_SUBSAMPLING_444;
    pyrowave_decoder decoder = nullptr;
    CHECK_PYRO(pyrowave_decoder_create(&decoderInfo, &decoder));
    for (size_t i = 0; i < written; i++) {
        CHECK_PYRO(pyrowave_decoder_push_packet(decoder, bitstream.data() + packets[i].offset,
                                                packets[i].size));
    }
    if (!pyrowave_decoder_decode_is_ready(decoder, false)) {
        fprintf(stderr, "decoder not ready\n");
        return 1;
    }
    std::vector<uint8_t> planes((size_t)kSize * kSize * 3);
    pyrowave_cpu_buffer out = {};
    out.format = PYROWAVE_CPU_BUFFER_FORMAT_YUV444P;
    out.width = kSize;
    out.height = kSize;
    for (int p = 0; p < 3; p++) {
        out.data[p] = planes.data() + (size_t)p * kSize * kSize;
        out.row_stride_in_bytes[p] = kSize;
        out.plane_size_in_bytes[p] = (size_t)kSize * kSize;
    }
    CHECK_PYRO(pyrowave_decoder_decode_cpu_buffer_synchronous(decoder, &out));

    FILE* f = fopen(argv[1], "wb");
    fwrite(planes.data(), 1, planes.size(), f);
    fclose(f);
    printf("wrote %s: %zu of %zu budget bytes in %zu packets\n", argv[1], totalBytes, budget,
           written);

    pyrowave_decoder_destroy(decoder);
    pyrowave_encoder_destroy(encoder);
    pyrowave_sync_object_destroy(sync);
    pyrowave_image_destroy(image);
    return 0;
}
