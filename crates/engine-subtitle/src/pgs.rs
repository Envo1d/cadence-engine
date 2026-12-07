//! PGS, the Blu-ray subtitle format ("HDMV Presentation Graphics Stream",
//! Matroska `S_HDMV/PGS`, `.sup` files).
//!
//! A subtitle is a *display set*: segments that define palettes (PDS) and
//! run-length coded objects (ODS), and a composition (PCS) that places up
//! to two objects on the screen with one palette. Palettes and objects
//! persist for an *epoch*, so a later display set can show the same object
//! again with a new palette (a fade) or clear the screen by composing no
//! objects. A display set has a start time only: what it shows stays until
//! the next one.

use std::sync::Arc;
use std::time::Duration;

use crate::bitmap::{Pixels, SubtitleImage, invalid};
use crate::{Cue, Placement, Result, Rgba, Text};

const PDS: u8 = 0x14;
const ODS: u8 = 0x15;
const PCS: u8 = 0x16;
const END: u8 = 0x80;

/// One object as stored: its size and the run-length data, possibly
/// still being assembled from several ODS segments.
#[derive(Debug, Default)]
struct Object {
    width: u32,
    height: u32,
    rle: Vec<u8>,
    /// Length the first segment announced (without the size fields).
    expected: usize,
}

/// A placed object of a composition.
#[derive(Debug, Clone, Copy)]
struct Placed {
    object: u16,
    x: u32,
    y: u32,
    /// Shown part of the object: left, top, width, height.
    crop: Option<[u32; 4]>,
}

#[derive(Debug, Default)]
pub(crate) struct Pgs {
    canvas: (u32, u32),
    /// Raw Y, Cr, Cb, A per index, by palette id.
    palettes: Vec<(u8, [[u8; 4]; 256])>,
    objects: Vec<(u16, Object)>,
    /// Segments of a display set still waiting for its END segment, and
    /// their time.
    partial: Vec<u8>,
    partial_start: Duration,
}

impl Pgs {
    /// Takes the segments of one packet. Muxers store a whole display set
    /// per packet (mkvmerge) or one segment per packet (FFmpeg); either
    /// way the display set is decoded once its END segment arrives, and
    /// `Some` cues come back. A display set left without END is decoded
    /// when a packet of another time arrives.
    pub(crate) fn push(&mut self, data: &[u8], start: Duration) -> Result<Option<Vec<Cue>>> {
        let mut done = None;
        if !self.partial.is_empty() && start != self.partial_start {
            let set = std::mem::take(&mut self.partial);
            done = Some(self.display_set(&set, self.partial_start)?);
        }
        if self.partial.is_empty() {
            self.partial_start = start;
        }
        self.partial.extend_from_slice(data);
        if ends_with_end_segment(&self.partial) {
            let set = std::mem::take(&mut self.partial);
            let mut cues = self.display_set(&set, start)?;
            if let Some(mut earlier) = done.take() {
                earlier.append(&mut cues);
                cues = earlier;
            }
            done = Some(cues);
        }
        Ok(done)
    }

    /// Drops a half-received display set (the demuxer jumped).
    pub(crate) fn reset(&mut self) {
        self.partial.clear();
    }

