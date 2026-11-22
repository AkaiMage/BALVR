#version 450

layout(push_constant) uniform PushConstant {
    mat4 transform;
    uint color;
} pc;

layout(location = 0) out vec4 out_color;

void main() {
    out_color = unpackUnorm4x8(pc.color);
}
