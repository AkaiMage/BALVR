#version 450

layout(set = 1, binding = 0, std140) uniform StreamUniforms {
    mat4 reprojection_transform;
    vec4 ffe_bounds;
    vec4 ffe_center;
    vec4 ffe_left_arg;
    vec4 ffe_left_out;
    vec4 ffe_right_arg;
    vec4 ffe_right_out;
    vec4 transfer_poly_0;
    vec4 transfer_poly_1;
    vec4 ck_channel0;
    vec4 ck_channel1;
    vec4 ck_channel2;
    // .xy = main_picture_scale, .zw = inset_picture_scale
    vec4 main_and_inset_scale;
    // .xy = inset_origin_uv, .zw = inset_size_uv (in eye's encoded picture UV space)
    vec4 inset_rect;
    // Main pass: .x = cutout_radius_norm (0..1), .z = encoding_gamma, .w = blend_alpha
    // Inset pass: .x = inset_edge_fade, .y = inset_half_texel, .z = encoding_gamma, .w = blend_alpha
    vec4 inset_params;
    // Main pass (cutout): exact unpadded inset output-space UV rect [ix0, iy0, ix1, iy1]
    // Inset pass: exact unpadded inset output-space UV rect [ix0, iy0, ix1, iy1]
    vec4 quad_uv_rect;
    // .x = view_idx
    // .y = passthrough_mode
    // .z = draw_mode:
    //      0 = plain 2-tri quad (main, no FFE, no cutout)
    //      1 = 25x25 FFE mesh (main, no cutout)
    //      2 = 25x25 FFE mesh (or 1x1 if !enable_ffe) with watertight 8-gon inset cutout
    //      3 = 2-ring 24-gon circular disk (inset, feathered)
    //      4 = 2-tri quad (inset, hard-edged)
    // .w = flags: bit 0 = enable_ffe, bit 1 = per_eye
    uvec4 meta;
    vec4 tone_params;
} u;

layout(location = 0) out highp vec2 out_uv;

const uint N_WING = 16u;
const uint N_CELLS = N_WING * 2u + 1u; // 33 cells per axis: [0..15]=left wing, 16=center, [17..32]=right wing
const float PI = 3.14159265359;
const uint INSET_SEGS = 24u;
// Circumscribed factor 1 / cos(PI / 24) so the 24-gon strictly encloses the unit circle.
const float INSET_OUTER_R = 1.008629;

highp vec2 eval_ffe(highp vec2 uv, uint view_idx, bool enable_ffe) {
    if (!enable_ffe) {
        return uv;
    }
    highp vec2 c = uv;
    if (view_idx == 1u) {
        c.x = 1.0 - c.x;
    }
    if (c.x < u.ffe_bounds.x) {
        c.x = fma(sqrt(max(fma(u.ffe_left_arg.x, c.x, u.ffe_left_arg.z), 0.0)), u.ffe_left_out.x, u.ffe_left_out.z);
    } else if (c.x > u.ffe_bounds.z) {
        c.x = fma(sqrt(max(fma(u.ffe_right_arg.x, c.x, u.ffe_right_arg.z), 0.0)), u.ffe_right_out.x, u.ffe_right_out.z);
    } else {
        c.x = fma(c.x, u.ffe_center.x, u.ffe_center.z);
    }
    if (c.y < u.ffe_bounds.y) {
        c.y = fma(sqrt(max(fma(u.ffe_left_arg.y, c.y, u.ffe_left_arg.w), 0.0)), u.ffe_left_out.y, u.ffe_left_out.w);
    } else if (c.y > u.ffe_bounds.w) {
        c.y = fma(sqrt(max(fma(u.ffe_right_arg.y, c.y, u.ffe_right_arg.w), 0.0)), u.ffe_right_out.y, u.ffe_right_out.w);
    } else {
        c.y = fma(c.y, u.ffe_center.y, u.ffe_center.w);
    }
    if (view_idx == 1u) {
        c.x = 1.0 - c.x;
    }
    return c;
}

highp float grid_coord(uint idx, highp float lo, highp float hi) {
    // Blend 15% linear + 85% quadratic toward lo/hi: clusters vertices at the FFE sqrt() knee
    // (<0.65 px error) while keeping every cell >= 9 px wide so 4x4 FDM never hits sub-pixel slivers.
    if (idx <= N_WING) {
        highp float s = float(N_WING - idx) / float(N_WING);
        return lo * (1.0 - (0.15 * s + 0.85 * s * s));
    }
    highp float s = float(idx - (N_WING + 1u)) / float(N_WING);
    return hi + (1.0 - hi) * (0.15 * s + 0.85 * s * s);
}

highp vec2 quad_tri_corner(uint vert_in_cell) {
    // 2 triangles (6 verts) covering [0,1]^2: (0,0)-(1,0)-(1,1) and (0,0)-(1,1)-(0,1)
    if (vert_in_cell == 0u || vert_in_cell == 3u) return vec2(0.0, 0.0);
    if (vert_in_cell == 1u) return vec2(1.0, 0.0);
    if (vert_in_cell == 2u || vert_in_cell == 4u) return vec2(1.0, 1.0);
    return vec2(0.0, 1.0);
}

