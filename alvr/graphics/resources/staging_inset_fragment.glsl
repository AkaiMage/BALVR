#version 300 es
#extension GL_OES_EGL_image_external_essl3 : enable

// highp keeps the texel-center coordinates exact across a 2 * size wide picture.
precision highp float;

// PyroWave output is already full-range RGB: no limited-range expansion here.
uniform samplerExternalOES tex;

in vec2 uv;
out vec4 out_color;

void main() {
    out_color = vec4(texture(tex, uv).rgb, 1.0);
}
