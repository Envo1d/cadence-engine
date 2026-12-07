//! `Tracks` parsing: Matroska codec IDs to [`CodecId`] and stream parameters.

use std::sync::Arc;

use engine_media::{
    AudioParams, CodecId, CodecParameters, ColorInfo, ColorPrimaries, ColorRange,
    ContentLightLevel, MasteringDisplay, MatrixCoefficients, MediaParams, MediaType, PcmEncoding,
    Rotation, TransferFunction, VideoParams,
};

use super::ebml::{Elements, FMT, float, string, uint};
use super::ids::*;
use crate::codec_config::{parse_aac_config, parse_wave_format};
use crate::mp4::{h264_profile, hevc_profile, prores_profile};
use crate::{DemuxError, Result};

/// How block payloads of a track must be transformed before use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ContentEncoding {
    None,
    /// "Header stripping": a constant prefix removed from every frame by the
    /// muxer that must be put back.
    HeaderStripping(Vec<u8>),
    /// Every frame is a zlib stream (mkvmerge used to compress subtitle
    /// tracks this way by default).
    Zlib,
    /// bzip2/LZO compression or encryption: not supported.
    Unsupported(String),
}

/// Largest frame or CodecPrivate a zlib-compressed track may inflate to, so
/// that a malformed file cannot make the demuxer allocate without bound.
const MAX_INFLATED: usize = 64 << 20;

impl ContentEncoding {
    /// Undoes the encoding of one frame.
    pub(super) fn decode(&self, data: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::None => Ok(data.to_vec()),
            Self::HeaderStripping(prefix) => {
                let mut d = Vec::with_capacity(prefix.len() + data.len());
                d.extend_from_slice(prefix);
                d.extend_from_slice(data);
                Ok(d)
            }
            Self::Zlib => inflate(data),
            Self::Unsupported(what) => Err(DemuxError::unsupported(
                FMT,
                format!("track content encoding: {what}"),
            )),
        }
    }
}

fn inflate(data: &[u8]) -> Result<Vec<u8>> {
    miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, MAX_INFLATED)
        .map_err(|e| DemuxError::invalid(FMT, format!("zlib-compressed frame: {e}")))
}

#[derive(Debug, Clone)]
pub(super) struct TrackEntry {
    pub(super) number: u64,
    pub(super) uid: u64,
    pub(super) media_type: MediaType,
    pub(super) codec: CodecParameters,
    pub(super) default_duration_ns: Option<u64>,
    /// Decoder delay in nanoseconds, subtracted from every timestamp (RFC 9559 §5.1.4.1.15).
    pub(super) codec_delay_ns: u64,
    /// How long a decoder must run before its output is correct after a
    /// seek (80 ms for Opus), in nanoseconds (RFC 9559 §5.1.4.1.16).
    pub(super) seek_pre_roll_ns: u64,
    pub(super) language: Option<String>,
    pub(super) name: Option<String>,
    pub(super) is_default: bool,
    pub(super) is_forced: bool,
    pub(super) encoding: ContentEncoding,
}

pub(super) fn parse_tracks(data: &[u8]) -> Result<Vec<TrackEntry>> {
    let mut out = Vec::new();
    for el in Elements::new(data) {
        let (id, body) = el?;
        if id == TRACK_ENTRY
            && let Some(t) = parse_track_entry(body)?
        {
            out.push(t);
        }
    }
    Ok(out)
}

