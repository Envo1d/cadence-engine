//! Subtitle samples of MP4 files.
//!
//! * `tx3g` (3GPP TS 26.245 timed text, FFmpeg's `mov_text`): a 16-bit
//!   text length, the UTF-8 (or BOM-marked UTF-16) text, then optional
//!   boxes. `styl` gives bold, italic, underline and colour for character
//!   ranges; the others (highlight, karaoke, scrolling) are ignored. An
//!   empty sample is a gap between cues.
//! * `wvtt` (ISO/IEC 14496-30 WebVTT): a sample holds `vttc` boxes, each a
//!   cue with its text in `payl` and settings in `sttg`, or a `vtte` box
//!   for a gap.

use std::time::Duration;

use crate::{Cue, Result, Rgba, SpanStyle, SubtitleError, Text, decode_text, vtt};

/// The boxes in `data`: (type, body).
fn boxes(mut data: &[u8]) -> Result<Vec<([u8; 4], &[u8])>> {
    let mut out = Vec::new();
    while data.len() >= 8 {
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let kind = [data[4], data[5], data[6], data[7]];
        if size < 8 || size > data.len() {
            return Err(SubtitleError::Invalid(format!(
                "box {} of {size} bytes in a {}-byte sample",
                String::from_utf8_lossy(&kind),
                data.len()
            )));
        }
        out.push((kind, &data[8..size]));
        data = &data[size..];
    }
    Ok(out)
}

pub(crate) fn tx3g(data: &[u8], start: Duration, end: Duration) -> Result<Option<Cue>> {
    let [hi, lo, rest @ ..] = data else {
        return Ok(None);
    };
    let len = usize::from(u16::from_be_bytes([*hi, *lo]));
    if len == 0 {
        return Ok(None);
    }
    let (text_bytes, tail) = rest
        .split_at_checked(len)
        .ok_or_else(|| SubtitleError::Invalid("timed text longer than its sample".into()))?;
    let text = decode_text(text_bytes).replace("\r\n", "\n");

    // Style records: start and end character, font id, face flags, size,
    // colour. Ranges are in characters of the text.
    let mut ranges = Vec::new();
    for (kind, body) in boxes(tail)? {
        if &kind != b"styl" || body.len() < 2 {
            continue;
        }
        let count = usize::from(u16::from_be_bytes([body[0], body[1]]));
        for rec in body[2..].as_chunks::<12>().0.iter().take(count) {
            let from = usize::from(u16::from_be_bytes([rec[0], rec[1]]));
            let to = usize::from(u16::from_be_bytes([rec[2], rec[3]]));
            let flags = rec[6];
            let color = Rgba {
                r: rec[8],
                g: rec[9],
                b: rec[10],
                a: rec[11],
            };
            let style = SpanStyle {
                bold: flags & 1 != 0,
                italic: flags & 2 != 0,
                underline: flags & 4 != 0,
                strikeout: false,
                // White is what every player shows anyway.
                color: Some(color).filter(|&c| c != Rgba::WHITE),
            };
            ranges.push((from, to, style));
        }
    }
    let mut out = Text::default();
    let mut run = String::new();
    let mut current = SpanStyle::default();
    for (i, c) in text.chars().enumerate() {
        let style = ranges
            .iter()
            .find(|&&(from, to, _)| from <= i && i < to)
            .map_or_else(SpanStyle::default, |&(_, _, s)| s);
        if style != current {
            out.push(&run, current);
            run.clear();
            current = style;
        }
        run.push(c);
    }
    out.push(&run, current);
    Ok(Some(Cue::new(start, end, out.trim())))
}

pub(crate) fn wvtt(data: &[u8], start: Duration, end: Duration) -> Result<Vec<Cue>> {
    let mut cues = Vec::new();
    for (kind, body) in boxes(data)? {
        if &kind != b"vttc" {
            continue;
        }
        let mut text = None;
        let mut settings = String::new();
        for (k, b) in boxes(body)? {
            match &k {
                b"payl" => text = Some(String::from_utf8_lossy(b).into_owned()),
                b"sttg" => settings = String::from_utf8_lossy(b).into_owned(),
                _ => {}
            }
        }
        if let Some(text) = text {
            // Reuse the file parser for the settings.
            let line = format!("00:00.000 --> 00:01.000 {settings}");
            let placement = vtt::parse(&format!("WEBVTT\n\n{line}\nx\n"))
                .ok()
                .and_then(|c| c.into_iter().next())
                .map(|c| c.placement)
                .unwrap_or_default();
            let mut cue = Cue::new(start, end, vtt::markup(&text));
            cue.placement = placement;
            cues.push(cue);
        }
    }
    Ok(cues)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HAlign;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn timed_text_with_styles() {
        let text = "Привет world";
        let mut sample = (text.len() as u16).to_be_bytes().to_vec();
        sample.extend_from_slice(text.as_bytes());
        // Characters 0..6 ("Привет") bold and red.
        let styl = [0, 1, 0, 0, 0, 6, 0, 1, 1, 18, 255, 0, 0, 255];
        sample.extend(bx(b"styl", &styl));
        let cue = tx3g(&sample, Duration::ZERO, Duration::from_secs(1));
        let Ok(Some(cue)) = cue else {
            panic!("{cue:?}");
        };
        assert_eq!(cue.text.to_plain(), text);
        assert_eq!(cue.text.spans[0].text, "Привет");
        assert!(cue.text.spans[0].style.bold);
        assert_eq!(cue.text.spans[0].style.color, Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(cue.text.spans[1].style, SpanStyle::default());
        // Empty samples are gaps; truncated ones errors.
        assert!(matches!(
            tx3g(&[0, 0], Duration::ZERO, Duration::ZERO),
            Ok(None)
        ));
        assert!(tx3g(&[0, 9, b'a'], Duration::ZERO, Duration::ZERO).is_err());
    }

    #[test]
    fn webvtt_samples() {
        let cue = bx(
            b"vttc",
            &[bx(b"sttg", b"align:left"), bx(b"payl", b"<i>Hi</i>")].concat(),
        );
        let sample = [cue, bx(b"vtte", &[])].concat();
        let cues = wvtt(&sample, Duration::ZERO, Duration::from_secs(1)).unwrap_or_default();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text.to_plain(), "Hi");
        assert!(cues[0].text.spans[0].style.italic);
        assert_eq!(cues[0].placement.horizontal, HAlign::Left);
    }
}
