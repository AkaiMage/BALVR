#version 450

const float DIV12 = 1.0 / 12.92;
const float DIV1 = 1.0 / 1.055;
const float THRESHOLD = 0.04045;
const vec3 GAMMA = vec3(2.4);

layout(constant_id = 0) const bool ENABLE_SRGB_CORRECTION = false;
layout(constant_id = 1) const float ENCODING_GAMMA = 0.0;

layout(constant_id = 2) const bool ENABLE_UPSCALING = false;
layout(constant_id = 3) const bool UPSCALE_USE_EDGE_DIRECTION = true;
layout(constant_id = 4) const float UPSCALE_EDGE_THRESHOLD = 4.0 / 255.0;
layout(constant_id = 5) const float UPSCALE_EDGE_SHARPNESS = 2.0;

layout(constant_id = 6) const bool ENABLE_FFE = false;
// Debug comparison for a 4:4:4 stream: the right half of each view reduces color to 4:2:0.
layout(constant_id = 7) const bool CHROMA_420_PREVIEW = false;

// BT.709 luma weights, the matrix PyroWave codes in.
const float KR = 0.2126;
const float KG = 0.7152;
const float KB = 0.0722;

layout(push_constant) uniform PushConstant {
    mat4 reprojection_transform;
    uint view_idx;
    uint passthrough_mode; // 0: Blend, 1: RGB chroma key, 2: HSV chroma key
    float blend_alpha;
    // Nonzero: ck_channel0 is a flashlight hole (center px, radius px, feather px), not a chroma key.
    uint flashlight;
    vec4 ck_channel0;
    vec4 ck_channel1;
    vec4 ck_channel2;
} pc;

layout(set = 0, binding = 0) uniform sampler2D stream_tex;

struct FoveationEyeUniforms {
    vec4 c1_c2;
    vec4 lo_hi_bound;
    vec4 a_left_b_left;
    vec4 a_right_b_right;
    vec4 c_right;
};

layout(set = 1, binding = 0, std140) uniform FoveationUniforms {
    vec4 view_ratio_edge_ratio;
    FoveationEyeUniforms eyes[2];
} foveation;

layout(location = 0) in vec2 in_uv;
layout(location = 0) out vec4 out_color;