    /// Decodes one display set (the segments of a Matroska block, or of one
    /// `.sup` group) shown from `start`. The cues end at `Duration::MAX`:
    /// the next display set decides when they go away.
    pub(crate) fn display_set(&mut self, data: &[u8], start: Duration) -> Result<Vec<Cue>> {
        let mut composition: Option<(u8, Vec<Placed>)> = None;
        let mut at = 0;
        while at + 3 <= data.len() {
            let kind = data[at];
            let len = usize::from(u16::from_be_bytes([data[at + 1], data[at + 2]]));
            let body = data
                .get(at + 3..at + 3 + len)
                .ok_or_else(|| invalid("PGS segment longer than its packet"))?;
            at += 3 + len;
            match kind {
                PCS => composition = Some(self.composition(body)?),
                PDS => self.palette(body)?,
                ODS => self.object(body)?,
                END => break,
                // Window definitions: the composition places objects itself.
                _ => {}
            }
        }
        let Some((palette, placed)) = composition else {
            return Ok(Vec::new());
        };
        let colors = Arc::new(self.colors(palette));
        let mut cues = Vec::new();
        for p in placed {
            let Some((_, o)) = self.objects.iter().find(|(id, _)| *id == p.object) else {
                continue;
            };
            if o.width == 0 || o.height == 0 || o.rle.len() < o.expected {
                continue;
            }
            let [cx, cy, w, h] = p.crop.unwrap_or([0, 0, o.width, o.height]);
            let (w, h) = (
                w.min(o.width.saturating_sub(cx)),
                h.min(o.height.saturating_sub(cy)),
            );
            if w == 0 || h == 0 {
                continue;
            }
            let image = SubtitleImage {
                x: p.x,
                y: p.y,
                width: w,
                height: h,
                canvas: self.canvas,
                pixels: Pixels::Pgs {
                    rle: o.rle.as_slice().into(),
                    object: (o.width, o.height),
                    crop: (cx, cy),
                    palette: colors.clone(),
                },
            };
            cues.push(image_cue(start, Duration::MAX, image));
        }
        Ok(cues)
    }

    /// Presentation composition: the canvas, the palette and the objects to
    /// show. An epoch start forgets earlier palettes and objects.
    fn composition(&mut self, b: &[u8]) -> Result<(u8, Vec<Placed>)> {
        if b.len() < 11 {
            return Err(invalid("PGS composition segment too short"));
        }
        let be16 = |i: usize| u32::from(u16::from_be_bytes([b[i], b[i + 1]]));
        self.canvas = (be16(0), be16(2));
        let state = b[7];
        if state & 0x80 != 0 {
            self.palettes.clear();
            self.objects.clear();
        }
        let palette = b[9];
        let count = usize::from(b[10]);
        let mut placed = Vec::with_capacity(count);
        let mut at = 11;
        for _ in 0..count {
            let e = b
                .get(at..at + 8)
                .ok_or_else(|| invalid("PGS composition object truncated"))?;
            let flags = e[3];
            let mut p = Placed {
                object: u16::from_be_bytes([e[0], e[1]]),
                x: u32::from(u16::from_be_bytes([e[4], e[5]])),
                y: u32::from(u16::from_be_bytes([e[6], e[7]])),
                crop: None,
            };
            at += 8;
            if flags & 0x80 != 0 {
                let c = b
                    .get(at..at + 8)
                    .ok_or_else(|| invalid("PGS crop rectangle truncated"))?;
                let v = |i: usize| u32::from(u16::from_be_bytes([c[i], c[i + 1]]));
                p.crop = Some([v(0), v(2), v(4), v(6)]);
                at += 8;
            }
            placed.push(p);
        }
        Ok((palette, placed))
    }

    /// Palette definition: entries replace those of the same index.
    fn palette(&mut self, b: &[u8]) -> Result<()> {
        let (&id, entries) = b
            .split_first()
            .ok_or_else(|| invalid("PGS palette segment empty"))?;
        let entries = entries.get(1..).unwrap_or_default();
        let slot = match self.palettes.iter().position(|(p, _)| *p == id) {
            Some(i) => i,
            None => {
                self.palettes.push((id, [[16, 128, 128, 0]; 256]));
                self.palettes.len() - 1
            }
        };
        for e in entries.as_chunks::<5>().0 {
            self.palettes[slot].1[usize::from(e[0])] = [e[1], e[2], e[3], e[4]];
        }
        Ok(())
    }

