#version 450

layout(constant_id = 0) const uint SPEC_PER_EYE = 0u;
layout(constant_id = 1) const uint SPEC_ENABLE_FFE = 0u;
layout(constant_id = 2) const uint SPEC_SRGB_TO_LINEAR = 0u;
layout(constant_id = 3) const uint SPEC_ENCODING_GAMMA = 0u;
layout(constant_id = 4) const uint SPEC_YCBCR_IDENTITY = 0u;
layout(constant_id = 5) const uint SPEC_TEN_BIT_YUV = 0u;
layout(constant_id = 6) const uint SPEC_FIX_LIMITED_RANGE = 0u;
layout(constant_id = 7) const uint SPEC_PASSTHROUGH_MODE = 0u; // 0: none/blend, 1: RGB CK, 2: HSV CK
layout(constant_id = 8) const uint SPEC_FLASHLIGHT = 0u;
layout(constant_id = 9) const uint SPEC_POLY_TRANSFER = 0u;

layout(set = 0, binding = 0) uniform mediump sampler2D main_tex;

layout(set = 1, binding = 0, std140) uniform StreamUniforms {
    mat4 reprojection_transform;
    // Precomputed per-eye FFE constants (view_size_ratio folded in; zero divisions in shader).
    vec4 ffe_bounds;      // .xy = lo_bound, .zw = hi_bound
    vec4 ffe_center;      // .xy = center_scale, .zw = center_bias
    vec4 ffe_left_arg;    // .xy = 4*a_left, .zw = b_left^2
    vec4 ffe_left_out;    // .xy = view_ratio/(2*a_left), .zw = -b_left*scale
    vec4 ffe_right_arg;   // .xy = 4*a_right, .zw = b_right^2 - 4*c_right
    vec4 ffe_right_out;   // .xy = view_ratio/(2*a_right), .zw = -b_right*scale
    // Precomputed zero-SFU transfer polynomial for SDR sRGB + encoding_gamma:
    //   bright (c >= 0.04045): c0 + c*(c1 + c*(c2 + c*(c3 + c*c4)))
    //   dark   (c <  0.04045): c*(d1 + c*d2)
    mediump vec4 transfer_poly_0; // (c0, c1, c2, c3)
    mediump vec4 transfer_poly_1; // (c4, d1, d2, 0)
    vec4 ck_channel0;
    vec4 ck_channel1;
    mediump vec4 ck_channel2;
    vec4 main_and_inset_scale;
    vec4 inset_rect;
    vec4 inset_params;
    vec4 quad_uv_rect;
    uvec4 meta;
    // .x = toe_strength, .y = shoulder_strength, .z = dither_scale, .w = transport_toe_k
    mediump vec4 tone_params;
    // Zero-SFU degree-5 inverse transport_toe polynomial P(y):
    //   s = y - y * (1 - y) * (c0 + y*(c1 + y*(c2 + y*(c3 + y*(c4 + y*c5)))))
    mediump vec4 inv_toe_poly_0; // (c0, c1, c2, c3)
    mediump vec4 inv_toe_poly_1; // (c4, c5, 0, 0)
} u;

const mediump float DIV12 = 1.0 / 12.92;
const mediump float DIV1 = 1.0 / 1.055;
const mediump float THRESHOLD = 0.04045;
const mediump float SRGB_GAMMA = 2.4;

const mediump mat3 YCBCR_TO_RGB_FULL_BT709 = mat3(
    vec3(1.0, 1.0, 1.0),
    vec3(0.0, -0.187324, 1.8556),
    vec3(1.5748, -0.468124, 0.0));

const mediump float LIMITED_MIN = 16.0 / 255.0;
const mediump float LIMITED_MAX = 235.0 / 255.0;

layout(location = 0) in highp vec2 uv;
layout(location = 0) out mediump vec4 out_color;

mediump vec3 rgb_to_hsv(mediump vec3 rgb) {
    mediump float cmax = max(rgb.r, max(rgb.g, rgb.b));
    mediump float cmin = min(rgb.r, min(rgb.g, rgb.b));
    mediump float delta = cmax - cmin;

    mediump float h = 0.0;
    mediump float s = 0.0;
    mediump float v = cmax;

    if (cmax > cmin) {
        s = delta / cmax;
        if (rgb.r == cmax) {
            h = (rgb.g - rgb.b) / delta;
        } else if (rgb.g == cmax) {
            h = 2.0 + (rgb.b - rgb.r) / delta;
        } else {
            h = 4.0 + (rgb.r - rgb.g) / delta;
        }
        h = fract(h / 6.0);
    }

    return vec3(h, s, v);
}