fn parse_track_entry(data: &[u8]) -> Result<Option<TrackEntry>> {
    let mut number = 0;
    let mut uid = 0;
    let mut track_type = 0;
    let mut codec_id = String::new();
    let mut private: Option<&[u8]> = None;
    let mut default_duration_ns = None;
    let mut codec_delay_ns = 0;
    let mut seek_pre_roll_ns = 0;
    // RFC 9559: Language defaults to "eng"; LanguageBCP47 takes precedence.
    let mut language = Some("eng".to_owned());
    let mut bcp47 = None;
    let mut name = None;
    let mut is_default = true;
    let mut is_forced = false;
    let mut video = None;
    let mut audio = None;
    let mut encoding = ContentEncoding::None;
    // How the CodecPrivate is encoded, when it is inside the encoding's scope.
    let mut private_encoding = None;

    for el in Elements::new(data) {
        let (id, body) = el?;
        match id {
            TRACK_NUMBER => number = uint(body)?,
            TRACK_UID => uid = uint(body)?,
            TRACK_TYPE => track_type = uint(body)?,
            CODEC_ID => codec_id = string(body),
            CODEC_PRIVATE => private = Some(body),
            DEFAULT_DURATION => default_duration_ns = Some(uint(body)?).filter(|&d| d > 0),
            CODEC_DELAY => codec_delay_ns = uint(body)?,
            SEEK_PRE_ROLL => seek_pre_roll_ns = uint(body)?,
            LANGUAGE => language = Some(string(body)).filter(|l| l != "und"),
            LANGUAGE_BCP47 => bcp47 = Some(string(body)).filter(|l| l != "und"),
            NAME => name = Some(string(body)).filter(|n| !n.is_empty()),
            FLAG_DEFAULT => is_default = uint(body)? != 0,
            FLAG_FORCED => is_forced = uint(body)? != 0,
            VIDEO => video = Some(parse_video(body)?),
            AUDIO => audio = Some(parse_audio(body)?),
            CONTENT_ENCODINGS => (encoding, private_encoding) = parse_encodings(body)?,
            _ => {}
        }
    }
    if number == 0 {
        return Ok(None);
    }
    // A CodecPrivate inside the encoding's scope is decoded once here.
    // An unsupported encoding fails on the first frame instead, so the other
    // tracks of the file stay usable.
    let decoded_private;
    if let (Some(e), Some(p)) = (&private_encoding, private) {
        if matches!(e, ContentEncoding::Unsupported(_)) {
            private = None;
        } else {
            decoded_private = e.decode(p)?;
            private = Some(&decoded_private);
        }
    }

    let media_type = match track_type {
        1 => MediaType::Video,
        2 => MediaType::Audio,
        17 => MediaType::Subtitle,
        _ => MediaType::Data,
    };
    let mut codec = CodecParameters::new(map_codec(&codec_id, audio.as_ref(), private)?);
    codec.codec_tag = Some(codec_id.clone());
    codec.extra_data = private.map(Arc::from);

    match media_type {
        MediaType::Video => {
            if let Some(v) = video {
                codec.params = MediaParams::Video(v);
            }
            codec.profile = match (&codec.codec, private) {
                (CodecId::H264, Some([_, p, c, ..])) => Some(h264_profile(*p, *c).to_owned()),
                (CodecId::Hevc, Some([_, p, ..])) => Some(hevc_profile(*p & 0x1F).to_owned()),
                (CodecId::ProRes, Some(tag)) => std::str::from_utf8(tag)
                    .ok()
                    .and_then(prores_profile)
                    .map(str::to_owned),
                _ => None,
            };
        }
        MediaType::Audio => {
            let mut a = audio.unwrap_or(AudioParams {
                sample_rate: 8000,
                channels: 1,
                bits_per_sample: None,
            });
            // BitDepth is only meaningful for lossless formats; FFmpeg writes
            // its internal sample format for lossy codecs too.
            a.bits_per_sample = match &codec.codec {
                CodecId::Pcm(e) => Some(e.bits_per_sample()),
                CodecId::Flac | CodecId::Alac => a.bits_per_sample,
                _ => None,
            };
            if codec.codec == CodecId::Aac
                && let Some(cfg) = private.and_then(parse_aac_config)
            {
                a.sample_rate = cfg.sample_rate;
                if let Some(ch) = cfg.channels() {
                    a.channels = ch;
                }
                codec.profile = Some(cfg.profile_name().to_owned());
            }
            if codec_id == "A_MS/ACM"
                && let Some(wf) = private.and_then(|p| parse_wave_format(p, FMT).ok())
            {
                a = wf.audio;
            }
            codec.params = MediaParams::Audio(a);
        }
        _ => {}
    }

    Ok(Some(TrackEntry {
        number,
        uid,
        media_type,
        codec,
        default_duration_ns,
        codec_delay_ns,
        seek_pre_roll_ns,
        language: bcp47.or(language),
        name,
        is_default,
        is_forced,
        encoding,
    }))
}

