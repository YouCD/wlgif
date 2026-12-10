//! Optional egui frontend: pick a region on a screen snapshot, tune
//! parameters, record in a background thread, and preview the resulting GIF.
//!
//! Reuses the same `backend`/`converter` modules as the CLI.
//!
//! Region selection works by capturing the screen first, then making the
//! main window fullscreen and showing that snapshot in it. A *separate*
//! overlay window doesn't work on tiling WMs like niri — it opens as just
//! another tile. The capture prefers the native Wayland screencopy protocol
//! (see [`crate::screenshot`]) and falls back to `grim`.

use crate::annotate::{self, Shape as AnnShape, Tool};
use crate::backend::{self, RecordConfig};
use crate::converter;
use crate::error::Error;
use crate::region::Region;
use crate::screenshot;
use anyhow::{Context, Result};
use egui::epaint::text::{FontData, FontDefinitions, FontFamily};
use egui::load::SizedTexture;
use egui::{
    Align, Align2, Color32, ColorImage, FontId, Key, Layout, PointerButton, Pos2, Rect, RichText,
    Stroke, StrokeKind, TextureOptions, Vec2, ViewportCommand,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

/// Minimum drag size (px) before a selection is accepted.
const MIN_DRAG: f32 = 8.0;

/// satty-style annotation palette (RGBA).
const PALETTE: [[u8; 4]; 9] = [
    [235, 54, 49, 255],  // 红
    [255, 152, 0, 255],  // 橙
    [255, 214, 0, 255],  // 黄
    [76, 175, 80, 255],  // 绿
    [0, 188, 212, 255],  // 青
    [33, 150, 243, 255], // 蓝
    [156, 39, 176, 255], // 紫
    [255, 255, 255, 255], // 白
    [0, 0, 0, 255],      // 黑
];

/// Decoded animation for the in-app preview: RGBA frames as
/// `(width, height, pixels)` plus the per-frame delay in seconds.
type PreviewFrames = (Vec<(u32, u32, Vec<u8>)>, Vec<f32>);

pub fn run(output_default: Option<&Path>, shot: bool) -> eframe::Result<()> {
    // `-s`: capture a clean snapshot of every output *before* the window
    // exists. Wayland gives clients no way to hide or minimize themselves,
    // so instead of hiding the GUI we keep it out of the image entirely: the
    // selection overlay shows a snapshot and the screenshot is cropped from
    // it — no live re-capture, so the window can never appear in it.
    // The pointer probe (pure Wayland layer-shell trick) hints which output
    // the mouse is on, so the overlay opens on the screen being used.
    let (preset_shots, preset_hint) = if shot { preset_snapshots() } else { (Vec::new(), None) };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("wlgif")
            .with_inner_size([480.0, 440.0]),
        ..Default::default()
    };

    let output_default = output_default.map(|p| p.to_path_buf());
    eframe::run_native(
        "wlgif",
        options,
        Box::new(move |cc| {
            Ok(Box::new(WlgifApp::new(
                cc,
                output_default,
                shot,
                preset_shots.clone(),
                preset_hint,
            )))
        }),
    )
}

/// Capture every output before any window exists — a clean background for
/// `-s` (the GUI cannot be in its own pre-window snapshots), plus a pointer
/// probe hint: which output the mouse sits on, via transparent layer-shell
/// probe surfaces (pure Wayland; no compositor-specific IPC). The hint is
/// `None` without layer-shell or when nothing enters in time.
fn preset_snapshots()
-> (Vec<Option<(RgbaShot, screenshot::OutputInfo)>>, Option<usize>) {
    let mut caps = match screenshot::Capture::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[wlgif] preset: screencopy unavailable ({e})");
            return (Vec::new(), None);
        }
    };
    let hint = caps.pointer_output_index();
    eprintln!("[wlgif] preset: pointer hint {hint:?}");
    let mut shots: Vec<Option<(RgbaShot, screenshot::OutputInfo)>> =
        vec![None; caps.outputs().len()];
    let pairs = caps.outputs().to_vec();
    for (i, (output, info)) in pairs.into_iter().enumerate() {
        let cap = match caps.capture_output(&output, false) {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "[wlgif] preset: capture of {} failed: {e}",
                    info.name.as_deref().unwrap_or("?")
                );
                continue;
            }
        };
        let rgba = match screenshot::to_rgba8(&cap) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[wlgif] preset: pixel conversion failed: {e}");
                continue;
            }
        };
        eprintln!(
            "[wlgif] preset: {} {}x{} (logical {}x{})",
            info.name.as_deref().unwrap_or("?"),
            cap.width,
            cap.height,
            info.width,
            info.height
        );
        shots[i] = Some((
            RgbaShot {
                width: cap.width as usize,
                height: cap.height as usize,
                rgba,
                info: shot_info_from(&cap, &info),
            },
            info,
        ));
    }
    (shots, hint)
}

/// Output format for a capture job.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Gif,
    Video,
    Shot,
}

impl Mode {
    /// Expected file extension for this mode.
    fn ext(self) -> &'static str {
        match self {
            Mode::Gif => "gif",
            Mode::Video => "mp4",
            Mode::Shot => "png",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Recording,
    Converting,
    Done,
    Error,
}

#[derive(Clone)]
struct JobState {
    phase: Phase,
    started: Instant,
    duration: f64,
    /// Conversion progress in 0..=1 (meaningful in the Converting phase).
    progress: f64,
    message: String,
    output: Option<PathBuf>,
}

impl JobState {
    fn idle() -> Self {
        Self {
            phase: Phase::Idle,
            started: Instant::now(),
            duration: 0.0,
            progress: 0.0,
            message: String::new(),
            output: None,
        }
    }
}

struct WlgifApp {
    selecting: bool,
    /// Whether the window is currently in selection-fullscreen.
    overlay_active: bool,
    /// Decoded screenshot pixels: (width, height, RGBA bytes). Shown as the
    /// overlay background so the user can see what they are selecting.
    screenshot_rgba: Option<(usize, usize, Vec<u8>)>,
    /// How the captured image maps to global screen coordinates.
    shot_info: ShotInfo,
    /// Live screencopy session, kept for the duration of a selection so the
    /// overlay can be switched to other outputs (Tab / ←→). `None` outside
    /// selection or in `grim` fallback mode.
    capture: Option<screenshot::Capture>,
    /// Index into `capture.outputs()` of the output currently shown.
    output_index: usize,
    /// The screenshot uploaded as a texture. The `TextureHandle` MUST be kept
    /// alive: egui frees a texture as soon as the last handle is dropped.
    overlay_texture: Option<egui::TextureHandle>,
    notice: Option<String>,
    region: Option<Region>,
    geometry: String,
    /// Output format: GIF (record + convert) or video (record only).
    mode: Mode,
    fps: f64,
    duration: f64,
    width: f64,
    optimize: bool,
    backend: String,
    output: String,
    /// True once the user has typed into the output field. While false the
    /// output is a generated default that is refreshed on every capture.
    output_edited: bool,
    job: Arc<Mutex<JobState>>,
    stop: Arc<AtomicBool>,
    /// Decoded preview GIF: frames as (w, h, RGBA bytes) plus per-frame delays
    /// in seconds. egui ships no GIF decoder, so we animate the frames
    /// ourselves (see `decode_gif_preview`).
    preview_frames: Vec<(u32, u32, Vec<u8>)>,
    preview_delays: Vec<f32>,
    /// Index of the frame currently shown.
    preview_idx: usize,
    /// `ctx` time when the current frame was last shown.
    preview_shown_at: f64,
    /// Texture of the currently shown frame (reloaded on frame changes).
    preview_tex: Option<egui::TextureHandle>,
    /// Index of the frame `preview_tex` currently holds.
    preview_tex_idx: usize,
    drag_start: Option<Pos2>,
    drag_cur: Option<Pos2>,
    /// Open region selection automatically on the first frame (set by `-s`).
    auto_select: bool,
    /// Frames waited for winit to report the window's monitor before the
    /// auto-selection gives up and proceeds anyway.
    auto_select_wait: u32,
    /// `-s` clean snapshots of every output taken before the window existed
    /// (aligned with the compositor's output order; `None` where a capture
    /// failed), plus the pointer-probe hint (which output the mouse was on).
    preset_shots: Vec<Option<(RgbaShot, screenshot::OutputInfo)>>,
    preset_hint: Option<usize>,
    /// Selection rect in snapshot pixels, recorded at drag end with the
    /// same contain-fit transform the overlay used to display the snapshot.
    snapshot_crop: Option<[usize; 4]>,
    /// The annotation editor is open (screenshot mode).
    annotating: bool,
    /// Original captured pixels — blur edits are rebuilt from these.
    base_shot: Option<ShotImage>,
    /// Base pixels with committed blurs applied: the preview texture source.
    edit_w: usize,
    edit_h: usize,
    edit_rgba: Vec<u8>,
    /// Texture of `edit_rgba`. The handle MUST be kept alive (egui frees a
    /// texture when the last handle is dropped).
    img_tex: Option<egui::TextureHandle>,
    shapes: Vec<AnnShape>,
    redo_stack: Vec<AnnShape>,
    tool: Tool,
    color_idx: usize,
    stroke_w: f32,
    /// Current drag in image coordinates (start, end).
    drag: Option<([f32; 2], [f32; 2])>,
    /// Index of the shape grabbed by the move tool, and the grab offset
    /// (shape anchor minus grab point, image coordinates).
    move_sel: Option<usize>,
    move_grab: Option<[f32; 2]>,
    /// Pencil trail while dragging (image coordinates).
    drag_points: Vec<[f32; 2]>,
    /// Text being placed (image coordinates); `Some` opens the inline editor.
    text_pos: Option<[f32; 2]>,
    text_buf: String,
    /// Focus the inline text editor on its first frame.
    text_focus_once: bool,
    /// Font bytes for rasterizing text on save (CJK preferred).
    font_bytes: Option<Vec<u8>>,
}

/// A captured region as flat RGBA pixels (for the annotation editor).
struct ShotImage {
    w: usize,
    h: usize,
    rgba: Vec<u8>,
}

impl WlgifApp {
    fn new(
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

    fn region_label(&self) -> String {
        match self.region {
            Some(r) => format!("{}×{} @ ({}, {})", r.width, r.height, r.x, r.y),
            None => "未设置".to_owned(),
        }
    }

    /// Decode a PNG into a single preview frame.
    fn decode_png_preview(bytes: &[u8]) -> Option<PreviewFrames> {
        let (w, h, rgba) = decode_png_rgba(bytes.to_vec()).ok()?;
        Some((vec![(w as u32, h as u32, rgba)], vec![f32::MAX]))
    }

    /// Decode a GIF into raw RGBA frames with their delays (seconds), for the
    /// in-app preview. Returns `None` if the file is not a decodable GIF.
    fn decode_gif_preview(bytes: &[u8]) -> Option<PreviewFrames> {
        use image::AnimationDecoder;
        let decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes)).ok()?;
        let frames = decoder.into_frames().collect_frames().ok()?;
        if frames.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(frames.len());
        let mut delays = Vec::with_capacity(frames.len());
        for frame in frames {
            let (num, den) = frame.delay().numer_denom_ms();
            // A delay of 0 is undefined per the GIF spec; 100 ms is the
            // conventional default most decoders use.
            let ms = if num == 0 {
                10.0
            } else {
                num as f32 / den.max(1) as f32
            };
            delays.push(ms / 1000.0);
            let buf = frame.buffer();
            out.push((buf.width(), buf.height(), buf.as_raw().clone()));
        }
        Some((out, delays))
    }

