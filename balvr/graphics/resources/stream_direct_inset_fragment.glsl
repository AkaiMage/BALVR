#version 450

layout(constant_id = 0) const uint SPEC_ENABLE_FFE = 0u;
layout(constant_id = 1) const uint SPEC_SRGB_TO_LINEAR = 0u;
layout(constant_id = 2) const uint SPEC_ENCODING_GAMMA = 0u;
layout(constant_id = 3) const uint SPEC_POLY_TRANSFER = 0u;
layout(constant_id = 4) const uint SPEC_TONE_SHAPING = 0u;
layout(constant_id = 5) const uint SPEC_DITHER = 0u;
layout(constant_id = 6) const uint SPEC_EIGENGRAU = 0u;

layout(set = 0, binding = 0) uniform mediump sampler2D inset_tex;

layout(set = 1, binding = 0, std140) uniform StreamUniforms {
    mat4 reprojection_transform;
    vec4 ffe_bounds;
    vec4 ffe_center;
    vec4 ffe_left_arg;
    vec4 ffe_left_out;
    vec4 ffe_right_arg;
    vec4 ffe_right_out;
    mediump vec4 transfer_poly_0;
    mediump vec4 transfer_poly_1;
    vec4 ck_channel0;
    mediump vec4 ck_channel1;
    mediump vec4 ck_channel2;
    vec4 main_and_inset_scale;
    vec4 inset_rect;
    vec4 inset_params;
    vec4 quad_uv_rect;
    uvec4 meta;
    // .x = toe_strength, .y = shoulder_strength, .z = dither_scale (0.0 or 0.5/255.0)
    mediump vec4 tone_params;
    // .x = strength, .y = inv_ceiling, .z = chroma, .w = inv_grain_size
    mediump vec4 eigengrau_params;
} u;

const mediump float DIV12 = 1.0 / 12.92;
const mediump float DIV1 = 1.0 / 1.055;
const mediump float THRESHOLD = 0.04045;
const mediump float SRGB_GAMMA = 2.4;

layout(location = 0) in highp vec2 uv;
layout(location = 0) out mediump vec4 out_color;

mediump vec3 apply_color_transfer(mediump vec3 color) {
    if (SPEC_POLY_TRANSFER != 0u) {
        mediump vec3 c = max(color, vec3(0.0));
        mediump vec3 t = c - vec3(THRESHOLD);
        mediump vec3 p = vec3(u.transfer_poly_1.x);
        p = fma(p, t, vec3(u.transfer_poly_0.w));
        p = fma(p, t, vec3(u.transfer_poly_0.z));
        p = fma(p, t, vec3(u.transfer_poly_0.y));
        p = fma(p, t, vec3(u.transfer_poly_0.x));
        mediump vec3 dark = c * DIV12;
        return max(mix(p, dark, lessThan(c, vec3(THRESHOLD))), vec3(0.0));
    }
    if (SPEC_SRGB_TO_LINEAR != 0u && SPEC_ENCODING_GAMMA != 0u) {
        highp float enc_gamma = u.inset_params.z;
        highp vec3 hc = max(vec3(color), vec3(0.0));
        bvec3 is_low = lessThan(hc, vec3(THRESHOLD));
        highp vec3 base = mix((hc + vec3(0.055)) * DIV1, hc * DIV12, is_low);
        highp vec3 exponent = mix(vec3(SRGB_GAMMA * enc_gamma), vec3(enc_gamma), is_low);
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
    mediump vec2 q = p - 64.0 * floor(p * (1.0 / 64.0));
    return fract(52.9829 * fract(dot(q, vec2(0.06711056, 0.00583715))));
}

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
    highp vec2 inset_local = uv;
    mediump float edge_fade = u.inset_params.x;
    mediump float weight = 1.0;
    if (edge_fade > 0.0) {
        mediump float radius = length(vec2(inset_local) - 0.5) * 2.0;
        weight = 1.0 - smoothstep(1.0 - edge_fade, 1.0, radius);
        if (weight <= 0.0) {
            out_color = vec4(0.0);
            return;
        }
    }

    highp float half_texel = u.inset_params.y;
    highp vec2 clamped = clamp(inset_local, vec2(half_texel), vec2(1.0 - half_texel));
    highp vec2 inset_uv = vec2((float(u.meta.x) + clamped.x) * 0.5, clamped.y)
        * u.main_and_inset_scale.zw;
    mediump vec3 color = textureLod(inset_tex, inset_uv, 0.0).rgb;
    if (SPEC_DITHER != 0u) {
        mediump float n = (ign_fast(gl_FragCoord.xy) - 0.5) * (1.0 / 255.0);
        color = max(color + step(vec3(1e-4), color) * n, vec3(0.0));
    }
    color = apply_color_transfer(color);
    if (SPEC_TONE_SHAPING != 0u) {
        color = apply_tone(color);
    }
    if (SPEC_EIGENGRAU != 0u) {
        color = apply_eigengrau(color);
    }
    out_color = vec4(color, weight);
}
