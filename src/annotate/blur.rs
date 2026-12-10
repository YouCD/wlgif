//! Separable Gaussian blur over image rects.
//!
//! Used both for saving and for the live preview texture, so blur edits are
//! undoable by re-running the blur from the base image.

use super::Shape;

/// Gaussian blur sigma (pixels) — uniform strength, like satty.
pub const BLUR_SIGMA: f32 = 8.0;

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
