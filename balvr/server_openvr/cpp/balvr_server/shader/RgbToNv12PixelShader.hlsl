// Converts the gamma-encoded RGBA frame to full-range BT.709 NV12 for AMF, one step per draw.
// AMF's own RGB-to-YCbCr conversions truncate instead of rounding, which leaves every H.264
// frame about 0.35 code values low in luma and 0.4 in chroma (about one level darker in red and
// blue). Render-target writes round to nearest, so this conversion is unbiased.
//
// 4:2:0 shares one chroma sample between four pixels. With a plain 2x2 average, a small
// saturated detail (a red petal on dark leaves) comes out of the client's bilinear chroma
// reconstruction dull and dark, and bleeds its color into its neighbors. Instead, the averaged
// chroma is refined over a few passes to minimize the error of that reconstruction, and each luma
// sample is then chosen so its reconstructed pixel keeps the source pixel's luminance. Flat areas
// and smooth gradients come out as with the plain average.

cbuffer Nv12Pass : register(b0) {
	// One of the PASS_ constants below, mirrored by RgbToNv12::Pass.
	uint nv12Pass;
	uint3 _padding;
};

// Half-size float chroma: the 2x2 average of the source.
static const uint PASS_CHROMA_AVERAGE = 0;
// Half-size float chroma: `chroma` moved toward a smaller reconstruction error.
static const uint PASS_CHROMA_REFINE = 1;
// The NV12 CbCr plane from `chroma`.
static const uint PASS_CHROMA_OUTPUT = 2;
// The NV12 luma plane, matched to the reconstruction from `chroma`.
static const uint PASS_LUMA = 3;

// Read as UNORM: the bytes are already gamma-encoded.
Texture2D<float4> source : register(t0);
// Half-size Cb, Cr from the previous pass, without the midpoint offset.
Texture2D<float2> chroma : register(t1);

static const float3 Y_ROW = float3(0.2126, 0.7152, 0.0722);
static const float3 CB_ROW = float3(-0.114572, -0.385428, 0.5);
static const float3 CR_ROW = float3(0.5, -0.454153, -0.0458471);
// The client's YCbCr-to-RGB matrix (YCBCR_TO_RGB_FULL_BT709 in staging_fragment.glsl), per chroma
// component. Its luma column is all ones.
static const float3 CB_COLUMN = float3(0.0, -0.187324, 1.8556);
static const float3 CR_COLUMN = float3(1.5748, -0.468124, 0.0);
// 8-bit full-range chroma zero, as the client subtracts it.
static const float CHROMA_MIDPOINT = 128.0 / 255.0;
static const float CHROMA_MIN = -128.0 / 255.0;
static const float CHROMA_MAX = 127.0 / 255.0;
// Halves the luma search interval each step: 2^-16 is far below one 8-bit level.
static const uint LUMA_SEARCH_STEPS = 16;

float2 ChromaOf(float3 rgb) {
	return float2(dot(rgb, CB_ROW), dot(rgb, CR_ROW));
}

// The chroma sample of `block`, or when `quantized` what reaches the client: the value the 8-bit
// render target stores. Clamped like the client's sampler at the picture edges.
float2 LoadChroma(int2 block, bool quantized) {
	int2 size;
	chroma.GetDimensions(size.x, size.y);
	float2 c = chroma.Load(int3(clamp(block, int2(0, 0), size - 1), 0));
	return quantized ? (clamp(round(c * 255.0 + 128.0), 0.0, 255.0) - 128.0) / 255.0 : c;
}

// The client's chroma at full-size `pixel`: bilinear between center-sited samples, so each pixel
// weighs its own block 9/16, the two nearest side neighbors 3/16 each and the diagonal one 1/16.
float2 UpsampledChroma(int2 pixel, bool quantized) {
	int2 block = pixel >> 1;
	int2 side = (pixel & 1) * 2 - 1;
	return 0.5625 * LoadChroma(block, quantized)
		+ 0.1875
			* (LoadChroma(block + int2(side.x, 0), quantized)
				+ LoadChroma(block + int2(0, side.y), quantized))
		+ 0.0625 * LoadChroma(block + side, quantized);
}

// `c` is in [0, 1]; abs only tells the compiler that pow's base is never negative.
float3 SrgbToLinear(float3 c) {
	return c <= 0.04045 ? c / 12.92 : pow(abs((c + 0.055) / 1.055), 2.4);
}

float4 main(float2 uv : TEXCOORD0, float4 position : SV_Position) : SV_Target {
	int2 pixel = int2(position.xy);
	int2 size;
	source.GetDimensions(size.x, size.y);
	int2 last = size - 1;

	if (nv12Pass == PASS_LUMA) {
		float3 rgb = source.Load(int3(pixel, 0)).rgb;
		float target = dot(SrgbToLinear(rgb), Y_ROW);
		float2 c = UpsampledChroma(pixel, true);
		float3 chromaRgb = c.x * CB_COLUMN + c.y * CR_COLUMN;
		// Reconstructed luminance only grows with luma, so bisect for the luma that matches.
		float low = 0.0;
		float high = 1.0;
		[unroll] for (uint i = 0; i < LUMA_SEARCH_STEPS; i++) {
			float mid = 0.5 * (low + high);
			if (dot(SrgbToLinear(saturate(mid + chromaRgb)), Y_ROW) < target) {
				low = mid;
			} else {
				high = mid;
			}
		}
		return float4(0.5 * (low + high), 0, 0, 1);
	}

	if (nv12Pass == PASS_CHROMA_OUTPUT) {
		return float4(chroma.Load(int3(pixel, 0)) + CHROMA_MIDPOINT, 0, 1);
	}

	// One chroma sample per 2x2 block, sited at its center.
	int2 base = pixel * 2;
	int2 pixels[4] = {
		base,
		min(base + int2(1, 0), last),
		min(base + int2(0, 1), last),
		min(base + int2(1, 1), last),
	};
	float3 rgb[4];
	[unroll] for (uint i = 0; i < 4; i++) {
		rgb[i] = source.Load(int3(pixels[i], 0)).rgb;
	}

	if (nv12Pass == PASS_CHROMA_AVERAGE) {
		return float4(ChromaOf((rgb[0] + rgb[1] + rgb[2] + rgb[3]) * 0.25), 0, 0);
	}

	// PASS_CHROMA_REFINE: reconstruct the block's four pixels as the client would, with the
	// plain luma, and move this sample by the mean chroma of their errors. The reconstruction
	// averages each sample with its neighbors, so this step shrinks every error component.
	float2 error = 0;
	[unroll] for (uint j = 0; j < 4; j++) {
		float2 c = UpsampledChroma(pixels[j], false);
		float3 reconstructed = saturate(dot(rgb[j], Y_ROW) + c.x * CB_COLUMN + c.y * CR_COLUMN);
		error += ChromaOf(rgb[j] - reconstructed);
	}
	float2 refined = chroma.Load(int3(pixel, 0)) + error * 0.25;
	return float4(clamp(refined, CHROMA_MIN, CHROMA_MAX), 0, 0);
}
