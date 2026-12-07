//! VobSub, the DVD subtitle format (Matroska `S_VOBSUB`, `.idx` + `.sub`
//! files).
//!
//! A subtitle is a *subpicture unit* (SPU): 2-bit run-length coded pixels
//! stored as two interlaced fields, followed by control sequences that say
//! when to show and hide it, where, and which four of the 16 palette
//! colours (and transparencies) the 2-bit values mean. The 16-colour
//! palette and the canvas size come from the `.idx` text (Matroska stores
//! the same text as the track's codec private data).
//!
//! `.sub` files are MPEG program streams: each SPU travels in private
//! stream 1 packets, substream `0x20 + index`, split over as many packets
//! as it needs. The `.idx` lists, per language, the time and file offset
//! of every SPU.

use std::sync::Arc;
use std::time::Duration;

use crate::bitmap::{Pixels, SubtitleImage, invalid};
use crate::pgs::image_cue;
use crate::{Cue, Result, Rgba};

/// The `.idx` header: canvas size and palette.
#[derive(Debug, Clone)]
pub(crate) struct Header {
    canvas: (u32, u32),
    palette: [Rgba; 16],
}

/// One language of an `.idx` file: its SPUs' times and file offsets.
#[derive(Debug, Clone)]
pub(crate) struct IdxStream {
    pub(crate) language: Option<String>,
    pub(crate) index: u8,
    pub(crate) entries: Vec<(Duration, u64)>,
}

impl Header {
    /// Reads `size:` and `palette:` from `.idx` text. Missing values fall
    /// back to a PAL canvas and a grey ramp.
    pub(crate) fn parse(idx: &str) -> Self {
        let mut h = Self {
            canvas: (720, 576),
            palette: std::array::from_fn(|i| {
                let v = (i * 17) as u8;
                Rgba::rgb(v, v, v)
            }),
        };
        for line in idx.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "size" => {
                    if let Some((w, hgt)) = value.trim().split_once('x')
                        && let (Ok(w), Ok(hgt)) = (w.trim().parse(), hgt.trim().parse())
                    {
                        h.canvas = (w, hgt);
                    }
                }
                "palette" => {
                    for (slot, c) in h.palette.iter_mut().zip(value.split(',')) {
                        if let Ok(v) = u32::from_str_radix(c.trim(), 16) {
                            *slot = Rgba::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
                        }
                    }
                }
                _ => {}
            }
        }
        h
    }

    /// Decodes one SPU that starts at `pts`. Cues without a stop command
    /// end at `Duration::MAX` (the next subtitle decides).
    pub(crate) fn decode(&self, spu: &[u8], pts: Duration) -> Result<Vec<Cue>> {
        if spu.len() < 4 {
            return Err(invalid("DVD subpicture too short"));
        }
        let be16 = |i: usize| -> Result<usize> {
            let b = spu
                .get(i..i + 2)
                .ok_or_else(|| invalid("DVD subpicture control data truncated"))?;
            Ok(usize::from(u16::from_be_bytes([b[0], b[1]])))
        };
        let mut ctrl = be16(2)?;
        let mut start = None;
        let mut stop = None;
        let mut colors = [0u8, 1, 2, 3];
        let mut alpha = [0u8, 15, 15, 15];
        let mut area = None;
        let mut fields = None;
        // Each control sequence: delay, offset of the next one, commands.
        // The last one points at itself. Bounded against loops.
        for _ in 0..64 {
            let delay = be16(ctrl)?;
            let next = be16(ctrl + 2)?;
            // Delays count units of 1024 / 90 000 s.
            let at = pts + Duration::from_nanos(delay as u64 * 1024 * 100_000 / 9);
            let mut i = ctrl + 4;
            loop {
                let cmd = *spu.get(i).ok_or_else(|| invalid("DVD control truncated"))?;
                i += 1;
                let arg = |n: usize| {
                    spu.get(i..i + n)
                        .ok_or_else(|| invalid("DVD control command truncated"))
                };
                match cmd {
                    0x00 | 0x01 => start = start.or(Some(at)),
                    0x02 => stop = Some(at),
                    0x03 => {
                        let a = arg(2)?;
                        colors = [a[1] & 0xF, a[1] >> 4, a[0] & 0xF, a[0] >> 4];
                        i += 2;
                    }
                    0x04 => {
                        let a = arg(2)?;
                        alpha = [a[1] & 0xF, a[1] >> 4, a[0] & 0xF, a[0] >> 4];
                        i += 2;
                    }
                    0x05 => {
                        let a = arg(6)?;
                        let x1 = (u32::from(a[0]) << 4) | u32::from(a[1] >> 4);
                        let x2 = (u32::from(a[1] & 0xF) << 8) | u32::from(a[2]);
                        let y1 = (u32::from(a[3]) << 4) | u32::from(a[4] >> 4);
                        let y2 = (u32::from(a[4] & 0xF) << 8) | u32::from(a[5]);
                        area = Some((x1, y1, x2, y2));
                        i += 6;
                    }
                    0x06 => {
                        let a = arg(4)?;
                        fields = Some([
                            usize::from(u16::from_be_bytes([a[0], a[1]])),
                            usize::from(u16::from_be_bytes([a[2], a[3]])),
                        ]);
                        i += 4;
                    }
                    0xFF => break,
                    // Colour/contrast changes (0x07) are rare and not used.
                    _ => return Err(invalid("unknown DVD subpicture command")),
                }
            }
            if next == ctrl || next >= spu.len() {
                break;
            }
            ctrl = next;
        }
        let (Some((x1, y1, x2, y2)), Some(fields)) = (area, fields) else {
            return Err(invalid("DVD subpicture without area or image"));
        };
        if x2 < x1 || y2 < y1 {
            return Ok(Vec::new());
        }
        let colors = std::array::from_fn(|i| {
            let c = self.palette[usize::from(colors[i])];
            Rgba {
                a: alpha[i] * 17,
                ..c
            }
        });
        let image = SubtitleImage {
            x: x1,
            y: y1,
            width: x2 - x1 + 1,
            height: y2 - y1 + 1,
            canvas: self.canvas,
            pixels: Pixels::Dvd {
                spu: Arc::from(spu),
                fields,
                colors,
            },
        };
        let start = start.unwrap_or(pts);
        let end = stop.filter(|&s| s > start).unwrap_or(Duration::MAX);
        Ok(vec![image_cue(start, end, image)])
    }
}

