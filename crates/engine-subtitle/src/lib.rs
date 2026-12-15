//! Subtitles for `cadence-engine`.
//!
//! A subtitle becomes [`Cue`]s, each shown from `start` to `end` with a
//! placement on the picture: a piece of styled [`Text`], or for bitmap
//! formats a [`SubtitleImage`]. Drawing them is the host's business (a UI
//! framework draws text far better than a video engine could); the cue says
//! what to draw, where and how it is emphasised.
//!
//! Sources:
//!
//! * **Tracks in a container**, one packet at a time ([`Decoder`]):
//!   Matroska `S_TEXT/UTF8` (SubRip), `S_TEXT/ASS` and `S_TEXT/SSA`,
//!   `S_TEXT/WEBVTT`; MP4 `tx3g` (3GPP timed text, "mov_text") and `wvtt`;
//!   the bitmap formats Matroska `S_HDMV/PGS` (Blu-ray) and `S_VOBSUB` (DVD).
//! * **Files** next to the video ([`parse_file`], [`load_file_tracks`]):
//!   `.srt`, `.ass`/`.ssa`, `.vtt`, and the bitmap `.sup` (PGS) and
//!   `.idx` + `.sub` (VobSub; one track per language of the `.idx`). Text
//!   files in UTF-8 and UTF-16 (with a byte-order mark) are read exactly;
//!   other text files are taken to be in a legacy code page (CP1251,
//!   CP1252, Shift_JIS, ...), detected from their content.
//!
//! [`CueStore`] keeps the cues of several tracks and answers "what is on
//! screen at time t".
//!
//! # What is kept of ASS
//!
//! Advanced SubStation Alpha can do typesetting (karaoke, transforms,
//! vector drawings, per-glyph positioning). That needs a renderer like
//! libass. The engine keeps what a text renderer can use: bold, italic,
//! underline, strike-out and colour per span, the alignment, an explicit
//! `\pos`, the style's font size relative to the picture, and the layer.
//! Drawings are dropped.

mod ass;
mod bitmap;
mod markup;
mod mp4;
mod pgs;
mod sidecar;
mod srt;
mod store;
mod vobsub;
mod vtt;

use std::sync::Arc;
use std::time::Duration;

use engine_core::{Rational, Timestamp};
use engine_media::{CodecId, Packet, StreamInfo};

pub use bitmap::SubtitleImage;
pub use sidecar::{SidecarFile, describe as describe_sidecar, find_sidecar_files};
pub use store::{CueStore, TrackId};

/// Errors while reading subtitles.
#[derive(Debug, thiserror::Error)]
pub enum SubtitleError {
    #[error("unsupported subtitle format: {0}")]
    Unsupported(String),
    #[error("invalid subtitle data: {0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, SubtitleError>;

/// An sRGB colour with alpha (255 is opaque).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const WHITE: Self = Self::rgb(255, 255, 255);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
}

/// Emphasis of a [`Span`]. The default is plain text in the host's colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SpanStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    /// `None`: the host's subtitle colour (usually white).
    pub color: Option<Rgba>,
}

/// A run of text with one style. Line breaks are `'\n'` inside the text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    pub text: String,
    pub style: SpanStyle,
}

/// Styled text: spans in reading order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Text {
    pub spans: Vec<Span>,
}

impl Text {
    /// Unstyled text.
    pub fn plain(text: impl Into<String>) -> Self {
        let mut t = Self::default();
        t.push(&text.into(), SpanStyle::default());
        t
    }

    /// The text without styling.
    pub fn to_plain(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.spans.iter().all(|s| s.text.is_empty())
    }

    /// Appends `text`, merging it into the last span if the style is the same.
    pub(crate) fn push(&mut self, text: &str, style: SpanStyle) {
        if text.is_empty() {
            return;
        }
        match self.spans.last_mut() {
            Some(last) if last.style == style => last.text.push_str(text),
            _ => self.spans.push(Span {
                text: text.to_owned(),
                style,
            }),
        }
    }

