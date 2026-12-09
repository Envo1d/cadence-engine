//! Parsing of a `trak` box into stream information and a flat sample table.

use std::sync::Arc;

use engine_core::{
    ColorInfo, ColorPrimaries, ColorRange, ContentLightLevel, MasteringDisplay, MatrixCoefficients,
    Rational, TransferFunction,
};
use engine_media::{
    AudioParams, CodecId, CodecParameters, MediaParams, MediaType, PcmEncoding, Rotation,
    StreamInfo, VideoParams,
};

use super::boxes::{Boxes, FMT, FourCc, find, fourcc_str, full_box};
use crate::codec_config::{SliceReader, parse_aac_config};
use crate::{DemuxError, Result};

/// Upper bound on samples per track. A 24-hour 60 fps video has ~5.2 M
/// samples; anything far beyond this is a corrupt or hostile file.
pub(super) const MAX_SAMPLES: u64 = 50_000_000;

/// One sample (= one packet) of a track, fully resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sample {
    pub(super) offset: u64,
    pub(super) size: u32,
    pub(super) duration: u32,
    pub(super) dts: i64,
    pub(super) pts: i64,
    pub(super) keyframe: bool,
}

#[derive(Debug)]
pub(super) struct Track {
    pub(super) info: StreamInfo,
    pub(super) samples: Vec<Sample>,
    timing: Timing,
    /// The `tkhd` "track enabled" flag (see [`super::mark_defaults`]).
    pub(super) enabled: bool,
}

/// What `Track::finish` needs to derive the stream information again after
/// movie fragments added samples.
#[derive(Debug, Clone, Copy)]
struct Timing {
    track_id: u32,
    timescale: u32,
    edit: Edit,
    /// `mdhd` duration, in media ticks.
    media_duration: u64,
    /// Samples listed in `moov`; the ones after came from fragments.
    indexed: usize,
    /// The sample description gave a bit rate; do not estimate one.
    bit_rate_known: bool,
}

struct SampleDescription {
    codec: CodecParameters,
    /// For PCM: bytes per sample frame (all channels), used for chunk packing.
    pcm_frame_bytes: Option<u32>,
}

/// Parses one `trak`. Returns `Ok(None)` for tracks without samples or with
/// an unusable timescale, which are skipped rather than failing the file.
/// In a `fragmented` file (`moov` has `mvex`) a track without samples is
/// kept: its samples come from the movie fragments.
pub(super) fn parse_trak(
    trak: &[u8],
    index: usize,
    movie_timescale: u32,
    fragmented: bool,
) -> Result<Option<Track>> {
    let tkhd = find(trak, b"tkhd")?.ok_or_else(|| DemuxError::invalid(FMT, "trak without tkhd"))?;
    let (v, tkhd_flags, mut r) = full_box(tkhd)?;
    // tkhd flag 1, "track enabled": FFmpeg and Apple set it on the track
    // of each kind to play by default and clear it on the alternatives.
    let enabled = tkhd_flags & 1 != 0;
    let track_id = if v == 1 {
        r.skip(16)?;
        r.u32_be()?
    } else {
        r.skip(8)?;
        r.u32_be()?
    };
    // reserved, duration, reserved, layer, alternate group, volume, reserved
    let rotation = r
        .skip(if v == 1 { 28 } else { 24 })
        .and_then(|()| matrix_rotation(&mut r))
        .unwrap_or_default();

    let mdia = find(trak, b"mdia")?.ok_or_else(|| DemuxError::invalid(FMT, "trak without mdia"))?;
    let mdhd = find(mdia, b"mdhd")?.ok_or_else(|| DemuxError::invalid(FMT, "mdia without mdhd"))?;
    let (v, _, mut r) = full_box(mdhd)?;
    let (timescale, media_duration) = if v == 1 {
        r.skip(16)?;
        (r.u32_be()?, r.u64_be()?)
    } else {
        r.skip(8)?;
        (r.u32_be()?, u64::from(r.u32_be()?))
    };
    let language = decode_language(r.u16_be()?);
    let Some(time_base) = Rational::per_second(u64::from(timescale)) else {
        return Ok(None);
    };

    let (handler, handler_name) = match find(mdia, b"hdlr")? {
        Some(h) => {
            let (_, _, mut r) = full_box(h)?;
            r.skip(4)?;
            let mut t = [0u8; 4];
            t.copy_from_slice(r.bytes(4)?);
            // reserved, then the name; a truncated box just has no name.
            let name = r.skip(12).ok().and_then(|()| handler_name(r.rest()));
            (t, name)
        }
        None => (*b"\0\0\0\0", None),
    };
    // A track title: `udta/name` (FFmpeg writes the `title` tag there),
    // else a handler name that is not just the writer's default.
    let title = find(trak, b"udta")?
        .map(|udta| find(udta, b"name"))
        .transpose()?
        .flatten()
        .and_then(text)
        .or(handler_name);

    let stbl = find(mdia, b"minf")?
        .map(|minf| find(minf, b"stbl"))
        .transpose()?
        .flatten()
        .ok_or_else(|| DemuxError::invalid(FMT, "track without stbl"))?;

    let stsd = find(stbl, b"stsd")?.ok_or_else(|| DemuxError::invalid(FMT, "stbl without stsd"))?;
    let mut desc = parse_stsd(stsd)?;
    if let MediaParams::Video(v) = &mut desc.codec.params {
        v.rotation = rotation;
    }

    let edit = match find(trak, b"edts")?
        .map(|e| find(e, b"elst"))
        .transpose()?
        .flatten()
    {
        Some(elst) => parse_elst(elst, movie_timescale, timescale)?,
        None => Edit::default(),
    };
    let edit_shift = edit.shift;

    let samples = build_samples(stbl, &desc, edit_shift)?;
    // In a fragmented file the samples may all live in `moof` boxes.
    if samples.is_empty() && !fragmented {
        return Ok(None);
    }

    let codec = desc.codec;
    let media_type = match (&codec.codec, &handler) {
        (CodecId::Unknown(_), b"vide") => MediaType::Video,
        (CodecId::Unknown(_), b"soun") => MediaType::Audio,
        (CodecId::Unknown(_), b"sbtl" | b"subt" | b"text" | b"clcp") => MediaType::Subtitle,
        (c, _) => c.media_type(),
    };
    let timing = Timing {
        track_id,
        timescale,
        edit,
        media_duration,
        indexed: samples.len(),
        bit_rate_known: codec.bit_rate.is_some(),
    };

    let mut info = StreamInfo::new(index, codec, time_base);
    info.container_id = u64::from(track_id);
    info.media_type = media_type;
    info.language = language;
    info.title = title;
    let mut track = Track {
        info,
        samples,
        timing,
        enabled,
    };
    track.finish();
    Ok(Some(track))
}

