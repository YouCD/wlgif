//! Annotation editor chrome: toolbar, canvas, pointer/keyboard input.

use super::editor_ops::PALETTE;
use super::*;

impl WlgifApp {
    /// Open the annotation editor with a freshly captured region.
    pub(crate) fn begin_annotate(&mut self, img: ShotImage) {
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
    pub(crate) fn update_annotate_toolbar(&mut self, ui: &mut egui::Ui) {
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
    pub(crate) fn update_annotate_canvas(&mut self, ui: &mut egui::Ui) {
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

    /// Finish the inline text editor and add the text as a shape.
    pub(crate) fn commit_text(&mut self) {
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

    pub(crate) fn undo(&mut self) {
        if let Some(s) = self.shapes.pop() {
            let was_blur = s.tool == Tool::Blur;
            self.redo_stack.push(s);
            if was_blur {
                self.rebuild_blurs();
            }
        }
    }

    pub(crate) fn redo(&mut self) {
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
    pub(crate) fn rebuild_blurs(&mut self) {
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
    pub(crate) fn refresh_img_tex(&mut self) {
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

    pub(crate) fn exit_editor(&mut self) {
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
}
