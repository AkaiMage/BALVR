//! The virtual keyboard: a full-size US layout floating below the eyes, leaned back toward them.
//!
//! It types on whatever window has focus on the PC. A ray and its trigger press a key, or a
//! fingertip pokes it: a controller tip, or the index tip when that hand is tracked. The tip has to
//! come down onto the key from above, and lifting it a centimeter lets the key go. A held key
//! repeats after half a second. Shift, Ctrl, Alt, and Win hold for the next key when tapped, lock
//! when tapped twice quickly, and stay down while held.
//! Squeeze grabs it like a panel; held, it keeps facing the eyes at the same lean.

use balvr_common::{
    Pose,
    glam::{Mat3, Quat, Vec3},
};
use balvr_graphics::{KEY_LABEL_ASPECT, MenuQuad, MenuQuadKind};
use balvr_packets::DesktopKey;
use std::time::{Duration, Instant};

/// Windows virtual-key codes.
mod vk {
    pub const BACK: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const RETURN: u16 = 0x0D;
    pub const PAUSE: u16 = 0x13;
    pub const CAPITAL: u16 = 0x14;
    pub const ESCAPE: u16 = 0x1B;
    pub const SPACE: u16 = 0x20;
    pub const PRIOR: u16 = 0x21;
    pub const NEXT: u16 = 0x22;
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const SNAPSHOT: u16 = 0x2C;
    pub const INSERT: u16 = 0x2D;
    pub const DELETE: u16 = 0x2E;
    pub const LWIN: u16 = 0x5B;
    pub const RWIN: u16 = 0x5C;
    pub const APPS: u16 = 0x5D;
    pub const NUMPAD0: u16 = 0x60;
    pub const MULTIPLY: u16 = 0x6A;
    pub const ADD: u16 = 0x6B;
    pub const SUBTRACT: u16 = 0x6D;
    pub const DECIMAL: u16 = 0x6E;
    pub const DIVIDE: u16 = 0x6F;
    pub const F1: u16 = 0x70;
    pub const NUMLOCK: u16 = 0x90;
    pub const SCROLL: u16 = 0x91;
    pub const LSHIFT: u16 = 0xA0;
    pub const RSHIFT: u16 = 0xA1;
    pub const LCONTROL: u16 = 0xA2;
    pub const RCONTROL: u16 = 0xA3;
    pub const LMENU: u16 = 0xA4;
    pub const RMENU: u16 = 0xA5;
    pub const OEM_1: u16 = 0xBA;
    pub const OEM_PLUS: u16 = 0xBB;
    pub const OEM_COMMA: u16 = 0xBC;
    pub const OEM_MINUS: u16 = 0xBD;
    pub const OEM_PERIOD: u16 = 0xBE;
    pub const OEM_2: u16 = 0xBF;
    pub const OEM_3: u16 = 0xC0;
    pub const OEM_4: u16 = 0xDB;
    pub const OEM_5: u16 = 0xDC;
    pub const OEM_6: u16 = 0xDD;
    pub const OEM_7: u16 = 0xDE;
}

/// The layout's size in key units, without the margin around it.
const LAYOUT_W: f32 = 22.5;
const LAYOUT_H: f32 = 6.5;
/// Border around the keys, in key units.
const MARGIN: f32 = 0.35;
/// Gap between neighbouring caps is twice this, in key units.
const CAP_INSET: f32 = 0.05;
const PRESSED_INSET: f32 = 0.09;
/// Texture pixels per key unit. The keyboard's texture does not depend on its size in the room,
/// so moving or resizing it draws nothing.
pub const KEY_UNIT_PX: f32 = 60.0;

pub const DEFAULT_WIDTH_M: f32 = 0.72;
pub const MIN_WIDTH_M: f32 = 0.3;
pub const MAX_WIDTH_M: f32 = 1.8;
/// Where it pops up: this far in front of the eyes, level, and this far below them.
const POP_FORWARD_M: f32 = 0.5;
const POP_BELOW_M: f32 = 0.4;
/// Leaned this much farther back than facing the eyes, so a hand reaching down meets it
/// flatter, as it would a desk keyboard.
const EXTRA_LEAN_DEG: f32 = 15.0;
/// Its face never tilts farther than this from upright: a keyboard lying flat is unreadable.
const MAX_LEAN_DEG: f32 = 75.0;

const REPEAT_DELAY: Duration = Duration::from_millis(500);
const REPEAT_INTERVAL: Duration = Duration::from_millis(33);
/// A modifier tapped twice within this locks.
const DOUBLE_TAP: Duration = Duration::from_millis(400);

/// The touching point is this far ahead of the controller's aim origin, along the aim.
const TIP_FORWARD_M: f32 = 0.03;
/// A tip within this distance above the keys hovers them and takes its hand off the laser.
const TOUCH_HOVER_M: f32 = 0.08;
/// A tip coming down this close presses. It must rise past `TOUCH_RELEASE_M` to let go.
const TOUCH_PRESS_M: f32 = 0.004;
const TOUCH_RELEASE_M: f32 = 0.012;
/// A tip this far through the keys reached behind it, and presses nothing until it rises again.
const TOUCH_THROUGH_M: f32 = 0.06;
/// The tip still counts this far past the keyboard's edges, so an edge key is easy to reach.
const TOUCH_EDGE_M: f32 = 0.01;

// Linear RGB: the headset swapchain applies the sRGB transfer function.
const CARD: [f32; 4] = [0.012, 0.017, 0.027, 0.97];
const CARD_SHADOW: [f32; 4] = [0.0, 0.0, 0.0, 0.35];
const KEY: [f32; 4] = [0.040, 0.055, 0.080, 1.0];
const KEY_SPECIAL: [f32; 4] = [0.026, 0.036, 0.054, 1.0];
const KEY_HOVER: [f32; 4] = [0.070, 0.115, 0.200, 1.0];
const KEY_PRESSED: [f32; 4] = [0.10, 0.30, 0.85, 1.0];
const MODIFIER_LATCHED: [f32; 4] = [0.06, 0.18, 0.48, 1.0];
const MODIFIER_LOCKED: [f32; 4] = [0.12, 0.38, 1.0, 1.0];
const CLOSE: [f32; 4] = [0.20, 0.018, 0.022, 1.0];
const CLOSE_HOVER: [f32; 4] = [0.34, 0.030, 0.036, 1.0];
const TEXT: [f32; 4] = [0.80, 0.85, 0.94, 1.0];
const TEXT_MUTED: [f32; 4] = [0.35, 0.42, 0.55, 1.0];
const INDICATOR: [f32; 4] = [0.12, 0.38, 1.0, 1.0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Key(u16),
    /// Hides the keyboard.
    Close,
}

/// A drawn symbol in place of a legend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Glyph {
    None,
    Legend,
    /// An arrow pointing this many quarter turns counterclockwise from right.
    Arrow(u8),
    Cross,
}

