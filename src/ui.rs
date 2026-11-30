//! The window and everything in it: a tab per step of the job (prepare,
//! supports, slice, export), the 3D view in the middle and a tool strip.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use eframe::egui;

use crate::branding;
use crate::config::{self, PrintSettings, PrinterProfile};
use crate::dialog;
use crate::export;
use crate::gizmo;
use crate::gpu_render;
use crate::icons;
use crate::input;
use crate::layout;
use crate::mesh::{self, Mesh, Transform, Vec3};
use crate::nav_cube;
use crate::presets::{Preset as ConfigPreset, Presets};
use crate::project;
use crate::recent::Recent;
use crate::render::{self, Camera, Scene, ViewMode};
use crate::selection::Selection;
use crate::slicer::{self, SliceResult};
use crate::supports::{
    self, bvh::Bvh, meshgen, tips, ContactShape, Density, Preset, SupportModel, TipShape,
};

// ------------------------------------------------------------------ palette

const BG: egui::Color32 = egui::Color32::from_rgb(20, 22, 27);
const BAR: egui::Color32 = egui::Color32::from_rgb(16, 18, 22);
const CARD: egui::Color32 = egui::Color32::from_rgb(28, 31, 38);
const CARD_BORDER: egui::Color32 = egui::Color32::from_rgb(44, 49, 60);
const PANEL_BORDER: egui::Color32 = egui::Color32::from_rgb(36, 40, 49);
const PILL: egui::Color32 = egui::Color32::from_rgb(38, 43, 52);
const PILL_BORDER: egui::Color32 = egui::Color32::from_rgb(52, 58, 70);
const HOVER: egui::Color32 = egui::Color32::from_rgb(50, 56, 68);
const TEXT: egui::Color32 = egui::Color32::from_rgb(236, 239, 244);
const MUTED: egui::Color32 = egui::Color32::from_rgb(144, 153, 168);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(68, 138, 240);
const ACCENT_BG: egui::Color32 = egui::Color32::from_rgb(38, 72, 122);
/// The grey-blue the printed supports are drawn in, used by the panel picture
/// so it matches what appears in the view.
const SUP_COL: egui::Color32 = egui::Color32::from_rgb(158, 164, 176);
const GOOD: egui::Color32 = egui::Color32::from_rgb(112, 208, 156);
const WARN: egui::Color32 = egui::Color32::from_rgb(240, 172, 92);
/// The axis colours the gizmo and the numbers window share, so an X handle and
/// the X value read as the same thing.
const AXIS_COL: [egui::Color32; 3] = [
    egui::Color32::from_rgb(232, 114, 114),
    egui::Color32::from_rgb(118, 206, 128),
    egui::Color32::from_rgb(106, 158, 240),
];

/// Does the ray from `from` along `dir` enter the box at all? Used to skip
/// pieces before touching their triangle trees.
fn ray_hits_box(from: Vec3, dir: Vec3, min: Vec3, max: Vec3, limit: f32) -> bool {
    let mut near = 0.0_f32;
    let mut far = limit;
    for (origin, delta, low, high) in [
        (from.x, dir.x, min.x, max.x),
        (from.y, dir.y, min.y, max.y),
        (from.z, dir.z, min.z, max.z),
    ] {
        if delta.abs() < 1e-9 {
            if origin < low || origin > high {
                return false;
            }
            continue;
        }
        let inverse = 1.0 / delta;
        let mut a = (low - origin) * inverse;
        let mut b = (high - origin) * inverse;
        if a > b {
            std::mem::swap(&mut a, &mut b);
        }
        near = near.max(a);
        far = far.min(b);
        if near > far {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Prepare,
    Supports,
    Slice,
    Export,
}

impl Tab {
    /// The steps are numbered because they are meant to be walked in order,
    /// though nothing is gated: step 4 answers with a notice, not a lock.
    pub fn number(self) -> usize {
        match self {
            Self::Prepare => 1,
            Self::Supports => 2,
            Self::Slice => 3,
            Self::Export => 4,
        }
    }

    /// The step after this one, if there is one.
    fn next(self) -> Option<Self> {
        match self {
            Self::Prepare => Some(Self::Supports),
            Self::Supports => Some(Self::Slice),
            Self::Slice => Some(Self::Export),
            Self::Export => None,
        }
    }

    /// The step before this one, if there is one.
    fn back(self) -> Option<Self> {
        match self {
            Self::Prepare => None,
            Self::Supports => Some(Self::Prepare),
            Self::Slice => Some(Self::Supports),
            Self::Export => Some(Self::Slice),
        }
    }

    /// What this step is for, in one line under its name.
    fn purpose(self) -> &'static str {
        match self {
            Self::Prepare => "Put the pieces where you want them",
            Self::Supports => "Grow the supports for this plate",
            Self::Slice => "Cut the layers and look through them",
            Self::Export => "Write the file the printer reads",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Prepare => "Prepare",
            Self::Supports => "Supports",
            Self::Slice => "Slice",
            Self::Export => "Export",
        }
    }

    /// Pick a tab by the name shown in the window, for `--tab`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "prepare" | "model" | "prepare/model" => Some(Self::Prepare),
            "supports" => Some(Self::Supports),
            "slice" | "slices" => Some(Self::Slice),
            "export" => Some(Self::Export),
            _ => None,
        }
    }
}

/// What the pointer does in the view. Supports are not a tool: they are grown
/// by one run of the generator, so there is nothing to place by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    View,
    Move,
    Turn,
    Size,
}

impl Tool {
    /// Pick a tool by the name the window shows, for `--tool`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "view" | "look" => Some(Self::View),
            "move" => Some(Self::Move),
            "turn" | "rotate" => Some(Self::Turn),
            "size" | "scale" => Some(Self::Size),
            _ => None,
        }
    }

    /// The strip's tools in the order they are offered.
    pub const ALL: [Self; 4] = [Self::View, Self::Move, Self::Turn, Self::Size];

    /// What the strip calls it, under the glyph.
    pub fn label(self) -> &'static str {
        match self {
            Self::View => "View",
            Self::Move => "Move",
            Self::Turn => "Turn",
            Self::Size => "Scale",
        }
    }

    pub fn icon(self) -> icons::Icon {
        match self {
            Self::View => icons::VIEW,
            Self::Move => icons::MOVE,
            Self::Turn => icons::TURN,
            Self::Size => icons::SIZE,
        }
    }

    /// What the glyph cannot say, for the hover tip.
    pub fn hint(self) -> &'static str {
        match self {
            Self::View => "Look at the plate, change nothing",
            Self::Move => {
                "Drag an arrow to slide the piece, or a square to slide it in two directions"
            }
            Self::Turn => "Drag a ring to turn the piece about its centre",
            Self::Size => "Drag out from the centre to make the piece bigger",
        }
    }

    pub fn shortcut(self) -> Shortcut {
        match self {
            Self::View => LOOK,
            Self::Move => MOVE,
            Self::Turn => TURN,
            Self::Size => SCALE,
        }
    }

    /// The hover text: what it does, then the key that does it too.
    pub fn tip(self) -> String {
        self.shortcut().tip(self.hint())
    }
}

/// One key press that stands for a button, named the way a person would write
/// it so the tooltip and the handler cannot drift apart.
#[derive(Clone, Copy)]
pub struct Shortcut {
    name: &'static str,
    key: egui::Key,
    with_command: bool,
}

impl Shortcut {
    /// Did this key go down in this frame?
    pub fn pressed(self, i: &egui::InputState) -> bool {
        i.key_pressed(self.key) && i.modifiers.command == self.with_command
    }

    /// `what it does  ·  key`.
    pub fn tip(self, what: &str) -> String {
        format!("{what}  ·  {}", self.name())
    }

    pub fn name(self) -> &'static str {
        self.name
    }
}

const LOOK: Shortcut = Shortcut {
    name: "W",
    key: egui::Key::W,
    with_command: false,
};
const MOVE: Shortcut = Shortcut {
    name: "G",
    key: egui::Key::G,
    with_command: false,
};
const TURN: Shortcut = Shortcut {
    name: "R",
    key: egui::Key::R,
    with_command: false,
};
const SCALE: Shortcut = Shortcut {
    name: "S",
    key: egui::Key::S,
    with_command: false,
};
const OPEN: Shortcut = Shortcut {
    name: "Ctrl+O",
    key: egui::Key::O,
    with_command: true,
};
const DUPLICATE: Shortcut = Shortcut {
    name: "Ctrl+D",
    key: egui::Key::D,
    with_command: true,
};
const SELECT_ALL: Shortcut = Shortcut {
    name: "Ctrl+A",
    key: egui::Key::A,
    with_command: true,
};
const FIT: Shortcut = Shortcut {
    name: "F",
    key: egui::Key::F,
    with_command: false,
};
const VALUES: Shortcut = Shortcut {
    name: "V",
    key: egui::Key::V,
    with_command: false,
};
const REMOVE: Shortcut = Shortcut {
    name: "Del",
    key: egui::Key::Delete,
    with_command: false,
};

/// A handle being dragged: which one, and where every picked piece was when it
/// was grabbed, so the whole travel applies to the frozen start.
struct Grab {
    handle: gizmo::Handle,
    /// Frozen world-space centre shown by the gizmo at the start of the drag.
    pivot: Vec3,
    base: Vec<(usize, Transform)>,
}

/// Keys pressed this frame, read once so the handlers stay a plain list.
struct Pressed {
    open: bool,
    open_project: bool,
    save_project: bool,
    save_project_as: bool,
    undo: bool,
    redo: bool,
    fit: bool,
    values: bool,
    duplicate: bool,
    quit: bool,
    everything: bool,
    nothing: bool,
    remove: bool,
    tool: Option<Tool>,
}

#[derive(Clone)]
pub struct ModelEntry {
    pub mesh: Arc<Mesh>,
    pub transform: Transform,
    /// Where the piece lands once `transform` is applied — the box the last
    /// `refresh_world` put into `world`, and what the panel, the gizmo and the
    /// camera all ask for. Kept because working it out means walking every
    /// vertex: cheap once, ruinous sixty times a second with a full plate.
    placed: std::cell::RefCell<Option<(Transform, (Vec3, Vec3))>>,
    /// The transform and size `world` was last built from for this piece.
    world_for: Option<(Transform, usize, usize)>,
    /// The piece's own triangle tree, in its untransformed space. Built on the
    /// first click and kept across moves, turns and scales, because the tree
    /// does not care where the piece is.
    pick: std::cell::RefCell<Option<Arc<Bvh>>>,
}

impl ModelEntry {
    pub fn new(mesh: Mesh, transform: Transform) -> Self {
        Self::from_shared(Arc::new(mesh), transform)
    }

    pub fn from_shared(mesh: Arc<Mesh>, transform: Transform) -> Self {
        Self {
            mesh,
            transform,
            placed: Default::default(),
            world_for: None,
            pick: Default::default(),
        }
    }

    /// The box the piece fills on the plate, worked out the same way whether
    /// the caller just moved it or has not touched it in ten frames.
    pub fn bounds(&self) -> (Vec3, Vec3) {
        if let Some((for_transform, box_)) = *self.placed.borrow() {
            if for_transform == self.transform {
                return box_;
            }
        }
        let box_ = self.mesh.transformed(&self.transform).bounds();
        *self.placed.borrow_mut() = Some((self.transform, box_));
        box_
    }

    /// The piece's tree, built once and reused until the mesh itself changes.
    fn pick_tree(&self) -> Arc<Bvh> {
        let mut slot = self.pick.borrow_mut();
        slot.get_or_insert_with(|| {
            Arc::new(Bvh::from_meshes(std::slice::from_ref(self.mesh.as_ref())))
        })
        .clone()
    }
}

/// Walking the layers like a flipbook: what the play button needs to know.
struct Playback {
    playing: bool,
    /// Playback rate, in pill labels: every step up the ladder runs four times
    /// faster than the one before it, whatever the label says.
    speed: f32,
    /// Start over at the last layer instead of coming to rest there.
    looping: bool,
    /// How much of the current layer's time is left before the next one.
    left: f32,
}

/// Seconds a layer stays up at the film's base pace: slow enough to read the
/// picture, quick enough that a whole plate plays in well under a minute.
const BASE_PER_LAYER: f32 = 0.12;

/// The speeds the transport offers, slowest first — the pills' labels.
const SPEEDS: [f32; 4] = [0.5, 1.0, 2.0, 4.0];

/// What each pill really does to the base pace, in the same order: every step
/// up the ladder quadruples the film speed, so the top pill is 128 times the
/// base and sweeps a thousand layers in about a second.
const REAL_SPEEDS: [f32; 4] = [2.0, 8.0, 32.0, 128.0];

impl Playback {
    fn per_layer(&self) -> f32 {
        // The labels are a ladder, not a promise: each pill runs four times
        // the pace of the one before it, whatever the number on it says.
        let slot = SPEEDS
            .iter()
            .position(|s| (s - self.speed).abs() < 1e-3)
            .unwrap_or(1);
        (BASE_PER_LAYER / REAL_SPEEDS[slot]).max(0.0005)
    }

    /// One layer forward: the last layer either starts the plate over or brings
    /// the transport to rest, depending on the loop switch.
    fn step(&self, cur: usize, n: usize) -> (usize, bool) {
        if cur + 1 < n {
            (cur + 1, true)
        } else if self.looping {
            (0, true)
        } else {
            (cur, false)
        }
    }
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            playing: false,
            speed: 1.0,
            looping: true,
            left: 0.0,
        }
    }
}

struct ExportState {
    dir: String,
    stem: String,
    /// `None` uses the printer's native format; alternatives are still limited
    /// to the formats declared compatible by that printer profile.
    format: Option<config::JobFormat>,
    also_masks: bool,
    rx: Option<Receiver<export::Msg>>,
    /// Set to stop the writer; shared with the worker thread.
    cancel: Option<Arc<AtomicBool>>,
    progress: f32,
    note: String,
    result: String,
}

