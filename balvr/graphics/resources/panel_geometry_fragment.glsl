#version 300 es
precision highp float;
precision highp sampler2D;

uniform sampler2D picture;
// Per-panel correction (PanelColor): brightness, contrast, saturation, gamma. (0, 1, 1, 1) and
// sharpening 0 leave the picture as decoded, and skip the extra work below.
uniform vec4 tone;
uniform float sharpening;
// Where sharpening applies in this eye buffer: center in window pixels, then the radius of full
// strength and the radius where it reaches zero. A zero outer radius turns it off.
uniform vec4 fovea;

in highp vec2 uv;
out vec4 color;

const vec4 NEUTRAL_TONE = vec4(0.0, 1.0, 1.0, 1.0);
const vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);

void main() {
    // The compositor's quad warp is one texture() at the final display pixel.
    // This buffer is a tight frustum, so that same tap already has a source texel
    // per display pixel before the distortion pass resamples it.
    vec3 sampled = texture(picture, uv).rgb;
    if (sharpening > 0.0) {
        // One display pixel to each side, so the strength looks the same at any panel size.
        // The derivatives come first: they need every pixel of the quad, and the branch below
        // differs per pixel.
        vec2 dx = dFdx(uv);
        vec2 dy = dFdy(uv);
        float fade = fovea.w > 0.0
            ? 1.0 - smoothstep(fovea.z, fovea.w, distance(gl_FragCoord.xy, fovea.xy))
            : 0.0;
        // Only around the gaze: outside it a sharpened panel reads one texel like any other.
        if (fade > 0.0) {
            // The neighbours only estimate the local blur, so they skip the 16x anisotropic
            // filtering the center tap gets. This is the level plain trilinear filtering picks
            // for the same footprint.
            vec2 texels = vec2(textureSize(picture, 0));
            float footprint = max(dot(dx * texels, dx * texels), dot(dy * texels, dy * texels));
            float lod = max(0.5 * log2(footprint), 0.0);
            vec3 around = textureLod(picture, uv + dx, lod).rgb
                + textureLod(picture, uv - dx, lod).rgb + textureLod(picture, uv + dy, lod).rgb
                + textureLod(picture, uv - dy, lod).rgb;
            sampled = max(sampled + sharpening * fade * (sampled - around * 0.25), 0.0);
        }
    }
    if (tone != NEUTRAL_TONE) {
        // The picture is linear light. The controls act in display space, where they look even.
        vec3 display = pow(clamp(sampled, 0.0, 1.0), vec3(1.0 / 2.2));
        display = (display - 0.5) * tone.y + 0.5 + tone.x;
        display = mix(vec3(dot(display, LUMA)), display, tone.z);
        display = pow(clamp(display, 0.0, 1.0), vec3(1.0 / tone.w));
        sampled = pow(display, vec3(2.2));
    }
    color = vec4(sampled, 1.0);
}
