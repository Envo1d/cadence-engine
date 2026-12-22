//! Drawing subtitle cues over the picture.
//!
//! Cues are laid out with gpui's text system: wrapped to the picture's
//! width, in the [`SubtitleStyle`]'s colour unless a span says otherwise,
//! with an outline so they stay readable on any picture. gpui has no
//! stroked text, so the outline is the text painted eight times, offset
//! around the glyphs, under the text itself. A shadow is painted the same
//! way below both, its blur being many faint copies spread over a disc. A
//! handful of lines a frame makes that cheap.
//!
//! Bitmap subtitles (PGS, VobSub) are pictures: each is expanded to BGRA
//! once, when its cue comes on screen, and drawn as a gpui image scaled
//! from the canvas it was authored for onto the picture. The style does not
//! apply to them.

use std::sync::Arc;

use cadence::{Cue, HAlign, Placement, Rgba, Span, SubtitleImage, VAlign};
use gpui::{
    App, Bounds, Corners, FontStyle, FontWeight, Hsla, Pixels, RenderImage, SharedString,
    StrikethroughStyle, TextAlign, TextRun, UnderlineStyle, Window, WrappedLine, black, fill,
    point, px, size, white,
};

/// Smallest font size drawn, in logical pixels.
const MIN_FONT_SIZE: f32 = 10.0;
/// Underline and strikeout thickness as a fraction of the font size.
const DECORATION: f32 = 0.07;

/// Copies of the text that make up a blurred shadow.
const SHADOW_COPIES: u8 = 24;
/// Strongest opacity of a blurred shadow: fully opaque copies would add up
/// to a hard edge.
const MAX_BLURRED_OPACITY: f32 = 0.98;

/// A shadow under subtitle text ([`SubtitleStyle::shadow`]). Distances are
/// fractions of the font size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SubtitleShadow {
    /// Its opacity also scales with the text's. Default black at 80%.
    pub color: Hsla,
    /// How far right of the text it falls; negative is left. Default `0.06`.
    pub offset_x: f32,
    /// How far below the text it falls; negative is above. Default `0.06`.
    pub offset_y: f32,
    /// How far its edge is softened; `0.0` for a hard shadow. Default
    /// `0.05`.
    pub blur: f32,
}

impl Default for SubtitleShadow {
    fn default() -> Self {
        Self {
            color: black().opacity(0.8),
            offset_x: 0.06,
            offset_y: 0.06,
            blur: 0.05,
        }
    }
}

impl SubtitleShadow {
    /// Like [`SubtitleStyle::sanitized`]; offsets may be negative.
    fn sanitized(self) -> Self {
        let d = Self::default();
        let finite = |v: f32, default: f32| if v.is_finite() { v } else { default };
        Self {
            color: self.color,
            offset_x: finite(self.offset_x, d.offset_x),
            offset_y: finite(self.offset_y, d.offset_y),
            blur: if self.blur >= 0.0 {
                finite(self.blur, d.blur)
            } else {
                d.blur
            },
        }
    }

    /// Where to paint copies of text of `font_size` to make this shadow,
    /// relative to the text, when an outline `outline` pixels wide
    /// surrounds it: the shadow is the outlined text's, or it would hide
    /// under the outline.
    fn copies(&self, font_size: f32, outline: f32) -> Offsets {
        let (x, y) = (font_size * self.offset_x, font_size * self.offset_y);
        let radius = font_size * self.blur + outline;
        if radius <= 0.0 {
            return vec![(x, y)];
        }
        // A sunflower spiral covers the disc evenly.
        let golden_angle = std::f32::consts::PI * (3.0 - 5.0_f32.sqrt());
        (0..SHADOW_COPIES)
            .map(|i| {
                let i = f32::from(i);
                let r = radius * ((i + 0.5) / f32::from(SHADOW_COPIES)).sqrt();
                let (sin, cos) = (i * golden_angle).sin_cos();
                (x + r * cos, y + r * sin)
            })
            .collect()
    }

