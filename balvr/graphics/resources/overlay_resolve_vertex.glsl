#version 450

// Fullscreen triangle covering [-1, 1] x [-1, 1] for subpass 1 GMEM resolve.
void main() {
    vec2 corner = vec2(float((gl_VertexIndex << 1) & 2), float(gl_VertexIndex & 2));
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