/// The languages of an `.idx` file and their SPU times and offsets.
pub(crate) fn idx_streams(idx: &str) -> Vec<IdxStream> {
    let mut streams: Vec<IdxStream> = Vec::new();
    for line in idx.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("id:") {
            // "id: en, index: 0"
            let (lang, index) = rest.split_once(',').unwrap_or((rest, ""));
            let index = index
                .trim()
                .strip_prefix("index:")
                .and_then(|i| i.trim().parse().ok())
                .unwrap_or(streams.len() as u8);
            let lang = lang.trim();
            streams.push(IdxStream {
                language: (!lang.is_empty() && lang != "--").then(|| lang.to_owned()),
                index,
                entries: Vec::new(),
            });
        } else if let Some(rest) = line.strip_prefix("timestamp:") {
            // "timestamp: 00:00:01:234, filepos: 000000000"
            let Some((time, pos)) = rest.split_once(',') else {
                continue;
            };
            let parts: Vec<u64> = time
                .trim()
                .split(':')
                .filter_map(|p| p.trim().parse().ok())
                .collect();
            let pos = pos
                .trim()
                .strip_prefix("filepos:")
                .and_then(|p| u64::from_str_radix(p.trim(), 16).ok());
            if let ([h, m, s, ms], Some(pos), Some(stream)) =
                (parts.as_slice(), pos, streams.last_mut())
            {
                let t = Duration::from_millis(((h * 60 + m) * 60 + s) * 1000 + ms);
                stream.entries.push((t, pos));
            }
        }
    }
    streams
}

