#version 450

// Vulkan port of pointer.wgsl's fragment stage. The panel eye buffer is straight alpha with every
// pixel either a panel (alpha 1) or empty (alpha 0), so a ray is drawn twice: premultiplied over
// the panels, and straight over the empty pixels. Depth 1.0 is the cleared depth, so the depth
// test picks the pixels of each pass.

layout(set = 0, binding = 0) uniform PointerUniforms {
    mat4 view_proj;
    vec4 ray_start;
    vec4 ray_end;
    vec4 eye;
    vec4 color;
    uint straight_output;
} u;

layout(location = 0) in vec2 local;
layout(location = 1) in float kind;
layout(location = 0) out vec4 frag;

float band(float value, float inner, float outer, float aa) {
    float enter = smoothstep(inner - aa, inner + aa, value);
    float leave = 1.0 - smoothstep(outer - aa, outer + aa, value);
    return enter * leave;
}

void main() {
    gl_FragDepth = 1.0;
    vec3 straight = u.color.rgb / max(u.color.a, 1e-4);
    float coverage;
    float dark;
    if (kind < 0.5) {
        float dist = abs(local.x);
        float aa = max(fwidth(dist), 0.00025);
        float core = u.ray_start.w;
        coverage = 1.0 - smoothstep(core - aa, core + aa, dist);
        float outer = core + 0.0018;
        dark = (1.0 - smoothstep(outer - aa * 1.6, outer + aa * 1.6, dist)) * (1.0 - coverage);
    } else {
        float radius = length(local);
        float aa = max(fwidth(radius), 0.00025);
        // Colored ring, then a wider dark halo so it reads on a bright window.
        coverage = band(radius, 0.0075, 0.0135, aa);
        float halo = band(radius, 0.0042, 0.0185, aa * 2.4);
        dark = halo * (1.0 - coverage);
    }
    float color_a = coverage * u.color.a;
    float dark_a = dark * 0.82;
    float alpha = color_a + dark_a * (1.0 - color_a);
    vec3 premultiplied = straight * color_a;
    if (u.straight_output != 0u) {
        frag = alpha > 0.0 ? vec4(premultiplied / alpha, alpha) : vec4(0.0);
    } else {
        frag = vec4(premultiplied, alpha);
    }
}
