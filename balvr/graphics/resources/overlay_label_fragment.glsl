#version 450

layout(push_constant) uniform PushConstant {
    mat4 view_proj;
    vec4 center;
    vec4 right;
    vec4 up;
    vec4 color;
} pc;

layout(set = 0, binding = 0) uniform sampler2D label_tex;

layout(location = 0) in vec2 in_uv;
layout(location = 0) out vec4 out_color;

void main() {
    float coverage = texture(label_tex, in_uv).a;
    out_color = pc.color * coverage;
}
