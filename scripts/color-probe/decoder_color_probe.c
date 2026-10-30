// Decodes one H.264 picture on the headset the way the BALVR client does (MediaCodec into an
// AImageReader, sampled as GL_TEXTURE_EXTERNAL_OES by a GLES 3 fragment shader into an RGBA8
// target) and writes what the shaders read back, so the driver's YCbCr-to-RGB conversion can be
// compared with the encoder's input.
//
// Build (NDK r26, from scripts/color-probe):
//   clang --target=aarch64-linux-android29 -O2 -o decoder_color_probe decoder_color_probe.c \
//       -lmediandk -landroid -lEGL -lGLESv3
// Run:
//   adb shell /data/local/tmp/decoder_color_probe IN.h264 WIDTH HEIGHT OUT_PREFIX [STAGING.glsl]
// Writes OUT_PREFIX.rgb.{nearest,linear}.bin (plain external sampling) and, when the driver
// exposes GL_EXT_YUV_target, OUT_PREFIX.yuv.{nearest,linear}.bin (raw Y, Cb, Cr read with
// __samplerExternal2DY2YEXT). With STAGING.glsl (balvr/graphics/resources/staging_fragment.glsl)
// it also writes OUT_PREFIX.staging.linear.bin: that shader compiled with YUV_TARGET, as the
// client does. All files are RGBA with image row 0 first.

#define EGL_EGLEXT_PROTOTYPES
#define GL_GLEXT_PROTOTYPES
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>
#include <android/hardware_buffer.h>
#include <media/NdkImageReader.h>
#include <media/NdkMediaCodec.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static const char* kVertex = "#version 300 es\n"
                             "out vec2 uv;\n"
                             "void main() {\n"
                             "    vec2 p = vec2(gl_VertexID & 1, gl_VertexID >> 1);\n"
                             "    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);\n"
                             "    uv = p;\n"
                             "}\n";

static const char* kRgbFragment = "#version 300 es\n"
                                  "#extension GL_OES_EGL_image_external_essl3 : require\n"
                                  "precision highp float;\n"
                                  "uniform samplerExternalOES tex;\n"
                                  "in vec2 uv;\n"
                                  "out vec4 color;\n"
                                  "void main() { color = vec4(texture(tex, uv).rgb, 1.0); }\n";

static const char* kYuvFragment = "#version 300 es\n"
                                  "#extension GL_EXT_YUV_target : require\n"
                                  "precision highp float;\n"
                                  "uniform __samplerExternal2DY2YEXT tex;\n"
                                  "in vec2 uv;\n"
                                  "out vec4 color;\n"
                                  "void main() { color = vec4(texture(tex, uv).rgb, 1.0); }\n";

static GLuint compile(GLenum type, const char* source) {
    GLuint shader = glCreateShader(type);
    glShaderSource(shader, 1, &source, NULL);
    glCompileShader(shader);
    GLint ok = 0;
    glGetShaderiv(shader, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[2048];
        glGetShaderInfoLog(shader, sizeof(log), NULL, log);
        fprintf(stderr, "shader: %s\n", log);
        return 0;
    }
    return shader;
}

static GLuint program(const char* fragment) {
    GLuint vs = compile(GL_VERTEX_SHADER, kVertex);
    GLuint fs = compile(GL_FRAGMENT_SHADER, fragment);
    if (!vs || !fs) {
        return 0;
    }
    GLuint p = glCreateProgram();
    glAttachShader(p, vs);
    glAttachShader(p, fs);
    glLinkProgram(p);
    GLint ok = 0;
    glGetProgramiv(p, GL_LINK_STATUS, &ok);
    return ok ? p : 0;
}

