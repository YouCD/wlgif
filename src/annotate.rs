//! satty-style annotation model and a CPU rasterizer.
//!
//! Live editing is drawn with the egui painter (fast, GPU); saving runs the
//! same geometry through this software rasterizer so the exported PNG matches
//! the on-screen preview. Blur is baked into the pixel buffer with a
//! separable Gaussian blur.

/// Annotation tools.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Move,
    Rect,
    Ellipse,
    Arrow,
    Line,
    Pencil,
    Blur,
    Text,
}

impl Tool {
    /// Short label for the toolbar button.
    pub fn label(self) -> &'static str {
        match self {
            Tool::Move => "移动",
            Tool::Rect => "矩形",
            Tool::Ellipse => "椭圆",
            Tool::Arrow => "箭头",
            Tool::Line => "直线",
            Tool::Pencil => "铅笔",
            Tool::Blur => "模糊",
            Tool::Text => "文本",
        }
    }

    /// All tools in toolbar order.
    pub const ALL: [Tool; 8] = [
        Tool::Move,
        Tool::Rect,
        Tool::Ellipse,
        Tool::Arrow,
        Tool::Line,
        Tool::Pencil,
        Tool::Blur,
        Tool::Text,
    ];
}

/// One annotation. Points are in image pixel coordinates:
/// - `Rect` / `Blur`: `[top_left, bottom_right]`
/// - `Ellipse`: bounding box `[top_left, bottom_right]`
/// - `Line` / `Arrow`: `[from, to]`
/// - `Pencil`: polyline points
/// - `Text`: `[anchor]` (top-left of the text), with `text` set
#[derive(Clone, Debug)]
pub struct Shape {
    pub tool: Tool,
    pub points: Vec<[f32; 2]>,
    /// RGBA color.
    pub color: [u8; 4],
    /// Stroke width in image pixels.
    pub stroke: f32,
    pub text: String,
}

impl Shape {
    pub fn new(tool: Tool, points: Vec<[f32; 2]>, color: [u8; 4], stroke: f32) -> Self {
        Self {
            tool,
            points,
            color,
            stroke,
            text: String::new(),
        }
    }
}

/// Gaussian blur sigma (pixels) — uniform strength, like satty.
/// Translate every point by `(dx, dy)` — a shape move must preserve its
/// size, so each point shifts by the same delta (never overwrite them all
/// with one position).
pub fn translate(points: &mut [[f32; 2]], dx: f32, dy: f32) {
    for pt in points.iter_mut() {
        pt[0] += dx;
        pt[1] += dy;
    }
}

/// Gaussian blur sigma (pixels) — uniform strength, like satty.
pub const BLUR_SIGMA: f32 = 8.0;

/// Render the final image: apply every blur to the base pixels, then draw
/// every other shape on top. `font_bytes` is needed for `Text` shapes.
pub fn render(
    width: usize,
    height: usize,
    base: &[u8],
    shapes: &[Shape],
    font_bytes: Option<&[u8]>,
) -> Vec<u8> {
    let mut buf = base.to_vec();
    for s in shapes.iter().filter(|s| s.tool == Tool::Blur) {
        if let Some(r) = blur_rect(s) {
            gaussian_blur_rect(&mut buf, width, height, r, BLUR_SIGMA);
        }
    }
    for s in shapes.iter().filter(|s| s.tool != Tool::Blur) {
        draw_shape(&mut buf, width, height, s, font_bytes);
    }
    buf
}

/// Bounding rect of a `Rect`/`Blur` shape, clamped to the image.
pub fn blur_rect(s: &Shape) -> Option<(usize, usize, usize, usize)> {
    if s.points.len() < 2 {
        return None;
    }
    let x0 = s.points[0][0].min(s.points[1][0]);
    let y0 = s.points[0][1].min(s.points[1][1]);
    let x1 = s.points[0][0].max(s.points[1][0]);
    let y1 = s.points[0][1].max(s.points[1][1]);
    Some((
        x0.floor().max(0.0) as usize,
        y0.floor().max(0.0) as usize,
        x1.ceil() as usize,
        y1.ceil() as usize,
    ))
}

