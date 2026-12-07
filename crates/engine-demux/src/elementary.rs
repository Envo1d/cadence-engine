//! Raw elementary audio streams: MPEG audio (`.mp3`, `.mp2`; ISO/IEC 11172-3
//! and 13818-3) and AAC in ADTS frames (`.aac`; ISO/IEC 13818-7).
//!
//! Such a file is frames back to back, each with a self-describing header
//! (sync word, sample rate, channels, frame length), optionally behind an
//! ID3v2 tag and followed by an ID3v1 or APE tag. Frames carry no
//! timestamps, so time is the count of samples since the first frame.
//!
//! * **Sync.** A header only counts when the next frame's header follows
//!   where it says (or the file or a trailing tag starts there) and agrees
//!   on version, layer and rate, so stray `0xFFF` bytes in tags or damaged
//!   data are skipped.
//! * **Gapless MP3.** LAME and FFmpeg put a *Xing* (VBR) or *Info* (CBR)
//!   header in a first, silent frame: the frame count, and in the LAME tag
//!   the encoder delay and padding. That frame is not audio and is skipped;
//!   the first frame is stamped at `-(delay + 529)` (529 samples of decoder
//!   delay) and the duration excludes the padding, which gives exactly the
//!   encoder's input, as FFmpeg does.
//! * **Duration** comes from the Xing or VBRI frame count when there is
//!   one, otherwise it is estimated from the average size of the first
//!   frames (exact for CBR).
//! * **Seeking** is sample-exact: the demuxer records where every frame it
//!   has read starts (16 bytes a frame), and a seek past what it has read
//!   scans frame headers forward to the target. It then starts early enough
//!   for the decoder to converge: Layer III frames may take their data from
//!   up to 511 bytes of earlier frames (the bit reservoir), and every codec
//!   here overlaps consecutive frames.

use std::io::SeekFrom;
use std::time::Duration;

use engine_core::Rational;
use engine_io::{MediaSource, ReadBytesExt};
use engine_media::{
    AudioParams, CodecId, CodecParameters, ContainerFormat, MediaParams, Packet, Picture,
    PictureKind, StreamInfo, TagKey, Tags, sniff_image,
};

use crate::{DemuxError, Demuxer, Result};

/// Bytes read from the file at a time.
const CHUNK: usize = 64 * 1024;
/// Junk skipped while looking for the first frame before giving up.
const MAX_JUNK: usize = 1024 * 1024;
/// Frames read at open to confirm the format and estimate the duration.
const ESTIMATE_FRAMES: usize = 64;
/// The largest Layer III bit-reservoir back-pointer, in bytes.
const MAX_RESERVOIR: u64 = 511;
/// MPEG audio decoders delay their output by this many samples (the
/// polyphase filterbank), which encoders' delay figures do not include.
const DECODER_DELAY: u64 = 529;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Mpeg,
    Adts,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Mpeg => "MPEG audio",
            Self::Adts => "ADTS",
        }
    }
}

/// A frame header: what the demuxer needs from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Header {
    /// Whole frame, header included.
    len: usize,
    samples: u32,
    rate: u32,
    channels: u16,
    /// Fields that stay fixed within a stream (version, layer, rate,
    /// profile); a header that differs belongs to something else.
    key: u32,
    /// MPEG: layer (1 to 3). ADTS: audio object type (2 = LC).
    layer_or_profile: u8,
    /// MPEG: version (1 = MPEG-1, 2 = MPEG-2, 25 = MPEG-2.5).
    version: u8,
}

impl Header {
    fn parse(kind: Kind, b: &[u8]) -> Option<Self> {
        match kind {
            Kind::Mpeg => parse_mpeg(b),
            Kind::Adts => parse_adts(b),
        }
    }

    /// Bytes of side information after the 4-byte header (Layer III).
    fn side_info(&self) -> usize {
        match (self.version, self.channels) {
            (1, 1) => 17,
            (1, _) => 32,
            (_, 1) => 9,
            _ => 17,
        }
    }
}

