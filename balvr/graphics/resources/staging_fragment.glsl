#version 450

layout(set = 0, binding = 0) uniform sampler2D tex;

layout(push_constant) uniform PushConstants {
    int view_idx;
    int per_eye;
    vec2 picture_scale;
    float edge_fade;
    float encoding_gamma;
    // bit 0: fix limited range (RGB fallback)
    // bit 1: sRGB to linear
    // bit 2: apply encoding_gamma
    // bit 3: manual full-range BT.709 YCbCr->RGB (Vulkan YCBCR_IDENTITY: r=Cr, g=Y, b=Cb)
    // bit 4: 10-bit YUV chroma midpoint (512/1023 instead of 128/255)
    uint flags;
} pc;

const uint FLAG_FIX_LIMITED_RANGE = 1u << 0u;
const uint FLAG_SRGB_TO_LINEAR = 1u << 1u;
const uint FLAG_ENCODING_GAMMA = 1u << 2u;
const uint FLAG_YCBCR_IDENTITY = 1u << 3u;
const uint FLAG_TEN_BIT_YUV = 1u << 4u;

const mat3 YCBCR_TO_RGB_FULL_BT709 = mat3(
    vec3(1.0, 1.0, 1.0),
    vec3(0.0, -0.187324, 1.8556),
    vec3(1.5748, -0.468124, 0.0));

const float LIMITED_MIN = 16.0 / 255.0;
const float LIMITED_MAX = 235.0 / 255.0;

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 out_color;

#ifdef DESKTOP_FOVEATION
layout(set = 1, binding = 0) uniform FoveationParams {
    vec4 foveation[6];
    vec2 foveated_picture_scale;
    vec2 views;
    vec2 view_inset;
} fov;

// `view_uv`: un-squeezed uv within one view, origin top left. Returns the uv within its tile.
vec2 squeezed_view_uv(vec2 view_uv) {
    vec2 view_ratio = fov.foveation[0].xy;
    vec2 edge_ratio = fov.foveation[0].zw;
    vec2 c1 = fov.foveation[1].xy;
    vec2 c2 = fov.foveation[1].zw;
    vec2 lo_bound = fov.foveation[2].xy;
    vec2 hi_bound = fov.foveation[2].zw;
    vec2 a_left = fov.foveation[3].xy;
    vec2 b_left = fov.foveation[3].zw;
    vec2 a_right = fov.foveation[4].xy;
    vec2 b_right = fov.foveation[4].zw;
    vec2 c_right = fov.foveation[5].xy;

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
    return clamp(squeezed * view_ratio, fov.view_inset, view_ratio - fov.view_inset);
}

// `picture_uv`: un-squeezed picture uv, origin top left. Returns the buffer uv holding it.
vec2 squeezed_uv(vec2 picture_uv) {
    vec2 grid = picture_uv * fov.views;
    // The picture's right and bottom edges belong to the last tile.
    vec2 tile = min(floor(grid), fov.views - 1.0);
    vec2 local = clamp(grid - tile, 0.0, 1.0);
    return (tile + squeezed_view_uv(local)) / fov.views * fov.foveated_picture_scale;
}
#endif

void main() {
#ifdef DESKTOP_FOVEATION
    vec2 sample_uv = squeezed_uv(uv);
#else
    vec2 sample_uv = uv;
#endif
    vec3 color = texture(tex, sample_uv).rgb;
    if ((pc.flags & FLAG_YCBCR_IDENTITY) != 0u) {
        float midpoint = ((pc.flags & FLAG_TEN_BIT_YUV) != 0u)
            ? (512.0 / 1023.0)
            : (128.0 / 255.0);
        // Vulkan YCBCR_IDENTITY maps R=Cr, G=Y, B=Cb.
        vec3 ycbcr = vec3(color.g, color.b - midpoint, color.r - midpoint);
        color = clamp(YCBCR_TO_RGB_FULL_BT709 * ycbcr, 0.0, 1.0);
    } else if ((pc.flags & FLAG_FIX_LIMITED_RANGE) != 0u) {
        color = LIMITED_MIN + ((LIMITED_MAX - LIMITED_MIN) * color);
    }
    if ((pc.flags & FLAG_SRGB_TO_LINEAR) != 0u) {
        color = mix(color / 12.92, pow((color + 0.055) / 1.055, vec3(2.4)), step(0.04045, color));
    }
    if ((pc.flags & FLAG_ENCODING_GAMMA) != 0u) {
        color = pow(max(color, vec3(0.0)), vec3(pc.encoding_gamma));
    }
    out_color = vec4(color, 1.0);
}
