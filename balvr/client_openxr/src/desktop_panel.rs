//! The desktop picture, as a rectangle in the room.
//!
//! Squeeze grabs it, and the picture eases after the hand while turning to face the head with its
//! top edge level, so a wrist twist does not tilt it. Allow Rotation on its menu makes it copy the
//! controller's angle instead. Thumbstick up and down on that hand move the picture farther and
//! closer, and left and right make it smaller and bigger. Otherwise the thumbstick scrolls the
//! desktop at the ray hit. Squeezing both hands scales it by how far apart they are and swings
//! it around their midpoint as the line between them turns. The trigger clicks where that
//! controller's aim ray meets the picture. A tracked hand does the same when that side has no
//! controller: the ray comes off the index knuckle along the bone in the hand, and holds that
//! direction once the pinch starts, so the click does not sway it. A thumb-index pinch is
//! the trigger, and a fist is the squeeze. The index tip pokes the keyboard. A thumb-middle pinch
//! taps a right click or drags to scroll, and a thumb-ring pinch opens the menu on the panel the
//! eyes are looking at.
//! The cursor stays there until the ray moves, so a wobble does not drag. Otherwise the cursor
//! follows the ray that clicked last, or the ray that entered the picture last. A thumb on the
//! face buttons is a right click. A thumb lifted off them is a left click. The capture button
//! opens a menu on the panel the eyes are looking at. Clicks stay on that menu, and a click on a
//! different panel closes it.
//! Duplicate Panel copies the open panel, including the desktop or window it is showing, whether
//! it may roll, and its picture settings and effect. The copy appears a little smaller and
//! slightly in front of it, so both stay in about the same place and the original's edge shows
//! around the copy. Delete Panel removes the open panel. With none left, the capture button places
//! a new one in front of the head. Picture opens the panel's brightness, contrast, saturation,
//! gamma, sharpening and frame rate, and Effect its effect and the effect's settings. Curve, under
//! Keyboard, bends the panel around its vertical axis: 0° is flat, and up to 90° wraps the edges
//! toward the viewer while the width stays the length of the arc. Each row
//! has − and + keys, or the thumbstick steps it while the ray is on the row. The last control
//! chooses that picture from the desktops and the open windows.
//! A video dropped on the PC's dashboard opens on a new panel in front of the head, in the 3D
//! mode the PC guessed. While a ray is on a video's panel, for a few seconds after, and always
//! while it is paused or over, a bar along the panel's bottom edge plays and pauses it, seeks
//! along it, steps its volume and closes it. The trigger elsewhere on the picture plays or
//! pauses it, and the thumbstick left and right seeks back and ahead. A video sees no mouse.
//! The capture button held with the right trigger, or Keyboard on the menu, shows the virtual
//! keyboard (`desktop_keyboard`). It is grabbed and sized like a panel, and a ray or tip on it
//! types instead of reaching the panels behind it.

use crate::desktop_keyboard::{self, VirtualKeyboard};
use balvr_common::{
    Fov, Pose,
    glam::{Mat3, Quat, Vec2, Vec3},
    info,
};
use balvr_graphics::{CrtEffect, MenuQuad, MenuQuadKind, PanelColor, PanelEffect, PointerRay};
use balvr_packets::{
    DesktopCursor, DesktopGaze, DesktopKey, DesktopPlaybackState, DesktopPlayerCommand,
    DesktopPlayerControl, DesktopPlayerState, DesktopPointer, DesktopScroll, DesktopSelect,
    DesktopShowSource, DesktopSourceInfo, DesktopStereoLayout, DesktopStreamInfo, DesktopStreams,
    StreamSourceId,
};
use std::time::{Duration, Instant};

const DISTANCE_M: f32 = 1.35;
const HEIGHT_M: f32 = 0.72;
const MIN_WIDTH_M: f32 = 0.2;
// A 16:9 monitor at this width is about 6.8 m tall, large enough to fill the view from a few
// meters away. The limit is the width because scaling keeps the picture's aspect ratio.
const MAX_WIDTH_M: f32 = 12.0;
const STICK_DEADZONE: f32 = 0.2;
/// Full thumbstick tilt scales width exponentially at this rate per second; partial tilt follows
/// a quadratic curve for fine control near the deadzone and fast sizing at full deflection.
const STICK_SCALE_PER_SEC: f32 = 1.15;
/// Full thumbstick tilt changes the distance from the head at this rate per second (quadratic curve).
const STICK_PUSH_PER_SEC: f32 = 1.25;
const MIN_DISTANCE_M: f32 = 0.25;
const MAX_DISTANCE_M: f32 = 8.0;
/// One Windows wheel notch is 120. A full tilt covers this many notches each second.
const SCROLL_NOTCHES_PER_SEC: f32 = 16.0;
const WHEEL_NOTCH: f32 = 120.0;
const MIN_HAND_SPAN_M: f32 = 0.05;
/// Easing for a held picture. Each frame it closes `1 - exp(-rate * dt)` of the gap to where the
/// hand puts it, so `1 / rate` seconds is the lag. It smooths tracking jitter without a trail.
const HELD_POSITION_RATE: f32 = 20.0;
const HELD_ROTATION_RATE: f32 = 14.0;
/// Hand shake while the trigger is down. The cursor stays on the press until the ray moves
/// this far across the picture, so a click does not turn into a drag.
const DRAG_SLOP_M: f32 = 0.02;
/// The first picture. Copies use the ids after this one. A click on any other id closes the menu.
const PANEL_ID: u64 = 0;
/// The first menu control. It copies the panel the menu is open on.
const DUPLICATE_BUTTON: usize = 0;
/// Removes the panel the menu is open on.
const DELETE_BUTTON: usize = 1;
/// Checkbox that lets grabs roll the panel. Unchecked, the panel's top edge stays level.
const ROTATION_BUTTON: usize = 2;
/// Opens the panel's picture settings: color, sharpening and frame rate.
const COLOR_BUTTON: usize = 3;
/// Opens the panel's effect and its settings.
const EFFECT_BUTTON: usize = 4;
/// Opens the list of desktops and windows this panel can show.
const SOURCE_BUTTON: usize = 5;
/// Checkbox that shows the virtual keyboard. It sits under the rotation checkbox.
const KEYBOARD_BUTTON: usize = 6;
/// Checkbox that keeps this panel visible in VR gameplay when Overlay Edit Mode is off.
const PIN_BUTTON: usize = 7;
/// Cycles which space this panel is anchored to: Room, Left hand, Right hand, or Head.
const ANCHOR_BUTTON: usize = 8;
const MENU_BUTTONS: usize = 9;
/// Label lines after the buttons': the menu's title, the source header, then the hint at the
/// bottom. The open section's rows, settings or sources, follow.
const TITLE_LABEL: usize = MENU_BUTTONS;
const SOURCE_HEADER_LABEL: usize = MENU_BUTTONS + 1;
const HINT_LABEL: usize = MENU_BUTTONS + 2;
/// The Curve row, under Keyboard. Not a section row: it is on the menu of every panel.
const CURVE_LABEL: usize = MENU_BUTTONS + 3;
const ROW_LABEL_START: usize = MENU_BUTTONS + 4;
/// Total arc of a panel at the top of the Curve row, in degrees. Each edge turns half of this
/// toward the viewer. 0 is flat.
const CURVE_MAX_DEG: f32 = 90.0;
const CURVE_STEP_DEG: f32 = 5.0;
/// Eye-to-neck rotation axis offset (meters). Curving around the neck pivot rather than the eye
/// midpoint keeps head-turn viewing distance constant without over-curving.
const AUTO_CURVE_NECK_OFFSET_M: f32 = 0.10;
/// Auto curves below this angle snap to 0° so tiny/distant panels stay flat OpenXR Quad layers.
const AUTO_CURVE_FLAT_SNAP_DEG: f32 = 3.0;
/// One setting row: its name and the values its − and + step through.
struct StepSetting {
    name: &'static str,
    min: f32,
    max: f32,
    step: f32,
    /// Digits shown after the decimal point.
    decimals: usize,
    signed: bool,
}

impl StepSetting {
    /// `value` moved `steps` steps, on the step grid so − and + land on the values the label
    /// shows, and within the range.
    fn stepped(&self, value: f32, steps: i32) -> f32 {
        (((value / self.step).round() + steps as f32) * self.step).clamp(self.min, self.max)
    }

    fn label(&self, value: f32) -> String {
        let decimals = self.decimals;
        if self.signed {
            format!("{}  {value:+.decimals$}", self.name)
        } else {
            format!("{}  {value:.decimals$}", self.name)
        }
    }
}

/// In `PanelColor` field order: brightness, contrast, saturation, gamma, sharpening.
const COLOR_SETTINGS: [StepSetting; 5] = [
    StepSetting {
        name: "Brightness",
        min: -0.5,
        max: 0.5,
        step: 0.05,
        decimals: 2,
        signed: true,
    },
    StepSetting {
        name: "Contrast",
        min: 0.5,
        max: 2.0,
        step: 0.05,
        decimals: 2,
        signed: false,
    },
    StepSetting {
        name: "Saturation",
        min: 0.0,
        max: 2.0,
        step: 0.05,
        decimals: 2,
        signed: false,
    },
    StepSetting {
        name: "Gamma",
        min: 0.5,
        max: 2.0,
        step: 0.05,
        decimals: 2,
        signed: false,
    },
    StepSetting {
        name: "Sharpening",
        min: 0.0,
        max: 2.0,
        step: 0.1,
        decimals: 2,
        signed: false,
    },
];
/// Frame rates a panel can be limited to, slowest first. Past the last one the panel takes every
/// frame the PC encodes, at up to the headset's refresh rate.
const FRAME_LIMITS: [u16; 7] = [5, 10, 15, 20, 30, 45, 60];
const OPACITY_MIN: f32 = 0.15;
const OPACITY_STEP: f32 = 0.05;
/// The picture section's rows: the color settings, opacity, the frame rate, the 3D mode, then Reset.
const OPACITY_ROW: usize = COLOR_SETTINGS.len();
const FRAME_RATE_ROW: usize = OPACITY_ROW + 1;
/// Picks how the panel splits its source into the two eyes' views.
const STEREO_ROW: usize = FRAME_RATE_ROW + 1;
/// In `CrtEffect` field order: lines, scanlines, mask, curvature, glow, vignette.
const CRT_SETTINGS: [StepSetting; 6] = [
    StepSetting {
        name: "Lines",
        min: 120.0,
        max: 1080.0,
        step: 30.0,
        decimals: 0,
        signed: false,
    },
    StepSetting {
        name: "Scanlines",
        min: 0.0,
        max: 1.0,
        step: 0.05,
        decimals: 2,
        signed: false,
    },
    StepSetting {
        name: "Mask",
        min: 0.0,
        max: 1.0,
        step: 0.05,
        decimals: 2,
        signed: false,
    },
    StepSetting {
        name: "Curvature",
        min: 0.0,
        max: 1.0,
        step: 0.05,
        decimals: 2,
        signed: false,
    },
    StepSetting {
        name: "Glow",
        min: 0.0,
        max: 1.0,
        step: 0.05,
        decimals: 2,
        signed: false,
    },
    StepSetting {
        name: "Vignette",
        min: 0.0,
        max: 1.0,
        step: 0.05,
        decimals: 2,
        signed: false,
    },
];
/// The effect section's first row picks the effect. The chosen effect's settings follow it.
const EFFECT_KIND_ROW: usize = 0;
/// Full thumbstick tilt on a setting row moves its value this many steps each second.
const SWEEP_STEPS_PER_SEC: f32 = 8.0;
/// How many source rows the open dropdown draws at once.
const DROPDOWN_ROWS: usize = 8;
/// A copy is this fraction of the original's size, so the original's edge shows around it.
const DUPLICATE_SCALE: f32 = 0.85;
/// A copy sits this fraction of the original's distance from the head in front of it. Scaling
/// the step with distance keeps the copy looking smaller than the original even up close.
const DUPLICATE_FORWARD_FRACTION: f32 = 0.04;
/// How far each copy is drawn toward the viewer, per copy, so overlapping pictures do not flicker.
const SURFACE_BIAS_M: f32 = 0.002;
const BUTTON_W_M: f32 = 0.448;
const BUTTON_H_M: f32 = 0.056;
// Linear RGB: the headset swapchain applies the sRGB transfer function.
const MENU_TEXT: [f32; 4] = [0.80, 0.85, 0.94, 1.0];
const MENU_MUTED: [f32; 4] = [0.25, 0.32, 0.44, 1.0];
const MENU_ACCENT: [f32; 4] = [0.12, 0.38, 1.0, 1.0];
const MENU_DANGER: [f32; 4] = [0.20, 0.018, 0.022, 1.0];
const MENU_DANGER_HOVER: [f32; 4] = [0.34, 0.030, 0.036, 1.0];
const MENU_DANGER_TEXT: [f32; 4] = [1.0, 0.80, 0.80, 1.0];
/// Degrees around the gaze its source's encoder keeps sharpest. The panel's own sharpening
/// covers the same circle.
const FOVEA_DEG: f32 = 8.0;
/// With eye tracking, a panel this many degrees from the gaze needs half the pixel density of one
/// the eyes are on, and a third at twice that, down to `PERIPHERAL_MIN_DENSITY`. The picture within
/// a panel is already squeezed away from the gaze by its encoder; this is for whole panels the
/// eyes are not on.
const PERIPHERAL_HALVING_DEG: f32 = 30.0;
/// Least pixel density a panel needs, however far the eyes are from it: at most one detail step
/// below what a panel under the eyes takes, so looking back does not jump several steps at once.
const PERIPHERAL_MIN_DENSITY: f32 = 0.6;
/// Pixel density a CRT's baked texture needs away from the gaze: half at 15°, down to 35%.
/// Resizing a CRT target is local to the headset (no encoder or decoder rebuild), and scanlines
/// and phosphor stripes are finer than peripheral acuity past ~15°.
const CRT_HALVING_DEG: f32 = 15.0;
const CRT_MIN_DENSITY: f32 = 0.35;
/// A video's control bar stays this long after the last ray leaves its panel.
const BAR_LINGER: Duration = Duration::from_secs(3);
/// The control bar is this fraction of its panel's width tall, so its controls keep their
/// shape on any panel, and at most `BAR_MAX_HEIGHT` of the panel's height.
const BAR_HEIGHT_PER_WIDTH: f32 = 0.05;
const BAR_MAX_HEIGHT: f32 = 0.2;
/// The label atlas draws a line 8 times as wide as tall, its text starting this many line
/// heights in from the left (24 of 80 px) at 0.35 of the line's height (28 of 80 px).
const LABEL_ASPECT: f32 = 8.0;
const LABEL_INSET: f32 = 0.3;
/// Bar label lines: the elapsed and whole times, then the volume.
const BAR_TIME_LABEL: usize = 0;
const BAR_VOLUME_LABEL: usize = 1;
const BAR_LABELS: usize = 2;
/// While the trigger drags along the scrub bar, seeks go out at most this often, so the PC is
/// not seeking all the time. The last position goes out on release.
const SCRUB_SEND_INTERVAL: Duration = Duration::from_millis(125);
const VOLUME_STEP: f32 = 0.1;
/// One thumbstick seek on a video panel, in seconds.
const STICK_SEEK_S: f64 = 10.0;
/// Full thumbstick tilt repeats its seek this many times each second.
const STICK_SEEKS_PER_SEC: f32 = 3.0;

/// A menu section of setting rows, each stepped with − and +, ending in a Reset row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    /// Color, sharpening and frame rate.
    Picture,
    /// The effect and its settings.
    Effect,
}

/// Which effect a panel draws, in the order the effect row steps through them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EffectKind {
    #[default]
    None,
    Crt,
}

const EFFECT_KINDS: [EffectKind; 2] = [EffectKind::None, EffectKind::Crt];

impl EffectKind {
    fn name(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Crt => "CRT",
        }
    }
}

/// How a panel shows its source: whole to both eyes, or split into a left/top view for the left
/// eye and a right/bottom view for the right eye. "Half" layouts squeeze each view into half the
/// picture, so the panel keeps the source's aspect. The others keep each view's own aspect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StereoMode {
    #[default]
    Flat,
    HalfSideBySide,
    FullSideBySide,
    HalfTopBottom,
    FullTopBottom,
}

const STEREO_MODES: [StereoMode; 5] = [
    StereoMode::Flat,
    StereoMode::HalfSideBySide,
    StereoMode::FullSideBySide,
    StereoMode::HalfTopBottom,
    StereoMode::FullTopBottom,
];

impl StereoMode {
    fn name(self) -> &'static str {
        match self {
            Self::Flat => "Flat",
            Self::HalfSideBySide => "Half side by side",
            Self::FullSideBySide => "Side by side",
            Self::HalfTopBottom => "Half top and bottom",
            Self::FullTopBottom => "Top and bottom",
        }
    }

    /// Views across and down the source's picture.
    pub fn views(self) -> [u8; 2] {
        match self {
            Self::Flat => [1, 1],
            Self::HalfSideBySide | Self::FullSideBySide => [2, 1],
            Self::HalfTopBottom | Self::FullTopBottom => [1, 2],
        }
    }

    /// The panel's aspect for a source of aspect `source`.
    fn panel_aspect(self, source: f32) -> f32 {
        match self {
            Self::FullSideBySide => source / 2.0,
            Self::FullTopBottom => source * 2.0,
            _ => source,
        }
    }

    /// Panel point (u, v) as a fraction of the whole source picture. The left/top view is the
    /// one the pointer works in.
    fn to_source(self, u: f32, v: f32) -> (f32, f32) {
        let [cols, rows] = self.views();
        (u / cols as f32, v / rows as f32)
    }

    /// Each eye's part of `region` ([u0, v0, u1, v1]), left eye first.
    fn eye_regions(self, region: [f32; 4]) -> [[f32; 4]; 2] {
        let [u0, v0, u1, v1] = region;
        let (um, vm) = ((u0 + u1) * 0.5, (v0 + v1) * 0.5);
        match self.views() {
            [2, _] => [[u0, v0, um, v1], [um, v0, u1, v1]],
            [_, 2] => [[u0, v0, u1, vm], [u0, vm, u1, v1]],
            _ => [region, region],
        }
    }

    /// Source long side over the source pixels along the panel's long edge, for a
    /// `width`x`height` px source on a panel wider than tall when `landscape`. 1 for flat
    /// panels, whose long edge carries the source's long side.
    fn long_side_scale(self, width: f32, height: f32, landscape: bool) -> f32 {
        let [cols, rows] = self.views();
        let along = if landscape {
            width / cols as f32
        } else {
            height / rows as f32
        };
        (width.max(height) / along.max(1e-6)).max(1.0)
    }
}

/// The PC names the same five layouts.
impl From<DesktopStereoLayout> for StereoMode {
    fn from(layout: DesktopStereoLayout) -> Self {
        match layout {
            DesktopStereoLayout::Flat => Self::Flat,
            DesktopStereoLayout::HalfSideBySide => Self::HalfSideBySide,
            DesktopStereoLayout::FullSideBySide => Self::FullSideBySide,
            DesktopStereoLayout::HalfTopBottom => Self::HalfTopBottom,
            DesktopStereoLayout::FullTopBottom => Self::FullTopBottom,
        }
    }
}

/// What a ray is on in a video's control bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarPart {
    Play,
    Scrub,
    VolumeDown,
    VolumeUp,
    Close,
    /// The bar between its controls. A press there does nothing, so it does not pause.
    Bar,
}

/// Where a video's control bar and its controls sit, in meters from the panel's center, x right
/// and y up. Everything scales with the bar's height `h`, which scales with the panel's width,
/// so the bar keeps its shape and the scrub bar gets what is left over.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BarLayout {
    h: f32,
    /// Center line of the bar.
    y: f32,
    /// Ends of the bar.
    left: f32,
    right: f32,
    /// Centers of the keys.
    play_x: f32,
    volume_down_x: f32,
    volume_up_x: f32,
    close_x: f32,
    /// Where the time text and the volume text start.
    time_x: f32,
    volume_x: f32,
    /// Ends of the scrub track: the start and the end of the video.
    scrub_left: f32,
    scrub_right: f32,
}

impl BarLayout {
    /// The bar along the bottom of a `width` x `height` m panel. `hours` leaves room for
    /// h:mm:ss times.
    fn new(width: f32, height: f32, hours: bool) -> Self {
        let h = (width * BAR_HEIGHT_PER_WIDTH).min(height * BAR_MAX_HEIGHT);
        let margin = h * 0.25;
        let (left, right) = (-width * 0.5 + margin, width * 0.5 - margin);
        let play_x = left + h * 0.6;
        let time_x = play_x + h * 0.6;
        // "59:59 / 59:59" and "9:59:59 / 9:59:59" at the atlas's text size.
        let time_width = if hours { 2.8 } else { 2.2 } * h;
        let close_x = right - h * 0.6;
        let volume_up_x = close_x - h * 1.05;
        // "100%" is about 0.9 h wide.
        let volume_x = volume_up_x - h * 1.5;
        let volume_down_x = volume_x - h * 0.55;
        Self {
            h,
            y: -height * 0.5 + margin + h * 0.5,
            left,
            right,
            play_x,
            volume_down_x,
            volume_up_x,
            close_x,
            time_x,
            volume_x,
            scrub_left: time_x + time_width + h * 0.3,
            scrub_right: volume_down_x - h * 0.75,
        }
    }

    /// The control at panel point (`x`, `y`), `None` off the bar.
    fn part_at(&self, x: f32, y: f32) -> Option<BarPart> {
        if (y - self.y).abs() > self.h * 0.5 || x < self.left || x > self.right {
            return None;
        }
        let key = |center: f32| (x - center).abs() <= self.h * 0.45;
        let part = if key(self.play_x) {
            BarPart::Play
        } else if key(self.volume_down_x) {
            BarPart::VolumeDown
        } else if key(self.volume_up_x) {
            BarPart::VolumeUp
        } else if key(self.close_x) {
            BarPart::Close
        } else if x >= self.scrub_left - self.h * 0.25 && x <= self.scrub_right + self.h * 0.25 {
            BarPart::Scrub
        } else {
            BarPart::Bar
        };
        Some(part)
    }

    /// How far along the video panel x `x` is on the scrub track, 0 to 1. Past its ends it holds
    /// at the start or the end, so a drag can run off the track.
    fn scrub_fraction(&self, x: f32) -> f32 {
        let span = (self.scrub_right - self.scrub_left).max(1e-6);
        ((x - self.scrub_left) / span).clamp(0.0, 1.0)
    }

    fn scrub_x(&self, fraction: f32) -> f32 {
        self.scrub_left + (self.scrub_right - self.scrub_left) * fraction.clamp(0.0, 1.0)
    }
}

/// The trigger held on a scrub bar.
#[derive(Clone, Copy, Debug)]
struct Scrub {
    panel: u64,
    source: StreamSourceId,
    /// Where the hand has dragged to, 0 to 1 along the video. The bar shows it until release.
    fraction: f32,
    /// The last fraction sent as a seek, and when.
    sent: Option<(f32, Instant)>,
}

/// `seconds` as m:ss, or as h:mm:ss when `hours`. Partial seconds are dropped, so the text
/// changes once a second.
fn format_time(seconds: f64, hours: bool) -> String {
    let total = if seconds.is_finite() {
        seconds.max(0.0) as u64
    } else {
        0
    };
    let (minutes, secs) = (total / 60, total % 60);
    if hours {
        format!("{}:{:02}:{secs:02}", minutes / 60, minutes % 60)
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// What the bar shows before the PC has said: a video plays from its start when it opens.
fn unknown_player(source: StreamSourceId) -> DesktopPlayerState {
    DesktopPlayerState {
        source,
        duration: 0.0,
        position: 0.0,
        playback: DesktopPlaybackState::Playing,
        volume: 1.0,
    }
}

/// Non-room coordinate space a panel can be attached to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorSpace {
    LeftHand,
    RightHand,
    Head,
}

impl AnchorSpace {
    fn pose(self, head: Pose, hands: [Option<Pose>; 2]) -> Option<Pose> {
        match self {
            Self::LeftHand => hands[0],
            Self::RightHand => hands[1],
            Self::Head => Some(head),
        }
    }
}

/// How a panel is attached in space: fixed in the room, or riding along with a hand/head at a
/// local offset (captured immediately when the space is tracked, or lazily on first tracked frame).
#[derive(Clone, Copy, Debug, Default)]
pub enum PanelAttachment {
    #[default]
    Room,
    Anchored {
        space: AnchorSpace,
        offset: Option<Pose>,
    },
}

impl PartialEq for PanelAttachment {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Room, Self::Room) => true,
            (
                Self::Anchored {
                    space: s1,
                    offset: o1,
                },
                Self::Anchored {
                    space: s2,
                    offset: o2,
                },
            ) => {
                s1 == s2
                    && match (o1, o2) {
                        (None, None) => true,
                        (Some(a), Some(b)) => {
                            a.orientation == b.orientation && a.position == b.position
                        }
                        _ => false,
                    }
            }
            _ => false,
        }
    }
}

impl PanelAttachment {
    fn is_room(self) -> bool {
        matches!(self, Self::Room)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Room => "Room",
            Self::Anchored {
                space: AnchorSpace::LeftHand,
                ..
            } => "Left hand",
            Self::Anchored {
                space: AnchorSpace::RightHand,
                ..
            } => "Right hand",
            Self::Anchored {
                space: AnchorSpace::Head,
                ..
            } => "Head",
        }
    }

    fn next_space(self) -> Self {
        match self {
            Self::Room => Self::Anchored {
                space: AnchorSpace::LeftHand,
                offset: None,
            },
            Self::Anchored {
                space: AnchorSpace::LeftHand,
                ..
            } => Self::Anchored {
                space: AnchorSpace::RightHand,
                offset: None,
            },
            Self::Anchored {
                space: AnchorSpace::RightHand,
                ..
            } => Self::Anchored {
                space: AnchorSpace::Head,
                offset: None,
            },
            Self::Anchored {
                space: AnchorSpace::Head,
                ..
            } => Self::Room,
        }
    }

    fn refresh(&mut self, panel_pose: Pose, head: Pose, hands: [Option<Pose>; 2]) {
        if let Self::Anchored { space, offset } = self {
            *offset = space.pose(head, hands).map(|a| a.inverse() * panel_pose);
        }
    }

    fn apply(&mut self, panel_pose: &mut Pose, head: Pose, hands: [Option<Pose>; 2]) {
        if let Self::Anchored { space, offset } = self
            && let Some(anchor) = space.pose(head, hands)
        {
            match *offset {
                Some(off) => *panel_pose = anchor * off,
                None => *offset = Some(anchor.inverse() * *panel_pose),
            }
        }
    }
}

/// Panel cylindrical curvature mode.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum PanelCurve {
    /// Calculates an optically optimal arc from the panel's width, viewing distance, aspect
    /// ratio, and per-eye source pixel width.
    #[default]
    Auto,
    /// Fixed total central arc in degrees (`0.0..=CURVE_MAX_DEG`). `0.0` is flat.
    Fixed(f32),
}

/// How one picture looks: its color correction, opacity, how often it updates, its effect,
/// and its VR overlay pin/anchor behavior.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PanelLook {
    color: PanelColor,
    /// Straight alpha multiplier (`OPACITY_MIN..=1.0`).
    opacity: f32,
    /// Most frames per second the picture asks for. `None` takes every frame.
    frame_limit: Option<u16>,
    effect: EffectKind,
    /// The CRT's settings. They stay while another effect is chosen, so choosing the CRT again
    /// brings them back.
    crt: CrtEffect,
    /// Changing it changes the panel's aspect, see `StereoMode::panel_aspect`.
    stereo: StereoMode,
    /// Total arc of the panel (`Auto` or fixed degrees). The width is the arc length, and the
    /// edges come toward the viewer.
    curve: PanelCurve,
    /// When true, this panel stays visible in VR gameplay when Overlay Edit Mode is off.
    pinned: bool,
    /// Which space this panel rides along with, and its local offset when anchored.
    attachment: PanelAttachment,
}

impl Default for PanelLook {
    fn default() -> Self {
        Self {
            color: PanelColor::default(),
            opacity: 1.0,
            frame_limit: None,
            effect: EffectKind::default(),
            crt: CrtEffect::default(),
            stereo: StereoMode::default(),
            curve: PanelCurve::Auto,
            pinned: false,
            attachment: PanelAttachment::Room,
        }
    }
}

impl PanelLook {
    fn effect(&self) -> PanelEffect {
        match self.effect {
            EffectKind::None => PanelEffect::None,
            EffectKind::Crt => PanelEffect::Crt(self.crt),
        }
    }
}

/// `PanelColor`'s field for color setting `setting`, in `COLOR_SETTINGS` order.
fn color_value_mut(color: &mut PanelColor, setting: usize) -> &mut f32 {
    match setting {
        0 => &mut color.brightness,
        1 => &mut color.contrast,
        2 => &mut color.saturation,
        3 => &mut color.gamma,
        _ => &mut color.sharpening,
    }
}

/// `CrtEffect`'s field for CRT setting `setting`, in `CRT_SETTINGS` order.
fn crt_value_mut(crt: &mut CrtEffect, setting: usize) -> &mut f32 {
    match setting {
        0 => &mut crt.lines,
        1 => &mut crt.scanlines,
        2 => &mut crt.mask,
        3 => &mut crt.curvature,
        4 => &mut crt.glow,
        _ => &mut crt.vignette,
    }
}

/// The stepped value behind setting row `row` of `section`, with its range. `None` for the frame
/// rate, effect and Reset rows, and for an effect's rows while it is off.
fn setting_value_mut(
    look: &mut PanelLook,
    section: Section,
    row: usize,
) -> Option<(&'static StepSetting, &mut f32)> {
    match section {
        Section::Picture => {
            let setting = COLOR_SETTINGS.get(row)?;
            Some((setting, color_value_mut(&mut look.color, row)))
        }
        Section::Effect if look.effect == EffectKind::Crt => {
            let index = row.checked_sub(EFFECT_KIND_ROW + 1)?;
            let setting = CRT_SETTINGS.get(index)?;
            Some((setting, crt_value_mut(&mut look.crt, index)))
        }
        Section::Effect => None,
    }
}

/// `limit` moved `steps` along `FRAME_LIMITS`, where `None` is the step past the last one.
fn step_frame_limit(limit: Option<u16>, steps: i32) -> Option<u16> {
    let top = FRAME_LIMITS.len() as i32;
    let index = limit.map_or(top, |limit| {
        FRAME_LIMITS
            .iter()
            .position(|&step| step >= limit)
            .unwrap_or(FRAME_LIMITS.len()) as i32
    });
    FRAME_LIMITS
        .get((index + steps).clamp(0, top) as usize)
        .copied()
}

/// Mutually exclusive subview currently expanded on the panel menu.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum MenuSubview {
    #[default]
    Main,
    SourceDropdown {
        scroll: usize,
        scroll_accum: f32,
    },
    Settings(Section),
}

impl MenuSubview {
    fn is_dropdown(self) -> bool {
        matches!(self, Self::SourceDropdown { .. })
    }

    fn dropdown_scroll(self) -> usize {
        match self {
            Self::SourceDropdown { scroll, .. } => scroll,
            _ => 0,
        }
    }

