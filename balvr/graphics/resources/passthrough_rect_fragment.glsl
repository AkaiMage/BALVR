#version 450

layout(push_constant) uniform PassthroughRectPush {
    mat4 vp;
    vec4 center_halfw;  // xyz = world center, w = half_width_m
    vec4 right_halfh;   // xyz = world right * half_w, w = half_height_m
    vec4 up_cutout;     // xyz = world up * half_h, w = cutout_weight (0..1)
    vec4 glass_outline; // x = glass_weight, y = outline_weight, z = highlighted, w = unused
} pc;

layout(location = 0) in vec2 local_m;
layout(location = 0) out vec4 out_color;

float rounded_box_sdf(vec2 p, vec2 b, float r) {
    vec2 q = abs(p) - b + vec2(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

void main() {
    vec2 half_ext = vec2(pc.center_halfw.w, pc.right_halfh.w);
    float min_half = max(min(half_ext.x, half_ext.y), 0.01);
    float radius = clamp(min_half * 0.14, 0.008, 0.032);
    float sd = rounded_box_sdf(local_m, half_ext, radius);

#ifdef CUTOUT
    // Soft feathered passthrough cutout: premultiplies dst.rgb by `a` and sets dst.a = min(dst.a, a).
    float feather = clamp(min_half * 0.06, 0.004, 0.015);
    float mask = 1.0 - smoothstep(-feather, 0.0, sd);
    float a = 1.0 - mask * clamp(pc.up_cutout.w, 0.0, 1.0);
    out_color = vec4(0.0, 0.0, 0.0, a);
#else
    float aa = max(fwidth(sd), 0.0005);
    float inside = 1.0 - smoothstep(-aa, aa, sd);
    if (inside <= 0.001) {
        discard;
    }

    float glass_w = clamp(pc.glass_outline.x, 0.0, 1.0);
    float outline_w = clamp(pc.glass_outline.y, 0.0, 1.0);
    float highlighted = pc.glass_outline.z;

    float border_thickness = clamp(min_half * 0.05, 0.004, 0.010);
    float border_mask = smoothstep(-border_thickness - aa, -border_thickness + aa, sd) * inside;

    // Frosted glass theme matching BALVR Quick Menu / Panel cards.
    vec3 card_rgb = vec3(0.008, 0.012, 0.022);
    vec3 border_rgb = vec3(0.065, 0.095, 0.145);
    vec3 glass_rgb = mix(card_rgb, border_rgb, border_mask);
    float glass_a = mix(0.86, 0.98, border_mask) * glass_w * inside;

    // Subtle Edit Mode / hovered outline. Keep the interior crystal clear when an active
    // passthrough cutout is punched through so Edit Mode never hazes real-world passthrough.
    vec3 edit_rgb = mix(vec3(0.11, 0.22, 0.40), vec3(0.22, 0.52, 0.96), highlighted);
    float edit_fill_a = pc.up_cutout.w > 0.01
        ? 0.0
        : mix(0.08, 0.16, highlighted) * outline_w * inside;
    float edit_border_a = mix(0.65, 0.98, highlighted) * outline_w * border_mask;
    float edit_a = max(edit_fill_a, edit_border_a);

    float out_a = clamp(glass_a + edit_a * (1.0 - glass_a), 0.0, 1.0);
    if (out_a <= 0.002) {
        discard;
    }
    vec3 out_rgb = (glass_rgb * glass_a + edit_rgb * edit_a * (1.0 - glass_a)) / out_a;
    out_color = vec4(out_rgb, out_a);
#endif
}
