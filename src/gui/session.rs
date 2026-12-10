//! Capture session: snapshot presets, output bookkeeping, window placement.

use super::*;

/// `None` without layer-shell or when nothing enters in time.
pub(crate) fn preset_snapshots() -> (
    Vec<Option<(RgbaShot, screenshot::OutputInfo)>>,
    Option<usize>,
) {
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

impl WlgifApp {
    /// Screenshot mode: capture the selected region in the background, then
    /// open the annotation editor with the result (satty-style flow).
    pub(crate) fn start_shot_capture(&mut self) {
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
    pub(crate) fn crop_snapshot_rect(&self, [x0, y0, x1, y1]: [usize; 4]) -> Option<ShotImage> {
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
}

/// Parameters for a single capture (+ convert) job.
pub(crate) struct CaptureJob {
    pub(crate) mode: Mode,
    pub(crate) region: Option<Region>,
    pub(crate) fps: u32,
    pub(crate) duration: f32,
    pub(crate) width: Option<u32>,
    pub(crate) optimize: bool,
    pub(crate) output: PathBuf,
    pub(crate) backend_name: Option<String>,
}

/// How the captured image maps to global screen coordinates.
#[derive(Clone, Copy)]
pub(crate) struct ShotInfo {
    /// Global logical origin of the captured output.
    pub(crate) origin_x: i32,
    pub(crate) origin_y: i32,
    /// Logical size of the captured output (per axis).
    pub(crate) out_w: f32,
    pub(crate) out_h: f32,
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
pub(crate) fn open_capture(
    frame: &eframe::Frame,
) -> Result<(screenshot::Capture, usize, RgbaShot)> {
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
pub(crate) fn shot_info_from(
    cap: &screenshot::Captured,
    info: &screenshot::OutputInfo,
) -> ShotInfo {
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
pub(crate) struct RgbaShot {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) rgba: Vec<u8>,
    pub(crate) info: ShotInfo,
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
pub(crate) fn fit_image_rect(area: Rect, iw: f32, ih: f32) -> (Rect, f32) {
    let s = (area.width() / iw.max(1.0))
        .min(area.height() / ih.max(1.0))
        .max(0.001);
    let dest = Rect::from_center_size(area.center(), Vec2::new(iw * s, ih * s));
    (dest, s)
}

/// Selection rect in snapshot pixels: the exact inverse of the contain-fit
/// display transform, so the crop always equals the drawn box. Shared by
/// `finish_selection` and the tests so the two cannot drift.
pub(crate) fn snapshot_crop_rect(drag: Rect, window: Rect, iw: f32, ih: f32) -> [usize; 4] {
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
pub(crate) fn move_window_to_output(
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
        if (phys_w - msize.width as f64).abs() <= 2.0 && (phys_h - msize.height as f64).abs() <= 2.0
        {
            s += 10.0;
        }
        let (ox, oy) = (
            info.x as f64 * info.scale as f64,
            info.y as f64 * info.scale as f64,
        );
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

/// Decode PNG bytes into a flat RGBA buffer: (width, height, pixels).
///
/// egui ships no image decoders, so `Image::from_bytes` fails with "no image
/// loaders are installed". We decode with the `image` crate and hand egui raw
/// pixels via [`ColorImage`], which needs no loader.
pub(crate) fn decode_png_rgba(bytes: Vec<u8>) -> Result<(usize, usize, Vec<u8>)> {
    let img = image::load_from_memory(&bytes).context("failed to decode screenshot PNG")?;
    let rgba = img.to_rgba8();
    Ok((
        rgba.width() as usize,
        rgba.height() as usize,
        rgba.as_raw().to_vec(),
    ))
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
                Pos2::new(
                    fit.min.x + fit.width() * 0.1,
                    fit.min.y + fit.height() * 0.1,
                ),
                Pos2::new(
                    fit.min.x + fit.width() * 0.5,
                    fit.min.y + fit.height() * 0.4,
                ),
            );
            let crop = snapshot_crop_rect(drag, window, snap.0, snap.1);
            assert!(
                crop[2] > crop[0] && crop[3] > crop[1],
                "{win:?} {snap:?} {crop:?}"
            );
            // Back through the display transform.
            let back = Rect::from_min_max(
                Pos2::new(
                    fit.min.x + crop[0] as f32 * s,
                    fit.min.y + crop[1] as f32 * s,
                ),
                Pos2::new(
                    fit.min.x + crop[2] as f32 * s,
                    fit.min.y + crop[3] as f32 * s,
                ),
            );
            assert!(
                (back.left() - drag.left()).abs() < 1.0,
                "{win:?} {snap:?} {back:?}"
            );
            assert!(
                (back.top() - drag.top()).abs() < 1.0,
                "{win:?} {snap:?} {back:?}"
            );
            assert!(
                (back.right() - drag.right()).abs() < 1.5,
                "{win:?} {snap:?} {back:?}"
            );
            assert!(
                (back.bottom() - drag.bottom()).abs() < 1.5,
                "{win:?} {snap:?} {back:?}"
            );
        }
    }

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
                    info.name,
                    cap.width,
                    cap.height,
                    info.width,
                    info.height
                );
            }
        }
    }
}
