//! Universal BALVR Quick Menu: floats in front of the user in both VR Edit Mode and Desktop Mode,
//! providing quick workspace controls, Dark Room toggle, VR ↔ Desktop switching, and Exit to Lobby.

use crate::desktop_panel::MenuFrame;
use balvr_common::{
    Pose,
    glam::{Mat3, Quat, Vec3},
};
use balvr_graphics::{MenuQuad, MenuQuadKind, PointerRay};

const MENU_DISTANCE_M: f32 = 1.15;
const BUTTON_W_M: f32 = 0.42;
const BUTTON_H_M: f32 = 0.056;
const ROW_STRIDE: f32 = 1.12;

const BG_SHADOW: [f32; 4] = [0.0, 0.0, 0.0, 0.22];
const BG_BORDER: [f32; 4] = [0.065, 0.095, 0.145, 1.0];
const BG_CARD: [f32; 4] = [0.008, 0.012, 0.022, 1.0];
const BTN_IDLE: [f32; 4] = [0.018, 0.028, 0.045, 1.0];
const BTN_HOVER: [f32; 4] = [0.036, 0.075, 0.150, 1.0];
const BTN_PRIMARY: [f32; 4] = [0.025, 0.090, 0.200, 1.0];
const BTN_PRIMARY_HOVER: [f32; 4] = [0.055, 0.165, 0.360, 1.0];
const BTN_DANGER: [f32; 4] = [0.20, 0.020, 0.024, 1.0];
const BTN_DANGER_HOVER: [f32; 4] = [0.34, 0.034, 0.042, 1.0];
const TEXT_MAIN: [f32; 4] = [0.85, 0.90, 0.98, 1.0];
const TEXT_MUTED: [f32; 4] = [0.28, 0.36, 0.50, 1.0];
const TEXT_DANGER: [f32; 4] = [1.0, 0.80, 0.80, 1.0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickMenuAction {
    ResumeGame,
    NewPanel,
    OpenPassthroughShapes,
    NewPassthroughRectangle,
    ToggleHidePassthroughShapes,
    BackToMain,
    ToggleKeyboard,
    Recenter,
    ToggleDarkRoom,
    SwitchToDesktop,
    SwitchToVr,
    ExitToLobby,
    Close,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum QuickMenuPage {
    #[default]
    Main,
    PassthroughShapes,
}

#[derive(Clone, Copy, Debug)]
pub struct QuickMenuState {
    pub overlay_mode: bool,
    pub edit_mode: bool,
    pub dark_room: bool,
    pub keyboard_shown: bool,
    pub has_passthrough_shapes: bool,
    pub passthrough_shapes_hidden: bool,
}

#[derive(Clone, Copy, Debug)]
enum ButtonStyle {
    Normal,
    Primary,
    Danger,
}

struct MenuItem {
    action: QuickMenuAction,
    label: String,
    style: ButtonStyle,
}

fn items_for(state: QuickMenuState, page: QuickMenuPage) -> Vec<MenuItem> {
    if page == QuickMenuPage::PassthroughShapes {
        return vec![
            MenuItem {
                action: QuickMenuAction::NewPassthroughRectangle,
                label: "+ Rectangle".to_string(),
                style: ButtonStyle::Primary,
            },
            MenuItem {
                action: QuickMenuAction::BackToMain,
                label: "< Back".to_string(),
                style: ButtonStyle::Normal,
            },
        ];
    }
    let mut items = Vec::with_capacity(10);
    if state.overlay_mode && state.edit_mode {
        items.push(MenuItem {
            action: QuickMenuAction::ResumeGame,
            label: "Resume VR game".to_string(),
            style: ButtonStyle::Primary,
        });
    }
    if !state.overlay_mode || state.edit_mode {
        items.push(MenuItem {
            action: QuickMenuAction::NewPanel,
            label: "+ New panel".to_string(),
            style: ButtonStyle::Normal,
        });
        items.push(MenuItem {
            action: QuickMenuAction::OpenPassthroughShapes,
            label: "+ Passthrough shape >".to_string(),
            style: ButtonStyle::Normal,
        });
        if state.has_passthrough_shapes {
            items.push(MenuItem {
                action: QuickMenuAction::ToggleHidePassthroughShapes,
                label: if state.passthrough_shapes_hidden {
                    "Show passthrough shapes".to_string()
                } else {
                    "Hide all passthrough shapes".to_string()
                },
                style: ButtonStyle::Normal,
            });
        }
        items.push(MenuItem {
            action: QuickMenuAction::ToggleKeyboard,
            label: if state.keyboard_shown {
                "Hide keyboard".to_string()
            } else {
                "Virtual keyboard".to_string()
            },
            style: ButtonStyle::Normal,
        });
    }
    items.push(MenuItem {
        action: QuickMenuAction::Recenter,
        label: "Recenter view".to_string(),
        style: ButtonStyle::Normal,
    });
    if !state.overlay_mode {
        items.push(MenuItem {
            action: QuickMenuAction::ToggleDarkRoom,
            label: if state.dark_room {
                "Environment: Dark Room".to_string()
            } else {
                "Environment: Passthrough".to_string()
            },
            style: ButtonStyle::Normal,
        });
        items.push(MenuItem {
            action: QuickMenuAction::SwitchToVr,
            label: "Switch to VR".to_string(),
            style: ButtonStyle::Primary,
        });
    } else {
        items.push(MenuItem {
            action: QuickMenuAction::SwitchToDesktop,
            label: "Switch to Desktop".to_string(),
            style: ButtonStyle::Normal,
        });
    }
    items.push(MenuItem {
        action: QuickMenuAction::ExitToLobby,
        label: "Exit to Lobby".to_string(),
        style: ButtonStyle::Danger,
    });
    items.push(MenuItem {
        action: QuickMenuAction::Close,
        label: "Close menu".to_string(),
        style: ButtonStyle::Normal,
    });
    items
}

fn upright_in_front(head: Pose, distance: f32) -> Pose {
    let forward = head.orientation * Vec3::NEG_Z;
    let horiz = Vec3::new(forward.x, 0.0, forward.z);
    let forward = if horiz.length_squared() > 1e-4 {
        horiz.normalize()
    } else {
        Vec3::NEG_Z
    };
    let z = -forward;
    let x = Vec3::Y.cross(z).normalize();
    let y = z.cross(x);
    Pose {
        orientation: Quat::from_mat3(&Mat3::from_cols(x, y, z)),
        position: head.position + forward * distance + Vec3::new(0.0, -0.05, 0.0),
    }
}

struct OpenQuickMenu {
    pose: Pose,
    page: QuickMenuPage,
    hovered: Option<usize>,
    markers: [Option<PointerRay>; 2],
}

#[derive(Default)]
pub struct QuickMenu {
    state: Option<OpenQuickMenu>,
    prev_trigger: [bool; 2],
}

impl QuickMenu {
    pub fn is_open(&self) -> bool {
        self.state.is_some()
    }

    pub fn open(&mut self, head: Pose) {
        self.state = Some(OpenQuickMenu {
            pose: upright_in_front(head, MENU_DISTANCE_M),
            page: QuickMenuPage::Main,
            hovered: None,
            markers: [None; 2],
        });
    }

    pub fn close(&mut self) {
        self.state = None;
    }

    pub fn markers(&self) -> [Option<PointerRay>; 2] {
        self.state.as_ref().map_or([None; 2], |s| s.markers)
    }

    fn card_rows(item_count: usize) -> f32 {
        // Title row + items + hint row + top/bottom padding
        1.45 + item_count as f32 * ROW_STRIDE + 0.95
    }

    fn button_center_y(item_count: usize, idx: usize) -> f32 {
        let total_h = Self::card_rows(item_count) * BUTTON_H_M;
        let top = total_h * 0.5;
        top - BUTTON_H_M * (1.80 + idx as f32 * ROW_STRIDE)
    }

    pub fn frame(&self, state: QuickMenuState) -> Option<MenuFrame> {
        let open = self.state.as_ref()?;
        let count = items_for(state, open.page).len();
        Some(MenuFrame {
            pose: open.pose,
            width_m: BUTTON_W_M + BUTTON_H_M * 0.90,
            height_m: (Self::card_rows(count) + 0.45) * BUTTON_H_M,
            button_height_m: BUTTON_H_M,
        })
    }

    /// Polls controller/hand aim rays against the Quick Menu. Returns `(hit_any_hand, clicked_action)`.
    /// When `emit_miss_rays` is true (e.g. Quick Menu open outside Edit Mode), hands aiming beside
    /// the card still emit a short non-hitting beam so the user can guide their pointer onto it.
    pub fn poll(
        &mut self,
        state: QuickMenuState,
        aims: [Option<Pose>; 2],
        trigger: [bool; 2],
        emit_miss_rays: bool,
    ) -> (bool, Option<QuickMenuAction>) {
        let Some(open) = self.state.as_mut() else {
            self.prev_trigger = trigger;
            return (false, None);
        };
        let items = items_for(state, open.page);
        let count = items.len();
        let half_w = BUTTON_W_M * 0.5 + BUTTON_H_M * 0.30;
        let half_h = Self::card_rows(count) * BUTTON_H_M * 0.5 + BUTTON_H_M * 0.10;
        let inv = open.pose.inverse();

        let mut hovered = None;
        let mut clicked = None;
        let mut hit_any = false;
        open.markers = [None; 2];

        for hand in 0..2 {
            let down = trigger[hand];
            let rising = down && !self.prev_trigger[hand];
            self.prev_trigger[hand] = down;

            let Some(aim) = aims[hand] else {
                continue;
            };
            let local_origin = inv.orientation * (aim.position - open.pose.position);
            let local_dir = inv.orientation * (aim.orientation * Vec3::NEG_Z);
            let mut hit_card = false;
            if local_dir.z.abs() >= 1e-5 {
                let t = (0.016 - local_origin.z) / local_dir.z;
                if (0.05..=6.0).contains(&t) {
                    let hit = local_origin + local_dir * t;
                    if hit.x.abs() <= half_w && hit.y.abs() <= half_h {
                        hit_card = true;
                        hit_any = true;
                        let world_hit = open.pose.position + open.pose.orientation * hit;
                        open.markers[hand] = Some(PointerRay {
                            origin: aim.position,
                            end: world_hit,
                            hit: true,
                            pressed: down,
                            right: hand == 1,
                        });
                        if hit.x.abs() <= BUTTON_W_M * 0.5 {
                            for (idx, item) in items.iter().enumerate() {
                                let cy = Self::button_center_y(count, idx);
                                if (hit.y - cy).abs() <= BUTTON_H_M * 0.5 {
                                    hovered = Some(idx);
                                    if rising {
                                        clicked = Some(item.action);
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if !hit_card && emit_miss_rays {
                let world_dir = aim.orientation * Vec3::NEG_Z;
                open.markers[hand] = Some(PointerRay {
                    origin: aim.position,
                    end: aim.position + world_dir * MENU_DISTANCE_M,
                    hit: false,
                    pressed: down,
                    right: hand == 1,
                });
            }
        }
        open.hovered = hovered;
        match clicked {
            Some(QuickMenuAction::OpenPassthroughShapes) => {
                open.page = QuickMenuPage::PassthroughShapes;
                open.hovered = None;
                (hit_any, None)
            }
            Some(QuickMenuAction::BackToMain) => {
                open.page = QuickMenuPage::Main;
                open.hovered = None;
                (hit_any, None)
            }
            other => (hit_any, other),
        }
    }

    pub fn labels(&self, state: QuickMenuState) -> Vec<String> {
        let Some(open) = self.state.as_ref() else {
            return Vec::new();
        };
        let items = items_for(state, open.page);
        let mut labels = Vec::with_capacity(items.len() + 2);
        labels.push(match open.page {
            QuickMenuPage::PassthroughShapes => "Create Passthrough Shape".to_string(),
            QuickMenuPage::Main if state.overlay_mode => "BALVR Quick Menu  ·  VR".to_string(),
            QuickMenuPage::Main => "BALVR Quick Menu  ·  Desktop".to_string(),
        });
        for item in items {
            labels.push(item.label);
        }
        labels.push(if open.page == QuickMenuPage::PassthroughShapes {
            "Pick a shape to place in your room".to_string()
        } else if state.overlay_mode {
            "Capture on panel for options  ·  Empty space to resume".to_string()
        } else {
            "Capture on panel for options  ·  Empty space to close".to_string()
        });
        labels
    }

    pub fn quads(&self, state: QuickMenuState) -> Vec<MenuQuad> {
        let Some(open) = self.state.as_ref() else {
            return Vec::new();
        };
        let items = items_for(state, open.page);
        let count = items.len();
        let total_lines = (count + 2) as f32;
        let line_span = |idx: usize| [idx as f32 / total_lines, (idx + 1) as f32 / total_lines];

        let pose = open.pose;
        let bw = BUTTON_W_M;
        let bh = BUTTON_H_M;
        let card_h = Self::card_rows(count) * bh;
        let top = card_h * 0.5;
        let right_dir = pose.orientation * Vec3::X;
        let up_dir = pose.orientation * Vec3::Y;
        let fwd_dir = pose.orientation * Vec3::Z;

        let make_quad =
            |x: f32, y: f32, hw: f32, hh: f32, depth: f32, color: [f32; 4], kind: MenuQuadKind| {
                MenuQuad {
                    center: pose.position + right_dir * x + up_dir * y + fwd_dir * depth,
                    right: right_dir * hw,
                    up: up_dir * hh,
                    color,
                    kind,
                }
            };

        let mut quads = Vec::with_capacity(6 + count * 2);
        for (pad, depth, color) in [
            (0.10, 0.010, BG_SHADOW),
            (0.02, 0.012, BG_BORDER),
            (0.0, 0.014, BG_CARD),
        ] {
            quads.push(make_quad(
                0.0,
                0.0,
                bw * 0.5 + bh * (0.25 + pad),
                top + bh * pad,
                depth,
                color,
                MenuQuadKind::Fill {
                    corner_radius: bh * (0.24 + pad),
                },
            ));
        }

        // Title
        quads.push(make_quad(
            0.0,
            top - bh * 0.65,
            bw * 0.5,
            bh * 0.5,
            0.020,
            TEXT_MAIN,
            MenuQuadKind::Label { span: line_span(0) },
        ));

        // Buttons
        for (idx, item) in items.iter().enumerate() {
            let cy = Self::button_center_y(count, idx);
            let hot = open.hovered == Some(idx);
            let fill = match (item.style, hot) {
                (ButtonStyle::Primary, true) => BTN_PRIMARY_HOVER,
                (ButtonStyle::Primary, false) => BTN_PRIMARY,
                (ButtonStyle::Danger, true) => BTN_DANGER_HOVER,
                (ButtonStyle::Danger, false) => BTN_DANGER,
                (ButtonStyle::Normal, true) => BTN_HOVER,
                (ButtonStyle::Normal, false) => BTN_IDLE,
            };
            let text_col = match item.style {
                ButtonStyle::Danger => TEXT_DANGER,
                _ => TEXT_MAIN,
            };
            quads.push(make_quad(
                0.0,
                cy,
                bw * 0.5,
                bh * 0.46,
                0.016,
                fill,
                MenuQuadKind::Fill {
                    corner_radius: bh * 0.18,
                },
            ));
            quads.push(make_quad(
                0.0,
                cy,
                bw * 0.48,
                bh * 0.48,
                0.020,
                text_col,
                MenuQuadKind::Label {
                    span: line_span(idx + 1),
                },
            ));
        }

        // Footer hint
        let hint_scale = 0.64;
        quads.push(make_quad(
            -bw * (1.0 - hint_scale) * 0.5,
            -top + bh * 0.48,
            bw * hint_scale * 0.5,
            bh * hint_scale * 0.5,
            0.020,
            TEXT_MUTED,
            MenuQuadKind::Label {
                span: line_span(count + 1),
            },
        ));

        quads
    }
}