fn picked_fingerprint(picked: &[usize]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &piece in picked {
        hash = (hash ^ piece as u64).wrapping_mul(0x100_0000_01b3);
    }
    hash ^ (picked.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// What a drawn plate depends on. Two pictures with the same key are the same
/// picture, so the texture is kept instead of being made again.
#[derive(PartialEq)]
struct PictureKey {
    size: (f32, f32),
    pixels: [u32; 2],
    cam: Camera,
    mode: ViewMode,
    /// Whether the 3D picture is cut at the current layer.
    cross_section: bool,
    layer: usize,
    /// Which pieces are picked, so the tint is redrawn when that changes.
    picked: u64,
    /// The pieces as they stand in world space.
    world: u64,
    /// The slice, which also stands for the supports in it.
    cut: u64,
    debug: bool,
}

struct Picture {
    key: PictureKey,
    tex: egui::TextureId,
}

pub struct App {
    cam: Camera,
    models: Vec<ModelEntry>,
    world: Vec<Mesh>,
    /// Which pieces are picked, and which one the cards and handles follow.
    selection: Selection,
    /// What a press and a drag mean in the view; the pointer's own state.
    input: input::Input,
    /// The handles and the pieces as they stood when one was taken hold of.
    grab: Option<Grab>,
    /// The box the pointer is pulling out, while it is being pulled.
    marquee: Option<egui::Rect>,
    printers: Vec<PrinterProfile>,
    printer_idx: usize,
    settings: PrintSettings,
    /// The structured supports: tips, branches, trunks, feet, braces, plates.
    support: SupportModel,
    /// The drawn shape of those supports.
    support_mesh: Mesh,
    /// Generation running on a worker thread, if any.
    support_job: Option<supports::Job>,
    /// What the last run reported, shown under the panel.
    support_note: String,
    /// Red overhang faces and island markers in the view.
    show_debug: bool,
    slice: Option<SliceResult>,
    /// A slice running on a worker thread, so the window can keep painting.
    slice_job: Option<Receiver<SliceResult>>,
    /// The plate revision that slice run was asked for.
    slice_job_for: Option<u64>,
    slice_gen: u64,
    mode: ViewMode,
    tab: Tab,
    tool: Tool,
    /// Whether the floating numbers window is shown.
    show_values: bool,
    /// On-demand alignment and distribution tools.
    show_align: bool,
    layout_gap: f32,
    /// Where the plate view was last laid out, so a floating card can sit on it
    /// rather than on a guessed offset from the window edge.
    view_rect: Option<egui::Rect>,
    current_layer: usize,
    status: String,
    /// The desktop's file chooser; answers arrive on a background thread.
    picker: dialog::Picker,
    export: ExportState,
    /// Shared after-state history and project file I/O.
    history: Option<project::History>,
    project_job: Option<Receiver<Result<project::IoResult, String>>>,
    project_open_generation: Option<u64>,
    change_serial: u64,
    /// The change serial the open project file holds; equal to `change_serial`
    /// means nothing is waiting to be written.
    saved_serial: u64,
    /// The serial the save in flight was taken at.
    save_serial: u64,
    /// The close button was pressed while changes were unwritten.
    quit_prompt: bool,
    /// A save is in flight that closes the window when it lands.
    quit_after_save: bool,
    /// A save landed and the window should close this frame.
    quit_now: bool,
    /// A close this app asked for is on its way, so the next close request has
    /// to be let through rather than answered with the quit question again.
    closing: bool,
    /// The copy question is up, and how many copies it is set to make.
    copy_prompt: bool,
    copies: usize,
    /// The mirror question is up, and which axis it is set to flip across.
    mirror_prompt: bool,
    mirror_axis: usize,
    /// Whether closing the window asks about unwritten changes. A window that
    /// exists to be photographed closes without a word.
    prompt_on_close: bool,
    /// The models opened most recently, newest first.
    recent_models: Recent,
    /// The projects opened or saved most recently, newest first.
    recent_projects: Recent,
    /// Named supports-and-export bundles kept across projects.
    presets: Presets,
    /// Which preset the panels hold; `None` is the built-in Default.
    config_active: Option<String>,
    /// The configuration question that is up, if any.
    config_prompt: Option<ConfigPrompt>,
    project_path: Option<PathBuf>,
    /// The picture the plate view was last drawn as, and what it was drawn
    /// from. A heavy plate takes tens of milliseconds to rasterise, and the
    /// camera only moves when the pointer says so: everything else on top of
    /// the picture is drawn per frame and costs nothing.
    picture: Option<Picture>,
    gpu: Option<gpu_render::GpuRenderer>,
    logo: Option<(u32, egui::TextureHandle)>,
    /// Bumped whenever the pieces were rebuilt in world space.
    world_gen: u64,
    layer_tex: Option<egui::TextureHandle>,
    layer_tex_key: Option<(u64, usize, usize)>,
    /// Playback of the layer picture, in the slice step.
    playback: Playback,
    /// Whether editing one scale axis applies the same value to all three.
    uniform_scale: bool,
    /// Whether a turn dragged with a ring lands on whole steps, and how big.
    snap: bool,
    snap_deg: f32,
    show_help: bool,
    /// Bumped by every change to what is on the plate.
    revision: u64,
    /// Bumped only when model or printer geometry changes.
    geometry_revision: u64,
    /// The revision the supports on screen were grown for; `None` until a run
    /// has come back. Empty supports belong to every plate, so clearing them
    /// sets this to the current revision.
    supports_for: Option<u64>,
    /// The revision of the plate the slice on screen describes. A slice covers
    /// the supports as well as the models, so it is only as fresh as the
    /// supports it was made with.
    slice_for: Option<u64>,
    /// The revision a worker run was asked for, while it is still working.
    pending: Option<u64>,
    screenshot: Option<PathBuf>,
    frame_no: u64,
    shot_sent: bool,
}

/// What the command line asked for: the window's opening state in one place,
/// so the sequence below is not a row of loose booleans.
#[derive(Default, Clone)]
pub struct Launch {
    /// Draw a few frames, save a PNG and exit.
    pub screenshot: Option<PathBuf>,
    /// Files and folders to open on the plate.
    pub open: Vec<PathBuf>,
    /// Start in the sliced-layer view.
    pub preview: bool,
    /// Start with the sample scene instead of an empty plate.
    pub demo: bool,
}

impl App {
    pub fn new(launch: Launch) -> Self {
        let recents = startup_recents();
        let Launch {
            screenshot,
            open,
            preview,
            demo,
        } = launch;
        // A picture must not be taken of a half-grown plate.
        let wait_for_runs = screenshot.is_some();
        let mut app = Self {
            cam: Camera::default(),
            models: Vec::new(),
            world: Vec::new(),
            selection: Selection::none(),
            input: input::Input::default(),
            grab: None,
            marquee: None,
            printers: config::default_printers(),
            printer_idx: 0,
            settings: PrintSettings::default(),
            support: SupportModel::default(),
            support_mesh: Mesh::default(),
            support_job: None,
            support_note: String::new(),
            show_debug: false,
            slice: None,
            slice_job: None,
            slice_job_for: None,
            slice_gen: 0,
            mode: ViewMode::Solid,
            tab: Tab::Prepare,
            tool: Tool::View,
            show_values: true,
            show_align: false,
            layout_gap: 6.0,
            view_rect: None,
            current_layer: 0,
            status: "Right-drag to orbit · middle-drag to pan · scroll to zoom".into(),
            picker: dialog::Picker::new(),
            export: ExportState {
                dir: default_export_dir(),
                stem: "job".into(),
                format: None,
                also_masks: false,
                rx: None,
                cancel: None,
                progress: 0.0,
                note: String::new(),
                result: String::new(),
            },
            history: None,
            project_job: None,
            project_open_generation: None,
            change_serial: 0,
            saved_serial: 0,
            save_serial: 0,
            quit_prompt: false,
            quit_after_save: false,
            quit_now: false,
            closing: false,
            copy_prompt: false,
            copies: 1,
            mirror_prompt: false,
            mirror_axis: 0,
            prompt_on_close: !wait_for_runs,
            recent_models: recents.0,
            recent_projects: recents.1,
            presets: startup_presets(),
            config_active: None,
            config_prompt: None,
            project_path: None,
            picture: None,
            gpu: None,
            logo: None,
            world_gen: 0,
            layer_tex: None,
            layer_tex_key: None,
            playback: Playback::default(),
            uniform_scale: true,
            snap: true,
            snap_deg: 5.0,
            show_help: false,
            revision: 1,
            geometry_revision: 1,
            supports_for: None,
            slice_for: None,
            pending: None,
            screenshot,
            frame_no: 0,
            shot_sent: false,
        };

        // a folder on the command line means "everything printable in here"
        let mut wanted: Vec<PathBuf> = Vec::new();
        for path in &open {
            if path.is_dir() {
                let mut found = folder_models(path);
                found.sort();
                wanted.append(&mut found);
            } else {
                wanted.push(path.clone());
            }
        }
        for path in &wanted {
            app.load_path(path);
        }
        if demo {
            app.add_sample_scene();
        }
        // A window that is only going to be photographed has to show a finished
        // plate, so those two paths take the run up front. Every other start
        // opens on the bare plate: supports are grown by pressing Generate Supports, and
        // never because a file was opened.
        if wait_for_runs {
            app.start_supports_and_wait();
        } else if preview {
            // Preview wants the same finished plate, but a window that hangs
            // for seconds on a heavy file is worse than one that fills in.
            app.start_supports();
        } else {
            app.slice_now();
        }
        app.fit_view();
        if preview {
            app.mode = ViewMode::Sliced;
            app.tab = Tab::Slice;
            let n = app.slice.as_ref().map(|s| s.layers.len()).unwrap_or(0);
            app.current_layer = (n / 3).min(n.saturating_sub(1));
        }
        app.saved_serial = app.change_serial;
        app.history = Some(project::History::new(app.project()));
        app
    }

    /// Open on a particular tab (from `--tab`).
    pub fn start_on_tab(&mut self, name: &str) {
        if let Some(tab) = Tab::from_name(name) {
            self.open_step(tab);
        }
    }

    /// Start with a tool already chosen, for `--tool`.
    pub fn start_with_tool(&mut self, name: &str) {
        if let Some(tool) = Tool::from_name(name) {
            self.tool = tool;
        }
    }

    pub fn add_sample_scene(&mut self) {
        // Two sample pieces so a fresh window has something to look at.
        let mut pawn = mesh::sample_pawn();
        pawn.translate(Vec3::new(-30.0, -6.0, 0.0));
        let mut block = mesh::sample_block();
        block.translate(Vec3::new(26.0, 16.0, 0.0));
        self.models.push(ModelEntry::new(
            pawn,
            Transform {
                scale: Vec3::new(2.5, 2.5, 2.5),
                ..Default::default()
            },
        ));
        self.models.push(ModelEntry::new(
            block,
            Transform {
                scale: Vec3::new(2.0, 2.0, 2.0),
                ..Default::default()
            },
        ));
        self.selection = Selection::single(0);
        self.refresh_world();
    }

    pub fn apply_theme(ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        let mut v = egui::Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = egui::Color32::from_rgb(26, 29, 36);
        v.extreme_bg_color = egui::Color32::from_rgb(14, 16, 20);
        v.faint_bg_color = egui::Color32::from_rgb(33, 37, 45);
        v.window_rounding = egui::Rounding::same(12.0);
        v.menu_rounding = egui::Rounding::same(10.0);
        v.window_stroke = egui::Stroke::new(1.0_f32, CARD_BORDER);
        v.widgets.noninteractive.bg_fill = PILL;
        v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, PANEL_BORDER);
        v.widgets.noninteractive.rounding = egui::Rounding::same(8.0);
        v.widgets.inactive.bg_fill = PILL;
        v.widgets.inactive.weak_bg_fill = PILL;
        v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, PILL_BORDER);
        v.widgets.inactive.rounding = egui::Rounding::same(8.0);
        v.widgets.hovered.bg_fill = HOVER;
        v.widgets.hovered.weak_bg_fill = HOVER;
        v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT.linear_multiply(0.55));
        v.widgets.hovered.rounding = egui::Rounding::same(8.0);
        v.widgets.active.bg_fill = ACCENT_BG;
        v.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
        v.widgets.active.rounding = egui::Rounding::same(8.0);
        v.selection.bg_fill = ACCENT_BG;
        v.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT);
        style.visuals = v;
        style.spacing.item_spacing = egui::vec2(8.0, 7.0);
        style.spacing.button_padding = egui::vec2(10.0, 6.0);
        style.spacing.slider_width = 132.0;
        style.spacing.interact_size.y = 26.0;
        style.text_styles.insert(
            egui::TextStyle::Body,
            egui::FontId::new(13.5, egui::FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Button,
            egui::FontId::new(13.0, egui::FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Small,
            egui::FontId::new(11.5, egui::FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::new(18.0, egui::FontFamily::Proportional),
        );
        ctx.set_style(style);
    }

    // ------------------------------------------------------------ model work

    /// A click in the 3D view picks a piece. Picking works with every tool, so
    /// a piece can be chosen before saying what to do with it. Supports are
    /// never placed by hand: they come from one run of the generator.
    fn click_in_view(&mut self, pos: egui::Pos2, w: f32, h: f32, additive: bool) {
        let view = render::View::new(&self.cam, w, h);
        let (from, dir) = view.ray(pos.x, pos.y);
        // Every piece owns a tree in its own space. The ray is moved into that
        // space, so moving or turning a piece never invalidates its tree — the
        // click that used to rebuild a whole-plate BVH now only tests boxes
        // and walks the one or two trees the ray actually enters.
        let mut best: Option<(usize, f32)> = None;
        for (index, entry) in self.models.iter().enumerate() {
            let (min, max) = entry.bounds();
            if !ray_hits_box(from, dir, min, max, 1.0e5) {
                continue;
            }
            let tree = entry.pick_tree();
            let local_from = entry.transform.inverse_apply(from);
            let local_dir = entry.transform.inverse_apply_dir(dir);
            let Some((t, _)) = tree.ray_hit(local_from, local_dir, 1.0e5) else {
                continue;
            };
            let hit = entry.transform.apply(local_from + local_dir * t);
            let distance = (hit - from).length();
            if best.is_none_or(|(_, nearest)| distance < nearest) {
                best = Some((index, distance));
            }
        }
        self.selection.click(best.map(|(index, _)| index), additive);
    }

    fn refresh_world(&mut self) {
        // Only the pieces that changed are rebuilt. A plate of a dozen pieces
        // is a million triangles, and a drag asks for this sixty times a
        // second: re-transforming all of it is what made moving crawl.
        //
        // A piece list that changed length (a delete, a load, an undo) shifts
        // every index past the change, so the slot at index `i` was built from
        // another piece even though that piece's own key still looks fresh.
        // Reusing it leaves the picture showing the piece that was removed and
        // the ones behind it one place off, which makes a click land on a
        // neighbour: everything is rebuilt once instead.
        if self.world.len() != self.models.len() {
            for entry in &mut self.models {
                entry.world_for = None;
            }
        }
        self.world.resize_with(self.models.len(), Mesh::default);
        for (i, entry) in self.models.iter_mut().enumerate() {
            let key = (
                entry.transform,
                entry.mesh.verts.len(),
                entry.mesh.tris.len(),
            );
            if entry.world_for != Some(key) {
                self.world[i] = entry.mesh.transformed(&entry.transform);
                entry.world_for = Some(key);
            }
        }
        self.world_gen = self.world_gen.wrapping_add(1);
        self.selection.prune(self.models.len());
    }

    /// The handles for the picked pieces, when the current tool has them.
    /// They sit on the middle of everything that is picked. Turning spins each
    /// piece about its own centre; scaling still expands about this shared anchor.
    fn gizmo_for(&self) -> Option<gizmo::Gizmo> {
        // Placement tools belong to the prepare step only. On the other steps
        // the view keeps its camera but the handles are not offered.
        if self.tab != Tab::Prepare {
            return None;
        }
        let mode = gizmo::Mode::of_tool(self.tool)?;
        // The handles sit on the average of the picked pieces' centres. This is
        // a convenient place to grab the group, not a pivot for group turning.
        let picked: Vec<Vec3> = self
            .selection
            .pieces()
            .iter()
            .filter_map(|&i| self.models.get(i))
            .map(|entry| {
                entry
                    .transform
                    .apply(layout::bounds_centre(entry.mesh.bounds()))
            })
            .collect();
        let n = picked.len() as f32;
        let anchor = picked.iter().fold(Vec3::ZERO, |sum, p| sum + *p) * (1.0 / n.max(1.0));
        (!picked.is_empty()).then(|| gizmo::Gizmo::new(mode, anchor))
    }

    /// Cancel a gesture before a command changes the selection, model indices,
    /// tool or camera out from under its frozen grab state.
    fn cancel_gesture(&mut self) {
        let changed = self.grab.take().is_some();
        self.input = input::Input::default();
        self.marquee = None;
        if changed {
            self.touched();
        }
    }

    /// Take hold of a handle: remember where everything is now, so the drag can
    /// be applied from here rather than frame by frame.
    fn grab_handles(&mut self, handle: gizmo::Handle) {
        let base: Vec<(usize, Transform)> = self
            .selection
            .pieces()
            .iter()
            .filter_map(|&i| self.models.get(i).map(|m| (i, m.transform)))
            .collect();
        let pivot = base.iter().fold(Vec3::ZERO, |sum, (idx, transform)| {
            let Some(model) = self.models.get(*idx) else {
                return sum;
            };
            sum + transform.apply(layout::bounds_centre(model.mesh.bounds()))
        }) * (1.0 / base.len().max(1) as f32);
        self.grab = Some(Grab {
            handle,
            pivot,
            base,
        });
    }

    /// Apply the whole drag, measured from where the handle was grabbed. The
    /// gizmo has already turned pixels into millimetres, degrees or a factor.
    fn drag_handles(&mut self, change: gizmo::Change) {
        let Some(grab) = &self.grab else { return };
        let axis = grab.handle.axis();
        // A snap makes the ring land on round numbers while it is dragged;
        // typed numbers are exact and never rounded.
        let snap = (self.snap, self.snap_deg.max(0.1));
        let placement_edit = match change {
            gizmo::Change::Move(d) => d.length() > 1e-6,
            gizmo::Change::Turn(deg) => snap_angle(deg, snap.0, snap.1).abs() > 1e-6,
            gizmo::Change::Size(_) => false,
        };
        let shape_edit =
            matches!(change, gizmo::Change::Size(factor) if (factor - 1.0).abs() > 1e-6);
        let edited: Vec<usize> = grab.base.iter().map(|(idx, _)| *idx).collect();
        for &(idx, base) in &grab.base {
            let Some(entry) = self.models.get_mut(idx) else {
                continue;
            };
            let mut t = base;
            let centre = layout::bounds_centre(entry.mesh.bounds());
            let base_centre = base.apply(centre);
            match change {
                gizmo::Change::Move(d) => {
                    if !(d.x.is_finite() && d.y.is_finite() && d.z.is_finite()) {
                        continue;
                    }
                    t.pos = base.pos + d;
                }
                gizmo::Change::Turn(deg) => {
                    let deg = snap_angle(deg, snap.0, snap.1);
                    t.turn_about(axis, deg, centre);
                }
                gizmo::Change::Size(f) => {
                    t.scale_about(f, centre);
                    let factor = Vec3::new(
                        t.scale.x / base.scale.x,
                        t.scale.y / base.scale.y,
                        t.scale.z / base.scale.z,
                    );
                    let offset = base_centre - grab.pivot;
                    let scaled = grab.pivot
                        + Vec3::new(
                            offset.x * factor.x,
                            offset.y * factor.y,
                            offset.z * factor.z,
                        );
                    t.pos = t.pos + (scaled - base_centre);
                }
            }
            entry.transform = t;
            if placement_edit {
                let (min, _) = entry.bounds();
                entry.transform.pos.z -= min.z;
            }
        }
        // the picture has to follow the hand, not wait for the support rebuild
        self.refresh_world();
        if placement_edit {
            self.remove_supports_for(&edited);
        } else if shape_edit {
            self.cancel_support_run();
        }
    }

    /// Add the same rotation to every picked piece, holding each piece's own
    /// centre still. Numeric edits use the primary piece's fields as the delta
    /// reference, just like a gizmo drag.
    fn turn_selected_by(&mut self, delta: Vec3) {
        if ![delta.x, delta.y, delta.z].iter().all(|v| v.is_finite()) {
            return;
        }
        for idx in self.selection.pieces().to_vec() {
            let Some(entry) = self.models.get_mut(idx) else {
                continue;
            };
            let centre = layout::bounds_centre(entry.mesh.bounds());
            for (axis, degrees) in [delta.x, delta.y, delta.z].into_iter().enumerate() {
                if degrees != 0.0 {
                    entry.transform.turn_about(axis, degrees, centre);
                }
            }
        }
    }

    /// Everything whose picture falls inside the box the pointer pulled out.
    fn select_in(&mut self, area: egui::Rect, view: &render::View, additive: bool) {
        let mut hits = Vec::new();
        for (i, m) in self.models.iter().enumerate() {
            let Some(b) = view.screen_bounds(&m.mesh, &m.transform) else {
                continue;
            };
            if area.intersects(b) {
                hits.push(i);
            }
        }
        self.selection.covered(&hits, additive);
        self.status = if hits.is_empty() {
            "Nothing in the box.".into()
        } else {
            format!("{} picked.", self.selection.len())
        };
    }

    /// Put one copy of each picked piece beside it, with room for its supports.
    fn duplicate_selected(&mut self) {
        self.copy_selected(1, None);
    }

    /// The same, as many times as the copy question asks for.
    fn duplicate_selected_many(&mut self, copies: usize) {
        self.copy_selected(copies, None);
    }

    /// One copy of each picked piece, turned inside out across `axis`: a
    /// left-hand part leaves a right-hand one beside it.
    fn mirror_copy_selected(&mut self, axis: usize) {
        self.copy_selected(1, Some(axis.min(2)));
    }

    /// Copies of the picked pieces, laid out beside their originals: to the
    /// right, wrapping into a new row when the plate runs out. A copy is
    /// flipped across `mirror`'s axis first when one is given.
    fn copy_selected(&mut self, copies: usize, mirror: Option<usize>) {
        self.cancel_gesture();
        let picked: Vec<usize> = self
            .selection
            .pieces()
            .iter()
            .copied()
            .filter(|&i| i < self.models.len())
            .collect();
        if picked.is_empty() {
            return;
        }
        let copies = copies.max(1);
        let build = self.printers[self.printer_idx].build;
        let gap = 6.0;
        let mut placed = Vec::new();
        for idx in picked {
            let entry = &self.models[idx];
            let (min, max) = entry.bounds();
            let size = max - min;
            let origin = entry.transform.pos;
            // How many copies fit between this piece and the right-hand edge
            // of the plate; the rest wrap into rows behind it.
            let step_x = size.x + gap;
            let room = (build[0] * 0.5 - max.x).max(0.0);
            let per_row = ((room / step_x).floor() as usize + 1).max(1);
            for k in 1..=copies {
                let (col, row) = (k % per_row, k / per_row);
                let mut copy = entry.clone();
                if let Some(axis) = mirror {
                    // Flip before placing: a mirror about the piece's own
                    // centre leaves it where it was, then the copy is moved.
                    let centre = layout::bounds_centre(copy.mesh.bounds());
                    copy.transform.mirror_about(axis, centre);
                }
                copy.transform.pos =
                    origin + Vec3::new(step_x * col as f32, (size.y + gap) * row as f32, 0.0);
                let name = if mirror.is_some() {
                    format!("{} mirrored", copy.mesh.name)
                } else if copies == 1 {
                    format!("{} copy", copy.mesh.name)
                } else {
                    format!("{} copy {}", copy.mesh.name, k)
                };
                Arc::make_mut(&mut copy.mesh).name = name;
                placed.push(copy);
            }
        }
        let count = placed.len();
        let first = self.models.len();
        self.models.extend(placed);
        self.selection.only(first..first + count);
        self.finish_model_edit(&(first..first + count).collect::<Vec<_>>(), true);
        self.status = match mirror {
            Some(axis) => format!(
                "Mirrored {count} {} across {} beside the original.",
                piece_word(count),
                ["X", "Y", "Z"][axis]
            ),
            None => format!("Copied {count} {}.", piece_word(count)),
        };
    }

    /// Flip the picked pieces across one of their own axes, about each piece's
    /// own centre so they do not slide across the plate.
    fn mirror_selected(&mut self, axis: usize) {
        self.cancel_gesture();
        let picked = self.selection.pieces().to_vec();
        if picked.is_empty() {
            return;
        }
        for idx in picked.iter().copied() {
            let Some(entry) = self.models.get_mut(idx) else {
                continue;
            };
            let centre = layout::bounds_centre(entry.mesh.bounds());
            entry.transform.mirror_about(axis, centre);
        }
        self.finish_model_edit(&picked, true);
        self.status = format!("Mirrored across {}.", ["X", "Y", "Z"][axis]);
    }

    fn delete_selected(&mut self) {
        self.cancel_gesture();
        if self.selection.is_empty() {
            return;
        }
        let doomed: std::collections::BTreeSet<usize> =
            self.selection.pieces().iter().copied().collect();
        let mut map = vec![None; self.models.len()];
        let mut kept = Vec::with_capacity(self.models.len());
        for (i, m) in std::mem::take(&mut self.models).into_iter().enumerate() {
            if doomed.contains(&i) {
                continue;
            }
            map[i] = Some(kept.len());
            kept.push(m);
        }
        self.models = kept;
        self.selection.remap(&map);
        self.refresh_world();
        self.remap_supports(&map);
        self.touched();
        self.status = format!("Removed {} {}.", doomed.len(), piece_word(doomed.len()));
    }

    /// Keep every piece at the height the panel asks for: the lowest point of
    /// the whole plate sits exactly `height from platform` above z = 0.
    /// Moving the pieces here (rather than an invisible copy) is what makes
    /// the slider do something you can see.
    /// Hold every piece at the gap the supports start from. A piece that
    /// already floats higher is left alone: it was put there on purpose.
    fn apply_gap(&mut self) -> bool {
        self.cancel_gesture();
        if !self.settings.supports.enabled || self.models.is_empty() {
            return false;
        }
        let gap = self.settings.supports.height_from_platform;
        let mut lifted = false;
        for m in self.models.iter_mut() {
            let (min, _) = m.bounds();
            let dz = supports::gap_rise(min.z, gap);
            if dz > 1e-4 {
                m.transform.pos.z += dz;
                lifted = true;
            }
        }
        lifted
    }

    /// Capture every user-owned project input. Arc keeps the large mesh arrays
    /// shared between the live plate, history and a background save.
    fn project(&self) -> project::Project {
        project::Project {
            printers: self.printers.clone(),
            printer_idx: self.printer_idx,
            settings: self.settings.clone(),
            models: self
                .models
                .iter()
                .map(|entry| project::ProjectModel {
                    mesh: entry.mesh.clone(),
                    transform: entry.transform,
                })
                .collect(),
            selection: self.selection.pieces().to_vec(),
            export_dir: self.export.dir.clone(),
            export_stem: self.export.stem.clone(),
            export_format: self.export.format,
            export_masks: self.export.also_masks,
            layout_gap: self.layout_gap,
            snap: self.snap,
            snap_deg: self.snap_deg,
        }
    }

    /// Restore project inputs without recording a new edit. Derived support
    /// geometry is preserved for undo and marked stale; a file open starts
    /// from the saved source models and a fresh bare-plate slice.
    fn restore_project(&mut self, saved: project::Project, opening: bool) {
        self.cancel_gesture();
        if let Some(cancel) = self.export.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.export.rx = None;
        let _ = self.support_job.take();
        self.pending = None;

        // History shares each model's mesh Arc. Use that identity to carry
        // surviving support ownership across deletion undo/redo index changes.
        let support_map: Vec<Option<usize>> = self
            .models
            .iter()
            .map(|current| {
                saved
                    .models
                    .iter()
                    .position(|candidate| Arc::ptr_eq(&current.mesh, &candidate.mesh))
            })
            .collect();

        self.printers = saved.printers;
        let selected = saved.printer_idx.min(self.printers.len().saturating_sub(1));
        // A project saved before only HALOT-X1 was enabled may still point at
        // a coming-soon profile. Fall back to the first supported one.
        self.printer_idx = self
            .printers
            .get(selected)
            .filter(|printer| printer.is_supported())
            .map(|_| selected)
            .or_else(|| self.printers.iter().position(PrinterProfile::is_supported))
            .unwrap_or(selected);
        self.settings = saved.settings;
        self.models = saved
            .models
            .into_iter()
            .map(|model| ModelEntry::from_shared(model.mesh, model.transform))
            .collect();
        self.selection = Selection::none();
        self.selection.only(
            saved
                .selection
                .into_iter()
                .filter(|&i| i < self.models.len()),
        );
        self.export.dir = saved.export_dir;
        self.export.stem = saved.export_stem;
        self.export.format = saved.export_format;
        // Printer exports contain only the native job file.  Keep the legacy
        // project field readable, but do not recreate diagnostic mask output.
        self.export.also_masks = false;
        self.export.progress = 0.0;
        self.export.note.clear();
        self.export.result.clear();
        self.layout_gap = saved.layout_gap;
        self.snap = saved.snap;
        self.snap_deg = saved.snap_deg;
        self.playback.playing = false;
        self.current_layer = 0;

        if opening {
            self.support.clear();
            self.support_mesh = Mesh::default();
            self.supports_for = None;
            self.support_note = if self.settings.supports.enabled && !self.models.is_empty() {
                "Supports are not stored in projects — click Generate Supports to rebuild them."
                    .into()
            } else {
                "Supports are off for this project.".into()
            };
        }
        self.refresh_world();
        if !opening {
            self.remap_supports(&support_map);
        }
        self.revision = self.revision.wrapping_add(1);
        self.geometry_revision = self.geometry_revision.wrapping_add(1);
        self.change_serial = self.change_serial.wrapping_add(1);
        self.slice_now();
        self.picture = None;
        self.layer_tex = None;
        self.layer_tex_key = None;
        if opening {
            self.fit_view();
        }
    }

    fn flush_history(&mut self) {
        let current = self.project();
        if let Some(history) = &mut self.history {
            history.flush(current);
        }
    }

    fn history_tick(&mut self) {
        let current = self.project();
        if let Some(history) = &mut self.history {
            history.tick(&current);
        }
    }

    fn can_undo(&self) -> bool {
        self.grab.is_some()
            || self
                .history
                .as_ref()
                .is_some_and(project::History::can_undo)
    }

    fn can_redo(&self) -> bool {
        self.history
            .as_ref()
            .is_some_and(project::History::can_redo)
    }

    fn undo(&mut self) {
        self.cancel_gesture();
        let current = self.project();
        let restored = self
            .history
            .as_mut()
            .and_then(|history| history.undo(&current));
        if let Some(saved) = restored {
            self.restore_project(saved, false);
            self.status = "Undid the last project change.".into();
        }
    }

    fn redo(&mut self) {
        self.cancel_gesture();
        let current = self.project();
        let restored = self
            .history
            .as_mut()
            .and_then(|history| history.redo(&current));
        if let Some(saved) = restored {
            self.restore_project(saved, false);
            self.status = "Redid the project change.".into();
        }
    }

    fn save_project(&mut self) {
        if let Some(path) = self.project_path.clone() {
            self.start_project_save(path);
        } else {
            self.picker.save_project(None);
        }
    }

    fn save_project_as(&mut self) {
        self.picker.save_project(self.project_path.clone());
    }

    fn open_project(&mut self) {
        self.picker.open_project();
    }

    /// The files opened last, newest first. A project opens like the File
    /// menu's own open; a model joins the plate the way a dropped file does.
    fn recent_menu(&mut self, ui: &mut egui::Ui, kind: RecentKind) {
        let (list, empty_note) = match kind {
            RecentKind::Model => (&self.recent_models, "No model opened yet"),
            RecentKind::Project => (&self.recent_projects, "No project opened yet"),
        };
        if list.is_empty() {
            ui.add_enabled(false, egui::Button::new(empty_note));
            return;
        }
        let entries = list.paths().to_vec();
        let mut chosen = None;
        for path in &entries {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("(unnamed)");
            if ui
                .button(name)
                .on_hover_text(path.display().to_string())
                .clicked()
            {
                chosen = Some(path.clone());
            }
        }
        if let Some(path) = chosen {
            ui.close_menu();
            self.open_recent(&path, kind);
        }
    }

    /// Open one row of a recent list. Each list only ever holds its own kind,
    /// so the menu that offered the file already knows what it is.
    fn open_recent(&mut self, path: &Path, kind: RecentKind) {
        if !path.exists() {
            match kind {
                RecentKind::Model => self.recent_models.forget(path),
                RecentKind::Project => self.recent_projects.forget(path),
            }
            self.status = format!("{} is no longer on disk.", path.display());
            return;
        }
        match kind {
            RecentKind::Project => self.start_project_open(path.to_path_buf()),
            RecentKind::Model => self.load_path(path),
        }
    }

    /// Is the plate different from the project file it was last written to?
    /// The Configuration menu: the built-in Default, the named rows, and the
    /// save item that is only worth clicking when something has changed.
    fn config_menu(&mut self, ui: &mut egui::Ui) {
        let active = self.config_active.clone();
        // A circled check marks the row the panels answer to; the rest wear
        // a ring. Both come from the installed icon font — the dot glyph
        // of that weight is a hairline speck — so no machine ever has to
        // show a tofu box for them.
        let default_label = format!(
            "{} Default",
            if active.is_none() {
                icons::CHECK_CIRCLE
            } else {
                icons::CIRCLE
            }
        );
        let default_colour = if active.is_none() { ACCENT } else { TEXT };
        let mut chosen: Option<Option<String>> = None;
        let mut kill: Option<String> = None;
        // Rows that size themselves to the menu would grow it a hair a frame,
        // so the popup is pinned and every row is a fixed fit inside it.
        ui.set_min_width(230.0);
        ui.set_max_width(230.0);
        if ui
            .add(egui::Button::new(
                egui::RichText::new(default_label).color(default_colour),
            ))
            .clicked()
        {
            chosen = Some(None);
        }
        if !self.presets.is_empty() {
            ui.separator();
            for name in self.presets.names() {
                let is_active = active.as_deref() == Some(name.as_str());
                ui.horizontal(|ui| {
                    let mut shown = name.clone();
                    if shown.chars().count() > 28 {
                        shown = shown.chars().take(27).collect::<String>() + "…";
                    }
                    // The name hugs the left edge and the × rides the right
                    // one, so the labels line up like a list whatever a name
                    // weighs; the hover carries the full name and a one-line
                    // summary of it.
                    let marker = if is_active {
                        icons::CHECK_CIRCLE
                    } else {
                        icons::CIRCLE
                    };
                    let colour = if is_active { ACCENT } else { TEXT };
                    let row = ui.add(egui::Button::new(
                        egui::RichText::new(format!("{marker} {shown}")).color(colour),
                    ));
                    let row = match self.presets.find(&name) {
                        Some(preset) => row.on_hover_text(preset.summary()),
                        None => row,
                    };
                    if row.clicked() {
                        chosen = Some(Some(name.clone()));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let x = ui
                            .add_sized(
                                [26.0, 26.0],
                                egui::Button::new(egui::RichText::new("×").size(15.0).color(MUTED))
                                    .fill(egui::Color32::TRANSPARENT),
                            )
                            .on_hover_text(format!("Remove {name}"));
                        if x.clicked() {
                            kill = Some(name.clone());
                        }
                    });
                });
            }
        }
        ui.separator();
        let dirty = !self.config_diffs().is_empty();
        let save = ui.add_enabled(dirty, egui::Button::new("Save current configuration"));
        let save = if !dirty {
            save.on_hover_text(format!("Nothing has changed in {}.", self.config_name()))
        } else {
            save
        };
        if save.clicked() {
            self.config_prompt = Some(ConfigPrompt::SaveName {
                draft: String::new(),
                after: None,
            });
        }
        if let Some(name) = kill {
            ui.close_menu();
            self.config_prompt = Some(ConfigPrompt::Remove { name });
        } else if let Some(target) = chosen {
            ui.close_menu();
            self.switch_config(target);
        }
    }

    /// The values a preset would hold for the panels as they are now.
    fn config_values(&self) -> ConfigPreset {
        ConfigPreset {
            name: String::new(),
            print: self.settings.clone(),
            format: self.export.format,
            also_masks: self.export.also_masks,
        }
    }

    /// The values the active row stands for: a named preset's, or Default's.
    fn config_reference(&self) -> ConfigPreset {
        match &self.config_active {
            Some(name) => self
                .presets
                .find(name)
                .cloned()
                .unwrap_or_else(|| self.config_values()),
            None => {
                let mut values = self.config_values();
                values.print = PrintSettings::default();
                values.format = None;
                values.also_masks = false;
                values
            }
        }
    }

    /// "Default" or the preset's name, for sentences.
    fn config_name(&self) -> String {
        self.config_active
            .clone()
            .unwrap_or_else(|| "Default".into())
    }

    /// What the panels hold that the active row does not, in the panels' own
    /// words. An empty list means nothing has changed.
    fn config_diffs(&self) -> Vec<String> {
        let was = self.config_reference();
        let now = self.config_values();
        let mut out = Vec::new();
        let num = |out: &mut Vec<String>, label: &str, unit: &str, a: f32, b: f32, prec: usize| {
            if (a - b).abs() > 1e-4 {
                out.push(format!("{label} {a:.prec$} → {b:.prec$}{unit}"));
            }
        };
        let on_off = |out: &mut Vec<String>, label: &str, a: bool, b: bool| {
            if a != b {
                out.push(format!("{label} {} → {}", pick(a), pick(b)));
            }
        };
        fn pick(on: bool) -> &'static str {
            if on {
                "on"
            } else {
                "off"
            }
        }
        num(
            &mut out,
            "Layer height",
            " mm",
            was.print.layer_height,
            now.print.layer_height,
            3,
        );
        num(
            &mut out,
            "Initial exposure",
            " s",
            was.print.bottom_exposure,
            now.print.bottom_exposure,
            1,
        );
        num(
            &mut out,
            "Exposure time",
            " s",
            was.print.exposure,
            now.print.exposure,
            1,
        );
        if was.print.bottom_layers != now.print.bottom_layers {
            out.push(format!(
                "Bottom exposure layers {} → {}",
                was.print.bottom_layers, now.print.bottom_layers
            ));
        }
        num(
            &mut out,
            "Rising height",
            " mm",
            was.print.rising_height,
            now.print.rising_height,
            1,
        );
        num(
            &mut out,
            "Motor speed",
            " mm/min",
            was.print.motor_speed,
            now.print.motor_speed,
            0,
        );
        num(
            &mut out,
            "Light-off delay",
            " s",
            was.print.light_off_delay,
            now.print.light_off_delay,
            1,
        );
        let (a, b) = (&was.print.supports, &now.print.supports);
        on_off(&mut out, "Grow supports", a.enabled, b.enabled);
        if a.preset != b.preset {
            out.push(format!(
                "Strut sizes {} → {}",
                a.preset.label(),
                b.preset.label()
            ));
        }
        num(
            &mut out,
            "Height from platform",
            " mm",
            a.height_from_platform,
            b.height_from_platform,
            1,
        );
        num(
            &mut out,
            "Tip spacing",
            " mm",
            a.touch_tip_distance,
            b.touch_tip_distance,
            1,
        );
        num(
            &mut out,
            "Overhang angle",
            "°",
            a.overhang_angle_deg,
            b.overhang_angle_deg,
            0,
        );
        on_off(
            &mut out,
            "Only steep overhangs",
            a.overhangs_only,
            b.overhangs_only,
        );
        if a.tip.shape != b.tip.shape {
            out.push(format!(
                "Tip shape {} → {}",
                match a.tip.shape {
                    supports::TipShape::Cone => "cone",
                    supports::TipShape::Cylinder => "cylinder",
                },
                match b.tip.shape {
                    supports::TipShape::Cone => "cone",
                    supports::TipShape::Cylinder => "cylinder",
                }
            ));
        }
        num(
            &mut out,
            "Tip upper Ø",
            " mm",
            a.tip.upper_diameter,
            b.tip.upper_diameter,
            2,
        );
        num(
            &mut out,
            "Tip lower Ø",
            " mm",
            a.tip.lower_diameter,
            b.tip.lower_diameter,
            2,
        );
        num(&mut out, "Tip length", " mm", a.tip.length, b.tip.length, 1);
        if a.tip.contact_shape != b.tip.contact_shape {
            out.push(format!(
                "Tip contact {} → {}",
                match a.tip.contact_shape {
                    supports::ContactShape::None => "none",
                    supports::ContactShape::Ball => "ball",
                },
                match b.tip.contact_shape {
                    supports::ContactShape::None => "none",
                    supports::ContactShape::Ball => "ball",
                }
            ));
        }
        num(
            &mut out,
            "Tip contact Ø",
            " mm",
            a.tip.contact_diameter,
            b.tip.contact_diameter,
            2,
        );
        num(
            &mut out,
            "Tip sinks in",
            " mm",
            a.tip.contact_depth,
            b.tip.contact_depth,
            2,
        );
        num(
            &mut out,
            "Branch angle",
            "°",
            a.branch_angle_deg,
            b.branch_angle_deg,
            0,
        );
        num(
            &mut out,
            "Branch Ø",
            " mm",
            a.branch_diameter,
            b.branch_diameter,
            2,
        );
        num(
            &mut out,
            "Trunk Ø",
            " mm",
            a.trunk_diameter,
            b.trunk_diameter,
            2,
        );
        num(
            &mut out,
            "Foot Ø",
            " mm",
            a.foot_diameter,
            b.foot_diameter,
            2,
        );
        on_off(&mut out, "Base plate", a.base.enabled, b.base.enabled);
        num(
            &mut out,
            "Base thickness",
            " mm",
            a.base.plate_thickness,
            b.base.plate_thickness,
            1,
        );
        num(
            &mut out,
            "Base margin",
            " mm",
            a.base.margin,
            b.base.margin,
            1,
        );
        num(
            &mut out,
            "Edge lip",
            "°",
            a.base.chamfer_deg,
            b.base.chamfer_deg,
            0,
        );
        if was.format != now.format {
            let say = |f: Option<config::JobFormat>| {
                f.map(|f| f.label().to_string())
                    .unwrap_or_else(|| "the printer's native format".into())
            };
            out.push(format!(
                "Job format {} → {}",
                say(was.format),
                say(now.format)
            ));
        }
        on_off(&mut out, "Layer masks", was.also_masks, now.also_masks);
        out
    }

    /// Point the panels at a row: with changes up, ask first.
    fn switch_config(&mut self, target: Option<String>) {
        // Clicking the row the panels already answer to is only a no-op when
        // they actually hold that row's values. On an old project the panels
        // answer to Default but still hold the project's saved numbers, so
        // the click must ask before replacing them.
        let diffs = self.config_diffs();
        if target == self.config_active && diffs.is_empty() {
            return;
        }
        if diffs.is_empty() {
            self.apply_config(target);
        } else {
            self.config_prompt = Some(ConfigPrompt::Switch { target, diffs });
        }
    }

    /// Load a row's values into the panels. A row that has vanished meanwhile
    /// falls back to Default, which was all it ever was a copy of.
    fn apply_config(&mut self, target: Option<String>) {
        // Loading a row settles any question that was up about it.
        self.config_prompt = None;
        let (print, format, also_masks, status, active) = match &target {
            Some(name) => match self.presets.find(name) {
                Some(p) => (
                    p.print.clone(),
                    p.format,
                    p.also_masks,
                    format!("Configuration '{}' loaded.", p.name),
                    Some(p.name.clone()),
                ),
                None => (
                    PrintSettings::default(),
                    None,
                    false,
                    "That configuration is gone; Default loaded.".into(),
                    None,
                ),
            },
            None => (
                PrintSettings::default(),
                None,
                false,
                "Default configuration loaded.".into(),
                None,
            ),
        };
        // Loading what the panels already hold changes nothing: the slice
        // stays fresh and the export stays ready.
        if print != self.settings
            || format != self.export.format
            || also_masks != self.export.also_masks
        {
            self.settings = print;
            self.export.format = format;
            self.export.also_masks = also_masks;
            self.settings_touched();
        }
        self.status = status;
        self.config_active = active;
    }

    /// Write the panels' values under a name and make that row active.
    fn save_config_as(&mut self, name: &str) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let mut preset = self.config_values();
        preset.name = name.clone();
        self.presets.save(preset);
        self.config_active = Some(name.clone());
        self.status = format!("Configuration '{name}' saved.");
    }

    /// Write the panels' values into the row they came from, if they did.
    fn update_active_config(&mut self) -> bool {
        let Some(name) = self.config_active.clone() else {
            return false;
        };
        let mut preset = self.config_values();
        preset.name = name.clone();
        self.presets.save(preset);
        self.status = format!("Configuration '{name}' updated.");
        true
    }

    /// Take a row off the list. The values in the panels stay where they
    /// are; they just answer to no one.
    fn remove_config(&mut self, name: &str) {
        if self.presets.remove(name) {
            self.status = format!("Configuration '{name}' removed.");
            if self.config_active.as_deref() == Some(name) {
                self.config_active = None;
            }
        }
    }

    fn unsaved_changes(&self) -> bool {
        self.change_serial != self.saved_serial
    }

    /// The close button and Quit ask the same question: is anything waiting to
    /// be written?
    fn request_quit(&mut self, ctx: &egui::Context) {
        if self.prompt_on_close && self.unsaved_changes() {
            self.quit_prompt = true;
        } else {
            self.close_window(ctx);
        }
    }

    /// Close the window for good. `Close` arrives back as a close request on
    /// the next frame, so saying we asked for it is what keeps the quit
    /// question from catching our own close and refusing to quit.
    fn close_window(&mut self, ctx: &egui::Context) {
        self.closing = true;
        self.quit_prompt = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Whether a close request should be answered with the quit question.
    fn asks_about_closing(&self) -> bool {
        self.prompt_on_close && !self.closing && self.unsaved_changes()
    }

    /// Hold the window open while the quit question is unanswered.
    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        if !self.asks_about_closing() {
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        self.quit_prompt = true;
    }

    /// The question itself: save, lose the changes, or stay.
    fn quit_window(&mut self, ctx: &egui::Context) {
        if !self.quit_prompt {
            return;
        }
        let name = self.document_name();
        let (mut save, mut discard, mut cancel) = (false, false, false);
        egui::Window::new("Save before quitting?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width(360.0);
                ui.label(
                    egui::RichText::new(format!(
                        "{name} has changes that are not in a project file."
                    ))
                    .color(TEXT),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Save and quit").clicked() {
                        save = true;
                    }
                    if ui.button("Quit without saving").clicked() {
                        discard = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if cancel {
            self.quit_prompt = false;
        } else if save {
            // A save already on its way owns the project file; the question
            // stays up rather than pretending the plate was written.
            if self.project_job.is_some() {
                self.status = "Wait for the current project operation to finish.".into();
                return;
            }
            self.quit_prompt = false;
            self.quit_after_save = true;
            self.save_project();
        } else if discard {
            self.close_window(ctx);
        }
    }

    /// How many copies to make. It opens from the strip rather than the menu so
    /// the plate stays in view while the number is typed.
    fn copy_window(&mut self, ctx: &egui::Context) {
        if !self.copy_prompt {
            return;
        }
        let picked = self.selection.len();
        let (mut make, mut cancel) = (false, false);
        egui::Window::new("Copy the picked pieces")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width(300.0);
                ui.label(
                    egui::RichText::new(format!("{picked} {} picked.", piece_word(picked)))
                        .color(MUTED),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Copies").color(TEXT));
                    ui.add(
                        egui::DragValue::new(&mut self.copies)
                            .range(1..=50)
                            .speed(0.2),
                    );
                });
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.button("Copy").clicked() {
                        make = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
            make = true;
        }
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if make {
            self.copy_prompt = false;
            let copies = self.copies.max(1);
            self.duplicate_selected_many(copies);
        } else if cancel {
            self.copy_prompt = false;
        }
    }

    /// Which way to flip the copies. A mirror is a placement, so the axis is
    /// the one thing worth asking; the copies always land beside the original.
    fn mirror_window(&mut self, ctx: &egui::Context) {
        if !self.mirror_prompt {
            return;
        }
        let picked = self.selection.len();
        let (mut make, mut cancel) = (false, false);
        egui::Window::new("Mirror the picked pieces")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width(320.0);
                ui.label(
                    egui::RichText::new(format!("{picked} {} picked.", piece_word(picked)))
                        .color(MUTED),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Across").color(TEXT));
                    for (axis, name) in ["X", "Y", "Z"].iter().enumerate() {
                        let hint = match axis {
                            0 => "Left and right swap",
                            1 => "Front and back swap",
                            _ => "Top and bottom swap",
                        };
                        if transport_pill(ui, name, self.mirror_axis == axis, hint) {
                            self.mirror_axis = axis;
                        }
                    }
                });
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("The mirrored copy sits beside the original.")
                        .size(11.5)
                        .color(MUTED),
                );
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.button("Mirror").clicked() {
                        make = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
            make = true;
        }
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if make {
            self.mirror_prompt = false;
            self.mirror_copy_selected(self.mirror_axis);
        } else if cancel {
            self.mirror_prompt = false;
        }
    }

    /// What the quit question calls the plate.
    fn document_name(&self) -> String {
        self.project_path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("This plate")
            .to_string()
    }

    fn start_project_save(&mut self, mut path: PathBuf) {
        self.cancel_gesture();
        if self.project_job.is_some() {
            self.status = "Wait for the current project operation to finish.".into();
            return;
        }
        let conventional = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(dialog::PROJECT_EXTENSION));
        if !conventional {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("project");
            path.set_file_name(format!("{name}.{}", dialog::PROJECT_EXTENSION));
        }
        self.flush_history();
        self.save_serial = self.change_serial;
        let snapshot = self.project();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = snapshot.save(&path).map(|_| project::IoResult::Saved(path));
            let _ = tx.send(result);
        });
        self.project_job = Some(rx);
        self.project_open_generation = None;
        self.status = "Saving project…".into();
    }

    fn start_project_open(&mut self, path: PathBuf) {
        self.cancel_gesture();
        if self.project_job.is_some() {
            self.status = "Wait for the current project operation to finish.".into();
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = project::Project::read(&path)
                .map(|project| project::IoResult::Loaded(path, Box::new(project)));
            let _ = tx.send(result);
        });
        let generation = self.change_serial;
        self.project_job = Some(rx);
        self.project_open_generation = Some(generation);
        self.status = "Opening project…".into();
    }

    fn poll_project(&mut self) {
        let Some(result) = ({
            let rx = self.project_job.as_ref();
            match rx {
                Some(rx) => match rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        Some(Err("the project worker stopped unexpectedly".into()))
                    }
                },
                None => None,
            }
        }) else {
            return;
        };
        self.project_job = None;
        let changed_while_opening = self.grab.is_some()
            || self
                .project_open_generation
                .is_some_and(|generation| generation != self.change_serial);
        self.project_open_generation = None;
        match result {
            Ok(project::IoResult::Saved(path)) => {
                self.project_path = Some(path.clone());
                self.saved_serial = self.save_serial;
                self.recent_projects.remember(&path);
                self.sync_export_dir(&path);
                self.status = format!("Project saved to {}.", path.display());
                if self.quit_after_save {
                    self.quit_after_save = false;
                    self.quit_now = true;
                }
            }
            Ok(project::IoResult::Loaded(path, saved)) => {
                if changed_while_opening {
                    self.status = format!(
                        "{} was not opened because the project changed while loading. Your edits were kept; open it again when ready.",
                        path.display()
                    );
                    return;
                }
                self.restore_project(*saved, true);
                self.project_path = Some(path.clone());
                self.history = Some(project::History::new(self.project()));
                self.saved_serial = self.change_serial;
                self.recent_projects.remember(&path);
                self.sync_export_dir(&path);
                self.status = format!("Project opened from {}.", path.display());
            }
            Err(error) => {
                self.status = format!("Project error: {error}");
                // A failed save leaves the window open, with the plate intact.
                self.quit_after_save = false;
            }
        }
    }

    /// Note that the plate changed. Nothing is rebuilt here: what is on screen
    /// was made from an older plate until the person asks for a run, which is
    /// what keeps moving a dozen pieces from re-growing supports and
    /// re-slicing the scene on every frame.
    fn touched(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.geometry_revision = self.geometry_revision.wrapping_add(1);
        self.record_change();
    }

    /// Print settings invalidate the slice, but not supports already grown
    /// for the unchanged plate geometry.
    fn settings_touched(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.record_change();
    }

    fn record_change(&mut self) {
        self.change_serial = self.change_serial.wrapping_add(1);
        if let Some(history) = &mut self.history {
            history.mark_changed();
        }
    }

    /// Are the supports older than the plate? Supports that are not there
    /// cannot be out of date: an empty set fits any plate, so it is current by
    /// definition and only a run can make it wrong.
    fn supports_stale(&self) -> bool {
        !self.support.is_empty() && self.supports_for != Some(self.geometry_revision)
    }

    /// Is the slice older than the plate?
    fn slice_stale(&self) -> bool {
        self.slice_for != Some(self.revision)
    }

    /// Is anything on screen older than the plate? This is what the window
    /// uses to stop a print being exported from a plate that has moved on.
    fn out_of_date(&self) -> bool {
        self.supports_stale() || self.slice_stale()
    }

    /// Grow the supports for everything on the plate, then slice the result on
    /// a worker thread. This is the only way supports are ever made: the Auto
    /// all button, and the two starts that open on a finished plate.
    fn start_supports(&mut self) {
        self.run_supports(false);
    }

    /// The same run, but finished before the first frame is drawn — a picture
    /// of a plate that is still growing would be a picture of nothing.
    fn start_supports_and_wait(&mut self) {
        self.run_supports(true);
    }

    fn run_supports(&mut self, wait: bool) {
        if self.apply_gap() {
            self.touched();
        }
        self.refresh_world();
        // A new request supersedes any worker still using older geometry or
        // settings. Dropping the job sets its cancellation flag; otherwise an
        // old result could arrive later and overwrite the new support layout.
        let _ = self.support_job.take();
        let at = self.geometry_revision;
        if self.settings.supports.enabled {
            let cfg = self.settings.supports.clone();
            // The pieces are already at the requested height, so the generator
            // sees exactly what the window shows.
            let meshes = self.world.clone();
            if wait {
                let cancel = std::sync::atomic::AtomicBool::new(false);
                self.support = supports::generate(&meshes, &cfg, &cancel);
                self.support_mesh = self.support.mesh(12);
                self.support_note = self.support.report();
                self.supports_for = Some(at);
                self.slice_now();
            } else {
                self.support.clear();
                self.support_mesh = Mesh::default();
                self.support_note = "Growing supports…".into();
                self.support_job = Some(supports::start(meshes, cfg));
                // Remember which plate the run was asked for: if a piece moves
                // while it works, the answer it brings back is already stale.
                self.pending = Some(at);
            }
        } else {
            // Nothing is grown, so nothing can be stale.
            self.support.clear();
            self.support_mesh = Mesh::default();
            self.support_note.clear();
            self.supports_for = Some(at);
            self.slice_now();
        }
    }

    /// Slice what is on the plate now, leaving the supports as they are.
    fn slice_now(&mut self) {
        self.reslice();
        self.slice_for = Some(self.revision);
    }

    /// Slice on a worker thread so a heavy plate does not freeze the window.
    /// The old layer stack stays visible until the new one arrives.
    fn start_slice(&mut self) {
        let mut all = self.world.clone();
        if !self.support_mesh.tris.is_empty() {
            all.push(self.support_mesh.clone());
        }
        let height = self.settings.layer_height;
        let at = self.revision;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(slicer::slice(&all, height));
        });
        self.slice_job = Some(rx);
        self.slice_job_for = Some(at);
    }

    /// Pick up a finished slice run.
    fn poll_slice(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.slice_job.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(slice) => {
                self.slice_for = self.slice_job_for.take();
                self.install_slice(slice);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.slice_job = Some(rx);
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.slice_job_for = None;
                self.status = "Slicing stopped unexpectedly.".into();
            }
        }
    }

    fn install_slice(&mut self, slice: SliceResult) {
        self.slice = Some(slice);
        self.slice_gen += 1;
        let n = self.slice.as_ref().map(|s| s.layers.len()).unwrap_or(0);
        if self.current_layer >= n {
            self.current_layer = n.saturating_sub(1);
        }
        self.layer_tex = None;
        self.layer_tex_key = None;
    }

    /// Throw the grown supports away and slice the bare plate.
    fn clear_supports(&mut self) {
        let _ = self.support_job.take();
        self.pending = None;
        self.support.clear();
        self.support_mesh = Mesh::default();
        self.support_note = "Supports deleted.".into();
        // Empty supports fit every plate, so there is nothing to mark stale.
        self.supports_for = None;
        self.slice_now();
    }

    /// Apply a model-index map to the derived support trees. An in-flight run
    /// cannot be edited piecemeal, so cancel it instead of letting its stale
    /// result reappear after the edit.
    fn cancel_support_run(&mut self) -> bool {
        let was_running = self.support_job.take().is_some();
        self.pending = None;
        if was_running {
            self.support.clear();
            self.support_mesh = Mesh::default();
            self.supports_for = None;
            self.support_note = "Support generation cancelled after the model edit.".into();
            self.slice_now();
        }
        was_running
    }

    fn remap_supports(&mut self, map: &[Option<usize>]) {
        if self.cancel_support_run() {
            return;
        }
        if self.support.remap_models(map) {
            self.support_mesh = self.support.mesh(12);
            if self.support.is_empty() {
                self.supports_for = None;
            }
            self.support_note = format!(
                "Supports for edited models deleted; run Generate Supports to rebuild.\n{}",
                self.support.report()
            );
            self.slice_now();
        }
    }

    fn remove_supports_for(&mut self, which: &[usize]) {
        let mut map: Vec<Option<usize>> = (0..self.models.len()).map(Some).collect();
        for &idx in which {
            if let Some(entry) = map.get_mut(idx) {
                *entry = None;
            }
        }
        self.remap_supports(&map);
    }

    /// Slice the models together with the supports. They are separate meshes,
    /// so overlaps are joined by the non-zero fill rather than by cutting
    /// anything.
    fn reslice(&mut self) {
        // A synchronous slice supersedes any worker still running.
        self.slice_job = None;
        self.slice_job_for = None;
        let mut all = self.world.clone();
        if !self.support_mesh.tris.is_empty() {
            all.push(self.support_mesh.clone());
        }
        let slice = slicer::slice(&all, self.settings.layer_height);
        self.install_slice(slice);
    }

    /// Pick up a finished generation run.
    fn poll_supports(&mut self, ctx: &egui::Context) {
        let mut finished = false;
        if let Some(job) = &self.support_job {
            while let Ok(msg) = job.rx.try_recv() {
                match msg {
                    supports::JobMsg::Done(model) => {
                        self.support_note = model.report();
                        self.support = *model;
                        self.support_mesh = self.support.mesh(12);
                        finished = true;
                    }
                    supports::JobMsg::Failed(msg) => {
                        self.support_note = format!("Support generation stopped: {msg}");
                        finished = true;
                    }
                }
            }
            if !finished {
                ctx.request_repaint_after(std::time::Duration::from_millis(60));
            }
        }
        if finished {
            self.support_job = None;
            // The run answered for a particular plate; if that has changed
            // since, the window says so instead of pretending otherwise.
            self.supports_for = self.pending.take();
            self.start_slice();
        }
    }

    /// Load whatever the system chooser answered.
    fn poll_picker(&mut self, ctx: &egui::Context) {
        let Some(answer) = self.picker.poll() else {
            return;
        };
        match answer.kind {
            dialog::PickKind::Models => {
                for path in answer.paths {
                    self.load_path(&path);
                }
            }
            dialog::PickKind::OpenProject => {
                if let Some(path) = answer.paths.first() {
                    self.start_project_open(path.clone());
                }
            }
            dialog::PickKind::SaveProject => match answer.paths.first() {
                Some(path) => self.start_project_save(path.clone()),
                // The chooser was dismissed. A save that was going to close the
                // window stays open, and the question is asked again.
                None if self.quit_after_save => {
                    self.quit_after_save = false;
                    self.quit_prompt = true;
                }
                None => {}
            },
            dialog::PickKind::ExportJob { extension, .. } => {
                if let Some(path) = answer.paths.first() {
                    let parent = path.parent().unwrap_or_else(|| Path::new("."));
                    let file_name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("job");
                    // The save dialog may or may not append the extension.
                    // Keep any other dots the user typed in the stem.
                    let stem = match path.extension().and_then(|ext| ext.to_str()) {
                        Some(ext) if ext.eq_ignore_ascii_case(extension) => path
                            .file_stem()
                            .and_then(|stem| stem.to_str())
                            .unwrap_or(file_name),
                        _ => file_name,
                    };
                    self.export.dir = parent.display().to_string();
                    self.export.stem = stem.to_string();
                    self.record_change();
                    self.start_export(ctx);
                }
            }
        }
    }

    /// Load files dropped onto the window.  egui reports the drop once as an
    /// event, so consuming the paths here does not reload them on subsequent
    /// frames.
    fn poll_dropped_files(&mut self, ctx: &egui::Context) {
        let paths: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .filter_map(|file| file.path.as_ref().filter(|path| path.exists()).cloned())
                .collect()
        });
        for path in paths {
            if path.is_dir() {
                let mut models = folder_models(&path);
                models.sort();
                for model in models {
                    self.load_path(&model);
                }
            } else {
                self.load_path(&path);
            }
        }
    }

    fn load_path(&mut self, path: &Path) {
        self.cancel_gesture();
        if self.project_job.is_some() {
            self.status = "Wait for the current project operation to finish.".into();
            return;
        }
        let project_extension = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(dialog::PROJECT_EXTENSION));
        if project_extension || project::is_project(path) {
            match project::Project::read(path) {
                Ok(saved) => {
                    self.restore_project(saved, true);
                    self.project_path = Some(path.to_path_buf());
                    self.history = Some(project::History::new(self.project()));
                    self.saved_serial = self.change_serial;
                    self.recent_projects.remember(path);
                    self.sync_export_dir(path);
                    self.status = format!("Project opened from {}.", path.display());
                }
                Err(error) => self.status = error,
            }
            return;
        }
        match mesh::load_model(path) {
            Ok(m) => {
                let name = m.name.clone();
                let tris = m.tris.len();
                let idx = self.models.len();
                self.models.push(ModelEntry::new(m, Transform::default()));
                self.selection = Selection::single(idx);
                self.status = format!(
                    "Loaded {name} ({tris} triangles) — {} on the plate.",
                    self.models.len()
                );
                self.recent_models.remember(path);
                if !self.place_new_model(idx) {
                    self.status
                        .push_str(" No free spot left; move the new piece into place.");
                }
                self.fit_view();
            }
            Err(e) => self.status = e,
        }
    }

    fn fit_view(&mut self) {
        self.cancel_gesture();
        let b = self.printers[self.printer_idx].build;
        let mut top = 0.0f32;
        for m in &self.world {
            let (_, max) = m.bounds();
            top = top.max(max.z);
        }
        let plate_small = b[0].min(b[1]);
        let mut model_span = 0.0f32;
        for m in &self.world {
            let (min, max) = m.bounds();
            model_span = model_span.max((max - min).length());
        }
        let size = plate_small.max(model_span * 1.5);
        self.cam.dist = (size * 1.45).max(60.0);
        self.cam.target = Vec3::new(0.0, 0.0, (top * 0.5).max(4.0));
    }

    /// How high a model's lowest point rests: on the plate, or above it when
    /// supports are on and "height from platform" asks for a gap.
    /// Spread every piece out over the plate, in a tidy grid.
    fn arrange_all(&mut self, announce: bool) {
        self.cancel_gesture();
        if self.models.is_empty() {
            return;
        }
        let bounds: Vec<(Vec3, Vec3)> = self.models.iter().map(|m| m.bounds()).collect();
        let build = self.printers[self.printer_idx].build;
        let slots = layout::arrange(&bounds, build, 6.0);
        let mut moved = false;
        let mut edited = Vec::new();
        for slot in slots {
            if let Some(m) = self.models.get_mut(slot.index) {
                // the slot puts the piece on the plate; the gap is the support
                // run's business, not the layout's
                if slot.delta.length() > 1e-6 {
                    m.transform.pos = m.transform.pos + slot.delta;
                    moved = true;
                    edited.push(slot.index);
                }
            }
        }
        if moved {
            self.finish_model_edit(&edited, true);
        }
        if announce {
            self.status = if moved {
                format!("{} pieces arranged on the plate.", self.models.len())
            } else {
                "The plate is already arranged.".into()
            };
        }
    }

    /// Give a newly loaded piece its own free spot without disturbing the
    /// pieces the user has already placed. Returns false when the plate has no
    /// room for it.
    fn place_new_model(&mut self, index: usize) -> bool {
        let Some(piece) = self.models.get(index).map(|model| model.bounds()) else {
            return false;
        };
        let placed: Vec<(Vec3, Vec3)> = self
            .models
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, model)| model.bounds())
            .collect();
        let build = self.printers[self.printer_idx].build;
        let found = if let Some(delta) = layout::place_avoiding(&placed, piece, build, 6.0) {
            if let Some(model) = self.models.get_mut(index) {
                model.transform.pos = model.transform.pos + delta;
            }
            true
        } else {
            false
        };
        self.finish_model_edit(&[index], true);
        found
    }

    fn centre_selected(&mut self) {
        self.cancel_gesture();
        let Some(idx) = self.selection.primary() else {
            return;
        };
        if let Some(m) = self.models.get_mut(idx) {
            let b = m.bounds();
            let delta = layout::plate_offset(b);
            if delta.length() < 1e-6 {
                self.status = "The selected piece is already centred.".into();
                return;
            }
            m.transform.pos = m.transform.pos + delta;
            self.finish_model_edit(&[idx], true);
        }
    }

    fn apply_layout_deltas(&mut self, picked: &[usize], deltas: &[Vec3], status: String) {
        if deltas.iter().all(|d| d.length() < 1e-6) {
            self.status = "The selected pieces are already in that arrangement.".into();
            return;
        }
        let mut edited = Vec::new();
        for (&idx, &delta) in picked.iter().zip(deltas) {
            if delta.length() < 1e-6 {
                continue;
            }
            if let Some(model) = self.models.get_mut(idx) {
                model.transform.pos = model.transform.pos + delta;
                edited.push(idx);
            }
        }
        self.finish_model_edit(&edited, true);
        self.status = status;
    }

    fn align_picked(&mut self, axis: usize, mode: layout::Alignment) {
        self.cancel_gesture();
        let picked: Vec<usize> = self
            .selection
            .pieces()
            .iter()
            .copied()
            .filter(|&idx| idx < self.models.len())
            .collect();
        if picked.len() < 2 {
            return;
        }
        let bounds: Vec<_> = picked
            .iter()
            .map(|&idx| self.models[idx].bounds())
            .collect();
        let deltas = layout::align(&bounds, axis, mode);
        self.apply_layout_deltas(
            &picked,
            &deltas,
            format!(
                "Aligned {} pieces to {} {:?}.",
                picked.len(),
                ["X", "Y", "Z"][axis],
                mode
            ),
        );
    }

    fn distribute_picked(&mut self, axis: usize, equal_gaps: bool) {
        self.cancel_gesture();
        let picked: Vec<usize> = self
            .selection
            .pieces()
            .iter()
            .copied()
            .filter(|&idx| idx < self.models.len())
            .collect();
        if picked.len() < 2 {
            return;
        }
        let bounds: Vec<_> = picked
            .iter()
            .map(|&idx| self.models[idx].bounds())
            .collect();
        let (deltas, description) = if equal_gaps {
            (
                layout::even_gaps(&bounds, axis, self.layout_gap),
                format!("{:.1} mm gaps", self.layout_gap),
            )
        } else {
            (
                layout::distribute_centres(&bounds, axis),
                "even centres".to_string(),
            )
        };
        self.apply_layout_deltas(
            &picked,
            &deltas,
            format!(
                "Spaced {} pieces along {}: {description}.",
                picked.len(),
                ["X", "Y"][axis]
            ),
        );
    }

    /// Which pieces an action speaks for: the picked ones, or the whole plate
    /// when nothing is picked.
    fn targets(&self) -> Vec<usize> {
        if self.selection.is_empty() {
            (0..self.models.len()).collect()
        } else {
            self.selection.pieces().to_vec()
        }
    }

    /// Lower these pieces until each one's lowest point sits on the plate.
    fn lower_models_to_plate(&mut self, which: &[usize]) {
        for &idx in which {
            let Some(m) = self.models.get_mut(idx) else {
                continue;
            };
            let (min, _) = m.bounds();
            if min.z.abs() > 1e-4 {
                m.transform.pos.z -= min.z;
            }
        }
    }

    /// Finish a model edit in one place: invalidate only the edited pieces'
    /// supports, optionally put those pieces down, then update the picture.
    fn finish_model_edit(&mut self, which: &[usize], drop: bool) {
        if drop {
            self.lower_models_to_plate(which);
        }
        self.refresh_world();
        self.remove_supports_for(which);
        self.touched();
    }

    fn drop_pieces(&mut self, which: &[usize]) {
        let edited: Vec<usize> = which
            .iter()
            .copied()
            .filter(|&idx| {
                self.models
                    .get(idx)
                    .is_some_and(|model| model.bounds().0.z.abs() > 1e-4)
            })
            .collect();
        if !edited.is_empty() {
            self.finish_model_edit(&edited, true);
        }
    }

    /// Shape-only edits keep old supports visible as stale, but must not let
    /// an in-flight run install geometry made from the previous shape.
    fn finish_shape_edit(&mut self) {
        self.refresh_world();
        self.cancel_support_run();
        self.touched();
    }

    fn drop_to_plate(&mut self) {
        self.cancel_gesture();
        let which = self.targets();
        self.drop_pieces(&which);
    }

    /// Put every piece back on the platform (used when supports are switched
    /// off, so nothing is left floating in mid-air).
    fn drop_all_to_plate(&mut self) {
        self.cancel_gesture();
        let all: Vec<usize> = (0..self.models.len()).collect();
        self.drop_pieces(&all);
    }

    fn poll_export(&mut self, ctx: &egui::Context) {
        let mut done = false;
        if let Some(rx) = &self.export.rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    export::Msg::Progress { frac, note } => {
                        self.export.progress = frac;
                        self.export.note = note;
                    }
                    export::Msg::Done(text) => {
                        self.export.result = text.clone();
                        self.export.note = "Complete".into();
                        self.export.progress = 1.0;
                        self.status = text;
                        done = true;
                    }
                    export::Msg::Cancelled => {
                        self.export.result =
                            "Cancelled. The half-written job file was removed again.".into();
                        self.status = "Export cancelled.".into();
                        done = true;
                    }
                    export::Msg::Failed(e) => {
                        self.export.result = format!("Export failed: {e}");
                        self.status = e;
                        done = true;
                    }
                }
                ctx.request_repaint();
            }
        }
        if done {
            self.export.rx = None;
            self.export.cancel = None;
        } else if self.export.rx.is_some() {
            // Export progress arrives on a worker channel. Without a scheduled
            // repaint the UI only wakes for input, so the bar would stand still
            // until the pointer moved.
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    /// Ask the writer to stop; it removes what it wrote and reports back.
    fn cancel_export(&mut self) {
        if let Some(cancel) = &self.export.cancel {
            cancel.store(true, Ordering::Relaxed);
            self.export.note = "Cancelling…".into();
        }
    }

    fn start_export(&mut self, ctx: &egui::Context) {
        // Supports are part of the print, but they are not stored in a project
        // file. Never grow them behind the user's back: if they were not made
        // for this plate, say so and let Generate Supports do it.
        if self.settings.supports.enabled && self.supports_for != Some(self.geometry_revision) {
            self.export.result = if self.support_job.is_some() {
                "Supports are still being generated — wait for them to finish, then export.".into()
            } else {
                "Supports are not generated for this plate — click Generate Supports, then export."
                    .into()
            };
            return;
        }
        // The layers in memory only describe the plate they were made from.
        if self.out_of_date() {
            self.export.result =
                "The plate has changed since this slice: run Generate Supports and slice again."
                    .into();
            return;
        }
        let slice = match &self.slice {
            Some(s) if !s.layers.is_empty() => s.clone(),
            _ => {
                self.export.result = "Nothing is sliced yet.".into();
                return;
            }
        };
        let printer = &self.printers[self.printer_idx];
        let format = self
            .export
            .format
            .filter(|format| printer.supports_format(*format))
            .unwrap_or(printer.format);
        let options = export::ExportOptions {
            dir: PathBuf::from(self.export.dir.trim()),
            file_stem: self.export.stem.clone(),
            format,
            also_masks: self.export.also_masks,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.export.cancel = Some(cancel.clone());
        self.export.rx = Some(export::start(
            options,
            self.printers[self.printer_idx].clone(),
            self.settings.clone(),
            slice,
            cancel,
        ));
        self.export.progress = 0.0;
        self.export.result.clear();
        self.export.note = "starting…".into();
        ctx.request_repaint();
    }

    // ------------------------------------------------------------ screenshot

    fn screenshot_tick(&mut self, ctx: &egui::Context) {
        ctx.request_repaint();
        self.frame_no += 1;
        let shot = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = shot {
            let path = match &self.screenshot {
                Some(p) => p.clone(),
                None => return,
            };
            let mut rgba = Vec::with_capacity(img.pixels.len() * 4);
            for p in &img.pixels {
                rgba.extend_from_slice(&p.to_array());
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let res = image::save_buffer(
                &path,
                &rgba,
                img.size[0] as u32,
                img.size[1] as u32,
                image::ColorType::Rgba8,
            );
            match res {
                Ok(()) => eprintln!("saved screenshot to {}", path.display()),
                Err(e) => eprintln!("could not save the screenshot: {e}"),
            }
            self.screenshot = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if self.frame_no >= 120 && !self.shot_sent {
            self.shot_sent = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
        } else if self.frame_no > 900 {
            eprintln!("no picture came back from the window; giving up");
            self.screenshot = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    // ------------------------------------------------------------------- bars

    fn select_printer(&mut self, index: usize) {
        if index == self.printer_idx
            || index >= self.printers.len()
            || !self.printers[index].is_supported()
        {
            return;
        }
        self.printer_idx = index;
        self.cancel_gesture();
        // Build geometry and raster mapping are not part of PictureKey, so a
        // profile switch must explicitly invalidate both cached pictures.
        self.picture = None;
        self.layer_tex = None;
        self.layer_tex_key = None;
        self.export.result.clear();
        self.export.format = None;
        self.status = format!(
            "{} · .{} · native resolution",
            self.printers[index].name,
            self.printers[index].format.extension()
        );
        self.fit_view();
        self.touched();
    }

    fn printer_picker(&mut self, ui: &mut egui::Ui, id: &str, width: f32) {
        let current = self.printers[self.printer_idx].clone();
        let mut chosen = None;
        egui::ComboBox::from_id_salt(id)
            .selected_text(
                egui::RichText::new(format!("{}  {}", icons::PRINTER, current.name))
                    .size(13.5)
                    .color(TEXT),
            )
            .width(width)
            .show_ui(ui, |ui| {
                ui.set_min_width(width + 54.0);
                ui.label(
                    egui::RichText::new(
                        "Only HALOT-X1 is enabled for now. Other profiles are coming soon.",
                    )
                    .size(10.5)
                    .color(MUTED),
                );
                ui.separator();
                for (i, printer) in self.printers.iter().enumerate() {
                    let supported = printer.is_supported();
                    let mut label = egui::RichText::new(&printer.name).size(12.5);
                    if supported {
                        label = label.color(TEXT);
                    } else {
                        label = label.weak();
                    }
                    let response = ui.add_enabled(
                        supported,
                        egui::SelectableLabel::new(i == self.printer_idx, label),
                    );
                    if response.clicked() && supported {
                        chosen = Some(i);
                    }
                    if supported {
                        response.on_hover_text(printer.note.clone());
                    } else {
                        response.on_disabled_hover_text(format!(
                            "{}\n\nThis profile is coming soon.",
                            printer.note
                        ));
                    }
                }
            });
        if let Some(index) = chosen {
            self.select_printer(index);
        }
    }

    fn top_bar(&mut self, ctx: &egui::Context) {
        let (logo_size, logo_image) = branding::header_image(ctx.pixels_per_point());
        if self.logo.as_ref().map(|(size, _)| *size) != Some(logo_size) {
            self.logo = Some((
                logo_size,
                ctx.load_texture(
                    format!("pinto-slicer-header-{logo_size}"),
                    logo_image,
                    egui::TextureOptions::LINEAR,
                ),
            ));
        }
        let logo = self
            .logo
            .as_ref()
            .expect("the header icon was loaded")
            .1
            .id();
        egui::TopBottomPanel::top("top")
            .exact_height(54.0)
            .frame(
                egui::Frame::none()
                    .fill(BAR)
                    .stroke(egui::Stroke::new(1.0_f32, PANEL_BORDER))
                    .inner_margin(egui::Margin::symmetric(14.0, 9.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.image((logo, egui::Vec2::splat(branding::HEADER_SIZE)));
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(branding::APP_NAME)
                            .size(15.0)
                            .color(TEXT)
                            .strong(),
                    );
                    if self.unsaved_changes() {
                        let (dot_rect, dot_resp) =
                            ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                        ui.painter().circle_filled(dot_rect.center(), 3.5, ACCENT);
                        dot_resp.on_hover_text("Project has unsaved changes (Ctrl+S)");
                    }
                    ui.label(
                        egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .size(11.0)
                            .color(MUTED),
                    );
                    ui.add_space(8.0);
                    egui::menu::menu_button(ui, "File", |ui| {
                        if ui.button("Open models…  Ctrl+O").clicked() {
                            ui.close_menu();
                            self.picker.open_models();
                        }
                        if ui.button("Open project…  Ctrl+Shift+O").clicked() {
                            ui.close_menu();
                            self.open_project();
                        }
                        ui.menu_button("Open recent model", |ui| {
                            self.recent_menu(ui, RecentKind::Model)
                        });
                        ui.menu_button("Open recent project", |ui| {
                            self.recent_menu(ui, RecentKind::Project)
                        });
                        ui.separator();
                        if ui.button("Save project  Ctrl+S").clicked() {
                            ui.close_menu();
                            self.save_project();
                        }
                        if ui.button("Save project as…  Ctrl+Shift+S").clicked() {
                            ui.close_menu();
                            self.save_project_as();
                        }
                        ui.separator();
                        if ui
                            .add_enabled(self.can_undo(), egui::Button::new("Undo  Ctrl+Z"))
                            .clicked()
                        {
                            ui.close_menu();
                            self.undo();
                        }
                        if ui
                            .add_enabled(
                                self.can_redo(),
                                egui::Button::new("Redo  Ctrl+Shift+Z / Ctrl+Y"),
                            )
                            .clicked()
                        {
                            ui.close_menu();
                            self.redo();
                        }
                        ui.separator();
                        if ui.button("Quit  Ctrl+Q").clicked() {
                            ui.close_menu();
                            self.request_quit(ui.ctx());
                        }
                    });
                    // Quick Undo & Redo buttons right in the header bar
                    if header_icon_btn(ui, icons::UNDO, self.can_undo(), "Undo  ·  Ctrl+Z") {
                        self.undo();
                    }
                    if header_icon_btn(
                        ui,
                        icons::REDO,
                        self.can_redo(),
                        "Redo  ·  Ctrl+Shift+Z / Ctrl+Y",
                    ) {
                        self.redo();
                    }
                    ui.add_space(6.0);
                    self.printer_picker(ui, "printer_top_left", 216.0);
                    ui.add_space(10.0);

                    // Step pipeline: connected workflow pills with status indicators
                    let has_models = !self.models.is_empty();
                    let sup_done = (!self.support.is_empty() && !self.supports_stale())
                        || (!self.settings.supports.enabled && has_models);
                    let sup_warn = self.supports_stale()
                        || (self.settings.supports.enabled
                            && has_models
                            && self.support.is_empty());
                    let slice_done = self.slice.as_ref().is_some_and(|s| !s.layers.is_empty())
                        && !self.slice_stale();
                    let slice_warn = self.slice_stale() && has_models;
                    let export_done = !self.export.result.is_empty()
                        && !self.export.result.starts_with("Export failed")
                        && !self.export.result.starts_with("Cancelled");

                    let steps = [
                        (Tab::Prepare, has_models, false),
                        (Tab::Supports, sup_done, sup_warn),
                        (Tab::Slice, slice_done, slice_warn),
                        (Tab::Export, export_done, false),
                    ];
                    for (idx, (step, done, warn)) in steps.into_iter().enumerate() {
                        if idx > 0 {
                            ui.label(
                                egui::RichText::new("›")
                                    .size(13.0)
                                    .color(MUTED.linear_multiply(0.55)),
                            );
                        }
                        if step_button(ui, self.tab == step, step, done, warn) {
                            self.open_step(step);
                        }
                    }

                    ui.add_space(8.0);
                    let cfg_dirty = !self.config_diffs().is_empty();
                    let cfg_label = if cfg_dirty {
                        format!(
                            "{} {}* {}",
                            icons::SLIDERS,
                            self.config_name(),
                            icons::CARET
                        )
                    } else {
                        format!("{} {} {}", icons::SLIDERS, self.config_name(), icons::CARET)
                    };
                    let config = egui::menu::menu_button(ui, cfg_label, |ui| self.config_menu(ui));
                    config.response.on_hover_text(
                        "Name the supports and export settings under a configuration, and load \
                         them back in any project. Default is the built-in profile; your own \
                         rows sit under it.",
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("?").size(13.5).strong().color(TEXT),
                                )
                                .fill(PILL)
                                .rounding(egui::Rounding::same(8.0))
                                .min_size(egui::vec2(28.0, 28.0)),
                            )
                            .on_hover_text("How to use Pinto Slicer & keyboard shortcuts")
                            .clicked()
                        {
                            self.show_help = !self.show_help;
                        }
                    });
                });
            });
    }

    fn bottom_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status")
            .exact_height(30.0)
            .frame(
                egui::Frame::none()
                    .fill(BAR)
                    .stroke(egui::Stroke::new(1.0_f32, PANEL_BORDER))
                    .inner_margin(egui::Margin::symmetric(14.0, 5.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let busy = if self.support_job.is_some() {
                        Some("Growing supports…")
                    } else if self.slice_job.is_some() {
                        Some("Slicing…")
                    } else if self.export.rx.is_some() {
                        Some("Exporting…")
                    } else {
                        None
                    };
                    if let Some(label) = busy {
                        busy_indicator(ui, label);
                    } else {
                        ui.label(egui::RichText::new(&self.status).size(12.0).color(MUTED));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let p = &self.printers[self.printer_idx];
                        let (rx, ry) = p.native_res();
                        ui.label(
                            egui::RichText::new(format!(
                                "{}  ({:.0}×{:.0}×{:.0} mm · {rx}×{ry})",
                                p.name, p.build[0], p.build[1], p.build[2]
                            ))
                            .size(11.5)
                            .color(MUTED),
                        );
                        if let Some(sl) = &self.slice {
                            let n = sl.layers.len();
                            if n > 0 {
                                let mins = self.settings.estimated_minutes(n);
                                ui.label(
                                    egui::RichText::new("·")
                                        .size(11.5)
                                        .color(MUTED.linear_multiply(0.5)),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{n} layers · ≈ {:.0}h {:02.0}m",
                                        (mins / 60.0).floor(),
                                        mins % 60.0
                                    ))
                                    .size(11.5)
                                    .color(if self.slice_stale() { WARN } else { GOOD }),
                                );
                            }
                        }
                        if !self.models.is_empty() {
                            let total_tris: usize =
                                self.models.iter().map(|m| m.mesh.tris.len()).sum();
                            let picked = self.selection.len();
                            let summary = if picked > 0 {
                                format!(
                                    "{} {} ({picked} selected · {total_tris} tris)",
                                    self.models.len(),
                                    piece_word(self.models.len())
                                )
                            } else {
                                format!(
                                    "{} {} ({total_tris} tris)",
                                    self.models.len(),
                                    piece_word(self.models.len())
                                )
                            };
                            ui.label(
                                egui::RichText::new("·")
                                    .size(11.5)
                                    .color(MUTED.linear_multiply(0.5)),
                            );
                            ui.label(egui::RichText::new(summary).size(11.5).color(TEXT));
                        }
                    });
                });
            });
    }

    /// Walking through the slice like a flipbook. The transport lives with the
    /// step that owns the layers, so the plate is never described by two
    /// different sliders.
    fn playback_bar(&mut self, ctx: &egui::Context) {
        if self.tab != Tab::Slice {
            return;
        }
        egui::TopBottomPanel::bottom("playback")
            .exact_height(74.0)
            .frame(
                egui::Frame::none()
                    .fill(BAR)
                    .stroke(egui::Stroke::new(1.0_f32, PANEL_BORDER))
                    .inner_margin(egui::Margin::symmetric(14.0, 8.0)),
            )
            .show(ctx, |ui| {
                let n = self.slice.as_ref().map(|s| s.layers.len()).unwrap_or(0);
                // Plain rows: `horizontal_centered` fills the panel's height, which
                // pushes a second row out of the clip rect.
                ui.horizontal(|ui| {
                    if n == 0 {
                        ui.label(
                            egui::RichText::new("Slice the plate to step through the layers.")
                                .size(12.5)
                                .color(MUTED),
                        );
                        self.playback.playing = false;
                        return;
                    }
                    let mut cur = self.current_layer.min(n - 1);
                    let playing = self.playback.playing;
                    if transport_button(ui, if playing { icons::PAUSE } else { icons::PLAY }) {
                        self.playback.playing = !playing;
                        self.playback.left = self.playback.per_layer();
                        // Without a loop there is nothing to play from the last
                        // layer, so the play button starts the plate over.
                        if !playing && !self.playback.looping && cur + 1 >= n {
                            cur = 0;
                        }
                    }
                    if transport_button(ui, icons::SKIP_BACK) && cur > 0 {
                        cur -= 1;
                    }
                    if transport_button(ui, icons::SKIP_FORWARD) && cur + 1 < n {
                        cur += 1;
                    }
                    if ui
                        .add(
                            egui::Slider::new(&mut cur, 0..=(n - 1))
                                .show_value(false)
                                .trailing_fill(true),
                        )
                        .changed()
                    {
                        self.playback.playing = false;
                    }
                    self.current_layer = cur.min(n - 1);
                    let z = self.slice.as_ref().map(|s| s.layers[cur].z).unwrap_or(0.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "{} / {}   z {:.2} mm",
                            self.current_layer + 1,
                            n,
                            z
                        ))
                        .size(12.5)
                        .color(TEXT),
                    );
                });
                // How the flipbook runs: a speed row and the switch that decides
                // whether the last layer starts the plate over or ends playback.
                if n > 0 {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let mut speed = self.playback.speed;
                        ui.label(egui::RichText::new("Speed").size(11.5).color(MUTED));
                        for (&s, &real) in SPEEDS.iter().zip(REAL_SPEEDS.iter()) {
                            let on = (speed - s).abs() < 1e-3;
                            let each = BASE_PER_LAYER / real;
                            let hint = if each < 0.05 {
                                format!("about {:.0} layers a second", 1.0 / each)
                            } else {
                                format!("{each:.2} s per layer")
                            };
                            if transport_pill(ui, &speed_label(s), on, &hint) {
                                speed = s;
                            }
                        }
                        if (speed - self.playback.speed).abs() > 1e-3 {
                            self.playback.speed = speed;
                            self.playback.left = self.playback.per_layer();
                        }
                        ui.add_space(6.0);
                        let looping = self.playback.looping;
                        let hint = if looping {
                            "start over when the last layer has been shown"
                        } else {
                            "stop on the last layer"
                        };
                        if transport_pill(ui, "Loop", looping, hint) {
                            self.playback.looping = !looping;
                        }
                    });
                }
            });
    }

    /// Let playback advance on its own clock while the slice step is open.
    fn playback_tick(&mut self, ctx: &egui::Context) {
        let n = self.slice.as_ref().map(|s| s.layers.len()).unwrap_or(0);
        if !self.playback.playing || self.tab != Tab::Slice || n == 0 {
            return;
        }
        let dt = ctx.input(|i| i.stable_dt).min(0.25);
        self.playback.left -= dt;
        // Fast pills owe several layers a frame, so the walk catches up in one
        // tick instead of pinning every speed to the screen's frame rate.
        while self.playback.left <= 0.0 {
            self.playback.left += self.playback.per_layer();
            let (next, keep_going) = self.playback.step(self.current_layer.min(n - 1), n);
            self.current_layer = next;
            self.playback.playing = keep_going;
            if !keep_going {
                return;
            }
        }
        ctx.request_repaint_after(std::time::Duration::from_secs_f32(
            self.playback.left.max(0.0),
        ));
    }

    fn tool_strip(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("tools")
            .exact_width(68.0)
            .resizable(false)
            .frame(
                egui::Frame::none()
                    .fill(BAR)
                    .stroke(egui::Stroke::new(1.0_f32, PANEL_BORDER))
                    .inner_margin(egui::Margin::symmetric(6.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                let size = egui::vec2(56.0, 42.0);
                if icon_button(
                    ui,
                    icons::OPEN,
                    "Open",
                    &OPEN.tip("Open a model"),
                    false,
                    size,
                ) {
                    self.picker.open_models();
                }
                if icon_button(ui, icons::FIT, "Fit", &FIT.tip("Fit the view"), false, size) {
                    self.fit_view();
                }
                let on_prepare = self.tab == Tab::Prepare;
                if icon_button_when(
                    ui,
                    on_prepare,
                    icons::VALUES,
                    "Values",
                    &VALUES.tip("The numbers for this piece"),
                    self.show_values && on_prepare,
                    size,
                ) {
                    self.show_values = !self.show_values;
                }
                strip_divider(ui);
                for tool in Tool::ALL {
                    if icon_button(
                        ui,
                        tool.icon(),
                        tool.label(),
                        &tool.tip(),
                        self.tool == tool && (on_prepare || tool == Tool::View),
                        size,
                    ) {
                        self.select_tool(tool);
                    }
                }
                // What can be done to the picked pieces: the strip keeps
                // these next to the tools, so a copy or a mirror does not
                // mean opening a panel first.
                strip_divider(ui);
                let any_picked = !self.selection.is_empty();
                let (copy_tip, mirror_tip) = if any_picked {
                    (
                        "Copy the picked pieces, as many as asked for",
                        "Put a mirrored copy of each picked piece beside it, across an axis you pick",
                    )
                } else {
                    ("Pick a piece first", "Pick a piece first")
                };
                if icon_button_when(
                    ui,
                    any_picked,
                    icons::DUPLICATE,
                    "Copy…",
                    copy_tip,
                    self.copy_prompt,
                    size,
                ) {
                    self.copy_prompt = true;
                }
                if icon_button_when(
                    ui,
                    any_picked,
                    icons::MIRROR,
                    "Mirror",
                    mirror_tip,
                    self.mirror_prompt,
                    size,
                ) {
                    self.mirror_prompt = true;
                }
            });
    }

    /// Pick a tool, bringing the tab that belongs to it into view.
    fn select_tool(&mut self, tool: Tool) {
        self.cancel_gesture();
        self.tool = tool;
        if tool != Tool::View && self.tab != Tab::Prepare {
            self.tab = Tab::Prepare;
        }
    }

    // ---------------------------------------------------------------- panels

    /// Go to a step. The plate keeps its 3D view; only the Slices buttons ask
    /// for layers, and switching steps pauses the layer playback.
    fn open_step(&mut self, step: Tab) {
        self.cancel_gesture();
        self.tab = step;
        self.playback.playing = false;
    }

    /// A project knows where it lives, so the job file follows it there.
    fn sync_export_dir(&mut self, path: &Path) {
        if let Some(dir) = path.parent() {
            self.export.dir = dir.display().to_string();
        }
    }

    fn side_panel(&mut self, ctx: &egui::Context) {
        egui::SidePanel::right("side")
            .exact_width(344.0)
            .resizable(true)
            .frame(
                egui::Frame::none()
                    .fill(BG)
                    .stroke(egui::Stroke::new(1.0_f32, PANEL_BORDER))
                    .inner_margin(egui::Margin::symmetric(12.0, 10.0)),
            )
            .show(ctx, |ui| {
                // The bottom of the panel is where a wizard is walked, so it
                // holds still while the cards above it scroll.
                egui::TopBottomPanel::bottom("step_nav")
                    .exact_height(52.0)
                    .frame(egui::Frame::none().fill(BG))
                    .show_inside(ui, |ui| {
                        ui.add_space(6.0);
                        self.step_nav(ui);
                    });
                self.step_head(ui);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        match self.tab {
                            Tab::Prepare => self.prepare_tab(ui),
                            Tab::Supports => self.support_tab(ui),
                            Tab::Slice => self.slice_tab(ui),
                            Tab::Export => self.export_tab(ui),
                        }
                        ui.add_space(12.0);
                    });
            });
    }

    /// "Step 2 of 4 · Supports" and what the step is for.
    fn step_head(&mut self, ui: &mut egui::Ui) {
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            egui::Frame::none()
                .fill(ACCENT_BG)
                .rounding(egui::Rounding::same(5.0))
                .inner_margin(egui::Margin::symmetric(6.0, 2.0))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(format!("STEP {} OF 4", self.tab.number()))
                            .size(10.0)
                            .strong()
                            .color(egui::Color32::WHITE),
                    );
                });
            ui.label(
                egui::RichText::new(self.tab.purpose())
                    .size(11.0)
                    .color(MUTED),
            );
        });
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new(self.tab.title())
                .size(20.0)
                .color(TEXT)
                .strong(),
        );
        ui.add_space(8.0);
    }

    /// Back and Next, at the foot of every step.
    fn step_nav(&mut self, ui: &mut egui::Ui) {
        let back = self.tab.back();
        let next = self.tab.next();
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 8.0) * 0.44;
            let back_label = format!("{}  Back", icons::ARROW_LEFT);
            if nav_button(ui, &back_label, PILL, TEXT, width, back.is_some()) {
                if let Some(back) = back {
                    self.open_step(back);
                }
            }
            let walk = ui.available_width();
            match next {
                Some(next) => {
                    let label = format!("Next: {}  {}", next.title(), icons::ARROW_RIGHT);
                    if nav_button(ui, &label, ACCENT, egui::Color32::WHITE, walk, true) {
                        self.open_step(next);
                    }
                }
                None => {
                    nav_button(
                        ui,
                        &format!("{}  Ready to Export", icons::CHECK),
                        PILL,
                        MUTED,
                        walk,
                        false,
                    );
                }
            }
        });
    }

    fn prepare_tab(&mut self, ui: &mut egui::Ui) {
        card(ui, "On the plate", |ui| {
            ui.horizontal(|ui| {
                let count = self.models.len();
                ui.label(
                    egui::RichText::new(if count == 0 {
                        "No models loaded yet".to_string()
                    } else {
                        format!("{count} {} on the plate", piece_word(count))
                    })
                    .size(12.0)
                    .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(format!("{} Add Model…", icons::PLUS))
                                    .size(12.0)
                                    .color(TEXT),
                            )
                            .fill(PILL)
                            .rounding(egui::Rounding::same(7.0)),
                        )
                        .on_hover_text(OPEN.tip("Open an STL or OBJ model"))
                        .clicked()
                    {
                        self.picker.open_models();
                    }
                });
            });
            if !self.models.is_empty() {
                ui.add_space(4.0);
                let mut pick = None;
                for i in 0..self.models.len() {
                    let name = self.models[i].mesh.name.clone();
                    let tris = self.models[i].mesh.tris.len();
                    let (min, max) = self.models[i].bounds();
                    let sz = max - min;
                    let selected = self.selection.contains(i);
                    let row =
                        egui::Frame::none()
                            .fill(if selected { ACCENT_BG } else { PILL })
                            .stroke(egui::Stroke::new(
                                1.0_f32,
                                if selected { ACCENT } else { PILL_BORDER },
                            ))
                            .rounding(egui::Rounding::same(8.0))
                            .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(icons::CUBE).size(13.0).color(
                                        if selected {
                                            egui::Color32::WHITE
                                        } else {
                                            ACCENT
                                        },
                                    ));
                                    ui.label(
                                        egui::RichText::new(name).size(12.5).strong().color(
                                            if selected { egui::Color32::WHITE } else { TEXT },
                                        ),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{:.0}×{:.0}×{:.0} mm · {tris}t",
                                                    sz.x, sz.y, sz.z
                                                ))
                                                .size(10.5)
                                                .color(if selected {
                                                    egui::Color32::from_white_alpha(200)
                                                } else {
                                                    MUTED
                                                }),
                                            );
                                        },
                                    );
                                });
                            });
                    if row.response.interact(egui::Sense::click()).clicked() {
                        pick = Some(i);
                    }
                }
                if let Some(i) = pick {
                    self.cancel_gesture();
                    let additive = ui.input(|i| i.modifiers.shift || i.modifiers.command);
                    self.selection.click(Some(i), additive);
                }
                ui.add_space(2.0);
                let any_picked = !self.selection.is_empty();
                let mut select_all = false;
                let mut remove = false;
                ui.horizontal(|ui| {
                    let half = ((ui.available_width() - 6.0) * 0.5).max(50.0);
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("Select all").size(12.0))
                                .fill(PILL)
                                .rounding(egui::Rounding::same(7.0))
                                .min_size(egui::vec2(half, 26.0)),
                        )
                        .clicked()
                    {
                        select_all = true;
                    }
                    ui.add_enabled_ui(any_picked, |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new(format!("{} Remove", icons::DELETE))
                                        .size(12.0),
                                )
                                .fill(PILL)
                                .rounding(egui::Rounding::same(7.0))
                                .min_size(egui::vec2(ui.available_width(), 26.0)),
                            )
                            .clicked()
                        {
                            remove = true;
                        }
                    });
                });
                if select_all {
                    self.cancel_gesture();
                    self.selection.all(self.models.len());
                }
                if remove {
                    self.delete_selected();
                }
            }
        });

        card(ui, "Layout", |ui| {
            ui.label(
                egui::RichText::new(
                    "Spread the pieces out in a tidy grid, with room to peel them off the plate.",
                )
                .size(12.0)
                .color(MUTED),
            );
            if accent_button(
                ui,
                &format!("{}  Arrange all on the plate", icons::GRID),
                ui.available_width(),
            ) {
                self.arrange_all(true);
                self.fit_view();
            }
            let half = ((ui.available_width() - 6.0) * 0.5).max(60.0);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new(format!("{} Centre selected", icons::CROSSHAIR))
                                .size(12.0),
                        )
                        .fill(PILL)
                        .rounding(egui::Rounding::same(8.0))
                        .min_size(egui::vec2(half, 28.0)),
                    )
                    .on_hover_text("Centre the primary selected piece on the build plate")
                    .clicked()
                {
                    self.centre_selected();
                }
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new(format!("{} Align & space…", icons::ALIGN))
                                .size(12.0),
                        )
                        .fill(PILL)
                        .rounding(egui::Rounding::same(8.0))
                        .min_size(egui::vec2(ui.available_width(), 28.0)),
                    )
                    .on_hover_text(
                        "Align two or more picked pieces, distribute their centres, or set equal gaps",
                    )
                    .clicked()
                {
                    self.cancel_gesture();
                    self.show_align = true;
                }
            });

            if ui
                .add(
                    egui::Button::new(
                        egui::RichText::new(format!("{}  Drop onto the plate", icons::DROP))
                            .size(12.5),
                    )
                    .fill(PILL)
                    .rounding(egui::Rounding::same(8.0))
                    .min_size(egui::vec2(ui.available_width(), 28.0)),
                )
                .on_hover_text(
                    "Lower the picked pieces, or everything, until each one touches the plate",
                )
                .clicked()
            {
                self.drop_to_plate();
            }
            ui.label(
                egui::RichText::new("Pieces sit on the plate here; the support run lifts them by the gap when it needs to.")
                    .size(11.0)
                    .color(MUTED),
            );
        });

        card(ui, "Placement", |ui| {
            if self.models.is_empty() {
                ui.label(
                    egui::RichText::new("Nothing on the plate yet.")
                        .size(12.0)
                        .color(MUTED),
                );
                return;
            }
            let Some(idx) = self.selection.primary() else {
                ui.label(
                    egui::RichText::new("Click a piece on the plate or in the list above to inspect or transform it.")
                        .size(12.0)
                        .color(MUTED),
                );
                return;
            };
            let picked = self.selection.len();
            let title = if picked > 1 {
                format!("{} pieces picked", picked)
            } else {
                self.models[idx].mesh.name.clone()
            };
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(title).size(13.5).color(TEXT).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (min, max) = self.models[idx].bounds();
                    ui.label(
                        egui::RichText::new(format!(
                            "{:.1} × {:.1} × {:.1} mm",
                            max.x - min.x,
                            max.y - min.y,
                            max.z - min.z
                        ))
                        .size(11.0)
                        .color(ACCENT),
                    );
                });
            });
            // What can be done to the piece as a whole. A mirror is a placement,
            // not a new mesh, so it can be flipped back and forth freely.
            ui.horizontal(|ui| {
                let b = egui::vec2(38.0, 38.0);
                if icon_button(
                    ui,
                    icons::DUPLICATE,
                    "Copy",
                    &DUPLICATE.tip("Duplicate what is picked"),
                    false,
                    b,
                ) {
                    self.duplicate_selected();
                }
                for (axis, name) in ["X", "Y", "Z"].iter().enumerate() {
                    if icon_button_col(
                        ui,
                        icons::MIRROR,
                        name,
                        &format!("Mirror across {name}, keeping it where it is"),
                        AXIS_COL[axis],
                        b,
                    ) {
                        self.mirror_selected(axis);
                    }
                }
                if icon_button(
                    ui,
                    icons::DELETE,
                    "Delete",
                    &REMOVE.tip("Remove what is picked"),
                    false,
                    b,
                ) {
                    self.delete_selected();
                }
            });
            if self.models.get(idx).is_none() {
                return;
            }
            // Inline tool selector pills so you don't have to reach across to the left strip
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let w = ((ui.available_width() - 18.0) / 4.0).max(48.0);
                for tool in Tool::ALL {
                    if pill_button(
                        ui,
                        &format!("{} {}", tool.icon(), tool.label()),
                        self.tool == tool,
                        egui::vec2(w, 26.0),
                    ) {
                        self.select_tool(tool);
                    }
                }
            });
            let mut changed = false;
            let mut turn_delta = None;
            let mut drop = false;
            {
                let t = &mut self.models[idx].transform;
                match self.tool {
                    Tool::View => {
                        ui.label(
                            egui::RichText::new(
                                "Pick Move (G), Turn (R) or Scale (S) to show gizmo handles, or edit numbers in the floating Values card.",
                            )
                            .size(11.5)
                            .color(MUTED),
                        );
                    }
                    Tool::Move => {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("X").size(12.0).color(AXIS_COL[0]));
                            changed |= ui
                                .add(egui::DragValue::new(&mut t.pos.x).speed(0.5).suffix(" mm"))
                                .changed();
                            ui.label(egui::RichText::new("Y").size(12.0).color(AXIS_COL[1]));
                            changed |= ui
                                .add(egui::DragValue::new(&mut t.pos.y).speed(0.5).suffix(" mm"))
                                .changed();
                            ui.label(egui::RichText::new("Z").size(12.0).color(AXIS_COL[2]));
                            changed |= ui
                                .add(egui::DragValue::new(&mut t.pos.z).speed(0.2).suffix(" mm"))
                                .changed();
                        });
                    }
                    Tool::Turn => {
                        let before = t.rot_deg;
                        let mut x = before.x;
                        let mut y = before.y;
                        let mut z = before.z;
                        let mut turned = false;
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("X").size(12.0).color(AXIS_COL[0]));
                            turned |= ui
                                .add(egui::DragValue::new(&mut x).speed(1.0).suffix("°"))
                                .changed();
                            ui.label(egui::RichText::new("Y").size(12.0).color(AXIS_COL[1]));
                            turned |= ui
                                .add(egui::DragValue::new(&mut y).speed(1.0).suffix("°"))
                                .changed();
                            ui.label(egui::RichText::new("Z").size(12.0).color(AXIS_COL[2]));
                            turned |= ui
                                .add(egui::DragValue::new(&mut z).speed(1.0).suffix("°"))
                                .changed();
                        });
                        if turned {
                            turn_delta = Some(Vec3::new(x, y, z) - before);
                            changed = true;
                        }
                        if picked > 1 {
                            ui.label(
                                egui::RichText::new(
                                    "Every picked piece turns about its own centre.",
                                )
                                .size(11.0)
                                .color(MUTED),
                            );
                        }
                    }
                    Tool::Size => {
                        let same = (t.scale.x - t.scale.y).abs() < 1e-4
                            && (t.scale.y - t.scale.z).abs() < 1e-4;
                        let mut linked = same;
                        let mut s = t.scale.x;
                        ui.checkbox(
                            &mut linked,
                            egui::RichText::new("Same on every side").size(12.0),
                        );
                        if linked {
                            if ui
                                .add(egui::Slider::new(&mut s, 0.05..=5.0).logarithmic(true))
                                .changed()
                            {
                                t.scale = Vec3::new(s, s, s);
                                changed = true;
                            }
                        } else {
                            changed |= ui
                                .add(egui::Slider::new(&mut t.scale.x, 0.05..=5.0).text("X"))
                                .changed();
                            changed |= ui
                                .add(egui::Slider::new(&mut t.scale.y, 0.05..=5.0).text("Y"))
                                .changed();
                            changed |= ui
                                .add(egui::Slider::new(&mut t.scale.z, 0.05..=5.0).text("Z"))
                                .changed();
                        }
                    }
                }
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("Sit on the plate").size(12.0))
                            .fill(PILL)
                            .rounding(egui::Rounding::same(8.0))
                            .min_size(egui::vec2(ui.available_width(), 26.0)),
                    )
                    .clicked()
                {
                    drop = true;
                }
                let (min, max) = self.models[idx].bounds();
                let build = self.printers[self.printer_idx].build;
                let size = max - min;
                let too_big = size.x > build[0] || size.y > build[1] || size.z > build[2];
                if too_big {
                    ui.add_space(3.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "{} Bigger than the plate ({} × {} × {} mm).",
                            icons::WARNING,
                            build[0].round(),
                            build[1].round(),
                            build[2].round()
                        ))
                        .size(11.5)
                        .color(WARN),
                    );
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("Scale down to fit").size(12.0))
                                .fill(PILL)
                                .rounding(egui::Rounding::same(8.0))
                                .min_size(egui::vec2(ui.available_width(), 26.0)),
                        )
                        .clicked()
                    {
                        let (fx, fy, fz) = (
                            build[0] / size.x.max(0.01),
                            build[1] / size.y.max(0.01),
                            build[2] / size.z.max(0.01),
                        );
                        let f = fx.min(fy).min(fz).min(1.0) * 0.97;
                        let m = &mut self.models[idx];
                        m.transform.scale = m.transform.scale * f;
                        changed = true;
                    }
                }
            }
            if let Some(delta) = turn_delta {
                self.turn_selected_by(delta);
            }
            if changed {
                if matches!(self.tool, Tool::Move | Tool::Turn) {
                    let edited = if self.tool == Tool::Turn {
                        self.selection.pieces().to_vec()
                    } else {
                        vec![idx]
                    };
                    self.finish_model_edit(&edited, true);
                } else {
                    self.finish_shape_edit();
                }
            }
            if drop {
                self.drop_to_plate();
            }
        });

        let mut printer_changed = false;
        card(ui, "Printer", |ui| {
            self.printer_picker(ui, "printer_prepare", ui.available_width() - 8.0);
            let p = &self.printers[self.printer_idx];
            let (w, h) = p.native_res();
            let pixel = p.pixel_mm();
            ui.label(
                egui::RichText::new(format!(
                    "{:.1} × {:.1} × {:.0} mm  ·  {w} × {h} px ({:.3} mm/px)",
                    p.build[0], p.build[1], p.build[2], pixel[0]
                ))
                .size(11.5)
                .color(MUTED),
            );
            ui.label(
                egui::RichText::new(format!(
                    "{} · .{} · mirror {}/{}",
                    p.format.label(),
                    p.format.extension(),
                    if p.mirror[0] { "X" } else { "–" },
                    if p.mirror[1] { "Y" } else { "–" },
                ))
                .size(11.5)
                .color(ACCENT),
            );
            egui::CollapsingHeader::new(
                egui::RichText::new("Customize printer profile")
                    .size(11.5)
                    .color(MUTED),
            )
            .id_salt("customize_printer_profile")
            .show(ui, |ui| {
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("+ Duplicate profile").size(12.0))
                            .fill(PILL)
                            .rounding(egui::Rounding::same(7.0)),
                    )
                    .clicked()
                {
                    let mut p = self.printers[self.printer_idx].clone();
                    p.name = format!("{} copy", p.name);
                    self.printers.push(p);
                    let index = self.printers.len() - 1;
                    self.select_printer(index);
                }
                let p = &mut self.printers[self.printer_idx];
                small_label(ui, "Name");
                printer_changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut p.name).desired_width(ui.available_width()),
                    )
                    .changed();
                small_label(ui, "Build area (mm)");
                ui.horizontal(|ui| {
                    printer_changed |= ui
                        .add(
                            egui::DragValue::new(&mut p.build[0])
                                .speed(1.0)
                                .suffix(" X"),
                        )
                        .changed();
                    printer_changed |= ui
                        .add(
                            egui::DragValue::new(&mut p.build[1])
                                .speed(1.0)
                                .suffix(" Y"),
                        )
                        .changed();
                    printer_changed |= ui
                        .add(
                            egui::DragValue::new(&mut p.build[2])
                                .speed(1.0)
                                .suffix(" Z"),
                        )
                        .changed();
                });
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(p.note.clone())
                        .size(11.0)
                        .italics()
                        .color(MUTED),
                );
            });
        });
        if printer_changed {
            self.picture = None;
            self.layer_tex = None;
            self.layer_tex_key = None;
            self.touched();
        }
    }

    fn support_tab(&mut self, ui: &mut egui::Ui) {
        // `changed` waits for the mouse to be released (so sliders stay
        // smooth); nothing here rebuilds anything by itself — the plate is
        // marked out of date and the run happens when Generate Supports is pressed.
        let mut changed = false;
        let mut delete_all = false;
        let mut auto_all = false;
        let mut turned_off = false;
        let mut reset_defaults = false;

        // ------------------------------------------------------------ top
        card(ui, "Supports", |ui| {
            let was_on = self.settings.supports.enabled;
            ui.checkbox(
                &mut self.settings.supports.enabled,
                egui::RichText::new("Grow supports").size(13.5),
            );
            // The switch is not a settings change to re-run: turning it off puts
            // the pieces back down and throws the grown supports away (below),
            // and turning it on only makes the tab offer Generate Supports.
            if was_on && !self.settings.supports.enabled {
                turned_off = true;
            } else if !was_on && self.settings.supports.enabled {
                changed = true;
            }

            let s = &self.support.stats;
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{}", s.tips))
                        .size(19.0)
                        .color(TEXT)
                        .strong(),
                );
                ui.label(egui::RichText::new("tips").size(12.5).color(MUTED));
                let mut line = format!("· {} trunks · {} branches", s.trunks, s.branches);
                if s.on_model > 0 {
                    line.push_str(&format!(" · {} on the part", s.on_model));
                }
                ui.label(egui::RichText::new(line).size(11.5).color(MUTED));
            });
            if s.dropped > 0 {
                // A tip only goes unheld when nothing under it is clear all the
                // way up: it is the one number that says the supports are
                // incomplete, so it is said out loud rather than left in the
                // report.
                ui.label(
                    egui::RichText::new(format!(
                        "{} tips found nothing solid to stand on.",
                        s.dropped
                    ))
                    .size(11.5)
                    .color(WARN),
                );
            }
            if self.support_job.is_some() {
                busy_indicator(ui, "Growing supports…");
            } else if !self.settings.supports.enabled {
                ui.label(
                    egui::RichText::new("Supports are switched off, so nothing is grown.")
                        .size(11.5)
                        .color(WARN),
                );
            } else if self.support.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "Press Generate Supports to grow the supports for what is on the plate.",
                    )
                    .size(10.5)
                    .color(ACCENT),
                );
            } else if self.supports_stale() {
                ui.label(
                    egui::RichText::new(
                        "The plate has changed since this run — press Generate Supports again.",
                    )
                    .size(10.5)
                    .color(ACCENT),
                );
            }

            let mut preset = self.settings.supports.preset;
            // The preset is the strut weight and the density row is the count, so
            // each pill lights from its own number and clicking one never dims the
            // other row.
            ui.horizontal(|ui| small_label(ui, "Strut sizes"))
                .response
                .on_hover_text(
                    "Tip, branch, trunk and foot diameters. How many supports you get is the density row below.",
                );
            ui.horizontal(|ui| {
                for p in [Preset::Light, Preset::Medium, Preset::Heavy] {
                    let selected = preset == p;
                    let btn = egui::Button::new(egui::RichText::new(p.label()).size(12.5).color(
                        if selected {
                            egui::Color32::WHITE
                        } else {
                            MUTED
                        },
                    ))
                    .fill(if selected { ACCENT_BG } else { PILL })
                    .rounding(egui::Rounding::same(8.0))
                    .min_size(egui::vec2(86.0, 26.0));
                    if ui.add(btn).clicked() {
                        preset = p;
                    }
                }
            });
            if preset != self.settings.supports.preset {
                self.settings.supports.apply_preset(preset);
                changed = true;
            }

            // Density is the count knob: it writes the tip spacing and nothing
            // else, so it cannot fight with the strut sizes above. The slider
            // under it is the fine control.
            small_label(ui, "Density");
            ui.horizontal(|ui| {
                for density in Density::ALL {
                    let on = (self.settings.supports.touch_tip_distance - density.spacing()).abs()
                        < 0.05;
                    let btn = egui::Button::new(
                        egui::RichText::new(density.label())
                            .size(12.5)
                            .color(if on { egui::Color32::WHITE } else { MUTED }),
                    )
                    .fill(if on { ACCENT_BG } else { PILL })
                    .rounding(egui::Rounding::same(8.0))
                    .min_size(egui::vec2(86.0, 26.0));
                    if ui
                        .add(btn)
                        .on_hover_text(format!("about {:.0} mm between tips", density.spacing()))
                        .clicked()
                        && !on
                    {
                        self.settings.supports.touch_tip_distance = density.spacing();
                        changed = true;
                    }
                }
            });
            changed |= ui
                .add(
                    egui::Slider::new(&mut self.settings.supports.touch_tip_distance, 1.5..=12.0)
                        .text("spacing")
                        .suffix(" mm")
                        .step_by(0.1),
                )
                .on_hover_text("distance the generator aims for between tips")
                .changed();

            ui.add_space(4.0);
            let can_grow = self.settings.supports.enabled && self.support_job.is_none();
            let grown = !self.support.is_empty();
            ui.add_enabled_ui(can_grow, |ui| {
                if accent_button(
                    ui,
                    &format!("{}  Generate Supports", icons::MAGIC),
                    ui.available_width(),
                ) {
                    auto_all = true;
                }
            });
            ui.horizontal(|ui| {
                let half = ((ui.available_width() - 6.0) * 0.5).max(50.0);
                ui.add_enabled_ui(grown, |ui| {
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("Delete all").size(12.5))
                                .fill(PILL)
                                .rounding(egui::Rounding::same(8.0))
                                .min_size(egui::vec2(half, 26.0)),
                        )
                        .clicked()
                    {
                        delete_all = true;
                    }
                });
                if pill_button(
                    ui,
                    "Reset defaults",
                    false,
                    egui::vec2(ui.available_width(), 26.0),
                ) {
                    reset_defaults = true;
                }
            });
        });

        // ------------------------------------------------- height from platform
        card(ui, "Height from platform", |ui| {
            support_preview(ui, &self.settings.supports, SupportPreview::Height);
            ui.add_enabled_ui(self.settings.supports.enabled, |ui| {
                let gap = ui
                    .add(
                        egui::Slider::new(
                            &mut self.settings.supports.height_from_platform,
                            0.0..=40.0,
                        )
                        .text("lift")
                        .suffix(" mm")
                        .step_by(0.5),
                    )
                    .changed();
                changed |= gap;
                if gap {
                    // moving the slider moves the pieces straight away, so the
                    // effect is visible even before the supports regrow
                    self.apply_gap();
                    self.refresh_world();
                    self.touched();
                }
                ui.label(
                    egui::RichText::new(format!(
                        "The model's lowest point sits {:.1} mm above the platform. Every \
                         support has to span that gap, so this is also how tall the \
                         support stems are.",
                        self.settings.supports.height_from_platform
                    ))
                    .size(10.5)
                    .color(MUTED),
                );
                ui.horizontal(|ui| {
                    for (label, mm) in [("On plate", 0.0f32), ("5 mm", 5.0), ("10 mm", 10.0)] {
                        if pill_button(
                            ui,
                            label,
                            (self.settings.supports.height_from_platform - mm).abs() < 0.01,
                            egui::vec2(74.0, 24.0),
                        ) {
                            self.settings.supports.height_from_platform = mm;
                            self.apply_gap();
                            self.refresh_world();
                            changed = true;
                        }
                    }
                });
            });
        });

        // ------------------------------------------------------------- base
        card(ui, "Base", |ui| {
            support_preview(ui, &self.settings.supports, SupportPreview::Base);
            ui.add_enabled_ui(self.settings.supports.enabled, |ui| {
                let add = ui
                    .checkbox(
                        &mut self.settings.supports.base.enabled,
                        egui::RichText::new("Add a base plate under the feet").size(12.5),
                    )
                    .changed();
                changed |= add;
                ui.add_enabled_ui(self.settings.supports.base.enabled, |ui| {
                    changed |= ui
                        .add(
                            egui::Slider::new(
                                &mut self.settings.supports.base.plate_thickness,
                                0.2..=2.0,
                            )
                            .text("thickness")
                            .suffix(" mm")
                            .step_by(0.05),
                        )
                        .changed();
                    changed |= ui
                        .add(
                            egui::Slider::new(&mut self.settings.supports.base.margin, 0.0..=5.0)
                                .text("margin")
                                .suffix(" mm")
                                .step_by(0.1),
                        )
                        .changed();
                    changed |= ui
                        .add(
                            egui::Slider::new(
                                &mut self.settings.supports.base.chamfer_deg,
                                15.0..=75.0,
                            )
                            .text("edge lip")
                            .suffix("°"),
                        )
                        .on_hover_text(
                            "How much thicker the pad's rim stands than its middle. The \
                             edge keeps the pad's full height; the top slopes down \
                             toward the middle by this angle, the way the reference \
                             slicer's pads carry a lip so the first peel never \
                             grabs a feathered edge.",
                        )
                        .changed();
                    changed |= ui
                        .add(
                            egui::Slider::new(&mut self.settings.supports.foot_diameter, 1.5..=8.0)
                                .text("foot Ø")
                                .suffix(" mm")
                                .step_by(0.1),
                        )
                        .changed();
                });
                let plates = self.support.plates.len();
                ui.label(
                    egui::RichText::new(if self.settings.supports.base.enabled {
                        format!(
                            "{plates} pad{} under {} feet. Pads merge only where feet \
                             touch, none grows past a 30 mm square, and every pad \
                             keeps its full-thickness rim.",
                            if plates == 1 { "" } else { "s" },
                            self.support.feet.len()
                        )
                    } else {
                        "No pads: the feet stand on the platform on their own.".to_string()
                    })
                    .size(10.5)
                    .color(MUTED),
                );
            });
        });

        // --------------------------------------------------------- one tip
        card(ui, "One tip", |ui| {
            support_preview(ui, &self.settings.supports, SupportPreview::Tip);
            ui.add_enabled_ui(self.settings.supports.enabled, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Shape").size(11.5).color(MUTED));
                    for (shape, name) in [(TipShape::Cone, "Cone"), (TipShape::Cylinder, "Pin")] {
                        let on = self.settings.supports.tip.shape == shape;
                        let btn =
                            egui::Button::new(egui::RichText::new(name).size(12.5).color(if on {
                                egui::Color32::WHITE
                            } else {
                                MUTED
                            }))
                            .fill(if on { ACCENT_BG } else { PILL })
                            .rounding(egui::Rounding::same(8.0))
                            .min_size(egui::vec2(66.0, 24.0));
                        if ui.add(btn).clicked() && !on {
                            self.settings.supports.tip.shape = shape;
                            changed = true;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Contact").size(11.5).color(MUTED));
                    for (shape, name) in
                        [(ContactShape::None, "None"), (ContactShape::Ball, "Ball")]
                    {
                        let on = self.settings.supports.tip.contact_shape == shape;
                        let btn =
                            egui::Button::new(egui::RichText::new(name).size(12.5).color(if on {
                                egui::Color32::WHITE
                            } else {
                                MUTED
                            }))
                            .fill(if on { ACCENT_BG } else { PILL })
                            .rounding(egui::Rounding::same(8.0))
                            .min_size(egui::vec2(66.0, 24.0));
                        if ui.add(btn).clicked() && !on {
                            self.settings.supports.tip.contact_shape = shape;
                            changed = true;
                        }
                    }
                });
                changed |= ui
                    .add(
                        egui::Slider::new(
                            &mut self.settings.supports.tip.upper_diameter,
                            0.2..=1.6,
                        )
                        .text("upper Ø")
                        .suffix(" mm")
                        .step_by(0.05),
                    )
                    .changed();
                changed |= ui
                    .add(
                        egui::Slider::new(
                            &mut self.settings.supports.tip.lower_diameter,
                            0.4..=3.0,
                        )
                        .text("lower Ø")
                        .suffix(" mm")
                        .step_by(0.05),
                    )
                    .changed();
                changed |= ui
                    .add(
                        egui::Slider::new(&mut self.settings.supports.tip.length, 1.0..=8.0)
                            .text("length")
                            .suffix(" mm")
                            .step_by(0.1),
                    )
                    .changed();
                changed |= ui
                    .add(
                        egui::Slider::new(&mut self.settings.supports.tip.contact_depth, 0.0..=1.0)
                            .text("sinks in")
                            .suffix(" mm")
                            .step_by(0.05),
                    )
                    .changed();
                ui.add_enabled_ui(
                    self.settings.supports.tip.contact_shape == ContactShape::Ball,
                    |ui| {
                        changed |= ui
                            .add(
                                egui::Slider::new(
                                    &mut self.settings.supports.tip.contact_diameter,
                                    0.2..=2.0,
                                )
                                .text("contact Ø")
                                .suffix(" mm")
                                .step_by(0.05),
                            )
                            .changed();
                    },
                );
            });
        });

        // ------------------------------------------------- where they grow
        card(ui, "Where they grow", |ui| {
            support_preview(ui, &self.settings.supports, SupportPreview::Grow);
            ui.add_enabled_ui(self.settings.supports.enabled, |ui| {
                changed |= ui
                    .add(
                        egui::Slider::new(
                            &mut self.settings.supports.overhang_angle_deg,
                            5.0..=80.0,
                        )
                        .text("overhang")
                        .suffix("°"),
                    )
                    .changed();
                changed |= ui
                    .checkbox(
                        &mut self.settings.supports.overhangs_only,
                        egui::RichText::new("Only steep overhangs").size(12.5),
                    )
                    .on_hover_text(
                        "Checked (the default), only faces steeper than the angle above get \
                         support. Unchecked, every face that points down gets support — shallow \
                         slopes and flat undersides included.",
                    )
                    .changed();
                ui.checkbox(
                    &mut self.show_debug,
                    egui::RichText::new("Show overhang faces").size(12.5),
                );
            });
            ui.label(
                egui::RichText::new(
                    "Where a face counts as overhanging enough to hold up. The distance between \
                     tips is set by Density at the top of the tab. Red faces are the ones that \
                     get a support.",
                )
                .size(11.5)
                .color(MUTED),
            );
        });

        // ------------------------------------------------- branches & trunks
        card(ui, "Branches & trunks", |ui| {
            support_preview(ui, &self.settings.supports, SupportPreview::Branch);
            ui.add_enabled_ui(self.settings.supports.enabled, |ui| {
                changed |= ui
                    .add(
                        egui::Slider::new(
                            &mut self.settings.supports.branch_angle_deg,
                            10.0..=80.0,
                        )
                        .text("branch angle")
                        .suffix("°"),
                    )
                    .changed();
                changed |= ui
                    .add(
                        egui::Slider::new(&mut self.settings.supports.branch_diameter, 0.4..=2.5)
                            .text("branch Ø")
                            .suffix(" mm")
                            .step_by(0.05),
                    )
                    .changed();
                changed |= ui
                    .add(
                        egui::Slider::new(&mut self.settings.supports.trunk_diameter, 0.8..=4.0)
                            .text("trunk Ø")
                            .suffix(" mm")
                            .step_by(0.05),
                    )
                    .changed();
            });
        });

        card(ui, "Last run", |ui| {
            let note = if self.support_note.is_empty() {
                "Nothing generated yet.".to_string()
            } else {
                self.support_note.clone()
            };
            ui.label(
                egui::RichText::new(note)
                    .size(10.5)
                    .color(MUTED)
                    .monospace(),
            );
            ui.label(
                egui::RichText::new(
                    "Generate Supports rebuilds supports. Moving or turning a piece deletes its supports \
                     and drops it onto the plate; deleting a piece deletes its supports too.",
                )
                .size(10.5)
                .color(MUTED),
            );
        });

        if reset_defaults {
            // The switch belongs to the view, not to the numbers: a reset puts
            // the sliders and presets back without silently turning supports on
            // or off.
            let enabled = self.settings.supports.enabled;
            self.settings.supports = supports::SupportConfig::default();
            self.settings.supports.enabled = enabled;
            if self.apply_gap() {
                self.touched();
            }
            self.refresh_world();
            changed = true;
        }
        if delete_all {
            self.clear_supports();
        }
        if turned_off {
            // The pieces came back down, so their placement changed too, and
            // what was grown under the old setting is no longer wanted.
            self.drop_all_to_plate();
            self.refresh_world();
            self.touched();
            self.clear_supports();
        }
        if auto_all {
            if changed {
                self.settings_touched();
            }
            self.start_supports();
            self.mode = ViewMode::Solid;
        } else if changed {
            // Settings changed: what is on screen was made with the old ones.
            self.settings_touched();
        }
    }

    fn slice_tab(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        card(ui, "View", |ui| {
            let width = ((ui.available_width() - 6.0) * 0.5).max(50.0);
            ui.horizontal(|ui| {
                if pill_button(
                    ui,
                    &format!("{}  3D Cross-Section", icons::CUBE),
                    self.mode == ViewMode::Solid,
                    egui::vec2(width, 28.0),
                ) {
                    self.mode = ViewMode::Solid;
                }
                if pill_button(
                    ui,
                    &format!("{}  Sliced Contours", icons::LAYERS),
                    self.mode == ViewMode::Sliced,
                    egui::vec2(width, 28.0),
                ) {
                    self.mode = ViewMode::Sliced;
                }
            });
        });

        card(ui, "Cross-section view", |ui| {
            if self.slice.is_none() {
                ui.label(
                    egui::RichText::new("Nothing is sliced yet.")
                        .size(12.5)
                        .color(MUTED),
                );
                return;
            }
            self.layer_preview(ui);
            let n = self.slice.as_ref().map(|s| s.layers.len()).unwrap_or(0);
            let cur = self.current_layer.min(n.saturating_sub(1));
            let z = self
                .slice
                .as_ref()
                .map(|s| s.layers.get(cur).map(|l| l.z).unwrap_or(0.0))
                .unwrap_or(0.0);
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("Layer {} of {}", cur + 1, n))
                        .size(12.0)
                        .strong()
                        .color(TEXT),
                );
                if self.playback.playing {
                    ui.label(egui::RichText::new("· playing").size(11.0).color(ACCENT));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!("z = {z:.2} mm"))
                            .size(11.5)
                            .color(ACCENT),
                    );
                });
            });
        });

        card(ui, "Slice", |ui| {
            let slicing = self.slice_job.is_some();
            let growing = self.support_job.is_some();
            ui.add_enabled_ui(!slicing && !growing, |ui| {
                if accent_button(
                    ui,
                    &format!("{}  Slice now", icons::LAYERS),
                    ui.available_width(),
                ) {
                    self.start_slice();
                }
            });
            if slicing {
                busy_indicator(ui, "Slicing…");
            } else if growing {
                busy_indicator(ui, "Growing supports…");
            }
            if self.slice_stale() {
                ui.label(
                    egui::RichText::new(format!(
                        "{} The plate or settings changed since this slice.",
                        icons::WARNING
                    ))
                    .size(11.0)
                    .color(WARN),
                );
            }
            if let Some(sl) = &self.slice {
                let n = sl.layers.len();
                let mins = self.settings.estimated_minutes(n);
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("{n}"))
                            .size(20.0)
                            .color(TEXT)
                            .strong(),
                    );
                    ui.label(egui::RichText::new("layers").size(12.5).color(MUTED));
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "{} ≈ {:.0} h {:.0} min",
                            icons::TIMER,
                            (mins / 60.0).floor(),
                            mins % 60.0
                        ))
                        .size(12.5)
                        .color(GOOD),
                    );
                });
            }
        });

        card(ui, "Layer & exposure", |ui| {
            changed |= self.layer_exposure_fields(ui);
        });
        if changed {
            self.settings_touched();
        }
    }

    fn layer_exposure_fields(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        changed |= le_row(
            ui,
            "Layer height",
            &mut self.settings.layer_height,
            0.01..=0.2,
            0.005,
            " mm",
            3,
        );
        changed |= le_row(
            ui,
            "Initial exposure",
            &mut self.settings.bottom_exposure,
            5.0..=90.0,
            0.5,
            " s",
            1,
        );
        changed |= le_row(
            ui,
            "Exposure time",
            &mut self.settings.exposure,
            0.5..=15.0,
            0.1,
            " s",
            1,
        );
        changed |= le_row(
            ui,
            "Rising height",
            &mut self.settings.rising_height,
            0.0..=40.0,
            0.5,
            " mm",
            1,
        );
        changed |= le_row(
            ui,
            "Motor speed",
            &mut self.settings.motor_speed,
            20.0..=600.0,
            5.0,
            " mm/min",
            1,
        );
        changed |= le_row(
            ui,
            "Light-off delay",
            &mut self.settings.light_off_delay,
            0.0..=20.0,
            0.1,
            " s",
            1,
        );
        let before_bottom = self.settings.bottom_layers;
        ui.label(
            egui::RichText::new("Bottom exposure layers")
                .size(12.0)
                .color(TEXT),
        );
        changed |= ui
            .horizontal(|ui| {
                let slider_w = (ui.available_width() - 84.0).max(30.0);
                let mut row = ui
                    .add_sized(
                        egui::vec2(slider_w, 22.0),
                        egui::Slider::new(&mut self.settings.bottom_layers, 0..=20)
                            .show_value(false)
                            .step_by(1.0),
                    )
                    .changed();
                row |= ui
                    .add_sized(
                        egui::vec2(78.0, 20.0),
                        egui::DragValue::new(&mut self.settings.bottom_layers)
                            .speed(1.0)
                            .range(0..=20),
                    )
                    .changed();
                row && self.settings.bottom_layers != before_bottom
            })
            .inner;
        changed
    }

    /// The mask of the layer on show, one byte per texel, or nothing when the
    /// layer does not exist. The picture on screen is only ever built from a
    /// mask that is real, which is why this is apart from the texture.
    fn layer_mask(&self, w: usize, h: usize) -> Option<Vec<u8>> {
        let build = self.printers[self.printer_idx].build;
        let min = [-build[0] * 0.5, -build[1] * 0.5];
        let max = [build[0] * 0.5, build[1] * 0.5];
        let layer = self.slice.as_ref()?.layers.get(self.current_layer)?;
        let mut buf = Vec::new();
        slicer::fill_mask(layer, min, max, w, h, &mut buf);
        Some(buf)
    }

    /// A flat mesh covering every lit texel of the current layer. Drawn at the
    /// cut plane, it gives a cross-section a solid face instead of showing the
    /// inside of the model and support shells.
    fn cut_cap_mesh(&self, cut: f32) -> Option<Mesh> {
        let build = self.printers[self.printer_idx].build;
        let min = [-build[0] * 0.5, -build[1] * 0.5];
        let max = [build[0] * 0.5, build[1] * 0.5];
        let layer = self.slice.as_ref()?.layers.get(self.current_layer)?;
        // The cap is the layer's own spans as flat rectangles, not a
        // screen-resolution picture of it: no texel grid, no growing, and
        // straight walls cost one quad however tall they are.
        let rects = slicer::cap_rects(layer, min, max, 0.05);
        let mut m = Mesh {
            name: "cross-section".into(),
            ..Default::default()
        };
        for [x0, y0, x1, y1] in rects {
            let base = m.verts.len() as u32;
            let z = cut + 0.002;
            m.verts.push(Vec3::new(x0, y0, z));
            m.verts.push(Vec3::new(x1, y0, z));
            m.verts.push(Vec3::new(x1, y1, z));
            m.verts.push(Vec3::new(x0, y1, z));
            m.tris.push([base, base + 1, base + 2]);
            m.tris.push([base, base + 2, base + 3]);
        }
        Some(m)
    }

    fn layer_preview(&mut self, ui: &mut egui::Ui) {
        let build = self.printers[self.printer_idx].build;
        let w = (ui.available_width().max(80.0)) as usize;
        let h = ((w as f32 * build[1] / build[0].max(1.0)).round() as usize).max(20);
        let key = (self.slice_gen, self.current_layer, w);
        let stale = self.layer_tex_key != Some(key);
        if stale {
            match self.layer_mask(w, h) {
                Some(buf) => {
                    // The screen is either lit or it is not, so the picture is
                    // shown the same way a slicer shows it: white where the
                    // resin cures.
                    let mut pixels = Vec::with_capacity(w * h);
                    for v in &buf {
                        let c = *v;
                        pixels.push(egui::Color32::from_rgb(c, c, c));
                    }
                    let img = egui::ColorImage {
                        size: [w, h],
                        pixels,
                    };
                    match &mut self.layer_tex {
                        Some(t) => t.set(img, egui::TextureOptions::NEAREST),
                        None => {
                            self.layer_tex = Some(ui.ctx().load_texture(
                                "layer",
                                img,
                                egui::TextureOptions::NEAREST,
                            ))
                        }
                    }
                }
                // Nothing has been cut for this layer, so there is no picture
                // to keep: a texture whose texel count does not match its size
                // is a panic inside egui.
                None => self.layer_tex = None,
            }
            self.layer_tex_key = Some(key);
        }
        let size = egui::vec2(w as f32, h as f32);
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, egui::Rounding::same(6.0), egui::Color32::BLACK);
        if let Some(t) = &self.layer_tex {
            ui.painter().image(
                t.id(),
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
    }

    fn export_tab(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        let printer = &self.printers[self.printer_idx];
        let output_format = self
            .export
            .format
            .filter(|format| printer.supports_format(*format))
            .unwrap_or(printer.format);
        let available_formats = printer.formats.clone();
        let native = printer.native_res();
        let x1_pixel_pair = output_format == config::JobFormat::CxdlpV4
            && (printer.machine_name.eq_ignore_ascii_case("HALOT-X1")
                || printer.machine_name.eq_ignore_ascii_case("R009")
                || native == (15120, 6230));
        let ready = {
            let busy = self.export.rx.is_some();
            let layers = self.slice.as_ref().map(|s| s.layers.len()).unwrap_or(0);
            !busy && layers > 0 && !self.out_of_date() && !self.picker.busy()
        };
        card(ui, "Job file", |ui| {
            ui.label(
                egui::RichText::new(output_format.label())
                    .size(13.5)
                    .color(TEXT)
                    .strong(),
            );
            ui.label(
                egui::RichText::new(format!(
                    "{} × {} px · .{}",
                    native.0,
                    native.1,
                    output_format.extension()
                ))
                .size(12.0)
                .color(ACCENT),
            );
            if let Some(sl) = &self.slice {
                let n = sl.layers.len();
                if n > 0 {
                    let mins = self.settings.estimated_minutes(n);
                    ui.label(
                        egui::RichText::new(format!(
                            "{n} layers ({:.3} mm) · ≈ {:.0} h {:.0} min",
                            self.settings.layer_height,
                            (mins / 60.0).floor(),
                            mins % 60.0
                        ))
                        .size(11.5)
                        .color(GOOD),
                    );
                }
            }
            if x1_pixel_pair {
                ui.label(
                    egui::RichText::new(
                        "HALOT-X1 job files use the newer pixel-pair RLE; UVtools cannot open them yet, but the printer takes them.",
                    )
                    .size(10.5)
                    .color(MUTED),
                );
            }
            if available_formats.len() > 1 {
                small_label(ui, "Compatible job format");
                egui::ComboBox::from_id_salt("export_format")
                    .selected_text(output_format.label())
                    .width(ui.available_width() - 8.0)
                    .show_ui(ui, |ui| {
                        for format in available_formats {
                            if ui
                                .selectable_label(
                                    format == output_format,
                                    format!(".{} · {}", format.extension(), format.label()),
                                )
                                .clicked()
                            {
                                self.export.format = Some(format);
                                self.record_change();
                            }
                        }
                    });
            }
            ui.label(
                egui::RichText::new(
                    "One save dialog chooses both the file name and the folder; the extension is added automatically.",
                )
                .size(11.5)
                .color(MUTED),
            );
            ui.add_space(6.0);
            ui.add_enabled_ui(ready, |ui| {
                if accent_button(
                    ui,
                    &format!("{}  Export job file…", icons::EXPORT),
                    ui.available_width(),
                ) {
                    self.picker.export_job(
                        &self.export.stem,
                        output_format.extension(),
                        output_format.label(),
                        Some(PathBuf::from(self.export.dir.trim())),
                    );
                }
            });
            if self.picker.busy() {
                ui.label(
                    egui::RichText::new("Waiting for the file dialog…")
                        .size(11.5)
                        .color(MUTED),
                );
            }
            ui.label(
                egui::RichText::new(
                    "The LCD resolution always stays native. Format choices are limited to those accepted by this printer profile.",
                )
                .size(11.0)
                .color(MUTED),
            );
        });

        card(ui, "Layer & exposure", |ui| {
            changed |= self.layer_exposure_fields(ui);
        });

        card(ui, "Export", |ui| {
            let busy = self.export.rx.is_some();
            let sliced = self.slice.is_some();
            let fresh = !self.out_of_date();
            if !sliced {
                ui.label(
                    egui::RichText::new(
                        "Nothing has been sliced yet. The Slice tab makes the layers a job file is written from.",
                    )
                    .size(10.5)
                    .color(ACCENT),
                );
            } else if !fresh {
                let growing = self.supports_stale();
                ui.label(
                    egui::RichText::new(if growing {
                        "The plate has moved on since this slice: the supports need to grow again before a job file can be written."
                    } else {
                        "The settings have changed since this slice. Slice again before writing a job file."
                    })
                    .size(10.5)
                    .color(ACCENT),
                );
                // The way back onto the freshest slice sits right here, so
                // being stale never strands the tab.
                let running = self.slice_job.is_some() || self.support_job.is_some();
                ui.add_enabled_ui(!running, |ui| {
                    let label = if growing {
                        "Grow supports and slice"
                    } else {
                        "Slice again"
                    };
                    if accent_button(ui, label, ui.available_width()) {
                        if growing {
                            self.start_supports();
                        } else {
                            self.start_slice();
                        }
                    }
                });
            }
            if busy {
                ui.add(egui::ProgressBar::new(self.export.progress).show_percentage());
                let cancelling = self
                    .export
                    .cancel
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::Relaxed));
                let note = if cancelling {
                    "Cancelling…".to_string()
                } else {
                    self.export.note.clone()
                };
                ui.horizontal(|ui| {
                    // The button claims its side first, so the note never
                    // crowds it out of the card.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if nav_button(ui, "Cancel", PILL, TEXT, 78.0, !cancelling) {
                            self.cancel_export();
                        }
                        ui.label(egui::RichText::new(&note).size(11.5).color(MUTED));
                    });
                });
            }
            if !self.export.result.is_empty() {
                ui.label(
                    egui::RichText::new(&self.export.result)
                        .size(11.5)
                        .color(GOOD),
                );
            }
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "Writers follow documented open-source format layouts. Test a short print on your machine before a long job.",
                )
                .size(11.5)
                .italics()
                .color(WARN),
            );
        });
        if changed {
            self.settings_touched();
        }
    }

    fn central(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::from_rgb(14, 16, 20)))
            .show(ctx, |ui| {
                let size = ui.available_size();
                let (resp, painter) = ui.allocate_painter(size, egui::Sense::click_and_drag());
                let rect = resp.rect;
                self.view_rect = Some(rect);
                let w = rect.width().max(32.0);
                let h = rect.height().max(32.0);

                // Everything the pointer does is decided in one place; this
                // only carries out what it says.
                let probe = render::View::new(&self.cam, w, h);
                let gizmo = self.gizmo_for();
                let raw_pointer = input::Pointer::read(&resp);
                let pointer = raw_pointer.in_view(rect);
                let navigation = nav_cube::NavCube::new(&probe, rect);
                let over_navigation = navigation.contains(raw_pointer.pos);
                // The lens and view-mode chips are painted last, over the picture,
                // but their boxes are known now: a click on one must not also turn
                // or pick the plate behind it.
                let empty_cta = if self.models.is_empty() {
                    Some(empty_plate_cta_rect(rect))
                } else {
                    None
                };
                let over_chips = raw_pointer.pos.is_some_and(|p| {
                    viewport_chips(rect)
                        .iter()
                        .any(|(chip, _)| chip.contains(p))
                        || empty_cta.is_some_and(|r| r.contains(p))
                });
                let over_controls = over_navigation || over_chips;
                let drag_active = self.input.is_dragging();
                let face_click = if raw_pointer.primary_pressed && !drag_active {
                    navigation.hit(raw_pointer.pos)
                } else {
                    None
                };
                let home_click = raw_pointer.primary_pressed
                    && !drag_active
                    && navigation.home_hit(raw_pointer.pos);
                let hover = pointer.pos.filter(|_| resp.hovered() && !over_controls);
                let hover_handle = match &self.grab {
                    Some(g) => Some(g.handle),
                    None => hover.and_then(|p| gizmo.as_ref().and_then(|g| g.hit(&probe, p))),
                };
                if let Some(face) = face_click {
                    self.cam.align_eye_to(face.direction());
                    self.status = format!("{} view", face.label());
                    self.cancel_gesture();
                }
                if home_click {
                    self.cam.home();
                    self.fit_view();
                    self.status = "Home view".into();
                }
                let actions = if over_controls && !drag_active {
                    Vec::new()
                } else {
                    // Existing drags still receive updates and, critically,
                    // their release when the pointer is over the view cube.
                    self.input.update(pointer, gizmo.as_ref(), &probe)
                };
                for action in actions {
                    match action {
                        input::Action::Click { at, additive } => {
                            self.click_in_view(at, w, h, additive);
                        }
                        input::Action::Marquee { area } => self.marquee = Some(area),
                        input::Action::MarqueeEnd { area, additive } => {
                            self.marquee = None;
                            self.select_in(area, &probe, additive);
                        }
                        input::Action::MarqueeCancel => self.marquee = None,
                        input::Action::Orbit(d) => {
                            self.cam.yaw -= d.x * 0.008;
                            self.cam.pitch = (self.cam.pitch + d.y * 0.008).clamp(-1.45, 1.45);
                        }
                        input::Action::Pan(d) => {
                            let scale =
                                2.0 * self.cam.dist * (self.cam.fov_deg.to_radians() * 0.5).tan()
                                    / h;
                            self.cam.target = self.cam.target
                                + probe.right * (-d.x * scale)
                                + probe.up * (d.y * scale);
                        }
                        input::Action::Grab { handle, .. } => self.grab_handles(handle),
                        input::Action::Drag { change } => self.drag_handles(change),
                        input::Action::Release => {
                            // a change to a piece needs its supports rebuilt;
                            // looking around never does
                            if self.grab.take().is_some() {
                                self.touched();
                            }
                        }
                    }
                }
                if over_controls {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                } else {
                    ctx.set_cursor_icon(self.input.cursor(gizmo.as_ref(), &probe, pointer.pos));
                }
                // the wheel zooms while the pointer is over the view
                if resp.hovered() && !over_controls {
                    let scroll = ui.input(|i| i.smooth_scroll_delta.y);
                    if scroll.abs() > 0.1 {
                        self.cam.dist =
                            (self.cam.dist * (1.0 - scroll * 0.0015)).clamp(25.0, 2500.0);
                    }
                }

                let build = self.printers[self.printer_idx].build;
                // On the slice tab the 3D view grows with the layer slider:
                // everything above the top of the current layer is cut away,
                // and the current contour is drawn on the cut.
                let cut = if self.tab == Tab::Slice && self.mode == ViewMode::Solid {
                    self.slice.as_ref().and_then(|slice| {
                        let layer = slice.layers.get(self.current_layer)?;
                        Some(layer.z + slice.layer_height * 0.5)
                    })
                } else {
                    None
                };
                let pixels_per_point = ctx.pixels_per_point();
                let key = PictureKey {
                    size: (w.max(64.0), h.max(64.0)),
                    pixels: [
                        (w * pixels_per_point).round().max(1.0) as u32,
                        (h * pixels_per_point).round().max(1.0) as u32,
                    ],
                    cam: self.cam,
                    mode: self.mode,
                    cross_section: cut.is_some(),
                    layer: self.current_layer,
                    picked: picked_fingerprint(self.selection.pieces()),
                    world: self.world_gen,
                    cut: self.slice_gen,
                    debug: self.show_debug,
                };
                if self.picture.as_ref().is_none_or(|p| p.key != key) {
                    let cut_cap = cut.and_then(|cut| self.cut_cap_mesh(cut));
                    let scene = Scene {
                        models: &self.world,
                        selection: self.selection.pieces(),
                        support_mesh: Some(&self.support_mesh),
                        cut_cap: cut_cap.as_ref(),
                        overhang: if self.show_debug {
                            Some(&self.support.debug_mesh)
                        } else {
                            None
                        },
                        islands: if self.show_debug {
                            &self.support.debug_islands
                        } else {
                            &[]
                        },
                        build,
                        mode: self.mode,
                        slice: self.slice.as_ref(),
                        current_layer: self.current_layer,
                        cut,
                        show_plate: true,
                    };
                    let state = frame.wgpu_render_state().expect("wgpu is enabled");
                    let gpu = self
                        .gpu
                        .get_or_insert_with(|| gpu_render::GpuRenderer::new(&state.device));
                    let view = render::View::new(&self.cam, key.size.0, key.size.1);
                    let id = gpu.render(
                        state,
                        &scene,
                        &view,
                        key.pixels,
                        gpu_render::SceneRevision {
                            models: key.world,
                            derived: key.cut,
                        },
                    );
                    match &mut self.picture {
                        Some(p) => {
                            p.tex = id;
                            p.key = key;
                        }
                        None => {
                            self.picture = Some(Picture { key, tex: id });
                        }
                    }
                }
                if let Some(p) = &self.picture {
                    let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                    painter.image(p.tex, rect, uv, egui::Color32::WHITE);
                }
                // Handles and the marquee are worked out in view pixels; the
                // panel's corner offset is added here, once.
                let origin = rect.min.to_vec2();
                let draw_view = render::View::new(&self.cam, w, h);
                if let Some(g) = &gizmo {
                    for mut shape in g.shapes(&draw_view, hover_handle) {
                        shape.translate(origin);
                        painter.add(shape);
                    }
                }
                // and the box the pointer is pulling out, over everything
                if let Some(area) = self.marquee {
                    let area = area.translate(origin);
                    painter.rect_filled(
                        area,
                        egui::Rounding::same(1.0),
                        egui::Color32::from_rgba_unmultiplied(74, 142, 236, 26),
                    );
                    painter.rect_stroke(
                        area,
                        egui::Rounding::same(1.0),
                        egui::Stroke::new(1.2_f32, ACCENT),
                    );
                }

                // The orientation cube is also full-resolution and intercepts
                // clicks before they can select a model behind it.
                navigation.paint(&painter, raw_pointer.pos);

                // The lens and view-mode chips keep the corner to themselves.
                // Paint inactive chips first so the active chip's accent border
                // is never overwritten at the shared seam.
                let chips = viewport_chips(rect);
                let mut hovered_chip = false;
                let mut clicked_chip = None;
                for pass_active in [false, true] {
                    for (chip, kind) in chips {
                        let (icon, label, hint, on, left_half) = match kind {
                            ViewportChip::Perspective => (
                                icons::PERSPECTIVE,
                                "Perspective",
                                "Perspective: near pieces look bigger (default)",
                                !self.cam.ortho,
                                true,
                            ),
                            ViewportChip::Orthographic => (
                                icons::ORTHOGRAPHIC,
                                "Orthographic",
                                "Orthographic: every piece keeps its size, however far away it is",
                                self.cam.ortho,
                                false,
                            ),
                            ViewportChip::Solid => (
                                icons::CUBE,
                                "3D",
                                "3D shaded model and support view",
                                self.mode == ViewMode::Solid,
                                true,
                            ),
                            ViewportChip::Sliced => (
                                icons::LAYERS,
                                "Slices",
                                "Sliced layer contours view",
                                self.mode == ViewMode::Sliced,
                                false,
                            ),
                        };
                        if on != pass_active {
                            continue;
                        }
                        let response = ui
                            .interact(
                                chip,
                                egui::Id::new("viewport_chip").with(kind),
                                egui::Sense::click(),
                            )
                            .on_hover_text(hint);
                        let rounding = if left_half {
                            egui::Rounding {
                                nw: 6.0,
                                ne: 0.0,
                                sw: 6.0,
                                se: 0.0,
                            }
                        } else {
                            egui::Rounding {
                                nw: 0.0,
                                ne: 6.0,
                                sw: 0.0,
                                se: 6.0,
                            }
                        };
                        painter.rect(
                            chip,
                            rounding,
                            if on {
                                ACCENT_BG
                            } else if response.hovered() {
                                HOVER
                            } else {
                                egui::Color32::from_rgba_unmultiplied(18, 20, 26, 205)
                            },
                            egui::Stroke::new(1.0_f32, if on { ACCENT } else { CARD_BORDER }),
                        );
                        painter.text(
                            chip.center(),
                            egui::Align2::CENTER_CENTER,
                            format!("{icon} {label}"),
                            egui::FontId::proportional(11.0),
                            if on { egui::Color32::WHITE } else { MUTED },
                        );
                        if response.hovered() {
                            hovered_chip = true;
                        }
                        if response.clicked() {
                            clicked_chip = Some(kind);
                        }
                    }
                }
                if hovered_chip {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if let Some(kind) = clicked_chip {
                    match kind {
                        ViewportChip::Perspective => {
                            self.cam.ortho = false;
                            self.status = "Perspective view".into();
                        }
                        ViewportChip::Orthographic => {
                            self.cam.ortho = true;
                            self.status = "Orthographic view".into();
                        }
                        ViewportChip::Solid => {
                            self.mode = ViewMode::Solid;
                            self.status = "3D model view".into();
                        }
                        ViewportChip::Sliced => {
                            self.mode = ViewMode::Sliced;
                            self.status = "Sliced layers view".into();
                        }
                    }
                }
                if self.models.is_empty() {
                    let card_rect =
                        egui::Rect::from_center_size(rect.center(), egui::vec2(310.0, 126.0));
                    painter.rect(
                        card_rect,
                        egui::Rounding::same(14.0),
                        egui::Color32::from_rgba_unmultiplied(24, 27, 34, 215),
                        egui::Stroke::new(1.0_f32, CARD_BORDER),
                    );
                    painter.text(
                        egui::pos2(card_rect.center().x, card_rect.top() + 26.0),
                        egui::Align2::CENTER_CENTER,
                        format!("{}  Drop STL or OBJ files onto the plate", icons::CUBE),
                        egui::FontId::proportional(14.0),
                        TEXT,
                    );
                    painter.text(
                        egui::pos2(card_rect.center().x, card_rect.top() + 48.0),
                        egui::Align2::CENTER_CENTER,
                        "or open a model file to begin preparing your print",
                        egui::FontId::proportional(11.5),
                        MUTED,
                    );
                    let cta = empty_plate_cta_rect(rect);
                    let cta_resp = ui
                        .interact(cta, egui::Id::new("empty_plate_open"), egui::Sense::click())
                        .on_hover_text(OPEN.tip("Open an STL or OBJ model"));
                    painter.rect(
                        cta,
                        egui::Rounding::same(8.0),
                        if cta_resp.hovered() {
                            ACCENT.gamma_multiply(1.12)
                        } else {
                            ACCENT
                        },
                        egui::Stroke::NONE,
                    );
                    painter.text(
                        cta.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("{}  Open Model… (Ctrl+O)", icons::OPEN),
                        egui::FontId::proportional(12.5),
                        egui::Color32::WHITE,
                    );
                    if cta_resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if cta_resp.clicked() {
                        self.picker.open_models();
                    }
                }
            });
    }

    // --------------------------------------------------------------- keys

    /// The keys that work anywhere in the window, kept apart from the viewport
    /// gestures so a key never competes with the pointer.
    /// The keys written on the tooltips, all read from the same place as the
    /// tooltips themselves so the two cannot say different things.
    fn shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() || self.quit_prompt || self.copy_prompt || self.mirror_prompt
        {
            return;
        }
        let pressed = ctx.input(|i| Pressed {
            open: OPEN.pressed(i),
            open_project: i.key_pressed(egui::Key::O) && i.modifiers.command && i.modifiers.shift,
            save_project: i.key_pressed(egui::Key::S) && i.modifiers.command && !i.modifiers.shift,
            save_project_as: i.key_pressed(egui::Key::S)
                && i.modifiers.command
                && i.modifiers.shift,
            quit: i.key_pressed(egui::Key::Q) && i.modifiers.command,
            undo: i.key_pressed(egui::Key::Z) && i.modifiers.command && !i.modifiers.shift,
            redo: (i.key_pressed(egui::Key::Z) && i.modifiers.command && i.modifiers.shift)
                || (i.key_pressed(egui::Key::Y) && i.modifiers.command),
            fit: FIT.pressed(i),
            values: VALUES.pressed(i),
            duplicate: DUPLICATE.pressed(i),
            everything: SELECT_ALL.pressed(i),
            nothing: i.key_pressed(egui::Key::Escape),
            remove: REMOVE.pressed(i) || i.key_pressed(egui::Key::Backspace),
            tool: Tool::ALL.into_iter().find(|t| t.shortcut().pressed(i)),
        });
        if pressed.open_project {
            self.open_project();
        } else if pressed.open {
            self.picker.open_models();
        }
        if pressed.save_project_as {
            self.save_project_as();
        } else if pressed.save_project {
            self.save_project();
        }
        if pressed.quit {
            self.request_quit(ctx);
        }
        if pressed.undo {
            self.undo();
        }
        if pressed.redo {
            self.redo();
        }
        if pressed.fit {
            self.fit_view();
        }
        if pressed.values {
            self.show_values = !self.show_values;
        }
        if pressed.duplicate {
            self.duplicate_selected();
        }
        if pressed.everything {
            self.cancel_gesture();
            self.selection.all(self.models.len());
        }
        if pressed.nothing {
            self.cancel_gesture();
            self.selection.clear();
        }
        if pressed.remove {
            self.delete_selected();
        }
        if let Some(tool) = pressed.tool {
            self.select_tool(tool);
        }
    }

    // ---------------------------------------------------------------- windows

    fn windows(&mut self, ctx: &egui::Context) {
        self.values_window(ctx);
        self.alignment_window(ctx);
        self.copy_window(ctx);
        self.mirror_window(ctx);
        self.config_window(ctx);
        self.help_window(ctx);
    }

    /// The configuration questions: naming a save, switching away from
    /// changed values, or removing a row.
    fn config_window(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.config_prompt.clone() else {
            return;
        };
        match prompt {
            ConfigPrompt::SaveName { draft, after } => {
                let mut draft = draft;
                let (mut save, mut cancel) = (false, false);
                egui::Window::new("Save configuration")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.set_max_width(340.0);
                        ui.label(
                            egui::RichText::new(
                                "A name for the supports and export settings as they are now.",
                            )
                            .color(TEXT),
                        );
                        if let Some(target) = &after {
                            ui.label(
                                egui::RichText::new(format!("Then it switches to {target}."))
                                    .size(11.5)
                                    .color(MUTED),
                            );
                        }
                        ui.add_space(6.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut draft)
                                .hint_text("My preset")
                                .desired_width(220.0),
                        );
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!draft.trim().is_empty(), egui::Button::new("Save"))
                                .clicked()
                            {
                                save = true;
                            }
                            if ui.button("Cancel").clicked() {
                                cancel = true;
                            }
                        });
                    });
                if cancel {
                    self.config_prompt = None;
                } else if save {
                    self.config_prompt = None;
                    self.save_config_as(&draft);
                    if after.is_some() {
                        self.apply_config(after);
                    }
                } else {
                    // Keep what has been typed so far.
                    self.config_prompt = Some(ConfigPrompt::SaveName { draft, after });
                }
            }
            ConfigPrompt::Switch { target, diffs } => {
                let active = self.config_name();
                let target_name = match &target {
                    Some(name) => name.clone(),
                    None => "Default".into(),
                };
                let (mut update, mut fresh, mut discard, mut stay) = (false, false, false, false);
                egui::Window::new("Configuration has changes")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.set_max_width(400.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "The panels hold changes that are not in {active}:"
                            ))
                            .color(TEXT),
                        );
                        ui.add_space(4.0);
                        let list = ui.max_rect().width().min(400.0) - 24.0;
                        egui::ScrollArea::vertical()
                            .id_salt("config_diffs")
                            .max_height(150.0)
                            .show(ui, |ui| {
                                ui.set_max_width(list);
                                for line in &diffs {
                                    ui.label(egui::RichText::new(line).size(12.0).color(MUTED));
                                }
                            });
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if self.config_active.is_some()
                                && ui
                                    .button(format!("Update {active} with the changes"))
                                    .clicked()
                            {
                                update = true;
                            }
                            if ui.button("Save as new…").clicked() {
                                fresh = true;
                            }
                            if ui
                                .button(format!("Discard and switch to {target_name}"))
                                .clicked()
                            {
                                discard = true;
                            }
                            if ui.button("Stay").clicked() {
                                stay = true;
                            }
                        });
                    });
                if stay {
                    self.config_prompt = None;
                } else if update {
                    self.update_active_config();
                    self.config_prompt = None;
                    self.apply_config(target);
                } else if fresh {
                    self.config_prompt = Some(ConfigPrompt::SaveName {
                        draft: String::new(),
                        after: target,
                    });
                } else if discard {
                    self.config_prompt = None;
                    self.apply_config(target);
                }
            }
            ConfigPrompt::Remove { name } => {
                let (mut remove, mut keep) = (false, false);
                egui::Window::new(format!("Remove {name}?"))
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.set_max_width(320.0);
                        ui.label(
                            egui::RichText::new(
                                "The projects that used it keep their own settings.",
                            )
                            .color(MUTED),
                        );
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("Remove").clicked() {
                                remove = true;
                            }
                            if ui.button("Keep").clicked() {
                                keep = true;
                            }
                        });
                    });
                if remove {
                    self.remove_config(&name);
                    self.config_prompt = None;
                } else if keep {
                    self.config_prompt = None;
                }
            }
        }
    }

    /// The numbers for the selected piece, floating over the view so they can
    /// be read and typed into while a handle is being dragged.
    /// Where the Values window first opens. After that its position belongs
    /// to the user, and egui remembers the dragged location.
    fn values_default_pos(&self, ctx: &egui::Context) -> egui::Pos2 {
        let screen = ctx.screen_rect();
        let right = self
            .view_rect
            .map_or(screen.right() - 12.0, |view| view.right() - 12.0);
        let top = self
            .view_rect
            .map_or(screen.top() + 96.0, |view| view.top() + 140.0);
        egui::pos2(right - 270.0, top)
    }

    fn values_window(&mut self, ctx: &egui::Context) {
        if !self.show_values || self.models.is_empty() || self.tab != Tab::Prepare {
            return;
        }
        let Some(idx) = self.selection.primary() else {
            return;
        };
        let mut open = self.show_values;
        let mut changed = false;
        let mut placement_changed = false;
        let (mut snap, mut snap_deg) = (self.snap, self.snap_deg);
        let mut uniform_scale = self.uniform_scale;
        egui::Window::new("Values")
            .open(&mut open)
            .collapsible(true)
            .resizable(false)
            .movable(true)
            // Open beside the plate once, then let the user drag the card out
            // of the way instead of pinning it over the model every frame.
            .default_pos(self.values_default_pos(ctx))
            .default_width(238.0)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(self.models[idx].mesh.name.clone())
                        .size(12.5)
                        .color(TEXT)
                        .strong(),
                );
                let t = &mut self.models[idx].transform;

                ui.add_space(4.0);
                placement_changed |= values_row(
                    ui,
                    "Move",
                    [&mut t.pos.x, &mut t.pos.y, &mut t.pos.z],
                    0.5,
                    " mm",
                );
                ui.add_space(3.0);
                placement_changed |= values_row(
                    ui,
                    "Turn",
                    [&mut t.rot_deg.x, &mut t.rot_deg.y, &mut t.rot_deg.z],
                    1.0,
                    "°",
                );
                ui.horizontal(|ui| {
                    ui.checkbox(
                        &mut snap,
                        egui::RichText::new("Snap the turn rings").size(11.5),
                    )
                    .on_hover_text("Round the angle while a ring is dragged");
                    if snap {
                        ui.add(
                            egui::DragValue::new(&mut snap_deg)
                                .speed(0.5)
                                .range(0.1..=90.0)
                                .fixed_decimals(0)
                                .suffix("°"),
                        );
                    }
                });
                ui.add_space(3.0);
                let before = t.scale;
                let (mut sx, mut sy, mut sz) = (t.scale.x, t.scale.y, t.scale.z);
                if values_row(ui, "Size", [&mut sx, &mut sy, &mut sz], 0.01, "×") {
                    t.scale = edited_scale(before, Vec3::new(sx, sy, sz), uniform_scale);
                    changed = true;
                }
                ui.checkbox(
                    &mut uniform_scale,
                    egui::RichText::new("Uniform scale").size(11.5),
                )
                .on_hover_text("Changing X, Y or Z applies the same value to all three axes");

                let (min, max) = self.models[idx].bounds();
                ui.add_space(5.0);
                ui.label(
                    egui::RichText::new(format!(
                        "{:.1} × {:.1} × {:.1} mm on the plate",
                        max.x - min.x,
                        max.y - min.y,
                        max.z - min.z
                    ))
                    .size(10.5)
                    .color(MUTED),
                );
                if self.models[idx].transform.mirror.any() {
                    let m = self.models[idx].transform.mirror;
                    let mut on = Vec::new();
                    for (i, axis) in ["X", "Y", "Z"].iter().enumerate() {
                        if m.axis(i) {
                            on.push(*axis);
                        }
                    }
                    ui.label(
                        egui::RichText::new(format!("mirrored across {}", on.join(", ")))
                            .size(10.5)
                            .color(ACCENT),
                    );
                }
            });
        self.show_values = open;
        self.uniform_scale = uniform_scale;
        let snap_changed = self.snap != snap || (self.snap_deg - snap_deg).abs() > 1e-6;
        self.snap = snap;
        self.snap_deg = snap_deg;
        if snap_changed {
            self.record_change();
        }
        if placement_changed {
            self.finish_model_edit(&[idx], true);
        } else if changed {
            self.finish_shape_edit();
        }
    }

    fn alignment_window(&mut self, ctx: &egui::Context) {
        if !self.show_align {
            return;
        }
        let mut open = self.show_align;
        egui::Window::new("Align & space")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(340.0)
            .default_pos(egui::pos2(
                ctx.screen_rect().center().x - 170.0,
                ctx.screen_rect().center().y - 220.0,
            ))
            .movable(true)
            .show(ctx, |ui| {
                ui.set_width(320.0);
                ui.set_max_width(320.0);
                let count = self.selection.len();
                ui.label(
                    egui::RichText::new(format!(
                        "{count} {} selected",
                        if count == 1 { "piece" } else { "pieces" }
                    ))
                    .size(13.5)
                    .color(TEXT)
                    .strong(),
                );
                if count < 2 {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "Select at least two pieces with Shift-click or a selection box.",
                        )
                        .size(11.5)
                        .color(MUTED),
                    );
                    return;
                }
                ui.add_space(5.0);
                small_label(ui, "Align to the selection bounds");
                for (axis, name, actions) in [
                    (
                        0,
                        "X",
                        [
                            ("Left", layout::Alignment::Min),
                            ("Centre", layout::Alignment::Centre),
                            ("Right", layout::Alignment::Max),
                        ],
                    ),
                    (
                        1,
                        "Y",
                        [
                            ("Front", layout::Alignment::Min),
                            ("Centre", layout::Alignment::Centre),
                            ("Back", layout::Alignment::Max),
                        ],
                    ),
                    (
                        2,
                        "Z",
                        [
                            ("Bottom", layout::Alignment::Min),
                            ("Centre", layout::Alignment::Centre),
                            ("Top", layout::Alignment::Max),
                        ],
                    ),
                ] {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [24.0, 24.0],
                            egui::Label::new(egui::RichText::new(name).color(AXIS_COL[axis])),
                        );
                        let width = ((ui.available_width() - 12.0) / 3.0).max(56.0);
                        for (label, mode) in actions {
                            if nav_button(ui, label, PILL, TEXT, width, true) {
                                self.align_picked(axis, mode);
                            }
                        }
                    });
                }
                ui.add_space(5.0);
                ui.separator();
                small_label(ui, "Distribute centres");
                ui.label(
                    egui::RichText::new("Keep the two outer centres fixed on X or Y.")
                        .size(11.5)
                        .color(MUTED),
                );
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 6.0) * 0.5;
                    if nav_button(ui, "Distribute X", PILL, TEXT, width, true) {
                        self.distribute_picked(0, false);
                    }
                    if nav_button(ui, "Distribute Y", PILL, TEXT, width, true) {
                        self.distribute_picked(1, false);
                    }
                });
                ui.add_space(5.0);
                ui.separator();
                small_label(ui, "Equal gaps");
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Gap").size(11.5).color(MUTED));
                    if ui
                        .add(
                            egui::DragValue::new(&mut self.layout_gap)
                                .speed(0.5)
                                .range(0.0..=100.0)
                                .fixed_decimals(1)
                                .suffix(" mm"),
                        )
                        .changed()
                    {
                        self.record_change();
                    }
                });
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 6.0) * 0.5;
                    if nav_button(ui, "Space X", PILL, TEXT, width, true) {
                        self.distribute_picked(0, true);
                    }
                    if nav_button(ui, "Space Y", PILL, TEXT, width, true) {
                        self.distribute_picked(1, true);
                    }
                });
                ui.label(
                    egui::RichText::new("Equal gaps preserve the selection group's centre.")
                        .size(11.5)
                        .color(MUTED),
                );
            });
        self.show_align = open;
    }

    fn help_window(&mut self, ctx: &egui::Context) {
        if !self.show_help {
            return;
        }
        let mut open = self.show_help;
        egui::Window::new("How to use this")
            .open(&mut open)
            .default_width(470.0)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(
                        "The window is walked in four steps; Back and Next at the bottom of \
                         this panel move between them, and any step can be opened directly.\n\
                         1 Prepare — open a model, arrange the pieces, drop them onto the plate \
                         with the button at the bottom of the layout card.\n\
                         2 Supports — choose the strut sizes and the density, then \
                         press Generate Supports to grow them. Moving or turning a piece deletes its \
                         supports and drops it onto the plate; deleting a piece removes its \
                         supports too. Generate Supports rebuilds supports for the current plate.\n\
                         3 Slice — layer height and exposure, then Slice now. The picture beside \
                         the plate is what the screen shows; the bar underneath plays through \
                         the layers at 0.5× to 4×, looping or stopping at the top layer.\n\
                         4 Export — writes the selected printer's native job file at its native LCD resolution.",
                    )
                    .size(12.5),
                );
                ui.add_space(8.0);
                help_section(ui, "In the view");
                ui.label(
                    egui::RichText::new(
                        "Right-drag to orbit, middle-drag to pan, scroll to zoom. \
                         Left-click picks a piece, shift-click adds to the pick, and \
                         left-dragging a box picks everything it covers. The handles \
                         move, turn and size what is picked.",
                    )
                    .size(12.5),
                );
                ui.add_space(6.0);
                help_section(ui, "Keyboard");
                ui.label(
                    egui::RichText::new(
                        "Every button in the left strip shows its key on hover, and the \
                         keys work while the view has the keyboard: W G R S F V pick the \
                         tools, Ctrl+O opens models, Ctrl+Shift+O opens a project, \
                         Ctrl+S saves, Ctrl+Shift+S saves as, Ctrl+Z undoes, \
                         Ctrl+Shift+Z or Ctrl+Y redoes, Ctrl+D duplicates, Ctrl+A picks \
                         everything, Escape lets go, Delete or Backspace removes, and \
                         Ctrl+Q quits. Closing the window with work that has not been \
                         saved asks first.",
                    )
                    .size(12.5),
                );
                ui.add_space(6.0);
                help_section(ui, "The rest");
                ui.label(
                    egui::RichText::new(
                        "The File menu keeps the last ten models and the last ten projects, each under its own Open recent. \
                         Under the viewport's caption, the two cube chips swap the lens \
                         between perspective and orthographic, and \
                         the home button on the orientation cube goes back to the \
                         three-quarter view. The left strip can copy what is picked as \
                         many times as asked for, or put a mirrored copy beside it. A \
                         turn ring can be made to land on round numbers from the Snap box \
                         in the numbers window, and the Align & space dialog can be \
                         dragged by its title bar. The Configuration menu by the steps \
                         names the supports and export settings under a row you can \
                         reload in any project; Default stays the built-in profile. \
                         Projects embed their meshes and \
                         settings in a single .rslice file; supports are rebuilt with \
                         Generate Supports after opening.",
                    )
                    .size(12.5),
                );
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(
                        "Printer jobs follow the corresponding open-source format layouts. Test a short print on your machine before a long job.",
                    )
                    .size(11.5)
                    .italics()
                    .color(WARN),
                );
                ui.add_space(8.0);
                ui.separator();
                ui.label(
                    egui::RichText::new(
                        "Pinto Slicer is free software under the GNU Affero General Public \
                         License v3. It comes with ABSOLUTELY NO WARRANTY.\n\
                         Support-generation code is adapted from PrusaSlicer; upstream \
                         copyrights remain with their respective holders.",
                    )
                    .size(11.5)
                    .color(MUTED),
                );
                ui.hyperlink_to(
                    "Source code, license, and third-party notices",
                    "https://github.com/makzumi/pinto-slicer",
                );
            });
        self.show_help = open;
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.screenshot.is_some() {
            self.screenshot_tick(ctx);
        }
        self.handle_close_request(ctx);
        self.poll_export(ctx);
        self.poll_supports(ctx);
        self.poll_slice(ctx);
        self.poll_project();
        if self.quit_now {
            self.quit_now = false;
            self.close_window(ctx);
        }
        self.poll_picker(ctx);
        self.poll_dropped_files(ctx);
        self.history_tick();
        if self.project_job.is_some() || self.picker.busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        self.playback_tick(ctx);
        self.top_bar(ctx);
        self.bottom_bar(ctx);
        self.playback_bar(ctx);
        if self.tab == Tab::Prepare {
            self.tool_strip(ctx);
        }
        self.shortcuts(ctx);
        self.side_panel(ctx);
        self.central(ctx, frame);
        self.windows(ctx);
        self.quit_window(ctx);
    }
}