fn parse_video(data: &[u8]) -> Result<VideoParams> {
    let mut v = VideoParams {
        width: 0,
        height: 0,
        display_width: None,
        display_height: None,
        rotation: Rotation::None,
        color: ColorInfo::default(),
    };
    for el in Elements::new(data) {
        let (id, body) = el?;
        let val = || uint(body).map(|x| u32::try_from(x).unwrap_or(u32::MAX));
        match id {
            PIXEL_WIDTH => v.width = val()?,
            PIXEL_HEIGHT => v.height = val()?,
            DISPLAY_WIDTH => v.display_width = Some(val()?),
            DISPLAY_HEIGHT => v.display_height = Some(val()?),
            PROJECTION => v.rotation = parse_projection(body)?,
            COLOUR => v.color = parse_colour(body)?,
            _ => {}
        }
    }
    // A display size equal to the coded size carries no information.
    if v.display_width == Some(v.width) && v.display_height.is_none_or(|h| h == v.height) {
        v.display_width = None;
        v.display_height = None;
    }
    Ok(v)
}

/// The `Colour` element: H.273 code points, range, HDR10 light levels and
/// mastering display (floats, converted to the MP4/HEVC integer units).
fn parse_colour(data: &[u8]) -> Result<ColorInfo> {
    let mut c = ColorInfo::default();
    let mut light = ContentLightLevel::default();
    for el in Elements::new(data) {
        let (id, body) = el?;
        match id {
            MATRIX_COEFFICIENTS => c.matrix = MatrixCoefficients::from_h273(uint(body)?),
            TRANSFER_CHARACTERISTICS => c.transfer = TransferFunction::from_h273(uint(body)?),
            PRIMARIES => c.primaries = ColorPrimaries::from_h273(uint(body)?),
            COLOUR_RANGE => {
                c.range = match uint(body)? {
                    1 => ColorRange::Limited,
                    2 => ColorRange::Full,
                    _ => ColorRange::Unspecified,
                }
            }
            MAX_CLL => light.max_cll = u16::try_from(uint(body)?).unwrap_or(u16::MAX),
            MAX_FALL => light.max_fall = u16::try_from(uint(body)?).unwrap_or(u16::MAX),
            MASTERING_METADATA => c.mastering = parse_mastering(body)?,
            _ => {}
        }
    }
    if light != ContentLightLevel::default() {
        c.light_level = Some(light);
    }
    Ok(c)
}

/// `MasteringMetadata`; `None` unless it states a peak luminance.
fn parse_mastering(data: &[u8]) -> Result<Option<MasteringDisplay>> {
    let mut xy = [0.0f64; 8];
    let (mut max, mut min) = (0.0, 0.0);
    for el in Elements::new(data) {
        let (id, body) = el?;
        let slot = match id {
            PRIMARY_R_CHROMATICITY_X => 0,
            PRIMARY_R_CHROMATICITY_Y => 1,
            PRIMARY_G_CHROMATICITY_X => 2,
            PRIMARY_G_CHROMATICITY_Y => 3,
            PRIMARY_B_CHROMATICITY_X => 4,
            PRIMARY_B_CHROMATICITY_Y => 5,
            WHITE_POINT_CHROMATICITY_X => 6,
            WHITE_POINT_CHROMATICITY_Y => 7,
            LUMINANCE_MAX => {
                max = float(body)?;
                continue;
            }
            LUMINANCE_MIN => {
                min = float(body)?;
                continue;
            }
            _ => continue,
        };
        xy[slot] = float(body)?;
    }
    if !(max.is_finite() && max > 0.0) {
        return Ok(None);
    }
    let c = |i: usize| MasteringDisplay::chromaticity(xy[i]);
    Ok(Some(MasteringDisplay {
        primaries: [(c(0), c(1)), (c(2), c(3)), (c(4), c(5))],
        white_point: (c(6), c(7)),
        max_luminance: MasteringDisplay::luminance(max),
        min_luminance: MasteringDisplay::luminance(if min.is_finite() { min } else { 0.0 }),
    }))
}

