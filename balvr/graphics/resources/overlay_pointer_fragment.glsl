#version 450

layout(push_constant) uniform PushConstant {
    mat4 view_proj;
    vec4 start;
    vec4 end;
    vec4 eye;
    vec4 color;
} pc;

layout(location = 0) in vec2 local;
layout(location = 1) in float kind;
layout(location = 0) out vec4 out_color;

float band(float value, float inner, float outer, float aa) {
    float enter = smoothstep(inner - aa, inner + aa, value);
    float leave = 1.0 - smoothstep(outer - aa, outer + aa, value);
    return enter * leave;
}

void main() {
    vec3 straight = pc.color.rgb / max(pc.color.a, 1e-4);
    float coverage;
    float dark;
    if (kind < 0.5) {
        float dist = abs(local.x);
        float aa = max(fwidth(dist), 0.00025);
        float core = pc.start.w;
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
    float color_a = coverage * pc.color.a;
    float dark_a = dark * 0.82;
    float alpha = color_a + dark_a * (1.0 - color_a);
    out_color = vec4(straight * color_a, alpha);
}
