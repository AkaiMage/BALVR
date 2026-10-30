// Compress to rectangular slices

#include "FoveatedRendering.hlsli"



Texture2D<float4> compositionTexture;

SamplerState trilinearSampler {
	Filter = MIN_MAG_MIP_LINEAR;
	//AddressU = Wrap;
	//AddressV = Wrap;
};

// The outermost encoded pixels cover about twice edgeRatio source texels per axis.
static const int MAX_TAPS_PER_AXIS = 16;
// Each bilinear tap spans a bit over one texel, so a footprint up to a quarter texel past a
// whole count keeps that tap count. This also keeps the 1:1 center at one tap despite float
// error. Measured against an exact box filter, tighter or looser values blur or alias more.
static const float FOOTPRINT_TOLERANCE = .25;

float CompressAxis(float eyeUV, float centerSizeAxis, float centerShiftAxis, float edgeRatioAxis) {
	float c0 = (1. - centerSizeAxis) / 2.;
	float c1 = (edgeRatioAxis - 1.) * c0 * (centerShiftAxis + 1.) / edgeRatioAxis;
	float c2 = (edgeRatioAxis - 1.) * centerSizeAxis + 1.;

	float loBound = c0 * (centerShiftAxis + 1.) / c2;
	float hiBound = c0 * (centerShiftAxis - 1.) / c2 + 1.;
	float center = eyeUV * c2 / edgeRatioAxis + c1;

	// Evaluate only the selected piece. The old mask-based expression evaluated
	// zero-width edge branches too, and 0 * NaN contaminated the entire eye when
	// the dynamic center reached either endpoint.
	if (eyeUV < loBound) {
		float d2 = eyeUV * c2;
		float g1 = eyeUV / max(loBound, 1e-6);
		return g1 * center + (1. - g1) * d2;
	}

	if (eyeUV > hiBound) {
		float d3 = (eyeUV - 1.) * c2 + 1.;
		float g2 = (1. - eyeUV) / max(1. - hiBound, 1e-6);
		return g2 * center + (1. - g2) * d3;
	}

	return center;
}

// This eye's source UV (mirrored for the right eye) sampled for an eye-space output position.
float2 SourceEyeUV(float2 eyeUV, float2 centerShift) {
	return float2(
		CompressAxis(eyeUV.x, centerSize.x, centerShift.x, edgeRatio.x),
		CompressAxis(eyeUV.y, centerSize.y, centerShift.y, edgeRatio.y)
	);
}

float4 main(float2 uv : TEXCOORD0) : SV_Target {
	bool isRightEye = uv.x > 0.5;
	float2 eyeUV = TextureToEyeUV(uv, isRightEye) / eyeSizeRatio;
	float2 centerShift = isRightEye ? centerShiftRight : centerShiftLeft;

	float2 sourceSize;
	compositionTexture.GetDimensions(sourceSize.x, sourceSize.y);
	float2 sourceEyeSize = float2(sourceSize.x * .5, sourceSize.y);

	// Box-filter the source area this output pixel covers. A peripheral pixel spans
	// several source texels per axis; one bilinear tap reads only 2x2 of them, which
	// aliases and shimmers as content moves. Taps sit at most one texel apart. The
	// mapping is separable, so the per-axis extent comes from the pixel's corners.
	float2 halfPixel = .5 / (float2(optimizedResolution) * eyeSizeRatio);
	float2 center = SourceEyeUV(eyeUV, centerShift);
	float2 footprint = SourceEyeUV(eyeUV + halfPixel, centerShift)
		- SourceEyeUV(eyeUV - halfPixel, centerShift);
	int2 taps = clamp(
		int2(ceil(abs(footprint) * sourceEyeSize - FOOTPRINT_TOLERANCE)), 1, MAX_TAPS_PER_AXIS
	);

	// Stay half a texel inside this eye: the bound sampler wraps, so a tap past the
	// edge would read the opposite edge or the other eye.
	float2 lo = .5 / sourceEyeSize;
	float2 hi = 1. - lo;

	float4 sum = 0.;
	[loop] for (int y = 0; y < taps.y; y++) {
		[loop] for (int x = 0; x < taps.x; x++) {
			// Zero offset for a single tap, so the 1:1 center samples exactly as before.
			float2 offset = (float2(x, y) + .5) / float2(taps) - .5;
			float2 tapUV = clamp(center + footprint * offset, lo, hi);
			sum += compositionTexture.SampleLevel(
				trilinearSampler, EyeToTextureUV(tapUV, isRightEye), 0.
			);
		}
	}
	return sum / float(taps.x * taps.y);
}
