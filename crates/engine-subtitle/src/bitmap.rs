//! Bitmap subtitles: a picture with a palette, placed on the video.
//!
//! PGS (Blu-ray) and VobSub (DVD) store each subtitle as a run-length
//! encoded, palette-indexed picture. A feature film has a few thousand of
//! them; decoded to RGBA they would take hundreds of megabytes, so a
//! [`SubtitleImage`] keeps the compressed runs and its palette and expands
//! them only when asked ([`SubtitleImage::to_rgba`]), which a host does for
//! the few cues on screen.

use std::sync::Arc;

use crate::{Result, Rgba, SubtitleError};

/// A subtitle picture and where it goes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SubtitleImage {
    /// Top-left corner on the canvas, in canvas pixels.
    pub x: u32,
    pub y: u32,
    /// Size in canvas pixels.
    pub width: u32,
    pub height: u32,
    /// The picture size `x`, `y`, `width` and `height` refer to: the video
    /// size the subtitle was authored for (PGS composition size, VobSub
    /// `size:`). Scale by the shown picture's size over this.
    pub canvas: (u32, u32),
    pub(crate) pixels: Pixels,
}

/// The compressed pixels of an image.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Pixels {
    /// PGS run-length data of a whole object, the part shown, and the
    /// colours of all 256 indices.
    Pgs {
        rle: Arc<[u8]>,
        /// Size of the whole object.
        object: (u32, u32),
        /// The shown part of the object (left, top); its size is the
        /// image's size.
        crop: (u32, u32),
        palette: Arc<[Rgba; 256]>,
    },
    /// A DVD subpicture unit: 2-bit run-length data, interlaced, with the
    /// offsets of the top and bottom field, and the four colours.
    Dvd {
        spu: Arc<[u8]>,
        fields: [usize; 2],
        colors: [Rgba; 4],
    },
}

impl SubtitleImage {
    /// The image's rectangle as fractions of the canvas: left, top, width,
    /// height. Multiply by the shown picture's size to place it.
    pub fn rect(&self) -> [f32; 4] {
        let (cw, ch) = (self.canvas.0.max(1) as f32, self.canvas.1.max(1) as f32);
        [
            self.x as f32 / cw,
            self.y as f32 / ch,
            self.width as f32 / cw,
            self.height as f32 / ch,
        ]
    }

    /// Expands the image to `width * height` RGBA pixels, row by row, with
    /// straight (not premultiplied) alpha.
    ///
    /// Errors when the run-length data is truncated or overruns the image.
    pub fn to_rgba(&self) -> Result<Vec<u8>> {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut out = vec![0u8; w * h * 4];
        match &self.pixels {
            Pixels::Pgs {
                rle,
                object,
                crop,
                palette,
            } => {
                let (ow, oh) = (object.0 as usize, object.1 as usize);
                let indices = pgs_runs(rle, ow, oh)?;
                let (cx, cy) = (crop.0 as usize, crop.1 as usize);
                if cx + w > ow || cy + h > oh {
                    return Err(invalid("PGS crop outside the object"));
                }
                for (row, dst) in out.chunks_exact_mut(w * 4).enumerate() {
                    let src = &indices[(cy + row) * ow + cx..][..w];
                    for (px, &i) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                        let c = palette[usize::from(i)];
                        *px = [c.r, c.g, c.b, c.a];
                    }
                }
            }
            Pixels::Dvd {
                spu,
                fields,
                colors,
            } => {
                dvd_runs(spu, *fields, w, h, |x, y, v| {
                    let c = colors[usize::from(v)];
                    out[(y * w + x) * 4..][..4].copy_from_slice(&[c.r, c.g, c.b, c.a]);
                })?;
            }
        }
        Ok(out)
    }
}

pub(crate) fn invalid(m: &str) -> SubtitleError {
    SubtitleError::Invalid(m.to_owned())
}

