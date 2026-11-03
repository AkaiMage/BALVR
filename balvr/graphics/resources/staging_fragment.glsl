#version 300 es
#ifdef YUV_TARGET
#extension GL_EXT_YUV_target : require
#else
#extension GL_OES_EGL_image_external_essl3 : enable
#endif

// mediump may be fp16 (Adreno): across a 1120 texel wide picture it rounds uv by up to about a
// quarter texel, and the linear sampler then blends neighbors into the 1:1 copy.
precision highp float;

#ifdef YUV_TARGET
// Raw Y, Cb, Cr of the full-range BT.709 stream. The linear filter interpolates the chroma
// between its sample sites like the driver's own RGB conversion does.
uniform __samplerExternal2DY2YEXT tex;
const mat3 YCBCR_TO_RGB_FULL_BT709 = mat3(
    vec3(1.0, 1.0, 1.0),
    vec3(0.0, -0.187324, 1.8556),
    vec3(1.5748, -0.468124, 0.0));
#else
uniform samplerExternalOES tex;
#endif

// Convert from limited colors to full
const float LIMITED_MIN = 16.0 / 255.0;
const float LIMITED_MAX = 235.0 / 255.0;

in vec2 uv;
out vec4 out_color;

void main() {
#ifdef YUV_TARGET
    vec3 ycbcr = texture(tex, uv).rgb - vec3(0.0, 128.0 / 255.0, 128.0 / 255.0);
    vec3 color = clamp(YCBCR_TO_RGB_FULL_BT709 * ycbcr, 0.0, 1.0);
#else
    vec3 color = texture(tex, uv).rgb;
#ifdef FIX_LIMITED_RANGE
    color = LIMITED_MIN + ((LIMITED_MAX - LIMITED_MIN) * color);
#endif
#endif
#ifdef SRGB_TO_LINEAR
    // The target encodes to sRGB on write, so it is given linear light.
    color = mix(color / 12.92, pow((color + 0.055) / 1.055, vec3(2.4)), step(0.04045, color));
#endif
#ifdef ENCODING_GAMMA
    color = pow(color, vec3(ENCODING_GAMMA));
#endif
    out_color = vec4(color, 1.0);
}
