#version 300 es
precision highp float;

// One triangle over the whole CrtTarget.

// 0..1 across the panel, from its top left. The target stores the panel's top row at GL v = 1,
// as stream pictures do.
out highp vec2 local;

void main() {
    vec2 corner = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
    local = vec2(corner.x, 1.0 - corner.y);
}
