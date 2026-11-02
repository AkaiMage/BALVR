//! The desktop picture, as a rectangle in the room.
//!
//! Squeeze grabs it and turning the controller turns the panel. The thumbstick on that hand
//! resizes it. Otherwise the thumbstick scrolls the desktop at the ray hit. Squeezing both hands
//! scales it by how far apart they are and rotates it to follow the line between them. The trigger
//! clicks where that controller's aim ray meets the picture. A thumb on the face buttons is a
//! right click. A thumb lifted off them is a left click.

use balvr_common::{
    Pose, ViewParams,
    glam::{Quat, Vec2, Vec3},
    info,
};
use balvr_graphics::{PointerRay, view_params_for_panel};
use balvr_packets::{DesktopPointer, DesktopScroll};

const DISTANCE_M: f32 = 1.35;
const HEIGHT_M: f32 = 0.72;
const MIN_WIDTH_M: f32 = 0.2;
// A 16:9 monitor at this width is about 6.8 m tall, large enough to fill the view from a few
// meters away. The limit is the width because scaling keeps the picture's aspect ratio.
const MAX_WIDTH_M: f32 = 12.0;
const STICK_DEADZONE: f32 = 0.2;
const STICK_SCALE_PER_SEC: f32 = 0.55;
/// One Windows wheel notch is 120. A full tilt covers this many notches each second.
const SCROLL_NOTCHES_PER_SEC: f32 = 16.0;
const WHEEL_NOTCH: f32 = 120.0;
const MIN_HAND_SPAN_M: f32 = 0.05;

pub struct DesktopPanel {
    pose: Pose,
    width: f32,
    height: f32,
    placed: bool,
    grab: Option<Grab>,
    /// Trigger was down last poll, per hand, so a click starts on the press.
    trigger_was_down: [bool; 2],
    /// Mouse button this hand is holding on the desktop.
    click: [Option<HeldClick>; 2],
    /// Ray from each controller, for the ring drawn where it meets the picture.
    markers: [Option<PointerRay>; 2],
}

#[derive(Clone, Copy)]
struct HeldClick {
    x: f32,
    y: f32,
    right: bool,
}

struct RayHit {
    u: f32,
    v: f32,
    point: Vec3,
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
            trigger_was_down: [false; 2],
            click: [None; 2],
            markers: [None; 2],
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

    /// `aims`, `trigger`, and `thumb_on_buttons` are left then right. A click begins only on the
    /// frame the trigger goes down, and only when the aim ray hits the picture.
    pub fn poll_pointer(
        &mut self,
        aims: [Option<Pose>; 2],
        trigger: [bool; 2],
        thumb_on_buttons: [bool; 2],
    ) -> Vec<DesktopPointer> {
        let mut events = Vec::new();
        for hand in 0..2 {
            let down = trigger[hand];
            let rising = down && !self.trigger_was_down[hand];
            self.trigger_was_down[hand] = down;
            let cast = aims[hand].and_then(|aim| self.raycast(aim));
            let toward_viewer = self.pose.orientation * Vec3::Z * 0.008;
            self.markers[hand] = match aims[hand] {
                Some(aim) => {
                    let direction = aim.orientation * Vec3::NEG_Z;
                    let point = cast.as_ref().map(|cast| cast.point);
                    Some(PointerRay {
                        origin: aim.position + direction * 0.05,
                        end: point
                            .map(|point| point + toward_viewer)
                            .unwrap_or(aim.position + direction * 1.2),
                        hit: point.is_some(),
                        pressed: down && point.is_some(),
                        right: thumb_on_buttons[hand],
                    })
                }
                None => None,
            };
            let hit = cast.map(|cast| (cast.u, cast.v));

            if rising {
                if let Some((x, y)) = hit {
                    let right = thumb_on_buttons[hand];
                    self.click[hand] = Some(HeldClick { x, y, right });
                    events.push(DesktopPointer {
                        x,
                        y,
                        right_button: right,
                        pressed: true,
                    });
                }
                continue;
            }

            let Some(held) = self.click[hand] else {
                continue;
            };
            if !down {
                self.click[hand] = None;
                let (x, y) = hit.unwrap_or((held.x, held.y));
                events.push(DesktopPointer {
                    x,
                    y,
                    right_button: held.right,
                    pressed: false,
                });
                continue;
            }
            let Some((x, y)) = hit else {
                continue;
            };
            if (x - held.x).abs() < 0.001 && (y - held.y).abs() < 0.001 {
                continue;
            }
            self.click[hand] = Some(HeldClick {
                x,
                y,
                right: held.right,
            });
            events.push(DesktopPointer {
                x,
                y,
                right_button: held.right,
                pressed: true,
            });
        }
        events
    }