    fn section(self) -> Option<Section> {
        match self {
            Self::Settings(section) => Some(section),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuHover {
    Button(usize),
    Source(usize),
    Row(usize, RowPart),
    Curve(RowPart),
}

struct OpenMenu {
    panel: u64,
    subview: MenuSubview,
    hover: Option<MenuHover>,
    sweep_accum: f32,
}

impl OpenMenu {
    fn new(panel: u64) -> Self {
        Self {
            panel,
            subview: MenuSubview::Main,
            hover: None,
            sweep_accum: 0.0,
        }
    }
}

struct PanelState {
    pose: Pose,
    width: f32,
    height: f32,
    /// Viewing distance (m) captured when the panel is placed or moved, so `PanelCurve::Auto`
    /// stays rigid when leaning in and updates smoothly when repositioning or resizing.
    auto_distance_m: f32,
    source: StreamSourceId,
    /// Grabs may roll the panel. Otherwise its top edge stays level.
    allow_rotation: bool,
    look: PanelLook,
}

enum WorkspacePanels {
    /// First panel has not been placed in front of the head yet.
    Unplaced {
        initial_aspect: f32,
        source: StreamSourceId,
    },
    /// First panel is placed and active, with zero or more extra copies.
    Placed {
        primary: PanelState,
        copies: Vec<CopyPanel>,
    },
    /// Every panel was deleted; the room is empty until a panel is placed again.
    Emptied,
}

impl WorkspacePanels {
    fn is_placed(&self) -> bool {
        matches!(self, Self::Placed { .. })
    }

    fn is_unplaced(&self) -> bool {
        matches!(self, Self::Unplaced { .. })
    }

    fn panel(&self, id: u64) -> Option<&PanelState> {
        let Self::Placed { primary, copies } = self else {
            return None;
        };
        if id == PANEL_ID {
            Some(primary)
        } else {
            copies.iter().find(|copy| copy.id == id).map(|c| &c.state)
        }
    }

    fn panel_mut(&mut self, id: u64) -> Option<&mut PanelState> {
        let Self::Placed { primary, copies } = self else {
            return None;
        };
        if id == PANEL_ID {
            Some(primary)
        } else {
            copies
                .iter_mut()
                .find(|copy| copy.id == id)
                .map(|c| &mut c.state)
        }
    }

    fn panel_count(&self) -> usize {
        match self {
            Self::Placed { copies, .. } => 1 + copies.len(),
            Self::Unplaced { .. } | Self::Emptied => 0,
        }
    }

    fn copies_slice(&self) -> &[CopyPanel] {
        match self {
            Self::Placed { copies, .. } => copies.as_slice(),
            Self::Unplaced { .. } | Self::Emptied => &[],
        }
    }
}

pub struct DesktopPanel {
    panels: WorkspacePanels,
    grab: Option<ActiveGrab>,
    /// Trigger was down last poll, per hand, so a click starts on the press.
    trigger_was_down: [bool; 2],
    /// Per-hand mutually exclusive interaction mode (idle, keyboard, press, drag, or video scrub).
    hands: [HandInteraction; 2],
    /// Ray from each controller, for the ring drawn where it meets the picture.
    markers: [Option<PointerRay>; 2],
    cursor_ownership: CursorOwnership,
    /// Latest head pose. The menu uses it only before eye tracking has produced a sample.
    head: Pose,
    /// Latest hand grip poses (left, right), used for hand-anchored panels.
    last_hands: [Option<Pose>; 2],
    /// Combined eye gaze in stage space. This chooses the panel the menu opens on.
    gaze: Option<Pose>,
    /// The eyes' combined field of view, about the head. `None` until the first frame is drawn.
    view_fov: Option<Fov>,
    /// Open panel menu state (`None` when closed).
    menu: Option<OpenMenu>,
    next_id: u64,
    /// Aim rays from the latest input poll, left then right. A squeeze uses them to pick a picture.
    aims: [Option<Pose>; 2],
    /// Desktops first, then windows by title.
    sources: Vec<DesktopSourceInfo>,
    /// What each desktop stream holds, from the PC.
    streams: Vec<DesktopStreamInfo>,
    /// `sources` came from the PC rather than the placeholder.
    catalog_received: bool,
    pending_selects: Vec<DesktopSelect>,
    /// Deleted panels the PC has not been told about.
    pending_closes: Vec<u64>,
    /// Playback of every open video, from the PC.
    players: Vec<DesktopPlayerState>,
    /// Videos the PC asked to show that wait for the catalog to list them, or for the first
    /// panel to be placed.
    pending_shows: Vec<DesktopShowSource>,
    /// Video controls the PC has not been sent.
    pending_players: Vec<DesktopPlayerControl>,
    /// When the latest input poll ran. Control bars linger by it.
    clock: Instant,
    video_bar: VideoBarState,
    keyboard: VirtualKeyboard,
}

/// The virtual keyboard, drawn as a panel surface: where it is in the room, and its look in its
/// own frame, `desktop_keyboard::canvas_size()` meters, so moving it draws nothing.
pub struct KeyboardView {
    pub pose: Pose,
    pub width_m: f32,
    pub height_m: f32,
    pub visual_generation: u64,
    /// `None` when the caller already painted `visual_generation` (skips rebuilding ~230 quads).
    pub quads: Option<Vec<MenuQuad>>,
}

/// One picture in the room: a rectangle showing part of a desktop stream.
#[derive(Clone, Copy, Debug)]
pub struct PanelPicture {
    /// The panel's id, the same while it exists.
    pub id: u64,
    /// Center of the rectangle. A viewer in front looks along its -Z.
    pub pose: Pose,
    pub width_m: f32,
    pub height_m: f32,
    pub stream: u8,
    /// The part of the stream's picture each eye sees, left eye first: [u0, v0, u1, v1], origin
    /// top left. Flat panels show both eyes the same part.
    pub uv: [[f32; 4]; 2],
    pub color: PanelColor,
    pub effect: PanelEffect,
    /// Angle in radians the panel's long edge spans from the head.
    pub span: f32,
    /// Angle in radians from the eye gaze to the panel's nearest point, when eye tracking has
    /// produced a sample.
    pub gaze_angle: Option<f32>,
    /// Inside the combined eye field widened by `VIEW_MARGIN_DEG`, or before the field is known.
    pub in_view: bool,
    /// Half the arc from the center to each side edge, in radians. 0 is flat.
    pub curve: f32,
    /// 1 leaves the picture. Below 1 darkens it because this panel's menu is open.
    pub shade: f32,
    /// Straight alpha multiplier (`OPACITY_MIN..=1.0`).
    pub opacity: f32,
    /// Whether this panel stays visible during VR gameplay when Edit Mode is off.
    pub pinned: bool,
    /// True when room-anchored and not currently grabbed.
    #[allow(dead_code)]
    pub stationary: bool,
}

/// Lightweight descriptor of any live panel (primary or copy) for PC-composited VR overlays.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct VrPanelDescriptor {
    pub id: u64,
    pub source: StreamSourceId,
    pub pose: Pose,
    pub width_m: f32,
    pub height_m: f32,
    pub curve: f32,
    pub uv: [[f32; 4]; 2],
    pub opacity: f32,
    pub pinned: bool,
    pub in_view: bool,
    pub grabbed: bool,
    pub gaze_angle: Option<f32>,
    pub stream: Option<u8>,
}

/// What one shown source needs from its stream, over every panel showing it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceNeed {
    pub source: StreamSourceId,
    /// How wide the source looks from the head, in radians, scaled to the source's long side:
    /// the largest angle the long edge of one of its panels spans, times the source's long side
    /// over the source pixels along that edge. Flat panels keep their source's aspect, so that
    /// edge carries the long side. On a 3D panel it carries one view's, so one view gets the
    /// pixels the panel shows.
    pub span: f32,
    /// How the first 3D panel showing it splits it into views, across and down. [1, 1] if none.
    pub views: [u8; 2],
    /// Most frames per second a panel showing it asks for. `None` when one takes every frame.
    pub max_fps: Option<u16>,
    /// Least angle, in radians, from where the eyes look to one of its panels. 0 when the eyes
    /// are on one.
    pub gaze_angle: f32,
    /// One of its panels is within the view, widened by `VIEW_MARGIN_DEG`. True before the
    /// view is known.
    pub in_view: bool,
    /// With eye tracking, the radius the eyes see sharply on its smallest-looking panel, as a
    /// fraction of the source's long side. `None` without eye tracking: the head direction says
    /// little about where the eyes are.
    pub fovea: Option<f32>,
    /// The pixel density its nearest panel needs, as a fraction of what a panel under the gaze
    /// needs. 1 without eye tracking.
    pub density: f32,
}

/// The open menu's panel rectangle, and how tall one button row is.
#[derive(Clone, Copy, Debug)]
pub struct MenuFrame {
    pub pose: Pose,
    pub width_m: f32,
    pub height_m: f32,
    pub button_height_m: f32,
}

#[derive(Default)]
struct CursorOwnership {
    /// This hand's aim was on the picture last poll.
    was_on: [bool; 2],
    /// Poll when the ray moved onto the picture.
    entered_frame: [Option<u64>; 2],
    /// Poll when this hand last pressed the trigger on the picture.
    clicked_frame: [Option<u64>; 2],
    frame: u64,
    /// Last point sent to the desktop cursor, so a still ray does not repeat it.
    last_cursor: Option<(f32, f32, StreamSourceId)>,
}

impl CursorOwnership {
    fn record_click(&mut self, hand: usize) {
        self.clicked_frame[hand] = Some(self.frame.wrapping_add(1));
    }

    fn update_hits(&mut self, on: [bool; 2]) {
        self.frame = self.frame.wrapping_add(1);
        for hand in 0..2 {
            if on[hand] && !self.was_on[hand] {
                self.entered_frame[hand] = Some(self.frame);
            }
            self.was_on[hand] = on[hand];
        }
    }

    /// Both rays are on the picture. The hand that clicked last wins. Otherwise the hand that
    /// moved onto the picture last wins, and the right hand wins a tie.
    fn prefer_right_hand(&self) -> bool {
        match (self.clicked_frame[0], self.clicked_frame[1]) {
            (Some(left), Some(right)) => right >= left,
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (None, None) => match (self.entered_frame[0], self.entered_frame[1]) {
                (Some(left), Some(right)) => right >= left,
                (Some(_), None) => false,
                (None, Some(_)) | (None, None) => true,
            },
        }
    }

    fn emit_if_moved(&mut self, x: f32, y: f32, source: StreamSourceId) -> Option<DesktopCursor> {
        if self.last_cursor.is_some_and(|(px, py, previous)| {
            previous == source && (px - x).abs() < 1e-4 && (py - y).abs() < 1e-4
        }) {
            return None;
        }
        self.last_cursor = Some((x, y, source));
        Some(DesktopCursor { x, y, source })
    }
}

#[derive(Default)]
struct VideoBarState {
    /// The video panel each ray is on, from the latest pointer poll.
    rays: [Option<u64>; 2],
    /// The last video panel a ray was on, and when.
    seen: Option<(u64, Instant)>,
    /// Control under a ray on the shown bar, tagged with the panel id it belongs to.
    hover: Option<(u64, BarPart)>,
    /// Seeks owed to a thumbstick held sideways on a video panel, as `sweep_accum`. `None`
    /// while it is not, so the next tilt seeks at once.
    seek_accum: Option<f32>,
}

impl VideoBarState {
    fn on_menu_open(&mut self) {
        self.rays = [None; 2];
        self.hover = None;
        self.seek_accum = None;
    }

    fn on_panel_deleted(&mut self, id: u64) {
        for ray in &mut self.rays {
            if *ray == Some(id) {
                *ray = None;
            }
        }
        if self.seen.is_some_and(|(seen, _)| seen == id) {
            self.seen = None;
        }
        if self.hover.is_some_and(|(hovered, _)| hovered == id) {
            self.hover = None;
        }
    }

    fn remap_panel_id(&mut self, from: u64, to: u64) {
        for ray in &mut self.rays {
            if *ray == Some(from) {
                *ray = Some(to);
            }
        }
        if let Some((seen, _)) = &mut self.seen
            && *seen == from
        {
            *seen = to;
        }
        if let Some((hovered, _)) = &mut self.hover
            && *hovered == from
        {
            *hovered = to;
        }
    }

    fn is_hovered(&self, panel: u64, part: BarPart) -> bool {
        self.hover == Some((panel, part))
    }
}

struct CopyPanel {
    id: u64,
    state: PanelState,
}

/// What a ray is on in a setting row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowPart {
    Row,
    Minus,
    Plus,
}

#[derive(Clone, Copy, Default)]
enum HandInteraction {
    #[default]
    Idle,
    Keyboard,
    DesktopPress {
        x: f32,
        y: f32,
        right: bool,
        panel: u64,
    },
    DesktopDrag {
        x: f32,
        y: f32,
        right: bool,
        panel: u64,
    },
    VideoScrub(Scrub),
}

impl HandInteraction {
    fn is_panel_busy(self) -> bool {
        matches!(
            self,
            Self::DesktopPress { .. } | Self::DesktopDrag { .. } | Self::VideoScrub(_)
        )
    }