// ------------------------------------------------------------------ widgets

/// A small animated state line for work that runs off the UI thread.
fn busy_indicator(ui: &mut egui::Ui, label: &str) {
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
        ui.label(egui::RichText::new(label).size(11.5).color(ACCENT));
    });
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(50));
}

/// Finish a numeric scale edit. In uniform mode the axis that actually changed
/// supplies the value for all three axes; the other fields keep their old values
/// until then, so enabling the option does not itself reshape the model.
fn edited_scale(before: Vec3, edited: Vec3, uniform: bool) -> Vec3 {
    if uniform {
        let value = if edited.x != before.x {
            edited.x
        } else if edited.y != before.y {
            edited.y
        } else {
            edited.z
        }
        .clamp(0.05, 5.0);
        Vec3::new(value, value, value)
    } else {
        Vec3::new(
            edited.x.clamp(0.05, 5.0),
            edited.y.clamp(0.05, 5.0),
            edited.z.clamp(0.05, 5.0),
        )
    }
}

/// One line of numbers for the values window: an axis letter per field, in the
/// same colour the gizmo uses for that axis.
fn values_row(
    ui: &mut egui::Ui,
    title: &str,
    vals: [&mut f32; 3],
    speed: f64,
    suffix: &str,
) -> bool {
    let mut changed = false;
    ui.label(egui::RichText::new(title).size(10.5).color(MUTED));
    ui.horizontal(|ui| {
        for (i, v) in vals.into_iter().enumerate() {
            ui.label(
                egui::RichText::new(["X", "Y", "Z"][i])
                    .size(10.5)
                    .color(AXIS_COL[i]),
            );
            changed |= ui
                .add(
                    egui::DragValue::new(v)
                        .speed(speed)
                        .suffix(suffix)
                        .fixed_decimals(1),
                )
                .changed();
        }
    });
    changed
}

