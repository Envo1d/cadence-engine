//! Advanced SubStation Alpha (`.ass`) and SubStation Alpha (`.ssa`).
//!
//! A script has a header (`[Script Info]` with the coordinate space,
//! `[V4+ Styles]` with named styles) and `[Events]` with `Dialogue` lines.
//! In Matroska the header is the track's `CodecPrivate` and each block is
//! one event without its times: `ReadOrder, Layer, Style, Name, MarginL,
//! MarginR, MarginV, Effect, Text`.

use std::collections::HashMap;
use std::time::Duration;

use crate::markup::{self, ass_color, legacy_alignment};
use crate::{Cue, Placement, Result, SpanStyle, SubtitleError, parse_time};

/// The parts of a style a text renderer can use.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Style {
    span: SpanStyle,
    /// Numpad alignment.
    align: u32,
    font_size: f32,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            span: SpanStyle::default(),
            align: 2,
            font_size: 18.0,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Header {
    play_res: (f32, f32),
    styles: HashMap<String, Style>,
}

/// Splits `Format:`-described comma-separated values; the last field takes
/// the rest of the line (dialogue text contains commas).
fn fields(line: &str, count: usize) -> Vec<&str> {
    line.splitn(count, ',').map(str::trim).collect()
}

fn bool_field(v: &str) -> bool {
    v.parse::<i32>().is_ok_and(|n| n != 0)
}

impl Header {
    pub(crate) fn parse(script: &str) -> Self {
        let mut section = String::new();
        let mut res = (None, None);
        let mut legacy = false;
        let mut format: Vec<String> = Vec::new();
        let mut styles = HashMap::new();
        for line in script.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                section = line.to_ascii_lowercase();
                legacy = section == "[v4 styles]";
                format.clear();
                continue;
            }
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match (section.as_str(), key.trim()) {
                ("[script info]", "PlayResX") => res.0 = value.parse::<f32>().ok(),
                ("[script info]", "PlayResY") => res.1 = value.parse::<f32>().ok(),
                ("[v4+ styles]" | "[v4 styles]", "Format") => {
                    format = value.split(',').map(|f| f.trim().to_owned()).collect();
                }
                ("[v4+ styles]" | "[v4 styles]", "Style") if !format.is_empty() => {
                    let v = fields(value, format.len());
                    let get = |name: &str| {
                        format
                            .iter()
                            .position(|f| f.eq_ignore_ascii_case(name))
                            .and_then(|i| v.get(i).copied())
                    };
                    let mut style = Style::default();
                    if let Some(c) = get("PrimaryColour").and_then(ass_color) {
                        style.span.color = Some(c);
                    }
                    style.span.bold = get("Bold").is_some_and(bool_field);
                    style.span.italic = get("Italic").is_some_and(bool_field);
                    style.span.underline = get("Underline").is_some_and(bool_field);
                    style.span.strikeout = get("StrikeOut").is_some_and(bool_field);
                    if let Some(a) = get("Alignment").and_then(|a| a.parse::<u32>().ok()) {
                        style.align = if legacy { legacy_alignment(a) } else { a };
                    }
                    if let Some(s) = get("Fontsize").and_then(|s| s.parse::<f32>().ok()) {
                        style.font_size = s;
                    }
                    if let Some(name) = get("Name") {
                        styles.insert(name.trim_start_matches('*').to_owned(), style);
                    }
                }
                _ => {}
            }
        }
        // ASS's defaults: 384x288, or the other side derived for 4:3.
        let play_res = match res {
            (Some(x), Some(y)) if x > 0.0 && y > 0.0 => (x, y),
            (Some(x), _) if x > 0.0 => (x, x * 3.0 / 4.0),
            (_, Some(y)) if y > 0.0 => (y * 4.0 / 3.0, y),
            _ => (384.0, 288.0),
        };
        Self { play_res, styles }
    }

    fn style(&self, name: &str) -> Style {
        let name = name.trim_start_matches('*');
        self.styles
            .get(name)
            .or_else(|| self.styles.get("Default"))
            .copied()
            .unwrap_or_default()
    }

    /// One event: its style name, layer and text.
    fn cue(&self, style: &str, layer: &str, text: &str, start: Duration, end: Duration) -> Cue {
        let style = self.style(style);
        let (text, o) = markup::parse(text, style.span, false);
        let mut placement = Placement::from_numpad(o.align.unwrap_or(style.align));
        placement.position = o
            .pos
            .map(|(x, y)| (x / self.play_res.0, y / self.play_res.1));
        Cue {
            start,
            end,
            text,
            image: None,
            placement,
            size: Some(style.font_size / self.play_res.1),
            layer: layer.trim().parse().unwrap_or(0),
        }
    }

    /// A Matroska block: `ReadOrder, Layer, Style, Name, MarginL, MarginR,
    /// MarginV, Effect, Text`.
    pub(crate) fn packet_event(&self, block: &str, start: Duration, end: Duration) -> Option<Cue> {
        let v = fields(block, 9);
        let [_, layer, style, _, _, _, _, _, text] = v[..] else {
            return None;
        };
        Some(self.cue(style, layer, text, start, end))
    }
}

