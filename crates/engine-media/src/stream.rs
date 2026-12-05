use std::fmt;

use engine_core::Rational;

use crate::{CodecParameters, Tags};

/// A container file format the engine can demux.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ContainerFormat {
    /// RIFF/WAVE.
    Wav,
    /// ISO Base Media File Format: MP4, M4A, MOV.
    Mp4,
    /// Matroska (`.mkv`, `.mka`).
    Matroska,
    /// WebM, the restricted Matroska profile.
    WebM,
    /// Ogg (`.ogg`, `.oga`, `.opus`) with Vorbis, Opus or FLAC.
    Ogg,
    /// Native FLAC (`.flac`).
    Flac,
    /// Raw MPEG audio frames (`.mp3`, `.mp2`), optionally with ID3 tags.
    Mp3,
    /// Raw AAC in ADTS frames (`.aac`).
    Adts,
}

impl ContainerFormat {
    pub fn name(self) -> &'static str {
        match self {
            Self::Wav => "WAV",
            Self::Mp4 => "MP4",
            Self::Matroska => "Matroska",
            Self::WebM => "WebM",
            Self::Ogg => "Ogg",
            Self::Flac => "FLAC",
            Self::Mp3 => "MPEG audio",
            Self::Adts => "ADTS",
        }
    }
}

impl fmt::Display for ContainerFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The broad kind of an elementary stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaType {
    Audio,
    Video,
    Subtitle,
    /// Anything else: timecode, chapters-as-tracks, unknown handlers.
    Data,
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Subtitle => "subtitle",
            Self::Data => "data",
        })
    }
}

/// Everything known about one elementary stream before decoding it.
///
/// All time values (`start_time`, `duration`) are in ticks of `time_base`.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamInfo {
    /// Position in [`crate::Packet::stream_index`] numbering (0-based, dense).
    pub index: usize,
    /// The container's own identifier (MP4 track ID, Matroska track number).
    pub container_id: u64,
    pub media_type: MediaType,
    pub codec: CodecParameters,
    pub time_base: Rational,
    /// Timestamp of the earliest packet. Negative when the stream starts
    /// with encoder priming (AAC, MP3) that is decoded but not presented.
    pub start_time: Option<i64>,
    /// Presented length: from where presentation begins (`start_time`, or
    /// zero when that is negative) to the end of the real content. Encoder
    /// padding after the end is not counted.
    pub duration: Option<i64>,
    /// Number of packets (samples, in MP4 terms), when the container records it.
    pub packet_count: Option<u64>,
    /// Average frame rate for video, when it can be derived.
    pub frame_rate: Option<Rational>,
    /// ISO 639-2 or BCP 47 language code.
    pub language: Option<String>,
    pub title: Option<String>,
    /// Container marks this stream as the default choice for its type.
    pub is_default: bool,
    /// Container marks this stream as forced: shown even when the user has
    /// not asked for subtitles (e.g. translations of foreign dialogue).
    pub is_forced: bool,
    pub tags: Tags,
}

impl StreamInfo {
    /// A stream with only the required fields filled in.
    pub fn new(index: usize, codec: CodecParameters, time_base: Rational) -> Self {
        Self {
            index,
            container_id: index as u64,
            media_type: codec.codec.media_type(),
            codec,
            time_base,
            start_time: None,
            duration: None,
            packet_count: None,
            frame_rate: None,
            language: None,
            title: None,
            is_default: false,
            is_forced: false,
            tags: Tags::default(),
        }
    }

    pub fn duration_as(&self) -> Option<std::time::Duration> {
        self.duration
            .and_then(|d| self.time_base.ticks_to_duration(d))
    }

    /// Where the presented content ends: the start of presentation plus
    /// [`duration`](Self::duration). Decoded samples after it are encoder
    /// padding.
    pub fn end_as(&self) -> Option<std::time::Duration> {
        let start = self.start_time.unwrap_or(0).max(0);
        self.duration
            .and_then(|d| self.time_base.ticks_to_duration(start.saturating_add(d)))
    }
}
