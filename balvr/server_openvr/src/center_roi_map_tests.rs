//! The AMF center bitrate map must cover the packed pixels that show what the eyes look at. The
//! FFR pass's packing is ported from `CompressAxisAlignedPixelShader.hlsl` to find those pixels.

#[repr(C)]
#[derive(Clone, Copy)]
struct CenterRoiTile {
    shift: [f32; 2],
    mirror_x: bool,
}

unsafe extern "C" {
    fn FillCenterRoiMap(
        width: i32,
        height: i32,
        block: i32,
        center_size: *const f32,
        edge_ratio: *const f32,
        view_ratio: *const f32,
        views: *const u32,
        tiles: *const CenterRoiTile,
        map: *mut u32,
        pitch: i32,
    );

    fn HollowCenterRoiInset(
        width: i32,
        height: i32,
        block: i32,
        center_x: f32,
        center_y: f32,
        opaque_radius: f32,
        map: *mut u32,
        pitch: i32,
    );
}

const CENTER_SIZE: f32 = 0.25;
const EDGE_RATIO: f32 = 4.0;
const BLOCK: usize = 16;
const EYE_WIDTH: usize = 1120;
const HEIGHT: usize = 1024;

// CompressAxis from the FFR shader: the source eye UV a packed eye UV shows.
fn compress_axis(eye_uv: f32, shift: f32) -> f32 {
    let c0 = (1.0 - CENTER_SIZE) / 2.0;
    let c1 = (EDGE_RATIO - 1.0) * c0 * (shift + 1.0) / EDGE_RATIO;
    let c2 = (EDGE_RATIO - 1.0) * CENTER_SIZE + 1.0;
    let lo = c0 * (shift + 1.0) / c2;
    let hi = c0 * (shift - 1.0) / c2 + 1.0;
    let center = eye_uv * c2 / EDGE_RATIO + c1;
    if eye_uv < lo {
        let g1 = eye_uv / lo.max(1e-6);
        g1 * center + (1.0 - g1) * eye_uv * c2
    } else if eye_uv > hi {
        let g2 = (1.0 - eye_uv) / (1.0 - hi).max(1e-6);
        g2 * center + (1.0 - g2) * ((eye_uv - 1.0) * c2 + 1.0)
    } else {
        center
    }
}

