#include "CenterRoiMap.h"

#include <algorithm>
#include <cmath>

namespace {

// Size of the post-warp 1:1 region along one axis, as a fraction of the squeezed view.
float CenterFraction(float center, float edge) {
    if (center < 0.05f) {
        center = 0.05f;
    }
    if (center > 1.0f) {
        center = 1.0f;
    }
    if (edge < 1.01f) {
        return center;
    }
    float scale = center + (1.0f - center) / edge;
    if (scale < 0.05f) {
        return center;
    }
    float fraction = center / scale;
    if (fraction < 0.05f) {
        return 0.05f;
    }
    if (fraction > 1.0f) {
        return 1.0f;
    }
    return fraction;
}

// Center of the post-warp 1:1 region along one axis, as a fraction of the squeezed view (before
// `viewRatio` tile padding), for `centerShift` in -1..1.
float WarpedCenterMid(float center, float edge, float shift) {
    if (center <= 0.0f || center >= 1.0f) {
        return 0.5f;
    }
    if (edge < 1.01f) {
        return 0.5f + 0.5f * (1.0f - center) * shift;
    }
    float c0 = (1.0f - center) * 0.5f;
    float c2 = (edge - 1.0f) * center + 1.0f;
    float lo = c0 * (shift + 1.0f) / c2;
    float hi = c0 * (shift - 1.0f) / c2 + 1.0f;
    return (lo + hi) * 0.5f;
}

}

void FillCenterRoiMap(
    int width,
    int height,
    int block,
    const float centerSize[2],
    const float edgeRatio[2],
    const float viewRatio[2],
    const uint32_t views[2],
    const CenterRoiTile* tiles,
    uint32_t* map,
    int pitch
) {
    const int cols = (width + block - 1) / block;
    const int rows = (height + block - 1) / block;
    const float ratioX = viewRatio[0] > 0.05f ? viewRatio[0] : 1.0f;
    const float ratioY = viewRatio[1] > 0.05f ? viewRatio[1] : 1.0f;
    const float fracX = CenterFraction(centerSize[0], edgeRatio[0]);
    const float fracY = CenterFraction(centerSize[1], edgeRatio[1]);
    const float viewsX = static_cast<float>(views[0] ? views[0] : 1u);
    const float viewsY = static_cast<float>(views[1] ? views[1] : 1u);
    const uint32_t tilesAcross = views[0] ? views[0] : 1u;

    for (int y = 0; y < rows; ++y) {
        uint32_t* row = map + y * pitch;
        const float uY = ((y * block) + (block * 0.5f)) / (float)height * viewsY;
        const float tileY = (std::min)(std::floor(uY), viewsY - 1.0f);
        const float viewY = (uY - tileY) / ratioY;
        for (int x = 0; x < cols; ++x) {
            const float uX = ((x * block) + (block * 0.5f)) / (float)width * viewsX;
            const float tileX = (std::min)(std::floor(uX), viewsX - 1.0f);
            const CenterRoiTile& tile
                = tiles[static_cast<uint32_t>(tileY) * tilesAcross + static_cast<uint32_t>(tileX)];
            // A mirrored view starts at the right edge of its tile.
            const float inTileX = uX - tileX;
            const float viewX = (tile.mirrorX ? 1.0f - inTileX : inTileX) / ratioX;
            uint32_t importance = 0;
            if (viewX <= 1.0f && viewY <= 1.0f) {
                const float midX = WarpedCenterMid(centerSize[0], edgeRatio[0], tile.shift[0]);
                const float midY = WarpedCenterMid(centerSize[1], edgeRatio[1], tile.shift[1]);
                const float rx = std::fabs(viewX - midX) * 2.0f / fracX;
                const float ry = std::fabs(viewY - midY) * 2.0f / fracY;
                const float radius = std::sqrt((rx * rx) + (ry * ry));
                if (radius <= 1.0f) {
                    importance = 10;
                } else if (radius < 2.0f) {
                    importance = (uint32_t)(10.0f * (2.0f - radius));
                }
            }
            row[x] = importance;
        }
    }
}

void HollowCenterRoiInset(
    int width,
    int height,
    int block,
    float centerX,
    float centerY,
    float opaqueRadius,
    uint32_t* map,
    int pitch
) {
    if (block <= 0 || opaqueRadius <= 0.0f || !map) {
        return;
    }
    const int cols = (width + block - 1) / block;
    const int rows = (height + block - 1) / block;
    const float radiusSq = opaqueRadius * opaqueRadius;
    const float blockSize = static_cast<float>(block);

    for (int y = 0; y < rows; ++y) {
        uint32_t* row = map + y * pitch;
        const float y0 = static_cast<float>(y) * blockSize;
        const float y1 = y0 + blockSize;
        const float dy = (std::max)(std::fabs(y0 - centerY), std::fabs(y1 - centerY));
        const float dySq = dy * dy;
        if (dySq > radiusSq) {
            continue;
        }
        for (int x = 0; x < cols; ++x) {
            const float x0 = static_cast<float>(x) * blockSize;
            const float x1 = x0 + blockSize;
            const float dx = (std::max)(std::fabs(x0 - centerX), std::fabs(x1 - centerX));
            if (dx * dx + dySq <= radiusSq) {
                row[x] = 0;
            }
        }
    }
}
