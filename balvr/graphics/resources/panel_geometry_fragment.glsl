#version 300 es
// Built three ways:
// - plain: a panel's picture as it is;
// - `CUTOUT`: a panel's picture with premultiplied alpha, such as a baked CRT, whose transparent
//   pixels are discarded so whatever is behind the panel shows there;
// - `CRT`: a CrtEffect drawn into a CrtTarget, once per picture rather than per eye pixel.
// A program that can discard loses the GPU's early depth test, so only the cutout build does.
precision highp float;
precision highp sampler2D;

uniform sampler2D picture;
// Per-panel correction (PanelColor): brightness, contrast, saturation, gamma. (0, 1, 1, 1)
// leaves the picture as decoded, and skips the extra work below.
uniform vec4 tone;
#ifdef CRT
// [u0, v0, u1, v1] of the stream picture the panel shows, from its top left.
uniform vec4 uv_rect;
// CrtEffect: lines, scanlines, mask, curvature.
uniform vec4 crt_beam;
// CrtEffect: glow, vignette, then the panel's width over its height.
uniform vec3 crt_tube;
// 0..1 across the panel, from its top left.
in highp vec2 local;
#else
in highp vec2 uv;
// The eye's view in GL texture coordinates, min then max, before a half texel inset. A 3D
// panel's eye never samples past it, so it never shows the other view's edge.
uniform vec4 uv_clamp;
// The picture `picture` replaced, which a stream arriving slower than the display fades from,
// and the weight of `picture` against it. At 1 it is never read.
uniform sampler2D previous;
uniform mediump float blend;
// 1 leaves the picture. Below 1 darkens it, used when this panel's menu is open so the
// darkening follows a curve instead of a flat quad.
uniform mediump float shade;
#ifndef CUTOUT
// Unsharp-mask strength. 0 skips its texture reads.
uniform float sharpening;
// Where sharpening applies in this eye buffer: center in window pixels, then the radius of full
// strength and the radius where it reaches zero. A zero outer radius turns it off.
uniform vec4 fovea;
#endif
#endif
out vec4 color;

const vec4 NEUTRAL_TONE = vec4(0.0, 1.0, 1.0, 1.0);
const mediump vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);

// Colors are 0..1 and need no more than half precision, which the GPU computes about twice as
// fast. Coordinates stay at full precision.
mediump vec3 apply_tone(mediump vec3 linear) {
    // The picture is linear light. The controls act in display space, where they look even.
    mediump vec3 display = pow(clamp(linear, 0.0, 1.0), vec3(1.0 / 2.2));
    display = (display - 0.5) * tone.y + 0.5 + tone.x;
    display = mix(vec3(dot(display, LUMA)), display, tone.z);
    display = pow(clamp(display, 0.0, 1.0), vec3(1.0 / tone.w));
    return pow(display, vec3(2.2));
}

#ifndef CRT
// The panel's picture at `p`. `blend` is the same for the whole panel, so the branch is uniform
// and a panel that does not fade reads one texture, as it would without fading.
mediump vec4 picture_at(vec2 p) {
    mediump vec4 current = texture(picture, p);
    if (blend < 1.0) {
        current = mix(texture(previous, p), current, blend);
    }
    return current;
}

mediump vec4 picture_lod(vec2 p, float lod) {
    mediump vec4 current = textureLod(picture, p, lod);
    if (blend < 1.0) {
        current = mix(textureLod(previous, p, lod), current, blend);
    }
    return current;
}
#endif

#ifdef CRT

const float TAU = 6.2831853;
const mediump float SQRT_TAU = 2.5066283;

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
mediump vec3 beam(
    mediump vec3 line,
    mediump float d,
    mediump float strength,
    mediump float narrowest
) {
    mediump vec3 width = mix(vec3(0.16), vec3(0.34), sqrt(clamp(line, 0.0, 1.0)));
    mediump vec3 sigma = max(mix(vec3(0.5), width, strength), narrowest);
    mediump vec3 x = d / sigma;
    return line * exp(-0.5 * x * x) / (sigma * SQRT_TAU);
}

