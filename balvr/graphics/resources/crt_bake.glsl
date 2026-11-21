#version 450

// One triangle over the whole CrtTarget.
// 0..1 across the panel, from its top left. In Vulkan, row 0 is the top of the image.
layout(location = 0) out vec2 local;

void main() {
    vec2 corner = vec2(float((gl_VertexIndex << 1) & 2), float(gl_VertexIndex & 2));
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
    local = corner;
}