fn parse_mpeg(b: &[u8]) -> Option<Header> {
    let &[b0, b1, b2, b3, ..] = b else {
        return None;
    };
    if b0 != 0xFF || b1 & 0xE0 != 0xE0 {
        return None;
    }
    let version = match (b1 >> 3) & 3 {
        0 => 25,
        2 => 2,
        3 => 1,
        _ => return None,
    };
    let layer = match (b1 >> 1) & 3 {
        1 => 3,
        2 => 2,
        3 => 1,
        _ => return None,
    };
    let (br_index, sr_index) = (usize::from(b2 >> 4), usize::from((b2 >> 2) & 3));
    // Free format (0) is not supported; 15 is invalid; emphasis 2 is reserved.
    if br_index == 0 || br_index == 15 || sr_index == 3 || b3 & 3 == 2 {
        return None;
    }
    const V1: [[u16; 14]; 3] = [
        [
            32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
        ],
        [
            32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
        ],
        [
            32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ],
    ];
    const V2: [[u16; 14]; 2] = [
        [
            32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
        ],
        [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    ];
    let kbps = u32::from(match (version, layer) {
        (1, l) => V1[usize::from(l) - 1][br_index - 1],
        (_, 1) => V2[0][br_index - 1],
        _ => V2[1][br_index - 1],
    });
    let rate = [44_100, 48_000, 32_000][sr_index]
        / match version {
            1 => 1,
            2 => 2,
            _ => 4,
        };
    let padding = u32::from((b2 >> 1) & 1);
    let (samples, len) = match (version, layer) {
        (_, 1) => (384, (12 * kbps * 1000 / rate + padding) * 4),
        (1, _) | (_, 2) => (1152, 144 * kbps * 1000 / rate + padding),
        _ => (576, 72 * kbps * 1000 / rate + padding),
    };
    Some(Header {
        len: len as usize,
        samples,
        rate,
        channels: if b3 >> 6 == 3 { 1 } else { 2 },
        key: (u32::from(b1 & 0x1E) << 8)
            | u32::from(sr_index as u8)
            | (u32::from(b3 >> 6 == 3) << 4),
        layer_or_profile: layer,
        version,
    })
}

const ADTS_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

fn parse_adts(b: &[u8]) -> Option<Header> {
    let &[b0, b1, b2, b3, b4, b5, b6, ..] = b else {
        return None;
    };
    // 12-bit sync, then the MPEG version bit, layer 00, protection_absent.
    if b0 != 0xFF || b1 & 0xF6 != 0xF0 {
        return None;
    }
    let profile = b2 >> 6;
    let sr_index = usize::from((b2 >> 2) & 0xF);
    let channel_config = ((b2 & 1) << 2) | (b3 >> 6);
    let len = (usize::from(b3 & 3) << 11) | (usize::from(b4) << 3) | usize::from(b5 >> 5);
    let header_len = if b1 & 1 == 1 { 7 } else { 9 };
    // Channel configuration 0 (layout in a program config element) and the
    // reserved profile 3 are not supported.
    if sr_index >= ADTS_RATES.len() || channel_config == 0 || profile == 3 || len <= header_len {
        return None;
    }
    let channels = match channel_config {
        7 => 8,
        c => u16::from(c),
    };
    Some(Header {
        len,
        samples: 1024 * (u32::from(b6 & 3) + 1),
        rate: ADTS_RATES[sr_index],
        channels,
        key: (u32::from(profile) << 8) | (sr_index as u32) << 4 | u32::from(channel_config),
        layer_or_profile: profile + 1,
        version: 0,
    })
}

/// Which elementary stream `probe` starts with, if any. The demuxer
/// confirms it with the following frames.
pub(crate) fn sniff(probe: &[u8]) -> Option<ContainerFormat> {
    if parse_adts(probe).is_some() {
        Some(ContainerFormat::Adts)
    } else if parse_mpeg(probe).is_some() {
        Some(ContainerFormat::Mp3)
    } else {
        None
    }
}

/// Trailing tags end the audio.
fn is_tag(b: &[u8]) -> bool {
    b.starts_with(b"TAG")
        || b.starts_with(b"APETAGEX")
        || b.starts_with(b"LYRICS")
        || b.starts_with(b"ID3")
}

/// What the first frame of an MPEG stream may say about the whole stream.
#[derive(Clone, Copy, Debug, Default)]
struct InfoFrame {
    frames: Option<u64>,
    bytes: Option<u64>,
    /// LAME tag: encoder delay and padding, in samples.
    gapless: Option<(u64, u64)>,
}

/// Parses a Xing/Info or VBRI header inside the frame `f` (header `h`).
fn parse_info_frame(h: &Header, f: &[u8]) -> Option<InfoFrame> {
    let be32 = |at: usize| -> Option<u64> {
        f.get(at..at + 4)
            .map(|b| u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])))
    };
    let xing = 4 + h.side_info();
    if h.layer_or_profile == 3
        && let Some(tag) = f.get(xing..xing + 4)
        && (tag == b"Xing" || tag == b"Info")
    {
        let flags = be32(xing + 4)?;
        let mut at = xing + 8;
        let mut info = InfoFrame::default();
        if flags & 1 != 0 {
            info.frames = be32(at);
            at += 4;
        }
        if flags & 2 != 0 {
            info.bytes = be32(at);
            at += 4;
        }
        if flags & 4 != 0 {
            at += 100;
        }
        if flags & 8 != 0 {
            at += 4;
        }
        // The LAME tag follows: a 9-byte encoder name, then 12 bits of delay
        // and 12 of padding at offset 21. FFmpeg writes it too.
        if let Some(name) = f.get(at..at + 4)
            && matches!(name, b"LAME" | b"Lavf" | b"Lavc")
            && let Some(&[d0, d1, d2]) = f.get(at + 21..at + 24)
        {
            let delay = (u64::from(d0) << 4) | u64::from(d1 >> 4);
            let padding = (u64::from(d1 & 0xF) << 8) | u64::from(d2);
            info.gapless = Some((delay, padding));
        }
        return Some(info);
    }
    // Fraunhofer's VBRI header sits after 32 bytes of side information.
    if f.get(36..40) == Some(b"VBRI") {
        return Some(InfoFrame {
            bytes: be32(46),
            frames: be32(50),
            gapless: None,
        });
    }
    None
}