impl Track {
    pub(super) fn track_id(&self) -> u32 {
        self.timing.track_id
    }

    /// Decode time, in media ticks before the edit shift, right after the
    /// last sample: where a fragment without `tfdt` continues.
    pub(super) fn next_decode_time(&self) -> i64 {
        self.samples.last().map_or(0, |s| {
            s.dts - self.timing.edit.shift + i64::from(s.duration)
        })
    }

    /// Appends a sample read from a movie fragment. `decode_time` is in
    /// media ticks before the edit shift, as `tfdt` stores it.
    pub(super) fn push_fragment_sample(
        &mut self,
        offset: u64,
        size: u32,
        duration: u32,
        decode_time: i64,
        composition_offset: i32,
        keyframe: bool,
    ) -> Result<()> {
        if self.samples.len() as u64 >= MAX_SAMPLES {
            return Err(DemuxError::invalid(
                FMT,
                "too many samples in movie fragments",
            ));
        }
        let dts = decode_time
            .checked_add(self.timing.edit.shift)
            .ok_or_else(|| DemuxError::invalid(FMT, "fragment decode time overflows"))?;
        self.samples.push(Sample {
            offset,
            size,
            duration,
            dts,
            pts: dts + i64::from(composition_offset),
            keyframe,
        });
        Ok(())
    }

    /// Fills in what the stream information derives from the sample table:
    /// start, duration, packet count, frame rate and average bit rate.
    /// Called again after movie fragments added samples.
    pub(super) fn finish(&mut self) {
        let t = self.timing;
        let samples = &self.samples;
        let span_of = |s: &[Sample]| s.iter().map(|s| u64::from(s.duration)).sum::<u64>();
        let span = span_of(samples);
        let total_bytes: u64 = samples.iter().map(|s| u64::from(s.size)).sum();
        let skip = t.edit.skip;
        let duration = if samples.len() == t.indexed {
            // The edit list, when present, defines the presented duration
            // (it trims e.g. AAC encoder priming); otherwise use the media
            // header, then the sum of sample durations.
            if let Some(d) = t.edit.presented {
                d
            } else if t.media_duration > 0 && t.media_duration != u64::from(u32::MAX) {
                t.media_duration
            } else {
                span.saturating_sub(skip)
            }
        } else {
            // Fragments added samples, so the media header only covers the
            // samples in `moov` (FFmpeg writes exactly that). Trust an edit
            // only if it reaches beyond them, i.e. was written knowing the
            // fragments; otherwise count the samples.
            let indexed = span_of(&samples[..t.indexed]).saturating_sub(skip);
            t.edit
                .presented
                .filter(|&d| d > indexed)
                .unwrap_or(span.saturating_sub(skip))
        };

        let info = &mut self.info;
        if !t.bit_rate_known {
            info.codec.bit_rate = (duration > 0).then(|| {
                (u128::from(total_bytes) * 8 * u128::from(t.timescale) / u128::from(duration))
                    as u64
            });
        }
        info.start_time = samples.iter().map(|s| s.pts).min();
        info.duration = i64::try_from(duration).ok();
        info.packet_count = Some(samples.len() as u64);
        if info.media_type == MediaType::Video && span > 0 {
            info.frame_rate = Rational::new(samples.len() as u64 * u64::from(t.timescale), span);
        }
    }
}

/// The rotation a track header's transformation matrix describes. The
/// matrix maps a point as `x' = a·x + c·y + tx`, `y' = b·x + d·y + ty`
/// (16.16 fixed point; y points down), so a quarter turn clockwise is
/// `a = d = 0, b = 1, c = -1`. Scaling is ignored; mirrored and other
/// matrices give no rotation.
fn matrix_rotation(r: &mut SliceReader<'_>) -> Result<Rotation> {
    let a = r.i32_be()?;
    let b = r.i32_be()?;
    r.skip(4)?; // u
    let c = r.i32_be()?;
    let d = r.i32_be()?;
    Ok(match (a.signum(), b.signum(), c.signum(), d.signum()) {
        (-1, 0, 0, -1) => Rotation::Cw180,
        (0, 1, -1, 0) => Rotation::Cw90,
        (0, -1, 1, 0) => Rotation::Cw270,
        _ => Rotation::None,
    })
}

/// Names writers put in `hdlr` when the track has no name of its own.
const GENERIC_HANDLER_NAMES: &[&str] = &[
    "SoundHandler",
    "VideoHandler",
    "SubtitleHandler",
    "TextHandler",
    "DataHandler",
    "Core Media Audio",
    "Core Media Video",
    "Core Media Text",
    "Core Media Closed Caption",
    "Core Media Metadata",
    "Apple Sound Media Handler",
    "Apple Video Media Handler",
    "Apple Alias Data Handler",
    "Apple Text Media Handler",
    "GPAC ISO Audio Handler",
    "GPAC ISO Video Handler",
    "GPAC ISO Subtitle Handler",
    "Mainconcept MP4 Sound Media Handler",
    "Mainconcept MP4 Video Media Handler",
    "Bento4 Sound Handler",
    "Bento4 Video Handler",
    "L-SMASH Audio Handler",
    "L-SMASH Video Handler",
    "ISO Media file produced by Google Inc.",
];

/// The `hdlr` name as a track title: ISO writes a null-terminated UTF-8
/// string, QuickTime a Pascal string (length byte first). Writer defaults
/// such as FFmpeg's "SoundHandler" are not titles.
fn handler_name(raw: &[u8]) -> Option<String> {
    let raw = match raw.split_first() {
        Some((&len, rest)) if usize::from(len) == rest.len() && len > 0 => rest,
        _ => raw,
    };
    text(raw).filter(|n| !GENERIC_HANDLER_NAMES.contains(&n.as_str()))
}

