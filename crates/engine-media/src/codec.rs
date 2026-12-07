use std::fmt;
use std::sync::Arc;

use engine_core::{ColorInfo, Rotation};

use crate::MediaType;

/// Uncompressed PCM sample layouts found in WAV, MP4 and Matroska.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PcmEncoding {
    U8,
    S16Le,
    S16Be,
    S24Le,
    S24Be,
    S32Le,
    S32Be,
    F32Le,
    F32Be,
    F64Le,
    F64Be,
    /// G.711 A-law, 8 bits per sample.
    ALaw,
    /// G.711 µ-law, 8 bits per sample.
    MuLaw,
}

impl PcmEncoding {
    /// Bits per sample of one channel.
    pub fn bits_per_sample(self) -> u16 {
        match self {
            Self::U8 | Self::ALaw | Self::MuLaw => 8,
            Self::S16Le | Self::S16Be => 16,
            Self::S24Le | Self::S24Be => 24,
            Self::S32Le | Self::S32Be | Self::F32Le | Self::F32Be => 32,
            Self::F64Le | Self::F64Be => 64,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::U8 => "pcm_u8",
            Self::S16Le => "pcm_s16le",
            Self::S16Be => "pcm_s16be",
            Self::S24Le => "pcm_s24le",
            Self::S24Be => "pcm_s24be",
            Self::S32Le => "pcm_s32le",
            Self::S32Be => "pcm_s32be",
            Self::F32Le => "pcm_f32le",
            Self::F32Be => "pcm_f32be",
            Self::F64Le => "pcm_f64le",
            Self::F64Be => "pcm_f64be",
            Self::ALaw => "pcm_alaw",
            Self::MuLaw => "pcm_mulaw",
        }
    }
}

/// Identifies the compression format of a stream.
///
/// The list covers what the engine plans to decode plus common formats it
/// should at least *recognise*, so that `cadence-probe` can report them even
/// when no decoder backend exists yet. Anything else is kept verbatim in
/// [`CodecId::Unknown`] so no information is lost.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CodecId {
    // Video
    H264,
    Hevc,
    Av1,
    Vp8,
    Vp9,
    Mpeg4Part2,
    /// Apple ProRes (any 422 or 4444 profile; see `CodecParameters::profile`).
    ProRes,
    // Audio
    Pcm(PcmEncoding),
    Aac,
    Mp3,
    /// MPEG-1/2 Audio Layer I or II.
    Mp2,
    Flac,
    Opus,
    Vorbis,
    Ac3,
    Eac3,
    Alac,
    // Subtitles
    SubRip,
    Ass,
    WebVtt,
    /// 3GPP timed text in MP4 (`tx3g`, FFmpeg's `mov_text`).
    MovText,
    /// Blu-ray bitmap subtitles (HDMV Presentation Graphics, `.sup`).
    Pgs,
    /// DVD bitmap subtitles (VobSub).
    VobSub,
    /// A codec the container named but the engine does not recognise. Holds
    /// the container's own identifier: an MP4 FourCC or a Matroska codec ID.
    Unknown(String),
}

impl CodecId {
    pub fn media_type(&self) -> MediaType {
        match self {
            Self::H264
            | Self::Hevc
            | Self::Av1
            | Self::Vp8
            | Self::Vp9
            | Self::Mpeg4Part2
            | Self::ProRes => MediaType::Video,
            Self::Pcm(_)
            | Self::Aac
            | Self::Mp3
            | Self::Mp2
            | Self::Flac
            | Self::Opus
            | Self::Vorbis
            | Self::Ac3
            | Self::Eac3
            | Self::Alac => MediaType::Audio,
            Self::SubRip | Self::Ass | Self::WebVtt | Self::MovText | Self::Pgs | Self::VobSub => {
                MediaType::Subtitle
            }
            Self::Unknown(_) => MediaType::Data,
        }
    }

    /// Short lowercase name, matching common tool conventions where possible.
    pub fn name(&self) -> &str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
            Self::Vp8 => "vp8",
            Self::Vp9 => "vp9",
            Self::Mpeg4Part2 => "mpeg4",
            Self::ProRes => "prores",
            Self::Pcm(p) => p.name(),
            Self::Aac => "aac",
            Self::Mp3 => "mp3",
            Self::Mp2 => "mp2",
            Self::Flac => "flac",
            Self::Opus => "opus",
            Self::Vorbis => "vorbis",
            Self::Ac3 => "ac3",
            Self::Eac3 => "eac3",
            Self::Alac => "alac",
            Self::SubRip => "subrip",
            Self::Ass => "ass",
            Self::WebVtt => "webvtt",
            Self::MovText => "mov_text",
            Self::Pgs => "hdmv_pgs_subtitle",
            Self::VobSub => "dvd_subtitle",
            Self::Unknown(s) => s,
        }
    }
}

impl fmt::Display for CodecId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Parameters of an audio stream as declared by the container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioParams {
    pub sample_rate: u32,
    pub channels: u16,
    /// Bits per sample, when meaningful (PCM, FLAC). `None` for lossy codecs.
    pub bits_per_sample: Option<u16>,
}

/// Parameters of a video stream as declared by the container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoParams {
    /// Coded width in pixels.
    pub width: u32,
    /// Coded height in pixels.
    pub height: u32,
    /// Display size if it differs from the coded size (non-square pixels).
    /// Like the coded size, it is before [`rotation`](Self::rotation).
    pub display_width: Option<u32>,
    pub display_height: Option<u32>,
    /// Clockwise turn that shows the picture upright.
    pub rotation: Rotation,
    /// Colour description from the container (MP4 `colr`/`mdcv`/`clli`,
    /// Matroska `Colour`); fields it does not state are unspecified.
    /// Decoders may know more from the bitstream: see `VideoFrame::color`.
    pub color: ColorInfo,
}

/// Type-specific parameters of a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaParams {
    Audio(AudioParams),
    Video(VideoParams),
    None,
}

/// Everything a decoder needs to be configured for a stream.
#[derive(Clone, Debug, PartialEq)]
pub struct CodecParameters {
    pub codec: CodecId,
    /// Out-of-band decoder configuration, verbatim from the container:
    /// `avcC` for H.264, `hvcC` for HEVC, AudioSpecificConfig for AAC,
    /// Matroska `CodecPrivate`, and so on. Shared, so cloning stream info is cheap.
    pub extra_data: Option<Arc<[u8]>>,
    pub params: MediaParams,
    /// Average bit rate in bits per second, if the container declares one.
    pub bit_rate: Option<u64>,
    /// Container FourCC or codec string, kept for diagnostics.
    pub codec_tag: Option<String>,
    /// AAC profile (audio object type) or similar sub-format detail, for display.
    pub profile: Option<String>,
}

impl CodecParameters {
    pub fn new(codec: CodecId) -> Self {
        Self {
            codec,
            extra_data: None,
            params: MediaParams::None,
            bit_rate: None,
            codec_tag: None,
            profile: None,
        }
    }

    pub fn audio(&self) -> Option<&AudioParams> {
        match &self.params {
            MediaParams::Audio(a) => Some(a),
            _ => None,
        }
    }

    pub fn video(&self) -> Option<&VideoParams> {
        match &self.params {
            MediaParams::Video(v) => Some(v),
            _ => None,
        }
    }
}
