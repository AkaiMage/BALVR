#version 450

layout(push_constant) uniform PushConstants {
    int view_idx;
    int per_eye;
    // Part of the buffer holding the picture, from its top-left corner. Below 1 when the decoder
    // allocated the coded size, e.g. an HEVC picture padded to 64 pixel CTBs.
    vec2 picture_scale;
    float edge_fade;
    float encoding_gamma;
    uint flags;
} pc;

layout(location = 0) out vec2 uv;

void main() {
    vec2 screen_uv = vec2(gl_VertexIndex & 1, gl_VertexIndex >> 1);
    gl_Position = vec4((screen_uv - 0.5) * 2.0, 0.0, 1.0);
    if (pc.per_eye != 0) {
        uv = screen_uv;
    } else {
        uv = vec2((screen_uv.x + float(pc.view_idx)) * 0.5, screen_uv.y);
    }
    uv *= pc.picture_scale;
}
