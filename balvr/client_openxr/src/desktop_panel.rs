//! The desktop picture, as a rectangle in the room.
//!
//! Squeeze grabs it and turning the controller turns the panel. The thumbstick on that hand
//! resizes it. Squeezing both hands scales it by how far apart they are and rotates it to follow
//! the line between them.

use balvr_common::{
    Pose, ViewParams,
    glam::{Quat, Vec3},
    info,
};
use balvr_graphics::view_params_for_panel;

const DISTANCE_M: f32 = 1.35;
const HEIGHT_M: f32 = 0.72;
const MIN_WIDTH_M: f32 = 0.2;
// A 16:9 monitor at this width is about 6.8 m tall, large enough to fill the view from a few
// meters away. The limit is the width because scaling keeps the picture's aspect ratio.
const MAX_WIDTH_M: f32 = 12.0;
const STICK_DEADZONE: f32 = 0.2;
const STICK_SCALE_PER_SEC: f32 = 0.55;
const MIN_HAND_SPAN_M: f32 = 0.05;

pub struct DesktopPanel {
    pose: Pose,
    width: f32,
    height: f32,
    placed: bool,
    grab: Option<Grab>,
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
        let height = HEIGHT_M;
        let width = (height * aspect).clamp(MIN_WIDTH_M, MAX_WIDTH_M);
        Self {
            pose: Pose {
                orientation: Quat::IDENTITY,
                position: Vec3::new(0.0, 1.6, -DISTANCE_M),
            },
            width,
            height: width / aspect,
            placed: false,
            grab: None,
        }
    }

    pub fn view_params(&self) -> ViewParams {
        view_params_for_panel(self.pose, self.width, self.height)
    }

    /// `hands` and `squeeze` are left then right. `stick_y` is that hand's thumbstick.
    pub fn update(
        &mut self,
        head: Pose,
        hands: [Option<Pose>; 2],
        squeeze: [bool; 2],
        stick_y: [f32; 2],
        dt: f32,
    ) {
        if !self.placed {
            self.pose = upright_in_front(head, DISTANCE_M);
            self.placed = true;
            info!(
                "Desktop panel ready. Squeeze to grab and turn it, thumbstick to resize, both hands to scale"
            );
        }

        let holding = [
            squeeze[0] && hands[0].is_some(),
            squeeze[1] && hands[1].is_some(),
        ];
        let same_grab = match &self.grab {
            Some(Grab::One { hand, .. }) => {
                holding[*hand] && holding.iter().filter(|held| **held).count() == 1
            }
            Some(Grab::Two { .. }) => holding == [true, true],
            None => false,
        };
        if !same_grab {
            self.grab = self.begin_grab(hands, holding);
        }

        match self.grab {
            Some(Grab::One { hand, offset }) => {
                if let Some(hand_pose) = hands[hand] {
                    self.pose = hand_pose * offset;
                }
                if stick_y[hand].abs() > STICK_DEADZONE {
                    self.scale_to(self.width * (1.0 + stick_y[hand] * STICK_SCALE_PER_SEC * dt));
                }
            }
            Some(Grab::Two {
                initial_left,
                initial_right,
                initial_pose,
                initial_width,
                initial_height,
            }) => {
                let (Some(left), Some(right)) = (hands[0], hands[1]) else {
                    return;
                };
                self.apply_two_hands(
                    left.position,
                    right.position,
                    initial_left,
                    initial_right,
                    initial_pose,
                    initial_width,
                    initial_height,
                );
            }
            None => {}
        }
    }

    fn begin_grab(&mut self, hands: [Option<Pose>; 2], holding: [bool; 2]) -> Option<Grab> {
        match holding {
            [true, false] => Some(Grab::One {
                hand: 0,
                offset: hands[0].unwrap().inverse() * self.pose,
            }),
            [false, true] => Some(Grab::One {
                hand: 1,
                offset: hands[1].unwrap().inverse() * self.pose,
            }),
            [true, true] => {
                let left = hands[0].unwrap().position;
                let right = hands[1].unwrap().position;
                (left.distance(right) >= MIN_HAND_SPAN_M).then_some(Grab::Two {
                    initial_left: left,
                    initial_right: right,
                    initial_pose: self.pose,
                    initial_width: self.width,
                    initial_height: self.height,
                })
            }
            [false, false] => None,
        }
    }

    fn apply_two_hands(
        &mut self,
        left: Vec3,
        right: Vec3,
        initial_left: Vec3,
        initial_right: Vec3,
        initial_pose: Pose,
        initial_width: f32,
        initial_height: f32,
    ) {
        let initial_span = initial_right - initial_left;
        let span = right - left;
        let initial_len = initial_span.length();
        let len = span.length();
        if initial_len < MIN_HAND_SPAN_M || len < MIN_HAND_SPAN_M {
            return;
        }
        let rot = if initial_span.dot(span) < -0.999 * initial_len * len {
            Quat::from_rotation_y(std::f32::consts::PI)
        } else {
            Quat::from_rotation_arc(initial_span / initial_len, span / len)
        };
        let scale =
            (len / initial_len).clamp(MIN_WIDTH_M / initial_width, MAX_WIDTH_M / initial_width);
        let initial_mid = (initial_left + initial_right) * 0.5;
        let mid = (left + right) * 0.5;
        self.pose = Pose {
            orientation: rot * initial_pose.orientation,
            position: mid + rot * (initial_pose.position - initial_mid) * scale,
        };
        self.width = initial_width * scale;
        self.height = initial_height * scale;
    }

    fn scale_to(&mut self, width: f32) {
        let width = width.clamp(MIN_WIDTH_M, MAX_WIDTH_M);
        let aspect = self.height / self.width;
        self.width = width;
        self.height = width * aspect;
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
            [0.0, 0.0],
            0.01,
        );
        assert!(panel.placed);
        assert!((panel.pose.position - Vec3::new(0.0, 1.6, -DISTANCE_M)).length() < 1e-4);
        assert!((panel.width / panel.height - 16.0 / 9.0).abs() < 1e-4);
    }

    #[test]
    fn one_hand_grab_follows_the_controller() {
        let mut panel = DesktopPanel::new(1.0);
        let head = head_looking_forward();
        panel.update(head, [None, None], [false, false], [0.0, 0.0], 0.01);
        let start = panel.pose;
        let hand = start;
        panel.update(head, [None, Some(hand)], [false, true], [0.0, 0.0], 0.01);
        let moved = Pose {
            position: hand.position + Vec3::new(0.3, 0.1, 0.0),
            ..hand
        };
        panel.update(head, [None, Some(moved)], [false, true], [0.0, 0.0], 0.01);
        assert!((panel.pose.position - moved.position).length() < 1e-4);
    }

    #[test]
    fn two_hands_scale_with_their_distance() {
        let mut panel = DesktopPanel::new(1.0);
        let head = head_looking_forward();
        panel.update(head, [None, None], [false, false], [0.0, 0.0], 0.01);
        let center = panel.pose.position;
        let width = panel.width;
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
            [0.0, 0.0],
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
            [0.0, 0.0],
            0.01,
        );
        assert!((panel.width - width * 2.0).abs() < 1e-3, "{}", panel.width);
        assert!((panel.pose.position - center).length() < 1e-3);
    }
}
