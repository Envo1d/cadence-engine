//! Ogg demuxer (RFC 3533) for Vorbis, Opus and FLAC streams.
//!
//! An Ogg file is a sequence of pages. Each page belongs to one logical
//! stream (its serial number), carries a CRC-32 and splits its body into
//! packets with a lacing table; a packet may continue on the next page.
//! The first pages of each stream carry its header packets (which become
//! the stream's extra data, in the layout Matroska uses), then come the
//! audio packets.
//!
//! Timing comes from the *granule position* of each page: the sample count
//! at the end of the last packet that finishes on the page. Packet
//! timestamps are worked back from it with each packet's duration (Vorbis:
//! block sizes from the setup header; Opus: the TOC byte), so they are
//! sample-exact. The final page's granule, when smaller than the decoded
//! length, marks padding to drop ([`Packet::discard_padding`]); for Opus
//! the pre-skip is subtracted so playback starts at zero. FLAC frames carry
//! their own sample numbers. Seeking bisects the file on granules.
//!
//! Not supported: chained files (several streams one after another, as in
//! recorded radio), and video or other codecs (their streams are ignored).

use std::collections::{HashMap, VecDeque};
use std::io::SeekFrom;
use std::time::Duration;

use engine_core::Rational;
use engine_io::{MediaSource, ReadBytesExt};
use engine_media::{
    AudioParams, CodecId, CodecParameters, ContainerFormat, MediaParams, Packet, StreamInfo, Tags,
};

use crate::flac::{FrameHeader, StreamInfoBlock};
use crate::xiph::parse_comments;
use crate::{DemuxError, Demuxer, Result};

const FMT: &str = "Ogg";
const CHUNK: usize = 64 * 1024;
/// Bisection stops when the window is this small and scans linearly.
const BISECT_WINDOW: u64 = 64 * 1024;
/// Opus decoders need 80 ms of audio before a seek target to converge.
const OPUS_PRE_ROLL: i64 = 3840;
/// How far from the end to look for the last page, at most.
const TAIL_SCAN: u64 = 1024 * 1024;

struct Page {
    pos: u64,
    flags: u8,
    granule: i64,
    serial: u32,
    lacing: Vec<u8>,
    body: Vec<u8>,
}

impl Page {
    fn continued(&self) -> bool {
        self.flags & 1 != 0
    }
    fn bos(&self) -> bool {
        self.flags & 2 != 0
    }
    fn eos(&self) -> bool {
        self.flags & 4 != 0
    }
}

#[derive(Debug)]
enum Codec {
    Vorbis {
        /// Short and long block sizes.
        blocks: [u32; 2],
        /// Block flag of each mode, from the setup header.
        modes: Vec<bool>,
        /// Size of the previous block; `None` at the start or after a seek.
        prev: Option<u32>,
    },
    Opus {
        pre_skip: i64,
    },
    Flac {
        info: StreamInfoBlock,
    },
}

impl Codec {
    /// Recognises a stream from its first packet; the number of header
    /// packets it has.
    fn identify(first: &[u8]) -> Option<(CodecId, usize)> {
        if first.starts_with(b"\x01vorbis") {
            Some((CodecId::Vorbis, 3))
        } else if first.starts_with(b"OpusHead") {
            Some((CodecId::Opus, 2))
        } else if first.starts_with(b"\x7FFLAC") {
            // Mapping header: major, minor, then the number of metadata
            // header packets that follow (0 = unknown; take just one).
            let extra = first
                .get(7..9)
                .map_or(0, |b| u16::from_be_bytes([b[0], b[1]]));
            Some((CodecId::Flac, 1 + usize::from(extra.max(1))))
        } else {
            None
        }
    }

    /// Whether a packet in the data part of the stream is a (repeated)
    /// header rather than audio.
    fn is_header(&self, packet: &[u8]) -> bool {
        match self {
            Self::Vorbis { .. } => packet.first().is_some_and(|b| b & 1 == 1),
            Self::Opus { .. } => packet.starts_with(b"Opus"),
            Self::Flac { .. } => packet.first().is_some_and(|&b| b != 0xFF),
        }
    }

