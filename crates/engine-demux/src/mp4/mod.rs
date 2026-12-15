//! ISO Base Media File Format (MP4, M4A, MOV) demuxer.
//!
//! An MP4 file is a tree of *boxes*. The `moov` box holds the index: for
//! every track (`trak`) a *sample table* (`stbl`) that lists where each
//! sample lives in the file, how big it is, its timestamps and whether it is
//! a keyframe. The media bytes themselves sit in `mdat`.
//!
//! Because the index is complete up front, this demuxer reads `moov` into
//! memory once, flattens each sample table into a `Vec<Sample>`, and then
//! serves packets by seeking straight to their offsets. Fragmented files
//! (`moof` boxes after `moov`) are merged into the same tables on open. Seeking is a binary
//! search over that table; no scanning of media data is ever needed.

mod boxes;
mod fragment;
mod meta;
mod track;

use std::io::SeekFrom;
use std::time::Duration;

use engine_core::{Rational, rescale};
use engine_io::{MediaSource, ReadBytesExt};
use engine_media::{ContainerFormat, MediaType, Packet, StreamInfo, Tags};

use self::boxes::{Boxes, FMT, find, full_box};
use self::track::Track;
use crate::{DemuxError, Demuxer, Result};

pub(crate) use self::track::{h264_profile, hevc_profile, prores_profile};

/// The `moov` box is read whole. Real files keep it to a few MiB even for
/// hours of video; this cap rejects corrupt sizes before allocating.
const MAX_MOOV_SIZE: u64 = 256 * 1024 * 1024;

/// How far (in decode time) one track may be read ahead of another before
/// [`pick_next`] leaves file order. Well-interleaved files stay within
/// about a second, so their reads remain sequential.
const MAX_INTERLEAVE_SKEW_NS: i64 = 1_000_000_000;

/// The next sample of one track, for [`pick_next`].
#[derive(Clone, Copy, Debug)]
struct Candidate {
    track: usize,
    offset: u64,
    dts_ns: i64,
}

/// Chooses the track to read from: among the tracks whose next sample is
/// at most [`MAX_INTERLEAVE_SKEW_NS`] after the earliest next sample, the
/// one stored first in the file. The earliest sample always qualifies, so
/// no track falls further behind than the skew.
fn pick_next(candidates: impl Iterator<Item = Candidate> + Clone) -> Option<usize> {
    let earliest = candidates.clone().map(|c| c.dts_ns).min()?;
    let limit = earliest.saturating_add(MAX_INTERLEAVE_SKEW_NS);
    candidates
        .filter(|c| c.dts_ns <= limit)
        .min_by_key(|c| c.offset)
        .map(|c| c.track)
}

pub(crate) struct Mp4Demuxer {
    source: Box<dyn MediaSource>,
    tracks: Vec<Track>,
    streams: Vec<StreamInfo>,
    tags: Tags,
    duration: Option<Duration>,
    /// Next sample index per track.
    cursors: Vec<usize>,
    /// Read the data of this kind of stream only.
    only: Option<MediaType>,
}

impl std::fmt::Debug for Mp4Demuxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mp4Demuxer")
            .field("streams", &self.streams.len())
            .field("cursors", &self.cursors)
            .finish_non_exhaustive()
    }
}

