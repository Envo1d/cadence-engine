//! Inline markup shared by SubRip and ASS: HTML-like tags (`<i>`, `<font
//! color>`), ASS override blocks (`{\i1\an8}`) and ASS escapes (`\N`).

use crate::{Placement, Rgba, SpanStyle, Text};

/// What override tags changed besides the span style.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Overrides {
    /// Numeric-keypad alignment (`\an`, or converted from `\a`).
    pub(crate) align: Option<u32>,
    /// `\pos(x, y)` in script coordinates.
    pub(crate) pos: Option<(f32, f32)>,
}

/// Parses `raw` text. `html` enables SubRip's tags; ASS treats `<` as text.
pub(crate) fn parse(raw: &str, base: SpanStyle, html: bool) -> (Text, Overrides) {
    let raw = raw.replace("\r\n", "\n");
    let mut out = Text::default();
    let mut overrides = Overrides::default();
    let mut style = base;
    let mut colors: Vec<Option<Rgba>> = Vec::new();
    // `\p1` and up: vector drawing until `\p0`, which is not text.
    let mut drawing = false;
    let mut run = String::new();
    let mut rest = raw.as_str();

    while let Some(c) = rest.chars().next() {
        let flush = |run: &mut String, out: &mut Text, style: SpanStyle, drawing: bool| {
            if !drawing {
                out.push(run, style);
            }
            run.clear();
        };
        if c == '{'
            && let Some(end) = rest.find('}')
        {
            let block = &rest[1..end];
            // In SubRip only blocks of tags are markup.
            if !html || block.starts_with('\\') {
                flush(&mut run, &mut out, style, drawing);
                override_block(block, &mut style, base, &mut overrides, &mut drawing);
                rest = &rest[end + 1..];
                continue;
            }
        }
        if c == '<'
            && html
            && let Some(end) = rest.find('>')
            && let Some(tag) = html_tag(&rest[1..end])
        {
            flush(&mut run, &mut out, style, drawing);
            match tag {
                Html::Bold(on) => style.bold = on,
                Html::Italic(on) => style.italic = on,
                Html::Underline(on) => style.underline = on,
                Html::Strike(on) => style.strikeout = on,
                Html::FontOpen(color) => {
                    colors.push(style.color);
                    if color.is_some() {
                        style.color = color;
                    }
                }
                Html::FontClose => style.color = colors.pop().unwrap_or(base.color),
            }
            rest = &rest[end + 1..];
            continue;
        }
        if c == '\\' {
            let escaped = match rest.as_bytes().get(1) {
                Some(b'N') => Some("\n"),
                Some(b'n') => Some(if html { "\n" } else { " " }),
                Some(b'h') => Some("\u{a0}"),
                _ => None,
            };
            if let Some(e) = escaped {
                run.push_str(e);
                rest = &rest[2..];
                continue;
            }
        }
        run.push(c);
        rest = &rest[c.len_utf8()..];
    }
    if !drawing {
        out.push(&run, style);
    }
    (out.trim(), overrides)
}

enum Html {
    Bold(bool),
    Italic(bool),
    Underline(bool),
    Strike(bool),
    FontOpen(Option<Rgba>),
    FontClose,
}

/// A SubRip tag (the text between `<` and `>`), or `None` if it is not
/// one: then it is shown as text (`<3`, `a < b > c`).
fn html_tag(inner: &str) -> Option<Html> {
    let inner = inner.trim();
    let (closing, body) = match inner.strip_prefix('/') {
        Some(b) => (true, b.trim()),
        None => (false, inner),
    };
    let name_end = body
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(body.len());
    let name = body[..name_end].to_ascii_lowercase();
    let on = !closing;
    Some(match name.as_str() {
        "b" => Html::Bold(on),
        "i" => Html::Italic(on),
        "u" => Html::Underline(on),
        "s" => Html::Strike(on),
        "font" if closing => Html::FontClose,
        "font" => Html::FontOpen(font_color(&body[name_end..])),
        _ => return None,
    })
}