/// A small square button holding one glyph, for the playback transport.
fn transport_button(ui: &mut egui::Ui, icon: icons::Icon) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::click());
    let hovered = resp.hovered();
    ui.painter().rect_filled(
        rect,
        egui::Rounding::same(8.0),
        if hovered { HOVER } else { PILL },
    );
    icons::paint(ui.painter(), rect, icon, if hovered { TEXT } else { MUTED });
    resp.clicked()
}

/// A pill on the playback transport: the speed choices and the loop switch
/// share this look so the second row reads as part of the same control.
fn transport_pill(ui: &mut egui::Ui, label: &str, on: bool, hint: &str) -> bool {
    let btn = egui::Button::new(egui::RichText::new(label).size(11.5).color(if on {
        egui::Color32::WHITE
    } else {
        MUTED
    }))
    .fill(if on { ACCENT_BG } else { PILL })
    .rounding(egui::Rounding::same(8.0))
    .min_size(egui::vec2(36.0, 22.0));
    ui.add(btn).on_hover_text(hint).clicked()
}

/// "piece" or "pieces", so the sentences read like English either way.
fn piece_word(n: usize) -> &'static str {
    if n == 1 {
        "piece"
    } else {
        "pieces"
    }
}

/// A short bold lead-in for one help paragraph.
fn help_section(ui: &mut egui::Ui, title: &str) {
    ui.label(egui::RichText::new(title).size(11.5).color(TEXT).strong());
}

