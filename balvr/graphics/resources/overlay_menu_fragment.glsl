#version 450

layout(push_constant) uniform PushConstant {
    mat4 view_proj;
    vec4 center;
    vec4 right;
    vec4 up;
    vec4 color;
} pc;

layout(location = 0) in vec2 local_position;
layout(location = 0) out vec4 out_color;

void main() {
    vec2 half_size = vec2(length(pc.right.xyz), length(pc.up.xyz));
    float radius = clamp(pc.up.w, 0.0, min(half_size.x, half_size.y));
    vec2 q = abs(local_position) - half_size + vec2(radius);
    float dist = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - radius;
    // Keep the antialiasing band inside the quad so its outer edge is not clipped.
    float feather = max(fwidth(dist), 0.000001);
    float coverage = 1.0 - smoothstep(-feather, 0.0, dist);
    out_color = pc.color * coverage;
}
