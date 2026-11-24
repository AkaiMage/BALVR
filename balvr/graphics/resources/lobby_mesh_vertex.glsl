#version 450

layout(push_constant) uniform PushConstant {
    mat4 view_proj;
    mat4 model;
} pc;

layout(location = 0) in vec3 in_pos;
layout(location = 1) in vec3 in_normal;
layout(location = 2) in vec2 in_uv;
layout(location = 3) in vec4 in_color;

layout(location = 0) out vec3 out_normal;
layout(location = 1) out vec2 out_uv;
layout(location = 2) out vec4 out_color;

void main() {
    vec4 world = pc.model * vec4(in_pos, 1.0);
    vec4 clip = pc.view_proj * world;
    gl_Position = vec4(clip.x, -clip.y, clip.z, clip.w);
    out_normal = normalize(mat3(pc.model) * in_normal);
    out_uv = in_uv;
    out_color = in_color;
}
