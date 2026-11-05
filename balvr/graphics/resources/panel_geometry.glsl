#version 300 es
precision highp float;

// One panel rectangle in the room. +Y of the corner is the panel's up edge.
// `uv_rect` is [u0, v0, u1, v1] from the top left of the stream picture.

uniform mat4 view_proj;
uniform vec3 center;
uniform vec3 right_edge;
uniform vec3 up_edge;
uniform vec4 uv_rect;

out highp vec2 uv;
// 0..1 across the panel, from its top left.
out highp vec2 local;

void main() {
    int corner = gl_VertexID;
    if (gl_VertexID == 3) corner = 2;
    else if (gl_VertexID == 4) corner = 1;
    else if (gl_VertexID == 5) corner = 3;
    vec2 xy = vec2(float(corner & 1), float(corner >> 1)) * 2.0 - 1.0;
    vec3 pos = center + right_edge * xy.x + up_edge * xy.y;
    gl_Position = view_proj * vec4(pos, 1.0);
    local = vec2(xy.x * 0.5 + 0.5, 0.5 - xy.y * 0.5);
    float u = mix(uv_rect.x, uv_rect.z, local.x);
    // Panel +Y is the top of the picture. The stream texture stores that row at GL v = 1.
    float v = 1.0 - mix(uv_rect.y, uv_rect.w, local.y);
    uv = vec2(u, v);
}
