use balvr_common::parking_lot::Mutex;
use balvr_packets::ButtonValue;
use std::{
    collections::{HashSet, VecDeque},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// Pico's right-controller capture button. Godot receives it as joy button -141, which is
/// `keyCode - KEYCODE_BUTTON_1 + 20` for `KEYCODE_CAMERA` (27).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const KEYCODE_CAMERA: u32 = 27;

/// A press held this long is not a tap, so release does not recenter.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const HOLD: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub enum CaptureGesture {
    /// Short tap with no chord button pressed (context-sensitive: panel menu / Quick Menu).
    Tap,
    /// `Capture + A` or `Capture + X`.
    Recenter,
    /// `Capture + B` or `Capture + Y`.
    ToggleKeyboard,
    /// `Capture + Left/Right Grip`.
    ToggleEditMode,
    /// `Capture + Left/Right Trigger`.
    ToggleFlashlight { right: bool },
}

const CHORD_FLASHLIGHT_LEFT: u8 = 1 << 0;
const CHORD_FLASHLIGHT_RIGHT: u8 = 1 << 1;
const CHORD_RECENTER: u8 = 1 << 2;
const CHORD_KEYBOARD: u8 = 1 << 3;
const CHORD_EDIT_MODE: u8 = 1 << 4;

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Default)]
enum CapturePressState {
    #[default]
    Idle,
    Held {
        down_at: Instant,
        fired_mask: u8,
    },
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub struct CaptureButton {
    state: CapturePressState,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl CaptureButton {
    pub fn new() -> Self {
        Self {
            state: CapturePressState::Idle,
        }
    }

    pub fn on_down(&mut self, now: Instant, repeat: bool) {
        if repeat || !matches!(self.state, CapturePressState::Idle) {
            return;
        }
        self.state = CapturePressState::Held {
            down_at: now,
            fired_mask: 0,
        };
        CAPTURE_HELD.store(true, Ordering::Relaxed);
    }

    pub fn on_up(&mut self, now: Instant) -> Option<CaptureGesture> {
        let CapturePressState::Held {
            down_at,
            fired_mask,
        } = std::mem::replace(&mut self.state, CapturePressState::Idle)
        else {
            return None;
        };
        CAPTURE_HELD.store(false, Ordering::Relaxed);
        let consumed = fired_mask != 0 || now.saturating_duration_since(down_at) >= HOLD;
        if consumed {
            None
        } else {
            Some(CaptureGesture::Tap)
        }
    }

    /// While the capture button is held:
    /// - L/R trigger toggles that hand's passthrough flashlight;
    /// - L/R grip toggles VR overlay Edit Mode;
    /// - A/X recenters;
    /// - B/Y toggles the virtual keyboard.
    pub fn poll(
        &mut self,
        left_trigger_down: bool,
        right_trigger_down: bool,
        primary_down: bool,
        secondary_down: bool,
        grip_down: bool,
    ) -> Option<CaptureGesture> {
        let CapturePressState::Held { fired_mask, .. } = &mut self.state else {
            return None;
        };
        if left_trigger_down && (*fired_mask & CHORD_FLASHLIGHT_LEFT) == 0 {
            *fired_mask |= CHORD_FLASHLIGHT_LEFT;
            return Some(CaptureGesture::ToggleFlashlight { right: false });
        }
        if right_trigger_down && (*fired_mask & CHORD_FLASHLIGHT_RIGHT) == 0 {
            *fired_mask |= CHORD_FLASHLIGHT_RIGHT;
            return Some(CaptureGesture::ToggleFlashlight { right: true });
        }
        if primary_down && (*fired_mask & CHORD_RECENTER) == 0 {
            *fired_mask |= CHORD_RECENTER;
            return Some(CaptureGesture::Recenter);
        }
        if secondary_down && (*fired_mask & CHORD_KEYBOARD) == 0 {
            *fired_mask |= CHORD_KEYBOARD;
            return Some(CaptureGesture::ToggleKeyboard);
        }
        if grip_down && (*fired_mask & CHORD_EDIT_MODE) == 0 {
            *fired_mask |= CHORD_EDIT_MODE;
            return Some(CaptureGesture::ToggleEditMode);
        }
        None
    }
}

static LEFT_TRIGGER_DOWN: AtomicBool = AtomicBool::new(false);
static RIGHT_TRIGGER_DOWN: AtomicBool = AtomicBool::new(false);
static PRIMARY_BUTTON_DOWN: AtomicBool = AtomicBool::new(false);
static SECONDARY_BUTTON_DOWN: AtomicBool = AtomicBool::new(false);
static GRIP_BUTTON_DOWN: AtomicBool = AtomicBool::new(false);

pub fn set_left_trigger_down(down: bool) {
    LEFT_TRIGGER_DOWN.store(down, Ordering::Relaxed);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn left_trigger_down() -> bool {
    LEFT_TRIGGER_DOWN.load(Ordering::Relaxed)
}

pub fn set_right_trigger_down(down: bool) {
    RIGHT_TRIGGER_DOWN.store(down, Ordering::Relaxed);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn right_trigger_down() -> bool {
    RIGHT_TRIGGER_DOWN.load(Ordering::Relaxed)
}

pub fn set_primary_button_down(down: bool) {
    PRIMARY_BUTTON_DOWN.store(down, Ordering::Relaxed);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn primary_button_down() -> bool {
    PRIMARY_BUTTON_DOWN.load(Ordering::Relaxed)
}

pub fn set_secondary_button_down(down: bool) {
    SECONDARY_BUTTON_DOWN.store(down, Ordering::Relaxed);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn secondary_button_down() -> bool {
    SECONDARY_BUTTON_DOWN.load(Ordering::Relaxed)
}

pub fn set_grip_button_down(down: bool) {
    GRIP_BUTTON_DOWN.store(down, Ordering::Relaxed);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn grip_button_down() -> bool {
    GRIP_BUTTON_DOWN.load(Ordering::Relaxed)
}

static CAPTURE_HELD: AtomicBool = AtomicBool::new(false);
static OVERLAY_INPUT_CAPTURED: AtomicBool = AtomicBool::new(false);

pub fn is_held() -> bool {
    CAPTURE_HELD.load(Ordering::Relaxed)
}

pub fn set_overlay_input_captured(captured: bool) {
    OVERLAY_INPUT_CAPTURED.store(captured, Ordering::Relaxed);
}

pub fn overlay_input_captured() -> bool {
    OVERLAY_INPUT_CAPTURED.load(Ordering::Relaxed)
}

fn at_rest(value: ButtonValue) -> bool {
    match value {
        ButtonValue::Binary(down) => !down,
        ButtonValue::Scalar(value) => value.abs() < 0.05,
    }
}

/// Drops controller buttons whose press starts while the capture button is held, including the
/// release, so SteamVR never sees that click. A button already held when the capture press began
/// still passes, so its release is not lost.
pub struct ChordGate {
    was_held: bool,
    known: Vec<(u64, ButtonValue)>,
    grandfathered: HashSet<u64>,
    swallowed: HashSet<u64>,
}

impl ChordGate {
    pub fn new() -> Self {
        Self {
            was_held: false,
            known: Vec::new(),
            grandfathered: HashSet::new(),
            swallowed: HashSet::new(),
        }
    }

    pub fn filter_in_place(&mut self, held: bool, entries: &mut Vec<balvr_packets::ButtonEntry>) {
        if held && !self.was_held {
            self.grandfathered = self
                .known
                .iter()
                .filter(|(_, value)| !at_rest(*value))
                .map(|(id, _)| *id)
                .collect();
        }
        if !held {
            self.grandfathered.clear();
        }
        self.was_held = held;

        entries.retain(|entry| {
            let id = entry.path_id;
            let value = entry.value;
            self.remember(id, value);
            if self.swallowed.contains(&id) {
                if at_rest(value) {
                    self.swallowed.remove(&id);
                }
                return false;
            }
            if held && !self.grandfathered.contains(&id) {
                if !at_rest(value) {
                    self.swallowed.insert(id);
                }
                return false;
            }
            if held && at_rest(value) {
                self.grandfathered.remove(&id);
            }
            true
        });
    }

    #[cfg(test)]
    pub fn filter(
        &mut self,
        held: bool,
        changed: Vec<(u64, ButtonValue)>,
    ) -> Vec<(u64, ButtonValue)> {
        if held && !self.was_held {
            self.grandfathered = self
                .known
                .iter()
                .filter(|(_, value)| !at_rest(*value))
                .map(|(id, _)| *id)
                .collect();
        }
        if !held {
            self.grandfathered.clear();
        }
        self.was_held = held;

        let mut forwarded = Vec::new();
        for (id, value) in changed {
            self.remember(id, value);
            if self.swallowed.contains(&id) {
                if at_rest(value) {
                    self.swallowed.remove(&id);
                }
                continue;
            }
            if held && !self.grandfathered.contains(&id) {
                if !at_rest(value) {
                    self.swallowed.insert(id);
                }
                continue;
            }
            if held && at_rest(value) {
                self.grandfathered.remove(&id);
            }
            forwarded.push((id, value));
        }
        forwarded
    }

    fn remember(&mut self, id: u64, value: ButtonValue) {
        if let Some((_, known)) = self.known.iter_mut().find(|(known_id, _)| *known_id == id) {
            *known = value;
        } else {
            self.known.push((id, value));
        }
    }
}

static ACTIONS: Mutex<VecDeque<CaptureGesture>> = Mutex::new(VecDeque::new());

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn push(gesture: CaptureGesture) {
    ACTIONS.lock().push_back(gesture);
}

pub fn drain() -> Vec<CaptureGesture> {
    ACTIONS.lock().drain(..).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tap_fires_and_a_long_press_does_not() {
        let start = Instant::now();
        let mut button = CaptureButton::new();

        button.on_down(start, false);
        button.on_down(start + Duration::from_millis(50), true);
        assert_eq!(
            button.on_up(start + Duration::from_millis(200)),
            Some(CaptureGesture::Tap)
        );
        assert_eq!(button.poll(false, false, false, false, false), None);

        button.on_down(start, false);
        assert_eq!(button.poll(false, false, false, false, false), None);
        assert_eq!(button.on_up(start + Duration::from_millis(600)), None);
    }

    #[test]
    fn hold_and_chords_fire_once_each() {
        let start = Instant::now();
        let mut button = CaptureButton::new();

        assert_eq!(button.poll(true, true, true, true, true), None);

        button.on_down(start, false);
        assert_eq!(
            button.poll(false, true, false, false, false),
            Some(CaptureGesture::ToggleFlashlight { right: true })
        );
        assert_eq!(button.poll(false, true, false, false, false), None);
        assert_eq!(
            button.poll(true, true, false, false, false),
            Some(CaptureGesture::ToggleFlashlight { right: false })
        );
        assert_eq!(button.poll(true, true, false, false, false), None);
        assert_eq!(
            button.poll(false, false, true, false, false),
            Some(CaptureGesture::Recenter)
        );
        assert_eq!(button.poll(false, false, true, false, false), None);
        assert_eq!(
            button.poll(false, false, false, true, false),
            Some(CaptureGesture::ToggleKeyboard)
        );
        assert_eq!(button.poll(false, false, false, true, false), None);
        assert_eq!(
            button.poll(false, false, false, false, true),
            Some(CaptureGesture::ToggleEditMode)
        );
        assert_eq!(button.poll(false, false, false, false, true), None);
        assert_eq!(button.on_up(start + Duration::from_millis(600)), None);
    }

    #[test]
    fn release_without_press_is_ignored() {
        let mut button = CaptureButton::new();
        assert_eq!(button.on_up(Instant::now()), None);
    }

    #[test]
    fn presses_during_capture_hold_are_not_forwarded() {
        let trigger_click = 7;
        let trigger_value = 9;
        let grip = 8;
        let mut gate = ChordGate::new();

        assert_eq!(
            gate.filter(false, vec![(grip, ButtonValue::Binary(true))]),
            vec![(grip, ButtonValue::Binary(true))]
        );

        let during = gate.filter(
            true,
            vec![
                (trigger_click, ButtonValue::Binary(true)),
                (trigger_value, ButtonValue::Scalar(1.0)),
                (grip, ButtonValue::Binary(false)),
            ],
        );
        assert_eq!(during, vec![(grip, ButtonValue::Binary(false))]);

        assert!(
            gate.filter(
                false,
                vec![
                    (trigger_click, ButtonValue::Binary(false)),
                    (trigger_value, ButtonValue::Scalar(0.0)),
                ],
            )
            .is_empty()
        );
        assert_eq!(
            gate.filter(false, vec![(trigger_click, ButtonValue::Binary(true))]),
            vec![(trigger_click, ButtonValue::Binary(true))]
        );
    }
}
