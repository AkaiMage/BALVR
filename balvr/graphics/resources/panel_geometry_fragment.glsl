#version 450

// Built three ways:
// - plain: a panel's picture as it is;
// - `CUTOUT`: a panel's picture with premultiplied alpha, such as a baked CRT, whose transparent
//   pixels are discarded so whatever is behind the panel shows there;
// - `CRT`: a CrtEffect drawn into a CrtTarget, once per picture rather than per eye pixel.
// A program that can discard loses the GPU's early depth test, so only the cutout build does.

#ifdef CRT
layout(set = 0, binding = 0) uniform CrtUniforms {
    // [u0, v0, u1, v1] of the stream picture the panel shows, from its top left.
    vec4 uv_rect;
    // Per-panel correction (PanelColor): brightness, contrast, saturation, gamma.
    vec4 tone;
    // CrtEffect: lines, scanlines, mask, curvature.
    vec4 crt_beam;
    // CrtEffect: glow, vignette, then the panel's width over its height.
    vec4 crt_tube;
} u;
layout(set = 1, binding = 0) uniform sampler2D picture;
layout(location = 0) in vec2 local;
#else
layout(set = 0, binding = 0) uniform PanelUniforms {
    mat4 view_proj;
    vec4 center_curve; // xyz = center, w = curve
    vec4 right_blend;  // xyz = right_edge, w = blend
    vec4 up_shade;     // xyz = up_edge, w = shade
    vec4 uv_rect;
    vec4 uv_clamp;
    vec4 tone;
    vec4 fovea;
    vec4 extra;        // x = sharpening, y = 1.0 / columns, zw = texture_size
    vec4 opacity_pad;  // x = opacity
} u;
layout(set = 1, binding = 0) uniform mediump sampler2D picture;
layout(set = 1, binding = 1) uniform mediump sampler2D previous;
layout(location = 0) in highp vec2 uv;
#endif

layout(location = 0) out mediump vec4 color;

const mediump vec4 NEUTRAL_TONE = vec4(0.0, 1.0, 1.0, 1.0);
const mediump vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);

mediump vec3 apply_tone(mediump vec3 linear, mediump vec4 tone) {
    // The picture is linear light. The controls act in display space, where they look even.
    mediump vec3 display = pow(clamp(linear, 0.0, 1.0), vec3(1.0 / 2.2));
    display = (display - 0.5) * tone.y + 0.5 + tone.x;
    display = mix(vec3(dot(display, LUMA)), display, tone.z);
    display = pow(clamp(display, 0.0, 1.0), vec3(1.0 / tone.w));
    return pow(display, vec3(2.2));
}

#ifndef CRT
layout(constant_id = 0) const uint SPEC_FRAME_BLENDING = 1u;
layout(constant_id = 1) const uint SPEC_TONE_ADJUST = 1u;

mediump vec4 picture_at(highp vec2 p) {
    mediump vec4 current = texture(picture, p);
    if (SPEC_FRAME_BLENDING != 0u) {
        mediump float blend = u.right_blend.w;
        if (blend < 1.0) {
            current = mix(texture(previous, p), current, blend);
        }
    }
    return current;
}

mediump vec4 picture_grad(highp vec2 p, highp vec2 dx, highp vec2 dy) {
    mediump vec4 current = textureGrad(picture, p, dx, dy);
    if (SPEC_FRAME_BLENDING != 0u) {
        mediump float blend = u.right_blend.w;
        if (blend < 1.0) {
            current = mix(textureGrad(previous, p, dx, dy), current, blend);
        }
    }
    return current;
}

mediump vec4 picture_lod(highp vec2 p, mediump float lod) {
    mediump vec4 current = textureLod(picture, p, lod);
    if (SPEC_FRAME_BLENDING != 0u) {
        mediump float blend = u.right_blend.w;
        if (blend < 1.0) {
            current = mix(textureLod(previous, p, lod), current, blend);
        }
    }
    return current;
}
#endif

#ifdef CRT

const float TAU = 6.2831853;
const float SQRT_TAU = 2.5066283;

// The stream picture's coordinates of point `p` of this panel's part of it, `p` from the top
// left. In Vulkan, row 0 is v = 0.
vec2 picture_uv(vec2 p) {
    p = clamp(p, 0.0, 1.0);
    return vec2(mix(u.uv_rect.x, u.uv_rect.z, p.x), mix(u.uv_rect.y, u.uv_rect.w, p.y));
}

