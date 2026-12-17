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
layout(constant_id = 10) const uint SPEC_TONE_SHAPING = 0u;
layout(constant_id = 11) const uint SPEC_DITHER = 0u;
layout(constant_id = 12) const uint SPEC_POLY_DARK_CUBIC = 0u;
layout(constant_id = 13) const uint SPEC_EIGENGRAU = 0u;
layout(constant_id = 14) const uint SPEC_INV_TRANSPORT_TOE = 0u;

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
    // Precomputed zero-SFU transfer polynomial for SDR sRGB + encoding_gamma + transport_toe:
    //   bright (c >= thresh): t = c - thresh; b0 + t*(b1 + t*(b2 + t*(b3 + t*b4)))
    //   dark   (c <  thresh): c*(d1 + c*(d2 + c*d3))
    mediump vec4 transfer_poly_0; // (b0, b1, b2, b3)
    mediump vec4 transfer_poly_1; // (b4, d1, d2, d3)
    vec4 ck_channel0;
    vec4 ck_channel1;
    mediump vec4 ck_channel2;
    vec4 main_and_inset_scale;
    vec4 inset_rect;
    vec4 inset_params;
    vec4 quad_uv_rect;
    uvec4 meta;
    // .x = toe_strength, .y = shoulder_strength, .z = dither_scale,
    // .w = poly_split_thresh (when SPEC_POLY_TRANSFER != 0) or transport_toe_k (exact fallback)
    mediump vec4 tone_params;
    // .x = strength, .y = inv_ceiling, .z = chroma, .w = inv_grain_size
    mediump vec4 eigengrau_params;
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
        mediump float thresh = (SPEC_POLY_DARK_CUBIC != 0u) ? u.tone_params.w : THRESHOLD;
        mediump vec3 t = c - vec3(thresh);
        mediump vec3 p = vec3(u.transfer_poly_1.x);
        p = fma(p, t, vec3(u.transfer_poly_0.w));
        p = fma(p, t, vec3(u.transfer_poly_0.z));
        p = fma(p, t, vec3(u.transfer_poly_0.y));
        p = fma(p, t, vec3(u.transfer_poly_0.x));
        mediump vec3 dark = (SPEC_POLY_DARK_CUBIC != 0u)
            ? (c * fma(c, fma(c, vec3(u.transfer_poly_1.w), vec3(u.transfer_poly_1.z)), vec3(u.transfer_poly_1.y)))
            : (c * DIV12);
        return max(mix(p, dark, lessThan(c, vec3(thresh))), vec3(0.0));
    }
    if (SPEC_INV_TRANSPORT_TOE != 0u) {
        highp float k = float(u.tone_params.w);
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

mediump float ign_fast(mediump vec2 p) {
    // Wrap fragcoord into [0, 64) so mediump FP16 has exact integer precision (0..63).
    mediump vec2 q = p - 64.0 * floor(p * (1.0 / 64.0));
    return fract(52.9829 * fract(dot(q, vec2(0.06711056, 0.00583715))));
}

// Verified highp FP32 hash: zero INT32 multiplies, zero trig, keeps intermediates small (~10-50),
// 100% isotropic (ac < 0.003), binocularly uncorrelated, smooth temporal progression.
highp vec3 hash3_fp32(highp vec2 p, highp float seed) {
    highp vec2 w = p - 1024.0 * floor(p * (1.0 / 1024.0));
    highp vec3 p3 = fract(vec3(
        w.x * 0.1031 + w.y * 0.11369 + seed * 0.618034,
        w.y * 0.1030 + w.x * 0.13787 + seed * 0.754878,
        (w.x + w.y) * 0.0973 + seed * 0.569840
    ));
    p3 += dot(p3, p3.yzx + 19.19);
    return fract((p3.xyz + p3.yzx) * p3.zxy);
}

// Fast linear-space Eigengrau (retinal dark noise):
// - Zero INT32 multiplies, zero sqrt/pow, pure FP32 hash + FP16 blend.
// - Applied directly in linear light using CPU-calibrated srgb_to_lin(strength) and 1/ceiling_lin,
//   so pure black gets the full sRGB modulation while colored darks fade out naturally.
// - Binocularly uncorrelated (eye offset) with 4-frame (~22 Hz) smooth crossfade.
mediump vec3 apply_eigengrau(mediump vec3 color) {
    mediump float luma = dot(color, vec3(0.2126, 0.7152, 0.0722));
    mediump float w = clamp(1.0 - luma * u.eigengrau_params.y, 0.0, 1.0);
    w *= w;
    if (w <= 0.0) {
        return color;
    }

    highp float inv_grain = float(u.eigengrau_params.w);
    highp vec2 cell = floor(gl_FragCoord.xy * inv_grain);

    uint frame = (u.meta.w >> 8u) & 0xFFFFu;
    highp float k0 = float((frame >> 2u) & 1023u);
    mediump float t = float(frame & 3u) * 0.25;
    highp float eye_off = (u.meta.x != 0u) ? 137.0 : 0.0;

    mediump vec3 rgb = mix(
        vec3(hash3_fp32(cell, k0 + eye_off)),
        vec3(hash3_fp32(cell, k0 + 1.0 + eye_off)),
        t
    );
    mediump vec3 noise = mix(vec3(rgb.g), rgb, u.eigengrau_params.z);

    mediump float strength_lin = u.eigengrau_params.x;
    mediump float bias = 0.5 * smoothstep(0.0, max(strength_lin, 1e-5), luma);
    return max(color + (noise - vec3(bias)) * (strength_lin * w), vec3(0.0));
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

    // Zero-SFU sRGB dither before EOTF: 1 sRGB LSB is constant in sRGB space (no 3x sqrt()).
    if (SPEC_DITHER != 0u) {
        mediump float n = (ign_fast(gl_FragCoord.xy) - 0.5) * (1.0 / 255.0);
        color = max(color + step(vec3(1e-4), color) * n, vec3(0.0));
    }

    color = apply_color_transfer(color);
    if (SPEC_TONE_SHAPING != 0u) {
        color = apply_tone(color);
    }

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

    if (SPEC_EIGENGRAU != 0u && alpha > 0.0) {
        color = apply_eigengrau(color);
    }

    out_color = vec4(color, alpha);
}
