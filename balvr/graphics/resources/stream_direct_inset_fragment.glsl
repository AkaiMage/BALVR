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
        mediump float enc_gamma = u.inset_params.z;
        bvec3 is_low = lessThan(color, vec3(THRESHOLD));
        mediump vec3 base = mix((color + vec3(0.055)) * DIV1, max(color, vec3(0.0)) * DIV12, is_low);
        mediump vec3 exponent = mix(vec3(SRGB_GAMMA * enc_gamma), vec3(enc_gamma), is_low);
        return pow(base, exponent);
    }
    if (SPEC_SRGB_TO_LINEAR != 0u) {
        mediump vec3 low_vals = color * DIV12;
        mediump vec3 high_vals = pow((color + vec3(0.055)) * DIV1, vec3(SRGB_GAMMA));
        return mix(high_vals, low_vals, lessThan(color, vec3(THRESHOLD)));
    }
    if (SPEC_ENCODING_GAMMA != 0u) {
        mediump float enc_gamma = u.inset_params.z;
        return pow(max(color, vec3(0.0)), vec3(enc_gamma));
    }
    return color;
}

void main() {
    uint view_idx = u.meta.x;

    highp vec2 corrected_uv = uv;
    if (SPEC_ENABLE_FFE != 0u) {
        if (view_idx == 1u) {
            corrected_uv.x = 1.0 - corrected_uv.x;
        }

        if (corrected_uv.x < u.ffe_bounds.x) {
            corrected_uv.x = fma(sqrt(fma(u.ffe_left_arg.x, corrected_uv.x, u.ffe_left_arg.z)), u.ffe_left_out.x, u.ffe_left_out.z);
        } else if (corrected_uv.x > u.ffe_bounds.z) {
            corrected_uv.x = fma(sqrt(fma(u.ffe_right_arg.x, corrected_uv.x, u.ffe_right_arg.z)), u.ffe_right_out.x, u.ffe_right_out.z);
        } else {
            corrected_uv.x = fma(corrected_uv.x, u.ffe_center.x, u.ffe_center.z);
        }

        if (corrected_uv.y < u.ffe_bounds.y) {
            corrected_uv.y = fma(sqrt(fma(u.ffe_left_arg.y, corrected_uv.y, u.ffe_left_arg.w)), u.ffe_left_out.y, u.ffe_left_out.w);
        } else if (corrected_uv.y > u.ffe_bounds.w) {
            corrected_uv.y = fma(sqrt(fma(u.ffe_right_arg.y, corrected_uv.y, u.ffe_right_arg.w)), u.ffe_right_out.y, u.ffe_right_out.w);
        } else {
            corrected_uv.y = fma(corrected_uv.y, u.ffe_center.y, u.ffe_center.w);
        }

        if (view_idx == 1u) {
            corrected_uv.x = 1.0 - corrected_uv.x;
        }
    }

    highp vec2 inset_local = (corrected_uv - u.inset_rect.xy) / u.inset_rect.zw;
    if (inset_local.x < 0.0 || inset_local.x > 1.0 || inset_local.y < 0.0 || inset_local.y > 1.0) {
        discard;
    }

    mediump float edge_fade = u.inset_params.x;
    mediump float weight = 1.0;
    if (edge_fade > 0.0) {
        mediump float radius = length(vec2(inset_local) - 0.5) * 2.0;
        weight = 1.0 - smoothstep(1.0 - edge_fade, 1.0, radius);
        if (weight <= 0.0) {
            discard;
        }
    }

    highp float half_texel = u.inset_params.y;
    highp vec2 clamped = clamp(inset_local, vec2(half_texel), vec2(1.0 - half_texel));
    highp vec2 inset_uv = vec2((float(view_idx) + clamped.x) * 0.5, clamped.y)
        * u.main_and_inset_scale.zw;
    mediump vec3 color = apply_color_transfer(textureLod(inset_tex, inset_uv, 0.0).rgb);
    out_color = vec4(color, weight);
}
