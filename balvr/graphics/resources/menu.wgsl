struct PushConstant {
    view_proj: mat4x4f,
    // xyz is the quad center.
    center: vec4f,
    // xyz is the vector from the center to the right edge.
    right: vec4f,
    // xyz is the vector from the center to the top edge; w is corner radius in meters.
    up: vec4f,
    color: vec4f,
}
var<push_constant> pc: PushConstant;

struct VertexOutput {
    @builtin(position) position: vec4f,
    @location(0) local_position: vec2f,
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    let corners = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u);
    let corner = corners[vertex_index];
    let x = f32(corner & 1u) * 2.0 - 1.0;
    let y = f32(corner >> 1u) * 2.0 - 1.0;
    let point = pc.center.xyz + pc.right.xyz * x + pc.up.xyz * y;
    var out: VertexOutput;
    out.position = pc.view_proj * vec4f(point, 1.0);
    out.local_position = vec2f(x * length(pc.right.xyz), y * length(pc.up.xyz));
    return out;
}

@fragment
fn fragment_main(in: VertexOutput) -> @location(0) vec4f {
    let half_size = vec2f(length(pc.right.xyz), length(pc.up.xyz));
    let radius = clamp(pc.up.w, 0.0, min(half_size.x, half_size.y));
    let q = abs(in.local_position) - half_size + vec2f(radius);
    let distance = length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - radius;
    // Keep the antialiasing band inside the quad so its outer edge is not clipped.
    let feather = max(fwidth(distance), 0.000001);
    let coverage = 1.0 - smoothstep(-feather, 0.0, distance);
    return pc.color * coverage;
}
