//! A tracked hand standing in for a controller on the desktop.
//!
//! Used only when that side has no controller aim. The ray comes off the index knuckle along the
//! bone in the hand, not the fingertip, and holds that direction once the pinch starts so the click
//! does not sway it. A thumb-index pinch is the trigger, a fist is the squeeze, and the index tip
//! pokes the keyboard. A thumb-middle pinch taps a right click, or drags to scroll. A thumb-ring
//! pinch opens the menu on the panel the eyes are looking at.

use balvr_common::{
    Pose,
    glam::{Mat3, Quat, Vec2, Vec3},
};

const JOINTS: usize = 26;
const PALM: usize = 0;
const WRIST: usize = 1;
const THUMB_TIP: usize = 5;
const INDEX_METACARPAL: usize = 6;
const INDEX_PROXIMAL: usize = 7;
const INDEX_TIP: usize = 10;
const MIDDLE_PROXIMAL: usize = 12;
const MIDDLE_TIP: usize = 15;
const RING_PROXIMAL: usize = 17;
const RING_TIP: usize = 20;
const LITTLE_PROXIMAL: usize = 22;
const LITTLE_TIP: usize = 25;
// Named only so the tests can build a skeleton. The gesture code uses the tips and knuckles.
#[cfg_attr(not(test), allow(dead_code))]
const MIDDLE_METACARPAL: usize = 11;
#[cfg_attr(not(test), allow(dead_code))]
const RING_METACARPAL: usize = 16;
#[cfg_attr(not(test), allow(dead_code))]
const LITTLE_METACARPAL: usize = 21;

/// Tip centers closer than this are pinching. They stay pinched until they pass the outer gap,
/// so a wobble on the threshold does not flutter the click.
const PINCH_ON_M: f32 = 0.020;
const PINCH_OFF_M: f32 = 0.030;
/// Thumb this close to the index locks the aim, before the pinch, so the finger curl does not
/// move the ray.
const PINCH_AIM_LOCK_M: f32 = 0.045;
/// Index tip this far from its knuckle is pointing. A fist folds it closer.
const INDEX_OUT_M: f32 = 0.035;
/// A middle pinch that moves this far is a scroll, not a right click.
const DRAG_SLOP_M: f32 = 0.012;
/// A still middle pinch held longer than this is not a tap.
const TAP_MAX_S: f32 = 0.40;
/// Hand speed that fills the stick. Slower drags scroll less.
const SCROLL_FULL_M_PER_S: f32 = 0.12;
/// Wrist to palm shorter than this is not a hand. A fist still has this bone.
const MIN_HAND_SPAN_M: f32 = 0.02;

/// What one hand asks the desktop to do this frame.
#[derive(Clone, Copy, Debug)]
pub struct HandInput {
    /// Ray for clicks and the drawn pointer. None while the hand is a fist or the index is curled.
    pub aim: Option<Pose>,
    /// Ray that picks a grab. The last pointing ray, so a closing fist still has a target.
    pub grab_aim: Option<Pose>,
    /// The panel follows this while the fist holds it.
    pub palm: Pose,
    /// Index tip, for poking keys.
    pub tip: Vec3,
    pub pinch: bool,
    pub fist: bool,
    /// Middle-pinch drag, in head space. X is right and y is up, about -1..1.
    pub scroll: Vec2,
    /// Middle pinch released without dragging: a right click this frame.
    pub right_click: bool,
    /// Thumb-ring pinch just closed.
    pub menu: bool,
}

/// A controller, when that side has one, otherwise the hand.
#[derive(Clone, Copy, Debug)]
pub struct SideInput {
    pub aim: Option<Pose>,
    pub grab_aim: Option<Pose>,
    pub grip: Option<Pose>,
    pub trigger: bool,
    pub squeeze: bool,
    pub stick: Vec2,
    pub thumb: bool,
    pub tip: Option<Vec3>,
    pub menu: bool,
}

#[derive(Clone, Copy, Debug, Default)]
enum MiddlePinch {
    #[default]
    Idle,
    Tapping {
        start_palm: Vec3,
        held_s: f32,
    },
    Scrolling,
}