    /// Samples the packet decodes to (0 for the first Vorbis packet after
    /// a reset, which only primes the decoder).
    fn duration(&mut self, packet: &[u8]) -> i64 {
        match self {
            Self::Vorbis {
                blocks,
                modes,
                prev,
            } => {
                let Some(&first) = packet.first() else {
                    return 0;
                };
                let bits = ilog(modes.len().saturating_sub(1) as u32);
                let mode = usize::from(first >> 1) & ((1 << bits) - 1);
                let cur = blocks[usize::from(modes.get(mode).copied().unwrap_or(false))];
                let d = prev.map_or(0, |p| p / 4 + cur / 4);
                *prev = Some(cur);
                i64::from(d)
            }
            Self::Opus { .. } => opus_samples(packet),
            Self::Flac { .. } => FrameHeader::parse(packet).map_or(0, |h| i64::from(h.block_size)),
        }
    }

    fn reset(&mut self) {
        if let Self::Vorbis { prev, .. } = self {
            *prev = None;
        }
    }
}

/// Number of bits needed to store `v` (Vorbis `ilog`).
fn ilog(v: u32) -> u32 {
    32 - v.leading_zeros()
}

/// Samples (at 48 kHz) in an Opus packet, from its TOC byte (RFC 6716 §3.1).
fn opus_samples(packet: &[u8]) -> i64 {
    let Some(&toc) = packet.first() else {
        return 0;
    };
    let config = usize::from(toc >> 3);
    let per_frame = match config {
        0..=11 => [480, 960, 1920, 2880][config % 4],
        12..=15 => [480, 960][config % 2],
        _ => [120, 240, 480, 960][config % 4],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => packet.get(1).map_or(0, |b| i64::from(b & 0x3F)),
    };
    (per_frame * frames).min(5760)
}

/// The block flag of each mode, read from the end of a Vorbis setup
/// header. The modes are the last thing in the header (before the framing
/// bit), and everything before them has a variable layout, so they are
/// found from the back: each mode is 41 bits (block flag, a 16-bit window
/// type and 16-bit transform type that must be 0, an 8-bit mapping),
/// preceded by a 6-bit count. The longest run that fits is taken.
fn vorbis_modes(setup: &[u8]) -> Option<Vec<bool>> {
    let bit = |i: usize| (setup[i / 8] >> (i % 8)) & 1;
    let total = setup.len() * 8;
    let framing = (0..total).rev().find(|&i| bit(i) == 1)?;
    let field =
        |from: usize, len: usize| (0..len).fold(0u32, |v, k| v | u32::from(bit(from + k)) << k);
    let mut found = None;
    for n in 1..=64usize {
        let Some(base) = framing.checked_sub(41 * n) else {
            break;
        };
        if field(base + 1, 16) != 0 || field(base + 17, 16) != 0 {
            break;
        }
        if base >= 6 && field(base - 6, 6) as usize == n - 1 {
            found = Some(n);
        }
    }
    let n = found?;
    Some((0..n).map(|i| bit(framing - 41 * (n - i)) == 1).collect())
}

/// Ogg's CRC-32: polynomial 0x04C11DB7, initial value 0, not reflected.
fn crc32(data: &[u8]) -> u32 {
    data.iter().fold(0u32, |mut crc, &b| {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
        crc
    })
}

/// One logical stream.
#[derive(Debug)]
struct Logical {
    /// Index in `streams`; `None` for ignored streams.
    index: Option<usize>,
    codec_id: Option<CodecId>,
    codec: Option<Codec>,
    headers: Vec<Vec<u8>>,
    headers_needed: usize,
    /// A packet continuing onto the next page.
    partial: Vec<u8>,
    /// Whether `partial` starts at a packet boundary (false after a seek
    /// until the first packet boundary).
    in_sync: bool,
    /// Granule at the end of the previous page; `None` after a seek.
    prev_end: Option<i64>,
    tags: Tags,
}

impl Logical {
    fn headers_done(&self) -> bool {
        self.codec_id.is_none() || self.headers.len() >= self.headers_needed
    }
}

