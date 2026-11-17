// Encodes a grid of known RGB patches with the AMF H.264 encoder, using the color properties of
// BALVR's VideoEncoderAMF (RGBA input converted inside the encoder, full range, BT.709 output
// profile), so the YCbCr that AMF produces and the VUI it signals can be measured.
//
// Build (x64 MSVC developer prompt, from the repository root):
//   cl /nologo /EHsc /std:c++17 /O2 /I balvr/server_openvr/cpp/shared/amf/public/include
//      /I balvr/server_openvr/cpp/platform/win32 scripts/color-probe/amf_color_probe.cpp
//      balvr/server_openvr/cpp/platform/win32/RgbToNv12.cpp d3d11.lib ole32.lib
//      /Fe:amf_color_probe.exe
// Run:
//   amf_color_probe OUT.h264 PATCHES.bin [PATCH_SIZE [QP [converter|shader]]]
// PATCHES.bin receives the patch colors as RGB bytes, row-major over the patch grid of the
// 1024 x 1024 picture. The default 16 x 16 patches are aligned to macroblocks, so their means
// are exact up to quantization; small patches (e.g. 4) exercise chroma reconstruction. QP
// defaults to 1. "converter" converts RGBA to NV12 with an AMFVideoConverter set to full-range
// BT.709 before the encoder; "shader" converts with the server's RgbToNv12 (run from the
// repository root, it loads the compiled shaders from balvr/server_openvr/cpp/platform/win32).
// Without either, the encoder converts, as BALVR did before RgbToNv12. With PATCH_SIZE 0,
// PATCHES.bin is instead read as a sequence of 1024 x 1024 RGBA frames to encode.

#include "RgbToNv12.h"