impl MiddlePinch {
    fn is_down(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct HandGestures {
    pinch: bool,
    middle: MiddlePinch,
    ring: bool,
    last_aim: Option<Pose>,
    last_palm: Option<Vec3>,
    /// Aim direction held from before the pinch started closing.
    locked_forward: Option<Vec3>,
}

impl HandGestures {
    /// Drops a hand that went away, so a pinch does not stay down.
    pub fn lost(&mut self) {
        *self = Self::default();
    }

    pub fn update(&mut self, joints: &[Pose; JOINTS], head: Pose, dt: f32) -> Option<HandInput> {
        let dt = if dt.is_finite() {
            dt.clamp(0.0, 0.1)
        } else {
            0.0
        };
        let wrist = joints[WRIST].position;
        let palm = joints[PALM];
        let thumb = joints[THUMB_TIP].position;
        let index_tip = joints[INDEX_TIP].position;
        if wrist.distance(palm.position) < MIN_HAND_SPAN_M {
            self.lost();
            return None;
        }

        let fist = curled(wrist, joints[INDEX_PROXIMAL].position, index_tip)
            && curled(
                wrist,
                joints[MIDDLE_PROXIMAL].position,
                joints[MIDDLE_TIP].position,
            )
            && curled(
                wrist,
                joints[RING_PROXIMAL].position,
                joints[RING_TIP].position,
            )
            && curled(
                wrist,
                joints[LITTLE_PROXIMAL].position,
                joints[LITTLE_TIP].position,
            );

        let prev_middle = self.middle;
        let was_ring = self.ring;
        let middle_down = if fist {
            self.pinch = false;
            self.ring = false;
            false
        } else {
            self.pinch = latched(self.pinch, thumb.distance(index_tip));
            self.ring = latched(self.ring, thumb.distance(joints[RING_TIP].position));
            latched(
                self.middle.is_down(),
                thumb.distance(joints[MIDDLE_TIP].position),
            )
        };

        let aim = self.stabilized_aim(joints, fist, thumb.distance(index_tip));
        if aim.is_some() {
            self.last_aim = aim;
        }

        let mut scroll = Vec2::ZERO;
        if middle_down {
            self.middle = match self.middle {
                MiddlePinch::Idle => MiddlePinch::Tapping {
                    start_palm: palm.position,
                    held_s: dt,
                },
                MiddlePinch::Tapping { start_palm, held_s } => {
                    if start_palm.distance(palm.position) >= DRAG_SLOP_M {
                        MiddlePinch::Scrolling
                    } else {
                        MiddlePinch::Tapping {
                            start_palm,
                            held_s: held_s + dt,
                        }
                    }
                }
                MiddlePinch::Scrolling => MiddlePinch::Scrolling,
            };
            if matches!(self.middle, MiddlePinch::Scrolling)
                && let Some(previous) = self.last_palm
            {
                let delta = palm.position - previous;
                let velocity = delta / dt.max(1.0 / 1000.0);
                let right = head.orientation * Vec3::X;
                let up = head.orientation * Vec3::Y;
                scroll = Vec2::new(velocity.dot(right), velocity.dot(up)) / SCROLL_FULL_M_PER_S;
                scroll = scroll.clamp(Vec2::splat(-1.0), Vec2::splat(1.0));
            }
        } else {
            self.middle = MiddlePinch::Idle;
        }
        self.last_palm = Some(palm.position);

        // A fist clearing the pinch is a grab, not a click. A long hold is not a tap.
        let right_click = !middle_down
            && !fist
            && !self.pinch
            && matches!(prev_middle, MiddlePinch::Tapping { held_s, .. } if held_s <= TAP_MAX_S);
        let menu = !was_ring && self.ring && !self.pinch;

        Some(HandInput {
            aim,
            grab_aim: self.last_aim,
            palm,
            tip: index_tip,
            pinch: self.pinch,
            fist,
            scroll,
            right_click,
            menu,
        })
    }

    /// The live bone while aiming. Once the thumb starts closing, the direction stays where it
    /// was. The origin still follows the knuckle, so a drag moves.
    fn stabilized_aim(&mut self, joints: &[Pose; JOINTS], fist: bool, gap: f32) -> Option<Pose> {
        if fist {
            self.locked_forward = None;
            return None;
        }
        let live = pointing_pose(joints)?;
        let forward = live.orientation * Vec3::NEG_Z;
        if gap <= PINCH_AIM_LOCK_M {
            if self.locked_forward.is_none() {
                self.locked_forward = Some(forward);
            }
        } else if gap > PINCH_OFF_M {
            self.locked_forward = None;
        }
        let forward = self.locked_forward.unwrap_or(forward);
        aim_pose(live.position, forward, Vec3::Y)
    }
}

/// Controller wins on a side that has one. A hand never adds a second click on top of it.
pub fn side_input(
    controller_aim: Option<Pose>,
    controller_grip: Option<Pose>,
    controller_trigger: bool,
    controller_squeeze: bool,
    controller_stick: Vec2,
    controller_thumb: bool,
    hand: Option<HandInput>,
) -> SideInput {
    if controller_aim.is_some() {
        return SideInput {
            aim: controller_aim,
            grab_aim: controller_aim,
            grip: controller_grip,
            trigger: controller_trigger,
            squeeze: controller_squeeze,
            stick: controller_stick,
            thumb: controller_thumb,
            tip: None,
            menu: false,
        };
    }
    if let Some(hand) = hand {
        return SideInput {
            aim: hand.aim,
            grab_aim: hand.grab_aim,
            grip: Some(hand.palm),
            trigger: hand.pinch || hand.right_click,
            squeeze: hand.fist,
            stick: hand.scroll,
            thumb: hand.right_click,
            tip: Some(hand.tip),
            menu: hand.menu,
        };
    }
    SideInput {
        aim: None,
        grab_aim: None,
        grip: None,
        trigger: false,
        squeeze: false,
        stick: Vec2::ZERO,
        thumb: false,
        tip: None,
        menu: false,
    }
}

fn latched(held: bool, gap: f32) -> bool {
    if held {
        gap <= PINCH_OFF_M
    } else {
        gap <= PINCH_ON_M
    }
}

fn curled(wrist: Vec3, knuckle: Vec3, tip: Vec3) -> bool {
    tip.distance(wrist) + 0.01 < knuckle.distance(wrist)
}

fn pointing_pose(joints: &[Pose; JOINTS]) -> Option<Pose> {
    let metacarpal = joints[INDEX_METACARPAL].position;
    let knuckle = joints[INDEX_PROXIMAL].position;
    let along = knuckle - metacarpal;
    if along.length() < 0.01 {
        return None;
    }
    // The fingertip only decides whether the finger is out. A pinch bends it, and that must
    // not steer the ray.
    let tip = joints[INDEX_TIP].position - knuckle;
    if tip.length() < INDEX_OUT_M || tip.dot(along) <= 0.0 {
        return None;
    }
    aim_pose(knuckle, along, Vec3::Y)
}

fn aim_pose(origin: Vec3, forward: Vec3, up_hint: Vec3) -> Option<Pose> {
    let forward = forward.normalize();
    if !forward.is_finite() {
        return None;
    }
    let mut up = up_hint - forward * up_hint.dot(forward);
    if up.length_squared() < 1e-8 {
        up = Vec3::X - forward * forward.x;
    }
    if up.length_squared() < 1e-8 {
        return None;
    }
    up = up.normalize();
    let z_axis = -forward;
    let x_axis = up.cross(z_axis).normalize();
    let y_axis = z_axis.cross(x_axis);
    Some(Pose {
        position: origin,
        orientation: Quat::from_mat3(&Mat3::from_cols(x_axis, y_axis, z_axis)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(position: Vec3) -> Pose {
        Pose {
            position,
            orientation: Quat::IDENTITY,
        }
    }

    fn open_hand() -> [Pose; JOINTS] {
        let mut joints = [at(Vec3::ZERO); JOINTS];
        joints[WRIST] = at(Vec3::ZERO);
        joints[PALM] = at(Vec3::new(0.0, 0.08, 0.0));
        joints[THUMB_TIP] = at(Vec3::new(0.06, 0.10, 0.03));
        joints[INDEX_METACARPAL] = at(Vec3::new(0.02, 0.10, 0.0));
        joints[INDEX_PROXIMAL] = at(Vec3::new(0.02, 0.12, 0.0));
        joints[INDEX_TIP] = at(Vec3::new(0.02, 0.19, 0.0));
        joints[MIDDLE_METACARPAL] = at(Vec3::new(0.0, 0.10, 0.0));
        joints[MIDDLE_PROXIMAL] = at(Vec3::new(0.0, 0.12, 0.0));
        joints[MIDDLE_TIP] = at(Vec3::new(0.0, 0.20, 0.0));
        joints[RING_METACARPAL] = at(Vec3::new(-0.02, 0.10, 0.0));
        joints[RING_PROXIMAL] = at(Vec3::new(-0.02, 0.12, 0.0));
        joints[RING_TIP] = at(Vec3::new(-0.02, 0.18, 0.0));
        joints[LITTLE_METACARPAL] = at(Vec3::new(-0.035, 0.09, 0.0));
        joints[LITTLE_PROXIMAL] = at(Vec3::new(-0.035, 0.11, 0.0));
        joints[LITTLE_TIP] = at(Vec3::new(-0.035, 0.16, 0.0));
        joints
    }

    fn shift(joints: &mut [Pose; JOINTS], delta: Vec3) {
        for joint in joints {
            joint.position += delta;
        }
    }

    fn curl(joints: &mut [Pose; JOINTS]) {
        for tip in [INDEX_TIP, MIDDLE_TIP, RING_TIP, LITTLE_TIP] {
            joints[tip].position = Vec3::new(joints[tip].position.x, 0.02, 0.0);
        }
    }

    #[test]
    fn a_straight_index_aims_from_the_knuckle_and_a_fist_does_not() {
        let mut gestures = HandGestures::default();
        let head = Pose::IDENTITY;
        let hand = gestures.update(&open_hand(), head, 0.016).unwrap();
        let aim = hand.aim.unwrap();
        assert!(
            (aim.position - Vec3::new(0.02, 0.12, 0.0)).length() < 1e-4,
            "ray started at {:?}",
            aim.position
        );
        let forward = aim.orientation * Vec3::NEG_Z;
        assert!(
            (forward - Vec3::Y).length() < 1e-3,
            "ray pointed {forward:?}"
        );
        assert!(!hand.fist);
        assert!(hand.tip.distance(Vec3::new(0.02, 0.19, 0.0)) < 1e-4);

        let mut joints = open_hand();
        gestures.update(&joints, head, 0.016);
        curl(&mut joints);
        let hand = gestures.update(&joints, head, 0.016).unwrap();
        assert!(hand.aim.is_none(), "a fist threw a ray");
        assert!(hand.fist);
        assert!(
            hand.grab_aim.is_some(),
            "the fist forgot where it was pointing"
        );
        assert!(!hand.pinch);
    }

    #[test]
    fn a_pinch_bends_the_finger_without_moving_the_ray() {
        let mut gestures = HandGestures::default();
        let head = Pose::IDENTITY;
        let mut joints = open_hand();
        let before = gestures.update(&joints, head, 0.016).unwrap().aim.unwrap();
        let forward = before.orientation * Vec3::NEG_Z;
        // The thumb closes, and the index tip swings toward it. The bone in the hand stays.
        joints[INDEX_TIP].position = Vec3::new(0.06, 0.14, 0.02);
        joints[THUMB_TIP].position = joints[INDEX_TIP].position + Vec3::new(0.04, 0.0, 0.0);
        let closing = gestures.update(&joints, head, 0.016).unwrap().aim.unwrap();
        assert!(
            (closing.orientation * Vec3::NEG_Z - forward).length() < 1e-3,
            "closing the pinch swayed the ray"
        );
        // The pinch lands and the fingertip swings further. Direction stays. Origin follows.
        joints[INDEX_TIP].position = Vec3::new(0.08, 0.13, 0.03);
        joints[THUMB_TIP].position = joints[INDEX_TIP].position;
        joints[INDEX_PROXIMAL].position += Vec3::X * 0.01;
        let pinched = gestures.update(&joints, head, 0.016).unwrap();
        assert!(pinched.pinch);
        let aim = pinched.aim.unwrap();
        assert!(
            (aim.orientation * Vec3::NEG_Z - forward).length() < 1e-3,
            "the click swayed the ray"
        );
        assert!(
            (aim.position.x - 0.03).abs() < 1e-3,
            "a drag did not follow the knuckle"
        );
    }

    #[test]
    fn a_thumb_index_pinch_holds_until_the_tips_separate() {
        let mut gestures = HandGestures::default();
        let head = Pose::IDENTITY;
        let mut joints = open_hand();
        assert!(!gestures.update(&joints, head, 0.016).unwrap().pinch);
        joints[THUMB_TIP].position = joints[INDEX_TIP].position;
        assert!(gestures.update(&joints, head, 0.016).unwrap().pinch);
        joints[THUMB_TIP].position = joints[INDEX_TIP].position + Vec3::new(0.025, 0.0, 0.0);
        assert!(
            gestures.update(&joints, head, 0.016).unwrap().pinch,
            "a pinch released inside the outer gap"
        );
        joints[THUMB_TIP].position = joints[INDEX_TIP].position + Vec3::new(0.04, 0.0, 0.0);
        assert!(!gestures.update(&joints, head, 0.016).unwrap().pinch);
    }

    #[test]
    fn a_still_middle_pinch_is_a_right_click_and_a_drag_scrolls() {
        let mut gestures = HandGestures::default();
        let head = Pose::IDENTITY;
        let mut joints = open_hand();
        joints[THUMB_TIP].position = joints[MIDDLE_TIP].position;
        let hand = gestures.update(&joints, head, 0.016).unwrap();
        assert!(!hand.right_click);
        assert_eq!(hand.scroll, Vec2::ZERO);

        joints[THUMB_TIP].position = joints[MIDDLE_TIP].position + Vec3::X * 0.05;
        let hand = gestures.update(&joints, head, 0.05).unwrap();
        assert!(hand.right_click, "a still pinch did not click");
        assert_eq!(hand.scroll, Vec2::ZERO);
        assert!(!hand.pinch);

        joints = open_hand();
        joints[THUMB_TIP].position = joints[MIDDLE_TIP].position;
        gestures.update(&joints, head, 0.016);
        shift(&mut joints, Vec3::Y * 0.03);
        joints[THUMB_TIP].position = joints[MIDDLE_TIP].position;
        let hand = gestures.update(&joints, head, 0.1).unwrap();
        assert!(
            hand.scroll.y > 0.5,
            "an upward drag scrolled {}",
            hand.scroll.y
        );
        assert!(!hand.right_click);
        joints[THUMB_TIP].position = joints[MIDDLE_TIP].position + Vec3::X * 0.05;
        let hand = gestures.update(&joints, head, 0.016).unwrap();
        assert!(!hand.right_click, "a drag released as a click");
    }

    #[test]
    fn a_thumb_ring_pinch_opens_the_menu_once() {
        let mut gestures = HandGestures::default();
        let head = Pose::IDENTITY;
        let mut joints = open_hand();
        joints[THUMB_TIP].position = joints[RING_TIP].position;
        assert!(gestures.update(&joints, head, 0.016).unwrap().menu);
        assert!(!gestures.update(&joints, head, 0.016).unwrap().menu);
        joints[THUMB_TIP].position = Vec3::new(0.06, 0.10, 0.03);
        assert!(!gestures.update(&joints, head, 0.016).unwrap().menu);
        joints[THUMB_TIP].position = joints[RING_TIP].position;
        assert!(gestures.update(&joints, head, 0.016).unwrap().menu);
    }

    #[test]
    fn a_controller_wins_over_a_pinching_hand() {
        let aim = Pose::IDENTITY;
        let hand = HandInput {
            aim: Some(aim),
            grab_aim: Some(aim),
            palm: at(Vec3::Y),
            tip: Vec3::X,
            pinch: true,
            fist: true,
            scroll: Vec2::Y,
            right_click: true,
            menu: true,
        };
        let side = side_input(
            Some(aim),
            Some(at(Vec3::ZERO)),
            false,
            false,
            Vec2::X,
            false,
            Some(hand),
        );
        assert!(!side.trigger);
        assert!(!side.squeeze);
        assert!(!side.menu);
        assert!(side.tip.is_none());
        assert_eq!(side.stick, Vec2::X);
        assert_eq!(side.grip.unwrap().position, Vec3::ZERO);
    }
}
