//! satty-style annotation model and a CPU rasterizer.
//!
//! Live editing is drawn with the egui painter (fast, GPU); saving runs the
//! same geometry through this software rasterizer so the exported PNG matches
//! the on-screen preview. Blur is baked into the pixel buffer with a
//! separable Gaussian blur.

mod blur;
mod raster;

pub use blur::{BLUR_SIGMA, blur_rect, gaussian_blur_rect};
use raster::draw_shape;
pub use raster::text_size;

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

/// Translate every point by `(dx, dy)` — a shape move must preserve its
/// size, so each point shifts by the same delta (never overwrite them all
/// with one position).
pub fn translate(points: &mut [[f32; 2]], dx: f32, dy: f32) {
    for pt in points.iter_mut() {
        pt[0] += dx;
        pt[1] += dy;
    }
}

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

#[cfg(test)]
mod tests {
    use super::raster::{draw_arrow, stroke_polyline};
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
        draw_arrow(
            &mut buf,
            60,
            60,
            [5.0, 5.0],
            [50.0, 50.0],
            [255, 255, 255, 255],
            3.0,
        );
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