highp vec2 cutout_perim_pt(uint k, highp vec4 rect) {
    highp float mx = 0.5 * (rect.x + rect.z);
    highp float my = 0.5 * (rect.y + rect.w);
    if (k == 0u) return vec2(rect.z, my);
    if (k == 1u) return vec2(rect.z, rect.w);
    if (k == 2u) return vec2(mx, rect.w);
    if (k == 3u) return vec2(rect.x, rect.w);
    if (k == 4u) return vec2(rect.x, my);
    if (k == 5u) return vec2(rect.x, rect.y);
    if (k == 6u) return vec2(mx, rect.y);
    return vec2(rect.z, rect.y);
}

highp vec2 cutout_oct_pt(uint k, highp vec4 rect, highp float r_cut) {
    highp vec2 center = 0.5 * (rect.xy + rect.zw);
    highp vec2 half_sz = 0.5 * (rect.zw - rect.xy) * r_cut;
    highp float a = float(k) * (0.25 * PI);
    return center + half_sz * vec2(cos(a), sin(a));
}

highp vec2 cutout_vertex_uv(uint local_vid, highp vec4 outer_rect, highp vec4 inset_rect, highp float r_cut) {
    uint tri = local_vid / 3u;
    uint v = local_vid - tri * 3u;
    if (tri < 8u) {
        // 4 outer frame strips: Left, Right, Top, Bottom (2 tris each)
        uint strip = tri >> 1u;
        uint vc = ((tri & 1u) * 3u) + v;
        highp vec4 sr;
        if (strip == 0u) {
            sr = vec4(outer_rect.x, outer_rect.y, inset_rect.x, outer_rect.w);
        } else if (strip == 1u) {
            sr = vec4(inset_rect.z, outer_rect.y, outer_rect.z, outer_rect.w);
        } else if (strip == 2u) {
            sr = vec4(inset_rect.x, outer_rect.y, inset_rect.z, inset_rect.y);
        } else {
            sr = vec4(inset_rect.x, inset_rect.w, inset_rect.z, outer_rect.w);
        }
        bool right_edge = (vc == 1u || vc == 2u || vc == 4u);
        bool bottom_edge = (vc == 2u || vc == 4u || vc == 5u);
        return vec2(right_edge ? sr.z : sr.x, bottom_edge ? sr.w : sr.y);
    }
    // 8-gon ring: 8 sectors x 2 tris = 16 tris (tri 8..23)
    uint rtri = tri - 8u;
    uint k = rtri >> 1u;
    uint kn = (k + 1u) & 7u;
    highp vec2 p0 = cutout_perim_pt(k, inset_rect);
    highp vec2 p1 = cutout_perim_pt(kn, inset_rect);
    highp vec2 q0 = cutout_oct_pt(k, inset_rect, r_cut);
    highp vec2 q1 = cutout_oct_pt(kn, inset_rect, r_cut);
    if ((rtri & 1u) == 0u) {
        if (v == 0u) return p0;
        if (v == 1u) return p1;
        return q1;
    } else {
        if (v == 0u) return p0;
        if (v == 1u) return q1;
        return q0;
    }
}

