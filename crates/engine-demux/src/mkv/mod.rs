//! Matroska and WebM demuxer (RFC 9559).
//!
//! Matroska is built on EBML, a binary XML-like format. The file is one
//! `Segment` holding level-1 elements: `Info` (timestamp scale, duration),
//! `Tracks`, optional `Cues` (a seek index) and `Tags`, and a long run of
//! `Cluster`s carrying the media. Each cluster has a base timestamp and a
//! list of blocks; a block holds one frame (or several, "laced") of one
//! track, timestamped relative to its cluster.
//!
//! Unlike MP4, there is no complete per-frame index, so packets are read by
//! walking clusters sequentially. To also support live-written files whose
//! clusters have an *unknown size*, the reader does not recurse into
//! clusters: it reads elements one after another, treating `Cluster` as a
//! marker that resets the cluster timestamp and descending into its children
//! as if they were siblings.

mod ebml;
mod ids;
mod tracks;

use std::collections::{HashMap, VecDeque};
use std::io::SeekFrom;
use std::time::Duration;

use engine_core::Rational;
use engine_io::{MediaSource, ReadBytesExt};
use engine_media::{
    ContainerFormat, MediaType, Packet, Picture, PictureKind, StreamInfo, TagKey, Tags,
};

use self::ebml::{Elements, FMT, float, int, read_id, read_size, string, uint, vint};
use self::ids::*;
use self::tracks::TrackEntry;
use crate::{DemuxError, Demuxer, Result};

/// Header elements (Info, Tracks, Tags, Cues) are read into memory whole.
const MAX_HEADER_ELEMENT: u64 = 64 * 1024 * 1024;
/// Largest single block accepted; a 4K intra frame is a few MiB.
const MAX_BLOCK_SIZE: u64 = 256 * 1024 * 1024;
const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
struct CuePoint {
    /// In segment ticks (TimestampScale units).
    time: u64,
    track: u64,
    /// Relative to the start of the segment data.
    cluster_pos: u64,
    /// Position of the block inside the cluster's data, if indexed.
    relative_pos: Option<u64>,
    /// How long the block lasts, in segment ticks (written for subtitles).
    duration: Option<u64>,
}

/// How far back a seek looks for subtitle cues that are still on screen
/// at the target when the index gives no cue duration.
const SUBTITLE_LOOKBACK: Duration = Duration::from_secs(30);
/// Most subtitle blocks re-read through the index on one seek.
const MAX_SUBTITLE_REREADS: usize = 64;

pub(crate) struct MkvDemuxer {
    source: Box<dyn MediaSource>,
    format: ContainerFormat,
    streams: Vec<StreamInfo>,
    tracks: Vec<TrackEntry>,
    /// Matroska track number to stream index.
    by_number: HashMap<u64, usize>,
    tags: Tags,
    duration: Option<Duration>,
    time_base: Rational,
    segment_start: u64,
    segment_end: Option<u64>,
    first_cluster: Option<u64>,
    cues: Vec<CuePoint>,
    cluster_ts: Option<i64>,
    pending: VecDeque<Packet>,
    /// Set after a cue-based seek: `(stream index, keyframe time)`. Packets
    /// that end before the keyframe are dropped until the keyframe arrives.
    skip_until: Option<(usize, i64)>,
    /// While skipping: the last dropped packet of each audio stream, kept
    /// as decoder pre-roll (see `read_packet`).
    preroll: Vec<Option<Packet>>,
    /// Read the data of this kind of stream only.
    only: Option<MediaType>,
}

impl std::fmt::Debug for MkvDemuxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MkvDemuxer")
            .field("format", &self.format)
            .field("streams", &self.streams.len())
            .field("cues", &self.cues.len())
            .finish_non_exhaustive()
    }
}

/// Raw header elements collected before the first cluster.
#[derive(Default)]
struct Header {
    info: Option<Vec<u8>>,
    tracks: Option<Vec<u8>>,
    tags: Option<Vec<u8>>,
    cues: Option<Vec<u8>>,
    /// Position and size of the Attachments body: fonts can make it large,
    /// so it is walked in place instead of read whole.
    attachments: Option<(u64, u64)>,
    seek_head: Vec<(u32, u64)>,
}