    /// `stick` is left then right. X is right and y is up, about -1..1. A hand that is squeezing
    /// keeps its stick for resizing. Both remaining sticks add. The cursor is whichever of those
    /// hands was considered last.
    pub fn poll_scroll(
        &self,
        aims: [Option<Pose>; 2],
        stick: [Vec2; 2],
        dt: f32,
    ) -> Option<DesktopScroll> {
        let resizing = match self.grab {
            Some(Grab::One { hand, .. }) => Some(hand),
            _ => None,
        };
        let dt = if dt.is_finite() { dt.clamp(0.0, 0.1) } else { 0.0 };
        let mut wheel = Vec2::ZERO;
        let mut cursor = None;
        for hand in 0..2 {
            if resizing == Some(hand) {
                continue;
            }
            let deflected = stick_past_deadzone(stick[hand]);
            if deflected == Vec2::ZERO {
                continue;
            }
            let Some((x, y)) = aims[hand].and_then(|aim| self.hit(aim)) else {
                continue;
            };
            wheel += deflected * SCROLL_NOTCHES_PER_SEC * WHEEL_NOTCH * dt;
            cursor = Some((x, y));
        }
        let (x, y) = cursor?;
        Some(DesktopScroll {
            x,
            y,
            wheel_x: wheel.x,
            wheel_y: wheel.y,
        })
    }

    pub fn aim_markers(&self) -> [Option<PointerRay>; 2] {
        self.markers
    }

    /// Picture coordinates where `aim` meets the panel. Origin is the top left. `None` when the
    /// ray misses or comes from behind the picture.
    fn hit(&self, aim: Pose) -> Option<(f32, f32)> {
        self.raycast(aim).map(|hit| (hit.u, hit.v))
    }

