//! What the desktop streamer can tell about a video file before showing it.

use balvr_packets::DesktopStereoLayout;

/// The 3D layout a video file most likely holds, from tags in its name and else from its
/// picture size. Name tags are words between non-alphanumerics, in any case: `HSBS`, `Half-SBS`,
/// `FullOU`, `3D.SBS`, ... A tag that does not say half or full is told apart by the picture's
/// aspect: two full views side by side are at least twice as wide as one 16:9 view is.
pub fn stereo_layout(file_name: &str, width: u32, height: u32) -> DesktopStereoLayout {
    use DesktopStereoLayout::*;

    let tokens: Vec<String> = file_name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_lowercase)
        .collect();
    let aspect = (width > 0 && height > 0).then(|| f64::from(width) / f64::from(height));

    // A word that says half or full, alone or before the arrangement, wins over a bare one.
    for (index, token) in tokens.iter().enumerate() {
        let next = tokens.get(index + 1).map(String::as_str);
        match (token.as_str(), next) {
            ("hsbs" | "halfsbs", _) | ("half" | "h", Some("sbs")) => return HalfSideBySide,
            ("fsbs" | "fullsbs", _) | ("full" | "f", Some("sbs")) => return FullSideBySide,
            ("htab" | "htb" | "hou" | "halfou" | "halftab" | "halftb", _)
            | ("half" | "h", Some("ou" | "tab" | "tb")) => return HalfTopBottom,
            ("ftab" | "ftb" | "fou" | "fullou" | "fulltab" | "fulltb", _)
            | ("full" | "f", Some("ou" | "tab" | "tb")) => return FullTopBottom,
            _ => {}
        }
    }
    for token in &tokens {
        match token.as_str() {
            "sbs" | "lr" => {
                return if aspect.is_some_and(|aspect| aspect >= 3.0) {
                    FullSideBySide
                } else {
                    HalfSideBySide
                };
            }
            "tab" | "tb" | "ou" => {
                return if aspect.is_some_and(|aspect| aspect <= 1.2) {
                    FullTopBottom
                } else {
                    HalfTopBottom
                };
            }
            _ => {}
        }
    }

    // Untagged: only sizes no flat video has, two 16:9 views side by side or stacked.
    let near = |target: f64| aspect.is_some_and(|aspect| (aspect / target - 1.0).abs() <= 0.02);
    if near(32.0 / 9.0) {
        FullSideBySide
    } else if near(8.0 / 9.0) && width >= 1280 {
        FullTopBottom
    } else {
        Flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DesktopStereoLayout::*;

    #[test]
    fn half_and_full_tags_name_the_layout_whatever_the_size() {
        assert_eq!(
            stereo_layout("Movie.2019.HSBS.1080p.mkv", 1920, 1080),
            HalfSideBySide
        );
        assert_eq!(
            stereo_layout("Movie [Half-SBS].mp4", 3840, 1080),
            HalfSideBySide
        );
        assert_eq!(stereo_layout("Movie h-sbs.mp4", 3840, 1080), HalfSideBySide);
        assert_eq!(
            stereo_layout("Movie Full-SBS.mp4", 1920, 1080),
            FullSideBySide
        );
        assert_eq!(stereo_layout("Movie.FSBS.mp4", 1920, 1080), FullSideBySide);
        assert_eq!(stereo_layout("Movie.HalfOU.mkv", 1920, 2160), HalfTopBottom);
        assert_eq!(stereo_layout("Movie.H-TAB.mkv", 1920, 2160), HalfTopBottom);
        assert_eq!(
            stereo_layout("Movie_full_ou.mkv", 1920, 1080),
            FullTopBottom
        );
        assert_eq!(stereo_layout("Movie.FTAB.mkv", 1920, 1080), FullTopBottom);
    }

    #[test]
    fn a_bare_side_by_side_tag_is_full_only_when_twice_as_wide() {
        assert_eq!(stereo_layout("Film.3D.SBS.mkv", 3840, 1080), FullSideBySide);
        assert_eq!(stereo_layout("Film.3D.SBS.mkv", 1920, 1080), HalfSideBySide);
        assert_eq!(stereo_layout("Film LR.mp4", 3840, 1080), FullSideBySide);
    }

    #[test]
    fn a_bare_top_bottom_tag_is_full_only_when_about_square_or_tall() {
        assert_eq!(stereo_layout("Film.TAB.mkv", 1920, 2160), FullTopBottom);
        assert_eq!(stereo_layout("Film.TAB.mkv", 1920, 1080), HalfTopBottom);
        assert_eq!(stereo_layout("Film-OU.mp4", 1920, 2160), FullTopBottom);
        assert_eq!(stereo_layout("Film-OU.mp4", 1920, 1080), HalfTopBottom);
        assert_eq!(stereo_layout("Film tb.mp4", 1920, 1080), HalfTopBottom);
    }

    #[test]
    fn untagged_double_sizes_are_full_3d() {
        assert_eq!(stereo_layout("clip.mp4", 3840, 1080), FullSideBySide);
        assert_eq!(stereo_layout("clip.mp4", 1920, 2160), FullTopBottom);
        // Too small to be two HD views stacked.
        assert_eq!(stereo_layout("clip.mp4", 640, 720), Flat);
    }

    #[test]
    fn a_plain_video_is_flat() {
        assert_eq!(stereo_layout("Holiday 2024.mp4", 1920, 1080), Flat);
        assert_eq!(stereo_layout("Holiday 2024.mp4", 0, 0), Flat);
        // Words that merely contain a tag are not tags.
        assert_eq!(stereo_layout("Subsonic Tablet.mp4", 1920, 1080), Flat);
    }
}
