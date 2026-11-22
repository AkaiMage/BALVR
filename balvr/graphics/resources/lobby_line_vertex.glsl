#version 450

layout(push_constant) uniform PushConstant {
    mat4 transform;
    uint color;
} pc;

void main() {
    vec4 pos = pc.transform * vec4(0.0, 0.0, -float(gl_VertexIndex), 1.0);
    // Flip clip-space Y for a standard positive Vulkan viewport (row 0 at NDC y = -1).
    gl_Position = vec4(pos.x, -pos.y, pos.z, pos.w);
}