// Patterns finer than a pixel of the target would alias. Beams are never drawn thinner than a
// pixel's width, and scanlines and the mask fade out as their period nears two pixels. Drawn
// smaller on a panel, the target's mipmaps filter them out where the eye buffer cannot hold them.
// Outside the tube the target is transparent.
void main() {
    float lines = crt_beam.x;
    mediump float strength = crt_beam.y;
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
    mediump float inside = 1.0 - smoothstep(-0.5, 0.5, edge / max(fwidth(edge), 1e-6));

    // Line centers sit at whole numbers of `row`.
    float row = p.y * lines - 0.5;
    float first = floor(row);
    mediump float f = row - first;
    // Target pixels per line.
    float pitch = 1.0 / max(fwidth(row), 1e-6);
    mediump float scan_fade = smoothstep(1.5, 2.5, pitch);

    // A line reads the picture averaged over its own height, or over a target pixel where that
    // is more. Derivatives of `p` stay smooth across line boundaries, unlike the sample points.
    vec2 span = abs(uv_rect.zw - uv_rect.xy) * vec2(textureSize(picture, 0));
    vec2 ddx = dFdx(p) * span;
    vec2 ddy = dFdy(p) * span;
    float pixel_lod = 0.5 * log2(max(max(dot(ddx, ddx), dot(ddy, ddy)), 1e-12));
    float lod = max(max(pixel_lod, log2(max(span.y / lines, 1.0))), 0.0);
    // Aperture grille: red, green and blue stripes, one triad per two picture columns.
    float phase = p.x * lines * aspect * 0.5;
    mediump float mask_fade = 1.0 - smoothstep(0.3, 0.45, fwidth(phase));

    // Every derivative is taken above, while the whole pixel quad still runs. A pixel outside
    // the tube ends here, before the picture reads.
    if (inside <= 0.0) {
        color = vec4(0.0);
        return;
    }
    mediump float scan = strength * scan_fade;
    mediump vec3 light;
    if (scan > 0.0) {
        mediump vec3 upper =
            textureLod(picture, picture_uv(vec2(p.x, (first + 0.5) / lines)), lod).rgb;
        mediump vec3 lower =
            textureLod(picture, picture_uv(vec2(p.x, (first + 1.5) / lines)), lod).rgb;
        if (tone != NEUTRAL_TONE) {
            upper = apply_tone(upper);
            lower = apply_tone(lower);
        }
        // A beam thinner than about half a pixel would alias.
        mediump float narrowest = 0.6 / pitch;
        mediump vec3 scanned = beam(upper, f, strength, narrowest)
            + beam(lower, 1.0 - f, strength, narrowest);
        light = mix(mix(upper, lower, f), scanned, scan);
    } else {
        light = textureLod(picture, picture_uv(p), lod).rgb;
        if (tone != NEUTRAL_TONE) {
            light = apply_tone(light);
        }
    }
    // The stripes average to 1, so the mask tints without dimming. The phase is wrapped at full
    // precision, so the half precision cosine only sees one cycle.
    mediump float mask = crt_beam.z * mask_fade;
    if (mask > 0.0) {
        mediump vec3 cycle = fract(phase - vec3(0.0, 1.0 / 3.0, 2.0 / 3.0));
        light *= 1.0 + mask * cos(TAU * cycle);
    }
    if (crt_tube.x > 0.0) {
        // Glow is the picture several mip levels blurrier, added on.
        mediump vec3 halo = textureLod(picture, picture_uv(p), lod + 4.0).rgb;
        if (tone != NEUTRAL_TONE) {
            halo = apply_tone(halo);
        }
        light += crt_tube.x * 0.5 * halo;
    }
    if (crt_tube.y > 0.0) {
        mediump vec2 v = clamp(p, 0.0, 1.0);
        mediump float vignette = 16.0 * v.x * v.y * (1.0 - v.x) * (1.0 - v.y);
        light *= mix(1.0, pow(vignette, 0.25), crt_tube.y);
    }
    // Premultiplied, so the mipmaps blend the tube's edge with transparency rather than black.
    color = vec4(max(light, 0.0) * inside, inside);
}

#elif defined(CUTOUT)

void main() {
    vec2 half_texel = 0.5 / vec2(textureSize(picture, 0));
    // A view under a texel across clamps to its middle.
    vec2 lo = min(uv_clamp.xy + half_texel, (uv_clamp.xy + uv_clamp.zw) * 0.5);
    vec2 hi = max(uv_clamp.zw - half_texel, lo);
    // Premultiplied, so the faded pictures mix as the tube's edge does in the mipmaps.
    mediump vec4 sampled = picture_at(clamp(uv, lo, hi));
    if (sampled.a <= 1.0 / 255.0) {
        discard;
    }
    // Straight alpha: the layer is composited unpremultiplied.
    mediump vec3 straight = sampled.rgb / sampled.a;
    if (tone != NEUTRAL_TONE) {
        straight = apply_tone(straight);
    }
    color = vec4(straight * shade, sampled.a);
}

#else

void main() {
    vec2 texels = vec2(textureSize(picture, 0));
    // A view under a texel across clamps to its middle.
    vec2 lo = min(uv_clamp.xy + 0.5 / texels, (uv_clamp.xy + uv_clamp.zw) * 0.5);
    vec2 hi = max(uv_clamp.zw - 0.5 / texels, lo);
    // The compositor's quad warp is one texture() at the final display pixel.
    // This buffer is a tight frustum, so that same tap already has a source texel
    // per display pixel before the distortion pass resamples it.
    mediump vec3 sampled = picture_at(clamp(uv, lo, hi)).rgb;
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
            float footprint = max(dot(dx * texels, dx * texels), dot(dy * texels, dy * texels));
            float lod = max(0.5 * log2(footprint), 0.0);
            mediump vec3 around = picture_lod(clamp(uv + dx, lo, hi), lod).rgb
                + picture_lod(clamp(uv - dx, lo, hi), lod).rgb
                + picture_lod(clamp(uv + dy, lo, hi), lod).rgb
                + picture_lod(clamp(uv - dy, lo, hi), lod).rgb;
            sampled = max(sampled + sharpening * fade * (sampled - around * 0.25), 0.0);
        }
    }
    if (tone != NEUTRAL_TONE) {
        sampled = apply_tone(sampled);
    }
    color = vec4(sampled * shade, 1.0);
}

#endif