pub(crate) struct OggDemuxer {
    source: Box<dyn MediaSource>,
    file_len: Option<u64>,
    streams: Vec<StreamInfo>,
    tags: Tags,
    logical: HashMap<u32, Logical>,
    /// Serial of the stream that drives seeking and duration.
    primary: u32,
    /// Offset of the first page after the headers.
    data_start: u64,
    pending: VecDeque<Packet>,
    /// After a seek: packets of the primary stream that end at or before
    /// this timestamp are dropped (a page can start a second or more before
    /// the target).
    skip_until: Option<i64>,
    /// The last dropped Vorbis packet, delivered first to prime the decoder.
    primer: Option<Packet>,
    duration: Option<Duration>,
}

impl std::fmt::Debug for OggDemuxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OggDemuxer")
            .field("streams", &self.streams.len())
            .field("data_start", &self.data_start)
            .finish_non_exhaustive()
    }
}

impl OggDemuxer {
    pub(crate) fn open(mut source: Box<dyn MediaSource>) -> Result<Self> {
        let file_len = source.byte_len();
        source.seek(SeekFrom::Start(0))?;
        let mut d = Self {
            source,
            file_len,
            streams: Vec::new(),
            tags: Tags::new(),
            logical: HashMap::new(),
            primary: 0,
            data_start: 0,
            pending: VecDeque::new(),
            skip_until: None,
            primer: None,
            duration: None,
        };
        // Read until every stream has its headers.
        loop {
            let Some(page) = d.next_page()? else {
                return Err(DemuxError::invalid(FMT, "file ends inside the headers"));
            };
            if page.bos() {
                d.begin_stream(&page)?;
            } else if d.logical.is_empty() {
                return Err(DemuxError::invalid(
                    FMT,
                    "first page does not start a stream",
                ));
            }
            d.take_page(page)?;
            if d.logical.values().all(Logical::headers_done) {
                break;
            }
        }
        if d.streams.is_empty() {
            return Err(DemuxError::unsupported(
                FMT,
                "no Vorbis, Opus or FLAC stream",
            ));
        }
        d.data_start = d.source.position()?;
        d.primary = d
            .logical
            .iter()
            .find(|(_, l)| l.index == Some(0))
            .map_or(0, |(&s, _)| s);
        if let Some(l) = d.logical.get(&d.primary) {
            for (k, v) in l.tags.iter() {
                d.tags.push(k.clone(), v);
            }
        }
        d.duration = d.find_duration()?;
        if let Some(dur) = d.duration {
            let s = &mut d.streams[0];
            s.duration = Some(s.time_base.duration_to_ticks(dur));
        }
        d.source.seek(SeekFrom::Start(d.data_start))?;
        Ok(d)
    }

    /// Registers a stream from its BOS page.
    fn begin_stream(&mut self, page: &Page) -> Result<()> {
        if self.logical.contains_key(&page.serial) {
            return Ok(());
        }
        if !self.pending.is_empty()
            || self
                .logical
                .values()
                .any(|l| l.prev_end.is_some_and(|e| e > 0))
        {
            return Err(DemuxError::unsupported(FMT, "chained streams"));
        }
        let first_len = page.lacing.iter().position(|&l| l < 255).map(|n| {
            page.lacing[..=n]
                .iter()
                .map(|&l| usize::from(l))
                .sum::<usize>()
        });
        let first = first_len
            .and_then(|n| page.body.get(..n))
            .unwrap_or_default();
        let identified = Codec::identify(first);
        let index = identified.as_ref().map(|_| {
            let i = self.streams.len();
            // Placeholder until the headers are in.
            self.streams.push(StreamInfo::new(
                i,
                CodecParameters::new(CodecId::Unknown(String::new())),
                Rational::NANOSECOND,
            ));
            i
        });
        let (codec_id, headers_needed) = identified.map_or((None, 0), |(c, n)| (Some(c), n));
        self.logical.insert(
            page.serial,
            Logical {
                index,
                codec_id,
                codec: None,
                headers: Vec::new(),
                headers_needed,
                partial: Vec::new(),
                in_sync: true,
                prev_end: Some(0),
                tags: Tags::new(),
            },
        );
        Ok(())
    }

