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

@group(0) @binding(0) var label_tex: texture_2d<f32>;
@group(0) @binding(1) var label_samp: sampler;

struct VertexOut {
    @builtin(position) clip: vec4f,
    @location(0) uv: vec2f,
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex_index: u32) -> VertexOut {
    let corners = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u);
    let corner = corners[vertex_index];
    let x = f32(corner & 1u) * 2.0 - 1.0;
    let y = f32(corner >> 1u) * 2.0 - 1.0;
    let point = pc.center.xyz + pc.right.xyz * x + pc.up.xyz * y;
    var out: VertexOut;
    out.clip = pc.view_proj * vec4f(point, 1.0);
    // Quad +Y is the top. center.w and right.w are this line's rows in the label atlas.
    let local_v = 0.5 - y * 0.5;
    out.uv = vec2f(x * 0.5 + 0.5, mix(pc.center.w, pc.right.w, local_v));
    return out;
}

@fragment
fn fragment_main(in: VertexOut) -> @location(0) vec4f {
    let coverage = textureSample(label_tex, label_samp, in.uv).a;
    return pc.color * coverage;
}
