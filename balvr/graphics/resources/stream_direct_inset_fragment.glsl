#version 450

layout(constant_id = 0) const uint SPEC_ENABLE_FFE = 0u;
layout(constant_id = 1) const uint SPEC_SRGB_TO_LINEAR = 0u;
layout(constant_id = 2) const uint SPEC_ENCODING_GAMMA = 0u;
layout(constant_id = 3) const uint SPEC_POLY_TRANSFER = 0u;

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

mediump float ign(highp vec2 p) {
    return fract(52.9829189 * fract(dot(p, vec2(0.06711056, 0.00583715))));
}

mediump vec3 apply_tone_and_dither(mediump vec3 color) {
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
    mediump float dither_scale = u.tone_params.z;
    if (dither_scale > 0.0) {
        mediump float tpdf = ign(gl_FragCoord.xy) + ign(gl_FragCoord.xy + vec2(47.0, 17.0)) - 1.0;
        mediump vec3 srgb_slope = max(2.275 * sqrt(max(color, vec3(0.0))), vec3(0.0774));
        mediump vec3 non_black = step(vec3(1e-5), color);
        color = max(color + non_black * (tpdf * dither_scale) * srgb_slope, vec3(0.0));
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
    }

    highp float half_texel = u.inset_params.y;
    highp vec2 clamped = clamp(inset_local, vec2(half_texel), vec2(1.0 - half_texel));
    highp vec2 inset_uv = vec2((float(u.meta.x) + clamped.x) * 0.5, clamped.y)
        * u.main_and_inset_scale.zw;
    mediump vec3 color = apply_color_transfer(textureLod(inset_tex, inset_uv, 0.0).rgb);
    color = apply_tone_and_dither(color);
    out_color = vec4(color, weight);
}