    fn set_region(&mut self, region: Option<Region>) {
        self.region = region;
        self.geometry = match region {
            Some(r) => format!("{}x{}+{}+{}", r.width, r.height, r.x, r.y),
            None => String::new(),
        };
    }

    /// Map a drag rect (in fullscreen-window coordinates) to global logical
    /// screen coordinates — the coordinate space `wf-recorder -g` (and
    /// `slurp`) use.
    ///
    /// While the window is fullscreen it covers the whole captured output,
    /// so window coordinates are 1:1 with the output's logical coordinates
    /// (the ratio only corrects sub-pixel rounding between the window size
    /// and the output's logical size); the origin shifts to the output's
    /// global position for multi-monitor setups.
    fn drag_to_region(drag: Rect, window: Rect, info: ShotInfo) -> Region {
        let sx = info.out_w / window.width().max(1.0);
        let sy = info.out_h / window.height().max(1.0);
        let x0 = (info.origin_x as f32 + drag.left() * sx).round().max(0.0);
        let y0 = (info.origin_y as f32 + drag.top() * sy).round().max(0.0);
        let x1 = (info.origin_x as f32 + drag.right() * sx).round();
        let y1 = (info.origin_y as f32 + drag.bottom() * sy).round();
        let xmax = info.origin_x as f32 + info.out_w;
        let ymax = info.origin_y as f32 + info.out_h;
        let (x, y) = (x0.min(x1), y0.min(y1));
        let (x1, y1) = (x1.max(x0).min(xmax), y1.max(y0).min(ymax));
        Region {
            x: x as u32,
            y: y as u32,
            width: (x1 - x).max(1.0) as u32,
            height: (y1 - y).max(1.0) as u32,
        }
    }

    /// Accept the finished drag rect as the region. In screenshot mode the
    /// capture starts immediately — the result opens the annotation editor
    /// (satty-style flow) instead of being saved directly.
    fn finish_selection(&mut self, drag: Rect, window: Rect) {
        eprintln!("[wlgif] finish_selection drag={drag:?} window={window:?}");
        if drag.width() > MIN_DRAG && drag.height() > MIN_DRAG {
            self.set_region(Some(Self::drag_to_region(drag, window, self.shot_info)));
            // Record the selection in snapshot pixels by inverting the exact
            // contain-fit transform the overlay used to display the
            // snapshot. The crop then matches the drawn box by construction —
            // no live re-capture, no coordinate round trip, and the GUI
            // window can never appear in the shot.
            if let Some((iw, ih, _)) = &self.screenshot_rgba {
                self.snapshot_crop = Some(snapshot_crop_rect(drag, window, *iw as f32, *ih as f32));
                eprintln!(
                    "[wlgif] drag {:?} window {:?} crop {:?}",
                    drag, window, self.snapshot_crop
                );
            }
            if self.mode == Mode::Shot {
                self.start_shot_capture();
            }
        }
    }