struct Key {
    /// Left, top, width, height, in key units from the layout's top left.
    rect: [f32; 4],
    action: Action,
    glyph: Glyph,
    /// Label line of the main legend, and of the symbol Shift types on keys that have one.
    legend: usize,
    shifted: Option<usize>,
    /// Legend height, in key units.
    legend_size: f32,
    /// Not a character: drawn darker, as on most keyboards.
    special: bool,
}

impl Key {
    fn vk(&self) -> Option<u16> {
        match self.action {
            Action::Key(vk) => Some(vk),
            Action::Close => None,
        }
    }

    fn contains(&self, x: f32, y: f32) -> bool {
        let [left, top, width, height] = self.rect;
        x >= left && x < left + width && y >= top && y < top + height
    }
}

fn is_modifier(vk: u16) -> bool {
    matches!(
        vk,
        vk::LSHIFT
            | vk::RSHIFT
            | vk::LCONTROL
            | vk::RCONTROL
            | vk::LMENU
            | vk::RMENU
            | vk::LWIN
            | vk::RWIN
    )
}

/// Keys Windows does not repeat while held.
fn repeats(vk: u16) -> bool {
    !is_modifier(vk)
        && !matches!(
            vk,
            vk::CAPITAL | vk::NUMLOCK | vk::SCROLL | vk::PAUSE | vk::SNAPSHOT
        )
}

/// Legend height in key units that fits `chars` characters across `width` key units.
fn legend_size(text: &str, width: f32) -> f32 {
    let chars = text.chars().count().max(1) as f32;
    // Ubuntu Medium averages about 0.55 em per character; the atlas row is 64 px for a 34 px
    // font, so one em is 34/64 of the legend quad's height.
    let per_char = 0.55 * 34.0 / 64.0;
    let fit = width * 0.82 / (chars * per_char);
    let cap = if chars <= 1.0 { 0.8 } else { 0.6 };
    fit.min(cap)
}

struct LayoutBuilder {
    keys: Vec<Key>,
    labels: Vec<String>,
}

impl LayoutBuilder {
    fn line(&mut self, text: &str) -> usize {
        if let Some(index) = self.labels.iter().position(|label| label == text) {
            return index;
        }
        self.labels.push(text.to_owned());
        self.labels.len() - 1
    }

    #[expect(clippy::too_many_arguments)]
    fn add(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        action: Action,
        glyph: Glyph,
        legend: &str,
        shifted: Option<&str>,
        special: bool,
    ) {
        let legend_size = if shifted.is_some() {
            0.52
        } else {
            legend_size(legend, width)
        };
        let legend_line = self.line(legend);
        let shifted = shifted.map(|text| self.line(text));
        self.keys.push(Key {
            rect: [x, y, width, height],
            action,
            glyph,
            legend: legend_line,
            shifted,
            legend_size,
            special,
        });
    }

    fn key(&mut self, x: f32, y: f32, width: f32, vk: u16, legend: &str) {
        self.add(
            x,
            y,
            width,
            1.0,
            Action::Key(vk),
            Glyph::Legend,
            legend,
            None,
            false,
        );
    }

    fn special(&mut self, x: f32, y: f32, width: f32, vk: u16, legend: &str) {
        self.add(
            x,
            y,
            width,
            1.0,
            Action::Key(vk),
            Glyph::Legend,
            legend,
            None,
            true,
        );
    }

    fn dual(&mut self, x: f32, y: f32, vk: u16, legend: &str, shifted: &str) {
        self.add(
            x,
            y,
            1.0,
            1.0,
            Action::Key(vk),
            Glyph::Legend,
            legend,
            Some(shifted),
            false,
        );
    }

    /// A row of 1-unit keys from `x`.
    fn row(&mut self, x: f32, y: f32, keys: &[(u16, &str)]) {
        for (index, &(vk, legend)) in keys.iter().enumerate() {
            self.key(x + index as f32, y, 1.0, vk, legend);
        }
    }
}