mediump float chroma_key_mask(mediump vec3 color) {
    mediump vec3 start_max = vec3(u.ck_channel0.x, u.ck_channel1.x, u.ck_channel2.x);
    mediump vec3 start_min = vec3(u.ck_channel0.y, u.ck_channel1.y, u.ck_channel2.y);
    mediump vec3 end_min = vec3(u.ck_channel0.z, u.ck_channel1.z, u.ck_channel2.z);
    mediump vec3 end_max = vec3(u.ck_channel0.w, u.ck_channel1.w, u.ck_channel2.w);

    mediump vec2 start_mask = smoothstep(start_min.yz, start_max.yz, color.yz);
    mediump vec2 end_mask = smoothstep(end_min.yz, end_max.yz, color.yz);
    mediump vec2 sv_mask = max(start_mask, end_mask);

    mediump float t3 = end_max.x - start_max.x;
    if (t3 > 1.0) {
        return max(sv_mask.x, sv_mask.y);
    }
    mediump float x = fract(color.x - start_max.x);
    mediump float t1 = fract(start_min.x - start_max.x);
    mediump float t2 = fract(end_min.x - start_max.x);

    return max(max(smoothstep(t1, 0.0, x), smoothstep(t2, t3, x)), max(sv_mask.x, sv_mask.y));
}

mediump vec3 apply_color_transfer(mediump vec3 color) {
    if (SPEC_POLY_TRANSFER != 0u) {
        mediump vec3 c = max(color, vec3(0.0));
        mediump vec3 p = vec3(u.transfer_poly_1.x);
        p = fma(p, c, vec3(u.transfer_poly_0.w));
        p = fma(p, c, vec3(u.transfer_poly_0.z));
        p = fma(p, c, vec3(u.transfer_poly_0.y));
        p = fma(p, c, vec3(u.transfer_poly_0.x));
        mediump vec3 dark = c * fma(c, vec3(u.transfer_poly_1.z), vec3(u.transfer_poly_1.y));
        return max(mix(p, dark, lessThan(c, vec3(THRESHOLD))), vec3(0.0));
    }
    if (SPEC_SRGB_TO_LINEAR != 0u && SPEC_ENCODING_GAMMA != 0u) {
        highp float enc_gamma = u.inset_params.z;
        highp vec3 hc = max(vec3(color), vec3(0.0));
        bvec3 is_low = lessThan(hc, vec3(THRESHOLD));
        highp vec3 base = mix((hc + vec3(0.055)) * DIV1, hc * DIV12, is_low);
        highp vec3 exponent = mix(vec3(SRGB_GAMMA * enc_gamma), vec3(enc_gamma), is_low);
        // Guard pow() base > 0 in highp: pow(0.0, y) is undefined in GLSL and FP16 subnormals FTZ.
        highp vec3 lin = mix(pow(max(base, vec3(1e-7)), exponent), vec3(0.0), lessThanEqual(hc, vec3(0.0)));
        return lin;
    }
    if (SPEC_SRGB_TO_LINEAR != 0u) {
        highp vec3 hc = max(vec3(color), vec3(0.0));
        highp vec3 low_vals = hc * DIV12;
        highp vec3 high_vals = pow((hc + vec3(0.055)) * DIV1, vec3(SRGB_GAMMA));
        return mix(high_vals, low_vals, lessThan(hc, vec3(THRESHOLD)));
    }
    if (SPEC_ENCODING_GAMMA != 0u) {
        highp float enc_gamma = u.inset_params.z;
        highp vec3 hc = max(vec3(color), vec3(0.0));
        highp vec3 lin = mix(pow(max(hc, vec3(1e-7)), vec3(enc_gamma)), vec3(0.0), lessThanEqual(hc, vec3(0.0)));
        return lin;
    }
    return color;
}