    /// Add a slider inside a fixed-width cell so two fit on one row. egui
    /// sliders have no width setter — they fill whatever rect they are
    /// allocated, so hand the inner `Ui` a sized rect first.
    fn slider_cell(
        ui: &mut egui::Ui,
        enabled: bool,
        width: f32,
        slider: egui::Slider<'_>,
    ) -> egui::Response {
        let size = egui::vec2(width, ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(
            size,
            egui::Layout::left_to_right(egui::Align::Center),
            |inner| inner.add_enabled(enabled, slider),
        )
        .inner
    }

    /// Snapshot the screen and open the selection overlay.
    ///
    /// Keeps the screencopy session alive (`self.capture`) so the overlay can
    /// be switched to other outputs while selecting. On compositors without
    /// the screencopy protocol we fall back to `grim`, which captures the
    /// whole span and can't be switched — selection then only works on the
    /// (assumed) single/primary output.
    fn start_selection(&mut self, frame: &eframe::Frame, ctx: &egui::Context, use_preset: bool) {
        self.notice = None;
        self.drag_start = None;
        self.drag_cur = None;
        self.overlay_texture = None;
        self.snapshot_crop = None;
        match open_capture(frame) {
            Ok((caps, index, shot)) => {
                self.capture = Some(caps);
                // `-s` flow: show a pre-window snapshot (clean — the GUI
                // cannot be in it). Prefer the output the pointer probe found
                // (the screen the mouse is on); otherwise the output the
                // compositor placed the window on; otherwise output 0.
                let pick = self
                    .preset_hint
                    .filter(|h| {
                        self.preset_shots
                            .get(*h)
                            .map(|s| s.is_some())
                            .unwrap_or(false)
                    })
                    .or_else(|| (index < self.preset_shots.len()).then_some(index));
                if use_preset
                    && let Some(pick) = pick
                    && let Some((p, oi)) = self.preset_shots.get(pick).and_then(|s| s.clone())
                {
                    eprintln!(
                        "[wlgif] selection: preset branch, output {pick} snapshot {}x{}",
                        p.width, p.height
                    );
                    self.output_index = pick;
                    self.screenshot_rgba = Some((p.width, p.height, p.rgba));
                    self.shot_info = p.info;
                    // The overlay must sit on the snapshot's output so drag
                    // coordinates match the displayed image.
                    move_window_to_output(frame, &oi, ctx);
                } else {
                    eprintln!(
                        "[wlgif] selection: live branch (use_preset={use_preset}, preset={})",
                        !self.preset_shots.is_empty()
                    );
                    self.output_index = index;
                    self.screenshot_rgba = Some((shot.width, shot.height, shot.rgba));
                    self.shot_info = shot.info;
                }
                self.selecting = true;
            }
            Err(e) => {
                eprintln!("[wlgif] native screencopy failed ({e}); falling back to grim");
                self.capture = None;
                self.output_index = 0;
                match grim_capture() {
                    Ok(shot) => {
                        self.screenshot_rgba = Some((shot.width, shot.height, shot.rgba));
                        self.shot_info = shot.info;
                        self.selecting = true;
                    }
                    Err(e2) => {
                        self.notice = Some(format!("屏幕截图失败: {e2}"));
                    }
                }
            }
        }
    }

    /// Re-capture a different output, show it in the overlay, and move the
    /// fullscreen window onto that output's monitor.
    fn switch_to_output(
        &mut self,
        frame: &eframe::Frame,
        ctx: &egui::Context,
        target: usize,
    ) {
        eprintln!("[wlgif] switch_to_output {target}");
        let Some(caps) = self.capture.as_mut() else {
            return;
        };
        let (output, info) = match caps.outputs().get(target).cloned() {
            Some(pair) => pair,
            None => return,
        };
        let cap = match caps.capture_output(&output, false) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[wlgif] capture of output {target} failed: {e}");
                return;
            }
        };
        let rgba = match screenshot::to_rgba8(&cap) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[wlgif] convert of output {target} failed: {e}");
                return;
            }
        };
        self.screenshot_rgba = Some((cap.width as usize, cap.height as usize, rgba));
        self.shot_info = shot_info_from(&cap, &info);
        self.output_index = target;
        self.overlay_texture = None;
        self.drag_start = None;
        self.drag_cur = None;
        // `SetMonitor` re-enters borderless fullscreen on the target output —
        // the only reliable way to target a specific monitor under Wayland.
        move_window_to_output(frame, &info, ctx);
    }

    /// Handle pointer input and paint the selection overlay in the
    /// (fullscreen) main window.
    fn update_overlay(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let pressed = ui
            .ctx()
            .input(|i| i.pointer.button_pressed(PointerButton::Primary));
        let down = ui
            .ctx()
            .input(|i| i.pointer.button_down(PointerButton::Primary));
        let released = ui
            .ctx()
            .input(|i| i.pointer.button_released(PointerButton::Primary));
        let pos = ui.ctx().input(|i| i.pointer.interact_pos());

        if pressed && let Some(pos) = pos {
            self.drag_start = Some(pos);
            self.drag_cur = Some(pos);
        }
        if down {
            self.drag_cur = pos.or(self.drag_cur);
        }
        if released {
            if let (Some(a), Some(b)) = (self.drag_start, self.drag_cur) {
                self.finish_selection(
                    Rect::from_two_pos(a, b),
                    ui.ctx()
                        .input(|i| i.raw.screen_rect)
                        .unwrap_or(ui.max_rect()),
                );
            }
            self.selecting = false;
            self.capture = None;
            ui.ctx().request_repaint();
            return;
        }
        if ui.ctx().input(|i| i.key_pressed(Key::Escape)) {
            eprintln!("[wlgif] selection cancelled (Esc)");
            self.selecting = false;
            self.capture = None;
            ui.ctx().request_repaint();
            return;
        }

        // Tab / → : next output; ← : previous output (wraps around). Only
        // available with the native screencopy session — `grim` captures the
        // whole span as one image, so there is nothing to switch to.
        let n_outputs = self.capture.as_ref().map_or(0, |c| c.outputs().len());
        let cur = self.output_index;
        let dir = if ui
            .ctx()
            .input(|i| i.key_pressed(Key::Tab) || i.key_pressed(Key::ArrowRight))
        {
            1
        } else if ui.ctx().input(|i| i.key_pressed(Key::ArrowLeft)) {
            -1
        } else {
            0
        };
        if dir != 0 && n_outputs > 1 {
            let target = if dir > 0 {
                (cur + 1) % n_outputs
            } else {
                (cur + n_outputs - 1) % n_outputs
            };
            self.switch_to_output(frame, ui.ctx(), target);
            ui.ctx().request_repaint();
            return;
        }

        // The window is fullscreen on the captured output, so the whole
        // window maps 1:1 (modulo rounding) to the captured image. Use the
        // full window rect rather than this panel's: egui's CentralPanel
        // insets its content by a margin, and we want the screenshot to
        // cover every pixel.
        let screen = ui
            .ctx()
            .input(|i| i.raw.screen_rect)
            .unwrap_or(ui.max_rect());

        // Screenshot background, uploaded once as a texture. The handle is
        // stored in the struct: egui frees a texture when the last
        // `TextureHandle` is dropped.
        if let Some((w, h, rgba)) = &self.screenshot_rgba {
            if self.overlay_texture.is_none() {
                let color_image = ColorImage::from_rgba_unmultiplied([*w, *h], rgba);
                let handle =
                    ui.ctx()
                        .load_texture("wlgif-overlay", color_image, TextureOptions::default());
                self.overlay_texture = Some(handle);
            }
            if let Some(handle) = &self.overlay_texture {
                let tex = SizedTexture::from_handle(handle);
                let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
                // Contain-fit (letterbox): the snapshot's aspect can differ
                // from the window's — stretching would distort it and make
                // the crop disagree with the drawn box. The crop inverts
                // exactly this transform.
                let (dest, _) = fit_image_rect(screen, *w as f32, *h as f32);
                ui.painter().image(tex.id, dest, uv, Color32::WHITE);
            }
        }

        // Dim it and draw the live selection rectangle.
        let painter = ui.painter();
        painter.rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(0, 0, 0, 110));

        if let (Some(a), Some(b)) = (self.drag_start, self.drag_cur) {
            let rect = Rect::from_two_pos(a, b);
            painter.rect_filled(
                rect,
                0.0,
                Color32::from_rgba_unmultiplied(255, 255, 255, 20),
            );
            painter.rect_stroke(
                rect,
                0.0,
                Stroke::new(2.0, Color32::from_rgb(80, 170, 255)),
                StrokeKind::Outside,
            );
            let label = format!("{:.0}×{:.0}", rect.width(), rect.height());
            painter.text(
                rect.left_top() + egui::vec2(8.0, 20.0),
                Align2::LEFT_TOP,
                label,
                FontId::monospace(15.0),
                Color32::WHITE,
            );
        } else if n_outputs > 1 {
            let name = self
                .capture
                .as_ref()
                .and_then(|c| c.outputs().get(self.output_index))
                .and_then(|(_, i)| i.name.clone())
                .unwrap_or_else(|| "屏".to_owned());
            painter.text(
                screen.center() - egui::vec2(0.0, 30.0),
                Align2::CENTER_CENTER,
                format!("当前屏幕: {name} ({}/{})", self.output_index + 1, n_outputs),
                FontId::monospace(16.0),
                Color32::from_rgb(255, 210, 120),
            );
            painter.text(
                screen.center(),
                Align2::CENTER_CENTER,
                "拖拽选择区域 · Esc 取消",
                FontId::monospace(18.0),
                Color32::WHITE,
            );
            painter.text(
                screen.center() + egui::vec2(0.0, 30.0),
                Align2::CENTER_CENTER,
                "Tab / → 下一块屏幕 · ← 上一块",
                FontId::monospace(14.0),
                Color32::from_rgb(200, 200, 200),
            );
        } else {
            painter.text(
                screen.center(),
                Align2::CENTER_CENTER,
                "拖拽选择区域 · Esc 取消",
                FontId::monospace(18.0),
                Color32::WHITE,
            );
        }

        ui.ctx().request_repaint();
    }

    fn show_status(&self, ui: &mut egui::Ui) {
        let job = self.job.lock().unwrap();
        match job.phase {
            Phase::Idle => {}
            Phase::Recording => {
                let elapsed = job.started.elapsed().as_secs_f64();
                let progress = if job.duration > 0.0 {
                    (elapsed / job.duration).min(1.0)
                } else {
                    0.5
                };
                let text = if job.duration > 0.0 {
                    format!("录制中 · {:.1}s / {:.0}s", elapsed, job.duration)
                } else {
                    format!("录制中 · {:.1}s", elapsed)
                };
                let mut bar = egui::ProgressBar::new(progress as f32).text(text);
                if job.duration == 0.0 {
                    bar = bar.animate(true);
                }
                ui.add(bar);
            }
            Phase::Converting => {
                let mut bar = egui::ProgressBar::new((job.progress).clamp(0.0, 1.0) as f32)
                    .text("转换为 GIF…");
                // No frame count available (ffprobe failed): fall back to an
                // indeterminate animated bar.
                if job.progress <= 0.0 {
                    bar = bar.animate(true);
                }
                ui.add(bar);
            }
            Phase::Done => {
                ui.label(
                    RichText::new(format!("✓ {}", job.message))
                        .color(Color32::from_rgb(120, 220, 120)),
                );
            }
            Phase::Error => {
                ui.label(
                    RichText::new(format!("✗ {}", job.message))
                        .color(Color32::from_rgb(255, 90, 90)),
                );
            }
        }
    }

    fn start_recording(&mut self) {
        // Screenshot mode goes through the capture → annotation-editor flow.
        if self.mode == Mode::Shot {
            self.start_shot_capture();
            return;
        }
        // A still-unedited output is a generated default: refresh it so each
        // capture lands in its own timestamped file.
        if !self.output_edited {
            self.output = crate::config::default_output(self.mode.ext())
                .to_string_lossy()
                .into_owned();
        }
        let output = PathBuf::from(self.output.trim());
        let want_ext = self.mode.ext();
        if output.extension().and_then(|e| e.to_str()) != Some(want_ext) {
            *self.job.lock().unwrap() = JobState {
                phase: Phase::Error,
                started: Instant::now(),
                duration: 0.0,
                progress: 0.0,
                message: format!("输出文件必须是 .{}", want_ext),
                output: None,
            };
            return;
        }

        let region = self.region;
        let mode = self.mode;
        let fps = self.fps.round() as u32;
        let duration = self.duration as f32;
        let width = if self.width > 0.5 {
            Some(self.width as u32)
        } else {
            None
        };
        let optimize = self.optimize;
        let backend_name = if self.backend == "auto" {
            None
        } else {
            Some(self.backend.clone())
        };

        self.stop.store(false, Ordering::SeqCst);
        self.notice = None;
        self.preview_frames.clear();
        self.preview_delays.clear();
        self.preview_idx = 0;
        self.preview_shown_at = f64::NEG_INFINITY;
        self.preview_tex = None;
        self.preview_tex_idx = 0;
        *self.job.lock().unwrap() = JobState {
            phase: Phase::Recording,
            started: Instant::now(),
            duration: self.duration,
            progress: 0.0,
            message: String::new(),
            output: None,
        };

        let params = CaptureJob {
            mode,
            region,
            fps,
            duration,
            width,
            optimize,
            output: output.clone(),
            backend_name,
        };

        let job = Arc::clone(&self.job);
        let stop = Arc::clone(&self.stop);
        std::thread::spawn(move || {
            let result = record_and_convert(&params, &stop, &job);
            let state = match result {
                Ok(()) => JobState {
                    phase: Phase::Done,
                    started: Instant::now(),
                    duration: 0.0,
                    progress: 0.0,
                    message: format!("已保存 {}", params.output.display()),
                    output: Some(params.output),
                },
                Err(e) => JobState {
                    phase: Phase::Error,
                    started: Instant::now(),
                    duration: 0.0,
                    progress: 0.0,
                    message: e.to_string(),
                    output: None,
                },
            };
            *job.lock().unwrap() = state;
        });
    }

    /// Screenshot mode: capture the selected region in the background, then
    /// open the annotation editor with the result (satty-style flow).
    fn start_shot_capture(&mut self) {
        eprintln!("[wlgif] start_shot_capture region={:?}", self.region);
        // A still-unedited output is a generated default: refresh it so each
        // capture lands in its own timestamped file.
        if !self.output_edited {
            self.output = crate::config::default_output("png")
                .to_string_lossy()
                .into_owned();
        }
        let output = PathBuf::from(self.output.trim());
        if output.extension().and_then(|e| e.to_str()) != Some("png") {
            *self.job.lock().unwrap() = JobState {
                phase: Phase::Error,
                started: Instant::now(),
                duration: 0.0,
                progress: 0.0,
                message: "输出文件必须是 .png".to_owned(),
                output: None,
            };
            return;
        }

        // Crop the snapshot the overlay displayed: WYSIWYG (the crop is the
        // inverse of the display transform), clean (each snapshot was taken
        // while the GUI window sat on a different output), and immune to
        // live-capture quirks.
        let Some(crop) = self.snapshot_crop.take() else {
            *self.job.lock().unwrap() = JobState {
                phase: Phase::Error,
                started: Instant::now(),
                duration: 0.0,
                progress: 0.0,
                message: "没有选区".to_owned(),
                output: None,
            };
            return;
        };
        match self.crop_snapshot_rect(crop) {
            Some(img) => {
                eprintln!("[wlgif] snapshot crop {:?} → {}x{}", crop, img.w, img.h);
                self.begin_annotate(img);
            }
            None => {
                *self.job.lock().unwrap() = JobState {
                    phase: Phase::Error,
                    started: Instant::now(),
                    duration: 0.0,
                    progress: 0.0,
                    message: "选区为空".to_owned(),
                    output: None,
                };
            }
        }
    }

    /// Crop `[x0, y0, x1, y1]` (snapshot pixels, clamped to the image) out
    /// of the currently displayed snapshot. `None` when the rect is empty.
    fn crop_snapshot_rect(&self, [x0, y0, x1, y1]: [usize; 4]) -> Option<ShotImage> {
        let (pw, ph, rgba) = self.screenshot_rgba.as_ref()?;
        let (pw, ph) = (*pw, *ph);
        let (x0, y0) = (x0.min(pw), y0.min(ph));
        let (x1, y1) = (x1.min(pw), y1.min(ph));
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
        for y in y0..y1 {
            let start = (y * pw + x0) * 4;
            let end = (y * pw + x1) * 4;
            out.extend_from_slice(&rgba[start..end]);
        }
        Some(ShotImage {
            w: x1 - x0,
            h: y1 - y0,
            rgba: out,
        })
    }

    /// Open the annotation editor with a freshly captured region.
    fn begin_annotate(&mut self, img: ShotImage) {
        self.edit_w = img.w;
        self.edit_h = img.h;
        self.edit_rgba = img.rgba.clone();
        self.base_shot = Some(img);
        self.shapes.clear();
        self.redo_stack.clear();
        self.drag = None;
        self.drag_points.clear();
        self.text_pos = None;
        self.text_buf.clear();
        self.img_tex = None;
        self.move_sel = None;
        self.move_grab = None;
        self.tool = Tool::Rect;
        self.annotating = true;
        *self.job.lock().unwrap() = JobState::idle();
    }

    /// satty-style toolbar: tools, palette, thickness, undo/redo, actions.
    fn update_annotate_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            for t in Tool::ALL {
                if ui.selectable_label(self.tool == t, t.label()).clicked() && t != self.tool {
                    if t != Tool::Text {
                        self.commit_text();
                    }
                    self.move_sel = None;
                    self.move_grab = None;
                    self.tool = t;
                }
            }
            ui.separator();
            for (i, c) in PALETTE.iter().enumerate() {
                let swatch = Color32::from_rgb(c[0], c[1], c[2]);
                let mut btn = egui::Button::new(RichText::new("■").size(13.0).color(swatch));
                if self.color_idx == i {
                    btn = btn.stroke(Stroke::new(2.0, Color32::from_rgb(170, 170, 170)));
                }
                if ui.add(btn).clicked() {
                    self.color_idx = i;
                }
            }
            ui.separator();
            Self::slider_cell(
                ui,
                true,
                110.0,
                egui::Slider::new(&mut self.stroke_w, 1.0..=24.0).text("粗细"),
            );
            ui.separator();
            if ui
                .add_enabled(!self.shapes.is_empty(), egui::Button::new("撤销"))
                .clicked()
            {
                self.undo();
            }
            if ui
                .add_enabled(!self.redo_stack.is_empty(), egui::Button::new("重做"))
                .clicked()
            {
                self.redo();
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("取消").clicked() {
                    self.cancel_annotate();
                }
                if ui.button("保存").clicked() {
                    self.save_annotated();
                }
                if ui.button("复制").clicked() {
                    self.copy_annotated();
                }
            });
        });
    }

    /// The annotation canvas: captured image, shapes, drag preview and the
    /// inline text editor.
    fn update_annotate_canvas(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let area = ui.max_rect();
        let painter = ui.painter().clone();
        painter.rect_filled(area, 0.0, Color32::from_rgb(18, 18, 18));

        // Fit the image into the canvas (letterboxed, centered).
        let iw = self.edit_w.max(1) as f32;
        let ih = self.edit_h.max(1) as f32;
        let scale = (area.width() / iw).min(area.height() / ih).max(0.001);
        let dest = Rect::from_center_size(area.center(), Vec2::new(iw * scale, ih * scale));
        let to_screen = |p: [f32; 2]| {
            Pos2::new(dest.min.x + p[0] * scale, dest.min.y + p[1] * scale)
        };

        // Preview texture (base + committed blurs), loaded once.
        if self.img_tex.is_none() && !self.edit_rgba.is_empty() {
            let color_image =
                ColorImage::from_rgba_unmultiplied([self.edit_w, self.edit_h], &self.edit_rgba);
            self.img_tex =
                Some(ctx.load_texture("wlgif-shot", color_image, TextureOptions::NEAREST));
        }
        if let Some(tex) = &self.img_tex {
            let tex = SizedTexture::from_handle(tex);
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            painter.image(tex.id, dest, uv, Color32::WHITE);
        }
        painter.rect_stroke(
            dest,
            0.0,
            Stroke::new(1.0, Color32::from_rgb(80, 80, 80)),
            StrokeKind::Inside,
        );

        // Input (may push/undo shapes, save, or leave the editor).
        self.handle_annotate_input(ui, area, dest, scale);

        // Committed shapes + live drag preview.
        for s in self.shapes.iter() {
            Self::draw_ann_shape(&painter, s, &to_screen, scale);
        }
        if let Some(preview) = self.preview_shape() {
            Self::draw_ann_shape(&painter, &preview, &to_screen, scale);
        }

        // Outline the shape grabbed by the move tool.
        if let Some(i) = self.move_sel
            && i < self.shapes.len()
        {
            let b = Self::sel_bbox(&self.shapes[i], &ctx);
            let pad = 6.0;
            let r = Rect::from_two_pos(
                to_screen([b[0] - pad, b[1] - pad]),
                to_screen([b[2] + pad, b[3] + pad]),
            );
            painter.rect_stroke(r, 0.0, Stroke::new(1.0, Color32::WHITE), StrokeKind::Inside);
        }

        // Inline text editor at the clicked anchor (image coords → screen).
        // `ui.put` gives the widget exactly the allocated rect, so size it
        // from the laid-out text — it grows as you type.
        if let Some(tp) = self.text_pos {
            let mut buf = std::mem::take(&mut self.text_buf);
            let size = (annotate::text_size(self.stroke_w) * scale).max(8.0);
            let font = FontId::proportional(size);
            let galley = ctx.fonts_mut(|f| {
                f.layout_no_wrap(buf.clone(), font.clone(), Color32::WHITE)
            });
            let anchor = to_screen(tp);
            let box_size = Vec2::new(
                galley.size().x.max(60.0) + 12.0,
                galley.size().y.max(size) + 10.0,
            );
            let rect = Rect::from_min_size(anchor + Vec2::new(-4.0, -4.0), box_size);
            let te = egui::TextEdit::singleline(&mut buf).font(font);
            let resp = ui.put(rect, te);
            if self.text_focus_once {
                resp.request_focus();
                self.text_focus_once = false;
            }
            self.text_buf = buf;
            if ctx.input(|i| i.key_pressed(Key::Enter)) {
                self.commit_text();
            }
        }
        ctx.request_repaint();
    }

    /// Pointer and keyboard handling for the annotation canvas.
    fn handle_annotate_input(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        dest: Rect,
        scale: f32,
    ) {
        let ctx = ui.ctx();
        let (iw, ih) = (self.edit_w.max(1) as f32, self.edit_h.max(1) as f32);
        let to_image = move |p: Pos2| [
            ((p.x - dest.min.x) / scale).clamp(0.0, iw - 1.0),
            ((p.y - dest.min.y) / scale).clamp(0.0, ih - 1.0),
        ];

        let editing_text = self.text_pos.is_some();
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            if editing_text {
                self.text_pos = None;
                self.text_buf.clear();
            } else {
                self.cancel_annotate();
            }
            return;
        }
        if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::S)) {
            self.save_annotated();
            return;
        }
        if !editing_text {
            if ctx
                .input(|i| i.modifiers.command && i.key_pressed(Key::Z) && !i.modifiers.shift)
            {
                self.undo();
                return;
            }
            if ctx.input(|i| {
                i.modifiers.command
                    && ((i.key_pressed(Key::Z) && i.modifiers.shift) || i.key_pressed(Key::Y))
            }) {
                self.redo();
                return;
            }
        }

        let pos = ctx.input(|i| i.pointer.interact_pos());
        // Only pointer events inside the canvas count: a press on a toolbar
        // button must not start drawing (the tool switch happens on release).
        let on_canvas = pos.is_some_and(|p| area.contains(p));
        let pressed =
            ctx.input(|i| i.pointer.button_pressed(PointerButton::Primary)) && on_canvas;
        let down = ctx.input(|i| i.pointer.button_down(PointerButton::Primary)) && on_canvas;
        let released = ctx.input(|i| i.pointer.button_released(PointerButton::Primary));

        if self.tool == Tool::Text {
            if pressed && let Some(p) = pos {
                self.commit_text();
                self.text_pos = Some(to_image(p));
                self.text_buf.clear();
                self.text_focus_once = true;
            }
            return;
        }

        // Move tool: grab the topmost shape under the cursor and drag it.
        if self.tool == Tool::Move {
            let tol = (10.0 / scale).max(4.0);
            if pressed && let Some(p) = pos {
                let ip = to_image(p);
                self.move_sel = self.hit_test(ip, tol, ctx);
                if let Some(i) = self.move_sel {
                    let a = self.shapes[i].points[0];
                    self.move_grab = Some([a[0] - ip[0], a[1] - ip[1]]);
                }
            }
            if down
                && let Some(p) = pos
                && let (Some(i), Some(g)) = (self.move_sel, self.move_grab)
                && i < self.shapes.len()
            {
                let ip = to_image(p);
                // Translate by the delta from the shape's anchor: every
                // point shifts by the same amount (overwriting each point
                // with the cursor position would collapse the shape).
                let new0 = [ip[0] + g[0], ip[1] + g[1]];
                let dx = new0[0] - self.shapes[i].points[0][0];
                let dy = new0[1] - self.shapes[i].points[0][1];
                annotate::translate(&mut self.shapes[i].points, dx, dy);
            }
            if released {
                self.move_sel = None;
                self.move_grab = None;
            }
            return;
        }

        if pressed && let Some(p) = pos {
            let ip = to_image(p);
            self.drag = Some((ip, ip));
            self.drag_points = vec![ip];
        }
        if down && self.drag.is_some() && let Some(p) = pos {
            let ip = to_image(p);
            if let Some((_, last)) = self.drag.as_mut() {
                *last = ip;
            }
            if self.drag_points.last() != Some(&ip) {
                self.drag_points.push(ip);
            }
        }
        if released && let Some((a, last)) = self.drag.take() {
            // A drag may end over the toolbar or outside the image: keep the
            // last on-canvas position in that case.
            let b = pos
                .filter(|p| area.contains(*p))
                .map(to_image)
                .unwrap_or(last);
            self.push_shape(a, b);
            self.drag_points.clear();
        }
    }

    /// Topmost shape under `p` (image coordinates), or `None`. Blur regions
    /// are skipped: their pixels are baked into the image and cannot move.
    fn hit_test(&self, p: [f32; 2], tol: f32, ctx: &egui::Context) -> Option<usize> {
        for (i, s) in self.shapes.iter().enumerate().rev() {
            let hit = match s.tool {
                Tool::Text => {
                    let size = annotate::text_size(s.stroke);
                    let w = ctx
                        .fonts_mut(|f| {
                            f.layout_no_wrap(
                                s.text.clone(),
                                FontId::proportional(size),
                                Color32::WHITE,
                            )
                            .size()
                            .x
                        })
                        .max(4.0);
                    let r = Rect::from_min_size(
                        Pos2::new(s.points[0][0] - tol, s.points[0][1] - tol),
                        Vec2::new(w + 2.0 * tol, size * 1.3 + 2.0 * tol),
                    );
                    r.contains(Pos2::new(p[0], p[1]))
                }
                Tool::Line | Tool::Arrow | Tool::Pencil => s
                    .points
                    .windows(2)
                    .any(|w| dist_point_seg(p, w[0], w[1]) < tol + s.stroke * 0.5),
                Tool::Rect | Tool::Ellipse | Tool::Blur => {
                    if s.points.len() >= 2 {
                        rect_corners_img(s.points[0], s.points[1])
                            .windows(2)
                            .any(|w| dist_point_seg(p, w[0], w[1]) < tol + s.stroke * 0.5)
                    } else {
                        false
                    }
                }
                Tool::Move => false,
            };
            if hit {
                return Some(i);
            }
        }
        None
    }

    /// Bounding box `[x0, y0, x1, y1]` of a shape in image coordinates.
    /// Text extent is measured with the same layout the painter uses, so
    /// the outline hugs the rendered glyphs.
    fn sel_bbox(s: &AnnShape, ctx: &egui::Context) -> [f32; 4] {
        let mut x0 = f32::INFINITY;
        let mut y0 = f32::INFINITY;
        let mut x1 = f32::NEG_INFINITY;
        let mut y1 = f32::NEG_INFINITY;
        for p in &s.points {
            x0 = x0.min(p[0]);
            y0 = y0.min(p[1]);
            x1 = x1.max(p[0]);
            y1 = y1.max(p[1]);
        }
        if s.tool == Tool::Text {
            let size = annotate::text_size(s.stroke);
            let galley = ctx.fonts_mut(|f| {
                f.layout_no_wrap(s.text.clone(), FontId::proportional(size), Color32::WHITE)
            });
            x1 = x1.max(x0 + galley.size().x);
            y1 = y1.max(y0 + galley.size().y.max(size));
        }
        [x0, y0, x1, y1]
    }

    /// Commit the finished drag as a shape.
    fn push_shape(&mut self, a: [f32; 2], b: [f32; 2]) {
        let color = PALETTE[self.color_idx];
        match self.tool {
            Tool::Pencil => {
                if self.drag_points.len() >= 2 {
                    self.shapes.push(AnnShape::new(
                        Tool::Pencil,
                        self.drag_points.clone(),
                        color,
                        self.stroke_w,
                    ));
                }
            }
            Tool::Text => {}
            Tool::Blur => {
                let (x0, y0) = (a[0].min(b[0]), a[1].min(b[1]));
                let (x1, y1) = (a[0].max(b[0]), a[1].max(b[1]));
                if x1 - x0 < 3.0 || y1 - y0 < 3.0 {
                    return;
                }
                // Bake the blur into the preview pixels right away.
                let rect = (
                    x0.floor().max(0.0) as usize,
                    y0.floor().max(0.0) as usize,
                    x1.ceil() as usize,
                    y1.ceil() as usize,
                );
                annotate::gaussian_blur_rect(
                    &mut self.edit_rgba,
                    self.edit_w,
                    self.edit_h,
                    rect,
                    annotate::BLUR_SIGMA,
                );
                self.refresh_img_tex();
                self.shapes.push(AnnShape::new(
                    Tool::Blur,
                    vec![[x0, y0], [x1, y1]],
                    [0, 0, 0, 255],
                    1.0,
                ));
            }
            t => {
                let dx = (b[0] - a[0]).abs();
                let dy = (b[1] - a[1]).abs();
                if t == Tool::Line || t == Tool::Arrow {
                    if (dx * dx + dy * dy).sqrt() < 3.0 {
                        return;
                    }
                } else if dx < 3.0 && dy < 3.0 {
                    return;
                }
                self.shapes.push(AnnShape::new(t, vec![a, b], color, self.stroke_w));
            }
        }
        self.redo_stack.clear();
    }

    /// The shape being dragged right now (for live preview).
    fn preview_shape(&self) -> Option<AnnShape> {
        let (a, b) = self.drag?;
        let color = PALETTE[self.color_idx];
        match self.tool {
            Tool::Pencil => Some(AnnShape::new(
                Tool::Pencil,
                self.drag_points.clone(),
                color,
                self.stroke_w,
            )),
            Tool::Text => None,
            t => Some(AnnShape::new(t, vec![a, b], color, self.stroke_w)),
        }
    }

    /// Draw one shape with the egui painter, mirroring `annotate::render`.
    fn draw_ann_shape(
        painter: &egui::Painter,
        s: &AnnShape,
        ts: &dyn Fn([f32; 2]) -> Pos2,
        scale: f32,
    ) {
        let color = Color32::from_rgba_unmultiplied(s.color[0], s.color[1], s.color[2], s.color[3]);
        let w = (s.stroke * scale).max(1.0);
        match s.tool {
            Tool::Rect => {
                if s.points.len() >= 2 {
                    let r = Rect::from_two_pos(ts(s.points[0]), ts(s.points[1]));
                    painter.rect_stroke(r, 0.0, Stroke::new(w, color), StrokeKind::Outside);
                }
            }
            Tool::Ellipse => {
                if s.points.len() >= 2 {
                    let a = ts(s.points[0]);
                    let b = ts(s.points[1]);
                    let center = Pos2::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
                    let radius = Vec2::new(
                        ((b.x - a.x).abs() / 2.0).max(0.5),
                        ((b.y - a.y).abs() / 2.0).max(0.5),
                    );
                    painter.add(egui::Shape::ellipse_stroke(
                        center,
                        radius,
                        Stroke::new(w, color),
                    ));
                }
            }
            Tool::Line => {
                if s.points.len() >= 2 {
                    painter.line_segment(
                        [ts(s.points[0]), ts(s.points[1])],
                        Stroke::new(w, color),
                    );
                }
            }
            Tool::Pencil => {
                let pts: Vec<Pos2> = s.points.iter().map(|p| ts(*p)).collect();
                if pts.len() >= 2 {
                    painter.line(pts, Stroke::new(w, color));
                }
            }
            Tool::Arrow => {
                if s.points.len() >= 2 {
                    let a = s.points[0];
                    let b = s.points[1];
                    let dx = b[0] - a[0];
                    let dy = b[1] - a[1];
                    let len = (dx * dx + dy * dy).sqrt();
                    if len < 1.0 {
                        painter.circle_filled(ts(a), w / 2.0, color);
                    } else {
                        let (ux, uy) = (dx / len, dy / len);
                        let head_len = (s.stroke * 4.0).clamp(10.0, 60.0);
                        let head_half = head_len * 0.5;
                        let base = [b[0] - ux * head_len * 0.6, b[1] - uy * head_len * 0.6];
                        painter.line_segment([ts(a), ts(base)], Stroke::new(w, color));
                        let left = [base[0] - uy * head_half, base[1] + ux * head_half];
                        let right = [base[0] + uy * head_half, base[1] - ux * head_half];
                        painter.add(egui::Shape::convex_polygon(
                            vec![ts(b), ts(left), ts(right)],
                            color,
                            Stroke::new(0.0, Color32::TRANSPARENT),
                        ));
                    }
                }
            }
            Tool::Text => {
                if let Some(anchor) = s.points.first() {
                    painter.text(
                        ts(*anchor),
                        Align2::LEFT_TOP,
                        &s.text,
                        FontId::proportional((annotate::text_size(s.stroke) * scale).max(6.0)),
                        color,
                    );
                }
            }
            Tool::Move => {}
            Tool::Blur => {
                // Committed blurs are baked into the texture; just outline
                // the region so it stays visible.
                if s.points.len() >= 2 {
                    let r = Rect::from_two_pos(ts(s.points[0]), ts(s.points[1]));
                    painter.rect_stroke(
                        r,
                        0.0,
                        Stroke::new(1.5, Color32::from_rgb(140, 190, 255)),
                        StrokeKind::Inside,
                    );
                }
            }
        }
    }

    /// Finish the inline text editor and add the text as a shape.
    fn commit_text(&mut self) {
        if let Some(anchor) = self.text_pos.take() {
            let text = std::mem::take(&mut self.text_buf);
            if !text.trim().is_empty() {
                let mut s = AnnShape::new(
                    Tool::Text,
                    vec![anchor],
                    PALETTE[self.color_idx],
                    self.stroke_w,
                );
                s.text = text;
                self.shapes.push(s);
                self.redo_stack.clear();
            }
        }
    }

    fn undo(&mut self) {
        if let Some(s) = self.shapes.pop() {
            let was_blur = s.tool == Tool::Blur;
            self.redo_stack.push(s);
            if was_blur {
                self.rebuild_blurs();
            }
        }
    }

    fn redo(&mut self) {
        if let Some(s) = self.redo_stack.pop() {
            if s.tool == Tool::Blur
                && let Some(r) = annotate::blur_rect(&s)
            {
                annotate::gaussian_blur_rect(
                    &mut self.edit_rgba,
                    self.edit_w,
                    self.edit_h,
                    r,
                    annotate::BLUR_SIGMA,
                );
                self.refresh_img_tex();
            }
            self.shapes.push(s);
        }
    }

    /// Re-apply every blur from the original pixels (after undoing one).
    fn rebuild_blurs(&mut self) {
        let Some(base) = &self.base_shot else { return };
        self.edit_rgba = base.rgba.clone();
        for s in self.shapes.iter().filter(|s| s.tool == Tool::Blur) {
            if let Some(r) = annotate::blur_rect(s) {
                annotate::gaussian_blur_rect(
                    &mut self.edit_rgba,
                    self.edit_w,
                    self.edit_h,
                    r,
                    annotate::BLUR_SIGMA,
                );
            }
        }
        self.refresh_img_tex();
    }

    /// Push `edit_rgba` into the live preview texture (in place).
    fn refresh_img_tex(&mut self) {
        if let Some(tex) = &mut self.img_tex {
            let color_image =
                ColorImage::from_rgba_unmultiplied([self.edit_w, self.edit_h], &self.edit_rgba);
            tex.set(color_image, TextureOptions::NEAREST);
        }
    }

    /// Leave the editor, dropping all edits.
    fn cancel_annotate(&mut self) {
        self.exit_editor();
        *self.job.lock().unwrap() = JobState::idle();
    }

    fn exit_editor(&mut self) {
        self.annotating = false;
        self.base_shot = None;
        self.shapes.clear();
        self.redo_stack.clear();
        self.img_tex = None;
        self.text_pos = None;
        self.text_buf.clear();
        self.drag = None;
        self.drag_points.clear();
        self.move_sel = None;
        self.move_grab = None;
    }

    /// Render the annotated image (blurs baked in, shapes rasterized).
    fn render_annotated(&self) -> Option<Vec<u8>> {
        let base = self.base_shot.as_ref()?;
        Some(annotate::render(
            self.edit_w,
            self.edit_h,
            &base.rgba,
            &self.shapes,
            self.font_bytes.as_deref(),
        ))
    }

    /// Save the annotated image as PNG to the output path.
    fn save_annotated(&mut self) {
        let Some(rendered) = self.render_annotated() else {
            return;
        };
        let output = PathBuf::from(self.output.trim());
        if let Err(e) = crate::config::ensure_output_parent(&output) {
            *self.job.lock().unwrap() = JobState {
                phase: Phase::Error,
                started: Instant::now(),
                duration: 0.0,
                progress: 0.0,
                message: format!("创建输出目录失败: {e}"),
                output: None,
            };
            return;
        }
        let img =
            match image::RgbaImage::from_raw(self.edit_w as u32, self.edit_h as u32, rendered) {
                Some(i) => i,
                None => {
                    *self.job.lock().unwrap() = JobState {
                        phase: Phase::Error,
                        started: Instant::now(),
                        duration: 0.0,
                        progress: 0.0,
                        message: "标注渲染失败".to_owned(),
                        output: None,
                    };
                    return;
                }
            };
        match img.save(&output) {
            Ok(()) => {
                *self.job.lock().unwrap() = JobState {
                    phase: Phase::Done,
                    started: Instant::now(),
                    duration: 0.0,
                    progress: 0.0,
                    message: format!("已保存 {}", output.display()),
                    output: Some(output),
                };
                self.exit_editor();
            }
            Err(e) => {
                *self.job.lock().unwrap() = JobState {
                    phase: Phase::Error,
                    started: Instant::now(),
                    duration: 0.0,
                    progress: 0.0,
                    message: format!("保存失败: {e}"),
                    output: None,
                };
            }
        }
    }

    /// Copy the annotated image to the Wayland clipboard via `wl-copy`.
    fn copy_annotated(&mut self) {
        let Some(rendered) = self.render_annotated() else {
            return;
        };
        let mut png = Vec::new();
        use image::ImageEncoder;
        let encoder = image::codecs::png::PngEncoder::new(&mut png);
        if encoder
            .write_image(
                &rendered,
                self.edit_w as u32,
                self.edit_h as u32,
                image::ExtendedColorType::Rgba8,
            )
            .is_err()
        {
            *self.job.lock().unwrap() = JobState {
                phase: Phase::Error,
                started: Instant::now(),
                duration: 0.0,
                progress: 0.0,
                message: "PNG 编码失败".to_owned(),
                output: None,
            };
            return;
        }
        match Command::new("wl-copy")
            .arg("--type")
            .arg("image/png")
            .stdin(Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(&png);
                }
                let _ = child.wait();
                *self.job.lock().unwrap() = JobState {
                    phase: Phase::Done,
                    started: Instant::now(),
                    duration: 0.0,
                    progress: 0.0,
                    message: "已复制到剪贴板".to_owned(),
                    output: None,
                };
                self.exit_editor();
            }
            Err(_) => {
                *self.job.lock().unwrap() = JobState {
                    phase: Phase::Error,
                    started: Instant::now(),
                    duration: 0.0,
                    progress: 0.0,
                    message: "找不到 wl-copy（需要安装 wl-clipboard）".to_owned(),
                    output: None,
                };
            }
        }
    }
}

