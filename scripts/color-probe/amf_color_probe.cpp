// Encodes a grid of known RGB patches with the AMF H.264 encoder, using the color properties of
// ALVR's VideoEncoderAMF (RGBA input converted inside the encoder, full range, BT.709 output
// profile), so the YCbCr that AMF produces and the VUI it signals can be measured.
//
// Build (x64 MSVC developer prompt, from the repository root):
//   cl /nologo /EHsc /std:c++17 /O2 /I alvr/server_openvr/cpp/shared/amf/public/include
//      scripts/color-probe/amf_color_probe.cpp /Fe:amf_color_probe.exe
// Run:
//   amf_color_probe OUT.h264 PATCHES.bin [PATCH_SIZE]
// PATCHES.bin receives the patch colors as RGB bytes, row-major over the patch grid of the
// 1024 x 1024 picture. The default 16 x 16 patches are aligned to macroblocks, so their means
// are exact up to quantization; small patches (e.g. 4) exercise chroma reconstruction.

#include "components/VideoEncoderVCE.h"
#include "core/Factory.h"

#include <windows.h>

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <random>
#include <string>
#include <vector>

constexpr int kSize = 1024;

static std::vector<uint8_t> PatchColors(int grid) {
    std::vector<uint8_t> colors;
    auto add = [&](int r, int g, int b) {
        colors.push_back((uint8_t)r);
        colors.push_back((uint8_t)g);
        colors.push_back((uint8_t)b);
    };
    // Gray, red, green and blue ramps cover every code value; the rest is random.
    for (int v = 0; v < 256; v++) add(v, v, v);
    for (int v = 0; v < 256; v++) add(v, 0, 0);
    for (int v = 0; v < 256; v++) add(0, v, 0);
    for (int v = 0; v < 256; v++) add(0, 0, v);
    std::mt19937 rng(1234);
    while (colors.size() < (size_t)grid * grid * 3) add(rng() & 255, rng() & 255, rng() & 255);
    return colors;
}

static int Fail(const char* what, AMF_RESULT result) {
    fprintf(stderr, "%s failed: %d\n", what, (int)result);
    return 1;
}

int main(int argc, char** argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: %s OUT.h264 PATCHES.bin [PATCH_SIZE]\n", argv[0]);
        return 2;
    }
    const int patch = argc > 3 ? atoi(argv[3]) : 16;
    const int grid = kSize / patch;

    HMODULE lib = LoadLibraryW(AMF_DLL_NAME);
    if (!lib) {
        fprintf(stderr, "cannot load %ls\n", AMF_DLL_NAME);
        return 1;
    }
    auto init = (AMFInit_Fn)GetProcAddress(lib, AMF_INIT_FUNCTION_NAME);
    amf::AMFFactory* factory = nullptr;
    AMF_RESULT res = init(AMF_FULL_VERSION, &factory);
    if (res != AMF_OK) return Fail("AMFInit", res);

    amf::AMFContextPtr context;
    if ((res = factory->CreateContext(&context)) != AMF_OK) return Fail("CreateContext", res);
    if ((res = context->InitDX11(nullptr)) != AMF_OK) return Fail("InitDX11", res);

    amf::AMFComponentPtr encoder;
    res = factory->CreateComponent(context, AMFVideoEncoderVCE_AVC, &encoder);
    if (res != AMF_OK) return Fail("CreateComponent", res);

    // VideoEncoderAMF::MakeEncoder, H.264, SDR, no preprocessor (the session default).
    encoder->SetProperty(AMF_VIDEO_ENCODER_USAGE, AMF_VIDEO_ENCODER_USAGE_ULTRA_LOW_LATENCY);
    encoder->SetProperty(AMF_VIDEO_ENCODER_PROFILE, AMF_VIDEO_ENCODER_PROFILE_HIGH);
    encoder->SetProperty(AMF_VIDEO_ENCODER_FRAMESIZE, ::AMFConstructSize(kSize, kSize));
    encoder->SetProperty(AMF_VIDEO_ENCODER_FRAMERATE, ::AMFConstructRate(90, 1));
    encoder->SetProperty(AMF_VIDEO_ENCODER_B_PIC_PATTERN, 0);
    encoder->SetProperty(AMF_VIDEO_ENCODER_FULL_RANGE_COLOR, true);
    encoder->SetProperty(
        AMF_VIDEO_ENCODER_OUTPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_709
    );
    encoder->SetProperty(
        AMF_VIDEO_ENCODER_OUTPUT_TRANSFER_CHARACTERISTIC, AMF_COLOR_TRANSFER_CHARACTERISTIC_GAMMA22
    );
    encoder->SetProperty(AMF_VIDEO_ENCODER_OUTPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT709);
    // Near-lossless so patch means measure the color conversion, not the quantizer.
    encoder->SetProperty(
        AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD, AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_CONSTANT_QP
    );
    encoder->SetProperty(AMF_VIDEO_ENCODER_QP_I, (amf_int64)1);
    encoder->SetProperty(AMF_VIDEO_ENCODER_MIN_QP, (amf_int64)0);
    if ((res = encoder->Init(amf::AMF_SURFACE_RGBA, kSize, kSize)) != AMF_OK) {
        return Fail("encoder Init", res);
    }

    const std::vector<uint8_t> colors = PatchColors(grid);
    amf::AMFSurfacePtr surface;
    res = context->AllocSurface(amf::AMF_MEMORY_HOST, amf::AMF_SURFACE_RGBA, kSize, kSize, &surface);
    if (res != AMF_OK) return Fail("AllocSurface", res);
    amf::AMFPlanePtr plane = surface->GetPlaneAt(0);
    const int pitch = plane->GetHPitch();
    auto* pixels = static_cast<uint8_t*>(plane->GetNative());
    for (int y = 0; y < kSize; y++) {
        for (int x = 0; x < kSize; x++) {
            const uint8_t* c = &colors[((y / patch) * grid + x / patch) * 3];
            uint8_t* p = pixels + y * pitch + x * 4;
            p[0] = c[0];
            p[1] = c[1];
            p[2] = c[2];
            p[3] = 255;
        }
    }
    // ALVR copies its frame into an AMF DX11 surface; do the same.
    if ((res = surface->Convert(amf::AMF_MEMORY_DX11)) != AMF_OK) return Fail("Convert", res);
    if ((res = encoder->SubmitInput(surface)) != AMF_OK) return Fail("SubmitInput", res);
    encoder->Drain();

    FILE* out = fopen(argv[1], "wb");
    for (int attempt = 0; attempt < 2000; attempt++) {
        amf::AMFDataPtr data;
        res = encoder->QueryOutput(&data);
        if (res == AMF_EOF) break;
        if (data) {
            amf::AMFBufferPtr buffer(data);
            fwrite(buffer->GetNative(), 1, buffer->GetSize(), out);
        } else {
            Sleep(1);
        }
    }
    fclose(out);
    FILE* patches = fopen(argv[2], "wb");
    fwrite(colors.data(), 1, colors.size(), patches);
    fclose(patches);

    encoder->Terminate();
    context->Terminate();
    printf("wrote %s\n", argv[1]);
    return 0;
}
