#version 450

// Fullscreen triangle for cutting passthrough flashlight holes into the Desktop Dark Room clear.
layout(location = 0) out vec2 out_uv;

void main() {
    vec2 pos = vec2((gl_VertexIndex == 2) ? 3.0 : -1.0, (gl_VertexIndex == 1) ? 3.0 : -1.0);
    gl_Position = vec4(pos, 0.0, 1.0);
    out_uv = pos * 0.5 + 0.5;
}
