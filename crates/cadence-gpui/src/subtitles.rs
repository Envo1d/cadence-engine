//! Drawing subtitle cues over the picture.
//!
//! Cues are laid out with gpui's text system: wrapped to the picture's
//! width, white unless a span says otherwise, with a black outline so they
//! stay readable on any picture. gpui has no stroked text, so the outline
//! is the text painted eight times, offset around the glyphs, under the
//! text itself. A handful of lines a frame makes that cheap.

use cadence::{Cue, HAlign, Rgba, Span, VAlign};
use gpui::{
    App, Bounds, FontStyle, FontWeight, Hsla, Pixels, StrikethroughStyle, TextAlign, TextRun,
    UnderlineStyle, Window, WrappedLine, black, point, px, size, white,
};

/// Font size as a fraction of the picture height, when the cue has none.
const DEFAULT_SIZE: f32 = 0.055;
/// Smallest font size drawn, in logical pixels.
const MIN_FONT_SIZE: f32 = 10.0;
/// Distance from the picture's edges, as a fraction of its height.
const MARGIN: f32 = 0.05;
/// Line height as a multiple of the font size.
const LINE_SPACING: f32 = 1.2;
/// Outline width as a fraction of the font size.
const OUTLINE: f32 = 0.07;

/// Draws `cues` (lowest layer first) over `picture`, the rectangle the
/// video occupies.
pub(crate) fn paint(picture: Bounds<Pixels>, cues: &[Cue], window: &mut Window, cx: &mut App) {
    let height = f32::from(picture.size.height);
    let width = f32::from(picture.size.width);
    if height <= 0.0 || width <= 0.0 {
        return;
    }
    let margin = (MARGIN * height).round();
    // Cues placed by alignment alone stack away from their edge, so two
    // at once (dialogue of two speakers, a sign) do not overlap.
    let mut stacked = Stacked::default();
    for cue in cues.iter().filter(|c| !c.text.is_empty()) {
        let font_size = (cue.size.unwrap_or(DEFAULT_SIZE) * height).max(MIN_FONT_SIZE);
        let line_height = px((font_size * LINE_SPACING).round());
        let wrap = px((width - 2.0 * margin).max(font_size));
        let Some(text) = Shaped::new(&cue.text.spans, px(font_size), wrap, window) else {
            continue;
        };
        let block = text.size(line_height);
        let p = cue.placement;
        let left = match p.position {
            Some((x, _)) => picture.origin.x + px(x * width) - anchor(p.horizontal, block.width),
            None => match p.horizontal {
                HAlign::Left => picture.origin.x + px(margin),
                HAlign::Center => picture.origin.x + (picture.size.width - block.width) / 2.0,
                HAlign::Right => picture.origin.x + picture.size.width - px(margin) - block.width,
            },
        };
        let top = match p.position {
            Some((_, y)) => picture.origin.y + px(y * height) - vanchor(p.vertical, block.height),
            None => match p.vertical {
                VAlign::Top => {
                    let top = picture.origin.y + px(margin) + stacked.top;
                    stacked.top += block.height;
                    top
                }
                VAlign::Middle => picture.origin.y + (picture.size.height - block.height) / 2.0,
                VAlign::Bottom => {
                    stacked.bottom += block.height;
                    picture.origin.y + picture.size.height - px(margin) - stacked.bottom
                }
            },
        };
        let bounds = Bounds::new(point(left, top), block);
        let align = match p.horizontal {
            HAlign::Left => TextAlign::Left,
            HAlign::Center => TextAlign::Center,
            HAlign::Right => TextAlign::Right,
        };
        let outline = (font_size * OUTLINE).max(1.0);
        text.paint(bounds, line_height, align, outline, window, cx);
    }
}

#[derive(Default)]
struct Stacked {
    top: Pixels,
    bottom: Pixels,
}

/// How far left of the anchor point a block of `width` starts.
fn anchor(h: HAlign, width: Pixels) -> Pixels {
    match h {
        HAlign::Left => px(0.0),
        HAlign::Center => width / 2.0,
        HAlign::Right => width,
    }
}

/// How far above the anchor point a block of `height` starts.
fn vanchor(v: VAlign, height: Pixels) -> Pixels {
    match v {
        VAlign::Top => px(0.0),
        VAlign::Middle => height / 2.0,
        VAlign::Bottom => height,
    }
}