pub(crate) struct ElementaryDemuxer {
    source: Box<dyn MediaSource>,
    kind: Kind,
    streams: Vec<StreamInfo>,
    tags: Tags,
    /// Key of the stream's headers, once the first frame is found.
    key: Option<u32>,
    /// Samples before the first presented one (encoder + decoder delay).
    skip: u64,
    /// Bytes read ahead; `buf[0]` is at file offset `buf_start`.
    buf: Vec<u8>,
    buf_start: u64,
    eof: bool,
    /// Sample number (since the first audio frame) of the next frame.
    next_sample: u64,
    /// Start offset and sample number of every frame read so far, in file
    /// order from the first audio frame. Seeks land on these.
    index: Vec<(u64, u64)>,
    /// Where the frame after the last indexed one starts: (offset, sample).
    index_end: (u64, u64),
    /// Whether the last frame read ended where the next one begins.
    contiguous: bool,
}

impl std::fmt::Debug for ElementaryDemuxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ElementaryDemuxer")
            .field("kind", &self.kind)
            .field("indexed_frames", &self.index.len())
            .finish_non_exhaustive()
    }
}

impl ElementaryDemuxer {
    /// Opens a raw stream whose first frame (or junk before it) starts at
    /// `start`, after an ID3v2 tag of `start` bytes if there is one.
    pub(crate) fn open(
        mut source: Box<dyn MediaSource>,
        format: ContainerFormat,
        start: u64,
    ) -> Result<Self> {
        let kind = if format == ContainerFormat::Adts {
            Kind::Adts
        } else {
            Kind::Mpeg
        };
        let mut tags = Tags::new();
        if start > 0 {
            source.seek(SeekFrom::Start(0))?;
            let id3 = source.read_vec(start)?;
            parse_id3v2(&id3, &mut tags);
        }
        let file_len = source.byte_len();
        source.seek(SeekFrom::Start(start))?;
        let mut d = Self {
            source,
            kind,
            streams: Vec::new(),
            tags,
            key: None,
            skip: 0,
            buf: Vec::new(),
            buf_start: start,
            eof: false,
            next_sample: 0,
            index: Vec::new(),
            index_end: (start, 0),
            contiguous: false,
        };

        // The first frame: found by its header and the one after it.
        // Nothing that looks like a stream within the first MiB: not this format.
        let first = d
            .sync(None, MAX_JUNK)
            .ok()
            .flatten()
            .ok_or(DemuxError::UnknownFormat)?;
        d.key = Some(first.key);
        let mut info = None;
        if kind == Kind::Mpeg {
            d.fill_to(first.len)?;
            info = d
                .buf
                .get(..first.len)
                .and_then(|f| parse_info_frame(&first, f));
            if info.is_some() {
                d.consume(first.len);
                d.contiguous = true;
            }
        }
        let info = info.unwrap_or_default();
        let audio_start = d.buf_start;
        d.index_end = (audio_start, 0);

        // Read ahead a little: it confirms the stream and gives the average
        // frame size for the duration estimate. The frames are indexed.
        let mut sizes = 0u64;
        let mut count = 0u64;
        while (count as usize) < ESTIMATE_FRAMES {
            let Some((h, _)) = d.skip_frame()? else {
                break;
            };
            sizes += h.len as u64;
            count += 1;
        }
        if count == 0 {
            return Err(DemuxError::invalid(kind.name(), "no audio frames"));
        }

        let samples_per_frame = u64::from(first.samples);
        let total = match info.frames {
            Some(f) => Some(f * samples_per_frame),
            None => file_len.map(|len| {
                let end = len.saturating_sub(trailing_tag_len(&mut *d.source, len));
                let frames = end.saturating_sub(audio_start) * count / sizes.max(1);
                frames * samples_per_frame
            }),
        };
        let (skip, padding) = match info.gapless {
            Some((delay, padding)) => (delay + DECODER_DELAY, padding),
            None => (0, 0),
        };
        d.skip = skip;

        let codec_id = match (kind, first.layer_or_profile) {
            (Kind::Adts, _) => CodecId::Aac,
            (Kind::Mpeg, 3) => CodecId::Mp3,
            (Kind::Mpeg, _) => CodecId::Mp2,
        };
        let mut codec = CodecParameters::new(codec_id);
        codec.params = MediaParams::Audio(AudioParams {
            sample_rate: first.rate,
            channels: first.channels,
            bits_per_sample: None,
        });
        codec.profile = match kind {
            Kind::Adts => Some(
                match first.layer_or_profile {
                    1 => "Main",
                    2 => "LC",
                    3 => "SSR",
                    _ => "LTP",
                }
                .to_owned(),
            ),
            Kind::Mpeg => None,
        };
        let time_base = Rational::per_second(u64::from(first.rate))
            .ok_or_else(|| DemuxError::invalid(kind.name(), "zero sample rate"))?;
        let mut stream = StreamInfo::new(0, codec, time_base);
        stream.is_default = true;
        stream.start_time = Some(-(skip as i64));
        stream.duration = total
            .map(|t| t.saturating_sub(skip.saturating_sub(DECODER_DELAY) + padding))
            .and_then(|t| i64::try_from(t).ok());
        let seconds = total.map_or(0.0, |t| t as f64 / f64::from(first.rate));
        // The Xing byte count over the duration, else the average of the
        // frames read so far.
        stream.codec.bit_rate = match info.bytes {
            Some(bytes) if seconds > 0.0 => Some((bytes as f64 * 8.0 / seconds) as u64),
            _ => Some(sizes * 8 * u64::from(first.rate) / (count * samples_per_frame).max(1)),
        };
        d.streams.push(stream);
        d.reposition(audio_start, 0)?;
        Ok(d)
    }

