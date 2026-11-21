//! Foveated encoding for desktop pictures: each picture keeps full resolution in a region around
//! where the eyes rest and fewer pixels farther out. The squeeze is VR's axis-aligned one with a
//! single view, so the headset reverses it with the same inverse.

use balvr_common::BalvrFoveatedEncodingParams;
use balvr_server_core::align_foveation_center_shift;
use balvr_session::DesktopFoveationConfig;

/// How a `width`×`height` picture is squeezed, with its full-resolution region in the middle.
/// `None` when nothing would be squeezed.
pub fn stream_foveation(
    width: u32,
    height: u32,
    config: &DesktopFoveationConfig,
) -> Option<BalvrFoveatedEncodingParams> {
    let mut params = BalvrFoveatedEncodingParams {
        edge_ratio: config.edge_ratio,
        ..Default::default()
    };
    for (axis, resolution) in [width, height].into_iter().enumerate() {
        let resolution = resolution as f64;
        let edge_ratio = config.edge_ratio[axis] as f64;
        let edge_size = resolution - (config.center_size[axis] as f64).clamp(0.0, 1.0) * resolution;
        // As VR: the edges hold a whole number of 2 × edge ratio pixels, so the squeezed size
        // is a whole number of pixels, rounded here so float error cannot add a block row.
        let edge_size = (edge_size / (edge_ratio * 2.0)).ceil() * (edge_ratio * 2.0);
        let center_size = 1.0 - edge_size / resolution;
        let optimized = (resolution - edge_size + edge_size / edge_ratio).round();
        let encoded = (optimized / 32.0).ceil() as u32 * 32;
        params.encoded_view_resolution[axis] = encoded;
        params.view_ratio[axis] = (optimized / encoded as f64) as f32;
        params.center_size[axis] = center_size as f32;
    }
    let squeezed =
        params.encoded_view_resolution[0] < width || params.encoded_view_resolution[1] < height;
    (squeezed
        && params
            .center_size
            .iter()
            .all(|size| (0.0..1.0).contains(size)))
    .then_some(params)
}

/// The aligned center shift that puts the full-resolution region's middle at `point`, fractions
/// of the picture from its top left.
pub fn center_shift(
    params: &BalvrFoveatedEncodingParams,
    size: [u32; 2],
    point: [f32; 2],
) -> [f32; 2] {
    std::array::from_fn(|axis| {
        let center_size = params.center_size[axis];
        let resolution = size[axis] as f32;
        let shift = (point[axis] - 0.5) * 2.0 / (1.0 - center_size);
        align_foveation_center_shift(
            shift.clamp(-1.0, 1.0),
            resolution - center_size * resolution,
            params.edge_ratio[axis],
        )
    })
}

/// Where the full-resolution region should move for `focus`, if anywhere: the eyes' point and
/// the radius they see sharply, as `[x, y, radius across, radius down]` in fractions of the
/// picture. It moves once half that radius around the point leaves the region, and then centers
/// on the point, so a reading eye moves it seldom.
pub fn region_move(
    params: &BalvrFoveatedEncodingParams,
    size: [u32; 2],
    shift: [f32; 2],
    focus: [f32; 4],
) -> Option<[f32; 2]> {
    let moved = center_shift(params, size, [focus[0], focus[1]]);
    let leaves = (0..2).any(|axis| {
        let center_size = params.center_size[axis];
        let low = (1.0 - center_size) * 0.5 * (shift[axis] + 1.0);
        let margin = focus[axis + 2] * 0.5;
        // Only an axis that can still shift further in the direction the eyes left triggers a move:
        // when Y is already pinned at the top/bottom edge, looking slightly inside that edge must
        // not force unnecessary horizontal re-centers while X is still comfortably in-region.
        (focus[axis] - margin < low && moved[axis] < shift[axis])
            || (focus[axis] + margin > low + center_size && moved[axis] > shift[axis])
    });
    (leaves && moved != shift).then_some(moved)
}

