#version 450

layout(push_constant) uniform PushConstant {
    mat4 view_proj;
    // xyz is the ray start. w is the ribbon core half-width in meters.
    vec4 start;
    // xyz is the ray end. w is unused.
    vec4 end;
    vec4 eye;
    vec4 color;
} pc;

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
    vec3 start = pc.start.xyz;
    vec3 end = pc.end.xyz;
    vec4 pos;
    if (gl_VertexIndex < RIBBON) {
        int corner = CORNERS[gl_VertexIndex];
        float along = float(corner >> 1);
        float sign_ = float(corner & 1) * 2.0 - 1.0;
        vec3 dir = end - start;
        vec3 mid = (start + end) * 0.5;
        vec3 side = cross(dir, pc.eye.xyz - mid);
        if (length(side) < 1e-5) {
            side = vec3(0.0, 1.0, 0.0);
        }
        float half_ = pc.start.w + RIBBON_FRINGE;
        side = normalize(side) * half_;
        vec3 point = mix(start, end, along) + side * sign_;
        pos = pc.view_proj * vec4(point, 1.0);
        local = vec2(sign_ * half_, 0.0);
        kind = 0.0;
    } else {
        int corner = CORNERS[gl_VertexIndex - RIBBON];
        float x = float(corner & 1) * 2.0 - 1.0;
        float y = float(corner >> 1) * 2.0 - 1.0;
        vec3 normal = normalize(pc.eye.xyz - end);
        vec3 tangent = ring_basis(normal);
        vec3 bitangent = normalize(cross(normal, tangent));
        vec3 offset = (tangent * x + bitangent * y) * RING_QUAD;
        pos = pc.view_proj * vec4(end + offset, 1.0);
        local = vec2(x, y) * RING_QUAD;
        kind = 1.0;
    }
    // Flip clip-space Y for a standard positive Vulkan viewport (row 0 at NDC y = -1).
    gl_Position = vec4(pos.x, -pos.y, pos.z, pos.w);
}
