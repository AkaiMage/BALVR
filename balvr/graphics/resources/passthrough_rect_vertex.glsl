#version 450

// Renders a 3D world-space rectangle (6 vertices, 2 triangles) for passthrough cutouts and
// frosted-glass / Edit Mode outlines.
layout(push_constant) uniform PassthroughRectPush {
    mat4 vp;
    vec4 center_halfw;  // xyz = world center, w = half_width_m
    vec4 right_halfh;   // xyz = world right * half_w, w = half_height_m
    vec4 up_cutout;     // xyz = world up * half_h, w = cutout_weight (0..1)
    vec4 glass_outline; // x = glass_weight, y = outline_weight, z = highlighted, w = unused
} pc;

layout(location = 0) out vec2 local_m;

const vec2 CORNERS[6] = vec2[](
    vec2(-1.0, -1.0),
    vec2( 1.0, -1.0),
    vec2( 1.0,  1.0),
    vec2(-1.0, -1.0),
    vec2( 1.0,  1.0),
    vec2(-1.0,  1.0)
);

void main() {
    vec2 c = CORNERS[gl_VertexIndex];
    vec3 world_pos = pc.center_halfw.xyz + pc.right_halfh.xyz * c.x + pc.up_cutout.xyz * c.y;
    local_m = vec2(c.x * pc.center_halfw.w, c.y * pc.right_halfh.w);
    gl_Position = pc.vp * vec4(world_pos, 1.0);
}
