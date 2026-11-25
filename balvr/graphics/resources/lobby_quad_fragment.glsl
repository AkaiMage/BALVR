#version 450

layout(push_constant) uniform PushConstant {
    mat4 transform;
    uint object_type;
    float floor_side;
    vec2 _pad;
    vec4 hover_rect;
} pc;

layout(set = 0, binding = 0) uniform sampler2D hud_tex;

layout(location = 0) in vec2 in_uv;
layout(location = 0) out vec4 out_color;

void main() {
    if (pc.object_type == 0u) { // Dark VR environment floor
        vec2 world_xz = (in_uv - 0.5) * pc.floor_side;
        float dist = length(world_xz);

        // Deep midnight-slate base with a gentle radial ambient glow under the user.
        vec3 center_col = vec3(0.022, 0.030, 0.050);
        vec3 horizon_col = vec3(0.008, 0.011, 0.020);
        float radial = clamp(dist / 14.0, 0.0, 1.0);
        vec3 color = mix(center_col, horizon_col, smoothstep(0.0, 1.0, radial));

        // Subtle 1 m anti-aliased grid that fades gracefully into the horizon.
        vec2 coord = world_xz / 1.0;
        vec2 fw = max(fwidth(coord), vec2(1e-4));
        vec2 grid = abs(fract(coord - 0.5) - 0.5) / fw;
        float line = 1.0 - clamp(min(grid.x, grid.y), 0.0, 1.0);
        float grid_fade = 1.0 - smoothstep(2.0, 14.0, dist);
        color += vec3(0.08, 0.14, 0.24) * line * grid_fade * 0.55;

        // Soft concentric reference rings at 1.5 m, 3.0 m, and 5.0 m.
        float fw_d = max(fwidth(dist), 1e-4);
        float ring1 = 1.0 - smoothstep(0.0, fw_d * 2.0, abs(dist - 1.5));
        float ring2 = 1.0 - smoothstep(0.0, fw_d * 2.0, abs(dist - 3.0));
        float ring3 = 1.0 - smoothstep(0.0, fw_d * 2.5, abs(dist - 5.0));
        float rings = ring1 * 0.45 + ring2 * 0.28 + ring3 * 0.16;
        color += vec3(0.18, 0.34, 0.56) * rings;

        out_color = vec4(color, 1.0);
    } else if (pc.object_type == 2u) { // Pointer reticle dot
        vec2 d = (in_uv - 0.5) * 2.0;
        float r = length(d);
        float core = 1.0 - smoothstep(0.28, 0.45, r);
        float halo = (1.0 - smoothstep(0.35, 1.0, r)) * 0.45;
        float alpha = clamp(core + halo, 0.0, 1.0);
        vec3 col = mix(vec3(0.38, 0.72, 1.0), vec3(1.0), core);
        out_color = vec4(col, alpha);
    } else { // Frosted glass HUD card
        vec4 tex = texture(hud_tex, in_uv);
        if (pc.hover_rect.z > pc.hover_rect.x
            && in_uv.x >= pc.hover_rect.x && in_uv.x <= pc.hover_rect.z
            && in_uv.y >= pc.hover_rect.y && in_uv.y <= pc.hover_rect.w) {
            // Rounded-box SDF in pixel space (1280x768) matching the 22px button radius.
            vec2 px_size = vec2(1280.0, 768.0);
            vec2 bmin = pc.hover_rect.xy * px_size;
            vec2 bmax = pc.hover_rect.zw * px_size;
            vec2 center = 0.5 * (bmin + bmax);
            vec2 half_ext = 0.5 * (bmax - bmin);
            float r = 22.0;
            vec2 q = abs(in_uv * px_size - center) - (half_ext - vec2(r));
            float sdf = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
            float inside = 1.0 - smoothstep(-1.0, 1.0, sdf);
            float rim = (1.0 - smoothstep(-3.0, -1.0, sdf)) * inside;
            float border = inside - rim;
            tex.rgb = mix(tex.rgb, tex.rgb + vec3(0.08, 0.11, 0.16), inside);
            tex.rgb = mix(tex.rgb, vec3(0.75, 0.88, 1.0), border * 0.65);
        }
        out_color = tex;
    }
}