/// A string box body: UTF-8 up to the first NUL, trimmed; `None` if empty.
fn text(raw: &[u8]) -> Option<String> {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let s = String::from_utf8_lossy(&raw[..end]).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// ISO-639-2/T code packed as three 5-bit letters offset by 0x60.
fn decode_language(packed: u16) -> Option<String> {
    let chars: String = [10u16, 5, 0]
        .iter()
        .map(|shift| (((packed >> shift) & 0x1F) as u8 + 0x60) as char)
        .collect();
    (chars.chars().all(|c| c.is_ascii_lowercase()) && chars != "und").then_some(chars)
}

/// What the edit list (`elst`) means for a track.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Edit {
    /// Ticks (media timescale) to add to every timestamp.
    shift: i64,
    /// Presented duration of the first media segment, in media ticks.
    presented: Option<u64>,
    /// Media ticks the edit skips at the start (its `media_time`).
    skip: u64,
}

/// Interprets the edit list.
///
/// Handles the two patterns real files use: a leading empty edit (delay the
/// track) and a media-time offset on the first edit (skip encoder delay or
/// B-frame reordering delay). Complex edit lists are approximated by their
/// first non-empty entry.
fn parse_elst(elst: &[u8], movie_timescale: u32, media_timescale: u32) -> Result<Edit> {
    let (v, _, mut r) = full_box(elst)?;
    let count = r.u32_be()?;
    let to_media = |movie_ticks: u64| -> Option<u64> {
        (movie_timescale > 0).then(|| {
            (u128::from(movie_ticks) * u128::from(media_timescale) / u128::from(movie_timescale))
                as u64
        })
    };
    let mut delay: i64 = 0;
    for _ in 0..count.min(64) {
        let (seg_duration, media_time) = if v == 1 {
            (r.u64_be()?, r.i64_be()?)
        } else {
            (u64::from(r.u32_be()?), i64::from(r.i32_be()?))
        };
        r.skip(4)?; // media_rate
        if media_time == -1 {
            delay += to_media(seg_duration).map_or(0, |d| i64::try_from(d).unwrap_or(0));
        } else {
            return Ok(Edit {
                shift: delay - media_time,
                presented: to_media(seg_duration).filter(|&d| d > 0),
                skip: u64::try_from(media_time).unwrap_or(0),
            });
        }
    }
    Ok(Edit {
        shift: delay,
        presented: None,
        skip: 0,
    })
}

fn parse_stsd(stsd: &[u8]) -> Result<SampleDescription> {
    let (_, _, r) = full_box(stsd)?;
    let mut r = r;
    let count = r.u32_be()?;
    if count == 0 {
        return Err(DemuxError::invalid(FMT, "empty stsd"));
    }
    // Only the first sample description is used. Files that switch codecs
    // mid-track are rare; streams are described by their first entry.
    let (kind, entry) = Boxes::new(r.rest())
        .next()
        .ok_or_else(|| DemuxError::invalid(FMT, "stsd without entries"))??;
    let tag = fourcc_str(&kind);

    let video_codec = match &kind {
        b"avc1" | b"avc3" => Some(CodecId::H264),
        b"hvc1" | b"hev1" => Some(CodecId::Hevc),
        b"av01" => Some(CodecId::Av1),
        b"vp08" => Some(CodecId::Vp8),
        b"vp09" => Some(CodecId::Vp9),
        b"mp4v" => Some(CodecId::Mpeg4Part2),
        b"apch" | b"apcn" | b"apcs" | b"apco" | b"ap4h" | b"ap4x" => Some(CodecId::ProRes),
        _ => None,
    };
    if let Some(codec) = video_codec {
        return parse_visual_entry(entry, codec, tag);
    }
    let is_audio = matches!(
        &kind,
        b"mp4a"
            | b".mp3"
            | b"Opus"
            | b"fLaC"
            | b"ac-3"
            | b"ec-3"
            | b"alac"
            | b"sowt"
            | b"twos"
            | b"lpcm"
            | b"in24"
            | b"in32"
            | b"fl32"
            | b"fl64"
            | b"raw "
            | b"ulaw"
            | b"alaw"
            | b"ipcm"
            | b"fpcm"
    );
    if is_audio {
        return parse_audio_entry(entry, &kind, tag);
    }
    let codec_id = match &kind {
        b"tx3g" => CodecId::MovText,
        b"wvtt" => CodecId::WebVtt,
        _ => CodecId::Unknown(tag.clone()),
    };
    let mut codec = CodecParameters::new(codec_id);
    codec.codec_tag = Some(tag);
    Ok(SampleDescription {
        codec,
        pcm_frame_bytes: None,
    })
}

fn parse_visual_entry(entry: &[u8], codec_id: CodecId, tag: String) -> Result<SampleDescription> {
    let mut r = SliceReader::new(entry, FMT);
    r.skip(6 + 2 + 16)?; // reserved, data_reference_index, pre_defined/reserved
    let width = u32::from(r.u16_be()?);
    let height = u32::from(r.u16_be()?);
    r.skip(50)?; // resolution, reserved, frame_count, compressorname, depth, pre_defined
    let children = r.rest();

    let config_box: &FourCc = match codec_id {
        CodecId::H264 => b"avcC",
        CodecId::Hevc => b"hvcC",
        CodecId::Av1 => b"av1C",
        CodecId::Vp8 | CodecId::Vp9 => b"vpcC",
        _ => b"esds",
    };
    let mut codec = CodecParameters::new(codec_id);
    codec.codec_tag = Some(tag);
    let mut video = VideoParams {
        width,
        height,
        display_width: None,
        display_height: None,
        rotation: Rotation::None,
        color: ColorInfo::default(),
    };
    for b in Boxes::new(children) {
        let (k, payload) = b?;
        if &k == config_box {
            codec.extra_data = Some(Arc::from(payload));
        } else if &k == b"pasp" && payload.len() >= 8 {
            let mut p = SliceReader::new(payload, FMT);
            let (h, v) = (p.u32_be()?, p.u32_be()?);
            if h > 0 && v > 0 && h != v {
                video.display_width = Some((u64::from(width) * u64::from(h) / u64::from(v)) as u32);
                video.display_height = Some(height);
            }
        } else if &k == b"btrt" {
            codec.bit_rate = parse_btrt(payload);
        } else if &k == b"colr" {
            parse_colr(payload, &mut video.color);
        } else if &k == b"mdcv" {
            video.color.mastering = parse_mdcv(payload);
        } else if &k == b"clli" {
            video.color.light_level = parse_clli(payload);
        }
    }
    codec.profile = match (&codec.codec, codec.extra_data.as_deref()) {
        (CodecId::H264, Some([_, p, c, ..])) => Some(h264_profile(*p, *c).to_owned()),
        (CodecId::Hevc, Some([_, p, ..])) => Some(hevc_profile(*p & 0x1F).to_owned()),
        (CodecId::ProRes, _) => {
            prores_profile(codec.codec_tag.as_deref().unwrap_or("")).map(str::to_owned)
        }
        _ => None,
    };
    codec.params = MediaParams::Video(video);
    Ok(SampleDescription {
        codec,
        pcm_frame_bytes: None,
    })
}

