#version 450

layout(push_constant) uniform PushConstants {
    int view_idx;
    int per_eye;
    // Part of the buffer holding the picture, from its top-left corner. Below 1 when the decoder
    // allocated the coded size, e.g. an HEVC picture padded to 64 pixel CTBs.
    vec2 picture_scale;
    float edge_fade;
    float encoding_gamma;
    uint flags;
} pc;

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

const uint N_WING = 16u;
const uint N_CELLS = N_WING * 2u + 1u; // 33 cells per axis per view tile
const uint VERTS_PER_TILE = N_CELLS * N_CELLS * 6u;

highp float grid_coord(uint idx, highp float lo, highp float hi) {
    // 15% linear + 85% quadratic clustering toward lo/hi: <0.65 px error at the FFE sqrt() knee.
    if (idx <= N_WING) {
        highp float s = float(N_WING - idx) / float(N_WING);
        return lo * (1.0 - (0.15 * s + 0.85 * s * s));
    }
    highp float s = float(idx - (N_WING + 1u)) / float(N_WING);
    return hi + (1.0 - hi) * (0.15 * s + 0.85 * s * s);
}

highp vec2 eval_ffe(highp vec2 local) {
    highp vec2 s;
    if (local.x < fov.ffe_bounds.x) {
        s.x = fma(
            sqrt(max(fma(fov.ffe_left_arg.x, local.x, fov.ffe_left_arg.z), 0.0)),
            fov.ffe_left_out.x,
            fov.ffe_left_out.z);
    } else if (local.x > fov.ffe_bounds.z) {
        s.x = fma(
            sqrt(max(fma(fov.ffe_right_arg.x, local.x, fov.ffe_right_arg.z), 0.0)),
            fov.ffe_right_out.x,
            fov.ffe_right_out.z);
    } else {
        s.x = fma(local.x, fov.ffe_center.x, fov.ffe_center.z);
    }

    if (local.y < fov.ffe_bounds.y) {
        s.y = fma(
            sqrt(max(fma(fov.ffe_left_arg.y, local.y, fov.ffe_left_arg.w), 0.0)),
            fov.ffe_left_out.y,
            fov.ffe_left_out.w);
    } else if (local.y > fov.ffe_bounds.w) {
        s.y = fma(
            sqrt(max(fma(fov.ffe_right_arg.y, local.y, fov.ffe_right_arg.w), 0.0)),
            fov.ffe_right_out.y,
            fov.ffe_right_out.w);
    } else {
        s.y = fma(local.y, fov.ffe_center.y, fov.ffe_center.w);
    }
    return clamp(s, fov.clamp_bounds.xy, fov.clamp_bounds.zw);
}
#endif

layout(location = 0) out highp vec2 uv;

void main() {
#ifdef DESKTOP_FOVEATION
    uint vid = uint(gl_VertexIndex);
    uint tile_idx = vid / VERTS_PER_TILE;
    uint local_vid = vid - tile_idx * VERTS_PER_TILE;
    uint views_x = max(uint(fov.grid_scale.x + 0.5), 1u);
    uint ty = tile_idx / views_x;
    uint tx = tile_idx - ty * views_x;

    uint cell = local_vid / 6u;
    uint vc = local_vid - cell * 6u;
    uint cy = cell / N_CELLS;
    uint cx = cell - cy * N_CELLS;
    uint vx = cx + ((vc == 1u || vc == 2u || vc == 4u) ? 1u : 0u);
    uint vy = cy + ((vc == 2u || vc == 4u || vc == 5u) ? 1u : 0u);

    highp vec2 local = vec2(
        grid_coord(vx, fov.ffe_bounds.x, fov.ffe_bounds.z),
        grid_coord(vy, fov.ffe_bounds.y, fov.ffe_bounds.w));
    highp vec2 tile = vec2(float(tx), float(ty));
    highp vec2 screen_uv = (tile + local) / fov.grid_scale.xy;
    gl_Position = vec4((screen_uv - 0.5) * 2.0, 0.0, 1.0);
    uv = (tile + eval_ffe(local)) * fov.grid_scale.zw;
#else
    highp vec2 screen_uv = vec2(gl_VertexIndex & 1, gl_VertexIndex >> 1);
    gl_Position = vec4((screen_uv - 0.5) * 2.0, 0.0, 1.0);
    // In Vulkan, row 0 is the top of both the decoded buffer and the target image.
    uv = screen_uv * pc.picture_scale;
#endif
}
