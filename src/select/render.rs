//! Mask rendering for the selection overlay (pure pixel math).

use super::{Out, Sel};

// Dimming mask colors, premultiplied ARGB: dim outside, transparent hole
/// inside the selection, white border and crosshair.
const DIM: [u8; 4] = [10, 10, 12, 120];
const HOLE: [u8; 4] = [0, 0, 0, 0];
const LINE: [u8; 4] = [255, 255, 255, 220];
const BORDER: [u8; 4] = [255, 255, 255, 255];

/// Render one output's mask buffer (premultiplied ARGB8888).
pub(super) fn render(out: &Out, sel: Option<Sel>, cursor: Option<(f64, f64)>, buf: &mut Vec<u8>) {
    let scale = out.scale.max(1) as f64;
    let w = out.mode_w as usize;
    let h = out.mode_h as usize;
    buf.clear();
    buf.resize(w * h * 4, 0);
    // The hole in buffer (physical) coordinates, clipped to this output.
    let hole = sel.map(|(gx, gy, gw, gh)| {
        let x0 = ((gx - out.log_x as f64) * scale).floor().max(0.0) as usize;
        let y0 = ((gy - out.log_y as f64) * scale).floor().max(0.0) as usize;
        let x1 = ((gx + gw - out.log_x as f64) * scale).ceil().min(w as f64) as usize;
        let y1 = ((gy + gh - out.log_y as f64) * scale).ceil().min(h as f64) as usize;
        (x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
    });
    for y in 0..h {
        for x in 0..w {
            let px = &mut buf[(y * w + x) * 4..][..4];
            let inside =
                hole.is_some_and(|(x0, y0, x1, y1)| x0 <= x && x < x1 && y0 <= y && y < y1);
            px.copy_from_slice(if inside { &HOLE } else { &DIM });
        }
    }
    let put = |buf: &mut Vec<u8>, x: usize, y: usize, c: [u8; 4]| {
        if x < w && y < h {
            buf[(y * w + x) * 4..][..4].copy_from_slice(&c);
        }
    };
    // 2px border around the hole.
    if let Some((x0, y0, x1, y1)) = hole {
        for t in 0..2 {
            for x in x0.saturating_sub(t)..(x1 + t).min(w) {
                if y0 >= t {
                    put(buf, x, y0 - t, BORDER);
                }
                put(buf, x, (y1 + t - 1).min(h - 1), BORDER);
            }
            for y in y0.saturating_sub(t)..(y1 + t).min(h) {
                if x0 >= t {
                    put(buf, x0 - t, y, BORDER);
                }
                put(buf, (x1 + t - 1).min(w - 1), y, BORDER);
            }
        }
    }
    // Crosshair through the cursor.
    if let Some((cx, cy)) = cursor {
        let lx = ((cx - out.log_x as f64) * scale) as isize;
        let ly = ((cy - out.log_y as f64) * scale) as isize;
        if lx >= 0 && ly >= 0 && (lx as usize) < w && (ly as usize) < h {
            for x in 0..w {
                put(buf, x, ly as usize, LINE);
            }
            for y in 0..h {
                put(buf, lx as usize, y, LINE);
            }
        }
    }
}