/// `colr` of type `nclx` (ISO 23001-8 code points and a full-range flag) or
/// QuickTime's `nclc` (code points only). ICC profiles are ignored.
fn parse_colr(payload: &[u8], color: &mut ColorInfo) {
    let mut p = SliceReader::new(payload, FMT);
    let Ok(kind) = p.bytes(4) else { return };
    let (Ok(primaries), Ok(transfer), Ok(matrix)) = (p.u16_be(), p.u16_be(), p.u16_be()) else {
        return;
    };
    color.primaries = ColorPrimaries::from_h273(u64::from(primaries));
    color.transfer = TransferFunction::from_h273(u64::from(transfer));
    color.matrix = MatrixCoefficients::from_h273(u64::from(matrix));
    if kind == b"nclx" {
        color.range = match p.u8() {
            Ok(b) if b & 0x80 != 0 => ColorRange::Full,
            Ok(_) => ColorRange::Limited,
            Err(_) => ColorRange::Unspecified,
        };
    }
}

/// `mdcv` (ISO 23001-8): primaries in G, B, R order as in the HEVC SEI,
/// white point, then peak and black luminance.
fn parse_mdcv(payload: &[u8]) -> Option<MasteringDisplay> {
    let mut p = SliceReader::new(payload, FMT);
    let mut xy = [(0u16, 0u16); 4];
    for v in &mut xy {
        *v = (p.u16_be().ok()?, p.u16_be().ok()?);
    }
    let (max, min) = (p.u32_be().ok()?, p.u32_be().ok()?);
    (max > 0).then_some(MasteringDisplay {
        primaries: [xy[2], xy[0], xy[1]],
        white_point: xy[3],
        max_luminance: max,
        min_luminance: min,
    })
}

/// `clli`: MaxCLL and MaxFALL in cd/m².
fn parse_clli(payload: &[u8]) -> Option<ContentLightLevel> {
    let mut p = SliceReader::new(payload, FMT);
    Some(ContentLightLevel {
        max_cll: p.u16_be().ok()?,
        max_fall: p.u16_be().ok()?,
    })
}

fn parse_btrt(payload: &[u8]) -> Option<u64> {
    let mut p = SliceReader::new(payload, FMT);
    p.skip(8).ok()?;
    let avg = p.u32_be().ok()?;
    (avg > 0).then_some(u64::from(avg))
}

/// H.264 profile name from `profile_idc` and the constraint flags byte
/// (both taken from the `avcC` record, bytes 1 and 2).
pub(crate) fn h264_profile(idc: u8, constraints: u8) -> &'static str {
    match idc {
        66 if constraints & 0x40 != 0 => "Constrained Baseline",
        66 => "Baseline",
        77 => "Main",
        88 => "Extended",
        100 => "High",
        110 => "High 10",
        122 => "High 4:2:2",
        244 => "High 4:4:4",
        _ => "other",
    }
}

/// ProRes profile name from its FourCC (MP4 sample entry, Matroska CodecPrivate).
pub(crate) fn prores_profile(fourcc: &str) -> Option<&'static str> {
    Some(match fourcc {
        "apco" => "422 Proxy",
        "apcs" => "422 LT",
        "apcn" => "422",
        "apch" => "422 HQ",
        "ap4h" => "4444",
        "ap4x" => "4444 XQ",
        _ => return None,
    })
}

pub(crate) fn hevc_profile(idc: u8) -> &'static str {
    match idc {
        1 => "Main",
        2 => "Main 10",
        3 => "Main Still Picture",
        4 => "Range Extensions",
        _ => "other",
    }
}

