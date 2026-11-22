#version 450

layout(push_constant) uniform PushConstant {
    mat4 transform;
    uint object_type;
    float floor_side;
} pc;

layout(set = 0, binding = 0) uniform sampler2D hud_tex;

layout(location = 0) in vec2 in_uv;
layout(location = 0) out vec4 out_color;

void main() {
    if (pc.object_type == 0u) { // Ground
        vec2 world_xz = (in_uv - 0.5) * pc.floor_side;

        vec3 ground_center = vec3(0.0, 0.0, 0.0);
        vec3 ground_horizon = vec3(0.0, 0.0, 0.015);

        vec3 grid_close = vec3(0.114, 0.545, 0.804);
        vec3 grid_far = vec3(0.259, 0.863, 0.886);

        float line_fade_start = 10.0;
        float line_fade_end = 50.0;
        float line_fade_dist = line_fade_end - line_fade_start;

        float line_bloom = 10.0;

        float dist = length(world_xz);

        // Pick a coordinate to visualize in a grid
        float cell_size = 2.0;
        vec2 coord = world_xz / cell_size;

        // Compute anti-aliased world-space grid lines
        vec2 screen_space_line_width = 1.0 * fwidth(coord);
        vec2 grid = abs(fract(coord - 0.5) - 0.5) / screen_space_line_width;

        // Create mask for grid lines and fade over distance
        float line = clamp(1.0 - min(grid.x, grid.y), 0.0, 1.0);
        line *= clamp((line_fade_start - dist) / line_fade_dist, 0.0, 1.0);

        // Fill in normal ground colour
        vec3 color = ground_center * (1.0 - line);

        // Add cheap and simple "bloom" to the grid lines
        line *= 1.0 + line_bloom;

        // Fill in grid line colour
        color += line * mix(grid_far, grid_close, clamp((line_fade_end - dist) / line_fade_end, 0.0, 1.0));

        // Fade to the horizon colour over distance
        if (dist > 10.0) {
            float coef = 1.0 - 10.0 / dist;
            color = (1.0 - coef) * color + coef * ground_horizon;
        }

        out_color = vec4(color, 1.0);
    } else { // HUD
        out_color = texture(hud_tex, in_uv);
    }
}