impl MkvDemuxer {
    pub(crate) fn open(mut source: Box<dyn MediaSource>) -> Result<Self> {
        source.seek(SeekFrom::Start(0))?;
        let file_len = source.byte_len();

        // --- EBML header
        if read_id(&mut *source)? != EBML {
            return Err(DemuxError::invalid(FMT, "missing EBML header"));
        }
        let size = read_size(&mut *source)?
            .ok_or_else(|| DemuxError::invalid(FMT, "EBML header of unknown size"))?;
        let ebml_header = source.read_vec(size.min(4096))?;
        let mut format = ContainerFormat::Matroska;
        for el in Elements::new(&ebml_header) {
            let (id, body) = el?;
            if id == DOC_TYPE {
                format = match string(body).as_str() {
                    "webm" => ContainerFormat::WebM,
                    "matroska" => ContainerFormat::Matroska,
                    other => {
                        return Err(DemuxError::unsupported(FMT, format!("DocType '{other}'")));
                    }
                };
            }
        }

        // --- Segment
        // Skip anything (e.g. Void) between the EBML header and the Segment.
        let (segment_start, segment_end) = loop {
            let id = read_id(&mut *source)?;
            let size = read_size(&mut *source)?;
            if id == SEGMENT {
                let start = source.position()?;
                let end = size.map(|s| start + s);
                break (
                    start,
                    end.or(file_len).map(|e| file_len.map_or(e, |l| e.min(l))),
                );
            }
            let size = size
                .ok_or_else(|| DemuxError::invalid(FMT, "unknown-size element before Segment"))?;
            source.skip(size)?;
        };

        // --- Level-1 elements up to the first cluster
        let mut header = Header::default();
        let mut first_cluster = None;
        let mut pos = segment_start;
        loop {
            if segment_end.is_some_and(|e| pos >= e) {
                break;
            }
            source.seek(SeekFrom::Start(pos))?;
            let Ok(id) = read_id(&mut *source) else { break };
            let Ok(size) = read_size(&mut *source) else {
                break;
            };
            if id == CLUSTER {
                first_cluster = Some(pos);
                break;
            }
            let size = size.ok_or_else(|| {
                DemuxError::invalid(FMT, format!("unknown-size level-1 element {id:#x}"))
            })?;
            Self::collect(&mut *source, id, size, &mut header)?;
            pos = source.position()? + if Self::is_collected(id) { 0 } else { size };
        }

        // Cues and Tags are usually written after the clusters; the SeekHead
        // tells where. Read them now so seeking and tags work.
        for (target, rel) in header.seek_head.clone() {
            let wanted = match target {
                CUES => header.cues.is_none(),
                TAGS => header.tags.is_none(),
                TRACKS => header.tracks.is_none(),
                INFO => header.info.is_none(),
                ATTACHMENTS => header.attachments.is_none(),
                _ => false,
            };
            let abs = segment_start + rel;
            if !wanted || file_len.is_some_and(|l| abs >= l) {
                continue;
            }
            source.seek(SeekFrom::Start(abs))?;
            let id = read_id(&mut *source)?;
            if id != target {
                continue; // stale SeekHead entry: ignore rather than fail
            }
            if let Some(size) = read_size(&mut *source)? {
                Self::collect(&mut *source, id, size, &mut header)?;
            }
        }

        // --- Info
        let mut timestamp_scale = DEFAULT_TIMESTAMP_SCALE;
        let mut duration_ticks = None;
        let mut tags = Tags::new();
        let mut writing_app = None;
        if let Some(info) = &header.info {
            for el in Elements::new(info) {
                let (id, body) = el?;
                match id {
                    TIMESTAMP_SCALE => timestamp_scale = uint(body)?.max(1),
                    DURATION => duration_ticks = Some(float(body)?),
                    TITLE => tags.push(TagKey::Title, string(body)),
                    WRITING_APP => writing_app = Some(string(body)),
                    MUXING_APP if writing_app.is_none() => {
                        writing_app = Some(string(body));
                    }
                    _ => {}
                }
            }
        }
        let time_base = Rational::new(timestamp_scale, 1_000_000_000)
            .ok_or_else(|| DemuxError::invalid(FMT, "zero timestamp scale"))?;
        let duration = duration_ticks
            .filter(|d| d.is_finite() && *d > 0.0)
            .and_then(|d| Duration::try_from_secs_f64(d * timestamp_scale as f64 / 1e9).ok());

        // --- Tracks
        let tracks_raw = header
            .tracks
            .as_deref()
            .ok_or_else(|| DemuxError::invalid(FMT, "no Tracks element"))?;
        let tracks = tracks::parse_tracks(tracks_raw)?;
        if tracks.is_empty() {
            return Err(DemuxError::invalid(FMT, "no tracks"));
        }

        let mut streams = Vec::with_capacity(tracks.len());
        let mut by_number = HashMap::new();
        for (i, t) in tracks.iter().enumerate() {
            let mut s = StreamInfo::new(i, t.codec.clone(), time_base);
            s.container_id = t.number;
            s.media_type = t.media_type;
            s.language = t.language.clone();
            s.title = t.name.clone();
            s.is_default = t.is_default;
            s.is_forced = t.is_forced;
            if t.media_type == MediaType::Video {
                s.frame_rate = t
                    .default_duration_ns
                    .and_then(|d| Rational::new(1_000_000_000, d));
            }
            by_number.insert(t.number, i);
            streams.push(s);
        }

        // --- Tags
        if let Some(raw) = &header.tags {
            parse_tags(raw, &tracks, &mut tags, &mut streams)?;
        }
        if tags.get(&TagKey::Encoder).is_none()
            && let Some(app) = writing_app
        {
            tags.push(TagKey::Encoder, app);
        }

        // --- Attachments: cover art (other files, such as fonts, are skipped).
        if let Some((start, size)) = header.attachments {
            // Damaged attachments cost the pictures, not the file.
            let _ = read_attached_pictures(&mut *source, start, size, &mut tags);
        }

        // --- Cues
        let cues = match &header.cues {
            Some(raw) => parse_cues(raw)?,
            None => Vec::new(),
        };

        if let Some(fc) = first_cluster {
            source.seek(SeekFrom::Start(fc))?;
        }
        Ok(Self {
            source,
            format,
            streams,
            tracks,
            by_number,
            tags,
            duration,
            time_base,
            segment_start,
            segment_end,
            first_cluster,
            cues,
            cluster_ts: None,
            pending: VecDeque::new(),
            skip_until: None,
            preroll: Vec::new(),
            only: None,
        })
    }

    fn is_collected(id: u32) -> bool {
        matches!(id, INFO | TRACKS | TAGS | CUES | SEEK_HEAD)
    }