fn parse_audio_entry(entry: &[u8], kind: &FourCc, tag: String) -> Result<SampleDescription> {
    let mut r = SliceReader::new(entry, FMT);
    r.skip(6 + 2)?; // reserved, data_reference_index
    let version = r.u16_be()?;
    r.skip(6)?; // revision, vendor
    let mut channels = r.u16_be()?;
    let mut bits = r.u16_be()?;
    r.skip(4)?; // compression id, packet size
    let mut sample_rate = r.u32_be()? >> 16;
    let mut lpcm_flags = 0u32;
    // `ipcm`/`fpcm` (ISO/IEC 23003-5) are ISO sample entries: version 1
    // there (AudioSampleEntryV1) has no QuickTime extension fields.
    let iso_pcm = matches!(kind, b"ipcm" | b"fpcm");
    match version {
        _ if iso_pcm => {}
        1 => r.skip(16)?,
        2 => {
            r.skip(4)?; // sizeOfStructOnly
            sample_rate = r.f64_be()?.round() as u32;
            channels = u16::try_from(r.u32_be()?).unwrap_or(0);
            r.skip(4)?; // always 0x7F000000
            bits = u16::try_from(r.u32_be()?).unwrap_or(0);
            lpcm_flags = r.u32_be()?;
            r.skip(8)?; // bytes per packet, frames per packet
        }
        _ => {}
    }
    let children = r.rest();

    let mut codec_id = match kind {
        b".mp3" => CodecId::Mp3,
        b"Opus" => CodecId::Opus,
        b"fLaC" => CodecId::Flac,
        b"ac-3" => CodecId::Ac3,
        b"ec-3" => CodecId::Eac3,
        b"alac" => CodecId::Alac,
        b"sowt" if bits == 8 => CodecId::Pcm(PcmEncoding::U8),
        b"sowt" => CodecId::Pcm(PcmEncoding::S16Le),
        b"twos" if bits == 8 => CodecId::Pcm(PcmEncoding::U8),
        b"twos" => CodecId::Pcm(PcmEncoding::S16Be),
        b"raw " => CodecId::Pcm(PcmEncoding::U8),
        b"in24" => CodecId::Pcm(PcmEncoding::S24Be),
        b"in32" => CodecId::Pcm(PcmEncoding::S32Be),
        b"fl32" => CodecId::Pcm(PcmEncoding::F32Be),
        b"fl64" => CodecId::Pcm(PcmEncoding::F64Be),
        b"ulaw" => CodecId::Pcm(PcmEncoding::MuLaw),
        b"alaw" => CodecId::Pcm(PcmEncoding::ALaw),
        b"lpcm" => lpcm_codec(lpcm_flags, bits),
        b"ipcm" | b"fpcm" => {
            let pcmc = find(children, b"pcmC").ok().flatten();
            iso_pcm_codec(kind, pcmc, bits)
        }
        _ => CodecId::Unknown(tag.clone()),
    };
    if iso_pcm && let Some(rate) = find(children, b"srat").ok().flatten().and_then(parse_srat) {
        sample_rate = rate;
    }

    let mut codec = CodecParameters::new(codec_id.clone());
    codec.codec_tag = Some(tag);
    let mut audio = AudioParams {
        sample_rate,
        channels,
        bits_per_sample: None,
    };

    // QuickTime nests codec config inside a 'wave' box; look there too.
    let mut search: Vec<&[u8]> = vec![children];
    if let Some(wave) = find(children, b"wave").ok().flatten() {
        search.push(wave);
    }
    for area in search {
        for b in Boxes::new(area) {
            let Ok((k, payload)) = b else { break };
            match &k {
                b"esds" => {
                    let es = parse_esds(payload)?;
                    if let Some(id) = es.codec {
                        codec_id = id;
                    }
                    codec.bit_rate = es.avg_bitrate.or(codec.bit_rate);
                    codec.extra_data = es.decoder_specific.map(Arc::from);
                }
                b"dOps" | b"dfLa" | b"alac" | b"dac3" | b"dec3" => {
                    // Opus/FLAC/ALAC configs are full boxes for dfLa and
                    // alac; decoders expect the payload after version/flags.
                    let body = if matches!(&k, b"dfLa" | b"alac") {
                        payload.get(4..).unwrap_or_default()
                    } else {
                        payload
                    };
                    codec.extra_data = Some(Arc::from(body));
                }
                b"btrt" => codec.bit_rate = parse_btrt(payload).or(codec.bit_rate),
                _ => {}
            }
        }
    }
    codec.codec = codec_id;

    // The AudioSpecificConfig is authoritative for AAC (the sample entry
    // often states the core rate of HE-AAC, or 0 channels).
    if codec.codec == CodecId::Aac
        && let Some(cfg) = codec.extra_data.as_deref().and_then(parse_aac_config)
    {
        audio.sample_rate = cfg.sample_rate;
        if let Some(ch) = cfg.channels() {
            audio.channels = ch;
        }
        codec.profile = Some(cfg.profile_name().to_owned());
    }

    let pcm_frame_bytes = match &codec.codec {
        CodecId::Pcm(e) => {
            audio.bits_per_sample = Some(e.bits_per_sample());
            Some(u32::from(audio.channels) * u32::from(e.bits_per_sample()) / 8)
        }
        _ => None,
    };
    codec.params = MediaParams::Audio(audio);
    Ok(SampleDescription {
        codec,
        pcm_frame_bytes,
    })
}

/// Maps the QuickTime v2 `lpcm` format flags (kAudioFormatFlag*) to a PCM layout.
fn lpcm_codec(flags: u32, bits: u16) -> CodecId {
    let float = flags & 0x1 != 0;
    let big_endian = flags & 0x2 != 0;
    let enc = match (float, big_endian, bits) {
        (true, false, 32) => PcmEncoding::F32Le,
        (true, true, 32) => PcmEncoding::F32Be,
        (true, false, 64) => PcmEncoding::F64Le,
        (true, true, 64) => PcmEncoding::F64Be,
        (false, _, 8) => PcmEncoding::U8,
        (false, false, 16) => PcmEncoding::S16Le,
        (false, true, 16) => PcmEncoding::S16Be,
        (false, false, 24) => PcmEncoding::S24Le,
        (false, true, 24) => PcmEncoding::S24Be,
        (false, false, 32) => PcmEncoding::S32Le,
        (false, true, 32) => PcmEncoding::S32Be,
        _ => return CodecId::Unknown(format!("lpcm:{bits}bit")),
    };
    CodecId::Pcm(enc)
}

/// Maps an ISO/IEC 23003-5 `ipcm`/`fpcm` entry to a PCM layout. The `pcmC`
/// box (a full box: format flags, bit 0 = little endian, then the sample
/// size in bits) is authoritative; without one the entry's sample size is
/// used and the data is taken as big-endian, the format's default.
/// 8-bit `ipcm` is signed, which no [`PcmEncoding`] describes yet.
fn iso_pcm_codec(kind: &FourCc, pcmc: Option<&[u8]>, entry_bits: u16) -> CodecId {
    let (little_endian, bits) = match pcmc.map(|p| full_box(p).map(|(_, _, r)| r)) {
        Some(Ok(mut r)) => match (r.u8(), r.u8()) {
            (Ok(flags), Ok(bits)) => (flags & 1 != 0, u16::from(bits)),
            _ => return CodecId::Unknown(fourcc_str(kind)),
        },
        Some(Err(_)) => return CodecId::Unknown(fourcc_str(kind)),
        None => (false, entry_bits),
    };
    let enc = match (kind, little_endian, bits) {
        (b"ipcm", true, 16) => PcmEncoding::S16Le,
        (b"ipcm", false, 16) => PcmEncoding::S16Be,
        (b"ipcm", true, 24) => PcmEncoding::S24Le,
        (b"ipcm", false, 24) => PcmEncoding::S24Be,
        (b"ipcm", true, 32) => PcmEncoding::S32Le,
        (b"ipcm", false, 32) => PcmEncoding::S32Be,
        (b"fpcm", true, 32) => PcmEncoding::F32Le,
        (b"fpcm", false, 32) => PcmEncoding::F32Be,
        (b"fpcm", true, 64) => PcmEncoding::F64Le,
        (b"fpcm", false, 64) => PcmEncoding::F64Be,
        _ => return CodecId::Unknown(format!("{}:{bits}bit", fourcc_str(kind))),
    };
    CodecId::Pcm(enc)
}

