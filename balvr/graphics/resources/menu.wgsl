struct PushConstant {
    view_proj: mat4x4f,
    // xyz is the quad center.
    center: vec4f,
    // xyz is the vector from the center to the right edge.
    right: vec4f,
    // xyz is the vector from the center to the top edge.
    up: vec4f,
    color: vec4f,
}
var<push_constant> pc: PushConstant;

@vertex
fn vertex_main(@builtin(vertex_index) vertex_index: u32) -> @builtin(position) vec4f {
    let corners = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u);
    let corner = corners[vertex_index];
    let x = f32(corner & 1u) * 2.0 - 1.0;
    let y = f32(corner >> 1u) * 2.0 - 1.0;
    let point = pc.center.xyz + pc.right.xyz * x + pc.up.xyz * y;
    return pc.view_proj * vec4f(point, 1.0);
}

@fragment
fn fragment_main() -> @location(0) vec4f {
    return pc.color;
}