impl eframe::App for WlgifApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // `-s`: jump straight into region selection. Wait until winit
        // reports the window's monitor — it is `None` on the very first
        // frames (the window is not mapped yet), and without it the output
        // matching fails and selection falls back to grim (no multi-monitor
        // support). A frame budget keeps this from spinning forever.
        if self.auto_select && !self.selecting && !self.annotating {
            let has_monitor = frame
                .winit_window()
                .map(|w| w.current_monitor().is_some())
                .unwrap_or(false);
            self.auto_select_wait += 1;
            if has_monitor || self.auto_select_wait > 30 {
                self.auto_select = false;
                self.start_selection(frame, ui.ctx(), true);
            } else {
                ui.ctx().request_repaint();
            }
        }

        // Make *this* window cover its output while selecting or annotating.
        // A separate overlay window opens as just another tile on tiling WMs
        // (niri), so it can neither cover the screen nor receive drags over it.
        let want_fullscreen = self.selecting || self.annotating;
        if want_fullscreen && !self.overlay_active {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::Fullscreen(true));
            self.overlay_active = true;
        }
        if !want_fullscreen && self.overlay_active {
            // Selection finished or cancelled: leave fullscreen.
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::Fullscreen(false));
            self.overlay_active = false;
        }

        if self.selecting {
            egui::CentralPanel::default().show(ui, |ui| self.update_overlay(ui, frame));
            return;
        }
        if self.annotating {
            egui::Panel::top("ann_toolbar").show(ui, |ui| {
                self.update_annotate_toolbar(ui);
            });
            egui::CentralPanel::default().show(ui, |ui| {
                self.update_annotate_canvas(ui);
            });
            return;
        }

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("wlgif");
            ui.label(RichText::new("将 Wayland 屏幕区域录制成 GIF、视频或截图").weak());
            ui.separator();

            // Output format
            ui.horizontal(|ui| {
                ui.label(RichText::new("格式").weak());
                let gif = ui.radio_value(&mut self.mode, Mode::Gif, "GIF");
                let video = ui.radio_value(&mut self.mode, Mode::Video, "视频");
                let shot = ui.radio_value(&mut self.mode, Mode::Shot, "截屏");
                // Keep the output extension in sync with the format.
                if gif.changed() || video.changed() || shot.changed() {
                    let p = PathBuf::from(self.output.trim());
                    // `with_extension` keeps the parent directory (the old
                    // stem-only rewrite dropped it for absolute paths).
                    if p.extension().and_then(|e| e.to_str()) != Some(self.mode.ext()) {
                        self.output = p
                            .with_extension(self.mode.ext())
                            .to_string_lossy()
                            .into_owned();
                    }
                }
            });

            ui.separator();

            // Region selection
            ui.horizontal(|ui| {
                if ui.button("选择区域…").clicked() {
                    self.start_selection(frame, ui.ctx(), false);
                }
                if self.region.is_some() && ui.button("清除").clicked() {
                    self.set_region(None);
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("区域").weak());
                ui.label(self.region_label());
                if ui
                    .add(egui::TextEdit::singleline(&mut self.geometry).desired_width(150.0))
                    .changed()
                    && !self.geometry.trim().is_empty()
                    && let Ok(r) = Region::from_geometry(self.geometry.trim())
                {
                    self.set_region(Some(r));
                }
            });

            ui.separator();

            // Parameters — two controls per row to save vertical space.
            let timed = self.mode != Mode::Shot;
            ui.horizontal(|ui| {
                Self::slider_cell(
                    ui,
                    timed,
                    170.0,
                    egui::Slider::new(&mut self.fps, 1.0..=60.0).text("fps"),
                );
                Self::slider_cell(
                    ui,
                    timed,
                    200.0,
                    egui::Slider::new(&mut self.duration, 0.0..=300.0).text("时长（秒）"),
                );
            });
            ui.horizontal(|ui| {
                // Width and palette optimization only apply to GIF conversion.
                Self::slider_cell(
                    ui,
                    self.mode == Mode::Gif,
                    200.0,
                    egui::Slider::new(&mut self.width, 0.0..=1920.0).text("缩放宽度"),
                );
                ui.add_enabled(
                    self.mode == Mode::Gif,
                    egui::Checkbox::new(&mut self.optimize, "调色板优化"),
                );
            });
            ui.label(
                RichText::new("时长 0 = 手动停止 · 缩放宽度 0 = 原始")
                    .weak()
                    .small(),
            );

            egui::ComboBox::from_label("后端")
                .selected_text(&self.backend)
                .show_ui(ui, |ui| {
                    for name in ["auto", "wlroots", "xdg-desktop-portal"] {
                        ui.selectable_value(&mut self.backend, name.to_owned(), name);
                    }
                });

            ui.horizontal(|ui| {
                ui.label(RichText::new("输出").weak());
                if ui
                    .add(egui::TextEdit::singleline(&mut self.output).desired_width(f32::INFINITY))
                    .changed()
                {
                    self.output_edited = true;
                }
            });

            ui.separator();

            // Actions
            let phase = self.job.lock().unwrap().phase;
            let busy = matches!(phase, Phase::Recording | Phase::Converting);
            ui.horizontal(|ui| {
                // Recording may start whenever nothing is running — including
                // after a finished job, which keeps the phase at Done to show
                // its result and preview.
                let record_label = match self.mode {
                    Mode::Shot => "●  截取",
                    _ => "●  录制",
                };
                let record = egui::Button::new(RichText::new(record_label).strong());
                if ui.add_enabled(!busy, record).clicked() {
                    self.start_recording();
                }
                // The stop flag is only honoured while recording, so the button
                // only exists then (during conversion there is nothing to stop).
                if phase == Phase::Recording && ui.button("■  停止").clicked() {
                    self.stop.store(true, Ordering::SeqCst);
                }
            });

            self.show_status(ui);

            if let Some(notice) = &self.notice {
                ui.label(
                    RichText::new(format!("✗ {notice}")).color(Color32::from_rgb(255, 90, 90)),
                );
            }

            // Animated GIF preview. egui has no image loader, so decode with
            // the `image` crate and advance frames by their stored delays.
            let (phase, output) = {
                let job = self.job.lock().unwrap();
                (job.phase, job.output.clone())
            };
            if phase == Phase::Done
                && self.preview_frames.is_empty()
                && let Some(path) = output
                && let Ok(bytes) = fs::read(&path)
                && let Some((frames, delays)) = match path.extension().and_then(|e| e.to_str()) {
                    Some("png") => Self::decode_png_preview(&bytes),
                    _ => Self::decode_gif_preview(&bytes),
                }
            {
                self.preview_frames = frames;
                self.preview_delays = delays;
                self.preview_idx = 0;
                self.preview_shown_at = f64::NEG_INFINITY;
                self.preview_tex = None;
            }
            if !self.preview_frames.is_empty() {
                let now = ui.ctx().input(|i| i.time);
                let delays = &self.preview_delays;
                if now - self.preview_shown_at >= delays[self.preview_idx % delays.len()] as f64
                    && self.preview_frames.len() > 1
                {
                    self.preview_idx = (self.preview_idx + 1) % self.preview_frames.len();
                    self.preview_shown_at = now;
                }
                if self.preview_tex_idx != self.preview_idx {
                    let (w, h, rgba) = &self.preview_frames[self.preview_idx];
                    self.preview_tex = Some(ui.ctx().load_texture(
                        "gif-preview",
                        ColorImage::from_rgba_unmultiplied([*w as usize, *h as usize], rgba),
                        Default::default(),
                    ));
                    self.preview_tex_idx = self.preview_idx;
                }
                if let Some(tex) = &self.preview_tex {
                    ui.separator();
                    ui.add(egui::Image::from_texture(tex).max_width(360.0));
                }
            }
        });

        ui.ctx().request_repaint();
    }
}

