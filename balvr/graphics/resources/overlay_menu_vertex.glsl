#version 450

layout(push_constant) uniform PushConstant {
    mat4 view_proj;
    // xyz is the quad center.
    vec4 center;
    // xyz is the vector from the center to the right edge.
    vec4 right;
    // xyz is the vector from the center to the top edge; w is corner radius in meters.
    vec4 up;
    vec4 color;
} pc;

layout(location = 0) out vec2 local_position;

const int CORNERS[6] = int[6](0, 1, 2, 2, 1, 3);

void main() {
    int corner = CORNERS[gl_VertexIndex];
    float x = float(corner & 1) * 2.0 - 1.0;
    float y = float(corner >> 1) * 2.0 - 1.0;
    vec3 point = pc.center.xyz + pc.right.xyz * x + pc.up.xyz * y;
    vec4 pos = pc.view_proj * vec4(point, 1.0);
    // Flip clip-space Y for a standard positive Vulkan viewport (row 0 at NDC y = -1).
    gl_Position = vec4(pos.x, -pos.y, pos.z, pos.w);
    local_position = vec2(x * length(pc.right.xyz), y * length(pc.up.xyz));
}
