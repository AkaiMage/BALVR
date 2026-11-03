// Copies the premultiplied overlay to the swapchain with straight alpha.

@group(0) @binding(0) var overlay: texture_2d<f32>;

@vertex
fn vertex_main(@builtin(vertex_index) vertex_index: u32) -> @builtin(position) vec4f {
    // One triangle covering the target.
    let corner = vec2f(f32((vertex_index << 1u) & 2u), f32(vertex_index & 2u));
    return vec4f(corner * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fragment_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let color = textureLoad(overlay, vec2i(position.xy), 0);
    if color.a <= 0.0 {
        return vec4f(0.0);
    }
    return vec4f(color.rgb / color.a, color.a);
}