    /// Appends up to [`CHUNK`] bytes; `false` at end of file.
    fn fill(&mut self) -> Result<bool> {
        if self.eof {
            return Ok(false);
        }
        let old = self.buf.len();
        self.buf.resize(old + CHUNK, 0);
        let mut got = 0;
        while got < CHUNK {
            match self.source.read(&mut self.buf[old + got..])? {
                0 => break,
                n => got += n,
            }
        }
        self.buf.truncate(old + got);
        if got == 0 {
            self.eof = true;
        }
        Ok(got > 0)
    }

    /// Reads until the buffer holds `n` bytes or the file ends.
    fn fill_to(&mut self, n: usize) -> Result<()> {
        while self.buf.len() < n && self.fill()? {}
        Ok(())
    }

    fn consume(&mut self, n: usize) {
        let n = n.min(self.buf.len());
        self.buf.drain(..n);
        self.buf_start += n as u64;
    }

    fn header_at(&mut self, i: usize, key: Option<u32>) -> Result<Option<Header>> {
        self.fill_to(i + 9)?;
        Ok(self
            .buf
            .get(i..)
            .and_then(|b| Header::parse(self.kind, b))
            .filter(|h| key.is_none_or(|k| h.key == k)))
    }

    /// Drops bytes before the next frame and returns its header; `None`
    /// at the end of the audio. Right after a frame the header is taken as
    /// it is; elsewhere it must be followed by another frame of the stream
    /// (or a tag, or the end of the file). Gives up after `limit` bytes.
    fn sync(&mut self, key: Option<u32>, limit: usize) -> Result<Option<Header>> {
        let mut i = 0;
        loop {
            self.fill_to(i + 4)?;
            if i + 4 > self.buf.len() {
                self.consume(self.buf.len());
                return Ok(None);
            }
            if i == 0 && self.contiguous && is_tag(&self.buf) {
                self.consume(self.buf.len());
                self.source.seek(SeekFrom::End(0))?;
                self.eof = true;
                return Ok(None);
            }
            if self.buf[i] == 0xFF
                && let Some(h) = self.header_at(i, key)?
            {
                if i == 0 && self.contiguous {
                    return Ok(Some(h));
                }
                let next = i + h.len;
                self.fill_to(next + 9)?;
                let confirmed = match self.buf.get(next..) {
                    None | Some([]) => self.eof,
                    Some(rest) => {
                        is_tag(rest)
                            || Header::parse(self.kind, rest).is_some_and(|n| n.key == h.key)
                    }
                };
                if confirmed {
                    self.consume(i);
                    return Ok(Some(h));
                }
            }
            i += 1;
            if i > limit {
                return Err(DemuxError::invalid(
                    self.kind.name(),
                    "no frame header found",
                ));
            }
        }
    }