/// How a `width`×`height` picture holding `views` alike, across and down, is squeezed: one view's
/// foveation, and the views it is laid out in. A picture the views do not divide evenly stays one
/// view.
pub fn views_foveation(
    width: u32,
    height: u32,
    views: [u8; 2],
    config: &DesktopFoveationConfig,
) -> (Option<BalvrFoveatedEncodingParams>, [u8; 2]) {
    let views = views.map(|count| count.max(1));
    let (across, down) = (u32::from(views[0]), u32::from(views[1]));
    let views = if width % across == 0 && height % down == 0 {
        views
    } else {
        [1, 1]
    };
    let (across, down) = (u32::from(views[0]), u32::from(views[1]));
    (
        stream_foveation(width / across, height / down, config),
        views,
    )
}

/// `focus`, `[x, y, radius across, radius down]` in fractions of a picture holding `views`, as the
/// same in fractions of the view it falls in. Every view is squeezed around the same center, so
/// the eyes' point in the left or top view places the region in each.
pub fn view_focus(focus: [f32; 4], views: [u8; 2]) -> [f32; 4] {
    let views = views.map(|count| f32::from(count.max(1)));
    let local = |at: f32, count: f32| {
        let tile = (at * count).floor().clamp(0.0, count - 1.0);
        at * count - tile
    };
    [
        local(focus[0], views[0]),
        local(focus[1], views[1]),
        focus[2] * views[0],
        focus[3] * views[1],
    ]
}

/// How many radii of the eyes' sharp area the full-resolution region spans. The region moves once
/// half a radius around the eyes' point leaves it, so the point may drift a radius from its middle
/// before it moves, and the sharp area then reaches half a radius past the region's edge.
const REGION_RADII: f32 = 3.0;
/// Smallest full-resolution region, as a fraction of a view: the setting's lowest.
const MIN_REGION: f32 = 0.1;