    /// Removes blank lines at the start and end, and spaces around line
    /// breaks there.
    pub(crate) fn trim(mut self) -> Self {
        while let Some(first) = self.spans.first_mut() {
            let t = first.text.trim_start_matches(['\n', ' ', '\r']);
            if t.is_empty() {
                self.spans.remove(0);
            } else {
                first.text = t.to_owned();
                break;
            }
        }
        while let Some(last) = self.spans.last_mut() {
            let t = last.text.trim_end_matches(['\n', ' ', '\r']);
            if t.is_empty() {
                self.spans.pop();
            } else {
                last.text = t.to_owned();
                break;
            }
        }
        self
    }
}

/// Horizontal placement of a cue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HAlign {
    Left,
    #[default]
    Center,
    Right,
}

/// Vertical placement of a cue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VAlign {
    Top,
    Middle,
    #[default]
    Bottom,
}

/// Where a cue sits on the picture. The default is bottom centre.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Placement {
    pub horizontal: HAlign,
    pub vertical: VAlign,
    /// An explicit anchor point as fractions of the picture's width and
    /// height (ASS `\pos`); the alignment then says which point of the text
    /// sits there. `None`: placed by alignment near the picture's edges.
    pub position: Option<(f32, f32)>,
}

impl Placement {
    /// From a numeric-keypad alignment (ASS `\an`): 1-3 bottom, 4-6 middle,
    /// 7-9 top; left, centre, right. Other values give the default.
    pub fn from_numpad(n: u32) -> Self {
        if !(1..=9).contains(&n) {
            return Self::default();
        }
        let horizontal = match (n - 1) % 3 {
            0 => HAlign::Left,
            1 => HAlign::Center,
            _ => HAlign::Right,
        };
        let vertical = match (n - 1) / 3 {
            0 => VAlign::Bottom,
            1 => VAlign::Middle,
            _ => VAlign::Top,
        };
        Self {
            horizontal,
            vertical,
            position: None,
        }
    }
}

/// One subtitle: text or a picture shown from `start` (inclusive) to `end`
/// (exclusive).
#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub start: Duration,
    pub end: Duration,
    /// Empty for bitmap subtitles.
    pub text: Text,
    /// The picture of a bitmap subtitle (PGS, VobSub). Its placement is
    /// [`SubtitleImage::rect`]; `placement` then holds the same top-left
    /// corner for hosts that only look there.
    pub image: Option<Arc<SubtitleImage>>,
    pub placement: Placement,
    /// Font size as a fraction of the picture height, when the format says
    /// (ASS styles). `None`: the host's default size.
    pub size: Option<f32>,
    /// Drawing order: higher layers are drawn over lower ones.
    pub layer: i32,
}

impl Cue {
    /// A bottom-centred cue in the default style.
    pub fn new(start: Duration, end: Duration, text: Text) -> Self {
        Self {
            start,
            end,
            text,
            image: None,
            placement: Placement::default(),
            size: None,
            layer: 0,
        }
    }

    /// Shown at `t`.
    pub fn is_active(&self, t: Duration) -> bool {
        self.start <= t && t < self.end
    }

    /// Nothing to draw: no text and no picture.
    pub fn is_empty(&self) -> bool {
        self.image.is_none() && self.text.is_empty()
    }
}

/// Cues longer than this are cut when a track does not give a duration.
const DEFAULT_CUE_LENGTH: Duration = Duration::from_secs(5);

/// The subtitle formats of files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FileFormat {
    SubRip,
    Ass,
    WebVtt,
    /// PGS display sets with `PG` headers (`.sup`).
    Pgs,
    /// A VobSub index (`.idx`); the pictures are in the `.sub` beside it.
    VobSub,
}