    /// Takes the next frame out of the buffer: (header, offset). The bytes
    /// are left for the caller in `buf[..len]` until the next call.
    fn take_frame(&mut self) -> Result<Option<(Header, u64)>> {
        let Some(h) = self.sync(self.key, usize::MAX)? else {
            return Ok(None);
        };
        self.fill_to(h.len)?;
        if self.buf.len() < h.len {
            // Cut off at the end of the file: nothing decodable is left.
            self.consume(self.buf.len());
            return Ok(None);
        }
        let pos = self.buf_start;
        if pos == self.index_end.0 && self.next_sample == self.index_end.1 {
            self.index.push((pos, self.next_sample));
            self.index_end = (pos + h.len as u64, self.next_sample + u64::from(h.samples));
        }
        self.next_sample += u64::from(h.samples);
        Ok(Some((h, pos)))
    }

    /// Reads past the next frame without copying it.
    fn skip_frame(&mut self) -> Result<Option<(Header, u64)>> {
        let frame = self.take_frame()?;
        if let Some((h, _)) = frame {
            self.consume(h.len);
            self.contiguous = true;
        }
        Ok(frame)
    }

    fn reposition(&mut self, pos: u64, sample: u64) -> Result<()> {
        self.source.seek(SeekFrom::Start(pos))?;
        self.buf.clear();
        self.buf_start = pos;
        self.eof = false;
        self.next_sample = sample;
        // Index entries are frame starts, so a header is expected here.
        self.contiguous = true;
        Ok(())
    }