    /// Builds the stream description once all headers are in.
    fn finish_headers(&mut self, serial: u32) -> Result<()> {
        let Some(l) = self.logical.get_mut(&serial) else {
            return Ok(());
        };
        let (Some(index), Some(id)) = (l.index, l.codec_id.clone()) else {
            return Ok(());
        };
        let name = id.name().to_owned();
        let bad = |what: &str| DemuxError::invalid(FMT, format!("{name}: {what}"));
        let h = &l.headers;
        let (codec, audio, extra) = match &id {
            CodecId::Vorbis => {
                let ident = &h[0];
                let ([.., ch, r0, r1, r2, r3], Some(&blocks)) =
                    (ident.get(..16).unwrap_or_default(), ident.get(28))
                else {
                    return Err(bad("identification header too short"));
                };
                let rate = u32::from_le_bytes([*r0, *r1, *r2, *r3]);
                parse_comments(h[1].get(7..).unwrap_or_default(), &mut l.tags);
                let modes = vorbis_modes(&h[2]).ok_or_else(|| bad("unreadable setup header"))?;
                (
                    Codec::Vorbis {
                        blocks: [1 << (blocks & 0xF), 1 << (blocks >> 4)],
                        modes,
                        prev: None,
                    },
                    AudioParams {
                        sample_rate: rate,
                        channels: u16::from(*ch),
                        bits_per_sample: None,
                    },
                    xiph_lace(h),
                )
            }
            CodecId::Opus => {
                let head = &h[0];
                let (Some(&ch), Some(skip)) = (head.get(9), head.get(10..12)) else {
                    return Err(bad("OpusHead too short"));
                };
                parse_comments(h[1].get(8..).unwrap_or_default(), &mut l.tags);
                (
                    Codec::Opus {
                        pre_skip: i64::from(u16::from_le_bytes([skip[0], skip[1]])),
                    },
                    AudioParams {
                        sample_rate: 48_000,
                        channels: u16::from(ch),
                        bits_per_sample: None,
                    },
                    head.clone(),
                )
            }
            CodecId::Flac => {
                let first = &h[0];
                if first.get(9..13) != Some(b"fLaC") {
                    return Err(bad("missing fLaC in the mapping header"));
                }
                let info = StreamInfoBlock::parse(first.get(17..).unwrap_or_default())?;
                for block in &h[1..] {
                    if block.first().is_some_and(|b| b & 0x7F == 4) {
                        parse_comments(block.get(4..).unwrap_or_default(), &mut l.tags);
                    }
                }
                (
                    Codec::Flac { info },
                    info.audio_params(),
                    first.get(9..).unwrap_or_default().to_vec(),
                )
            }
            _ => return Ok(()),
        };
        let time_base = Rational::per_second(u64::from(audio.sample_rate))
            .ok_or_else(|| bad("zero sample rate"))?;
        let mut params = CodecParameters::new(id);
        params.params = MediaParams::Audio(audio);
        params.extra_data = Some(extra.into());
        let mut stream = StreamInfo::new(index, params, time_base);
        stream.container_id = u64::from(serial);
        stream.start_time = Some(0);
        stream.is_default = index == 0;
        stream.tags = l.tags.clone();
        if let Codec::Flac { info } = &codec
            && info.total_samples > 0
        {
            stream.duration = i64::try_from(info.total_samples).ok();
        }
        self.streams[index] = stream;
        l.codec = Some(codec);
        Ok(())
    }

