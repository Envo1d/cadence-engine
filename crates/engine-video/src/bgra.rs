//! Portable YCbCr to BGRA conversion on the CPU.
//!
//! This is the fallback for hosts that need RGB pixels in memory (for
//! example a UI toolkit that draws images) when no GPU converter is
//! available. It samples the nearest source pixel, so downscaling aliases;
//! the GPU path (the platform video processor) filters properly.

use crate::{PixelFormat, VideoFrame};

/// YCbCr to RGB conversion matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMatrix {
    /// ITU-R BT.601, standard-definition video.
    Bt601,
    /// ITU-R BT.709, HD video.
    Bt709,
}

impl ColorMatrix {
    /// The conventional matrix for a picture of this size when the stream
    /// does not say: BT.709 from 720 lines (or 1280 columns) up, BT.601
    /// below. This is the rule players and TVs have used since HD.
    pub fn guess(width: u32, height: u32) -> Self {
        if height >= 720 || width >= 1280 {
            Self::Bt709
        } else {
            Self::Bt601
        }
    }

    pub fn for_frame(frame: &VideoFrame) -> Self {
        Self::guess(frame.width, frame.height)
    }

    /// (Cr to R, Cb to G, Cr to G, Cb to B) coefficients for studio-range
    /// input, already scaled by 255/224.
    fn coefficients(self) -> (f32, f32, f32, f32) {
        match self {
            Self::Bt601 => (1.596, 0.392, 0.813, 2.017),
            Self::Bt709 => (1.793, 0.213, 0.533, 2.112),
        }
    }
}

/// Converts a CPU frame to `width` x `height` BGRA pixels (rows of
/// `width * 4` bytes, alpha 255), scaling with nearest-neighbour sampling.
/// Input is studio range (16-235), output full range.
///
/// Errors for GPU frames (download them first) and for planes smaller than
/// the frame size.
pub fn to_bgra(frame: &VideoFrame, width: u32, height: u32) -> Result<Vec<u8>, String> {
    let planes = frame
        .planes()
        .ok_or("GPU frame: download it to system memory first")?;
    let (sw, sh) = (frame.width as usize, frame.height as usize);
    let (dw, dh) = (width as usize, height as usize);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return Err("empty frame or output size".into());
    }
    let need = |i: usize| planes.get(i).ok_or_else(|| format!("missing plane {i}"));
    let (y_plane, p1) = (need(0)?, need(1)?);
    let p2 = if frame.format == PixelFormat::Yuv420p {
        Some(need(2)?)
    } else {
        None
    };
    let b = frame.format.bytes_per_sample();
    // High byte of a little-endian 16-bit sample, or the byte itself.
    let hi = b - 1;
    let sample = |plane: &crate::Plane, row: usize, col: usize| -> Result<u8, String> {
        plane
            .data
            .get(row * plane.stride + col * b + hi)
            .copied()
            .ok_or_else(|| "plane smaller than the frame size".to_string())
    };
    let (cr_r, cb_g, cr_g, cb_b) = ColorMatrix::for_frame(frame).coefficients();

    let mut out = vec![0u8; dw * dh * 4];
    for (oy, row) in out.chunks_exact_mut(dw * 4).enumerate() {
        // Sample at pixel centres.
        let sy = ((oy * 2 + 1) * sh / (dh * 2)).min(sh - 1);
        let cy = sy / 2;
        for (ox, px) in row.chunks_exact_mut(4).enumerate() {
            let sx = ((ox * 2 + 1) * sw / (dw * 2)).min(sw - 1);
            let cx = sx / 2;
            let y = sample(y_plane, sy, sx)?;
            let (cb, cr) = match p2 {
                Some(v) => (sample(p1, cy, cx)?, sample(v, cy, cx)?),
                None => (sample(p1, cy, cx * 2)?, sample(p1, cy, cx * 2 + 1)?),
            };
            let l = 1.164 * (f32::from(y) - 16.0);
            let u = f32::from(cb) - 128.0;
            let v = f32::from(cr) - 128.0;
            let to8 = |x: f32| x.round().clamp(0.0, 255.0) as u8;
            px[0] = to8(l + cb_b * u);
            px[1] = to8(l - cb_g * u - cr_g * v);
            px[2] = to8(l + cr_r * v);
            px[3] = 255;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameData, Plane};
    use engine_core::Rational;

    fn flat(format: PixelFormat, w: u32, h: u32, y: u8, cb: u8, cr: u8) -> VideoFrame {
        let (wu, hu) = (w as usize, h as usize);
        let (cw, ch) = (wu.div_ceil(2), hu.div_ceil(2));
        let planes = match format {
            PixelFormat::Nv12 => vec![
                Plane {
                    data: vec![y; wu * hu],
                    stride: wu,
                },
                Plane {
                    data: [cb, cr].repeat(cw * ch),
                    stride: cw * 2,
                },
            ],
            PixelFormat::P010 => vec![
                Plane {
                    data: [0, y].repeat(wu * hu),
                    stride: wu * 2,
                },
                Plane {
                    data: [0, cb, 0, cr].repeat(cw * ch),
                    stride: cw * 4,
                },
            ],
            PixelFormat::Yuv420p => vec![
                Plane {
                    data: vec![y; wu * hu],
                    stride: wu,
                },
                Plane {
                    data: vec![cb; cw * ch],
                    stride: cw,
                },
                Plane {
                    data: vec![cr; cw * ch],
                    stride: cw,
                },
            ],
        };
        VideoFrame {
            pts: Some(0),
            time_base: Rational::NANOSECOND,
            width: w,
            height: h,
            format,
            data: FrameData::Cpu(planes),
        }
    }

    fn near(px: &[u8], bgr: (u8, u8, u8)) -> bool {
        px[0].abs_diff(bgr.0) <= 2 && px[1].abs_diff(bgr.1) <= 2 && px[2].abs_diff(bgr.2) <= 2
    }

    #[test]
    fn studio_range_and_bt601_red_in_every_format() {
        for format in [PixelFormat::Nv12, PixelFormat::P010, PixelFormat::Yuv420p] {
            let white = to_bgra(&flat(format, 6, 4, 235, 128, 128), 3, 2);
            assert!(
                white
                    .as_ref()
                    .is_ok_and(|p| p.len() == 24 && near(p, (255, 255, 255)))
            );
            let black = to_bgra(&flat(format, 6, 4, 16, 128, 128), 6, 4);
            assert!(
                black
                    .as_ref()
                    .is_ok_and(|p| near(&p[20..], (0, 0, 0)) && p[23] == 255)
            );
            let red = to_bgra(&flat(format, 6, 4, 81, 90, 240), 2, 2);
            assert!(
                red.as_ref()
                    .is_ok_and(|p| p[2] > 250 && p[1] < 5 && p[0] < 5),
                "{format:?} {red:?}"
            );
        }
    }

    #[test]
    fn bt709_for_hd_sizes() {
        // BT.709 red is Y 63, Cb 102, Cr 240.
        let red = to_bgra(&flat(PixelFormat::Nv12, 1280, 720, 63, 102, 240), 4, 4);
        assert!(
            red.as_ref()
                .is_ok_and(|p| p[2] > 250 && p[1] < 5 && p[0] < 5),
            "{red:?}"
        );
    }

    #[test]
    fn errors_instead_of_panics() {
        let mut f = flat(PixelFormat::Nv12, 4, 4, 16, 128, 128);
        assert!(to_bgra(&f, 0, 4).is_err());
        if let FrameData::Cpu(p) = &mut f.data {
            p[1].data.truncate(2);
        }
        assert!(to_bgra(&f, 4, 4).is_err());
    }
}
