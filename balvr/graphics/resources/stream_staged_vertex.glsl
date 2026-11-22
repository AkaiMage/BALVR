#version 450

layout(push_constant) uniform PushConstant {
    mat4 reprojection_transform;
    uint view_idx;
    uint passthrough_mode;
    float blend_alpha;
    uint flashlight;
    vec4 ck_channel0;
    vec4 ck_channel1;
    vec4 ck_channel2;
} pc;

layout(location = 0) out vec2 out_uv;

void main() {
    vec2 uv = vec2(float(gl_VertexIndex & 1), float(gl_VertexIndex >> 1));
    vec4 pos = pc.reprojection_transform * vec4(uv.x - 0.5, 0.5 - uv.y, 0.0, 1.0);
    // Flip clip-space Y for a standard positive Vulkan viewport (row 0 at NDC y = -1).
    gl_Position = vec4(pos.x, -pos.y, pos.z, pos.w);
    out_uv = uv;
}