    /// Object definition, possibly split over several segments.
    fn object(&mut self, b: &[u8]) -> Result<()> {
        if b.len() < 4 {
            return Err(invalid("PGS object segment too short"));
        }
        let id = u16::from_be_bytes([b[0], b[1]]);
        let first = b[3] & 0x80 != 0;
        let slot = match self.objects.iter().position(|(o, _)| *o == id) {
            Some(i) => i,
            None => {
                self.objects.push((id, Object::default()));
                self.objects.len() - 1
            }
        };
        let o = &mut self.objects[slot].1;
        if first {
            let h = b
                .get(4..11)
                .ok_or_else(|| invalid("PGS object header truncated"))?;
            let length = (usize::from(h[0]) << 16) | (usize::from(h[1]) << 8) | usize::from(h[2]);
            *o = Object {
                width: u32::from(u16::from_be_bytes([h[3], h[4]])),
                height: u32::from(u16::from_be_bytes([h[5], h[6]])),
                rle: b[11..].to_vec(),
                // The length counts the 4 bytes of width and height.
                expected: length.saturating_sub(4),
            };
        } else {
            o.rle.extend_from_slice(&b[4..]);
        }
        Ok(())
    }

    /// The RGBA colours of palette `id` (all transparent if undefined).
    /// HD canvases use BT.709, SD ones BT.601, as players do.
    fn colors(&self, id: u8) -> [Rgba; 256] {
        let mut out = [Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 0,
        }; 256];
        let Some((_, p)) = self.palettes.iter().find(|(p, _)| *p == id) else {
            return out;
        };
        let hd = self.canvas.1 > 576;
        for (c, &[y, cr, cb, a]) in out.iter_mut().zip(p) {
            *c = ycbcr_to_rgba(y, cb, cr, a, hd);
        }
        out
    }
}

/// Whether the last segment of `data` is an END segment.
fn ends_with_end_segment(data: &[u8]) -> bool {
    let mut at = 0;
    let mut last = None;
    while at + 3 <= data.len() {
        last = Some(data[at]);
        at += 3 + usize::from(u16::from_be_bytes([data[at + 1], data[at + 2]]));
    }
    at == data.len() && last == Some(END)
}

/// Studio-range Y'CbCr to sRGB with BT.709 (`hd`) or BT.601 weights.
pub(crate) fn ycbcr_to_rgba(y: u8, cb: u8, cr: u8, a: u8, hd: bool) -> Rgba {
    let (kr, kb) = if hd { (0.2126, 0.0722) } else { (0.299, 0.114) };
    let l = (f32::from(y) - 16.0) / 219.0;
    let u = (f32::from(cb) - 128.0) / 224.0;
    let v = (f32::from(cr) - 128.0) / 224.0;
    let r = l + 2.0 * (1.0 - kr) * v;
    let b = l + 2.0 * (1.0 - kb) * u;
    let g = (l - kr * r - kb * b) / (1.0 - kr - kb);
    let to8 = |x: f32| (x * 255.0).round().clamp(0.0, 255.0) as u8;
    Rgba {
        r: to8(r),
        g: to8(g),
        b: to8(b),
        a,
    }
}

/// A cue showing `image`, placed by its own position.
pub(crate) fn image_cue(start: Duration, end: Duration, image: SubtitleImage) -> Cue {
    let [x, y, _, _] = image.rect();
    let mut cue = Cue::new(start, end, Text::default());
    cue.placement = Placement {
        horizontal: crate::HAlign::Left,
        vertical: crate::VAlign::Top,
        position: Some((x, y)),
    };
    cue.image = Some(Arc::new(image));
    cue
}

