//! The app struct and its construction.

use super::fonts::setup_fonts;
use super::*;

pub(crate) struct WlgifApp {
    pub(crate) selecting: bool,
    /// Whether the window is currently in selection-fullscreen.
    pub(crate) overlay_active: bool,
    /// Decoded screenshot pixels: (width, height, RGBA bytes). Shown as the
    /// overlay background so the user can see what they are selecting.
    pub(crate) screenshot_rgba: Option<(usize, usize, Vec<u8>)>,
    /// How the captured image maps to global screen coordinates.
    pub(crate) shot_info: ShotInfo,
    /// Live screencopy session, kept for the duration of a selection so the
    /// overlay can be switched to other outputs (Tab / ←→). `None` outside
    /// selection, or when only a pre-window snapshot is available.
    pub(crate) capture: Option<screenshot::Capture>,
    /// Index into `capture.outputs()` of the output currently shown.
    pub(crate) output_index: usize,
    /// The screenshot uploaded as a texture. The `TextureHandle` MUST be kept
    /// alive: egui frees a texture as soon as the last handle is dropped.
    pub(crate) overlay_texture: Option<egui::TextureHandle>,
    pub(crate) notice: Option<String>,
    pub(crate) region: Option<Region>,
    pub(crate) geometry: String,
    /// Output format: GIF (record + convert) or video (record only).
    pub(crate) mode: Mode,
    pub(crate) fps: f64,
    pub(crate) duration: f64,
    pub(crate) width: f64,
    pub(crate) optimize: bool,
    pub(crate) backend: String,
    pub(crate) output: String,
    /// True once the user has typed into the output field. While false the
    /// output is a generated default that is refreshed on every capture.
    pub(crate) output_edited: bool,
    pub(crate) job: Arc<Mutex<JobState>>,
    pub(crate) stop: Arc<AtomicBool>,
    /// Decoded preview GIF: frames as (w, h, RGBA bytes) plus per-frame delays
    /// in seconds. egui ships no GIF decoder, so we animate the frames
    /// ourselves (see `decode_gif_preview`).
    pub(crate) preview_frames: Vec<(u32, u32, Vec<u8>)>,
    pub(crate) preview_delays: Vec<f32>,
    /// Index of the frame currently shown.
    pub(crate) preview_idx: usize,
    /// `ctx` time when the current frame was last shown.
    pub(crate) preview_shown_at: f64,
    /// Texture of the currently shown frame (reloaded on frame changes).
    pub(crate) preview_tex: Option<egui::TextureHandle>,
    /// Index of the frame `preview_tex` currently holds.
    pub(crate) preview_tex_idx: usize,
    pub(crate) drag_start: Option<Pos2>,
    pub(crate) drag_cur: Option<Pos2>,
    /// Open region selection automatically on the first frame (set by `-s`).
    pub(crate) auto_select: bool,
    /// Frames waited for winit to report the window's monitor before the
    /// auto-selection gives up and proceeds anyway.
    pub(crate) auto_select_wait: u32,
    /// Wayland has no hide/minimize request, so before capturing we make
    /// this window fully transparent for a few frames: the live capture
    /// then sees the desktop without the GUI in it.
    pub(crate) pending_capture: bool,
    /// Which deferred action the transparent-frame wait leads to: region
    /// selection or a still screenshot.
    pub(crate) pending_shot: bool,
    pub(crate) pending_frames: u32,
    /// While a recording runs the window stays fully transparent so the
    /// recording never contains the GUI itself.
    pub(crate) hide_record: bool,
    /// `-s` clean snapshots of every output taken before the window existed
    /// (aligned with the compositor's output order; `None` where a capture
    /// failed), plus the pointer-probe hint (which output the mouse was on).
    pub(crate) preset_shots: Vec<Option<(RgbaShot, screenshot::OutputInfo)>>,
    pub(crate) preset_hint: Option<usize>,
    /// Selection rect in snapshot pixels, recorded at drag end with the
    /// same contain-fit transform the overlay used to display the snapshot.
    pub(crate) snapshot_crop: Option<[usize; 4]>,
    /// The annotation editor is open (screenshot mode).
    pub(crate) annotating: bool,
    /// Original captured pixels — blur edits are rebuilt from these.
    pub(crate) base_shot: Option<ShotImage>,
    /// Base pixels with committed blurs applied: the preview texture source.
    pub(crate) edit_w: usize,
    pub(crate) edit_h: usize,
    pub(crate) edit_rgba: Vec<u8>,
    /// Texture of `edit_rgba`. The handle MUST be kept alive (egui frees a
    /// texture when the last handle is dropped).
    pub(crate) img_tex: Option<egui::TextureHandle>,
    pub(crate) shapes: Vec<AnnShape>,
    pub(crate) redo_stack: Vec<AnnShape>,
    pub(crate) tool: Tool,
    pub(crate) color_idx: usize,
    pub(crate) stroke_w: f32,
    /// Current drag in image coordinates (start, end).
    pub(crate) drag: Option<([f32; 2], [f32; 2])>,
    /// Index of the shape grabbed by the move tool, and the grab offset
    /// (shape anchor minus grab point, image coordinates).
    pub(crate) move_sel: Option<usize>,
    pub(crate) move_grab: Option<[f32; 2]>,
    /// Pencil trail while dragging (image coordinates).
    pub(crate) drag_points: Vec<[f32; 2]>,
    /// Text being placed (image coordinates); `Some` opens the inline editor.
    pub(crate) text_pos: Option<[f32; 2]>,
    pub(crate) text_buf: String,
    /// Focus the inline text editor on its first frame.
    pub(crate) text_focus_once: bool,
    /// Font bytes for rasterizing text on save (CJK preferred).
    pub(crate) font_bytes: Option<Vec<u8>>,
}

