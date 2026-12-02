use super::{
    GraphicsContext, HandData, MAX_PUSH_CONSTANTS_SIZE,
    vk_util::{
        FRAME_RING, VulkanCore, as_bytes, create_image_2d, create_image_view_2d,
        create_linear_clamp_sampler, create_shader_module, create_transient_image_2d,
        main_entry_name, upload_rgba8_image_2d,
    },
};
use ash::vk::{self, Handle as _};
use balvr_common::{
    BodySkeleton, DeviceMotion, Pose, ViewParams,
    glam::{Mat4, Quat, UVec2, Vec2, Vec3},
    info, warn,
};
use glyph_brush_layout::{
    FontId, GlyphPositioner, HorizontalAlign, Layout, SectionGeometry, SectionText, VerticalAlign,
    ab_glyph::{Font, FontRef, ScaleFont},
};
use std::{
    cell::RefCell,
    f32::consts::{FRAC_PI_2, PI, TAU},
    fs::File,
    io::BufReader,
    mem, ptr,
    rc::Rc,
};

const LOBBY_QUAD_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_quad_vertex.vert.spv"));
const LOBBY_QUAD_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_quad_fragment.frag.spv"));
const LOBBY_LINE_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_line_vertex.vert.spv"));
const LOBBY_LINE_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_line_fragment.frag.spv"));
const LOBBY_MESH_VERT_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_mesh_vertex.vert.spv"));
const LOBBY_MESH_FRAG_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/lobby_mesh_fragment.frag.spv"));