vec3 beam(vec3 line, float d, float strength, float narrowest) {
    vec3 width = mix(vec3(0.16), vec3(0.34), sqrt(clamp(line, 0.0, 1.0)));
    vec3 sigma = max(mix(vec3(0.5), width, strength), narrowest);
    vec3 x = d / sigma;
    return line * exp(-0.5 * x * x) / (sigma * SQRT_TAU);
}

void main() {
    float lines = u.crt_beam.x;
    float strength = u.crt_beam.y;
    float aspect = u.crt_tube.z;
    vec2 shape = aspect >= 1.0 ? vec2(1.0, 1.0 / aspect) : vec2(aspect, 1.0);
    vec2 centered = local * 2.0 - 1.0;
    vec2 round_ = centered * shape;
    vec2 tube = centered * (1.0 + u.crt_beam.w * 0.3 * dot(round_, round_));
    vec2 p = tube * 0.5 + 0.5;

    float corner = 0.02 + 0.08 * u.crt_beam.w;
    vec2 q = abs(tube) * shape - (shape - corner);
    float edge = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - corner;
    float inside = 1.0 - smoothstep(-0.5, 0.5, edge / max(fwidth(edge), 1e-6));

    float row = p.y * lines - 0.5;
    float first = floor(row);
    float f = row - first;
    float pitch = 1.0 / max(fwidth(row), 1e-6);
    float scan_fade = smoothstep(1.5, 2.5, pitch);

    vec2 span = abs(u.uv_rect.zw - u.uv_rect.xy) * vec2(textureSize(picture, 0));
    vec2 ddx = dFdx(p) * span;
    vec2 ddy = dFdy(p) * span;
    float pixel_lod = 0.5 * log2(max(max(dot(ddx, ddx), dot(ddy, ddy)), 1e-12));
    float lod = max(max(pixel_lod, log2(max(span.y / lines, 1.0))), 0.0);
    float phase = p.x * lines * aspect * 0.5;
    float mask_fade = 1.0 - smoothstep(0.3, 0.45, fwidth(phase));

    if (inside <= 0.0) {
        color = vec4(0.0);
        return;
    }
    float scan = strength * scan_fade;
    vec3 light;
    if (scan > 0.0) {
        vec3 upper = textureLod(picture, picture_uv(vec2(p.x, (first + 0.5) / lines)), lod).rgb;
        vec3 lower = textureLod(picture, picture_uv(vec2(p.x, (first + 1.5) / lines)), lod).rgb;
        if (u.tone != NEUTRAL_TONE) {
            upper = apply_tone(upper, u.tone);
            lower = apply_tone(lower, u.tone);
        }
        float narrowest = 0.6 / pitch;
        vec3 scanned = beam(upper, f, strength, narrowest)
            + beam(lower, 1.0 - f, strength, narrowest);
        light = mix(mix(upper, lower, f), scanned, scan);
    } else {
        light = textureLod(picture, picture_uv(p), lod).rgb;
        if (u.tone != NEUTRAL_TONE) {
            light = apply_tone(light, u.tone);
        }
    }
    float mask = u.crt_beam.z * mask_fade;
    if (mask > 0.0) {
        vec3 cycle = fract(phase - vec3(0.0, 1.0 / 3.0, 2.0 / 3.0));
        light *= 1.0 + mask * cos(TAU * cycle);
    }
    if (u.crt_tube.x > 0.0) {
        vec3 halo = textureLod(picture, picture_uv(p), lod + 4.0).rgb;
        if (u.tone != NEUTRAL_TONE) {
            halo = apply_tone(halo, u.tone);
        }
        light += u.crt_tube.x * 0.5 * halo;
    }
    if (u.crt_tube.y > 0.0) {
        vec2 v = clamp(p, 0.0, 1.0);
        float vignette = 16.0 * v.x * v.y * (1.0 - v.x) * (1.0 - v.y);
        light *= mix(1.0, pow(vignette, 0.25), u.crt_tube.y);
    }
    color = vec4(max(light, 0.0) * inside, inside);
}

#elif defined(CUTOUT)

