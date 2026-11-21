#version 450

// Vulkan port of pointer.wgsl's vertex stage, drawn into the panel eye buffers.
// The first six vertices are the ray ribbon, the next six the hit ring.

layout(set = 0, binding = 0) uniform PointerUniforms {
    mat4 view_proj;
    // xyz is the ray start. w is the ribbon core half-width in meters.
    vec4 ray_start;
    // xyz is the ray end. w is unused.
    vec4 ray_end;
    vec4 eye;
    // Premultiplied.
    vec4 color;
    uint straight_output;
} u;

// Ribbon: x is signed meters off the center line. Ring: meters in the ring plane.
layout(location = 0) out vec2 local;
layout(location = 1) out float kind;

const int RIBBON = 6;
// Extra meters past the colored shape so the soft edge and dark halo have fragments.
const float RIBBON_FRINGE = 0.004;
const float RING_QUAD = 0.022;
const int CORNERS[6] = int[6](0, 1, 2, 2, 1, 3);

vec3 ring_basis(vec3 normal) {
    vec3 tangent = cross(normal, vec3(0.0, 1.0, 0.0));
    if (length(tangent) < 1e-4) {
        tangent = cross(normal, vec3(1.0, 0.0, 0.0));
    }
    return normalize(tangent);
}

void main() {
    vec3 start = u.ray_start.xyz;
    vec3 end = u.ray_end.xyz;
    if (gl_VertexIndex < RIBBON) {
        int corner = CORNERS[gl_VertexIndex];
        float along = float(corner >> 1);
        float sign_ = float(corner & 1) * 2.0 - 1.0;
        vec3 dir = end - start;
        vec3 mid = (start + end) * 0.5;
        vec3 side = cross(dir, u.eye.xyz - mid);
        if (length(side) < 1e-5) {
            side = vec3(0.0, 1.0, 0.0);
        }
        float half_ = u.ray_start.w + RIBBON_FRINGE;
        side = normalize(side) * half_;
        vec3 point = mix(start, end, along) + side * sign_;
        gl_Position = u.view_proj * vec4(point, 1.0);
        local = vec2(sign_ * half_, 0.0);
        kind = 0.0;
    } else {
        int corner = CORNERS[gl_VertexIndex - RIBBON];
        float x = float(corner & 1) * 2.0 - 1.0;
        float y = float(corner >> 1) * 2.0 - 1.0;
        vec3 normal = normalize(u.eye.xyz - end);
        vec3 tangent = ring_basis(normal);
        vec3 bitangent = normalize(cross(normal, tangent));
        vec3 offset = (tangent * x + bitangent * y) * RING_QUAD;
        gl_Position = u.view_proj * vec4(end + offset, 1.0);
        local = vec2(x, y) * RING_QUAD;
        kind = 1.0;
    }
}
