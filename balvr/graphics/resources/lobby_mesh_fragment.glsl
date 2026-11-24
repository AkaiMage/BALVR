#version 450

layout(set = 0, binding = 0) uniform sampler2D mesh_tex;

layout(location = 0) in vec3 in_normal;
layout(location = 1) in vec2 in_uv;
layout(location = 2) in vec4 in_color;

layout(location = 0) out vec4 out_color;

void main() {
    vec3 n = normalize(in_normal);
    if (!gl_FrontFacing) {
        n = -n;
    }

    vec4 tex = texture(mesh_tex, in_uv);
    vec3 base = tex.rgb * in_color.rgb;
    float alpha = tex.a * in_color.a;

    // Clean studio hemisphere + key/fill lighting.
    vec3 key_dir = normalize(vec3(0.42, 0.86, 0.28));
    vec3 fill_dir = normalize(vec3(-0.62, 0.25, -0.50));
    float key = max(dot(n, key_dir), 0.0);
    float fill = max(dot(n, fill_dir), 0.0);
    float hemi = n.y * 0.5 + 0.5;

    vec3 ambient = mix(vec3(0.32, 0.34, 0.40), vec3(0.56, 0.58, 0.64), hemi);
    vec3 lit = base * (ambient + vec3(0.62, 0.64, 0.68) * key + vec3(0.20, 0.24, 0.30) * fill);

    out_color = vec4(lit, alpha);
}
