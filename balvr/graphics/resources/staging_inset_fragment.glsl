#version 450

// PyroWave output is already full-range RGB: no limited-range expansion here.
layout(set = 0, binding = 0) uniform sampler2D tex;

layout(push_constant) uniform PushConstants {
    int view_idx;
    int per_eye;
    vec2 picture_scale;
    // Fraction of the inset's radius over which it fades into the picture below. 0 draws the
    // whole square at full strength. Mirrored by `inset_full_strength` in staging.rs.
    float edge_fade;
    float encoding_gamma;
    uint flags;
} pc;

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 out_color;

void main() {
    float weight = 1.0;
    if (pc.edge_fade > 0.0) {
        // Position inside this eye's square: the side-by-side uv spans both eyes' halves,
        // and fragments sit on texel centers, never on the 0.5 seam.
        vec2 local = vec2(fract(uv.x * 2.0), uv.y);
        float radius = length(local - 0.5) * 2.0;
        weight = 1.0 - smoothstep(1.0 - pc.edge_fade, 1.0, radius);
    }
    out_color = vec4(texture(tex, uv).rgb, weight);
}
