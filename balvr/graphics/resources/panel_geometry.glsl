#version 450

// One panel in the room. +Y of a corner is the panel's up edge. `curve` is the arc from the
// center to each side edge, in radians: 0 is the flat rectangle, and a positive value keeps the
// width as the arc length while the edges come toward the viewer (+Z of right × up). The picture
// follows that arc, not the chord. Columns must match `CURVE_COLUMNS` in the panel pass.
// `uv_rect` is [u0, v0, u1, v1] from the top left of the stream picture, for the eye being drawn:
// a 3D panel shows each eye its own view of the picture.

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

layout(location = 0) out vec2 uv;

void main() {
    int quad = gl_VertexIndex / 6;
    int corner = gl_VertexIndex - quad * 6;
    if (corner == 3) corner = 2;
    else if (corner == 4) corner = 1;
    else if (corner == 5) corner = 3;
    float inv_cols = u.extra.y;
    float x0 = float(quad) * inv_cols * 2.0 - 1.0;
    float x1 = float(quad + 1) * inv_cols * 2.0 - 1.0;
    float along = float(corner & 1);
    float up_side = float(corner >> 1);
    vec2 xy = vec2(mix(x0, x1, along), mix(-1.0, 1.0, up_side));

    float curve = u.center_curve.w;
    float x = xy.x;
    float z = 0.0;
    if (curve > 0.0001) {
        float angle = xy.x * curve;
        x = sin(angle) / curve;
        z = (1.0 - cos(angle)) / curve;
    }
    vec3 right_edge = u.right_blend.xyz;
    vec3 up_edge = u.up_shade.xyz;
    vec3 normal = normalize(cross(right_edge, up_edge));
    vec3 pos = u.center_curve.xyz + right_edge * x + up_edge * xy.y + normal * (z * length(right_edge));
    gl_Position = u.view_proj * vec4(pos, 1.0);
    float u_coord = mix(u.uv_rect.x, u.uv_rect.z, xy.x * 0.5 + 0.5);
    // Panel +Y is the top of the picture. In Vulkan, row 0 is v = 0.
    float v_coord = mix(u.uv_rect.y, u.uv_rect.w, 0.5 - xy.y * 0.5);
    uv = vec2(u_coord, v_coord);
}
