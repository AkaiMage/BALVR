// Second pass of the grain filter (GrainFilterPixelShader.hlsl): how much each 2x2 block of the
// composed frame looks like grain, from 0 (texture or flat) to 1 (grain). Drawn at half the
// frame's width and height, one output per block, from GrainLumaPixelShader.hlsl's brightness.
//
// Grain is independent from one pixel to the next, so a step up is as likely to be followed by a
// step down as by another step up: the product of two consecutive brightness steps averages about
// half their mean square, negated. Real texture, even faint, is smooth over a pixel or more, and
// consecutive steps mostly share a sign. Over the 4x4 pixels around the block, horizontally and
// vertically, the sum of the products divided by the sum of the mean squares is about -0.5 for
// grain and 0 or above for texture. Texture as fine as single pixels cannot be told from grain in
// one frame.
//
// Steps larger than twice the filter threshold are an edge, not grain, and are left out of both
// sums so an edge next to grain does not hide it.

cbuffer GrainFilterParams : register(b0) {
	// Largest per-channel difference, in linear light, of a neighbor that is averaged in.
	float threshold;
	float3 _padding;
};

// Brightness in 8-bit levels of linear light. Read from here rather than the frame: 36 reads of
// the sRGB frame per block cost five times as much on an RX 5700 XT.
Texture2D<float> luma : register(t0);

// Step correlation at or below which a block is grain, and at or above which it is texture.
// Measured on a Beat Saber frame (median -0.57) and on synthetic texture.
static const float GRAIN_CORRELATION = -0.35;
static const float TEXTURE_CORRELATION = -0.1;

void Accumulate(float before, float center, float after, float limit, inout float2 stats) {
	float a = center - before;
	float b = after - center;
	if (abs(a) <= limit && abs(b) <= limit) {
		stats += float2(a * b, 0.5 * (a * a + b * b));
	}
}

float main(float2 uv : TEXCOORD0, float4 position : SV_Position) : SV_Target {
	int2 size;
	luma.GetDimensions(size.x, size.y);
	int2 origin = int2(position.xy) * 2;
	// The left eye's view fills the left half and the right eye's the right half. Both are an
	// even number of pixels wide, so no block straddles the seam.
	int eyeWidth = size.x >> 1;
	int left = origin.x < eyeWidth ? 0 : eyeWidth;
	int right = left + eyeWidth - 1;

	// From 2 pixels before the block to 3 after.
	float window[6][6];
	[unroll]
	for (int j = 0; j < 6; j++) {
		[unroll]
		for (int i = 0; i < 6; i++) {
			int2 at = int2(clamp(origin.x + i - 2, left, right), clamp(origin.y + j - 2, 0, size.y - 1));
			window[j][i] = luma.Load(int3(at, 0));
		}
	}

	float limit = 2.0 * threshold * 255.0;
	float2 stats = 0;
	[unroll]
	for (int y = 1; y <= 4; y++) {
		[unroll]
		for (int x = 1; x <= 4; x++) {
			Accumulate(window[y][x - 1], window[y][x], window[y][x + 1], limit, stats);
			Accumulate(window[y - 1][x], window[y][x], window[y + 1][x], limit, stats);
		}
	}
	// A flat area has no steps: correlation 0, nothing to filter.
	float correlation = stats.y > 1e-4 ? stats.x / stats.y : 0.0;
	return saturate(
		(TEXTURE_CORRELATION - correlation) / (TEXTURE_CORRELATION - GRAIN_CORRELATION)
	);
}