void main() {
    highp vec2 lo = u.uv_clamp.xy;
    highp vec2 hi = u.uv_clamp.zw;
    mediump vec4 sampled = picture_at(clamp(uv, lo, hi));
    if (sampled.a <= 1.0 / 255.0) {
        discard;
    }
    mediump vec3 straight = sampled.rgb / sampled.a;
    if (u.tone != NEUTRAL_TONE) {
        straight = apply_tone(straight, u.tone);
    }
    color = vec4(straight * u.up_shade.w, sampled.a * u.opacity_pad.x);
}

#else

// 5-tap bilinear-accelerated Catmull-Rom (bicubic) reconstruction for close-up / magnified panels
// (lod == 0), omitting the 4 tiny corner weights and renormalizing.
mediump vec3 sample_catmull_rom(highp vec2 p, highp vec2 lo, highp vec2 hi, highp vec2 tex_size) {
    highp vec2 inv_size = 1.0 / tex_size;
    highp vec2 sample_pos = p * tex_size;
    highp vec2 tex_pos1 = floor(sample_pos - 0.5) + 0.5;
    highp vec2 f = sample_pos - tex_pos1;

    highp vec2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    highp vec2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    highp vec2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    highp vec2 w3 = f * f * (-0.5 + 0.5 * f);

    highp vec2 w12 = w1 + w2;
    highp vec2 offset12 = w2 / w12;
    highp vec2 tc0 = (tex_pos1 - 1.0) * inv_size;
    highp vec2 tc3 = (tex_pos1 + 2.0) * inv_size;
    highp vec2 tc12 = (tex_pos1 + offset12) * inv_size;

    mediump float wt_t = float(w12.x * w0.y);
    mediump float wt_l = float(w0.x * w12.y);
    mediump float wt_c = float(w12.x * w12.y);
    mediump float wt_r = float(w3.x * w12.y);
    mediump float wt_b = float(w12.x * w3.y);
    mediump float wt_sum = wt_t + wt_l + wt_c + wt_r + wt_b;

    mediump vec3 acc =
        picture_lod(clamp(vec2(tc12.x, tc0.y), lo, hi), 0.0).rgb * wt_t +
        picture_lod(clamp(vec2(tc0.x, tc12.y), lo, hi), 0.0).rgb * wt_l +
        picture_lod(clamp(vec2(tc12.x, tc12.y), lo, hi), 0.0).rgb * wt_c +
        picture_lod(clamp(vec2(tc3.x, tc12.y), lo, hi), 0.0).rgb * wt_r +
        picture_lod(clamp(vec2(tc12.x, tc3.y), lo, hi), 0.0).rgb * wt_b;
    return max(acc / wt_sum, vec3(0.0));
}

// 4-tap Rotated-Grid Supersampling (RGSS) directly on mip 0 for crisp, alias-free text at
// normal reading distances (1x–2.5x minification) without blurry 2x2 box-filtered mipmaps.
mediump vec3 sample_rgss_mip0(highp vec2 p, highp vec2 dx, highp vec2 dy, highp vec2 lo, highp vec2 hi) {
    mediump vec3 s0 = picture_lod(clamp(p + dx * 0.125 + dy * 0.375, lo, hi), 0.0).rgb;
    mediump vec3 s1 = picture_lod(clamp(p - dx * 0.125 - dy * 0.375, lo, hi), 0.0).rgb;
    mediump vec3 s2 = picture_lod(clamp(p + dx * 0.375 - dy * 0.125, lo, hi), 0.0).rgb;
    mediump vec3 s3 = picture_lod(clamp(p - dx * 0.375 + dy * 0.125, lo, hi), 0.0).rgb;
    return 0.25 * (s0 + s1 + s2 + s3);
}