/// The full-size US ANSI layout: function row, main block, navigation block, and number pad.
fn us_ansi() -> (Vec<Key>, Vec<String>) {
    let mut b = LayoutBuilder {
        keys: Vec::with_capacity(110),
        labels: Vec::with_capacity(110),
    };

    // Function row.
    b.special(0.0, 0.0, 1.0, vk::ESCAPE, "Esc");
    for (group, x) in [(0u16, 2.0), (4, 6.5), (8, 11.0)] {
        for index in 0..4u16 {
            let number = group + index + 1;
            b.special(
                x + index as f32,
                0.0,
                1.0,
                vk::F1 + number - 1,
                &format!("F{number}"),
            );
        }
    }
    b.special(15.25, 0.0, 1.0, vk::SNAPSHOT, "PrtSc");
    b.special(16.25, 0.0, 1.0, vk::SCROLL, "ScrLk");
    b.special(17.25, 0.0, 1.0, vk::PAUSE, "Pause");
    b.add(
        21.5,
        0.0,
        1.0,
        1.0,
        Action::Close,
        Glyph::Cross,
        "",
        None,
        true,
    );

    // Number row.
    let y = 1.5;
    b.dual(0.0, y, vk::OEM_3, "`", "~");
    for (index, (digit, shifted)) in [
        ('1', "!"),
        ('2', "@"),
        ('3', "#"),
        ('4', "$"),
        ('5', "%"),
        ('6', "^"),
        ('7', "&"),
        ('8', "*"),
        ('9', "("),
        ('0', ")"),
    ]
    .into_iter()
    .enumerate()
    {
        b.dual(
            1.0 + index as f32,
            y,
            digit as u16,
            &digit.to_string(),
            shifted,
        );
    }
    b.dual(11.0, y, vk::OEM_MINUS, "-", "_");
    b.dual(12.0, y, vk::OEM_PLUS, "=", "+");
    b.special(13.0, y, 2.0, vk::BACK, "Backspace");
    b.special(15.25, y, 1.0, vk::INSERT, "Ins");
    b.special(16.25, y, 1.0, vk::HOME, "Home");
    b.special(17.25, y, 1.0, vk::PRIOR, "PgUp");
    b.special(18.5, y, 1.0, vk::NUMLOCK, "Num");
    b.key(19.5, y, 1.0, vk::DIVIDE, "/");
    b.key(20.5, y, 1.0, vk::MULTIPLY, "*");
    b.key(21.5, y, 1.0, vk::SUBTRACT, "-");

    // Top letter row.
    let y = 2.5;
    b.special(0.0, y, 1.5, vk::TAB, "Tab");
    for (index, letter) in "QWERTYUIOP".chars().enumerate() {
        b.key(
            1.5 + index as f32,
            y,
            1.0,
            letter as u16,
            &letter.to_string(),
        );
    }
    b.dual(11.5, y, vk::OEM_4, "[", "{");
    b.dual(12.5, y, vk::OEM_6, "]", "}");
    b.add(
        13.5,
        y,
        1.5,
        1.0,
        Action::Key(vk::OEM_5),
        Glyph::Legend,
        "\\",
        Some("|"),
        false,
    );
    b.special(15.25, y, 1.0, vk::DELETE, "Del");
    b.special(16.25, y, 1.0, vk::END, "End");
    b.special(17.25, y, 1.0, vk::NEXT, "PgDn");
    b.row(
        18.5,
        y,
        &[
            (vk::NUMPAD0 + 7, "7"),
            (vk::NUMPAD0 + 8, "8"),
            (vk::NUMPAD0 + 9, "9"),
        ],
    );
    b.add(
        21.5,
        y,
        1.0,
        2.0,
        Action::Key(vk::ADD),
        Glyph::Legend,
        "+",
        None,
        false,
    );

    // Home row.
    let y = 3.5;
    b.special(0.0, y, 1.75, vk::CAPITAL, "Caps");
    for (index, letter) in "ASDFGHJKL".chars().enumerate() {
        b.key(
            1.75 + index as f32,
            y,
            1.0,
            letter as u16,
            &letter.to_string(),
        );
    }
    b.dual(10.75, y, vk::OEM_1, ";", ":");
    b.dual(11.75, y, vk::OEM_7, "'", "\"");
    b.special(12.75, y, 2.25, vk::RETURN, "Enter");
    b.row(
        18.5,
        y,
        &[
            (vk::NUMPAD0 + 4, "4"),
            (vk::NUMPAD0 + 5, "5"),
            (vk::NUMPAD0 + 6, "6"),
        ],
    );

    // Bottom letter row.
    let y = 4.5;
    b.special(0.0, y, 2.25, vk::LSHIFT, "Shift");
    for (index, letter) in "ZXCVBNM".chars().enumerate() {
        b.key(
            2.25 + index as f32,
            y,
            1.0,
            letter as u16,
            &letter.to_string(),
        );
    }
    b.dual(9.25, y, vk::OEM_COMMA, ",", "<");
    b.dual(10.25, y, vk::OEM_PERIOD, ".", ">");
    b.dual(11.25, y, vk::OEM_2, "/", "?");
    b.special(12.25, y, 2.75, vk::RSHIFT, "Shift");
    b.add(
        16.25,
        y,
        1.0,
        1.0,
        Action::Key(vk::UP),
        Glyph::Arrow(1),
        "",
        None,
        true,
    );
    b.row(
        18.5,
        y,
        &[
            (vk::NUMPAD0 + 1, "1"),
            (vk::NUMPAD0 + 2, "2"),
            (vk::NUMPAD0 + 3, "3"),
        ],
    );
    b.add(
        21.5,
        y,
        1.0,
        2.0,
        Action::Key(vk::RETURN),
        Glyph::Legend,
        "Enter",
        None,
        true,
    );

    // Space row.
    let y = 5.5;
    let mut x = 0.0;
    for (width, vk, legend) in [
        (1.25, vk::LCONTROL, "Ctrl"),
        (1.25, vk::LWIN, "Win"),
        (1.25, vk::LMENU, "Alt"),
    ] {
        b.special(x, y, width, vk, legend);
        x += width;
    }
    b.add(
        x,
        y,
        6.25,
        1.0,
        Action::Key(vk::SPACE),
        Glyph::None,
        "",
        None,
        false,
    );
    x += 6.25;
    for (vk, legend) in [
        (vk::RMENU, "Alt"),
        (vk::RWIN, "Win"),
        (vk::APPS, "Menu"),
        (vk::RCONTROL, "Ctrl"),
    ] {
        b.special(x, y, 1.25, vk, legend);
        x += 1.25;
    }
    for (x, vk, turns) in [
        (15.25, vk::LEFT, 2),
        (16.25, vk::DOWN, 3),
        (17.25, vk::RIGHT, 0),
    ] {
        b.add(
            x,
            y,
            1.0,
            1.0,
            Action::Key(vk),
            Glyph::Arrow(turns),
            "",
            None,
            true,
        );
    }
    b.key(18.5, y, 2.0, vk::NUMPAD0, "0");
    b.key(20.5, y, 1.0, vk::DECIMAL, ".");

    (b.keys, b.labels)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Modifier {
    Off,
    /// Down for the next key. `used` once a key was typed while it was held down.
    Latched {
        at: Instant,
        used: bool,
    },
    Locked,
}

/// What holds a key down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presser {
    /// That hand's ray and trigger.
    Laser(usize),
    /// That hand's controller tip.
    Touch(usize),
}

struct Hold {
    key: usize,
    by: Presser,
    /// When it repeats next. `None` for keys that do not repeat.
    repeat_at: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct TipContact {
    tip: Vec3,
    /// The tip dropped straight onto the keys.
    surface: Vec3,
}

#[derive(Clone, Copy, Debug)]
enum TouchState {
    /// Not near the keys.
    Away,
    /// Above the keys, ready to press.
    Hover(TipContact),
    Pressed(TipContact),
    /// Came in from the side or reached through: presses nothing until it rises above the keys.
    Blocked(TipContact),
}

impl TouchState {
    #[inline]
    fn is_away(self) -> bool {
        matches!(self, Self::Away)
    }

    #[inline]
    fn is_pressed(self) -> bool {
        matches!(self, Self::Pressed(_))
    }

