//! Recording: start/convert jobs, progress status panel, preview decoding.

use super::*;

impl WlgifApp {
    /// Decode a PNG into a single preview frame.
    pub(crate) fn decode_png_preview(bytes: &[u8]) -> Option<PreviewFrames> {
        let (w, h, rgba) = decode_png_rgba(bytes.to_vec()).ok()?;
        Some((vec![(w as u32, h as u32, rgba)], vec![f32::MAX]))
    }

    /// Decode a GIF into raw RGBA frames with their delays (seconds), for the
    /// in-app preview. Returns `None` if the file is not a decodable GIF.
    pub(crate) fn decode_gif_preview(bytes: &[u8]) -> Option<PreviewFrames> {
        use image::AnimationDecoder;
        let decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes)).ok()?;
        let frames = decoder.into_frames().collect_frames().ok()?;
        if frames.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(frames.len());
        let mut delays = Vec::with_capacity(frames.len());
        for frame in frames {
            let (num, den) = frame.delay().numer_denom_ms();
            // A delay of 0 is undefined per the GIF spec; 100 ms is the
            // conventional default most decoders use.
            let ms = if num == 0 {
                10.0
            } else {
                num as f32 / den.max(1) as f32
            };
            delays.push(ms / 1000.0);
            let buf = frame.buffer();
            out.push((buf.width(), buf.height(), buf.as_raw().clone()));
        }
        Some((out, delays))
    }

    pub(crate) fn show_status(&self, ui: &mut egui::Ui) {
        let job = self.job.lock().unwrap();
        match job.phase {
            Phase::Idle => {}
            Phase::Recording => {
                let elapsed = job.started.elapsed().as_secs_f64();
                let progress = if job.duration > 0.0 {
                    (elapsed / job.duration).min(1.0)
                } else {
                    0.5
                };
                let text = if job.duration > 0.0 {
                    format!("录制中 · {:.1}s / {:.0}s", elapsed, job.duration)
                } else {
                    format!("录制中 · {:.1}s", elapsed)
                };
                let mut bar = egui::ProgressBar::new(progress as f32).text(text);
                if job.duration == 0.0 {
                    bar = bar.animate(true);
                }
                ui.add(bar);
            }
            Phase::Converting => {
                let mut bar = egui::ProgressBar::new((job.progress).clamp(0.0, 1.0) as f32)
                    .text("转换为 GIF…");
                // No frame count available (ffprobe failed): fall back to an
                // indeterminate animated bar.
                if job.progress <= 0.0 {
                    bar = bar.animate(true);
                }
                ui.add(bar);
            }
            Phase::Done => {
                ui.label(
                    RichText::new(format!("✓ {}", job.message))
                        .color(Color32::from_rgb(120, 220, 120)),
                );
            }
            Phase::Error => {
                ui.label(
                    RichText::new(format!("✗ {}", job.message))
                        .color(Color32::from_rgb(255, 90, 90)),
                );
            }
        }
    }

    pub(crate) fn start_recording(&mut self) {
        // Screenshot mode goes through the capture → annotation-editor flow.
        if self.mode == Mode::Shot {
            self.start_shot_capture();
            return;
        }
        // A still-unedited output is a generated default: refresh it so each
        // capture lands in its own timestamped file.
        if !self.output_edited {
            self.output = crate::config::default_output(self.mode.ext())
                .to_string_lossy()
                .into_owned();
        }
        let output = PathBuf::from(self.output.trim());
        let want_ext = self.mode.ext();
        if output.extension().and_then(|e| e.to_str()) != Some(want_ext) {
            *self.job.lock().unwrap() = JobState {
                phase: Phase::Error,
                started: Instant::now(),
                duration: 0.0,
                progress: 0.0,
                message: format!("输出文件必须是 .{}", want_ext),
                output: None,
            };
            return;
        }

        let region = self.region;
        let mode = self.mode;
        let fps = self.fps.round() as u32;
        let duration = self.duration as f32;
        let width = if self.width > 0.5 {
            Some(self.width as u32)
        } else {
            None
        };
        let optimize = self.optimize;
        let backend_name = if self.backend == "auto" {
            None
        } else {
            Some(self.backend.clone())
        };

        self.stop.store(false, Ordering::SeqCst);
        self.notice = None;
        self.preview_frames.clear();
        self.preview_delays.clear();
        self.preview_idx = 0;
        self.preview_shown_at = f64::NEG_INFINITY;
        self.preview_tex = None;
        self.preview_tex_idx = 0;
        *self.job.lock().unwrap() = JobState {
            phase: Phase::Recording,
            started: Instant::now(),
            duration: self.duration,
            progress: 0.0,
            message: String::new(),
            output: None,
        };

        let params = CaptureJob {
            mode,
            region,
            fps,
            duration,
            width,
            optimize,
            output: output.clone(),
            backend_name,
        };

        let job = Arc::clone(&self.job);
        let stop = Arc::clone(&self.stop);
        std::thread::spawn(move || {
            let result = record_and_convert(&params, &stop, &job);
            let state = match result {
                Ok(()) => JobState {
                    phase: Phase::Done,
                    started: Instant::now(),
                    duration: 0.0,
                    progress: 0.0,
                    message: format!("已保存 {}", params.output.display()),
                    output: Some(params.output),
                },
                Err(e) => JobState {
                    phase: Phase::Error,
                    started: Instant::now(),
                    duration: 0.0,
                    progress: 0.0,
                    message: e.to_string(),
                    output: None,
                },
            };
            *job.lock().unwrap() = state;
        });
    }
}