/// `config` with its full-resolution region no larger than the eyes need. `radius` is the radius
/// they see sharply, as `[across, down]` fractions of one view, from what the headset reports for
/// the stream's sources. The configured region stays the largest, so a small panel is no costlier
/// than before and a large one is cheaper. `None`, without eye tracking, leaves `config` as it is.
pub fn sized_to_fovea(
    config: &DesktopFoveationConfig,
    radius: Option<[f32; 2]>,
) -> DesktopFoveationConfig {
    let Some(radius) = radius else {
        return *config;
    };
    DesktopFoveationConfig {
        center_size: std::array::from_fn(|axis| {
            (REGION_RADII * radius[axis])
                .max(MIN_REGION)
                .min(config.center_size[axis])
        }),
        ..*config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(center_size: [f32; 2], edge_ratio: [f32; 2]) -> DesktopFoveationConfig {
        DesktopFoveationConfig {
            center_size,
            edge_ratio,
        }
    }

    #[test]
    fn a_picture_keeps_its_center_whole_and_squeezes_its_edges() {
        let params = stream_foveation(2560, 1440, &config([0.4, 0.5], [3.0, 3.0])).unwrap();
        // 1024 center pixels plus 1536 edge pixels at a third: 1536 across.
        assert_eq!(params.encoded_view_resolution, [1536, 960]);
        assert_eq!(params.view_ratio, [1.0, 1.0]);
        assert!(
            (params.center_size[0] - 0.4).abs() < 1e-6,
            "{:?}",
            params.center_size
        );

        // No squeeze, no foveation.
        assert_eq!(
            stream_foveation(2560, 1440, &config([0.4, 0.5], [1.0, 1.0])),
            None
        );
    }

    #[test]
    fn the_center_region_shrinks_to_what_the_eyes_need_but_never_passes_the_setting() {
        let setting = config([0.4, 0.5], [3.0, 3.0]);
        // Without eye tracking the setting stands.
        assert!(sized_to_fovea(&setting, None) == setting);

        // A large panel: the sharp radius is a twentieth of a view across and 9 hundredths down.
        let large = sized_to_fovea(&setting, Some([0.05, 0.09]));
        assert!(
            (large.center_size[0] - 0.15).abs() < 1e-6,
            "{:?}",
            large.center_size
        );
        assert!(
            (large.center_size[1] - 0.27).abs() < 1e-6,
            "{:?}",
            large.center_size
        );
        assert_eq!(large.edge_ratio, [3.0, 3.0]);
        // It encodes fewer pixels than the setting would.
        let sized = stream_foveation(2560, 1440, &large).unwrap();
        let set = stream_foveation(2560, 1440, &setting).unwrap();
        assert!(sized.encoded_view_resolution[0] < set.encoded_view_resolution[0]);
        assert!(sized.encoded_view_resolution[1] < set.encoded_view_resolution[1]);

        // A small panel, where the sharp area fills the view, keeps the setting and no more.
        assert_eq!(
            sized_to_fovea(&setting, Some([0.3, 0.5])).center_size,
            [0.4, 0.5]
        );
        // A huge one stops at the setting's lowest.
        assert_eq!(
            sized_to_fovea(&setting, Some([0.01, 0.01])).center_size,
            [0.1, 0.1]
        );
    }

    #[test]
    fn the_region_moves_only_when_the_sharp_circle_nears_its_edge() {
        let size = [2560, 1440];
        let params = stream_foveation(size[0], size[1], &config([0.4, 0.5], [3.0, 3.0])).unwrap();
        let middle = [0.0, 0.0];
        // The region spans 0.3 to 0.7 across. Half a 0.1 radius from 0.62 stays inside it.
        assert_eq!(
            region_move(&params, size, middle, [0.62, 0.5, 0.1, 0.18]),
            None
        );
        // From 0.68 it reaches past 0.7, so the region centers on the eyes.
        let moved = region_move(&params, size, middle, [0.68, 0.5, 0.1, 0.18]).unwrap();
        let low = 0.3 * (moved[0] + 1.0);
        assert!((low + 0.2 - 0.68).abs() < 0.01, "{moved:?}");
        assert_eq!(moved[1], 0.0);
        // At the picture's edge the region cannot go farther, so it stays.
        let edge = region_move(&params, size, middle, [0.99, 0.5, 0.1, 0.18]).unwrap();
        assert_eq!(
            region_move(&params, size, edge, [0.995, 0.5, 0.1, 0.18]),
            None
        );
        // When Y is already pinned at the bottom edge, looking near the bottom must not
        // spuriously re-center X while X is still comfortably inside the region.
        let bottom_right = region_move(&params, size, middle, [0.95, 0.95, 0.1, 0.18]).unwrap();
        assert_eq!(
            region_move(&params, size, bottom_right, [0.76, 0.92, 0.1, 0.18]),
            None
        );
    }

    #[test]
    fn a_side_by_side_picture_is_squeezed_per_view() {
        let config = config([0.4, 0.5], [3.0, 3.0]);
        // Full side by side: two 1920x1080 views in a 3840x1080 picture.
        let (params, views) = views_foveation(3840, 1080, [2, 1], &config);
        assert_eq!(views, [2, 1]);
        assert_eq!(params, stream_foveation(1920, 1080, &config));
        // Views that do not divide the picture evenly make it one view.
        assert_eq!(views_foveation(3841, 1080, [2, 1], &config).1, [1, 1]);

        // The eyes a third across the left view: a third across each view, radius doubled across.
        let [x, y, across, down] = view_focus([1.0 / 6.0, 0.5, 0.05, 0.1], [2, 1]);
        assert!(
            (x - 1.0 / 3.0).abs() < 1e-6 && (y - 0.5).abs() < 1e-6,
            "{x} {y}"
        );
        assert!(
            (across - 0.1).abs() < 1e-6 && (down - 0.1).abs() < 1e-6,
            "{across} {down}"
        );
    }
}
