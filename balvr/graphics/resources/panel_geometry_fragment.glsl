#version 300 es
precision highp float;
precision highp sampler2D;

uniform sampler2D picture;

in highp vec2 uv;
out vec4 color;

void main() {
    // The compositor's quad warp is one texture() at the final display pixel.
    // This buffer is a tight frustum, so that same tap already has a source texel
    // per display pixel before the distortion pass resamples it.
    vec4 sampled = texture(picture, uv);
    color = vec4(sampled.rgb, 1.0);
}
