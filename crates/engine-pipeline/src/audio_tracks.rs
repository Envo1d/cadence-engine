//! Audio track listing, choice at open and the hand-over of a new decoder
//! when the track changes during playback.
//!
//! Switching is a seek to the current position that also changes which
//! stream feeds the audio thread (see [`Pipeline::switch_audio`]):
//!
//! 1. The caller opens the new decoder ([`Pipeline::open_audio_track`]), so
//!    a track that cannot be decoded fails before anything changes.
//! 2. [`Pipeline::switch_audio`] puts the decoder in a slot tagged with the
//!    next seek generation, then seeks: the queues empty and the demux
//!    thread gets the new stream index with the seek command.
//! 3. The demux thread routes the new stream's packets to the audio queue
//!    from the seek on, and sends the usual `Flush` marker.
//! 4. The audio thread, at a `Flush` of that generation or later, takes the
//!    decoder from the slot in place of the old one. Its converter rebuilds
//!    the resampler for the new rate and channel count.
//!
//! The slot rather than the queue carries the decoder because a later seek
//! may empty the queue (or refuse the marker) before the audio thread sees
//! it; the slot keeps the newest decoder until a flush picks it up, and a
//! second switch simply replaces it.
//!
//! [`Pipeline::switch_audio`]: crate::Pipeline::switch_audio
//! [`Pipeline::open_audio_track`]: crate::Pipeline::open_audio_track

use std::fmt;
use std::time::Duration;

use engine_codec::{AudioDecoder, Opened, Registry};
use engine_media::{CodecId, MediaType, StreamInfo};

/// An audio track of the file that can be played.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioTrack {
    /// Identifies the track: its stream's index in the file
    /// ([`StreamInfo::index`]). Pass it to `select_audio_track`.
    pub id: usize,
    pub codec: CodecId,
    /// ISO 639-2 (`"eng"`) or BCP 47 (`"en-US"`) code from the container;
    /// `None` when undetermined.
    pub language: Option<String>,
    /// The track's name in the container (Matroska `Name`, MP4 track name).
    pub title: Option<String>,
    pub channels: u16,
    pub sample_rate: u32,
    /// The container marks it as the one to play by default.
    pub is_default: bool,
    /// A decoder backend claims the codec. Opening can still fail (e.g. an
    /// unusual profile), which selecting the track reports.
    pub supported: bool,
}

impl AudioTrack {
    pub(crate) fn new(stream: &StreamInfo, registry: &Registry) -> Self {
        let audio = stream.codec.audio();
        Self {
            id: stream.index,
            codec: stream.codec.codec.clone(),
            language: stream.language.clone(),
            title: stream.title.clone(),
            channels: audio.map_or(0, |a| a.channels),
            sample_rate: audio.map_or(0, |a| a.sample_rate),
            is_default: stream.is_default,
            supported: registry.backends().any(|b| b.supports(&stream.codec.codec)),
        }
    }

    /// A short label for a menu: `"eng · English Stereo · AAC 2ch"`.
    pub fn label(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for AudioTrack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(language) = &self.language {
            write!(f, "{language} · ")?;
        }
        if let Some(title) = &self.title {
            write!(f, "{title} · ")?;
        }
        let codec = self.codec.name().to_ascii_uppercase();
        write!(f, "{codec} {}ch", self.channels)
    }
}

/// `true` if a track's `language` is the one asked for: the same code
/// ignoring case, or the same primary language of a BCP 47 tag (`"en-US"`
/// matches `"en"`).
pub(crate) fn language_matches(language: Option<&str>, wanted: &str) -> bool {
    let Some(language) = language else {
        return false;
    };
    let primary = |s: &str| s.split(['-', '_']).next().unwrap_or(s).to_ascii_lowercase();
    language.eq_ignore_ascii_case(wanted) || primary(language) == primary(wanted)
}