    /// Frames to decode before the target so the decoder has converged.
    fn pre_roll(&self, k: usize) -> usize {
        match self.streams[0].codec.codec {
            // Back far enough for the bit reservoir of the target frame and
            // of the frame before it (whose overlap the target needs).
            CodecId::Mp3 if k == 0 => 0,
            CodecId::Mp3 => {
                let mut j = k - 1;
                while j > 0 && self.index[k - 1].0 - self.index[j].0 < MAX_RESERVOIR {
                    j -= 1;
                }
                k - j
            }
            // Filterbank and MDCT overlap: one frame; AAC's SBR delay: two.
            CodecId::Aac => 2,
            _ => 1,
        }
    }
}

impl Demuxer for ElementaryDemuxer {
    fn format(&self) -> ContainerFormat {
        match self.kind {
            Kind::Mpeg => ContainerFormat::Mp3,
            Kind::Adts => ContainerFormat::Adts,
        }
    }

    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    fn tags(&self) -> &Tags {
        &self.tags
    }

    fn duration(&self) -> Option<Duration> {
        self.streams[0].duration_as()
    }

    fn read_packet(&mut self) -> Result<Option<Packet>> {
        let Some((h, pos)) = self.take_frame()? else {
            return Ok(None);
        };
        let data = self.buf[..h.len].to_vec();
        self.consume(h.len);
        self.contiguous = true;
        let start = self.next_sample - u64::from(h.samples);
        let pts = start as i64 - self.skip as i64;
        Ok(Some(Packet {
            stream_index: 0,
            pts: Some(pts),
            dts: Some(pts),
            duration: Some(i64::from(h.samples)),
            time_base: self.streams[0].time_base,
            is_keyframe: true,
            byte_pos: Some(pos),
            discard_padding: Duration::ZERO,
            data,
        }))
    }

    fn seek(&mut self, target: Duration) -> Result<()> {
        let ticks = self.streams[0].time_base.duration_to_ticks(target);
        let sample = u64::try_from(ticks).unwrap_or(0) + self.skip;
        // Index forward from where the index ends until it covers the target.
        let (end_pos, end_sample) = self.index_end;
        if sample >= end_sample {
            self.reposition(end_pos, end_sample)?;
            while self.index_end.1 <= sample {
                if self.skip_frame()?.is_none() {
                    // The target is past the end.
                    return Ok(());
                }
            }
        }
        // The frame that contains the target, then back for the pre-roll.
        let k = self
            .index
            .partition_point(|&(_, s)| s <= sample)
            .saturating_sub(1);
        let j = k - self.pre_roll(k).min(k);
        let (pos, s) = self.index[j];
        self.reposition(pos, s)
    }
}

/// Length of an ID3v1 tag (128 bytes, `TAG`) at the end of the file.
fn trailing_tag_len(source: &mut dyn MediaSource, len: u64) -> u64 {
    if len < 128 || source.seek(SeekFrom::Start(len - 128)).is_err() {
        return 0;
    }
    match source.read_byte_array::<3>() {
        Ok(t) if &t == b"TAG" => 128,
        _ => 0,
    }
}

