#version 300 es
precision highp float;
precision highp sampler2D;

uniform sampler2D picture;
// [u0, v0, u1, v1] of the stream picture this panel shows, from its top left.
uniform vec4 uv_rect;
// Per-panel correction (PanelColor): brightness, contrast, saturation, gamma. (0, 1, 1, 1) and
// sharpening 0 leave the picture as decoded, and skip the extra work below.
uniform vec4 tone;
uniform float sharpening;
// Where sharpening applies in this eye buffer: center in window pixels, then the radius of full
// strength and the radius where it reaches zero. A zero outer radius turns it off.
uniform vec4 fovea;
// PanelEffect: 0 draws the picture as it is, 1 a CRT.
uniform int effect;
// CrtEffect: lines, scanlines, mask, curvature.
uniform vec4 crt_beam;
// CrtEffect: glow, vignette, then the panel's width over its height.
uniform vec3 crt_tube;

in highp vec2 uv;
// 0..1 across the panel, from its top left.
in highp vec2 local;
out vec4 color;

const vec4 NEUTRAL_TONE = vec4(0.0, 1.0, 1.0, 1.0);
const vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);
const float TAU = 6.2831853;
const float SQRT_TAU = 2.5066283;

vec3 apply_tone(vec3 linear) {
    // The picture is linear light. The controls act in display space, where they look even.
    vec3 display = pow(clamp(linear, 0.0, 1.0), vec3(1.0 / 2.2));
    display = (display - 0.5) * tone.y + 0.5 + tone.x;
    display = mix(vec3(dot(display, LUMA)), display, tone.z);
    display = pow(clamp(display, 0.0, 1.0), vec3(1.0 / tone.w));
    return pow(display, vec3(2.2));
}

// The stream picture's coordinates of point `p` of this panel's part of it, `p` from the top
// left. Clamped, so a stream holding several sources never shows a neighbour's edge.
vec2 picture_uv(vec2 p) {
    p = clamp(p, 0.0, 1.0);
    // Panel +Y is the top of the picture. The stream texture stores that row at GL v = 1.
    return vec2(mix(uv_rect.x, uv_rect.z, p.x), 1.0 - mix(uv_rect.y, uv_rect.w, p.y));
}

// One scanline's light at `d` line pitches from its center. A brighter channel draws a wider
// beam, as a real electron beam blooms. The beam's area is one pitch at every width, so a flat
// picture keeps its brightness. `narrowest` is the least width, in pitches, the buffer can draw.
vec3 beam(vec3 line, float d, float strength, float narrowest) {
    vec3 width = mix(vec3(0.16), vec3(0.34), sqrt(clamp(line, 0.0, 1.0)));
    vec3 sigma = max(mix(vec3(0.5), width, strength), narrowest);
    vec3 x = d / sigma;
    return line * exp(-0.5 * x * x) / (sigma * SQRT_TAU);
}

