#version 450

// Resolves the premultiplied GMEM tile attachment to straight alpha for OpenXR swapchains.
layout(input_attachment_index = 0, set = 0, binding = 0) uniform subpassInput u_overlay;

layout(location = 0) out vec4 out_color;

void main() {
    vec4 color = subpassLoad(u_overlay);
    if (color.a <= 0.0) {
        out_color = vec4(0.0);
        return;
    }
    out_color = vec4(color.rgb / color.a, color.a);
}