void main() {
    highp vec2 lo = u.uv_clamp.xy;
    highp vec2 hi = u.uv_clamp.zw;
    // Screen-space derivatives must be evaluated in uniform control flow.
    highp vec2 dx = dFdx(uv);
    highp vec2 dy = dFdy(uv);
    highp vec2 texels = u.extra.zw;
    highp float footprint =
        max(dot(dx * texels, dx * texels), dot(dy * texels, dy * texels));
    // Scale gradients by 0.5 (= 2^(-1.0)) to match `PANEL_MIP_LOD_BIAS = -1.0` on `sampler_mip`
    // (`textureGrad` ignores sampler `mipLodBias` per Vulkan/GLSL spec).
    highp vec2 grad_dx = dx * 0.5;
    highp vec2 grad_dy = dy * 0.5;
    highp vec2 clamped_uv = clamp(uv, lo, hi);

    mediump float fade = 0.0;
    if (u.fovea.w > 0.0) {
        highp vec2 df = gl_FragCoord.xy - u.fovea.xy;
        highp float dist2 = dot(df, df);
        if (dist2 < u.fovea.w * u.fovea.w) {
            fade = 1.0 - smoothstep(u.fovea.z, u.fovea.w, sqrt(dist2));
        }
    }

    mediump vec3 sampled;
    if (fade > 0.0) {
        if (footprint < 1.1) {
            // Close-up / 1:1: 5-tap Catmull-Rom reconstruction on mip 0. Skip the anisotropic
            // base fetch completely inside the inner fovea where `cr_blend == 1.0`.
            mediump float cr_blend = smoothstep(1.1, 0.7, footprint) * fade;
            mediump vec3 cr = sample_catmull_rom(uv, lo, hi, texels);
            sampled = (cr_blend >= 0.999)
                ? cr
                : mix(picture_grad(clamped_uv, grad_dx, grad_dy).rgb, cr, cr_blend);
        } else if (footprint < 6.0) {
            // Normal reading distance: 4-tap RGSS directly on mip 0 (bypasses blurry
            // 2x2 box-filtered mipmaps while staying alias-free on thin text). Skip the
            // anisotropic base fetch completely inside the inner fovea where `rgss_blend == 1.0`.
            mediump float rgss_blend = smoothstep(6.0, 3.5, footprint) * fade;
            mediump vec3 rgss = sample_rgss_mip0(uv, dx, dy, lo, hi);
            sampled = (rgss_blend >= 0.999)
                ? rgss
                : mix(picture_grad(clamped_uv, grad_dx, grad_dy).rgb, rgss, rgss_blend);
        } else {
            sampled = picture_grad(clamped_uv, grad_dx, grad_dy).rgb;
        }

        // Contrast Adaptive Sharpening (CAS) in perceptual sqrt space so dark-mode and
        // light-mode text sharpen cleanly without ringing halos. Includes a subtle 0.35
        // baseline to offset eye-buffer -> lens-distortion double resampling.
        mediump float sharpening = u.extra.x + 0.35;
        if (sharpening > 0.0) {
            // Match `PANEL_MIP_LOD_BIAS` (-1.0) on `PanelGeometry::sampler_mip`.
            mediump float lod = (footprint > 4.0) ? (0.5 * log2(footprint) - 1.0) : 0.0;
            mediump vec3 c = sqrt(max(sampled, vec3(0.0)));
            mediump vec3 n = sqrt(max(picture_lod(clamp(uv + dy, lo, hi), lod).rgb, vec3(0.0)));
            mediump vec3 s = sqrt(max(picture_lod(clamp(uv - dy, lo, hi), lod).rgb, vec3(0.0)));
            mediump vec3 e = sqrt(max(picture_lod(clamp(uv + dx, lo, hi), lod).rgb, vec3(0.0)));
            mediump vec3 w = sqrt(max(picture_lod(clamp(uv - dx, lo, hi), lod).rgb, vec3(0.0)));

            mediump vec3 mn = min(c, min(min(n, s), min(e, w)));
            mediump vec3 mx = max(c, max(max(n, s), max(e, w)));
            mediump vec3 amp = clamp(min(mn, 1.0 - mx) / max(mx, vec3(1e-4)), vec3(0.0), vec3(1.0));
            amp = sqrt(amp);

            mediump vec3 weight = max(-amp * (0.18 * min(sharpening, 2.0) * fade), vec3(-0.22));
            mediump vec3 sharp = (c + weight * (n + s + e + w)) / (1.0 + 4.0 * weight);
            sharp = max(sharp, vec3(0.0));
            sampled = sharp * sharp;
        }
    } else {
        sampled = picture_grad(clamped_uv, grad_dx, grad_dy).rgb;
    }
    if (SPEC_TONE_ADJUST != 0u && u.tone != NEUTRAL_TONE) {
        sampled = apply_tone(sampled, u.tone);
    }
    color = vec4(sampled * u.up_shade.w, u.opacity_pad.x);
}

#endif
