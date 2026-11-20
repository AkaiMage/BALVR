#pragma once

#include <cstdint>

// One view of a packed picture: its foveation center shift (-1..1 per axis) and whether its X
// runs right to left, as the right eye does in the packed VR frame.
struct CenterRoiTile {
    float shift[2];
    bool mirrorX;
};

// Fills an encoder ROI map with center bitrate importance, one value per `block`-pixel block of a
// `width` x `height` picture split into views[0] x views[1] tiles (`tiles` row by row): 10 over
// each tile's full-resolution region, falling to 0 at twice its size, 0 in the tile padding past
// `viewRatio`. `centerSize` and `edgeRatio` are the foveated encoding parameters; an edge ratio of
// 1 is an unsqueezed picture. Row y of the map starts at map + y * pitch.
extern "C" void FillCenterRoiMap(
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
);

// Clears ROI importance to 0 for blocks lying completely inside the opaque core of an active
// foveal 4:4:4 inset (where PyroWave replaces the H.264/HEVC pixels), reallocating encoder bits
// to the visible ring around the inset. Blocks straddling the boundary keep their importance.
extern "C" void HollowCenterRoiInset(
    int width,
    int height,
    int block,
    float centerX,
    float centerY,
    float opaqueRadius,
    uint32_t* map,
    int pitch
);
