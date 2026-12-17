#version 450

layout(constant_id = 0) const uint SPEC_FIX_LIMITED_RANGE = 0u;
layout(constant_id = 1) const uint SPEC_SRGB_TO_LINEAR = 0u;
layout(constant_id = 2) const uint SPEC_ENCODING_GAMMA = 0u;
layout(constant_id = 3) const uint SPEC_YCBCR_IDENTITY = 0u;
layout(constant_id = 4) const uint SPEC_TEN_BIT_YUV = 0u;
layout(constant_id = 5) const uint SPEC_POLY_TRANSFER = 0u;
layout(constant_id = 6) const uint SPEC_POLY_DARK_QUAD = 0u;
layout(constant_id = 7) const uint SPEC_INV_TRANSPORT_TOE = 0u;

layout(set = 0, binding = 0) uniform mediump sampler2D tex;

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
    // bit 5: precomputed zero-SFU transfer polynomial for sRGB + encoding_gamma
    uint flags;
    float transport_toe_k;
    mediump vec4 transfer_poly_0; // (c0, c1, c2, c3)
    mediump vec4 transfer_poly_1; // (c4, d1, d2, 0)
} pc;

const uint FLAG_FIX_LIMITED_RANGE = 1u << 0u;
const uint FLAG_SRGB_TO_LINEAR = 1u << 1u;
const uint FLAG_ENCODING_GAMMA = 1u << 2u;
const uint FLAG_YCBCR_IDENTITY = 1u << 3u;
const uint FLAG_TEN_BIT_YUV = 1u << 4u;
const uint FLAG_POLY_TRANSFER = 1u << 5u;

const mediump mat3 YCBCR_TO_RGB_FULL_BT709 = mat3(
    vec3(1.0, 1.0, 1.0),
    vec3(0.0, -0.187324, 1.8556),
    vec3(1.5748, -0.468124, 0.0));

const mediump float LIMITED_MIN = 16.0 / 255.0;
const mediump float LIMITED_MAX = 235.0 / 255.0;
const mediump float THRESHOLD = 0.04045;

layout(location = 0) in highp vec2 uv;
layout(location = 0) out mediump vec4 out_color;

#ifdef DESKTOP_FOVEATION
layout(set = 1, binding = 0, std140) uniform FoveationParams {
    highp vec4 ffe_bounds;    // .xy = lo_bound, .zw = hi_bound
    highp vec4 ffe_center;    // .xy = center_scale, .zw = center_bias (view_ratio folded in)
    highp vec4 ffe_left_arg;  // .xy = 4*a_left, .zw = b_left^2
    highp vec4 ffe_left_out;  // .xy = view_ratio/(2*a_left), .zw = -b_left*scale
    highp vec4 ffe_right_arg; // .xy = 4*a_right, .zw = b_right^2 - 4*c_right
    highp vec4 ffe_right_out; // .xy = view_ratio/(2*a_right), .zw = -b_right*scale
    highp vec4 clamp_bounds;  // .xy = view_inset, .zw = view_ratio - view_inset
    highp vec4 grid_scale;    // .xy = views, .zw = foveated_picture_scale / views
} fov;

