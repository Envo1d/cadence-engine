//! Portable YCbCr to BGRA conversion on the CPU.
//!
//! This is the fallback for hosts that need RGB pixels in memory (for
//! example a UI toolkit that draws images) when no GPU converter is
//! available. It samples the nearest source pixel, so downscaling aliases;
//! the GPU path (the platform video processor) filters properly.

use crate::{PixelFormat, Rotation, VideoFrame};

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
    let format = frame.format;
    let need = |i: usize| planes.get(i).ok_or_else(|| format!("missing plane {i}"));
    let (y_plane, p1) = (need(0)?, need(1)?);
    let p2 = if format.is_semi_planar() {
        None
    } else {
        Some(need(2)?)
    };
    let b = format.bytes_per_sample();
    // Reduce to 8 bits: P010 keeps its value in the high bits (the high
    // byte is enough); planar 10/12-bit keeps it in the low bits.
    let shift = if b == 1 || format == PixelFormat::P010 {
        0
    } else {
        format.bit_depth() - 8
    };
    let sample = |plane: &crate::Plane, row: usize, col: usize| -> Result<u8, String> {
        let at = row * plane.stride + col * b;
        let bytes = plane
            .data
            .get(at..at + b)
            .ok_or_else(|| "plane smaller than the frame size".to_string())?;
        Ok(match (b, shift) {
            (1, _) => bytes[0],
            (_, 0) => bytes[1],
            _ => (u16::from_le_bytes([bytes[0], bytes[1]]) >> shift).min(255) as u8,
        })
    };
    let (shx, shy) = format.chroma().shifts();
    let (cr_r, cb_g, cr_g, cb_b) = ColorMatrix::for_frame(frame).coefficients();

    let mut out = vec![0u8; dw * dh * 4];
    for (oy, row) in out.chunks_exact_mut(dw * 4).enumerate() {
        // Sample at pixel centres.
        let sy = ((oy * 2 + 1) * sh / (dh * 2)).min(sh - 1);
        let cy = sy >> shy;
        for (ox, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let sx = ((ox * 2 + 1) * sw / (dw * 2)).min(sw - 1);
            let cx = sx >> shx;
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

/// Turns `width` x `height` BGRA pixels (rows of `width * 4` bytes) by
/// `rotation`. The result is `rotation.apply((width, height))` pixels.
/// Errors if `data` is not exactly that many pixels.
pub fn rotate_bgra(
    data: Vec<u8>,
    width: u32,
    height: u32,
    rotation: Rotation,
) -> Result<Vec<u8>, String> {
    let (w, h) = (width as usize, height as usize);
    if w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(data.len()) {
        return Err(format!(
            "{} bytes are not {width}x{height} BGRA pixels",
            data.len()
        ));
    }
    if rotation == Rotation::None {
        return Ok(data);
    }
    let (src, _) = data.as_chunks::<4>();
    let mut out = vec![0u8; data.len()];
    let (dst, _) = out.as_chunks_mut::<4>();
    // Source pixel (x, y) lands at (x', y') in a picture `h` wide for a
    // quarter turn, `w` wide for a half turn.
    let target = |x: usize, y: usize| match rotation {
        Rotation::Cw90 => x * h + (h - 1 - y),
        Rotation::Cw270 => (w - 1 - x) * h + y,
        _ => (h - 1 - y) * w + (w - 1 - x),
    };
    for (y, row) in src.chunks_exact(w).enumerate() {
        for (x, px) in row.iter().enumerate() {
            dst[target(x, y)] = *px;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameData, Plane};
    use engine_core::Rational;

    #[test]
    fn rotation_moves_corners() {
        // 3x2 pixels numbered 0..6 in the blue byte.
        let data: Vec<u8> = (0..6u8).flat_map(|i| [i, 0, 0, 255]).collect();
        let blue = |d: Vec<u8>| -> Vec<u8> { d.as_chunks::<4>().0.iter().map(|p| p[0]).collect() };
        let turn = |r| rotate_bgra(data.clone(), 3, 2, r).map(blue);
        // 0 1 2      3 0      5 4 3      2 5
        // 3 4 5  ->  4 1  ;   2 1 0  ;   1 4
        //            5 2                 0 3
        assert_eq!(turn(Rotation::None), Ok(vec![0, 1, 2, 3, 4, 5]));
        assert_eq!(turn(Rotation::Cw90), Ok(vec![3, 0, 4, 1, 5, 2]));
        assert_eq!(turn(Rotation::Cw180), Ok(vec![5, 4, 3, 2, 1, 0]));
        assert_eq!(turn(Rotation::Cw270), Ok(vec![2, 5, 1, 4, 0, 3]));
        assert!(rotate_bgra(vec![0; 20], 3, 2, Rotation::Cw90).is_err());
    }

    /// A flat frame of 8-bit studio values `y`, `cb`, `cr`, stored in the
    /// format's own depth and layout (with row padding).
    fn flat(format: PixelFormat, w: u32, h: u32, y: u8, cb: u8, cr: u8) -> VideoFrame {
        let b = format.bytes_per_sample();
        let enc = |v8: u8| -> Vec<u8> {
            let v = u16::from(v8);
            match (b, format) {
                (1, _) => vec![v8],
                (_, PixelFormat::P010) => (v << 8).to_le_bytes().to_vec(),
                _ => (v << (format.bit_depth() - 8)).to_le_bytes().to_vec(),
            }
        };
        let plane = |samples: usize, rows: usize, unit: Vec<u8>| {
            let stride = samples * b + 2;
            let mut row = unit.repeat(samples * b / unit.len());
            row.extend([0xEE, 0xEE]);
            Plane {
                data: row.repeat(rows),
                stride,
            }
        };
        let (cw, ch) = format.chroma_size(w, h);
        let (wu, hu) = (w as usize, h as usize);
        let planes = if format.is_semi_planar() {
            vec![
                plane(wu, hu, enc(y)),
                plane(cw * 2, ch, [enc(cb), enc(cr)].concat()),
            ]
        } else {
            vec![
                plane(wu, hu, enc(y)),
                plane(cw, ch, enc(cb)),
                plane(cw, ch, enc(cr)),
            ]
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
        for format in PixelFormat::ALL {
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
