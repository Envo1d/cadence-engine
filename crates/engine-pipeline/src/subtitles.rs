//! Subtitle tracks of a pipeline.
//!
//! Text subtitles are tiny and cheap to parse, so they get no thread or
//! queue of their own: the demux thread decodes the packets of *every*
//! supported subtitle stream as it reads them and adds the cues to a
//! shared [`CueStore`]. Cues are kept for the whole session (a re-read
//! after a seek adds nothing new). Switching tracks is therefore instant:
//! the cues of every track around the current position are already there,
//! and the consumer only chooses which track to show.
//!
//! Subtitle files (next to the video, or added by the application) are
//! parsed whole when added and become tracks of the same store.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use engine_media::{CodecId, MediaType, Packet, StreamInfo};
use engine_subtitle::{CueStore, Decoder, SidecarFile, TrackId};

use crate::{Events, PipelineEvent};

/// Where a subtitle track comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubtitleSource {
    /// A stream of the media file ([`StreamInfo::index`]).
    Stream { index: usize },
    /// A subtitle file.
    File(PathBuf),
}

/// A subtitle track that can be shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleTrack {
    pub id: TrackId,
    pub source: SubtitleSource,
    pub codec: CodecId,
    /// ISO 639-2 or BCP 47 code, from the container or the file name.
    pub language: Option<String>,
    /// The track's name in the container, or the file name.
    pub title: Option<String>,
    pub is_default: bool,
    /// Meant to be shown even without subtitles switched on (translations
    /// of foreign-language dialogue or signs).
    pub is_forced: bool,
}

/// The decoders the demux thread runs, by stream index.
pub(crate) struct StreamDecoders {
    decoders: Vec<(usize, TrackId, Decoder)>,
}

impl StreamDecoders {
    /// Decodes a subtitle packet into the store; `false` if `packet` is
    /// not from a subtitle stream.
    pub(crate) fn decode(
        &mut self,
        packet: &Packet,
        store: &Mutex<CueStore>,
        events: &Events,
    ) -> bool {
        let Some((_, track, decoder)) = self
            .decoders
            .iter_mut()
            .find(|(index, _, _)| *index == packet.stream_index)
        else {
            return false;
        };
        match decoder.decode(packet) {
            Ok(cues) if !cues.is_empty() => lock(store).insert(*track, cues),
            Ok(_) => {}
            Err(e) => {
                let _ = events.send(PipelineEvent::DecodeError {
                    media: MediaType::Subtitle,
                    message: e.to_string(),
                });
            }
        }
        true
    }
}

pub(crate) fn lock(store: &Mutex<CueStore>) -> std::sync::MutexGuard<'_, CueStore> {
    // A panic elsewhere cannot leave the store half-updated in a way that
    // matters: at worst some cues of one packet are missing.
    store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Sets up a track for every subtitle stream; unsupported ones are
/// reported as skipped.
pub(crate) fn open_streams(
    streams: &[StreamInfo],
    store: &mut CueStore,
    events: &Events,
) -> (Vec<SubtitleTrack>, StreamDecoders) {
    let mut tracks = Vec::new();
    let mut decoders = Vec::new();
    for s in streams
        .iter()
        .filter(|s| s.media_type == MediaType::Subtitle)
    {
        match Decoder::new(s) {
            Ok(d) => {
                let id = store.add_track();
                decoders.push((s.index, id, d));
                tracks.push(SubtitleTrack {
                    id,
                    source: SubtitleSource::Stream { index: s.index },
                    codec: s.codec.codec.clone(),
                    language: s.language.clone(),
                    title: s.title.clone(),
                    is_default: s.is_default,
                    is_forced: s.is_forced,
                });
            }
            Err(e) => {
                let _ = events.send(PipelineEvent::StreamSkipped {
                    media: MediaType::Subtitle,
                    reason: format!("stream {}: {e}", s.index),
                });
            }
        }
    }
    (tracks, StreamDecoders { decoders })
}

/// Parses a subtitle file into a new track.
pub(crate) fn add_file(
    path: &Path,
    sidecar: Option<&SidecarFile>,
    store: &Mutex<CueStore>,
) -> Result<SubtitleTrack, engine_subtitle::SubtitleError> {
    let cues = engine_subtitle::load_file(path)?;
    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(engine_subtitle::FileFormat::from_extension);
    let mut store = lock(store);
    let id = store.add_track();
    store.insert(id, cues);
    Ok(SubtitleTrack {
        id,
        source: SubtitleSource::File(path.to_path_buf()),
        codec: format.map_or(CodecId::SubRip, engine_subtitle::FileFormat::codec),
        language: sidecar.and_then(|s| s.language.clone()),
        title: path.file_name().map(|n| n.to_string_lossy().into_owned()),
        is_default: false,
        is_forced: sidecar.is_some_and(|s| s.is_forced),
    })
}