/// `0.5×`, `1×` — a whole multiplier without a trailing `.0`.
fn speed_label(speed: f32) -> String {
    if (speed - speed.round()).abs() < 1e-3 {
        format!("{:.0}×", speed)
    } else {
        format!("{speed:.1}×")
    }
}

/// How much of a button's height the caption under the glyph takes.
const CAPTION: f32 = 12.0;

/// A square button that shows a glyph with a small word under it.
fn icon_button(
    ui: &mut egui::Ui,
    icon: icons::Icon,
    label: &str,
    tip: &str,
    selected: bool,
    size: egui::Vec2,
) -> bool {
    icon_button_inner(
        ui,
        StripButton {
            icon,
            label,
            tip,
            selected,
            colour: None,
            enabled: true,
        },
        size,
    )
}

/// The same button, with the glyph in a given colour: used for the mirror
/// buttons so each one reads as the axis it flips.
fn icon_button_col(
    ui: &mut egui::Ui,
    icon: icons::Icon,
    label: &str,
    tip: &str,
    colour: egui::Color32,
    size: egui::Vec2,
) -> bool {
    icon_button_inner(
        ui,
        StripButton {
            icon,
            label,
            tip,
            selected: false,
            colour: Some(colour),
            enabled: true,
        },
        size,
    )
}