/// The `color` attribute of a `<font>` tag.
fn font_color(attrs: &str) -> Option<Rgba> {
    let lower = attrs.to_ascii_lowercase();
    let at = lower.find("color")?;
    let value = lower[at + 5..].trim_start().strip_prefix('=')?.trim_start();
    let value = value.trim_start_matches(['"', '\'']);
    let end = value
        .find(|c: char| c == '"' || c == '\'' || c.is_whitespace())
        .unwrap_or(value.len());
    color_value(&value[..end])
}

/// `#rrggbb`, `#rgb` or a basic colour name.
pub(crate) fn color_value(v: &str) -> Option<Rgba> {
    let hex = |s: &str| u8::from_str_radix(s, 16).ok();
    if let Some(h) = v.strip_prefix('#') {
        return match h.len() {
            6 => Some(Rgba::rgb(hex(&h[0..2])?, hex(&h[2..4])?, hex(&h[4..6])?)),
            3 => {
                let d = |i: usize| hex(&h[i..=i]).map(|x| x * 17);
                Some(Rgba::rgb(d(0)?, d(1)?, d(2)?))
            }
            _ => None,
        };
    }
    Some(match v {
        "white" => Rgba::rgb(255, 255, 255),
        "black" => Rgba::rgb(0, 0, 0),
        "red" => Rgba::rgb(255, 0, 0),
        "lime" => Rgba::rgb(0, 255, 0),
        "green" => Rgba::rgb(0, 128, 0),
        "blue" => Rgba::rgb(0, 0, 255),
        "yellow" => Rgba::rgb(255, 255, 0),
        "cyan" | "aqua" => Rgba::rgb(0, 255, 255),
        "magenta" | "fuchsia" => Rgba::rgb(255, 0, 255),
        "silver" => Rgba::rgb(192, 192, 192),
        "gray" | "grey" => Rgba::rgb(128, 128, 128),
        "orange" => Rgba::rgb(255, 165, 0),
        _ => return None,
    })
}

/// ASS colour `&HAABBGGRR&` or `&HBBGGRR&` (alpha 00 is opaque), also
/// decimal as old SSA scripts write it.
pub(crate) fn ass_color(v: &str) -> Option<Rgba> {
    let v = v.trim().trim_end_matches('&');
    let n = match v
        .strip_prefix("&H")
        .or_else(|| v.strip_prefix("&h"))
        .or_else(|| v.strip_prefix("0x"))
    {
        Some(h) => u32::from_str_radix(h, 16).ok()?,
        None => v
            .parse::<i64>()
            .ok()
            .and_then(|n| u32::try_from(n & 0xFFFF_FFFF).ok())?,
    };
    let [r, g, b, a] = n.to_le_bytes();
    Some(Rgba {
        r,
        g,
        b,
        a: 255 - a,
    })
}

/// Applies the tags of one `{...}` block. Unknown tags are ignored.
fn override_block(
    block: &str,
    style: &mut SpanStyle,
    base: SpanStyle,
    overrides: &mut Overrides,
    drawing: &mut bool,
) {
    for tag in split_tags(block) {
        let name_len = tag
            .char_indices()
            .find(|&(i, c)| !(c.is_ascii_alphabetic() || (i == 0 && c.is_ascii_digit())))
            .map_or(tag.len(), |(i, _)| i);
        let (name, arg) = tag.split_at(name_len);
        let flag = |arg: &str| arg.trim().parse::<u32>().ok().map(|n| n != 0);
        match name {
            "an" => overrides.align = overrides.align.or(arg.trim().parse().ok()),
            "a" => {
                overrides.align = overrides
                    .align
                    .or(arg.trim().parse().ok().map(legacy_alignment));
            }
            "b" => {
                if let Ok(n) = arg.trim().parse::<u32>() {
                    style.bold = n == 1 || n >= 600;
                }
            }
            "i" => style.italic = flag(arg).unwrap_or(base.italic),
            "u" => style.underline = flag(arg).unwrap_or(base.underline),
            "s" => style.strikeout = flag(arg).unwrap_or(base.strikeout),
            "c" | "1c" => style.color = ass_color(arg).or(base.color),
            "pos" => {
                let nums: Vec<f32> = arg
                    .trim_matches(['(', ')', ' '])
                    .split(',')
                    .filter_map(|n| n.trim().parse().ok())
                    .collect();
                if let [x, y] = nums[..] {
                    overrides.pos = overrides.pos.or(Some((x, y)));
                }
            }
            "p" => *drawing = arg.trim().parse::<u32>().is_ok_and(|n| n > 0),
            n if n.starts_with('r') => *style = base,
            _ => {}
        }
    }
}