float smoothstep_safe(float e0, float e1, float x) {
    float denom = e1 - e0;
    if (abs(denom) < 1e-6) {
        return step(e0, x);
    }
    float t = clamp((x - e0) / denom, 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

vec2 rgb_to_cbcr(vec3 rgb) {
    float y = KR * rgb.r + KG * rgb.g + KB * rgb.b;
    return vec2((rgb.b - y) / (2.0 * (1.0 - KB)), (rgb.r - y) / (2.0 * (1.0 - KR)));
}

// Average chroma of one 2x2 block of stream texels, as a 4:2:0 encoder stores it.
vec2 block_cbcr(ivec2 block) {
    ivec2 origin = block * 2;
    vec3 sum = texelFetch(stream_tex, origin, 0).rgb
        + texelFetch(stream_tex, origin + ivec2(1, 0), 0).rgb
        + texelFetch(stream_tex, origin + ivec2(0, 1), 0).rgb
        + texelFetch(stream_tex, origin + ivec2(1, 1), 0).rgb;
    return rgb_to_cbcr(sum * 0.25);
}

// Keeps the luma of `color` and replaces its chroma with the 2x2 block averages around
// `texel_uv`, upsampled bilinearly from center-sited samples like the PyroWave client does.
vec3 reduce_chroma_420(vec2 texel_uv, vec3 color) {
    ivec2 size = textureSize(stream_tex, 0);
    ivec2 max_block = (size / 2) - 1;
    vec2 pos = (texel_uv * vec2(size) - 1.0) * 0.5;
    vec2 base = floor(pos);
    vec2 weight = pos - base;
    ivec2 b0 = clamp(ivec2(base), ivec2(0), max_block);
    ivec2 b1 = clamp(ivec2(base) + 1, ivec2(0), max_block);
    vec2 top = mix(block_cbcr(b0), block_cbcr(ivec2(b1.x, b0.y)), weight.x);
    vec2 bottom = mix(block_cbcr(ivec2(b0.x, b1.y)), block_cbcr(b1), weight.x);
    vec2 cbcr = mix(top, bottom, weight.y);

    float y = KR * color.r + KG * color.g + KB * color.b;
    float red = y + cbcr.y * (2.0 * (1.0 - KR));
    float blue = y + cbcr.x * (2.0 * (1.0 - KB));
    float green = (y - KR * red - KB * blue) / KG;
    return clamp(vec3(red, green, blue), vec3(0.0), vec3(1.0));
}

float chroma_key_mask(vec3 color) {
    vec3 start_max = vec3(pc.ck_channel0.x, pc.ck_channel1.x, pc.ck_channel2.x);
    vec3 start_min = vec3(pc.ck_channel0.y, pc.ck_channel1.y, pc.ck_channel2.y);
    vec3 end_min = vec3(pc.ck_channel0.z, pc.ck_channel1.z, pc.ck_channel2.z);
    vec3 end_max = vec3(pc.ck_channel0.w, pc.ck_channel1.w, pc.ck_channel2.w);

    vec2 start_mask = vec2(
        smoothstep_safe(start_min.y, start_max.y, color.y),
        smoothstep_safe(start_min.z, start_max.z, color.z)
    );
    vec2 end_mask = vec2(
        smoothstep_safe(end_min.y, end_max.y, color.y),
        smoothstep_safe(end_min.z, end_max.z, color.z)
    );
    vec2 sv_mask = max(start_mask, end_mask);
    // create t1 < t2 < t3, based on the rotated hue starting with start_max.x representing 0.
    float t3 = end_max.x - start_max.x;
    // check hue range
    if (t3 > 1.0) {
        return max(sv_mask.x, sv_mask.y);
    }
    float x = fract(color.x - start_max.x);
    float t1 = fract(start_min.x - start_max.x);
    float t2 = fract(end_min.x - start_max.x);

    return max(
        max(smoothstep_safe(t1, 0.0, x), smoothstep_safe(t2, t3, x)),
        max(sv_mask.x, sv_mask.y)
    );
}

vec3 rgb_to_hsv(vec3 rgb) {
    float cmax = max(rgb.r, max(rgb.g, rgb.b));
    float cmin = min(rgb.r, min(rgb.g, rgb.b));
    float delta = cmax - cmin;

    float h = 0.0;
    float s = 0.0;
    float v = cmax;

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

//============================================================================================================
//
//
//                  Copyright (c) 2023, Qualcomm Innovation Center, Inc. All rights reserved.
//                              SPDX-License-Identifier: BSD-3-Clause
//
//============================================================================================================

float fastLanczos2(float x) {
    float wA = x - 4.0;
    float wB = x * wA - wA;
    wA *= wA;
    return wB * wA;
}

vec2 weightY(float dx, float dy, float c, vec3 data) {
    float stdA = data.x;
    vec2 dir = data.yz;
    float edgeDis = (dx * dir.y) + (dy * dir.x);
    float x = ((dx * dx) + (dy * dy))
        + ((edgeDis * edgeDis) * ((clamp((c * c) * stdA, 0.0, 1.0) * 0.7) - 1.0));
    float w = fastLanczos2(x);
    return vec2(w, w * c);
}

vec2 weightYned(float dx, float dy, float c, float data) {
    float stdA = data;
    float x = ((dx * dx) + (dy * dy)) * 0.55 + clamp(abs(c) * stdA, 0.0, 1.0);
    float w = fastLanczos2(x);
    return vec2(w, w * c);
}

vec2 edgeDirection(vec4 left, vec4 right) {
    float RxLz = right.x + (-left.z);
    float RwLy = right.w + (-left.y);
    vec2 delta;
    delta.x = RxLz + RwLy;
    delta.y = RxLz + (-RwLy);
    float lengthInv = inversesqrt((delta.x * delta.x + 3.075740e-05) + (delta.y * delta.y));
    return vec2(delta.x * lengthInv, delta.y * lengthInv);
}

vec4 sgsr(vec4 in_TEXCOORD0, float source_resolution_multiplier) {
    // https://github.com/SnapdragonStudios/snapdragon-gsr/issues/2
    vec2 dim = vec2(textureSize(stream_tex, 0)) * source_resolution_multiplier;
    vec4 viewport_info = vec4(1.0 / dim.x, 1.0 / dim.y, dim.x, dim.y);

    vec4 color;
    vec4 texSample = textureLod(stream_tex, in_TEXCOORD0.xy, 0.0);
    color.xyz = texSample.xyz;

    // all of these 1 values are the OperationMode
    // see https://github.com/SnapdragonStudios/snapdragon-gsr/tree/main/sgsr/v1#operation-mode
    vec2 imgCoord = (in_TEXCOORD0.xy * viewport_info.zw) + vec2(-0.5, 0.5);
    vec2 imgCoordPixel = floor(imgCoord);
    vec2 coord = imgCoordPixel * viewport_info.xy;
    vec2 pl = imgCoord + (-imgCoordPixel);
    vec4 left = textureGather(stream_tex, coord, 1);

    float edgeVote = abs(left.z - left.y) + abs(color.y - left.y) + abs(color.y - left.z);
    if (edgeVote > UPSCALE_EDGE_THRESHOLD) {
        coord.x += viewport_info.x;

        vec4 right = textureGather(stream_tex, coord + vec2(viewport_info.x, 0.0), 1);
        vec4 upDown;
        vec4 texGatherA = textureGather(stream_tex, coord + vec2(0.0, -viewport_info.y), 1);
        upDown.x = texGatherA.w;
        upDown.y = texGatherA.z;
        vec4 texGatherB = textureGather(stream_tex, coord + vec2(0.0, viewport_info.y), 1);
        upDown.z = texGatherB.y;
        upDown.w = texGatherB.x;

        float mean = (left.y + left.z + right.x + right.w) * 0.25;
        left -= vec4(mean);
        right -= vec4(mean);
        upDown -= vec4(mean);
        color.w = color.y - mean;

        float sum = (((abs(left.x) + abs(left.y)) + abs(left.z)) + abs(left.w))
            + (((abs(right.x) + abs(right.y)) + abs(right.z)) + abs(right.w))
            + (((abs(upDown.x) + abs(upDown.y)) + abs(upDown.z)) + abs(upDown.w));
        float sumMean = 1.014185e+01 / sum;
        float stdA = sumMean * sumMean;

        vec2 aWY;
        if (UPSCALE_USE_EDGE_DIRECTION) {
            vec3 data = vec3(stdA, edgeDirection(left, right));
            aWY = weightY(pl.x, pl.y + 1.0, upDown.x, data);
            aWY += weightY(pl.x - 1.0, pl.y + 1.0, upDown.y, data);
            aWY += weightY(pl.x - 1.0, pl.y - 2.0, upDown.z, data);
            aWY += weightY(pl.x, pl.y - 2.0, upDown.w, data);
            aWY += weightY(pl.x + 1.0, pl.y - 1.0, left.x, data);
            aWY += weightY(pl.x, pl.y - 1.0, left.y, data);
            aWY += weightY(pl.x, pl.y, left.z, data);
            aWY += weightY(pl.x + 1.0, pl.y, left.w, data);
            aWY += weightY(pl.x - 1.0, pl.y - 1.0, right.x, data);
            aWY += weightY(pl.x - 2.0, pl.y - 1.0, right.y, data);
            aWY += weightY(pl.x - 2.0, pl.y, right.z, data);
            aWY += weightY(pl.x - 1.0, pl.y, right.w, data);
        } else {
            float data = stdA;
            aWY = weightYned(pl.x, pl.y + 1.0, upDown.x, data);
            aWY += weightYned(pl.x - 1.0, pl.y + 1.0, upDown.y, data);
            aWY += weightYned(pl.x - 1.0, pl.y - 2.0, upDown.z, data);
            aWY += weightYned(pl.x, pl.y - 2.0, upDown.w, data);
            aWY += weightYned(pl.x + 1.0, pl.y - 1.0, left.x, data);
            aWY += weightYned(pl.x, pl.y - 1.0, left.y, data);
            aWY += weightYned(pl.x, pl.y, left.z, data);
            aWY += weightYned(pl.x + 1.0, pl.y, left.w, data);
            aWY += weightYned(pl.x - 1.0, pl.y - 1.0, right.x, data);
            aWY += weightYned(pl.x - 2.0, pl.y - 1.0, right.y, data);
            aWY += weightYned(pl.x - 2.0, pl.y, right.z, data);
            aWY += weightYned(pl.x - 1.0, pl.y, right.w, data);
        }

        float finalY = aWY.y / aWY.x;
        float maxY = max(max(left.y, left.z), max(right.x, right.w));
        float minY = min(min(left.y, left.z), min(right.x, right.w));
        float deltaY = clamp(UPSCALE_EDGE_SHARPNESS * finalY, minY, maxY) - color.w;

        // smooth high contrast input
        deltaY = clamp(deltaY, -23.0 / 255.0, 23.0 / 255.0);

        color.xyz = clamp(color.xyz + vec3(deltaY), vec3(0.0), vec3(1.0));
    }

    color.w = 1.0; // assume alpha channel is not used
    return color;
}

void main() {
    vec2 corrected_uv = in_uv;
    // tell upscaler to target a lower resolution for the edges
    float upscale_source_resolution = 1.0;
    if (ENABLE_FFE) {
        vec2 view_size_ratio = foveation.view_ratio_edge_ratio.xy;
        vec2 edge_ratio = foveation.view_ratio_edge_ratio.zw;
        FoveationEyeUniforms eye = foveation.eyes[pc.view_idx];

        vec2 c1 = eye.c1_c2.xy;
        vec2 c2 = eye.c1_c2.zw;
        vec2 lo_bound = eye.lo_hi_bound.xy;
        vec2 hi_bound = eye.lo_hi_bound.zw;

        vec2 a_left = eye.a_left_b_left.xy;
        vec2 b_left = eye.a_left_b_left.zw;

        vec2 a_right = eye.a_right_b_right.xy;
        vec2 b_right = eye.a_right_b_right.zw;
        vec2 c_right = eye.c_right.xy;

        if (pc.view_idx == 1u) {
            corrected_uv.x = 1.0 - corrected_uv.x;
        }

        vec2 center = (corrected_uv - c1) * edge_ratio / c2;
        vec2 left_edge = (-b_left + sqrt(b_left * b_left + 4.0 * a_left * corrected_uv)) / (2.0 * a_left);
        vec2 right_edge = (-b_right + sqrt(b_right * b_right - 4.0 * (c_right - a_right * corrected_uv))) / (2.0 * a_right);

        if (corrected_uv.x < lo_bound.x) {
            corrected_uv.x = left_edge.x;
            upscale_source_resolution *= edge_ratio.x;
        } else if (corrected_uv.x > hi_bound.x) {
            corrected_uv.x = right_edge.x;
            upscale_source_resolution *= edge_ratio.x;
        } else {
            corrected_uv.x = center.x;
        }

        if (corrected_uv.y < lo_bound.y) {
            corrected_uv.y = left_edge.y;
            upscale_source_resolution *= edge_ratio.y;
        } else if (corrected_uv.y > hi_bound.y) {
            corrected_uv.y = right_edge.y;
            upscale_source_resolution *= edge_ratio.y;
        } else {
            corrected_uv.y = center.y;
        }

        corrected_uv *= view_size_ratio;

        if (pc.view_idx == 1u) {
            corrected_uv.x = 1.0 - corrected_uv.x;
        }
    }

    vec3 color;
    if (ENABLE_UPSCALING) {
        color = sgsr(vec4(corrected_uv, 0.0, 0.0), upscale_source_resolution).xyz;
    } else {
        color = texture(stream_tex, corrected_uv).rgb;
    }

    if (CHROMA_420_PREVIEW) {
        if (in_uv.x > 0.5) {
            color = reduce_chroma_420(corrected_uv, color);
        }
        if (abs(in_uv.x - 0.5) < 0.0006) {
            color = vec3(0.5);
        }
    }

    if (ENABLE_SRGB_CORRECTION) {
        vec3 condition = vec3(
            float(color.r < THRESHOLD),
            float(color.g < THRESHOLD),
            float(color.b < THRESHOLD)
        );
        vec3 lowValues = color * DIV12;
        vec3 highValues = pow((color + vec3(0.055)) * DIV1, GAMMA);
        color = condition * lowValues + (1.0 - condition) * highValues;
    }

    if (ENCODING_GAMMA != 0.0) {
        vec3 enc_condition = vec3(
            float(color.r < 0.0),
            float(color.g < 0.0),
            float(color.b < 0.0)
        );
        vec3 enc_highValues = pow(max(color, vec3(0.0)), vec3(ENCODING_GAMMA));
        color = enc_condition * color + (1.0 - enc_condition) * enc_highValues;
    }

    float alpha = pc.blend_alpha; // Default to Blend passthrough mode
    if (pc.passthrough_mode != 0u) { // Chroma key
        vec3 current = color;
        if (pc.passthrough_mode == 2u) { // HSV mode
            current = rgb_to_hsv(color);
        }
        float mask = chroma_key_mask(current);

        // Note: because of this calculation, we require premultiplied alpha option in the XR layer
        color = max(color * mask, vec3(0.0));
        alpha = mask;
    }

    if (pc.flashlight != 0u) {
        if (pc.ck_channel0.z > 0.0) {
            vec2 center = pc.ck_channel0.xy;
            float radius = pc.ck_channel0.z;
            float feather = max(pc.ck_channel0.w, 1.0);
            float hole = 1.0 - smoothstep(radius - feather, radius, distance(gl_FragCoord.xy, center));
            alpha = min(alpha, 1.0 - hole);
        }
        if (pc.ck_channel1.z > 0.0) {
            vec2 center = pc.ck_channel1.xy;
            float radius = pc.ck_channel1.z;
            float feather = max(pc.ck_channel1.w, 1.0);
            float hole = 1.0 - smoothstep(radius - feather, radius, distance(gl_FragCoord.xy, center));
            alpha = min(alpha, 1.0 - hole);
        }
    }

    out_color = vec4(color, alpha);
}
