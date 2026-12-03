//! Conversion of any CPU frame into the semi-planar layouts GPU video
//! processors consume (NV12 for 8-bit pictures, P010 for deeper ones).
//!
//! Software decoders produce planar YUV in many variants (4:2:0, 4:2:2,
//! 4:4:4; 8, 10 or 12 bits). Rather than teaching every renderer every
//! layout, a renderer uploads one of two textures and this module does the
//! repacking. Chroma of 4:2:2 and 4:4:4 pictures is averaged down to 4:2:0,
//! which is what the display pipeline does anyway for most outputs; samples
//! deeper than 10 bits keep their extra precision in P010's low bits.

use crate::{PixelFormat, Plane, VideoFrame};

/// A frame repacked into one buffer: `size.1` luma rows of `pitch` bytes,
/// then `size.1 / 2` rows of interleaved Cb/Cr pairs of the same pitch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemiPlanar {
    /// [`PixelFormat::Nv12`] or [`PixelFormat::P010`].
    pub format: PixelFormat,
    /// Padded size in pixels (both even).
    pub size: (u32, u32),
    /// Bytes per row of both planes.
    pub pitch: usize,
    pub data: Vec<u8>,
}

/// Repacks a CPU frame for upload into an NV12 or P010 texture of `size`
/// (which must be even and at least the frame's size; extra columns and
/// rows repeat the last ones). 8-bit sources become NV12, deeper ones P010.
///
/// Errors for GPU frames, for odd or too small target sizes and for planes
/// smaller than the frame's declared size.
pub fn to_semi_planar(frame: &VideoFrame, size: (u32, u32)) -> Result<SemiPlanar, String> {
    let planes = frame
        .planes()
        .ok_or("GPU frame: download it to system memory first")?;
    let src = frame.format;
    let (w, h) = (frame.width as usize, frame.height as usize);
    let (tw, th) = (size.0 as usize, size.1 as usize);
    if w == 0 || h == 0 {
        return Err("empty frame".into());
    }
    if tw < w || th < h || tw % 2 != 0 || th % 2 != 0 {
        return Err(format!("bad target size {size:?} for a {w}x{h} frame"));
    }
    let format = if src.bit_depth() > 8 {
        PixelFormat::P010
    } else {
        PixelFormat::Nv12
    };
    let ob = format.bytes_per_sample();
    let pitch = tw * ob;
    let mut data = vec![0u8; pitch * th + pitch * (th / 2)];
    let (luma_out, chroma_out) = data.split_at_mut(pitch * th);

    let reader = Reader::new(src);
    let writer = Writer {
        format,
        depth: src.bit_depth(),
    };

    // Luma.
    let y_plane = planes.first().ok_or("missing luma plane")?;
    for (r, dst) in luma_out.chunks_exact_mut(pitch).enumerate() {
        let sr = r.min(h - 1);
        if src == format {
            // Same layout: a row copy.
            let row = reader.row(y_plane, sr, w * ob)?;
            dst[..w * ob].copy_from_slice(row);
        } else {
            for x in 0..w {
                writer.put(dst, x, reader.get(y_plane, sr, x)?);
            }
        }
        for x in w..tw {
            dst.copy_within((x - 1) * ob..x * ob, x * ob);
        }
    }

    // Chroma, on the 4:2:0 grid of the target.
    let (ocw, och) = (tw / 2, th / 2);
    let (scw, sch) = src.chroma_size(frame.width, frame.height);
    let (shx, shy) = src.chroma().shifts();
    for (cy, dst) in chroma_out.chunks_exact_mut(pitch).enumerate().take(och) {
        for cx in 0..ocw {
            // Source chroma samples covering luma rows 2cy..2cy+1 and
            // columns 2cx..2cx+1, clamped to the picture.
            let cols = ((2 * cx) >> shx).min(scw - 1)..=((2 * cx + 1) >> shx).min(scw - 1);
            let rows = ((2 * cy) >> shy).min(sch - 1)..=((2 * cy + 1) >> shy).min(sch - 1);
            let (mut cb, mut cr, mut n) = (0u32, 0u32, 0u32);
            for sr in rows {
                for sc in cols.clone() {
                    let (b, r) = reader.chroma(planes, sr, sc)?;
                    cb += b;
                    cr += r;
                    n += 1;
                }
            }
            // n >= 1: the ranges are never empty.
            writer.put(dst, 2 * cx, (cb + n / 2) / n);
            writer.put(dst, 2 * cx + 1, (cr + n / 2) / n);
        }
    }
    Ok(SemiPlanar {
        format,
        size,
        pitch,
        data,
    })
}