/// A captured region as flat RGBA pixels (for the annotation editor).
pub(crate) struct ShotImage {
    pub(crate) w: usize,
    pub(crate) h: usize,
    pub(crate) rgba: Vec<u8>,
}

/// Fixed column widths so all slider rows align: label column then track.
pub(crate) const SLIDER_LABEL_W: f32 = 64.0;
pub(crate) const SLIDER_W: f32 = 170.0;

impl WlgifApp {
    /// True while the window must render nothing and clear transparent.
    pub(crate) fn is_hiding(&self) -> bool {
        self.pending_capture || self.hide_record
    }

    pub(crate) fn new(
        cc: &eframe::CreationContext<'_>,
        output_default: Option<PathBuf>,
        shot: bool,
        preset_shots: Vec<Option<(RgbaShot, screenshot::OutputInfo)>>,
        preset_hint: Option<usize>,
    ) -> Self {
        setup_fonts(cc);

        // An explicit -o selects the mode by extension. Without one, `-s`
        // forces screenshot mode; otherwise the app defaults to GIF.
        let mode = match output_default
            .as_ref()
            .and_then(|p| p.extension().and_then(|e| e.to_str()))
        {
            Some("mp4") => Mode::Video,
            Some("png") => Mode::Shot,
            _ => {
                if shot {
                    Mode::Shot
                } else {
                    Mode::Gif
                }
            }
        };
        let output = match &output_default {
            Some(p) => p.to_string_lossy().into_owned(),
            None => crate::config::default_output(mode.ext())
                .to_string_lossy()
                .into_owned(),
        };

        Self {
            selecting: false,
            overlay_active: false,
            screenshot_rgba: None,
            shot_info: ShotInfo::default(),
            capture: None,
            output_index: 0,
            overlay_texture: None,
            notice: None,
            region: None,
            geometry: String::new(),
            mode,
            fps: 15.0,
            duration: 5.0,
            width: 0.0,
            optimize: true,
            backend: "auto".to_owned(),
            output,
            output_edited: false,
            job: Arc::new(Mutex::new(JobState::idle())),
            stop: Arc::new(AtomicBool::new(false)),
            preview_frames: Vec::new(),
            preview_delays: Vec::new(),
            preview_idx: 0,
            preview_shown_at: f64::NEG_INFINITY,
            preview_tex: None,
            preview_tex_idx: 0,
            drag_start: None,
            drag_cur: None,
            auto_select: shot,
            auto_select_wait: 0,
            pending_capture: false,
            pending_shot: false,
            pending_frames: 0,
            hide_record: false,
            preset_shots,
            preset_hint,
            snapshot_crop: None,
            annotating: false,
            base_shot: None,
            edit_w: 0,
            edit_h: 0,
            edit_rgba: Vec::new(),
            img_tex: None,
            shapes: Vec::new(),
            redo_stack: Vec::new(),
            tool: Tool::Rect,
            color_idx: 0,
            stroke_w: 3.0,
            drag: None,
            drag_points: Vec::new(),
            move_sel: None,
            move_grab: None,
            text_pos: None,
            text_buf: String::new(),
            text_focus_once: false,
            font_bytes: default_font_bytes(),
        }
    }

    pub(crate) fn region_label(&self) -> String {
        match self.region {
            Some(r) => format!("{}×{} @ ({}, {})", r.width, r.height, r.x, r.y),
            None => "未设置".to_owned(),
        }
    }

    /// Add a slider inside a fixed-width cell so two fit on one row. egui
    /// sliders have no width setter — they fill whatever rect they are
    /// allocated, so hand the inner `Ui` a sized rect first.
    pub(crate) fn slider_cell(
        ui: &mut egui::Ui,
        enabled: bool,
        label: &str,
        slider: egui::Slider<'_>,
    ) -> egui::Response {
        // egui's `Slider::text` draws the label *after* the track; add it in
        // front instead. Both label and track get fixed widths so every row
        // lines up in the same two columns.
        let height = ui.spacing().interact_size.y;
        ui.add_sized(
            [SLIDER_LABEL_W, height],
            egui::Label::new(RichText::new(label).weak()),
        );
        let size = egui::vec2(SLIDER_W, height);
        ui.allocate_ui_with_layout(
            size,
            egui::Layout::left_to_right(egui::Align::Center),
            |inner| inner.add_enabled(enabled, slider),
        )
        .inner
    }
}