impl FileFormat {
    /// The format of a file with this extension (case ignored).
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "srt" => Some(Self::SubRip),
            "ass" | "ssa" => Some(Self::Ass),
            "vtt" | "webvtt" => Some(Self::WebVtt),
            "sup" => Some(Self::Pgs),
            "idx" => Some(Self::VobSub),
            _ => None,
        }
    }

    /// The codec of tracks in this format.
    pub fn codec(self) -> CodecId {
        match self {
            Self::SubRip => CodecId::SubRip,
            Self::Ass => CodecId::Ass,
            Self::WebVtt => CodecId::WebVtt,
            Self::Pgs => CodecId::Pgs,
            Self::VobSub => CodecId::VobSub,
        }
    }

    /// Guesses from the first bytes of the text.
    fn sniff(text: &str) -> Option<Self> {
        let head = text.trim_start();
        if head.starts_with("WEBVTT") {
            Some(Self::WebVtt)
        } else if head.starts_with("[Script Info]") {
            Some(Self::Ass)
        } else if head.contains("-->") {
            Some(Self::SubRip)
        } else {
            None
        }
    }
}

/// Text of a subtitle file: UTF-8 (BOM optional) or UTF-16 with a BOM.
pub fn decode_text(bytes: &[u8]) -> String {
    let utf16 = |be: bool| {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if be {
                    u16::from_be_bytes([c[0], c[1]])
                } else {
                    u16::from_le_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [0xFF, 0xFE, ..] => utf16(false),
        [0xFE, 0xFF, ..] => utf16(true),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Text of a whole subtitle file, in whatever encoding it was saved.
///
/// A byte-order mark decides first (UTF-8, UTF-16LE/BE). Text that is valid
/// UTF-8 is taken as UTF-8. Anything else is a legacy code page (CP1251,
/// CP1252, Shift_JIS, GBK, ...): `chardetng` guesses which one from the
/// whole file and `encoding_rs` decodes it. Track packets do not go
/// through here: containers store subtitle text as UTF-8 (or UTF-16 with a
/// BOM in MP4), and single lines are too short to guess from.
pub fn decode_file_text(bytes: &[u8]) -> String {
    if matches!(
        bytes,
        [0xEF, 0xBB, 0xBF, ..] | [0xFF, 0xFE, ..] | [0xFE, 0xFF, ..]
    ) {
        return decode_text(bytes);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let mut detector = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
    detector.feed(bytes, true);
    let encoding = detector.guess(None, chardetng::Utf8Detection::Deny);
    encoding.decode_without_bom_handling(bytes).0.into_owned()
}

/// Parses a whole subtitle file. `format` comes from the extension when
/// known; otherwise it is guessed from the content. The text encoding is
/// detected ([`decode_file_text`]). Cues come out sorted by start time.
///
/// VobSub needs its `.sub` file as well: use [`load_file_tracks`].
pub fn parse_file(bytes: &[u8], format: Option<FileFormat>) -> Result<Vec<Cue>> {
    if format == Some(FileFormat::Pgs) || bytes.starts_with(b"PG") {
        return parse_sup(bytes);
    }
    if format == Some(FileFormat::VobSub) {
        return Err(SubtitleError::Unsupported(
            "a VobSub index needs its .sub file; load it from disk".into(),
        ));
    }
    let text = decode_file_text(bytes);
    let format = format
        .or_else(|| FileFormat::sniff(&text))
        .ok_or_else(|| SubtitleError::Unsupported("unknown subtitle file format".into()))?;
    let mut cues = match format {
        FileFormat::Ass => ass::parse_file(&text)?,
        FileFormat::WebVtt => vtt::parse(&text)?,
        _ => srt::parse(&text),
    };
    cues.retain(|c| c.end > c.start && !c.is_empty());
    cues.sort_by_key(|c| c.start);
    Ok(cues)
}

/// The cues of a `.sup` file: every display set ends where the next one
/// starts.
fn parse_sup(bytes: &[u8]) -> Result<Vec<Cue>> {
    let mut pgs = pgs::Pgs::default();
    let mut cues: Vec<Cue> = Vec::new();
    for (t, set) in pgs::sup_display_sets(bytes)? {
        let new = pgs.display_set(&set, t)?;
        vobsub::close_open(&mut cues, t);
        cues.extend(new);
    }
    vobsub::close_open(&mut cues, Duration::MAX);
    cues.retain(|c| c.end > c.start);
    cues.sort_by_key(|c| c.start);
    Ok(cues)
}

/// Reads and parses a subtitle file, choosing the format by extension.
/// For a VobSub index with several languages, the first one.
pub fn load_file(path: &std::path::Path) -> Result<Vec<Cue>> {
    Ok(load_file_tracks(path)?
        .into_iter()
        .next()
        .map(|t| t.cues)
        .unwrap_or_default())
}

/// One track of a subtitle file.
#[derive(Clone, Debug)]
pub struct FileTrack {
    /// The language the file states for the track (VobSub `id:`).
    pub language: Option<String>,
    pub cues: Vec<Cue>,
}

/// Reads a subtitle file and returns its tracks: one, except for a VobSub
/// index (`.idx`), which has one per language and reads its pictures from
/// the `.sub` file of the same name.
pub fn load_file_tracks(path: &std::path::Path) -> Result<Vec<FileTrack>> {
    load_file_tracks_with(path, |p| std::fs::read(p))
}

/// [`load_file_tracks`] with the file contents coming from `read`, for a
/// caller that does not want to wait for the disk without end.
pub fn load_file_tracks_with(
    path: &std::path::Path,
    mut read: impl FnMut(&std::path::Path) -> std::io::Result<Vec<u8>>,
) -> Result<Vec<FileTrack>> {
    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(FileFormat::from_extension);
    let bytes = read(path)?;
    if format != Some(FileFormat::VobSub) {
        return Ok(vec![FileTrack {
            language: None,
            cues: parse_file(&bytes, format)?,
        }]);
    }
    let mut sub = None;
    for extension in ["sub", "SUB"] {
        match read(&path.with_extension(extension)) {
            Ok(bytes) => {
                sub = Some(bytes);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let sub = sub.ok_or_else(|| {
        SubtitleError::Invalid(format!("{}: no .sub file beside it", path.display()))
    })?;
    Ok(vobsub::parse_files(&decode_file_text(&bytes), &sub)
        .into_iter()
        .map(|(language, mut cues)| {
            cues.retain(|c| c.end > c.start);
            cues.sort_by_key(|c| c.start);
            FileTrack { language, cues }
        })
        .collect())
}

/// Whether a track of this codec can be decoded.
pub fn is_supported(codec: &CodecId) -> bool {
    matches!(
        codec,
        CodecId::SubRip
            | CodecId::Ass
            | CodecId::WebVtt
            | CodecId::MovText
            | CodecId::Pgs
            | CodecId::VobSub
    )
}

/// Turns the packets of one subtitle track into cues.
///
/// Bitmap subtitles often say when they start but not when they end: the
/// next subtitle replaces them. The decoder holds such a cue until the next
/// packet of the track (or [`finish`](Self::finish)) gives its end, and
/// [`reset`](Self::reset) drops it when the demuxer jumps. A player shows
/// it meanwhile from [`open_cues`](Self::open_cues): a [`CueStore`] takes
/// such a cue (ending at `Duration::MAX`) as a placeholder that the ended
/// cue replaces.
#[derive(Debug)]
pub struct Decoder {
    kind: Kind,
    /// Cues still waiting for their end.
    open: Vec<Cue>,
}

#[derive(Debug)]
enum Kind {
    SubRip,
    Ass(Arc<ass::Header>),
    /// Matroska: the cue text is the block.
    WebVttText,
    /// MP4 `wvtt`: ISO BMFF boxes.
    WebVttBoxes,
    MovText,
    Pgs(pgs::Pgs),
    VobSub(vobsub::Header),
}

impl Decoder {
    /// A decoder for `stream`, or an error if its codec is not a supported
    /// subtitle format.
    pub fn new(stream: &StreamInfo) -> Result<Self> {
        let codec = &stream.codec;
        let kind = match &codec.codec {
            CodecId::SubRip => Kind::SubRip,
            CodecId::Ass => {
                let header = codec
                    .extra_data
                    .as_deref()
                    .map(decode_text)
                    .unwrap_or_default();
                Kind::Ass(Arc::new(ass::Header::parse(&header)))
            }
            CodecId::WebVtt if codec.codec_tag.as_deref() == Some("wvtt") => Kind::WebVttBoxes,
            CodecId::WebVtt => Kind::WebVttText,
            CodecId::MovText => Kind::MovText,
            CodecId::Pgs => Kind::Pgs(pgs::Pgs::default()),
            CodecId::VobSub => Kind::VobSub(vobsub::Header::parse(
                &codec
                    .extra_data
                    .as_deref()
                    .map(decode_text)
                    .unwrap_or_default(),
            )),
            other => {
                return Err(SubtitleError::Unsupported(other.name().to_owned()));
            }
        };
        Ok(Self {
            kind,
            open: Vec::new(),
        })
    }

    /// Forgets cues waiting for their end; call it when the demuxer seeks,
    /// as the next packet no longer follows the last one.
    pub fn reset(&mut self) {
        self.open.clear();
        if let Kind::Pgs(p) = &mut self.kind {
            p.reset();
        }
    }

    /// The cues shown until a later packet ends them, with `end` at
    /// `Duration::MAX`.
    pub fn open_cues(&self) -> &[Cue] {
        &self.open
    }

    /// The cues still waiting for their end, with the default length; call
    /// it at the end of the stream.
    pub fn finish(&mut self) -> Vec<Cue> {
        let mut open = std::mem::take(&mut self.open);
        vobsub::close_open(&mut open, Duration::MAX);
        open
    }

    /// Ends the open cues where a packet starting at `start` replaces them.
    fn close_open(&mut self, start: Duration) -> Vec<Cue> {
        let mut open = std::mem::take(&mut self.open);
        // A packet from before the open cues: the demuxer went back.
        if open.iter().any(|c| c.start > start) {
            return Vec::new();
        }
        vobsub::close_open(&mut open, start);
        open.retain(|c| c.end > c.start);
        open
    }

    /// The cues of one packet (none for an empty one, which in MP4 timed
    /// text marks a gap; several for MP4 WebVTT samples).
    pub fn decode(&mut self, packet: &Packet) -> Result<Vec<Cue>> {
        let Some(start) = packet.pts_timestamp().map(to_duration) else {
            return Ok(Vec::new());
        };
        let duration = packet
            .duration
            .filter(|&d| d > 0)
            .map(|d| to_duration(Timestamp::new(d, packet.time_base)));
        let end = start + duration.unwrap_or(DEFAULT_CUE_LENGTH);
        let bitmaps = match &mut self.kind {
            Kind::Pgs(p) => match p.push(&packet.data, start)? {
                Some(cues) => Some(Ok(cues)),
                // Part of a display set: nothing changes yet.
                None => return Ok(Vec::new()),
            },
            Kind::VobSub(h) => Some(h.decode(&packet.data, start)),
            _ => None,
        };
        if let Some(new) = bitmaps {
            let mut out = self.close_open(start);
            for mut cue in new? {
                if cue.end != Duration::MAX {
                    out.push(cue);
                } else if let Some(d) = duration {
                    cue.end = cue.start + d;
                    out.push(cue);
                } else {
                    self.open.push(cue);
                }
            }
            return Ok(out);
        }
        let cues = match &self.kind {
            Kind::SubRip => {
                let text = decode_text(&packet.data);
                let (text, placement) = markup::subrip(&text);
                let mut cue = Cue::new(start, end, text);
                cue.placement = placement;
                vec![cue]
            }
            Kind::Ass(header) => header
                .packet_event(&decode_text(&packet.data), start, end)
                .into_iter()
                .collect(),
            Kind::WebVttText => {
                let text = vtt::markup(&decode_text(&packet.data));
                vec![Cue::new(start, end, text)]
            }
            Kind::WebVttBoxes => mp4::wvtt(&packet.data, start, end)?,
            Kind::MovText => mp4::tx3g(&packet.data, start, end)?.into_iter().collect(),
            // Handled above.
            Kind::Pgs(_) | Kind::VobSub(_) => Vec::new(),
        };
        Ok(cues
            .into_iter()
            .filter(|c| c.end > c.start && !c.text.is_empty())
            .collect())
    }
}

/// A timestamp as a duration, negative times clamped to zero.
fn to_duration(t: Timestamp) -> Duration {
    let ns = t.rescale(Rational::NANOSECOND).ticks;
    Duration::from_nanos(u64::try_from(ns).unwrap_or(0))
}

/// `H:MM:SS.fff`-style times: hours optional, `sep` between seconds and
/// the fraction (`,` or `.`), the fraction any number of digits.
pub(crate) fn parse_time(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (whole, frac) = match s.rfind([',', '.']) {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, ""),
    };
    let mut secs = 0u64;
    let mut parts = 0;
    for p in whole.split(':') {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        secs = secs.checked_mul(60)?.checked_add(p.parse::<u64>().ok()?)?;
        parts += 1;
    }
    if !(1..=3).contains(&parts) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Fraction digits beyond nanoseconds are ignored.
    let digits = &frac[..frac.len().min(9)];
    let nanos = if digits.is_empty() {
        0
    } else {
        digits.parse::<u32>().ok()? * 10u32.pow(9 - digits.len() as u32)
    };
    Some(Duration::new(secs, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_in_every_spelling() {
        let ms = Duration::from_millis;
        assert_eq!(parse_time("00:00:01,500"), Some(ms(1500)));
        assert_eq!(parse_time("01:02:03.004"), Some(ms(3_723_004)));
        assert_eq!(parse_time("0:00:05.12"), Some(ms(5120)));
        assert_eq!(parse_time("02:03.250"), Some(ms(123_250)));
        assert_eq!(parse_time(" 7 "), Some(ms(7000)));
        assert_eq!(parse_time("1:x:00"), None);
        assert_eq!(parse_time(""), None);
    }

    #[test]
    fn numpad_alignment() {
        let p = Placement::from_numpad(7);
        assert_eq!((p.horizontal, p.vertical), (HAlign::Left, VAlign::Top));
        let p = Placement::from_numpad(6);
        assert_eq!((p.horizontal, p.vertical), (HAlign::Right, VAlign::Middle));
        assert_eq!(Placement::from_numpad(0), Placement::default());
    }

    #[test]
    fn text_encodings() {
        assert_eq!(decode_text(b"\xEF\xBB\xBFhi"), "hi");
        assert_eq!(decode_text(&[0xFF, 0xFE, b'h', 0, b'i', 0]), "hi");
        assert_eq!(decode_text(&[0xFE, 0xFF, 0, b'h', 0, b'i']), "hi");
        assert_eq!(decode_text(b"caf\xE9"), "caf\u{FFFD}");
    }

    #[test]
    fn files_in_legacy_code_pages_are_detected() {
        let (cp1251, _, _) = encoding_rs::WINDOWS_1251.encode(
            "1\n00:00:01,000 --> 00:00:02,000\nПривет, как дела? Это проверка кодировки.\n",
        );
        let text = decode_file_text(&cp1251);
        assert!(text.contains("Привет, как дела?"), "{text}");
        let cues = parse_file(&cp1251, Some(FileFormat::SubRip));
        assert_eq!(cues.map(|c| c.len()).ok(), Some(1));

        let (latin, _, _) =
            encoding_rs::WINDOWS_1252.encode("Déjà vu: où est le café? Ça va très bien.");
        assert_eq!(
            decode_file_text(&latin),
            "Déjà vu: où est le café? Ça va très bien."
        );
        // UTF-8 and BOM-marked text are untouched.
        assert_eq!(decode_file_text("Привет".as_bytes()), "Привет");
        assert_eq!(decode_file_text(b"\xEF\xBB\xBFhi"), "hi");
    }

    #[test]
    fn format_from_extension_or_content() {
        assert_eq!(FileFormat::from_extension("SRT"), Some(FileFormat::SubRip));
        assert_eq!(FileFormat::from_extension("ssa"), Some(FileFormat::Ass));
        let cues = parse_file(b"WEBVTT\n\n00:01.000 --> 00:02.000\nHi\n", None);
        assert!(cues.is_ok_and(|c| c.len() == 1));
        assert!(parse_file(b"hello", None).is_err());
    }
}