/// Reads the SPU of substream `0x20 + index` that starts at byte `pos` of
/// an MPEG program stream: private stream 1 payloads are collected until
/// the SPU's own size is reached.
pub(crate) fn read_spu(sub: &[u8], pos: usize, index: u8) -> Result<Vec<u8>> {
    let mut spu: Vec<u8> = Vec::new();
    let mut at = pos;
    while at + 4 <= sub.len() {
        if sub[at..at + 3] != [0, 0, 1] {
            at += 1;
            continue;
        }
        let code = sub[at + 3];
        if code == 0xBA {
            // Pack header: MPEG-2 (14 bytes plus stuffing) or MPEG-1 (12).
            at += match sub.get(at + 4) {
                Some(b) if b & 0xC0 == 0x40 => {
                    14 + usize::from(sub.get(at + 13).copied().unwrap_or(0) & 7)
                }
                _ => 12,
            };
            continue;
        }
        if code == 0xB9 {
            break; // program end
        }
        let len = usize::from(u16::from_be_bytes([
            sub.get(at + 4).copied().unwrap_or(0),
            sub.get(at + 5).copied().unwrap_or(0),
        ]));
        let packet = sub
            .get(at + 6..at + 6 + len)
            .ok_or_else(|| invalid("VobSub packet runs past the end of the file"))?;
        at += 6 + len;
        if code != 0xBD || packet.len() < 3 {
            continue;
        }
        // MPEG-2 PES header: two flag bytes and its own length.
        let header = 3 + usize::from(packet[2]);
        let Some((&substream, payload)) = packet.get(header..).and_then(|p| p.split_first()) else {
            continue;
        };
        if substream != 0x20 + index {
            continue;
        }
        spu.extend_from_slice(payload);
        let size = spu
            .get(..2)
            .map(|s| usize::from(u16::from_be_bytes([s[0], s[1]])));
        if let Some(size) = size
            && spu.len() >= size
        {
            spu.truncate(size);
            return Ok(spu);
        }
    }
    Err(invalid("VobSub subpicture incomplete"))
}

/// The tracks of an `.idx` file whose program stream is `sub`.
pub(crate) fn parse_files(idx: &str, sub: &[u8]) -> Vec<(Option<String>, Vec<Cue>)> {
    let header = Header::parse(idx);
    idx_streams(idx)
        .into_iter()
        .map(|s| {
            let mut cues: Vec<Cue> = Vec::new();
            for (t, pos) in &s.entries {
                let Ok(spu) = read_spu(sub, *pos as usize, s.index) else {
                    continue;
                };
                // A damaged subpicture loses that subtitle, not the track.
                if let Ok(new) = header.decode(&spu, *t) {
                    close_open(&mut cues, *t);
                    cues.extend(new);
                }
            }
            close_open(&mut cues, Duration::MAX);
            (s.language, cues)
        })
        .collect()
}

/// Ends the cues still open at `at`: the next subtitle replaces them. At
/// the end of a track (`Duration::MAX`) they get the default length.
pub(crate) fn close_open(cues: &mut [Cue], at: Duration) {
    for c in cues.iter_mut().filter(|c| c.end == Duration::MAX) {
        c.end = if at == Duration::MAX {
            c.start + crate::DEFAULT_CUE_LENGTH
        } else {
            at
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idx_header_and_streams() {
        let idx = "# VobSub index file, v7\nsize: 720x480\npalette: 000000, ffffff, ff0000\n\
                   id: en, index: 0\ntimestamp: 00:00:01:500, filepos: 000000000\n\
                   timestamp: 00:01:00:000, filepos: 000000800\nid: de, index: 1\n\
                   timestamp: 00:00:02:000, filepos: 000001000\n";
        let h = Header::parse(idx);
        assert_eq!(h.canvas, (720, 480));
        assert_eq!(h.palette[2], Rgba::rgb(255, 0, 0));
        let s = idx_streams(idx);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].language.as_deref(), Some("en"));
        assert_eq!(
            s[0].entries,
            [
                (Duration::from_millis(1500), 0),
                (Duration::from_secs(60), 0x800)
            ]
        );
        assert_eq!((s[1].index, s[1].entries.len()), (1, 1));
    }
}