/// The same button, dimmed and unclickable when there is nothing to act on.
fn icon_button_when(
    ui: &mut egui::Ui,
    enabled: bool,
    icon: icons::Icon,
    label: &str,
    tip: &str,
    selected: bool,
    size: egui::Vec2,
) -> bool {
    icon_button_inner(
        ui,
        StripButton {
            icon,
            label,
            tip,
            selected,
            colour: None,
            enabled,
        },
        size,
    )
}

/// What one button of the left strip says and how it looks, so the drawing
/// itself takes the size and nothing else.
struct StripButton<'a> {
    icon: icons::Icon,
    label: &'a str,
    tip: &'a str,
    selected: bool,
    colour: Option<egui::Color32>,
    enabled: bool,
}

fn icon_button_inner(ui: &mut egui::Ui, button: StripButton<'_>, size: egui::Vec2) -> bool {
    let StripButton {
        icon,
        label,
        tip,
        selected,
        colour,
        enabled,
    } = button;
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let hovered = enabled && resp.hovered();
    let bg = if selected {
        ACCENT_BG
    } else if hovered {
        HOVER
    } else {
        egui::Color32::TRANSPARENT
    };
    if bg != egui::Color32::TRANSPARENT {
        let box_rect = rect.shrink(1.5);
        ui.painter().rect(
            box_rect,
            egui::Rounding::same(8.0),
            bg,
            egui::Stroke::new(1.0_f32, if selected { ACCENT } else { PILL_BORDER }),
        );
    }
    let ink = colour.unwrap_or(if !enabled {
        MUTED.linear_multiply(0.45)
    } else if selected {
        egui::Color32::WHITE
    } else if hovered {
        TEXT
    } else {
        MUTED
    });
    let glyph = egui::Rect::from_min_max(rect.min, rect.max - egui::vec2(0.0, CAPTION));
    icons::paint(ui.painter(), glyph, icon, ink);
    if !label.is_empty() {
        ui.painter().text(
            egui::pos2(rect.center().x, rect.max.y - 2.0),
            egui::Align2::CENTER_BOTTOM,
            label,
            egui::FontId::proportional(9.5),
            if !enabled {
                MUTED.linear_multiply(0.45)
            } else if selected {
                egui::Color32::WHITE
            } else {
                MUTED
            },
        );
    }
    resp.on_hover_text(tip).clicked() && enabled
}

/// One button of the step footer. Painted here rather than left to `egui` so
/// both halves look like one control, and a step with nowhere to go still
/// reads as a button instead of fading into the panel.
fn nav_button(
    ui: &mut egui::Ui,
    text: &str,
    fill: egui::Color32,
    ink: egui::Color32,
    width: f32,
    enabled: bool,
) -> bool {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 34.0), sense);
    let painter = ui.painter_at(rect);
    let fill = match (enabled, resp.hovered()) {
        (false, _) => fill.linear_multiply(0.6),
        (true, true) => HOVER,
        (true, false) => fill,
    };
    painter.rect_filled(rect, egui::Rounding::same(8.0), fill);
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(13.0),
        if enabled { ink } else { MUTED },
    );
    enabled && resp.clicked()
}

/// Round a turned angle to the snap step. The hand may stop anywhere, so the
/// rounding happens once, here, and both the piece and the numbers agree.
fn snap_angle(deg: f32, snapped: bool, step: f32) -> f32 {
    if !snapped {
        return deg;
    }
    let step = step.max(0.1);
    (deg / step).round() * step
}

fn card(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0_f32, CARD_BORDER))
        .rounding(egui::Rounding::same(12.0))
        .inner_margin(egui::Margin {
            left: 14.0,
            right: 16.0,
            top: 11.0,
            bottom: 11.0,
        })
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(0.0));
            ui.label(
                egui::RichText::new(title.to_uppercase())
                    .size(10.5)
                    .strong()
                    .color(MUTED),
            );
            ui.add_space(6.0);
            body(ui);
        });
    ui.add_space(10.0);
}

fn small_label(ui: &mut egui::Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(egui::RichText::new(text).size(11.5).color(MUTED));
}

fn pill_button(ui: &mut egui::Ui, label: &str, selected: bool, size: egui::Vec2) -> bool {
    let btn = egui::Button::new(egui::RichText::new(label).size(12.5).color(if selected {
        egui::Color32::WHITE
    } else {
        MUTED
    }))
    .fill(if selected { ACCENT_BG } else { PILL })
    .stroke(egui::Stroke::new(
        1.0_f32,
        if selected { ACCENT } else { PILL_BORDER },
    ))
    .rounding(egui::Rounding::same(8.0))
    .min_size(size);
    ui.add(btn).clicked()
}

fn accent_button(ui: &mut egui::Ui, label: &str, width: f32) -> bool {
    ui.add(
        egui::Button::new(
            egui::RichText::new(label)
                .size(13.5)
                .strong()
                .color(egui::Color32::WHITE),
        )
        .fill(ACCENT)
        .rounding(egui::Rounding::same(8.0))
        .min_size(egui::vec2(width.max(60.0), 34.0)),
    )
    .clicked()
}

/// One of the layer-and-exposure values: the name sits above the row, so a
/// narrow column never clips either one. Every slider in the card shares a
/// width, and so does every number field.
fn le_row(
    ui: &mut egui::Ui,
    name: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    step: f32,
    suffix: &str,
    decimals: usize,
) -> bool {
    const INPUT: f32 = 78.0;
    let before = *value;
    ui.label(egui::RichText::new(name).size(12.0).color(TEXT));
    ui.horizontal(|ui| {
        let slider_w = (ui.available_width() - INPUT - 6.0).max(30.0);
        let mut changed = ui
            .add_sized(
                egui::vec2(slider_w, 22.0),
                egui::Slider::new(value, range.clone())
                    .show_value(false)
                    .step_by(step as f64),
            )
            .changed();
        changed |= ui
            .add_sized(
                egui::vec2(INPUT, 20.0),
                egui::DragValue::new(value)
                    .speed(step)
                    .range(range)
                    .suffix(suffix)
                    .min_decimals(decimals)
                    .max_decimals(decimals),
            )
            .changed();
        ui.add_space(6.0);
        changed && (*value - before).abs() > 1e-6
    })
    .inner
}

/// A subtle horizontal divider between groups of tool buttons on the left strip.
fn strip_divider(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(56.0, 5.0), egui::Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [
            egui::pos2(rect.left() + 8.0, y),
            egui::pos2(rect.right() - 8.0, y),
        ],
        egui::Stroke::new(1.0_f32, PANEL_BORDER),
    );
}

/// A compact square icon button in the header bar (used for Undo and Redo).
fn header_icon_btn(ui: &mut egui::Ui, icon: icons::Icon, enabled: bool, tip: &str) -> bool {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), sense);
    let hovered = enabled && resp.hovered();
    let fill = if hovered { HOVER } else { PILL };
    let ink = if !enabled {
        MUTED.linear_multiply(0.4)
    } else if hovered {
        TEXT
    } else {
        MUTED
    };
    ui.painter().rect(
        rect,
        egui::Rounding::same(6.0),
        fill,
        egui::Stroke::new(1.0_f32, PILL_BORDER),
    );
    icons::paint(ui.painter(), rect.shrink(4.0), icon, ink);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.on_hover_text(tip).clicked() && enabled
}

/// One step of the wizard: its number in a small badge (or status dot), then its name.
fn step_button(ui: &mut egui::Ui, selected: bool, step: Tab, done: bool, warn: bool) -> bool {
    let galley = ui.painter().layout_no_wrap(
        step.title().to_string(),
        egui::FontId::proportional(13.5),
        egui::Color32::WHITE,
    );
    let badge = 18.0;
    let size = egui::vec2(galley.size().x + badge + 28.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    {
        let p = ui.painter();
        if selected {
            p.rect(
                rect,
                egui::Rounding::same(8.0),
                ACCENT_BG,
                egui::Stroke::new(1.0_f32, ACCENT),
            );
        } else if resp.hovered() {
            p.rect(
                rect,
                egui::Rounding::same(8.0),
                HOVER,
                egui::Stroke::new(1.0_f32, PILL_BORDER),
            );
        }
        let colour = if selected {
            egui::Color32::WHITE
        } else if done {
            TEXT
        } else {
            MUTED
        };
        let circle = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 9.0 + badge * 0.5, rect.center().y),
            egui::vec2(badge, badge),
        );
        let badge_fill = if selected {
            ACCENT
        } else if warn {
            WARN.linear_multiply(0.32)
        } else if done {
            GOOD.linear_multiply(0.28)
        } else {
            PILL
        };
        p.circle_filled(circle.center(), badge * 0.5, badge_fill);
        let badge_text = if !selected && done && !warn {
            icons::CHECK.to_string()
        } else {
            step.number().to_string()
        };
        let badge_ink = if selected {
            egui::Color32::WHITE
        } else if warn {
            WARN
        } else if done {
            GOOD
        } else {
            MUTED
        };
        let num = ui.painter().layout_no_wrap(
            badge_text,
            egui::FontId::proportional(10.5),
            egui::Color32::WHITE,
        );
        p.galley(circle.center() - num.size() * 0.5, num, badge_ink);
        let pos = egui::pos2(
            circle.right() + 7.0,
            rect.center().y - galley.size().y * 0.5,
        );
        p.galley(pos, galley, colour);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.on_hover_text(step.purpose()).clicked()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ViewportChip {
    Perspective,
    Orthographic,
    Solid,
    Sliced,
}

/// The lens chips and view-mode badges, each with the rectangle it occupies
/// and the action it stands for. Kept as plain geometry so the pointer can
/// be measured against them before the picture is even drawn.
fn viewport_chips(rect: egui::Rect) -> [(egui::Rect, ViewportChip); 4] {
    let p_size = egui::vec2(92.0, 26.0);
    let o_size = egui::vec2(102.0, 26.0);
    let m_3d = egui::vec2(60.0, 26.0);
    let m_sl = egui::vec2(72.0, 26.0);
    let at = rect.left_top() + egui::vec2(14.0, 14.0);
    let at_mode = at + egui::vec2(p_size.x + o_size.x + 10.0, 0.0);
    [
        (
            egui::Rect::from_min_size(at, p_size),
            ViewportChip::Perspective,
        ),
        (
            egui::Rect::from_min_size(at + egui::vec2(p_size.x, 0.0), o_size),
            ViewportChip::Orthographic,
        ),
        (
            egui::Rect::from_min_size(at_mode, m_3d),
            ViewportChip::Solid,
        ),
        (
            egui::Rect::from_min_size(at_mode + egui::vec2(m_3d.x, 0.0), m_sl),
            ViewportChip::Sliced,
        ),
    ]
}

fn empty_plate_cta_rect(rect: egui::Rect) -> egui::Rect {
    let card_rect = egui::Rect::from_center_size(rect.center(), egui::vec2(310.0, 126.0));
    egui::Rect::from_center_size(
        egui::pos2(card_rect.center().x, card_rect.bottom() - 32.0),
        egui::vec2(190.0, 32.0),
    )
}

/// Which parameter card a support preview belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SupportPreview {
    Height,
    Base,
    Tip,
    Grow,
    Branch,
}

/// One shaded, orthographic picture of real support geometry. Every preview is
/// built from the same meshes the generator uses, so its proportions, cone
/// angles and plate chamfer follow the sliders instead of approximating them.
fn support_preview(ui: &mut egui::Ui, s: &supports::SupportConfig, kind: SupportPreview) {
    let height = 132.0;
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    let p = ui.painter_at(rect);
    p.rect_filled(
        rect,
        egui::Rounding::same(8.0),
        egui::Color32::from_rgb(26, 29, 35),
    );

    let (solid, ghost, caption) = preview_scene(s, kind);
    paint_preview(
        &p,
        rect,
        &solid,
        &ghost,
        format!("support-preview-{kind:?}"),
    );
    p.text(
        egui::pos2(rect.left() + 9.0, rect.bottom() - 7.0),
        egui::Align2::LEFT_BOTTOM,
        caption,
        egui::FontId::proportional(10.5),
        MUTED,
    );
}

fn preview_scene(s: &supports::SupportConfig, kind: SupportPreview) -> (Mesh, Mesh, String) {
    let mut m = Mesh::default();
    // Model boxes are drawn translucently so they do not hide the supports.
    let mut ghost = Mesh::default();
    let platform = |m: &mut Mesh| {
        meshgen::append(
            m,
            &slab(Vec3::new(-16.0, -10.0, -0.45), Vec3::new(16.0, 10.0, 0.0)),
        );
    };
    let foot = |m: &mut Mesh| {
        meshgen::append(
            m,
            &meshgen::foot(&supports::Foot {
                id: 0,
                pos: Vec3::ZERO,
                diameter: s.foot_diameter,
                trunk_id: 0,
                model_id: 0,
            }),
        );
    };
    let caption = match kind {
        SupportPreview::Height => {
            let h = s.height_from_platform.clamp(0.0, 40.0);
            platform(&mut m);
            foot(&mut m);
            if h > 0.3 {
                let tip =
                    tips::make_tip(Vec3::new(0.0, 0.0, h), Vec3::new(0.0, 0.0, -1.0), s, false);
                let low = tip.lower_end();
                let r = (s.trunk_diameter * 0.5).max(0.1);
                if low.z > 1.0 {
                    meshgen::append(
                        &mut m,
                        &meshgen::frustum(Vec3::new(0.0, 0.0, 0.8), r, low, r, 20),
                    );
                }
                meshgen::append(&mut m, &meshgen::tip(&tip, 20));
            }
            meshgen::append(
                &mut ghost,
                &slab(Vec3::new(-7.0, -5.0, h), Vec3::new(7.0, 5.0, h + 1.2)),
            );
            format!("{h:.1} mm gap under the model")
        }
        SupportPreview::Base => {
            platform(&mut m);
            foot(&mut m);
            let r = (s.trunk_diameter * 0.5).max(0.1);
            meshgen::append(
                &mut m,
                &meshgen::frustum(
                    Vec3::new(0.0, 0.0, 0.8),
                    r,
                    Vec3::new(0.0, 0.0, 13.0),
                    r,
                    20,
                ),
            );
            if s.base.enabled {
                let t = s.base.plate_thickness.max(0.1);
                let angle = s.base.chamfer_deg.clamp(15.0, 80.0).to_radians();
                let chamfer = (t * angle.tan()).min(t * 0.6).max(0.05);
                let run = chamfer / angle.tan().max(1e-4);
                let radius = (s.foot_diameter * 0.5 + s.base.margin.max(0.0) + 0.8).max(1.5);
                let poly: Vec<(f32, f32)> = (0..16)
                    .map(|i| {
                        let a = i as f32 / 16.0 * std::f32::consts::TAU;
                        (radius * a.cos(), radius * a.sin())
                    })
                    .collect();
                meshgen::append(
                    &mut m,
                    &meshgen::plate(&supports::Plate {
                        model_id: 0,
                        poly,
                        thickness: t,
                        chamfer,
                        chamfer_run: run,
                    }),
                );
                format!(
                    "plate {:.1} mm · margin {:.1} mm",
                    s.base.plate_thickness, s.base.margin
                )
            } else {
                "base plate is off".to_string()
            }
        }
        SupportPreview::Tip => {
            let h = 8.0;
            let tip = tips::make_tip(Vec3::new(0.0, 0.0, h), Vec3::new(0.0, 0.0, -1.0), s, false);
            let low = tip.lower_end();
            let r = (s.tip.lower_diameter * 0.5).max(0.1);
            if low.z > 2.2 {
                meshgen::append(
                    &mut m,
                    &meshgen::frustum(Vec3::new(0.0, 0.0, 2.2), r, low, r, 20),
                );
            }
            meshgen::append(&mut m, &meshgen::tip(&tip, 24));
            meshgen::append(
                &mut ghost,
                &slab(Vec3::new(-4.5, -3.5, h), Vec3::new(4.5, 3.5, h + 1.0)),
            );
            format!(
                "Ø{:.1} → Ø{:.1} mm · {:.1} mm long",
                s.tip.upper_diameter, s.tip.lower_diameter, s.tip.length
            )
        }
        SupportPreview::Grow => {
            let spacing = s.touch_tip_distance.clamp(1.5, 10.0);
            let angle = s.overhang_angle_deg.clamp(5.0, 80.0).to_radians();
            let wedge_h = 2.0;
            let run = wedge_h * angle.tan();
            let half_w = (spacing * 0.5 + 6.0).max(run + 5.0).max(10.0);
            platform(&mut m);
            meshgen::append(
                &mut ghost,
                &slab(Vec3::new(-half_w, -5.0, 8.0), Vec3::new(half_w, 5.0, 8.8)),
            );
            // The wedge's face is tilted from vertical by the overhang angle,
            // which is exactly the threshold the tips are placed against.
            meshgen::append(
                &mut m,
                &prism_xz(
                    [
                        (-half_w, 8.0),
                        (-half_w + run, 8.0 - wedge_h),
                        (-half_w + run, 8.0),
                    ],
                    -5.0,
                    5.0,
                ),
            );
            for side in [-1.0f32, 1.0] {
                let x = side * spacing * 0.5;
                let tip =
                    tips::make_tip(Vec3::new(x, 0.0, 8.0), Vec3::new(0.0, 0.0, -1.0), s, false);
                let low = tip.lower_end();
                let r = (s.branch_diameter * 0.5).max(0.08);
                if low.z > 1.2 {
                    meshgen::append(
                        &mut m,
                        &meshgen::frustum(Vec3::new(x, 0.0, 1.2), r, low, r, 16),
                    );
                }
                meshgen::append(&mut m, &meshgen::tip(&tip, 20));
            }
            format!(
                "{:.0}° overhang · tips {:.1} mm apart",
                s.overhang_angle_deg, s.touch_tip_distance
            )
        }
        SupportPreview::Branch => {
            let angle = s.branch_angle_deg.clamp(10.0, 80.0).to_radians();
            let contact = 12.0;
            let length = s.tip.length + s.tip.upper_diameter + s.tip.lower_diameter * 0.5;
            let lower_z = contact + s.tip.contact_depth - length;
            let merge_z = 4.0;
            let x = ((lower_z - merge_z).max(0.6) * angle.tan()).min(16.0);
            let half_w = (x + 3.5).max(7.0);
            platform(&mut m);

            let foot = supports::Foot {
                id: 0,
                pos: Vec3::ZERO,
                diameter: s.foot_diameter,
                trunk_id: 0,
                model_id: 0,
            };
            meshgen::append(&mut m, &meshgen::foot(&foot));
            let trunk_r = (s.trunk_diameter * 0.5).max(0.1);
            meshgen::append(
                &mut m,
                &meshgen::frustum(
                    Vec3::new(0.0, 0.0, 0.8),
                    trunk_r,
                    Vec3::new(0.0, 0.0, merge_z),
                    trunk_r,
                    20,
                ),
            );
            for side in [-1.0f32, 1.0] {
                let tip = tips::make_tip(
                    Vec3::new(side * x, 0.0, contact),
                    Vec3::new(0.0, 0.0, -1.0),
                    s,
                    false,
                );
                let low = tip.lower_end();
                let br = (s.branch_diameter * 0.5).max(0.08);
                meshgen::append(
                    &mut m,
                    &meshgen::frustum(low, br, Vec3::new(0.0, 0.0, merge_z), br, 16),
                );
                meshgen::append(&mut m, &meshgen::tip(&tip, 20));
            }
            meshgen::append(
                &mut ghost,
                &slab(
                    Vec3::new(-half_w, -4.0, contact),
                    Vec3::new(half_w, 4.0, contact + 0.8),
                ),
            );
            format!(
                "{:.0}° branches · trunk Ø{:.1} mm",
                s.branch_angle_deg, s.trunk_diameter
            )
        }
    };
    (m, ghost, caption)
}

/// A closed box with outward winding.
fn slab(min: Vec3, max: Vec3) -> Mesh {
    Mesh {
        verts: vec![
            Vec3::new(min.x, min.y, min.z),
            Vec3::new(max.x, min.y, min.z),
            Vec3::new(max.x, max.y, min.z),
            Vec3::new(min.x, max.y, min.z),
            Vec3::new(min.x, min.y, max.z),
            Vec3::new(max.x, min.y, max.z),
            Vec3::new(max.x, max.y, max.z),
            Vec3::new(min.x, max.y, max.z),
        ],
        tris: vec![
            [0, 2, 1],
            [0, 3, 2],
            [4, 5, 6],
            [4, 6, 7],
            [0, 7, 3],
            [0, 4, 7],
            [1, 2, 6],
            [1, 6, 5],
            [0, 1, 5],
            [0, 5, 4],
            [3, 7, 6],
            [3, 6, 2],
        ],
        name: String::new(),
    }
}

/// A triangular prism from a cross-section in the x/z plane, extruded on y.
fn prism_xz(points: [(f32, f32); 3], y0: f32, y1: f32) -> Mesh {
    let mut m = Mesh::default();
    for (x, z) in points {
        m.verts.push(Vec3::new(x, y0, z));
    }
    for (x, z) in points {
        m.verts.push(Vec3::new(x, y1, z));
    }
    m.tris = vec![
        [0, 2, 1],
        [3, 4, 5],
        [0, 1, 4],
        [0, 4, 3],
        [1, 2, 5],
        [1, 5, 4],
        [2, 0, 3],
        [2, 3, 5],
    ];
    m
}

/// Project, shade and paint a mesh inside `rect` with an isometric camera.
#[derive(Clone, Default)]
struct PreviewTextures {
    map: std::collections::HashMap<String, (u64, egui::TextureHandle)>,
}

fn preview_hash(solid: &Mesh, ghost: &Mesh, out_w: usize, out_h: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    out_w.hash(&mut h);
    out_h.hash(&mut h);
    for mesh in [solid, ghost] {
        mesh.verts.len().hash(&mut h);
        for v in &mesh.verts {
            v.x.to_bits().hash(&mut h);
            v.y.to_bits().hash(&mut h);
            v.z.to_bits().hash(&mut h);
        }
        mesh.tris.hash(&mut h);
    }
    h.finish()
}

