//! WebVTT (`.vtt`): a `WEBVTT` header, then blocks separated by blank
//! lines: cues (optional identifier, `start --> end settings`, text) and
//! `NOTE`, `STYLE` and `REGION` blocks, which are skipped.
//!
//! Cue text has its own tags (`<b>`, `<i>`, `<u>`, `<c.class>`, `<v
//! Speaker>`, `<lang>`, `<ruby>`, inline timestamps) and HTML entities.
//! Bold, italic and underline are kept; other tags are dropped with their
//! markup, keeping the text (`<rt>` ruby annotations are dropped whole).

use crate::{Cue, HAlign, Placement, Result, SpanStyle, SubtitleError, Text, VAlign, parse_time};

pub(crate) fn parse(text: &str) -> Result<Vec<Cue>> {
    let mut lines = text.lines().map(str::trim_end).peekable();
    let header = lines.next().unwrap_or_default();
    if !header.trim_start_matches('\u{feff}').starts_with("WEBVTT") {
        return Err(SubtitleError::Invalid("missing WEBVTT header".into()));
    }
    let mut cues = Vec::new();
    while lines.peek().is_some() {
        // One block, up to a blank line.
        let mut block = Vec::new();
        for l in lines.by_ref() {
            if l.trim().is_empty() {
                if block.is_empty() {
                    continue;
                }
                break;
            }
            block.push(l);
        }
        let Some(at) = block.iter().position(|l| l.contains("-->")) else {
            continue; // NOTE, STYLE, REGION or garbage
        };
        if at > 1 {
            continue;
        }
        let Some((times, settings)) = timing(block[at]) else {
            continue;
        };
        let mut cue = Cue::new(times.0, times.1, markup(&block[at + 1..].join("\n")));
        cue.placement = settings;
        cues.push(cue);
    }
    Ok(cues)
}

type Times = (std::time::Duration, std::time::Duration);

fn timing(line: &str) -> Option<(Times, Placement)> {
    let (a, rest) = line.split_once("-->")?;
    let mut words = rest.split_whitespace();
    let end = parse_time(words.next()?)?;
    let start = parse_time(a)?;
    Some(((start, end), settings(words)))
}

/// `align:` and `line:` settings; `position:` and regions are ignored.
fn settings<'a>(words: impl Iterator<Item = &'a str>) -> Placement {
    let mut p = Placement::default();
    for w in words {
        let Some((key, value)) = w.split_once(':') else {
            continue;
        };
        match key {
            "align" => {
                p.horizontal = match value {
                    "start" | "left" => HAlign::Left,
                    "end" | "right" => HAlign::Right,
                    _ => HAlign::Center,
                };
            }
            "line" => {
                let value = value.split(',').next().unwrap_or_default();
                p.vertical = if let Some(pct) = value.strip_suffix('%') {
                    match pct.parse::<f32>() {
                        Ok(v) if v < 33.0 => VAlign::Top,
                        Ok(v) if v < 66.0 => VAlign::Middle,
                        _ => VAlign::Bottom,
                    }
                } else {
                    // Line numbers count from the top when positive.
                    match value.parse::<i32>() {
                        Ok(n) if n >= 0 => VAlign::Top,
                        _ => VAlign::Bottom,
                    }
                };
            }
            _ => {}
        }
    }
    p
}

/// Cue text to styled text.
pub(crate) fn markup(raw: &str) -> Text {
    let raw = raw.replace("\r\n", "\n");
    let mut out = Text::default();
    let mut style = SpanStyle::default();
    // Inside <rt>: annotation text, not shown.
    let mut ruby_text = false;
    let mut rest = raw.as_str();
    let mut run = String::new();
    while let Some(c) = rest.chars().next() {
        if c == '<'
            && let Some(end) = rest.find('>')
        {
            if !ruby_text {
                out.push(&unescape(&run), style);
            }
            run.clear();
            let tag = &rest[1..end];
            let (closing, tag) = match tag.strip_prefix('/') {
                Some(t) => (true, t),
                None => (false, tag),
            };
            let name = tag
                .split(|c: char| c == '.' || c.is_whitespace())
                .next()
                .unwrap_or_default();
            match name {
                "b" => style.bold = !closing,
                "i" => style.italic = !closing,
                "u" => style.underline = !closing,
                "rt" => ruby_text = !closing,
                _ => {}
            }
            rest = &rest[end + 1..];
            continue;
        }
        run.push(c);
        rest = &rest[c.len_utf8()..];
    }
    if !ruby_text {
        out.push(&unescape(&run), style);
    }
    out.trim()
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", "\u{a0}")
        .replace("&lrm;", "\u{200e}")
        .replace("&rlm;", "\u{200f}")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn file_with_notes_ids_and_settings() {
        let vtt = "WEBVTT - title\n\nNOTE a comment\nspanning lines\n\nSTYLE\n::cue { color: red }\n\n\
                   intro\n00:01.000 --> 00:02.500 align:start line:0\n<v Bob>Hi &amp; <b>bye</b></v>\n\n\
                   00:00:03.000 --> 00:00:04.000\n<ruby>漢<rt>kan</rt></ruby> <c.yellow>x</c><00:00:03.500>y\n";
        let cues = parse(vtt).unwrap_or_default();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start, Duration::from_secs(1));
        assert_eq!(cues[0].end, Duration::from_millis(2500));
        assert_eq!(cues[0].text.to_plain(), "Hi & bye");
        assert!(cues[0].text.spans[1].style.bold);
        assert_eq!(cues[0].placement.horizontal, HAlign::Left);
        assert_eq!(cues[0].placement.vertical, VAlign::Top);
        assert_eq!(cues[1].text.to_plain(), "漢 xy");
        assert!(parse("not vtt").is_err());
    }
}
