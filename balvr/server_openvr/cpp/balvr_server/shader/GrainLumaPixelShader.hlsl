// First pass of the grain filter: the composed frame's brightness, in 8-bit levels of linear
// light, for GrainMaskPixelShader.hlsl to read four pixels at a time.

// The composed frame through an sRGB (or float) view: Load returns linear light.
Texture2D<float4> source : register(t0);

static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

float main(float2 uv : TEXCOORD0, float4 position : SV_Position) : SV_Target {
	return dot(source.Load(int3(int2(position.xy), 0)).rgb, LUMA) * 255.0;
}