mediump vec3 inv_transport_toe_srgb(mediump vec3 y_in) {
    mediump vec3 y = clamp(y_in, vec3(0.0), vec3(1.0));
    mediump vec3 p = vec3(u.inv_toe_poly_1.y);
    p = fma(p, y, vec3(u.inv_toe_poly_1.x));
    p = fma(p, y, vec3(u.inv_toe_poly_0.w));
    p = fma(p, y, vec3(u.inv_toe_poly_0.z));
    p = fma(p, y, vec3(u.inv_toe_poly_0.y));
    p = fma(p, y, vec3(u.inv_toe_poly_0.x));
    return clamp(y - (y * (vec3(1.0) - y)) * p, vec3(0.0), vec3(1.0));
}

mediump float ign_fast(mediump vec2 p) {
    // Wrap fragcoord into [0, 64) so mediump FP16 has exact integer precision (0..63).
    mediump vec2 q = p - 64.0 * floor(p * (1.0 / 64.0));
    return fract(52.9829 * fract(dot(q, vec2(0.06711056, 0.00583715))));
}

mediump vec3 apply_tone(mediump vec3 color) {
    mediump float toe = u.tone_params.x;
    mediump float shoulder = u.tone_params.y;
    if (toe > 0.0 || shoulder > 0.0) {
        mediump float luma = dot(color, vec3(0.2126, 0.7152, 0.0722));
        if (luma > 1e-6) {
            mediump float target_luma = luma;
            if (toe > 0.0) {
                target_luma = ((1.0 + toe) * target_luma * target_luma) / (target_luma + toe);
            }
            if (shoulder > 0.0) {
                mediump float knee = 1.0 - shoulder;
                if (target_luma > knee) {
                    mediump float t = (target_luma - knee) / shoulder;
                    target_luma = knee + shoulder * (t / (1.0 + 0.5 * t));
                }
            }
            color *= target_luma / luma;
        }
    }
    return color;
}

void main() {
    mediump vec3 color = textureLod(main_tex, uv, 0.0).rgb;
    if (SPEC_YCBCR_IDENTITY != 0u) {
        mediump float midpoint = (SPEC_TEN_BIT_YUV != 0u)
            ? (512.0 / 1023.0)
            : (128.0 / 255.0);
        mediump vec3 ycbcr = vec3(color.g, color.b - midpoint, color.r - midpoint);
        color = clamp(YCBCR_TO_RGB_FULL_BT709 * ycbcr, 0.0, 1.0);
    } else if (SPEC_FIX_LIMITED_RANGE != 0u) {
        color = LIMITED_MIN + ((LIMITED_MAX - LIMITED_MIN) * color);
    }

    if (u.tone_params.w > 1e-4) {
        color = inv_transport_toe_srgb(color);
    }

    // Zero-SFU sRGB dither before EOTF: 1 sRGB LSB is constant in sRGB space (no 3x sqrt()).
    mediump float dither_scale = u.tone_params.z;
    if (dither_scale > 0.0) {
        mediump float n = (ign_fast(gl_FragCoord.xy) - 0.5) * (2.0 * dither_scale);
        color = max(color + step(vec3(1e-4), color) * n, vec3(0.0));
    }

    color = apply_color_transfer(color);
    color = apply_tone(color);

    mediump float alpha = u.inset_params.w;
    if (SPEC_PASSTHROUGH_MODE == 1u) {
        mediump float mask = chroma_key_mask(color);
        color = max(color * mask, vec3(0.0));
        alpha = mask;
    } else if (SPEC_PASSTHROUGH_MODE == 2u) {
        mediump float mask = chroma_key_mask(rgb_to_hsv(color));
        color = max(color * mask, vec3(0.0));
        alpha = mask;
    }

    if (SPEC_FLASHLIGHT != 0u) {
        if (u.ck_channel0.z > 0.0) {
            highp vec2 center = u.ck_channel0.xy;
            highp float radius = u.ck_channel0.z;
            highp float feather = max(u.ck_channel0.w, 1.0);
            mediump float hole = 1.0 - smoothstep(radius - feather, radius, distance(gl_FragCoord.xy, center));
            alpha = min(alpha, 1.0 - hole);
        }
        if (u.ck_channel1.z > 0.0) {
            highp vec2 center = u.ck_channel1.xy;
            highp float radius = u.ck_channel1.z;
            highp float feather = max(u.ck_channel1.w, 1.0);
            mediump float hole = 1.0 - smoothstep(radius - feather, radius, distance(gl_FragCoord.xy, center));
            alpha = min(alpha, 1.0 - hole);
        }
    }

    out_color = vec4(color, alpha);
}