fn paint_preview(p: &egui::Painter, rect: egui::Rect, solid: &Mesh, ghost: &Mesh, name: String) {
    if solid.verts.is_empty() || rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let yaw = -0.62_f32;
    let pitch = 0.34_f32;
    let (sy, cy) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    let project = |v: Vec3| {
        let x1 = v.x * cy - v.y * sy;
        let y1 = v.x * sy + v.y * cy;
        let depth = y1 * cp - v.z * sp;
        let up = y1 * sp + v.z * cp;
        (x1, up, depth)
    };

    let mut min = egui::vec2(f32::MAX, f32::MAX);
    let mut max = egui::vec2(f32::MIN, f32::MIN);
    for mesh in [solid, ghost] {
        for &v in &mesh.verts {
            let (x, up, _) = project(v);
            min.x = min.x.min(x);
            min.y = min.y.min(up);
            max.x = max.x.max(x);
            max.y = max.y.max(up);
        }
    }
    let span_x = (max.x - min.x).max(1e-3);
    let span_y = (max.y - min.y).max(1e-3);

    // Supersample and resolve with a real depth buffer. Painter's-algorithm
    // triangle sorting and per-triangle anti-aliasing leave seams, let
    // backfaces poke through, and cannot resolve intersecting meshes.
    const SS: usize = 2;
    let out_w = ((rect.width() * SS as f32).round() as usize).max(1);
    let out_h = ((rect.height() * SS as f32).round() as usize).max(1);
    let w = out_w * SS;
    let h = out_h * SS;
    let pad_x = 12.0 * SS as f32;
    let pad_top = 8.0 * SS as f32;
    // Keep the caption strip clear of the model.
    let pad_bottom = 20.0 * SS as f32;
    let scale = ((w as f32 - pad_x * 2.0) / span_x)
        .min((h as f32 - pad_top - pad_bottom) / span_y)
        .max(0.01);
    let origin_x = w as f32 * 0.5 - (min.x + max.x) * 0.5 * scale;
    let origin_y =
        pad_top + (h as f32 - pad_top - pad_bottom) * 0.5 + (min.y + max.y) * 0.5 * scale;
    let screen = |q: (f32, f32, f32)| (origin_x + q.0 * scale, origin_y - q.1 * scale, q.2);

    let hash = preview_hash(solid, ghost, out_w, out_h);
    let cache_id = egui::Id::new("support-preview-textures");
    let cached = p.ctx().data(|d| {
        d.get_temp::<PreviewTextures>(cache_id).and_then(|c| {
            c.map
                .get(&name)
                .filter(|(h, _)| *h == hash)
                .map(|(_, t)| t.clone())
        })
    });
    if let Some(texture) = cached {
        p.image(
            texture.id(),
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
        return;
    }

    let mut depth_buf = vec![f32::INFINITY; w * h];
    // Premultiplied RGBA, so translucent boxes compose correctly over both
    // the opaque supports and the transparent card background.
    let mut color_buf = vec![[0.0_f32; 4]; w * h];
    let light = Vec3::new(-0.45, -0.6, 0.75).normalized();
    let view_grad = Vec3::new(sy * cp, cy * cp, -sp);
    let edge = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| -> f32 {
        (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
    };

    let mut raster = |mesh: &Mesh, opacity: f32, cull_backfaces: bool, write_depth: bool| {
        for tri in &mesh.tris {
            let va = mesh.verts[tri[0] as usize];
            let vb = mesh.verts[tri[1] as usize];
            let vc = mesh.verts[tri[2] as usize];
            let n = (vb - va).cross(vc - va);
            if n.length() < 1e-8 {
                continue;
            }
            if cull_backfaces && n.dot(view_grad) >= 0.0 {
                continue;
            }
            let shade = 0.34 + 0.66 * n.normalized().dot(light).abs();
            let sr = (SUP_COL.r() as f32 / 255.0 * shade).clamp(0.0, 1.0);
            let sg = (SUP_COL.g() as f32 / 255.0 * shade).clamp(0.0, 1.0);
            let sb = (SUP_COL.b() as f32 / 255.0 * shade).clamp(0.0, 1.0);
            let a = screen(project(va));
            let b = screen(project(vb));
            let c = screen(project(vc));
            let area = edge((a.0, a.1), (b.0, b.1), (c.0, c.1));
            if area.abs() < 1e-7 {
                continue;
            }
            let min_x = a.0.min(b.0).min(c.0).floor().max(0.0) as usize;
            let max_x = (a.0.max(b.0).max(c.0).ceil() as usize).min(w.saturating_sub(1));
            let min_y = a.1.min(b.1).min(c.1).floor().max(0.0) as usize;
            let max_y = (a.1.max(b.1).max(c.1).ceil() as usize).min(h.saturating_sub(1));
            if max_x < min_x || max_y < min_y {
                continue;
            }
            for y in min_y..=max_y {
                for x in min_x..=max_x {
                    let px = x as f32 + 0.5;
                    let py = y as f32 + 0.5;
                    let w0 = edge((b.0, b.1), (c.0, c.1), (px, py)) / area;
                    let w1 = edge((c.0, c.1), (a.0, a.1), (px, py)) / area;
                    let w2 = 1.0 - w0 - w1;
                    if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                        continue;
                    }
                    let z = w0 * a.2 + w1 * b.2 + w2 * c.2;
                    let idx = y * w + x;
                    if z < depth_buf[idx] {
                        if write_depth {
                            depth_buf[idx] = z;
                        }
                        let dst = &mut color_buf[idx];
                        dst[0] = sr * opacity + dst[0] * (1.0 - opacity);
                        dst[1] = sg * opacity + dst[1] * (1.0 - opacity);
                        dst[2] = sb * opacity + dst[2] * (1.0 - opacity);
                        dst[3] = opacity + dst[3] * (1.0 - opacity);
                    }
                }
            }
        }
    };

    raster(solid, 1.0, false, true);
    raster(ghost, 0.30, true, false);

    let mut pixels = Vec::with_capacity(out_w * out_h);
    for y in 0..out_h {
        for x in 0..out_w {
            let mut acc = [0.0_f32; 4];
            for dy in 0..SS {
                for dx in 0..SS {
                    let c = color_buf[(y * SS + dy) * w + x * SS + dx];
                    for k in 0..4 {
                        acc[k] += c[k];
                    }
                }
            }
            let n = (SS * SS) as f32;
            pixels.push(egui::Color32::from_rgba_premultiplied(
                (acc[0] / n * 255.0).clamp(0.0, 255.0) as u8,
                (acc[1] / n * 255.0).clamp(0.0, 255.0) as u8,
                (acc[2] / n * 255.0).clamp(0.0, 255.0) as u8,
                (acc[3] / n * 255.0).clamp(0.0, 255.0) as u8,
            ));
        }
    }
    let image = egui::ColorImage {
        size: [out_w, out_h],
        pixels,
    };
    let texture = p
        .ctx()
        .load_texture(name.clone(), image, egui::TextureOptions::LINEAR);
    p.ctx().data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<PreviewTextures>(cache_id);
        cache.map.insert(name, (hash, texture.clone()));
    });
    p.image(
        texture.id(),
        rect,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );
}

/// Which of the two recent lists a row belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecentKind {
    Model,
    Project,
}

/// The configuration question that is up: naming a save, switching away from
/// changed values, or removing a preset.
#[derive(Clone)]
enum ConfigPrompt {
    /// Typing a name for the values now in the panels; `after` is the preset
    /// to switch to once the save lands.
    SaveName {
        draft: String,
        after: Option<String>,
    },
    /// Moving to `target` (`None` is Default) while the panels hold values
    /// the active preset does not.
    Switch {
        target: Option<String>,
        diffs: Vec<String>,
    },
    /// Taking `name` off the list.
    Remove { name: String },
}

/// The named configurations, except in tests, which keep theirs in a
/// throwaway file so a test run never rewrites the real menu.
#[cfg(not(test))]
fn startup_presets() -> Presets {
    Presets::load()
}

#[cfg(test)]
fn startup_presets() -> Presets {
    Presets::at(std::env::temp_dir().join("pinto-slicer-test-presets"))
}

/// The desktop's own two recent lists, except in tests, which keep their rows
/// in throwaway files so a test run never rewrites the real menus.
#[cfg(not(test))]
fn startup_recents() -> (Recent, Recent) {
    let models = Recent::load("recent-models");
    let projects = Recent::load("recent-projects");
    // The list used to be one file of everything opened: split it once, the
    // first time the two new stores are empty, so no row is lost.
    if models.is_empty() && projects.is_empty() {
        let mut models = models;
        let mut projects = projects;
        for path in Recent::load("recent").paths().to_vec() {
            if project::is_project(&path) {
                projects.remember(&path);
            } else {
                models.remember(&path);
            }
        }
        return (models, projects);
    }
    (models, projects)
}