/// The display rotation of a flat (rectangular) projection. Matroska's roll
/// turns counter-clockwise, as FFmpeg writes it from a display matrix.
fn parse_projection(data: &[u8]) -> Result<Rotation> {
    let mut kind = 0;
    let mut roll = 0.0;
    for el in Elements::new(data) {
        let (id, body) = el?;
        match id {
            PROJECTION_TYPE => kind = uint(body)?,
            PROJECTION_POSE_ROLL => roll = float(body)?,
            _ => {}
        }
    }
    Ok(if kind == 0 {
        Rotation::from_degrees(-roll).unwrap_or_default()
    } else {
        Rotation::None
    })
}

fn parse_audio(data: &[u8]) -> Result<AudioParams> {
    let mut a = AudioParams {
        sample_rate: 8000,
        channels: 1,
        bits_per_sample: None,
    };
    let mut output_rate = None;
    for el in Elements::new(data) {
        let (id, body) = el?;
        match id {
            SAMPLING_FREQUENCY => a.sample_rate = float(body)?.round() as u32,
            OUTPUT_SAMPLING_FREQUENCY => output_rate = Some(float(body)?.round() as u32),
            CHANNELS => a.channels = u16::try_from(uint(body)?).unwrap_or(u16::MAX),
            BIT_DEPTH => a.bits_per_sample = u16::try_from(uint(body)?).ok(),
            _ => {}
        }
    }
    if let Some(r) = output_rate {
        a.sample_rate = r;
    }
    Ok(a)
}