/// `srat` (ISO/IEC 14496-12 §12.2.4): the sample rate of an
/// AudioSampleEntryV1, for rates the 16.16 entry field cannot hold.
fn parse_srat(payload: &[u8]) -> Option<u32> {
    let (_, _, mut r) = full_box(payload).ok()?;
    r.u32_be().ok().filter(|&rate| rate > 0)
}

struct EsDescriptor {
    codec: Option<CodecId>,
    avg_bitrate: Option<u64>,
    decoder_specific: Option<Vec<u8>>,
}

/// Parses the MPEG-4 Elementary Stream Descriptor (ISO/IEC 14496-1 §7.2.6.5).
fn parse_esds(payload: &[u8]) -> Result<EsDescriptor> {
    let (_, _, mut r) = full_box(payload)?;
    let mut out = EsDescriptor {
        codec: None,
        avg_bitrate: None,
        decoder_specific: None,
    };
    let read_descr = |r: &mut SliceReader<'_>| -> Result<(u8, usize)> {
        let tag = r.u8()?;
        let mut len = 0usize;
        for _ in 0..4 {
            let b = r.u8()?;
            len = (len << 7) | usize::from(b & 0x7F);
            if b & 0x80 == 0 {
                break;
            }
        }
        Ok((tag, len))
    };
    let (tag, _) = read_descr(&mut r)?;
    if tag != 0x03 {
        return Ok(out);
    }
    r.skip(2)?; // ES_ID
    let flags = r.u8()?;
    if flags & 0x80 != 0 {
        r.skip(2)?;
    }
    if flags & 0x40 != 0 {
        let n = r.u8()?;
        r.skip(usize::from(n))?;
    }
    if flags & 0x20 != 0 {
        r.skip(2)?;
    }
    let (tag, _) = read_descr(&mut r)?;
    if tag != 0x04 {
        return Ok(out);
    }
    let oti = r.u8()?;
    r.skip(1 + 3 + 4)?; // stream type, buffer size, max bitrate
    let avg = r.u32_be()?;
    out.avg_bitrate = (avg > 0).then_some(u64::from(avg));
    out.codec = match oti {
        0x40 | 0x66..=0x68 => Some(CodecId::Aac),
        0x69 | 0x6B => Some(CodecId::Mp3),
        0x20 => Some(CodecId::Mpeg4Part2),
        0xA5 => Some(CodecId::Ac3),
        0xA6 => Some(CodecId::Eac3),
        0xDD => Some(CodecId::Vorbis),
        _ => None,
    };
    if r.remaining() > 0 {
        let (tag, len) = read_descr(&mut r)?;
        if tag == 0x05 {
            out.decoder_specific = Some(r.bytes(len.min(r.remaining()))?.to_vec());
        }
    }
    Ok(out)
}