impl Mp4Demuxer {
    pub(crate) fn open(mut source: Box<dyn MediaSource>) -> Result<Self> {
        let file_len = source.byte_len();
        let mut moov: Option<Vec<u8>> = None;
        // Movie fragments with the file offset of each box.
        let mut moofs: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut pos = 0u64;
        source.seek(SeekFrom::Start(0))?;

        // Walk the top-level boxes, reading only `moov` and `moof`.
        loop {
            if file_len.is_some_and(|l| pos + 8 > l) {
                break;
            }
            source.seek(SeekFrom::Start(pos))?;
            let Ok(size32) = source.read_u32_be() else {
                break;
            };
            let kind: [u8; 4] = source.read_byte_array()?;
            let (header, size) = match size32 {
                0 => (8, file_len.map_or(u64::MAX, |l| l - pos)),
                1 => (16, source.read_u64_be()?),
                n => (8, u64::from(n)),
            };
            if size < header {
                return Err(DemuxError::invalid(
                    FMT,
                    "top-level box smaller than its header",
                ));
            }
            match &kind {
                b"moov" => {
                    let body = size - header;
                    if body > MAX_MOOV_SIZE {
                        return Err(DemuxError::invalid(FMT, "moov box is implausibly large"));
                    }
                    moov = Some(source.read_vec(body)?);
                }
                b"moof" => {
                    let body = size - header;
                    if body > MAX_MOOV_SIZE {
                        return Err(DemuxError::invalid(FMT, "moof box is implausibly large"));
                    }
                    moofs.push((pos, source.read_vec(body)?));
                }
                _ => {}
            }
            pos = match pos.checked_add(size) {
                Some(p) => p,
                None => break,
            };
        }
        let moov = moov.ok_or_else(|| DemuxError::invalid(FMT, "no moov box"))?;
        let mvex = find(&moov, b"mvex")?
            .map(fragment::parse_mvex)
            .transpose()?;
        let fragmented = mvex.is_some();

        let (movie_timescale, movie_duration) = match find(&moov, b"mvhd")? {
            Some(mvhd) => {
                let (v, _, mut r) = full_box(mvhd)?;
                if v == 1 {
                    r.skip(16)?;
                    (r.u32_be()?, r.u64_be()?)
                } else {
                    r.skip(8)?;
                    (r.u32_be()?, u64::from(r.u32_be()?))
                }
            }
            None => (0, 0),
        };

        let mut tracks = Vec::new();
        for b in Boxes::new(&moov) {
            let (kind, payload) = b?;
            if &kind == b"trak"
                && let Some(t) =
                    track::parse_trak(payload, tracks.len(), movie_timescale, fragmented)?
            {
                tracks.push(t);
            }
        }
        let mut fragment_duration = None;
        if let Some((trex, mehd)) = &mvex {
            for (start, moof) in &moofs {
                fragment::append_moof(moof, *start, trex, &mut tracks)?;
            }
            tracks.retain(|t| !t.samples.is_empty());
            for (i, t) in tracks.iter_mut().enumerate() {
                t.info.index = i;
                t.finish();
            }
            fragment_duration = *mehd;
        }
        if tracks.is_empty() {
            return Err(DemuxError::invalid(FMT, "no playable tracks"));
        }
        mark_defaults(&mut tracks);

        let tags = meta::parse_movie_tags(&moov)?;
        // In a fragmented file `mvhd` covers only the samples in `moov`;
        // `mehd` (when the writer knew it) gives the whole duration.
        let movie_duration = if fragmented {
            fragment_duration.unwrap_or(0)
        } else {
            movie_duration
        };
        let duration = Rational::per_second(u64::from(movie_timescale))
            .filter(|_| movie_duration > 0 && movie_duration != u64::from(u32::MAX))
            .and_then(|tb| tb.ticks_to_duration(i64::try_from(movie_duration).ok()?))
            .or_else(|| tracks.iter().filter_map(|t| t.info.duration_as()).max());

        let streams = tracks.iter().map(|t| t.info.clone()).collect();
        let cursors = vec![0; tracks.len()];
        Ok(Self {
            source,
            tracks,
            streams,
            tags,
            duration,
            cursors,
            only: None,
        })
    }

    /// The track that drives seeking: the first video track, else the first track.
    fn reference_track(&self) -> usize {
        self.tracks
            .iter()
            .position(|t| t.info.media_type == MediaType::Video)
            .unwrap_or(0)
    }
}

/// MP4 has no "default track" flag as such. Writers (FFmpeg, Apple) set the
/// `tkhd` "enabled" flag on the track of each kind to play by default and
/// clear it on its alternatives, so the first enabled track of each media
/// type is the default; when none of a type is enabled, the first one.
fn mark_defaults(tracks: &mut [Track]) {
    let mut seen = Vec::new();
    for pass_enabled_only in [true, false] {
        for t in tracks.iter_mut() {
            if (t.enabled || !pass_enabled_only) && !seen.contains(&t.info.media_type) {
                seen.push(t.info.media_type);
                t.info.is_default = true;
            }
        }
    }
}

