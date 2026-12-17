//! Optional egui frontend: pick a region on a screen snapshot, tune
//! parameters, record in a background thread, and preview the resulting GIF.
//!
//! Reuses the same `backend`/`converter` modules as the CLI.
//!
//! Region selection works by capturing the screen first, then making the
//! main window fullscreen and showing that snapshot in it. A *separate*
//! overlay window doesn't work on tiling WMs like niri — it opens as just
//! another tile. The capture uses the native Wayland screencopy protocol
//! exclusively (see [`crate::screenshot`]).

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

mod app;
mod editor;
mod editor_ops;
mod fonts;
mod overlay;
mod record;
mod session;

pub(crate) use app::{ShotImage, WlgifApp};
pub(crate) use editor_ops::default_font_bytes;
pub(crate) use session::{
    CaptureJob, RgbaShot, ShotInfo, decode_png_rgba, move_window_to_output, preset_snapshots,
    shot_info_from,
};

/// Decoded animation for the in-app preview: RGBA frames as
/// `(width, height, pixels)` plus the per-frame delay in seconds.
pub(crate) type PreviewFrames = (Vec<(u32, u32, Vec<u8>)>, Vec<f32>);

pub fn run(output_default: Option<&Path>, shot: bool) -> eframe::Result<()> {
    // `-s`: capture a clean snapshot of every output *before* the window
    // exists. Wayland gives clients no way to hide or minimize themselves,
    // so instead of hiding the GUI we keep it out of the image entirely: the
    // selection overlay shows a snapshot and the screenshot is cropped from
    // it — no live re-capture, so the window can never appear in it.
    // The pointer probe (pure Wayland layer-shell trick) hints which output
    // the mouse is on, so the overlay opens on the screen being used.
    let (preset_shots, preset_hint) = if shot {
        preset_snapshots()
    } else {
        (Vec::new(), None)
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder {
            // Per-pixel alpha: needed so the clear color can hide this
            // window completely (Wayland has no hide/minimize request).
            transparent: Some(true),
            ..egui::ViewportBuilder::default()
                .with_title("wlgif")
                .with_inner_size([480.0, 440.0])
        },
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

/// Output format for a capture job.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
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
pub(crate) enum Phase {
    Idle,
    Recording,
    Converting,
    Done,
    Error,
}

#[derive(Clone)]
pub(crate) struct JobState {
    pub(crate) phase: Phase,
    pub(crate) started: Instant,
    pub(crate) duration: f64,
    /// Conversion progress in 0..=1 (meaningful in the Converting phase).
    pub(crate) progress: f64,
    pub(crate) message: String,
    pub(crate) output: Option<PathBuf>,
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

impl eframe::App for WlgifApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Fully transparent while hiding (deferred capture / recording):
        // the window is then invisible to screencopy and to the user.
        if self.is_hiding() {
            [0.0, 0.0, 0.0, 0.0]
        } else {
            egui::Color32::from_rgba_unmultiplied(12, 12, 12, 255).to_normalized_gamma_f32()
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // Transparent-frame wait: render nothing and clear fully
        // transparent for a few frames so the capture below sees the
        // desktop without the GUI in it.
        if self.pending_capture {
            self.pending_frames += 1;
            if self.pending_frames >= 3 {
                self.pending_capture = false;
                self.pending_frames = 0;
                if self.pending_shot {
                    self.pending_shot = false;
                    self.start_shot_capture();
                } else {
                    self.start_selection(frame, ui.ctx(), false);
                }
            } else {
                ui.ctx().request_repaint();
            }
            return;
        }
        // Recording in progress: keep the window invisible (silent apart
        // from Esc-to-cancel) so the recording never contains the GUI.
        if self.hide_record {
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.stop.store(true, Ordering::SeqCst);
            }
            if !matches!(self.job.lock().unwrap().phase, Phase::Recording) {
                self.hide_record = false;
            }
            ui.ctx().request_repaint();
            return;
        }

        // `-s`: jump straight into region selection. Wait until winit
        // reports the window's monitor — it is `None` on the very first
        // frames (the window is not mapped yet), and without it the output
        // matching fails and selection loses its monitor guess (no
        // multi-monitor support). A frame budget keeps this from spinning
        // forever.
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

            // Region selection — buttons, current region and the manual
            // geometry edit all share one row.
            ui.horizontal(|ui| {
                if ui.button("选择区域…").clicked() {
                    // Defer to transparent frames first (see ui() top).
                    self.pending_capture = true;
                    self.pending_shot = false;
                    self.pending_frames = 0;
                }
                if self.region.is_some() && ui.button("清除").clicked() {
                    self.set_region(None);
                }
                ui.label(RichText::new("区域").weak());
                ui.label(self.region_label());
                if ui
                    .add(egui::TextEdit::singleline(&mut self.geometry).desired_width(120.0))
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
                    "fps",
                    egui::Slider::new(&mut self.fps, 1.0..=60.0),
                );
                Self::slider_cell(
                    ui,
                    timed,
                    "时长（秒）",
                    egui::Slider::new(&mut self.duration, 0.0..=300.0),
                );
            });
            ui.horizontal(|ui| {
                // Width and palette optimization only apply to GIF conversion.
                Self::slider_cell(
                    ui,
                    self.mode == Mode::Gif,
                    "缩放宽度",
                    egui::Slider::new(&mut self.width, 0.0..=1920.0),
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