/// Reads the text frames of an ID3v2.3 or 2.4 tag (the whole tag, header
/// included) into `tags`. Unsynchronised tags and ID3v2.2 are skipped.
fn parse_id3v2(tag: &[u8], tags: &mut Tags) {
    let [b'I', b'D', b'3', major, _, flags, ..] = *tag else {
        return;
    };
    if !(major == 3 || major == 4) || flags & 0x80 != 0 {
        return;
    }
    let syncsafe = |b: &[u8]| {
        b.iter()
            .fold(0usize, |a, &x| (a << 7) | usize::from(x & 0x7F))
    };
    let plain = |b: &[u8]| b.iter().fold(0usize, |a, &x| (a << 8) | usize::from(x));
    let mut at = 10;
    if flags & 0x40 != 0 {
        // Extended header: v2.4 counts its own size, v2.3 does not.
        let Some(s) = tag.get(10..14) else {
            return;
        };
        at += if major == 4 {
            syncsafe(s)
        } else {
            plain(s) + 4
        };
    }
    while let Some(h) = tag.get(at..at + 10) {
        if h[0] == 0 {
            break; // padding
        }
        let size = if major == 4 {
            syncsafe(&h[4..8])
        } else {
            plain(&h[4..8])
        };
        let Some(body) = tag.get(at + 10..at + 10 + size) else {
            break;
        };
        at += 10 + size;
        // Compressed or encrypted frames are skipped.
        if &h[..4] == b"APIC" && h[9] & 0x0C == 0 {
            if let Some(p) = parse_apic(body) {
                tags.push_picture(p);
            }
            continue;
        }
        let key = match &h[..4] {
            b"TIT2" => TagKey::Title,
            b"TPE1" => TagKey::Artist,
            b"TALB" => TagKey::Album,
            b"TPE2" => TagKey::AlbumArtist,
            b"TCOM" => TagKey::Composer,
            b"TCON" => TagKey::Genre,
            b"TDRC" | b"TYER" => TagKey::Date,
            b"TRCK" => TagKey::TrackNumber,
            b"TCOP" => TagKey::Copyright,
            b"TSSE" => TagKey::Encoder,
            b"COMM" => TagKey::Comment,
            _ => continue,
        };
        // Compressed or encrypted frames are skipped.
        if h[9] & 0x0C != 0 {
            continue;
        }
        let Some((&encoding, mut text)) = body.split_first() else {
            continue;
        };
        if key == TagKey::Comment {
            // Language, then a description we do not keep.
            let Some(rest) = text.get(3..) else {
                continue;
            };
            let Some((_, after)) = split_terminated(rest, encoding) else {
                continue;
            };
            text = after;
        }
        for value in decode_text(text, encoding)
            .split('\0')
            .filter(|v| !v.is_empty())
        {
            tags.push(key.clone(), value.to_owned());
        }
    }
}

/// An attached picture: text encoding, MIME type (Latin-1, zero
/// terminated), picture type, description (in the text encoding), image.
fn parse_apic(body: &[u8]) -> Option<Picture> {
    let (&encoding, rest) = body.split_first()?;
    let (mime, rest) = split_terminated(rest, 0)?;
    let (&kind, rest) = rest.split_first()?;
    let (description, image) = split_terminated(rest, encoding)?;
    let mime = match decode_text(mime, 0) {
        m if m.is_empty() || m == "-->" => sniff_image(image)?.to_owned(),
        // ID3v2.2 style "JPG"/"PNG" and bare "jpeg" are seen in the wild.
        m if !m.contains('/') => format!("image/{}", m.to_ascii_lowercase()),
        m => m,
    };
    Some(Picture {
        kind: PictureKind::from_id3(u32::from(kind)),
        mime,
        description: decode_text(description, encoding),
        data: image.into(),
    })
}

/// Splits at the first terminator of `encoding` (one zero byte, or two for
/// UTF-16).
fn split_terminated(b: &[u8], encoding: u8) -> Option<(&[u8], &[u8])> {
    if encoding == 1 || encoding == 2 {
        let i = b.as_chunks::<2>().0.iter().position(|c| c == &[0, 0])? * 2;
        Some((&b[..i], &b[i + 2..]))
    } else {
        let i = b.iter().position(|&c| c == 0)?;
        Some((&b[..i], &b[i + 1..]))
    }
}

