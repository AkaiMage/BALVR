#version 450

layout(push_constant) uniform PushConstant {
    mat4 view_proj;
    // xyz is the quad center; w is the line's top V in the label atlas.
    vec4 center;
    // xyz is the vector from the center to the right edge; w is the line's bottom V.
    vec4 right;
    // xyz is the vector from the center to the top edge.
    vec4 up;
    vec4 color;
} pc;

layout(location = 0) out vec2 out_uv;

const int CORNERS[6] = int[6](0, 1, 2, 2, 1, 3);

void main() {
    int corner = CORNERS[gl_VertexIndex];
    float x = float(corner & 1) * 2.0 - 1.0;
    float y = float(corner >> 1) * 2.0 - 1.0;
    vec3 point = pc.center.xyz + pc.right.xyz * x + pc.up.xyz * y;
    vec4 pos = pc.view_proj * vec4(point, 1.0);
    // Flip clip-space Y for a standard positive Vulkan viewport (row 0 at NDC y = -1).
    gl_Position = vec4(pos.x, -pos.y, pos.z, pos.w);
    // Quad +Y is the top. center.w and right.w are this line's rows in the label atlas.
    float local_v = 0.5 - y * 0.5;
    out_uv = vec2(x * 0.5 + 0.5, mix(pc.center.w, pc.right.w, local_v));
}
