//! Pixel format conversion for captured frames.

use wayland_client::protocol::wl_shm::Format;

/// A captured frame: 4 bytes per pixel (BGRA/ARGB/BGRX), top-down rows.
#[derive(Debug)]
pub struct Captured {
    /// Pixel format as reported by the compositor.
    pub format: Format,
    pub width: u32,
    pub height: u32,
    /// `width * height` pixels, row-major.
    pub pixels: Vec<u8>,
}


///
/// Fails (instead of panicking) for formats this converter doesn't handle,
/// e.g. the 24-bit `Xb24`/`Xa24` some compositors offer; callers report the
/// error instead of capturing.
pub fn to_rgba8(cap: &Captured) -> Result<Vec<u8>, String> {
    let src = &cap.pixels;
    let mut out = vec![0u8; src.len()];
    let (chunks, rest) = src.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(format!(
            "capture format {:?} is not 4 bytes per pixel",
            cap.format
        ));
    }
    for (i, s) in chunks.iter().enumerate() {
        let o = i * 4;
        match cap.format {
            // BGRA(x) → RGBA
            Format::Bgra8888 | Format::Bgrx8888 | Format::Xrgb8888 => {
                out[o] = s[2];
                out[o + 1] = s[1];
                out[o + 2] = s[0];
                out[o + 3] = s[3];
            }
            // ARGB → RGBA
            Format::Argb8888 => {
                out[o] = s[1];
                out[o + 1] = s[2];
                out[o + 2] = s[3];
                out[o + 3] = s[0];
            }
            // ABGR → RGBA
            Format::Abgr8888 => {
                out[o] = s[3];
                out[o + 1] = s[2];
                out[o + 2] = s[1];
                out[o + 3] = s[0];
            }
            _ => return Err(format!("unsupported capture format: {:?}", cap.format)),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_rgba() {
        let cap = Captured {
            format: Format::Bgra8888,
            width: 2,
            height: 1,
            pixels: vec![1, 2, 3, 255, 4, 5, 6, 255],
        };
        assert_eq!(to_rgba8(&cap).unwrap(), vec![3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn xrgb_to_rgba() {
        let cap = Captured {
            format: Format::Xrgb8888,
            width: 1,
            height: 1,
            pixels: vec![1, 2, 3, 255],
        };
        assert_eq!(to_rgba8(&cap).unwrap(), vec![3, 2, 1, 255]);
    }

    #[test]
    fn argb_to_rgba() {
        let cap = Captured {
            format: Format::Argb8888,
            width: 1,
            height: 1,
            pixels: vec![255, 1, 2, 3],
        };
        assert_eq!(to_rgba8(&cap).unwrap(), vec![1, 2, 3, 255]);
    }

    #[test]
    fn unsupported_format_is_an_error() {
        // 24-bit format: 3 bytes per pixel, not convertible here.
        let cap = Captured {
            format: Format::Rgb888,
            width: 1,
            height: 1,
            pixels: vec![1, 2, 3],
        };
        assert!(to_rgba8(&cap).is_err());
    }
}