/// The tags of an override block, without their backslashes. Arguments in
/// parentheses may contain backslashes (`\t(\c&HFF&)`).
fn split_tags(block: &str) -> Vec<&str> {
    let mut tags = Vec::new();
    let mut depth = 0u32;
    let mut start = None;
    for (i, c) in block.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '\\' if depth == 0 => {
                if let Some(s) = start {
                    tags.push(block[s..i].trim());
                }
                start = Some(i + 1);
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        tags.push(block[s..].trim());
    }
    tags
}

/// SSA's alignment (1-3 bottom, +4 top, +8 middle) as a numpad value.
pub(crate) fn legacy_alignment(a: u32) -> u32 {
    match a {
        5..=7 => a + 2,
        9..=11 => a - 5,
        _ => a,
    }
}

/// SubRip text: HTML-like tags and `{\an8}`-style blocks.
pub(crate) fn subrip(raw: &str) -> (Text, Placement) {
    let (text, o) = parse(raw, SpanStyle::default(), true);
    let placement = o.align.map(Placement::from_numpad).unwrap_or_default();
    (text, placement)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(t: &Text) -> Vec<(&str, SpanStyle)> {
        t.spans.iter().map(|s| (s.text.as_str(), s.style)).collect()
    }

    #[test]
    fn subrip_tags_and_text_that_looks_like_tags() {
        let (t, p) = subrip("{\\an8}<i>Hello</i>\r\n<font color=\"#ff8000\">world</font> <3");
        let italic = SpanStyle {
            italic: true,
            ..SpanStyle::default()
        };
        let orange = SpanStyle {
            color: Some(Rgba::rgb(255, 128, 0)),
            ..SpanStyle::default()
        };
        assert_eq!(
            spans(&t),
            vec![
                ("Hello", italic),
                ("\n", SpanStyle::default()),
                ("world", orange),
                (" <3", SpanStyle::default()),
            ]
        );
        assert_eq!(p, Placement::from_numpad(8));
        let (t, _) = subrip("<B>bold</b> and <unknown>");
        assert_eq!(t.to_plain(), "bold and <unknown>");
        assert!(t.spans[0].style.bold);
    }

    #[test]
    fn ass_overrides() {
        let (t, o) = parse(
            "{\\pos(320,50)\\an7}Line\\Nnext {\\i1\\c&H0000FF&}red{\\r} plain{\\p1}m 0 0 l 1 1{\\p0}",
            SpanStyle::default(),
            false,
        );
        assert_eq!(t.to_plain(), "Line\nnext red plain");
        assert_eq!(o.pos, Some((320.0, 50.0)));
        assert_eq!(o.align, Some(7));
        let red = t.spans.iter().find(|s| s.text == "red").map(|s| s.style);
        assert_eq!(
            red,
            Some(SpanStyle {
                italic: true,
                color: Some(Rgba::rgb(255, 0, 0)),
                ..SpanStyle::default()
            })
        );
        // Transforms keep their inner tags to themselves.
        let (t, _) = parse("{\\t(0,500,\\i1)}x", SpanStyle::default(), false);
        assert!(!t.spans[0].style.italic);
    }

    #[test]
    fn ass_colours() {
        assert_eq!(ass_color("&H00FF8000&"), Some(Rgba::rgb(0, 128, 255)));
        assert_eq!(
            ass_color("&H80FFFFFF"),
            Some(Rgba {
                a: 127,
                ..Rgba::WHITE
            })
        );
        assert_eq!(ass_color("16777215"), Some(Rgba::WHITE));
        assert_eq!(legacy_alignment(6), 8);
        assert_eq!(legacy_alignment(10), 5);
    }
}