static int render_to_file(GLuint prog, GLuint texture, GLint filter, int w, int h,
                          const char* path) {
    GLuint target, fbo;
    glGenTextures(1, &target);
    glBindTexture(GL_TEXTURE_2D, target);
    glTexStorage2D(GL_TEXTURE_2D, 1, GL_RGBA8, w, h);
    glGenFramebuffers(1, &fbo);
    glBindFramebuffer(GL_FRAMEBUFFER, fbo);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, target, 0);
    glViewport(0, 0, w, h);
    glUseProgram(prog);
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_EXTERNAL_OES, texture);
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MIN_FILTER, filter);
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MAG_FILTER, filter);
    glUniform1i(glGetUniformLocation(prog, "tex"), 0);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    unsigned char* pixels = malloc((size_t)w * h * 4);
    glReadPixels(0, 0, w, h, GL_RGBA, GL_UNSIGNED_BYTE, pixels);
    GLenum error = glGetError();
    FILE* f = fopen(path, "wb");
    fwrite(pixels, 1, (size_t)w * h * 4, f);
    fclose(f);
    free(pixels);
    printf("wrote %s (GL error 0x%x)\n", path, error);
    return error == GL_NO_ERROR ? 0 : 1;
}

int main(int argc, char** argv) {
    if (argc < 5) {
        fprintf(stderr, "usage: %s IN.h264 WIDTH HEIGHT OUT_PREFIX [STAGING.glsl]\n", argv[0]);
        return 2;
    }
    const int w = atoi(argv[2]), h = atoi(argv[3]);
    FILE* f = fopen(argv[1], "rb");
    fseek(f, 0, SEEK_END);
    long size = ftell(f);
    fseek(f, 0, SEEK_SET);
    unsigned char* stream = malloc(size);
    fread(stream, 1, size, f);
    fclose(f);

    EGLDisplay display = eglGetDisplay(EGL_DEFAULT_DISPLAY);
    eglInitialize(display, NULL, NULL);
    const EGLint config_attribs[] = {EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT_KHR, EGL_SURFACE_TYPE,
                                     EGL_PBUFFER_BIT, EGL_NONE};
    EGLConfig config;
    EGLint count = 0;
    eglChooseConfig(display, config_attribs, &config, 1, &count);
    const EGLint surface_attribs[] = {EGL_WIDTH, 1, EGL_HEIGHT, 1, EGL_NONE};
    EGLSurface surface = eglCreatePbufferSurface(display, config, surface_attribs);
    const EGLint context_attribs[] = {EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE};
    EGLContext context = eglCreateContext(display, config, EGL_NO_CONTEXT, context_attribs);
    if (!eglMakeCurrent(display, surface, surface, context)) {
        fprintf(stderr, "eglMakeCurrent failed 0x%x\n", eglGetError());
        return 1;
    }
    const char* extensions = (const char*)glGetString(GL_EXTENSIONS);
    const int has_yuv_target = extensions && strstr(extensions, "GL_EXT_YUV_target") != NULL;
    printf("GL_RENDERER %s; GL_EXT_YUV_target %s\n", glGetString(GL_RENDERER),
           has_yuv_target ? "yes" : "no");

    AImageReader* reader = NULL;
    AImageReader_newWithUsage(w, h, AIMAGE_FORMAT_PRIVATE, AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE,
                              2, &reader);
    ANativeWindow* window = NULL;
    AImageReader_getWindow(reader, &window);
    AMediaCodec* codec = AMediaCodec_createDecoderByType("video/avc");
    AMediaFormat* format = AMediaFormat_new();
    AMediaFormat_setString(format, AMEDIAFORMAT_KEY_MIME, "video/avc");
    AMediaFormat_setInt32(format, AMEDIAFORMAT_KEY_WIDTH, w);
    AMediaFormat_setInt32(format, AMEDIAFORMAT_KEY_HEIGHT, h);
    AMediaFormat_setInt32(format, "vendor.qti-ext-dec-low-latency.enable", 1);
    if (AMediaCodec_configure(codec, format, window, NULL, 0) != AMEDIA_OK
        || AMediaCodec_start(codec) != AMEDIA_OK) {
        fprintf(stderr, "decoder start failed\n");
        return 1;
    }
    ssize_t in = AMediaCodec_dequeueInputBuffer(codec, 1000000);
    size_t capacity = 0;
    unsigned char* buffer = AMediaCodec_getInputBuffer(codec, (size_t)in, &capacity);
    memcpy(buffer, stream, (size_t)size);
    AMediaCodec_queueInputBuffer(codec, (size_t)in, 0, (size_t)size, 0,
                                 AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM);

    AImage* image = NULL;
    for (int attempt = 0; attempt < 400 && !image; attempt++) {
        AMediaCodecBufferInfo info;
        ssize_t out = AMediaCodec_dequeueOutputBuffer(codec, &info, 10000);
        if (out >= 0) {
            AMediaCodec_releaseOutputBuffer(codec, (size_t)out, true);
        }
        if (AImageReader_acquireNextImage(reader, &image) != AMEDIA_OK) {
            image = NULL;
        }
    }
    if (!image) {
        fprintf(stderr, "no decoded image\n");
        return 1;
    }
    AMediaFormat* out_format = AMediaCodec_getOutputFormat(codec);
    printf("decoder output format: %s\n", AMediaFormat_toString(out_format));

    AHardwareBuffer* hardware_buffer = NULL;
    AImage_getHardwareBuffer(image, &hardware_buffer);
    EGLClientBuffer client_buffer = eglGetNativeClientBufferANDROID(hardware_buffer);
    const EGLint image_attribs[] = {EGL_IMAGE_PRESERVED_KHR, EGL_TRUE, EGL_NONE};
    EGLImageKHR egl_image = eglCreateImageKHR(display, EGL_NO_CONTEXT, EGL_NATIVE_BUFFER_ANDROID,
                                              client_buffer, image_attribs);
    GLuint texture;
    glGenTextures(1, &texture);
    glBindTexture(GL_TEXTURE_EXTERNAL_OES, texture);
    glEGLImageTargetTexture2DOES(GL_TEXTURE_EXTERNAL_OES, egl_image);

    // The client's full-picture copy keeps the default LINEAR filter; its inset pass uses
    // NEAREST. Chroma reconstruction may differ between them.
    GLuint rgb_program = program(kRgbFragment);
    GLuint yuv_program = has_yuv_target ? program(kYuvFragment) : 0;
    const struct {
        GLint filter;
        const char* name;
    } filters[] = {{GL_NEAREST, "nearest"}, {GL_LINEAR, "linear"}};
    int failed = 0;
    char path[512];
    for (int i = 0; i < 2; i++) {
        snprintf(path, sizeof(path), "%s.rgb.%s.bin", argv[4], filters[i].name);
        failed |= render_to_file(rgb_program, texture, filters[i].filter, w, h, path);
        if (yuv_program) {
            snprintf(path, sizeof(path), "%s.yuv.%s.bin", argv[4], filters[i].name);
            failed |= render_to_file(yuv_program, texture, filters[i].filter, w, h, path);
        }
    }
    if (argc > 5 && has_yuv_target) {
        // The client inserts its #define right after the #version line.
        FILE* shader = fopen(argv[5], "rb");
        fseek(shader, 0, SEEK_END);
        long length = ftell(shader);
        fseek(shader, 0, SEEK_SET);
        char* source = calloc((size_t)length + 64, 1);
        fread(source, 1, (size_t)length, shader);
        fclose(shader);
        char* rest = strchr(source, '\n') + 1;
        char* staging = calloc((size_t)length + 64, 1);
        memcpy(staging, source, (size_t)(rest - source));
        strcat(staging, "#define YUV_TARGET\n");
        strcat(staging, rest);
        GLuint staging_program = program(staging);
        if (!staging_program) {
            fprintf(stderr, "staging shader failed to build\n");
            return 1;
        }
        snprintf(path, sizeof(path), "%s.staging.linear.bin", argv[4]);
        failed |= render_to_file(staging_program, texture, GL_LINEAR, w, h, path);
    }
    AImage_delete(image);
    AMediaCodec_stop(codec);
    AMediaCodec_delete(codec);
    AImageReader_delete(reader);
    return failed;
}