    /// Reads the page at the current position, resynchronising past
    /// damaged data. `None` at end of file.
    fn next_page(&mut self) -> Result<Option<Page>> {
        loop {
            let pos = self.source.position()?;
            let Ok(header) = self.source.read_byte_array::<27>() else {
                return Ok(None);
            };
            if &header[..4] != b"OggS" || header[4] != 0 {
                if !self.resync(pos + 1)? {
                    return Ok(None);
                }
                continue;
            }
            let Ok(lacing) = self.source.read_vec(u64::from(header[26])) else {
                return Ok(None);
            };
            let body_len: u64 = lacing.iter().map(|&l| u64::from(l)).sum();
            let Ok(body) = self.source.read_vec(body_len) else {
                return Ok(None);
            };
            let mut check = header;
            check[22..26].fill(0);
            let crc = crc32(&[&check[..], &lacing, &body].concat());
            if crc.to_le_bytes() != header[22..26] {
                if !self.resync(pos + 1)? {
                    return Ok(None);
                }
                continue;
            }
            let num = |r: std::ops::Range<usize>| {
                header[r]
                    .iter()
                    .rev()
                    .fold(0u64, |a, &b| (a << 8) | u64::from(b))
            };
            return Ok(Some(Page {
                pos,
                flags: header[5],
                granule: num(6..14) as i64,
                serial: num(14..18) as u32,
                lacing,
                body,
            }));
        }
    }

