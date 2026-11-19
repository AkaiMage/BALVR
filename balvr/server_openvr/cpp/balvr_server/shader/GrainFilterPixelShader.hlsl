// Removes a game's dither and film grain from the composed frame before it is encoded, and leaves
// real texture alone.
//
// Grain is new on every frame, so the encoder cannot predict it from the previous one and spends
// its bitrate on it; at the headset decoder's limit the real picture then comes out soft. Each
// pixel's candidate is the mean of the 3x3 neighbors, itself included, that differ from it by at
// most `threshold` in every channel: edges and anything with more contrast are never averaged.
// The comparison is in linear light because Beat Saber's grain is about one 8-bit level of linear
// light at every brightness, which sRGB encoding stretches to 7-12 levels in its dark scenes.
//
// Faint real texture under the threshold would be flattened too, so the candidate is blended in
// only as far as GrainMaskPixelShader.hlsl found the pixel's 2x2 block to look like grain.

cbuffer GrainFilterParams : register(b0) {
	// Largest per-channel difference, in linear light, of a neighbor that is averaged in.
	float threshold;
	float3 _padding;
};

// The composed frame through an sRGB (or float) view: Load returns linear light.
Texture2D<float4> source : register(t0);
// From GrainMaskPixelShader.hlsl, half the frame's size: 1 where a 2x2 block looks like grain.
Texture2D<float> grainMask : register(t1);

float4 main(float2 uv : TEXCOORD0, float4 position : SV_Position) : SV_Target {
	int2 size;
	source.GetDimensions(size.x, size.y);
	int2 pixel = int2(position.xy);
	float3 center = source.Load(int3(pixel, 0)).rgb;
	float weight = grainMask.Load(int3(pixel >> 1, 0));
	if (weight <= 0.0) {
		return float4(center, 1.0);
	}

	// The left eye's view fills the left half and the right eye's the right half. A neighbor
	// across that seam belongs to the other eye.
	int eyeWidth = size.x >> 1;
	int left = pixel.x < eyeWidth ? 0 : eyeWidth;
	int right = left + eyeWidth - 1;
	float3 sum = 0;
	float count = 0;
	[unroll]
	for (int dy = -1; dy <= 1; dy++) {
		[unroll]
		for (int dx = -1; dx <= 1; dx++) {
			int2 at = int2(clamp(pixel.x + dx, left, right), clamp(pixel.y + dy, 0, size.y - 1));
			float3 neighbor = source.Load(int3(at, 0)).rgb;
			float neighborWeight = all(abs(neighbor - center) <= threshold) ? 1.0 : 0.0;
			sum += neighbor * neighborWeight;
			count += neighborWeight;
		}
	}
	// The center always counts, so count is at least 1.
	return float4(lerp(center, sum / count, weight), 1.0);
}
