#version 450

// Writes alpha only (`colorWriteMask = A`) into the Desktop Dark Room background so Pico's
// OpenXR passthrough layer shines cleanly through each active hand's flashlight cone.
layout(push_constant) uniform FlashlightPush {
    vec4 hole0; // xy = center_px, z = radius_px, w = feather_px (>0 when active)
    vec4 hole1; // xy = center_px, z = radius_px, w = feather_px (>0 when active)
    vec2 viewport_px;
} pc;

layout(location = 0) in vec2 in_uv;
layout(location = 0) out vec4 out_color;

float hole_alpha(vec2 px, vec4 hole) {
    if (hole.z <= 0.0) {
        return 1.0;
    }
    float d = length(px - hole.xy);
    float inner = max(hole.z - hole.w, 0.0);
    return smoothstep(inner, hole.z, d);
}

void main() {
    vec2 px = in_uv * pc.viewport_px;
    float a = min(hole_alpha(px, pc.hole0), hole_alpha(px, pc.hole1));
    out_color = vec4(0.0, 0.0, 0.0, a);
}