/// Parameters for a single capture (+ convert) job.
struct CaptureJob {
    mode: Mode,
    region: Option<Region>,
    fps: u32,
    duration: f32,
    width: Option<u32>,
    optimize: bool,
    output: PathBuf,
    backend_name: Option<String>,
}

/// How the captured image maps to global screen coordinates.
#[derive(Clone, Copy)]
struct ShotInfo {
    /// Global logical origin of the captured output.
    origin_x: i32,
    origin_y: i32,
    /// Logical size of the captured output (per axis).
    out_w: f32,
    out_h: f32,
}

impl Default for ShotInfo {
    fn default() -> Self {
        Self {
            origin_x: 0,
            origin_y: 0,
            out_w: 1.0,
            out_h: 1.0,
        }
    }
}

/// Connect, pick the output the overlay window is on, and capture it.
///
/// Returns the live screencopy session (kept by the caller so the selection
/// can be switched to other outputs), the output's index, and the shot.
fn open_capture(frame: &eframe::Frame) -> Result<(screenshot::Capture, usize, RgbaShot)> {
    let mut caps = screenshot::Capture::new().map_err(|e| anyhow::anyhow!("{e}"))?;
    let index = match_output_index(&caps, frame)?;
    // Clone the pair: `capture_output` takes `&mut self`, and the borrow of
    // `outputs()` must not outlive it.
    let (output, info) = caps.outputs()[index].clone();
    let cap = caps
        .capture_output(&output, false)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let rgba = screenshot::to_rgba8(&cap).map_err(|e| anyhow::anyhow!("{e}"))?;
    let shot = RgbaShot {
        width: cap.width as usize,
        height: cap.height as usize,
        rgba,
        info: shot_info_from(&cap, &info),
    };
    Ok((caps, index, shot))
}

