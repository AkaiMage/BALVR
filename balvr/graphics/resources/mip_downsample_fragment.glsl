#version 450

// Exact 8x8 Lanczos-2 (a = 2) 2x downsampler folded into 4x4 = 16 hardware bilinear taps.
// For a 2x downsample, the inner-lobe source texels (±0.5, ±1.5) are both positive and the
// outer-lobe source texels (±2.5, ±3.5) are both negative, so hardware bilinear filtering
// computes the exact 8-tap 1D Lanczos-2 weights with half as many fetches per axis.
layout(push_constant) uniform PushConstants {
    vec2 inv_src_size;
} pc;

layout(set = 0, binding = 0) uniform mediump sampler2D src_tex;
layout(location = 0) in highp vec2 uv;
layout(location = 0) out mediump vec4 color;

const highp float O_IN = 0.711510;
const highp float O_OUT = 2.674462;
const mediump float W_IN = 0.550803;
const mediump float W_OUT = -0.050803;

void main() {
    highp vec2 dx_in = vec2(pc.inv_src_size.x * O_IN, 0.0);
    highp vec2 dx_out = vec2(pc.inv_src_size.x * O_OUT, 0.0);
    highp vec2 dy_in = vec2(0.0, pc.inv_src_size.y * O_IN);
    highp vec2 dy_out = vec2(0.0, pc.inv_src_size.y * O_OUT);

    highp vec2 rows[4] = vec2[4](uv - dy_out, uv - dy_in, uv + dy_in, uv + dy_out);
    mediump float rw[4] = float[4](W_OUT, W_IN, W_IN, W_OUT);

    mediump vec4 acc = vec4(0.0);
    for (int j = 0; j < 4; ++j) {
        highp vec2 r = rows[j];
        mediump vec4 row_sum =
            texture(src_tex, r - dx_out) * W_OUT +
            texture(src_tex, r - dx_in) * W_IN +
            texture(src_tex, r + dx_in) * W_IN +
            texture(src_tex, r + dx_out) * W_OUT;
        acc += row_sum * rw[j];
    }

    color = max(acc, vec4(0.0));
}