    fn raycast(&self, aim: Pose) -> Option<RayHit> {
        let right = self.pose.orientation * Vec3::X;
        let up = self.pose.orientation * Vec3::Y;
        // +Z faces the viewer. The aim ray points along -Z.
        let normal = self.pose.orientation * Vec3::Z;
        let direction = aim.orientation * Vec3::NEG_Z;
        let denom = direction.dot(normal);
        if denom > -1e-4 {
            return None;
        }
        let t = (self.pose.position - aim.position).dot(normal) / denom;
        if t <= 0.0 {
            return None;
        }
        let offset = aim.position + direction * t - self.pose.position;
        let local_x = offset.dot(right);
        let local_y = offset.dot(up);
        // A ray that lands on the edge still counts. The extra millimeter covers float error.
        if local_x.abs() > self.width * 0.5 + 0.001 || local_y.abs() > self.height * 0.5 + 0.001 {
            return None;
        }
        Some(RayHit {
            u: (local_x / self.width + 0.5).clamp(0.0, 1.0),
            v: (0.5 - local_y / self.height).clamp(0.0, 1.0),
            point: aim.position + direction * t,
        })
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

    fn aim_through(origin: Vec3, target: Vec3) -> Pose {
        Pose {
            position: origin,
            orientation: Quat::from_rotation_arc(Vec3::NEG_Z, (target - origin).normalize()),
        }
    }

    #[test]
    fn aim_at_the_center_is_the_middle_of_the_picture() {
        let panel = DesktopPanel::new(16.0 / 9.0);
        let hit = panel
            .hit(aim_through(
                Vec3::new(0.0, 1.6, 0.0),
                panel.pose.position,
            ))
            .unwrap();
        assert!((hit.0 - 0.5).abs() < 1e-3, "{}", hit.0);
        assert!((hit.1 - 0.5).abs() < 1e-3, "{}", hit.1);
    }

    #[test]
    fn aim_at_the_corners_matches_the_picture() {
        let panel = DesktopPanel::new(16.0 / 9.0);
        let origin = Vec3::new(0.0, 1.6, 0.2);
        let right = panel.pose.orientation * Vec3::X;
        let up = panel.pose.orientation * Vec3::Y;
        let top_left = panel.pose.position - right * panel.width * 0.5 + up * panel.height * 0.5;
        let bottom_right =
            panel.pose.position + right * panel.width * 0.5 - up * panel.height * 0.5;
        let (u, v) = panel.hit(aim_through(origin, top_left)).unwrap();
        assert!(u < 0.02 && v < 0.02, "{u} {v}");
        let (u, v) = panel.hit(aim_through(origin, bottom_right)).unwrap();
        assert!(u > 0.98 && v > 0.98, "{u} {v}");
    }

    #[test]
    fn aim_past_the_edge_does_not_hit() {
        let panel = DesktopPanel::new(1.0);
        let beside = panel.pose.position + Vec3::new(panel.width, 0.0, 0.0);
        assert!(panel.hit(aim_through(Vec3::new(0.0, 1.6, 0.0), beside)).is_none());
    }

    #[test]
    fn trigger_click_follows_the_thumb() {
        let mut panel = DesktopPanel::new(1.0);
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.pose.position);
        let aims = [None, Some(aim)];
        let press = panel.poll_pointer(aims, [false, true], [false, false]);
        assert_eq!(press.len(), 1);
        assert!(!press[0].right_button && press[0].pressed);
        assert!(panel.poll_pointer(aims, [false, true], [false, true]).is_empty());
        let release = panel.poll_pointer(aims, [false, false], [false, true]);
        assert_eq!(release.len(), 1);
        assert!(!release[0].right_button && !release[0].pressed);

        let right = panel.poll_pointer(aims, [false, true], [false, true]);
        assert!(right[0].right_button && right[0].pressed);
    }

    #[test]
    fn stick_up_scrolls_at_the_hit() {
        let panel = DesktopPanel::new(1.0);
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.pose.position);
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
        let panel = DesktopPanel::new(1.0);
        let center = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.pose.position);
        let right = panel.pose.orientation * Vec3::X;
        let up = panel.pose.orientation * Vec3::Y;
        let corner = panel.pose.position - right * panel.width * 0.5 + up * panel.height * 0.5;
        let corner_aim = aim_through(Vec3::new(0.0, 1.6, 0.2), corner);
        let one = panel
            .poll_scroll([Some(center), None], [Vec2::Y, Vec2::ZERO], 0.05)
            .unwrap();
        let both = panel
            .poll_scroll(
                [Some(center), Some(corner_aim)],
                [Vec2::Y, Vec2::X],
                0.05,
            )
            .unwrap();
        assert!((both.wheel_y - one.wheel_y).abs() < 1e-2);
        assert!((both.wheel_x - one.wheel_y).abs() < 1e-2);
        assert!(both.x < 0.02 && both.y < 0.02, "{} {}", both.x, both.y);
    }

    #[test]
    fn a_stick_off_the_picture_does_not_scroll() {
        let panel = DesktopPanel::new(1.0);
        let beside = panel.pose.position + Vec3::new(panel.width, 0.0, 0.0);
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
        panel.update(head, [None, None], [false, false], [0.0, 0.0], 0.01);
        let hand = Pose {
            position: panel.pose.position + Vec3::new(0.0, 0.0, 0.2),
            ..Pose::IDENTITY
        };
        panel.update(head, [None, Some(hand)], [false, true], [0.0, 1.0], 0.01);
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), panel.pose.position);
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
    fn trigger_off_the_picture_does_not_click() {
        let mut panel = DesktopPanel::new(1.0);
        let beside = panel.pose.position + Vec3::new(panel.width, 0.0, 0.0);
        let aim = aim_through(Vec3::new(0.0, 1.6, 0.0), beside);
        assert!(
            panel
                .poll_pointer([Some(aim), None], [true, false], [false, false])
                .is_empty()
        );
    }
}
