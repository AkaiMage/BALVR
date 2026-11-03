#version 300 es

// Part of the buffer holding the picture, from its top-left corner. Below 1 when the decoder
// allocated the coded size, e.g. an HEVC picture padded to 64 pixel CTBs.
uniform vec2 picture_scale;

out vec2 uv;

void main() {
    vec2 screen_uv = vec2(gl_VertexID & 1, gl_VertexID >> 1);
    gl_Position = vec4((screen_uv - 0.5f) * 2.f, 0, 1);
    // OpenXR shows GL row 0 at the bottom of the image. The decoded buffer's row 0 is the top.
    uv = vec2(screen_uv.x, 1.f - screen_uv.y) * picture_scale;
}