/// Build the global-coordinate mapping for a capture. `zxdg_output` is
/// implemented by every current compositor; if it is missing we have no
/// logical geometry, so assume an unscaled output at the origin (correct for
/// single-monitor setups, best effort otherwise).
fn shot_info_from(cap: &screenshot::Captured, info: &screenshot::OutputInfo) -> ShotInfo {
    if info.width == 0 || info.height == 0 {
        ShotInfo {
            origin_x: 0,
            origin_y: 0,
            out_w: cap.width as f32,
            out_h: cap.height as f32,
        }
    } else {
        ShotInfo {
            origin_x: info.x,
            origin_y: info.y,
            out_w: info.width as f32,
            out_h: info.height as f32,
        }
    }
}

/// A captured frame as flat RGBA pixels plus the output's global geometry.
#[derive(Clone)]
struct RgbaShot {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
    info: ShotInfo,
}

/// Index of the output that matches the monitor the window is on.
fn match_output_index(caps: &screenshot::Capture, frame: &eframe::Frame) -> Result<usize> {
    let monitor = frame
        .winit_window()
        .context("no winit window available")?
        .current_monitor()
        .context("no current monitor")?;
    let mons = caps.outputs();
    if mons.is_empty() {
        anyhow::bail!("compositor reports no outputs");
    }
    if mons.len() == 1 {
        return Ok(0);
    }

    let mname = monitor.name();
    let msize = monitor.size();
    let mpos = monitor.position();

    // Score each candidate: exact name match wins; physical size and position
    // (logical geometry × scale) break ties.
    let mut best: Option<(f64, usize)> = None;
    for (idx, (_, i)) in mons.iter().enumerate() {
        let mut score = 0.0;
        if i.name.as_deref() == mname.as_deref() {
            score += 100.0;
        }
        let phys_w = i.width as f64 * i.scale as f64;
        let phys_h = i.height as f64 * i.scale as f64;
        if (phys_w - msize.width as f64).abs() <= 2.0 && (phys_h - msize.height as f64).abs() <= 2.0
        {
            score += 10.0;
        }
        let ox = i.x as f64 * i.scale as f64;
        let oy = i.y as f64 * i.scale as f64;
        if (ox - mpos.x as f64).abs() <= 2.0 && (oy - mpos.y as f64).abs() <= 2.0 {
            score += 5.0;
        }
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, idx));
        }
    }
    Ok(best.map(|(_, i)| i).unwrap_or(0))
}

