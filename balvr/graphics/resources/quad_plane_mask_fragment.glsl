#version 450

layout(set = 0, binding = 0) uniform sampler2D picture;
layout(push_constant) uniform PushConstants {
    // Up to 4 half-space clip planes in quad UV space; unused planes are (1, 0, 0, 0) so
    // dist = +1.0 -> alpha = 1.0 with zero branching.
    vec4 planes[4];
} pc;

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

void main() {
    float alpha = 1.0;
    for (int i = 0; i < 4; ++i) {
        float dist = pc.planes[i].x
            + (2.0 * uv.x - 1.0) * pc.planes[i].y
            + (1.0 - 2.0 * uv.y) * pc.planes[i].z;
        float w = max(fwidth(dist), 1e-5);
        alpha = min(alpha, smoothstep(-0.5 * w, 0.5 * w, dist));
    }
    vec3 rgb = textureLod(picture, uv, 0.0).rgb;
    color = vec4(rgb, alpha);
}