    /// Positions the source at the next `OggS` at or after `from`.
    fn resync(&mut self, from: u64) -> Result<bool> {
        let mut pos = from;
        self.source.seek(SeekFrom::Start(pos))?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let mut got = 0;
            while got < CHUNK {
                match self.source.read(&mut buf[got..])? {
                    0 => break,
                    n => got += n,
                }
            }
            if got < 4 {
                return Ok(false);
            }
            if let Some(i) = buf[..got].windows(4).position(|w| w == b"OggS") {
                self.source.seek(SeekFrom::Start(pos + i as u64))?;
                return Ok(true);
            }
            // Keep 3 bytes in case the pattern straddles the chunks.
            pos += got as u64 - 3;
            self.source.seek(SeekFrom::Start(pos))?;
        }
    }

    /// Splits a page into packets, collects headers and queues audio
    /// packets with their timestamps.
    fn take_page(&mut self, page: Page) -> Result<()> {
        let Some(l) = self.logical.get_mut(&page.serial) else {
            return Ok(()); // a stream that started mid-file: ignored
        };
        if l.codec_id.is_none() {
            return Ok(());
        }
        if !page.continued() && !l.partial.is_empty() {
            l.partial.clear(); // the continuation went missing
        }
        if page.continued() && l.partial.is_empty() {
            l.in_sync = false; // a packet that started before a seek point
        }
        let mut done = Vec::new();
        let mut at = 0;
        for &lace in &page.lacing {
            let end = at + usize::from(lace);
            l.partial.extend_from_slice(&page.body[at..end]);
            at = end;
            if lace < 255 {
                let packet = std::mem::take(&mut l.partial);
                if std::mem::replace(&mut l.in_sync, true) {
                    done.push(packet);
                }
            }
        }
        let mut finished_headers = false;
        let mut audio = Vec::new();
        for packet in done {
            if l.headers.len() < l.headers_needed {
                l.headers.push(packet);
                finished_headers |= l.headers.len() == l.headers_needed;
            } else if let Some(codec) = &mut l.codec
                && !codec.is_header(&packet)
            {
                let dur = codec.duration(&packet);
                audio.push((packet, dur));
            }
        }
        if finished_headers {
            self.finish_headers(page.serial)?;
        }
        if !audio.is_empty() {
            self.queue_audio(&page, audio);
        }
        if let Some(l) = self.logical.get_mut(&page.serial)
            && page.granule >= 0
        {
            l.prev_end = Some(page.granule);
        }
        Ok(())
    }

    fn queue_audio(&mut self, page: &Page, audio: Vec<(Vec<u8>, i64)>) {
        let Some(l) = self.logical.get(&page.serial) else {
            return;
        };
        let (Some(index), Some(codec)) = (l.index, &l.codec) else {
            return;
        };
        let time_base = self.streams[index].time_base;
        let total: i64 = audio.iter().map(|(_, d)| d).sum();
        let shift = match codec {
            Codec::Opus { pre_skip } => *pre_skip,
            _ => 0,
        };
        // Start of the page's first packet, and the padding to drop at the
        // end of the stream.
        let (start, padding) = match (page.eos(), l.prev_end, page.granule) {
            // Last page: the granule may cut the final packet short.
            (true, Some(prev), g) if g >= 0 => (Some(prev), (prev + total - g).max(0)),
            (_, _, g) if g >= 0 => (Some(g - total), 0),
            (_, prev, _) => (prev, 0),
        };
        let count = audio.len();
        let primary = page.serial == self.primary;
        let is_vorbis = matches!(codec, Codec::Vorbis { .. });
        let mut next = start;
        for (k, (data, dur)) in audio.into_iter().enumerate() {
            let pts = match codec {
                Codec::Flac { info } => {
                    FrameHeader::parse(&data).and_then(|h| i64::try_from(h.first_sample(info)).ok())
                }
                _ => next.map(|t| t - shift),
            };
            next = next.map(|t| t + dur);
            let discard = if k + 1 == count && padding > 0 {
                Duration::from_nanos(
                    u64::try_from(padding).unwrap_or(0) * 1_000_000_000 / time_base.den().max(1),
                )
            } else {
                Duration::ZERO
            };
            let packet = Packet {
                stream_index: index,
                pts,
                dts: pts,
                duration: Some(dur),
                time_base,
                is_keyframe: true,
                byte_pos: Some(page.pos),
                discard_padding: discard,
                data,
            };
            if primary && let Some(limit) = self.skip_until {
                if pts.is_some_and(|p| p + dur <= limit) {
                    if is_vorbis {
                        self.primer = Some(packet);
                    }
                    continue;
                }
                self.skip_until = None;
                self.pending.extend(self.primer.take());
            }
            self.pending.push_back(packet);
        }
    }

    /// Duration from the last granule of the primary stream.
    fn find_duration(&mut self) -> Result<Option<Duration>> {
        let stream = &self.streams[0];
        if let Some(d) = stream.duration_as() {
            return Ok(Some(d));
        }
        let Some(len) = self.file_len else {
            return Ok(None);
        };
        let mut back = CHUNK as u64;
        loop {
            let from = len.saturating_sub(back).max(self.data_start);
            self.source.seek(SeekFrom::Start(from))?;
            let mut last = None;
            if self.resync(from)? {
                while let Some(p) = self.next_page()? {
                    if p.serial == self.primary && p.granule >= 0 {
                        last = Some(p.granule);
                    }
                }
            }
            if let Some(g) = last {
                let samples = g - self.shift();
                let rate = self.streams[0].time_base.den();
                return Ok(Some(Duration::from_secs_f64(
                    samples.max(0) as f64 / rate as f64,
                )));
            }
            if from == self.data_start || back >= TAIL_SCAN {
                return Ok(None);
            }
            back *= 4;
        }
    }

    /// Pre-skip of the primary stream (granules count it, timestamps do not).
    fn shift(&self) -> i64 {
        match self
            .logical
            .get(&self.primary)
            .and_then(|l| l.codec.as_ref())
        {
            Some(Codec::Opus { pre_skip }) => *pre_skip,
            _ => 0,
        }
    }

    /// The first page of the primary stream with a granule, at or after
    /// `pos` and before `limit`: (page offset, granule).
    fn granule_after(&mut self, pos: u64, limit: u64) -> Result<Option<(u64, i64)>> {
        if !self.resync(pos)? {
            return Ok(None);
        }
        while let Some(p) = self.next_page()? {
            if p.pos >= limit {
                return Ok(None);
            }
            if p.serial == self.primary && p.granule >= 0 {
                return Ok(Some((p.pos, p.granule)));
            }
        }
        Ok(None)
    }

    /// Clears per-stream state for reading from a new position.
    fn reset_streams(&mut self, at_start: bool) {
        self.pending.clear();
        self.skip_until = None;
        self.primer = None;
        for l in self.logical.values_mut() {
            l.partial.clear();
            l.in_sync = at_start;
            l.prev_end = at_start.then_some(0);
            if let Some(c) = &mut l.codec {
                c.reset();
            }
        }
    }
}

