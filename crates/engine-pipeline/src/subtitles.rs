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
//! While a subtitle delay needs cues from elsewhere in the file, the
//! [`subtitle_reader`](crate::subtitle_reader) decodes them instead.
//!
//! Subtitle files (next to the video, or added by the application) are
//! parsed whole when added and become tracks of the same store.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};

use engine_io::{CancellableSource, IoOptions};
use engine_media::{CodecId, MediaType, Packet, StreamInfo};
use engine_subtitle::{CueStore, Decoder, FileTrack, SidecarFile, SubtitleError, TrackId};

use crate::{Events, PipelineEvent, Shared};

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

/// The decoders of the file's subtitle streams, by stream index: one set
/// for the demux thread, one for the subtitle reader. Only one of them
/// writes to the store at a time (`Shared::subtitle_reader`), as each
/// drops the cues still open when it jumps.
pub(crate) struct StreamDecoders {
    decoders: Vec<(usize, TrackId, Decoder)>,
    /// These are the subtitle reader's.
    reader: bool,
}

impl StreamDecoders {
    /// New decoders for `tracks` (stream index, track), for the subtitle
    /// reader.
    pub(crate) fn for_reader(streams: &[StreamInfo], tracks: &[(usize, TrackId)]) -> Self {
        Self {
            decoders: tracks
                .iter()
                .filter_map(|&(index, track)| {
                    let decoder = Decoder::new(streams.get(index)?).ok()?;
                    Some((index, track, decoder))
                })
                .collect(),
            reader: true,
        }
    }

    /// Makes the subtitle reader the one that writes to the store.
    pub(crate) fn take_over(&self, shared: &Shared) {
        // Under the lock, so the demux thread is not in the middle of it.
        let _store = lock(&shared.subtitles);
        shared.subtitle_reader.store(true, Ordering::Relaxed);
    }

    /// The store, if it is this set's turn to write to it.
    fn store<'a>(&self, shared: &'a Shared) -> Option<MutexGuard<'a, CueStore>> {
        let store = lock(&shared.subtitles);
        (shared.subtitle_reader.load(Ordering::Relaxed) == self.reader).then_some(store)
    }

    /// Decodes a subtitle packet into the store; `false` if `packet` is
    /// not from a subtitle stream.
    pub(crate) fn decode(&mut self, packet: &Packet, shared: &Shared, events: &Events) -> bool {
        let writes = shared.subtitle_reader.load(Ordering::Relaxed) == self.reader;
        let Some((_, track, decoder)) = self
            .decoders
            .iter_mut()
            .find(|(index, _, _)| *index == packet.stream_index)
        else {
            return false;
        };
        if !writes {
            return true;
        }
        let track = *track;
        match decoder.decode(packet) {
            Ok(cues) => {
                // Bitmap subtitles that wait for their end are shown
                // meanwhile; the ended cues replace them in the store.
                let open = decoder.open_cues().to_vec();
                if (!cues.is_empty() || !open.is_empty())
                    && let Some(mut store) = self.store(shared)
                {
                    store.insert(track, cues);
                    store.insert(track, open);
                }
            }
            Err(e) => {
                let _ = events.send(PipelineEvent::DecodeError {
                    media: MediaType::Subtitle,
                    message: e.to_string(),
                });
            }
        }
        true
    }

    /// The demuxer jumped: packets no longer follow the ones decoded, so
    /// cues waiting for their end are dropped (the store's too, as the
    /// packet that would end them may not be read again).
    pub(crate) fn reset(&mut self, shared: &Shared) {
        let mut store = self.store(shared);
        for (_, track, decoder) in &mut self.decoders {
            decoder.reset();
            if let Some(store) = &mut store {
                store.drop_open(*track);
            }
        }
    }

    /// The end of the file: cues waiting for their end get the default
    /// length.
    pub(crate) fn finish(&mut self, shared: &Shared) {
        let Some(mut store) = self.store(shared) else {
            return;
        };
        for (_, track, decoder) in &mut self.decoders {
            store.insert(*track, decoder.finish());
        }
    }
}

pub(crate) fn lock(store: &Mutex<CueStore>) -> MutexGuard<'_, CueStore> {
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
    let decoders = StreamDecoders {
        decoders,
        reader: false,
    };
    (tracks, decoders)
}

/// Reads and parses a subtitle file: one track, or one per language of a
/// VobSub index, but never none.
pub(crate) fn read_file(path: &Path, io: &IoOptions) -> Result<Vec<FileTrack>, SubtitleError> {
    let tracks = engine_subtitle::load_file_tracks_with(path, |p| {
        let mut bytes = Vec::new();
        CancellableSource::open_file(p, io)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    })?;
    if tracks.is_empty() {
        return Err(SubtitleError::Invalid(format!(
            "{}: no subtitle track",
            path.display()
        )));
    }
    Ok(tracks)
}

/// Adds the tracks read from the file at `path` to the store.
pub(crate) fn add_file(
    path: &Path,
    sidecar: Option<&SidecarFile>,
    tracks: Vec<FileTrack>,
    store: &Mutex<CueStore>,
) -> Vec<SubtitleTrack> {
    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(engine_subtitle::FileFormat::from_extension);
    let mut store = lock(store);
    tracks
        .into_iter()
        .map(|t| {
            let id = store.add_track();
            store.insert(id, t.cues);
            SubtitleTrack {
                id,
                source: SubtitleSource::File(path.to_path_buf()),
                codec: format.map_or(CodecId::SubRip, engine_subtitle::FileFormat::codec),
                // What the file says first, then its name.
                language: t
                    .language
                    .or_else(|| sidecar.and_then(|s| s.language.clone())),
                title: path.file_name().map(|n| n.to_string_lossy().into_owned()),
                is_default: false,
                is_forced: sidecar.is_some_and(|s| s.is_forced),
            }
        })
        .collect()
}