void main() {
    uint view_idx = u.meta.x;
    uint draw_mode = u.meta.z;
    bool enable_ffe = (u.meta.w & 1u) != 0u;
    bool per_eye = (u.meta.w & 2u) != 0u;
    uint vid = uint(gl_VertexIndex);

    highp vec2 uv;
    if (draw_mode == 0u) {
        uv = mix(u.quad_uv_rect.xy, u.quad_uv_rect.zw, quad_tri_corner(vid));
    } else if (draw_mode == 1u || draw_mode == 2u) {
        highp float x_lo = enable_ffe ? ((view_idx == 1u) ? (1.0 - u.ffe_bounds.z) : u.ffe_bounds.x) : 0.0;
        highp float x_hi = enable_ffe ? ((view_idx == 1u) ? (1.0 - u.ffe_bounds.x) : u.ffe_bounds.z) : 1.0;
        highp float y_lo = enable_ffe ? u.ffe_bounds.y : 0.0;
        highp float y_hi = enable_ffe ? u.ffe_bounds.w : 1.0;
        uint grid_verts = enable_ffe ? (N_CELLS * N_CELLS * 6u) : 0u;

        if (vid < grid_verts) {
            uint cell = vid / 6u;
            uint vc = vid - cell * 6u;
            uint cy = cell / N_CELLS;
            uint cx = cell - cy * N_CELLS;
            if (draw_mode == 2u && cx == N_WING && cy == N_WING) {
                // Skip center cell; replaced by watertight 8-gon cutout appended after grid_verts.
                gl_Position = vec4(0.0, 0.0, 0.0, 1.0);
                out_uv = vec2(0.0);
                return;
            }
            uint vx = cx + ((vc == 1u || vc == 2u || vc == 4u) ? 1u : 0u);
            uint vy = cy + ((vc == 2u || vc == 4u || vc == 5u) ? 1u : 0u);
            uv = vec2(grid_coord(vx, x_lo, x_hi), grid_coord(vy, y_lo, y_hi));
        } else {
            uv = cutout_vertex_uv(
                vid - grid_verts,
                vec4(x_lo, y_lo, x_hi, y_hi),
                u.quad_uv_rect,
                u.inset_params.x
            );
        }
    } else if (draw_mode == 3u) {
        // 2-ring 24-gon circular disk for feathered foveal inset (24 + 48 = 72 tris = 216 verts).
        uint tri = vid / 3u;
        uint v = vid - tri * 3u;
        highp vec2 center = 0.5 * (u.quad_uv_rect.xy + u.quad_uv_rect.zw);
        highp vec2 half_sz = 0.5 * (u.quad_uv_rect.zw - u.quad_uv_rect.xy);
        if (tri < INSET_SEGS) {
            if (v == 0u) {
                uv = center;
            } else {
                uint s = (tri + (v - 1u)) % INSET_SEGS;
                highp float a = float(s) * (2.0 * PI / float(INSET_SEGS));
                uv = center + half_sz * (0.5 * vec2(cos(a), sin(a)));
            }
        } else {
            uint rtri = tri - INSET_SEGS;
            uint s0 = rtri >> 1u;
            uint s1 = (s0 + 1u) % INSET_SEGS;
            highp float a0 = float(s0) * (2.0 * PI / float(INSET_SEGS));
            highp float a1 = float(s1) * (2.0 * PI / float(INSET_SEGS));
            highp vec2 d0 = vec2(cos(a0), sin(a0));
            highp vec2 d1 = vec2(cos(a1), sin(a1));
            highp vec2 in0 = center + half_sz * (0.5 * d0);
            highp vec2 in1 = center + half_sz * (0.5 * d1);
            highp vec2 out0 = center + half_sz * (INSET_OUTER_R * d0);
            highp vec2 out1 = center + half_sz * (INSET_OUTER_R * d1);
            if ((rtri & 1u) == 0u) {
                uv = (v == 0u) ? in0 : ((v == 1u) ? out0 : out1);
            } else {
                uv = (v == 0u) ? in0 : ((v == 1u) ? out1 : in1);
            }
        }
    } else if (draw_mode == 6u) {
        // Standalone S x S OpenXR quad swapchain inside the affine FFE center:
        // single 3-vertex fullscreen triangle (zero diagonal seam, zero eval_ffe).
        highp vec2 corner = vec2((vid == 1u) ? 2.0 : 0.0, (vid == 2u) ? 2.0 : 0.0);
        gl_Position = vec4(corner.x * 2.0 - 1.0, corner.y * 2.0 - 1.0, 0.0, 1.0);
        out_uv = corner;
        return;
    } else if (draw_mode == 5u) {
        // Standalone S x S OpenXR quad swapchain overlapping FFE wings: 8x8 grid over [0,1]^2.
        const uint Q_N = 8u;
        uint cell = vid / 6u;
        uint vc = vid - cell * 6u;
        uint cy = cell / Q_N;
        uint cx = cell - cy * Q_N;
        uint vx = cx + ((vc == 1u || vc == 2u || vc == 4u) ? 1u : 0u);
        uint vy = cy + ((vc == 2u || vc == 4u || vc == 5u) ? 1u : 0u);
        highp vec2 corner = vec2(float(vx), float(vy)) / float(Q_N);
        uv = mix(u.quad_uv_rect.xy, u.quad_uv_rect.zw, corner);
        gl_Position = vec4(corner.x * 2.0 - 1.0, corner.y * 2.0 - 1.0, 0.0, 1.0);
        highp vec2 corrected_uv = eval_ffe(uv, view_idx, enable_ffe);
        out_uv = (corrected_uv - u.inset_rect.xy) / u.inset_rect.zw;
        return;
    } else {
        // draw_mode == 4u: hard-edged inset quad (6 verts).
        uv = mix(u.quad_uv_rect.xy, u.quad_uv_rect.zw, quad_tri_corner(vid));
    }

    highp vec4 pos = u.reprojection_transform * vec4(uv.x - 0.5, 0.5 - uv.y, 0.0, 1.0);
    // Flip clip-space Y for a standard positive Vulkan viewport (row 0 at NDC y = -1).
    gl_Position = vec4(pos.x, -pos.y, pos.z, pos.w);

    highp vec2 corrected_uv = eval_ffe(uv, view_idx, enable_ffe);
    if (draw_mode >= 3u) {
        out_uv = (corrected_uv - u.inset_rect.xy) / u.inset_rect.zw;
    } else {
        out_uv = per_eye
            ? (corrected_uv * u.main_and_inset_scale.xy)
            : (vec2((float(view_idx) + corrected_uv.x) * 0.5, corrected_uv.y) * u.main_and_inset_scale.xy);
    }
}