/// Reads the sample-table boxes and resolves every sample's offset, size,
/// timestamps and keyframe flag.
fn build_samples(stbl: &[u8], desc: &SampleDescription, edit_shift: i64) -> Result<Vec<Sample>> {
    let mut stts = None;
    let mut ctts = None;
    let mut stsc = None;
    let mut stsz = None;
    let mut stz2 = None;
    let mut stco = None;
    let mut co64 = None;
    let mut stss = None;
    for b in Boxes::new(stbl) {
        let (k, p) = b?;
        match &k {
            b"stts" => stts = Some(p),
            b"ctts" => ctts = Some(p),
            b"stsc" => stsc = Some(p),
            b"stsz" => stsz = Some(p),
            b"stz2" => stz2 = Some(p),
            b"stco" => stco = Some(p),
            b"co64" => co64 = Some(p),
            b"stss" => stss = Some(p),
            _ => {}
        }
    }

    // --- sample sizes
    let (fixed_size, sizes, sample_count) = if let Some(p) = stsz {
        let (_, _, mut r) = full_box(p)?;
        let fixed = r.u32_be()?;
        let count = r.u32_be()?;
        if fixed == 0 {
            check_count(u64::from(count), r.remaining(), 4)?;
            let sizes: Vec<u32> = (0..count).map(|_| r.u32_be()).collect::<Result<_>>()?;
            (0, sizes, u64::from(count))
        } else {
            (fixed, Vec::new(), u64::from(count))
        }
    } else if let Some(p) = stz2 {
        let (_, _, mut r) = full_box(p)?;
        r.skip(3)?;
        let field = r.u8()?;
        let count = r.u32_be()?;
        let sizes: Vec<u32> = match field {
            4 => {
                check_count(u64::from(count), r.remaining() * 2, 1)?;
                let bytes = r.bytes(usize::try_from(count.div_ceil(2)).unwrap_or(usize::MAX))?;
                (0..count as usize)
                    .map(|i| {
                        let b = bytes[i / 2];
                        u32::from(if i % 2 == 0 { b >> 4 } else { b & 0xF })
                    })
                    .collect()
            }
            8 => {
                check_count(u64::from(count), r.remaining(), 1)?;
                (0..count)
                    .map(|_| r.u8().map(u32::from))
                    .collect::<Result<_>>()?
            }
            16 => {
                check_count(u64::from(count), r.remaining(), 2)?;
                (0..count)
                    .map(|_| r.u16_be().map(u32::from))
                    .collect::<Result<_>>()?
            }
            _ => return Err(DemuxError::invalid(FMT, "invalid stz2 field size")),
        };
        (0, sizes, u64::from(count))
    } else {
        return Err(DemuxError::invalid(FMT, "no stsz/stz2"));
    };
    if sample_count == 0 {
        return Ok(Vec::new());
    }
    if sample_count > MAX_SAMPLES && desc.pcm_frame_bytes.is_none() {
        return Err(DemuxError::invalid(
            FMT,
            format!("{sample_count} samples in one track"),
        ));
    }

    // --- chunk offsets
    let chunk_offsets: Vec<u64> = if let Some(p) = stco {
        let (_, _, mut r) = full_box(p)?;
        let n = r.u32_be()?;
        check_count(u64::from(n), r.remaining(), 4)?;
        (0..n)
            .map(|_| r.u32_be().map(u64::from))
            .collect::<Result<_>>()?
    } else if let Some(p) = co64 {
        let (_, _, mut r) = full_box(p)?;
        let n = r.u32_be()?;
        check_count(u64::from(n), r.remaining(), 8)?;
        (0..n).map(|_| r.u64_be()).collect::<Result<_>>()?
    } else {
        return Err(DemuxError::invalid(FMT, "no stco/co64"));
    };

    // --- sample-to-chunk runs: (first_chunk (1-based), samples_per_chunk)
    let stsc_runs: Vec<(u32, u32)> = {
        let p = stsc.ok_or_else(|| DemuxError::invalid(FMT, "no stsc"))?;
        let (_, _, mut r) = full_box(p)?;
        let n = r.u32_be()?;
        check_count(u64::from(n), r.remaining(), 12)?;
        (0..n)
            .map(|_| {
                let first = r.u32_be()?;
                let per = r.u32_be()?;
                r.skip(4)?;
                Ok((first, per))
            })
            .collect::<Result<_>>()?
    };

    // --- time-to-sample runs
    let stts_runs: Vec<(u32, u32)> = {
        let p = stts.ok_or_else(|| DemuxError::invalid(FMT, "no stts"))?;
        let (_, _, mut r) = full_box(p)?;
        let n = r.u32_be()?;
        check_count(u64::from(n), r.remaining(), 8)?;
        (0..n)
            .map(|_| Ok((r.u32_be()?, r.u32_be()?)))
            .collect::<Result<_>>()?
    };

    // PCM in MP4 stores one "sample" per audio frame. Emitting one packet per
    // frame would be absurd, so PCM tracks are packetised per chunk instead.
    if let (Some(frame_bytes), true) = (desc.pcm_frame_bytes, fixed_size != 0) {
        return build_pcm_chunks(
            &chunk_offsets,
            &stsc_runs,
            sample_count,
            frame_bytes,
            edit_shift,
        );
    }

    let composition: Vec<(u32, i32)> = match ctts {
        Some(p) => {
            let (_, _, mut r) = full_box(p)?;
            let n = r.u32_be()?;
            check_count(u64::from(n), r.remaining(), 8)?;
            (0..n)
                .map(|_| Ok((r.u32_be()?, r.i32_be()?)))
                .collect::<Result<_>>()?
        }
        None => Vec::new(),
    };

    let sync: Option<Vec<u32>> = match stss {
        Some(p) => {
            let (_, _, mut r) = full_box(p)?;
            let n = r.u32_be()?;
            check_count(u64::from(n), r.remaining(), 4)?;
            Some((0..n).map(|_| r.u32_be()).collect::<Result<_>>()?)
        }
        None => None,
    };

    let count = sample_count as usize;
    let mut samples = Vec::with_capacity(count);

    // Offsets: walk chunks, using the stsc run that covers each chunk.
    let mut run = 0usize;
    'chunks: for (ci, &chunk_off) in chunk_offsets.iter().enumerate() {
        let chunk_no = ci as u32 + 1;
        while run + 1 < stsc_runs.len() && stsc_runs[run + 1].0 <= chunk_no {
            run += 1;
        }
        let per_chunk = stsc_runs.get(run).map_or(0, |r| r.1);
        let mut off = chunk_off;
        for _ in 0..per_chunk {
            if samples.len() == count {
                break 'chunks;
            }
            let size = if fixed_size != 0 {
                fixed_size
            } else {
                sizes[samples.len()]
            };
            samples.push(Sample {
                offset: off,
                size,
                duration: 0,
                dts: 0,
                pts: 0,
                keyframe: sync.is_none(),
            });
            off += u64::from(size);
        }
    }
    // If the chunk map describes fewer samples than stsz, the unaddressable
    // tail is dropped rather than failing the whole file.

    // Decode timestamps.
    let mut dts: i64 = 0;
    let mut it = samples.iter_mut();
    'stts: for &(n, delta) in &stts_runs {
        for _ in 0..n {
            let Some(s) = it.next() else { break 'stts };
            s.dts = dts;
            s.duration = delta;
            dts += i64::from(delta);
        }
    }
    // Samples not covered by stts (corrupt file) keep extrapolated times.
    let last_delta = stts_runs.last().map_or(0, |r| r.1);
    for s in it {
        s.dts = dts;
        s.duration = last_delta;
        dts += i64::from(last_delta);
    }

    // Composition offsets.
    let mut it = samples.iter_mut();
    'ctts: for &(n, off) in &composition {
        for _ in 0..n {
            let Some(s) = it.next() else { break 'ctts };
            s.pts = s.dts + i64::from(off);
        }
    }
    for s in it {
        s.pts = s.dts;
    }
    for s in &mut samples {
        s.pts += edit_shift;
        s.dts += edit_shift;
    }

    if let Some(sync) = sync {
        for n in sync {
            if let Some(s) = (n as usize).checked_sub(1).and_then(|i| samples.get_mut(i)) {
                s.keyframe = true;
            }
        }
    }
    Ok(samples)
}

/// Most audio frames in one PCM packet: about 85 ms at 48 kHz.
const PCM_PACKET_FRAMES: u64 = 4096;