/// Run a capture job in a background thread.
pub(crate) fn record_and_convert(
    params: &CaptureJob,
    stop: &Arc<AtomicBool>,
    job: &Arc<Mutex<JobState>>,
) -> Result<()> {
    crate::config::ensure_output_parent(&params.output).with_context(|| {
        format!(
            "failed to create output directory for {}",
            params.output.display()
        )
    })?;

    let backend = match &params.backend_name {
        Some(name) => backend::by_name(name)?,
        None => backend::detect()?,
    };
    if let Err(err) = backend.is_available() {
        anyhow::bail!("后端 '{}' 不可用: {}", backend.name(), err);
    }

    let temp = tempfile::TempDir::new().context("failed to create temp directory")?;
    let video = temp.path().join("capture.mp4");

    let config = RecordConfig {
        fps: params.fps,
        duration: params.duration,
        quiet: true,
        stop: Some(Arc::clone(stop)),
    };
    backend.record(params.region.as_ref(), &video, &config)?;

    if fs::metadata(&video).map(|m| m.len()).unwrap_or(0) == 0 {
        return Err(Error::EmptyRecording.into());
    }

    if params.mode == Mode::Video {
        // The capture is planar-RGB H.264 (exact pixels for the palette
        // pass); the saved file is re-encoded to yuv420p so players accept it.
        converter::to_h264_video(&video, &params.output, true).context("failed to save video")?;
        return Ok(());
    }

    {
        let mut j = job.lock().unwrap();
        j.phase = Phase::Converting;
    }
    converter::to_gif(
        &video,
        &params.output,
        params.fps,
        params.width,
        params.optimize,
        true,
        Some(&mut |p| {
            let mut j = job.lock().unwrap();
            j.progress = p;
        }),
    )?;
    Ok(())
}

/// Wait until the selection overlay is no longer on screen before capturing.

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a small 3-frame animated GIF in memory (red/green/blue).
    fn make_gif() -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut buf);
            enc.set_repeat(image::codecs::gif::Repeat::Infinite)
                .unwrap();
            for (i, c) in [[255u8, 0, 0], [0, 255, 0], [0, 0, 255]]
                .into_iter()
                .enumerate()
            {
                let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([c[0], c[1], c[2], 255]));
                let delay = image::Delay::from_numer_denom_ms(50 + i as u32 * 10, 1);
                enc.encode_frame(image::Frame::from_parts(img, 0, 0, delay))
                    .unwrap();
            }
        }
        buf
    }

    #[test]
    fn decode_gif_preview_decodes_frames_and_delays() {
        let (frames, delays) = WlgifApp::decode_gif_preview(&make_gif()).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!((frames[0].0, frames[0].1), (4, 3));
        assert_eq!(frames[0].2.len(), 4 * 3 * 4);
        // Frame 0 is opaque red.
        assert_eq!(&frames[0].2[0..4], [255, 0, 0, 255]);
        // Frame 2 is opaque blue.
        assert_eq!(&frames[2].2[0..4], [0, 0, 255, 255]);
        // Delays: 50 ms, 60 ms, 70 ms.
        assert!((delays[0] - 0.05).abs() < 1e-6);
        assert!((delays[2] - 0.07).abs() < 1e-6);
    }

    #[test]
    fn decode_gif_preview_rejects_non_gif() {
        assert!(WlgifApp::decode_gif_preview(b"definitely not a gif").is_none());
    }

    #[test]
    fn decode_png_preview_decodes_single_frame() {
        use image::ImageEncoder;
        let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 255]));
        let mut buf = Vec::new();
        image::codecs::png::PngEncoder::new(&mut buf)
            .write_image(img.as_raw(), 4, 3, image::ColorType::Rgba8.into())
            .unwrap();
        let (frames, _delays) = WlgifApp::decode_png_preview(&buf).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].0, frames[0].1), (4, 3));
        assert_eq!(&frames[0].2[0..4], [10, 20, 30, 255]);
    }
}
