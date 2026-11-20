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

#ifdef DESKTOP_FOVEATION
// A desktop picture's views, each squeezed like the VR stream's single view, its params laid out
// as `foveated_encoding_data` writes them: view_ratio.xy edge_ratio.zw, then eye 0's c1_c2,
// lo_hi_bound, a_left_b_left, a_right_b_right, c_right. Same inverse as stream.wgsl, without the
// right-eye mirror. Every view was squeezed alike, around the same center.
uniform vec4 foveation[6];
// Part of the buffer holding the whole squeezed picture, every view's tile, like the vertex
// shader's picture_scale, which is 1 here because `uv` must be the un-squeezed picture's.
uniform vec2 foveated_picture_scale;
// Views across and down. The picture and the buffer are both split into this grid: view i of the
// picture is squeezed into tile i, its content at the tile's top left filling view_ratio of it.
uniform vec2 views;
// Half an encoded texel of a tile, in tile units, on axes with a neighbour tile; 0 otherwise.
uniform vec2 view_inset;

// `view_uv`: un-squeezed uv within one view, origin top left. Returns the uv within its tile.
vec2 squeezed_view_uv(vec2 view_uv) {
    vec2 view_ratio = foveation[0].xy;
    vec2 edge_ratio = foveation[0].zw;
    vec2 c1 = foveation[1].xy;
    vec2 c2 = foveation[1].zw;
    vec2 lo_bound = foveation[2].xy;
    vec2 hi_bound = foveation[2].zw;
    vec2 a_left = foveation[3].xy;
    vec2 b_left = foveation[3].zw;
    vec2 a_right = foveation[4].xy;
    vec2 b_right = foveation[4].zw;
    vec2 c_right = foveation[5].xy;

    vec2 center = (view_uv - c1) * edge_ratio / c2;
    // NaN off its side of the bounds, where it is not selected.
    vec2 left_edge = (-b_left + sqrt(b_left * b_left + 4.0 * a_left * view_uv)) / (2.0 * a_left);
    vec2 right_edge = (-b_right + sqrt(b_right * b_right - 4.0 * (c_right - a_right * view_uv)))
        / (2.0 * a_right);

    vec2 squeezed;
    for (int axis = 0; axis < 2; axis++) {
        if (view_uv[axis] < lo_bound[axis]) {
            squeezed[axis] = left_edge[axis];
        } else if (view_uv[axis] > hi_bound[axis]) {
            squeezed[axis] = right_edge[axis];
        } else {
            squeezed[axis] = center[axis];
        }
    }
    // Inside the tile's content, so the filter never blends in the neighbour tile or padding.
    return clamp(squeezed * view_ratio, view_inset, view_ratio - view_inset);
}

// `picture_uv`: un-squeezed picture uv, origin top left. Returns the buffer uv holding it.
vec2 squeezed_uv(vec2 picture_uv) {
    vec2 grid = picture_uv * views;
    // The picture's right and bottom edges belong to the last tile.
    vec2 tile = min(floor(grid), views - 1.0);
    vec2 local = clamp(grid - tile, 0.0, 1.0);
    return (tile + squeezed_view_uv(local)) / views * foveated_picture_scale;
}
#endif

void main() {
#ifdef DESKTOP_FOVEATION
    vec2 sample_uv = squeezed_uv(uv);
#else
    vec2 sample_uv = uv;
#endif
#ifdef YUV_TARGET
#ifdef TEN_BIT_YUV
    const float CHROMA_MIDPOINT = 512.0 / 1023.0;
#else
    const float CHROMA_MIDPOINT = 128.0 / 255.0;
#endif
    vec3 ycbcr = texture(tex, sample_uv).rgb - vec3(0.0, CHROMA_MIDPOINT, CHROMA_MIDPOINT);
    vec3 color = clamp(YCBCR_TO_RGB_FULL_BT709 * ycbcr, 0.0, 1.0);
#else
    vec3 color = texture(tex, sample_uv).rgb;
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
