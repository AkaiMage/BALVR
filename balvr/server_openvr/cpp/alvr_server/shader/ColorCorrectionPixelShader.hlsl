
cbuffer ColorCorrectionParams {
	float renderWidth;
	float renderHeight;
	float brightness;
	float contrast;
	float saturation;
	float gamma;
	float sharpening;
	float red;
	float green;
	float blue;
	float _pad0;
	float _pad1;
};

const static float DX = 1. / renderWidth;
const static float DY = 1. / renderHeight;
const static float sharpenNeighbourWeight = -sharpening / 8.;

Texture2D<float4> sourceTexture;

SamplerState bilinearSampler {
	Filter = MIN_MAG_LINEAR_MIP_POINT;
	AddressU = CLAMP;
	AddressV = CLAMP;
};

float3 GetSharpenNeighborComponent(float2 uv, float xoff, float yoff) {
	return sourceTexture.Sample(bilinearSampler, uv + float2(xoff, yoff)).rgb * sharpenNeighbourWeight;
}

// The lighten-only saturation boost can push a bright saturated color past 1 in some channel,
// where clamping flattens its gradient. `demand` is the largest share of a channel's headroom
// the boost asks for. Up to the knee the boost is kept; past it the used share rolls off
// toward 1 with matching slope, scaling all channels' boost alike so the hue holds.
static const float SATURATION_KNEE = .5;

float3 SaturateWithinGamut(float3 pixel, float3 gains) {
	float3 boost = max(lerp(dot(pixel, float3(0.299, 0.587, 0.114)), pixel, saturation), pixel) - pixel;
	float3 headroom = max(1. - pixel * gains, 1e-5);
	float3 share = boost * gains / headroom;
	float demand = max(share.r, max(share.g, share.b));
	if (demand > SATURATION_KNEE) {
		float used = SATURATION_KNEE
			+ (1. - SATURATION_KNEE) * (1. - exp((SATURATION_KNEE - demand) / (1. - SATURATION_KNEE)));
		boost *= used / demand;
	}
	return (pixel + boost) * gains;
}

// https://forum.unity.com/threads/hue-saturation-brightness-contrast-shader.260649/
float4 main(float2 uv : TEXCOORD0) : SV_Target{
	// sharpening
	float3 pixel = sourceTexture.Sample(bilinearSampler, uv).rgb * (sharpening + 1.);
	pixel += GetSharpenNeighborComponent(uv, -DX, -DY);
	pixel += GetSharpenNeighborComponent(uv, 0, -DY);
	pixel += GetSharpenNeighborComponent(uv, +DX, -DY);
	pixel += GetSharpenNeighborComponent(uv, +DX, 0);
	pixel += GetSharpenNeighborComponent(uv, +DX, +DY);
	pixel += GetSharpenNeighborComponent(uv, 0, +DY);
	pixel += GetSharpenNeighborComponent(uv, -DX, +DY);
	pixel += GetSharpenNeighborComponent(uv, -DX, 0);

	pixel += brightness;                                     // brightness
	pixel = (pixel - 0.5) * contrast + 0.5f;                 // contast
	pixel = SaturateWithinGamut(pixel, float3(red, green, blue)); // saturation, then channel gains

	pixel = clamp(pixel, 0, 1);
	pixel = pow(pixel, 1. / gamma);                                                                 // gamma

	return float4(pixel, 1);
}