    fn is_desktop_click(self) -> bool {
        matches!(self, Self::DesktopPress { .. } | Self::DesktopDrag { .. })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GrabTarget {
    Panel(u64),
    Keyboard,
}

impl GrabTarget {
    fn panel_id(self) -> Option<u64> {
        match self {
            Self::Panel(id) => Some(id),
            Self::Keyboard => None,
        }
    }
}

#[derive(Clone, Copy)]
struct ActiveGrab {
    target: GrabTarget,
    kind: Grab,
}

#[derive(Clone, Copy)]
struct RayHit {
    u: f32,
    v: f32,
    point: Vec3,
    panel: u64,
    /// Distance along the aim ray. The nearer picture wins when two overlap.
    t: f32,
}

#[derive(Clone, Copy)]
enum Grab {
    One {
        hand: usize,
        offset: Pose,
    },
    Two {
        initial_left: Vec3,
        initial_right: Vec3,
        initial_pose: Pose,
        initial_width: f32,
        initial_height: f32,
    },
}

impl DesktopPanel {
    /// `aspect` is the captured picture's width divided by its height.
    pub fn new(aspect: f32) -> Self {
        let aspect = if aspect.is_finite() && aspect > 0.05 {
            aspect
        } else {
            1.0
        };
        Self {
            panels: WorkspacePanels::Unplaced {
                initial_aspect: aspect,
                source: StreamSourceId::Monitor(0),
            },
            grab: None,
            trigger_was_down: [false; 2],
            hands: [HandInteraction::Idle; 2],
            markers: [None; 2],
            cursor_ownership: CursorOwnership::default(),
            head: Pose {
                orientation: Quat::IDENTITY,
                position: Vec3::ZERO,
            },
            last_hands: [None, None],
            gaze: None,
            view_fov: None,
            menu: None,
            next_id: PANEL_ID + 1,
            aims: [None, None],
            sources: vec![DesktopSourceInfo {
                id: StreamSourceId::Monitor(0),
                name: "Desktop".to_string(),
                width: 16,
                height: 9,
            }],
            streams: Vec::new(),
            catalog_received: false,
            pending_selects: Vec::new(),
            pending_closes: Vec::new(),
            players: Vec::new(),
            pending_shows: Vec::new(),
            pending_players: Vec::new(),
            clock: Instant::now(),
            video_bar: VideoBarState::default(),
            keyboard: VirtualKeyboard::new(),
        }
    }

    /// Shows the keyboard in front of the head, below the eyes, or hides it.
    pub fn toggle_keyboard(&mut self) {
        self.keyboard.toggle(self.head);
    }

    #[cfg(test)]
    pub fn keyboard_view(&self) -> Option<KeyboardView> {
        self.keyboard_view_for_gen(None)
    }

    pub fn keyboard_view_for_gen(&self, painted_generation: Option<u64>) -> Option<KeyboardView> {
        if !self.keyboard.shown() {
            return None;
        }
        let (width_m, height_m) = self.keyboard.size();
        let visual_generation = self.keyboard.visual_generation();
        let quads = (painted_generation != Some(visual_generation)).then(|| self.keyboard.quads());
        Some(KeyboardView {
            pose: self.keyboard.pose(),
            width_m,
            height_m,
            visual_generation,
            quads,
        })
    }

    /// Keys pressed and released on the keyboard since the last call, in order.
    pub fn take_key_events(&mut self) -> Vec<DesktopKey> {
        self.keyboard.take_events()
    }

    /// Hands that pressed a key since the last call.
    pub fn take_key_haptics(&mut self) -> Vec<usize> {
        self.keyboard.take_haptics()
    }

    /// Every picture whose source a desktop stream carries, the original first, each on the
    /// surface the rays hit.
    pub fn panel_pictures(&self) -> Vec<PanelPicture> {
        let WorkspacePanels::Placed { primary, copies } = &self.panels else {
            return Vec::new();
        };
        let mut panels = Vec::with_capacity(1 + copies.len());
        panels.push((PANEL_ID, primary.pose, primary));
        for (order, copy) in copies.iter().enumerate() {
            // The same shift the ray uses, so the picture and the cursor stay on one surface.
            let pose = drawn_pose(copy.state.pose, (order + 1) as f32 * SURFACE_BIAS_M);
            panels.push((copy.id, pose, &copy.state));
        }
        let grabbed = self.grab.and_then(|g| g.target.panel_id());
        panels
            .into_iter()
            .filter_map(|(id, pose, state)| {
                let (source, width_m, height_m, auto_distance_m, look) = (
                    state.source,
                    state.width,
                    state.height,
                    state.auto_distance_m,
                    state.look,
                );
                let (stream, uv) = self.stream_region(source)?;
                let pose = Pose {
                    // OpenXR rejects a layer pose whose rotation is not unit length.
                    orientation: pose.orientation.normalize(),
                    position: pose.position,
                };
                let curve = curve_half_angle(self.resolved_curve_deg(
                    look,
                    source,
                    width_m,
                    height_m,
                    auto_distance_m,
                ));
                Some(PanelPicture {
                    id,
                    pose,
                    width_m,
                    height_m,
                    stream,
                    uv: look.stereo.eye_regions(uv),
                    color: look.color,
                    effect: look.effect(),
                    span: long_edge_span(self.head.position, pose, width_m, height_m, curve),
                    gaze_angle: self
                        .gaze
                        .map(|gaze| gaze_angle(gaze, pose, width_m, height_m, curve)),
                    in_view: self
                        .view_fov
                        .is_none_or(|fov| in_view(self.head, fov, pose, width_m, height_m, curve)),
                    curve,
                    shade: if self.menu_panel_id() == Some(id) {
                        0.58
                    } else {
                        1.0
                    },
                    opacity: look.opacity,
                    pinned: look.pinned,
                    stationary: look.attachment.is_room() && grabbed != Some(id),
                })
            })
            .collect()
    }

    /// Returns descriptors for all live panels (primary + copies), including panels whose source
    /// is currently PC-composited (not streamed to the headset).
    pub fn all_panel_descriptors(&self) -> Vec<VrPanelDescriptor> {
        let WorkspacePanels::Placed { primary, copies } = &self.panels else {
            return Vec::new();
        };
        let mut panels = Vec::with_capacity(1 + copies.len());
        panels.push((PANEL_ID, primary.pose, primary));
        for (order, copy) in copies.iter().enumerate() {
            let pose = drawn_pose(copy.state.pose, (order + 1) as f32 * SURFACE_BIAS_M);
            panels.push((copy.id, pose, &copy.state));
        }
        let grabbed = self.grab.and_then(|g| g.target.panel_id());
        panels
            .into_iter()
            .map(|(id, pose, state)| {
                let (source, width_m, height_m, auto_distance_m, look) = (
                    state.source,
                    state.width,
                    state.height,
                    state.auto_distance_m,
                    state.look,
                );
                let pose = Pose {
                    orientation: pose.orientation.normalize(),
                    position: pose.position,
                };
                let curve = curve_half_angle(self.resolved_curve_deg(
                    look,
                    source,
                    width_m,
                    height_m,
                    auto_distance_m,
                ));
                VrPanelDescriptor {
                    id,
                    source,
                    pose,
                    width_m,
                    height_m,
                    curve,
                    uv: look.stereo.eye_regions([0.0, 0.0, 1.0, 1.0]),
                    opacity: look.opacity,
                    pinned: look.pinned,
                    in_view: self
                        .view_fov
                        .is_none_or(|fov| in_view(self.head, fov, pose, width_m, height_m, curve)),
                    grabbed: grabbed == Some(id),
                    gaze_angle: self
                        .gaze
                        .map(|gaze| gaze_angle(gaze, pose, width_m, height_m, curve)),
                    stream: self.stream_region(source).map(|(stream, _)| stream),
                }
            })
            .collect()
    }

    /// Returns the live pose and dimensions of the currently grabbed panel (if any) for
    /// 270 Hz PC-composited drag updates without allocating a full descriptor list.
    pub fn grabbed_panel_pose(&self) -> Option<(u64, Pose, f32, f32, f32, f32)> {
        let id = self.grab?.target.panel_id()?;
        let WorkspacePanels::Placed { primary, copies } = &self.panels else {
            return None;
        };
        let (raw, state) = if id == PANEL_ID {
            (primary.pose, primary)
        } else {
            let (order, copy) = copies.iter().enumerate().find(|(_, c)| c.id == id)?;
            (
                drawn_pose(copy.state.pose, (order + 1) as f32 * SURFACE_BIAS_M),
                &copy.state,
            )
        };
        let pose = Pose {
            orientation: raw.orientation.normalize(),
            position: raw.position,
        };
        Some((
            id,
            pose,
            state.width,
            state.height,
            curve_half_angle(self.resolved_curve_deg(
                state.look,
                state.source,
                state.width,
                state.height,
                state.auto_distance_m,
            )),
            state.look.opacity,
        ))
    }

    /// What the PC can capture and which streams carry which sources. The first catalog tells
    /// the streamer each panel's choice. A later catalog only updates names and sizes, and
    /// sends a choice again when that source is gone. Re-sending every refresh was focusing
    /// each streamed window in turn on the real monitor.
    pub fn set_streams(&mut self, streams: DesktopStreams) {
        self.streams = streams.streams;
        if streams.sources.is_empty() {
            return;
        }
        let first = !self.catalog_received;
        if self.catalog_received && streams.sources == self.sources {
            return;
        }
        self.catalog_received = true;
        self.sources = streams.sources;
        let known: Vec<StreamSourceId> = self.sources.iter().map(|source| source.id).collect();
        let fallback = self.sources[0].id;
        // A deleted first picture keeps no choice on the PC until it is placed again.
        let mut to_note = Vec::with_capacity(self.panels.panel_count().max(1));
        let mut to_resize = Vec::with_capacity(self.panels.panel_count());
        match &mut self.panels {
            WorkspacePanels::Unplaced { source, .. } => {
                if !known.contains(source) {
                    info!("Desktop panel source {source:?} is gone; showing {fallback:?}");
                    *source = fallback;
                    to_note.push(PANEL_ID);
                } else if first {
                    to_note.push(PANEL_ID);
                }
            }
            WorkspacePanels::Placed { primary, copies } => {
                if !known.contains(&primary.source) {
                    info!(
                        "Desktop panel source {:?} is gone; showing {fallback:?}",
                        primary.source
                    );
                    primary.source = fallback;
                    to_note.push(PANEL_ID);
                } else if first {
                    to_note.push(PANEL_ID);
                }
                to_resize.push(PANEL_ID);
                for copy in copies.iter_mut() {
                    if !known.contains(&copy.state.source) {
                        info!(
                            "Desktop panel {} source {:?} is gone; showing {fallback:?}",
                            copy.id, copy.state.source
                        );
                        copy.state.source = fallback;
                        to_note.push(copy.id);
                    } else if first {
                        to_note.push(copy.id);
                    }
                    to_resize.push(copy.id);
                }
            }
            WorkspacePanels::Emptied => {}
        }
        for id in to_note {
            self.note_source(id);
        }
        let max_scroll = self.sources.len().saturating_sub(DROPDOWN_ROWS);
        if let Some(menu) = &mut self.menu
            && let MenuSubview::SourceDropdown { scroll, .. } = &mut menu.subview
        {
            *scroll = (*scroll).min(max_scroll);
        }
        for id in to_resize {
            self.apply_source_aspect(id);
        }
        self.apply_pending_shows();
    }

    /// Queues a `DesktopSelect` for every currently live panel (primary + copies) so a freshly
    /// connected desktop streamer or VR overlay sidecar knows all panel sources even when this
    /// workspace was persisted across Desktop <-> VR transitions.
    pub fn resync_panel_selections(&mut self) {
        let ids: Vec<u64> = match &self.panels {
            WorkspacePanels::Unplaced { .. } => vec![PANEL_ID],
            WorkspacePanels::Placed { copies, .. } => std::iter::once(PANEL_ID)
                .chain(copies.iter().map(|c| c.id))
                .collect(),
            WorkspacePanels::Emptied => Vec::new(),
        };
        for id in ids {
            self.note_source(id);
        }
    }

    pub fn take_selections(&mut self) -> Vec<DesktopSelect> {
        std::mem::take(&mut self.pending_selects)
    }

    /// Ids of panels deleted since the last call.
    pub fn take_closed_panels(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.pending_closes)
    }

    /// Controls pressed on video panels since the last call, in order.
    pub fn take_player_controls(&mut self) -> Vec<DesktopPlayerControl> {
        std::mem::take(&mut self.pending_players)
    }

    /// The PC opened `show.source` for a new panel to show in `show.layout`. It opens once the
    /// catalog lists the source, since its size sets the panel's shape.
    pub fn show_source(&mut self, show: DesktopShowSource) {
        self.pending_shows
            .retain(|pending| pending.source != show.source);
        self.pending_shows.push(show);
        self.apply_pending_shows();
    }

    /// Playback of every open video. It replaces what controls pressed since assumed.
    pub fn set_player_states(&mut self, states: Vec<DesktopPlayerState>) {
        self.players = states;
    }

    /// The time of this input poll. Control bars hide by it.
    pub fn set_clock(&mut self, now: Instant) {
        self.clock = now;
    }

    /// Aim rays for this input tick, left then right. A squeeze grabs the picture a ray is on.
    pub fn set_aims(&mut self, aims: [Option<Pose>; 2]) {
        self.aims = aims;
    }

    /// Index tips for this tick. A missing tip keeps that hand's aim pose.
    pub fn set_hand_tips(&mut self, tips: [Option<Vec3>; 2]) {
        self.keyboard.set_poke_tips(tips);
    }

    pub fn has_pinned_panels(&self) -> bool {
        match &self.panels {
            WorkspacePanels::Placed { primary, copies } => {
                primary.look.pinned || copies.iter().any(|c| c.state.look.pinned)
            }
            WorkspacePanels::Unplaced { .. } | WorkspacePanels::Emptied => false,
        }
    }

    pub fn head_pose(&self) -> Pose {
        self.head
    }

    pub fn keyboard_shown(&self) -> bool {
        self.keyboard.shown()
    }

    /// Spawns a new desktop panel in front of the user's head (or places the primary panel
    /// if the workspace is unplaced or emptied).
    pub fn spawn_new_panel(&mut self) {
        let base = upright_in_front(self.head, DISTANCE_M);
        let source = self
            .sources
            .first()
            .map_or(StreamSourceId::Monitor(0), |s| s.id);
        let aspect = self.known_source_aspect(source).unwrap_or(16.0 / 9.0);
        let width = (HEIGHT_M * aspect).clamp(MIN_WIDTH_M, MAX_WIDTH_M);
        let height = width / aspect;
        match &mut self.panels {
            WorkspacePanels::Unplaced { .. } | WorkspacePanels::Emptied => {
                self.panels = WorkspacePanels::Placed {
                    primary: PanelState {
                        pose: base,
                        width,
                        height,
                        auto_distance_m: DISTANCE_M,
                        source,
                        allow_rotation: false,
                        look: PanelLook::default(),
                    },
                    copies: Vec::new(),
                };
                self.note_source(PANEL_ID);
            }
            WorkspacePanels::Placed { copies, .. } => {
                let id = self.next_id;
                self.next_id = self.next_id.saturating_add(1);
                let step = (copies.len() + 1) as f32 * DISTANCE_M * DUPLICATE_FORWARD_FRACTION;
                let pose = drawn_pose(base, step.min(DISTANCE_M - MIN_DISTANCE_M));
                let auto_distance_m = (self.head.position - pose.position)
                    .length()
                    .clamp(MIN_DISTANCE_M, MAX_DISTANCE_M);
                copies.push(CopyPanel {
                    id,
                    state: PanelState {
                        pose,
                        width,
                        height,
                        auto_distance_m,
                        source,
                        allow_rotation: false,
                        look: PanelLook::default(),
                    },
                });
                self.note_source(PANEL_ID);
                self.note_source(id);
            }
        }
        info!("Desktop panel spawned from Quick Menu");
    }

    /// Updates poses for any anchored (`LeftHand`, `RightHand`, `Head`) panels not currently
    /// being grabbed. Safe to call even when VR Overlay Edit Mode is off so pinned wrist/head
    /// panels track smoothly during gameplay.
    pub fn update_anchors(&mut self, head: Pose, hands: [Option<Pose>; 2]) {
        self.head = head;
        self.last_hands = hands;
        let grabbed = self.grab.and_then(|g| g.target.panel_id());
        if let WorkspacePanels::Placed { primary, copies } = &mut self.panels {
            if grabbed != Some(PANEL_ID) {
                primary
                    .look
                    .attachment
                    .apply(&mut primary.pose, head, hands);
            }
            for copy in copies {
                if grabbed == Some(copy.id) {
                    continue;
                }
                copy.state
                    .look
                    .attachment
                    .apply(&mut copy.state.pose, head, hands);
            }
        }
    }

    /// `hands`, `squeeze`, and `stick` are left then right. Stick x is right and y is up.
    pub fn update(
        &mut self,
        head: Pose,
        hands: [Option<Pose>; 2],
        squeeze: [bool; 2],
        stick: [Vec2; 2],
        dt: f32,
    ) {
        self.head = head;
        self.last_hands = hands;
        if let WorkspacePanels::Unplaced {
            initial_aspect,
            source,
        } = self.panels
        {
            let aspect = if self.catalog_received {
                self.known_source_aspect(source).unwrap_or(initial_aspect)
            } else {
                initial_aspect
            };
            let width = (HEIGHT_M * aspect).clamp(MIN_WIDTH_M, MAX_WIDTH_M);
            let height = width / aspect;
            self.panels = WorkspacePanels::Placed {
                primary: PanelState {
                    pose: upright_in_front(head, DISTANCE_M),
                    width,
                    height,
                    auto_distance_m: DISTANCE_M,
                    source,
                    allow_rotation: false,
                    look: PanelLook::default(),
                },
                copies: Vec::new(),
            };
            info!(
                "Desktop panel ready. Squeeze to grab and turn it, thumbstick to move and size it, both hands to scale"
            );
        }
        if !self.pending_shows.is_empty() {
            self.apply_pending_shows();
        }

        let holding = [
            squeeze[0] && hands[0].is_some(),
            squeeze[1] && hands[1].is_some(),
        ];
        let same_grab = match &self.grab {
            Some(ActiveGrab {
                kind: Grab::One { hand, .. },
                ..
            }) => holding[*hand] && holding.iter().filter(|held| **held).count() == 1,
            Some(ActiveGrab {
                kind: Grab::Two { .. },
                ..
            }) => holding == [true, true],
            None => false,
        };
        if !same_grab {
            self.grab = self.grab_target(holding).and_then(|target| {
                self.begin_grab(target, hands, holding)
                    .map(|kind| ActiveGrab { target, kind })
            });
        }

        match self.grab {
            Some(ActiveGrab {
                target: grab_target,
                kind: Grab::One { hand, offset },
            }) => {
                let Some(hand_pose) = hands[hand] else {
                    return;
                };
                let mut target = hand_pose * offset;
                let stick = stick[hand];
                let scale_input = stick_curve(stick.x);
                if scale_input != 0.0 {
                    let (width, _) = self.grab_size(grab_target);
                    self.scale_grab_target(
                        grab_target,
                        width * (scale_input * STICK_SCALE_PER_SEC * dt).exp(),
                    );
                }
                let push_input = stick_curve(stick.y);
                if push_input != 0.0 {
                    target.position =
                        self.pushed(target.position, push_input * STICK_PUSH_PER_SEC * dt);
                    self.grab = Some(ActiveGrab {
                        target: grab_target,
                        kind: Grab::One {
                            hand,
                            offset: hand_pose.inverse() * target,
                        },
                    });
                }
                self.follow(grab_target, target, dt);
            }
            Some(ActiveGrab {
                target: grab_target,
                kind:
                    Grab::Two {
                        initial_left,
                        initial_right,
                        initial_pose,
                        initial_width,
                        initial_height,
                    },
            }) => {
                let (Some(left), Some(right)) = (hands[0], hands[1]) else {
                    return;
                };
                if let Some((target, width, height)) = two_hand_target(
                    left.position,
                    right.position,
                    initial_left,
                    initial_right,
                    initial_pose,
                    initial_width,
                    initial_height,
                ) {
                    self.set_grab_size(grab_target, width, height);
                    self.follow(grab_target, target, dt);
                }
            }
            None => {}
        }
        self.update_anchors(head, hands);
    }

    /// `aims`, `trigger`, and `thumb_on_buttons` are left then right. A click begins only on the
    /// frame the trigger goes down, and only when the aim ray hits the picture.
    /// The latest combined eye gaze, in stage space. A missing sample keeps the previous one.
    pub fn set_gaze(&mut self, gaze: Option<Pose>) {
        if let Some(gaze) = gaze {
            self.gaze = Some(gaze);
        }
    }

    /// The eyes' combined field of view, about the head pose `update` gets.
    pub fn set_view_fov(&mut self, fov: Fov) {
        self.view_fov = Some(fov);
    }

    fn menu_panel_id(&self) -> Option<u64> {
        self.menu.as_ref().map(|m| m.panel)
    }

    fn menu_subview(&self) -> MenuSubview {
        self.menu.as_ref().map_or(MenuSubview::Main, |m| m.subview)
    }

    fn menu_hover(&self) -> Option<MenuHover> {
        self.menu.as_ref().and_then(|m| m.hover)
    }

    /// The capture button. An open menu closes. Otherwise the menu opens on the picture the
    /// eyes are looking at. With every panel deleted, it places a new one in front of the head.
    pub fn toggle_menu(&mut self) {
        if self.menu.is_some() {
            self.close_menu();
            return;
        }
        match self.panels {
            WorkspacePanels::Emptied => {
                let source = self
                    .sources
                    .first()
                    .map_or(StreamSourceId::Monitor(0), |s| s.id);
                let initial_aspect = self.known_source_aspect(source).unwrap_or(16.0 / 9.0);
                self.panels = WorkspacePanels::Unplaced {
                    initial_aspect,
                    source,
                };
                self.note_source(PANEL_ID);
            }
            WorkspacePanels::Placed { .. } => {
                if let Some(hit) = self.raycast(self.gaze.unwrap_or(self.head)) {
                    self.menu = Some(OpenMenu::new(hit.panel));
                }
            }
            WorkspacePanels::Unplaced { .. } => {}
        }
    }

    /// The source of the nearest picture under the eye gaze, or under the head direction before
    /// eye tracking has produced a sample.
    pub fn looked_source(&self) -> Option<StreamSourceId> {
        if !self.panels.is_placed() {
            return None;
        }
        self.raycast(self.gaze.unwrap_or(self.head))
            .map(|hit| self.panel_source(hit.panel))
    }

    /// The stream holding the source under the gaze. A picture being watched is never blended,
    /// so a slow video looked at shows each frame as it arrives.
    pub fn looked_stream(&self) -> Option<u8> {
        self.stream_region(self.looked_source()?)
            .map(|(stream, _)| stream)
    }

    /// Where the eyes rest on a panel's source, with the radius they see sharply, for its
    /// encoder. `None` when they are away from every panel, and without eye tracking: the head
    /// direction says little about where within a panel the eyes are.
    ///
    /// A gaze ray that misses a panel's strict 1 mm border by less than `FOVEA_DEG` (for example
    /// from eye-tracker calibration droop when looking into the bottom-left/bottom-right corners,
    /// or while the sharp fovea still covers that corner) clamps to the nearest edge/corner
    /// instead of dropping to `None` and leaving that corner squeezed at peripheral resolution.
    pub fn gaze_focus(&self) -> Option<DesktopGaze> {
        if !self.panels.is_placed() {
            return None;
        }
        let gaze = self.gaze?;
        let hit = self.nearest_gaze_hit(gaze, FOVEA_DEG.to_radians())?;
        let (pose, width, height) = self.panel_geom(hit.panel)?;
        let span = long_edge_span(
            gaze.position,
            pose,
            width,
            height,
            self.panel_half_angle(hit.panel),
        );
        let stereo = self.panel_look(hit.panel).stereo;
        let source = self.panel_source(hit.panel);
        // The fovea as a fraction of the panel's long edge, then of the source's long side.
        let scale = self.long_side_scale(source, stereo, width, height);
        let (x, y) = stereo.to_source(hit.u, hit.v);
        Some(DesktopGaze {
            source,
            x,
            y,
            radius: (FOVEA_DEG.to_radians() / span.max(1e-3) / scale).min(1.0),
        })
    }

    /// What each shown source needs from its stream, over every panel showing it. Empty before
    /// the first panel is placed.
    pub fn source_needs(&self) -> Vec<SourceNeed> {
        let mut needs: Vec<SourceNeed> = Vec::new();
        let WorkspacePanels::Placed { primary, copies } = &self.panels else {
            return needs;
        };
        let gaze = self.gaze.unwrap_or(self.head);
        for state in std::iter::once(primary).chain(copies.iter().map(|copy| &copy.state)) {
            let (source, pose, width, height, auto_distance_m, look) = (
                state.source,
                state.pose,
                state.width,
                state.height,
                state.auto_distance_m,
                state.look,
            );
            let frame_limit = look.frame_limit;
            let views = look.stereo.views();
            let half = curve_half_angle(self.resolved_curve_deg(
                look,
                source,
                width,
                height,
                auto_distance_m,
            ));
            let span = long_edge_span(self.head.position, pose, width, height, half)
                * self.long_side_scale(source, look.stereo, width, height);
            let gaze_angle = gaze_angle(gaze, pose, width, height, half);
            let in_view = self
                .view_fov
                .is_none_or(|fov| in_view(self.head, fov, pose, width, height, half));
            // The panel that looks smallest needs the largest share of its picture sharp.
            let fovea = self
                .gaze
                .map(|_| (FOVEA_DEG.to_radians() / span.max(1e-3)).min(1.0));
            match needs.iter_mut().find(|need| need.source == source) {
                Some(need) => {
                    need.span = need.span.max(span);
                    if need.views == [1, 1] {
                        need.views = views;
                    }
                    // The fastest panel sets the rate. One without a limit lifts it.
                    need.max_fps = need.max_fps.zip(frame_limit).map(|(a, b)| a.max(b));
                    need.gaze_angle = need.gaze_angle.min(gaze_angle);
                    need.in_view |= in_view;
                    need.fovea = need.fovea.zip(fovea).map(|(a, b)| a.max(b));
                }
                None => needs.push(SourceNeed {
                    source,
                    span,
                    views,
                    max_fps: frame_limit,
                    gaze_angle,
                    in_view,
                    fovea,
                    density: 1.0,
                }),
            }
        }
        if self.gaze.is_some() {
            for need in &mut needs {
                need.density = peripheral_density(need.gaze_angle);
            }
        }
        needs
    }

    /// Where the eyes are looking: the nearest picture point under the gaze, or a point in front
    /// along it. The head direction stands in before eye tracking has produced a sample.
    pub fn gaze_target(&self) -> Vec3 {
        let gaze = self.gaze.unwrap_or(self.head);
        self.raycast(gaze)
            .map(|hit| hit.point)
            .unwrap_or_else(|| gaze.position + gaze.orientation * Vec3::NEG_Z * DISTANCE_M)
    }

    pub fn menu_open(&self) -> bool {
        self.menu.is_some()
    }

    /// The tight card rectangle for the open menu, or the panel rect for a video's control bar.
    pub fn menu_frame(&self) -> Option<MenuFrame> {
        if let Some((pose, _, _)) = self.menu_geom() {
            let (bw, bh) = self.button_size();
            let width_m = bw + bh * 0.90;
            let height_m = (self.menu_height_rows() + 0.45) * bh;
            return (bh > 0.0).then_some(MenuFrame {
                pose,
                width_m,
                height_m,
                button_height_m: bh,
            });
        }
        let id = self.shown_bar_panel()?;
        let (pose, width_m, height_m) = self.panel_geom(id)?;
        let bar = BarLayout::new(width_m, height_m, false);
        (bar.h > 0.0).then_some(MenuFrame {
            pose: self.surface_pose(id, pose),
            width_m,
            height_m,
            button_height_m: bar.h,
        })
    }

    /// A trigger press while the menu is open. The desktop does not see it. A press on a
    /// different picture closes the menu.
    pub fn note_panel_click(&mut self, panel: Option<u64>) -> bool {
        let Some(open) = self.menu_panel_id() else {
            return false;
        };
        if panel.is_some_and(|id| id != open) {
            self.close_menu();
        }
        true
    }

    pub fn menu_quads(&self) -> Vec<MenuQuad> {
        let Some((pose, _, _)) = self.menu_geom() else {
            return self
                .shown_bar_panel()
                .map_or_else(Vec::new, |id| self.bar_quads(id));
        };
        let (bw, bh) = self.button_size();
        let card_height = self.menu_height_rows() * bh;
        let top = card_height * 0.5;
        let mut quads = Vec::with_capacity(24 + self.visible_sources().len() * 3);
        // The panel itself is dimmed in-shader via `PanelPicture::shade`, so the menu quad only
        // covers the menu card itself (tight texture, zero full-panel transparent overdraw).
        // A quiet border and a solid surface keep text readable over any desktop.
        for (padding, depth, color) in [
            (0.10, 0.010, [0.0, 0.0, 0.0, 0.20]),
            (0.018, 0.012, [0.055, 0.075, 0.11, 1.0]),
            (0.0, 0.014, [0.008, 0.011, 0.019, 1.0]),
        ] {
            let mut card = self.quad(
                pose,
                0.0,
                0.0,
                bw * 0.5 + bh * (0.25 + padding),
                top + bh * padding,
                depth,
                color,
                false,
                [0.0, 1.0],
            );
            card.set_corner_radius(bh * (0.24 + padding));
            quads.push(card);
        }
        quads.push(self.labeled(
            pose,
            0.0,
            top - bh * 0.65,
            bw * 0.5,
            bh * 0.5,
            0.020,
            TITLE_LABEL,
        ));
        for (line, y, scale) in [
            (
                SOURCE_HEADER_LABEL,
                top - bh * (11.45 + self.section_height()),
                0.65,
            ),
            (HINT_LABEL, -top + bh * 0.55, 0.70),
        ] {
            let mut label = self.labeled(
                pose,
                -bw * (1.0 - scale) * 0.5,
                y,
                bw * scale * 0.5,
                bh * scale * 0.5,
                0.020,
                line,
            );
            label.color = MENU_MUTED;
            quads.push(label);
        }
        let menu_subview = self.menu_subview();
        let menu_hover = self.menu_hover();
        for index in 0..MENU_BUTTONS {
            let active = menu_hover == Some(MenuHover::Button(index))
                || (index == SOURCE_BUTTON && menu_subview.is_dropdown())
                || (index == COLOR_BUTTON && menu_subview.section() == Some(Section::Picture))
                || (index == EFFECT_BUTTON && menu_subview.section() == Some(Section::Effect));
            let color = match (index == DELETE_BUTTON, active) {
                (true, true) => MENU_DANGER_HOVER,
                (true, false) => MENU_DANGER,
                (false, true) => [0.032, 0.065, 0.125, 1.0],
                (false, false) => [0.018, 0.026, 0.040, 1.0],
            };
            let y = self.button_center_y(index);
            quads.push(self.quad(
                pose,
                0.0,
                y,
                bw * 0.5,
                bh * 0.5,
                0.016,
                color,
                false,
                [0.0, 1.0],
            ));
            // Leave the right-hand end free for the source chevron and the checkbox.
            let label_scale = if index == DUPLICATE_BUTTON || index == DELETE_BUTTON {
                1.0
            } else {
                0.90
            };
            let mut label = self.labeled(
                pose,
                -bw * (1.0 - label_scale) * 0.5,
                y,
                bw * label_scale * 0.5,
                bh * label_scale * 0.5,
                0.020,
                index,
            );
            if index == DELETE_BUTTON {
                label.color = MENU_DANGER_TEXT;
            }
            quads.push(label);
            if index == ROTATION_BUTTON || index == KEYBOARD_BUTTON || index == PIN_BUTTON {
                let x = bw * 0.5 - bh * 0.38;
                let half = bh * 0.16;
                let checked = if index == KEYBOARD_BUTTON {
                    self.keyboard.shown()
                } else if index == PIN_BUTTON {
                    self.menu_look().pinned
                } else {
                    self.menu_panel_id()
                        .is_some_and(|id| self.panel_allows_rotation(id))
                };
                let mut outer = self.quad(
                    pose,
                    x,
                    y,
                    half,
                    half,
                    0.021,
                    if checked { MENU_ACCENT } else { MENU_MUTED },
                    false,
                    [0.0, 1.0],
                );
                outer.set_corner_radius(half * 0.3);
                quads.push(outer);
                if checked {
                    let a = Vec2::new(x - half * 0.55, y);
                    let b = Vec2::new(x - half * 0.15, y - half * 0.4);
                    let c = Vec2::new(x + half * 0.6, y + half * 0.45);
                    for (from, to) in [(a, b), (b, c)] {
                        let mid = (from + to) * 0.5;
                        let span = to - from;
                        // Longer by the thickness so the two rounded ends overlap at the joint.
                        quads.push(self.stroke(
                            pose,
                            mid.x,
                            mid.y,
                            span.length() * 0.5 + bh * 0.014,
                            bh * 0.014,
                            span.y.atan2(span.x),
                            0.022,
                            MENU_TEXT,
                        ));
                    }
                } else {
                    let inner_half = half - bh * 0.022;
                    let mut inner = self.quad(
                        pose,
                        x,
                        y,
                        inner_half,
                        inner_half,
                        0.022,
                        color,
                        false,
                        [0.0, 1.0],
                    );
                    inner.set_corner_radius(inner_half * 0.3);
                    quads.push(inner);
                }
            }
        }
        self.push_curve_row(&mut quads, pose, bw, bh);
        let expanders = [
            (SOURCE_BUTTON, menu_subview.is_dropdown()),
            (
                COLOR_BUTTON,
                menu_subview.section() == Some(Section::Picture),
            ),
            (
                EFFECT_BUTTON,
                menu_subview.section() == Some(Section::Effect),
            ),
        ];
        for (button, open) in expanders {
            let direction = if open { -1.0 } else { 1.0 };
            for side in [-1.0, 1.0] {
                quads.push(self.stroke(
                    pose,
                    bw * 0.5 - bh * 0.38 + side * bh * 0.055,
                    self.button_center_y(button),
                    bh * 0.08,
                    bh * 0.014,
                    side * direction * std::f32::consts::FRAC_PI_4,
                    0.021,
                    MENU_MUTED,
                ));
            }
        }
        if let MenuSubview::SourceDropdown { scroll, .. } = menu_subview {
            for (row, source) in self.visible_sources().iter().enumerate() {
                let y = self.dropdown_row_y(row);
                let selected = self
                    .menu_panel_id()
                    .is_some_and(|id| self.panel_source(id) == source.id);
                let hovered = menu_hover == Some(MenuHover::Source(row));
                let color = match (selected, hovered) {
                    (_, true) => [0.032, 0.065, 0.125, 1.0],
                    (true, false) => [0.020, 0.050, 0.105, 1.0],
                    _ => [0.011, 0.016, 0.026, 1.0],
                };
                quads.push(self.quad(
                    pose,
                    0.0,
                    y,
                    bw * 0.5,
                    bh * 0.5,
                    0.016,
                    color,
                    false,
                    [0.0, 1.0],
                ));
                if selected {
                    quads.push(self.quad(
                        pose,
                        -bw * 0.5 + bh * 0.045,
                        y,
                        bh * 0.018,
                        bh * 0.22,
                        0.019,
                        MENU_ACCENT,
                        false,
                        [0.0, 1.0],
                    ));
                }
                let mut label = self.labeled(
                    pose,
                    0.0,
                    y,
                    bw * 0.5,
                    bh * 0.5,
                    0.020,
                    ROW_LABEL_START + row,
                );
                if selected {
                    label.color = MENU_ACCENT;
                }
                quads.push(label);
            }
            if self.sources.len() > DROPDOWN_ROWS {
                let rows = self.visible_sources().len() as f32;
                let track_height = (rows * 1.1 - 0.1) * bh;
                let track_top = self.dropdown_row_y(0) + bh * 0.5;
                let thumb_height = track_height * rows / self.sources.len() as f32;
                let progress = scroll as f32 / (self.sources.len() - DROPDOWN_ROWS) as f32;
                quads.push(self.quad(
                    pose,
                    bw * 0.5 + bh * 0.12,
                    track_top - thumb_height * 0.5 - progress * (track_height - thumb_height),
                    bh * 0.025,
                    thumb_height * 0.5,
                    0.020,
                    MENU_MUTED,
                    false,
                    [0.0, 1.0],
                ));
            }
        }
        if let MenuSubview::Settings(section) = menu_subview {
            let rows = self.section_rows(section);
            for row in 0..rows {
                let y = self.row_y(row);
                let hovered =
                    matches!(menu_hover, Some(MenuHover::Row(hovered, _)) if hovered == row);
                let fill = if hovered {
                    [0.032, 0.065, 0.125, 1.0]
                } else {
                    [0.011, 0.016, 0.026, 1.0]
                };
                quads.push(self.quad(
                    pose,
                    0.0,
                    y,
                    bw * 0.5,
                    bh * 0.5,
                    0.016,
                    fill,
                    false,
                    [0.0, 1.0],
                ));
                let mut label = self.labeled(
                    pose,
                    0.0,
                    y,
                    bw * 0.5,
                    bh * 0.5,
                    0.020,
                    ROW_LABEL_START + row,
                );
                if row + 1 == rows {
                    quads.push(label);
                    continue;
                }
                // A value off its default reads in the accent color.
                if self.row_changed(section, row) {
                    label.color = MENU_ACCENT;
                }
                quads.push(label);
                // The text is left-aligned, so the keys sit over the free right-hand end.
                for part in [RowPart::Minus, RowPart::Plus] {
                    let x = self.key_x(part);
                    let half = bh * 0.34;
                    let hot = menu_hover == Some(MenuHover::Row(row, part));
                    let key_fill = if hot {
                        [0.060, 0.110, 0.200, 1.0]
                    } else {
                        [0.030, 0.045, 0.070, 1.0]
                    };
                    let mut key =
                        self.quad(pose, x, y, half, half, 0.021, key_fill, false, [0.0, 1.0]);
                    key.set_corner_radius(half * 0.3);
                    quads.push(key);
                    quads.push(self.stroke(
                        pose,
                        x,
                        y,
                        bh * 0.13,
                        bh * 0.016,
                        0.0,
                        0.022,
                        MENU_TEXT,
                    ));
                    if part == RowPart::Plus {
                        quads.push(self.stroke(
                            pose,
                            x,
                            y,
                            bh * 0.13,
                            bh * 0.016,
                            std::f32::consts::FRAC_PI_2,
                            0.022,
                            MENU_TEXT,
                        ));
                    }
                }
            }
        }
        quads
    }

    pub fn menu_labels(&self) -> Vec<String> {
        if !self.menu_open() {
            return self
                .shown_bar_panel()
                .map_or_else(Vec::new, |id| self.bar_labels(id));
        }
        let mut labels = Vec::with_capacity(ROW_LABEL_START + self.open_rows());
        labels.extend([
            "Duplicate panel".to_string(),
            "Delete panel".to_string(),
            "Allow rotation".to_string(),
            "Picture".to_string(),
            "Effect".to_string(),
            self.menu_source_name(),
            "Keyboard".to_string(),
            "Pin in VR".to_string(),
            format!("Anchor  {}", self.menu_look().attachment.name()),
            "Panel options".to_string(),
            "SOURCE".to_string(),
            match self.menu_subview() {
                MenuSubview::SourceDropdown { scroll, .. }
                    if self.sources.len() > DROPDOWN_ROWS =>
                {
                    format!(
                        "{}–{} of {}  ·  Thumbstick to scroll",
                        scroll + 1,
                        scroll + self.visible_sources().len(),
                        self.sources.len()
                    )
                }
                MenuSubview::Settings(_) => "Thumbstick on a row to sweep it".to_string(),
                _ => "Capture button to close".to_string(),
            },
        ]);
        labels.push(self.curve_label());
        match self.menu_subview() {
            MenuSubview::Settings(section) => {
                let rows = self.section_rows(section);
                labels.extend((0..rows).map(|row| self.row_label(section, row)));
            }
            MenuSubview::SourceDropdown { .. } => {
                labels.extend(
                    self.visible_sources()
                        .iter()
                        .map(|source| source.name.clone()),
                );
            }
            MenuSubview::Main => {}
        }
        labels
    }

    fn duplicate_open_panel(&mut self) {
        let Some((pose, width, height)) = self.menu_geom() else {
            return;
        };
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let menu_id = self.menu_panel_id().unwrap_or(PANEL_ID);
        let source = self.panel_source(menu_id);
        let allow_rotation = self.panel_allows_rotation(menu_id);
        let mut look = self.panel_look(menu_id);
        look.attachment = PanelAttachment::Room;
        let copy_width = (width * DUPLICATE_SCALE).max(MIN_WIDTH_M.min(width));
        let forward = (self.head.position - pose.position).length() * DUPLICATE_FORWARD_FRACTION;
        let copy_pose = drawn_pose(pose, forward);
        let auto_distance_m = (self.head.position - copy_pose.position)
            .length()
            .clamp(MIN_DISTANCE_M, MAX_DISTANCE_M);
        let WorkspacePanels::Placed { copies, .. } = &mut self.panels else {
            return;
        };
        copies.push(CopyPanel {
            id,
            state: PanelState {
                pose: copy_pose,
                width: copy_width,
                height: height * copy_width / width,
                auto_distance_m,
                source,
                allow_rotation,
                look,
            },
        });
        self.note_source(menu_id);
        self.note_source(id);
        self.close_menu();
        info!("Desktop panel duplicated");
    }

    /// Removes the panel the menu is open on. When the first picture goes, the first copy takes
    /// its place. Deleting the last panel leaves the room empty until the capture button places
    /// one again.
    fn delete_open_panel(&mut self) {
        let Some(id) = self.menu_panel_id() else {
            return;
        };
        self.close_menu();
        self.delete_panel(id);
        info!("Desktop panel deleted");
    }

    fn delete_panel(&mut self, id: u64) {
        // A grab on another panel picks itself up again on the next update.
        self.grab = None;
        self.pending_selects.retain(|select| select.panel != id);
        self.video_bar.on_panel_deleted(id);
        let WorkspacePanels::Placed { primary, copies } = &mut self.panels else {
            return;
        };
        if id != PANEL_ID {
            copies.retain(|copy| copy.id != id);
            self.pending_closes.push(id);
        } else if copies.is_empty() {
            self.panels = WorkspacePanels::Emptied;
            self.pending_closes.push(PANEL_ID);
        } else {
            let copy = copies.remove(0);
            *primary = copy.state;
            for hand in &mut self.hands {
                match hand {
                    HandInteraction::DesktopPress { panel, .. }
                    | HandInteraction::DesktopDrag { panel, .. }
                        if *panel == copy.id =>
                    {
                        *panel = PANEL_ID;
                    }
                    HandInteraction::VideoScrub(scrub) if scrub.panel == copy.id => {
                        scrub.panel = PANEL_ID;
                    }
                    _ => {}
                }
            }
            self.video_bar.remap_panel_id(copy.id, PANEL_ID);
            self.pending_selects
                .retain(|select| select.panel != copy.id);
            self.pending_closes.push(copy.id);
            self.note_source(PANEL_ID);
        }
    }

    /// Opens a panel for every video in `pending_shows` that the catalog now lists, once the
    /// first panel is placed so `head` is in the room.
    fn apply_pending_shows(&mut self) {
        if self.panels.is_unplaced() || !self.catalog_received || self.pending_shows.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        let mut waiting = Vec::new();
        for show in std::mem::take(&mut self.pending_shows) {
            if self.sources.iter().any(|info| info.id == show.source) {
                ready.push(show);
            } else {
                waiting.push(show);
            }
        }
        self.pending_shows = waiting;
        for show in ready {
            let stereo = StereoMode::from(show.layout);
            let look = PanelLook {
                stereo,
                ..PanelLook::default()
            };
            let source_aspect = self.known_source_aspect(show.source).unwrap_or(16.0 / 9.0);
            let aspect = stereo.panel_aspect(source_aspect);
            let width = (HEIGHT_M * aspect).clamp(MIN_WIDTH_M, MAX_WIDTH_M);
            let height = width / aspect;
            let base = upright_in_front(self.head, DISTANCE_M);
            match &mut self.panels {
                WorkspacePanels::Emptied | WorkspacePanels::Unplaced { .. } => {
                    self.panels = WorkspacePanels::Placed {
                        primary: PanelState {
                            pose: base,
                            width,
                            height,
                            auto_distance_m: DISTANCE_M,
                            source: show.source,
                            allow_rotation: false,
                            look,
                        },
                        copies: Vec::new(),
                    };
                    self.note_source(PANEL_ID);
                }
                WorkspacePanels::Placed { copies, .. } => {
                    let id = self.next_id;
                    self.next_id = self.next_id.saturating_add(1);
                    let step = (copies.len() + 1) as f32 * DISTANCE_M * DUPLICATE_FORWARD_FRACTION;
                    let pose = drawn_pose(base, step.min(DISTANCE_M - MIN_DISTANCE_M));
                    let auto_distance_m = (self.head.position - pose.position)
                        .length()
                        .clamp(MIN_DISTANCE_M, MAX_DISTANCE_M);
                    copies.push(CopyPanel {
                        id,
                        state: PanelState {
                            pose,
                            width,
                            height,
                            auto_distance_m,
                            source: show.source,
                            allow_rotation: false,
                            look,
                        },
                    });
                    self.note_source(id);
                }
            }
            info!(
                "Desktop video panel opened for {:?} ({:?})",
                show.source, stereo
            );
        }
    }

    fn is_video_panel(&self, id: u64) -> bool {
        self.panel_geom(id).is_some() && matches!(self.panel_source(id), StreamSourceId::Video(_))
    }

    fn player_state(&self, source: StreamSourceId) -> DesktopPlayerState {
        self.players
            .iter()
            .find(|state| state.source == source)
            .copied()
            .unwrap_or_else(|| unknown_player(source))
    }

    fn player_state_mut(&mut self, source: StreamSourceId) -> &mut DesktopPlayerState {
        if let Some(index) = self.players.iter().position(|state| state.source == source) {
            return &mut self.players[index];
        }
        self.players.push(unknown_player(source));
        self.players.last_mut().unwrap()
    }

    fn send_player(&mut self, source: StreamSourceId, command: DesktopPlayerCommand) {
        self.pending_players
            .push(DesktopPlayerControl { source, command });
    }

    /// Which video panel's control bar is shown when the menu is closed: a scrubbed one, else one
    /// under a ray, else one a ray just left, else one that is paused or ended.
    fn shown_bar_panel(&self) -> Option<u64> {
        if self.menu_open() || !self.panels.is_placed() {
            return None;
        }
        if let Some(id) = self
            .hands
            .iter()
            .filter_map(|hand| match *hand {
                HandInteraction::VideoScrub(scrub) => Some(scrub.panel),
                _ => None,
            })
            .find(|id| self.is_video_panel(*id))
        {
            return Some(id);
        }
        let rays = match self
            .video_bar
            .rays
            .map(|ray| ray.filter(|id| self.is_video_panel(*id)))
        {
            [Some(left), Some(right)] => Some(if self.prefer_right_hand() {
                right
            } else {
                left
            }),
            [Some(id), None] | [None, Some(id)] => Some(id),
            [None, None] => None,
        };
        if rays.is_some() {
            return rays;
        }
        if let Some((id, since)) = self.video_bar.seen
            && self.is_video_panel(id)
            && self.clock.saturating_duration_since(since) < BAR_LINGER
        {
            return Some(id);
        }
        std::iter::once(PANEL_ID)
            .chain(self.panels.copies_slice().iter().map(|copy| copy.id))
            .find(|id| {
                if !self.is_video_panel(*id) {
                    return false;
                }
                let state = self.player_state(self.panel_source(*id));
                state.playback != DesktopPlaybackState::Playing
            })
    }

    fn bar_display_state(&self, id: u64) -> (DesktopPlayerState, f64, bool) {
        let state = self.player_state(self.panel_source(id));
        let shown = self
            .hands
            .iter()
            .filter_map(|hand| match *hand {
                HandInteraction::VideoScrub(scrub) => Some(scrub),
                _ => None,
            })
            .find(|scrub| scrub.panel == id)
            .filter(|_| state.duration > 0.0)
            .map_or(state.position, |scrub| {
                f64::from(scrub.fraction) * state.duration
            });
        let hours = state.duration >= 3600.0 || shown >= 3600.0;
        (state, shown, hours)
    }

    fn bar_labels(&self, id: u64) -> Vec<String> {
        let (state, shown, hours) = self.bar_display_state(id);
        let time = if state.duration > 0.0 {
            format!(
                "{} / {}",
                format_time(shown, hours),
                format_time(state.duration, hours)
            )
        } else {
            format_time(shown, hours)
        };
        let volume = format!("{}%", (state.volume.clamp(0.0, 1.0) * 100.0).round() as u32);
        let mut labels = Vec::with_capacity(BAR_LABELS);
        labels.push(time);
        labels.push(volume);
        labels
    }

    fn bar_label_quad(
        &self,
        pose: Pose,
        start_x: f32,
        y: f32,
        line_height: f32,
        line: usize,
        color: [f32; 4],
    ) -> MenuQuad {
        let count = BAR_LABELS as f32;
        let span = [line as f32 / count, (line as f32 + 1.0) / count];
        let center_x = start_x + line_height * (LABEL_ASPECT * 0.5 - LABEL_INSET);
        self.quad(
            pose,
            center_x,
            y,
            line_height * LABEL_ASPECT * 0.5,
            line_height * 0.5,
            0.020,
            color,
            true,
            span,
        )
    }

    fn bar_quads(&self, id: u64) -> Vec<MenuQuad> {
        let Some((panel_pose, width, height)) = self.panel_geom(id) else {
            return Vec::new();
        };
        let pose = self.surface_pose(id, panel_pose);
        let (state, shown, hours) = self.bar_display_state(id);
        let bar = BarLayout::new(width, height, hours);
        let (h, y) = (bar.h, bar.y);
        let bar_cx = (bar.left + bar.right) * 0.5;
        let bar_hw = (bar.right - bar.left) * 0.5;
        let mut quads = Vec::with_capacity(28);

        for (pad, depth, color) in [
            (h * 0.03, 0.012, [0.055, 0.075, 0.11, 0.96]),
            (0.0, 0.014, [0.008, 0.011, 0.019, 0.92]),
        ] {
            let mut pill = self.quad(
                pose,
                bar_cx,
                y,
                bar_hw + pad,
                h * 0.5 + pad,
                depth,
                color,
                false,
                [0.0, 1.0],
            );
            pill.set_corner_radius(h * 0.28 + pad);
            quads.push(pill);
        }

        let key_half = h * 0.38;
        for (part, cx, danger) in [
            (BarPart::Play, bar.play_x, false),
            (BarPart::VolumeDown, bar.volume_down_x, false),
            (BarPart::VolumeUp, bar.volume_up_x, false),
            (BarPart::Close, bar.close_x, true),
        ] {
            let hovered = self.video_bar.is_hovered(id, part);
            let fill = match (danger, hovered) {
                (true, true) => MENU_DANGER_HOVER,
                (true, false) => MENU_DANGER,
                (false, true) => [0.032, 0.065, 0.125, 1.0],
                (false, false) => [0.018, 0.026, 0.040, 1.0],
            };
            quads.push(self.quad(
                pose,
                cx,
                y,
                key_half,
                key_half,
                0.016,
                fill,
                false,
                [0.0, 1.0],
            ));
        }

        // Play, pause, or replay glyph on the first key.
        let stroke_w = h * 0.024;
        if state.playback == DesktopPlaybackState::Ended {
            let r = h * 0.16;
            let pts = [
                Vec2::new(bar.play_x - r, y + r * 0.5),
                Vec2::new(bar.play_x + r, y + r * 0.5),
                Vec2::new(bar.play_x + r, y - r * 0.7),
                Vec2::new(bar.play_x - r, y - r * 0.7),
            ];
            for (from, to) in [(pts[0], pts[1]), (pts[1], pts[2]), (pts[2], pts[3])] {
                let mid = (from + to) * 0.5;
                let span = to - from;
                quads.push(self.stroke(
                    pose,
                    mid.x,
                    mid.y,
                    span.length() * 0.5 + stroke_w,
                    stroke_w,
                    span.y.atan2(span.x),
                    0.020,
                    MENU_ACCENT,
                ));
            }
            for side in [-1.0f32, 1.0] {
                quads.push(self.stroke(
                    pose,
                    pts[0].x + h * 0.05,
                    pts[0].y + side * h * 0.045,
                    h * 0.075,
                    stroke_w,
                    -side * std::f32::consts::FRAC_PI_4,
                    0.021,
                    MENU_ACCENT,
                ));
            }
        } else if state.playback == DesktopPlaybackState::Playing {
            for side in [-1.0f32, 1.0] {
                quads.push(self.quad(
                    pose,
                    bar.play_x + side * h * 0.085,
                    y,
                    h * 0.036,
                    h * 0.16,
                    0.020,
                    MENU_TEXT,
                    false,
                    [0.0, 1.0],
                ));
            }
        } else {
            let a = Vec2::new(bar.play_x - h * 0.10, y + h * 0.16);
            let b = Vec2::new(bar.play_x - h * 0.10, y - h * 0.16);
            let c = Vec2::new(bar.play_x + h * 0.15, y);
            for (from, to) in [(a, b), (b, c), (c, a)] {
                let mid = (from + to) * 0.5;
                let span = to - from;
                quads.push(self.stroke(
                    pose,
                    mid.x,
                    mid.y,
                    span.length() * 0.5 + stroke_w,
                    stroke_w,
                    span.y.atan2(span.x),
                    0.020,
                    MENU_TEXT,
                ));
            }
        }

        // Volume − / + and close ×.
        quads.push(self.stroke(
            pose,
            bar.volume_down_x,
            y,
            h * 0.13,
            stroke_w,
            0.0,
            0.020,
            MENU_TEXT,
        ));
        for angle in [0.0, std::f32::consts::FRAC_PI_2] {
            quads.push(self.stroke(
                pose,
                bar.volume_up_x,
                y,
                h * 0.13,
                stroke_w,
                angle,
                0.020,
                MENU_TEXT,
            ));
        }
        for side in [-1.0f32, 1.0] {
            quads.push(self.stroke(
                pose,
                bar.close_x,
                y,
                h * 0.15,
                stroke_w,
                side * std::f32::consts::FRAC_PI_4,
                0.020,
                MENU_DANGER_TEXT,
            ));
        }

        let line_h = h * 0.62;
        quads.push(self.bar_label_quad(pose, bar.time_x, y, line_h, BAR_TIME_LABEL, MENU_TEXT));
        quads.push(self.bar_label_quad(
            pose,
            bar.volume_x,
            y,
            line_h,
            BAR_VOLUME_LABEL,
            MENU_MUTED,
        ));

        if bar.scrub_right > bar.scrub_left + h * 0.2 {
            let active = self.video_bar.is_hovered(id, BarPart::Scrub)
                || self
                    .hands
                    .iter()
                    .any(|h| matches!(h, HandInteraction::VideoScrub(scrub) if scrub.panel == id));
            let track_hh = if active { h * 0.075 } else { h * 0.05 };
            let track_cx = (bar.scrub_left + bar.scrub_right) * 0.5;
            let track_hw = (bar.scrub_right - bar.scrub_left) * 0.5;
            let mut track = self.quad(
                pose,
                track_cx,
                y,
                track_hw,
                track_hh,
                0.016,
                [0.04, 0.06, 0.10, 1.0],
                false,
                [0.0, 1.0],
            );
            track.set_corner_radius(track_hh);
            quads.push(track);

            let fraction = self
                .hands
                .iter()
                .filter_map(|hand| match *hand {
                    HandInteraction::VideoScrub(scrub) => Some(scrub),
                    _ => None,
                })
                .find(|scrub| scrub.panel == id)
                .map(|scrub| scrub.fraction)
                .unwrap_or_else(|| {
                    if state.duration > 0.0 {
                        (shown / state.duration).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    }
                });
            let knob_x = bar.scrub_x(fraction);
            if knob_x > bar.scrub_left + 0.001 {
                let fill_hw = (knob_x - bar.scrub_left) * 0.5;
                let mut fill = self.quad(
                    pose,
                    bar.scrub_left + fill_hw,
                    y,
                    fill_hw,
                    track_hh,
                    0.018,
                    MENU_ACCENT,
                    false,
                    [0.0, 1.0],
                );
                fill.set_corner_radius(track_hh);
                quads.push(fill);
            }
            let knob_r = if active { h * 0.15 } else { h * 0.11 };
            let mut knob = self.quad(
                pose,
                knob_x,
                y,
                knob_r,
                knob_r,
                0.020,
                MENU_TEXT,
                false,
                [0.0, 1.0],
            );
            knob.set_corner_radius(knob_r);
            quads.push(knob);
        }

        quads
    }

    /// Where `aim` meets panel `id`'s plane horizontally, even past the panel's edges, so a scrub
    /// drag that runs off the bar still reaches the ends of the track.
    fn panel_plane_x(&self, id: u64, aim: Pose) -> Option<f32> {
        let (pose, _, _) = self.panel_geom(id)?;
        let pose = self.surface_pose(id, pose);
        let normal = pose.orientation * Vec3::Z;
        let direction = aim.orientation * Vec3::NEG_Z;
        let denom = direction.dot(normal);
        if denom.abs() <= 1e-4 {
            return None;
        }
        let t = (pose.position - aim.position).dot(normal) / denom;
        (t > 0.0)
            .then(|| (aim.position + direction * t - pose.position).dot(pose.orientation * Vec3::X))
    }

    fn handle_video_pointer(
        &mut self,
        hand: usize,
        aim: Option<Pose>,
        cast: Option<&RayHit>,
        down: bool,
        rising: bool,
    ) {
        if let HandInteraction::VideoScrub(mut scrub) = self.hands[hand] {
            if !self.is_video_panel(scrub.panel) {
                self.hands[hand] = HandInteraction::Idle;
                return;
            }
            let (width, height) = self.panel_size(scrub.panel);
            let (_, _, hours) = self.bar_display_state(scrub.panel);
            let bar = BarLayout::new(width, height, hours);
            if let Some(x) = aim.and_then(|aim| self.panel_plane_x(scrub.panel, aim)) {
                scrub.fraction = bar.scrub_fraction(x);
            }
            let duration = self.player_state(scrub.source).duration;
            if !down {
                self.hands[hand] = HandInteraction::Idle;
                if duration > 0.0 {
                    let target = f64::from(scrub.fraction) * duration;
                    self.send_player(scrub.source, DesktopPlayerCommand::Seek(target));
                    let stored = self.player_state_mut(scrub.source);
                    stored.position = target;
                    if stored.playback == DesktopPlaybackState::Ended {
                        stored.playback = DesktopPlaybackState::Paused;
                    }
                }
                return;
            }
            self.video_bar.seen = Some((scrub.panel, self.clock));
            self.video_bar.hover = Some((scrub.panel, BarPart::Scrub));
            let due = scrub.sent.is_none_or(|(last, at)| {
                (scrub.fraction - last).abs() > 0.002
                    && self.clock.saturating_duration_since(at) >= SCRUB_SEND_INTERVAL
            });
            if duration > 0.0 && due {
                let target = f64::from(scrub.fraction) * duration;
                self.send_player(scrub.source, DesktopPlayerCommand::Seek(target));
                let stored = self.player_state_mut(scrub.source);
                stored.position = target;
                if stored.playback == DesktopPlaybackState::Ended {
                    stored.playback = DesktopPlaybackState::Paused;
                }
                scrub.sent = Some((scrub.fraction, self.clock));
            }
            self.hands[hand] = HandInteraction::VideoScrub(scrub);
            return;
        }

        let Some(cast) = cast else {
            return;
        };
        let id = cast.panel;
        let (width, height) = self.panel_size(id);
        let (_, _, hours) = self.bar_display_state(id);
        let bar = BarLayout::new(width, height, hours);
        let x = (cast.u - 0.5) * width;
        let y = (0.5 - cast.v) * height;
        let part = (self.shown_bar_panel() == Some(id))
            .then(|| bar.part_at(x, y))
            .flatten();
        if let Some(part) = part {
            self.video_bar.hover = Some((id, part));
        }
        if !rising {
            return;
        }
        let source = self.panel_source(id);
        match part {
            Some(BarPart::Play) | None => {
                let state = self.player_state(source);
                match state.playback {
                    DesktopPlaybackState::Ended => {
                        self.send_player(source, DesktopPlayerCommand::Seek(0.0));
                        self.send_player(source, DesktopPlayerCommand::Play);
                        let stored = self.player_state_mut(source);
                        stored.position = 0.0;
                        stored.playback = DesktopPlaybackState::Playing;
                    }
                    DesktopPlaybackState::Playing => {
                        self.send_player(source, DesktopPlayerCommand::Pause);
                        self.player_state_mut(source).playback = DesktopPlaybackState::Paused;
                    }
                    DesktopPlaybackState::Paused => {
                        self.send_player(source, DesktopPlayerCommand::Play);
                        self.player_state_mut(source).playback = DesktopPlaybackState::Playing;
                    }
                }
            }
            Some(BarPart::Scrub) => {
                let fraction = bar.scrub_fraction(x);
                let duration = self.player_state(source).duration;
                let sent = (duration > 0.0).then(|| {
                    let target = f64::from(fraction) * duration;
                    self.send_player(source, DesktopPlayerCommand::Seek(target));
                    let stored = self.player_state_mut(source);
                    stored.position = target;
                    if stored.playback == DesktopPlaybackState::Ended {
                        stored.playback = DesktopPlaybackState::Paused;
                    }
                    (fraction, self.clock)
                });
                self.hands[hand] = HandInteraction::VideoScrub(Scrub {
                    panel: id,
                    source,
                    fraction,
                    sent,
                });
            }
            Some(BarPart::VolumeDown | BarPart::VolumeUp) => {
                let delta = if part == Some(BarPart::VolumeUp) {
                    VOLUME_STEP
                } else {
                    -VOLUME_STEP
                };
                let current = self.player_state(source).volume;
                let next = ((current + delta) * 10.0).round().clamp(0.0, 10.0) / 10.0;
                self.send_player(source, DesktopPlayerCommand::Volume(next));
                self.player_state_mut(source).volume = next;
            }
            Some(BarPart::Close) => {
                self.send_player(source, DesktopPlayerCommand::Close);
                self.players.retain(|player| player.source != source);
                self.delete_panel(id);
            }
            Some(BarPart::Bar) => {}
        }
    }

    pub fn close_menu(&mut self) {
        self.menu = None;
    }

    /// The checkbox on the open menu. Unchecking it levels the panel at once.
    fn toggle_rotation(&mut self) {
        let Some(id) = self.menu_panel_id() else {
            return;
        };
        let allow = !self.panel_allows_rotation(id);
        if let Some(panel) = self.panels.panel_mut(id) {
            panel.allow_rotation = allow;
        }
        self.set_panel_pose(id, self.panel_pose(id));
        info!(
            "Desktop panel rotation {}",
            if allow { "allowed" } else { "locked level" }
        );
    }

    fn toggle_pin(&mut self) {
        let Some(id) = self.menu_panel_id() else {
            return;
        };
        let Some(look) = self.panel_look_mut(id) else {
            return;
        };
        look.pinned = !look.pinned;
        let pinned = look.pinned;
        info!(
            "Desktop panel {id} {}",
            if pinned { "pinned in VR" } else { "unpinned" }
        );
    }

    fn refresh_anchor_offset(&mut self, id: u64) {
        let panel_pose = self.panel_pose(id);
        let head = self.head;
        let hands = self.last_hands;
        if let Some(look) = self.panel_look_mut(id) {
            look.attachment.refresh(panel_pose, head, hands);
        }
    }

    fn cycle_anchor(&mut self) {
        let Some(id) = self.menu_panel_id() else {
            return;
        };
        let next = self.panel_look(id).attachment.next_space();
        if let Some(look) = self.panel_look_mut(id) {
            look.attachment = next;
        }
        self.refresh_anchor_offset(id);
        info!("Desktop panel {id} anchor: {}", next.name());
    }

    fn panel_allows_rotation(&self, id: u64) -> bool {
        self.panels
            .panel(id)
            .is_some_and(|panel| panel.allow_rotation)
    }

    fn panel_look(&self, id: u64) -> PanelLook {
        self.panels
            .panel(id)
            .map(|panel| panel.look)
            .unwrap_or_default()
    }

    fn panel_look_mut(&mut self, id: u64) -> Option<&mut PanelLook> {
        self.panels.panel_mut(id).map(|panel| &mut panel.look)
    }

    /// The look of the panel the menu is open on.
    fn menu_look(&self) -> PanelLook {
        self.menu_panel_id()
            .map(|id| self.panel_look(id))
            .unwrap_or_default()
    }

    /// Rows of `section`, Reset last. The effect section lists the chosen effect's settings.
    fn section_rows(&self, section: Section) -> usize {
        match section {
            Section::Picture => COLOR_SETTINGS.len() + 4,
            Section::Effect => match self.menu_look().effect {
                EffectKind::None => 2,
                EffectKind::Crt => CRT_SETTINGS.len() + 2,
            },
        }
    }

    fn row_label(&self, section: Section, row: usize) -> String {
        let mut look = self.menu_look();
        if row + 1 == self.section_rows(section) {
            return match section {
                Section::Picture => "Reset picture".to_string(),
                Section::Effect => "Reset effect".to_string(),
            };
        }
        match (section, row) {
            (Section::Picture, OPACITY_ROW) => {
                format!("Opacity  {:.0}%", look.opacity * 100.0)
            }
            (Section::Picture, FRAME_RATE_ROW) => match look.frame_limit {
                Some(limit) => format!("Frame rate  {limit} fps"),
                None => "Frame rate  Full".to_string(),
            },
            (Section::Picture, STEREO_ROW) => format!("3D  {}", look.stereo.name()),
            (Section::Effect, EFFECT_KIND_ROW) => format!("Effect  {}", look.effect.name()),
            _ => setting_value_mut(&mut look, section, row)
                .map(|(setting, value)| setting.label(*value))
                .unwrap_or_default(),
        }
    }

    /// Setting row `row` of `section` is off its default.
    fn row_changed(&self, section: Section, row: usize) -> bool {
        let mut look = self.menu_look();
        match (section, row) {
            (Section::Picture, OPACITY_ROW) => (look.opacity - 1.0).abs() > 1e-3,
            (Section::Picture, FRAME_RATE_ROW) => look.frame_limit.is_some(),
            (Section::Picture, STEREO_ROW) => look.stereo != StereoMode::Flat,
            (Section::Effect, EFFECT_KIND_ROW) => look.effect != EffectKind::None,
            _ => {
                let mut neutral = PanelLook {
                    effect: look.effect,
                    ..PanelLook::default()
                };
                let value = |look: &mut PanelLook| {
                    setting_value_mut(look, section, row).map(|(_, value)| *value)
                };
                value(&mut look) != value(&mut neutral)
            }
        }
    }

    /// Moves setting row `row` of `section` of the menu's panel `steps` steps, within its range.
    fn step_row(&mut self, section: Section, row: usize, steps: i32) {
        let Some(look) = self.menu_panel_id().and_then(|id| self.panel_look_mut(id)) else {
            return;
        };
        match (section, row) {
            (Section::Picture, OPACITY_ROW) => {
                let cur = (look.opacity / OPACITY_STEP).round();
                look.opacity = ((cur + steps as f32) * OPACITY_STEP).clamp(OPACITY_MIN, 1.0);
            }
            (Section::Picture, FRAME_RATE_ROW) => {
                look.frame_limit = step_frame_limit(look.frame_limit, steps);
            }
            (Section::Picture, STEREO_ROW) => {
                let index = STEREO_MODES
                    .iter()
                    .position(|&mode| mode == look.stereo)
                    .unwrap_or(0);
                let last = STEREO_MODES.len() as i32 - 1;
                look.stereo = STEREO_MODES[(index as i32 + steps).clamp(0, last) as usize];
            }
            (Section::Effect, EFFECT_KIND_ROW) => {
                let index = EFFECT_KINDS
                    .iter()
                    .position(|&kind| kind == look.effect)
                    .unwrap_or(0);
                let last = EFFECT_KINDS.len() as i32 - 1;
                look.effect = EFFECT_KINDS[(index as i32 + steps).clamp(0, last) as usize];
            }
            _ => {
                if let Some((setting, value)) = setting_value_mut(look, section, row) {
                    *value = setting.stepped(*value, steps);
                }
            }
        }
        self.log_effect_change(section);
        self.apply_menu_aspect(section);
    }

    /// The menu's panel takes the aspect of its 3D mode after its picture section changed.
    fn apply_menu_aspect(&mut self, section: Section) {
        if let Some(id) = self.menu_panel_id().filter(|_| section == Section::Picture) {
            self.apply_source_aspect(id);
        }
    }

    /// Logs the menu's panel's effect after its section changed, so the GPU timings logged
    /// beside it can be matched to the effect's settings.
    fn log_effect_change(&self, section: Section) {
        let Some(id) = self.menu_panel_id().filter(|_| section == Section::Effect) else {
            return;
        };
        match self.panel_look(id).effect() {
            PanelEffect::None => info!("Desktop panel {id} effect: none"),
            PanelEffect::Crt(crt) => info!("Desktop panel {id} effect: {crt:?}"),
        }
    }

    /// Back to the look of a new panel, for this section's settings only.
    fn reset_section(&mut self, section: Section) {
        let Some(look) = self.menu_panel_id().and_then(|id| self.panel_look_mut(id)) else {
            return;
        };
        let new = PanelLook::default();
        match section {
            Section::Picture => {
                look.color = new.color;
                look.opacity = new.opacity;
                look.frame_limit = new.frame_limit;
                look.stereo = new.stereo;
            }
            Section::Effect => {
                look.effect = new.effect;
                look.crt = new.crt;
            }
        }
        self.log_effect_change(section);
        self.apply_menu_aspect(section);
    }

    fn press_row(&mut self, row: usize, part: RowPart) {
        let Some(section) = self.menu_subview().section() else {
            return;
        };
        match part {
            RowPart::Minus => self.step_row(section, row, -1),
            RowPart::Plus => self.step_row(section, row, 1),
            RowPart::Row if row + 1 == self.section_rows(section) => self.reset_section(section),
            RowPart::Row => {}
        }
    }

    /// Opens `section`, or closes it when it is open. Opening it closes the source list.
    fn toggle_section(&mut self, section: Section) {
        let Some(menu) = &mut self.menu else {
            return;
        };
        if menu.subview == MenuSubview::Settings(section) {
            menu.subview = MenuSubview::Main;
        } else {
            menu.subview = MenuSubview::Settings(section);
        }
        menu.sweep_accum = 0.0;
    }

    /// Rows the open section adds under its button.
    fn open_rows(&self) -> usize {
        match self.menu_subview() {
            MenuSubview::Settings(section) => self.section_rows(section),
            MenuSubview::SourceDropdown { .. } => self.visible_sources().len(),
            MenuSubview::Main => 0,
        }
    }

    /// Height of the open settings section, in button rows.
    fn section_height(&self) -> f32 {
        self.menu_subview()
            .section()
            .map_or(0.0, |section| self.section_rows(section) as f32 * 1.1)
    }

    /// Center of row `row` of the open settings section, under its button.
    fn row_y(&self, row: usize) -> f32 {
        let (_, height) = self.button_size();
        let button = match self.menu_subview().section() {
            Some(Section::Effect) => EFFECT_BUTTON,
            _ => COLOR_BUTTON,
        };
        self.button_center_y(button) - (row + 1) as f32 * height * 1.1
    }

    fn key_x(&self, part: RowPart) -> f32 {
        let (width, height) = self.button_size();
        match part {
            RowPart::Minus => width * 0.5 - height * 1.25,
            _ => width * 0.5 - height * 0.45,
        }
    }

    fn row_hit(&self, u: f32, v: f32) -> Option<(usize, RowPart)> {
        let rows = self.section_rows(self.menu_subview().section()?);
        let (_, width, height) = self.menu_geom().unwrap_or_else(|| self.fallback_geom());
        let x = (u - 0.5) * width;
        let y = (0.5 - v) * height;
        let (button_width, button_height) = self.button_size();
        (0..rows).find_map(|row| {
            let center_y = self.row_y(row);
            if x.abs() > button_width * 0.5 || (y - center_y).abs() > button_height * 0.5 {
                return None;
            }
            let key = [RowPart::Minus, RowPart::Plus]
                .into_iter()
                .filter(|_| row + 1 < rows)
                .find(|&part| {
                    (x - self.key_x(part)).abs() <= button_height * 0.34
                        && (y - center_y).abs() <= button_height * 0.34
                });
            Some((row, key.unwrap_or(RowPart::Row)))
        })
    }

    fn menu_height_rows(&self) -> f32 {
        let dropdown = if self.menu_subview().is_dropdown() {
            self.visible_sources().len() as f32 * 1.1
        } else {
            0.0
        };
        13.6 + self.section_height() + dropdown
    }

    fn button_size(&self) -> (f32, f32) {
        let (_, width, height) = self.menu_geom().unwrap_or_else(|| self.fallback_geom());
        // Keep the complete picker on the picture, including the last source's hit target.
        // Uniform scaling preserves the atlas's text proportions on narrow/short panels.
        let scale = 1.0_f32
            .min(width * 0.9 / (BUTTON_W_M + BUTTON_H_M * 0.5))
            .min(height * 0.9 / (self.menu_height_rows() * BUTTON_H_M));
        (BUTTON_W_M * scale, BUTTON_H_M * scale)
    }

    fn button_center_y(&self, index: usize) -> f32 {
        let (_, height) = self.button_size();
        let top = self.menu_height_rows() * height * 0.5;
        top - height
            * match index {
                DUPLICATE_BUTTON => 1.85,
                DELETE_BUTTON => 2.95,
                ROTATION_BUTTON => 4.05,
                PIN_BUTTON => 5.15,
                ANCHOR_BUTTON => 6.25,
                KEYBOARD_BUTTON => 7.35,
                COLOR_BUTTON => 9.55,
                EFFECT_BUTTON => match self.menu_subview().section() {
                    Some(Section::Picture) => 10.65 + self.section_height(),
                    _ => 10.65,
                },
                _ => 12.15 + self.section_height(),
            }
    }

    fn button_index(&self, u: f32, v: f32) -> Option<usize> {
        let (_, width, height) = self.menu_geom().unwrap_or_else(|| self.fallback_geom());
        let x = (u - 0.5) * width;
        let y = (0.5 - v) * height;
        let (button_width, button_height) = self.button_size();
        (0..MENU_BUTTONS).find(|&index| {
            let center_y = self.button_center_y(index);
            x.abs() <= button_width * 0.5 && (y - center_y).abs() <= button_height * 0.5
        })
    }

    fn curve_row_y(&self) -> f32 {
        let (_, height) = self.button_size();
        let top = self.menu_height_rows() * height * 0.5;
        top - height * 8.45
    }

    fn curve_label(&self) -> String {
        match self.menu_look().curve {
            PanelCurve::Auto => {
                let deg = self
                    .menu_panel_id()
                    .map_or(0.0, |id| self.panel_curve_deg(id));
                format!("Curve  Auto ({deg:.0}°)")
            }
            PanelCurve::Fixed(deg) => format!("Curve  {deg:.0}°"),
        }
    }

    fn curve_hit(&self, u: f32, v: f32) -> Option<RowPart> {
        let (_, width, height) = self.menu_geom().unwrap_or_else(|| self.fallback_geom());
        let x = (u - 0.5) * width;
        let y = (0.5 - v) * height;
        let (button_width, button_height) = self.button_size();
        let center_y = self.curve_row_y();
        if x.abs() > button_width * 0.5 || (y - center_y).abs() > button_height * 0.5 {
            return None;
        }
        let key = [RowPart::Minus, RowPart::Plus].into_iter().find(|&part| {
            (x - self.key_x(part)).abs() <= button_height * 0.34
                && (y - center_y).abs() <= button_height * 0.34
        });
        Some(key.unwrap_or(RowPart::Row))
    }

    fn step_curve(&mut self, steps: i32) {
        let Some(id) = self.menu_panel_id() else {
            return;
        };
        let Some(look) = self.panel_look_mut(id) else {
            return;
        };
        let next = step_panel_curve(look.curve, steps);
        if next == look.curve {
            return;
        }
        look.curve = next;
        match next {
            PanelCurve::Auto => info!("Desktop panel {id} curve Auto"),
            PanelCurve::Fixed(deg) => info!("Desktop panel {id} curve {deg:.0}°"),
        }
    }

    fn reset_curve_auto(&mut self) {
        let Some(id) = self.menu_panel_id() else {
            return;
        };
        let Some(look) = self.panel_look_mut(id) else {
            return;
        };
        if look.curve != PanelCurve::Auto {
            look.curve = PanelCurve::Auto;
            info!("Desktop panel {id} curve Auto");
        }
    }

    fn push_curve_row(&self, quads: &mut Vec<MenuQuad>, pose: Pose, bw: f32, bh: f32) {
        let y = self.curve_row_y();
        let menu_hover = self.menu_hover();
        let hovered = matches!(menu_hover, Some(MenuHover::Curve(_)));
        let fill = if hovered {
            [0.032, 0.065, 0.125, 1.0]
        } else {
            [0.011, 0.016, 0.026, 1.0]
        };
        quads.push(self.quad(
            pose,
            0.0,
            y,
            bw * 0.5,
            bh * 0.5,
            0.016,
            fill,
            false,
            [0.0, 1.0],
        ));
        let mut label = self.labeled(pose, 0.0, y, bw * 0.5, bh * 0.5, 0.020, CURVE_LABEL);
        if self.menu_look().curve != PanelCurve::Auto {
            label.color = MENU_ACCENT;
        }
        quads.push(label);
        for part in [RowPart::Minus, RowPart::Plus] {
            let x = self.key_x(part);
            let half = bh * 0.34;
            let hot = menu_hover == Some(MenuHover::Curve(part));
            let key_fill = if hot {
                [0.060, 0.110, 0.200, 1.0]
            } else {
                [0.030, 0.045, 0.070, 1.0]
            };
            let mut key = self.quad(pose, x, y, half, half, 0.021, key_fill, false, [0.0, 1.0]);
            key.set_corner_radius(half * 0.3);
            quads.push(key);
            quads.push(self.stroke(pose, x, y, bh * 0.13, bh * 0.016, 0.0, 0.022, MENU_TEXT));
            if part == RowPart::Plus {
                quads.push(self.stroke(
                    pose,
                    x,
                    y,
                    bh * 0.13,
                    bh * 0.016,
                    std::f32::consts::FRAC_PI_2,
                    0.022,
                    MENU_TEXT,
                ));
            }
        }
    }
    fn quad(
        &self,
        pose: Pose,
        local_x: f32,
        local_y: f32,
        half_width: f32,
        half_height: f32,
        toward_viewer: f32,
        color: [f32; 4],
        label: bool,
        label_span: [f32; 2],
    ) -> MenuQuad {
        let center = pose.position + pose.orientation * Vec3::new(local_x, local_y, toward_viewer);
        MenuQuad {
            center,
            right: pose.orientation * Vec3::X * half_width,
            up: pose.orientation * Vec3::Y * half_height,
            color,
            kind: if label {
                MenuQuadKind::Label { span: label_span }
            } else {
                MenuQuadKind::Fill {
                    corner_radius: half_height.min(half_width) * 0.20,
                }
            },
        }
    }

    /// A thin bar centered at (`local_x`, `local_y`), turned `angle` radians counterclockwise.
    fn stroke(
        &self,
        pose: Pose,
        local_x: f32,
        local_y: f32,
        half_length: f32,
        half_thickness: f32,
        angle: f32,
        toward_viewer: f32,
        color: [f32; 4],
    ) -> MenuQuad {
        let mut stroke = self.quad(
            pose,
            local_x,
            local_y,
            half_length,
            half_thickness,
            toward_viewer,
            color,
            false,
            [0.0, 1.0],
        );
        let rotation = pose.orientation * Quat::from_rotation_z(angle);
        stroke.right = rotation * Vec3::X * half_length;
        stroke.up = rotation * Vec3::Y * half_thickness;
        stroke.set_corner_radius(half_thickness);
        stroke
    }

    fn labeled(
        &self,
        pose: Pose,
        local_x: f32,
        local_y: f32,
        half_width: f32,
        half_height: f32,
        toward_viewer: f32,
        line: usize,
    ) -> MenuQuad {
        let count = (ROW_LABEL_START + self.open_rows()) as f32;
        let span = [line as f32 / count, (line as f32 + 1.0) / count];
        self.quad(
            pose,
            local_x,
            local_y,
            half_width,
            half_height,
            toward_viewer,
            MENU_TEXT,
            true,
            span,
        )
    }

    /// The stream carrying `source` and the part of its picture `source` fills.
    fn stream_region(&self, source: StreamSourceId) -> Option<(u8, [f32; 4])> {
        self.streams.iter().find_map(|info| {
            info.regions
                .iter()
                .find(|(id, _)| *id == source)
                .map(|(_, uv)| (info.stream, *uv))
        })
    }

    fn source_aspect(&self, source: StreamSourceId) -> f32 {
        self.known_source_aspect(source).unwrap_or_else(|| {
            let (_, w, h) = self.fallback_geom();
            w / h.max(0.05)
        })
    }

    /// `source`'s aspect, once the PC has said its size.
    fn known_source_aspect(&self, source: StreamSourceId) -> Option<f32> {
        self.sources
            .iter()
            .find(|info| info.id == source)
            .map(|info| info.width as f32 / info.height.max(1) as f32)
            .filter(|aspect| aspect.is_finite() && *aspect > 0.05)
    }

    /// Source long side over the source pixels along the long edge of a `width`x`height` m
    /// panel showing `source` in `stereo`. 1 for flat panels.
    fn long_side_scale(
        &self,
        source: StreamSourceId,
        stereo: StereoMode,
        width: f32,
        height: f32,
    ) -> f32 {
        if stereo == StereoMode::Flat {
            return 1.0;
        }
        let (px_width, px_height) = self
            .sources
            .iter()
            .find(|info| info.id == source)
            .filter(|info| info.width > 0 && info.height > 0)
            .map(|info| (info.width as f32, info.height as f32))
            .unwrap_or((self.source_aspect(source), 1.0));
        stereo.long_side_scale(px_width, px_height, width >= height)
    }

    fn source_name(&self, source: StreamSourceId) -> String {
        self.sources
            .iter()
            .find(|info| info.id == source)
            .map(|info| info.name.clone())
            .unwrap_or_else(|| "Desktop".to_string())
    }

    fn default_source(&self) -> StreamSourceId {
        match &self.panels {
            WorkspacePanels::Unplaced { source, .. } => *source,
            WorkspacePanels::Placed { primary, .. } => primary.source,
            WorkspacePanels::Emptied => self
                .sources
                .first()
                .map_or(StreamSourceId::Monitor(0), |s| s.id),
        }
    }

    fn menu_source_name(&self) -> String {
        let source = self
            .menu_panel_id()
            .map(|id| self.panel_source(id))
            .unwrap_or_else(|| self.default_source());
        self.source_name(source)
    }

    fn panel_source(&self, id: u64) -> StreamSourceId {
        self.panels
            .panel(id)
            .map(|panel| panel.source)
            .unwrap_or_else(|| self.default_source())
    }

    fn set_panel_source(&mut self, id: u64, source: StreamSourceId) {
        if let Some(panel) = self.panels.panel_mut(id) {
            panel.source = source;
        } else if id == PANEL_ID
            && let WorkspacePanels::Unplaced { source: s, .. } = &mut self.panels
        {
            *s = source;
        }
    }

    fn note_source(&mut self, panel: u64) {
        let source = self.panel_source(panel);
        self.pending_selects.retain(|select| select.panel != panel);
        self.pending_selects.push(DesktopSelect { panel, source });
    }

    /// Panel `id`'s point (u, v) as a fraction of its whole source picture. On a 3D panel the
    /// left/top view is the interactive one. Held clicks, drag slop and the marker stay in panel
    /// space; only what leaves for the PC is mapped.
    fn source_point(&self, id: u64, u: f32, v: f32) -> (f32, f32) {
        self.panel_look(id).stereo.to_source(u, v)
    }

    /// The panel takes the aspect of one view of its source in its 3D mode. Until the source's
    /// size is known it keeps its shape, which a 3D mode's aspect must not be applied to again.
    fn apply_source_aspect(&mut self, id: u64) {
        let Some(source_aspect) = self.known_source_aspect(self.panel_source(id)) else {
            return;
        };
        let aspect = self.panel_look(id).stereo.panel_aspect(source_aspect);
        let (width, height) = self.panel_size(id);
        let next = width / aspect;
        if (next - height).abs() > 0.001 {
            self.set_panel_size(id, width, next);
        }
    }

    fn visible_sources(&self) -> &[DesktopSourceInfo] {
        let start = self
            .menu_subview()
            .dropdown_scroll()
            .min(self.sources.len().saturating_sub(DROPDOWN_ROWS));
        &self.sources[start..(start + DROPDOWN_ROWS).min(self.sources.len())]
    }

    fn dropdown_row_y(&self, row: usize) -> f32 {
        let (_, height) = self.button_size();
        self.button_center_y(SOURCE_BUTTON) - (row + 1) as f32 * height * 1.1
    }

    fn dropdown_row(&self, u: f32, v: f32) -> Option<usize> {
        if !self.menu_subview().is_dropdown() {
            return None;
        }
        let (_, width, height) = self.menu_geom().unwrap_or_else(|| self.fallback_geom());
        let x = (u - 0.5) * width;
        let y = (0.5 - v) * height;
        let (button_width, button_height) = self.button_size();
        self.visible_sources()
            .iter()
            .enumerate()
            .find_map(|(row, _)| {
                let center_y = self.dropdown_row_y(row);
                (x.abs() <= button_width * 0.5 && (y - center_y).abs() <= button_height * 0.5)
                    .then_some(row)
            })
    }

    fn choose_source(&mut self, row: usize) {
        let Some(id) = self.menu_panel_id() else {
            return;
        };
        let Some(source) = self.visible_sources().get(row).map(|source| source.id) else {
            return;
        };
        self.set_panel_source(id, source);
        self.apply_source_aspect(id);
        self.note_source(id);
        if let Some(menu) = &mut self.menu {
            menu.subview = MenuSubview::Main;
        }
    }

    pub fn poll_pointer(
        &mut self,
        aims: [Option<Pose>; 2],
        trigger: [bool; 2],
        thumb_on_buttons: [bool; 2],
    ) -> Vec<DesktopPointer> {
        let mut events = Vec::new();
        let menu_open = if let Some(menu) = &mut self.menu {
            menu.hover = None;
            self.video_bar.on_menu_open();
            for hand_state in &mut self.hands {
                if matches!(hand_state, HandInteraction::VideoScrub(_)) {
                    *hand_state = HandInteraction::Idle;
                }
            }
            true
        } else {
            self.video_bar.hover = None;
            false
        };
        let near_keys = self.keyboard.poll_touch(aims, self.clock);
        self.keyboard.tick(self.clock);
        for hand in 0..2 {
            let down = trigger[hand];
            let rising = down && !self.trigger_was_down[hand];
            self.trigger_was_down[hand] = down;
            let cast = aims[hand].and_then(|aim| self.raycast_input(aim));

            // The keyboard takes the hand when its tip is over the keys, when its ray meets the
            // keys before any panel, or while its trigger holds a key. A mouse button or scrub
            // already held on a panel keeps the hand until it lets go.
            let keyboard_hit = aims[hand]
                .and_then(|aim| self.keyboard.ray_hit(aim))
                .filter(|keys| cast.as_ref().is_none_or(|cast| keys.t < cast.t));
            let take_keyboard = !self.hands[hand].is_panel_busy()
                && (near_keys[hand] || keyboard_hit.is_some() || self.keyboard.laser_holding(hand));
            if take_keyboard {
                self.hands[hand] = HandInteraction::Keyboard;
                self.video_bar.rays[hand] = None;
                let ray_hit = keyboard_hit.filter(|_| !near_keys[hand]);
                self.keyboard.laser(
                    hand,
                    ray_hit.map(|hit| (hit.u, hit.v)),
                    down,
                    rising,
                    self.clock,
                );
                let holding = self.keyboard.laser_holding(hand);
                self.markers[hand] = match (self.keyboard.tips()[hand], aims[hand]) {
                    // A short stick from the tip down to the key it is over.
                    (Some(tip), _) => Some(PointerRay {
                        origin: tip.tip,
                        end: tip.surface,
                        hit: true,
                        pressed: tip.pressed,
                        right: false,
                    }),
                    (None, Some(aim)) => {
                        let direction = aim.orientation * Vec3::NEG_Z;
                        Some(PointerRay {
                            origin: aim.position + direction * 0.05,
                            end: ray_hit
                                .map(|hit| hit.point)
                                .unwrap_or(aim.position + direction * 1.2),
                            hit: ray_hit.is_some(),
                            pressed: holding,
                            right: false,
                        })
                    }
                    (None, None) => None,
                };
                continue;
            }
            if matches!(self.hands[hand], HandInteraction::Keyboard) {
                self.hands[hand] = HandInteraction::Idle;
            }

            let hit = cast.as_ref().map(|cast| (cast.u, cast.v));
            let live_point = cast.as_ref().map(|cast| cast.point);
            let live_panel = cast.as_ref().map(|cast| cast.panel);

            self.video_bar.rays[hand] = cast
                .as_ref()
                .filter(|cast| !menu_open && self.is_video_panel(cast.panel))
                .map(|cast| cast.panel);
            if let Some(id) = self.video_bar.rays[hand] {
                self.video_bar.seen = Some((id, self.clock));
            }

            if menu_open {
                let had_click =
                    match std::mem::replace(&mut self.hands[hand], HandInteraction::Idle) {
                        HandInteraction::DesktopPress {
                            x, y, right, panel, ..
                        }
                        | HandInteraction::DesktopDrag {
                            x, y, right, panel, ..
                        } => {
                            let source = self.panel_source(panel);
                            if !matches!(source, StreamSourceId::Video(_)) {
                                events.push(DesktopPointer {
                                    x,
                                    y,
                                    right_button: right,
                                    pressed: false,
                                    source,
                                });
                            }
                            true
                        }
                        _ => false,
                    };
                if !had_click && rising {
                    let on_menu = cast
                        .as_ref()
                        .is_some_and(|cast| Some(cast.panel) == self.menu_panel_id());
                    let button = cast
                        .as_ref()
                        .filter(|_| on_menu)
                        .and_then(|cast| self.button_index(cast.u, cast.v));
                    let row = cast
                        .as_ref()
                        .filter(|_| on_menu)
                        .and_then(|cast| self.dropdown_row(cast.u, cast.v));
                    let row_hit = cast
                        .as_ref()
                        .filter(|_| on_menu)
                        .and_then(|cast| self.row_hit(cast.u, cast.v));
                    if button == Some(DUPLICATE_BUTTON) {
                        self.duplicate_open_panel();
                    } else if button == Some(DELETE_BUTTON) {
                        self.delete_open_panel();
                    } else if button == Some(ROTATION_BUTTON) {
                        self.toggle_rotation();
                    } else if button == Some(PIN_BUTTON) {
                        self.toggle_pin();
                    } else if button == Some(ANCHOR_BUTTON) {
                        self.cycle_anchor();
                    } else if button == Some(KEYBOARD_BUTTON) {
                        // A shown keyboard is what the menu was opened for: get it out of the way.
                        self.toggle_keyboard();
                        if self.keyboard.shown() {
                            self.close_menu();
                        }
                    } else if button == Some(COLOR_BUTTON) {
                        self.toggle_section(Section::Picture);
                    } else if button == Some(EFFECT_BUTTON) {
                        self.toggle_section(Section::Effect);
                    } else if button == Some(SOURCE_BUTTON) {
                        if let Some(menu) = &mut self.menu {
                            menu.subview = if menu.subview.is_dropdown() {
                                MenuSubview::Main
                            } else {
                                MenuSubview::SourceDropdown {
                                    scroll: 0,
                                    scroll_accum: 0.0,
                                }
                            };
                        }
                    } else if let Some(part) = cast
                        .as_ref()
                        .filter(|_| on_menu)
                        .and_then(|cast| self.curve_hit(cast.u, cast.v))
                    {
                        match part {
                            RowPart::Plus => self.step_curve(1),
                            RowPart::Minus => self.step_curve(-1),
                            RowPart::Row => self.reset_curve_auto(),
                        }
                    } else if let Some((row, part)) = row_hit {
                        self.press_row(row, part);
                    } else if let Some(row) = row {
                        self.choose_source(row);
                    } else {
                        self.note_panel_click(live_panel);
                    }
                }
                if let Some(cast) = cast.as_ref()
                    && self.menu_panel_id() == Some(cast.panel)
                {
                    let hover = self
                        .button_index(cast.u, cast.v)
                        .map(MenuHover::Button)
                        .or_else(|| self.dropdown_row(cast.u, cast.v).map(MenuHover::Source))
                        .or_else(|| {
                            self.row_hit(cast.u, cast.v)
                                .map(|(row, part)| MenuHover::Row(row, part))
                        })
                        .or_else(|| self.curve_hit(cast.u, cast.v).map(MenuHover::Curve));
                    if let Some(menu) = &mut self.menu {
                        menu.hover = hover;
                    }
                }
            } else if matches!(self.hands[hand], HandInteraction::VideoScrub(_))
                || cast
                    .as_ref()
                    .is_some_and(|cast| self.is_video_panel(cast.panel))
            {
                self.handle_video_pointer(hand, aims[hand], cast.as_ref(), down, rising);
            } else if rising {
                if let Some(cast) = cast {
                    let right = thumb_on_buttons[hand];
                    self.hands[hand] = HandInteraction::DesktopPress {
                        x: cast.u,
                        y: cast.v,
                        right,
                        panel: cast.panel,
                    };
                    self.cursor_ownership.record_click(hand);
                    let press = self.source_point(cast.panel, cast.u, cast.v);
                    events.push(DesktopPointer {
                        x: press.0,
                        y: press.1,
                        right_button: right,
                        pressed: true,
                        source: self.panel_source(cast.panel),
                    });
                }
            } else {
                match self.hands[hand] {
                    HandInteraction::DesktopPress {
                        x: hx,
                        y: hy,
                        right,
                        panel,
                    } => {
                        if !down {
                            self.hands[hand] = HandInteraction::Idle;
                            let release = self.source_point(panel, hx, hy);
                            events.push(DesktopPointer {
                                x: release.0,
                                y: release.1,
                                right_button: right,
                                pressed: false,
                                source: self.panel_source(panel),
                            });
                        } else if let Some(cast) = cast
                            && self.past_drag_slop(panel, hx, hy, cast.u, cast.v)
                            && ((cast.u - hx).abs() >= 0.001 || (cast.v - hy).abs() >= 0.001)
                        {
                            self.hands[hand] = HandInteraction::DesktopDrag {
                                x: cast.u,
                                y: cast.v,
                                right,
                                panel: cast.panel,
                            };
                            let drag = self.source_point(cast.panel, cast.u, cast.v);
                            events.push(DesktopPointer {
                                x: drag.0,
                                y: drag.1,
                                right_button: right,
                                pressed: true,
                                source: self.panel_source(cast.panel),
                            });
                        }
                    }
                    HandInteraction::DesktopDrag {
                        x: hx,
                        y: hy,
                        right,
                        panel,
                    } => {
                        if !down {
                            self.hands[hand] = HandInteraction::Idle;
                            let (x, y) = hit.unwrap_or((hx, hy));
                            let release = self.source_point(panel, x, y);
                            events.push(DesktopPointer {
                                x: release.0,
                                y: release.1,
                                right_button: right,
                                pressed: false,
                                source: self.panel_source(panel),
                            });
                        } else if let Some(cast) = cast
                            && ((cast.u - hx).abs() >= 0.001 || (cast.v - hy).abs() >= 0.001)
                        {
                            self.hands[hand] = HandInteraction::DesktopDrag {
                                x: cast.u,
                                y: cast.v,
                                right,
                                panel: cast.panel,
                            };
                            let drag = self.source_point(cast.panel, cast.u, cast.v);
                            events.push(DesktopPointer {
                                x: drag.0,
                                y: drag.1,
                                right_button: right,
                                pressed: true,
                                source: self.panel_source(cast.panel),
                            });
                        }
                    }
                    HandInteraction::Idle
                    | HandInteraction::Keyboard
                    | HandInteraction::VideoScrub(_) => {}
                }
            }

            self.markers[hand] = match aims[hand] {
                Some(aim) => {
                    let direction = aim.orientation * Vec3::NEG_Z;
                    let live = live_point;
                    // Until the press becomes a drag, the ring stays on the click.
                    let pinned = match self.hands[hand] {
                        HandInteraction::DesktopPress { x, y, panel, .. } => Some((panel, x, y)),
                        _ => None,
                    };
                    let marked = pinned.map(|(panel, _, _)| panel).or(live_panel);
                    let pinned_point = pinned.map(|(panel, x, y)| self.point_on_panel(panel, x, y));
                    let point = pinned_point.or(live);
                    // The hand is on the back of the picture. A ray drawn out to that hand
                    // continues past the picture, so the marker stops on the surface.
                    let on_back = marked.is_some_and(|id| self.aim_on_back(id, aim));
                    let origin = if on_back {
                        point.unwrap_or(aim.position)
                    } else {
                        aim.position + direction * 0.05
                    };
                    let end = point.unwrap_or(aim.position + direction * 1.2);
                    let right = match self.hands[hand] {
                        HandInteraction::DesktopPress { right, .. }
                        | HandInteraction::DesktopDrag { right, .. } => right,
                        _ => thumb_on_buttons[hand],
                    };
                    Some(PointerRay {
                        origin,
                        // On the picture. A gap in front of the panel puts the ring at the wrong
                        // depth, so it no longer sits on the cursor.
                        end,
                        hit: point.is_some(),
                        pressed: self.hands[hand].is_panel_busy(),
                        right,
                    })
                }
                None => None,
            };
        }
        events
    }

    /// Follow the ray that should own the desktop cursor. Nothing while a button is held, so a
    /// click cannot turn into a drag, and nothing when every ray is off the picture.
    pub fn poll_cursor(&mut self, aims: [Option<Pose>; 2]) -> Option<DesktopCursor> {
        if self.menu.is_some() {
            return None;
        }
        let mut hits = [None, None];
        for hand in 0..2 {
            // A hand on the keyboard leaves the cursor where it is.
            hits[hand] = aims[hand]
                .filter(|_| !matches!(self.hands[hand], HandInteraction::Keyboard))
                .and_then(|aim| {
                    self.raycast(aim).and_then(|hit| {
                        let source = self.panel_source(hit.panel);
                        (!matches!(source, StreamSourceId::Video(_))).then(|| {
                            let (x, y) = self.source_point(hit.panel, hit.u, hit.v);
                            (x, y, source)
                        })
                    })
                });
        }
        self.cursor_ownership
            .update_hits([hits[0].is_some(), hits[1].is_some()]);
        if self.hands.iter().any(|h| h.is_desktop_click()) {
            return None;
        }
        let (x, y, source) = self.tracked_point(hits)?;
        self.cursor_ownership.emit_if_moved(x, y, source)
    }

    /// Both rays are on the picture. The hand that clicked last wins. Otherwise the hand that
    /// moved onto the picture last wins, and the right hand wins a tie.
    fn prefer_right_hand(&self) -> bool {
        self.cursor_ownership.prefer_right_hand()
    }

    fn tracked_point(
        &self,
        hits: [Option<(f32, f32, StreamSourceId)>; 2],
    ) -> Option<(f32, f32, StreamSourceId)> {
        match hits {
            [None, None] => None,
            [Some(hit), None] | [None, Some(hit)] => Some(hit),
            [Some(left), Some(right)] => Some(if self.prefer_right_hand() {
                right
            } else {
                left
            }),
        }
    }

    /// `stick` is left then right. X is right and y is up, about -1..1. A hand that is squeezing
    /// keeps its stick for moving and sizing the picture. Both remaining sticks add. The cursor
    /// is whichever of those hands was considered last.
    pub fn poll_scroll(
        &mut self,
        aims: [Option<Pose>; 2],
        stick: [Vec2; 2],
        dt: f32,
    ) -> Option<DesktopScroll> {
        let dt = if dt.is_finite() {
            dt.clamp(0.0, 0.1)
        } else {
            0.0
        };
        let tilt = stick_past_deadzone(stick[0]).x + stick_past_deadzone(stick[1]).x;
        let max_scroll = self.sources.len().saturating_sub(DROPDOWN_ROWS) as i32;
        if let Some(menu) = &mut self.menu {
            if matches!(menu.hover, Some(MenuHover::Curve(_))) {
                let steps = if tilt != 0.0 {
                    menu.sweep_accum += tilt * dt * SWEEP_STEPS_PER_SEC;
                    let steps = menu.sweep_accum.trunc() as i32;
                    menu.sweep_accum -= steps as f32;
                    steps
                } else {
                    menu.sweep_accum = 0.0;
                    0
                };
                if steps != 0 {
                    self.step_curve(steps);
                }
                return None;
            }
            match &mut menu.subview {
                MenuSubview::Settings(section) => {
                    let section = *section;
                    let hovered_row = match menu.hover {
                        Some(MenuHover::Row(row, _)) => Some(row),
                        _ => None,
                    };
                    let section_rows = self.section_rows(section);
                    let steps = match hovered_row {
                        Some(row) if row + 1 < section_rows && tilt != 0.0 => {
                            let menu = self.menu.as_mut().unwrap();
                            menu.sweep_accum += tilt * dt * SWEEP_STEPS_PER_SEC;
                            let steps = menu.sweep_accum.trunc() as i32;
                            menu.sweep_accum -= steps as f32;
                            Some((row, steps))
                        }
                        _ => {
                            if let Some(menu) = &mut self.menu {
                                menu.sweep_accum = 0.0;
                            }
                            None
                        }
                    };
                    if let Some((row, steps)) = steps
                        && steps != 0
                    {
                        self.step_row(section, row, steps);
                    }
                    return None;
                }
                MenuSubview::SourceDropdown {
                    scroll,
                    scroll_accum,
                } => {
                    *scroll_accum += (stick[0].y + stick[1].y) * dt * 8.0;
                    let steps = scroll_accum.trunc() as i32;
                    *scroll_accum -= steps as f32;
                    *scroll = (*scroll as i32 - steps).clamp(0, max_scroll) as usize;
                    return None;
                }
                MenuSubview::Main => return None,
            }
        }
        let resizing = match self.grab {
            Some(ActiveGrab {
                kind: Grab::One { hand, .. },
                ..
            }) => Some(hand),
            _ => None,
        };
        let dt = if dt.is_finite() {
            dt.clamp(0.0, 0.1)
        } else {
            0.0
        };
        let mut wheel = Vec2::ZERO;
        let mut cursor = None;
        let mut seek_tilt = 0.0f32;
        let mut seek_source = None;
        for hand in 0..2 {
            if resizing == Some(hand) || matches!(self.hands[hand], HandInteraction::Keyboard) {
                continue;
            }
            let deflected = stick_past_deadzone(stick[hand]);
            if deflected == Vec2::ZERO {
                continue;
            }
            let Some(hit) = aims[hand].and_then(|aim| self.raycast(aim)) else {
                continue;
            };
            let source = self.panel_source(hit.panel);
            if matches!(source, StreamSourceId::Video(_)) {
                if deflected.x != 0.0 {
                    seek_tilt += deflected.x;
                    seek_source = Some((hit.panel, source));
                }
                continue;
            }
            wheel += deflected * SCROLL_NOTCHES_PER_SEC * WHEEL_NOTCH * dt;
            let (x, y) = self.source_point(hit.panel, hit.u, hit.v);
            cursor = Some((x, y, source));
        }
        if let Some((panel, source)) = seek_source {
            self.video_bar.seen = Some((panel, self.clock));
            let accum = self
                .video_bar
                .seek_accum
                .get_or_insert_with(|| seek_tilt.signum());
            *accum += seek_tilt * dt * STICK_SEEKS_PER_SEC;
            let steps = accum.trunc() as i32;
            *accum -= steps as f32;
            if steps != 0 {
                let state = self.player_state(source);
                let max = if state.duration > 0.0 {
                    state.duration
                } else {
                    f64::MAX
                };
                let target = (state.position + f64::from(steps) * STICK_SEEK_S).clamp(0.0, max);
                self.send_player(source, DesktopPlayerCommand::Seek(target));
                let stored = self.player_state_mut(source);
                stored.position = target;
                if stored.playback == DesktopPlaybackState::Ended {
                    stored.playback = DesktopPlaybackState::Paused;
                }
            }
        } else {
            self.video_bar.seek_accum = None;
        }
        let (x, y, source) = cursor?;
        Some(DesktopScroll {
            x,
            y,
            wheel_x: wheel.x,
            wheel_y: wheel.y,
            source,
        })
    }

    pub fn aim_markers(&self) -> [Option<PointerRay>; 2] {
        self.markers
    }

    fn past_drag_slop(&self, panel: u64, x0: f32, y0: f32, x1: f32, y1: f32) -> bool {
        let (width, height) = self.panel_size(panel);
        let dx = (x1 - x0) * width;
        let dy = (y1 - y0) * height;
        dx * dx + dy * dy > DRAG_SLOP_M * DRAG_SLOP_M
    }

    fn point_on_panel(&self, panel: u64, u: f32, v: f32) -> Vec3 {
        let (pose, width, height) = self
            .panel_geom(panel)
            .unwrap_or_else(|| self.fallback_geom());
        let pose = self.surface_pose(panel, pose);
        surface_point(
            pose,
            width,
            height,
            self.panel_half_angle(panel),
            (u - 0.5) * 2.0,
            (0.5 - v) * 2.0,
        )
    }

    /// Picture coordinates where `aim` meets the panel. Origin is the top left. `None` when the
    /// aim line misses the picture.
    #[cfg(test)]
    fn hit(&self, aim: Pose) -> Option<(f32, f32)> {
        self.raycast(aim).map(|hit| (hit.u, hit.v))
    }

    fn raycast(&self, aim: Pose) -> Option<RayHit> {
        let aimed = self.raycast_aim(aim);
        if let Some(hit) = &aimed
            && !self.aim_on_back(hit.panel, aim)
        {
            // The controller is on the front of the picture it is pointing at.
            return aimed;
        }
        // The picture was pulled between the face and the controller. The controller stays
        // pointed forward, so its ray runs out past the picture. Use where the hand lines up
        // with the picture instead of that far point.
        self.raycast_from_face(aim).or(aimed)
    }

    /// Direct front-surface hit from `gaze`, or the nearest point on any panel within
    /// `max_angle_rad` of the gaze ray so corners and edges stay sharp even when eye-tracking
    /// droop puts the ray slightly past the border.
    fn nearest_gaze_hit(&self, gaze: Pose, max_angle_rad: f32) -> Option<RayHit> {
        if let Some(hit) = self.raycast(gaze) {
            return Some(hit);
        }
        let mut best: Option<(f32, RayHit)> = None;
        let mut consider = |panel: u64, pose: Pose, width: f32, height: f32, half_angle: f32| {
            let Some((angle, hit)) =
                self.nearest_panel_hit(panel, pose, width, height, half_angle, gaze, max_angle_rad)
            else {
                return;
            };
            if best
                .as_ref()
                .is_none_or(|(best_angle, _)| angle < *best_angle)
            {
                best = Some((angle, hit));
            }
        };
        if let WorkspacePanels::Placed { primary, copies } = &self.panels {
            consider(
                PANEL_ID,
                primary.pose,
                primary.width,
                primary.height,
                self.panel_half_angle(PANEL_ID),
            );
            for (order, copy) in copies.iter().enumerate() {
                let pose = drawn_pose(copy.state.pose, (order + 1) as f32 * SURFACE_BIAS_M);
                consider(
                    copy.id,
                    pose,
                    copy.state.width,
                    copy.state.height,
                    self.panel_half_angle(copy.id),
                );
            }
        }
        best.map(|(_, hit)| hit)
    }

    #[expect(clippy::too_many_arguments)]
    fn nearest_panel_hit(
        &self,
        panel: u64,
        pose: Pose,
        width: f32,
        height: f32,
        half_angle: f32,
        gaze: Pose,
        max_angle_rad: f32,
    ) -> Option<(f32, RayHit)> {
        let right = pose.orientation * Vec3::X;
        let up = pose.orientation * Vec3::Y;
        let normal = pose.orientation * Vec3::Z;
        let direction = gaze.orientation * Vec3::NEG_Z;
        let half_w = (width * 0.5).max(1e-6);
        let half_h = (height * 0.5).max(1e-6);

        let mut clamped_xy: Option<(f32, f32)> = None;
        if half_angle >= 1e-4 {
            let rel = gaze.position - pose.position;
            let origin = Vec3::new(rel.dot(right), rel.dot(up), rel.dot(normal));
            let delta = Vec3::new(
                direction.dot(right),
                direction.dot(up),
                direction.dot(normal),
            );
            let radius = half_w / half_angle;
            let a = delta.x * delta.x + delta.z * delta.z;
            if a >= 1e-8 {
                let b = 2.0 * (origin.x * delta.x + origin.z * delta.z - radius * delta.z);
                let c = origin.x * origin.x + origin.z * origin.z - 2.0 * radius * origin.z;
                let disc = b * b - 4.0 * a * c;
                if disc >= 0.0 {
                    let root = disc.sqrt();
                    let head_on_front = (self.head.position - pose.position).dot(normal) > 0.0;
                    let mut best_t = f32::MAX;
                    for t in [(-b - root) / (2.0 * a), (-b + root) / (2.0 * a)] {
                        if t <= 1e-4 || t >= best_t {
                            continue;
                        }
                        let x = origin.x + t * delta.x;
                        let y = origin.y + t * delta.y;
                        let z = origin.z + t * delta.z;
                        let from_front = delta.x * -x + delta.z * (radius - z) < 0.0;
                        if !from_front && !head_on_front {
                            continue;
                        }
                        let angle = x.atan2(radius - z);
                        best_t = t;
                        clamped_xy = Some((
                            (angle / half_angle).clamp(-1.0, 1.0),
                            (y / half_h).clamp(-1.0, 1.0),
                        ));
                    }
                }
            }
        }

        let (nx, ny) = clamped_xy.unwrap_or_else(|| {
            let to_center = pose.position - gaze.position;
            let denom = direction.dot(normal);
            let target = if denom.abs() > 1e-4 {
                let t = to_center.dot(normal) / denom;
                if t > 0.0 {
                    gaze.position + direction * t
                } else {
                    gaze.position + direction * to_center.length()
                }
            } else {
                gaze.position + direction * to_center.length()
            };
            let offset = target - pose.position;
            (
                (offset.dot(right) / half_w).clamp(-1.0, 1.0),
                (offset.dot(up) / half_h).clamp(-1.0, 1.0),
            )
        });

        let point = surface_point(pose, width, height, half_angle, nx, ny);
        let to_point = point - gaze.position;
        let dist = to_point.length();
        if dist < 1e-4 || to_point.dot(direction) <= 0.0 {
            return None;
        }
        let angle = direction.angle_between(to_point);
        if angle > max_angle_rad {
            return None;
        }
        Some((
            angle,
            RayHit {
                u: (nx * 0.5 + 0.5).clamp(0.0, 1.0),
                v: (0.5 - ny * 0.5).clamp(0.0, 1.0),
                point,
                panel,
                t: dist,
            },
        ))
    }

    /// `raycast`, except that the open menu's panel comes first. The menu is drawn over every
    /// panel, so a copy in front of the menu's panel must not take its clicks.
    fn raycast_input(&self, aim: Pose) -> Option<RayHit> {
        if let Some(id) = self.menu_panel_id()
            && let Some((pose, width, height)) = self.panel_geom(id)
            && let Some(hit) =
                self.raycast_rect(id, self.surface_pose(id, pose), width, height, 0.0, aim)
        {
            return Some(hit);
        }
        self.raycast(aim)
    }

    /// Closest picture a forward aim ray meets. `t` is distance along the ray.
    fn raycast_aim(&self, aim: Pose) -> Option<RayHit> {
        let mut best: Option<RayHit> = None;
        let mut consider = |hit: RayHit| {
            if hit.t > 0.0
                && best
                    .as_ref()
                    .map(|current| hit.t < current.t)
                    .unwrap_or(true)
            {
                best = Some(hit);
            }
        };
        if let WorkspacePanels::Placed { primary, copies } = &self.panels {
            if let Some(hit) = self.raycast_rect(
                PANEL_ID,
                primary.pose,
                primary.width,
                primary.height,
                self.panel_half_angle(PANEL_ID),
                aim,
            ) {
                consider(hit);
            }
            for (order, copy) in copies.iter().enumerate() {
                let pose = drawn_pose(copy.state.pose, (order + 1) as f32 * SURFACE_BIAS_M);
                if let Some(hit) = self.raycast_rect(
                    copy.id,
                    pose,
                    copy.state.width,
                    copy.state.height,
                    self.panel_half_angle(copy.id),
                    aim,
                ) {
                    consider(hit);
                }
            }
        }
        best
    }

    /// Where the controller sits over the picture, seen from the head. Only when the picture is
    /// between the face and the hand.
    fn raycast_from_face(&self, aim: Pose) -> Option<RayHit> {
        let to_hand = aim.position - self.head.position;
        let reach = to_hand.length();
        if reach < 1e-3 {
            return None;
        }
        let sight = Pose {
            position: self.head.position,
            orientation: Quat::from_rotation_arc(Vec3::NEG_Z, to_hand / reach),
        };
        let hit = self.raycast_aim(sight)?;
        if hit.t > reach - 0.02 || !self.aim_on_back(hit.panel, aim) {
            return None;
        }
        Some(hit)
    }

    fn known_source_width_px(&self, source: StreamSourceId, stereo: StereoMode) -> Option<u32> {
        if !self.catalog_received {
            return None;
        }
        let info = self.sources.iter().find(|info| info.id == source)?;
        if info.width == 0 {
            return None;
        }
        let horiz_views = u32::from(stereo.views()[0].max(1));
        Some((info.width / horiz_views).max(1))
    }

    fn resolved_curve_deg(
        &self,
        look: PanelLook,
        source: StreamSourceId,
        width_m: f32,
        height_m: f32,
        auto_distance_m: f32,
    ) -> f32 {
        match look.curve {
            PanelCurve::Auto => auto_curve_deg(
                width_m,
                height_m,
                auto_distance_m,
                self.known_source_width_px(source, look.stereo),
            ),
            PanelCurve::Fixed(deg) => deg.clamp(0.0, CURVE_MAX_DEG),
        }
    }

    fn panel_curve_deg(&self, id: u64) -> f32 {
        let Some(panel) = self.panels.panel(id) else {
            return 0.0;
        };
        self.resolved_curve_deg(
            panel.look,
            panel.source,
            panel.width,
            panel.height,
            panel.auto_distance_m,
        )
    }

    fn panel_half_angle(&self, id: u64) -> f32 {
        curve_half_angle(self.panel_curve_deg(id))
    }

    fn raycast_rect(
        &self,
        panel: u64,
        pose: Pose,
        width: f32,
        height: f32,
        half_angle: f32,
        aim: Pose,
    ) -> Option<RayHit> {
        let right = pose.orientation * Vec3::X;
        let up = pose.orientation * Vec3::Y;
        // +Z faces the viewer. A ray from in front travels against that normal. A ray that
        // starts on the back and is aimed at the picture still counts while the head is there.
        let normal = pose.orientation * Vec3::Z;
        let direction = aim.orientation * Vec3::NEG_Z;
        let head_on_front = (self.head.position - pose.position).dot(normal) > 0.0;
        if half_angle >= 1e-4 {
            return self.raycast_curve(
                panel,
                pose,
                width,
                height,
                half_angle,
                aim,
                right,
                up,
                normal,
                direction,
                head_on_front,
            );
        }
        let denom = direction.dot(normal);
        let from_front = denom < -1e-4;
        let from_behind = denom > 1e-4 && head_on_front;
        if !from_front && !from_behind {
            return None;
        }
        let t = (pose.position - aim.position).dot(normal) / denom;
        if t <= 0.0 {
            return None;
        }
        let offset = aim.position + direction * t - pose.position;
        let local_x = offset.dot(right);
        let local_y = offset.dot(up);
        // A ray that lands on the edge still counts. The extra millimeter covers float error.
        if local_x.abs() > width * 0.5 + 0.001 || local_y.abs() > height * 0.5 + 0.001 {
            return None;
        }
        Some(RayHit {
            u: (local_x / width + 0.5).clamp(0.0, 1.0),
            v: (0.5 - local_y / height).clamp(0.0, 1.0),
            point: aim.position + direction * t,
            panel,
            t,
        })
    }

    /// The panel is a cylinder whose arc length is `width`. The axis is the panel's up, and the
    /// center of the cylinder is in front of the picture, so the edges come toward the viewer.
    fn raycast_curve(
        &self,
        panel: u64,
        pose: Pose,
        width: f32,
        height: f32,
        half_angle: f32,
        aim: Pose,
        right: Vec3,
        up: Vec3,
        normal: Vec3,
        direction: Vec3,
        head_on_front: bool,
    ) -> Option<RayHit> {
        let rel = aim.position - pose.position;
        let origin = Vec3::new(rel.dot(right), rel.dot(up), rel.dot(normal));
        let delta = Vec3::new(
            direction.dot(right),
            direction.dot(up),
            direction.dot(normal),
        );
        let radius = width * 0.5 / half_angle;
        // x^2 + (z - radius)^2 = radius^2.
        let a = delta.x * delta.x + delta.z * delta.z;
        if a < 1e-8 {
            return None;
        }
        let b = 2.0 * (origin.x * delta.x + origin.z * delta.z - radius * delta.z);
        let c = origin.x * origin.x + origin.z * origin.z - 2.0 * radius * origin.z;
        let disc = b * b - 4.0 * a * c;
        if disc < 0.0 {
            return None;
        }
        let root = disc.sqrt();
        let mut best: Option<RayHit> = None;
        for t in [(-b - root) / (2.0 * a), (-b + root) / (2.0 * a)] {
            if t <= 1e-4 {
                continue;
            }
            let x = origin.x + t * delta.x;
            let y = origin.y + t * delta.y;
            let z = origin.z + t * delta.z;
            let angle = x.atan2(radius - z);
            if angle.abs() > half_angle + 1e-3 || y.abs() > height * 0.5 + 0.001 {
                continue;
            }
            // Viewer-facing normal points from the cylinder center back to the surface.
            let from_front = delta.x * -x + delta.z * (radius - z) < 0.0;
            if !from_front && !head_on_front {
                continue;
            }
            let hit = RayHit {
                u: (angle / half_angle * 0.5 + 0.5).clamp(0.0, 1.0),
                v: (0.5 - y / height).clamp(0.0, 1.0),
                point: aim.position + direction * t,
                panel,
                t,
            };
            if best.as_ref().is_none_or(|current| t < current.t) {
                best = Some(hit);
            }
        }
        best
    }

    fn fallback_geom(&self) -> (Pose, f32, f32) {
        match &self.panels {
            WorkspacePanels::Placed { primary, .. } => {
                (primary.pose, primary.width, primary.height)
            }
            WorkspacePanels::Unplaced { initial_aspect, .. } => {
                let width = (HEIGHT_M * initial_aspect).clamp(MIN_WIDTH_M, MAX_WIDTH_M);
                (
                    Pose {
                        orientation: Quat::IDENTITY,
                        position: Vec3::new(0.0, 1.6, -DISTANCE_M),
                    },
                    width,
                    width / initial_aspect,
                )
            }
            WorkspacePanels::Emptied => {
                let aspect = 16.0 / 9.0;
                let width = (HEIGHT_M * aspect).clamp(MIN_WIDTH_M, MAX_WIDTH_M);
                (
                    Pose {
                        orientation: Quat::IDENTITY,
                        position: Vec3::new(0.0, 1.6, -DISTANCE_M),
                    },
                    width,
                    width / aspect,
                )
            }
        }
    }

    fn menu_geom(&self) -> Option<(Pose, f32, f32)> {
        self.menu_panel_id().and_then(|id| self.panel_geom(id))
    }

    fn panel_geom(&self, id: u64) -> Option<(Pose, f32, f32)> {
        self.panels
            .panel(id)
            .map(|panel| (panel.pose, panel.width, panel.height))
    }

    fn grab_pose(&self, target: GrabTarget) -> Pose {
        match target {
            GrabTarget::Keyboard => self.keyboard.pose(),
            GrabTarget::Panel(id) => self.panel_pose(id),
        }
    }

    fn grab_size(&self, target: GrabTarget) -> (f32, f32) {
        match target {
            GrabTarget::Keyboard => self.keyboard.size(),
            GrabTarget::Panel(id) => self.panel_size(id),
        }
    }

    /// The controller is on the back of this picture. Its forward ray points away from the face.
    fn aim_on_back(&self, id: u64, aim: Pose) -> bool {
        let Some((pose, _, _)) = self.panel_geom(id) else {
            return false;
        };
        let pose = self.surface_pose(id, pose);
        let normal = pose.orientation * Vec3::Z;
        (aim.position - pose.position).dot(normal) < -1e-4
    }

    /// The pose the picture is drawn at. Copies step forward so two overlapping pictures keep a
    /// stable order, and the ray hits that drawn surface.
    fn surface_pose(&self, id: u64, pose: Pose) -> Pose {
        if id == PANEL_ID {
            return pose;
        }
        let order = self
            .panels
            .copies_slice()
            .iter()
            .position(|copy| copy.id == id)
            .unwrap_or(0);
        drawn_pose(pose, (order + 1) as f32 * SURFACE_BIAS_M)
    }

    fn panel_pose(&self, id: u64) -> Pose {
        self.panel_geom(id)
            .map(|(pose, _, _)| pose)
            .unwrap_or_else(|| self.fallback_geom().0)
    }

    fn panel_size(&self, id: u64) -> (f32, f32) {
        self.panel_geom(id)
            .map(|(_, width, height)| (width, height))
            .unwrap_or_else(|| {
                let (_, w, h) = self.fallback_geom();
                (w, h)
            })
    }

    fn set_panel_pose(&mut self, id: u64, pose: Pose) {
        // Grabs fold the runtime's not-quite-unit hand rotation into the pose every frame.
        let orientation = pose.orientation.normalize();
        let orientation = if self.panel_allows_rotation(id) {
            orientation
        } else {
            without_roll(orientation)
        };
        let pose = Pose {
            orientation,
            position: pose.position,
        };
        let auto_distance_m = (self.head.position - pose.position)
            .length()
            .clamp(MIN_DISTANCE_M, MAX_DISTANCE_M);
        if let Some(panel) = self.panels.panel_mut(id) {
            panel.pose = pose;
            panel.auto_distance_m = auto_distance_m;
        }
    }

    fn set_grab_pose(&mut self, target: GrabTarget, pose: Pose) {
        match target {
            GrabTarget::Keyboard => self.keyboard.set_pose(pose),
            GrabTarget::Panel(id) => self.set_panel_pose(id, pose),
        }
    }

    fn set_panel_size(&mut self, id: u64, width: f32, height: f32) {
        if let Some(panel) = self.panels.panel_mut(id) {
            panel.width = width;
            panel.height = height;
        }
    }

    fn set_grab_size(&mut self, target: GrabTarget, width: f32, height: f32) {
        match target {
            GrabTarget::Keyboard => self.keyboard.set_width(width),
            GrabTarget::Panel(id) => self.set_panel_size(id, width, height),
        }
    }

    /// The picture a squeezing hand is pointing at. With one picture, a squeeze anywhere grabs it.
    fn grab_target(&self, holding: [bool; 2]) -> Option<GrabTarget> {
        if !holding[0] && !holding[1] {
            return None;
        }
        let has_copies = !self.panels.copies_slice().is_empty();
        let pointed = [0usize, 1]
            .into_iter()
            .filter(|&hand| holding[hand])
            .filter_map(|hand| self.aims[hand].and_then(|aim| self.grab_hit(aim)))
            .collect::<Vec<_>>();
        match (pointed.first(), pointed.get(1)) {
            (Some(first), Some(second)) if first == second => Some(*first),
            (Some(_), Some(_)) => None,
            (Some(_), None) if holding == [true, true] && has_copies => None,
            (Some(only), None) => Some(*only),
            (None, _) if !has_copies && self.panels.is_placed() => {
                Some(GrabTarget::Panel(PANEL_ID))
            }
            _ => None,
        }
    }

    /// What a squeeze with this aim takes: the keyboard when the ray meets it before any panel.
    fn grab_hit(&self, aim: Pose) -> Option<GrabTarget> {
        let panel = self.raycast(aim);
        match self.keyboard.ray_hit(aim) {
            Some(keyboard) if panel.as_ref().is_none_or(|panel| keyboard.t < panel.t) => {
                Some(GrabTarget::Keyboard)
            }
            _ => panel.map(|hit| GrabTarget::Panel(hit.panel)),
        }
    }

    fn begin_grab(
        &mut self,
        target: GrabTarget,
        hands: [Option<Pose>; 2],
        holding: [bool; 2],
    ) -> Option<Grab> {
        let pose = self.grab_pose(target);
        let (width, height) = self.grab_size(target);
        match holding {
            [true, false] => Some(Grab::One {
                hand: 0,
                offset: hands[0].unwrap().inverse() * pose,
            }),
            [false, true] => Some(Grab::One {
                hand: 1,
                offset: hands[1].unwrap().inverse() * pose,
            }),
            [true, true] => {
                let left = hands[0].unwrap().position;
                let right = hands[1].unwrap().position;
                (left.distance(right) >= MIN_HAND_SPAN_M).then_some(Grab::Two {
                    initial_left: left,
                    initial_right: right,
                    initial_pose: pose,
                    initial_width: width,
                    initial_height: height,
                })
            }
            [false, false] => None,
        }
    }

    /// Eases a held picture toward `target`. Unless it may roll, it faces the head, level, instead
    /// of copying the hand's angle, so a wrist twist does not tilt it.
    fn follow(&mut self, grab_target: GrabTarget, target: Pose, dt: f32) {
        let orientation = match grab_target {
            GrabTarget::Keyboard => desktop_keyboard::facing(self.head.position, target.position),
            GrabTarget::Panel(id) if self.panel_allows_rotation(id) => target.orientation,
            GrabTarget::Panel(_) => {
                level_facing(self.head.position - target.position, target.orientation)
            }
        };
        let ease = |rate: f32| {
            if dt.is_finite() {
                1.0 - (-rate * dt.max(0.0)).exp()
            } else {
                1.0
            }
        };
        let current = self.grab_pose(grab_target);
        self.set_grab_pose(
            grab_target,
            Pose {
                orientation: current
                    .orientation
                    .slerp(orientation, ease(HELD_ROTATION_RATE)),
                position: current
                    .position
                    .lerp(target.position, ease(HELD_POSITION_RATE)),
            },
        );
        if let GrabTarget::Panel(id) = grab_target
            && !self.panel_look(id).attachment.is_room()
        {
            self.refresh_anchor_offset(id);
        }
    }

    /// `position` moved farther from the head by `amount` of its distance, along the line between
    /// them. Negative `amount` brings it closer.
    fn pushed(&self, position: Vec3, amount: f32) -> Vec3 {
        if !amount.is_finite() {
            return position;
        }
        let away = position - self.head.position;
        let distance = away.length();
        let dir = if distance > 1e-4 {
            away / distance
        } else {
            let forward = self.head.orientation * Vec3::NEG_Z;
            if forward.length_squared() > 1e-6 {
                forward.normalize()
            } else {
                Vec3::NEG_Z
            }
        };
        let distance = if distance > 1e-4 {
            distance
        } else {
            DISTANCE_M
        };
        let next = (distance * (1.0 + amount)).clamp(MIN_DISTANCE_M, MAX_DISTANCE_M);
        self.head.position + dir * next
    }

    fn scale_grab_target(&mut self, target: GrabTarget, width: f32) {
        let (current_width, current_height) = self.grab_size(target);
        if current_width <= f32::EPSILON {
            return;
        }
        let width = match target {
            GrabTarget::Keyboard => {
                width.clamp(desktop_keyboard::MIN_WIDTH_M, desktop_keyboard::MAX_WIDTH_M)
            }
            GrabTarget::Panel(_) => width.clamp(MIN_WIDTH_M, MAX_WIDTH_M),
        };
        let aspect = current_height / current_width;
        self.set_grab_size(target, width, width * aspect);
    }
}

/// Steps `curve` along `[Auto, 0°, 5°, ..., CURVE_MAX_DEG]`.
fn step_panel_curve(curve: PanelCurve, steps: i32) -> PanelCurve {
    let max_idx = (CURVE_MAX_DEG / CURVE_STEP_DEG).round() as i32;
    let current_idx = match curve {
        PanelCurve::Auto => -1,
        PanelCurve::Fixed(deg) => (deg / CURVE_STEP_DEG).round().clamp(0.0, max_idx as f32) as i32,
    };
    let next_idx = (current_idx + steps).clamp(-1, max_idx);
    if next_idx < 0 {
        PanelCurve::Auto
    } else {
        PanelCurve::Fixed(next_idx as f32 * CURVE_STEP_DEG)
    }
}

/// Computes an optically optimal cylindrical total arc (degrees) for a panel of physical size
/// `width_m × height_m` at viewing distance `distance_m`, optionally refined by the per-eye
/// source horizontal resolution `source_width_px`.
///
/// - Base arc matches the panel's horizontal angular span around the neck pivot
///   (`distance_m + AUTO_CURVE_NECK_OFFSET_M`) so head turns keep edge distance constant.
/// - Higher horizontal pixel density (PPD) nudges the wrap factor closer to exact constant
///   distance (`0.82..=0.92`) to suppress edge foreshortening on sharp 1440p/4K/ultrawide text.
/// - Portrait/narrow panels (`aspect < 1.0`) damp curvature to avoid vertical border bowing.
fn auto_curve_deg(
    width_m: f32,
    height_m: f32,
    distance_m: f32,
    source_width_px: Option<u32>,
) -> f32 {
    if !width_m.is_finite() || !height_m.is_finite() || !distance_m.is_finite() || width_m <= 0.0 {
        return 0.0;
    }
    let effective_distance =
        distance_m.clamp(MIN_DISTANCE_M, MAX_DISTANCE_M) + AUTO_CURVE_NECK_OFFSET_M;
    let horiz_deg = (width_m / effective_distance).to_degrees();
    let wrap = match source_width_px {
        Some(px) if px > 0 && horiz_deg > 1.0 => {
            let source_ppd = px as f32 / horiz_deg;
            let t = ((source_ppd - 15.0) / 45.0).clamp(0.0, 1.0);
            0.82 + 0.10 * t
        }
        _ => 0.86,
    };
    let aspect = width_m / height_m.max(1e-3);
    let aspect_factor = if aspect < 1.0 {
        aspect.clamp(0.35, 1.0)
    } else {
        1.0
    };
    let deg = (horiz_deg * wrap * aspect_factor).clamp(0.0, CURVE_MAX_DEG);
    if deg < AUTO_CURVE_FLAT_SNAP_DEG {
        0.0
    } else {
        deg
    }
}

/// Half the arc, in radians, of a panel whose Curve row shows `degrees`. 0 is flat.
fn curve_half_angle(degrees: f32) -> f32 {
    degrees.clamp(0.0, CURVE_MAX_DEG).to_radians() * 0.5
}

/// Offset from the panel center. `x` and `y` run from -1 to 1. `half_angle` is the arc from the
/// center to a side edge. Matches `curve` in `panel_geometry.glsl`: the width stays the arc
/// length, and +Z comes toward the viewer.
fn surface_offset(width: f32, height: f32, half_angle: f32, x: f32, y: f32) -> Vec3 {
    let y_m = y * height * 0.5;
    if half_angle < 1e-4 {
        return Vec3::new(x * width * 0.5, y_m, 0.0);
    }
    let angle = x * half_angle;
    let radius = width * 0.5 / half_angle;
    Vec3::new(radius * angle.sin(), y_m, radius * (1.0 - angle.cos()))
}

fn surface_point(pose: Pose, width: f32, height: f32, half_angle: f32, x: f32, y: f32) -> Vec3 {
    pose.position + pose.orientation * surface_offset(width, height, half_angle, x, y)
}

fn drawn_pose(pose: Pose, closer_m: f32) -> Pose {
    if closer_m == 0.0 {
        return pose;
    }
    Pose {
        orientation: pose.orientation,
        position: pose.position + pose.orientation * Vec3::Z * closer_m,
    }
}
/// The pixel density a panel `angle` radians from the eyes needs, as a fraction of one under them.
fn peripheral_density(angle: f32) -> f32 {
    (1.0 / (1.0 + angle.to_degrees() / PERIPHERAL_HALVING_DEG)).max(PERIPHERAL_MIN_DENSITY)
}

/// Pixel density a CRT panel `angle` radians from the eyes needs, as a fraction of one under them.
pub(crate) fn crt_peripheral_density(angle: f32) -> f32 {
    (1.0 / (1.0 + angle.to_degrees().max(0.0) / CRT_HALVING_DEG)).max(CRT_MIN_DENSITY)
}

/// Angle in radians between the ends of a panel's long edge, through its center, as seen from
/// `eye`. A panel seen at a slant spans less than one facing the eye at the same distance.
fn long_edge_span(eye: Vec3, pose: Pose, width: f32, height: f32, half_angle: f32) -> f32 {
    let (start, end) = if width >= height {
        (
            surface_point(pose, width, height, half_angle, -1.0, 0.0),
            surface_point(pose, width, height, half_angle, 1.0, 0.0),
        )
    } else {
        (
            surface_point(pose, width, height, half_angle, 0.0, -1.0),
            surface_point(pose, width, height, half_angle, 0.0, 1.0),
        )
    };
    let (to_start, to_end) = (start - eye, end - eye);
    if to_start.length_squared() < 1e-8 || to_end.length_squared() < 1e-8 {
        return std::f32::consts::PI;
    }
    to_start.angle_between(to_end)
}

/// Angle in radians from `gaze`'s direction to the nearest point of a panel, 0 when the gaze ray
/// passes through it. The nearest point is taken where the ray meets the panel's plane, or where
/// it passes at the panel's distance when it misses the plane, held inside the panel.
fn gaze_angle(gaze: Pose, pose: Pose, width: f32, height: f32, half_angle: f32) -> f32 {
    let direction = gaze.orientation * Vec3::NEG_Z;
    let normal = pose.orientation * Vec3::Z;
    let to_center = pose.position - gaze.position;
    let across = direction.dot(normal);
    let along = if across.abs() > 1e-4 {
        to_center.dot(normal) / across
    } else {
        -1.0
    };
    let target = if along > 0.0 {
        gaze.position + direction * along
    } else {
        gaze.position + direction * to_center.length()
    };
    let local = pose.orientation.inverse() * (target - pose.position);
    let nearest = surface_point(
        pose,
        width,
        height,
        half_angle,
        (local.x / width.max(1e-6)).clamp(-0.5, 0.5) * 2.0,
        (local.y / height.max(1e-6)).clamp(-0.5, 0.5) * 2.0,
    ) - gaze.position;
    if nearest.length_squared() < 1e-8 {
        return 0.0;
    }
    direction.angle_between(nearest)
}

/// How far beyond the view's edges a panel still counts as in view, so its stream is running
/// again before a turning head brings it into sight.
const VIEW_MARGIN_DEG: f32 = 20.0;

/// Whether a panel is inside `fov` about `head`, widened by `VIEW_MARGIN_DEG`. A panel counts as
/// out only when all four corners are beyond the same edge, so this never misses a visible one.
fn in_view(head: Pose, fov: Fov, pose: Pose, width: f32, height: f32, half_angle: f32) -> bool {
    let margin = VIEW_MARGIN_DEG.to_radians();
    let to_head = head.orientation.inverse();
    let corners = [(-1.0, 1.0), (1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)].map(|(x, y)| {
        to_head * (surface_point(pose, width, height, half_angle, x, y) - head.position)
    });
    // Each edge's plane through the eye, with its normal pointing into the view. The head looks
    // along -Z, x right and y up.
    let (left, right_edge) = (fov.left - margin, fov.right + margin);
    let (down, up_edge) = (fov.down - margin, fov.up + margin);
    let inward = [
        Vec3::new(left.cos(), 0.0, left.sin()),
        Vec3::new(-right_edge.cos(), 0.0, -right_edge.sin()),
        Vec3::new(0.0, down.cos(), down.sin()),
        Vec3::new(0.0, -up_edge.cos(), -up_edge.sin()),
    ];
    inward
        .iter()
        .all(|normal| corners.iter().any(|corner| normal.dot(*corner) >= 0.0))
}

/// Where both hands put the picture and how big, or `None` when they are too close together.
fn two_hand_target(
    left: Vec3,
    right: Vec3,
    initial_left: Vec3,
    initial_right: Vec3,
    initial_pose: Pose,
    initial_width: f32,
    initial_height: f32,
) -> Option<(Pose, f32, f32)> {
    let initial_span = initial_right - initial_left;
    let span = right - left;
    let initial_len = initial_span.length();
    let len = span.length();
    if initial_len < MIN_HAND_SPAN_M || len < MIN_HAND_SPAN_M {
        return None;
    }
    let rot = if initial_span.dot(span) < -0.999 * initial_len * len {
        Quat::from_rotation_y(std::f32::consts::PI)
    } else {
        Quat::from_rotation_arc(initial_span / initial_len, span / len)
    };
    let scale = (len / initial_len).clamp(MIN_WIDTH_M / initial_width, MAX_WIDTH_M / initial_width);
    let initial_mid = (initial_left + initial_right) * 0.5;
    let mid = (left + right) * 0.5;
    let pose = Pose {
        orientation: rot * initial_pose.orientation,
        position: mid + rot * (initial_pose.position - initial_mid) * scale,
    };
    Some((pose, initial_width * scale, initial_height * scale))
}

/// The same facing direction with the top edge level, so only pitch and yaw remain.
fn without_roll(orientation: Quat) -> Quat {
    level_facing(orientation * Vec3::Z, orientation)
}

/// A level picture whose front faces along `back`. Facing straight up or down, or with no
/// direction at all, it keeps `orientation`'s left-right edge, flattened.
fn level_facing(back: Vec3, orientation: Quat) -> Quat {
    let back = back.try_normalize().unwrap_or(orientation * Vec3::Z);
    let level_right = Vec3::Y.cross(back);
    let right = if level_right.length_squared() > 1e-8 {
        level_right.normalize()
    } else {
        let flat = orientation * Vec3::X;
        Vec3::new(flat.x, 0.0, flat.z)
            .try_normalize()
            .unwrap_or(Vec3::X)
    };
    let back = right.cross(back.cross(right)).normalize();
    let up = back.cross(right);
    Quat::from_mat3(&Mat3::from_cols(right, up, back)).normalize()
}

/// Deadzone-rescaled quadratic response: slow & precise on slight tilt, fast at full deflection.
fn stick_curve(axis: f32) -> f32 {
    if !axis.is_finite() || axis.abs() <= STICK_DEADZONE {
        return 0.0;
    }
    let mag = ((axis.abs() - STICK_DEADZONE) / (1.0 - STICK_DEADZONE)).clamp(0.0, 1.0);
    axis.signum() * mag * mag
}

fn stick_past_deadzone(stick: Vec2) -> Vec2 {
    if !stick.is_finite() {
        return Vec2::ZERO;
    }
    let len = stick.length();
    if len <= STICK_DEADZONE {
        Vec2::ZERO
    } else {
        stick * ((len - STICK_DEADZONE) / (len * (1.0 - STICK_DEADZONE)))
    }
}

fn upright_in_front(head: Pose, distance: f32) -> Pose {
    let forward = head.orientation * Vec3::NEG_Z;
    let flat = Vec3::new(forward.x, 0.0, forward.z);
    let forward = if flat.length_squared() > 1e-6 {
        flat.normalize()
    } else {
        Vec3::NEG_Z
    };
    Pose {
        orientation: Quat::from_rotation_arc(Vec3::NEG_Z, forward),
        position: head.position + forward * distance,
    }
}

#[cfg(test)]
impl DesktopPanel {
    fn primary(&self) -> &PanelState {
        match &self.panels {
            WorkspacePanels::Placed { primary, .. } => primary,
            _ => panic!("expected placed primary panel"),
        }
    }

