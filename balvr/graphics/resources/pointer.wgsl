struct PushConstant {
    view_proj: mat4x4f,
    // xyz is the ray start. w is the ribbon half-width in meters.
    start: vec4f,
    // xyz is the ray end. w is unused.
    end: vec4f,
    eye: vec4f,
    color: vec4f,
}
var<push_constant> pc: PushConstant;

const RIBBON: u32 = 6u;

fn ring_offset(normal: vec3f, angle: f32, radius: f32) -> vec3f {
    var tangent = cross(normal, vec3f(0.0, 1.0, 0.0));
    if length(tangent) < 1e-4 {
        tangent = cross(normal, vec3f(1.0, 0.0, 0.0));
    }
    tangent = normalize(tangent);
    let bitangent = normalize(cross(normal, tangent));
    return (tangent * cos(angle) + bitangent * sin(angle)) * radius;
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex_index: u32) -> @builtin(position) vec4f {
    let start = pc.start.xyz;
    let end = pc.end.xyz;
    var point: vec3f;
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
        side = normalize(side) * pc.start.w;
        point = mix(start, end, along) + side * sign;
    } else {
        let local = vertex_index - RIBBON;
        let seg = local / 6u;
        let vert = local % 6u;
        let n = 16.0;
        let a0 = f32(seg) / n * 6.2831853;
        let a1 = f32(seg + 1u) / n * 6.2831853;
        let normal = normalize(pc.eye.xyz - end);
        // 0 outer0, 1 inner0, 2 outer1, 3 inner0, 4 outer1, 5 inner1
        var angle = a0;
        var radius = 0.014;
        if vert == 2u || vert == 4u {
            angle = a1;
        }
        if vert == 5u {
            angle = a1;
            radius = 0.008;
        }
        if vert == 1u || vert == 3u {
            radius = 0.008;
        }
        point = end + ring_offset(normal, angle, radius);
    }
    return pc.view_proj * vec4f(point, 1.0);
}

@fragment
fn fragment_main() -> @location(0) vec4f {
    return pc.color;
}