    /// The colour of each of `copies` copies, so that where all of them
    /// overlap they add up to the shadow's opacity.
    fn copy_color(&self, copies: usize) -> Hsla {
        if copies <= 1 {
            return self.color;
        }
        let a = self.color.a.clamp(0.0, MAX_BLURRED_OPACITY);
        Hsla {
            a: 1.0 - (1.0 - a).powf(1.0 / copies as f32),
            ..self.color
        }
    }
}

/// How [`video_view`](crate::video_view) draws text subtitles (SRT, ASS,
/// WebVTT, mov_text). Set it with
/// [`VideoPlayer::set_subtitle_style`](crate::VideoPlayer::set_subtitle_style).
///
/// Sizes and distances are fractions of the picture (the rectangle the
/// video occupies, without the letterbox bars), so subtitles keep their
/// proportions when the window is resized.
///
/// ```ignore
/// let style = cadence_gpui::SubtitleStyle {
///     font_family: Some("Segoe UI".into()),
///     font_size: 0.06,
///     color: gpui::yellow(),
///     background: Some(gpui::black().opacity(0.6)),
///     outline_width: 0.0,
///     margin_vertical: 0.1,
///     ..Default::default()
/// };
/// video.update(cx, |v, cx| v.set_subtitle_style(style, cx));
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleStyle {
    /// Font family. `None`: the window's text style, so a `font_family` set
    /// on an element around the video view applies.
    pub font_family: Option<SharedString>,
    /// Font size as a fraction of the picture height, for cues whose file
    /// gives none (everything but ASS styles). Default `0.055`.
    pub font_size: f32,
    /// Multiplies every font size, including sizes an ASS file gives: one
    /// knob for "bigger subtitles". Default `1.0`.
    pub scale: f32,
    /// Line height as a multiple of the font size. Default `1.2`.
    pub line_spacing: f32,
    /// Colour of text whose span has none. Default white.
    pub color: Hsla,
    /// Outline colour; it fades with the text it surrounds. Default black.
    pub outline_color: Hsla,
    /// Outline width as a fraction of the font size; `0.0` for none.
    /// Default `0.07`.
    pub outline_width: f32,
    /// A shadow under the text and its outline. It combines with both the
    /// outline and the background; for a shadow alone set `outline_width`
    /// to `0.0`. Default `None`.
    pub shadow: Option<SubtitleShadow>,
    /// A box drawn behind each cue. Default `None`.
    pub background: Option<Hsla>,
    /// Space between a cue's text and the edge of its background, as a
    /// fraction of the font size. Default `0.25`.
    pub background_padding: f32,
    /// Distance from the picture's left and right edges, as a fraction of
    /// the picture height. Default `0.05`.
    pub margin_horizontal: f32,
    /// Distance from the picture's top and bottom edges, as a fraction of
    /// the picture height; raise it to lift bottom subtitles off the edge.
    /// Default `0.05`.
    pub margin_vertical: f32,
    /// Honour the file's own styling: span colours, ASS font sizes and cue
    /// placement. `false` draws every cue in this style, bottom centred
    /// (bold, italic, underline and strikeout are kept). Default `true`.
    pub file_styles: bool,
}

impl Default for SubtitleStyle {
    fn default() -> Self {
        Self {
            font_family: None,
            font_size: 0.055,
            scale: 1.0,
            line_spacing: 1.2,
            color: white(),
            outline_color: black(),
            outline_width: 0.07,
            shadow: None,
            background: None,
            background_padding: 0.25,
            margin_horizontal: 0.05,
            margin_vertical: 0.05,
            file_styles: true,
        }
    }
}