// Patterns finer than a pixel of this buffer would shimmer and beat into moiré as the head moves.
// The buffer is no finer than the display, so it sets the limit. Beams are never drawn thinner
// than a pixel's width, and scanlines and the mask fade out as their period nears two pixels.
// Outside the tube nothing is drawn: the pixel stays transparent and keeps no depth, so whatever
// is behind the panel shows there.
vec4 crt() {
    float lines = crt_beam.x;
    float strength = crt_beam.y;
    float aspect = crt_tube.z;
    // The long side spans -1..1, so the bulge is round on a panel of any shape.
    vec2 shape = aspect >= 1.0 ? vec2(1.0, 1.0 / aspect) : vec2(aspect, 1.0);
    vec2 centered = local * 2.0 - 1.0;
    vec2 round_ = centered * shape;
    // Barrel distortion: the panel point reads the picture further out the further it is from
    // the center, so straight edges bow outward and the picture fits inside a bulging tube.
    vec2 tube = centered * (1.0 + crt_beam.w * 0.3 * dot(round_, round_));
    vec2 p = tube * 0.5 + 0.5;

    // Outside the tube is transparent, past a rounded corner, with an edge one pixel soft.
    float corner = 0.02 + 0.08 * crt_beam.w;
    vec2 q = abs(tube) * shape - (shape - corner);
    float edge = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - corner;
    float inside = 1.0 - smoothstep(-0.5, 0.5, edge / max(fwidth(edge), 1e-6));

    // Line centers sit at whole numbers of `row`.
    float row = p.y * lines - 0.5;
    float first = floor(row);
    float f = row - first;
    // Buffer pixels per line.
    float pitch = 1.0 / max(fwidth(row), 1e-6);
    float scan_fade = smoothstep(1.5, 2.5, pitch);

    // A line reads the picture averaged over its own height, or over a display pixel where that
    // is more. Derivatives of `p` stay smooth across line boundaries, unlike the sample points.
    vec2 span = abs(uv_rect.zw - uv_rect.xy) * vec2(textureSize(picture, 0));
    vec2 ddx = dFdx(p) * span;
    vec2 ddy = dFdy(p) * span;
    float pixel_lod = 0.5 * log2(max(max(dot(ddx, ddx), dot(ddy, ddy)), 1e-12));
    float lod = max(max(pixel_lod, log2(max(span.y / lines, 1.0))), 0.0);
    // Aperture grille: red, green and blue stripes, one triad per two picture columns.
    float phase = p.x * lines * aspect * 0.5;
    float mask_fade = 1.0 - smoothstep(0.3, 0.45, fwidth(phase));

    // Every derivative is taken above, while the whole pixel quad still runs. A pixel outside
    // the tube ends here, before the picture reads.
    if (inside <= 0.0) {
        discard;
    }
    vec3 upper = textureLod(picture, picture_uv(vec2(p.x, (first + 0.5) / lines)), lod).rgb;
    vec3 lower = textureLod(picture, picture_uv(vec2(p.x, (first + 1.5) / lines)), lod).rgb;
    if (tone != NEUTRAL_TONE) {
        upper = apply_tone(upper);
        lower = apply_tone(lower);
    }

    vec3 light = mix(upper, lower, f);
    float scan = strength * scan_fade;
    if (scan > 0.0) {
        // A beam thinner than about half a pixel would alias.
        float narrowest = 0.6 / pitch;
        vec3 scanned = beam(upper, f, strength, narrowest)
            + beam(lower, 1.0 - f, strength, narrowest);
        light = mix(light, scanned, scan);
    }
    // The stripes average to 1, so the mask tints without dimming.
    float mask = crt_beam.z * mask_fade;
    if (mask > 0.0) {
        light *= 1.0 + mask * cos(TAU * (phase - vec3(0.0, 1.0 / 3.0, 2.0 / 3.0)));
    }
    if (crt_tube.x > 0.0) {
        // Glow is the picture several mip levels blurrier, added on.
        vec3 halo = textureLod(picture, picture_uv(p), lod + 4.0).rgb;
        if (tone != NEUTRAL_TONE) {
            halo = apply_tone(halo);
        }
        light += crt_tube.x * 0.5 * halo;
    }
    if (crt_tube.y > 0.0) {
        vec2 v = clamp(p, 0.0, 1.0);
        float vignette = 16.0 * v.x * v.y * (1.0 - v.x) * (1.0 - v.y);
        light *= mix(1.0, pow(vignette, 0.25), crt_tube.y);
    }
    // Straight alpha: the layer is composited unpremultiplied.
    return vec4(max(light, 0.0), inside);
}

void main() {
    // The effect is the same for every pixel of a panel, so this branch costs the plain path
    // nothing. Sharpening is left out: its one-pixel kernel would fight the scanlines.
    if (effect == 1) {
        color = crt();
        return;
    }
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
        sampled = apply_tone(sampled);
    }
    color = vec4(sampled, 1.0);
}