/// Reads sample values (in the source's own bit depth) from any format.
struct Reader {
    format: PixelFormat,
    bytes: usize,
}

impl Reader {
    fn new(format: PixelFormat) -> Self {
        Self {
            format,
            bytes: format.bytes_per_sample(),
        }
    }

    fn row<'a>(&self, plane: &'a Plane, row: usize, len: usize) -> Result<&'a [u8], String> {
        let start = row * plane.stride;
        plane
            .data
            .get(start..start + len)
            .ok_or_else(|| "plane smaller than the frame size".to_string())
    }

    /// Sample `index` of a row (for semi-planar chroma: Cb at 2i, Cr at 2i+1).
    fn get(&self, plane: &Plane, row: usize, index: usize) -> Result<u32, String> {
        let at = row * plane.stride + index * self.bytes;
        let bytes = plane
            .data
            .get(at..at + self.bytes)
            .ok_or("plane smaller than the frame size")?;
        Ok(match (self.bytes, self.format) {
            (1, _) => u32::from(bytes[0]),
            // P010 keeps its 10 bits at the top of the u16.
            (_, PixelFormat::P010) => u32::from(u16::from_le_bytes([bytes[0], bytes[1]])) >> 6,
            _ => u32::from(u16::from_le_bytes([bytes[0], bytes[1]])),
        })
    }

    /// (Cb, Cr) at chroma position (`row`, `col`).
    fn chroma(&self, planes: &[Plane], row: usize, col: usize) -> Result<(u32, u32), String> {
        let plane = |i: usize| planes.get(i).ok_or_else(|| format!("missing plane {i}"));
        if self.format.is_semi_planar() {
            let uv = plane(1)?;
            Ok((self.get(uv, row, 2 * col)?, self.get(uv, row, 2 * col + 1)?))
        } else {
            Ok((
                self.get(plane(1)?, row, col)?,
                self.get(plane(2)?, row, col)?,
            ))
        }
    }
}

/// Writes samples of a given source depth into an NV12 or P010 row.
struct Writer {
    format: PixelFormat,
    depth: u32,
}