#include "components/VideoConverter.h"
#include "components/VideoEncoderVCE.h"
#include "core/Factory.h"
#include <d3d11.h>
#include <fstream>
#include <iterator>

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
    for (int v = 0; v < 256; v++)
        add(v, v, v);
    for (int v = 0; v < 256; v++)
        add(v, 0, 0);
    for (int v = 0; v < 256; v++)
        add(0, v, 0);
    for (int v = 0; v < 256; v++)
        add(0, 0, v);
    std::mt19937 rng(1234);
    while (colors.size() < (size_t)grid * grid * 3)
        add(rng() & 255, rng() & 255, rng() & 255);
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
    const int grid = patch > 0 ? kSize / patch : 0;
    const int qp = argc > 4 ? atoi(argv[4]) : 1;
    const std::string mode = argc > 5 ? argv[5] : "";
    const bool useConverter = mode == "converter";
    const bool useShader = mode == "shader";
    const auto encoderInput
        = useConverter || useShader ? amf::AMF_SURFACE_NV12 : amf::AMF_SURFACE_RGBA;

    HMODULE lib = LoadLibraryW(AMF_DLL_NAME);
    if (!lib) {
        fprintf(stderr, "cannot load %ls\n", AMF_DLL_NAME);
        return 1;
    }
    auto init = (AMFInit_Fn)GetProcAddress(lib, AMF_INIT_FUNCTION_NAME);
    amf::AMFFactory* factory = nullptr;
    AMF_RESULT res = init(AMF_FULL_VERSION, &factory);
    if (res != AMF_OK)
        return Fail("AMFInit", res);

    amf::AMFContextPtr context;
    if ((res = factory->CreateContext(&context)) != AMF_OK)
        return Fail("CreateContext", res);
    if ((res = context->InitDX11(nullptr)) != AMF_OK)
        return Fail("InitDX11", res);

    amf::AMFComponentPtr encoder;
    res = factory->CreateComponent(context, AMFVideoEncoderVCE_AVC, &encoder);
    if (res != AMF_OK)
        return Fail("CreateComponent", res);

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
    encoder->SetProperty(AMF_VIDEO_ENCODER_QP_I, (amf_int64)qp);
    encoder->SetProperty(AMF_VIDEO_ENCODER_QP_P, (amf_int64)qp);
    encoder->SetProperty(AMF_VIDEO_ENCODER_MIN_QP, (amf_int64)0);
    if (useShader) {
        // VideoEncoderAMF::MakeEncoder with RgbToNv12.
        encoder->SetProperty(
            AMF_VIDEO_ENCODER_INPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_709
        );
    }
    if ((res = encoder->Init(encoderInput, kSize, kSize)) != AMF_OK) {
        return Fail("encoder Init", res);
    }

    std::unique_ptr<RgbToNv12> rgbToNv12;
    ID3D11DeviceContext* d3dContext = nullptr;
    if (useShader) {
        auto readFile = [](const char* path) {
            std::ifstream file(path, std::ios::binary);
            return std::vector<uint8_t>(std::istreambuf_iterator<char>(file), {});
        };
        auto* device = static_cast<ID3D11Device*>(context->GetDX11Device());
        device->GetImmediateContext(&d3dContext);
        rgbToNv12 = std::make_unique<RgbToNv12>(
            device,
            readFile("balvr/server_openvr/cpp/platform/win32/QuadVertexShader.cso"),
            readFile("balvr/server_openvr/cpp/platform/win32/RgbToNv12PixelShader.cso"),
            kSize,
            kSize
        );
    }

    amf::AMFComponentPtr converter;
    if (useConverter) {
        res = factory->CreateComponent(context, AMFVideoConverter, &converter);
        if (res != AMF_OK)
            return Fail("CreateComponent converter", res);
        converter->SetProperty(AMF_VIDEO_CONVERTER_MEMORY_TYPE, amf::AMF_MEMORY_DX11);
        converter->SetProperty(AMF_VIDEO_CONVERTER_OUTPUT_FORMAT, amf::AMF_SURFACE_NV12);
        converter->SetProperty(AMF_VIDEO_CONVERTER_OUTPUT_SIZE, ::AMFConstructSize(kSize, kSize));
        converter->SetProperty(
            AMF_VIDEO_CONVERTER_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_709
        );
        converter->SetProperty(AMF_VIDEO_CONVERTER_OUTPUT_COLOR_RANGE, AMF_COLOR_RANGE_FULL);
        if ((res = converter->Init(amf::AMF_SURFACE_RGBA, kSize, kSize)) != AMF_OK) {
            return Fail("converter Init", res);
        }
    }

    // PATCH_SIZE 0 encodes the 1024 x 1024 RGBA frames in the file named by PATCHES.bin as one
    // IDR followed by P frames at QP, for real content (see the header).
    std::vector<uint8_t> frames;
    int frameCount = 1;
    std::vector<uint8_t> colors;
    if (patch == 0) {
        FILE* in = fopen(argv[2], "rb");
        if (!in) {
            fprintf(stderr, "cannot open %s\n", argv[2]);
            return 1;
        }
        fseek(in, 0, SEEK_END);
        frames.resize((size_t)ftell(in));
        fseek(in, 0, SEEK_SET);
        fread(frames.data(), 1, frames.size(), in);
        fclose(in);
        frameCount = (int)(frames.size() / ((size_t)kSize * kSize * 4));
    } else {
        colors = PatchColors(grid);
    }

    FILE* out = fopen(argv[1], "wb");
    auto drainOutput = [&](bool untilEof) {
        for (int attempt = 0; attempt < 2000; attempt++) {
            amf::AMFDataPtr data;
            AMF_RESULT r = encoder->QueryOutput(&data);
            if (r == AMF_EOF)
                return;
            if (data) {
                amf::AMFBufferPtr buffer(data);
                fwrite(buffer->GetNative(), 1, buffer->GetSize(), out);
                if (!untilEof)
                    return;
            } else {
                Sleep(1);
            }
        }
    };
    for (int frame = 0; frame < frameCount; frame++) {
        amf::AMFSurfacePtr surface;
        res = context->AllocSurface(
            amf::AMF_MEMORY_HOST, amf::AMF_SURFACE_RGBA, kSize, kSize, &surface
        );
        if (res != AMF_OK)
            return Fail("AllocSurface", res);
        amf::AMFPlanePtr plane = surface->GetPlaneAt(0);
        const int pitch = plane->GetHPitch();
        auto* pixels = static_cast<uint8_t*>(plane->GetNative());
        for (int y = 0; y < kSize; y++) {
            for (int x = 0; x < kSize; x++) {
                uint8_t* p = pixels + y * pitch + x * 4;
                if (patch == 0) {
                    memcpy(p, &frames[(((size_t)frame * kSize + y) * kSize + x) * 4], 4);
                } else {
                    const uint8_t* c = &colors[((y / patch) * grid + x / patch) * 3];
                    p[0] = c[0];
                    p[1] = c[1];
                    p[2] = c[2];
                    p[3] = 255;
                }
            }
        }
        // BALVR copies its frame into an AMF DX11 surface; do the same.
        if ((res = surface->Convert(amf::AMF_MEMORY_DX11)) != AMF_OK)
            return Fail("Convert", res);
        if (useConverter) {
            if ((res = converter->SubmitInput(surface)) != AMF_OK) {
                return Fail("converter Submit", res);
            }
            amf::AMFDataPtr converted;
            for (int attempt = 0; attempt < 2000 && !converted; attempt++) {
                if (converter->QueryOutput(&converted) != AMF_OK || !converted)
                    Sleep(1);
            }
            if (!converted) {
                fprintf(stderr, "converter produced no output\n");
                return 1;
            }
            surface = amf::AMFSurfacePtr(converted);
        }
        if (useShader) {
            // VideoEncoderAMF::Submit with RgbToNv12.
            rgbToNv12->Convert(
                d3dContext, static_cast<ID3D11Texture2D*>(surface->GetPlaneAt(0)->GetNative())
            );
            amf::AMFSurfacePtr nv12;
            res = context->AllocSurface(
                amf::AMF_MEMORY_DX11, amf::AMF_SURFACE_NV12, kSize, kSize, &nv12
            );
            if (res != AMF_OK)
                return Fail("AllocSurface NV12", res);
            const D3D11_BOX picture = { 0, 0, 0, kSize, kSize, 1 };
            d3dContext->CopySubresourceRegion(
                static_cast<ID3D11Texture2D*>(nv12->GetPlaneAt(0)->GetNative()),
                0,
                0,
                0,
                0,
                rgbToNv12->Output(),
                0,
                &picture
            );
            surface = nv12;
        }
        if ((res = encoder->SubmitInput(surface)) != AMF_OK)
            return Fail("SubmitInput", res);
        drainOutput(false);
    }
    encoder->Drain();
    drainOutput(true);
    fclose(out);
    if (patch != 0) {
        FILE* patches = fopen(argv[2], "wb");
        fwrite(colors.data(), 1, colors.size(), patches);
        fclose(patches);
    }

    encoder->Terminate();
    if (converter)
        converter->Terminate();
    context->Terminate();
    printf("wrote %s\n", argv[1]);
    return 0;
}