#[repr(C)]
#[derive(Clone, Copy)]
struct QuadPushConstants {
    transform: [f32; 16],
    object_type: u32,
    floor_side: f32,
    _pad: [f32; 2],
    hover_rect: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LinePushConstants {
    transform: [f32; 16],
    color: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MeshPushConstants {
    view_proj: [f32; 16],
    model: [f32; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LobbyMeshVertex {
    pos: [f32; 3],
    normal: [f32; 3],
    uv: [f32; 2],
    color: [f32; 4],
}

const QUAD_PUSH_CONSTANTS_SIZE: u32 = mem::size_of::<QuadPushConstants>() as u32;
const LINE_PUSH_CONSTANTS_SIZE: u32 = mem::size_of::<LinePushConstants>() as u32;
const MESH_PUSH_CONSTANTS_SIZE: u32 = mem::size_of::<MeshPushConstants>() as u32;
const _: () = assert!(
    QUAD_PUSH_CONSTANTS_SIZE <= MAX_PUSH_CONSTANTS_SIZE
        && LINE_PUSH_CONSTANTS_SIZE <= MAX_PUSH_CONSTANTS_SIZE
        && MESH_PUSH_CONSTANTS_SIZE <= MAX_PUSH_CONSTANTS_SIZE,
    "Push constants size exceeds the maximum size"
);

const FLOOR_SIDE: f32 = 80.0;
const HUD_TEX_W: usize = 1280;
const HUD_TEX_H: usize = 768;
const MAX_DYNAMIC_MESH_VERTS: usize = 16_384;
const LOBBY_DEPTH_FORMAT: vk::Format = vk::Format::D16_UNORM;

const PICO4_OBJ_PATHS: [&str; 2] = [
    "/system/pre_resource/data/misc/user/controller/Neo3Phx/60.obj",
    "/system/pre_resource/data/misc/user/controller/Neo3Phx/61.obj",
];
const PICO4_PNG_PATHS: [&str; 2] = [
    "/system/pre_resource/data/misc/user/controller/Neo3Phx/60_idle.png",
    "/system/pre_resource/data/misc/user/controller/Neo3Phx/61_idle.png",
];

/// Physical size (width, height) in meters of the floating lobby status card.
pub const LOBBY_CARD_SIZE: Vec2 = Vec2::new(1.22, 0.732);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LobbyButton {
    Passthrough,
    Recenter,
    Tracking,
    LaunchVr,
    LaunchDesktop,
}

/// Interactive button regions in normalized card UV space `[u_min, v_min, u_max, v_max]`,
/// matching the exact pixel layout rendered by `LobbyRenderer::update_card`.
pub const LOBBY_BUTTON_RECTS: [(LobbyButton, [f32; 4]); 3] = [
    (
        LobbyButton::Passthrough,
        [
            84.0 / HUD_TEX_W as f32,
            606.0 / HUD_TEX_H as f32,
            444.0 / HUD_TEX_W as f32,
            684.0 / HUD_TEX_H as f32,
        ],
    ),
    (
        LobbyButton::Recenter,
        [
            468.0 / HUD_TEX_W as f32,
            606.0 / HUD_TEX_H as f32,
            812.0 / HUD_TEX_W as f32,
            684.0 / HUD_TEX_H as f32,
        ],
    ),
    (
        LobbyButton::Tracking,
        [
            836.0 / HUD_TEX_W as f32,
            606.0 / HUD_TEX_H as f32,
            1196.0 / HUD_TEX_W as f32,
            684.0 / HUD_TEX_H as f32,
        ],
    ),
];

/// Primary PC remote-launch buttons shown in the middle row whenever the PC background agent is
/// reachable over USB (`adb reverse`) or Wi-Fi.
pub const LOBBY_LAUNCH_BUTTON_RECTS: [(LobbyButton, [f32; 4]); 2] = [
    (
        LobbyButton::LaunchVr,
        [
            84.0 / HUD_TEX_W as f32,
            442.0 / HUD_TEX_H as f32,
            628.0 / HUD_TEX_W as f32,
            552.0 / HUD_TEX_H as f32,
        ],
    ),
    (
        LobbyButton::LaunchDesktop,
        [
            652.0 / HUD_TEX_W as f32,
            442.0 / HUD_TEX_H as f32,
            1196.0 / HUD_TEX_W as f32,
            552.0 / HUD_TEX_H as f32,
        ],
    ),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LobbyStatus {
    Searching { headline: String, detail: String },
    Error { headline: String, detail: String },
    Connecting { headline: String, detail: String },
}

impl LobbyStatus {
    fn from_message(headline: String, detail: String) -> Self {
        let lower = headline.to_ascii_lowercase();
        if lower.contains("fail") || lower.contains("error") {
            Self::Error { headline, detail }
        } else if lower.contains("searching")
            || lower.contains("disconnected")
            || lower.contains("timed out")
        {
            Self::Searching { headline, detail }
        } else {
            Self::Connecting { headline, detail }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LobbyCardState {
    pub version: String,
    pub status: LobbyStatus,
    pub hostname: String,
    pub ip: String,
    pub usb_connected: bool,
    pub battery: Option<(u8, bool)>,
    pub passthrough_on: bool,
    pub tracking_preview_on: bool,
    /// `(pc_name, via_label)` when the PC background launcher agent is reachable.
    pub pc_agent: Option<(String, String)>,
    /// Transient status text after clicking Start VR / Start Desktop.
    pub launching: Option<String>,
    pub controllers_active: bool,
    pub hands_active: bool,
    pub body_active: bool,
    pub hovered: Option<LobbyButton>,
}

impl LobbyCardState {
    /// Parses the legacy `UpdateHudMessage` string into structured fields for the lobby card.
    pub fn apply_hud_message(&mut self, message: &str) {
        self.version.clear();
        self.hostname.clear();
        self.ip.clear();
        let mut body_lines = Vec::new();
        for raw in message.lines() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("BALVR ") {
                self.version = rest.trim().to_owned();
            } else if let Some(rest) = line.strip_prefix("hostname:") {
                self.hostname = rest.trim().to_owned();
            } else if let Some(rest) = line.strip_prefix("IP:") {
                self.ip = rest.trim().to_owned();
            } else {
                body_lines.push(line);
            }
        }
        self.status = if let Some((first, rest)) = body_lines.split_first() {
            LobbyStatus::from_message((*first).to_owned(), rest.join("\n"))
        } else {
            LobbyStatus::Searching {
                headline: "Searching for streamer...".to_owned(),
                detail: "Open BALVR on your PC to connect".to_owned(),
            }
        };
    }
}

impl Default for LobbyCardState {
    fn default() -> Self {
        Self {
            version: String::new(),
            status: LobbyStatus::Searching {
                headline: "Searching for streamer...".to_owned(),
                detail: "Open BALVR on your PC to connect".to_owned(),
            },
            hostname: String::new(),
            ip: String::new(),
            usb_connected: false,
            battery: None,
            passthrough_on: true,
            tracking_preview_on: true,
            pc_agent: None,
            launching: None,
            controllers_active: false,
            hands_active: false,
            body_active: false,
            hovered: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LobbyPointer {
    pub origin: Vec3,
    pub end: Vec3,
    pub hit_uv: Option<Vec2>,
    pub pressed: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LobbyControllerInput {
    pub trigger: f32,
    pub grip: f32,
    pub stick: Vec2,
    pub stick_click: bool,
    /// X on left controller, A on right controller.
    pub primary: bool,
    /// Y on left controller, B on right controller.
    pub secondary: bool,
    pub menu: bool,
}

/// Finger phalanges + metacarpals with anatomical start/end radii (meters) for 3D hand capsules.
const HAND_BONE_CAPSULES: [(usize, usize, f32, f32); 24] = [
    // Thumb
    (1, 2, 0.011, 0.010),
    (2, 3, 0.010, 0.0085),
    (3, 4, 0.0085, 0.0075),
    (4, 5, 0.0075, 0.0062),
    // Index
    (1, 6, 0.010, 0.0095),
    (6, 7, 0.009, 0.0080),
    (7, 8, 0.0080, 0.0070),
    (8, 9, 0.0070, 0.0060),
    (9, 10, 0.0060, 0.0052),
    // Middle
    (1, 11, 0.010, 0.0095),
    (11, 12, 0.0092, 0.0082),
    (12, 13, 0.0082, 0.0072),
    (13, 14, 0.0072, 0.0062),
    (14, 15, 0.0062, 0.0054),
    // Ring
    (1, 16, 0.0095, 0.0088),
    (16, 17, 0.0085, 0.0075),
    (17, 18, 0.0075, 0.0066),
    (18, 19, 0.0066, 0.0058),
    (19, 20, 0.0058, 0.0050),
    // Pinky
    (1, 21, 0.0088, 0.0080),
    (21, 22, 0.0076, 0.0068),
    (22, 23, 0.0068, 0.0060),
    (23, 24, 0.0060, 0.0052),
    (24, 25, 0.0052, 0.0045),
];

const BODY_JOINT_RELATIONS_FB: [(usize, usize); 30] = [
    (1, 2),
    (2, 3),
    (3, 4),
    (4, 5),
    (5, 6),
    (6, 7),
    (5, 8),
    (8, 9),
    (9, 10),
    (10, 11),
    (11, 12),
    (5, 13),
    (13, 14),
    (14, 15),
    (15, 16),
    (16, 17),
    (1, 18),
    (18, 19),
    (19, 20),
    (20, 21),
    (21, 22),
    (22, 23),
    (23, 24),
    (1, 25),
    (25, 26),
    (26, 27),
    (27, 28),
    (28, 29),
    (29, 30),
    (30, 31),
];

const BODY_JOINT_RELATIONS_BD: [(usize, usize); 23] = [
    (0, 1),
    (1, 4),
    (4, 7),
    (7, 10),
    (0, 2),
    (2, 5),
    (5, 8),
    (8, 11),
    (0, 3),
    (3, 6),
    (6, 9),
    (9, 12),
    (12, 15),
    (9, 13),
    (13, 16),
    (16, 18),
    (18, 20),
    (20, 22),
    (9, 14),
    (14, 17),
    (17, 19),
    (19, 21),
    (21, 23),
];

#[derive(Clone, Copy)]
struct MeshPart {
    first_vertex: u32,
    vertex_count: u32,
    center: Vec3,
}

struct StaticControllerMesh {
    vb: vk::Buffer,
    vb_mem: vk::DeviceMemory,
    body_parts: Vec<MeshPart>,
    thumbstick: Option<MeshPart>,
    grip: Option<MeshPart>,
    trigger: Option<MeshPart>,
    secondary_btn: Option<MeshPart>,
    primary_btn: Option<MeshPart>,
    menu_btn: Option<MeshPart>,
    tex_img: vk::Image,
    tex_mem: vk::DeviceMemory,
    tex_view: vk::ImageView,
    desc_set: vk::DescriptorSet,
}

struct ParsedControllerObj {
    verts: Vec<LobbyMeshVertex>,
    body_parts: Vec<MeshPart>,
    thumbstick: Option<MeshPart>,
    grip: Option<MeshPart>,
    trigger: Option<MeshPart>,
    secondary_btn: Option<MeshPart>,
    primary_btn: Option<MeshPart>,
    menu_btn: Option<MeshPart>,
}

fn parse_pico4_obj_segmented(path: &str, scale: f32) -> Option<ParsedControllerObj> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut uvs: Vec<[f32; 2]> = Vec::new();
    let mut normals: Vec<[f32; 3]> = Vec::new();
    let mut tris: Vec<([usize; 3], [LobbyMeshVertex; 3])> = Vec::new();

    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("v ") {
            let mut it = rest.split_whitespace();
            if let (Some(x), Some(y), Some(z)) = (it.next(), it.next(), it.next())
                && let (Ok(x), Ok(y), Ok(z)) =
                    (x.parse::<f32>(), y.parse::<f32>(), z.parse::<f32>())
            {
                positions.push([x * scale, y * scale, z * scale]);
            }
        } else if let Some(rest) = line.strip_prefix("vt ") {
            let mut it = rest.split_whitespace();
            if let (Some(u), Some(v)) = (it.next(), it.next())
                && let (Ok(u), Ok(v)) = (u.parse::<f32>(), v.parse::<f32>())
            {
                // Flip V for Vulkan top-left image coordinates.
                uvs.push([u, 1.0 - v]);
            }
        } else if let Some(rest) = line.strip_prefix("vn ") {
            let mut it = rest.split_whitespace();
            if let (Some(x), Some(y), Some(z)) = (it.next(), it.next(), it.next())
                && let (Ok(x), Ok(y), Ok(z)) =
                    (x.parse::<f32>(), y.parse::<f32>(), z.parse::<f32>())
            {
                normals.push([x, y, z]);
            }
        } else if let Some(rest) = line.strip_prefix("f ") {
            let mut face: Vec<(usize, LobbyMeshVertex)> = Vec::with_capacity(4);
            for tok in rest.split_whitespace() {
                let mut parts = tok.split('/');
                let vi = parts.next().and_then(|s| s.parse::<usize>().ok());
                let ti = parts.next().and_then(|s| s.parse::<usize>().ok());
                let ni = parts.next().and_then(|s| s.parse::<usize>().ok());
                let Some(v_idx) = vi.and_then(|i| i.checked_sub(1)) else {
                    continue;
                };
                let Some(&pos) = positions.get(v_idx) else {
                    continue;
                };
                let uv = ti
                    .and_then(|i| uvs.get(i.wrapping_sub(1)))
                    .copied()
                    .unwrap_or([0.0, 0.0]);
                let normal = ni
                    .and_then(|i| normals.get(i.wrapping_sub(1)))
                    .copied()
                    .unwrap_or([0.0, 1.0, 0.0]);
                face.push((
                    v_idx,
                    LobbyMeshVertex {
                        pos,
                        normal,
                        uv,
                        color: [1.0, 1.0, 1.0, 1.0],
                    },
                ));
            }
            for i in 1..face.len().saturating_sub(1) {
                tris.push((
                    [face[0].0, face[i].0, face[i + 1].0],
                    [face[0].1, face[i].1, face[i + 1].1],
                ));
            }
        }
    }

    if tris.is_empty() {
        return None;
    }

    // Group triangles into connected components by shared OBJ vertex indices.
    let mut parent: Vec<usize> = (0..positions.len()).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    let union = |parent: &mut [usize], a: usize, b: usize| {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb {
            parent[rb] = ra;
        }
    };
    for (idxs, _) in &tris {
        union(&mut parent, idxs[0], idxs[1]);
        union(&mut parent, idxs[1], idxs[2]);
    }

    let mut comp_vert_counts: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    for i in 0..positions.len() {
        let r = find(&mut parent, i);
        *comp_vert_counts.entry(r).or_insert(0) += 1;
    }

    let mut comp_tris: std::collections::HashMap<usize, Vec<[LobbyMeshVertex; 3]>> =
        std::collections::HashMap::new();
    for (idxs, v) in tris {
        let r = find(&mut parent, idxs[0]);
        comp_tris.entry(r).or_default().push(v);
    }

    let mut ranked: Vec<(usize, f32, Vec<[LobbyMeshVertex; 3]>)> = comp_tris
        .into_iter()
        .map(|(r, t)| {
            let mut min_z = f32::INFINITY;
            let mut max_z = f32::NEG_INFINITY;
            for tri in &t {
                for v in tri {
                    min_z = min_z.min(v.pos[2]);
                    max_z = max_z.max(v.pos[2]);
                }
            }
            (
                *comp_vert_counts.get(&r).unwrap_or(&0),
                (min_z + max_z) * 0.5,
                t,
            )
        })
        .collect();
    // Deterministic order: descending unique vertex count, then front-to-back (ascending Z)
    // to break ties among the three 97-vertex face buttons.
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.total_cmp(&b.1)));

    let mut verts: Vec<LobbyMeshVertex> = Vec::new();
    let mut body_parts = Vec::new();
    let mut thumbstick = None;
    let mut grip = None;
    let mut trigger = None;
    let mut secondary_btn = None;
    let mut primary_btn = None;
    let mut menu_btn = None;

    // Official Pico 4 60.obj / 61.obj islands sorted by (vert_count DESC, center_z ASC):
    // 0, 1: Body + Halo | 2: Thumbstick | 3: Grip | 4: Trigger
    // 5: Y/B (secondary, z=-1.38cm) | 6: X/A (primary, z=-0.26cm)
    // 7: Home/Circle (z=-0.07cm) | 8: Menu/Screenshot (65 verts, outermost) | 9+: LED/Loop
    for (rank, (_, _, part_tris)) in ranked.into_iter().enumerate() {
        let first_vertex = verts.len() as u32;
        let mut min_p = Vec3::splat(f32::INFINITY);
        let mut max_p = Vec3::splat(f32::NEG_INFINITY);
        for tri in part_tris {
            for v in tri {
                let p = Vec3::from_array(v.pos);
                min_p = min_p.min(p);
                max_p = max_p.max(p);
                verts.push(v);
            }
        }
        let vertex_count = verts.len() as u32 - first_vertex;
        if vertex_count == 0 {
            continue;
        }
        let part = MeshPart {
            first_vertex,
            vertex_count,
            center: (min_p + max_p) * 0.5,
        };
        match rank {
            2 => thumbstick = Some(part),
            3 => grip = Some(part),
            4 => trigger = Some(part),
            5 => secondary_btn = Some(part),
            6 => primary_btn = Some(part),
            8 => menu_btn = Some(part),
            _ => body_parts.push(part),
        }
    }

    Some(ParsedControllerObj {
        verts,
        body_parts,
        thumbstick,
        grip,
        trigger,
        secondary_btn,
        primary_btn,
        menu_btn,
    })
}

fn load_png_rgba8(path: &str) -> Option<(u32, u32, Vec<u8>)> {
    let file = File::open(path).ok()?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for px in bytes.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for px in bytes.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for &g in bytes {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return None,
    };
    Some((info.width, info.height, rgba))
}

fn create_host_vertex_buffer(
    core: &VulkanCore,
    vert_count: usize,
) -> (vk::Buffer, vk::DeviceMemory, *mut LobbyMeshVertex) {
    let device = &core.device;
    let vb_bytes = (vert_count.max(1) * mem::size_of::<LobbyMeshVertex>()) as vk::DeviceSize;
    let buf = unsafe {
        device
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(vb_bytes)
                    .usage(vk::BufferUsageFlags::VERTEX_BUFFER)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
            .expect("vkCreateBuffer (lobby mesh) failed")
    };
    let req = unsafe { device.get_buffer_memory_requirements(buf) };
    let mem_type = core
        .find_memory_type(
            req.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
        .expect("No host-visible memory type for lobby mesh buffer");
    let mem_handle = unsafe {
        device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_type),
                None,
            )
            .expect("vkAllocateMemory (lobby mesh) failed")
    };
    let mapped = unsafe {
        device
            .bind_buffer_memory(buf, mem_handle, 0)
            .expect("vkBindBufferMemory (lobby mesh) failed");
        device
            .map_memory(mem_handle, 0, vb_bytes, vk::MemoryMapFlags::empty())
            .expect("vkMapMemory (lobby mesh) failed")
            .cast::<LobbyMeshVertex>()
    };
    (buf, mem_handle, mapped)
}

fn load_pico4_controller_model(
    context: &GraphicsContext,
    tex_format: vk::Format,
    sampler: vk::Sampler,
    desc_pool: vk::DescriptorPool,
    set_layout: vk::DescriptorSetLayout,
    side: usize,
) -> Option<StaticControllerMesh> {
    let obj_path = PICO4_OBJ_PATHS[side];
    let png_path = PICO4_PNG_PATHS[side];
    let parsed = parse_pico4_obj_segmented(obj_path, 0.01)?;
    let (w, h, pixels) = match load_png_rgba8(png_path) {
        Some(tex) => tex,
        None => {
            warn!("Lobby: failed to load controller texture {png_path}, using matte white");
            (1, 1, vec![228, 232, 238, 255])
        }
    };

    let core = context.vk_core();
    let device = &core.device;
    let (vb, vb_mem, mapped) = create_host_vertex_buffer(core, parsed.verts.len());
    unsafe {
        ptr::copy_nonoverlapping(parsed.verts.as_ptr(), mapped, parsed.verts.len());
        device.unmap_memory(vb_mem);
    }

    let (tex_img, tex_mem) = create_image_2d(
        core,
        UVec2::new(w, h),
        tex_format,
        1,
        vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
    );
    upload_rgba8_image_2d(
        core,
        &mut context.cmd_ring.borrow_mut(),
        tex_img,
        UVec2::new(w, h),
        &pixels,
    );
    let tex_view = create_image_view_2d(
        device,
        tex_img,
        tex_format,
        vk::ImageAspectFlags::COLOR,
        0,
        1,
    );

    let layouts = [set_layout];
    let desc_set = unsafe {
        device
            .allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(desc_pool)
                    .set_layouts(&layouts),
            )
            .expect("vkAllocateDescriptorSets (controller) failed")[0]
    };
    let img_info = [vk::DescriptorImageInfo {
        sampler,
        image_view: tex_view,
        image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    }];
    let writes = [vk::WriteDescriptorSet::default()
        .dst_set(desc_set)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .image_info(&img_info)];
    unsafe {
        device.update_descriptor_sets(&writes, &[]);
    }

    info!(
        "Lobby: loaded official Pico 4 {} controller mesh ({} verts, {}x{} texture)",
        if side == 0 { "left" } else { "right" },
        parsed.verts.len(),
        w,
        h
    );

    Some(StaticControllerMesh {
        vb,
        vb_mem,
        body_parts: parsed.body_parts,
        thumbstick: parsed.thumbstick,
        grip: parsed.grip,
        trigger: parsed.trigger,
        secondary_btn: parsed.secondary_btn,
        primary_btn: parsed.primary_btn,
        menu_btn: parsed.menu_btn,
        tex_img,
        tex_mem,
        tex_view,
        desc_set,
    })
}

fn push_tri(out: &mut Vec<LobbyMeshVertex>, a: Vec3, b: Vec3, c: Vec3, n: Vec3, color: [f32; 4]) {
    if out.len() + 3 > MAX_DYNAMIC_MESH_VERTS {
        return;
    }
    let nf = n.to_array();
    out.push(LobbyMeshVertex {
        pos: a.to_array(),
        normal: nf,
        uv: [0.5, 0.5],
        color,
    });
    out.push(LobbyMeshVertex {
        pos: b.to_array(),
        normal: nf,
        uv: [0.5, 0.5],
        color,
    });
    out.push(LobbyMeshVertex {
        pos: c.to_array(),
        normal: nf,
        uv: [0.5, 0.5],
        color,
    });
}

fn push_smooth_tri(
    out: &mut Vec<LobbyMeshVertex>,
    a: (Vec3, Vec3),
    b: (Vec3, Vec3),
    c: (Vec3, Vec3),
    color: [f32; 4],
) {
    if out.len() + 3 > MAX_DYNAMIC_MESH_VERTS {
        return;
    }
    out.push(LobbyMeshVertex {
        pos: a.0.to_array(),
        normal: a.1.to_array(),
        uv: [0.5, 0.5],
        color,
    });
    out.push(LobbyMeshVertex {
        pos: b.0.to_array(),
        normal: b.1.to_array(),
        uv: [0.5, 0.5],
        color,
    });
    out.push(LobbyMeshVertex {
        pos: c.0.to_array(),
        normal: c.1.to_array(),
        uv: [0.5, 0.5],
        color,
    });
}

fn basis_from_axis(axis: Vec3) -> (Vec3, Vec3) {
    let ref_v = if axis.y.abs() < 0.9 { Vec3::Y } else { Vec3::X };
    let u = axis.cross(ref_v).normalize();
    let v = axis.cross(u).normalize();
    (u, v)
}

#[allow(clippy::too_many_arguments)]
fn append_tapered_cylinder(
    out: &mut Vec<LobbyMeshVertex>,
    p0: Vec3,
    p1: Vec3,
    r0: f32,
    r1: f32,
    segments: usize,
    cap0: bool,
    cap1: bool,
    color: [f32; 4],
) {
    let delta = p1 - p0;
    let len = delta.length();
    if len < 1e-5 {
        return;
    }
    let axis = delta / len;
    let (u, v) = basis_from_axis(axis);
    let slope = (r0 - r1) / len;

    for i in 0..segments {
        let a0 = TAU * (i as f32) / (segments as f32);
        let a1 = TAU * ((i + 1) as f32) / (segments as f32);
        let d0 = u * a0.cos() + v * a0.sin();
        let d1 = u * a1.cos() + v * a1.sin();
        let n0 = (d0 + axis * slope).normalize();
        let n1 = (d1 + axis * slope).normalize();

        let v00 = p0 + d0 * r0;
        let v01 = p0 + d1 * r0;
        let v10 = p1 + d0 * r1;
        let v11 = p1 + d1 * r1;

        push_smooth_tri(out, (v00, n0), (v10, n0), (v11, n1), color);
        push_smooth_tri(out, (v00, n0), (v11, n1), (v01, n1), color);

        if cap0 {
            push_tri(out, p0, v01, v00, -axis, color);
        }
        if cap1 {
            push_tri(out, p1, v10, v11, axis, color);
        }
    }
}

fn append_sphere(
    out: &mut Vec<LobbyMeshVertex>,
    center: Vec3,
    radius: f32,
    stacks: usize,
    slices: usize,
    color: [f32; 4],
) {
    for st in 0..stacks {
        let phi0 = PI * (st as f32) / (stacks as f32);
        let phi1 = PI * ((st + 1) as f32) / (stacks as f32);
        for sl in 0..slices {
            let th0 = TAU * (sl as f32) / (slices as f32);
            let th1 = TAU * ((sl + 1) as f32) / (slices as f32);

            let dir = |phi: f32, th: f32| {
                Vec3::new(phi.sin() * th.cos(), phi.cos(), phi.sin() * th.sin())
            };
            let n00 = dir(phi0, th0);
            let n01 = dir(phi0, th1);
            let n10 = dir(phi1, th0);
            let n11 = dir(phi1, th1);
            let p00 = center + n00 * radius;
            let p01 = center + n01 * radius;
            let p10 = center + n10 * radius;
            let p11 = center + n11 * radius;

            if st > 0 {
                push_smooth_tri(out, (p00, n00), (p10, n10), (p01, n01), color);
            }
            if st + 1 < stacks {
                push_smooth_tri(out, (p01, n01), (p10, n10), (p11, n11), color);
            }
        }
    }
}

/// Fallback simple controller capsule used only if Pico's system `.obj` files are unavailable.
fn append_fallback_controller(out: &mut Vec<LobbyMeshVertex>, pose: Pose, trigger_pressed: bool) {
    let xform = Mat4::from_rotation_translation(pose.orientation, pose.position);
    let p0 = xform.transform_point3(Vec3::new(0.0, 0.015, -0.02));
    let p1 = xform.transform_point3(Vec3::new(0.0, -0.095, 0.055));
    let col = if trigger_pressed {
        [0.65, 0.85, 1.0, 1.0]
    } else {
        [0.86, 0.89, 0.94, 1.0]
    };
    append_tapered_cylinder(out, p0, p1, 0.020, 0.014, 12, true, true, col);
}

/// Appends an articulated 3D frosted-glass hand model from the 26 OpenXR hand joints.
fn append_hand_mesh(out: &mut Vec<LobbyMeshVertex>, joints: &[Pose; 26]) {
    let bone_col = [0.76, 0.85, 0.96, 0.92];
    let joint_col = [0.88, 0.94, 1.0, 0.96];
    let palm_col = [0.68, 0.78, 0.92, 0.90];

    for &(j0, j1, r0, r1) in &HAND_BONE_CAPSULES {
        append_tapered_cylinder(
            out,
            joints[j0].position,
            joints[j1].position,
            r0,
            r1,
            8,
            false,
            false,
            bone_col,
        );
    }

    for (idx, pose) in joints.iter().enumerate() {
        let radius = match idx {
            0 => 0.016,
            1 => 0.015,
            2 | 6 | 11 | 16 | 21 => 0.0095,
            5 | 10 | 15 | 20 | 25 => 0.0058,
            _ => 0.0072,
        };
        append_sphere(out, pose.position, radius, 4, 6, joint_col);
    }

    append_tapered_cylinder(
        out,
        joints[0].position,
        joints[1].position,
        0.022,
        0.019,
        10,
        true,
        false,
        palm_col,
    );
    for &(a, b) in &[(6, 11), (11, 16), (16, 21), (2, 6)] {
        append_tapered_cylinder(
            out,
            joints[a].position,
            joints[b].position,
            0.0088,
            0.0085,
            6,
            false,
            false,
            palm_col,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn create_lobby_pipeline(
    device: &ash::Device,
    pipeline_cache: vk::PipelineCache,
    render_pass: vk::RenderPass,
    set_layouts: &[vk::DescriptorSetLayout],
    push_constants_size: u32,
    vert_module: vk::ShaderModule,
    frag_module: vk::ShaderModule,
    topology: vk::PrimitiveTopology,
    vertex_input: &vk::PipelineVertexInputStateCreateInfo<'_>,
    depth_test: bool,
    depth_write: bool,
) -> (vk::PipelineLayout, vk::Pipeline) {
    let push_ranges = [vk::PushConstantRange {
        stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
        offset: 0,
        size: push_constants_size,
    }];
    let layout = unsafe {
        device
            .create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(set_layouts)
                    .push_constant_ranges(&push_ranges),
                None,
            )
            .expect("vkCreatePipelineLayout (lobby) failed")
    };

    let entry = main_entry_name();
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vert_module)
            .name(entry),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(frag_module)
            .name(entry),
    ];
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(topology);
    let viewport_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::CLOCKWISE)
        .line_width(2.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let depth_stencil = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(depth_test)
        .depth_write_enable(depth_write)
        .depth_compare_op(vk::CompareOp::LESS_OR_EQUAL);
    let blend_attachments = [vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let color_blend =
        vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);

    let pipe_info = [vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport_state)
        .rasterization_state(&raster)
        .multisample_state(&multisample)
        .depth_stencil_state(&depth_stencil)
        .color_blend_state(&color_blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .render_pass(render_pass)
        .subpass(0)];

    let pipeline = unsafe {
        device
            .create_graphics_pipelines(pipeline_cache, &pipe_info, None)
            .expect("vkCreateGraphicsPipelines (lobby) failed")[0]
    };

    (layout, pipeline)
}

fn blend_over(buf: &mut [u8], x: usize, y: usize, src: [u8; 4]) {
    let sa = src[3] as f32 / 255.0;
    if sa <= 0.0 {
        return;
    }
    let idx = (y * HUD_TEX_W + x) * 4;
    let da = buf[idx + 3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        return;
    }
    for c in 0..3 {
        let sc = src[c] as f32 / 255.0;
        let dc = buf[idx + c] as f32 / 255.0;
        let out_c = (sc * sa + dc * da * (1.0 - sa)) / out_a;
        buf[idx + c] = (out_c * 255.0).clamp(0.0, 255.0) as u8;
    }
    buf[idx + 3] = (out_a * 255.0).clamp(0.0, 255.0) as u8;
}

fn sdf_rounded_rect(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = (x1 - x0) * 0.5 - r;
    let hy = (y1 - y0) * 0.5 - r;
    let dx = (px - cx).abs() - hx;
    let dy = (py - cy).abs() - hy;
    Vec2::new(dx.max(0.0), dy.max(0.0)).length() + dx.max(dy).min(0.0) - r
}

#[allow(clippy::too_many_arguments)]
fn draw_rounded_rect(
    buf: &mut [u8],
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    fill_top: [u8; 4],
    fill_bottom: [u8; 4],
    border: Option<([u8; 4], f32)>,
) {
    let min_x = (x0.floor() as i32 - 2).clamp(0, HUD_TEX_W as i32 - 1) as usize;
    let max_x = (x1.ceil() as i32 + 2).clamp(0, HUD_TEX_W as i32 - 1) as usize;
    let min_y = (y0.floor() as i32 - 2).clamp(0, HUD_TEX_H as i32 - 1) as usize;
    let max_y = (y1.ceil() as i32 + 2).clamp(0, HUD_TEX_H as i32 - 1) as usize;
    let inv_h = 1.0 / (y1 - y0).max(1.0);

    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        let t = ((py - y0) * inv_h).clamp(0.0, 1.0);
        let fill = [
            (fill_top[0] as f32 + (fill_bottom[0] as f32 - fill_top[0] as f32) * t) as u8,
            (fill_top[1] as f32 + (fill_bottom[1] as f32 - fill_top[1] as f32) * t) as u8,
            (fill_top[2] as f32 + (fill_bottom[2] as f32 - fill_top[2] as f32) * t) as u8,
            (fill_top[3] as f32 + (fill_bottom[3] as f32 - fill_top[3] as f32) * t) as u8,
        ];
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let d = sdf_rounded_rect(px, py, x0, y0, x1, y1, radius);
            if d > 1.5 {
                continue;
            }
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                let mut c = fill;
                c[3] = (c[3] as f32 * cov) as u8;
                blend_over(buf, x, y, c);
            }
            if let Some((bcol, bw)) = border {
                let inner_cov = (0.5 - (d + bw)).clamp(0.0, 1.0);
                let ring = (cov - inner_cov).clamp(0.0, 1.0);
                if ring > 0.0 {
                    let mut bc = bcol;
                    bc[3] = (bc[3] as f32 * ring) as u8;
                    blend_over(buf, x, y, bc);
                }
            }
        }
    }
}

fn draw_circle(buf: &mut [u8], cx: f32, cy: f32, radius: f32, color: [u8; 4]) {
    let min_x = ((cx - radius - 2.0).floor() as i32).clamp(0, HUD_TEX_W as i32 - 1) as usize;
    let max_x = ((cx + radius + 2.0).ceil() as i32).clamp(0, HUD_TEX_W as i32 - 1) as usize;
    let min_y = ((cy - radius - 2.0).floor() as i32).clamp(0, HUD_TEX_H as i32 - 1) as usize;
    let max_y = ((cy + radius + 2.0).ceil() as i32).clamp(0, HUD_TEX_H as i32 - 1) as usize;
    for y in min_y..=max_y {
        let dy = y as f32 + 0.5 - cy;
        for x in min_x..=max_x {
            let dx = x as f32 + 0.5 - cx;
            let d = (dx * dx + dy * dy).sqrt() - radius;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                let mut c = color;
                c[3] = (c[3] as f32 * cov) as u8;
                blend_over(buf, x, y, c);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    buf: &mut [u8],
    font: &FontRef<'_>,
    text: &str,
    size: f32,
    pos: (f32, f32),
    bounds: (f32, f32),
    h_align: HorizontalAlign,
    v_align: VerticalAlign,
    color: [u8; 4],
) {
    if text.is_empty() {
        return;
    }
    let glyphs = Layout::default_wrap()
        .h_align(h_align)
        .v_align(v_align)
        .calculate_glyphs(
            &[font],
            &SectionGeometry {
                screen_position: pos,
                bounds,
            },
            &[SectionText {
                text,
                scale: size.into(),
                font_id: FontId(0),
            }],
        );
    let scaled = font.as_scaled(size);
    for sg in glyphs {
        if let Some(outlined) = scaled.outline_glyph(sg.glyph) {
            let px = outlined.px_bounds();
            outlined.draw(|gx, gy, alpha| {
                let x = gx as i32 + px.min.x as i32;
                let y = gy as i32 + px.min.y as i32;
                if x >= 0 && y >= 0 && x < HUD_TEX_W as i32 && y < HUD_TEX_H as i32 {
                    let a = (alpha * color[3] as f32) as u8;
                    if a > 0 {
                        blend_over(
                            buf,
                            x as usize,
                            y as usize,
                            [color[0], color[1], color[2], a],
                        );
                    }
                }
            });
        }
    }
}

pub struct LobbyViewParams {
    pub swapchain_index: u32,
    pub view_params: ViewParams,
}

pub struct LobbyRenderer {
    context: Rc<GraphicsContext>,
    view_resolution: UVec2,
    render_pass: vk::RenderPass,
    quad_vert: vk::ShaderModule,
    quad_frag: vk::ShaderModule,
    line_vert: vk::ShaderModule,
    line_frag: vk::ShaderModule,
    mesh_vert: vk::ShaderModule,
    mesh_frag: vk::ShaderModule,
    tex_set_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    hud_desc_set: vk::DescriptorSet,
    white_desc_set: vk::DescriptorSet,
    sampler: vk::Sampler,
    hud_image: vk::Image,
    hud_memory: vk::DeviceMemory,
    hud_view: vk::ImageView,
    white_image: vk::Image,
    white_memory: vk::DeviceMemory,
    white_view: vk::ImageView,
    controller_models: [Option<StaticControllerMesh>; 2],
    quad_layout: vk::PipelineLayout,
    quad_pipeline: vk::Pipeline,
    line_layout: vk::PipelineLayout,
    line_pipeline: vk::Pipeline,
    mesh_layout: vk::PipelineLayout,
    mesh_pipeline: vk::Pipeline,
    mesh_buffers: [vk::Buffer; FRAME_RING],
    mesh_memories: [vk::DeviceMemory; FRAME_RING],
    mesh_mapped: [*mut LobbyMeshVertex; FRAME_RING],
    mesh_scratch: RefCell<Vec<LobbyMeshVertex>>,
    depth_images: [vk::Image; 2],
    depth_memories: [vk::DeviceMemory; 2],
    depth_views: [vk::ImageView; 2],
    swapchain_views: [Vec<vk::ImageView>; 2],
    framebuffers: [Vec<vk::Framebuffer>; 2],
}

impl LobbyRenderer {
    pub fn new(
        context: Rc<GraphicsContext>,
        view_resolution: UVec2,
        swapchain_format: vk::Format,
        swapchain_textures: [Vec<u64>; 2],
        initial_state: &LobbyCardState,
    ) -> Self {
        let core = context.vk_core();
        let device = &core.device;

        let attachments = [
            vk::AttachmentDescription::default()
                .format(swapchain_format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL),
            vk::AttachmentDescription::default()
                .format(LOBBY_DEPTH_FORMAT)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::DONT_CARE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
        ];
        let color_refs = [vk::AttachmentReference {
            attachment: 0,
            layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        }];
        let depth_ref = vk::AttachmentReference {
            attachment: 1,
            layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
        };
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color_refs)
            .depth_stencil_attachment(&depth_ref)];
        let dependencies = [vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                    | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS,
            )
            .dst_stage_mask(
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                    | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS,
            )
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                    | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
            )];
        let render_pass = unsafe {
            device
                .create_render_pass(
                    &vk::RenderPassCreateInfo::default()
                        .attachments(&attachments)
                        .subpasses(&subpasses)
                        .dependencies(&dependencies),
                    None,
                )
                .expect("vkCreateRenderPass (lobby) failed")
        };

        let tex_format = if swapchain_format == vk::Format::R8G8B8A8_SRGB
            || swapchain_format == vk::Format::B8G8R8A8_SRGB
        {
            vk::Format::R8G8B8A8_SRGB
        } else {
            vk::Format::R8G8B8A8_UNORM
        };

        let (hud_image, hud_memory) = create_image_2d(
            core,
            UVec2::new(HUD_TEX_W as u32, HUD_TEX_H as u32),
            tex_format,
            1,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        );
        let hud_view = create_image_view_2d(
            device,
            hud_image,
            tex_format,
            vk::ImageAspectFlags::COLOR,
            0,
            1,
        );

        let (white_image, white_memory) = create_image_2d(
            core,
            UVec2::new(1, 1),
            tex_format,
            1,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        );
        upload_rgba8_image_2d(
            core,
            &mut context.cmd_ring.borrow_mut(),
            white_image,
            UVec2::new(1, 1),
            &[255, 255, 255, 255],
        );
        let white_view = create_image_view_2d(
            device,
            white_image,
            tex_format,
            vk::ImageAspectFlags::COLOR,
            0,
            1,
        );

        let sampler = create_linear_clamp_sampler(device);

        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let tex_set_layout = unsafe {
            device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .expect("vkCreateDescriptorSetLayout (lobby) failed")
        };
        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 4,
        }];
        let desc_pool = unsafe {
            device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(4)
                        .pool_sizes(&pool_sizes),
                    None,
                )
                .expect("vkCreateDescriptorPool (lobby) failed")
        };
        let set_layouts = [tex_set_layout, tex_set_layout];
        let allocated = unsafe {
            device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(&set_layouts),
                )
                .expect("vkAllocateDescriptorSets (lobby) failed")
        };
        let hud_desc_set = allocated[0];
        let white_desc_set = allocated[1];
        let hud_img_info = [vk::DescriptorImageInfo {
            sampler,
            image_view: hud_view,
            image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        }];
        let white_img_info = [vk::DescriptorImageInfo {
            sampler,
            image_view: white_view,
            image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        }];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(hud_desc_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&hud_img_info),
            vk::WriteDescriptorSet::default()
                .dst_set(white_desc_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&white_img_info),
        ];
        unsafe {
            device.update_descriptor_sets(&writes, &[]);
        }

        let controller_models = [
            load_pico4_controller_model(
                &context,
                tex_format,
                sampler,
                desc_pool,
                tex_set_layout,
                0,
            ),
            load_pico4_controller_model(
                &context,
                tex_format,
                sampler,
                desc_pool,
                tex_set_layout,
                1,
            ),
        ];

        let quad_vert = create_shader_module(device, LOBBY_QUAD_VERT_SPV);
        let quad_frag = create_shader_module(device, LOBBY_QUAD_FRAG_SPV);
        let line_vert = create_shader_module(device, LOBBY_LINE_VERT_SPV);
        let line_frag = create_shader_module(device, LOBBY_LINE_FRAG_SPV);
        let mesh_vert = create_shader_module(device, LOBBY_MESH_VERT_SPV);
        let mesh_frag = create_shader_module(device, LOBBY_MESH_FRAG_SPV);

        let empty_vi = vk::PipelineVertexInputStateCreateInfo::default();
        let (quad_layout, quad_pipeline) = create_lobby_pipeline(
            device,
            core.pipeline_cache_handle(),
            render_pass,
            &[tex_set_layout],
            QUAD_PUSH_CONSTANTS_SIZE,
            quad_vert,
            quad_frag,
            vk::PrimitiveTopology::TRIANGLE_STRIP,
            &empty_vi,
            false,
            false,
        );
        let (line_layout, line_pipeline) = create_lobby_pipeline(
            device,
            core.pipeline_cache_handle(),
            render_pass,
            &[],
            LINE_PUSH_CONSTANTS_SIZE,
            line_vert,
            line_frag,
            vk::PrimitiveTopology::LINE_LIST,
            &empty_vi,
            false,
            false,
        );

        let mesh_binding = [vk::VertexInputBindingDescription {
            binding: 0,
            stride: mem::size_of::<LobbyMeshVertex>() as u32,
            input_rate: vk::VertexInputRate::VERTEX,
        }];
        let mesh_attrs = [
            vk::VertexInputAttributeDescription {
                location: 0,
                binding: 0,
                format: vk::Format::R32G32B32_SFLOAT,
                offset: 0,
            },
            vk::VertexInputAttributeDescription {
                location: 1,
                binding: 0,
                format: vk::Format::R32G32B32_SFLOAT,
                offset: 12,
            },
            vk::VertexInputAttributeDescription {
                location: 2,
                binding: 0,
                format: vk::Format::R32G32_SFLOAT,
                offset: 24,
            },
            vk::VertexInputAttributeDescription {
                location: 3,
                binding: 0,
                format: vk::Format::R32G32B32A32_SFLOAT,
                offset: 32,
            },
        ];
        let mesh_vi = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(&mesh_binding)
            .vertex_attribute_descriptions(&mesh_attrs);
        let (mesh_layout, mesh_pipeline) = create_lobby_pipeline(
            device,
            core.pipeline_cache_handle(),
            render_pass,
            &[tex_set_layout],
            MESH_PUSH_CONSTANTS_SIZE,
            mesh_vert,
            mesh_frag,
            vk::PrimitiveTopology::TRIANGLE_LIST,
            &mesh_vi,
            true,
            true,
        );

        let mut mesh_buffers = [vk::Buffer::null(); FRAME_RING];
        let mut mesh_memories = [vk::DeviceMemory::null(); FRAME_RING];
        let mut mesh_mapped = [ptr::null_mut(); FRAME_RING];
        for slot in 0..FRAME_RING {
            let (b, m, p) = create_host_vertex_buffer(core, MAX_DYNAMIC_MESH_VERTS);
            mesh_buffers[slot] = b;
            mesh_memories[slot] = m;
            mesh_mapped[slot] = p;
        }

        let mut depth_images = [vk::Image::null(); 2];
        let mut depth_memories = [vk::DeviceMemory::null(); 2];
        let mut depth_views = [vk::ImageView::null(); 2];
        for eye in 0..2 {
            let (d_img, d_mem) = create_transient_image_2d(
                core,
                view_resolution,
                LOBBY_DEPTH_FORMAT,
                vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT
                    | vk::ImageUsageFlags::TRANSIENT_ATTACHMENT,
            );
            let d_view = create_image_view_2d(
                device,
                d_img,
                LOBBY_DEPTH_FORMAT,
                vk::ImageAspectFlags::DEPTH,
                0,
                1,
            );
            depth_images[eye] = d_img;
            depth_memories[eye] = d_mem;
            depth_views[eye] = d_view;
        }

        let mut swapchain_views: [Vec<vk::ImageView>; 2] = [Vec::new(), Vec::new()];
        let mut framebuffers: [Vec<vk::Framebuffer>; 2] = [Vec::new(), Vec::new()];
        for eye in 0..2 {
            for &raw_img in &swapchain_textures[eye] {
                let view = create_image_view_2d(
                    device,
                    vk::Image::from_raw(raw_img),
                    swapchain_format,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    1,
                );
                let att = [view, depth_views[eye]];
                let fb = unsafe {
                    device
                        .create_framebuffer(
                            &vk::FramebufferCreateInfo::default()
                                .render_pass(render_pass)
                                .attachments(&att)
                                .width(view_resolution.x)
                                .height(view_resolution.y)
                                .layers(1),
                            None,
                        )
                        .expect("vkCreateFramebuffer (lobby) failed")
                };
                swapchain_views[eye].push(view);
                framebuffers[eye].push(fb);
            }
        }

        let this = Self {
            context,
            view_resolution,
            render_pass,
            quad_vert,
            quad_frag,
            line_vert,
            line_frag,
            mesh_vert,
            mesh_frag,
            tex_set_layout,
            desc_pool,
            hud_desc_set,
            white_desc_set,
            sampler,
            hud_image,
            hud_memory,
            hud_view,
            white_image,
            white_memory,
            white_view,
            controller_models,
            quad_layout,
            quad_pipeline,
            line_layout,
            line_pipeline,
            mesh_layout,
            mesh_pipeline,
            mesh_buffers,
            mesh_memories,
            mesh_mapped,
            mesh_scratch: RefCell::new(Vec::with_capacity(4096)),
            depth_images,
            depth_memories,
            depth_views,
            swapchain_views,
            framebuffers,
        };

        this.update_card(initial_state);

        this
    }

    pub fn update_card(&self, state: &LobbyCardState) {
        let font =
            FontRef::try_from_slice(include_bytes!("../resources/Ubuntu-Medium.ttf")).unwrap();
        let mut buf = vec![0u8; HUD_TEX_W * HUD_TEX_H * 4];

        // Main dark frosted-glass card with crisp translucent rim.
        draw_rounded_rect(
            &mut buf,
            40.0,
            32.0,
            1240.0,
            736.0,
            42.0,
            [18, 23, 34, 236],
            [11, 14, 22, 240],
            Some(([255, 255, 255, 38], 2.5)),
        );

        // Header: brand + version pill + USB Ready pill + battery pill.
        draw_text(
            &mut buf,
            &font,
            "BALVR",
            56.0,
            (88.0, 96.0),
            (260.0, 72.0),
            HorizontalAlign::Left,
            VerticalAlign::Center,
            [244, 247, 255, 255],
        );

        if !state.version.is_empty() {
            draw_rounded_rect(
                &mut buf,
                274.0,
                74.0,
                448.0,
                118.0,
                14.0,
                [42, 54, 78, 190],
                [32, 42, 62, 190],
                Some(([140, 180, 255, 55], 1.5)),
            );
            draw_text(
                &mut buf,
                &font,
                &state.version,
                26.0,
                (361.0, 96.0),
                (160.0, 40.0),
                HorizontalAlign::Center,
                VerticalAlign::Center,
                [175, 206, 255, 255],
            );
        }

        if state.usb_connected {
            draw_rounded_rect(
                &mut buf,
                816.0,
                72.0,
                994.0,
                120.0,
                18.0,
                [20, 66, 62, 225],
                [15, 52, 50, 225],
                Some(([76, 224, 178, 130], 1.5)),
            );
            draw_text(
                &mut buf,
                &font,
                "USB READY",
                25.0,
                (905.0, 96.0),
                (164.0, 40.0),
                HorizontalAlign::Center,
                VerticalAlign::Center,
                [110, 240, 200, 255],
            );
        }

        if let Some((pct, charging)) = state.battery {
            let label = if charging {
                format!("CHG {pct}%")
            } else {
                format!("BAT {pct}%")
            };
            let accent = if charging {
                [76, 217, 138, 255]
            } else if pct <= 20 {
                [248, 113, 113, 255]
            } else {
                [210, 220, 238, 255]
            };
            draw_rounded_rect(
                &mut buf,
                1012.0,
                72.0,
                1196.0,
                120.0,
                18.0,
                [30, 38, 54, 210],
                [24, 30, 44, 210],
                Some(([255, 255, 255, 34], 1.5)),
            );
            draw_text(
                &mut buf,
                &font,
                &label,
                28.0,
                (1104.0, 96.0),
                (170.0, 40.0),
                HorizontalAlign::Center,
                VerticalAlign::Center,
                accent,
            );
        }

        // Hairline divider under header.
        draw_rounded_rect(
            &mut buf,
            84.0,
            150.0,
            1196.0,
            152.5,
            1.0,
            [255, 255, 255, 26],
            [255, 255, 255, 26],
            None,
        );

        let pc_ready_headline;
        let pc_ready_detail;
        let (headline_text, detail_text, dot_col, glow_col) = match &state.status {
            LobbyStatus::Error { headline, detail } => (
                headline.as_str(),
                detail.as_str(),
                [248, 113, 113, 255],
                [248, 113, 113, 70],
            ),
            _ if state.launching.is_some() => (
                state.launching.as_deref().unwrap(),
                "Your PC is starting the streamer and will connect automatically.",
                [74, 172, 255, 255],
                [74, 172, 255, 70],
            ),
            LobbyStatus::Searching { .. } if state.pc_agent.is_some() => {
                let (pc_name, via) = state.pc_agent.as_ref().unwrap();
                pc_ready_headline = format!("PC Ready · {pc_name}");
                pc_ready_detail = format!(
                    "Connected to your PC agent over {via}.\nChoose Start VR or Start Desktop below."
                );
                (
                    pc_ready_headline.as_str(),
                    pc_ready_detail.as_str(),
                    [76, 224, 178, 255],
                    [76, 224, 178, 70],
                )
            }
            LobbyStatus::Searching { .. } if state.usb_connected => (
                "USB Connected · Waiting for PC",
                "Headset is plugged in and reachable over ADB.\nLaunch BALVR on your PC to start streaming.",
                [76, 224, 178, 255],
                [76, 224, 178, 70],
            ),
            LobbyStatus::Searching { headline, detail }
            | LobbyStatus::Connecting { headline, detail } => (
                headline.as_str(),
                detail.as_str(),
                [74, 172, 255, 255],
                [74, 172, 255, 70],
            ),
        };

        draw_circle(&mut buf, 108.0, 226.0, 17.0, glow_col);
        draw_circle(&mut buf, 108.0, 226.0, 9.5, dot_col);

        draw_text(
            &mut buf,
            &font,
            headline_text,
            46.0,
            (138.0, 224.0),
            (1040.0, 64.0),
            HorizontalAlign::Left,
            VerticalAlign::Center,
            [242, 246, 255, 255],
        );

        draw_text(
            &mut buf,
            &font,
            detail_text,
            30.0,
            (138.0, 280.0),
            (1030.0, 130.0),
            HorizontalAlign::Left,
            VerticalAlign::Top,
            [164, 178, 204, 255],
        );

        if state.pc_agent.is_some() {
            // Primary remote-launch row: Start VR | Start Desktop.
            for &(button, uv) in &LOBBY_LAUNCH_BUTTON_RECTS {
                let x0 = uv[0] * HUD_TEX_W as f32;
                let y0 = uv[1] * HUD_TEX_H as f32;
                let x1 = uv[2] * HUD_TEX_W as f32;
                let y1 = uv[3] * HUD_TEX_H as f32;
                let hovered = state.hovered == Some(button);
                let (title, subtitle, fill_top, fill_bot, border_col) = match button {
                    LobbyButton::LaunchVr => {
                        if hovered {
                            (
                                "Start VR",
                                "Launch SteamVR on PC",
                                [62, 138, 242, 250],
                                [44, 108, 206, 250],
                                [208, 232, 255, 235],
                            )
                        } else {
                            (
                                "Start VR",
                                "Launch SteamVR on PC",
                                [44, 110, 204, 235],
                                [32, 86, 168, 235],
                                [138, 196, 255, 165],
                            )
                        }
                    }
                    LobbyButton::LaunchDesktop => {
                        if hovered {
                            (
                                "Start Desktop",
                                "Stream PC monitors & media",
                                [40, 158, 146, 250],
                                [28, 124, 116, 250],
                                [196, 248, 238, 235],
                            )
                        } else {
                            (
                                "Start Desktop",
                                "Stream PC monitors & media",
                                [28, 126, 118, 235],
                                [20, 98, 92, 235],
                                [124, 224, 210, 165],
                            )
                        }
                    }
                    _ => continue,
                };
                draw_rounded_rect(
                    &mut buf,
                    x0,
                    y0,
                    x1,
                    y1,
                    24.0,
                    fill_top,
                    fill_bot,
                    Some((border_col, if hovered { 3.0 } else { 1.8 })),
                );
                draw_text(
                    &mut buf,
                    &font,
                    title,
                    36.0,
                    ((x0 + x1) * 0.5, y0 + 39.0),
                    (x1 - x0 - 36.0, 44.0),
                    HorizontalAlign::Center,
                    VerticalAlign::Center,
                    [250, 252, 255, 255],
                );
                draw_text(
                    &mut buf,
                    &font,
                    subtitle,
                    23.0,
                    ((x0 + x1) * 0.5, y0 + 79.0),
                    (x1 - x0 - 36.0, 30.0),
                    HorizontalAlign::Center,
                    VerticalAlign::Center,
                    [216, 234, 250, 235],
                );
            }
        } else {
            // Info chips row: LINK | IP ADDRESS | TRACKING.
            let chip_y0 = 442.0;
            let chip_y1 = 552.0;
            let link_val = if state.usb_connected {
                "USB (ADB)"
            } else {
                "Wi-Fi"
            };
            let ip_val = if state.ip.is_empty() {
                "—"
            } else {
                state.ip.as_str()
            };
            let mut active_tracking = Vec::new();
            if state.controllers_active {
                active_tracking.push("Controllers");
            }
            if state.hands_active {
                active_tracking.push("Hands");
            }
            if state.body_active {
                active_tracking.push("Body");
            }
            let tracking_val = if active_tracking.is_empty() {
                "Waiting".to_owned()
            } else {
                active_tracking.join(" · ")
            };

            let chips = [
                (84.0, 444.0, "LINK", link_val),
                (468.0, 812.0, "IP ADDRESS", ip_val),
                (836.0, 1196.0, "TRACKING", tracking_val.as_str()),
            ];
            for (x0, x1, title, value) in chips {
                draw_rounded_rect(
                    &mut buf,
                    x0,
                    chip_y0,
                    x1,
                    chip_y1,
                    20.0,
                    [24, 31, 46, 210],
                    [19, 25, 38, 210],
                    Some(([255, 255, 255, 24], 1.5)),
                );
                draw_text(
                    &mut buf,
                    &font,
                    title,
                    21.0,
                    (x0 + 22.0, chip_y0 + 30.0),
                    (x1 - x0 - 44.0, 28.0),
                    HorizontalAlign::Left,
                    VerticalAlign::Center,
                    [122, 138, 168, 255],
                );
                draw_text(
                    &mut buf,
                    &font,
                    value,
                    29.0,
                    (x0 + 22.0, chip_y0 + 74.0),
                    (x1 - x0 - 44.0, 38.0),
                    HorizontalAlign::Left,
                    VerticalAlign::Center,
                    [232, 239, 252, 255],
                );
            }
        }

        // Bottom action bar: 3 interactive pill buttons.
        for &(button, uv) in &LOBBY_BUTTON_RECTS {
            let x0 = uv[0] * HUD_TEX_W as f32;
            let y0 = uv[1] * HUD_TEX_H as f32;
            let x1 = uv[2] * HUD_TEX_W as f32;
            let y1 = uv[3] * HUD_TEX_H as f32;
            let hovered = state.hovered == Some(button);
            let (label, active) = match button {
                LobbyButton::Passthrough => (
                    if state.passthrough_on {
                        "Passthrough: On"
                    } else {
                        "Dark Room"
                    },
                    state.passthrough_on,
                ),
                LobbyButton::Recenter => ("Recenter", false),
                LobbyButton::Tracking => (
                    if state.tracking_preview_on {
                        "Tracking: On"
                    } else {
                        "Tracking: Off"
                    },
                    state.tracking_preview_on,
                ),
                LobbyButton::LaunchVr | LobbyButton::LaunchDesktop => continue,
            };
            let (fill_top, fill_bot, border_col, text_col) = match (active, hovered) {
                (true, true) => (
                    [58, 132, 224, 245],
                    [42, 106, 194, 245],
                    [196, 224, 255, 220],
                    [255, 255, 255, 255],
                ),
                (true, false) => (
                    [40, 102, 184, 225],
                    [30, 82, 152, 225],
                    [126, 184, 255, 135],
                    [242, 248, 255, 255],
                ),
                (false, true) => (
                    [46, 58, 82, 240],
                    [36, 46, 68, 240],
                    [200, 218, 248, 170],
                    [255, 255, 255, 255],
                ),
                (false, false) => (
                    [30, 38, 54, 220],
                    [24, 31, 45, 220],
                    [255, 255, 255, 36],
                    [206, 218, 238, 255],
                ),
            };
            draw_rounded_rect(
                &mut buf,
                x0,
                y0,
                x1,
                y1,
                22.0,
                fill_top,
                fill_bot,
                Some((border_col, if hovered { 2.5 } else { 1.5 })),
            );
            draw_text(
                &mut buf,
                &font,
                label,
                30.0,
                ((x0 + x1) * 0.5, (y0 + y1) * 0.5),
                (x1 - x0 - 24.0, 44.0),
                HorizontalAlign::Center,
                VerticalAlign::Center,
                text_col,
            );
        }

        upload_rgba8_image_2d(
            self.context.vk_core(),
            &mut self.context.cmd_ring.borrow_mut(),
            self.hud_image,
            UVec2::new(HUD_TEX_W as u32, HUD_TEX_H as u32),
            &buf,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        view_params: [LobbyViewParams; 2],
        card_transform: Mat4,
        pointers: &[LobbyPointer],
        hovered_button: Option<LobbyButton>,
        hand_data: [HandData; 2],
        controller_inputs: [LobbyControllerInput; 2],
        body_skeleton: Option<BodySkeleton>,
        additional_motions: Vec<DeviceMotion>,
        render_background: bool,
        show_tracking: bool,
        show_velocities: bool,
    ) {
        // Build dynamic world-space vertices for articulated 3D hands, motion trackers, and any
        // fallback controller if system OBJ meshes were not found.
        let mut verts = self.mesh_scratch.borrow_mut();
        verts.clear();
        let mut controller_draws: [Option<Mat4>; 2] = [None, None];
        if show_tracking {
            for (side, data) in hand_data.iter().enumerate() {
                if let Some(skeleton) = &data.skeleton_joints {
                    append_hand_mesh(&mut verts, skeleton);
                }
                // Align Pico's official 60.obj/61.obj mesh to Pico's OpenXR grip pose using the
                // empirically calibrated local offset: pos (-3, -35, -45) mm (X mirrored for right)
                // and -30° pitch around X.
                if let Some(motion) = data.raw_grip_motion.or(data.grip_motion) {
                    if self.controller_models[side].is_some() {
                        let mirror = if side == 0 { 1.0_f32 } else { -1.0_f32 };
                        let model_offset = Mat4::from_rotation_translation(
                            Quat::from_rotation_x(-30.0_f32.to_radians()),
                            Vec3::new(-0.003 * mirror, -0.035, -0.045),
                        );
                        controller_draws[side] = Some(
                            Mat4::from_rotation_translation(
                                motion.pose.orientation,
                                motion.pose.position,
                            ) * model_offset,
                        );
                    } else {
                        append_fallback_controller(
                            &mut verts,
                            motion.pose,
                            controller_inputs[side].trigger >= 0.5,
                        );
                    }
                }
            }
            for motion in &additional_motions {
                append_sphere(
                    &mut verts,
                    motion.pose.position,
                    0.024,
                    5,
                    8,
                    [0.55, 0.85, 0.80, 0.95],
                );
            }
        }
        let dyn_vert_count = verts.len() as u32;

        let device = self.context.ash_device();
        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: self.view_resolution.x as f32,
            height: self.view_resolution.y as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: self.view_resolution.x,
                height: self.view_resolution.y,
            },
        }];
        let clear_values = [
            vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: if render_background {
                        [0.008, 0.011, 0.020, 1.0]
                    } else {
                        [0.0, 0.0, 0.0, 0.0]
                    },
                },
            },
            vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 1.0,
                    stencil: 0,
                },
            },
        ];

        self.context
            .cmd_ring
            .borrow_mut()
            .record_and_submit(|cmd, ring_slot| unsafe {
                if dyn_vert_count > 0 {
                    ptr::copy_nonoverlapping(
                        verts.as_ptr(),
                        self.mesh_mapped[ring_slot],
                        dyn_vert_count as usize,
                    );
                }

                for (view_idx, view_input) in view_params.iter().enumerate() {
                    let eye_pos = view_input.view_params.pose.position;
                    let view = Mat4::from_rotation_translation(
                        view_input.view_params.pose.orientation,
                        eye_pos,
                    )
                    .inverse();
                    let view_proj = super::projection_from_fov(view_input.view_params.fov) * view;

                    device.cmd_begin_render_pass(
                        cmd,
                        &vk::RenderPassBeginInfo::default()
                            .render_pass(self.render_pass)
                            .framebuffer(
                                self.framebuffers[view_idx][view_input.swapchain_index as usize],
                            )
                            .render_area(scissor[0])
                            .clear_values(&clear_values),
                        vk::SubpassContents::INLINE,
                    );
                    device.cmd_set_viewport(cmd, 0, &viewport);
                    device.cmd_set_scissor(cmd, 0, &scissor);

                    let hover_rect = hovered_button
                        .and_then(|btn| {
                            LOBBY_BUTTON_RECTS
                                .iter()
                                .chain(LOBBY_LAUNCH_BUTTON_RECTS.iter())
                                .find(|&&(b, _)| b == btn)
                                .map(|&(_, rect)| rect)
                        })
                        .unwrap_or([0.0; 4]);

                    let draw_quad = |transform: Mat4, object_type: u32, floor_side: f32| {
                        let pc = QuadPushConstants {
                            transform: transform.to_cols_array(),
                            object_type,
                            floor_side,
                            _pad: [0.0; 2],
                            hover_rect: if object_type == 1 {
                                hover_rect
                            } else {
                                [0.0; 4]
                            },
                        };
                        device.cmd_push_constants(
                            cmd,
                            self.quad_layout,
                            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                            0,
                            as_bytes(&pc),
                        );
                        device.cmd_draw(cmd, 4, 1, 0, 0);
                    };

                    let draw_line = |transform: Mat4, color: [u8; 4]| {
                        let pc = LinePushConstants {
                            transform: transform.to_cols_array(),
                            color: u32::from_le_bytes(color),
                        };
                        device.cmd_push_constants(
                            cmd,
                            self.line_layout,
                            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                            0,
                            as_bytes(&pc),
                        );
                        device.cmd_draw(cmd, 2, 1, 0, 0);
                    };

                    // 1. Background floor (Dark Room mode) + floating frosted-glass card + reticle.
                    device.cmd_bind_pipeline(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.quad_pipeline,
                    );
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.quad_layout,
                        0,
                        &[self.hud_desc_set],
                        &[],
                    );

                    if render_background {
                        let floor_xform = view_proj
                            * Mat4::from_rotation_x(-FRAC_PI_2)
                            * Mat4::from_scale(Vec3::ONE * FLOOR_SIDE);
                        draw_quad(floor_xform, 0, FLOOR_SIDE);
                    }

                    let card_quad = card_transform
                        * Mat4::from_scale(Vec3::new(LOBBY_CARD_SIZE.x, LOBBY_CARD_SIZE.y, 1.0));
                    draw_quad(view_proj * card_quad, 1, FLOOR_SIDE);

                    for pointer in pointers {
                        if let Some(uv) = pointer.hit_uv {
                            let local = Vec3::new(
                                (uv.x - 0.5) * LOBBY_CARD_SIZE.x,
                                (0.5 - uv.y) * LOBBY_CARD_SIZE.y,
                                0.004,
                            );
                            let dot_size = if pointer.pressed { 0.024 } else { 0.018 };
                            let dot_xform = card_transform
                                * Mat4::from_translation(local)
                                * Mat4::from_scale(Vec3::splat(dot_size));
                            draw_quad(view_proj * dot_xform, 2, FLOOR_SIDE);
                        }
                    }

                    // 2. Pointer rays + body skeleton lines.
                    device.cmd_bind_pipeline(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.line_pipeline,
                    );

                    for pointer in pointers {
                        let delta = pointer.end - pointer.origin;
                        let len = delta.length();
                        if len > 1e-4 {
                            let ray_xform = Mat4::from_scale_rotation_translation(
                                Vec3::ONE * len,
                                Quat::from_rotation_arc(-Vec3::Z, delta / len),
                                pointer.origin,
                            );
                            let ray_color = if pointer.pressed {
                                [160, 215, 255, 230]
                            } else if pointer.hit_uv.is_some() {
                                [110, 185, 255, 175]
                            } else {
                                [180, 200, 230, 75]
                            };
                            draw_line(view_proj * ray_xform, ray_color);
                        }
                    }

                    if show_tracking {
                        if let Some(skeleton) = &body_skeleton {
                            let (joints, relations) = match skeleton {
                                BodySkeleton::Fb(skeleton) => {
                                    let mut joints = skeleton.upper_body.to_vec();
                                    if let Some(lower_body) = skeleton.lower_body {
                                        joints.extend(lower_body);
                                    }
                                    (joints, BODY_JOINT_RELATIONS_FB.as_slice())
                                }
                                BodySkeleton::Bd(joints) => {
                                    (joints.0.to_vec(), BODY_JOINT_RELATIONS_BD.as_slice())
                                }
                            };

                            for (joint1_idx, joint2_idx) in relations {
                                if let (Some(Some(j1_pose)), Some(Some(j2_pose))) =
                                    (joints.get(*joint1_idx), joints.get(*joint2_idx))
                                {
                                    let delta = j2_pose.position - j1_pose.position;
                                    let len = delta.length();
                                    if len > 1e-6 {
                                        let transform = Mat4::from_scale_rotation_translation(
                                            Vec3::ONE * len,
                                            Quat::from_rotation_arc(-Vec3::Z, delta / len),
                                            j1_pose.position,
                                        );
                                        draw_line(view_proj * transform, [175, 210, 255, 180]);
                                    }
                                }
                            }
                        }

                        if show_velocities {
                            for data in &hand_data {
                                if let Some(motion) = data.grip_motion {
                                    let lin_len = motion.linear_velocity.length();
                                    if lin_len > 1e-6 {
                                        let transform = Mat4::from_scale_rotation_translation(
                                            Vec3::ONE * lin_len * 0.2,
                                            Quat::from_rotation_arc(
                                                -Vec3::Z,
                                                motion.linear_velocity / lin_len,
                                            ),
                                            motion.pose.position,
                                        );
                                        draw_line(view_proj * transform, [240, 96, 96, 200]);
                                    }
                                }
                            }
                        }
                    }

                    // 3. Official textured Pico 4 controllers + articulated 3D hands (depth-tested).
                    let any_mesh = dyn_vert_count > 0
                        || controller_draws[0].is_some()
                        || controller_draws[1].is_some();
                    if any_mesh {
                        device.cmd_bind_pipeline(
                            cmd,
                            vk::PipelineBindPoint::GRAPHICS,
                            self.mesh_pipeline,
                        );

                        for side in 0..2 {
                            if let (Some(model_xform), Some(mesh)) =
                                (controller_draws[side], &self.controller_models[side])
                            {
                                let inp = controller_inputs[side];
                                let side_sign = if side == 0 { -1.0_f32 } else { 1.0_f32 };
                                device.cmd_bind_descriptor_sets(
                                    cmd,
                                    vk::PipelineBindPoint::GRAPHICS,
                                    self.mesh_layout,
                                    0,
                                    &[mesh.desc_set],
                                    &[],
                                );
                                device.cmd_bind_vertex_buffers(cmd, 0, &[mesh.vb], &[0]);

                                let draw_part = |part: MeshPart, local: Mat4| {
                                    let pc = MeshPushConstants {
                                        view_proj: view_proj.to_cols_array(),
                                        model: (model_xform * local).to_cols_array(),
                                    };
                                    device.cmd_push_constants(
                                        cmd,
                                        self.mesh_layout,
                                        vk::ShaderStageFlags::VERTEX
                                            | vk::ShaderStageFlags::FRAGMENT,
                                        0,
                                        as_bytes(&pc),
                                    );
                                    device.cmd_draw(
                                        cmd,
                                        part.vertex_count,
                                        1,
                                        part.first_vertex,
                                        0,
                                    );
                                };

                                for &part in &mesh.body_parts {
                                    draw_part(part, Mat4::IDENTITY);
                                }
                                if let Some(part) = mesh.thumbstick {
                                    let pivot = part.center + Vec3::new(0.0, -0.008, 0.0);
                                    let max_tilt = 22.0_f32.to_radians();
                                    let tilt = Quat::from_rotation_z(-inp.stick.x * max_tilt)
                                        * Quat::from_rotation_x(-inp.stick.y * max_tilt);
                                    let press = if inp.stick_click {
                                        Vec3::new(0.0, -0.0022, 0.0)
                                    } else {
                                        Vec3::ZERO
                                    };
                                    let local = Mat4::from_translation(pivot + press)
                                        * Mat4::from_quat(tilt)
                                        * Mat4::from_translation(-pivot);
                                    draw_part(part, local);
                                }
                                if let Some(part) = mesh.trigger {
                                    // Hinge directly on the flush top seam where the trigger meets
                                    // the controller housing (in 60.obj/61.obj: max-Y edge sits at
                                    // +1.56 cm Y, -0.75 cm Z relative to the trigger center).
                                    let pivot = part.center + Vec3::new(0.0, 0.0156, -0.0075);
                                    let pull =
                                        Quat::from_rotation_x(-15.0_f32.to_radians() * inp.trigger);
                                    let local = Mat4::from_translation(pivot)
                                        * Mat4::from_quat(pull)
                                        * Mat4::from_translation(-pivot);
                                    draw_part(part, local);
                                }
                                if let Some(part) = mesh.grip {
                                    // Depress grip button inward toward the handle core.
                                    let offset = Vec3::new(side_sign * 0.0045 * inp.grip, 0.0, 0.0);
                                    draw_part(part, Mat4::from_translation(offset));
                                }
                                if let Some(part) = mesh.primary_btn {
                                    let dy = if inp.primary { -0.0024 } else { 0.0 };
                                    draw_part(
                                        part,
                                        Mat4::from_translation(Vec3::new(0.0, dy, 0.0)),
                                    );
                                }
                                if let Some(part) = mesh.secondary_btn {
                                    let dy = if inp.secondary { -0.0024 } else { 0.0 };
                                    draw_part(
                                        part,
                                        Mat4::from_translation(Vec3::new(0.0, dy, 0.0)),
                                    );
                                }
                                if let Some(part) = mesh.menu_btn {
                                    let dy = if inp.menu { -0.0020 } else { 0.0 };
                                    draw_part(
                                        part,
                                        Mat4::from_translation(Vec3::new(0.0, dy, 0.0)),
                                    );
                                }
                            }
                        }

                        if dyn_vert_count > 0 {
                            device.cmd_bind_descriptor_sets(
                                cmd,
                                vk::PipelineBindPoint::GRAPHICS,
                                self.mesh_layout,
                                0,
                                &[self.white_desc_set],
                                &[],
                            );
                            let pc = MeshPushConstants {
                                view_proj: view_proj.to_cols_array(),
                                model: Mat4::IDENTITY.to_cols_array(),
                            };
                            device.cmd_push_constants(
                                cmd,
                                self.mesh_layout,
                                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                                0,
                                as_bytes(&pc),
                            );
                            device.cmd_bind_vertex_buffers(
                                cmd,
                                0,
                                &[self.mesh_buffers[ring_slot]],
                                &[0],
                            );
                            device.cmd_draw(cmd, dyn_vert_count, 1, 0, 0);
                        }
                    }

                    device.cmd_end_render_pass(cmd);
                }
            });
    }
}