impl Writer {
    fn put(&self, row: &mut [u8], index: usize, value: u32) {
        if self.format == PixelFormat::Nv12 {
            row[index] = value as u8;
        } else {
            // Top-align in 16 bits; P010 readers use the high 10 bits and
            // 12-bit sources keep their two extra bits below them.
            let v = (value << (16 - self.depth)) as u16;
            row[2 * index..2 * index + 2].copy_from_slice(&v.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FrameData;
    use engine_core::Rational;

    /// A `w` x `h` frame of `format` whose samples are given by `y(x, row)`,
    /// `cb(x, row)` and `cr(x, row)` (in the format's bit depth, chroma in
    /// chroma coordinates).
    fn frame(
        format: PixelFormat,
        w: u32,
        h: u32,
        y: impl Fn(usize, usize) -> u32,
        cb: impl Fn(usize, usize) -> u32,
        cr: impl Fn(usize, usize) -> u32,
    ) -> VideoFrame {
        let b = format.bytes_per_sample();
        let enc = |v: u32| -> Vec<u8> {
            match (b, format) {
                (1, _) => vec![v as u8],
                (_, PixelFormat::P010) => ((v << 6) as u16).to_le_bytes().to_vec(),
                _ => (v as u16).to_le_bytes().to_vec(),
            }
        };
        let (cw, ch) = format.chroma_size(w, h);
        let plane = |pw: usize, ph: usize, f: &dyn Fn(usize, usize) -> Vec<u8>| {
            let stride = pw * b + 3; // padding must be ignored
            let mut data = vec![0xAB; stride * ph];
            for r in 0..ph {
                for x in 0..pw {
                    let v = f(x, r);
                    let at = r * stride + x * v.len();
                    data[at..at + v.len()].copy_from_slice(&v);
                }
            }
            Plane { data, stride }
        };
        let luma = plane(w as usize, h as usize, &|x, r| enc(y(x, r)));
        let planes = if format.is_semi_planar() {
            let uv = {
                let stride = cw * 2 * b + 3;
                let mut data = vec![0xAB; stride * ch];
                for r in 0..ch {
                    for x in 0..cw {
                        let pair = [enc(cb(x, r)), enc(cr(x, r))].concat();
                        let at = r * stride + x * 2 * b;
                        data[at..at + pair.len()].copy_from_slice(&pair);
                    }
                }
                Plane { data, stride }
            };
            vec![luma, uv]
        } else {
            vec![
                luma,
                plane(cw, ch, &|x, r| enc(cb(x, r))),
                plane(cw, ch, &|x, r| enc(cr(x, r))),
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

    fn sample(p: &SemiPlanar, plane: usize, row: usize, index: usize) -> u32 {
        let base = if plane == 0 {
            0
        } else {
            p.pitch * p.size.1 as usize
        };
        let at = base + row * p.pitch;
        if p.format == PixelFormat::Nv12 {
            u32::from(p.data[at + index])
        } else {
            let i = at + 2 * index;
            u32::from(u16::from_le_bytes([p.data[i], p.data[i + 1]]))
        }
    }

    #[test]
    fn every_format_converts_flat_colours_exactly() {
        for format in PixelFormat::ALL {
            let d = format.bit_depth();
            let s = |v8: u32| v8 << (d - 8); // an 8-bit value in this depth
            let f = frame(format, 6, 4, |_, _| s(81), |_, _| s(90), |_, _| s(240));
            let out = to_semi_planar(&f, (6, 4)).unwrap_or_else(|e| panic!("{format}: {e}"));
            let expect = |v8: u32| match out.format {
                PixelFormat::Nv12 => v8,
                _ => v8 << 8,
            };
            assert_eq!(out.format.bit_depth() > 8, d > 8, "{format}");
            assert_eq!(sample(&out, 0, 3, 5), expect(81), "{format} luma");
            assert_eq!(sample(&out, 1, 1, 4), expect(90), "{format} cb");
            assert_eq!(sample(&out, 1, 1, 5), expect(240), "{format} cr");
        }
    }

    #[test]
    fn chroma_422_and_444_is_averaged_to_420() {
        // Cb rises by 10 per chroma row and 1 per chroma column.
        let cb = |x: usize, r: usize| (100 + 10 * r + x) as u32;
        for (format, expected) in [
            // 4:2:2: rows 0 and 1 averaged (100, 110 -> 105).
            (PixelFormat::Yuv422p, 105),
            // 4:4:4: 2x2 block (100, 101, 110, 111 -> 105.5 -> 106).
            (PixelFormat::Yuv444p, 106),
            (PixelFormat::Yuv420p, 100),
        ] {
            let f = frame(format, 4, 4, |_, _| 50, cb, |_, _| 128);
            let out = to_semi_planar(&f, (4, 4)).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(sample(&out, 1, 0, 0), expected, "{format}");
        }
    }

    #[test]
    fn deep_samples_are_top_aligned_in_p010() {
        let f = frame(
            PixelFormat::Yuv420p12,
            2,
            2,
            |_, _| 4095,
            |_, _| 2048,
            |_, _| 1,
        );
        let out = to_semi_planar(&f, (2, 2)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.format, PixelFormat::P010);
        assert_eq!(sample(&out, 0, 0, 0), 0xFFF0);
        assert_eq!(sample(&out, 1, 0, 0), 0x8000);
        assert_eq!(sample(&out, 1, 0, 1), 0x0010);
        // P010 in, P010 out: unchanged.
        let p = frame(PixelFormat::P010, 2, 2, |_, _| 1023, |_, _| 512, |_, _| 64);
        let out = to_semi_planar(&p, (2, 2)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(sample(&out, 0, 1, 1), 1023 << 6);
        assert_eq!(sample(&out, 1, 0, 1), 64 << 6);
    }

    #[test]
    fn odd_sizes_repeat_the_last_column_and_row() {
        let f = frame(
            PixelFormat::Yuv420p,
            3,
            3,
            |x, r| (10 * r + x) as u32,
            |_, _| 1,
            |_, _| 2,
        );
        let out = to_semi_planar(&f, (4, 4)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(sample(&out, 0, 0, 3), 2); // column 2 repeated
        assert_eq!(sample(&out, 0, 3, 0), 20); // row 2 repeated
        assert_eq!(sample(&out, 0, 3, 3), 22);
    }

    #[test]
    fn bad_input_is_an_error() {
        let f = frame(PixelFormat::Yuv420p, 4, 4, |_, _| 0, |_, _| 0, |_, _| 0);
        assert!(to_semi_planar(&f, (3, 4)).is_err());
        assert!(to_semi_planar(&f, (2, 4)).is_err());
        let mut short = f.clone();
        if let FrameData::Cpu(p) = &mut short.data {
            p[2].data.truncate(1);
        }
        assert!(to_semi_planar(&short, (4, 4)).is_err());
    }
}