fn build_pcm_chunks(
    chunk_offsets: &[u64],
    stsc_runs: &[(u32, u32)],
    frame_count: u64,
    frame_bytes: u32,
    edit_shift: i64,
) -> Result<Vec<Sample>> {
    let mut out = Vec::with_capacity(chunk_offsets.len());
    let mut run = 0usize;
    let mut frames_left = frame_count;
    let mut ts: i64 = 0;
    for (ci, &off) in chunk_offsets.iter().enumerate() {
        let chunk_no = ci as u32 + 1;
        while run + 1 < stsc_runs.len() && stsc_runs[run + 1].0 <= chunk_no {
            run += 1;
        }
        let frames = u64::from(stsc_runs.get(run).map_or(0, |r| r.1)).min(frames_left);
        if frames == 0 {
            break;
        }
        // A writer may put seconds of audio (or the whole track) in one
        // chunk; split it so packets stay small and seeking stays precise.
        let mut chunk_off = off;
        let mut chunk_left = frames;
        while chunk_left > 0 {
            let n = chunk_left.min(PCM_PACKET_FRAMES);
            let size = u32::try_from(n * u64::from(frame_bytes))
                .map_err(|_| DemuxError::invalid(FMT, "PCM packet larger than 4 GiB"))?;
            out.push(Sample {
                offset: chunk_off,
                size,
                duration: n as u32,
                dts: ts + edit_shift,
                pts: ts + edit_shift,
                keyframe: true,
            });
            chunk_off += u64::from(size);
            ts += n as i64;
            chunk_left -= n;
        }
        frames_left -= frames;
    }
    Ok(out)
}

/// Rejects an entry count that cannot fit in the bytes actually present.
fn check_count(count: u64, available: usize, entry_size: u64) -> Result<()> {
    if count.saturating_mul(entry_size) > available as u64 {
        return Err(DemuxError::invalid(
            FMT,
            format!("table claims {count} entries but only {available} bytes remain"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_pcm_layouts() {
        // pcmC: version/flags, format_flags (bit 0 = little endian), bits.
        let pcmc = |flags: u8, bits: u8| [0, 0, 0, 0, flags, bits];
        let pcm = CodecId::Pcm;
        assert_eq!(
            iso_pcm_codec(b"ipcm", Some(&pcmc(1, 16)), 16),
            pcm(PcmEncoding::S16Le)
        );
        assert_eq!(
            iso_pcm_codec(b"ipcm", Some(&pcmc(0, 24)), 16),
            pcm(PcmEncoding::S24Be)
        );
        assert_eq!(
            iso_pcm_codec(b"ipcm", Some(&pcmc(1, 32)), 32),
            pcm(PcmEncoding::S32Le)
        );
        assert_eq!(
            iso_pcm_codec(b"fpcm", Some(&pcmc(1, 32)), 32),
            pcm(PcmEncoding::F32Le)
        );
        assert_eq!(
            iso_pcm_codec(b"fpcm", Some(&pcmc(0, 64)), 64),
            pcm(PcmEncoding::F64Be)
        );
        // Without pcmC: the entry's sample size, big-endian.
        assert_eq!(iso_pcm_codec(b"ipcm", None, 16), pcm(PcmEncoding::S16Be));
        // Signed 8-bit, odd sizes and truncated boxes are not guessed at.
        assert!(matches!(
            iso_pcm_codec(b"ipcm", Some(&pcmc(1, 8)), 8),
            CodecId::Unknown(_)
        ));
        assert!(matches!(
            iso_pcm_codec(b"fpcm", Some(&pcmc(1, 16)), 16),
            CodecId::Unknown(_)
        ));
        assert!(matches!(
            iso_pcm_codec(b"ipcm", Some(&[0, 0, 0, 0, 1]), 16),
            CodecId::Unknown(_)
        ));
    }

    #[test]
    fn large_pcm_chunks_are_split() {
        // One chunk of 10000 stereo 16-bit frames, then one of 100.
        let s = build_pcm_chunks(&[1000, 100_000], &[(1, 10_000), (2, 100)], 10_100, 4, 5)
            .unwrap_or_default();
        let got: Vec<_> = s.iter().map(|s| (s.offset, s.size, s.dts)).collect();
        assert_eq!(
            got,
            [
                (1000, 4096 * 4, 5),
                (1000 + 4096 * 4, 4096 * 4, 4096 + 5),
                (1000 + 8192 * 4, 1808 * 4, 8192 + 5),
                (100_000, 400, 10_000 + 5),
            ]
        );
        assert!(s.iter().all(|s| s.pts == s.dts && s.keyframe));
    }

    #[test]
    fn language_decoding() {
        // "eng" = e(5) n(14) g(7) -> 0b0_00101_01110_00111
        assert_eq!(decode_language(0x15C7), Some("eng".to_owned()));
        assert_eq!(decode_language(0x55C4), None); // "und"
    }

    #[test]
    fn handler_names_as_titles() {
        assert_eq!(handler_name(b"Commentary\0"), Some("Commentary".into()));
        // QuickTime: Pascal string.
        assert_eq!(handler_name(b"\x05Dub 2"), Some("Dub 2".into()));
        assert_eq!(handler_name(b"SoundHandler\0"), None);
        assert_eq!(handler_name(b"\x0cSoundHandler"), None);
        assert_eq!(handler_name(b"\0"), None);
        assert_eq!(handler_name(b""), None);
    }

    #[test]
    fn count_check_rejects_overrun() {
        assert!(check_count(1_000_000, 16, 4).is_err());
        assert!(check_count(4, 16, 4).is_ok());
    }

    fn rotation(m: [i32; 4]) -> Rotation {
        let [a, b, c, d] = m;
        let mut bytes = Vec::new();
        for v in [a, b, 0, c, d] {
            bytes.extend_from_slice(&v.to_be_bytes());
        }
        matrix_rotation(&mut SliceReader::new(&bytes, FMT)).unwrap_or_default()
    }

    #[test]
    fn track_matrix_rotations() {
        const ONE: i32 = 0x1_0000;
        assert_eq!(rotation([ONE, 0, 0, ONE]), Rotation::None);
        // iPhone portrait.
        assert_eq!(rotation([0, ONE, -ONE, 0]), Rotation::Cw90);
        assert_eq!(rotation([-ONE, 0, 0, -ONE]), Rotation::Cw180);
        assert_eq!(rotation([0, -ONE, ONE, 0]), Rotation::Cw270);
        // Scaled the same way: still a quarter turn.
        assert_eq!(rotation([0, 2 * ONE, -2 * ONE, 0]), Rotation::Cw90);
        // Mirrored: not a rotation.
        assert_eq!(rotation([-ONE, 0, 0, ONE]), Rotation::None);
        assert_eq!(rotation([0, ONE, ONE, 0]), Rotation::None);
    }
}
