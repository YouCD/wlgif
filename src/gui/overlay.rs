//! Region selection overlay: snapshot display, drag selection, output switching.

use super::session::{ShotInfo, fit_image_rect, open_capture, snapshot_crop_rect};
use super::*;

const MIN_DRAG: f32 = 8.0;

impl WlgifApp {
    pub(crate) fn set_region(&mut self, region: Option<Region>) {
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
    pub(crate) fn drag_to_region(drag: Rect, window: Rect, info: ShotInfo) -> Region {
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
    pub(crate) fn finish_selection(&mut self, drag: Rect, window: Rect) {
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

    /// Snapshot the screen and open the selection overlay.
    ///
    /// Keeps the screencopy session alive (`self.capture`) so the overlay can
    /// be switched to other outputs while selecting. Every capture goes
    /// through the native wayland-client screencopy path; if the live session
    /// fails we fall back to a pre-window snapshot from the same path.
    pub(crate) fn start_selection(
        &mut self,
        frame: &eframe::Frame,
        ctx: &egui::Context,
        use_preset: bool,
    ) {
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
                eprintln!("[wlgif] live screencopy failed ({e})");
                // Native fallback: any pre-window snapshot captured through
                // the same wayland-client path (the `-s` preset). Without a
                // live session there is nothing to switch outputs on.
                let pick = (0..self.preset_shots.len()).find(|i| self.preset_shots[*i].is_some());
                match pick {
                    Some(i) => {
                        let (shot, _) = self.preset_shots[i].clone().unwrap();
                        self.capture = None;
                        self.output_index = i;
                        self.screenshot_rgba = Some((shot.width, shot.height, shot.rgba));
                        self.shot_info = shot.info;
                        self.selecting = true;
                        self.notice =
                            Some("实时截屏不可用，改用启动时快照（Tab 切换输出不可用）".to_owned());
                    }
                    None => {
                        self.notice = Some(format!(
                            "屏幕截图失败: {e}（合成器需支持 wlr-screencopy 协议，如 niri/sway/Hyprland）"
                        ))
                    }
                }
            }
        }
    }

    /// Re-capture a different output, show it in the overlay, and move the
    /// fullscreen window onto that output's monitor.
    pub(crate) fn switch_to_output(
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
    pub(crate) fn update_overlay(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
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
        // available with a live native screencopy session; a preset-only
        // fallback has no session to switch outputs on.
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
}
