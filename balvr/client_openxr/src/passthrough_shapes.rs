//! Room-anchored (or head/hand-anchored) passthrough shapes that punch real-world passthrough
//! cutouts through VR games and Desktop Dark Room mode (e.g., to see a physical keyboard/desk),
//! with smooth proximity/gaze transitions to frosted glass or hidden states.

use crate::desktop_panel::{AnchorSpace, MenuFrame};
use balvr_common::{
    Pose,
    glam::{Mat3, Quat, Vec2, Vec3},
    info, warn,
};
use balvr_graphics::{MenuQuad, MenuQuadKind, PassthroughRectDraw, PointerRay};
use serde::{Deserialize, Serialize};
use std::time::Instant;

pub const MAX_PASSTHROUGH_SHAPES: usize = 8;

const DEFAULT_WIDTH_M: f32 = 0.48;
const DEFAULT_HEIGHT_M: f32 = 0.22;
const MIN_WIDTH_M: f32 = 0.10;
const MAX_WIDTH_M: f32 = 4.0;
const MIN_HEIGHT_M: f32 = 0.08;
const MAX_HEIGHT_M: f32 = 3.0;
const SPAWN_DISTANCE_M: f32 = 0.75;

const DEFAULT_RANGE_M: f32 = 1.0;
const MIN_RANGE_M: f32 = 0.3;
const MAX_RANGE_M: f32 = 3.0;
const RANGE_STEP_M: f32 = 0.1;
const RANGE_HYSTERESIS_M: f32 = 0.06;

const LOOK_ENTER_COS: f32 = 0.788; // ~38 deg
const LOOK_EXIT_COS: f32 = 0.707; // ~45 deg
const FADE_DURATION_S: f32 = 0.30;

const MENU_BUTTON_W_M: f32 = 0.36;
const MENU_BUTTON_H_M: f32 = 0.048;
const MENU_ROW_STRIDE: f32 = 1.12;
const MENU_DISTANCE_M: f32 = 1.05;