// `picture_uv`: un-squeezed picture uv, origin top left. Returns the buffer uv holding it.
highp vec2 squeezed_uv(highp vec2 picture_uv) {
    highp vec2 grid = picture_uv * fov.grid_scale.xy;
    // The picture's right and bottom edges belong to the last tile.
    highp vec2 tile = min(floor(grid), fov.grid_scale.xy - 1.0);
    highp vec2 local = clamp(grid - tile, 0.0, 1.0);

    highp vec2 s;
    if (local.x < fov.ffe_bounds.x) {
        s.x = fma(
            sqrt(fma(fov.ffe_left_arg.x, local.x, fov.ffe_left_arg.z)),
            fov.ffe_left_out.x,
            fov.ffe_left_out.z);
    } else if (local.x > fov.ffe_bounds.z) {
        s.x = fma(
            sqrt(fma(fov.ffe_right_arg.x, local.x, fov.ffe_right_arg.z)),
            fov.ffe_right_out.x,
            fov.ffe_right_out.z);
    } else {
        s.x = fma(local.x, fov.ffe_center.x, fov.ffe_center.z);
    }

    if (local.y < fov.ffe_bounds.y) {
        s.y = fma(
            sqrt(fma(fov.ffe_left_arg.y, local.y, fov.ffe_left_arg.w)),
            fov.ffe_left_out.y,
            fov.ffe_left_out.w);
    } else if (local.y > fov.ffe_bounds.w) {
        s.y = fma(
            sqrt(fma(fov.ffe_right_arg.y, local.y, fov.ffe_right_arg.w)),
            fov.ffe_right_out.y,
            fov.ffe_right_out.w);
    } else {
        s.y = fma(local.y, fov.ffe_center.y, fov.ffe_center.w);
    }

    // Inside the tile's content, so the filter never blends in the neighbour tile or padding.
    return (tile + clamp(s, fov.clamp_bounds.xy, fov.clamp_bounds.zw)) * fov.grid_scale.zw;
}
#endif

void main() {
#ifdef DESKTOP_FOVEATION
    highp vec2 sample_uv = squeezed_uv(uv);
#else
    highp vec2 sample_uv = uv;
#endif
    mediump vec3 color = textureLod(tex, sample_uv, 0.0).rgb;
    if (SPEC_YCBCR_IDENTITY != 0u) {
        mediump float midpoint = (SPEC_TEN_BIT_YUV != 0u)
            ? (512.0 / 1023.0)
            : (128.0 / 255.0);
        // Vulkan YCBCR_IDENTITY maps R=Cr, G=Y, B=Cb.
        mediump vec3 ycbcr = vec3(color.g, color.b - midpoint, color.r - midpoint);
        color = clamp(YCBCR_TO_RGB_FULL_BT709 * ycbcr, 0.0, 1.0);
    } else if (SPEC_FIX_LIMITED_RANGE != 0u) {
        color = LIMITED_MIN + ((LIMITED_MAX - LIMITED_MIN) * color);
    }
    if (SPEC_INV_TRANSPORT_TOE != 0u) {
        highp float k = pc.transport_toe_k;
        if (k > 1e-4) {
            highp vec3 y = clamp(vec3(color), vec3(0.0), vec3(1.0));
            highp vec3 om0 = vec3(1.0) - y;
            highp vec3 s = y / (vec3(1.0) + k * om0 * om0);
            for (int i = 0; i < 3; ++i) {
                highp vec3 om = vec3(1.0) - s;
                highp vec3 f = s + k * s * om * om - y;
                highp vec3 df = vec3(1.0) + k * om * (vec3(1.0) - 3.0 * s);
                s = clamp(s - f / df, 0.0, 1.0);
            }
            color = s;
        }
    }
    if (SPEC_POLY_TRANSFER != 0u) {
        mediump vec3 c = max(color, vec3(0.0));
        mediump vec3 p = vec3(pc.transfer_poly_1.x);
        p = fma(p, c, vec3(pc.transfer_poly_0.w));
        p = fma(p, c, vec3(pc.transfer_poly_0.z));
        p = fma(p, c, vec3(pc.transfer_poly_0.y));
        p = fma(p, c, vec3(pc.transfer_poly_0.x));
        mediump vec3 dark = (SPEC_POLY_DARK_QUAD != 0u)
            ? (c * fma(c, vec3(pc.transfer_poly_1.z), vec3(pc.transfer_poly_1.y)))
            : (c * (1.0 / 12.92));
        color = max(mix(p, dark, lessThan(c, vec3(THRESHOLD))), vec3(0.0));
    } else {
        if (SPEC_SRGB_TO_LINEAR != 0u) {
            color = mix(
                color / 12.92,
                pow((color + 0.055) / 1.055, vec3(2.4)),
                step(THRESHOLD, color));
        }
        if (SPEC_ENCODING_GAMMA != 0u) {
            color = pow(max(color, vec3(0.0)), vec3(pc.encoding_gamma));
        }
    }
    out_color = vec4(color, 1.0);
}