impl Demuxer for Mp4Demuxer {
    fn format(&self) -> ContainerFormat {
        ContainerFormat::Mp4
    }

    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    fn tags(&self) -> &Tags {
        &self.tags
    }

    fn duration(&self) -> Option<Duration> {
        self.duration
    }

    fn read_packet(&mut self) -> Result<Option<Packet>> {
        // Serve samples in file order, as the muxer interleaved them, but
        // never let one track run more than `MAX_INTERLEAVE_SKEW_NS` ahead of
        // another: some files store long runs of one track (seconds of
        // video, then the audio), and a player whose packet queues have a
        // bounded size would otherwise starve the lagging track.
        let candidates = self
            .tracks
            .iter()
            .zip(&self.cursors)
            .enumerate()
            .filter_map(|(i, (t, &c))| {
                t.samples.get(c).map(|s| Candidate {
                    track: i,
                    offset: s.offset,
                    dts_ns: rescale(s.dts, t.info.time_base, Rational::NANOSECOND),
                })
            });
        let Some(ti) = pick_next(candidates) else {
            return Ok(None);
        };
        let sample = self.tracks[ti].samples[self.cursors[ti]];
        self.cursors[ti] += 1;

        let info = &self.tracks[ti].info;
        let data = if self.only.is_some_and(|m| m != info.media_type) {
            Vec::new()
        } else {
            self.source.seek(SeekFrom::Start(sample.offset))?;
            self.source.read_vec(u64::from(sample.size))?
        };
        Ok(Some(Packet {
            stream_index: ti,
            pts: Some(sample.pts),
            dts: Some(sample.dts),
            duration: Some(i64::from(sample.duration)),
            time_base: info.time_base,
            is_keyframe: sample.keyframe,
            byte_pos: Some(sample.offset),
            // MP4 trims encoder padding through the edit list instead.
            discard_padding: Duration::ZERO,
            data,
        }))
    }

    fn read_data_of(&mut self, only: Option<MediaType>) {
        self.only = only;
    }

    fn seek(&mut self, target: Duration) -> Result<()> {
        let rt = self.reference_track();
        let reference = &self.tracks[rt];
        let ticks = reference.info.time_base.duration_to_ticks(target);

        // The last keyframe shown at or before the target. A keyframe is
        // never decoded after it is shown, so all candidates are among the
        // samples decoded by then. Picking by decode time instead could land
        // on the next keyframe: with B-frames it is decoded before frames
        // shown earlier, and the picture at the target was never decoded.
        let samples = &reference.samples;
        let at = samples.partition_point(|s| s.dts <= ticks);
        if at == samples.len()
            && ticks >= samples.last().map_or(0, |s| s.dts + i64::from(s.duration))
        {
            for (i, t) in self.tracks.iter().enumerate() {
                self.cursors[i] = t.samples.len();
            }
            return Ok(());
        }
        let mut k = at.saturating_sub(1);
        while k > 0 && !(samples[k].keyframe && samples[k].pts <= ticks) {
            k -= 1;
        }
        let anchor = samples[k].dts;
        let anchor_tb = reference.info.time_base;
        self.cursors[rt] = k;

        for (i, t) in self.tracks.iter().enumerate() {
            if i == rt {
                continue;
            }
            let local = engine_core::rescale(anchor, anchor_tb, t.info.time_base);
            let at = t.samples.partition_point(|s| s.dts <= local);
            // Audio starts one packet earlier: decoders need the packet
            // before the first one they play (AAC overlap, MP3 bit
            // reservoir); the caller trims what is before the target.
            let back = if t.info.media_type == MediaType::Audio {
                2
            } else {
                1
            };
            self.cursors[i] = at.saturating_sub(back);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;