/// Expands PGS run-length data (Blu-ray "HDMV" RLE) to `w * h` palette
/// indices. Every line ends with a `00 00` marker.
pub(crate) fn pgs_runs(rle: &[u8], w: usize, h: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; w * h];
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    let next = |i: &mut usize| -> Result<u8> {
        let b = *rle
            .get(*i)
            .ok_or_else(|| invalid("PGS image data ends early"))?;
        *i += 1;
        Ok(b)
    };
    while y < h {
        let b = next(&mut i)?;
        let (len, color) = if b != 0 {
            (1, b)
        } else {
            let f = next(&mut i)?;
            if f == 0 {
                // End of line.
                x = 0;
                y += 1;
                continue;
            }
            let len = if f & 0x40 != 0 {
                (usize::from(f & 0x3F) << 8) | usize::from(next(&mut i)?)
            } else {
                usize::from(f & 0x3F)
            };
            let color = if f & 0x80 != 0 { next(&mut i)? } else { 0 };
            (len, color)
        };
        if x + len > w {
            return Err(invalid("PGS run past the end of a line"));
        }
        out[y * w + x..y * w + x + len].fill(color);
        x += len;
    }
    Ok(out)
}

/// Expands the two fields of a DVD subpicture, calling `put(x, y, value)`
/// for every pixel with a 2-bit value. Rows alternate between the fields.
pub(crate) fn dvd_runs(
    spu: &[u8],
    fields: [usize; 2],
    w: usize,
    h: usize,
    mut put: impl FnMut(usize, usize, u8),
) -> Result<()> {
    for (field, &start) in fields.iter().enumerate() {
        let mut r = Nibbles {
            data: spu,
            at: start * 2,
        };
        let mut y = field;
        while y < h {
            let mut x = 0;
            while x < w {
                // 1 to 4 nibbles: the more leading zero bits, the longer
                // the run. Value = run << 2 | colour; run 0 fills the line.
                let mut v = u16::from(r.next()?);
                for limit in [0x4, 0x10, 0x40] {
                    if v >= limit {
                        break;
                    }
                    v = (v << 4) | u16::from(r.next()?);
                }
                let color = (v & 3) as u8;
                let run = usize::from(v >> 2);
                let run = if run == 0 { w - x } else { run.min(w - x) };
                for dx in 0..run {
                    put(x + dx, y, color);
                }
                x += run;
            }
            // Lines start on a byte boundary.
            r.at = r.at.next_multiple_of(2);
            y += 2;
        }
    }
    Ok(())
}

struct Nibbles<'a> {
    data: &'a [u8],
    /// Position in nibbles.
    at: usize,
}

impl Nibbles<'_> {
    fn next(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.at / 2)
            .ok_or_else(|| invalid("DVD subpicture data ends early"))?;
        let n = if self.at.is_multiple_of(2) {
            b >> 4
        } else {
            b & 0x0F
        };
        self.at += 1;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pgs_runs_every_code() {
        // Line 1: one pixel of 5, 3 transparent, 2 of 7 (long form), end.
        // Line 2: 6 transparent in the 14-bit length form, end.
        let rle = [5, 0, 3, 0, 0x82, 7, 0, 0, 0, 0x40, 6, 0, 0];
        let px = pgs_runs(&rle, 6, 2).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(px, [5, 0, 0, 0, 7, 7, 0, 0, 0, 0, 0, 0]);
        assert!(pgs_runs(&rle[..5], 6, 2).is_err());
        assert!(pgs_runs(&[0, 0x87, 1, 0, 0], 6, 1).is_err());
    }

    #[test]
    fn dvd_runs_interlace_fields() {
        // 4x2: top field row "1 1 2 2", bottom field "fill with 3".
        // Nibbles: run 2 colour 1 = 0b1001 = 9; run 2 colour 2 = 0xA; then
        // align. Bottom: 0x000 | 3 as four nibbles 0,0,0,3.
        let spu = [0x9A, 0x00, 0x03];
        let mut px = [9u8; 8];
        dvd_runs(&spu, [0, 1], 4, 2, |x, y, v| px[y * 4 + x] = v).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(px, [1, 1, 2, 2, 3, 3, 3, 3]);
        assert!(dvd_runs(&spu[..1], [0, 1], 4, 2, |_, _, _| {}).is_err());
    }
}