/// Parses `ContentEncodings`: how frames are encoded, and whether the
/// how the CodecPrivate is encoded if it is (scope bit 2). Only one encoding
/// is supported; a chain of several is reported as unsupported.
fn parse_encodings(data: &[u8]) -> Result<(ContentEncoding, Option<ContentEncoding>)> {
    let mut result = ContentEncoding::None;
    let mut private_encoding = None;
    let mut count = 0;
    for el in Elements::new(data) {
        let (id, body) = el?;
        if id != CONTENT_ENCODING {
            continue;
        }
        count += 1;
        if count > 1 {
            return Ok((
                ContentEncoding::Unsupported("several content encodings".to_owned()),
                None,
            ));
        }
        let mut kind = 0;
        let mut scope = 1; // default: all frame contents
        let mut algo = 0; // default: zlib
        let mut settings = Vec::new();
        let mut has_compression = false;
        for el in Elements::new(body) {
            let (id, body) = el?;
            match id {
                CONTENT_ENCODING_TYPE => kind = uint(body)?,
                CONTENT_ENCODING_SCOPE => scope = uint(body)?,
                CONTENT_COMPRESSION => {
                    has_compression = true;
                    for el in Elements::new(body) {
                        let (id, body) = el?;
                        match id {
                            CONTENT_COMP_ALGO => algo = uint(body)?,
                            CONTENT_COMP_SETTINGS => settings = body.to_vec(),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        let encoding = match (kind, has_compression, algo) {
            (0, true, 3) => ContentEncoding::HeaderStripping(settings),
            (0, true, 0) => ContentEncoding::Zlib,
            (0, _, a) => ContentEncoding::Unsupported(match a {
                1 => "bzip2 compression".to_owned(),
                2 => "LZO compression".to_owned(),
                a => format!("compression algorithm {a}"),
            }),
            _ => ContentEncoding::Unsupported("encryption".to_owned()),
        };
        private_encoding = (scope & 2 != 0).then(|| encoding.clone());
        result = if scope & 1 != 0 {
            encoding
        } else {
            ContentEncoding::None
        };
    }
    Ok((result, private_encoding))
}

fn map_codec(id: &str, audio: Option<&AudioParams>, private: Option<&[u8]>) -> Result<CodecId> {
    let bits = audio.and_then(|a| a.bits_per_sample).unwrap_or(16);
    let pcm = |e| Ok(CodecId::Pcm(e));
    match id {
        "V_MPEG4/ISO/AVC" => Ok(CodecId::H264),
        "V_MPEGH/ISO/HEVC" => Ok(CodecId::Hevc),
        "V_AV1" => Ok(CodecId::Av1),
        "V_VP8" => Ok(CodecId::Vp8),
        "V_VP9" => Ok(CodecId::Vp9),
        "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/SP" | "V_MPEG4/ISO/AP" => Ok(CodecId::Mpeg4Part2),
        "V_PRORES" => Ok(CodecId::ProRes),
        "V_MS/VFW/FOURCC" => Ok(vfw_codec(private)),
        "A_MPEG/L3" => Ok(CodecId::Mp3),
        "A_MPEG/L2" | "A_MPEG/L1" => Ok(CodecId::Mp2),
        "A_OPUS" => Ok(CodecId::Opus),
        "A_FLAC" => Ok(CodecId::Flac),
        "A_VORBIS" => Ok(CodecId::Vorbis),
        "A_AC3" => Ok(CodecId::Ac3),
        "A_EAC3" => Ok(CodecId::Eac3),
        "A_ALAC" => Ok(CodecId::Alac),
        "A_PCM/INT/LIT" => match bits {
            8 => pcm(PcmEncoding::U8),
            16 => pcm(PcmEncoding::S16Le),
            24 => pcm(PcmEncoding::S24Le),
            32 => pcm(PcmEncoding::S32Le),
            b => Err(DemuxError::unsupported(
                FMT,
                format!("{b}-bit little-endian PCM"),
            )),
        },
        "A_PCM/INT/BIG" => match bits {
            8 => pcm(PcmEncoding::U8),
            16 => pcm(PcmEncoding::S16Be),
            24 => pcm(PcmEncoding::S24Be),
            32 => pcm(PcmEncoding::S32Be),
            b => Err(DemuxError::unsupported(
                FMT,
                format!("{b}-bit big-endian PCM"),
            )),
        },
        "A_PCM/FLOAT/IEEE" => match bits {
            64 => pcm(PcmEncoding::F64Le),
            _ => pcm(PcmEncoding::F32Le),
        },
        "A_MS/ACM" => Ok(private
            .and_then(|p| parse_wave_format(p, FMT).ok())
            .map_or_else(|| CodecId::Unknown(id.to_owned()), |wf| wf.codec)),
        "S_TEXT/UTF8" => Ok(CodecId::SubRip),
        "S_HDMV/PGS" => Ok(CodecId::Pgs),
        "S_VOBSUB" => Ok(CodecId::VobSub),
        "S_TEXT/ASS" | "S_TEXT/SSA" | "S_ASS" | "S_SSA" => Ok(CodecId::Ass),
        "S_TEXT/WEBVTT" | "D_WEBVTT/SUBTITLES" | "D_WEBVTT/CAPTIONS" | "D_WEBVTT/DESCRIPTIONS" => {
            Ok(CodecId::WebVtt)
        }
        other if other.starts_with("A_AAC") => Ok(CodecId::Aac),
        other => Ok(CodecId::Unknown(other.to_owned())),
    }
}

/// `V_MS/VFW/FOURCC` stores a BITMAPINFOHEADER; the FourCC is at offset 16.
fn vfw_codec(private: Option<&[u8]>) -> CodecId {
    let Some(fourcc) = private.and_then(|p| p.get(16..20)) else {
        return CodecId::Unknown("V_MS/VFW/FOURCC".to_owned());
    };
    match &fourcc.to_ascii_uppercase()[..] {
        b"H264" | b"X264" | b"AVC1" => CodecId::H264,
        b"HEVC" | b"H265" | b"HVC1" => CodecId::Hevc,
        b"XVID" | b"DIVX" | b"DX50" | b"FMP4" | b"MP4V" => CodecId::Mpeg4Part2,
        _ => CodecId::Unknown(format!("vfw:{}", String::from_utf8_lossy(fourcc))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One EBML element with a 1-byte size (bodies under 127 bytes).
    fn el(id: u32, body: &[u8]) -> Vec<u8> {
        let mut out: Vec<u8> = id
            .to_be_bytes()
            .into_iter()
            .skip_while(|&b| b == 0)
            .collect();
        assert!(body.len() < 127, "1-byte sizes only");
        out.push(0x80 | body.len() as u8);
        out.extend_from_slice(body);
        out
    }

    fn zlib_track(scope: u8, algo: u8, private: &[u8]) -> Vec<u8> {
        let compression = el(CONTENT_COMPRESSION, &el(CONTENT_COMP_ALGO, &[algo]));
        let encoding = [el(CONTENT_ENCODING_SCOPE, &[scope]), compression].concat();
        [
            el(TRACK_NUMBER, &[1]),
            el(TRACK_TYPE, &[17]),
            el(CODEC_ID, b"S_TEXT/UTF8"),
            el(CODEC_PRIVATE, private),
            el(CONTENT_ENCODINGS, &el(CONTENT_ENCODING, &encoding)),
        ]
        .concat()
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        miniz_oxide::deflate::compress_to_vec_zlib(data, 6)
    }

    #[test]
    fn zlib_frames_and_codec_private_are_inflated() -> Result<()> {
        let header = b"[Script Info]\nTitle: test\n";
        let track = parse_track_entry(&zlib_track(3, 0, &zlib(header)))?
            .ok_or_else(|| DemuxError::invalid(FMT, "no track"))?;
        assert_eq!(track.encoding, ContentEncoding::Zlib);
        assert_eq!(track.codec.extra_data.as_deref(), Some(&header[..]));
        let line = "Hello, world! Hello, world!".as_bytes();
        assert_eq!(track.encoding.decode(&zlib(line))?, line);
        assert!(track.encoding.decode(b"not zlib").is_err());
        Ok(())
    }

    #[test]
    fn encoding_scope_decides_what_is_compressed() -> Result<()> {
        // Scope 2: only the CodecPrivate is compressed, frames are plain.
        let track = parse_track_entry(&zlib_track(2, 0, &zlib(b"private")))?
            .ok_or_else(|| DemuxError::invalid(FMT, "no track"))?;
        assert_eq!(track.encoding, ContentEncoding::None);
        assert_eq!(track.codec.extra_data.as_deref(), Some(&b"private"[..]));
        // Scope 1: the CodecPrivate is stored as is.
        let track = parse_track_entry(&zlib_track(1, 0, b"plain"))?
            .ok_or_else(|| DemuxError::invalid(FMT, "no track"))?;
        assert_eq!(track.codec.extra_data.as_deref(), Some(&b"plain"[..]));
        Ok(())
    }

    #[test]
    fn unsupported_compression_fails_on_frames_not_on_open() -> Result<()> {
        let track = parse_track_entry(&zlib_track(3, 2, b"lzo data"))?
            .ok_or_else(|| DemuxError::invalid(FMT, "no track"))?;
        assert_eq!(
            track.encoding,
            ContentEncoding::Unsupported("LZO compression".to_owned())
        );
        assert_eq!(track.codec.extra_data, None);
        assert!(track.encoding.decode(b"frame").is_err());
        Ok(())
    }
}