/// Contain-fit an image of size `iw × ih` into `area`, centered: returns the
/// destination rect and the uniform scale. Display and crop share this so
/// they can never disagree.
fn fit_image_rect(area: Rect, iw: f32, ih: f32) -> (Rect, f32) {
    let s = (area.width() / iw.max(1.0)).min(area.height() / ih.max(1.0)).max(0.001);
    let dest = Rect::from_center_size(area.center(), Vec2::new(iw * s, ih * s));
    (dest, s)
}

/// Selection rect in snapshot pixels: the exact inverse of the contain-fit
/// display transform, so the crop always equals the drawn box. Shared by
/// `finish_selection` and the tests so the two cannot drift.
fn snapshot_crop_rect(drag: Rect, window: Rect, iw: f32, ih: f32) -> [usize; 4] {
    let (fit, s) = fit_image_rect(window, iw, ih);
    [
        ((drag.left() - fit.min.x) / s).floor().max(0.0) as usize,
        ((drag.top() - fit.min.y) / s).floor().max(0.0) as usize,
        ((drag.right() - fit.min.x) / s).ceil().min(iw) as usize,
        ((drag.bottom() - fit.min.y) / s).ceil().min(ih) as usize,
    ]
}

/// Move the overlay window onto the monitor matching `info`'s geometry —
/// the same signals `match_output_index` uses, applied in reverse.
///
/// winit 0.30 dropped `Window::set_monitor` (it was a Wayland no-op anyway),
/// so the move is done through egui's `ViewportCommand::SetMonitor`, which
/// re-enters borderless fullscreen on the chosen output.
fn move_window_to_output(
    frame: &eframe::Frame,
    info: &screenshot::OutputInfo,
    ctx: &egui::Context,
) {
    let Some(win) = frame.winit_window() else {
        return;
    };
    let mons: Vec<_> = win.available_monitors().collect();
    if mons.is_empty() {
        return;
    }
    let mut best_idx = 0;
    let mut best_score = f64::NEG_INFINITY;
    for (idx, m) in mons.iter().enumerate() {
        let mut s = 0.0f64;
        if info.name.as_deref() == m.name().as_deref() {
            s += 100.0;
        }
        let (msize, mpos) = (m.size(), m.position());
        let phys_w = info.width as f64 * info.scale as f64;
        let phys_h = info.height as f64 * info.scale as f64;
        if (phys_w - msize.width as f64).abs() <= 2.0
            && (phys_h - msize.height as f64).abs() <= 2.0
        {
            s += 10.0;
        }
        let (ox, oy) = (info.x as f64 * info.scale as f64, info.y as f64 * info.scale as f64);
        if (ox - mpos.x as f64).abs() <= 2.0 && (oy - mpos.y as f64).abs() <= 2.0 {
            s += 5.0;
        }
        if s > best_score {
            best_score = s;
            best_idx = idx;
        }
    }
    ctx.send_viewport_cmd(ViewportCommand::SetMonitor(best_idx));
}

/// `grim` fallback for compositors without the screencopy protocol (GNOME,
/// KDE, ...).
///
/// We can't identify the focused output without compositor-specific
/// tooling, so `grim` captures the whole span: correct for single-monitor
/// setups (scale 1:1, origin 0,0), best-effort otherwise.
fn grim_capture() -> Result<RgbaShot> {
    let temp = tempfile::NamedTempFile::new().context("failed to create temp file")?;
    let status = Command::new("grim")
        .arg(temp.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to run grim — is it installed?")?;
    if !status.success() {
        anyhow::bail!("grim exited with {status}");
    }
    let bytes = fs::read(temp.path()).context("failed to read screenshot")?;
    let (width, height, rgba) = decode_png_rgba(bytes)?;
    Ok(RgbaShot {
        width,
        height,
        rgba,
        // `grim` gives us no logical geometry: assume an unscaled output at
        // the origin (single-monitor setups — correct).
        info: ShotInfo {
            out_w: width as f32,
            out_h: height as f32,
            ..ShotInfo::default()
        },
    })
}

/// Decode PNG bytes into a flat RGBA buffer: (width, height, pixels).
///
/// egui ships no image decoders, so `Image::from_bytes` fails with "no image
/// loaders are installed". We decode with the `image` crate and hand egui raw
/// pixels via [`ColorImage`], which needs no loader.
fn decode_png_rgba(bytes: Vec<u8>) -> Result<(usize, usize, Vec<u8>)> {
    let img = image::load_from_memory(&bytes).context("failed to decode screenshot PNG")?;
    let rgba = img.to_rgba8();
    Ok((
        rgba.width() as usize,
        rgba.height() as usize,
        rgba.as_raw().to_vec(),
    ))
}

/// Register an installed CJK font as a fallback so Chinese text renders.
///
/// egui's bundled fonts have no CJK glyphs, so without this, Chinese file
/// names and UI text show up as empty boxes. The font is loaded from disk
/// at startup (not embedded) to keep the binary small.
fn setup_fonts(cc: &eframe::CreationContext<'_>) {
    let Some(path) = find_cjk_font() else {
        return;
    };
    let Ok(bytes) = fs::read(&path) else {
        return;
    };

    let mut definitions = FontDefinitions::default();
    let id = "wlgif-cjk".to_owned();
    definitions
        .font_data
        .insert(id.clone(), std::sync::Arc::new(FontData::from_owned(bytes)));
    // Append as a fallback so Latin text keeps using the default fonts.
    if let Some(family) = definitions.families.get_mut(&FontFamily::Proportional) {
        family.push(id.clone());
    }
    if let Some(family) = definitions.families.get_mut(&FontFamily::Monospace) {
        family.push(id);
    }

    cc.egui_ctx.set_fonts(definitions);
}

/// Filename fragments that identify CJK fonts.
const CJK_HINTS: [&str; 12] = [
    "cjk",
    "wqy",
    "zenhei",
    "microhei",
    "sourcehan",
    "droidsansfallback",
    "notosanssc",
    "notosanscjk",
    "uming",
    "ukai",
    "arphic",
    "hanmono",
];

/// Search common font directories for an installed CJK font, preferring
/// the smallest file (e.g. wqy-microhei over a 100MB Noto CJK collection).
fn find_cjk_font() -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let roots = [
        Path::new("/usr/share/fonts"),
        Path::new("/usr/local/share/fonts"),
        &Path::new(&home).join(".fonts"),
        &Path::new(&home).join(".local/share/fonts"),
    ];

    let mut candidates = Vec::new();
    for root in roots {
        collect_cjk_fonts(&mut candidates, root, 0);
    }
    candidates.sort_by_key(|p| fs::metadata(p).map(|m| m.len()).unwrap_or(u64::MAX));
    candidates.into_iter().next()
}