/// Matroska-style Xiph lacing of the three Vorbis headers.
fn xiph_lace(headers: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![2u8];
    for h in &headers[..2] {
        out.extend(std::iter::repeat_n(255u8, h.len() / 255));
        out.push((h.len() % 255) as u8);
    }
    for h in &headers[..3] {
        out.extend(h);
    }
    out
}

impl Demuxer for OggDemuxer {
    fn format(&self) -> ContainerFormat {
        ContainerFormat::Ogg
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
            if let Some(p) = self.pending.pop_front() {
                return Ok(Some(p));
            }
            let Some(page) = self.next_page()? else {
                return Ok(None);
            };
            if page.bos() && !self.logical.contains_key(&page.serial) {
                return Err(DemuxError::unsupported(FMT, "chained streams"));
            }
            self.take_page(page)?;
        }
    }

    fn seek(&mut self, target: Duration) -> Result<()> {
        if self.duration.is_some_and(|d| target >= d) {
            self.reset_streams(false);
            self.source.seek(SeekFrom::End(0))?;
            return Ok(());
        }
        let ticks = self.streams[0].time_base.duration_to_ticks(target);
        let pre_roll = if self.shift() > 0 { OPUS_PRE_ROLL } else { 0 };
        let goal = ticks + self.shift() - pre_roll;
        let len = self.file_len.unwrap_or(self.data_start);
        // Bisect for a page at or before the goal, then walk forward to
        // the last one.
        let (mut lo, mut hi) = (self.data_start, len);
        while hi > lo + BISECT_WINDOW {
            let mid = lo + (hi - lo) / 2;
            match self.granule_after(mid, hi)? {
                Some((p, g)) if g <= goal => lo = p,
                _ => hi = mid,
            }
        }
        let mut best = None;
        self.source.seek(SeekFrom::Start(lo))?;
        if lo > self.data_start {
            self.resync(lo)?;
        }
        while let Some(p) = self.next_page()? {
            if p.serial != self.primary || p.granule < 0 {
                continue;
            }
            if p.granule > goal {
                break;
            }
            best = Some(p.pos);
        }
        match best {
            // Start at that page: the packets that end on it begin before
            // the goal.
            Some(pos) if goal > 0 => {
                self.reset_streams(false);
                self.skip_until = Some(goal - self.shift());
                self.source.seek(SeekFrom::Start(pos))?;
            }
            _ => {
                self.reset_streams(true);
                self.source.seek(SeekFrom::Start(self.data_start))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_check_value() {
        // CRC-32/MPEG-2 without the final inversion: "123456789" gives
        // 0x89A1897F for Ogg's parameters.
        assert_eq!(crc32(b"123456789"), 0x89A1_897F);
    }

    #[test]
    fn opus_toc_durations() {
        assert_eq!(opus_samples(&[0xFC]), 960); // CELT 20 ms, 1 frame
        assert_eq!(opus_samples(&[0xFD]), 1920); // 2 frames
        assert_eq!(opus_samples(&[0x0B, 0x03]), 3 * 960); // SILK 20 ms, 3 frames
        assert_eq!(opus_samples(&[0x83]), 0); // code 3 without a count byte
        assert_eq!(opus_samples(&[]), 0);
    }

    #[test]
    fn vorbis_modes_from_the_end() {
        // Two modes (short, long) after a 6-bit count of 1, then framing.
        let mut bits = vec![0u8; 13]; // arbitrary leading data
        bits.extend([1, 0, 0, 0, 0, 0]); // count - 1 = 1
        for flag in [0u8, 1] {
            bits.push(flag);
            bits.extend([0; 32]);
            bits.extend([flag, 0, 0, 0, 0, 0, 0, 0]); // mapping
        }
        bits.push(1); // framing
        let mut bytes = vec![0u8; bits.len().div_ceil(8)];
        for (i, b) in bits.iter().enumerate() {
            bytes[i / 8] |= b << (i % 8);
        }
        assert_eq!(vorbis_modes(&bytes), Some(vec![false, true]));
        assert_eq!(vorbis_modes(&[0, 0]), None);
    }
}