/// Splits a `.sup` file into display sets with their presentation times.
/// Each segment carries a `PG` header with its PTS (90 kHz); a display set
/// ends with an END segment.
pub(crate) fn sup_display_sets(file: &[u8]) -> Result<Vec<(Duration, Vec<u8>)>> {
    let mut sets = Vec::new();
    let mut current: Option<(Duration, Vec<u8>)> = None;
    let mut at = 0;
    while at < file.len() {
        let h = file
            .get(at..at + 13)
            .ok_or_else(|| invalid("PGS file ends inside a segment header"))?;
        if &h[..2] != b"PG" {
            return Err(invalid("not a PGS segment (missing \"PG\")"));
        }
        let pts = u32::from_be_bytes([h[2], h[3], h[4], h[5]]);
        let len = usize::from(u16::from_be_bytes([h[11], h[12]]));
        let segment = file
            .get(at + 10..at + 13 + len)
            .ok_or_else(|| invalid("PGS file ends inside a segment"))?;
        at += 13 + len;
        let time = Duration::from_nanos(u64::from(pts) * 100_000 / 9);
        let set = current.get_or_insert_with(|| (time, Vec::new()));
        set.1.extend_from_slice(segment);
        if h[10] == END {
            sets.extend(current.take());
        }
    }
    sets.extend(current);
    Ok(sets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_from_studio_ycbcr() {
        let white = ycbcr_to_rgba(235, 128, 128, 255, true);
        assert_eq!((white.r, white.g, white.b, white.a), (255, 255, 255, 255));
        let black = ycbcr_to_rgba(16, 128, 128, 0, false);
        assert_eq!((black.r, black.g, black.b, black.a), (0, 0, 0, 0));
        // BT.709 red is Y 63, Cb 102, Cr 240.
        let red = ycbcr_to_rgba(63, 102, 240, 255, true);
        assert!(red.r > 250 && red.g < 5 && red.b < 5, "{red:?}");
    }

    /// A segment: type, 16-bit length, body.
    fn segment(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut s = vec![kind];
        s.extend_from_slice(&(body.len() as u16).to_be_bytes());
        s.extend_from_slice(body);
        s
    }

    /// FFmpeg ignores PGS cropping, so the fixtures leave it out and this
    /// checks it: a 4x3 object of indices 1..=12 shown cropped to the 2x2
    /// block at (1, 1), with grey palette entries that differ per index.
    #[test]
    fn composition_crops_the_object() {
        let mut pcs = vec![0, 64, 0, 48, 0x10, 0, 0, 0x80, 0, 0, 1];
        pcs.extend_from_slice(&[0, 0, 0, 0x80, 0, 5, 0, 7, 0, 1, 0, 1, 0, 2, 0, 2]);
        let mut pds = vec![0, 0];
        for i in 1..=12u8 {
            pds.extend_from_slice(&[i, 16 + i * 10, 128, 128, 255]);
        }
        let mut rle = Vec::new();
        for row in 0..3u8 {
            rle.extend((1..=4).map(|x| row * 4 + x));
            rle.extend_from_slice(&[0, 0]);
        }
        let len = (rle.len() + 4) as u32;
        let mut ods = vec![0, 0, 0, 0xC0];
        ods.extend_from_slice(&len.to_be_bytes()[1..]);
        ods.extend_from_slice(&[0, 4, 0, 3]);
        ods.extend_from_slice(&rle);
        let set = [
            segment(PCS, &pcs),
            segment(PDS, &pds),
            segment(ODS, &ods),
            segment(END, &[]),
        ]
        .concat();
        let cues = Pgs::default()
            .display_set(&set, Duration::from_secs(1))
            .unwrap_or_else(|e| panic!("{e}"));
        let [cue] = cues.as_slice() else {
            panic!("{} cues", cues.len());
        };
        let Some(image) = &cue.image else {
            panic!("not an image");
        };
        assert_eq!([image.x, image.y, image.width, image.height], [5, 7, 2, 2]);
        let rgba = image.to_rgba().unwrap_or_else(|e| panic!("{e}"));
        let palette = |i: u8| ycbcr_to_rgba(16 + i * 10, 128, 128, 255, false);
        let expected: Vec<u8> = [6, 7, 10, 11]
            .into_iter()
            .flat_map(|i| {
                let c = palette(i);
                [c.r, c.g, c.b, c.a]
            })
            .collect();
        assert_eq!(rgba, expected);
    }
}
