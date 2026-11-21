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
    // .x = inset_edge_fade, .y = inset_half_texel, .z = encoding_gamma, .w = blend_alpha
    vec4 inset_params;
    // .xy = output UV min, .zw = output UV max for this quad
    vec4 quad_uv_rect;
    // .x = view_idx, .y = passthrough_mode, .z = reserved, .w = reserved
    uvec4 meta;
} u;

layout(location = 0) out vec2 out_uv;

void main() {
    vec2 corner = vec2(float(gl_VertexIndex & 1), float(gl_VertexIndex >> 1));
    vec2 uv = mix(u.quad_uv_rect.xy, u.quad_uv_rect.zw, corner);
    vec4 pos = u.reprojection_transform * vec4(uv.x - 0.5, 0.5 - uv.y, 0.0, 1.0);
    // Flip clip-space Y for a standard positive Vulkan viewport (row 0 at NDC y = -1).
    gl_Position = vec4(pos.x, -pos.y, pos.z, pos.w);
    out_uv = uv;
}