    fn primary_mut(&mut self) -> &mut PanelState {
        match &mut self.panels {
            WorkspacePanels::Placed { primary, .. } => primary,
            _ => panic!("expected placed primary panel"),
        }
    }

    fn copies(&self) -> &[CopyPanel] {
        self.panels.copies_slice()
    }

    fn copies_mut(&mut self) -> &mut Vec<CopyPanel> {
        match &mut self.panels {
            WorkspacePanels::Placed { copies, .. } => copies,
            _ => panic!("expected placed workspace"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head_looking_forward() -> Pose {
        Pose {
            orientation: Quat::IDENTITY,
            position: Vec3::new(0.0, 1.6, 0.0),
        }
    }

    #[test]
    fn first_head_pose_places_the_panel_upright_in_front() {
        let mut panel = DesktopPanel::new(16.0 / 9.0);
        panel.update(
            head_looking_forward(),
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        assert!(panel.panels.is_placed());
        assert!((panel.primary().pose.position - Vec3::new(0.0, 1.6, -DISTANCE_M)).length() < 1e-4);
        assert!((panel.primary().width / panel.primary().height - 16.0 / 9.0).abs() < 1e-4);
    }

    #[test]
    fn grip_stick_pushes_the_panel_and_scales_it() {
        let mut panel = DesktopPanel::new(1.0);
        let head = head_looking_forward();
        panel.update(
            head,
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let hand = panel.primary().pose;
        panel.update(
            head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let start = panel.primary().pose.position;
        let width = panel.primary().width;
        let start_distance = (start - head.position).length();

        panel.update(
            head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::Y],
            1.0,
        );
        let pushed = panel.primary().pose.position - head.position;
        assert!(pushed.length() > start_distance + 0.4);
        assert!((pushed.normalize() - (start - head.position).normalize()).length() < 1e-3);
        assert!((panel.primary().width - width).abs() < 1e-3);
        panel.update(
            head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        assert!((panel.primary().pose.position - (head.position + pushed)).length() < 1e-4);

        let far = pushed.length();
        panel.update(
            head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::NEG_Y],
            1.0,
        );
        assert!((panel.primary().pose.position - head.position).length() < far - 0.4);

        let before = panel.primary().width;
        panel.update(
            head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::X],
            1.0,
        );
        assert!(panel.primary().width > before * 1.3);
        let grown = panel.primary().width;
        panel.update(
            head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::NEG_X],
            1.0,
        );
        assert!(panel.primary().width < grown * 0.7);
    }

    #[test]
    fn pushing_with_an_unnormalized_hand_keeps_the_panel_orientation_unit() {
        // Runtime poses are not exactly unit. Each push frame folds the hand into the grab
        // offset again, and OpenXR rejects a layer pose whose rotation is not unit length, so the
        // panel's quaternion must not drift.
        let mut panel = DesktopPanel::new(16.0 / 9.0);
        let head = head_looking_forward();
        panel.update(
            head,
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let hand = Pose {
            orientation: Quat::from_rotation_y(0.3) * (1.0 + 1e-5),
            position: Vec3::new(0.2, 1.2, -0.4),
        };
        for stick in [Vec2::Y, Vec2::X, Vec2::NEG_X, Vec2::NEG_Y] {
            for _ in 0..400 {
                panel.update(
                    head,
                    [None, Some(hand)],
                    [false, true],
                    [Vec2::ZERO, stick],
                    1.0 / 72.0,
                );
            }
        }
        let err = (panel.primary().pose.orientation.length() - 1.0).abs();
        assert!(err < 1e-5, "{err}");
    }

    #[test]
    fn pulling_the_panel_inside_the_hand_still_hits_where_it_is_aimed() {
        let mut panel = DesktopPanel::new(1.0);
        let head = head_looking_forward();
        panel.update(
            head,
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let hand = panel.primary().pose;
        panel.update(
            head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let width = panel.primary().width;
        // Far, then huge, then back in close, then small again. The hand stays where the grab started.
        for _ in 0..40 {
            panel.update(
                head,
                [None, Some(hand)],
                [false, true],
                [Vec2::ZERO, Vec2::Y],
                0.1,
            );
        }
        for _ in 0..40 {
            panel.update(
                head,
                [None, Some(hand)],
                [false, true],
                [Vec2::ZERO, Vec2::X],
                0.1,
            );
        }
        for _ in 0..80 {
            panel.update(
                head,
                [None, Some(hand)],
                [false, true],
                [Vec2::ZERO, Vec2::NEG_Y],
                0.1,
            );
        }
        for _ in 0..80 {
            panel.update(
                head,
                [None, Some(hand)],
                [false, true],
                [Vec2::ZERO, Vec2::NEG_X],
                0.1,
            );
        }
        panel.update(
            head,
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        assert!(
            (panel.primary().pose.position - head.position).length()
                < (hand.position - head.position).length() - 0.2
        );
        assert!((panel.primary().width - width).abs() < width);

        let aim = aim_through(hand.position, panel.primary().pose.position);
        panel.poll_pointer([None, Some(aim)], [false, false], [false, false]);
        let ray = panel.aim_markers()[1].unwrap();
        assert!(ray.hit);
        let normal = panel.primary().pose.orientation * Vec3::Z;
        let depth = (ray.end - panel.primary().pose.position).dot(normal);
        assert!(depth.abs() < 1e-3, "{depth}");
        let cursor = panel.poll_cursor([None, Some(aim)]).unwrap();
        assert!((cursor.x - 0.5).abs() < 1e-2, "{}", cursor.x);
        assert!((cursor.y - 0.5).abs() < 1e-2, "{}", cursor.y);

        // The grab leaves the controller pointed forward, so the picture is behind that ray.
        panel.poll_pointer([None, Some(hand)], [false, false], [false, false]);
        let ray = panel.aim_markers()[1].unwrap();
        assert!(ray.hit);
        let depth = (ray.end - panel.primary().pose.position).dot(normal);
        assert!(depth.abs() < 1e-3, "{depth}");
        assert!((ray.origin - ray.end).length() < 1e-4);
        let (x, y) = panel.hit(hand).unwrap();
        assert!((x - 0.5).abs() < 1e-2, "{x}");
        assert!((y - 0.5).abs() < 1e-2, "{y}");

        // Pointing the controller down must not send the ring off the near picture.
        let mut down = hand;
        down.orientation = Quat::from_rotation_arc(Vec3::NEG_Z, Vec3::NEG_Y);
        panel.poll_pointer([None, Some(down)], [false, false], [false, false]);
        let ray = panel.aim_markers()[1].unwrap();
        assert!(ray.hit);
        let depth = (ray.end - panel.primary().pose.position).dot(normal);
        assert!(depth.abs() < 1e-3, "{depth}");
        let (x, y) = panel.hit(down).unwrap();
        assert!((x - 0.5).abs() < 1e-2 && (y - 0.5).abs() < 1e-2, "{x} {y}");
    }

    #[test]
    fn pointing_away_from_a_panel_in_front_does_not_hit_the_back_of_the_ray() {
        let panel = placed_panel();
        let aim = Pose {
            position: panel.primary().pose.position
                + panel.primary().pose.orientation * Vec3::Z * 0.3,
            orientation: Quat::from_rotation_y(std::f32::consts::PI),
        };
        assert!(panel.hit(aim).is_none());
    }

    #[test]
    fn a_panel_in_front_of_the_controller_wins_over_one_behind_it() {
        let mut panel = placed_panel();
        duplicate(&mut panel);
        let forward = panel.primary().pose.orientation * Vec3::NEG_Z;
        let head = panel.head.position;
        panel.copies_mut()[0].state.pose.position = head + forward * 0.3;
        panel.primary_mut().pose.position = head + forward * 2.0;
        let aim = Pose {
            position: head + forward * 0.8,
            orientation: panel.primary().pose.orientation,
        };
        assert_eq!(panel.raycast(aim).unwrap().panel, PANEL_ID);
    }

    #[test]
    fn the_ring_sits_on_the_panel_the_ray_hits() {
        let mut panel = placed_panel();
        let aim = aim_through(panel.head.position, panel.primary().pose.position);
        panel.poll_pointer([None, Some(aim)], [false, false], [false, false]);
        let ray = panel.aim_markers()[1].unwrap();
        let normal = panel.primary().pose.orientation * Vec3::Z;
        let depth = (ray.end - panel.primary().pose.position).dot(normal);
        assert!(depth.abs() < 1e-4, "{depth}");

        duplicate(&mut panel);
        let copy = &panel.copies()[0];
        let drawn = drawn_pose(copy.state.pose, SURFACE_BIAS_M).position;
        let aim = aim_through(panel.head.position, drawn);
        panel.poll_pointer([None, Some(aim)], [false, false], [false, false]);
        let ray = panel.aim_markers()[1].unwrap();
        assert!(
            (ray.end - drawn).length() < 1e-3,
            "{}",
            (ray.end - drawn).length()
        );
        let cursor = panel.poll_cursor([None, Some(aim)]).unwrap();
        assert!((cursor.x - 0.5).abs() < 1e-3 && (cursor.y - 0.5).abs() < 1e-3);
    }

    #[test]
    fn one_hand_grab_eases_after_the_controller() {
        let mut panel = DesktopPanel::new(1.0);
        let head = head_looking_forward();
        let idle = [Vec2::ZERO, Vec2::ZERO];
        panel.update(head, [None, None], [false, false], idle, 0.01);
        let hand = panel.primary().pose;
        panel.update(head, [None, Some(hand)], [false, true], idle, 0.01);
        let moved = Pose {
            position: hand.position + Vec3::new(0.3, 0.1, 0.0),
            ..hand
        };
        let gap = |panel: &DesktopPanel| (panel.primary().pose.position - moved.position).length();
        let start = gap(&panel);
        panel.update(head, [None, Some(moved)], [false, true], idle, 1.0 / 72.0);
        let after_frame = gap(&panel);
        assert!(
            after_frame > 0.5 * start && after_frame < 0.9 * start,
            "{after_frame}"
        );
        for _ in 0..72 {
            panel.update(head, [None, Some(moved)], [false, true], idle, 1.0 / 72.0);
        }
        assert!(gap(&panel) < 1e-4, "{}", gap(&panel));
    }

    #[test]
    fn two_hands_scale_with_their_distance() {
        let mut panel = DesktopPanel::new(1.0);
        let head = head_looking_forward();
        panel.update(
            head,
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let center = panel.primary().pose.position;
        let width = panel.primary().width;
        let left = Pose {
            position: center + Vec3::new(-0.2, 0.0, 0.0),
            ..Pose::IDENTITY
        };
        let right = Pose {
            position: center + Vec3::new(0.2, 0.0, 0.0),
            ..Pose::IDENTITY
        };
        panel.update(
            head,
            [Some(left), Some(right)],
            [true, true],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let left = Pose {
            position: center + Vec3::new(-0.4, 0.0, 0.0),
            ..left
        };
        let right = Pose {
            position: center + Vec3::new(0.4, 0.0, 0.0),
            ..right
        };
        panel.update(
            head,
            [Some(left), Some(right)],
            [true, true],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        assert!(
            (panel.primary().width - width * 2.0).abs() < 1e-3,
            "{}",
            panel.primary().width
        );
        assert!((panel.primary().pose.position - center).length() < 1e-3);
    }

    fn aim_through(origin: Vec3, target: Vec3) -> Pose {
        Pose {
            position: origin,
            orientation: Quat::from_rotation_arc(Vec3::NEG_Z, (target - origin).normalize()),
        }
    }

    fn placed_panel_with_aspect(aspect: f32) -> DesktopPanel {
        let mut panel = DesktopPanel::new(aspect);
        panel.update(
            head_looking_forward(),
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        panel
    }

    #[test]
    fn aim_at_the_center_is_the_middle_of_the_picture() {
        let panel = placed_panel_with_aspect(16.0 / 9.0);
        let hit = panel
            .hit(aim_through(
                Vec3::new(0.0, 1.6, 0.0),
                panel.primary().pose.position,
            ))
            .unwrap();
        assert!((hit.0 - 0.5).abs() < 1e-3, "{}", hit.0);
        assert!((hit.1 - 0.5).abs() < 1e-3, "{}", hit.1);
    }

    #[test]
    fn aim_at_the_corners_matches_the_picture() {
        let mut panel = placed_panel_with_aspect(16.0 / 9.0);
        panel.primary_mut().look.curve = PanelCurve::Fixed(0.0);
        let origin = Vec3::new(0.0, 1.6, 0.2);
        let right = panel.primary().pose.orientation * Vec3::X;
        let up = panel.primary().pose.orientation * Vec3::Y;
        let top_left = panel.primary().pose.position - right * panel.primary().width * 0.5
            + up * panel.primary().height * 0.5;
        let bottom_right = panel.primary().pose.position + right * panel.primary().width * 0.5
            - up * panel.primary().height * 0.5;
        let (u, v) = panel.hit(aim_through(origin, top_left)).unwrap();
        assert!(u < 0.02 && v < 0.02, "{u} {v}");
        let (u, v) = panel.hit(aim_through(origin, bottom_right)).unwrap();
        assert!(u > 0.98 && v > 0.98, "{u} {v}");
    }

    #[test]
    fn a_curved_panel_is_hit_on_the_arc_not_the_flat_edge() {
        let mut panel = placed_panel();
        panel.primary_mut().look.curve = PanelCurve::Fixed(90.0);
        let half = curve_half_angle(90.0);
        let origin =
            panel.primary().pose.position + panel.primary().pose.orientation * Vec3::Z * 1.5;
        let center = surface_point(
            panel.primary().pose,
            panel.primary().width,
            panel.primary().height,
            half,
            0.0,
            0.0,
        );
        let edge = surface_point(
            panel.primary().pose,
            panel.primary().width,
            panel.primary().height,
            half,
            1.0,
            0.0,
        );
        let flat_edge = surface_point(
            panel.primary().pose,
            panel.primary().width,
            panel.primary().height,
            0.0,
            1.0,
            0.0,
        );
        let (u, v) = panel.hit(aim_through(origin, center)).unwrap();
        assert!((u - 0.5).abs() < 1e-3 && (v - 0.5).abs() < 1e-3, "{u} {v}");
        let (u, _) = panel.hit(aim_through(origin, edge)).unwrap();
        assert!(u > 0.98, "{u}");
        let held = panel.point_on_panel(PANEL_ID, u, 0.5);
        let forward = panel.primary().pose.orientation * Vec3::Z;
        assert!(
            (held - panel.primary().pose.position).dot(forward) > 0.05,
            "a held click on the edge sat on the flat plane"
        );
        assert!(panel.hit(aim_through(origin, flat_edge)).is_none());

        panel.toggle_menu();
        let minus = panel.key_x(RowPart::Minus);
        let plus = panel.key_x(RowPart::Plus);
        let y = panel.curve_row_y();
        click_menu_at(&mut panel, minus, y);
        assert_eq!(panel.primary().look.curve, PanelCurve::Fixed(85.0));
        click_menu_at(&mut panel, plus, y);
        assert_eq!(panel.primary().look.curve, PanelCurve::Fixed(90.0));
        assert!((panel.panel_half_angle(PANEL_ID) - half).abs() < 1e-5);
        // Clicking the middle of the Curve row returns to Auto.
        click_menu_at(&mut panel, 0.0, y);
        assert_eq!(panel.primary().look.curve, PanelCurve::Auto);
    }

    #[test]
    fn auto_curve_adapts_to_width_distance_aspect_and_resolution() {
        // Default panel look is Auto.
        assert_eq!(PanelLook::default().curve, PanelCurve::Auto);

        // Step track: Auto <-> 0° <-> 5° <-> ... <-> 90°.
        assert_eq!(step_panel_curve(PanelCurve::Auto, -1), PanelCurve::Auto);
        assert_eq!(
            step_panel_curve(PanelCurve::Auto, 1),
            PanelCurve::Fixed(0.0)
        );
        assert_eq!(
            step_panel_curve(PanelCurve::Fixed(0.0), -1),
            PanelCurve::Auto
        );
        assert_eq!(
            step_panel_curve(PanelCurve::Fixed(0.0), 1),
            PanelCurve::Fixed(5.0)
        );
        assert_eq!(
            step_panel_curve(PanelCurve::Fixed(90.0), 1),
            PanelCurve::Fixed(90.0)
        );

        // Standard 16:9 1080p at default 1.35 m distance lands in the ~40–50° sweet spot.
        let deg_1080p = auto_curve_deg(1.28, 0.72, DISTANCE_M, Some(1920));
        assert!((40.0..=50.0).contains(&deg_1080p), "1080p={deg_1080p}");

        // Higher horizontal resolution (4K) nudges the wrap closer to exact constant distance.
        let deg_4k = auto_curve_deg(1.28, 0.72, DISTANCE_M, Some(3840));
        assert!(deg_4k > deg_1080p && deg_4k <= 52.0, "4k={deg_4k}");

        // Ultrawide 21:9 curves more than 16:9 at the same distance; pushing farther flattens it.
        let deg_ultrawide = auto_curve_deg(1.72, 0.72, DISTANCE_M, Some(3440));
        assert!(deg_ultrawide > deg_4k, "ultrawide={deg_ultrawide}");
        let deg_far = auto_curve_deg(1.28, 0.72, 4.0, Some(1920));
        assert!(deg_far < deg_1080p * 0.5, "far={deg_far}");

        // Portrait windows damp curvature; tiny/distant panels snap cleanly to flat (0°).
        let deg_portrait = auto_curve_deg(0.405, 0.72, DISTANCE_M, Some(1080));
        assert!(deg_portrait < 12.0, "portrait={deg_portrait}");
        assert_eq!(auto_curve_deg(0.20, 0.40, 6.0, Some(640)), 0.0);
    }
    #[test]
    fn aim_past_the_edge_does_not_hit() {
        let panel = placed_panel();
        let beside = panel.primary().pose.position + Vec3::new(panel.primary().width, 0.0, 0.0);
        assert!(
            panel
                .hit(aim_through(Vec3::new(0.0, 1.6, 0.0), beside))
                .is_none()
        );
    }

    #[test]
    fn trigger_click_follows_the_thumb() {
        let mut panel = placed_panel();
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.primary().pose.position);
        let aims = [None, Some(aim)];
        let press = panel.poll_pointer(aims, [false, true], [false, false]);
        assert_eq!(press.len(), 1);
        assert!(!press[0].right_button && press[0].pressed);
        assert!(
            panel
                .poll_pointer(aims, [false, true], [false, true])
                .is_empty()
        );
        let release = panel.poll_pointer(aims, [false, false], [false, true]);
        assert_eq!(release.len(), 1);
        assert!(!release[0].right_button && !release[0].pressed);

        let right = panel.poll_pointer(aims, [false, true], [false, true]);
        assert!(right[0].right_button && right[0].pressed);
    }

    #[test]
    fn stick_up_scrolls_at_the_hit() {
        let mut panel = placed_panel();
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.primary().pose.position);
        let scroll = panel
            .poll_scroll([None, Some(aim)], [Vec2::ZERO, Vec2::Y], 0.05)
            .unwrap();
        assert!((scroll.x - 0.5).abs() < 1e-3 && (scroll.y - 0.5).abs() < 1e-3);
        assert!(scroll.wheel_x.abs() < 1e-3);
        assert!(
            (scroll.wheel_y - SCROLL_NOTCHES_PER_SEC * WHEEL_NOTCH * 0.05).abs() < 1e-2,
            "{}",
            scroll.wheel_y
        );
        assert!(
            panel
                .poll_scroll([None, Some(aim)], [Vec2::ZERO, Vec2::new(0.0, 0.1)], 0.05)
                .is_none()
        );
    }

    #[test]
    fn both_sticks_add_and_the_later_hand_places_the_cursor() {
        let mut panel = placed_panel();
        let center = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.primary().pose.position);
        let right = panel.primary().pose.orientation * Vec3::X;
        let up = panel.primary().pose.orientation * Vec3::Y;
        let corner = panel.primary().pose.position - right * panel.primary().width * 0.5
            + up * panel.primary().height * 0.5;
        let corner_aim = aim_through(Vec3::new(0.0, 1.6, 0.2), corner);
        let one = panel
            .poll_scroll([Some(center), None], [Vec2::Y, Vec2::ZERO], 0.05)
            .unwrap();
        let both = panel
            .poll_scroll([Some(center), Some(corner_aim)], [Vec2::Y, Vec2::X], 0.05)
            .unwrap();
        assert!((both.wheel_y - one.wheel_y).abs() < 1e-2);
        assert!((both.wheel_x - one.wheel_y).abs() < 1e-2);
        assert!(both.x < 0.02 && both.y < 0.02, "{} {}", both.x, both.y);
    }

    #[test]
    fn a_stick_off_the_picture_does_not_scroll() {
        let mut panel = placed_panel();
        let beside = panel.primary().pose.position + Vec3::new(panel.primary().width, 0.0, 0.0);
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), beside);
        assert!(
            panel
                .poll_scroll([Some(aim), None], [Vec2::Y, Vec2::ZERO], 0.05)
                .is_none()
        );
    }

    #[test]
    fn the_hand_resizing_the_panel_does_not_also_scroll() {
        let mut panel = DesktopPanel::new(1.0);
        let head = head_looking_forward();
        panel.update(
            head,
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let hand = Pose {
            position: panel.primary().pose.position + Vec3::new(0.0, 0.0, 0.2),
            ..Pose::IDENTITY
        };
        panel.update(
            head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::Y],
            0.01,
        );
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.primary().pose.position);
        assert!(
            panel
                .poll_scroll([None, Some(aim)], [Vec2::ZERO, Vec2::Y], 0.05)
                .is_none()
        );
        let scroll = panel
            .poll_scroll([Some(aim), Some(aim)], [Vec2::X, Vec2::Y], 0.05)
            .unwrap();
        assert!(scroll.wheel_y.abs() < 1e-3);
        assert!(scroll.wheel_x > 0.0);
    }

    #[test]
    fn one_ray_tracks_the_cursor_and_none_does_not() {
        let mut panel = placed_panel();
        let center = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.primary().pose.position);
        let cursor = panel.poll_cursor([None, Some(center)]).unwrap();
        assert!((cursor.x - 0.5).abs() < 1e-3, "{}", cursor.x);
        let shifted = panel.primary().pose.position + Vec3::X * 0.08;
        let moved = aim_through(Vec3::new(0.0, 1.6, 0.0), shifted);
        let next = panel.poll_cursor([None, Some(moved)]).unwrap();
        assert!(next.x > cursor.x, "{} {}", next.x, cursor.x);
        let beside = panel.primary().pose.position + Vec3::new(panel.primary().width, 0.0, 0.0);
        let miss = aim_through(Vec3::new(0.0, 1.6, 0.0), beside);
        assert!(panel.poll_cursor([Some(miss), None]).is_none());
    }

    #[test]
    fn both_rays_arriving_together_follow_the_right_hand() {
        let mut panel = placed_panel();
        let (left, right) = split_aims(&panel);
        let cursor = panel.poll_cursor([Some(left), Some(right)]).unwrap();
        assert!(cursor.x > 0.7, "{}", cursor.x);
    }

    #[test]
    fn the_ray_that_entered_later_owns_the_cursor() {
        let mut panel = placed_panel();
        let (left, right) = split_aims(&panel);
        let first = panel.poll_cursor([Some(left), None]).unwrap();
        assert!((first.x - 0.5).abs() < 1e-3, "{}", first.x);
        let right_entered = panel.poll_cursor([Some(left), Some(right)]).unwrap();
        assert!(right_entered.x > 0.7, "{}", right_entered.x);

        let mut panel = placed_panel();
        let (left, right) = split_aims(&panel);
        panel.poll_cursor([None, Some(right)]).unwrap();
        let left_entered = panel.poll_cursor([Some(left), Some(right)]).unwrap();
        assert!((left_entered.x - 0.5).abs() < 1e-3, "{}", left_entered.x);
    }

    #[test]
    fn the_hand_that_clicked_last_owns_the_cursor() {
        let mut panel = placed_panel();
        let (left, right) = split_aims(&panel);
        panel.poll_cursor([Some(left), Some(right)]).unwrap();
        panel.poll_pointer([Some(left), Some(right)], [true, false], [false, false]);
        assert!(panel.poll_cursor([Some(left), Some(right)]).is_none());
        panel.poll_pointer([Some(left), Some(right)], [false, false], [false, false]);
        let after_click = panel.poll_cursor([Some(left), Some(right)]).unwrap();
        assert!((after_click.x - 0.5).abs() < 1e-3, "{}", after_click.x);

        let beside = panel.primary().pose.position + Vec3::new(panel.primary().width, 0.0, 0.0);
        let miss = aim_through(Vec3::new(0.0, 1.6, 0.0), beside);
        let only_right = panel.poll_cursor([Some(miss), Some(right)]).unwrap();
        assert!(only_right.x > 0.7, "{}", only_right.x);

        let left_returns = panel.poll_cursor([Some(left), Some(right)]).unwrap();
        assert!((left_returns.x - 0.5).abs() < 1e-3, "{}", left_returns.x);
    }

    fn split_aims(panel: &DesktopPanel) -> (Pose, Pose) {
        let left = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.primary().pose.position);
        let right_point = panel.primary().pose.position
            + panel.primary().pose.orientation * Vec3::X * panel.primary().width * 0.25;
        let right = aim_through(Vec3::new(0.0, 1.6, 0.0), right_point);
        (left, right)
    }

    #[test]
    fn capture_tap_opens_the_menu_on_the_panel_being_looked_at() {
        let mut panel = placed_panel();
        assert!(panel.menu_quads().is_empty());
        panel.toggle_menu();
        assert!(panel.menu_open());
        panel.toggle_menu();
        assert!(!panel.menu_open());
        assert!(panel.menu_quads().is_empty());
    }

    #[test]
    fn the_menu_follows_the_eyes_rather_than_the_head() {
        let mut panel = placed_panel();
        let beside = panel.primary().pose.position + Vec3::new(panel.primary().width, 0.0, 0.0);
        panel.set_gaze(Some(aim_through(panel.head.position, beside)));
        panel.toggle_menu();
        assert!(!panel.menu_open());

        panel.set_gaze(Some(aim_through(
            panel.head.position,
            panel.primary().pose.position,
        )));
        panel.toggle_menu();
        assert!(panel.menu_open());

        let away = Pose {
            orientation: Quat::from_rotation_y(std::f32::consts::PI),
            ..panel.head
        };
        panel.update(
            away,
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        panel.toggle_menu();
        assert!(!panel.menu_open());
    }

    #[test]
    fn capture_tap_does_nothing_when_looking_away_and_closes_from_anywhere() {
        let mut panel = placed_panel();
        let away = Pose {
            orientation: Quat::from_rotation_y(std::f32::consts::PI),
            ..panel.head
        };
        panel.update(
            away,
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        panel.toggle_menu();
        assert!(!panel.menu_open());

        panel.update(
            head_looking_forward(),
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        panel.toggle_menu();
        assert!(panel.menu_open());
        panel.update(
            away,
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        panel.toggle_menu();
        assert!(!panel.menu_open());
    }

    #[test]
    fn a_click_on_the_open_menu_does_not_reach_the_desktop() {
        let mut panel = placed_panel();
        panel.toggle_menu();
        // The title, where no control is.
        let (_, bh) = panel.button_size();
        let top = panel.menu_height_rows() * bh * 0.5;
        let aim = menu_aim(&panel, 0.0, top - bh * 0.65);
        assert!(
            panel
                .poll_pointer([Some(aim), None], [true, false], [false, false])
                .is_empty()
        );
        assert!(panel.menu_open());
        assert!(panel.menu_quads().len() > 1);
    }

    #[test]
    fn opening_the_menu_releases_a_held_click() {
        let mut panel = placed_panel();
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.primary().pose.position);
        let press = panel.poll_pointer([Some(aim), None], [true, false], [false, false]);
        assert!(press[0].pressed);
        panel.toggle_menu();
        let release = panel.poll_pointer([Some(aim), None], [true, false], [false, false]);
        assert_eq!(release.len(), 1);
        assert!(!release[0].pressed);
        assert!(panel.menu_open());
    }

    #[test]
    fn clicking_another_panel_closes_the_menu() {
        let mut panel = placed_panel();
        panel.toggle_menu();
        assert!(panel.note_panel_click(Some(1)));
        assert!(!panel.menu_open());
        assert!(!panel.note_panel_click(Some(1)));
    }

    fn duplicate(panel: &mut DesktopPanel) {
        panel.toggle_menu();
        let y = panel.button_center_y(DUPLICATE_BUTTON);
        let point = panel.primary().pose.position + panel.primary().pose.orientation * Vec3::Y * y;
        let aim = aim_through(panel.head.position, point);
        panel.poll_pointer([Some(aim), None], [true, false], [false, false]);
    }

    #[test]
    fn duplicate_panel_puts_a_smaller_copy_just_in_front_of_it() {
        let mut panel = placed_panel();
        duplicate(&mut panel);
        assert!(!panel.menu_open());
        assert_eq!(panel.copies().len(), 1);
        panel.set_streams(DesktopStreams {
            sources: panel.sources.clone(),
            streams: vec![DesktopStreamInfo {
                stream: 0,
                width: 2560,
                height: 1440,
                regions: vec![(StreamSourceId::Monitor(0), [0.0, 0.0, 1.0, 1.0])],
                foveation: None,
                views: [1, 1],
            }],
        });
        assert_eq!(panel.panel_pictures().len(), 2);
        let copy = &panel.copies()[0];
        let normal = panel.primary().pose.orientation * Vec3::Z;
        let offset = copy.state.pose.position - panel.primary().pose.position;
        let forward = offset.dot(normal);
        assert!(forward > 0.02 && forward < 0.1, "{forward}");
        assert!(
            (offset - normal * forward).length() < 1e-4,
            "stays centered on the original"
        );
        assert!(
            copy.state
                .pose
                .orientation
                .angle_between(panel.primary().pose.orientation)
                < 1e-4
        );
        assert!((copy.state.width - panel.primary().width * DUPLICATE_SCALE).abs() < 1e-4);
        assert!(
            (copy.state.width / copy.state.height - panel.primary().width / panel.primary().height)
                .abs()
                < 1e-4
        );

        // The center now picks the copy, and the original's rim still shows around it.
        let head = panel.head.position;
        let center = aim_through(head, panel.primary().pose.position);
        assert_eq!(panel.raycast(center).unwrap().panel, copy.id);
        let rim = panel.primary().pose.position
            + panel.primary().pose.orientation * Vec3::X * panel.primary().width * 0.48;
        assert_eq!(
            panel.raycast(aim_through(head, rim)).unwrap().panel,
            PANEL_ID
        );
    }

    /// A 1 m wide panel 2 m from the origin, `yaw_deg` to the left of straight ahead, facing it.
    fn panel_at_yaw(yaw_deg: f32) -> Pose {
        let orientation = Quat::from_rotation_y(yaw_deg.to_radians());
        Pose {
            orientation,
            position: orientation * Vec3::NEG_Z * 2.0,
        }
    }

    #[test]
    fn a_panel_stays_in_view_until_it_is_past_the_margin() {
        let head = Pose::IDENTITY;
        let fov = Fov {
            left: -50f32.to_radians(),
            right: 50f32.to_radians(),
            up: 45f32.to_radians(),
            down: -45f32.to_radians(),
        };
        let seen = |yaw_deg: f32| in_view(head, fov, panel_at_yaw(yaw_deg), 1.0, 0.6, 0.0);
        assert!(seen(0.0));
        // Its center past the view's edge, but within the margin.
        assert!(seen(65.0));
        assert!(seen(-65.0));
        // Its near edge, about 14° from its center, past the margin too.
        assert!(!seen(90.0));
        assert!(!seen(-90.0));
        assert!(!seen(180.0));
    }

    #[test]
    fn the_gaze_angle_is_to_the_nearest_point_of_the_panel() {
        let panel = panel_at_yaw(0.0);
        let gaze_at = |yaw_deg: f32| Pose {
            orientation: Quat::from_rotation_y(yaw_deg.to_radians()),
            position: Vec3::ZERO,
        };
        assert_eq!(gaze_angle(gaze_at(10.0), panel, 1.0, 0.6, 0.0), 0.0);
        // 30° to the side, minus the half panel's 14° from its center.
        let beside = gaze_angle(gaze_at(30.0), panel, 1.0, 0.6, 0.0).to_degrees();
        let edge = (0.5f32 / 2.0).atan().to_degrees();
        assert!((beside - (30.0 - edge)).abs() < 0.5, "{beside}");
        // Looking away from it, it is as far from the gaze as a panel gets.
        let behind = gaze_angle(gaze_at(180.0), panel, 1.0, 0.6, 0.0).to_degrees();
        assert!(behind > 160.0, "{behind}");
    }

    #[test]
    fn a_source_spans_the_angle_of_its_widest_panel() {
        let mut panel = placed_panel();
        panel.primary_mut().look.curve = PanelCurve::Fixed(0.0);
        duplicate(&mut panel);
        let distance = (panel.primary().pose.position - panel.head.position).length();
        let facing = 2.0 * (panel.primary().width * 0.5 / distance).atan();
        // The copy is smaller and only a little closer, so the original sets the span.
        let needs = panel.source_needs();
        assert_eq!(needs.len(), 1);
        assert_eq!(needs[0].source, StreamSourceId::Monitor(0));
        assert!(
            (needs[0].span - facing).abs() < 1e-4,
            "{} {facing}",
            needs[0].span
        );

        // Turned 60° away, the same panel spans much less.
        let turned = Pose {
            orientation: Quat::from_rotation_y(60f32.to_radians()),
            position: panel.primary().pose.position,
        };
        let slanted = long_edge_span(
            panel.head.position,
            turned,
            panel.primary().width,
            panel.primary().height,
            0.0,
        );
        assert!(slanted < facing * 0.6, "{slanted} {facing}");
    }

    #[test]
    fn eye_tracking_sizes_the_sharp_area_and_thins_panels_the_eyes_are_away_from() {
        let mut panel = placed_panel();
        // The head direction says little about the eyes: nothing is claimed without them.
        let need = panel.source_needs()[0];
        assert_eq!((need.fovea, need.density), (None, 1.0));

        // Eyes on the panel: the sharp radius over what the panel spans, at full density.
        panel.set_gaze(Some(panel.head));
        let need = panel.source_needs()[0];
        let radius = FOVEA_DEG.to_radians() / need.span;
        assert!(
            (need.fovea.unwrap() - radius).abs() < 1e-6,
            "{:?} {radius}",
            need.fovea
        );
        assert!(need.density > 0.9, "{}", need.density);

        // Eyes far to the side: the panel needs less, by its nearest point's angle.
        panel.set_gaze(Some(Pose {
            orientation: panel.head.orientation * Quat::from_rotation_y(90f32.to_radians()),
            position: panel.head.position,
        }));
        let need = panel.source_needs()[0];
        assert!(need.gaze_angle.to_degrees() > 30.0, "{}", need.gaze_angle);
        assert_eq!(need.density, peripheral_density(need.gaze_angle));
        assert!(need.density < 0.7, "{}", need.density);
    }

    #[test]
    fn a_panel_away_from_the_eyes_needs_less_but_never_less_than_the_floor() {
        assert_eq!(peripheral_density(0.0), 1.0);
        assert!((peripheral_density(15f32.to_radians()) - 1.0 / 1.5).abs() < 1e-6);
        assert_eq!(
            peripheral_density(30f32.to_radians()),
            PERIPHERAL_MIN_DENSITY
        );
        assert_eq!(
            peripheral_density(180f32.to_radians()),
            PERIPHERAL_MIN_DENSITY
        );
    }

    /// Grab where the panel is, then turn the hand by `turn` and move it by `shift`, and wait
    /// for the easing to settle.
    fn grab_and_move(panel: &mut DesktopPanel, turn: Quat, shift: Vec3) {
        let head = panel.head;
        let hand = panel.primary().pose;
        let idle = [Vec2::ZERO, Vec2::ZERO];
        panel.update(head, [None, None], [false, false], idle, 0.01);
        panel.update(head, [None, Some(hand)], [false, true], idle, 0.01);
        let moved = Pose {
            orientation: turn * hand.orientation,
            position: hand.position + shift,
        };
        panel.update(head, [None, Some(moved)], [false, true], idle, 1.0);
        panel.update(head, [None, None], [false, false], idle, 0.01);
    }

    fn click_rotation_checkbox(panel: &mut DesktopPanel) {
        panel.toggle_menu();
        assert!(panel.menu_open());
        let y = panel.button_center_y(ROTATION_BUTTON);
        click_menu_y(panel, y);
        assert!(panel.menu_open());
        panel.toggle_menu();
    }

    #[test]
    fn held_panels_face_the_head_until_rotation_is_allowed() {
        use balvr_common::glam::EulerRot;
        let (yaw, pitch, roll) = (0.4, 0.3, 0.5);
        let turn = Quat::from_euler(EulerRot::YXZ, yaw, pitch, roll);
        let level = Quat::from_euler(EulerRot::YXZ, yaw, pitch, 0.0);

        // The wrist turn is ignored. Moved up and to the side, the picture tilts and turns to face
        // the head, and its top edge stays level.
        let mut panel = placed_panel();
        assert!(!panel.primary().allow_rotation);
        let start = panel.primary().pose;
        grab_and_move(&mut panel, turn, Vec3::new(0.6, 0.5, 0.0));
        let toward_head = (panel.head.position - panel.primary().pose.position).normalize();
        let facing = panel.primary().pose.orientation * Vec3::Z;
        assert!(
            (facing - toward_head).length() < 1e-3,
            "{facing} vs {toward_head}"
        );
        assert!((panel.primary().pose.orientation * Vec3::X).y.abs() < 1e-4);

        panel.primary_mut().pose = start;
        click_rotation_checkbox(&mut panel);
        assert!(panel.primary().allow_rotation);
        grab_and_move(&mut panel, turn, Vec3::ZERO);
        let angle = panel.primary().pose.orientation.angle_between(turn);
        assert!(angle < 1e-3, "allowed rotation copies the hand: {angle}");

        duplicate(&mut panel);
        assert!(panel.copies()[0].state.allow_rotation);
        panel.poll_pointer([None, None], [false, false], [false, false]);
        // Move the copy off the original so the original's checkbox is not behind it.
        let delta = panel.primary().pose.orientation * Vec3::X * panel.primary().width * 1.2;
        panel.copies_mut()[0].state.pose.position += delta;

        panel.set_gaze(Some(aim_through(
            panel.head.position,
            panel.primary().pose.position,
        )));
        click_rotation_checkbox(&mut panel);
        assert!(!panel.primary().allow_rotation);
        let angle = panel.primary().pose.orientation.angle_between(level);
        assert!(angle < 1e-3, "unchecking levels the panel at once: {angle}");
        assert!(panel.copies()[0].state.allow_rotation);
    }

    #[test]
    fn a_panel_facing_straight_up_keeps_its_heading_when_leveled() {
        let facing_up =
            Quat::from_rotation_y(0.7) * Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2);
        let leveled = without_roll(facing_up);
        assert!(leveled.angle_between(facing_up) < 1e-3);
        assert!(((leveled * Vec3::X).y).abs() < 1e-4);
    }

    #[test]
    fn source_picker_keeps_every_row_reachable_on_resized_panels() {
        for width in [MIN_WIDTH_M, 1.28, MAX_WIDTH_M] {
            for aspect in [0.25, 16.0 / 9.0, 4.0] {
                let mut panel = placed_panel();
                panel.sources = (0..14)
                    .map(|id| DesktopSourceInfo {
                        id: StreamSourceId::Monitor(id),
                        name: format!("Display {id}"),
                        width: 1920,
                        height: 1080,
                    })
                    .collect();
                panel.primary_mut().width = width;
                panel.primary_mut().height = width / aspect;
                panel.menu = Some(OpenMenu {
                    panel: PANEL_ID,
                    subview: MenuSubview::SourceDropdown {
                        scroll: 0,
                        scroll_accum: 0.0,
                    },
                    hover: None,
                    sweep_accum: 0.0,
                });
                let (bw, bh) = panel.button_size();
                assert!(bw < panel.primary().width);
                for row in 0..DROPDOWN_ROWS {
                    let y = panel.dropdown_row_y(row);
                    assert!(y.abs() + bh * 0.5 < panel.primary().height * 0.5);
                    let aim = aim_through(
                        panel.head.position,
                        panel.primary().pose.position
                            + panel.primary().pose.orientation * Vec3::Y * y,
                    );
                    assert!(
                        panel
                            .poll_pointer([Some(aim), None], [false, false], [false, false])
                            .is_empty()
                    );
                    assert_eq!(panel.menu_hover(), Some(MenuHover::Source(row)));
                }
                for _ in 0..20 {
                    assert!(
                        panel
                            .poll_scroll([None, None], [Vec2::NEG_Y, Vec2::ZERO], 0.1)
                            .is_none()
                    );
                }
                let last = panel.dropdown_row_y(DROPDOWN_ROWS - 1);
                let aim = aim_through(
                    panel.head.position,
                    panel.primary().pose.position
                        + panel.primary().pose.orientation * Vec3::Y * last,
                );
                assert!(
                    panel
                        .poll_pointer([Some(aim), None], [true, false], [false, false])
                        .is_empty()
                );
                assert_eq!(panel.primary().source, StreamSourceId::Monitor(13));
                assert!(!panel.menu_subview().is_dropdown());
                assert!(
                    panel
                        .take_selections()
                        .iter()
                        .any(|selection| selection.source == StreamSourceId::Monitor(13))
                );
            }
        }
    }

    #[test]
    fn clicking_another_panel_beside_the_menu_closes_it() {
        let mut panel = placed_panel();
        duplicate(&mut panel);
        panel.poll_pointer([None, None], [false, false], [false, false]);
        panel.copies_mut()[0].state.pose.position.x += 2.0;
        panel.set_gaze(Some(aim_through(
            panel.head.position,
            panel.primary().pose.position,
        )));
        panel.toggle_menu();
        assert_eq!(panel.menu_panel_id(), Some(PANEL_ID));
        let aim = aim_through(panel.head.position, panel.copies()[0].state.pose.position);
        assert!(
            panel
                .poll_pointer([Some(aim), None], [true, false], [false, false])
                .is_empty()
        );
        assert!(!panel.menu_open());
    }

    #[test]
    fn the_menu_opens_on_the_copy_the_eyes_are_looking_at() {
        let mut panel = placed_panel();
        duplicate(&mut panel);
        panel.set_gaze(Some(aim_through(
            panel.head.position,
            panel.copies()[0].state.pose.position,
        )));
        panel.toggle_menu();
        assert_eq!(panel.menu_panel_id(), Some(panel.copies()[0].id));
        let card = &panel.menu_quads()[0];
        let expected = panel.copies()[0].state.pose.position
            + panel.copies()[0].state.pose.orientation * Vec3::Z * 0.010;
        assert!((card.center - expected).length() < 1e-3);
        assert!(!card.is_label());
    }

    #[test]
    fn choosing_a_window_matches_that_window_and_lists_desktops_first() {
        let mut panel = placed_panel();
        panel.set_streams(DesktopStreams {
            sources: vec![
                DesktopSourceInfo {
                    id: StreamSourceId::Monitor(0),
                    name: "Desktop".into(),
                    width: 1920,
                    height: 1080,
                },
                DesktopSourceInfo {
                    id: StreamSourceId::Window(4),
                    name: "Alpha".into(),
                    width: 400,
                    height: 800,
                },
                DesktopSourceInfo {
                    id: StreamSourceId::Window(9),
                    name: "Zed".into(),
                    width: 800,
                    height: 400,
                },
            ],
            streams: Vec::new(),
        });
        panel.toggle_menu();
        let y = panel.button_center_y(SOURCE_BUTTON);
        let aim = aim_through(
            panel.head.position,
            panel.primary().pose.position + panel.primary().pose.orientation * Vec3::Y * y,
        );
        panel.poll_pointer([Some(aim), None], [true, false], [false, false]);
        assert!(panel.menu_subview().is_dropdown());
        panel.poll_pointer([Some(aim), None], [false, false], [false, false]);
        let row_y = panel.dropdown_row_y(1);
        let row_aim = aim_through(
            panel.head.position,
            panel.primary().pose.position + panel.primary().pose.orientation * Vec3::Y * row_y,
        );
        panel.poll_pointer([Some(row_aim), None], [true, false], [false, false]);
        assert!(!panel.menu_subview().is_dropdown());
        assert_eq!(panel.primary().source, StreamSourceId::Window(4));
        assert!(
            (panel.primary().width / panel.primary().height - 0.5).abs() < 1e-2,
            "{}",
            panel.primary().height
        );
        assert!(
            panel.take_selections().iter().any(
                |select| select.panel == PANEL_ID && select.source == StreamSourceId::Window(4)
            )
        );
    }

    fn switching_catalog() -> DesktopStreams {
        DesktopStreams {
            sources: vec![
                DesktopSourceInfo {
                    id: StreamSourceId::Monitor(0),
                    name: "Desktop".into(),
                    width: 1920,
                    height: 1080,
                },
                DesktopSourceInfo {
                    id: StreamSourceId::Window(4),
                    name: "Discord".into(),
                    width: 800,
                    height: 1000,
                },
            ],
            streams: Vec::new(),
        }
    }

    fn click_menu_y(panel: &mut DesktopPanel, y: f32) {
        click_menu_at(panel, 0.0, y);
    }

    /// The ray through point (`x`, `y`) of the menu's panel, from the head.
    fn menu_aim(panel: &DesktopPanel, x: f32, y: f32) -> Pose {
        let (pose, _, _) = panel.menu_geom().unwrap();
        aim_through(
            panel.head.position,
            pose.position + pose.orientation * Vec3::new(x, y, 0.0),
        )
    }

    fn click_menu_at(panel: &mut DesktopPanel, x: f32, y: f32) {
        let aim = menu_aim(panel, x, y);
        assert!(
            panel
                .poll_pointer([Some(aim), None], [true, false], [false, false])
                .is_empty()
        );
        assert!(
            panel
                .poll_pointer([Some(aim), None], [false, false], [false, false])
                .is_empty()
        );
    }

    /// Opens settings section `section` on panel `id`.
    fn open_section_on(panel: &mut DesktopPanel, id: u64, section: Section) {
        open_menu_on(panel, id);
        let button = match section {
            Section::Picture => COLOR_BUTTON,
            Section::Effect => EFFECT_BUTTON,
        };
        let y = panel.button_center_y(button);
        click_menu_y(panel, y);
        assert_eq!(panel.menu_subview().section(), Some(section));
    }

    fn press_key(panel: &mut DesktopPanel, row: usize, part: RowPart) {
        let (x, y) = (panel.key_x(part), panel.row_y(row));
        click_menu_at(panel, x, y);
    }

    fn press_reset(panel: &mut DesktopPanel) {
        let reset = panel.section_rows(panel.menu_subview().section().unwrap()) - 1;
        let y = panel.row_y(reset);
        click_menu_y(panel, y);
    }

    #[test]
    fn color_keys_step_only_the_menus_panel_and_a_duplicate_keeps_them() {
        let (mut panel, copy) = panel_with_copy_aside();
        open_section_on(&mut panel, PANEL_ID, Section::Picture);
        press_key(&mut panel, 0, RowPart::Plus);
        press_key(&mut panel, 0, RowPart::Plus);
        press_key(&mut panel, 1, RowPart::Minus);
        let changed = panel.panel_look(PANEL_ID).color;
        assert!((changed.brightness - 0.10).abs() < 1e-6);
        assert!((changed.contrast - 0.95).abs() < 1e-6);
        assert_eq!(panel.panel_look(copy).color, PanelColor::default());
        assert!(panel.menu_open());
        let labels = panel.menu_labels();
        assert_eq!(labels[ROW_LABEL_START], "Brightness  +0.10");
        assert_eq!(labels[ROW_LABEL_START + 1], "Contrast  0.95");

        // The keys stop at the ends of the range.
        for _ in 0..30 {
            press_key(&mut panel, 0, RowPart::Minus);
        }
        assert!((panel.panel_look(PANEL_ID).color.brightness + 0.5).abs() < 1e-6);

        // A duplicate starts with the panel's color, then each one changes alone.
        panel.toggle_menu();
        duplicate(&mut panel);
        panel.poll_pointer([None, None], [false, false], [false, false]);
        let second = panel.copies().last().unwrap().id;
        assert_eq!(panel.panel_look(second), panel.panel_look(PANEL_ID));
        panel.copies_mut().last_mut().unwrap().state.pose.position.x -= 2.0;

        open_section_on(&mut panel, PANEL_ID, Section::Picture);
        press_reset(&mut panel);
        assert_eq!(panel.panel_look(PANEL_ID).color, PanelColor::default());
        assert_ne!(panel.panel_look(second).color, PanelColor::default());
    }

    #[test]
    fn the_fastest_panel_sets_its_sources_frame_rate() {
        let (mut panel, copy) = panel_with_copy_aside();
        assert_eq!(panel.panel_source(copy), panel.panel_source(PANEL_ID));
        let max_fps = |panel: &DesktopPanel| panel.source_needs()[0].max_fps;
        assert_eq!(max_fps(&panel), None);

        open_section_on(&mut panel, PANEL_ID, Section::Picture);
        press_key(&mut panel, FRAME_RATE_ROW, RowPart::Minus);
        press_key(&mut panel, FRAME_RATE_ROW, RowPart::Minus);
        assert_eq!(panel.panel_look(PANEL_ID).frame_limit, Some(45));
        assert_eq!(
            panel.menu_labels()[ROW_LABEL_START + FRAME_RATE_ROW],
            "Frame rate  45 fps"
        );
        // The copy still takes every frame, so the source does too.
        assert_eq!(max_fps(&panel), None);

        panel.toggle_menu();
        open_section_on(&mut panel, copy, Section::Picture);
        for _ in 0..20 {
            press_key(&mut panel, FRAME_RATE_ROW, RowPart::Minus);
        }
        assert_eq!(panel.panel_look(copy).frame_limit, Some(FRAME_LIMITS[0]));
        assert_eq!(max_fps(&panel), Some(45));

        // Past the fastest limit is no limit, and + stops there.
        for _ in 0..20 {
            press_key(&mut panel, FRAME_RATE_ROW, RowPart::Plus);
        }
        assert_eq!(panel.panel_look(copy).frame_limit, None);
        assert_eq!(
            panel.menu_labels()[ROW_LABEL_START + FRAME_RATE_ROW],
            "Frame rate  Full"
        );
        assert_eq!(max_fps(&panel), None);

        // Reset lifts the limit with the color.
        panel.toggle_menu();
        open_section_on(&mut panel, PANEL_ID, Section::Picture);
        press_reset(&mut panel);
        assert_eq!(panel.panel_look(PANEL_ID).frame_limit, None);
    }

    #[test]
    fn the_effect_row_shows_the_chosen_effects_settings_and_keeps_them() {
        let (mut panel, copy) = panel_with_copy_aside();
        open_section_on(&mut panel, PANEL_ID, Section::Effect);
        // Off, the section is the effect row and Reset.
        assert_eq!(panel.section_rows(Section::Effect), 2);
        assert_eq!(panel.menu_labels()[ROW_LABEL_START], "Effect  None");
        press_key(&mut panel, EFFECT_KIND_ROW, RowPart::Minus);
        assert_eq!(panel.panel_look(PANEL_ID).effect, EffectKind::None);

        press_key(&mut panel, EFFECT_KIND_ROW, RowPart::Plus);
        assert_eq!(panel.section_rows(Section::Effect), CRT_SETTINGS.len() + 2);
        let labels = panel.menu_labels();
        assert_eq!(labels[ROW_LABEL_START], "Effect  CRT");
        assert_eq!(labels[ROW_LABEL_START + 1], "Lines  240");
        assert_eq!(labels.last().unwrap(), "Reset effect");

        // The CRT's rows step its settings, within their ranges.
        press_key(&mut panel, 1, RowPart::Plus);
        for _ in 0..30 {
            press_key(&mut panel, 2, RowPart::Minus);
        }
        let crt = CrtEffect {
            lines: 270.0,
            scanlines: 0.0,
            ..CrtEffect::default()
        };
        assert_eq!(panel.panel_look(PANEL_ID).crt, crt);
        assert_eq!(panel.menu_labels()[ROW_LABEL_START + 1], "Lines  270");
        assert_eq!(panel.panel_look(PANEL_ID).effect(), PanelEffect::Crt(crt));
        assert_eq!(panel.panel_look(copy).effect(), PanelEffect::None);

        // Turning the effect off and on again brings its settings back.
        press_key(&mut panel, EFFECT_KIND_ROW, RowPart::Minus);
        assert_eq!(panel.panel_look(PANEL_ID).effect(), PanelEffect::None);
        press_key(&mut panel, EFFECT_KIND_ROW, RowPart::Plus);
        assert_eq!(panel.panel_look(PANEL_ID).effect(), PanelEffect::Crt(crt));

        // Reset turns it off and forgets them.
        press_reset(&mut panel);
        assert_eq!(panel.panel_look(PANEL_ID), PanelLook::default());
    }

    #[test]
    fn the_thumbstick_sweeps_the_color_row_under_the_ray() {
        let mut panel = placed_panel();
        open_section_on(&mut panel, PANEL_ID, Section::Picture);
        let saturation = 2;
        let row = panel.row_y(saturation);
        let aim = menu_aim(&panel, 0.0, row);
        panel.poll_pointer([Some(aim), None], [false, false], [false, false]);
        assert_eq!(
            panel.menu_hover(),
            Some(MenuHover::Row(saturation, RowPart::Row))
        );

        // A resting stick drifts a little. That must not creep the value.
        for _ in 0..50 {
            assert!(
                panel
                    .poll_scroll([Some(aim), None], [Vec2::new(0.1, 0.0), Vec2::ZERO], 0.1)
                    .is_none()
            );
        }
        assert_eq!(panel.panel_look(PANEL_ID).color.saturation, 1.0);

        // Full tilt for half a second: four steps of 0.05.
        for _ in 0..5 {
            panel.poll_scroll([Some(aim), None], [Vec2::new(1.0, 0.0), Vec2::ZERO], 0.1);
        }
        assert!((panel.panel_look(PANEL_ID).color.saturation - 1.20).abs() < 1e-6);
        for _ in 0..100 {
            panel.poll_scroll([Some(aim), None], [Vec2::new(1.0, 0.0), Vec2::ZERO], 0.1);
        }
        assert!((panel.panel_look(PANEL_ID).color.saturation - 2.0).abs() < 1e-6);
    }

    #[test]
    fn settings_and_source_sections_close_each_other() {
        let mut panel = placed_panel();
        open_section_on(&mut panel, PANEL_ID, Section::Picture);
        let y = panel.button_center_y(SOURCE_BUTTON);
        click_menu_y(&mut panel, y);
        assert!(panel.menu_subview().is_dropdown());
        assert_eq!(panel.menu_subview().section(), None);
        let y = panel.button_center_y(EFFECT_BUTTON);
        click_menu_y(&mut panel, y);
        assert_eq!(panel.menu_subview().section(), Some(Section::Effect));
        assert!(!panel.menu_subview().is_dropdown());
        let y = panel.button_center_y(COLOR_BUTTON);
        click_menu_y(&mut panel, y);
        assert_eq!(panel.menu_subview().section(), Some(Section::Picture));
    }

    /// Looks at panel `id` and opens the menu on it.
    fn open_menu_on(panel: &mut DesktopPanel, id: u64) {
        panel.poll_pointer([None, None], [false, false], [false, false]);
        if panel.menu_open() {
            panel.toggle_menu();
        }
        let (pose, _, _) = panel.panel_geom(id).unwrap();
        panel.set_gaze(Some(aim_through(panel.head.position, pose.position)));
        panel.toggle_menu();
        assert_eq!(panel.menu_panel_id(), Some(id));
    }

    fn select_from_menu(panel: &mut DesktopPanel, id: u64, source: StreamSourceId) {
        open_menu_on(panel, id);
        let y = panel.button_center_y(SOURCE_BUTTON);
        click_menu_y(panel, y);
        assert!(panel.menu_subview().is_dropdown());
        let row = panel
            .visible_sources()
            .iter()
            .position(|info| info.id == source)
            .unwrap();
        let y = panel.dropdown_row_y(row);
        click_menu_y(panel, y);
        assert!(!panel.menu_subview().is_dropdown());
        assert_eq!(
            panel.take_selections(),
            vec![DesktopSelect { panel: id, source }]
        );
    }

    fn delete_from_menu(panel: &mut DesktopPanel, id: u64) {
        open_menu_on(panel, id);
        let y = panel.button_center_y(DELETE_BUTTON);
        click_menu_y(panel, y);
        assert!(!panel.menu_open());
    }

    /// Duplicates the first panel and moves the copy aside, so each one can be looked at.
    fn panel_with_copy_aside() -> (DesktopPanel, u64) {
        let mut panel = placed_panel();
        panel.set_streams(switching_catalog());
        duplicate(&mut panel);
        panel.poll_pointer([None, None], [false, false], [false, false]);
        let copy = panel.copies()[0].id;
        panel.copies_mut()[0].state.pose.position.x += 2.0;
        panel.take_selections();
        (panel, copy)
    }

    #[test]
    fn deleting_a_copy_removes_only_that_panel() {
        let (mut panel, copy) = panel_with_copy_aside();
        delete_from_menu(&mut panel, copy);
        assert!(panel.copies().is_empty());
        assert_eq!(panel.take_closed_panels(), vec![copy]);
        assert!(panel.take_selections().is_empty());
        assert!(panel.panel_geom(PANEL_ID).is_some());
    }

    #[test]
    fn a_copy_in_front_does_not_take_clicks_from_the_menu_behind_it() {
        let mut panel = placed_panel();
        panel.set_streams(switching_catalog());
        duplicate(&mut panel);
        panel.poll_pointer([None, None], [false, false], [false, false]);
        let copy = panel.copies()[0].id;
        panel.take_selections();
        // Only the original's edge shows around the copy.
        let edge = panel.primary().pose.position
            + panel.primary().pose.orientation * Vec3::X * (panel.primary().width * 0.47);
        panel.set_gaze(Some(aim_through(panel.head.position, edge)));
        panel.toggle_menu();
        assert_eq!(panel.menu_panel_id(), Some(PANEL_ID));

        let y = panel.button_center_y(DELETE_BUTTON);
        click_menu_y(&mut panel, y);
        assert!(panel.copies().is_empty());
        assert_eq!(panel.take_closed_panels(), vec![copy]);
    }

    #[test]
    fn deleting_the_first_panel_hands_its_place_to_the_first_copy() {
        let (mut panel, copy) = panel_with_copy_aside();
        let window = StreamSourceId::Window(4);
        select_from_menu(&mut panel, copy, window);
        let (pose, width, height) = panel.panel_geom(copy).unwrap();

        delete_from_menu(&mut panel, PANEL_ID);
        assert!(panel.copies().is_empty());
        let (kept, kept_width, kept_height) = panel.panel_geom(PANEL_ID).unwrap();
        assert_eq!(
            (kept.position, kept.orientation),
            (pose.position, pose.orientation)
        );
        assert_eq!((kept_width, kept_height), (width, height));
        assert_eq!(panel.primary().source, window);
        // The PC drops the copy's id and moves its source to the first picture's.
        assert_eq!(panel.take_closed_panels(), vec![copy]);
        assert_eq!(
            panel.take_selections(),
            vec![DesktopSelect {
                panel: PANEL_ID,
                source: window
            }]
        );
    }

    #[test]
    fn deleting_the_last_panel_leaves_none_until_the_capture_button() {
        let mut panel = placed_panel();
        panel.set_streams(switching_catalog());
        panel.take_selections();
        delete_from_menu(&mut panel, PANEL_ID);
        assert_eq!(panel.take_closed_panels(), vec![PANEL_ID]);

        panel.set_streams(DesktopStreams {
            sources: switching_catalog().sources,
            streams: vec![DesktopStreamInfo {
                stream: 0,
                width: 1920,
                height: 1080,
                regions: vec![(StreamSourceId::Monitor(0), [0.0, 0.0, 1.0, 1.0])],
                foveation: None,
                views: [1, 1],
            }],
        });
        assert!(panel.panel_pictures().is_empty());
        assert_eq!(panel.looked_source(), None);
        // A catalog refresh does not bring the deleted panel's choice back to the PC.
        let mut renamed = switching_catalog();
        renamed.sources[1].name = "Discord - call".into();
        panel.set_streams(renamed);
        assert!(panel.take_selections().is_empty());

        panel.toggle_menu();
        assert!(!panel.menu_open());
        assert_eq!(
            panel.take_selections(),
            vec![DesktopSelect {
                panel: PANEL_ID,
                source: StreamSourceId::Monitor(0)
            }]
        );
        panel.update(
            head_looking_forward(),
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        assert_eq!(panel.looked_source(), Some(StreamSourceId::Monitor(0)));
    }

    /// Sends what the PC would encode for the panel's choices, every chosen source side by side in
    /// one shared stream, and checks each picture shows its source at that source's aspect.
    fn assert_picture_sources(panel: &mut DesktopPanel, sources: &[(StreamSourceId, f32)]) {
        let mut unique = Vec::new();
        for &(source, _) in sources {
            if !unique.contains(&source) {
                unique.push(source);
            }
        }
        let cell = 1.0 / unique.len() as f32;
        let regions = unique
            .iter()
            .enumerate()
            .map(|(index, &id)| {
                (
                    id,
                    [index as f32 * cell, 0.0, (index + 1) as f32 * cell, 1.0],
                )
            })
            .collect::<Vec<_>>();
        panel.set_streams(DesktopStreams {
            sources: panel.sources.clone(),
            streams: vec![DesktopStreamInfo {
                stream: 0,
                width: 2560,
                height: 1440,
                regions: regions.clone(),
                foveation: None,
                views: [1, 1],
            }],
        });
        assert!(panel.take_selections().is_empty());

        let pictures = panel.panel_pictures();
        assert_eq!(pictures.len(), sources.len());
        for (picture, &(source, aspect)) in pictures.iter().zip(sources) {
            let expected = regions.iter().find(|(id, _)| *id == source).unwrap().1;
            assert_eq!(picture.stream, 0);
            assert_eq!(picture.uv, [expected, expected]);
            assert!((picture.width_m / picture.height_m - aspect).abs() < 1e-3);
        }
        assert_eq!(pictures[0].width_m, panel.primary().width);
        assert_same_pose(pictures[0].pose, panel.primary().pose);
    }

    fn assert_same_pose(drawn: Pose, expected: Pose) {
        assert!((drawn.position - expected.position).length() < 1e-5);
        assert!(drawn.orientation.angle_between(expected.orientation) < 1e-3);
        assert!((drawn.orientation.length() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn each_picture_shows_its_source_from_the_stream_that_carries_it() {
        let mut panel = placed_panel();
        let desktop = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(4);
        panel.set_streams(switching_catalog());
        panel.take_selections();
        duplicate(&mut panel);
        panel.poll_pointer([None, None], [false, false], [false, false]);
        let copy = panel.copies()[0].id;
        panel.take_selections();
        select_from_menu(&mut panel, copy, window);

        let whole = [0.0, 0.0, 1.0, 1.0];
        panel.set_streams(DesktopStreams {
            sources: panel.sources.clone(),
            streams: vec![
                DesktopStreamInfo {
                    stream: 0,
                    width: 2560,
                    height: 1440,
                    regions: vec![(desktop, whole)],
                    foveation: None,
                    views: [1, 1],
                },
                DesktopStreamInfo {
                    stream: 1,
                    width: 2048,
                    height: 2560,
                    regions: vec![(window, whole)],
                    foveation: None,
                    views: [1, 1],
                },
            ],
        });
        let pictures = panel.panel_pictures();
        assert_eq!(pictures.len(), 2);
        assert_eq!((pictures[0].stream, pictures[0].uv), (0, [whole, whole]));
        assert_eq!((pictures[1].stream, pictures[1].uv), (1, [whole, whole]));
        // The copy is drawn where its rays hit, a little in front of where it was put.
        let copy_pose = panel.copies()[0].state.pose;
        assert_same_pose(pictures[1].pose, drawn_pose(copy_pose, SURFACE_BIAS_M));
        assert!((pictures[1].width_m / pictures[1].height_m - 0.8).abs() < 1e-3);
    }

    #[test]
    fn a_picture_whose_source_no_stream_carries_is_not_drawn() {
        let mut panel = placed_panel();
        let window = StreamSourceId::Window(4);
        panel.set_streams(switching_catalog());
        panel.take_selections();
        assert!(panel.panel_pictures().is_empty());

        select_from_menu(&mut panel, PANEL_ID, window);
        panel.set_streams(DesktopStreams {
            sources: panel.sources.clone(),
            streams: vec![DesktopStreamInfo {
                stream: 0,
                width: 2560,
                height: 1440,
                regions: vec![(StreamSourceId::Monitor(0), [0.0, 0.0, 1.0, 1.0])],
                foveation: None,
                views: [1, 1],
            }],
        });
        assert!(panel.panel_pictures().is_empty());
    }

    #[test]
    fn new_streams_with_the_same_catalog_do_not_resend_choices() {
        let mut panel = placed_panel();
        panel.set_streams(switching_catalog());
        assert_eq!(panel.take_selections().len(), 1);
        panel.set_streams(switching_catalog());
        assert!(panel.take_selections().is_empty());
    }

    #[test]
    fn selecting_a_window_on_primary_and_duplicating_preserves_its_source() {
        let mut panel = placed_panel();
        let window = StreamSourceId::Window(4);
        panel.set_streams(switching_catalog());
        panel.take_selections();

        select_from_menu(&mut panel, PANEL_ID, window);
        assert_eq!(panel.primary().source, window);
        assert_picture_sources(&mut panel, &[(window, 0.8)]);

        // Duplicate the selected window, not the catalog's default desktop.
        panel.toggle_menu();
        duplicate(&mut panel);
        panel.poll_pointer([None, None], [false, false], [false, false]);
        let copy = panel.copies()[0].id;
        assert_eq!(
            panel.take_selections(),
            vec![
                DesktopSelect {
                    panel: PANEL_ID,
                    source: window
                },
                DesktopSelect {
                    panel: copy,
                    source: window
                },
            ]
        );
        assert_eq!(panel.primary().source, window);
        assert_eq!(panel.copies()[0].state.source, window);
        assert_picture_sources(&mut panel, &[(window, 0.8), (window, 0.8)]);
    }

    #[test]
    fn switching_a_desktop_copy_keeps_sources_independent_through_refresh_and_merge() {
        let mut panel = placed_panel();
        let desktop = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(4);
        panel.set_streams(switching_catalog());
        panel.take_selections();
        duplicate(&mut panel);
        panel.poll_pointer([None, None], [false, false], [false, false]);
        let copy = panel.copies()[0].id;
        assert_eq!(
            panel.take_selections(),
            vec![
                DesktopSelect {
                    panel: PANEL_ID,
                    source: desktop
                },
                DesktopSelect {
                    panel: copy,
                    source: desktop
                },
            ]
        );
        assert_picture_sources(&mut panel, &[(desktop, 16.0 / 9.0), (desktop, 16.0 / 9.0)]);

        select_from_menu(&mut panel, copy, window);
        assert_eq!(panel.primary().source, desktop);
        assert_eq!(panel.copies()[0].state.source, window);
        assert_picture_sources(&mut panel, &[(desktop, 16.0 / 9.0), (window, 0.8)]);

        // A title, size, or order change must not re-select. That echo was focusing each window.
        let mut refreshed = switching_catalog();
        refreshed.sources.reverse();
        refreshed.sources[0].name = "Discord - another channel".into();
        refreshed.sources[0].width = 1200;
        panel.set_streams(refreshed);
        assert!(panel.take_selections().is_empty());
        assert_eq!(panel.primary().source, desktop);
        assert_eq!(panel.copies()[0].state.source, window);
        assert_picture_sources(&mut panel, &[(desktop, 16.0 / 9.0), (window, 1.2)]);

        select_from_menu(&mut panel, copy, desktop);
        assert_eq!(panel.primary().source, desktop);
        assert_eq!(panel.copies()[0].state.source, desktop);
        assert_picture_sources(&mut panel, &[(desktop, 16.0 / 9.0), (desktop, 16.0 / 9.0)]);
    }

    #[test]
    fn the_closer_copy_wins_when_the_pictures_overlap() {
        let mut panel = placed_panel();
        duplicate(&mut panel);
        let target = panel.primary().pose.position + Vec3::Z * 0.15;
        panel.copies_mut()[0].state.pose.position = target;
        let aim = aim_through(panel.head.position, panel.primary().pose.position);
        assert_eq!(panel.raycast(aim).unwrap().panel, panel.copies()[0].id);
    }

    #[test]
    fn grabbing_a_copy_leaves_the_first_panel_still() {
        let mut panel = placed_panel();
        duplicate(&mut panel);
        let primary = panel.primary().pose.position;
        let copy = panel.copies()[0].state.pose;
        let hand = Pose {
            position: copy.position + Vec3::new(0.0, 0.0, 0.4),
            orientation: Quat::IDENTITY,
        };
        panel.set_aims([None, Some(aim_through(hand.position, copy.position))]);
        panel.update(
            panel.head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let moved = Pose {
            position: hand.position + Vec3::X * 0.25,
            ..hand
        };
        panel.update(
            panel.head,
            [None, Some(moved)],
            [false, true],
            [Vec2::ZERO, Vec2::ZERO],
            1.0,
        );
        assert!((panel.primary().pose.position - primary).length() < 1e-4);
        assert!(
            (panel.copies()[0].state.pose.position - (copy.position + Vec3::X * 0.25)).length()
                < 1e-3
        );
    }

    #[test]
    fn a_squeeze_that_misses_does_not_grab_when_there_are_two_panels() {
        let mut panel = placed_panel();
        duplicate(&mut panel);
        let primary = panel.primary().pose.position;
        let copy = panel.copies()[0].state.pose.position;
        let hand = panel.primary().pose;
        panel.update(
            panel.head,
            [None, Some(hand)],
            [false, true],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        let moved = Pose {
            position: hand.position + Vec3::X,
            ..hand
        };
        panel.update(
            panel.head,
            [None, Some(moved)],
            [false, true],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        assert!((panel.primary().pose.position - primary).length() < 1e-4);
        assert!((panel.copies()[0].state.pose.position - copy).length() < 1e-4);
    }

    #[test]
    fn a_3d_panel_splits_its_source_into_two_views() {
        let mut panel = placed_panel();
        let desktop = StreamSourceId::Monitor(0);
        let region = [0.0, 0.0, 0.5, 1.0];
        panel.set_streams(DesktopStreams {
            sources: vec![DesktopSourceInfo {
                id: desktop,
                name: "Desktop".into(),
                width: 3840,
                height: 1080,
            }],
            streams: vec![DesktopStreamInfo {
                stream: 0,
                width: 7680,
                height: 1080,
                regions: vec![(desktop, region)],
                foveation: None,
                views: [1, 1],
            }],
        });
        let flat_span = panel.source_needs()[0].span;
        assert_eq!(panel.source_needs()[0].views, [1, 1]);

        // The 3D row steps through every mode, Flat first.
        open_section_on(&mut panel, PANEL_ID, Section::Picture);
        assert_eq!(
            panel.menu_labels()[ROW_LABEL_START + STEREO_ROW],
            "3D  Flat"
        );
        press_key(&mut panel, STEREO_ROW, RowPart::Plus);
        assert_eq!(
            panel.panel_look(PANEL_ID).stereo,
            StereoMode::HalfSideBySide
        );
        assert_eq!(
            panel.all_panel_descriptors()[0].uv,
            [[0.0, 0.0, 0.5, 1.0], [0.5, 0.0, 1.0, 1.0]]
        );
        press_key(&mut panel, STEREO_ROW, RowPart::Plus);
        assert_eq!(
            panel.panel_look(PANEL_ID).stereo,
            StereoMode::FullSideBySide
        );
        assert_eq!(
            panel.menu_labels()[ROW_LABEL_START + STEREO_ROW],
            "3D  Side by side"
        );

        // Full side by side: each eye half the region, a 1920x1080 view, pointer in the left.
        assert!(
            (panel.primary().width / panel.primary().height - 3840.0 / 1080.0 / 2.0).abs() < 1e-3
        );
        let picture = panel.panel_pictures()[0];
        assert_eq!(picture.uv, [[0.0, 0.0, 0.25, 1.0], [0.25, 0.0, 0.5, 1.0]]);
        assert_eq!(panel.source_point(PANEL_ID, 0.5, 0.4), (0.25, 0.4));
        let need = panel.source_needs()[0];
        assert_eq!(need.views, [2, 1]);
        // The panel is narrower but its long edge carries only half the source's width.
        let span = long_edge_span(
            panel.head.position,
            panel.primary().pose,
            panel.primary().width,
            panel.primary().height,
            panel.panel_half_angle(PANEL_ID),
        );
        assert!(
            (need.span - span * 2.0).abs() < 1e-4,
            "{} {span}",
            need.span
        );
        assert!(need.span > flat_span * 0.9);

        // Half top and bottom: the source's aspect, each eye half the region's height.
        press_key(&mut panel, STEREO_ROW, RowPart::Plus);
        assert_eq!(panel.panel_look(PANEL_ID).stereo, StereoMode::HalfTopBottom);
        assert!((panel.primary().width / panel.primary().height - 3840.0 / 1080.0).abs() < 1e-3);
        let picture = panel.panel_pictures()[0];
        assert_eq!(picture.uv, [[0.0, 0.0, 0.5, 0.5], [0.0, 0.5, 0.5, 1.0]]);
        assert_eq!(
            panel.all_panel_descriptors()[0].uv,
            [[0.0, 0.0, 1.0, 0.5], [0.0, 0.5, 1.0, 1.0]]
        );
        assert_eq!(panel.source_point(PANEL_ID, 0.5, 0.4), (0.5, 0.2));
        let need = panel.source_needs()[0];
        assert_eq!(need.views, [1, 2]);
        // A landscape panel's long edge still carries the whole width.
        assert!(
            (need.span - flat_span).abs() < 1e-4,
            "{} {flat_span}",
            need.span
        );

        // Full top and bottom doubles the aspect; the row stops at the last mode.
        press_key(&mut panel, STEREO_ROW, RowPart::Plus);
        press_key(&mut panel, STEREO_ROW, RowPart::Plus);
        assert_eq!(panel.panel_look(PANEL_ID).stereo, StereoMode::FullTopBottom);
        assert!(
            (panel.primary().width / panel.primary().height - 3840.0 / 1080.0 * 2.0).abs() < 1e-3
        );

        // Reset goes back to a flat panel at the source's aspect.
        let reset = panel.section_rows(Section::Picture) - 1;
        press_key(&mut panel, reset, RowPart::Row);
        assert_eq!(panel.panel_look(PANEL_ID).stereo, StereoMode::Flat);
        assert!((panel.primary().width / panel.primary().height - 3840.0 / 1080.0).abs() < 1e-3);
        assert_eq!(panel.panel_pictures()[0].uv, [region, region]);
        assert_eq!(
            panel.all_panel_descriptors()[0].uv,
            [[0.0, 0.0, 1.0, 1.0], [0.0, 0.0, 1.0, 1.0]]
        );
        assert_eq!(panel.source_point(PANEL_ID, 0.5, 0.4), (0.5, 0.4));
    }

    #[test]
    fn a_3d_long_side_scale_compares_one_view_to_the_source() {
        // A portrait panel of a top-and-bottom 1080x3840 source: its long edge carries half.
        assert_eq!(
            StereoMode::FullTopBottom.long_side_scale(1080.0, 3840.0, false),
            2.0
        );
        assert_eq!(
            StereoMode::FullSideBySide.long_side_scale(3840.0, 1080.0, true),
            2.0
        );
        assert_eq!(
            StereoMode::HalfTopBottom.long_side_scale(3840.0, 1080.0, true),
            1.0
        );
        assert_eq!(StereoMode::Flat.long_side_scale(3840.0, 1080.0, true), 1.0);
    }

    fn placed_panel() -> DesktopPanel {
        let mut panel = DesktopPanel::new(1.0);
        panel.update(
            head_looking_forward(),
            [None, None],
            [false, false],
            [Vec2::ZERO, Vec2::ZERO],
            0.01,
        );
        panel
    }

    #[test]
    fn the_menus_keyboard_checkbox_shows_the_keyboard_and_closes_the_menu() {
        let mut panel = placed_panel();
        panel.toggle_menu();
        let y = panel.button_center_y(KEYBOARD_BUTTON);
        click_menu_y(&mut panel, y);
        assert!(panel.keyboard_view().is_some());
        assert!(!panel.menu_open());
    }

    /// A controller low and in front, aimed up through the keyboard's center at the panel behind.
    fn aim_through_keyboard(panel: &DesktopPanel) -> Pose {
        aim_through(Vec3::new(0.0, 0.9, 0.1), panel.keyboard.pose().position)
    }

    #[test]
    fn a_ray_on_the_keyboard_types_instead_of_clicking_the_panel_behind_it() {
        let mut panel = placed_panel();
        panel.toggle_keyboard();
        let aim = aim_through_keyboard(&panel);
        // The ray would reach the panel too: the keyboard is in front of it.
        assert!(panel.raycast(aim).is_some());

        let pressed = panel.poll_pointer([None, Some(aim)], [false, true], [false, false]);
        assert!(pressed.is_empty());
        assert!(panel.poll_cursor([None, Some(aim)]).is_none());
        let events = panel.take_key_events();
        assert_eq!(events.len(), 1);
        assert!(events[0].down);
        assert_eq!(panel.take_key_haptics(), vec![1]);

        let released = panel.poll_pointer([None, Some(aim)], [false, false], [false, false]);
        assert!(released.is_empty());
        assert_eq!(
            panel.take_key_events(),
            vec![DesktopKey {
                vk: events[0].vk,
                down: false
            }]
        );
    }

    #[test]
    fn a_squeezed_keyboard_follows_the_hand_leaned_back_toward_the_eyes() {
        let mut panel = placed_panel();
        let panel_pose = panel.primary().pose;
        panel.toggle_keyboard();
        let start = panel.keyboard.pose();
        let aim = aim_through_keyboard(&panel);
        panel.set_aims([None, Some(aim)]);
        let hand = Pose {
            orientation: Quat::IDENTITY,
            position: Vec3::new(0.0, 1.0, -0.2),
        };
        let squeeze = [false, true];
        let sticks = [Vec2::ZERO, Vec2::ZERO];
        let head = head_looking_forward();
        panel.update(head, [None, Some(hand)], squeeze, sticks, 0.01);
        // The hand moves and twists. The keyboard goes where the hand carries it, but keeps
        // facing the eyes at its lean instead of taking the hand's angle.
        let moved = Pose {
            orientation: Quat::from_rotation_z(0.6) * Quat::from_rotation_x(0.4),
            position: hand.position + Vec3::new(0.3, 0.1, 0.0),
        };
        for _ in 0..200 {
            panel.update(head, [None, Some(moved)], squeeze, sticks, 0.02);
        }
        let pose = panel.keyboard.pose();
        let expected = (moved * (hand.inverse() * start)).position;
        assert!(
            pose.position.distance(expected) < 0.05,
            "{:?}",
            pose.position
        );
        let facing = desktop_keyboard::facing(head.position, pose.position);
        assert!(pose.orientation.angle_between(facing) < 1e-3);
        assert_eq!(panel.primary().pose.position, panel_pose.position);
    }

    #[test]
    fn a_small_wobble_stays_a_click() {
        let mut panel = placed_panel();
        let center = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.primary().pose.position);
        let press = panel.poll_pointer([None, Some(center)], [false, true], [false, false]);
        let wobble = panel.primary().pose.position
            + panel.primary().pose.orientation * Vec3::X * (DRAG_SLOP_M * 0.4);
        let drifted = aim_through(Vec3::new(0.0, 1.6, 0.0), wobble);
        assert!(
            panel
                .poll_pointer([None, Some(drifted)], [false, true], [false, false])
                .is_empty()
        );
        let release = panel.poll_pointer([None, Some(drifted)], [false, false], [false, false]);
        assert_eq!(release.len(), 1);
        assert!(!release[0].pressed);
        assert_eq!(release[0].x, press[0].x);
        assert_eq!(release[0].y, press[0].y);
    }

    #[test]
    fn moving_past_the_slop_drags() {
        let mut panel = placed_panel();
        let center = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.primary().pose.position);
        let press = panel.poll_pointer([None, Some(center)], [false, true], [false, false]);
        let shifted = panel.primary().pose.position
            + panel.primary().pose.orientation * Vec3::X * (DRAG_SLOP_M * 3.0);
        let dragged = aim_through(Vec3::new(0.0, 1.6, 0.0), shifted);
        let motion = panel.poll_pointer([None, Some(dragged)], [false, true], [false, false]);
        assert_eq!(motion.len(), 1);
        assert!(motion[0].pressed && motion[0].x > press[0].x);
        let release = panel.poll_pointer([None, Some(dragged)], [false, false], [false, false]);
        assert!(!release[0].pressed);
        assert!((release[0].x - motion[0].x).abs() < 1e-4);
    }

    #[test]
    fn trigger_off_the_picture_does_not_click() {
        let mut panel = placed_panel();
        let beside = panel.primary().pose.position + Vec3::new(panel.primary().width, 0.0, 0.0);
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), beside);
        assert!(
            panel
                .poll_pointer([Some(aim), None], [true, false], [false, false])
                .is_empty()
        );
    }

    #[test]
    fn bar_times_and_scrub_positions_stay_in_bounds() {
        assert_eq!(format_time(0.0, false), "0:00");
        assert_eq!(format_time(65.9, false), "1:05");
        assert_eq!(format_time(3723.0, true), "1:02:03");

        let bar = BarLayout::new(1.6, 0.9, false);
        assert_eq!(bar.part_at(bar.play_x, bar.y), Some(BarPart::Play));
        assert_eq!(bar.part_at(bar.close_x, bar.y), Some(BarPart::Close));
        let mid = (bar.scrub_left + bar.scrub_right) * 0.5;
        assert_eq!(bar.part_at(mid, bar.y), Some(BarPart::Scrub));
        assert!((bar.scrub_fraction(mid) - 0.5).abs() < 1e-5);
        assert_eq!(bar.scrub_fraction(bar.left - 1.0), 0.0);
        assert_eq!(bar.scrub_fraction(bar.right + 1.0), 1.0);
        assert_eq!(bar.part_at(0.0, 0.0), None);
    }

    #[test]
    fn a_shown_video_opens_a_panel_in_its_layout_and_controls_playback() {
        let mut panel = DesktopPanel::new(16.0 / 9.0);
        let video = StreamSourceId::Video(3);
        panel.show_source(DesktopShowSource {
            source: video,
            layout: DesktopStereoLayout::FullSideBySide,
        });
        // Waits for placement and the catalog.
        assert!(panel.copies().is_empty());
        panel.update(
            Pose::IDENTITY,
            [None, None],
            [false, false],
            [Vec2::ZERO; 2],
            0.01,
        );
        panel.set_streams(DesktopStreams {
            sources: vec![
                DesktopSourceInfo {
                    id: StreamSourceId::Monitor(0),
                    name: "Desktop".to_string(),
                    width: 2560,
                    height: 1440,
                },
                DesktopSourceInfo {
                    id: video,
                    name: "clip.mp4".to_string(),
                    width: 3840,
                    height: 1080,
                },
            ],
            streams: Vec::new(),
        });
        assert_eq!(panel.copies().len(), 1);
        let CopyPanel {
            id: copy_id,
            state:
                PanelState {
                    pose: copy_pose,
                    width: copy_w,
                    height: copy_h,
                    source: copy_src,
                    look: copy_look,
                    ..
                },
        } = panel.copies()[0];
        assert_eq!(copy_src, video);
        assert_eq!(copy_look.stereo, StereoMode::FullSideBySide);
        // 3840x1080 in FullSideBySide has one 1920x1080 view per eye.
        assert!((copy_w / copy_h - 16.0 / 9.0).abs() < 1e-3);
        assert!(
            panel
                .take_selections()
                .iter()
                .any(|sel| sel.panel == copy_id && sel.source == video)
        );

        panel.set_player_states(vec![DesktopPlayerState {
            source: video,
            duration: 100.0,
            position: 20.0,
            playback: DesktopPlaybackState::Playing,
            volume: 1.0,
        }]);
        let video_pose = panel.surface_pose(copy_id, copy_pose);
        let center = aim_through(Vec3::ZERO, video_pose.position);
        // Clicking the picture pauses without sending a mouse click, cursor or scroll.
        assert!(
            panel
                .poll_pointer([None, Some(center)], [false, true], [false, false])
                .is_empty()
        );
        let _ = panel.poll_pointer([None, Some(center)], [false, false], [false, false]);
        assert!(panel.poll_cursor([None, Some(center)]).is_none());
        assert_eq!(
            panel.take_player_controls(),
            vec![DesktopPlayerControl {
                source: video,
                command: DesktopPlayerCommand::Pause,
            }]
        );
        assert_eq!(panel.menu_labels(), vec!["0:20 / 1:40", "100%"]);

        // Scrubbing halfway seeks to 50 s; closing stops the video and removes its panel.
        let bar = BarLayout::new(copy_w, copy_h, false);
        let mid = (bar.scrub_left + bar.scrub_right) * 0.5;
        let video_half = panel.panel_half_angle(copy_id);
        let scrub_pt = surface_point(
            video_pose,
            copy_w,
            copy_h,
            video_half,
            mid / (copy_w * 0.5),
            bar.y / (copy_h * 0.5),
        );
        let scrub_aim = aim_through(Vec3::ZERO, scrub_pt);
        panel.poll_pointer([None, Some(scrub_aim)], [false, true], [false, false]);
        panel.poll_pointer([None, Some(scrub_aim)], [false, false], [false, false]);
        let controls = panel.take_player_controls();
        assert!(controls.iter().any(|c| match c.command {
            DesktopPlayerCommand::Seek(t) => (t - 50.0).abs() < 0.5,
            _ => false,
        }));

        let close_pt = surface_point(
            video_pose,
            copy_w,
            copy_h,
            video_half,
            bar.close_x / (copy_w * 0.5),
            bar.y / (copy_h * 0.5),
        );
        let close_aim = aim_through(Vec3::ZERO, close_pt);
        panel.poll_pointer([None, Some(close_aim)], [false, true], [false, false]);
        assert_eq!(
            panel.take_player_controls(),
            vec![DesktopPlayerControl {
                source: video,
                command: DesktopPlayerCommand::Close,
            }]
        );
        assert!(panel.copies().is_empty());
    }

    #[test]
    fn gaze_just_past_a_panel_corner_clamps_to_that_corner() {
        for curve_deg in [0.0_f32, 40.0] {
            let mut panel = DesktopPanel::new(16.0 / 9.0);
            panel.update(
                Pose::IDENTITY,
                [None, None],
                [false, false],
                [Vec2::ZERO; 2],
                0.01,
            );
            panel.primary_mut().look.curve = PanelCurve::Fixed(curve_deg);
            let half = curve_half_angle(curve_deg);

            // Gaze 3 degrees below and outside the bottom-left and bottom-right corners:
            // strict raycast misses, but gaze_focus must still clamp to the corner so foveation
            // moves there instead of leaving the corner stuck at peripheral resolution.
            for (nx, expect_x) in [(-1.0_f32, 0.0_f32), (1.0, 1.0)] {
                let corner = surface_point(
                    panel.primary().pose,
                    panel.primary().width,
                    panel.primary().height,
                    half,
                    nx,
                    -1.0,
                );
                let to_corner = corner.normalize();
                let overshoot = Quat::from_rotation_x(-3.0_f32.to_radians())
                    * Quat::from_rotation_y((-nx * 2.0_f32).to_radians());
                let dir = (overshoot * to_corner).normalize();
                let gaze = Pose {
                    position: Vec3::ZERO,
                    orientation: Quat::from_rotation_arc(Vec3::NEG_Z, dir),
                };
                panel.set_gaze(Some(gaze));
                assert!(
                    panel.raycast(gaze).is_none(),
                    "curve={curve_deg} expected strict raycast to miss outside corner"
                );
                let focus = panel
                    .gaze_focus()
                    .expect("corner within FOVEA_DEG must focus");
                assert!(
                    (focus.x - expect_x).abs() < 0.05 && focus.y > 0.95,
                    "curve={curve_deg} nx={nx}: unexpected corner focus {focus:?}"
                );
            }

            // Looking well away (> FOVEA_DEG) still returns None.
            let away = Pose {
                position: Vec3::ZERO,
                orientation: Quat::from_rotation_x(-65.0_f32.to_radians()),
            };
            panel.set_gaze(Some(away));
            assert!(panel.gaze_focus().is_none());
        }
    }
}