impl Drop for LobbyRenderer {
    fn drop(&mut self) {
        self.context.wait_idle();
        let device = self.context.ash_device();
        unsafe {
            for fbs in &self.framebuffers {
                for &fb in fbs {
                    device.destroy_framebuffer(fb, None);
                }
            }
            for views in &self.swapchain_views {
                for &view in views {
                    device.destroy_image_view(view, None);
                }
            }
            for eye in 0..2 {
                device.destroy_image_view(self.depth_views[eye], None);
                device.destroy_image(self.depth_images[eye], None);
                device.free_memory(self.depth_memories[eye], None);
            }
            for slot in 0..FRAME_RING {
                device.unmap_memory(self.mesh_memories[slot]);
                device.destroy_buffer(self.mesh_buffers[slot], None);
                device.free_memory(self.mesh_memories[slot], None);
            }
            for model in self.controller_models.iter().flatten() {
                device.destroy_image_view(model.tex_view, None);
                device.destroy_image(model.tex_img, None);
                device.free_memory(model.tex_mem, None);
                device.destroy_buffer(model.vb, None);
                device.free_memory(model.vb_mem, None);
            }
            device.destroy_pipeline(self.mesh_pipeline, None);
            device.destroy_pipeline_layout(self.mesh_layout, None);
            device.destroy_pipeline(self.quad_pipeline, None);
            device.destroy_pipeline_layout(self.quad_layout, None);
            device.destroy_pipeline(self.line_pipeline, None);
            device.destroy_pipeline_layout(self.line_layout, None);
            device.destroy_descriptor_pool(self.desc_pool, None);
            device.destroy_descriptor_set_layout(self.tex_set_layout, None);
            device.destroy_sampler(self.sampler, None);
            device.destroy_image_view(self.white_view, None);
            device.destroy_image(self.white_image, None);
            device.free_memory(self.white_memory, None);
            device.destroy_image_view(self.hud_view, None);
            device.destroy_image(self.hud_image, None);
            device.free_memory(self.hud_memory, None);
            device.destroy_shader_module(self.mesh_vert, None);
            device.destroy_shader_module(self.mesh_frag, None);
            device.destroy_shader_module(self.quad_vert, None);
            device.destroy_shader_module(self.quad_frag, None);
            device.destroy_shader_module(self.line_vert, None);
            device.destroy_shader_module(self.line_frag, None);
            device.destroy_render_pass(self.render_pass, None);
        }
    }
}