    /// Reads a header element body into `header` if it is one we need,
    /// leaving the source positioned after it; otherwise leaves the source
    /// right after the element header.
    fn collect(src: &mut dyn MediaSource, id: u32, size: u64, header: &mut Header) -> Result<()> {
        if id == ATTACHMENTS {
            header.attachments = Some((src.position()?, size));
            return Ok(());
        }
        if !Self::is_collected(id) {
            return Ok(());
        }
        if size > MAX_HEADER_ELEMENT {
            return Err(DemuxError::invalid(
                FMT,
                format!("element {id:#x} is implausibly large"),
            ));
        }
        let body = src.read_vec(size)?;
        match id {
            INFO => header.info = Some(body),
            TRACKS => header.tracks = Some(body),
            TAGS => header.tags = Some(body),
            CUES => header.cues = Some(body),
            SEEK_HEAD => {
                for el in Elements::new(&body) {
                    let (eid, seek) = el?;
                    if eid != SEEK {
                        continue;
                    }
                    let (mut target, mut position) = (None, None);
                    for el in Elements::new(seek) {
                        let (sid, v) = el?;
                        match sid {
                            SEEK_ID => target = u32::try_from(uint(v)?).ok(),
                            SEEK_POSITION => position = Some(uint(v)?),
                            _ => {}
                        }
                    }
                    if let (Some(t), Some(p)) = (target, position) {
                        header.seek_head.push((t, p));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Decodes a block (from a SimpleBlock or a BlockGroup) into packets.
    fn push_block(
        &mut self,
        block: &[u8],
        byte_pos: u64,
        keyframe_hint: Option<bool>,
        block_duration: Option<u64>,
        discard_padding_ns: i64,
    ) -> Result<()> {
        let (track_number, n) = vint(block)?;
        if block.len() < n + 3 {
            return Err(DemuxError::invalid(FMT, "truncated block header"));
        }
        let Some(&stream_index) = self.by_number.get(&track_number) else {
            return Ok(()); // block for an undeclared track: skip
        };
        let rel = i64::from(i16::from_be_bytes([block[n], block[n + 1]]));
        let flags = block[n + 2];
        let payload = &block[n + 3..];
        let (pts, tb) = self.block_time(stream_index, rel)?;
        let track = &self.tracks[stream_index];
        let keyframe = keyframe_hint.unwrap_or(flags & 0x80 != 0);

        let default_dur = track
            .default_duration_ns
            .map(|ns| engine_core::rescale(ns as i64, Rational::NANOSECOND, tb));

        let frames = split_lacing(payload, (flags >> 1) & 0x03)?;
        let count = frames.len();
        for (k, frame) in frames.into_iter().enumerate() {
            let data = track.encoding.decode(frame)?;
            let frame_pts = match (k, default_dur) {
                (0, _) => Some(pts),
                (k, Some(d)) => Some(pts + d * k as i64),
                (_, None) => None,
            };
            let duration = match (count, block_duration) {
                (1, Some(d)) => i64::try_from(d)
                    .ok()
                    .map(|d| engine_core::rescale(d, self.time_base, tb)),
                _ => default_dur,
            };
            self.pending.push_back(Packet {
                stream_index,
                pts: frame_pts,
                dts: None,
                duration,
                time_base: tb,
                is_keyframe: keyframe,
                byte_pos: Some(byte_pos),
                // The padding is at the end of the block: its last frame.
                discard_padding: if k + 1 == count {
                    Duration::from_nanos(u64::try_from(discard_padding_ns).unwrap_or(0))
                } else {
                    Duration::ZERO
                },
                data,
            });
        }
        Ok(())
    }

    /// Presentation time of a block of stream `stream_index` stored at
    /// `rel` ticks into the current cluster.
    fn block_time(&self, stream_index: usize, rel: i64) -> Result<(i64, Rational)> {
        let cluster_ts = self
            .cluster_ts
            .ok_or_else(|| DemuxError::invalid(FMT, "block before cluster timestamp"))?;
        let track = &self.tracks[stream_index];
        // Muxers store `pts + CodecDelay`, each rounded to whole ticks
        // (usually 1 ms), so the rounded delay is subtracted to undo it. The
        // stream's first block (stored at 0) starts exactly at -CodecDelay,
        // which is what decoders anchor their sample count on to cut the
        // encoder priming; that block alone is stamped in nanoseconds.
        let ticks = cluster_ts + rel;
        let delay_ns = i64::try_from(track.codec_delay_ns).unwrap_or(0);
        Ok(if ticks == 0 && delay_ns > 0 {
            (-delay_ns, Rational::NANOSECOND)
        } else {
            let delay = engine_core::rescale(delay_ns, Rational::NANOSECOND, self.time_base);
            (ticks - delay, self.time_base)
        })
    }

    /// With [`Demuxer::read_data_of`]: if the block element `id` of `size`
    /// bytes, whose body is next, belongs to another kind of stream, queues
    /// a packet with its time only, skips the body and returns `true`.
    /// Otherwise leaves the source at the body.
    fn skip_unwanted_block(&mut self, id: u32, size: u64, byte_pos: u64) -> Result<bool> {
        let Some(only) = self.only else {
            return Ok(false);
        };
        let body = self.source.position()?;
        // A group's Block comes first in practice; one that does not is
        // read whole.
        let is_block = id == SIMPLE_BLOCK
            || (read_id(&mut *self.source)? == BLOCK && read_size(&mut *self.source)?.is_some());
        let head_pos = self.source.position()?;
        let left = size.saturating_sub(head_pos - body);
        if is_block && left > 0 {
            // Track number (up to 8 bytes), relative time, flags.
            let head = self.source.read_vec(left.min(11))?;
            let (number, n) = vint(&head)?;
            if let (Some(&stream_index), Some(&[hi, lo, flags])) =
                (self.by_number.get(&number), head[n..].first_chunk::<3>())
                && self.tracks[stream_index].media_type != only
            {
                let rel = i64::from(i16::from_be_bytes([hi, lo]));
                let (pts, time_base) = self.block_time(stream_index, rel)?;
                self.source.skip(left - head.len() as u64)?;
                self.pending.push_back(Packet {
                    stream_index,
                    pts: Some(pts),
                    dts: None,
                    duration: None,
                    time_base,
                    is_keyframe: id == SIMPLE_BLOCK && flags & 0x80 != 0,
                    byte_pos: Some(byte_pos),
                    discard_padding: Duration::ZERO,
                    data: Vec::new(),
                });
                return Ok(true);
            }
        }
        self.source.seek(SeekFrom::Start(body))?;
        Ok(false)
    }

    fn reference_track(&self) -> Option<u64> {
        self.tracks
            .iter()
            .find(|t| t.media_type == MediaType::Video)
            .or_else(|| self.tracks.first())
            .map(|t| t.number)
    }

    /// Without cues: walk cluster headers from the first cluster and return
    /// the position of the last cluster starting at or before `target`.
    fn scan_for_cluster(&mut self, target: i64) -> Result<Option<u64>> {
        let Some(mut pos) = self.first_cluster else {
            return Ok(None);
        };
        let mut best = pos;
        loop {
            if self.segment_end.is_some_and(|e| pos >= e) {
                break;
            }
            self.source.seek(SeekFrom::Start(pos))?;
            let Ok(id) = read_id(&mut *self.source) else {
                break;
            };
            let Ok(size) = read_size(&mut *self.source) else {
                break;
            };
            let Some(size) = size else { break }; // unknown size: cannot skip
            if id == CLUSTER {
                let body_start = self.source.position()?;
                // ClusterTimestamp is required to be the first child in practice.
                let ts = match (read_id(&mut *self.source), read_size(&mut *self.source)) {
                    (Ok(CLUSTER_TIMESTAMP), Ok(Some(n))) if n <= 8 => {
                        Some(uint(&self.source.read_vec(n)?)?)
                    }
                    _ => None,
                };
                match ts {
                    Some(ts) if ts as i64 <= target => best = pos,
                    Some(_) => break,
                    None => {}
                }
                pos = body_start + size;
            } else {
                pos = self.source.position()? + size;
            }
        }
        Ok(Some(best))
    }
}

/// Splits a block payload into frames according to its lacing mode
/// (RFC 9559 §10.3): 0 none, 1 Xiph, 2 fixed-size, 3 EBML.
fn split_lacing(payload: &[u8], lacing: u8) -> Result<Vec<&[u8]>> {
    if lacing == 0 {
        return Ok(vec![payload]);
    }
    let (&count_minus_one, mut rest) = payload
        .split_first()
        .ok_or_else(|| DemuxError::invalid(FMT, "laced block without frame count"))?;
    let count = usize::from(count_minus_one) + 1;
    let mut sizes = Vec::with_capacity(count);
    match lacing {
        1 => {
            for _ in 0..count - 1 {
                let mut size = 0usize;
                loop {
                    let (&b, r) = rest
                        .split_first()
                        .ok_or_else(|| DemuxError::invalid(FMT, "truncated Xiph lacing"))?;
                    rest = r;
                    size += usize::from(b);
                    if b != 0xFF {
                        break;
                    }
                }
                sizes.push(size);
            }
        }
        2 => {
            if rest.len() % count != 0 {
                return Err(DemuxError::invalid(
                    FMT,
                    "fixed lacing with uneven frame sizes",
                ));
            }
            sizes.resize(count - 1, rest.len() / count);
        }
        _ => {
            let (first, n) = vint(rest)?;
            rest = &rest[n..];
            let mut prev =
                i64::try_from(first).map_err(|_| DemuxError::invalid(FMT, "lace size"))?;
            sizes.push(prev as usize);
            for _ in 1..count - 1 {
                let (raw, n) = vint(rest)?;
                rest = &rest[n..];
                // Signed VINT: subtract the bias 2^(7n-1) - 1.
                let bias = (1i64 << (7 * n - 1)) - 1;
                prev += raw as i64 - bias;
                if prev < 0 {
                    return Err(DemuxError::invalid(FMT, "negative EBML lace size"));
                }
                sizes.push(prev as usize);
            }
        }
    }
    let mut frames = Vec::with_capacity(count);
    for size in sizes {
        if size > rest.len() {
            return Err(DemuxError::invalid(FMT, "lace sizes exceed block"));
        }
        let (f, r) = rest.split_at(size);
        frames.push(f);
        rest = r;
    }
    frames.push(rest);
    Ok(frames)
}

fn parse_cues(raw: &[u8]) -> Result<Vec<CuePoint>> {
    let mut cues = Vec::new();
    for el in Elements::new(raw) {
        let (id, body) = el?;
        if id != CUE_POINT {
            continue;
        }
        let mut time = None;
        for el in Elements::new(body) {
            let (id, body) = el?;
            match id {
                CUE_TIME => time = Some(uint(body)?),
                CUE_TRACK_POSITIONS => {
                    let (mut track, mut pos, mut relative_pos, mut duration) =
                        (None, None, None, None);
                    for el in Elements::new(body) {
                        let (id, v) = el?;
                        match id {
                            CUE_TRACK => track = Some(uint(v)?),
                            CUE_CLUSTER_POSITION => pos = Some(uint(v)?),
                            CUE_RELATIVE_POSITION => relative_pos = Some(uint(v)?),
                            CUE_DURATION => duration = Some(uint(v)?),
                            _ => {}
                        }
                    }
                    if let (Some(time), Some(track), Some(cluster_pos)) = (time, track, pos) {
                        cues.push(CuePoint {
                            time,
                            track,
                            cluster_pos,
                            relative_pos,
                            duration,
                        });
                    }
                }
                _ => {}
            }
        }
    }
    cues.sort_by_key(|c| c.time);
    Ok(cues)
}

/// Largest attached picture read; covers are a few hundred KiB.
const MAX_PICTURE: u64 = 16 << 20;

/// Walks the `AttachedFile`s of an Attachments body at `start` and adds the
/// images among them to `tags`. Matroska names covers `cover.jpg`,
/// `cover.png`, `small_cover.*`, `cover_land.*` (RFC 9559 appendix);
/// those starting with `cover` are the front cover. File data is only read
/// for images.
fn read_attached_pictures(
    src: &mut dyn MediaSource,
    start: u64,
    size: u64,
    tags: &mut Tags,
) -> Result<()> {
    let end = start.saturating_add(size);
    let mut pos = start;
    while pos < end {
        src.seek(SeekFrom::Start(pos))?;
        let id = read_id(src)?;
        let size = read_size(src)?
            .ok_or_else(|| DemuxError::invalid(FMT, "attachment of unknown size"))?;
        let body = src.position()?;
        pos = body.saturating_add(size);
        if id != ATTACHED_FILE {
            continue;
        }
        let (mut name, mut mime, mut description, mut data) =
            (String::new(), String::new(), String::new(), None);
        let mut at = body;
        while at < pos {
            src.seek(SeekFrom::Start(at))?;
            let cid = read_id(src)?;
            let csize = read_size(src)?
                .ok_or_else(|| DemuxError::invalid(FMT, "attachment field of unknown size"))?;
            let cbody = src.position()?;
            at = cbody.saturating_add(csize);
            match cid {
                FILE_DATA => data = Some((cbody, csize)),
                FILE_NAME | FILE_MEDIA_TYPE | FILE_DESCRIPTION if csize <= 4096 => {
                    let text = string(&src.read_vec(csize)?);
                    match cid {
                        FILE_NAME => name = text,
                        FILE_MEDIA_TYPE => mime = text,
                        _ => description = text,
                    }
                }
                _ => {}
            }
        }
        let Some((data_pos, data_len)) = data else {
            continue;
        };
        if !mime.starts_with("image/") || data_len > MAX_PICTURE {
            continue;
        }
        src.seek(SeekFrom::Start(data_pos))?;
        let kind = if name.to_ascii_lowercase().starts_with("cover") {
            PictureKind::FrontCover
        } else {
            PictureKind::Other
        };
        tags.push_picture(Picture {
            kind,
            mime,
            description: if description.is_empty() {
                name
            } else {
                description
            },
            data: src.read_vec(data_len)?.into(),
        });
    }
    Ok(())
}

fn parse_tags(
    raw: &[u8],
    tracks: &[TrackEntry],
    global: &mut Tags,
    streams: &mut [StreamInfo],
) -> Result<()> {
    for el in Elements::new(raw) {
        let (id, tag) = el?;
        if id != TAG {
            continue;
        }
        let mut track_uids = Vec::new();
        let mut simple = Vec::new();
        for el in Elements::new(tag) {
            let (id, body) = el?;
            match id {
                TARGETS => {
                    for el in Elements::new(body) {
                        let (id, v) = el?;
                        if id == TAG_TRACK_UID {
                            track_uids.push(uint(v)?);
                        }
                    }
                }
                SIMPLE_TAG => {
                    let (mut name, mut value) = (None, None);
                    for el in Elements::new(body) {
                        let (id, v) = el?;
                        match id {
                            TAG_NAME => name = Some(string(v)),
                            TAG_STRING => value = Some(string(v)),
                            _ => {}
                        }
                    }
                    if let (Some(n), Some(v)) = (name, value) {
                        simple.push((n, v));
                    }
                }
                _ => {}
            }
        }
        track_uids.retain(|&u| u != 0);
        for (name, value) in simple {
            if track_uids.is_empty() {
                global.push(tag_key(&name), value);
                continue;
            }
            for uid in &track_uids {
                let Some(i) = tracks.iter().position(|t| t.uid == *uid) else {
                    continue;
                };
                let s = &mut streams[i];
                // mkvmerge and FFmpeg write a per-track DURATION tag
                // ("HH:MM:SS.nnnnnnnnn"); it is the only per-track duration
                // Matroska offers without scanning the file.
                if name.eq_ignore_ascii_case("DURATION")
                    && s.duration.is_none()
                    && let Some(d) = parse_hms(&value)
                {
                    s.duration = Some(s.time_base.duration_to_ticks(d));
                }
                s.tags.push(tag_key(&name), value.clone());
            }
        }
    }
    Ok(())
}

fn tag_key(name: &str) -> TagKey {
    match name.to_ascii_uppercase().as_str() {
        "TITLE" => TagKey::Title,
        "ARTIST" | "PERFORMER" => TagKey::Artist,
        "ALBUM" => TagKey::Album,
        "ALBUM_ARTIST" => TagKey::AlbumArtist,
        "COMPOSER" => TagKey::Composer,
        "GENRE" => TagKey::Genre,
        "DATE_RELEASED" | "DATE_RECORDED" | "DATE" => TagKey::Date,
        "PART_NUMBER" | "TRACK" => TagKey::TrackNumber,
        "COMMENT" => TagKey::Comment,
        "COPYRIGHT" => TagKey::Copyright,
        "ENCODER" => TagKey::Encoder,
        _ => TagKey::Other(name.to_owned()),
    }
}

/// Parses `HH:MM:SS(.fraction)`.
fn parse_hms(s: &str) -> Option<Duration> {
    let mut parts = s.trim().splitn(3, ':');
    let h: u64 = parts.next()?.parse().ok()?;
    let m: u64 = parts.next()?.parse().ok()?;
    let sec = parts.next()?;
    let (whole, frac) = sec.split_once('.').unwrap_or((sec, ""));
    let whole: u64 = whole.parse().ok()?;
    let frac_digits: String = frac.chars().take(9).collect();
    let nanos: u32 = if frac_digits.is_empty() {
        0
    } else {
        format!("{frac_digits:0<9}").parse().ok()?
    };
    Some(Duration::new(h * 3600 + m * 60 + whole, nanos))
}

impl Demuxer for MkvDemuxer {
    fn format(&self) -> ContainerFormat {
        self.format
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
        loop {
            let Some(p) = self.next_packet()? else {
                return Ok(None);
            };
            let Some((stream, key_time)) = self.skip_until else {
                return Ok(Some(p));
            };
            // The cue time is in block ticks; packets may use a finer base.
            let ticks = |t: i64| engine_core::rescale(t, p.time_base, self.time_base);
            let pts = p.pts.map_or(i64::MIN, ticks);
            let media = self.streams[p.stream_index].media_type;
            if p.stream_index == stream {
                if p.is_keyframe && pts >= key_time {
                    self.skip_until = None;
                    let held: Vec<Packet> =
                        self.preroll.iter_mut().filter_map(Option::take).collect();
                    return Ok(Some(self.after(held, p)));
                }
            } else if media == MediaType::Subtitle
                || pts.saturating_add(p.duration.map_or(0, ticks)) > key_time
            {
                // Subtitle packets all pass: one that started before the
                // keyframe may still be on screen at the target, and the
                // ones re-read through the index come first.
                let held = self.preroll.get_mut(p.stream_index).and_then(Option::take);
                return Ok(Some(self.after(held.into_iter().collect(), p)));
            } else if media == MediaType::Audio
                && let Some(slot) = self.preroll.get_mut(p.stream_index)
            {
                // An audio decoder needs the packet before the first one it
                // plays (AAC overlap, MP3 bit reservoir); the caller trims
                // what it decodes before the target.
                *slot = Some(p);
            }
        }
    }

    fn seek(&mut self, target: Duration) -> Result<()> {
        self.seek_impl(target)
    }

    fn read_data_of(&mut self, only: Option<MediaType>) {
        self.only = only;
    }
}

impl MkvDemuxer {
    /// Returns the first of `held` (pre-roll packets) and queues the rest,
    /// then `next`; just `next` when nothing is held.
    fn after(&mut self, mut held: Vec<Packet>, next: Packet) -> Packet {
        if held.is_empty() {
            return next;
        }
        let first = held.remove(0);
        for (i, p) in held.into_iter().chain(std::iter::once(next)).enumerate() {
            self.pending.insert(i, p);
        }
        first
    }

    /// Reads the next packet in file order, without seek filtering.
    fn next_packet(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(p) = self.pending.pop_front() {
                return Ok(Some(p));
            }
            let pos = self.source.position()?;
            if self.segment_end.is_some_and(|e| pos >= e) {
                return Ok(None);
            }
            // A clean end of file between elements is the normal end.
            let id = match read_id(&mut *self.source) {
                Ok(id) => id,
                Err(DemuxError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            let size = read_size(&mut *self.source)?;
            match (id, size) {
                (CLUSTER, _) => {
                    // Descend: the cluster's children follow as a flat list.
                    self.cluster_ts = None;
                }
                (EBML | SEGMENT, _) => return Ok(None), // chained segment: stop
                (_, None) => {
                    return Err(DemuxError::invalid(
                        FMT,
                        format!("unknown-size element {id:#x}"),
                    ));
                }
                (CLUSTER_TIMESTAMP, Some(n)) => {
                    let v = uint(&self.source.read_vec(n.min(8))?)?;
                    self.cluster_ts = Some(i64::try_from(v).unwrap_or(i64::MAX));
                }
                (SIMPLE_BLOCK | BLOCK_GROUP, Some(n)) => {
                    if n > MAX_BLOCK_SIZE {
                        return Err(DemuxError::invalid(FMT, "block is implausibly large"));
                    }
                    if self.skip_unwanted_block(id, n, pos)? {
                        continue;
                    }
                    let body = self.source.read_vec(n)?;
                    let body_pos = pos;
                    if id == SIMPLE_BLOCK {
                        self.push_block(&body, body_pos, None, None, 0)?;
                    } else {
                        self.push_block_group(&body, body_pos)?;
                    }
                }
                (_, Some(n)) => self.source.skip(n)?,
            }
        }
    }

    /// Reads the subtitle blocks that start before the cluster a seek
    /// resumes from (`resume`) but may still be on screen at `target`
    /// (segment ticks), so that the cue showing at the target is not
    /// missing. Matroska writers (mkvmerge, FFmpeg) index every subtitle
    /// block with its position inside the cluster and usually its duration;
    /// those blocks are read one by one through the index and queued ahead
    /// of the normal packets. Without such an index nothing is re-read.
    fn reread_subtitles(&mut self, resume: CuePoint, target: i64) -> Result<()> {
        let lookback = self.time_base.duration_to_ticks(SUBTITLE_LOOKBACK);
        let wanted: Vec<CuePoint> = self
            .cues
            .iter()
            .filter(|c| {
                let time = i64::try_from(c.time).unwrap_or(i64::MAX);
                c.relative_pos.is_some()
                    && c.cluster_pos != resume.cluster_pos
                    && c.time < resume.time
                    && match c.duration {
                        Some(d) => {
                            time.saturating_add(i64::try_from(d).unwrap_or(i64::MAX)) > target
                        }
                        None => time >= target.saturating_sub(lookback),
                    }
                    && self
                        .by_number
                        .get(&c.track)
                        .is_some_and(|&i| self.tracks[i].media_type == MediaType::Subtitle)
            })
            .copied()
            .collect();
        // The newest blocks matter most if there are too many.
        let skip = wanted.len().saturating_sub(MAX_SUBTITLE_REREADS);
        for c in &wanted[skip..] {
            // A damaged index entry loses one cue, not the seek.
            let _ = self.read_indexed_block(c);
        }
        self.cluster_ts = None;
        Ok(())
    }

    /// Reads the block a cue entry points at (cluster + relative position)
    /// into `pending`.
    fn read_indexed_block(&mut self, cue: &CuePoint) -> Result<()> {
        let Some(rel) = cue.relative_pos else {
            return Ok(());
        };
        self.source
            .seek(SeekFrom::Start(self.segment_start + cue.cluster_pos))?;
        if read_id(&mut *self.source)? != CLUSTER {
            return Err(DemuxError::invalid(FMT, "cue does not point at a cluster"));
        }
        read_size(&mut *self.source)?;
        let body_start = self.source.position()?;
        // ClusterTimestamp is the first child in practice (see scan_for_cluster).
        self.cluster_ts = match (read_id(&mut *self.source)?, read_size(&mut *self.source)?) {
            (CLUSTER_TIMESTAMP, Some(n)) if n <= 8 => {
                let v = uint(&self.source.read_vec(n)?)?;
                Some(i64::try_from(v).unwrap_or(i64::MAX))
            }
            _ => {
                return Err(DemuxError::invalid(
                    FMT,
                    "cluster without leading timestamp",
                ));
            }
        };
        let pos = body_start + rel;
        self.source.seek(SeekFrom::Start(pos))?;
        let id = read_id(&mut *self.source)?;
        let size = read_size(&mut *self.source)?
            .filter(|&n| n <= MAX_BLOCK_SIZE)
            .ok_or_else(|| DemuxError::invalid(FMT, "indexed block of bad size"))?;
        let body = self.source.read_vec(size)?;
        match id {
            SIMPLE_BLOCK => self.push_block(&body, pos, None, None, 0),
            BLOCK_GROUP => self.push_block_group(&body, pos),
            _ => Err(DemuxError::invalid(FMT, "cue does not point at a block")),
        }
    }

    /// Decodes a BlockGroup's Block with its duration and flags.
    fn push_block_group(&mut self, body: &[u8], pos: u64) -> Result<()> {
        let mut block = None;
        let mut duration = None;
        let mut has_reference = false;
        let mut discard_padding = 0;
        for el in Elements::new(body) {
            let (cid, v) = el?;
            match cid {
                BLOCK => block = Some(v),
                BLOCK_DURATION => duration = Some(uint(v)?),
                REFERENCE_BLOCK => has_reference = true,
                DISCARD_PADDING => discard_padding = int(v)?,
                _ => {}
            }
        }
        match block {
            Some(b) => self.push_block(b, pos, Some(!has_reference), duration, discard_padding),
            None => Ok(()),
        }
    }

    fn seek_impl(&mut self, target: Duration) -> Result<()> {
        self.pending.clear();
        self.cluster_ts = None;
        self.skip_until = None;
        self.preroll.clear();
        self.preroll.resize(self.streams.len(), None);
        if self.duration.is_some_and(|d| target >= d) {
            self.source.seek(SeekFrom::End(0))?;
            return Ok(());
        }
        let reference = self.reference_track();
        // Audio-only files: start early enough for the decoder to converge
        // (Opus needs 80 ms). With video, the keyframe cluster already
        // starts before the target, and going back a whole GOP is costly.
        let pre_roll = reference
            .and_then(|n| self.by_number.get(&n))
            .map(|&i| &self.tracks[i])
            .filter(|t| t.media_type == MediaType::Audio)
            .map_or(Duration::ZERO, |t| Duration::from_nanos(t.seek_pre_roll_ns));
        let ticks = self
            .time_base
            .duration_to_ticks(target.saturating_sub(pre_roll));
        let cue = self
            .cues
            .iter()
            .rfind(|c| Some(c.track) == reference && c.time as i64 <= ticks)
            .or_else(|| self.cues.iter().rfind(|c| c.time as i64 <= ticks))
            .copied();

        let pos = match cue {
            Some(c) => {
                // A cluster can hold many keyframes; skip to the indexed one.
                // (With only some data read, keyframes are not known.)
                if let Some(&i) = self.by_number.get(&c.track)
                    && self.only.is_none()
                {
                    self.skip_until = Some((i, i64::try_from(c.time).unwrap_or(i64::MAX)));
                }
                let target_ticks = self.time_base.duration_to_ticks(target);
                self.reread_subtitles(c, target_ticks)?;
                Some(self.segment_start + c.cluster_pos)
            }
            None if !self.cues.is_empty() => self.first_cluster,
            None => self.scan_for_cluster(ticks)?,
        };
        match pos {
            Some(p) => {
                self.source.seek(SeekFrom::Start(p))?;
            }
            None => {
                // No clusters at all: park at the end.
                self.source.seek(SeekFrom::End(0))?;
            }
        }

        // Cues point at clusters, which start with a keyframe of the indexed
        // track. Packets between the cluster start and the target are still
        // delivered; the caller decodes and discards them (see the trait docs).
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xiph_lacing() -> Result<()> {
        // 3 frames: sizes 300 (255+45), 2, remainder 1
        let mut p = vec![2u8, 255, 45, 2];
        p.extend(std::iter::repeat_n(7u8, 300));
        p.extend([8, 8, 9]);
        let f = split_lacing(&p, 1)?;
        assert_eq!(
            f.iter().map(|x| x.len()).collect::<Vec<_>>(),
            vec![300, 2, 1]
        );
        Ok(())
    }

    #[test]
    fn ebml_lacing() -> Result<()> {
        // 3 frames: 4, 2 (diff -2), remainder 3
        // first size VINT 0x84; diff -2 as 1-byte signed VINT: raw = -2 + 63 = 61 -> 0x80|61
        let mut p = vec![2u8, 0x84, 0x80 | 61];
        p.extend([1, 1, 1, 1, 2, 2, 3, 3, 3]);
        let f = split_lacing(&p, 3)?;
        assert_eq!(f.iter().map(|x| x.len()).collect::<Vec<_>>(), vec![4, 2, 3]);
        Ok(())
    }

    #[test]
    fn fixed_lacing_and_errors() -> Result<()> {
        let p = [1u8, 1, 2, 3, 4];
        assert_eq!(split_lacing(&p, 2)?, vec![&[1u8, 2][..], &[3, 4][..]]);
        assert!(split_lacing(&[1u8, 1, 2, 3], 2).is_err());
        assert!(split_lacing(&[2u8, 255], 1).is_err());
        Ok(())
    }

    /// An element with an 8-byte size, so sizes never depend on values.
    fn el(id: u32, body: &[u8]) -> Vec<u8> {
        let mut out: Vec<u8> = id
            .to_be_bytes()
            .into_iter()
            .skip_while(|&b| b == 0)
            .collect();
        out.push(0x01);
        out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        out.extend_from_slice(body);
        out
    }

    fn u(v: u64) -> [u8; 8] {
        v.to_be_bytes()
    }

    /// A file with a video keyframe at 0 and 4 s, each in its own cluster,
    /// and a subtitle cue from 0.1 s to 5.1 s in the first cluster, indexed
    /// the way FFmpeg and mkvmerge do it (relative position and duration).
    fn long_cue_file() -> Vec<u8> {
        let track = |n: u64, kind: u64, codec: &[u8]| {
            el(
                TRACK_ENTRY,
                &[
                    el(TRACK_NUMBER, &u(n)),
                    el(TRACK_TYPE, &u(kind)),
                    el(CODEC_ID, codec),
                ]
                .concat(),
            )
        };
        let info = el(INFO, &el(TIMESTAMP_SCALE, &u(1_000_000)));
        let tracks = el(
            TRACKS,
            &[track(1, 1, b"V_TEST"), track(2, 17, b"S_TEXT/UTF8")].concat(),
        );
        let video_block = |payload: u8| el(SIMPLE_BLOCK, &[0x81, 0, 0, 0x80, payload]);
        let ts0 = el(CLUSTER_TIMESTAMP, &u(0));
        let sub = el(
            BLOCK_GROUP,
            &[
                el(BLOCK, &[&[0x82, 0, 100, 0][..], b"hello"].concat()),
                el(BLOCK_DURATION, &u(5000)),
            ]
            .concat(),
        );
        let rel = (ts0.len() + video_block(1).len()) as u64;
        let cluster1 = el(CLUSTER, &[ts0, video_block(1), sub].concat());
        let cluster2 = el(
            CLUSTER,
            &[el(CLUSTER_TIMESTAMP, &u(4000)), video_block(2)].concat(),
        );
        let cue = |time: u64, track: u64, cluster: u64, extra: &[u8]| {
            let positions = [
                el(CUE_TRACK, &u(track)),
                el(CUE_CLUSTER_POSITION, &u(cluster)),
                extra.to_vec(),
            ]
            .concat();
            el(
                CUE_POINT,
                &[el(CUE_TIME, &u(time)), el(CUE_TRACK_POSITIONS, &positions)].concat(),
            )
        };
        let cues = |c1: u64, c2: u64| {
            let sub_extra = [
                el(CUE_RELATIVE_POSITION, &u(rel)),
                el(CUE_DURATION, &u(5000)),
            ]
            .concat();
            el(
                CUES,
                &[
                    cue(0, 1, c1, &[]),
                    cue(100, 2, c1, &sub_extra),
                    cue(4000, 1, c2, &[]),
                ]
                .concat(),
            )
        };
        let c1 = (info.len() + tracks.len() + cues(0, 0).len()) as u64;
        let c2 = c1 + cluster1.len() as u64;
        let segment = [info, tracks, cues(c1, c2), cluster1, cluster2].concat();
        [el(EBML, &el(DOC_TYPE, b"matroska")), el(SEGMENT, &segment)].concat()
    }

    #[test]
    fn seek_rereads_subtitle_cue_still_on_screen() -> Result<()> {
        let mut d = MkvDemuxer::open(Box::new(std::io::Cursor::new(long_cue_file())))?;
        let all: Vec<_> =
            std::iter::from_fn(|| d.read_packet().transpose()).collect::<Result<_>>()?;
        assert_eq!(all.len(), 3);

        // The cue started in the first cluster, before the keyframe the seek
        // resumes from, but is still on screen at 4.5 s.
        d.seek(Duration::from_millis(4500))?;
        let first = d
            .read_packet()?
            .ok_or_else(|| DemuxError::invalid(FMT, "eof"))?;
        assert_eq!(
            (first.stream_index, first.pts, first.duration),
            (1, Some(100), Some(5000))
        );
        assert_eq!(first.data, b"hello");
        let next = d
            .read_packet()?
            .ok_or_else(|| DemuxError::invalid(FMT, "eof"))?;
        assert_eq!((next.stream_index, next.pts), (0, Some(4000)));
        assert!(d.read_packet()?.is_none());

        // Past the cue's end nothing is re-read.
        d.seek(Duration::from_millis(5500))?;
        let p = d
            .read_packet()?
            .ok_or_else(|| DemuxError::invalid(FMT, "eof"))?;
        assert_eq!((p.stream_index, p.pts), (0, Some(4000)));
        Ok(())
    }

    #[test]
    fn hms_parsing() {
        assert_eq!(
            parse_hms("00:01:02.500000000"),
            Some(Duration::from_millis(62_500))
        );
        assert_eq!(parse_hms("1:00:00"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_hms("garbage"), None);
    }
}
