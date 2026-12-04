//! Conversion of any CPU frame into the semi-planar layouts GPU video
//! processors consume (NV12 for 8-bit pictures, P010 for deeper ones).
//!
//! Software decoders produce planar YUV in many variants (4:2:0, 4:2:2,
//! 4:4:4; 8, 10 or 12 bits). Rather than teaching every renderer every
//! layout, a renderer uploads one of two textures and this module does the
//! repacking. Chroma of 4:2:2 and 4:4:4 pictures is averaged down to 4:2:0,
//! which is what the display pipeline does anyway for most outputs; samples
//! deeper than 10 bits keep their extra precision in P010's low bits.
//!
//! This runs once per displayed frame of software-decoded video, so it is
//! written row by row over slices (no per-sample bounds checks or error
//! paths: the planes are validated up front) and large pictures are split
//! into bands of rows packed on several threads. A 4K 10-bit 4:2:0 frame
//! takes a few milliseconds.

use crate::{PixelFormat, Plane, VideoFrame};

/// Pictures with at least this many pixels are packed on several threads.
const PARALLEL_PIXELS: usize = 1280 * 720;
/// At most this many threads per picture.
const MAX_THREADS: usize = 8;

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
    let (w, h) = (frame.width as usize, frame.height as usize);
    let (tw, th) = (size.0 as usize, size.1 as usize);
    if w == 0 || h == 0 {
        return Err("empty frame".into());
    }
    if tw < w || th < h || tw % 2 != 0 || th % 2 != 0 {
        return Err(format!("bad target size {size:?} for a {w}x{h} frame"));
    }
    let src = Source::new(frame, planes)?;
    let format = if src.depth > 8 {
        PixelFormat::P010
    } else {
        PixelFormat::Nv12
    };
    let out = Target {
        p010: format == PixelFormat::P010,
        depth: src.depth,
        width: tw,
        pitch: tw * format.bytes_per_sample(),
    };
    let pitch = out.pitch;
    let mut data = vec![0u8; pitch * th + pitch * (th / 2)];
    let (luma, chroma) = data.split_at_mut(pitch * th);

    let threads = if tw * th >= PARALLEL_PIXELS {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_THREADS))
    } else {
        1
    };
    // Bands of chroma rows, each with the two luma rows per chroma row.
    let band = (th / 2).div_ceil(threads).max(1);
    if threads <= 1 {
        pack(&src, &out, luma, chroma, 0);
    } else {
        std::thread::scope(|s| {
            let bands = luma
                .chunks_mut(2 * band * pitch)
                .zip(chroma.chunks_mut(band * pitch));
            for (i, (l, c)) in bands.enumerate() {
                let (src, out) = (&src, &out);
                s.spawn(move || pack(src, out, l, c, i * band));
            }
        });
    }
    Ok(SemiPlanar {
        format,
        size,
        pitch,
        data,
    })
}

/// The output layout.
struct Target {
    p010: bool,
    /// Bit depth of the source samples (P010 output top-aligns them).
    depth: u32,
    /// Padded width in pixels.
    width: usize,
    pitch: usize,
}

impl Target {
    /// Writes `value` (in the source depth) as sample `index` of `row`.
    #[inline]
    fn put(&self, row: &mut [u8], index: usize, value: u32) {
        if self.p010 {
            // Top-align in 16 bits; P010 readers use the high 10 bits and
            // 12-bit sources keep their two extra bits below them.
            let v = (value << (16 - self.depth)) as u16;
            row[2 * index..2 * index + 2].copy_from_slice(&v.to_le_bytes());
        } else {
            row[index] = value as u8;
        }
    }
}

/// The source picture, with every plane checked to hold the visible rows.
struct Source<'a> {
    format: PixelFormat,
    depth: u32,
    /// Bytes per sample.
    bytes: usize,
    width: usize,
    height: usize,
    luma: &'a Plane,
    /// One interleaved Cb/Cr plane, or separate Cb and Cr planes.
    cb: &'a Plane,
    cr: Option<&'a Plane>,
    /// Chroma size in samples (pairs for semi-planar sources).
    chroma: (usize, usize),
    shifts: (u32, u32),
}

