#version 450

layout(set = 0, binding = 0) uniform sampler2D picture;
layout(push_constant) uniform PushConstants {
    // Up to 3 flat half-space clip planes in panel surface space (unused = (1, 0, 0, 0)).
    vec4 planes[3];
    // Optional cylinder half-space clip in cylinder A's 2D radial plane (e1, e2):
    // qx = dot(cyl_x, vec4(1, sx, sy, sz)), qy = dot(cyl_y, vec4(1, sx, sy, sz)).
    vec4 cyl_x;
    vec4 cyl_y;
    // x = cyl_radius, y = cyl_sign (+1 inside, -1 outside, 0 unused), z = cyl_bias, w = self_curve.
    vec4 cyl_params;
} pc;

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

void main() {
    float curve = pc.cyl_params.w;
    float s = 2.0 * uv.x - 1.0;
    float sx = s;
    float sz = 0.0;
    if (curve > 0.0001) {
        float a = s * curve;
        sx = sin(a) / curve;
        sz = (1.0 - cos(a)) / curve;
    }
    float sy = 1.0 - 2.0 * uv.y;

    float alpha = 1.0;
    for (int i = 0; i < 3; ++i) {
        float dist = pc.planes[i].x
            + sx * pc.planes[i].y
            + sy * pc.planes[i].z
            + sz * pc.planes[i].w;
        float w = max(fwidth(dist), 1e-5);
        alpha = min(alpha, smoothstep(-0.5 * w, 0.5 * w, dist));
    }
    if (pc.cyl_params.y != 0.0) {
        float qx = pc.cyl_x.x + sx * pc.cyl_x.y + sy * pc.cyl_x.z + sz * pc.cyl_x.w;
        float qy = pc.cyl_y.x + sx * pc.cyl_y.y + sy * pc.cyl_y.z + sz * pc.cyl_y.w;
        float dist = pc.cyl_params.y * (pc.cyl_params.x - length(vec2(qx, qy))) + pc.cyl_params.z;
        float w = max(fwidth(dist), 1e-5);
        alpha = min(alpha, smoothstep(-0.5 * w, 0.5 * w, dist));
    }
    vec3 rgb = textureLod(picture, uv, 0.0).rgb;
    color = vec4(rgb, alpha);
}
