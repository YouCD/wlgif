//! CPU shape rasterization: the software rasterizer behind [`super::render`].
//!
//! Live editing is drawn with the egui painter (fast, GPU); saving runs the
//! same geometry through this rasterizer so the exported PNG matches the
//! on-screen preview.

use super::{Shape, Tool};

// ---------------------------------------------------------------------------
// Shape rasterization
// ---------------------------------------------------------------------------

pub(crate) fn draw_shape(
    buf: &mut [u8],
    width: usize,
    height: usize,
    s: &Shape,
    font: Option<&[u8]>,
) {
    match s.tool {
        Tool::Rect => {
            if s.points.len() >= 2 {
                let pts = rect_corners(s.points[0], s.points[1]);
                stroke_polyline(buf, width, height, &pts, s.color, s.stroke, true);
            }
        }
        Tool::Ellipse => {
            if s.points.len() >= 2 {
                stroke_ellipse(
                    buf,
                    width,
                    height,
                    s.points[0],
                    s.points[1],
                    s.color,
                    s.stroke,
                );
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
                draw_arrow(
                    buf,
                    width,
                    height,
                    s.points[0],
                    s.points[1],
                    s.color,
                    s.stroke,
                );
            }
        }
        Tool::Text => {
            if let (Some(anchor), Some(font)) = (s.points.first(), font) {
                draw_text(
                    buf, width, height, *anchor, &s.text, s.color, s.stroke, font,
                );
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
pub(crate) fn stroke_polyline(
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
pub(crate) fn draw_arrow(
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
                blend(
                    buf,
                    gy as usize * width + gx as usize,
                    color,
                    coverage.min(1.0),
                );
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