/// A whole script.
pub(crate) fn parse_file(script: &str) -> Result<Vec<Cue>> {
    let header = Header::parse(script);
    let mut in_events = false;
    let mut format: Vec<String> = Vec::new();
    let mut cues = Vec::new();
    let mut seen_events = false;
    for line in script.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_events = line.eq_ignore_ascii_case("[events]");
            seen_events |= in_events;
            continue;
        }
        if !in_events {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "Format" => format = value.split(',').map(|f| f.trim().to_owned()).collect(),
            "Dialogue" => {
                // Without a Format line, the standard ASS layout.
                let format: Vec<&str> = if format.is_empty() {
                    vec![
                        "Layer", "Start", "End", "Style", "Name", "MarginL", "MarginR", "MarginV",
                        "Effect", "Text",
                    ]
                } else {
                    format.iter().map(String::as_str).collect()
                };
                let v = fields(value.trim_start(), format.len());
                let get = |name: &str| {
                    format
                        .iter()
                        .position(|f| f.eq_ignore_ascii_case(name))
                        .and_then(|i| v.get(i).copied())
                };
                let (Some(start), Some(end), Some(text)) = (
                    get("Start").and_then(parse_time),
                    get("End").and_then(parse_time),
                    get("Text"),
                ) else {
                    continue;
                };
                let style = get("Style").unwrap_or("Default");
                // SSA has "Marked" where ASS has "Layer".
                let layer = get("Layer").unwrap_or("0");
                cues.push(header.cue(style, layer, text, start, end));
            }
            _ => {}
        }
    }
    if !seen_events {
        return Err(SubtitleError::Invalid("ASS script without [Events]".into()));
    }
    Ok(cues)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HAlign, Rgba, VAlign};

    const SCRIPT: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n\n\
[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n\
Style: Sign,Arial,18,&H0000FFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,0,8,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,Hello, world\\Nsecond line\n\
Dialogue: 1,0:00:02.00,0:00:04.00,Sign,,0,0,0,,{\\pos(320,36)}SIGN\n\
Comment: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,not shown\n";

    #[test]
    fn script_events_with_styles() {
        let cues = parse_file(SCRIPT).unwrap_or_default();
        assert_eq!(cues.len(), 2);
        let c = &cues[0];
        assert_eq!(
            (c.start, c.end),
            (Duration::from_secs(1), Duration::from_millis(3500))
        );
        assert_eq!(c.text.to_plain(), "Hello, world\nsecond line");
        assert_eq!(c.size, Some(0.1));
        assert_eq!(c.placement.vertical, VAlign::Bottom);
        let s = &cues[1];
        assert_eq!(s.layer, 1);
        assert_eq!(s.placement.vertical, VAlign::Top);
        assert_eq!(s.placement.horizontal, HAlign::Center);
        assert_eq!(s.placement.position, Some((0.5, 0.1)));
        assert!(s.text.spans[0].style.bold);
        assert_eq!(s.text.spans[0].style.color, Some(Rgba::rgb(255, 255, 0)));
    }

    #[test]
    fn matroska_block() {
        let header = Header::parse(SCRIPT);
        let cue = header.packet_event(
            "3,0,Sign,,0,0,0,,a, b",
            Duration::ZERO,
            Duration::from_secs(1),
        );
        assert!(cue.is_some_and(|c| c.text.to_plain() == "a, b" && c.text.spans[0].style.bold));
        assert!(
            header
                .packet_event("garbage", Duration::ZERO, Duration::from_secs(1))
                .is_none()
        );
    }

    #[test]
    fn ssa_legacy_alignment_and_missing_play_res() {
        let ssa = "[Script Info]\n[V4 Styles]\nFormat: Name, Fontsize, Alignment\nStyle: Default,24,6\n\
[Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: Marked=0,0:00:00.00,0:00:01.00,Default,,0,0,0,,top\n";
        let cues = parse_file(ssa).unwrap_or_default();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].placement.vertical, VAlign::Top);
        assert_eq!(cues[0].size, Some(24.0 / 288.0));
        assert!(parse_file("[Script Info]\n").is_err());
    }
}