impl SubtitleStyle {
    /// The style with every number that is negative, NaN or infinite
    /// replaced by its default, so a bad value cannot break the layout.
    fn sanitized(&self) -> Self {
        let d = Self::default();
        let ok = |v: f32, default: f32| {
            if v.is_finite() && v >= 0.0 {
                v
            } else {
                default
            }
        };
        Self {
            font_size: ok(self.font_size, d.font_size),
            scale: ok(self.scale, d.scale),
            line_spacing: ok(self.line_spacing, d.line_spacing),
            outline_width: ok(self.outline_width, d.outline_width),
            shadow: self.shadow.map(SubtitleShadow::sanitized),
            background_padding: ok(self.background_padding, d.background_padding),
            margin_horizontal: ok(self.margin_horizontal, d.margin_horizontal),
            margin_vertical: ok(self.margin_vertical, d.margin_vertical),
            ..self.clone()
        }
    }

    /// The font size of `cue` in logical pixels on a picture `height`
    /// pixels high.
    fn font_size_of(&self, cue: &Cue, height: f32) -> f32 {
        let size = match cue.size {
            Some(size) if self.file_styles => size,
            _ => self.font_size,
        };
        (size * self.scale * height).max(MIN_FONT_SIZE)
    }

    /// Where `cue` goes: its own placement, or bottom centre when the
    /// file's styling is ignored.
    fn placement_of(&self, cue: &Cue) -> Placement {
        if self.file_styles {
            cue.placement
        } else {
            Placement::default()
        }
    }
}

/// Draws `cues` (lowest layer first) over `picture`, the rectangle the
/// video occupies.
pub(crate) fn paint(
    picture: Bounds<Pixels>,
    cues: &[Cue],
    style: &SubtitleStyle,
    window: &mut Window,
    cx: &mut App,
) {
    let height = f32::from(picture.size.height);
    let width = f32::from(picture.size.width);
    if height <= 0.0 || width <= 0.0 {
        return;
    }
    let style = style.sanitized();
    let margin_x = (style.margin_horizontal * height).round();
    let margin_y = (style.margin_vertical * height).round();
    // Cues placed by alignment alone stack away from their edge, so two
    // at once (dialogue of two speakers, a sign) do not overlap.
    let mut stacked = Stacked::default();
    for cue in cues.iter().filter(|c| !c.text.is_empty()) {
        let font_size = style.font_size_of(cue, height);
        let line_height = px((font_size * style.line_spacing).round().max(1.0));
        let pad = match style.background {
            Some(_) => (font_size * style.background_padding).round(),
            None => 0.0,
        };
        let wrap = px((width - 2.0 * (margin_x + pad)).max(font_size));
        let outline =
            (style.outline_width > 0.0).then(|| (font_size * style.outline_width).max(1.0));
        let shadow = style
            .shadow
            .map(|s| (s, s.copies(font_size, outline.unwrap_or(0.0))));
        let under = Under {
            outline: outline.map(|width| (style.outline_color, width)),
            shadow: shadow
                .as_ref()
                .map(|(s, copies)| (s.copy_color(copies.len()), copies.as_slice())),
        };
        let Some(text) = Shaped::new(&cue.text.spans, px(font_size), wrap, &style, &under, window)
        else {
            continue;
        };
        let inner = text.size(line_height);
        // The block is the text plus its background's padding.
        let block = size(inner.width + px(2.0 * pad), inner.height + px(2.0 * pad));
        let p = style.placement_of(cue);
        let left = match p.position {
            Some((x, _)) => picture.origin.x + px(x * width) - anchor(p.horizontal, block.width),
            None => match p.horizontal {
                HAlign::Left => picture.origin.x + px(margin_x),
                HAlign::Center => picture.origin.x + (picture.size.width - block.width) / 2.0,
                HAlign::Right => picture.origin.x + picture.size.width - px(margin_x) - block.width,
            },
        };
        let top = match p.position {
            Some((_, y)) => picture.origin.y + px(y * height) - vanchor(p.vertical, block.height),
            None => match p.vertical {
                VAlign::Top => {
                    let top = picture.origin.y + px(margin_y) + stacked.top;
                    stacked.top += block.height;
                    top
                }
                VAlign::Middle => picture.origin.y + (picture.size.height - block.height) / 2.0,
                VAlign::Bottom => {
                    stacked.bottom += block.height;
                    picture.origin.y + picture.size.height - px(margin_y) - stacked.bottom
                }
            },
        };
        if let Some(background) = style.background {
            window.paint_quad(fill(Bounds::new(point(left, top), block), background));
        }
        let bounds = Bounds::new(point(left + px(pad), top + px(pad)), inner);
        let align = match p.horizontal {
            HAlign::Left => TextAlign::Left,
            HAlign::Center => TextAlign::Center,
            HAlign::Right => TextAlign::Right,
        };
        text.paint(bounds, line_height, align, window, cx);
    }
}