    #[inline]
    fn tip_mark(self) -> Option<TipMark> {
        match self {
            Self::Away => None,
            Self::Hover(c) | Self::Blocked(c) => Some(TipMark {
                tip: c.tip,
                surface: c.surface,
                pressed: false,
            }),
            Self::Pressed(c) => Some(TipMark {
                tip: c.tip,
                surface: c.surface,
                pressed: true,
            }),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ShownKeyboard {
    pose: Pose,
    hovered: [Option<usize>; 2],
    touch: [TouchState; 2],
}

/// Where a ray meets the keyboard's face.
#[derive(Clone, Copy, Debug)]
pub struct KeyboardHit {
    /// Across from the left edge and down from the top, 0 to 1.
    pub u: f32,
    pub v: f32,
    pub point: Vec3,
    /// Distance along the ray.
    pub t: f32,
}

/// Where a hand's tip is over the keyboard.
#[derive(Clone, Copy, Debug)]
pub struct TipMark {
    pub tip: Vec3,
    /// The tip dropped straight onto the keys.
    pub surface: Vec3,
    pub pressed: bool,
}

pub struct VirtualKeyboard {
    visibility: Option<ShownKeyboard>,
    width: f32,
    keys: Vec<Key>,
    labels: Vec<String>,
    holds: Vec<Hold>,
    /// Indexed like `keys`; `Off` for keys that are not modifiers.
    modifiers: Vec<Modifier>,
    /// What Caps Lock and Num Lock were toggled to here. The PC may have started either way.
    caps_lock: bool,
    num_lock: bool,
    /// Index tips, when a tracked hand is poking. None keeps the controller aim's tip.
    poke_tips: [Option<Vec3>; 2],
    events: Vec<DesktopKey>,
    /// Hands owed a click in the controller.
    haptics: Vec<usize>,
    /// Monotonic counter bumped whenever any visual state (`holds`, `hovered`, `modifiers`,
    /// `caps_lock`, `num_lock`) changes, so idle 90 Hz frames skip rebuilding ~230 quads.
    visual_generation: u64,
}

impl Default for VirtualKeyboard {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualKeyboard {
    pub fn new() -> Self {
        let (keys, labels) = us_ansi();
        let modifiers = vec![Modifier::Off; keys.len()];
        Self {
            visibility: None,
            width: DEFAULT_WIDTH_M,
            keys,
            labels,
            holds: Vec::new(),
            modifiers,
            caps_lock: false,
            num_lock: false,
            poke_tips: [None; 2],
            events: Vec::new(),
            haptics: Vec::new(),
            visual_generation: 1,
        }
    }

    pub fn visual_generation(&self) -> u64 {
        self.visual_generation
    }

    #[inline]
    fn mark_visual_dirty(&mut self) {
        self.visual_generation = self.visual_generation.wrapping_add(1);
    }

    #[inline]
    fn set_hovered(&mut self, hand: usize, key: Option<usize>) {
        if let Some(vis) = &mut self.visibility
            && vis.hovered[hand] != key
        {
            vis.hovered[hand] = key;
            self.mark_visual_dirty();
        }
    }

    pub fn shown(&self) -> bool {
        self.visibility.is_some()
    }

    pub fn pose(&self) -> Pose {
        self.visibility.map_or(Pose::IDENTITY, |vis| vis.pose)
    }

    pub fn set_pose(&mut self, pose: Pose) {
        if let Some(vis) = &mut self.visibility {
            vis.pose = Pose {
                orientation: pose.orientation.normalize(),
                position: pose.position,
            };
        }
    }

    pub fn size(&self) -> (f32, f32) {
        let (canvas_w, canvas_h) = canvas_size();
        (self.width, self.width * canvas_h / canvas_w)
    }

    /// Keeps the layout's aspect: only the width counts.
    pub fn set_width(&mut self, width: f32) {
        if width.is_finite() {
            self.width = width.clamp(MIN_WIDTH_M, MAX_WIDTH_M);
        }
    }

    /// Pops up below the eyes and in front of them, facing them. It keeps its size.
    pub fn show(&mut self, head: Pose) {
        let forward = head.orientation * Vec3::NEG_Z;
        let flat = Vec3::new(forward.x, 0.0, forward.z);
        let forward = if flat.length_squared() > 1e-6 {
            flat.normalize()
        } else {
            Vec3::NEG_Z
        };
        let position = head.position + forward * POP_FORWARD_M - Vec3::Y * POP_BELOW_M;
        let pose = Pose {
            orientation: facing(head.position, position),
            position,
        };
        let had_hover = self.visibility.is_some_and(|vis| vis.hovered != [None; 2]);
        self.visibility = Some(ShownKeyboard {
            pose,
            hovered: [None; 2],
            touch: [TouchState::Away; 2],
        });
        if had_hover {
            self.mark_visual_dirty();
        }
    }

    /// Lets go of every key and modifier still down on the PC, then disappears.
    pub fn hide(&mut self) {
        self.release_everything();
        let had_hover = self
            .visibility
            .take()
            .is_some_and(|vis| vis.hovered != [None; 2]);
        if had_hover {
            self.mark_visual_dirty();
        }
    }

    pub fn toggle(&mut self, head: Pose) {
        if self.shown() {
            self.hide();
        } else {
            self.show(head);
        }
    }

    /// Key events for the PC, in order.
    pub fn take_events(&mut self) -> Vec<DesktopKey> {
        std::mem::take(&mut self.events)
    }

    /// Hands that pressed a key since the last call, for a click in the controller.
    pub fn take_haptics(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.haptics)
    }

    /// Where each tracked hand's index tip is. A missing tip keeps the aim pose's own.
    pub fn set_poke_tips(&mut self, tips: [Option<Vec3>; 2]) {
        self.poke_tips = tips;
    }

    /// The tip of each hand near the keys, for the ring drawn under it.
    pub fn tips(&self) -> [Option<TipMark>; 2] {
        match self.visibility {
            Some(vis) => [vis.touch[0].tip_mark(), vis.touch[1].tip_mark()],
            None => [None; 2],
        }
    }

    /// Where `aim`'s ray meets the front of the keyboard.
    pub fn ray_hit(&self, aim: Pose) -> Option<KeyboardHit> {
        let pose = self.visibility?.pose;
        let normal = pose.orientation * Vec3::Z;
        let direction = aim.orientation * Vec3::NEG_Z;
        let denom = direction.dot(normal);
        if denom > -1e-4 {
            return None;
        }
        let t = (pose.position - aim.position).dot(normal) / denom;
        if t <= 0.0 {
            return None;
        }
        let point = aim.position + direction * t;
        let local = pose.orientation.inverse() * (point - pose.position);
        let (width, height) = self.size();
        if local.x.abs() > width * 0.5 + 0.001 || local.y.abs() > height * 0.5 + 0.001 {
            return None;
        }
        Some(KeyboardHit {
            u: (local.x / width + 0.5).clamp(0.0, 1.0),
            v: (0.5 - local.y / height).clamp(0.0, 1.0),
            point,
            t,
        })
    }

    /// The key at `u`, `v` across and down the keyboard.
    fn key_at(&self, u: f32, v: f32) -> Option<usize> {
        let (canvas_w, canvas_h) = canvas_size();
        let x = u * canvas_w - MARGIN;
        let y = v * canvas_h - MARGIN;
        self.keys.iter().position(|key| key.contains(x, y))
    }

    /// A hand's ray this tick: `hit` is where it meets the keyboard, if it does and nothing is
    /// nearer. A press starts on the frame the trigger goes down; it lasts until the trigger lets
    /// go, wherever the ray moves. Returns whether the keyboard keeps this hand's ray.
    pub fn laser(
        &mut self,
        hand: usize,
        hit: Option<(f32, f32)>,
        down: bool,
        rising: bool,
        now: Instant,
    ) -> bool {
        let presser = Presser::Laser(hand);
        let holding = self.holds.iter().any(|hold| hold.by == presser);
        if holding && !down {
            self.release(presser);
        }
        let Some(vis) = self.visibility else {
            return false;
        };
        if !vis.touch[hand].is_away() {
            return true;
        }
        let next_hover = hit.and_then(|(u, v)| self.key_at(u, v));
        self.set_hovered(hand, next_hover);
        if rising && let Some(key) = next_hover {
            self.press(key, presser, now);
        }
        self.shown() && (hit.is_some() || self.holds.iter().any(|hold| hold.by == presser))
    }

    /// The keyboard is still holding a key for this hand's ray.
    pub fn laser_holding(&self, hand: usize) -> bool {
        self.holds
            .iter()
            .any(|hold| hold.by == Presser::Laser(hand))
    }

    /// Moves each hand's tip over the keys, pressing and releasing what it pokes. Returns which
    /// hands are near enough that their rays should leave the keyboard alone.
    pub fn poll_touch(&mut self, aims: [Option<Pose>; 2], now: Instant) -> [bool; 2] {
        if self.visibility.is_none() {
            return [false; 2];
        }
        let mut near = [false; 2];
        let (width, height) = self.size();
        for hand in 0..2 {
            let Some(vis) = self.visibility else {
                break;
            };
            let pose = vis.pose;
            let cur_touch = vis.touch[hand];
            let presser = Presser::Touch(hand);
            let tip = self.poke_tips[hand].or_else(|| {
                aims[hand].map(|aim| aim.position + aim.orientation * Vec3::NEG_Z * TIP_FORWARD_M)
            });
            let local = tip.map(|tip| pose.orientation.inverse() * (tip - pose.position));
            let over = local.filter(|local| {
                local.x.abs() <= width * 0.5 + TOUCH_EDGE_M
                    && local.y.abs() <= height * 0.5 + TOUCH_EDGE_M
                    && local.z <= TOUCH_HOVER_M
                    && local.z >= -TOUCH_THROUGH_M
            });
            let Some(local) = over else {
                if cur_touch.is_pressed() {
                    self.release(presser);
                }
                if !cur_touch.is_away() {
                    self.set_hovered(hand, None);
                }
                if let Some(vis) = &mut self.visibility {
                    vis.touch[hand] = TouchState::Away;
                }
                continue;
            };
            near[hand] = true;
            let u = (local.x / width + 0.5).clamp(0.0, 1.0);
            let v = (0.5 - local.y / height).clamp(0.0, 1.0);
            let key = self.key_at(u, v);
            let depth = local.z;
            let tip = tip.unwrap();
            let contact = TipContact {
                tip,
                surface: tip - pose.orientation * Vec3::Z * depth,
            };
            let next_touch = match cur_touch {
                TouchState::Pressed(_) if depth > TOUCH_RELEASE_M => {
                    self.release(presser);
                    TouchState::Hover(contact)
                }
                TouchState::Pressed(_) => TouchState::Pressed(contact),
                TouchState::Blocked(_) if depth > TOUCH_RELEASE_M => TouchState::Hover(contact),
                TouchState::Blocked(_) => TouchState::Blocked(contact),
                TouchState::Hover(_) if depth <= TOUCH_PRESS_M => match key {
                    Some(key) => {
                        self.press(key, presser, now);
                        TouchState::Pressed(contact)
                    }
                    None => TouchState::Blocked(contact),
                },
                TouchState::Hover(_) => TouchState::Hover(contact),
                // Arrived at the keys from the side or from behind.
                TouchState::Away if depth <= TOUCH_PRESS_M => TouchState::Blocked(contact),
                TouchState::Away => TouchState::Hover(contact),
            };
            // Re-borrow after `self.press`: Action::Close may have hidden the keyboard.
            let Some(vis) = &mut self.visibility else {
                break;
            };
            vis.touch[hand] = next_touch;
            if !next_touch.is_pressed() {
                let next_hover = key.filter(|_| matches!(next_touch, TouchState::Hover(_)));
                self.set_hovered(hand, next_hover);
            }
        }
        near
    }

    /// Sends repeats for keys held past the delay.
    pub fn tick(&mut self, now: Instant) {
        for index in 0..self.holds.len() {
            let Some(at) = self.holds[index].repeat_at else {
                continue;
            };
            if now < at {
                continue;
            }
            self.holds[index].repeat_at = Some(now + REPEAT_INTERVAL);
            if let Some(vk) = self.keys[self.holds[index].key].vk() {
                self.events.push(DesktopKey { vk, down: true });
            }
        }
    }

    fn press(&mut self, key: usize, by: Presser, now: Instant) {
        self.haptics.push(match by {
            Presser::Laser(hand) | Presser::Touch(hand) => hand,
        });
        let vk = match self.keys[key].action {
            Action::Close => {
                self.hide();
                return;
            }
            Action::Key(vk) => vk,
        };
        if is_modifier(vk) {
            self.modifiers[key] = match self.modifiers[key] {
                Modifier::Off => {
                    self.events.push(DesktopKey { vk, down: true });
                    Modifier::Latched {
                        at: now,
                        used: false,
                    }
                }
                Modifier::Latched { at, used: false } if now.duration_since(at) <= DOUBLE_TAP => {
                    Modifier::Locked
                }
                Modifier::Latched { .. } | Modifier::Locked => {
                    self.events.push(DesktopKey { vk, down: false });
                    Modifier::Off
                }
            };
            self.holds.push(Hold {
                key,
                by,
                repeat_at: None,
            });
            self.mark_visual_dirty();
            return;
        }
        match vk {
            vk::CAPITAL => self.caps_lock = !self.caps_lock,
            vk::NUMLOCK => self.num_lock = !self.num_lock,
            _ => {}
        }
        if !self.holds.iter().any(|hold| hold.key == key) {
            self.events.push(DesktopKey { vk, down: true });
        }
        self.holds.push(Hold {
            key,
            by,
            repeat_at: repeats(vk).then_some(now + REPEAT_DELAY),
        });
        self.mark_visual_dirty();
    }

    fn release(&mut self, by: Presser) {
        let Some(index) = self.holds.iter().position(|hold| hold.by == by) else {
            return;
        };
        let key = self.holds.remove(index).key;
        self.mark_visual_dirty();
        let Some(vk) = self.keys[key].vk() else {
            return;
        };
        if is_modifier(vk) {
            // Let go after a key was typed with it held: it was a held modifier, not a tap.
            if matches!(self.modifiers[key], Modifier::Latched { used: true, .. })
                && !self.holds.iter().any(|hold| hold.key == key)
            {
                self.events.push(DesktopKey { vk, down: false });
                self.modifiers[key] = Modifier::Off;
            }
            return;
        }
        if self.holds.iter().any(|hold| hold.key == key) {
            return;
        }
        self.events.push(DesktopKey { vk, down: false });
        let typing = self
            .holds
            .iter()
            .any(|hold| self.keys[hold.key].vk().is_some_and(|vk| !is_modifier(vk)));
        if typing {
            return;
        }
        // The key that a tapped modifier was waiting for is typed: let go of it. One still held
        // stays down until its own release.
        for index in 0..self.keys.len() {
            let Modifier::Latched { at, .. } = self.modifiers[index] else {
                continue;
            };
            if self.holds.iter().any(|hold| hold.key == index) {
                self.modifiers[index] = Modifier::Latched { at, used: true };
            } else if let Some(vk) = self.keys[index].vk() {
                self.events.push(DesktopKey { vk, down: false });
                self.modifiers[index] = Modifier::Off;
            }
        }
    }

    fn release_everything(&mut self) {
        let mut dirty = !self.holds.is_empty();
        let mut released: Vec<usize> = Vec::new();
        for hold in std::mem::take(&mut self.holds) {
            if released.contains(&hold.key) {
                continue;
            }
            released.push(hold.key);
            if let Some(vk) = self.keys[hold.key].vk()
                && !is_modifier(vk)
            {
                self.events.push(DesktopKey { vk, down: false });
            }
        }
        for index in 0..self.keys.len() {
            if self.modifiers[index] != Modifier::Off {
                if let Some(vk) = self.keys[index].vk() {
                    self.events.push(DesktopKey { vk, down: false });
                }
                self.modifiers[index] = Modifier::Off;
                dirty = true;
            }
        }
        if dirty {
            self.mark_visual_dirty();
        }
    }

    fn shift_active(&self) -> bool {
        self.keys.iter().zip(&self.modifiers).any(|(key, state)| {
            *state != Modifier::Off && matches!(key.vk(), Some(vk::LSHIFT | vk::RSHIFT))
        })
    }

    /// The keyboard drawn in its own frame, `canvas_size()` meters, centered on the origin and
    /// facing +Z. It changes only when a key's look does.
    pub fn quads(&self) -> Vec<MenuQuad> {
        let (canvas_w, canvas_h) = canvas_size();
        let lines = self.labels.len().max(1) as f32;
        let shift = self.shift_active();
        let mut quads = Vec::with_capacity(self.keys.len() * 3 + 4);
        let mut shadow = rect(0.0, 0.0, canvas_w * 0.5 + 0.12, canvas_h * 0.5 + 0.12, 0.45);
        shadow.color = CARD_SHADOW;
        quads.push(shadow);
        let mut card = rect(0.0, 0.0, canvas_w * 0.5, canvas_h * 0.5, 0.35);
        card.color = CARD;
        quads.push(card);
        let mut legends = Vec::with_capacity(self.keys.len() * 2);
        for (index, key) in self.keys.iter().enumerate() {
            let [left, top, width, height] = key.rect;
            let center_x = -canvas_w * 0.5 + MARGIN + left + width * 0.5;
            let center_y = canvas_h * 0.5 - MARGIN - top - height * 0.5;
            let pressed = self.holds.iter().any(|hold| hold.key == index);
            let hovered = self
                .visibility
                .is_some_and(|vis| vis.hovered.contains(&Some(index)));
            let fill = match (key.action, self.modifiers[index]) {
                (_, Modifier::Locked) => MODIFIER_LOCKED,
                _ if pressed => KEY_PRESSED,
                (Action::Close, _) if hovered => CLOSE_HOVER,
                (Action::Close, _) => CLOSE,
                (_, Modifier::Latched { .. }) => MODIFIER_LATCHED,
                _ if hovered => KEY_HOVER,
                _ if key.special => KEY_SPECIAL,
                _ => KEY,
            };
            let inset = if pressed { PRESSED_INSET } else { CAP_INSET };
            let mut cap = rect(
                center_x,
                center_y,
                width * 0.5 - inset,
                height * 0.5 - inset,
                0.12,
            );
            cap.color = fill;
            quads.push(cap);

            let indicator = match key.vk() {
                Some(vk::CAPITAL) => self.caps_lock,
                Some(vk::NUMLOCK) => self.num_lock,
                _ => false,
            };
            if indicator {
                let mut dot = rect(
                    center_x + width * 0.5 - 0.2,
                    center_y + height * 0.5 - 0.2,
                    0.06,
                    0.06,
                    0.06,
                );
                dot.color = INDICATOR;
                quads.push(dot);
            }

            let span = |line: usize| [line as f32 / lines, (line as f32 + 1.0) / lines];
            match key.glyph {
                Glyph::None => {}
                Glyph::Legend => match key.shifted {
                    Some(shifted) => {
                        let (main_color, shifted_color) = if shift {
                            (TEXT_MUTED, TEXT)
                        } else {
                            (TEXT, TEXT_MUTED)
                        };
                        legends.push(legend(
                            center_x,
                            center_y + 0.2,
                            key.legend_size,
                            span(shifted),
                            shifted_color,
                        ));
                        legends.push(legend(
                            center_x,
                            center_y - 0.18,
                            key.legend_size,
                            span(key.legend),
                            main_color,
                        ));
                    }
                    None => legends.push(legend(
                        center_x,
                        center_y,
                        key.legend_size,
                        span(key.legend),
                        TEXT,
                    )),
                },
                Glyph::Arrow(turns) => {
                    let angle = turns as f32 * std::f32::consts::FRAC_PI_2;
                    let (sin, cos) = angle.sin_cos();
                    let along =
                        |distance: f32| (center_x + cos * distance, center_y + sin * distance);
                    let (shaft_x, shaft_y) = along(-0.04);
                    quads.push(stroke(shaft_x, shaft_y, 0.18, 0.03, angle, TEXT));
                    let (tip_x, tip_y) = along(0.16);
                    for side in [-1.0, 1.0] {
                        let barb = angle + side * 2.4;
                        let (barb_sin, barb_cos) = barb.sin_cos();
                        quads.push(stroke(
                            tip_x + barb_cos * 0.09,
                            tip_y + barb_sin * 0.09,
                            0.11,
                            0.03,
                            barb,
                            TEXT,
                        ));
                    }
                }
                Glyph::Cross => {
                    for angle in [std::f32::consts::FRAC_PI_4, -std::f32::consts::FRAC_PI_4] {
                        quads.push(stroke(center_x, center_y, 0.22, 0.035, angle, TEXT));
                    }
                }
            }
        }
        // Legends after every cap: a legend quad is wider than its key, and its clear part
        // must not cover the next cap.
        quads.extend(legends);
        quads
    }
}

/// The legend lines of the layout, matching `VirtualKeyboard::quads`' label spans.
pub fn labels() -> Vec<String> {
    us_ansi().1
}

/// The keyboard's drawing frame in meters: one key unit is one meter.
pub fn canvas_size() -> (f32, f32) {
    (LAYOUT_W + MARGIN * 2.0, LAYOUT_H + MARGIN * 2.0)
}

/// Texture pixels for the keyboard's panel picture.
pub fn texture_size() -> (u32, u32) {
    let (width, height) = canvas_size();
    let even = |meters: f32| ((meters * KEY_UNIT_PX).round() as u32).max(2) & !1;
    (even(width), even(height))
}

/// A keyboard at `position` faces the eyes at `head` with its top edge level, leaned back
/// `EXTRA_LEAN_DEG` farther than that, and never past `MAX_LEAN_DEG` from upright.
pub fn facing(head: Vec3, position: Vec3) -> Quat {
    let back = head - position;
    let flat = Vec3::new(back.x, 0.0, back.z);
    let toward = if flat.length_squared() > 1e-6 {
        flat.normalize()
    } else {
        Vec3::Z
    };
    let elevation = back.y.atan2(flat.length());
    let lean = (elevation + EXTRA_LEAN_DEG.to_radians()).clamp(0.0, MAX_LEAN_DEG.to_radians());
    let normal = toward * lean.cos() + Vec3::Y * lean.sin();
    let right = Vec3::Y.cross(toward).normalize();
    let up = normal.cross(right);
    Quat::from_mat3(&Mat3::from_cols(right, up, normal))
}

fn rect(center_x: f32, center_y: f32, half_w: f32, half_h: f32, radius: f32) -> MenuQuad {
    MenuQuad {
        center: Vec3::new(center_x, center_y, 0.0),
        right: Vec3::new(half_w.max(0.0), 0.0, 0.0),
        up: Vec3::new(0.0, half_h.max(0.0), 0.0),
        color: [1.0; 4],
        kind: MenuQuadKind::Fill {
            corner_radius: radius,
        },
    }
}

/// A bar `half_length` long from its center each way, turned `angle` from the x axis.
fn stroke(
    center_x: f32,
    center_y: f32,
    half_length: f32,
    half_thickness: f32,
    angle: f32,
    color: [f32; 4],
) -> MenuQuad {
    let (sin, cos) = angle.sin_cos();
    MenuQuad {
        center: Vec3::new(center_x, center_y, 0.0),
        right: Vec3::new(cos, sin, 0.0) * half_length,
        up: Vec3::new(-sin, cos, 0.0) * half_thickness,
        color,
        kind: MenuQuadKind::Fill {
            corner_radius: half_thickness,
        },
    }
}

fn legend(center_x: f32, center_y: f32, height: f32, span: [f32; 2], color: [f32; 4]) -> MenuQuad {
    MenuQuad {
        center: Vec3::new(center_x, center_y, 0.0),
        right: Vec3::new(height * KEY_LABEL_ASPECT * 0.5, 0.0, 0.0),
        up: Vec3::new(0.0, height * 0.5, 0.0),
        color,
        kind: MenuQuadKind::Label { span },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown_keyboard() -> VirtualKeyboard {
        let mut keyboard = VirtualKeyboard::new();
        keyboard.show(Pose {
            orientation: Quat::IDENTITY,
            position: Vec3::new(0.0, 1.6, 0.0),
        });
        keyboard
    }

    fn key_index(keyboard: &VirtualKeyboard, vk: u16) -> usize {
        keyboard
            .keys
            .iter()
            .position(|key| key.vk() == Some(vk))
            .unwrap()
    }

    fn tap(keyboard: &mut VirtualKeyboard, vk: u16, now: Instant) {
        let key = key_index(keyboard, vk);
        keyboard.press(key, Presser::Laser(1), now);
        keyboard.release(Presser::Laser(1));
    }

    fn down(vk: u16) -> DesktopKey {
        DesktopKey { vk, down: true }
    }

    fn up(vk: u16) -> DesktopKey {
        DesktopKey { vk, down: false }
    }

    /// The point in the room over the center of `vk`'s key, `height` meters above its face.
    fn over_key(keyboard: &VirtualKeyboard, vk: u16, height: f32) -> Vec3 {
        let key = &keyboard.keys[key_index(keyboard, vk)];
        let (canvas_w, canvas_h) = canvas_size();
        let [left, top, width, key_h] = key.rect;
        let u = (MARGIN + left + width * 0.5) / canvas_w;
        let v = (MARGIN + top + key_h * 0.5) / canvas_h;
        let (w, h) = keyboard.size();
        let local = Vec3::new((u - 0.5) * w, (0.5 - v) * h, height);
        let pose = keyboard.pose();
        pose.position + pose.orientation * local
    }

    /// An aim pose whose tip sits at `tip`, pointing straight down into the keyboard.
    fn tip_at(keyboard: &VirtualKeyboard, tip: Vec3) -> Pose {
        let normal = keyboard.pose().orientation * Vec3::Z;
        let orientation = Quat::from_rotation_arc(Vec3::NEG_Z, -normal);
        Pose {
            orientation,
            position: tip + normal * TIP_FORWARD_M,
        }
    }

    #[test]
    fn the_full_size_layout_has_every_key_once_without_overlaps() {
        let keyboard = VirtualKeyboard::new();
        let keys = &keyboard.keys;
        // 104 keys of a full-size ANSI board, plus the close key.
        assert_eq!(keys.len(), 105);
        for (index, a) in keys.iter().enumerate() {
            for b in &keys[index + 1..] {
                let [ax, ay, aw, ah] = a.rect;
                let [bx, by, bw, bh] = b.rect;
                let apart = ax + aw <= bx || bx + bw <= ax || ay + ah <= by || by + bh <= ay;
                assert!(apart, "{:?} overlaps {:?}", a.rect, b.rect);
            }
            let [x, y, w, h] = a.rect;
            assert!(x >= 0.0 && y >= 0.0 && x + w <= LAYOUT_W && y + h <= LAYOUT_H);
        }
        // The main block's rows each end at 15 units.
        for y in [1.5, 2.5, 3.5, 4.5, 5.5] {
            let end = keys
                .iter()
                .filter(|key| key.rect[1] == y && key.rect[0] < 15.0)
                .map(|key| key.rect[0] + key.rect[2])
                .fold(0.0, f32::max);
            assert_eq!(end, 15.0, "row at {y}");
        }
        let unique: std::collections::HashSet<_> = keyboard.labels.iter().collect();
        assert_eq!(unique.len(), keyboard.labels.len());
    }

    #[test]
    fn a_tapped_shift_holds_for_the_next_key_only() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        tap(&mut keyboard, vk::LSHIFT, now);
        tap(&mut keyboard, 'A' as u16, now + Duration::from_secs(1));
        tap(&mut keyboard, 'B' as u16, now + Duration::from_secs(2));
        assert_eq!(
            keyboard.take_events(),
            vec![
                down(vk::LSHIFT),
                down('A' as u16),
                up('A' as u16),
                up(vk::LSHIFT),
                down('B' as u16),
                up('B' as u16),
            ]
        );
    }

    #[test]
    fn a_double_tapped_modifier_locks_until_tapped_again() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        tap(&mut keyboard, vk::LCONTROL, now);
        tap(
            &mut keyboard,
            vk::LCONTROL,
            now + Duration::from_millis(200),
        );
        tap(&mut keyboard, 'C' as u16, now + Duration::from_secs(1));
        tap(&mut keyboard, 'V' as u16, now + Duration::from_secs(2));
        tap(&mut keyboard, vk::LCONTROL, now + Duration::from_secs(3));
        assert_eq!(
            keyboard.take_events(),
            vec![
                down(vk::LCONTROL),
                down('C' as u16),
                up('C' as u16),
                down('V' as u16),
                up('V' as u16),
                up(vk::LCONTROL),
            ]
        );
    }

    #[test]
    fn a_modifier_held_by_one_hand_stays_down_for_keys_the_other_types() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        let ctrl = key_index(&keyboard, vk::LCONTROL);
        keyboard.press(ctrl, Presser::Laser(0), now);
        tap(&mut keyboard, 'C' as u16, now);
        tap(&mut keyboard, 'V' as u16, now);
        keyboard.release(Presser::Laser(0));
        tap(&mut keyboard, 'X' as u16, now);
        assert_eq!(
            keyboard.take_events(),
            vec![
                down(vk::LCONTROL),
                down('C' as u16),
                up('C' as u16),
                down('V' as u16),
                up('V' as u16),
                up(vk::LCONTROL),
                down('X' as u16),
                up('X' as u16),
            ]
        );
    }

    #[test]
    fn a_held_key_repeats_after_the_delay_and_not_a_held_modifier() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        let shift = key_index(&keyboard, vk::LSHIFT);
        let a = key_index(&keyboard, 'A' as u16);
        keyboard.press(shift, Presser::Laser(0), now);
        keyboard.press(a, Presser::Laser(1), now);
        keyboard.tick(now + Duration::from_millis(400));
        keyboard.tick(now + Duration::from_millis(510));
        keyboard.tick(now + Duration::from_millis(520));
        keyboard.tick(now + Duration::from_millis(545));
        let repeats = keyboard
            .take_events()
            .iter()
            .filter(|event| **event == down('A' as u16))
            .count();
        // The press, then one repeat at 510 ms and the next 33 ms later.
        assert_eq!(repeats, 3);
    }

