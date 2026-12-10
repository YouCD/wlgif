//! Annotation operations: hit-testing, shape building, rasterized save/copy.

use super::fonts::find_cjk_font;
use super::*;

pub(crate) const PALETTE: [[u8; 4]; 9] = [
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

/// Decoded animation for the in-app preview: RGBA frames as;

impl WlgifApp {
    /// Topmost shape under `p` (image coordinates), or `None`. Blur regions
    /// are skipped: their pixels are baked into the image and cannot move.
    pub(crate) fn hit_test(&self, p: [f32; 2], tol: f32, ctx: &egui::Context) -> Option<usize> {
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
    pub(crate) fn sel_bbox(s: &AnnShape, ctx: &egui::Context) -> [f32; 4] {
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
    pub(crate) fn push_shape(&mut self, a: [f32; 2], b: [f32; 2]) {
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
    pub(crate) fn preview_shape(&self) -> Option<AnnShape> {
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
    pub(crate) fn draw_ann_shape(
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

    /// Render the annotated image (blurs baked in, shapes rasterized).
    pub(crate) fn render_annotated(&self) -> Option<Vec<u8>> {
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
    pub(crate) fn save_annotated(&mut self) {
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
    pub(crate) fn copy_annotated(&mut self) {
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
pub(crate) fn default_font_bytes() -> Option<Vec<u8>> {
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