// The packed eye UV showing source eye UV `source`.
fn packed_uv(source: f32, shift: f32) -> f32 {
    let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
    for _ in 0..40 {
        let mid = (lo + hi) / 2.0;
        if compress_axis(mid, shift) < source {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo + hi) / 2.0
}

// The shift the foveation filter gives a gaze at source eye UV `gaze` (before alignment).
fn shift_for(gaze: f32) -> f32 {
    (gaze - 0.5) * 2.0 / (1.0 - CENTER_SIZE)
}

struct Map {
    width: usize,
    cols: usize,
    values: Vec<u32>,
}

impl Map {
    fn fill(width: usize, view_ratio: [f32; 2], tiles: &[CenterRoiTile]) -> Self {
        let cols = width.div_ceil(BLOCK);
        let rows = HEIGHT.div_ceil(BLOCK);
        let mut values = vec![u32::MAX; cols * rows];
        let views = [tiles.len() as u32, 1];
        unsafe {
            FillCenterRoiMap(
                width as i32,
                HEIGHT as i32,
                BLOCK as i32,
                [CENTER_SIZE; 2].as_ptr(),
                [EDGE_RATIO; 2].as_ptr(),
                view_ratio.as_ptr(),
                views.as_ptr(),
                tiles.as_ptr(),
                values.as_mut_ptr(),
                cols as i32,
            );
        }
        Self {
            width,
            cols,
            values,
        }
    }

    fn hollow_inset(&mut self, center_x: f32, center_y: f32, opaque_radius: f32) {
        unsafe {
            HollowCenterRoiInset(
                self.width as i32,
                HEIGHT as i32,
                BLOCK as i32,
                center_x,
                center_y,
                opaque_radius,
                self.values.as_mut_ptr(),
                self.cols as i32,
            );
        }
    }

    // Importance of the block holding picture position (x, y) in pixels.
    fn at(&self, x: f32, y: f32) -> u32 {
        self.values[(y as usize / BLOCK) * self.cols + x as usize / BLOCK]
    }
}

fn left_tile(gaze_x: f32) -> CenterRoiTile {
    CenterRoiTile {
        shift: [shift_for(gaze_x), 0.0],
        mirror_x: false,
    }
}

// The right eye is packed mirrored: its gaze and shift are in mirrored X.
fn right_tile(gaze_x: f32) -> CenterRoiTile {
    CenterRoiTile {
        shift: [shift_for(1.0 - gaze_x), 0.0],
        mirror_x: true,
    }
}

const MID_Y: f32 = HEIGHT as f32 / 2.0;

#[test]
fn left_eye_map_covers_the_gaze() {
    for gaze in [0.2, 0.5, 0.8] {
        let map = Map::fill(EYE_WIDTH, [1.0; 2], &[left_tile(gaze)]);
        let x = packed_uv(gaze, shift_for(gaze)) * EYE_WIDTH as f32;
        assert_eq!(map.at(x, MID_Y), 10, "gaze {gaze} packed at {x}");
    }
    // A gaze off to one side leaves the other side without priority.
    let map = Map::fill(EYE_WIDTH, [1.0; 2], &[left_tile(0.8)]);
    assert_eq!(map.at(0.0, MID_Y), 0);
    let map = Map::fill(EYE_WIDTH, [1.0; 2], &[left_tile(0.2)]);
    assert_eq!(map.at(EYE_WIDTH as f32 - 1.0, MID_Y), 0);
}

#[test]
fn right_eye_map_follows_its_mirrored_packing() {
    for gaze in [0.2, 0.8] {
        let tile = right_tile(gaze);
        let map = Map::fill(EYE_WIDTH, [1.0; 2], &[tile]);
        // The packing runs the right eye's coordinates from the tile's right edge.
        let mirrored = 1.0 - gaze;
        let x = (1.0 - packed_uv(mirrored, shift_for(mirrored))) * EYE_WIDTH as f32;
        assert_eq!(map.at(x, MID_Y), 10, "gaze {gaze} packed at {x}");
        // Laid out from the left edge like the left eye, the map misses the gaze.
        let unmirrored = Map::fill(
            EYE_WIDTH,
            [1.0; 2],
            &[CenterRoiTile {
                mirror_x: false,
                ..tile
            }],
        );
        assert!(unmirrored.at(x, MID_Y) < 10, "gaze {gaze}");
    }
}

#[test]
fn side_by_side_map_covers_each_eye_and_skips_padding() {
    // Both eyes looking right of center, packed with 10% alignment padding.
    let ratio = 0.9;
    let gaze = 0.75;
    let map = Map::fill(
        EYE_WIDTH * 2,
        [ratio, 1.0],
        &[left_tile(gaze), right_tile(gaze)],
    );
    let left_x = packed_uv(gaze, shift_for(gaze)) * ratio * EYE_WIDTH as f32;
    let mirrored = 1.0 - gaze;
    let right_x = (2.0 - ratio * packed_uv(mirrored, shift_for(mirrored))) * EYE_WIDTH as f32;
    assert_eq!(map.at(left_x, MID_Y), 10);
    assert_eq!(map.at(right_x, MID_Y), 10);
    // Padding: past the left eye's view, and before the mirrored right eye's.
    assert_eq!(map.at(EYE_WIDTH as f32 - 1.0, MID_Y), 0);
    assert_eq!(map.at(EYE_WIDTH as f32 + 1.0, MID_Y), 0);
}

#[test]
fn hollow_inset_clears_only_blocks_fully_inside_opaque_core() {
    let mut map = Map::fill(EYE_WIDTH, [1.0; 2], &[left_tile(0.5)]);
    let center_x = EYE_WIDTH as f32 / 2.0;
    let opaque_radius = 56.0; // 0.25 * 224 px foveal inset

    assert_eq!(map.at(center_x, MID_Y), 10);
    map.hollow_inset(center_x, MID_Y, opaque_radius);

    // Blocks wholly covered by the opaque inset core drop to lowest priority.
    assert_eq!(map.at(center_x, MID_Y), 0);
    assert_eq!(map.at(center_x + 24.0, MID_Y + 24.0), 0);

    // Blocks straddling the opaque-core edge still contain visible blend pixels and keep priority.
    assert_eq!(map.at(center_x + 48.0, MID_Y), 10);

    // Blocks in the visible ring around the inset keep full center priority.
    assert_eq!(map.at(center_x + 80.0, MID_Y), 10);
}