/// The gpui images of the subtitle pictures on screen.
#[derive(Default)]
pub(crate) struct Pictures {
    shown: Vec<(Arc<SubtitleImage>, Arc<RenderImage>)>,
}

/// A subtitle picture to draw: its rectangle as fractions of the picture
/// (see [`SubtitleImage::rect`]) and its image.
pub(crate) struct Placed {
    rect: [f32; 4],
    image: Arc<RenderImage>,
}

impl Pictures {
    /// The pictures of `cues`, converting the new ones; images of pictures
    /// no longer shown go to `retired` (to be dropped from the atlas).
    pub(crate) fn update(
        &mut self,
        cues: &[Cue],
        retired: &mut Vec<Arc<RenderImage>>,
    ) -> Vec<Placed> {
        let mut shown = Vec::new();
        let mut placed = Vec::new();
        for picture in cues.iter().filter_map(|c| c.image.as_ref()) {
            let image = match self.shown.iter().position(|(p, _)| p == picture) {
                Some(i) => self.shown.swap_remove(i).1,
                None => match to_render_image(picture) {
                    Some(image) => image,
                    // Corrupt run-length data: nothing to draw.
                    None => continue,
                },
            };
            placed.push(Placed {
                rect: picture.rect(),
                image: image.clone(),
            });
            shown.push((picture.clone(), image));
        }
        retired.extend(self.shown.drain(..).map(|(_, image)| image));
        self.shown = shown;
        placed
    }
}

