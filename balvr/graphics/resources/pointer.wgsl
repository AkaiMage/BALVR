struct PushConstant {
    view_proj: mat4x4f,
    // xyz is the ray start. w is the ribbon core half-width in meters.
    start: vec4f,
    // xyz is the ray end. w is unused.
    end: vec4f,
    eye: vec4f,
    color: vec4f,
}

struct VertOut {
    @builtin(position) clip: vec4f,
    // Ribbon: x is signed meters off the center line. Ring: meters in the ring plane.
    @location(0) local: vec2f,
    @location(1) kind: f32,
}

var<push_constant> pc: PushConstant;

const RIBBON: u32 = 6u;
// Extra meters past the colored shape so the soft edge and dark halo have fragments.
const RIBBON_FRINGE: f32 = 0.004;
const RING_QUAD: f32 = 0.022;

fn ring_basis(normal: vec3f) -> vec3f {
    var tangent = cross(normal, vec3f(0.0, 1.0, 0.0));
    if length(tangent) < 1e-4 {
        tangent = cross(normal, vec3f(1.0, 0.0, 0.0));
    }
    return normalize(tangent);
}

fn band(value: f32, inner: f32, outer: f32, aa: f32) -> f32 {
    let enter = smoothstep(inner - aa, inner + aa, value);
    let leave = 1.0 - smoothstep(outer - aa, outer + aa, value);
    return enter * leave;
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex_index: u32) -> VertOut {
    let start = pc.start.xyz;
    let end = pc.end.xyz;
    var out: VertOut;
    if vertex_index < RIBBON {
        let corners = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u);
        let corner = corners[vertex_index];
        let along = f32(corner >> 1u);
        let sign = f32(corner & 1u) * 2.0 - 1.0;
        let dir = end - start;
        let mid = (start + end) * 0.5;
        var side = cross(dir, pc.eye.xyz - mid);
        if length(side) < 1e-5 {
            side = vec3f(0.0, 1.0, 0.0);
        }
        let half = pc.start.w + RIBBON_FRINGE;
        side = normalize(side) * half;
        let point = mix(start, end, along) + side * sign;
        out.clip = pc.view_proj * vec4f(point, 1.0);
        out.local = vec2f(sign * half, 0.0);
        out.kind = 0.0;
    } else {
        let local = vertex_index - RIBBON;
        let corners = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u);
        let corner = corners[local];
        let x = f32(corner & 1u) * 2.0 - 1.0;
        let y = f32(corner >> 1u) * 2.0 - 1.0;
        let normal = normalize(pc.eye.xyz - end);
        let tangent = ring_basis(normal);
        let bitangent = normalize(cross(normal, tangent));
        let offset = (tangent * x + bitangent * y) * RING_QUAD;
        out.clip = pc.view_proj * vec4f(end + offset, 1.0);
        out.local = vec2f(x, y) * RING_QUAD;
        out.kind = 1.0;
    }
    return out;
}

@fragment
fn fragment_main(in: VertOut) -> @location(0) vec4f {
    let straight = pc.color.rgb / max(pc.color.a, 1e-4);
    var coverage: f32;
    var dark: f32;
    if in.kind < 0.5 {
        let dist = abs(in.local.x);
        let aa = max(fwidth(dist), 0.00025);
        let core = pc.start.w;
        coverage = 1.0 - smoothstep(core - aa, core + aa, dist);
        let outer = core + 0.0018;
        dark = (1.0 - smoothstep(outer - aa * 1.6, outer + aa * 1.6, dist)) * (1.0 - coverage);
    } else {
        let radius = length(in.local);
        let aa = max(fwidth(radius), 0.00025);
        // Colored ring, then a wider dark halo so it reads on a bright window.
        coverage = band(radius, 0.0075, 0.0135, aa);
        let halo = band(radius, 0.0042, 0.0185, aa * 2.4);
        dark = halo * (1.0 - coverage);
    }
    let color_a = coverage * pc.color.a;
    let dark_a = dark * 0.82;
    let alpha = color_a + dark_a * (1.0 - color_a);
    return vec4f(straight * color_a, alpha);
}