impl<'a> Source<'a> {
    fn new(frame: &VideoFrame, planes: &'a [Plane]) -> Result<Self, String> {
        let format = frame.format;
        let need = |i: usize| planes.get(i).ok_or_else(|| format!("missing plane {i}"));
        let (luma, cb) = (need(0)?, need(1)?);
        let cr = if format.is_semi_planar() {
            None
        } else {
            Some(need(2)?)
        };
        let sizes = format.plane_sizes(frame.width, frame.height);
        let all = [Some(luma), Some(cb), cr];
        for (plane, (row_bytes, rows)) in all.into_iter().flatten().zip(sizes) {
            let fits = rows == 0
                || plane
                    .stride
                    .checked_mul(rows - 1)
                    .and_then(|n| n.checked_add(row_bytes))
                    .is_some_and(|end| end <= plane.data.len());
            if !fits {
                return Err("plane smaller than the frame size".into());
            }
        }
        Ok(Self {
            format,
            depth: format.bit_depth(),
            bytes: format.bytes_per_sample(),
            width: frame.width as usize,
            height: frame.height as usize,
            luma,
            cb,
            cr,
            chroma: format.chroma_size(frame.width, frame.height),
            shifts: format.chroma().shifts(),
        })
    }

    /// The visible bytes of `row` of `plane`, `samples` samples long.
    #[inline]
    fn row(&self, plane: &'a Plane, row: usize, samples: usize) -> &'a [u8] {
        let start = row * plane.stride;
        &plane.data[start..start + samples * self.bytes]
    }

    /// Reads chroma row `row` into `cb` and `cr` (source depth).
    fn chroma_row(&self, row: usize, cb: &mut [u16], cr: &mut [u16]) {
        let n = self.chroma.0;
        match self.cr {
            Some(cr_plane) => {
                self.decode(self.row(self.cb, row, n), cb);
                self.decode(self.row(cr_plane, row, n), cr);
            }
            None => {
                let pairs = self.row(self.cb, row, 2 * n);
                let step = 2 * self.bytes;
                for ((b, r), px) in cb
                    .iter_mut()
                    .zip(cr.iter_mut())
                    .zip(pairs.chunks_exact(step))
                {
                    let (lo, hi) = px.split_at(self.bytes);
                    *b = self.sample(lo);
                    *r = self.sample(hi);
                }
            }
        }
    }

    /// Samples of a row into `out`.
    #[inline]
    fn decode(&self, row: &[u8], out: &mut [u16]) {
        if self.bytes == 1 {
            for (o, &b) in out.iter_mut().zip(row) {
                *o = u16::from(b);
            }
        } else {
            let shift = if self.format == PixelFormat::P010 {
                6
            } else {
                0
            };
            for (o, b) in out.iter_mut().zip(row.as_chunks::<2>().0) {
                *o = u16::from_le_bytes(*b) >> shift;
            }
        }
    }

    #[inline]
    fn sample(&self, bytes: &[u8]) -> u16 {
        match bytes {
            [b] => u16::from(*b),
            // P010 keeps its 10 bits at the top of the u16.
            [lo, hi] if self.format == PixelFormat::P010 => u16::from_le_bytes([*lo, *hi]) >> 6,
            [lo, hi] => u16::from_le_bytes([*lo, *hi]),
            _ => 0,
        }
    }
}

/// Packs chroma rows `first..` (as many as `chroma` holds) and their luma
/// rows into the output bands `luma` and `chroma`.
fn pack(src: &Source<'_>, out: &Target, luma: &mut [u8], chroma: &mut [u8], first: usize) {
    let (w, h) = (src.width, src.height);
    let ob = if out.p010 { 2 } else { 1 };
    // Luma: a copy when the layout matches, else a shift per sample.
    for (i, dst) in luma.chunks_exact_mut(out.pitch).enumerate() {
        let row = src.row(src.luma, (2 * first + i).min(h - 1), w);
        if src.bytes == ob && (src.bytes == 1 || src.format == PixelFormat::P010) {
            dst[..w * ob].copy_from_slice(row);
        } else {
            let shift = 16 - src.depth;
            for (o, s) in dst
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(row.as_chunks::<2>().0)
            {
                *o = (u16::from_le_bytes(*s) << shift).to_le_bytes();
            }
        }
        for x in w..out.width {
            dst.copy_within((x - 1) * ob..x * ob, x * ob);
        }
    }

    // Chroma, on the 4:2:0 grid of the target: each output sample averages
    // the source samples covering its 2x2 luma block (clamped to the picture).
    let (scw, sch) = src.chroma;
    let (shx, shy) = src.shifts;
    let ocw = out.width / 2;
    let (mut cb, mut cr) = (vec![0u16; scw], vec![0u16; scw]);
    let (mut acc_cb, mut acc_cr) = (vec![0u32; ocw], vec![0u32; ocw]);
    for (i, dst) in chroma.chunks_exact_mut(out.pitch).enumerate() {
        let cy = first + i;
        let r0 = ((2 * cy) >> shy).min(sch - 1);
        let r1 = ((2 * cy + 1) >> shy).min(sch - 1);
        acc_cb.fill(0);
        acc_cr.fill(0);
        for sr in if r0 == r1 { r0..=r0 } else { r0..=r1 } {
            src.chroma_row(sr, &mut cb, &mut cr);
            add_columns(&cb, &mut acc_cb, shx);
            add_columns(&cr, &mut acc_cr, shx);
        }
        let row_shift = u32::from(r0 != r1);
        for cx in 0..ocw {
            // Samples summed: rows times columns, each 1 or 2.
            let two_cols = shx == 0 && 2 * cx + 1 < scw;
            let shift = row_shift + u32::from(two_cols);
            let round = (1 << shift) >> 1;
            out.put(dst, 2 * cx, (acc_cb[cx] + round) >> shift);
            out.put(dst, 2 * cx + 1, (acc_cr[cx] + round) >> shift);
        }
    }
}

/// Adds the source samples covering each output chroma column: one sample
/// for horizontally subsampled sources (`shx == 1`), a pair for 4:4:4.
/// Columns past the source edge repeat the last sample.
#[inline]
fn add_columns(samples: &[u16], acc: &mut [u32], shx: u32) {
    let last = samples.len() - 1;
    if shx == 1 {
        for (cx, a) in acc.iter_mut().enumerate() {
            *a += u32::from(samples[cx.min(last)]);
        }
    } else {
        for (cx, a) in acc.iter_mut().enumerate() {
            let (c0, c1) = ((2 * cx).min(last), (2 * cx + 1).min(last));
            *a += u32::from(samples[c0]);
            if c1 != c0 {
                *a += u32::from(samples[c1]);
            }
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
            color: Default::default(),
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

    /// The straightforward definition: every output sample computed on its own.
    fn reference(
        f: &VideoFrame,
        size: (u32, u32),
        out: &SemiPlanar,
    ) -> Vec<(usize, usize, usize, u32)> {
        let planes = f.planes().unwrap_or_default();
        let fmt = f.format;
        let (w, h) = (f.width as usize, f.height as usize);
        let b = fmt.bytes_per_sample();
        let get = |p: usize, r: usize, i: usize| -> u32 {
            let at = r * planes[p].stride + i * b;
            let d = &planes[p].data;
            match (b, fmt) {
                (1, _) => u32::from(d[at]),
                (_, PixelFormat::P010) => u32::from(u16::from_le_bytes([d[at], d[at + 1]])) >> 6,
                _ => u32::from(u16::from_le_bytes([d[at], d[at + 1]])),
            }
        };
        let enc = |v: u32| match out.format {
            PixelFormat::Nv12 => v,
            _ => u32::from((v << (16 - fmt.bit_depth())) as u16),
        };
        let (scw, sch) = fmt.chroma_size(f.width, f.height);
        let (shx, shy) = fmt.chroma().shifts();
        let mut expect = Vec::new();
        for r in 0..size.1 as usize {
            for x in 0..size.0 as usize {
                expect.push((0, r, x, enc(get(0, r.min(h - 1), x.min(w - 1)))));
            }
        }
        for cy in 0..size.1 as usize / 2 {
            for cx in 0..size.0 as usize / 2 {
                let (mut cb, mut cr, mut n) = (0, 0, 0);
                for sr in ((2 * cy) >> shy).min(sch - 1)..=((2 * cy + 1) >> shy).min(sch - 1) {
                    for sc in ((2 * cx) >> shx).min(scw - 1)..=((2 * cx + 1) >> shx).min(scw - 1) {
                        if fmt.is_semi_planar() {
                            cb += get(1, sr, 2 * sc);
                            cr += get(1, sr, 2 * sc + 1);
                        } else {
                            cb += get(1, sr, sc);
                            cr += get(2, sr, sc);
                        }
                        n += 1;
                    }
                }
                expect.push((1, cy, 2 * cx, enc((cb + n / 2) / n)));
                expect.push((1, cy, 2 * cx + 1, enc((cr + n / 2) / n)));
            }
        }
        expect
    }

    #[test]
    fn large_frames_match_the_reference_in_every_format() {
        // Odd size above the threading threshold, padded on both axes.
        let (w, h) = (1283, 723);
        let size = (1288, 726);
        for format in PixelFormat::ALL {
            let max = (1u32 << format.bit_depth()) - 1;
            let noise = |seed: usize| {
                move |x: usize, r: usize| {
                    ((x.wrapping_mul(2_654_435_761) ^ r.wrapping_mul(40_503) ^ seed) as u32 >> 3)
                        & max
                }
            };
            let f = frame(format, w, h, noise(1), noise(2), noise(3));
            let out = to_semi_planar(&f, size).unwrap_or_else(|e| panic!("{format}: {e}"));
            for (plane, row, index, v) in reference(&f, size, &out) {
                assert_eq!(
                    sample(&out, plane, row, index),
                    v,
                    "{format} plane {plane} row {row} sample {index}"
                );
            }
        }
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