fn decode_text(b: &[u8], encoding: u8) -> String {
    match encoding {
        0 => b.iter().map(|&c| char::from(c)).collect(),
        1 | 2 => {
            let (big_endian, b) = match b {
                [0xFF, 0xFE, rest @ ..] => (false, rest),
                [0xFE, 0xFF, rest @ ..] => (true, rest),
                _ => (encoding == 2, b),
            };
            let units = b.as_chunks::<2>().0.iter().map(|c| {
                if big_endian {
                    u16::from_be_bytes([c[0], c[1]])
                } else {
                    u16::from_le_bytes([c[0], c[1]])
                }
            });
            char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect()
        }
        _ => String::from_utf8_lossy(b).into_owned(),
    }
    .trim_end_matches('\0')
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpeg_headers() {
        // MPEG-1 Layer III, 128 kbit/s, 44.1 kHz, stereo, no padding.
        let h = parse_mpeg(&[0xFF, 0xFB, 0x90, 0x00]).unwrap_or_else(|| panic!("header"));
        assert_eq!(
            (h.len, h.samples, h.rate, h.channels),
            (417, 1152, 44_100, 2)
        );
        // MPEG-2 Layer III, 32 kbit/s, 22.05 kHz, mono.
        let h = parse_mpeg(&[0xFF, 0xF3, 0x40, 0xC4]).unwrap_or_else(|| panic!("header"));
        assert_eq!(
            (h.len, h.samples, h.rate, h.channels),
            (104, 576, 22_050, 1)
        );
        // Free format, bad bit rate, reserved layer: rejected.
        assert!(parse_mpeg(&[0xFF, 0xFB, 0x00, 0x00]).is_none());
        assert!(parse_mpeg(&[0xFF, 0xFB, 0xF0, 0x00]).is_none());
        assert!(parse_mpeg(&[0xFF, 0xF9, 0x90, 0x00]).is_none());
    }

    #[test]
    fn adts_headers() {
        // AAC-LC, 48 kHz, stereo, 371-byte frame, no CRC.
        let len: usize = 371;
        let b = [
            0xFF,
            0xF1,
            (1 << 6) | (3 << 2),
            (2 << 6) | (len >> 11) as u8,
            (len >> 3) as u8,
            ((len & 7) << 5) as u8 | 0x1F,
            0xFC,
        ];
        let h = parse_adts(&b).unwrap_or_else(|| panic!("header"));
        assert_eq!(
            (h.len, h.samples, h.rate, h.channels, h.layer_or_profile),
            (371, 1024, 48_000, 2, 2)
        );
        assert_eq!(sniff(&b), Some(ContainerFormat::Adts));
        // An MPEG audio header is not ADTS (layer bits are not 00).
        assert_eq!(
            sniff(&[0xFF, 0xFB, 0x90, 0x00, 0, 0, 0]),
            Some(ContainerFormat::Mp3)
        );
        // A FLAC frame sync is neither.
        assert_eq!(sniff(&[0xFF, 0xF8, 0x69, 0x08, 0, 0, 0]), None);
    }

    #[test]
    fn id3v2_text_frames() {
        let mut tag = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
        let mut frame = |id: &[u8; 4], body: &[u8]| {
            tag.extend(id);
            tag.extend((body.len() as u32).to_be_bytes());
            tag.extend([0, 0]);
            tag.extend(body);
        };
        frame(b"TIT2", b"\x00Title");
        frame(b"TPE1", b"\x01\xFF\xFEA\x00r\x00t\x00");
        frame(b"COMM", b"\x03engdesc\x00Nice");
        frame(b"APIC", b"\x00image/png\x00\x03Front\x00\x89PNG\x00data");
        frame(b"APIC", b"\x01PNG\x00\x04\xFF\xFEB\x00\x00\x00\x89PNG");
        let mut tags = Tags::new();
        parse_id3v2(&tag, &mut tags);
        let pics: Vec<_> = tags
            .pictures()
            .iter()
            .map(|p| {
                (
                    p.kind,
                    p.mime.as_str(),
                    p.description.as_str(),
                    p.data.len(),
                )
            })
            .collect();
        assert_eq!(
            pics,
            [
                (PictureKind::FrontCover, "image/png", "Front", 9),
                (PictureKind::BackCover, "image/png", "B", 4),
            ]
        );
        assert_eq!(tags.get(&TagKey::Title), Some("Title"));
        assert_eq!(tags.get(&TagKey::Artist), Some("Art"));
        assert_eq!(tags.get(&TagKey::Comment), Some("Nice"));
    }
}