/// A cue's text shaped twice: in its colours and all black (the outline).
struct Shaped {
    text: Vec<WrappedLine>,
    outline: Vec<WrappedLine>,
}

impl Shaped {
    fn new(spans: &[Span], font_size: Pixels, wrap: Pixels, window: &Window) -> Option<Self> {
        let font = window.text_style().font();
        let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
        let runs: Vec<TextRun> = spans
            .iter()
            .map(|s| {
                let mut font = font.clone();
                if s.style.bold {
                    font.weight = FontWeight::BOLD;
                }
                if s.style.italic {
                    font.style = FontStyle::Italic;
                }
                let decoration = (font_size * OUTLINE).max(px(1.0));
                TextRun {
                    len: s.text.len(),
                    font,
                    color: s.style.color.map_or(white(), to_hsla),
                    background_color: None,
                    underline: s.style.underline.then_some(UnderlineStyle {
                        thickness: decoration,
                        color: None,
                        wavy: false,
                    }),
                    strikethrough: s.style.strikeout.then_some(StrikethroughStyle {
                        thickness: decoration,
                        color: None,
                    }),
                }
            })
            .collect();
        let outline_runs: Vec<TextRun> = runs
            .iter()
            .map(|r| TextRun {
                // The outline fades with the text it surrounds.
                color: black().opacity(r.color.a),
                ..r.clone()
            })
            .collect();
        let system = window.text_system();
        let shape = |runs: &[TextRun]| {
            system
                .shape_text(joined.clone().into(), font_size, runs, Some(wrap), None)
                .ok()
                .map(|lines| lines.into_vec())
        };
        Some(Self {
            text: shape(&runs)?,
            outline: shape(&outline_runs)?,
        })
    }

    fn size(&self, line_height: Pixels) -> gpui::Size<Pixels> {
        self.text
            .iter()
            .map(|l| l.size(line_height))
            .fold(size(px(0.0), px(0.0)), |acc, s| {
                size(acc.width.max(s.width), acc.height + s.height)
            })
    }

    fn paint(
        &self,
        bounds: Bounds<Pixels>,
        line_height: Pixels,
        align: TextAlign,
        outline: f32,
        window: &mut Window,
        cx: &mut App,
    ) {
        const AROUND: [(f32, f32); 8] = [
            (-1.0, -1.0),
            (0.0, -1.0),
            (1.0, -1.0),
            (-1.0, 0.0),
            (1.0, 0.0),
            (-1.0, 1.0),
            (0.0, 1.0),
            (1.0, 1.0),
        ];
        let offsets = AROUND
            .iter()
            .map(|&(x, y)| (Some(&self.outline), x * outline, y * outline))
            .chain([(None, 0.0, 0.0)]);
        for (outline, dx, dy) in offsets {
            let lines = outline.unwrap_or(&self.text);
            let mut y = bounds.origin.y + px(dy);
            for (line, measure) in lines.iter().zip(&self.text) {
                let origin = point(bounds.origin.x + px(dx), y);
                let line_bounds = Bounds::new(origin, size(bounds.size.width, line_height));
                // Painting only fails when a glyph cannot be rasterized;
                // the rest of the cue is still worth drawing.
                let _ = line.paint(origin, line_height, align, Some(line_bounds), window, cx);
                y += measure.size(line_height).height;
            }
        }
    }
}

fn to_hsla(c: Rgba) -> Hsla {
    gpui::Rgba {
        r: f32::from(c.r) / 255.0,
        g: f32::from(c.g) / 255.0,
        b: f32::from(c.b) / 255.0,
        a: f32::from(c.a) / 255.0,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_convert() {
        let red = to_hsla(Rgba {
            r: 255,
            g: 0,
            b: 0,
            a: 128,
        });
        assert!(red.h.abs() < 1e-6 && (red.s - 1.0).abs() < 1e-6);
        assert!((red.a - 128.0 / 255.0).abs() < 1e-6);
    }

    #[test]
    fn anchors_place_the_named_point() {
        assert_eq!(anchor(HAlign::Center, px(100.0)), px(50.0));
        assert_eq!(anchor(HAlign::Right, px(100.0)), px(100.0));
        assert_eq!(vanchor(VAlign::Top, px(40.0)), px(0.0));
        assert_eq!(vanchor(VAlign::Bottom, px(40.0)), px(40.0));
    }
}
