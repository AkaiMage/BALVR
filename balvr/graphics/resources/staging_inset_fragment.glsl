#version 300 es
#extension GL_OES_EGL_image_external_essl3 : enable

// highp keeps the texel-center coordinates exact across a 2 * size wide picture.
precision highp float;

// PyroWave output is already full-range RGB: no limited-range expansion here.
uniform samplerExternalOES tex;
// Fraction of the inset's radius over which it fades into the picture below. 0 draws the
// whole square at full strength. Mirrored by `inset_full_strength` in staging.rs.
uniform float edge_fade;

in vec2 uv;
out vec4 out_color;

void main() {
    float weight = 1.0;
    if (edge_fade > 0.0) {
        // Position inside this eye's square: the side-by-side uv spans both eyes' halves,
        // and fragments sit on texel centers, never on the 0.5 seam.
        vec2 local = vec2(fract(uv.x * 2.0), uv.y);
        float radius = length(local - 0.5) * 2.0;
        weight = 1.0 - smoothstep(1.0 - edge_fade, 1.0, radius);
    }
    out_color = vec4(texture(tex, uv).rgb, weight);
}