/// A subtitle picture as a gpui image (whose buffers are BGRA, straight
/// alpha).
fn to_render_image(picture: &SubtitleImage) -> Option<Arc<RenderImage>> {
    let mut pixels = picture.to_rgba().ok()?;
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(picture.width, picture.height, pixels)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Draws subtitle pictures over `picture`, the rectangle the video
/// occupies.
pub(crate) fn paint_pictures(picture: Bounds<Pixels>, placed: &[Placed], window: &mut Window) {
    let (width, height) = (picture.size.width, picture.size.height);
    for p in placed {
        let [x, y, w, h] = p.rect;
        let bounds = Bounds::new(
            point(picture.origin.x + width * x, picture.origin.y + height * y),
            size(width * w, height * h),
        );
        // Fails only when the atlas is full; the next frame tries again.
        let _ = window.paint_image(
            bounds,
            bounds,
            Corners::default(),
            p.image.clone(),
            0,
            false,
        );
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

/// The eight directions the outline is painted in.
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

/// Where copies of a text are painted, in pixels relative to it.
type Offsets = Vec<(f32, f32)>;

/// What is painted under a cue's text.
struct Under<'a> {
    /// Colour and width in pixels.
    outline: Option<(Hsla, f32)>,
    /// Colour and offsets in pixels of each copy.
    shadow: Option<(Hsla, &'a [(f32, f32)])>,
}

impl Under<'_> {
    /// Colour and offsets of each layer, bottom first: the shadow, then
    /// the outline.
    fn layers(&self) -> Vec<(Hsla, Offsets)> {
        let shadow = self.shadow.map(|(color, copies)| (color, copies.to_vec()));
        let outline = self
            .outline
            .map(|(color, width)| (color, AROUND.map(|(x, y)| (x * width, y * width)).to_vec()));
        shadow.into_iter().chain(outline).collect()
    }
}

/// A cue's text shaped in its colours, and again in the colour of each
/// layer under it.
struct Shaped {
    text: Vec<WrappedLine>,
    /// Bottom first, each with the offsets it is painted at.
    under: Vec<(Vec<WrappedLine>, Offsets)>,
}

impl Shaped {
    fn new(
        spans: &[Span],
        font_size: Pixels,
        wrap: Pixels,
        style: &SubtitleStyle,
        under: &Under<'_>,
        window: &Window,
    ) -> Option<Self> {
        let mut font = window.text_style().font();
        if let Some(family) = &style.font_family {
            font.family = family.clone();
        }
        let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
        let decoration = (font_size * DECORATION).max(px(1.0));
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
                let color = match s.style.color {
                    Some(c) if style.file_styles => to_hsla(c),
                    _ => style.color,
                };
                TextRun {
                    len: s.text.len(),
                    font,
                    color,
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
        let system = window.text_system();
        let shape = |runs: &[TextRun]| {
            system
                .shape_text(joined.clone().into(), font_size, runs, Some(wrap), None)
                .ok()
                .map(|lines| lines.into_vec())
        };
        let under = under
            .layers()
            .into_iter()
            .map(|(color, offsets)| {
                let runs: Vec<TextRun> = runs
                    .iter()
                    .map(|r| TextRun {
                        color: faded(color, r.color),
                        ..r.clone()
                    })
                    .collect();
                Some((shape(&runs)?, offsets))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            text: shape(&runs)?,
            under,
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
        window: &mut Window,
        cx: &mut App,
    ) {
        let under = self
            .under
            .iter()
            .flat_map(|(lines, offsets)| offsets.iter().map(move |&(x, y)| (lines, x, y)));
        for (lines, dx, dy) in under.chain([(&self.text, 0.0, 0.0)]) {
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

/// The colour of an outline or shadow under text of colour `text`: it fades
/// with the text, so its opacity is scaled by the text's.
fn faded(color: Hsla, text: Hsla) -> Hsla {
    Hsla {
        a: color.a * text.a,
        ..color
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
    fn outline_fades_with_the_text() {
        let c = faded(black(), white().opacity(0.5));
        assert!((c.a - 0.5).abs() < 1e-6);
        let c = faded(black().opacity(0.5), white().opacity(0.5));
        assert!((c.a - 0.25).abs() < 1e-6);
    }

    #[test]
    fn a_hard_shadow_is_one_offset_copy() {
        let shadow = SubtitleShadow {
            offset_x: 0.1,
            offset_y: -0.2,
            blur: 0.0,
            ..Default::default()
        };
        assert_eq!(shadow.copies(50.0, 0.0), [(5.0, -10.0)]);
        assert_eq!(shadow.copy_color(1), shadow.color);
    }

    #[test]
    fn a_blurred_shadow_spreads_around_its_offset() {
        let shadow = SubtitleShadow {
            offset_x: 0.1,
            offset_y: 0.1,
            blur: 0.04,
            ..Default::default()
        };
        // Blur 2 px; an outline of 3 px widens the shadow to 5 px.
        for (outline, radius) in [(0.0, 2.0), (3.0, 5.0)] {
            let copies = shadow.copies(50.0, outline);
            let n = copies.len() as f32;
            let far = copies
                .iter()
                .map(|(x, y)| (x - 5.0).hypot(y - 5.0))
                .fold(0.0, f32::max);
            assert!(far <= radius && far > radius * 0.9, "{far}");
            let (x, y) = copies
                .iter()
                .fold((0.0, 0.0), |(a, b), (x, y)| (a + x / n, b + y / n));
            assert!((x - 5.0).hypot(y - 5.0) < 0.1 * radius, "{x} {y}");
        }
        // All copies on top of each other reach the shadow's opacity.
        let n = shadow.copies(50.0, 0.0).len();
        let through = (1.0 - shadow.copy_color(n).a).powi(n as i32);
        assert!((1.0 - through - shadow.color.a).abs() < 1e-3);
    }

    #[test]
    fn the_shadow_lies_under_the_outline() {
        let copies = [(4.0, 4.0)];
        let both = Under {
            outline: Some((black(), 2.0)),
            shadow: Some((white(), &copies)),
        }
        .layers();
        assert_eq!(both.len(), 2);
        assert_eq!(both[0], (white(), copies.to_vec()));
        assert_eq!(both[1].0, black());
        assert!(both[1].1.contains(&(-2.0, 2.0)));
        let none = Under {
            outline: None,
            shadow: None,
        };
        assert!(none.layers().is_empty());
    }

    #[test]
    fn bad_shadow_numbers_fall_back_to_defaults() {
        let d = SubtitleShadow::default();
        let style = SubtitleStyle {
            shadow: Some(SubtitleShadow {
                offset_x: f32::NAN,
                offset_y: -0.1,
                blur: -1.0,
                ..d
            }),
            ..Default::default()
        }
        .sanitized();
        let s = style.shadow.unwrap_or_default();
        assert_eq!((s.offset_x, s.offset_y, s.blur), (d.offset_x, -0.1, d.blur));
    }

    #[test]
    fn bad_style_numbers_fall_back_to_defaults() {
        let d = SubtitleStyle::default();
        let bad = SubtitleStyle {
            font_size: f32::NAN,
            scale: -1.0,
            line_spacing: f32::INFINITY,
            outline_width: 0.0,
            margin_vertical: 0.2,
            ..d.clone()
        }
        .sanitized();
        assert_eq!(bad.font_size, d.font_size);
        assert_eq!(bad.scale, d.scale);
        assert_eq!(bad.line_spacing, d.line_spacing);
        // Zero and ordinary values are kept.
        assert_eq!(bad.outline_width, 0.0);
        assert_eq!(bad.margin_vertical, 0.2);
    }

    fn ass_cue() -> Cue {
        let mut cue = Cue::new(
            std::time::Duration::ZERO,
            std::time::Duration::from_secs(1),
            cadence::Text::plain("hi"),
        );
        cue.size = Some(0.1);
        cue.placement = Placement::from_numpad(8);
        cue
    }

    #[test]
    fn file_styles_can_be_ignored() {
        let cue = ass_cue();
        let honour = SubtitleStyle::default();
        assert!((honour.font_size_of(&cue, 1000.0) - 100.0).abs() < 1e-3);
        assert_eq!(honour.placement_of(&cue).vertical, VAlign::Top);
        let own = SubtitleStyle {
            file_styles: false,
            font_size: 0.04,
            ..Default::default()
        };
        assert!((own.font_size_of(&cue, 1000.0) - 40.0).abs() < 1e-3);
        assert_eq!(own.placement_of(&cue), Placement::default());
    }

    #[test]
    fn scale_applies_to_every_size() {
        let style = SubtitleStyle {
            scale: 2.0,
            ..Default::default()
        };
        assert!((style.font_size_of(&ass_cue(), 1000.0) - 200.0).abs() < 1e-3);
        // Tiny pictures still get a readable minimum.
        assert_eq!(style.font_size_of(&ass_cue(), 10.0), MIN_FONT_SIZE);
    }

    #[test]
    fn anchors_place_the_named_point() {
        assert_eq!(anchor(HAlign::Center, px(100.0)), px(50.0));
        assert_eq!(anchor(HAlign::Right, px(100.0)), px(100.0));
        assert_eq!(vanchor(VAlign::Top, px(40.0)), px(0.0));
        assert_eq!(vanchor(VAlign::Bottom, px(40.0)), px(40.0));
    }
}