const BG_SHADOW: [f32; 4] = [0.0, 0.0, 0.0, 0.22];
const BG_BORDER: [f32; 4] = [0.065, 0.095, 0.145, 1.0];
const BG_CARD: [f32; 4] = [0.008, 0.012, 0.022, 1.0];
const BTN_IDLE: [f32; 4] = [0.018, 0.026, 0.040, 1.0];
const BTN_HOVER: [f32; 4] = [0.032, 0.065, 0.125, 1.0];
const BTN_STEP_IDLE: [f32; 4] = [0.028, 0.042, 0.068, 1.0];
const BTN_STEP_HOVER: [f32; 4] = [0.055, 0.130, 0.260, 1.0];
const CHECK_ACCENT: [f32; 4] = [0.055, 0.185, 0.420, 1.0];
const CHECK_MUTED: [f32; 4] = [0.030, 0.045, 0.072, 1.0];
const BTN_DANGER: [f32; 4] = [0.20, 0.020, 0.024, 1.0];
const BTN_DANGER_HOVER: [f32; 4] = [0.34, 0.034, 0.042, 1.0];
const TEXT_MAIN: [f32; 4] = [0.85, 0.90, 0.98, 1.0];
const TEXT_MUTED: [f32; 4] = [0.38, 0.46, 0.60, 1.0];
const TEXT_DANGER: [f32; 4] = [1.0, 0.80, 0.80, 1.0];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PassthroughShapeKind {
    Rectangle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PassthroughFarMode {
    Passthrough,
    #[default]
    FrostedGlass,
    Hide,
}

impl PassthroughFarMode {
    pub fn next(self) -> Self {
        match self {
            Self::Passthrough => Self::FrostedGlass,
            Self::FrostedGlass => Self::Hide,
            Self::Hide => Self::Passthrough,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Passthrough => "Passthrough",
            Self::FrostedGlass => "Frosted glass",
            Self::Hide => "Hide",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShapeAnchorKind {
    #[default]
    Room,
    Head,
    LeftHand,
    RightHand,
}

impl ShapeAnchorKind {
    pub fn next(self) -> Self {
        match self {
            Self::Room => Self::Head,
            Self::Head => Self::LeftHand,
            Self::LeftHand => Self::RightHand,
            Self::RightHand => Self::Room,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Room => "Room",
            Self::Head => "Head",
            Self::LeftHand => "Left hand",
            Self::RightHand => "Right hand",
        }
    }

    fn space(self) -> Option<AnchorSpace> {
        match self {
            Self::Room => None,
            Self::Head => Some(AnchorSpace::Head),
            Self::LeftHand => Some(AnchorSpace::LeftHand),
            Self::RightHand => Some(AnchorSpace::RightHand),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct SerPose {
    position: [f32; 3],
    orientation: [f32; 4],
}

impl From<Pose> for SerPose {
    fn from(p: Pose) -> Self {
        let q = p.orientation.normalize();
        Self {
            position: p.position.to_array(),
            orientation: q.to_array(),
        }
    }
}

impl From<SerPose> for Pose {
    fn from(p: SerPose) -> Self {
        let q = Quat::from_array(p.orientation);
        Self {
            position: Vec3::from_array(p.position),
            orientation: if q.length_squared() > 1e-6 {
                q.normalize()
            } else {
                Quat::IDENTITY
            },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedShape {
    id: u64,
    kind: PassthroughShapeKind,
    pose: SerPose,
    width_m: f32,
    height_m: f32,
    #[serde(default = "default_true")]
    pinned: bool,
    #[serde(default)]
    far_mode: PassthroughFarMode,
    #[serde(default = "default_range")]
    range_m: f32,
    #[serde(default)]
    require_look: bool,
    #[serde(default)]
    anchor: ShapeAnchorKind,
    #[serde(default)]
    anchor_offset: Option<SerPose>,
}

fn default_true() -> bool {
    true
}

fn default_range() -> f32 {
    DEFAULT_RANGE_M
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedState {
    #[serde(default)]
    shapes: Vec<PersistedShape>,
    #[serde(default)]
    globally_hidden: bool,
}

#[derive(Clone, Debug)]
pub struct PassthroughShape {
    pub id: u64,
    pub kind: PassthroughShapeKind,
    pub pose: Pose,
    pub width_m: f32,
    pub height_m: f32,
    pub pinned: bool,
    pub far_mode: PassthroughFarMode,
    pub range_m: f32,
    pub require_look: bool,
    pub anchor: ShapeAnchorKind,
    anchor_offset: Option<Pose>,
    near_active: bool,
    near_weight: f32,
}

impl PassthroughShape {
    fn to_persisted(&self) -> PersistedShape {
        PersistedShape {
            id: self.id,
            kind: self.kind,
            pose: self.pose.into(),
            width_m: self.width_m,
            height_m: self.height_m,
            pinned: self.pinned,
            far_mode: self.far_mode,
            range_m: self.range_m,
            require_look: self.require_look,
            anchor: self.anchor,
            anchor_offset: self.anchor_offset.map(Into::into),
        }
    }

    fn from_persisted(p: PersistedShape) -> Self {
        Self {
            id: p.id,
            kind: p.kind,
            pose: p.pose.into(),
            width_m: p.width_m.clamp(MIN_WIDTH_M, MAX_WIDTH_M),
            height_m: p.height_m.clamp(MIN_HEIGHT_M, MAX_HEIGHT_M),
            pinned: p.pinned,
            far_mode: p.far_mode,
            range_m: p.range_m.clamp(MIN_RANGE_M, MAX_RANGE_M),
            require_look: p.require_look,
            anchor: p.anchor,
            anchor_offset: p.anchor_offset.map(Into::into),
            near_active: false,
            near_weight: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum DragMode {
    Move {
        /// Local pose of the shape relative to the grabbing hand's aim pose.
        rel_pose: Pose,
    },
    Resize {
        /// Fixed anchor point on the opposite edge/corner in the shape's initial local frame.
        resize_x: i8, // -1 left edge, 0 none, +1 right edge
        resize_y: i8, // -1 bottom edge, 0 none, +1 top edge
        init_pose: Pose,
        init_width: f32,
        init_height: f32,
    },
}

#[derive(Clone, Copy, Debug)]
struct ActiveDrag {
    hand: usize,
    shape_id: u64,
    mode: DragMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShapeMenuAction {
    TogglePin,
    CycleFarMode,
    RangeDown,
    RangeUp,
    ToggleRequireLook,
    CycleAnchor,
    LayFlat,
    FaceMe,
    Duplicate,
    Delete,
    Close,
}

struct MenuButton {
    action: ShapeMenuAction,
    label: String,
    row: usize,
    col_range: (f32, f32), // normalized -0.5..=0.5 across MENU_BUTTON_W_M
    active: bool,
    danger: bool,
}

struct OpenShapeMenu {
    shape_id: u64,
    pose: Pose,
    hovered: Option<usize>,
    markers: [Option<PointerRay>; 2],
}

enum ShapeInteraction {
    Idle {
        hovered: [Option<(u64, i8, i8)>; 2],
        markers: [Option<PointerRay>; 2],
    },
    Dragging {
        drag: ActiveDrag,
        marker: Option<PointerRay>,
    },
    MenuOpen(OpenShapeMenu),
}

impl ShapeInteraction {
    fn idle() -> Self {
        Self::Idle {
            hovered: [None; 2],
            markers: [None; 2],
        }
    }
}

pub struct PassthroughShapes {
    shapes: Vec<PassthroughShape>,
    next_id: u64,
    globally_hidden: bool,
    interaction: ShapeInteraction,
    prev_trigger: [bool; 2],
    prev_grab: [bool; 2],
    last_tick: Option<Instant>,
    storage_path: Option<String>,
}

impl Default for PassthroughShapes {
    fn default() -> Self {
        Self::new(None)
    }
}

impl PassthroughShapes {
    pub fn new(storage_path: Option<String>) -> Self {
        let mut mgr = Self {
            shapes: Vec::new(),
            next_id: 1,
            globally_hidden: false,
            interaction: ShapeInteraction::idle(),
            prev_trigger: [false; 2],
            prev_grab: [false; 2],
            last_tick: None,
            storage_path,
        };
        mgr.load();
        mgr
    }

    pub fn is_empty(&self) -> bool {
        self.shapes.is_empty()
    }

    pub fn globally_hidden(&self) -> bool {
        self.globally_hidden
    }

    pub fn toggle_global_hide(&mut self) -> bool {
        self.globally_hidden = !self.globally_hidden;
        self.save();
        self.globally_hidden
    }

    pub fn is_menu_open(&self) -> bool {
        matches!(self.interaction, ShapeInteraction::MenuOpen(_))
    }

    pub fn close_menu(&mut self) {
        if matches!(self.interaction, ShapeInteraction::MenuOpen(_)) {
            self.interaction = ShapeInteraction::idle();
        }
    }

    pub fn markers(&self) -> [Option<PointerRay>; 2] {
        match &self.interaction {
            ShapeInteraction::Idle { markers, .. } => *markers,
            ShapeInteraction::Dragging { drag, marker } => {
                let mut out = [None; 2];
                out[drag.hand] = *marker;
                out
            }
            ShapeInteraction::MenuOpen(menu) => menu.markers,
        }
    }

    /// Spawns a new passthrough rectangle in front of `head`, pinned to VR by default.
    pub fn spawn_rectangle(&mut self, head: Pose) -> Option<u64> {
        if self.shapes.len() >= MAX_PASSTHROUGH_SHAPES {
            warn!("Passthrough shape limit ({MAX_PASSTHROUGH_SHAPES}) reached");
            return None;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let pose = upright_in_front(head, SPAWN_DISTANCE_M);
        self.shapes.push(PassthroughShape {
            id,
            kind: PassthroughShapeKind::Rectangle,
            pose,
            width_m: DEFAULT_WIDTH_M,
            height_m: DEFAULT_HEIGHT_M,
            pinned: true,
            far_mode: PassthroughFarMode::FrostedGlass,
            range_m: DEFAULT_RANGE_M,
            require_look: false,
            anchor: ShapeAnchorKind::Room,
            anchor_offset: None,
            near_active: true,
            near_weight: 1.0,
        });
        // If shapes were globally hidden, unhide so the newly spawned shape is immediately usable.
        self.globally_hidden = false;
        self.save();
        info!("Spawned passthrough rectangle {id}");
        Some(id)
    }

    fn duplicate_shape(&mut self, shape_id: u64, head: Pose) {
        if self.shapes.len() >= MAX_PASSTHROUGH_SHAPES {
            return;
        }
        let Some(src) = self.shapes.iter().find(|s| s.id == shape_id).cloned() else {
            return;
        };
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let mut copy = src;
        copy.id = id;
        let to_head = (head.position - copy.pose.position).normalize_or_zero();
        copy.pose.position += to_head * 0.04 + Vec3::new(0.05, 0.03, 0.0);
        copy.anchor_offset = None;
        self.shapes.push(copy);
        self.save();
    }

    fn delete_shape(&mut self, shape_id: u64) {
        self.shapes.retain(|s| s.id != shape_id);
        match &mut self.interaction {
            ShapeInteraction::MenuOpen(m) if m.shape_id == shape_id => {
                self.interaction = ShapeInteraction::idle();
            }
            ShapeInteraction::Dragging { drag, .. } if drag.shape_id == shape_id => {
                self.interaction = ShapeInteraction::idle();
            }
            ShapeInteraction::Idle { hovered, markers } => {
                for hand in 0..2 {
                    if hovered[hand].is_some_and(|(id, _, _)| id == shape_id) {
                        hovered[hand] = None;
                        markers[hand] = None;
                    }
                }
            }
            _ => {}
        }
        self.save();
    }

    /// Updates anchored poses and smooth proximity/gaze fade weights. Call once per frame/tick.
    pub fn tick(&mut self, now: Instant, head: Pose, hands: [Option<Pose>; 2]) {
        let dt = self
            .last_tick
            .map_or(0.0, |prev| {
                now.saturating_duration_since(prev).as_secs_f32()
            })
            .clamp(0.0, 0.05);
        self.last_tick = Some(now);

        let head_fwd = (head.orientation * Vec3::NEG_Z).normalize_or_zero();

        for shape in &mut self.shapes {
            let being_dragged = matches!(
                self.interaction,
                ShapeInteraction::Dragging { drag, .. } if drag.shape_id == shape.id
            );
            if !being_dragged && let Some(space) = shape.anchor.space() {
                let anchor_pose = match space {
                    AnchorSpace::Head => Some(head),
                    AnchorSpace::LeftHand => hands[0],
                    AnchorSpace::RightHand => hands[1],
                };
                if let Some(ap) = anchor_pose {
                    if let Some(offset) = shape.anchor_offset {
                        shape.pose = compose_pose(ap, offset);
                    } else {
                        shape.anchor_offset = Some(relative_pose(ap, shape.pose));
                    }
                }
            }

            let (dist, nearest_world) =
                distance_to_rect(head.position, shape.pose, shape.width_m, shape.height_m);
            let look_ok = if !shape.require_look {
                true
            } else {
                let to_rect = nearest_world - head.position;
                let len = to_rect.length();
                if len < 1e-4 {
                    true
                } else {
                    let cos_ang = head_fwd.dot(to_rect / len);
                    if shape.near_active {
                        cos_ang >= LOOK_EXIT_COS
                    } else {
                        cos_ang >= LOOK_ENTER_COS
                    }
                }
            };

            let in_range = if shape.near_active {
                dist <= shape.range_m + RANGE_HYSTERESIS_M
            } else {
                dist <= shape.range_m
            };
            shape.near_active = in_range && look_ok;

            let target = if shape.near_active { 1.0 } else { 0.0 };
            if dt > 0.0 {
                let step = dt / FADE_DURATION_S;
                if shape.near_weight < target {
                    shape.near_weight = (shape.near_weight + step).min(target);
                } else if shape.near_weight > target {
                    shape.near_weight = (shape.near_weight - step).max(target);
                }
            }
        }
    }

    /// Computes draw descriptors for all visible passthrough rectangles this frame.
    pub fn draw_list(&self, overlay_mode: bool, edit_mode: bool) -> Vec<PassthroughRectDraw> {
        let mut out = Vec::with_capacity(self.shapes.len());
        for shape in &self.shapes {
            if overlay_mode && !edit_mode && !shape.pinned {
                continue;
            }
            let (hovered, selected) = if !edit_mode {
                (false, false)
            } else {
                match &self.interaction {
                    ShapeInteraction::Idle { hovered, .. } => (
                        hovered
                            .iter()
                            .any(|h| h.is_some_and(|(id, _, _)| id == shape.id)),
                        false,
                    ),
                    ShapeInteraction::Dragging { drag, .. } => (false, drag.shape_id == shape.id),
                    ShapeInteraction::MenuOpen(menu) => (false, menu.shape_id == shape.id),
                }
            };

            let w = smoothstep(shape.near_weight);
            let (cutout_weight, glass_weight, outline_weight) = if self.globally_hidden {
                let outline = if selected || hovered {
                    0.95
                } else if edit_mode {
                    0.50
                } else {
                    0.0
                };
                (0.0, 0.0, outline)
            } else {
                let (cutout, glass) = match shape.far_mode {
                    PassthroughFarMode::Passthrough => (1.0, 0.0),
                    PassthroughFarMode::FrostedGlass => (w, 1.0 - w),
                    PassthroughFarMode::Hide => (w, 0.0),
                };
                let outline = if selected || hovered {
                    1.0
                } else if edit_mode {
                    0.65
                } else {
                    0.0
                };
                (cutout, glass, outline)
            };

            if cutout_weight <= 1e-4 && glass_weight <= 1e-4 && outline_weight <= 1e-4 {
                continue;
            }

            let orient = shape.pose.orientation.normalize();
            let right = orient * Vec3::X * (shape.width_m * 0.5);
            let up = orient * Vec3::Y * (shape.height_m * 0.5);
            out.push(PassthroughRectDraw {
                center: shape.pose.position,
                right,
                up,
                cutout_weight,
                glass_weight,
                outline_weight,
                highlighted: hovered || selected,
            });
        }
        out
    }

    /// True if any passthrough shape currently needs the OpenXR passthrough layer active.
    pub fn any_active_cutout(&self, overlay_mode: bool, edit_mode: bool) -> bool {
        if self.globally_hidden {
            return false;
        }
        self.shapes.iter().any(|s| {
            if overlay_mode && !edit_mode && !s.pinned {
                return false;
            }
            match s.far_mode {
                PassthroughFarMode::Passthrough => true,
                PassthroughFarMode::FrostedGlass | PassthroughFarMode::Hide => s.near_weight > 1e-4,
            }
        })
    }

    /// Polls Edit Mode / Desktop Mode controller rays against passthrough shapes and their context
    /// menu. Returns `true` if a shape or its context menu consumed pointer interaction this tick.
    pub fn poll_input(
        &mut self,
        head: Pose,
        aims: [Option<Pose>; 2],
        hands: [Option<Pose>; 2],
        trigger: [bool; 2],
        grab: [bool; 2],
        interactive: bool,
    ) -> bool {
        if !interactive {
            self.interaction = ShapeInteraction::idle();
            self.prev_trigger = trigger;
            self.prev_grab = grab;
            return false;
        }

        // 1. If a shape's context menu is open, poll it first.
        if matches!(self.interaction, ShapeInteraction::MenuOpen(_)) {
            let hit = self.poll_menu(head, aims, hands, trigger);
            self.prev_trigger = trigger;
            self.prev_grab = grab;
            return hit;
        }

        // 2. Continue an active 6DoF grab or edge/corner resize.
        if let ShapeInteraction::Dragging { drag, .. } = self.interaction {
            let hand = drag.hand;
            if !grab[hand] {
                self.interaction = ShapeInteraction::idle();
                self.save();
            } else if let Some(aim) = aims[hand] {
                let mut new_marker = None;
                if let Some(shape) = self.shapes.iter_mut().find(|s| s.id == drag.shape_id) {
                    match drag.mode {
                        DragMode::Move { rel_pose } => {
                            shape.pose = compose_pose(aim, rel_pose);
                            if let Some(space) = shape.anchor.space() {
                                let ap = match space {
                                    AnchorSpace::Head => Some(head),
                                    AnchorSpace::LeftHand => hands[0],
                                    AnchorSpace::RightHand => hands[1],
                                };
                                if let Some(ap) = ap {
                                    shape.anchor_offset = Some(relative_pose(ap, shape.pose));
                                }
                            }
                        }
                        DragMode::Resize {
                            resize_x,
                            resize_y,
                            init_pose,
                            init_width,
                            init_height,
                        } => {
                            if let Some(hit_local) = ray_hit_plane(aim, init_pose) {
                                let mut min_x = -init_width * 0.5;
                                let mut max_x = init_width * 0.5;
                                let mut min_y = -init_height * 0.5;
                                let mut max_y = init_height * 0.5;
                                if resize_x < 0 {
                                    min_x = hit_local.x.min(max_x - MIN_WIDTH_M);
                                    min_x = min_x.max(max_x - MAX_WIDTH_M);
                                } else if resize_x > 0 {
                                    max_x = hit_local.x.max(min_x + MIN_WIDTH_M);
                                    max_x = max_x.min(min_x + MAX_WIDTH_M);
                                }
                                if resize_y < 0 {
                                    min_y = hit_local.y.min(max_y - MIN_HEIGHT_M);
                                    min_y = min_y.max(max_y - MAX_HEIGHT_M);
                                } else if resize_y > 0 {
                                    max_y = hit_local.y.max(min_y + MIN_HEIGHT_M);
                                    max_y = max_y.min(min_y + MAX_HEIGHT_M);
                                }
                                let new_w = (max_x - min_x).clamp(MIN_WIDTH_M, MAX_WIDTH_M);
                                let new_h = (max_y - min_y).clamp(MIN_HEIGHT_M, MAX_HEIGHT_M);
                                let center_shift =
                                    Vec3::new((min_x + max_x) * 0.5, (min_y + max_y) * 0.5, 0.0);
                                shape.width_m = new_w;
                                shape.height_m = new_h;
                                shape.pose = Pose {
                                    position: init_pose.position
                                        + init_pose.orientation * center_shift,
                                    orientation: init_pose.orientation,
                                };
                                if let Some(space) = shape.anchor.space() {
                                    let ap = match space {
                                        AnchorSpace::Head => Some(head),
                                        AnchorSpace::LeftHand => hands[0],
                                        AnchorSpace::RightHand => hands[1],
                                    };
                                    if let Some(ap) = ap {
                                        shape.anchor_offset = Some(relative_pose(ap, shape.pose));
                                    }
                                }
                            }
                        }
                    }
                    new_marker = Some(PointerRay {
                        origin: aim.position,
                        end: shape.pose.position,
                        hit: true,
                        pressed: true,
                        right: hand == 1,
                    });
                }
                if let ShapeInteraction::Dragging { marker, .. } = &mut self.interaction {
                    *marker = new_marker;
                }
            }
            self.prev_trigger = trigger;
            self.prev_grab = grab;
            return true;
        }

        // 3. Raycast both hands against all shapes.
        let mut hovered = [None; 2];
        let mut markers = [None; 2];
        let mut next_interaction: Option<ShapeInteraction> = None;
        let mut consumed = false;

        for hand in 0..2 {
            let trig_rising = trigger[hand] && !self.prev_trigger[hand];
            let grab_rising = grab[hand] && !self.prev_grab[hand];
            let Some(aim) = aims[hand] else {
                continue;
            };
            let mut best: Option<(f32, u64, Vec2, Vec3)> = None;
            for shape in &self.shapes {
                if let Some((t, local_xy, world_hit)) =
                    ray_hit_rect(aim, shape.pose, shape.width_m, shape.height_m)
                    && best.is_none_or(|(bt, ..)| t < bt)
                {
                    best = Some((t, shape.id, local_xy, world_hit));
                }
            }
            if let Some((_, shape_id, local_xy, world_hit)) = best {
                consumed = true;
                let shape = self.shapes.iter().find(|s| s.id == shape_id).unwrap();
                let (rx, ry) = edge_zone(local_xy, shape.width_m, shape.height_m);
                let ray_marker = PointerRay {
                    origin: aim.position,
                    end: world_hit,
                    hit: true,
                    pressed: trigger[hand] || grab[hand],
                    right: hand == 1,
                };
                hovered[hand] = Some((shape_id, rx, ry));
                markers[hand] = Some(ray_marker);

                if grab_rising {
                    let mode = if rx != 0 || ry != 0 {
                        DragMode::Resize {
                            resize_x: rx,
                            resize_y: ry,
                            init_pose: shape.pose,
                            init_width: shape.width_m,
                            init_height: shape.height_m,
                        }
                    } else {
                        DragMode::Move {
                            rel_pose: relative_pose(aim, shape.pose),
                        }
                    };
                    next_interaction = Some(ShapeInteraction::Dragging {
                        drag: ActiveDrag {
                            hand,
                            shape_id,
                            mode,
                        },
                        marker: Some(ray_marker),
                    });
                    break;
                } else if trig_rising {
                    next_interaction = Some(ShapeInteraction::MenuOpen(OpenShapeMenu {
                        shape_id,
                        pose: upright_in_front(head, MENU_DISTANCE_M),
                        hovered: None,
                        markers: [None; 2],
                    }));
                    break;
                }
            }
        }

        self.interaction = next_interaction.unwrap_or(ShapeInteraction::Idle { hovered, markers });
        self.prev_trigger = trigger;
        self.prev_grab = grab;
        consumed
    }

    /// Opens the context menu for the currently hovered shape (if any). Returns true if opened.
    pub fn toggle_hovered_menu(&mut self, head: Pose) -> bool {
        match self.interaction {
            ShapeInteraction::MenuOpen(_) => {
                self.interaction = ShapeInteraction::idle();
                true
            }
            ShapeInteraction::Idle { hovered, .. } => {
                if let Some((id, _, _)) = hovered[1].or(hovered[0]) {
                    self.open_menu(id, head);
                    true
                } else {
                    false
                }
            }
            ShapeInteraction::Dragging { .. } => false,
        }
    }

    fn open_menu(&mut self, shape_id: u64, head: Pose) {
        self.interaction = ShapeInteraction::MenuOpen(OpenShapeMenu {
            shape_id,
            pose: upright_in_front(head, MENU_DISTANCE_M),
            hovered: None,
            markers: [None; 2],
        });
    }

    fn menu_buttons(&self, shape_id: u64) -> Vec<MenuButton> {
        let Some(shape) = self.shapes.iter().find(|s| s.id == shape_id) else {
            return Vec::new();
        };
        vec![
            MenuButton {
                action: ShapeMenuAction::TogglePin,
                label: "Pin to VR".to_string(),
                row: 0,
                col_range: (-0.5, 0.5),
                active: shape.pinned,
                danger: false,
            },
            MenuButton {
                action: ShapeMenuAction::CycleFarMode,
                label: format!("When far: {}", shape.far_mode.label()),
                row: 1,
                col_range: (-0.5, 0.5),
                active: false,
                danger: false,
            },
            MenuButton {
                action: ShapeMenuAction::RangeDown,
                label: format!("Range: {:.1}m", shape.range_m),
                row: 2,
                col_range: (-0.5, -0.22),
                active: false,
                danger: false,
            },
            MenuButton {
                action: ShapeMenuAction::RangeUp,
                label: String::new(),
                row: 2,
                col_range: (0.22, 0.5),
                active: false,
                danger: false,
            },
            MenuButton {
                action: ShapeMenuAction::ToggleRequireLook,
                label: "Require look".to_string(),
                row: 3,
                col_range: (-0.5, 0.5),
                active: shape.require_look,
                danger: false,
            },
            MenuButton {
                action: ShapeMenuAction::CycleAnchor,
                label: format!("Anchor: {}", shape.anchor.label()),
                row: 4,
                col_range: (-0.5, 0.5),
                active: false,
                danger: false,
            },
            MenuButton {
                action: ShapeMenuAction::LayFlat,
                label: "Lay flat (desk)".to_string(),
                row: 5,
                col_range: (-0.5, 0.5),
                active: false,
                danger: false,
            },
            MenuButton {
                action: ShapeMenuAction::FaceMe,
                label: "Face me".to_string(),
                row: 6,
                col_range: (-0.5, 0.5),
                active: false,
                danger: false,
            },
            MenuButton {
                action: ShapeMenuAction::Duplicate,
                label: "Duplicate".to_string(),
                row: 7,
                col_range: (-0.5, 0.5),
                active: false,
                danger: false,
            },
            MenuButton {
                action: ShapeMenuAction::Delete,
                label: "Delete".to_string(),
                row: 8,
                col_range: (-0.5, 0.5),
                active: false,
                danger: true,
            },
            MenuButton {
                action: ShapeMenuAction::Close,
                label: "Close menu".to_string(),
                row: 9,
                col_range: (-0.5, 0.5),
                active: false,
                danger: false,
            },
        ]
    }

    const MENU_ROWS: usize = 10;

    fn card_rows() -> f32 {
        1.45 + Self::MENU_ROWS as f32 * MENU_ROW_STRIDE + 0.95
    }

    fn row_center_y(row: usize) -> f32 {
        let total_h = Self::card_rows() * MENU_BUTTON_H_M;
        let top = total_h * 0.5;
        top - MENU_BUTTON_H_M * (1.80 + row as f32 * MENU_ROW_STRIDE)
    }

    fn poll_menu(
        &mut self,
        head: Pose,
        aims: [Option<Pose>; 2],
        hands: [Option<Pose>; 2],
        trigger: [bool; 2],
    ) -> bool {
        let ShapeInteraction::MenuOpen(menu) = &self.interaction else {
            return false;
        };
        let shape_id = menu.shape_id;
        let pose = menu.pose;
        let buttons = self.menu_buttons(shape_id);
        if buttons.is_empty() {
            self.interaction = ShapeInteraction::idle();
            return false;
        }
        let half_w = MENU_BUTTON_W_M * 0.5 + MENU_BUTTON_H_M * 0.30;
        let half_h = Self::card_rows() * MENU_BUTTON_H_M * 0.5 + MENU_BUTTON_H_M * 0.10;
        let inv = pose.inverse();

        let mut hovered = None;
        let mut clicked = None;
        let mut hit_any = false;
        let mut markers = [None; 2];

        for hand in 0..2 {
            let down = trigger[hand];
            let rising = down && !self.prev_trigger[hand];
            let Some(aim) = aims[hand] else {
                continue;
            };
            let local_origin = inv.orientation * (aim.position - pose.position);
            let local_dir = inv.orientation * (aim.orientation * Vec3::NEG_Z);
            if local_dir.z.abs() >= 1e-5 {
                let t = (0.016 - local_origin.z) / local_dir.z;
                if (0.05..=6.0).contains(&t) {
                    let hit = local_origin + local_dir * t;
                    if hit.x.abs() <= half_w && hit.y.abs() <= half_h {
                        hit_any = true;
                        let world_hit = pose.position + pose.orientation * hit;
                        markers[hand] = Some(PointerRay {
                            origin: aim.position,
                            end: world_hit,
                            hit: true,
                            pressed: down,
                            right: hand == 1,
                        });
                        let norm_x = hit.x / MENU_BUTTON_W_M;
                        for (idx, btn) in buttons.iter().enumerate() {
                            let cy = Self::row_center_y(btn.row);
                            if (hit.y - cy).abs() <= MENU_BUTTON_H_M * 0.5
                                && norm_x >= btn.col_range.0
                                && norm_x <= btn.col_range.1
                            {
                                hovered = Some(idx);
                                if rising {
                                    clicked = Some(btn.action);
                                }
                                break;
                            }
                        }
                    }
                }
            }
            if markers[hand].is_none() {
                let forward = aim.orientation * Vec3::NEG_Z;
                markers[hand] = Some(PointerRay {
                    origin: aim.position,
                    end: aim.position + forward * 1.4,
                    hit: false,
                    pressed: down,
                    right: hand == 1,
                });
            }
        }

        if let ShapeInteraction::MenuOpen(menu) = &mut self.interaction {
            menu.hovered = hovered;
            menu.markers = markers;
        }

        if let Some(action) = clicked {
            self.apply_menu_action(shape_id, action, head, hands);
        }
        hit_any
    }

    fn apply_menu_action(
        &mut self,
        shape_id: u64,
        action: ShapeMenuAction,
        head: Pose,
        hands: [Option<Pose>; 2],
    ) {
        match action {
            ShapeMenuAction::Close => {
                self.interaction = ShapeInteraction::idle();
                return;
            }
            ShapeMenuAction::Duplicate => {
                self.duplicate_shape(shape_id, head);
                self.interaction = ShapeInteraction::idle();
                return;
            }
            ShapeMenuAction::Delete => {
                self.delete_shape(shape_id);
                return;
            }
            _ => {}
        }

        let Some(shape) = self.shapes.iter_mut().find(|s| s.id == shape_id) else {
            self.interaction = ShapeInteraction::idle();
            return;
        };
        match action {
            ShapeMenuAction::TogglePin => shape.pinned = !shape.pinned,
            ShapeMenuAction::CycleFarMode => shape.far_mode = shape.far_mode.next(),
            ShapeMenuAction::RangeDown => {
                shape.range_m = ((shape.range_m - RANGE_STEP_M) * 10.0).round() / 10.0;
                shape.range_m = shape.range_m.clamp(MIN_RANGE_M, MAX_RANGE_M);
            }
            ShapeMenuAction::RangeUp => {
                shape.range_m = ((shape.range_m + RANGE_STEP_M) * 10.0).round() / 10.0;
                shape.range_m = shape.range_m.clamp(MIN_RANGE_M, MAX_RANGE_M);
            }
            ShapeMenuAction::ToggleRequireLook => shape.require_look = !shape.require_look,
            ShapeMenuAction::CycleAnchor => {
                shape.anchor = shape.anchor.next();
                shape.anchor_offset = shape.anchor.space().and_then(|space| {
                    let ap = match space {
                        AnchorSpace::Head => Some(head),
                        AnchorSpace::LeftHand => hands[0],
                        AnchorSpace::RightHand => hands[1],
                    }?;
                    Some(relative_pose(ap, shape.pose))
                });
            }
            ShapeMenuAction::LayFlat => {
                // Keep horizontal yaw facing the user, pitch flat (+Z pointing straight up).
                let to_head = head.position - shape.pose.position;
                let horiz = Vec3::new(to_head.x, 0.0, to_head.z);
                let forward = if horiz.length_squared() > 1e-4 {
                    horiz.normalize()
                } else {
                    Vec3::Z
                };
                // Local +Z = up (+Y), local -Y = toward user (so top of rect is away from user),
                // local +X = right when facing away from user.
                let z = Vec3::Y;
                let y = -forward;
                let x = y.cross(z).normalize();
                shape.pose.orientation = Quat::from_mat3(&Mat3::from_cols(x, y, z));
                shape.anchor_offset = None;
            }
            ShapeMenuAction::FaceMe => {
                let to_head = head.position - shape.pose.position;
                let horiz = Vec3::new(to_head.x, 0.0, to_head.z);
                let z = if horiz.length_squared() > 1e-4 {
                    horiz.normalize()
                } else {
                    Vec3::Z
                };
                let x = Vec3::Y.cross(z).normalize();
                let y = z.cross(x);
                shape.pose.orientation = Quat::from_mat3(&Mat3::from_cols(x, y, z));
                shape.anchor_offset = None;
            }
            ShapeMenuAction::Duplicate | ShapeMenuAction::Delete | ShapeMenuAction::Close => {}
        }
        self.save();
    }

    pub fn menu_frame(&self) -> Option<MenuFrame> {
        let ShapeInteraction::MenuOpen(open) = &self.interaction else {
            return None;
        };
        Some(MenuFrame {
            pose: open.pose,
            width_m: MENU_BUTTON_W_M + MENU_BUTTON_H_M * 0.90,
            height_m: (Self::card_rows() + 0.45) * MENU_BUTTON_H_M,
            button_height_m: MENU_BUTTON_H_M,
        })
    }

    pub fn menu_quads(&self) -> Vec<MenuQuad> {
        let ShapeInteraction::MenuOpen(open) = &self.interaction else {
            return Vec::new();
        };
        let buttons = self.menu_buttons(open.shape_id);
        let total_lines = (buttons.len() + 2) as f32;
        let line_span = |idx: usize| [idx as f32 / total_lines, (idx + 1) as f32 / total_lines];

        let pose = open.pose;
        let bw = MENU_BUTTON_W_M;
        let bh = MENU_BUTTON_H_M;
        let card_h = Self::card_rows() * bh;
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

        let mut quads = Vec::with_capacity(6 + buttons.len() * 2);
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

        let make_stroke = |a: Vec2, b: Vec2, half_thick: f32, depth: f32, color: [f32; 4]| {
            let mid = (a + b) * 0.5;
            let delta = b - a;
            let len = delta.length();
            let dir = if len > 1e-6 { delta / len } else { Vec2::X };
            let perp = Vec2::new(-dir.y, dir.x);
            let r_vec = (right_dir * dir.x + up_dir * dir.y) * (len * 0.5 + half_thick);
            let u_vec = (right_dir * perp.x + up_dir * perp.y) * half_thick;
            MenuQuad {
                center: pose.position + right_dir * mid.x + up_dir * mid.y + fwd_dir * depth,
                right: r_vec,
                up: u_vec,
                color,
                kind: MenuQuadKind::Fill {
                    corner_radius: half_thick,
                },
            }
        };

        // Buttons
        let step_half = bh * 0.34;
        let step_x = bw * 0.5 - bh * 0.44;
        for (idx, btn) in buttons.iter().enumerate() {
            let cy = Self::row_center_y(btn.row);
            let is_hov = open.hovered == Some(idx);

            if matches!(btn.action, ShapeMenuAction::RangeDown) {
                // Full-width row backing pill.
                quads.push(make_quad(
                    0.0,
                    cy,
                    bw * 0.5,
                    bh * 0.5,
                    0.016,
                    BTN_IDLE,
                    MenuQuadKind::Fill {
                        corner_radius: bh * 0.20,
                    },
                ));
                // Left `-` step key.
                quads.push(make_quad(
                    -step_x,
                    cy,
                    step_half,
                    step_half,
                    0.018,
                    if is_hov {
                        BTN_STEP_HOVER
                    } else {
                        BTN_STEP_IDLE
                    },
                    MenuQuadKind::Fill {
                        corner_radius: step_half * 0.30,
                    },
                ));
                quads.push(make_stroke(
                    Vec2::new(-step_x - step_half * 0.42, cy),
                    Vec2::new(-step_x + step_half * 0.42, cy),
                    bh * 0.022,
                    0.022,
                    TEXT_MAIN,
                ));
                // Centered `Range: 1.0m` label between the left `-` and right `+` step keys
                // (atlas labels are left-aligned, so shift right to center the short string).
                quads.push(make_quad(
                    bw * 0.24,
                    cy,
                    bw * 0.5,
                    bh * 0.5,
                    0.020,
                    TEXT_MAIN,
                    MenuQuadKind::Label {
                        span: line_span(idx + 1),
                    },
                ));
                continue;
            }
            if matches!(btn.action, ShapeMenuAction::RangeUp) {
                // Right `+` step key.
                quads.push(make_quad(
                    step_x,
                    cy,
                    step_half,
                    step_half,
                    0.018,
                    if is_hov {
                        BTN_STEP_HOVER
                    } else {
                        BTN_STEP_IDLE
                    },
                    MenuQuadKind::Fill {
                        corner_radius: step_half * 0.30,
                    },
                ));
                quads.push(make_stroke(
                    Vec2::new(step_x - step_half * 0.42, cy),
                    Vec2::new(step_x + step_half * 0.42, cy),
                    bh * 0.022,
                    0.022,
                    TEXT_MAIN,
                ));
                quads.push(make_stroke(
                    Vec2::new(step_x, cy - step_half * 0.42),
                    Vec2::new(step_x, cy + step_half * 0.42),
                    bh * 0.022,
                    0.022,
                    TEXT_MAIN,
                ));
                continue;
            }

            let bg = if btn.danger {
                if is_hov { BTN_DANGER_HOVER } else { BTN_DANGER }
            } else if is_hov {
                BTN_HOVER
            } else {
                BTN_IDLE
            };
            let fg = if btn.danger { TEXT_DANGER } else { TEXT_MAIN };
            let is_toggle = matches!(
                btn.action,
                ShapeMenuAction::TogglePin | ShapeMenuAction::ToggleRequireLook
            );
            quads.push(make_quad(
                0.0,
                cy,
                bw * 0.5,
                bh * 0.5,
                0.016,
                bg,
                MenuQuadKind::Fill {
                    corner_radius: bh * 0.20,
                },
            ));
            let label_scale = if is_toggle { 0.90 } else { 1.0 };
            quads.push(make_quad(
                -bw * (1.0 - label_scale) * 0.5,
                cy,
                bw * label_scale * 0.5,
                bh * label_scale * 0.5,
                0.020,
                fg,
                MenuQuadKind::Label {
                    span: line_span(idx + 1),
                },
            ));
            if is_toggle {
                let x = bw * 0.5 - bh * 0.38;
                let half = bh * 0.18;
                quads.push(make_quad(
                    x,
                    cy,
                    half,
                    half,
                    0.021,
                    if btn.active {
                        CHECK_ACCENT
                    } else {
                        CHECK_MUTED
                    },
                    MenuQuadKind::Fill {
                        corner_radius: half * 0.30,
                    },
                ));
                if btn.active {
                    let a = Vec2::new(x - half * 0.52, cy);
                    let b = Vec2::new(x - half * 0.14, cy - half * 0.38);
                    let c = Vec2::new(x + half * 0.56, cy + half * 0.42);
                    quads.push(make_stroke(a, b, bh * 0.018, 0.023, TEXT_MAIN));
                    quads.push(make_stroke(b, c, bh * 0.018, 0.023, TEXT_MAIN));
                }
            }
        }

        // Footer hint
        quads.push(make_quad(
            0.0,
            -top + bh * 0.50,
            bw * 0.5,
            bh * 0.42,
            0.020,
            TEXT_MUTED,
            MenuQuadKind::Label {
                span: line_span(buttons.len() + 1),
            },
        ));

        quads
    }

    pub fn menu_labels(&self) -> Vec<String> {
        let ShapeInteraction::MenuOpen(open) = &self.interaction else {
            return Vec::new();
        };
        let buttons = self.menu_buttons(open.shape_id);
        let mut labels = Vec::with_capacity(buttons.len() + 2);
        labels.push("Passthrough Rectangle".to_string());
        for btn in buttons {
            labels.push(btn.label);
        }
        labels.push("Grip center: move  |  Grip edge: resize".to_string());
        labels
    }

    fn load(&mut self) {
        let Some(path) = &self.storage_path else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        match serde_json::from_str::<PersistedState>(&text) {
            Ok(state) => {
                self.shapes = state
                    .shapes
                    .into_iter()
                    .take(MAX_PASSTHROUGH_SHAPES)
                    .map(PassthroughShape::from_persisted)
                    .collect();
                self.globally_hidden = state.globally_hidden;
                self.next_id = self
                    .shapes
                    .iter()
                    .map(|s| s.id)
                    .max()
                    .unwrap_or(0)
                    .saturating_add(1);
                if !self.shapes.is_empty() {
                    info!(
                        "Loaded {} persisted passthrough shape(s)",
                        self.shapes.len()
                    );
                }
            }
            Err(err) => warn!("Failed to parse persisted passthrough shapes: {err}"),
        }
    }

    fn save(&self) {
        let Some(path) = &self.storage_path else {
            return;
        };
        let state = PersistedState {
            shapes: self
                .shapes
                .iter()
                .map(PassthroughShape::to_persisted)
                .collect(),
            globally_hidden: self.globally_hidden,
        };
        match serde_json::to_string(&state) {
            Ok(json) => {
                if let Err(err) = std::fs::write(path, json) {
                    warn!("Failed to persist passthrough shapes to {path}: {err}");
                }
            }
            Err(err) => warn!("Failed to serialize passthrough shapes: {err}"),
        }
    }
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn compose_pose(parent: Pose, local: Pose) -> Pose {
    Pose {
        position: parent.position + parent.orientation * local.position,
        orientation: (parent.orientation * local.orientation).normalize(),
    }
}

fn relative_pose(parent: Pose, world: Pose) -> Pose {
    let inv_rot = parent.orientation.conjugate();
    Pose {
        position: inv_rot * (world.position - parent.position),
        orientation: (inv_rot * world.orientation).normalize(),
    }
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

/// Returns `(distance_m, nearest_world_point)` from `point` to the finite rectangle centered at
/// `pose` with dimensions `width_m` x `height_m` in its local XY plane.
fn distance_to_rect(point: Vec3, pose: Pose, width_m: f32, height_m: f32) -> (f32, Vec3) {
    let inv_rot = pose.orientation.normalize().conjugate();
    let local = inv_rot * (point - pose.position);
    let clamped = Vec3::new(
        local.x.clamp(-width_m * 0.5, width_m * 0.5),
        local.y.clamp(-height_m * 0.5, height_m * 0.5),
        0.0,
    );
    let dist = (local - clamped).length();
    let nearest_world = pose.position + pose.orientation.normalize() * clamped;
    (dist, nearest_world)
}

fn ray_hit_plane(aim: Pose, plane_pose: Pose) -> Option<Vec2> {
    let inv_rot = plane_pose.orientation.normalize().conjugate();
    let origin = inv_rot * (aim.position - plane_pose.position);
    let dir = inv_rot * (aim.orientation * Vec3::NEG_Z);
    if dir.z.abs() < 1e-5 {
        return None;
    }
    let t = -origin.z / dir.z;
    if !(0.05..=8.0).contains(&t) {
        return None;
    }
    let hit = origin + dir * t;
    Some(Vec2::new(hit.x, hit.y))
}

fn ray_hit_rect(aim: Pose, pose: Pose, width_m: f32, height_m: f32) -> Option<(f32, Vec2, Vec3)> {
    let inv_rot = pose.orientation.normalize().conjugate();
    let origin = inv_rot * (aim.position - pose.position);
    let dir = inv_rot * (aim.orientation * Vec3::NEG_Z);
    if dir.z.abs() < 1e-5 {
        return None;
    }
    let t = -origin.z / dir.z;
    if !(0.05..=8.0).contains(&t) {
        return None;
    }
    let hit = origin + dir * t;
    if hit.x.abs() <= width_m * 0.5 && hit.y.abs() <= height_m * 0.5 {
        let world_hit = pose.position + pose.orientation.normalize() * Vec3::new(hit.x, hit.y, 0.0);
        Some((t, Vec2::new(hit.x, hit.y), world_hit))
    } else {
        None
    }
}

/// Classifies whether `local_xy` lies in the outer resize border of a rectangle (`-1`/`0`/`+1` per axis).
fn edge_zone(local_xy: Vec2, width_m: f32, height_m: f32) -> (i8, i8) {
    let bx = (width_m * 0.20).clamp(0.025, 0.07);
    let by = (height_m * 0.20).clamp(0.025, 0.07);
    let rx = if local_xy.x <= -width_m * 0.5 + bx {
        -1
    } else if local_xy.x >= width_m * 0.5 - bx {
        1
    } else {
        0
    };
    let ry = if local_xy.y <= -height_m * 0.5 + by {
        -1
    } else if local_xy.y >= height_m * 0.5 - by {
        1
    } else {
        0
    };
    (rx, ry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn nearest_point_distance_handles_interior_and_edges() {
        let pose = Pose::default();
        let (d_center, p_center) = distance_to_rect(Vec3::new(0.1, 0.0, 0.5), pose, 1.0, 0.5);
        assert!((d_center - 0.5).abs() < 1e-5);
        assert!((p_center - Vec3::new(0.1, 0.0, 0.0)).length() < 1e-5);

        let (d_corner, p_corner) = distance_to_rect(Vec3::new(1.5, 0.25, 0.0), pose, 1.0, 0.5);
        assert!((d_corner - 1.0).abs() < 1e-5);
        assert!((p_corner - Vec3::new(0.5, 0.25, 0.0)).length() < 1e-5);
    }

    #[test]
    fn proximity_fades_smoothly_with_hysteresis() {
        let mut mgr = PassthroughShapes::new(None);
        let head = Pose::default();
        let id = mgr.spawn_rectangle(head).unwrap();
        let t0 = Instant::now();
        mgr.tick(t0, head, [None; 2]);
        assert!(mgr.any_active_cutout(true, false));

        // Move head far away (3m) -> should smoothly fade down over FADE_DURATION_S (300ms).
        let far_head = Pose {
            position: Vec3::new(0.0, 0.0, 3.0),
            orientation: Quat::IDENTITY,
        };
        for step in 1..=3 {
            mgr.tick(t0 + Duration::from_millis(step * 50), far_head, [None; 2]);
        }
        let mid = mgr.draw_list(true, false);
        assert_eq!(mid.len(), 1);
        assert!(mid[0].cutout_weight > 0.2 && mid[0].cutout_weight < 0.8);
        assert!(mid[0].glass_weight > 0.2 && mid[0].glass_weight < 0.8);

        // Finish fade -> full frosted glass, no cutout.
        for step in 1..=8 {
            mgr.tick(
                t0 + Duration::from_millis(150 + step * 50),
                far_head,
                [None; 2],
            );
        }
        assert!(!mgr.any_active_cutout(true, false));
        let far_draw = mgr.draw_list(true, false);
        assert_eq!(far_draw.len(), 1);
        assert!(far_draw[0].cutout_weight < 1e-4);
        assert!((far_draw[0].glass_weight - 1.0).abs() < 1e-4);

        // Switch far_mode to Hide -> invisible outside Edit Mode, outline visible in Edit Mode.
        mgr.shapes.iter_mut().find(|s| s.id == id).unwrap().far_mode = PassthroughFarMode::Hide;
        assert!(mgr.draw_list(true, false).is_empty());
        let edit_draw = mgr.draw_list(true, true);
        assert_eq!(edit_draw.len(), 1);
        assert!(edit_draw[0].outline_weight > 0.5);
    }
}