/// Separable Gaussian blur over the rect `[x0, x1) × [y0, y1)` of an RGBA
/// buffer (alpha untouched). Used both for saving and for the live preview
/// texture, so blur edits are undoable by re-running it from the base image.
pub fn gaussian_blur_rect(
    buf: &mut [u8],
    width: usize,
    height: usize,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    sigma: f32,
) {
    let x0 = x0.min(width);
    let y0 = y0.min(height);
    let x1 = x1.min(width);
    let y1 = y1.min(height);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let radius = (sigma * 3.0).ceil() as usize;
    if radius == 0 {
        return;
    }
    // Build the 1D kernel.
    let mut kernel = vec![0f32; radius * 2 + 1];
    let mut sum = 0.0f32;
    for (i, k) in kernel.iter_mut().enumerate() {
        let d = i as f32 - radius as f32;
        *k = (-(d * d) / (2.0 * sigma * sigma)).exp();
        sum += *k;
    }
    for k in kernel.iter_mut() {
        *k /= sum;
    }

    // Horizontal pass into a scratch copy (only the rect is touched).
    let rw = x1 - x0;
    let rh = y1 - y0;
    let mut scratch = vec![0u8; rw * rh * 4];
    for y in 0..rh {
        for x in 0..rw {
            let mut acc = [0.0f32; 3];
            for (k, &w) in kernel.iter().enumerate() {
                let sx = x as isize + k as isize - radius as isize;
                // Clamp at the rect border.
                let sx = sx.clamp(0, rw as isize - 1) as usize;
                let src = &buf[((y0 + y) * width + (x0 + sx)) * 4..][..3];
                for c in 0..3 {
                    acc[c] += src[c] as f32 * w;
                }
            }
            let dst = &mut scratch[(y * rw + x) * 4..][..4];
            for c in 0..3 {
                dst[c] = acc[c].round().clamp(0.0, 255.0) as u8;
            }
            dst[3] = buf[((y0 + y) * width + (x0 + x)) * 4 + 3];
        }
    }
    // Vertical pass back into the buffer.
    for y in 0..rh {
        for x in 0..rw {
            let mut acc = [0.0f32; 3];
            for (k, &w) in kernel.iter().enumerate() {
                let sy = y as isize + k as isize - radius as isize;
                let sy = sy.clamp(0, rh as isize - 1) as usize;
                let src = &scratch[(sy * rw + x) * 4..][..3];
                for c in 0..3 {
                    acc[c] += src[c] as f32 * w;
                }
            }
            let dst = &mut buf[((y0 + y) * width + (x0 + x)) * 4..][..3];
            for c in 0..3 {
                dst[c] = acc[c].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Shape rasterization
// ---------------------------------------------------------------------------

fn draw_shape(buf: &mut [u8], width: usize, height: usize, s: &Shape, font: Option<&[u8]>) {
    match s.tool {
        Tool::Rect => {
            if s.points.len() >= 2 {
                let pts = rect_corners(s.points[0], s.points[1]);
                stroke_polyline(buf, width, height, &pts, s.color, s.stroke, true);
            }
        }
        Tool::Ellipse => {
            if s.points.len() >= 2 {
                stroke_ellipse(buf, width, height, s.points[0], s.points[1], s.color, s.stroke);
            }
        }
        Tool::Line => {
            if s.points.len() >= 2 {
                stroke_polyline(buf, width, height, &s.points, s.color, s.stroke, false);
            }
        }
        Tool::Pencil => {
            if s.points.len() >= 2 {
                stroke_polyline(buf, width, height, &s.points, s.color, s.stroke, false);
            }
        }
        Tool::Arrow => {
            if s.points.len() >= 2 {
                draw_arrow(buf, width, height, s.points[0], s.points[1], s.color, s.stroke);
            }
        }
        Tool::Text => {
            if let (Some(anchor), Some(font)) = (s.points.first(), font) {
                draw_text(buf, width, height, *anchor, &s.text, s.color, s.stroke, font);
            }
        }
        Tool::Move => {}
        Tool::Blur => {}
    }
}

fn rect_corners(a: [f32; 2], b: [f32; 2]) -> Vec<[f32; 2]> {
    vec![a, [b[0], a[1]], b, [a[0], b[1]], a]
}

/// Source-over blend of `color` with coverage `a` into pixel `idx*4`.
fn blend(buf: &mut [u8], idx: usize, color: [u8; 4], a: f32) {
    if a <= 0.0 {
        return;
    }
    let a = a.min(1.0);
    let p = &mut buf[idx * 4..][..3];
    for c in 0..3 {
        p[c] = (color[c] as f32 * a + p[c] as f32 * (1.0 - a)).round() as u8;
    }
}

/// Anti-aliased stroke over a polyline. `closed` connects last→first.
fn stroke_polyline(
    buf: &mut [u8],
    width: usize,
    height: usize,
    pts: &[[f32; 2]],
    color: [u8; 4],
    stroke: f32,
    closed: bool,
) {
    let hw = stroke.max(0.5) / 2.0;
    let mut segs: Vec<([f32; 2], [f32; 2])> = pts.windows(2).map(|w| (w[0], w[1])).collect();
    if closed && pts.len() >= 2 {
        segs.push((*pts.last().unwrap(), pts[0]));
    }
    // Single point (e.g. a click with the pencil): stamp a dot.
    if segs.is_empty() {
        if let Some(&p) = pts.first() {
            stamp_disc(buf, width, height, p, hw, color);
        }
        return;
    }
    for &(a, b) in &segs {
        stroke_segment(buf, width, height, a, b, hw, color);
    }
}

/// Anti-aliased thick segment: per-pixel distance to the segment, coverage
/// ramped over one pixel at the edge.
fn stroke_segment(
    buf: &mut [u8],
    width: usize,
    height: usize,
    a: [f32; 2],
    b: [f32; 2],
    hw: f32,
    color: [u8; 4],
) {
    let (ax, ay) = (a[0], a[1]);
    let (bx, by) = (b[0], b[1]);
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;

    let pad = (hw + 1.5).ceil() as isize;
    let x0 = (((ax.min(bx) - hw) as f32).floor() as isize).max(0);
    let y0 = (((ay.min(by) - hw) as f32).floor() as isize).max(0);
    let x1 = (((ax.max(bx) + hw) as f32).ceil() as isize).min(width as isize - 1);
    let y1 = (((ay.max(by) + hw) as f32).ceil() as isize).min(height as isize - 1);
    let _ = pad;

    for py in y0..=y1 {
        for px in x0..=x1 {
            let (cx, cy) = (px as f32 + 0.5, py as f32 + 0.5);
            let d = if len2 > 0.0 {
                let t = (((cx - ax) * dx + (cy - ay) * dy) / len2).clamp(0.0, 1.0);
                let (qx, qy) = (ax + t * dx, ay + t * dy);
                ((cx - qx).powi(2) + (cy - qy).powi(2)).sqrt()
            } else {
                ((cx - ax).powi(2) + (cy - ay).powi(2)).sqrt()
            };
            let cov = (hw + 0.5 - d).clamp(0.0, 1.0);
            blend(buf, py as usize * width + px as usize, color, cov);
        }
    }
}

fn stamp_disc(buf: &mut [u8], width: usize, height: usize, p: [f32; 2], hw: f32, color: [u8; 4]) {
    stroke_segment(buf, width, height, p, [p[0] + 0.01, p[1]], hw, color);
}

/// Anti-aliased ellipse stroke through the bounding box corners.
fn stroke_ellipse(
    buf: &mut [u8],
    width: usize,
    height: usize,
    a: [f32; 2],
    b: [f32; 2],
    color: [u8; 4],
    stroke: f32,
) {
    let hw = stroke.max(0.5) / 2.0;
    let cx = (a[0] + b[0]) / 2.0;
    let cy = (a[1] + b[1]) / 2.0;
    let rx = ((b[0] - a[0]).abs() / 2.0).max(0.5);
    let ry = ((b[1] - a[1]).abs() / 2.0).max(0.5);

    let x0 = ((cx - rx - hw).floor() as isize).max(0);
    let y0 = ((cy - ry - hw).floor() as isize).max(0);
    let x1 = ((cx + rx + hw).ceil() as isize).min(width as isize - 1);
    let y1 = ((cy + ry + hw).ceil() as isize).min(height as isize - 1);

    for py in y0..=y1 {
        for px in x0..=x1 {
            let ux = (px as f32 + 0.5 - cx) / rx;
            let uy = (py as f32 + 0.5 - cy) / ry;
            let f = (ux * ux + uy * uy).sqrt();
            if f < 1e-6 {
                continue;
            }
            // Distance to the ellipse ≈ (f - 1) / |∇f|.
            let gx = ux / rx;
            let gy = uy / ry;
            let grad = (gx * gx + gy * gy).sqrt() / f;
            if grad < 1e-6 {
                continue;
            }
            let d = ((f - 1.0).abs()) / grad;
            let cov = (hw + 0.5 - d).clamp(0.0, 1.0);
            blend(buf, py as usize * width + px as usize, color, cov);
        }
    }
}

/// Line from `a` to `b` with a filled triangular head at `b`.
fn draw_arrow(
    buf: &mut [u8],
    width: usize,
    height: usize,
    a: [f32; 2],
    b: [f32; 2],
    color: [u8; 4],
    stroke: f32,
) {
    let hw = stroke.max(0.5) / 2.0;
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1.0 {
        stamp_disc(buf, width, height, a, hw, color);
        return;
    }
    let (ux, uy) = (dx / len, dy / len);
    let head_len = (stroke * 4.0).clamp(10.0, 60.0);
    let head_half = head_len * 0.5;
    // Shaft stops at the head base so the fill covers the joint.
    let base = [b[0] - ux * head_len * 0.6, b[1] - uy * head_len * 0.6];
    stroke_segment(buf, width, height, a, base, hw, color);

    let tip = b;
    let left = [base[0] - uy * head_half, base[1] + ux * head_half];
    let right = [base[0] + uy * head_half, base[1] - ux * head_half];
    fill_triangle(buf, width, height, tip, left, right, color);
}

/// Anti-aliased filled triangle via signed distance to its edges.
fn fill_triangle(
    buf: &mut [u8],
    width: usize,
    height: usize,
    a: [f32; 2],
    b: [f32; 2],
    c: [f32; 2],
    color: [u8; 4],
) {
    let (x0, y0, x1, y1) = tri_bbox(a, b, c);
    let x0 = (x0.floor() as isize).max(0) as usize;
    let y0 = (y0.floor() as isize).max(0) as usize;
    let x1 = (x1.ceil() as isize).min(width as isize - 1) as usize;
    let y1 = (y1.ceil() as isize).min(height as isize - 1) as usize;
    // Orient edges counter-clockwise so "inside" is consistently positive.
    let (a, b, c) = if sign(a, b, c) < 0.0 {
        (a, c, b)
    } else {
        (a, b, c)
    };
    for py in y0..=y1 {
        for px in x0..=x1 {
            let p = [px as f32 + 0.5, py as f32 + 0.5];
            let d = tri_distance(a, b, c, p);
            blend(buf, py * width + px, color, (d + 0.5).clamp(0.0, 1.0));
        }
    }
}

fn sign(a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> f32 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn tri_bbox(a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> (f32, f32, f32, f32) {
    (
        a[0].min(b[0]).min(c[0]),
        a[1].min(b[1]).min(c[1]),
        a[0].max(b[0]).max(c[0]),
        a[1].max(b[1]).max(c[1]),
    )
}

/// Positive inside the triangle: distance to the nearest edge (with the
/// edge normal pointing inward).
fn tri_distance(a: [f32; 2], b: [f32; 2], c: [f32; 2], p: [f32; 2]) -> f32 {
    let d1 = edge_distance(a, b, p);
    let d2 = edge_distance(b, c, p);
    let d3 = edge_distance(c, a, p);
    d1.min(d2).min(d3)
}

fn edge_distance(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len = (dx * dx + dy * dy).sqrt().max(1e-6);
    // Cross product with the edge direction; positive = left of a→b, which
    // is "inside" for a CCW-wound triangle.
    ((p[0] - a[0]) * dy - (p[1] - a[1]) * dx) / len
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

/// Rasterize `text` with `ab_glyph` at the anchor (top-left), blending glyph
/// coverage into the buffer. Font size scales with the stroke width so the
/// thickness slider grows and shrinks the text like satty.
fn draw_text(
    buf: &mut [u8],
    width: usize,
    height: usize,
    anchor: [f32; 2],
    text: &str,
    color: [u8; 4],
    stroke: f32,
    font_bytes: &[u8],
) {
    use ab_glyph::{Font, FontRef, Glyph, PxScale, ScaleFont, point};
    let Ok(font) = FontRef::try_from_slice(font_bytes) else {
        return;
    };
    let size = text_size(stroke);
    let scaled = font.as_scaled(PxScale::from(size));

    let mut x = anchor[0];
    let baseline = anchor[1] + size; // top-left anchor → baseline offset
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        let advance = scaled.h_advance(id);
        let glyph = Glyph {
            id,
            scale: PxScale::from(size),
            position: point(x + scaled.h_side_bearing(id), baseline),
        };
        if let Some(g) = font.outline_glyph(glyph) {
            g.draw(|gx, gy, coverage| {
                if coverage <= 0.0 || gx >= width as u32 || gy >= height as u32 {
                    return;
                }
                blend(buf, gy as usize * width + gx as usize, color, coverage.min(1.0));
            });
        }
        x += advance;
    }
}

/// Text pixel size for a given stroke width — shared by the live egui
/// preview and the saved raster so both stay in sync.
pub fn text_size(stroke: f32) -> f32 {
    (stroke * 5.0).clamp(12.0, 120.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(w: usize, h: usize) -> Vec<u8> {
        vec![0u8; w * h * 4]
    }

    #[test]
    fn translate_preserves_shape_size() {
        let mut pts = vec![[10.0, 10.0], [50.0, 40.0]];
        translate(&mut pts, 5.0, -3.0);
        assert_eq!(pts, vec![[15.0, 7.0], [55.0, 37.0]]);
        // Size unchanged.
        assert_eq!(pts[1][0] - pts[0][0], 40.0);
        assert_eq!(pts[1][1] - pts[0][1], 30.0);
    }

    #[test]
    fn line_rasterizer_covers_midline() {
        let mut buf = blank(20, 20);
        stroke_polyline(
            &mut buf,
            20,
            20,
            &[[2.0, 10.0], [18.0, 10.0]],
            [255, 0, 0, 255],
            3.0,
            false,
        );
        // Midline pixel is fully red.
        let p = &buf[(10 * 20 + 10) * 4..][..3];
        assert_eq!(p, &[255, 0, 0]);
        // Far away stays black.
        let p = &buf[(0 * 20 + 0) * 4..][..3];
        assert_eq!(p, &[0, 0, 0]);
    }

    #[test]
    fn blur_changes_pixels_but_not_outside() {
        let mut buf = blank(30, 30);
        // White square in the middle of black.
        for y in 12..18 {
            for x in 12..18 {
                let p = &mut buf[(y * 30 + x) * 4..][..3];
                p.copy_from_slice(&[255, 255, 255]);
            }
        }
        gaussian_blur_rect(&mut buf, 30, 30, (10, 10, 20, 20), BLUR_SIGMA);
        // The corner of the square is no longer pure white.
        let p = &buf[(12 * 30 + 12) * 4..][..3];
        assert!(p[0] < 255);
        // Outside the rect is untouched.
        let p = &buf[(2 * 30 + 2) * 4..][..3];
        assert_eq!(p, &[0, 0, 0]);
    }

    #[test]
    fn render_applies_blur_then_shapes() {
        let base = blank(40, 40);
        let shapes = vec![
            Shape::new(
                Tool::Blur,
                vec![[5.0, 5.0], [20.0, 20.0]],
                [0, 0, 0, 255],
                1.0,
            ),
            Shape::new(
                Tool::Line,
                vec![[2.0, 30.0], [38.0, 30.0]],
                [0, 255, 0, 255],
                3.0,
            ),
        ];
        let out = render(40, 40, &base, &shapes, None);
        // The green line made it through.
        let p = &out[(30 * 40 + 20) * 4..][..3];
        assert_eq!(p, &[0, 255, 0]);
    }

    #[test]
    fn arrow_head_is_filled() {
        let mut buf = blank(60, 60);
        draw_arrow(&mut buf, 60, 60, [5.0, 5.0], [50.0, 50.0], [255, 255, 255, 255], 3.0);
        // Somewhere inside the head triangle must be white.
        let mut found = false;
        for py in 40..55 {
            for px in 40..55 {
                let p = &buf[(py * 60 + px) * 4..][..3];
                if *p == [255, 255, 255] {
                    found = true;
                }
            }
        }
        assert!(found, "arrow head not filled");
    }
}