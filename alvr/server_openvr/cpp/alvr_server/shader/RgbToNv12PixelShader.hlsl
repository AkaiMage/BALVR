// Converts the gamma-encoded RGBA frame to full-range BT.709 NV12 for AMF, one plane per draw.
// AMF's own RGB-to-YCbCr conversions truncate instead of rounding, which leaves every H.264
// frame about 0.35 code values low in luma and 0.4 in chroma (about one level darker in red and
// blue). Render-target writes round to nearest, so this conversion is unbiased.

cbuffer Nv12Pass : register(b0) {
	// 0 renders the luma plane at full size, 1 the interleaved CbCr plane at half size.
	uint chromaPass;
	uint3 _padding;
};

// Read as UNORM: the bytes are already gamma-encoded.
Texture2D<float4> source : register(t0);

static const float3 Y_ROW = float3(0.2126, 0.7152, 0.0722);
static const float3 CB_ROW = float3(-0.114572, -0.385428, 0.5);
static const float3 CR_ROW = float3(0.5, -0.454153, -0.0458471);
// 8-bit full-range chroma zero, as the client subtracts it.
static const float CHROMA_MIDPOINT = 128.0 / 255.0;

float4 main(float2 uv : TEXCOORD0, float4 position : SV_Position) : SV_Target {
	int2 size;
	source.GetDimensions(size.x, size.y);
	if (chromaPass == 0) {
		float3 rgb = source.Load(int3(position.xy, 0)).rgb;
		return float4(dot(rgb, Y_ROW), 0, 0, 1);
	}

	// One chroma sample per 2x2 block, sited at its center. The client interpolates chroma
	// bilinearly from center-sited samples.
	int2 base = int2(position.xy) * 2;
	int2 last = size - 1;
	float3 rgb = (source.Load(int3(base, 0)).rgb
		+ source.Load(int3(min(base + int2(1, 0), last), 0)).rgb
		+ source.Load(int3(min(base + int2(0, 1), last), 0)).rgb
		+ source.Load(int3(min(base + int2(1, 1), last), 0)).rgb) * 0.25;
	return float4(dot(rgb, CB_ROW) + CHROMA_MIDPOINT, dot(rgb, CR_ROW) + CHROMA_MIDPOINT, 0, 1);
}