fn collect_cjk_fonts(candidates: &mut Vec<PathBuf>, dir: &Path, depth: u8) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let entries: Vec<_> = entries.flatten().collect();

    for entry in &entries {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_lowercase();
        let is_font = ["ttf", "ttc", "otf"].iter().any(|ext| lower.ends_with(ext));
        if is_font && CJK_HINTS.iter().any(|hint| lower.contains(hint)) {
            candidates.push(path);
        }
    }
    for entry in &entries {
        let path = entry.path();
        if path.is_dir() {
            collect_cjk_fonts(candidates, &path, depth + 1);
        }
    }
}

/// Run a capture job in a background thread.
fn record_and_convert(
    params: &CaptureJob,
    stop: &Arc<AtomicBool>,
    job: &Arc<Mutex<JobState>>,
) -> Result<()> {
    crate::config::ensure_output_parent(&params.output)
        .with_context(|| format!("failed to create output directory for {}", params.output.display()))?;

    let backend = match &params.backend_name {
        Some(name) => backend::by_name(name)?,
        None => backend::detect()?,
    };
    if let Err(err) = backend.is_available() {
        anyhow::bail!("后端 '{}' 不可用: {}", backend.name(), err);
    }

    let temp = tempfile::TempDir::new().context("failed to create temp directory")?;
    let video = temp.path().join("capture.mp4");

    let config = RecordConfig {
        fps: params.fps,
        duration: params.duration,
        quiet: true,
        stop: Some(Arc::clone(stop)),
    };
    backend.record(params.region.as_ref(), &video, &config)?;

    if fs::metadata(&video).map(|m| m.len()).unwrap_or(0) == 0 {
        return Err(Error::EmptyRecording.into());
    }

    if params.mode == Mode::Video {
        // The capture is planar-RGB H.264 (exact pixels for the palette
        // pass); the saved file is re-encoded to yuv420p so players accept it.
        converter::to_h264_video(&video, &params.output, true).context("failed to save video")?;
        return Ok(());
    }

    {
        let mut j = job.lock().unwrap();
        j.phase = Phase::Converting;
    }
    converter::to_gif(
        &video,
        &params.output,
        params.fps,
        params.width,
        params.optimize,
        true,
        Some(&mut |p| {
            let mut j = job.lock().unwrap();
            j.progress = p;
        }),
    )?;
    Ok(())
}

/// Wait until the selection overlay is no longer on screen before capturing.
///
/// In screenshot mode the capture is triggered the moment the drag ends, but
/// the overlay only leaves fullscreen on the next UI frame, and the
/// compositor needs another frame to stop compositing it. Grabbing a frame
/// before that bakes the overlay (old snapshot, dimming, selection rect and
/// the size label) into the shot.
/// Closed corner list of the rect `a`→`b` (for edge hit tests).
fn rect_corners_img(a: [f32; 2], b: [f32; 2]) -> Vec<[f32; 2]> {
    vec![a, [b[0], a[1]], b, [a[0], b[1]], a]
}

/// Distance from point `p` to segment `a`→`b`.
fn dist_point_seg(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-9 {
        return ((p[0] - a[0]).powi(2) + (p[1] - a[1]).powi(2)).sqrt();
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0);
    let qx = a[0] + t * dx;
    let qy = a[1] + t * dy;
    ((p[0] - qx).powi(2) + (p[1] - qy).powi(2)).sqrt()
}

/// Capture the selected region (or the whole first output) as flat RGBA.
/// Used by the screenshot → annotation-editor flow.
/// Font bytes for on-save text rasterization: prefer an installed CJK font,
/// fall back to egui's built-in fonts.
fn default_font_bytes() -> Option<Vec<u8>> {
    if let Some(path) = find_cjk_font()
        && let Ok(bytes) = fs::read(&path)
    {
        return Some(bytes);
    }
    let defs = FontDefinitions::default();
    for name in ["Ubuntu-Light", "Hack"] {
        if let Some(fd) = defs.font_data.get(name) {
            return Some(fd.font.as_ref().as_ref().to_vec());
        }
    }
    defs.font_data
        .values()
        .next()
        .map(|fd| fd.font.as_ref().as_ref().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The crop must be the exact inverse of the contain-fit display: for
    /// any window/snapshot aspect and scale, mapping the drawn box into
    /// snapshot pixels and back through the display transform must round-trip.
    #[test]
    fn snapshot_crop_inverts_display_fit() {
        // (window w,h) x (snapshot w,h): 1.25x & 1.5x scales, mismatched
        // aspects (letterbox bars), and an extreme ultrawide snapshot.
        let cases = [
            ((1536.0, 864.0), (1920.0, 1080.0)),
            ((2560.0, 1440.0), (3840.0, 2160.0)),
            ((1200.0, 800.0), (1920.0, 1080.0)),
            ((800.0, 600.0), (3840.0, 1080.0)),
        ];
        for (win, snap) in cases {
            let window = Rect::from_min_size(Pos2::ZERO, Vec2::new(win.0, win.1));
            let (fit, s) = fit_image_rect(window, snap.0, snap.1);
            // Draw the box inside the fitted image (a box spilling into the
            // letterbox bars clamps to the image edge — also correct, but not
            // round-trippable).
            let drag = Rect::from_min_max(
                Pos2::new(fit.min.x + fit.width() * 0.1, fit.min.y + fit.height() * 0.1),
                Pos2::new(fit.min.x + fit.width() * 0.5, fit.min.y + fit.height() * 0.4),
            );
            let crop = snapshot_crop_rect(drag, window, snap.0, snap.1);
            assert!(crop[2] > crop[0] && crop[3] > crop[1], "{win:?} {snap:?} {crop:?}");
            // Back through the display transform.
            let back = Rect::from_min_max(
                Pos2::new(fit.min.x + crop[0] as f32 * s, fit.min.y + crop[1] as f32 * s),
                Pos2::new(fit.min.x + crop[2] as f32 * s, fit.min.y + crop[3] as f32 * s),
            );
            assert!((back.left() - drag.left()).abs() < 1.0, "{win:?} {snap:?} {back:?}");
            assert!((back.top() - drag.top()).abs() < 1.0, "{win:?} {snap:?} {back:?}");
            assert!((back.right() - drag.right()).abs() < 1.5, "{win:?} {snap:?} {back:?}");
            assert!((back.bottom() - drag.bottom()).abs() < 1.5, "{win:?} {snap:?} {back:?}");
        }
    }

    /// Build a small 3-frame animated GIF in memory (red/green/blue).
    fn make_gif() -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut buf);
            enc.set_repeat(image::codecs::gif::Repeat::Infinite)
                .unwrap();
            for (i, c) in [[255u8, 0, 0], [0, 255, 0], [0, 0, 255]]
                .into_iter()
                .enumerate()
            {
                let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([c[0], c[1], c[2], 255]));
                let delay = image::Delay::from_numer_denom_ms(50 + i as u32 * 10, 1);
                enc.encode_frame(image::Frame::from_parts(img, 0, 0, delay))
                    .unwrap();
            }
        }
        buf
    }

    #[test]
    fn decode_gif_preview_decodes_frames_and_delays() {
        let (frames, delays) = WlgifApp::decode_gif_preview(&make_gif()).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!((frames[0].0, frames[0].1), (4, 3));
        assert_eq!(frames[0].2.len(), 4 * 3 * 4);
        // Frame 0 is opaque red.
        assert_eq!(&frames[0].2[0..4], [255, 0, 0, 255]);
        // Frame 2 is opaque blue.
        assert_eq!(&frames[2].2[0..4], [0, 0, 255, 255]);
        // Delays: 50 ms, 60 ms, 70 ms.
        assert!((delays[0] - 0.05).abs() < 1e-6);
        assert!((delays[2] - 0.07).abs() < 1e-6);
    }

    #[test]
    fn decode_gif_preview_rejects_non_gif() {
        assert!(WlgifApp::decode_gif_preview(b"definitely not a gif").is_none());
    }

    #[test]
    fn decode_png_preview_decodes_single_frame() {
        use image::ImageEncoder;
        let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 255]));
        let mut buf = Vec::new();
        image::codecs::png::PngEncoder::new(&mut buf)
            .write_image(img.as_raw(), 4, 3, image::ColorType::Rgba8.into())
            .unwrap();
        let (frames, _delays) = WlgifApp::decode_png_preview(&buf).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].0, frames[0].1), (4, 3));
        assert_eq!(&frames[0].2[0..4], [10, 20, 30, 255]);
    }

    /// Every output the compositor reports must be individually capturable —
    /// the capture path the Tab / ←→ overlay switching relies on. Requires a
    /// live compositor with `zwlr_screencopy_manager_v1`; skips elsewhere.
    #[test]
    fn every_output_is_capturable_with_reported_geometry() {
        let mut caps = match screenshot::Capture::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("skipping: no screencopy compositor ({e})");
                return;
            }
        };
        let outputs: Vec<_> = caps.outputs().iter().cloned().collect();
        assert!(!outputs.is_empty(), "compositor reports no outputs");
        for (i, (output, info)) in outputs.iter().enumerate() {
            let cap = match caps.capture_output(output, false) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("skipping: output {i} not capturable ({e})");
                    return;
                }
            };
            assert!(!cap.pixels.is_empty(), "output {i} captured no pixels");
            // Screencopy delivers the physical resolution: logical size ×
            // compositor scale. (The overlay drag mapping undoes this.)
            // Screencopy delivers the physical panel resolution. With
            // integer scaling that is logical × scale; with fractional
            // scaling it is a ratio of the logical size. Either way the
            // aspect ratio must match the output's logical geometry.
            if info.width > 0 && info.height > 0 {
                let got = cap.width as f64 / cap.height as f64;
                let want = info.width as f64 / info.height as f64;
                assert!(
                    (got - want).abs() < 0.05,
                    "output {i} ({:?}) aspect mismatch: captured {}x{} vs logical {}x{}",
                    info.name, cap.width, cap.height, info.width, info.height
                );
            }
        }
    }
}