#[cfg(test)]
fn startup_recents() -> (Recent, Recent) {
    (
        Recent::at(std::env::temp_dir().join("pinto-slicer-test-recent-models")),
        Recent::at(std::env::temp_dir().join("pinto-slicer-test-recent-projects")),
    )
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Every STL or OBJ file directly inside `dir`.
fn folder_models(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            if ext == "stl" || ext == "obj" {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Where a job file is first offered: the desktop, or the home folder when
/// there is none. A project that has been saved or opened wins over this —
/// its folder is where the job belongs.
fn default_export_dir() -> String {
    match home_dir() {
        Some(h) => {
            let desktop = h.join("Desktop");
            if desktop.is_dir() {
                desktop.display().to_string()
            } else {
                h.display().to_string()
            }
        }
        None => "resin-job".to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_support_preview_builds_finite_geometry() {
        let cfg = super::supports::SupportConfig::default();
        for kind in [
            super::SupportPreview::Height,
            super::SupportPreview::Base,
            super::SupportPreview::Tip,
            super::SupportPreview::Grow,
            super::SupportPreview::Branch,
        ] {
            let (mesh, ghost, caption) = super::preview_scene(&cfg, kind);
            assert!(!mesh.tris.is_empty(), "preview has no triangles");
            assert!(!caption.is_empty(), "preview has no caption");
            for mesh in [&mesh, &ghost] {
                assert!(mesh
                    .verts
                    .iter()
                    .all(|v| v.x.is_finite() && v.y.is_finite() && v.z.is_finite()));
            }
        }
    }

    #[test]
    fn every_tool_carries_its_own_name_glyph_and_key() {
        let mut keys: Vec<&str> = Vec::new();
        for tool in super::Tool::ALL {
            assert!(
                !tool.label().is_empty(),
                "{tool:?} has no label for the strip"
            );
            assert!(!tool.hint().is_empty(), "{tool:?} has no hint for the tip");
            let key = tool.shortcut().name();
            assert!(
                tool.tip().contains(key),
                "{tool:?} does not name its key {key} in {:?}",
                tool.tip()
            );
            assert!(!keys.contains(&key), "two tools answer to {key}");
            keys.push(key);
        }
    }

    #[test]
    fn playback_loops_or_rests_on_the_last_layer() {
        let looping = super::Playback::default();
        assert!(
            looping.looping,
            "a plate plays over and over unless told otherwise"
        );
        assert_eq!(looping.step(2, 4), (3, true), "mid-plate it just walks on");
        assert_eq!(
            looping.step(3, 4),
            (0, true),
            "the loop starts the plate over"
        );

        let once: super::Playback = super::Playback {
            looping: false,
            ..Default::default()
        };
        assert_eq!(
            once.step(3, 4),
            (3, false),
            "without a loop playback stops on top"
        );
        assert_eq!(once.step(0, 1), (0, false), "a single layer cannot advance");
    }

    #[test]
    fn the_ladder_runs_exponentially_faster_than_its_labels() {
        // The slowest pill doubles the base pace and every step up quadruples
        // it: the labels say 0.5× to 4×, the film runs 2× to 128×.
        for (&label, &real) in super::SPEEDS.iter().zip(super::REAL_SPEEDS.iter()) {
            let each = super::Playback {
                speed: label,
                ..Default::default()
            }
            .per_layer();
            assert_eq!(
                each,
                (super::BASE_PER_LAYER / real).max(0.0005),
                "{label}× is running the wrong pace"
            );
        }
        assert_eq!(super::speed_label(1.0), "1×");
        assert_eq!(super::speed_label(0.5), "0.5×");
    }

    #[test]
    fn a_command_key_is_not_its_bare_letter() {
        let mut plain = egui::InputState::default();
        plain.events.push(egui::Event::Key {
            key: egui::Key::O,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        assert!(
            !super::OPEN.pressed(&plain),
            "a bare O must not open a file"
        );
        let mut with_command = plain.clone();
        with_command.modifiers.command = true;
        assert!(super::OPEN.pressed(&with_command));
    }

    use super::*;
    use crate::formats;

    /// A window with the sample pieces on the plate.
    fn app_with_a_piece() -> App {
        let mut app = App::new(Launch::default());
        app.add_sample_scene();
        app.tool = Tool::Move;
        app
    }

    fn assert_world_matches_models(app: &App) {
        for (entry, world) in app.models.iter().zip(&app.world) {
            let (want_min, want_max) = entry.mesh.transformed(&entry.transform).bounds();
            let (min, max) = world.bounds();
            assert!((min - want_min).length() < 1e-3, "stale rendered minimum");
            assert!((max - want_max).length() < 1e-3, "stale rendered maximum");
        }
    }

    #[test]
    fn transform_scale_is_uniform_by_default_but_can_be_per_axis() {
        assert!(App::new(Launch::default()).uniform_scale);
        let before = Vec3::new(1.0, 2.0, 3.0);
        assert_eq!(
            edited_scale(before, Vec3::new(1.0, 2.5, 3.0), true),
            Vec3::new(2.5, 2.5, 2.5)
        );
        assert_eq!(
            edited_scale(before, Vec3::new(1.0, 2.5, 3.0), false),
            Vec3::new(1.0, 2.5, 3.0)
        );
        assert_eq!(
            edited_scale(before, Vec3::new(8.0, 2.0, 3.0), true),
            Vec3::new(5.0, 5.0, 5.0),
            "the shared value keeps the existing scale limits"
        );
    }

    #[test]
    fn a_ring_lands_on_the_snap_step() {
        assert_eq!(
            snap_angle(37.4, true, 5.0),
            35.0,
            "37.4 rounds to the 5° step"
        );
        assert_eq!(snap_angle(37.4, false, 5.0), 37.4, "no snap, no rounding");
        assert_eq!(snap_angle(-37.4, true, 5.0), -35.0, "the sign is kept");
        let guarded = snap_angle(37.4, true, 0.0);
        assert!(
            guarded.is_finite(),
            "a zero step must not divide by nothing"
        );
    }

    #[test]
    fn dropping_only_lowers_what_is_picked() {
        let mut app = app_with_a_piece();
        app.models[0].transform.pos.z += 12.0;
        app.models[1].transform.pos.z += 12.0;
        app.refresh_world();
        app.selection = Selection::single(0);
        app.drop_to_plate();
        assert!(
            app.models[0].bounds().0.z.abs() < 1e-3,
            "the picked piece lands"
        );
        assert!(
            (app.models[1].bounds().0.z - 12.0).abs() < 1e-3,
            "a piece nobody picked keeps its height"
        );
    }

    #[test]
    fn auto_layout_updates_the_rendered_models_not_only_the_transforms() {
        let mut app = app_with_a_piece();
        for model in &mut app.models {
            model.transform.pos = Vec3::new(20.0, 15.0, 9.0);
        }
        app.refresh_world();
        app.arrange_all(false);
        assert_world_matches_models(&app);
        let a = layout::bounds_centre(app.world[0].bounds());
        let b = layout::bounds_centre(app.world[1].bounds());
        assert!((a - b).length() > 1.0, "the pieces were not arranged");
        assert!(app.world.iter().all(|m| m.bounds().0.z.abs() < 1e-3));
    }

    #[test]
    fn a_new_piece_does_not_disturb_the_pieces_already_on_the_plate() {
        let mut app = app_with_a_piece();
        app.models[0].transform.pos = Vec3::new(-35.0, -12.0, 0.0);
        app.models[1].transform.pos = Vec3::new(32.0, 18.0, 0.0);
        app.refresh_world();
        let before: Vec<_> = app.models.iter().map(|model| model.transform).collect();

        let index = app.models.len();
        app.models
            .push(ModelEntry::new(mesh::sample_block(), Transform::default()));
        assert!(app.place_new_model(index), "the plate has room");

        for (i, old) in before.iter().enumerate() {
            assert_eq!(app.models[i].transform, *old, "piece {i} moved");
        }
        let (min, max) = app.models[index].bounds();
        assert!(min.z.abs() < 1e-3, "the new piece sits on the plate");
        for old in &app.models[..index] {
            let (old_min, old_max) = old.bounds();
            assert!(
                max.x <= old_min.x - 6.0
                    || min.x >= old_max.x + 6.0
                    || max.y <= old_min.y - 6.0
                    || min.y >= old_max.y + 6.0,
                "the new piece overlaps a piece already on the plate"
            );
        }
        assert_world_matches_models(&app);
    }

    #[test]
    fn importing_another_model_keeps_the_placed_models_where_they_are() {
        let mut app = app_with_a_piece();
        app.models[0].transform.pos = Vec3::new(-35.0, -12.0, 0.0);
        app.models[1].transform.pos = Vec3::new(32.0, 18.0, 0.0);
        app.refresh_world();
        let before: Vec<_> = app.models.iter().map(|model| model.transform).collect();

        let path = std::env::temp_dir().join("pinto_slicer_import_keeps_layout.stl");
        let mut bytes = vec![0u8; 80];
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 12]);
        for vertex in [[0.0f32, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0]] {
            for coordinate in vertex {
                bytes.extend_from_slice(&coordinate.to_le_bytes());
            }
        }
        bytes.extend_from_slice(&[0u8; 2]);
        std::fs::write(&path, &bytes).unwrap();

        app.load_path(&path);
        assert_eq!(app.models.len(), before.len() + 1);
        for (i, old) in before.iter().enumerate() {
            assert_eq!(app.models[i].transform, *old, "piece {i} moved");
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn centring_updates_the_rendered_model_not_only_the_gizmo() {
        let mut app = app_with_a_piece();
        app.selection = Selection::single(0);
        app.models[0].transform.pos = Vec3::new(40.0, -20.0, 12.0);
        app.refresh_world();
        app.centre_selected();
        assert_world_matches_models(&app);
        let (min, max) = app.world[0].bounds();
        let centre = layout::bounds_centre((min, max));
        assert!(centre.x.abs() < 1e-3, "rendered X is {centre:?}");
        assert!(centre.y.abs() < 1e-3, "rendered Y is {centre:?}");
        assert!(min.z.abs() < 1e-3, "rendered piece is not on the plate");
    }

    #[test]
    fn alignment_and_spacing_update_all_selected_rendered_models() {
        let mut app = app_with_a_piece();
        app.selection.only(0..app.models.len());
        app.align_picked(0, layout::Alignment::Centre);
        assert_world_matches_models(&app);
        let a = layout::bounds_centre(app.world[0].bounds());
        let b = layout::bounds_centre(app.world[1].bounds());
        assert!((a.x - b.x).abs() < 1e-3);

        app.distribute_picked(0, true);
        assert_world_matches_models(&app);
        let mut boxes = [app.world[0].bounds(), app.world[1].bounds()];
        boxes.sort_by(|a, b| a.0.x.total_cmp(&b.0.x));
        assert!((boxes[0].1.x + app.layout_gap - boxes[1].0.x).abs() < 1e-3);
    }

    #[test]
    fn undo_and_redo_restore_models_settings_and_rendered_geometry() {
        let mut app = app_with_a_piece();
        app.history = Some(project::History::new(app.project()));
        let original = app.models[0].transform;
        let exposure = app.settings.exposure;
        app.models[0].transform.pos.x += 25.0;
        app.settings.exposure = 7.0;
        app.touched();
        app.undo();
        assert_eq!(app.models[0].transform, original);
        assert_eq!(app.settings.exposure, exposure);
        assert_world_matches_models(&app);
        assert!(app.can_redo());
        app.redo();
        assert!((app.models[0].transform.pos.x - original.pos.x - 25.0).abs() < 1e-4);
        assert_eq!(app.settings.exposure, 7.0);
        assert_world_matches_models(&app);
    }

    #[test]
    fn a_quit_asks_about_changes_that_were_never_written() {
        let mut app = App::new(Launch::default());
        assert!(!app.unsaved_changes(), "an untouched plate is not a change");

        // A move, a scale, a delete: whatever the tools do to the plate.
        app.touched();
        assert!(
            app.unsaved_changes(),
            "a plate that was worked on is unwritten"
        );

        let path = std::env::temp_dir().join("resin_slicer_quit_prompt.rslice");
        let _ = std::fs::remove_file(&path);
        app.quit_after_save = true;
        app.start_project_save(path.clone());
        for _ in 0..200 {
            app.poll_project();
            if app.project_job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!app.unsaved_changes(), "a save settles the question");
        assert!(app.quit_now, "the window closes once the write lands");
        app.quit_now = false;

        app.record_change();
        assert!(
            app.unsaved_changes(),
            "moving the plate after a save counts"
        );

        // Quitting without saving is the same question answered differently.
        app.saved_serial = app.change_serial;
        assert!(!app.unsaved_changes());

        // A close this app asked for comes back as a close request on the next
        // frame. It must not be answered with the question that asked for it,
        // or the window can never be closed at all.
        app.record_change();
        assert!(app.asks_about_closing(), "unwritten work is asked about");
        let ctx = egui::Context::default();
        app.close_window(&ctx);
        assert!(app.closing);
        assert!(!app.quit_prompt, "the question steps out of its own way");
        assert!(
            !app.asks_about_closing(),
            "our own close must not be caught and cancelled"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_copy_question_makes_as_many_copies_as_asked_for() {
        let mut app = app_with_a_piece();
        make_room(&mut app);
        app.selection = Selection::single(0);
        let before = app.models.len();
        app.copies = 4;
        app.copy_prompt = false;
        app.duplicate_selected_many(app.copies);
        assert_eq!(app.models.len(), before + 4, "four copies of one piece");
        assert_eq!(
            app.selection.pieces(),
            (before..before + 4).collect::<Vec<_>>(),
            "the copies are what is picked afterwards"
        );

        // Each copy is a piece of its own, with a name that tells it apart.
        let mut names: Vec<String> = app.models[before..]
            .iter()
            .map(|m| m.mesh.name.clone())
            .collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 4, "every copy is named differently");

        // And they are laid out apart, not stacked on one another.
        for (i, a) in app.world.iter().enumerate().skip(before) {
            let (a_min, a_max) = a.bounds();
            for (j, b) in app.world.iter().enumerate().skip(i + 1) {
                let (b_min, b_max) = b.bounds();
                let apart = a_min.x > b_max.x
                    || b_min.x > a_max.x
                    || a_min.y > b_max.y
                    || b_min.y > a_max.y;
                assert!(apart, "copies {i} and {j} overlap");
            }
        }
    }

    #[test]
    fn a_mirrored_copy_stands_beside_the_original_the_other_way_round() {
        let mut app = app_with_a_piece();
        make_room(&mut app);
        app.selection = Selection::single(0);
        let before = app.models.len();
        let original = app.models[0].transform;
        assert_eq!(app.mirror_axis, 0, "X is what the question opens on");
        app.mirror_copy_selected(app.mirror_axis);

        assert_eq!(
            app.models.len(),
            before + 1,
            "one copy, not a flip in place"
        );
        let copy = app.models[before].transform;
        assert!(copy.mirror.x, "the copy is the mirrored one");
        assert!(!original.mirror.x, "the original is left as it was");
        assert!(
            (copy.pos.x - original.pos.x).abs() > 1.0,
            "the copy sits beside the original"
        );
        assert!(app.models[before].mesh.name.ends_with("mirrored"));
        assert_eq!(app.selection.primary(), Some(before));
        let (min, max) = app.world[before].bounds();
        assert!(min.z >= -0.01 && max.z > min.z, "the copy is on the plate");

        // The question's axis is the one that gets flipped, and only that one.
        app.selection = Selection::single(0);
        app.mirror_copy_selected(1);
        let by_y = app.models[app.models.len() - 1].transform;
        assert!(by_y.mirror.y, "Y flips front and back");
        assert!(!by_y.mirror.x, "and leaves left and right alone");
        assert!(
            (by_y.pos.x - original.pos.x).abs() > 1.0,
            "the copy still lands beside the original"
        );
    }

    #[test]
    fn configurations_save_diff_and_switch() {
        let store = std::env::temp_dir().join("pinto_slicer_test_configs_save.json");
        let _ = std::fs::remove_file(&store);
        let mut app = app_with_a_piece();
        app.presets = Presets::at(store.clone());
        assert!(
            app.config_diffs().is_empty(),
            "a fresh plate sits on Default with its values"
        );
        // A name that is only whitespace is not a name.
        app.save_config_as("   ");
        assert!(app.presets.is_empty());
        // Change one thing and the panel says which.
        app.settings.exposure = 7.0;
        let diffs = app.config_diffs();
        assert_eq!(diffs.len(), 1, "{diffs:?}");
        assert!(diffs[0].starts_with("Exposure time"), "{diffs:?}");
        // Saving under a name makes the row and the values agree.
        app.save_config_as("Fast print");
        assert_eq!(app.config_active.as_deref(), Some("Fast print"));
        assert!(app.config_diffs().is_empty());
        assert!(app.presets.find("Fast print").is_some());
        // Switching away with a tweak asks instead of dropping it.
        app.settings.motor_speed = 500.0;
        app.switch_config(None);
        match &app.config_prompt {
            Some(ConfigPrompt::Switch { target, diffs }) => {
                assert!(target.is_none(), "the target was Default");
                assert_eq!(diffs.len(), 1, "{diffs:?}");
                assert!(diffs[0].starts_with("Motor speed"), "{diffs:?}");
            }
            _ => panic!("switching with changes should have asked first"),
        }
        // Discard: Default loads back, tweaks and all.
        app.apply_config(None);
        assert!(app.config_prompt.is_none());
        assert!((app.settings.exposure - 1.5).abs() < 1e-4);
        assert!((app.settings.motor_speed - 300.0).abs() < 1e-4);
        assert_eq!(app.config_active, None);
        // The saved row still loads its own values.
        app.apply_config(Some("Fast print".into()));
        assert!((app.settings.exposure - 7.0).abs() < 1e-4);
        assert_eq!(app.config_active.as_deref(), Some("Fast print"));
        // Update writes the current values into the active row.
        app.settings.light_off_delay = 6.0;
        assert!(app.update_active_config());
        assert!(app.config_diffs().is_empty());
        assert!(
            (app.presets
                .find("Fast print")
                .unwrap()
                .print
                .light_off_delay
                - 6.0)
                .abs()
                < 1e-4
        );
        // Remove drops the row; the panels keep whatever they hold.
        app.remove_config("Fast print");
        assert!(app.presets.find("Fast print").is_none());
        assert_eq!(app.config_active, None, "removing the active row frees it");
        let _ = std::fs::remove_file(&store);
    }

    #[test]
    fn clicking_default_on_an_old_project_asks_before_reloading() {
        let mut app = app_with_a_piece();
        // An opened project restores its own settings but has no active
        // configuration row. Clicking Default must therefore compare the
        // project values with the built-in defaults and ask first.
        app.settings.supports.tip.length = 3.0;
        app.settings.supports.tip.upper_diameter = 0.6;
        app.settings.supports.branch_diameter = 0.9;
        assert_eq!(app.config_active, None);
        app.switch_config(None);
        match &app.config_prompt {
            Some(ConfigPrompt::Switch { target, diffs }) => {
                assert!(target.is_none(), "the target was Default");
                assert!(
                    diffs.iter().any(|line| line.starts_with("Tip length")),
                    "{diffs:?}"
                );
                assert!(
                    diffs.iter().any(|line| line.starts_with("Branch Ø")),
                    "{diffs:?}"
                );
            }
            _ => panic!("Default on an old project should ask first"),
        }
        // Discard applies the built-in defaults and settles the row.
        app.apply_config(None);
        assert!(app.config_prompt.is_none());
        assert!((app.settings.supports.tip.length - 2.5).abs() < 1e-4);
        assert!((app.settings.supports.tip.upper_diameter - 0.50).abs() < 1e-4);
        assert_eq!(app.config_active, None);
        // A second click with nothing to change stays silent.
        app.switch_config(None);
        assert!(app.config_prompt.is_none());
    }

    #[test]
    fn loading_a_row_that_matches_keeps_the_slice_fresh() {
        let mut app = app_with_a_piece();
        app.save_config_as("Mirror of now");
        let revision = app.revision;
        // Loading the row that already holds the panels' values is a no-op:
        // the slice stays fresh and the export stays ready.
        app.apply_config(Some("Mirror of now".into()));
        assert_eq!(app.revision, revision);
        assert_eq!(app.config_active.as_deref(), Some("Mirror of now"));
        // A real difference still lands, exactly once.
        app.settings.exposure = 2.0;
        app.apply_config(Some("Mirror of now".into()));
        assert_eq!(app.revision, revision + 1);
        assert_eq!(app.settings.exposure, 1.5);
        // And switching back to what is on screen never bumps again.
        app.apply_config(Some("Mirror of now".into()));
        assert_eq!(app.revision, revision + 1);
    }

    #[test]
    fn a_missing_preset_falls_back_to_default() {
        let store = std::env::temp_dir().join("pinto_slicer_test_configs_missing.json");
        let _ = std::fs::remove_file(&store);
        let mut app = app_with_a_piece();
        app.presets = Presets::at(store.clone());
        app.settings.exposure = 9.0;
        app.apply_config(Some("Ghost".into()));
        assert!((app.settings.exposure - 1.5).abs() < 1e-4);
        assert_eq!(app.config_active, None);
        assert!(app.status.contains("is gone"), "{}", app.status);
        // Default is read-only: there is nothing to update.
        assert!(!app.update_active_config());
        let _ = std::fs::remove_file(&store);
    }

    #[test]
    fn recent_lists_what_was_opened_and_opens_it_again() {
        let mut app = app_with_a_piece();
        app.export.stem = "recent-project".into();
        let path = std::env::temp_dir().join("resin_slicer_recent.rslice");
        app.project().save(&path).unwrap();

        let mut app = app_with_a_piece();
        app.load_path(&path);
        let remembered = std::fs::canonicalize(&path).unwrap();
        assert_eq!(
            app.recent_projects.paths().first(),
            Some(&remembered),
            "a project lands on the project list"
        );
        assert!(
            !app.recent_models.paths().contains(&remembered),
            "a project never lands on the model list"
        );
        assert!(
            !app.unsaved_changes(),
            "a project that was just opened is not waiting to be saved"
        );

        // Opening the same file again must not add a second row.
        let before = app.recent_projects.paths().len();
        app.load_path(&path);
        assert_eq!(app.recent_projects.paths().len(), before);

        // A row whose file has gone is dropped, with a word on the plate.
        let gone = std::env::temp_dir().join("resin_slicer_recent_gone.rslice");
        app.recent_projects.remember(&gone);
        assert_eq!(app.recent_projects.paths().first(), Some(&gone));
        app.open_recent(&gone, RecentKind::Project);
        assert!(!app.recent_projects.paths().contains(&gone));
        assert!(app.status.contains("no longer on disk"), "{}", app.status);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_job_file_starts_where_the_project_lives() {
        let mut app = app_with_a_piece();

        // With no project yet, the desktop is the first offer, or the home
        // folder on a machine without one.
        match home_dir() {
            Some(h) => {
                let expected = if h.join("Desktop").is_dir() {
                    h.join("Desktop")
                } else {
                    h
                };
                assert_eq!(std::path::Path::new(&app.export.dir), expected);
            }
            None => assert_eq!(app.export.dir, "resin-job"),
        }

        // An opened project tells the job file where to live. Paths, not
        // strings: Windows temp folders carry a trailing backslash that a
        // folder taken off a file name does not.
        let path = std::env::temp_dir().join("resin_slicer_export_dir.rslice");
        app.project().save(&path).unwrap();
        app.load_path(&path);
        assert_eq!(std::path::Path::new(&app.export.dir), std::env::temp_dir());

        // So does a save to a new place.
        let folder = std::env::temp_dir().join("resin_slicer_export_dir_project");
        std::fs::create_dir_all(&folder).unwrap();
        app.start_project_save(folder.join("moved.rslice"));
        for _ in 0..200 {
            app.poll_project();
            if app.project_job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(std::path::Path::new(&app.export.dir), folder);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn opening_a_self_contained_project_restores_meshes_and_resets_history() {
        let mut app = app_with_a_piece();
        app.settings.exposure = 4.25;
        app.export.stem = "case-project".into();
        app.selection.only(0..app.models.len());
        let path = std::env::temp_dir().join("resin_slicer_ui_project.rslice");
        app.project().save(&path).unwrap();
        app.models.clear();
        app.refresh_world();
        app.load_path(&path);
        assert_eq!(app.models.len(), 2);
        assert_eq!(app.settings.exposure, 4.25);
        assert_eq!(app.export.stem, "case-project");
        assert_eq!(app.selection.len(), 2);
        assert_eq!(app.project_path.as_deref(), Some(path.as_path()));
        assert!(!app.can_undo());
        assert_world_matches_models(&app);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn background_project_save_and_open_round_trip() {
        let mut app = app_with_a_piece();
        app.export.stem = "background-project".into();
        let path = std::env::temp_dir().join("resin_slicer_background_project.rslice");
        app.start_project_save(path.clone());
        for _ in 0..200 {
            app.poll_project();
            if app.project_job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.project_job.is_none(), "save did not finish");
        assert!(path.exists());
        app.models.clear();
        app.refresh_world();
        app.start_project_open(path.clone());
        for _ in 0..200 {
            app.poll_project();
            if app.project_job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.project_job.is_none(), "open did not finish");
        assert_eq!(app.models.len(), 2);
        assert_eq!(app.export.stem, "background-project");
        assert!(!app.can_undo());
        assert_world_matches_models(&app);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn cancelling_or_undoing_a_live_drag_finalizes_its_geometry_change() {
        let mut app = app_with_a_piece();
        app.history = Some(project::History::new(app.project()));
        let original = app.models[0].transform;
        app.grab_handles(gizmo::Handle::Axis(0));
        app.drag_handles(gizmo::Change::Move(Vec3::new(18.0, 0.0, 0.0)));
        let revision = app.revision;
        app.cancel_gesture();
        assert!(app.revision > revision);
        assert!(app.can_undo());
        app.undo();
        assert_eq!(app.models[0].transform, original);
        assert_world_matches_models(&app);
    }

    #[test]
    fn a_background_open_never_discards_edits_made_while_loading() {
        let mut app = app_with_a_piece();
        let path = std::env::temp_dir().join("resin_slicer_open_race.rslice");
        app.project().save(&path).unwrap();
        app.start_project_open(path.clone());
        app.models.clear();
        app.touched();
        for _ in 0..200 {
            app.poll_project();
            if app.project_job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.models.is_empty(), "the live edit was overwritten");
        assert!(app.status.contains("was not opened"));
        assert!(app.can_undo());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_noop_layout_action_preserves_redo() {
        let mut app = app_with_a_piece();
        app.history = Some(project::History::new(app.project()));
        app.models[0].transform.pos.x += 12.0;
        app.touched();
        app.undo();
        assert!(app.can_redo());
        app.selection.only(0..app.models.len());
        // Two outer centres are already evenly distributed by definition.
        app.distribute_picked(0, false);
        assert!(app.can_redo());
        app.redo();
        assert!(app.models[0].transform.pos.x >= 12.0);
    }

    #[test]
    fn the_gap_is_a_floor_not_a_ceiling() {
        assert_eq!(
            supports::gap_rise(0.0, 6.0),
            6.0,
            "a piece on the plate rises"
        );
        assert_eq!(
            supports::gap_rise(12.0, 6.0),
            0.0,
            "a raised piece is left alone"
        );
        assert_eq!(
            supports::gap_rise(-2.0, 6.0),
            8.0,
            "a sunken piece rises further"
        );
        assert_eq!(
            supports::gap_rise(0.0, -4.0),
            0.0,
            "a negative gap is no gap"
        );
    }

    #[test]
    fn the_gizmo_sits_on_the_middle_of_the_piece() {
        let app = app_with_a_piece();
        let g = app
            .gizmo_for()
            .expect("a piece is picked, so there is a gizmo");
        let idx = app.selection.primary().unwrap();
        let m = &app.models[idx];
        let want = layout::bounds_centre(m.bounds());
        assert!(
            (g.origin - want).length() < 1e-3,
            "handles at {:?}, piece centre {want:?}",
            g.origin
        );
    }

    #[test]
    fn the_gizmo_follows_the_piece_when_it_is_moved() {
        let mut app = app_with_a_piece();
        app.models[0].transform.pos = Vec3::new(-60.0, 25.0, 0.0);
        app.refresh_world();
        let g = app.gizmo_for().unwrap();
        let (min, max) = app.models[0]
            .mesh
            .transformed(&app.models[0].transform)
            .bounds();
        assert!(
            (g.origin - layout::bounds_centre((min, max))).length() < 1e-3,
            "the handles have to travel with the piece"
        );
        // and once both pieces are apart, the gizmo is on the picked one
        app.selection = Selection::single(1);
        let other = app.gizmo_for().unwrap();
        assert!((other.origin - g.origin).length() > 20.0);
    }

    #[test]
    fn the_gizmo_sits_on_the_middle_of_what_is_picked() {
        let mut app = app_with_a_piece();
        app.selection.only(0..app.models.len());
        let g = app.gizmo_for().unwrap();
        // the handles sit on the average of the pieces' own centres: the very
        // points a turn or a resize holds still, so the ring you grab is the
        // middle the piece turns about
        let mut sum = Vec3::ZERO;
        for m in &app.models {
            sum = sum + m.transform.apply(layout::bounds_centre(m.mesh.bounds()));
        }
        let want = sum * (1.0 / app.models.len() as f32);
        assert!(
            (g.origin - want).length() < 1e-3,
            "handles at {:?}, middle of what is picked {want:?}",
            g.origin
        );
    }

    /// Put the other pieces out of the way so a click can only mean one thing.
    fn make_room(app: &mut App) {
        for (i, m) in app.models.iter_mut().enumerate().skip(1) {
            m.transform.pos = Vec3::new(300.0 * i as f32, 0.0, 0.0);
        }
        app.refresh_world();
        app.selection = Selection::none();
    }

    fn click_at(app: &mut App, at: Vec3) {
        let (w, h) = (900.0_f32, 700.0_f32);
        let view = render::View::new(&app.cam, w, h);
        let (x, y, _) = view
            .project(at)
            .expect("that point is in front of the camera");
        app.click_in_view(egui::pos2(x, y), w, h, false);
    }

    #[test]
    fn removing_a_piece_leaves_the_drawn_plate_in_step_with_the_pieces() {
        let mut app = app_with_a_piece();
        make_room(&mut app);
        app.selection = Selection::single(0);
        app.duplicate_selected();
        app.arrange_all(true);
        assert!(app.models.len() >= 3, "need a middle piece to remove");
        app.selection = Selection::single(1);
        let gone = app.models[1].mesh.name.clone();
        app.delete_selected();
        assert!(
            app.models.iter().all(|m| m.mesh.name != gone),
            "the picked piece is the one that goes"
        );
        assert_world_matches_models(&app);
    }

    /// The report behind the fix: supports grown, everything deleted, back on
    /// the prepare step, and then a click picks a neighbour of what the picture
    /// shows, so the delete removes the wrong piece. The picture is drawn from
    /// `world` and a click walks `models`; the two have to stay index for index.
    #[test]
    fn an_orthographic_plate_picks_what_the_screen_shows_and_homes_back() {
        let mut app = app_with_a_piece();
        make_room(&mut app);
        app.arrange_all(true);
        app.cam.ortho = true;
        app.fit_view();
        for i in 0..app.models.len() {
            let (min, max) = app.world[i].bounds();
            click_at(&mut app, (min + max) * 0.5);
            assert_eq!(
                app.selection.primary(),
                Some(i),
                "an orthographic click has to pick the piece it lands on"
            );
        }

        // The house is an angle, not a lens: it decides the way the plate is
        // looked at and leaves the lens and the framing where they were.
        app.cam.align_eye_to(Vec3::new(0.0, 0.0, 1.0));
        let before = app.cam.dist;
        app.cam.home();
        let fresh = Camera::default();
        assert_eq!(app.cam.yaw, fresh.yaw);
        assert_eq!(app.cam.pitch, fresh.pitch);
        assert!(app.cam.ortho);
        assert_eq!(app.cam.dist, before);
    }

    #[test]
    fn a_click_after_a_removal_picks_the_piece_the_picture_shows() {
        let mut app = app_with_a_piece();
        make_room(&mut app);
        app.selection = Selection::single(0);
        app.duplicate_selected();
        app.arrange_all(true);
        app.selection = Selection::single(0);
        app.open_step(Tab::Supports);
        app.start_supports_and_wait();
        app.clear_supports();
        app.open_step(Tab::Prepare);
        app.selection = Selection::single(1);
        let gone = app.models[1].mesh.name.clone();
        app.delete_selected();
        app.fit_view();
        for i in 0..app.models.len() {
            let (min, max) = app.world[i].bounds();
            click_at(&mut app, (min + max) * 0.5);
            assert_eq!(
                app.selection.primary(),
                Some(i),
                "clicking piece {i} has to pick piece {i}, not a neighbour"
            );
        }
        assert!(
            app.models.iter().all(|m| m.mesh.name != gone),
            "and the piece that went is still the picked one"
        );
    }

    #[test]
    fn clicking_the_face_of_a_piece_picks_it() {
        let mut app = app_with_a_piece();
        make_room(&mut app);
        let centre = app.models[0]
            .transform
            .apply(layout::bounds_centre(app.models[0].mesh.bounds()));
        click_at(&mut app, centre);
        assert_eq!(
            app.selection.primary(),
            Some(0),
            "clicking a face has to pick the piece that is there"
        );
    }

    #[test]
    fn clicking_the_empty_plate_clears_the_pick() {
        let mut app = app_with_a_piece();
        make_room(&mut app);
        app.selection = Selection::single(0);
        click_at(&mut app, Vec3::new(-400.0, -380.0, 0.0));
        assert!(app.selection.is_empty(), "a click on nothing picks nothing");
    }

    #[test]
    fn turning_a_handle_holds_the_piece_in_place() {
        let mut app = app_with_a_piece();
        make_room(&mut app);
        app.selection = Selection::single(0);
        app.tool = Tool::Turn;
        let centre = layout::bounds_centre(app.models[0].mesh.bounds());
        let before = app.models[0].transform.apply(centre);
        app.grab_handles(gizmo::Handle::Axis(2));
        app.drag_handles(gizmo::Change::Turn(35.0));
        let after = app.models[0].transform.apply(centre);
        assert!(
            (after - before).length() < 1e-2,
            "the middle must not wander: {before:?} -> {after:?}"
        );
        assert!(
            app.models[0].transform.rot_deg.z.abs() > 1.0,
            "the piece still has to turn"
        );
    }

    #[test]
    fn turning_a_group_spins_each_piece_about_its_own_pivot_and_drops_it() {
        let mut app = app_with_a_piece();
        app.models[0].transform.rot_deg = Vec3::new(10.0, 20.0, 30.0);
        app.models[1].transform.rot_deg = Vec3::new(-5.0, 15.0, 45.0);
        app.selection.only(0..app.models.len());
        app.tool = Tool::Turn;
        let centres = |app: &App| {
            app.models
                .iter()
                .map(|m| m.transform.apply(layout::bounds_centre(m.mesh.bounds())))
                .collect::<Vec<_>>()
        };
        let before = centres(&app);
        let rotations = app
            .models
            .iter()
            .map(|m| m.transform.rot_deg)
            .collect::<Vec<_>>();
        assert!((before[0] - before[1]).length() > 1.0);
        app.grab_handles(gizmo::Handle::Axis(2));
        app.drag_handles(gizmo::Change::Turn(25.0));
        let after = centres(&app);
        for (i, (&old, &new)) in before.iter().zip(after.iter()).enumerate() {
            assert!(
                (new.x - old.x).abs() < 0.02 && (new.y - old.y).abs() < 0.02,
                "piece {i} moved off its own X/Y pivot: {old:?} -> {new:?}"
            );
            assert!(
                app.models[i].bounds().0.z.abs() < 1e-3,
                "piece {i} was not dropped after turning"
            );
            let turned = app.models[i].transform.rot_deg;
            assert!(
                (turned.z - rotations[i].z - 25.0).abs() < 1e-3,
                "piece {i} did not receive the same 25 degree turn"
            );
            assert!((turned.x - rotations[i].x).abs() < 1e-3);
            assert!((turned.y - rotations[i].y).abs() < 1e-3);
        }
    }

    #[test]
    fn numeric_turning_applies_the_same_delta_to_every_piece() {
        let mut app = app_with_a_piece();
        app.selection.only(0..app.models.len());
        let before = app
            .models
            .iter()
            .map(|m| {
                (
                    m.transform.apply(layout::bounds_centre(m.mesh.bounds())),
                    m.transform.rot_deg,
                )
            })
            .collect::<Vec<_>>();
        app.turn_selected_by(Vec3::new(25.0, 0.0, 0.0));
        for (i, m) in app.models.iter().enumerate() {
            let centre = m.transform.apply(layout::bounds_centre(m.mesh.bounds()));
            assert!((centre - before[i].0).length() < 0.02);
            assert!((m.transform.rot_deg.x - before[i].1.x - 25.0).abs() < 1e-3);
            assert!((m.transform.rot_deg.y - before[i].1.y).abs() < 1e-3);
            assert!((m.transform.rot_deg.z - before[i].1.z).abs() < 1e-3);
        }
    }

    #[test]
    fn dragging_a_handle_moves_the_piece_the_way_the_arrow_points() {
        let mut app = app_with_a_piece();
        app.tool = Tool::Move;
        let before = app.models[0].transform.pos;
        app.grab_handles(gizmo::Handle::Axis(0));
        app.drag_handles(gizmo::Change::Move(Vec3::new(12.0, 0.0, 0.0)));
        let after = app.models[0].transform.pos;
        assert!(
            after.x > before.x + 1.0,
            "X went {} -> {}",
            before.x,
            after.x
        );
        assert!((after.y - before.y).abs() < 1e-3, "only X should change");
        assert!((after.z - before.z).abs() < 1e-3, "only X should change");
    }

    #[test]
    fn a_drag_is_measured_from_where_it_started_not_frame_by_frame() {
        let mut app = app_with_a_piece();
        app.tool = Tool::Move;
        let x0 = app.models[0].transform.pos.x;
        app.grab_handles(gizmo::Handle::Axis(0));
        // the pointer reports the whole travel each frame, as `gizmo::change`
        // does, so the piece must land on 20, not on 10 + 20
        app.drag_handles(gizmo::Change::Move(Vec3::new(10.0, 0.0, 0.0)));
        app.drag_handles(gizmo::Change::Move(Vec3::new(20.0, 0.0, 0.0)));
        assert!((app.models[0].transform.pos.x - x0 - 20.0).abs() < 1e-3);
        // letting go and starting again starts from the new place
        app.grab = None;
        app.grab_handles(gizmo::Handle::Axis(0));
        app.drag_handles(gizmo::Change::Move(Vec3::new(5.0, 0.0, 0.0)));
        assert!((app.models[0].transform.pos.x - x0 - 25.0).abs() < 1e-3);
    }

    #[test]
    fn turning_a_handle_spins_the_piece_and_scaling_resizes_it() {
        let mut app = app_with_a_piece();

        app.tool = Tool::Turn;
        app.grab_handles(gizmo::Handle::Axis(1));
        app.drag_handles(gizmo::Change::Turn(30.0));
        assert!((app.models[0].transform.rot_deg.y - 30.0).abs() < 1e-3);

        app.tool = Tool::Size;
        let before = app.models[0].transform.scale.x;
        app.grab_handles(gizmo::Handle::Axis(0));
        app.drag_handles(gizmo::Change::Size(1.5));
        let after = app.models[0].transform.scale.x;
        assert!((after - before * 1.5).abs() < 1e-3, "{before} -> {after}");
        assert!(after <= 5.0, "and stay within the slider's range");
    }

    #[test]
    fn scaling_a_group_expands_about_the_common_pivot() {
        let mut app = app_with_a_piece();
        app.selection.only(0..app.models.len());
        app.tool = Tool::Size;
        let centres = |app: &App| {
            app.models
                .iter()
                .map(|m| m.transform.apply(layout::bounds_centre(m.mesh.bounds())))
                .collect::<Vec<_>>()
        };
        let before = centres(&app);
        let pivot = before.iter().fold(Vec3::ZERO, |sum, p| sum + *p) * (1.0 / before.len() as f32);
        app.grab_handles(gizmo::Handle::Axis(0));
        app.drag_handles(gizmo::Change::Size(1.25));
        for (&old, &new) in before.iter().zip(centres(&app).iter()) {
            let want = pivot + (old - pivot) * 1.25;
            assert!(
                (new - want).length() < 0.02,
                "{old:?} -> {new:?}, want {want:?}"
            );
        }
    }

    #[test]
    fn a_marquee_picks_everything_it_covers_and_a_click_takes_one() {
        let mut app = app_with_a_piece();
        app.refresh_world();
        let view = render::View::new(&app.cam, 900.0, 700.0);
        let all = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(900.0, 700.0));
        app.select_in(all, &view, false);
        assert_eq!(app.selection.len(), 2, "the whole view holds both pieces");
        // click straight at the middle of the first piece
        let m = &app.models[0];
        let (min, max) = m.bounds();
        let (sx, sy, _) = view.project(layout::bounds_centre((min, max))).unwrap();
        app.click_in_view(egui::pos2(sx, sy), 900.0, 700.0, false);
        assert_eq!(app.selection.len(), 1, "a click takes one piece");
        // an empty box clears it
        let nothing = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        app.select_in(nothing, &view, false);
        assert!(app.selection.is_empty());
    }

    #[test]
    fn picking_survives_moving_and_turning_a_piece() {
        let mut app = app_with_a_piece();
        app.refresh_world();
        let view = render::View::new(&app.cam, 900.0, 700.0);
        let click_piece = |app: &mut App, index: usize| {
            let (min, max) = app.models[index].bounds();
            let (sx, sy, _) = view
                .project(layout::bounds_centre((min, max)))
                .expect("the piece is in front of the camera");
            app.click_in_view(egui::pos2(sx, sy), 900.0, 700.0, false);
        };
        click_piece(&mut app, 0);
        assert_eq!(app.selection.pieces(), &[0]);
        let first_tree = app.models[0].pick_tree();

        app.models[0].transform.pos.x += 20.0;
        app.refresh_world();
        click_piece(&mut app, 0);
        assert_eq!(app.selection.pieces(), &[0]);

        app.models[0].transform.rot_deg.z += 25.0;
        app.refresh_world();
        click_piece(&mut app, 0);
        assert_eq!(app.selection.pieces(), &[0]);
        assert!(
            Arc::ptr_eq(&first_tree, &app.models[0].pick_tree()),
            "moving the piece must not rebuild its picking tree"
        );
    }

    /// The built-in panel values are the reference set; opening a project
    /// or a saved configuration is the only way to start with older ones.
    #[test]
    fn a_fresh_window_starts_with_the_reference_support_defaults() {
        let app = App::new(Launch::default());
        let s = &app.settings.supports;
        assert!((s.height_from_platform - 6.0).abs() < 1e-6);
        assert!((s.tip.length - 2.5).abs() < 1e-6);
        assert!((s.tip.upper_diameter - 0.50).abs() < 1e-6);
        assert!((s.tip.lower_diameter - 0.75).abs() < 1e-6);
        assert!((s.base.plate_thickness - 0.85).abs() < 1e-6);
        assert!((s.base.margin - 2.5).abs() < 1e-6);
        assert!((s.base.chamfer_deg - 15.0).abs() < 1e-6);
        assert!((s.foot_diameter - 1.5).abs() < 1e-6);
        assert!((s.branch_diameter - s.trunk_diameter).abs() < 1e-6);
        assert!(s.overhangs_only);
        assert!(!s.base.raft);
    }

    /// The window opens on an empty plate; the sample scene is opt-in, so a
    /// launch never has pieces nobody asked for.
    #[test]
    fn a_fresh_window_holds_nothing_until_it_is_asked_to() {
        assert!(App::new(Launch::default()).models.is_empty());
        assert_eq!(
            App::new(Launch {
                demo: true,
                ..Default::default()
            })
            .models
            .len(),
            2
        );
    }

    /// A picture of a layer is only built from a mask that fills every texel.
    /// Building one from an empty mask panicked the window the first time the
    /// Slice step was opened on a plate that had not been cut yet.
    #[test]
    fn every_texel_of_the_layer_picture_has_a_value() {
        let empty = App::new(Launch::default());
        assert!(empty.layer_mask(40, 20).is_none());

        let mut app = app_with_a_piece();
        app.reslice();
        let mask = app
            .layer_mask(40, 20)
            .expect("a cut plate has a layer to show");
        assert_eq!(mask.len(), 40 * 20);
    }

    /// Slicing runs on a worker so the status line can animate; when the
    /// worker answers, its layers must become the current slice.
    #[test]
    fn a_worker_slice_installs_its_layers_and_marks_the_plate_current() {
        let mut app = app_with_a_piece();
        let stamp = app.revision;
        app.start_slice();
        assert!(app.slice_job.is_some(), "the button must start a worker");

        let ctx = egui::Context::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.slice_job.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
            app.poll_slice(&ctx);
        }

        assert!(app.slice_job.is_none(), "worker did not finish");
        assert_eq!(app.slice_for, Some(stamp));
        assert!(!app.slice.as_ref().unwrap().layers.is_empty());
    }

    /// Press, drag and release on a drawn handle, through the same input layer
    /// the window uses, so the three parts of the gesture are checked together.
    #[test]
    fn a_whole_gesture_moves_the_piece_through_the_input_layer() {
        let mut app = app_with_a_piece();
        app.tool = Tool::Move;
        app.selection = Selection::single(0);
        let view = render::View::new(&app.cam, 900.0, 700.0);
        let g = app.gizmo_for().expect("a picked piece has handles");
        let before = app.models[0].transform.pos;
        let stamp = app.revision;

        let mut input = input::Input::default();
        let mut pointer = input::Pointer {
            hovering: true,
            ..Default::default()
        };
        // half way along the X stem, as it is drawn
        let (a, b) = g
            .handles(&view)
            .into_iter()
            .find(|h| h.handle == gizmo::Handle::Axis(0))
            .map(|h| match h.shape {
                gizmo::Shape::Stem(a, b) => (a, b),
                _ => panic!("a move gizmo draws stems"),
            })
            .expect("an X handle");
        let press = a + (b - a) * 0.5;
        let along = (b - a).normalized();

        pointer.pos = Some(press);
        pointer.primary_pressed = true;
        for action in input.update(pointer, Some(&g), &view) {
            match action {
                input::Action::Grab { handle, .. } => app.grab_handles(handle),
                other => panic!("the press should only grab, got {other:?}"),
            }
        }
        assert!(app.grab.is_some());

        pointer.primary_pressed = false;
        for step in 1..=5 {
            pointer.pos = Some(press + along * (12.0 * step as f32));
            for action in input.update(pointer, Some(&g), &view) {
                match action {
                    input::Action::Drag { change } => app.drag_handles(change),
                    other => panic!("a held handle only drags, got {other:?}"),
                }
            }
        }
        let moved = app.models[0].transform.pos - before;
        assert!(moved.x > 1.0, "the piece follows the X arrow: {moved:?}");
        assert!(moved.y.abs() < 1e-3 && moved.z.abs() < 1e-3, "{moved:?}");
        assert_eq!(
            app.revision, stamp,
            "a held handle does not reach the supports"
        );

        pointer.primary_released = true;
        for action in input.update(pointer, Some(&g), &view) {
            match action {
                input::Action::Release => {
                    if app.grab.take().is_some() {
                        app.touched();
                    }
                }
                other => panic!("letting go only releases, got {other:?}"),
            }
        }
        assert!(app.grab.is_none());
        assert_eq!(app.revision, stamp + 1, "letting go is one plate change");
    }

    /// Supports for an edited model are removed immediately. Untouched models
    /// keep theirs, and one run brings the whole plate back up to date.
    #[test]
    fn a_plate_change_deletes_edited_supports_until_the_next_run() {
        let mut app = app_with_a_piece();
        // The waiting form of the run is what a photographed start uses, and it
        // is also what lets the test do without a worker thread.
        app.start_supports_and_wait();
        assert!(!app.supports_stale(), "a run catches up with the plate");
        assert!(!app.slice_stale(), "and slices what it grew");
        let grown = app.support.tips.len();
        assert!(
            grown > 0,
            "the sample scene overhangs, so a run has work to do"
        );

        app.selection = Selection::single(0);
        app.models[0].transform.pos.x += 20.0;
        app.finish_model_edit(&[0], true);
        assert!(
            app.supports_stale(),
            "the remaining supports predate the edit"
        );
        assert!(app.slice_stale());
        assert!(app.out_of_date());
        assert!(app.support.tips.len() < grown);
        assert!(app.support.tips.iter().all(|tip| tip.model_id == 1));

        app.start_supports_and_wait();
        assert!(!app.out_of_date(), "the second run is up to date again");
    }

    #[test]
    fn duplicating_and_mirroring_keep_the_pieces_apart() {
        let mut app = app_with_a_piece();
        app.selection = Selection::single(0);
        app.duplicate_selected();
        assert_eq!(
            app.models.len(),
            3,
            "the copy is added next to the original"
        );
        assert_eq!(
            app.selection.primary(),
            Some(2),
            "and it becomes the picked piece"
        );
        let a = app.models[0].transform;
        let b = app.models[2].transform;
        assert!(
            (a.pos - b.pos).length() > 1.0,
            "the copy must not sit exactly on top of the original"
        );
        assert!(
            app.models[2].mesh.name.ends_with("copy"),
            "the copy is named so it can be told apart, got {}",
            app.models[2].mesh.name
        );

        app.mirror_selected(0);
        assert!(app.models[2].transform.mirror.x);
        app.mirror_selected(0);
        assert!(
            !app.models[2].transform.mirror.x,
            "mirroring twice undoes it"
        );
    }

    #[test]
    fn duplicate_mirror_and_remove_act_on_every_picked_piece() {
        let mut app = app_with_a_piece();
        app.selection.only(0..app.models.len());
        app.duplicate_selected();
        assert_eq!(app.models.len(), 4, "one copy for each picked piece");
        assert_eq!(app.selection.len(), 2, "the copies are what is picked now");

        app.selection.only(0..4);
        app.mirror_selected(1);
        assert!(app.models.iter().all(|m| m.transform.mirror.y));

        app.selection.only(1..3);
        app.delete_selected();
        assert_eq!(app.models.len(), 2);
        assert_eq!(app.selection.len(), 0, "nothing picked points at nothing");
        app.delete_selected();
        assert_eq!(
            app.models.len(),
            2,
            "and an empty selection removes nothing"
        );
    }

    #[test]
    fn slicing_includes_generated_supports() {
        let mut app = app_with_a_piece();
        app.start_supports_and_wait();
        let h = app.settings.layer_height;
        let bare = slicer::slice(&app.world, h);
        let supports_only = slicer::slice(std::slice::from_ref(&app.support_mesh), h);
        let support_segs: usize = supports_only.layers.iter().map(|l| l.segs.len()).sum();
        let bare_segs: usize = bare.layers.iter().map(|l| l.segs.len()).sum();
        let all_segs: usize = app
            .slice
            .as_ref()
            .unwrap()
            .layers
            .iter()
            .map(|l| l.segs.len())
            .sum();
        assert!(support_segs > 0, "the support mesh must cross slice planes");
        assert!(
            all_segs >= bare_segs + support_segs / 2,
            "supports should contribute to the slice: {all_segs} vs {bare_segs}+{support_segs}"
        );
        assert!(
            !app.slice.as_ref().unwrap().layers[0].segs.is_empty(),
            "the base must reach the first layer"
        );
        assert!(
            !supports_only.layers[0].segs.is_empty(),
            "the support base itself must cross the first layer"
        );
        let printer = &config::default_printers()[1];
        let mut mask = Vec::new();
        formats::mask(
            &supports_only.layers[0],
            printer,
            printer.native_res(),
            &mut mask,
        );
        assert!(
            mask.iter().any(|&pixel| pixel != 0),
            "the support base must rasterize to lit pixels"
        );
    }

    #[test]
    fn opening_a_project_does_not_start_supports_by_itself() {
        let mut app = app_with_a_piece();
        app.start_supports_and_wait();
        let saved = app.project();
        let mut opened = App::new(Launch::default());
        opened.restore_project(saved, true);
        assert!(
            opened.support.is_empty() && opened.support_mesh.tris.is_empty(),
            "a project does not carry supports, and opening must not grow them"
        );
        assert!(
            opened.support_job.is_none(),
            "opening must leave support generation to Generate Supports"
        );
        assert!(opened.support_note.contains("Generate Supports"));
    }

    #[test]
    fn exporting_without_generated_supports_asks_for_them() {
        let mut app = app_with_a_piece();
        app.support.clear();
        app.support_mesh = Mesh::default();
        app.supports_for = None;
        app.export.dir = std::env::temp_dir().display().to_string();
        app.export.stem = "supports-before-export".into();
        let ctx = egui::Context::default();
        app.start_export(&ctx);
        assert!(
            app.support_job.is_none(),
            "exporting must not generate supports behind the user's back"
        );
        assert!(
            app.export.rx.is_none(),
            "the job must not be written without generated supports"
        );
        assert!(app.export.result.contains("Generate Supports"));
    }

    #[test]
    fn moving_a_model_deletes_only_its_supports_and_drops_it() {
        let mut app = app_with_a_piece();
        app.start_supports_and_wait();
        assert!(app.support.tips.iter().any(|tip| tip.model_id == 0));
        assert!(app.support.tips.iter().any(|tip| tip.model_id == 1));
        let other_z = app.models[1].bounds().0.z;

        app.selection = Selection::single(0);
        app.tool = Tool::Move;
        app.grab_handles(gizmo::Handle::Axis(0));
        app.drag_handles(gizmo::Change::Move(Vec3::new(5.0, 0.0, 0.0)));

        assert!(app.models[0].bounds().0.z.abs() < 1e-3);
        assert!((app.models[1].bounds().0.z - other_z).abs() < 1e-3);
        assert!(app.support.tips.iter().all(|tip| tip.model_id == 1));
        assert!(app.support.trunks.iter().all(|trunk| trunk.model_id == 1));
        assert!(app.support.plates.iter().all(|plate| plate.model_id == 1));
        assert!(
            !app.support_mesh.tris.is_empty(),
            "the other model keeps its supports"
        );
    }

    #[test]
    fn rotating_a_model_deletes_its_supports_and_drops_it() {
        let mut app = app_with_a_piece();
        app.start_supports_and_wait();
        app.selection = Selection::single(0);
        app.tool = Tool::Turn;
        app.grab_handles(gizmo::Handle::Axis(1));
        app.drag_handles(gizmo::Change::Turn(30.0));

        assert!(app.models[0].bounds().0.z.abs() < 1e-3);
        assert!(app.support.tips.iter().all(|tip| tip.model_id == 1));
        assert!(
            !app.support.tips.is_empty(),
            "the untouched model remains supported"
        );
    }

    #[test]
    fn deleting_a_model_remaps_and_then_removes_its_supports() {
        let mut app = app_with_a_piece();
        app.start_supports_and_wait();
        app.selection = Selection::single(0);
        app.delete_selected();

        assert_eq!(app.models.len(), 1);
        assert!(!app.support.tips.is_empty());
        assert!(app.support.tips.iter().all(|tip| tip.model_id == 0));
        assert!(app.support.anchors.iter().all(|tip| tip.model_id == 0));
        assert!(app.support.trunks.iter().all(|trunk| trunk.model_id == 0));
        assert!(app.support.feet.iter().all(|foot| foot.model_id == 0));
        assert!(app.support.braces.iter().all(|brace| brace.model_id == 0));
        assert!(app.support.plates.iter().all(|plate| plate.model_id == 0));
        assert!(!app.support_mesh.tris.is_empty());

        app.selection = Selection::single(0);
        app.delete_selected();
        assert!(app.support.is_empty());
        assert!(app.support_mesh.tris.is_empty());
    }

    #[test]
    fn layout_only_removes_supports_for_nonzero_deltas() {
        let mut app = app_with_a_piece();
        app.start_supports_and_wait();
        let first_z = app.models[0].bounds().0.z;
        app.apply_layout_deltas(
            &[0, 1],
            &[Vec3::ZERO, Vec3::new(5.0, 0.0, 0.0)],
            "test layout".into(),
        );
        assert!(app.support.tips.iter().any(|tip| tip.model_id == 0));
        assert!(app.support.tips.iter().all(|tip| tip.model_id == 0));
        assert!((app.models[0].bounds().0.z - first_z).abs() < 1e-3);
        assert!(app.models[1].bounds().0.z.abs() < 1e-3);
    }

    #[test]
    fn group_drop_only_removes_supports_for_models_that_move() {
        let mut app = app_with_a_piece();
        app.start_supports_and_wait();
        // Put the first piece down without going through the edit helper: its
        // supports remain present so the zero-delta case is observable.
        let first_min = app.models[0].bounds().0.z;
        app.models[0].transform.pos.z -= first_min;
        app.refresh_world();
        app.drop_pieces(&[0, 1]);
        assert!(app.support.tips.iter().any(|tip| tip.model_id == 0));
        assert!(app.support.tips.iter().all(|tip| tip.model_id == 0));
        assert!(app.models[1].bounds().0.z.abs() < 1e-3);
    }

    #[test]
    fn scaling_cancels_an_in_flight_support_run() {
        let mut app = app_with_a_piece();
        app.start_supports();
        assert!(app.support_job.is_some());
        app.selection = Selection::single(0);
        app.tool = Tool::Size;
        app.grab_handles(gizmo::Handle::Axis(0));
        app.drag_handles(gizmo::Change::Size(1.5));
        assert!(app.support_job.is_none());
        assert!(app.pending.is_none());
        assert!(app.support.is_empty());
        assert!(app.support_mesh.tris.is_empty());
    }

    #[test]
    fn moving_a_model_cancels_an_in_flight_support_run() {
        let mut app = app_with_a_piece();
        app.start_supports();
        assert!(app.support_job.is_some());
        app.selection = Selection::single(0);
        app.tool = Tool::Move;
        app.grab_handles(gizmo::Handle::Axis(0));
        app.drag_handles(gizmo::Change::Move(Vec3::new(5.0, 0.0, 0.0)));
        assert!(app.support_job.is_none());
        assert!(app.pending.is_none());
        assert!(app.support.is_empty());
        assert!(app.support_mesh.tris.is_empty());
        assert!(app.models[0].bounds().0.z.abs() < 1e-3);
    }

    #[test]
    fn undo_and_redo_remap_surviving_supports_to_the_restored_indices() {
        let mut app = app_with_a_piece();
        app.start_supports_and_wait();
        app.history = Some(project::History::new(app.project()));
        app.selection = Selection::single(0);
        app.delete_selected();
        assert!(app.support.tips.iter().all(|tip| tip.model_id == 0));

        app.undo();
        assert_eq!(app.models.len(), 2);
        assert!(!app.support.tips.is_empty());
        assert!(app.support.tips.iter().all(|tip| tip.model_id == 1));

        app.redo();
        assert_eq!(app.models.len(), 1);
        assert!(app.support.tips.iter().all(|tip| tip.model_id == 0));
    }

    #[test]
    fn deleting_during_a_drag_cancels_its_frozen_model_indices() {
        let mut app = app_with_a_piece();
        app.selection = Selection::single(0);
        app.tool = Tool::Move;
        app.grab_handles(gizmo::Handle::Axis(0));
        let pointer = input::Pointer {
            pos: Some(egui::pos2(20.0, 20.0)),
            primary_pressed: true,
            hovering: true,
            ..Default::default()
        };
        let view = render::View::new(&app.cam, 900.0, 700.0);
        app.input.update(pointer, None, &view);
        assert!(app.input.is_dragging());
        app.delete_selected();
        assert!(!app.input.is_dragging());
        assert!(app.grab.is_none());
        let survivor = app.models[0].transform;
        app.drag_handles(gizmo::Change::Move(Vec3::new(50.0, 0.0, 0.0)));
        assert_eq!(app.models[0].transform, survivor);
    }

    #[test]
    fn removing_the_last_piece_leaves_a_usable_window() {
        let mut app = app_with_a_piece();
        app.tool = Tool::Move;
        app.selection = Selection::single(1);
        app.delete_selected();
        assert_eq!(app.models.len(), 1);
        assert!(app.gizmo_for().is_none(), "nothing is picked any more");
        app.selection = Selection::single(0);
        assert!(app.gizmo_for().is_some());
        app.delete_selected();
        assert!(app.models.is_empty());
        assert!(app.gizmo_for().is_none(), "nothing left to grab");
        assert!(app.selection.is_empty());
    }
}

#[cfg(test)]
mod cost {
    use super::*;
    use std::time::Instant;

    /// A sphere with `detail * detail * 2` triangles, for weight.
    fn heavy_ball(detail: usize, r: f32) -> Mesh {
        let mut m = Mesh::default();
        let at = |i: usize, j: usize, m: &mut Mesh| {
            let th = std::f32::consts::PI * i as f32 / detail as f32;
            let ph = 2.0 * std::f32::consts::PI * j as f32 / detail as f32;
            m.verts.push(Vec3::new(
                r * th.sin() * ph.cos(),
                r * th.sin() * ph.sin(),
                r * th.cos(),
            ));
            (m.verts.len() - 1) as u32
        };
        for i in 0..detail {
            for j in 0..detail {
                let a = at(i, j, &mut m);
                let b = at(i + 1, j, &mut m);
                let c = at(i + 1, j + 1, &mut m);
                let d = at(i, j + 1, &mut m);
                m.tris.push([a, b, c]);
                m.tris.push([a, c, d]);
            }
        }
        m
    }

    /// One solid frame of the plate at `w` x `h`, in milliseconds.
    fn frame(
        app: &App,
        w: f32,
        h: f32,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        gpu: &mut gpu_render::GpuRenderer,
    ) -> f64 {
        let build = [192.0, 120.0, 200.0];
        let t = Instant::now();
        for _ in 0..10 {
            let view = render::View::new(&app.cam, w, h);
            let scene = render::Scene {
                models: &app.world,
                selection: &[],
                support_mesh: None,
                cut_cap: None,
                overhang: None,
                islands: &[],
                build,
                mode: ViewMode::Solid,
                slice: None,
                current_layer: 0,
                cut: None,
                show_plate: w > 64.0,
            };
            gpu.draw(
                device,
                queue,
                &scene,
                &view,
                [w as u32, h as u32],
                gpu_render::SceneRevision::default(),
            );
        }
        let _ = device.poll(wgpu::Maintain::Wait);
        t.elapsed().as_secs_f64() * 100.0
    }

    /// A rough, printed measurement of what an interactive frame costs.
    /// `cargo test --release interactive_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn interactive_cost_with_a_heavy_plate() {
        let mut app = App::new(Launch::default());
        app.models.clear();
        let detail: usize = std::env::var("DETAIL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120);
        for i in 0..10 {
            let mut ball = heavy_ball(detail, 20.0);
            let step = (i % 5) as f32 * 34.0 - 68.0;
            let row = (i / 5) as f32 * 46.0 - 23.0;
            ball.translate(Vec3::new(step, row, 0.0));
            app.models.push(ModelEntry::new(ball, Transform::default()));
        }
        let tris: usize = app.models.iter().map(|m| m.mesh.tris.len()).sum();
        println!("\n{tris} triangles in {} pieces", app.models.len());

        let t = Instant::now();
        for _ in 0..10 {
            app.refresh_world();
        }
        println!(
            "refresh_world      {:>8.2} ms",
            t.elapsed().as_secs_f64() * 100.0
        );

        let t = Instant::now();
        for i in 0..10 {
            app.models[0].transform.pos.x += 0.5;
            app.refresh_world();
            let _ = app.models[i].bounds();
        }
        println!(
            "drag one piece     {:>8.2} ms",
            t.elapsed().as_secs_f64() * 100.0
        );

        let Some((device, queue)) = gpu_render::headless_device() else {
            println!("no Vulkan adapter for the GPU benchmark");
            return;
        };
        let mut gpu = gpu_render::GpuRenderer::new(&device);
        println!(
            "GPU full frame     {:>8.2} ms",
            frame(&app, 880.0, 700.0, &device, &queue, &mut gpu)
        );
        println!(
            "GPU small frame    {:>8.2} ms",
            frame(&app, 16.0, 16.0, &device, &queue, &mut gpu)
        );

        let cfg = app.settings.supports.clone();
        let t = Instant::now();
        let job = supports::start(app.world.clone(), cfg);
        let done = loop {
            if let Ok(v) = job.rx.try_recv() {
                break v;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        let done = match done {
            supports::JobMsg::Done(m) => m,
            supports::JobMsg::Failed(why) => panic!("{:?}", why),
        };
        println!(
            "supports::start    {:>8.2} ms ({} tips)",
            t.elapsed().as_secs_f64() * 1000.0,
            done.tips.len()
        );
    }
}
