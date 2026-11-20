// Converts the gamma-encoded RGBA frame to full-range BT.709 NV12 for AMF, one step per draw.
// AMF's own RGB-to-YCbCr conversions truncate instead of rounding, which leaves every H.264
// frame about 0.35 code values low in luma and 0.4 in chroma (about one level darker in red and
// blue). Render-target writes round to nearest, so this conversion is unbiased.
//
// 4:2:0 shares one chroma sample between four pixels. Chroma is stored as an unbiased 2x2 block
// average (avoiding multi-pass chroma deconvolution, which overshoots Cr and bleeds red/cyan halos
// onto neighboring pixels). Each luma sample is then chosen so the client's bilinear 4:2:0
// reconstruction preserves the source pixel's linear luminance — recovering small saturated red
// brightness while actually reducing red bleed on dark neighbors. Pixels inside the opaque core of
// an active foveal 4:4:4 inset skip the bisection and write plain BT.709 luma.

cbuffer Nv12Pass : register(b0) {
	// One of the PASS_ constants below, mirrored by RgbToNv12::Pass.
	uint nv12Pass;
	// 0 = 8-bit NV12 (R8 / R8G8), nonzero = 10-bit P010 (upper 10 bits of R16 / R16G16).
	uint tenBit;
	uint2 _padding;
	// Optional foveal inset exclusion disc in eye-local encoded pixels:
	// xy = center (origin + 0.5 * size), z = opaque inner radius squared (0 disables).
	float4 insetDisc;
};

// Half-size 8-bit UNORM chroma: the rounded 2x2 average of the source, with CHROMA_MIDPOINT added.
static const uint PASS_CHROMA_AVERAGE = 0;
// Blit the rounded half-size chroma into the NV12 CbCr plane.
static const uint PASS_CHROMA_OUTPUT = 1;
// The NV12 luma plane, matched to the client's bilinear chroma reconstruction.
static const uint PASS_LUMA = 2;

// Read as UNORM: the bytes are already gamma-encoded.
Texture2D<float4> source : register(t0);
// Half-size quantized Cb, Cr (with CHROMA_MIDPOINT offset) from PASS_CHROMA_AVERAGE.
Texture2D<float2> chroma : register(t1);

static const float3 Y_ROW = float3(0.2126, 0.7152, 0.0722);
static const float3 CB_ROW = float3(-0.114572, -0.385428, 0.5);
static const float3 CR_ROW = float3(0.5, -0.454153, -0.0458471);
// The client's YCbCr-to-RGB matrix (YCBCR_TO_RGB_FULL_BT709 in staging_fragment.glsl), per chroma
// component. Its luma column is all ones.
static const float3 CB_COLUMN = float3(0.0, -0.187324, 1.8556);
static const float3 CR_COLUMN = float3(1.5748, -0.468124, 0.0);
// Full-range chroma zero, as the client subtracts it.
static const float CHROMA_MIDPOINT_8 = 128.0 / 255.0;
static const float CHROMA_MIDPOINT_10 = 512.0 / 1023.0;
// P010 packs 10-bit samples into the upper 10 bits of a 16-bit UNORM (0..65472 in steps of 64).
static const float P010_MAX_OVER_65535 = 65472.0 / 65535.0;
static const float P010_UNSCALE = 65535.0 / 65472.0;
// Halves the luma search interval each step: 2^-16 is far below one 8-bit or 10-bit level.
static const uint LUMA_SEARCH_STEPS = 16;

float ChromaMidpoint() {
	return tenBit != 0 ? CHROMA_MIDPOINT_10 : CHROMA_MIDPOINT_8;
}

float EncodePlaneSample(float v) {
	if (tenBit != 0) {
		return floor(saturate(v) * 1023.0 + 0.5) * (64.0 / 65535.0);
	}
	return v;
}

float2 EncodePlaneSample2(float2 v) {
	if (tenBit != 0) {
		return floor(saturate(v) * 1023.0 + 0.5) * (64.0 / 65535.0);
	}
	return v;
}

float2 ChromaOf(float3 rgb) {
	return float2(dot(rgb, CB_ROW), dot(rgb, CR_ROW));
}

// Loads the already quantized chroma sample of `block`, clamped at picture edges like the
// client's sampler, and removes ChromaMidpoint().
float2 LoadChroma(int2 block) {
	int2 size;
	chroma.GetDimensions(size.x, size.y);
	float2 stored = chroma.Load(int3(clamp(block, int2(0, 0), size - 1), 0));
	if (tenBit != 0) {
		return stored * P010_UNSCALE - CHROMA_MIDPOINT_10;
	}
	return stored - CHROMA_MIDPOINT_8;
}

// The client's chroma at full-size `pixel`: bilinear between center-sited samples, so each pixel
// weighs its own block 9/16, the two nearest side neighbors 3/16 each and the diagonal one 1/16.
float2 UpsampledChroma(int2 pixel) {
	int2 block = pixel >> 1;
	int2 side = (pixel & 1) * 2 - 1;
	return 0.5625 * LoadChroma(block)
		+ 0.1875 * (LoadChroma(block + int2(side.x, 0)) + LoadChroma(block + int2(0, side.y)))
		+ 0.0625 * LoadChroma(block + side);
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
		float plainY = dot(rgb, Y_ROW);

		// Skip bisection inside the opaque core of an active foveal 4:4:4 inset (PyroWave fully
		// replaces these pixels on the headset).
		if (insetDisc.z > 0.0) {
			float2 d = (float2(pixel) + 0.5) - insetDisc.xy;
			if (dot(d, d) <= insetDisc.z) {
				return float4(EncodePlaneSample(plainY), 0, 0, 1);
			}
		}

		float2 c = UpsampledChroma(pixel);
		// On flat regions where 4:2:0 chroma matches this pixel's own chroma within half a step,
		// plain BT.709 luma already reproduces the source pixel exactly.
		float flatEps = tenBit != 0 ? (0.5 / 1023.0) : (0.5 / 255.0);
		float2 chromaDelta = abs(c - ChromaOf(rgb));
		if (max(chromaDelta.x, chromaDelta.y) < flatEps) {
			return float4(EncodePlaneSample(plainY), 0, 0, 1);
		}

		float target = dot(SrgbToLinear(rgb), Y_ROW);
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
		return float4(EncodePlaneSample(0.5 * (low + high)), 0, 0, 1);
	}

	if (nv12Pass == PASS_CHROMA_OUTPUT) {
		return float4(chroma.Load(int3(pixel, 0)), 0, 1);
	}

	// PASS_CHROMA_AVERAGE: one chroma sample per 2x2 block, sited at its center.
	int2 base = pixel * 2;
	int2 pixels[4] = {
		base,
		min(base + int2(1, 0), last),
		min(base + int2(0, 1), last),
		min(base + int2(1, 1), last),
	};
	float3 avg = 0;
	[unroll] for (uint i = 0; i < 4; i++) {
		avg += source.Load(int3(pixels[i], 0)).rgb;
	}
	return float4(EncodePlaneSample2(ChromaOf(avg * 0.25) + ChromaMidpoint()), 0, 1);
}