/// The audio streams in the order to try them at open: those in the
/// preferred language (the default one among them first), then the
/// file's default (else first) audio stream, then the others in file order.
pub(crate) fn candidates<'a>(
    streams: &'a [StreamInfo],
    preferred: Option<&StreamInfo>,
    language: Option<&str>,
) -> Vec<&'a StreamInfo> {
    let audio: Vec<&StreamInfo> = streams
        .iter()
        .filter(|s| s.media_type == MediaType::Audio)
        .collect();
    let mut order: Vec<&StreamInfo> = Vec::with_capacity(audio.len());
    let add = |s: &'a StreamInfo, order: &mut Vec<&'a StreamInfo>| {
        if !order.iter().any(|o| o.index == s.index) {
            order.push(s);
        }
    };
    if let Some(wanted) = language {
        let in_language = audio
            .iter()
            .filter(|s| language_matches(s.language.as_deref(), wanted));
        for s in in_language.clone().filter(|s| s.is_default) {
            add(s, &mut order);
        }
        for s in in_language {
            add(s, &mut order);
        }
    }
    if let Some(p) = preferred
        && let Some(s) = audio.iter().find(|s| s.index == p.index)
    {
        add(s, &mut order);
    }
    for s in &audio {
        add(s, &mut order);
    }
    order
}

/// A decoder opened for another audio track, ready for
/// [`Pipeline::switch_audio`](crate::Pipeline::switch_audio).
pub struct AudioSwitch {
    pub(crate) stream: StreamInfo,
    pub(crate) opened: Opened<Box<dyn AudioDecoder>>,
}

impl AudioSwitch {
    /// The stream it decodes.
    pub fn stream(&self) -> &StreamInfo {
        &self.stream
    }
}

impl fmt::Debug for AudioSwitch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioSwitch")
            .field("stream", &self.stream.index)
            .field("backend", &self.opened.backend)
            .finish_non_exhaustive()
    }
}

/// What the audio thread takes over at the flush of `generation` (or a
/// later one).
#[derive(Debug)]
pub(crate) struct NewAudio {
    pub(crate) generation: u64,
    pub(crate) decoder: Box<dyn AudioDecoder>,
    /// Where the new stream's presented content ends.
    pub(crate) end: Option<Duration>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_core::Rational;
    use engine_media::{AudioParams, CodecParameters, MediaParams};

    fn stream(index: usize, language: Option<&str>, is_default: bool) -> StreamInfo {
        let mut codec = CodecParameters::new(CodecId::Aac);
        codec.params = MediaParams::Audio(AudioParams {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: None,
        });
        let mut s = StreamInfo::new(index, codec, Rational::NANOSECOND);
        s.language = language.map(str::to_owned);
        s.is_default = is_default;
        s
    }

    fn ids(v: &[&StreamInfo]) -> Vec<usize> {
        v.iter().map(|s| s.index).collect()
    }

    #[test]
    fn languages_match_by_code_or_primary_subtag() {
        assert!(language_matches(Some("rus"), "RUS"));
        assert!(language_matches(Some("en-US"), "en"));
        assert!(language_matches(Some("en"), "en-GB"));
        assert!(!language_matches(Some("eng"), "en"));
        assert!(!language_matches(None, "eng"));
    }

    #[test]
    fn candidates_prefer_language_then_default_then_file_order() {
        let streams = vec![
            stream(0, Some("eng"), false),
            stream(1, Some("rus"), false),
            stream(2, Some("rus"), true),
            stream(3, Some("jpn"), false),
        ];
        assert_eq!(
            ids(&candidates(&streams, Some(&streams[3]), Some("rus"))),
            [2, 1, 3, 0]
        );
        assert_eq!(
            ids(&candidates(&streams, Some(&streams[3]), None)),
            [3, 0, 1, 2]
        );
        assert_eq!(ids(&candidates(&streams, None, Some("fre"))), [0, 1, 2, 3]);
    }

    #[test]
    fn labels_name_language_title_codec_and_channels() {
        let mut s = stream(1, Some("rus"), false);
        s.title = Some("Russian Mono".into());
        let t = AudioTrack::new(&s, &Registry::with_builtin());
        assert!(t.supported);
        assert_eq!(t.label(), "rus · Russian Mono · AAC 2ch");
        let t = AudioTrack::new(&stream(0, None, false), &Registry::new());
        assert!(!t.supported);
        assert_eq!(t.label(), "AAC 2ch");
    }
}