    #[test]
    fn hiding_lets_go_of_held_keys_and_modifiers() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        tap(&mut keyboard, vk::LMENU, now);
        let a = key_index(&keyboard, 'A' as u16);
        keyboard.press(a, Presser::Touch(0), now);
        keyboard.take_events();
        keyboard.hide();
        let mut released = keyboard.take_events();
        released.sort_by_key(|event| event.vk);
        assert_eq!(released, vec![up('A' as u16), up(vk::LMENU)]);
        assert!(!keyboard.shown());
    }

    #[test]
    fn the_close_key_hides_the_keyboard_without_typing() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        let close = keyboard
            .keys
            .iter()
            .position(|key| key.action == Action::Close)
            .unwrap();
        keyboard.press(close, Presser::Laser(1), now);
        keyboard.release(Presser::Laser(1));
        assert!(!keyboard.shown());
        assert!(keyboard.take_events().is_empty());
    }

    #[test]
    fn a_tip_presses_only_coming_down_onto_a_key_and_lets_go_lifting_off() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        let hover = tip_at(&keyboard, over_key(&keyboard, 'J' as u16, 0.03));
        let touching = tip_at(&keyboard, over_key(&keyboard, 'J' as u16, 0.002));
        let lifted = tip_at(&keyboard, over_key(&keyboard, 'J' as u16, 0.02));
        assert_eq!(keyboard.poll_touch([None, Some(hover)], now), [false, true]);
        assert!(keyboard.take_events().is_empty());
        keyboard.poll_touch([None, Some(touching)], now);
        assert_eq!(keyboard.take_events(), vec![down('J' as u16)]);
        assert_eq!(keyboard.take_haptics(), vec![1]);
        // Pushing deeper while pressed does not press again.
        keyboard.poll_touch([None, Some(touching)], now);
        assert!(keyboard.take_events().is_empty());
        keyboard.poll_touch([None, Some(lifted)], now);
        assert_eq!(keyboard.take_events(), vec![up('J' as u16)]);
    }

    #[test]
    fn an_index_tip_pokes_a_key_without_an_aim_ray() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        let hover = over_key(&keyboard, 'J' as u16, 0.03);
        let touching = over_key(&keyboard, 'J' as u16, 0.002);
        keyboard.set_poke_tips([None, Some(hover)]);
        assert_eq!(keyboard.poll_touch([None, None], now), [false, true]);
        assert!(keyboard.take_events().is_empty());
        keyboard.set_poke_tips([None, Some(touching)]);
        keyboard.poll_touch([None, None], now);
        assert_eq!(keyboard.take_events(), vec![down('J' as u16)]);
    }

    #[test]
    fn a_tip_arriving_from_the_side_at_key_level_presses_nothing() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        let touching = tip_at(&keyboard, over_key(&keyboard, 'K' as u16, 0.002));
        keyboard.poll_touch([Some(touching), None], now);
        keyboard.poll_touch([Some(touching), None], now);
        assert!(keyboard.take_events().is_empty());
    }

    #[test]
    fn a_ray_presses_the_key_it_points_at_until_its_trigger_lets_go() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        let target = over_key(&keyboard, 'Q' as u16, 0.0);
        let eye = Vec3::new(0.1, 1.6, 0.0);
        let aim = Pose {
            orientation: Quat::from_rotation_arc(Vec3::NEG_Z, (target - eye).normalize()),
            position: eye,
        };
        let hit = keyboard.ray_hit(aim).expect("the ray meets the keyboard");
        assert!(keyboard.laser(1, Some((hit.u, hit.v)), true, true, now));
        assert_eq!(keyboard.take_events(), vec![down('Q' as u16)]);
        // The ray slides off while held: the key stays down until the trigger lets go.
        assert!(keyboard.laser(1, None, true, false, now));
        assert!(keyboard.take_events().is_empty());
        assert!(!keyboard.laser(1, None, false, false, now));
        assert_eq!(keyboard.take_events(), vec![up('Q' as u16)]);
    }

    #[test]
    fn it_pops_up_below_the_eyes_leaned_back_toward_them() {
        let keyboard = shown_keyboard();
        let head = Vec3::new(0.0, 1.6, 0.0);
        let pose = keyboard.pose();
        assert!(pose.position.y < head.y - 0.3);
        let normal = pose.orientation * Vec3::Z;
        let to_eyes = (head - pose.position).normalize();
        // Facing the eyes, then leaned back a little farther: the face points above them.
        let lean_over_eyes = normal.y.asin() - to_eyes.y.asin();
        assert!((lean_over_eyes - EXTRA_LEAN_DEG.to_radians()).abs() < 1e-3);
        // The top edge stays level.
        assert!((pose.orientation * Vec3::X).y.abs() < 1e-5);
    }

    #[test]
    fn visual_generation_stays_steady_when_idle_and_advances_on_hover_or_press() {
        let mut keyboard = shown_keyboard();
        let now = Instant::now();
        let initial_gen = keyboard.visual_generation();

        // Repeated idle laser misses must not bump visual_generation.
        keyboard.laser(1, None, false, false, now);
        keyboard.laser(1, None, false, false, now);
        assert_eq!(keyboard.visual_generation(), initial_gen);

        // Hovering a key bumps once; staying on the same key does not bump again.
        let target = over_key(&keyboard, 'A' as u16, 0.0);
        let eye = Vec3::new(0.0, 1.6, 0.0);
        let aim = Pose {
            orientation: Quat::from_rotation_arc(Vec3::NEG_Z, (target - eye).normalize()),
            position: eye,
        };
        let hit = keyboard.ray_hit(aim).unwrap();
        keyboard.laser(1, Some((hit.u, hit.v)), false, false, now);
        let hovered_gen = keyboard.visual_generation();
        assert_ne!(hovered_gen, initial_gen);
        keyboard.laser(1, Some((hit.u, hit.v)), false, false, now);
        assert_eq!(keyboard.visual_generation(), hovered_gen);

        // Pressing and releasing each advance the generation.
        keyboard.laser(1, Some((hit.u, hit.v)), true, true, now);
        let pressed_gen = keyboard.visual_generation();
        assert_ne!(pressed_gen, hovered_gen);
        keyboard.laser(1, Some((hit.u, hit.v)), false, false, now);
        assert_ne!(keyboard.visual_generation(), pressed_gen);
    }
}
