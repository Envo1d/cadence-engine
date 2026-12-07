//! Native FLAC (`.flac`) demuxer, RFC 9639.
//!
//! A FLAC file is `fLaC`, metadata blocks (STREAMINFO first), then audio
//! frames back to back. Frames carry no length, so a frame ends where the
//! next valid frame header starts: a sync code whose header passes its
//! CRC-8 and matches the stream, at a point where the CRC-16 of the bytes
//! so far (the frame footer) checks out. Each frame header holds its own
//! position (frame or sample number), which gives exact timestamps and
//! lets seeking bisect the file without an index.
//!
//! The frame header parser is shared with the Ogg demuxer (FLAC in Ogg).

use std::io::SeekFrom;
use std::time::Duration;

use engine_core::Rational;
use engine_io::{MediaSource, ReadBytesExt};
use engine_media::{
    AudioParams, CodecId, CodecParameters, ContainerFormat, MediaParams, Packet, StreamInfo, Tags,
};

use crate::xiph::parse_comments;
use crate::{DemuxError, Demuxer, Result};

const FMT: &str = "FLAC";
/// Bytes read from the file at a time.
const CHUNK: usize = 64 * 1024;
/// No legal frame is this large (65535 samples × 8 channels × 32 bits is
/// about 2 MiB); a longer run without a frame boundary is corrupt data.
const MAX_FRAME: usize = 4 * 1024 * 1024;
/// Bisection stops when the window is this small and scans linearly.
const BISECT_WINDOW: u64 = 64 * 1024;

/// The STREAMINFO fields the demuxer uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StreamInfoBlock {
    pub(crate) min_block_size: u16,
    pub(crate) max_block_size: u16,
    pub(crate) sample_rate: u32,
    pub(crate) channels: u8,
    pub(crate) bits_per_sample: u8,
    /// Total samples per channel; 0 when unknown.
    pub(crate) total_samples: u64,
}

impl StreamInfoBlock {
    /// Parses the 34-byte STREAMINFO body.
    pub(crate) fn parse(body: &[u8]) -> Result<Self> {
        let b = body
            .get(..34)
            .ok_or_else(|| DemuxError::invalid(FMT, "STREAMINFO shorter than 34 bytes"))?;
        let packed = u64::from_be_bytes([b[10], b[11], b[12], b[13], b[14], b[15], b[16], b[17]]);
        let info = Self {
            min_block_size: u16::from_be_bytes([b[0], b[1]]),
            max_block_size: u16::from_be_bytes([b[2], b[3]]),
            // 20 bits rate, 3 bits channels − 1, 5 bits bits/sample − 1,
            // 36 bits total samples.
            sample_rate: (packed >> 44) as u32,
            channels: ((packed >> 41) & 0x7) as u8 + 1,
            bits_per_sample: ((packed >> 36) & 0x1F) as u8 + 1,
            total_samples: packed & 0xF_FFFF_FFFF,
        };
        if info.sample_rate == 0 {
            return Err(DemuxError::invalid(FMT, "zero sample rate"));
        }
        Ok(info)
    }

    pub(crate) fn audio_params(&self) -> AudioParams {
        AudioParams {
            sample_rate: self.sample_rate,
            channels: u16::from(self.channels),
            bits_per_sample: Some(u16::from(self.bits_per_sample)),
        }
    }

    /// A fixed-blocksize stream numbers frames instead of samples.
    fn fixed_block_size(&self) -> u64 {
        u64::from(self.max_block_size)
    }
}

/// A parsed frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameHeader {
    /// Sample number of the first sample (variable blocking) or frame
    /// number (fixed blocking).
    pub(crate) number: u64,
    pub(crate) variable: bool,
    pub(crate) block_size: u32,
    pub(crate) sample_rate: Option<u32>,
    pub(crate) channels: u8,
    pub(crate) bits_per_sample: Option<u8>,
}

impl FrameHeader {
    /// Parses a frame header at the start of `data` and checks its CRC-8.
    /// `None` if it is not a valid header or `data` is too short to tell.
    pub(crate) fn parse(data: &[u8]) -> Option<Self> {
        let [s0, s1, b2, b3, rest @ ..] = data else {
            return None;
        };
        // 14-bit sync, a reserved 0 bit, the blocking-strategy bit.
        if *s0 != 0xFF || s1 & 0xFE != 0xF8 {
            return None;
        }
        let variable = s1 & 1 == 1;
        let (bs_code, sr_code) = (b2 >> 4, b2 & 0xF);
        let (ch_code, ss_code) = (b3 >> 4, (b3 >> 1) & 0x7);
        if bs_code == 0 || sr_code == 15 || ch_code > 10 || ss_code == 3 || b3 & 1 != 0 {
            return None;
        }
        let (number, n) = coded_number(rest)?;
        let mut at = 4 + n;
        let mut extra = |bytes: usize| -> Option<u32> {
            let v = data
                .get(at..at + bytes)?
                .iter()
                .fold(0u32, |a, &b| (a << 8) | u32::from(b));
            at += bytes;
            Some(v)
        };
        let block_size = match bs_code {
            1 => 192,
            2..=5 => 576 << (bs_code - 2),
            6 => extra(1)? + 1,
            7 => extra(2)? + 1,
            _ => 256 << (bs_code - 8),
        };
        let sample_rate = match sr_code {
            0 => None,
            1 => Some(88_200),
            2 => Some(176_400),
            3 => Some(192_000),
            4 => Some(8_000),
            5 => Some(16_000),
            6 => Some(22_050),
            7 => Some(24_000),
            8 => Some(32_000),
            9 => Some(44_100),
            10 => Some(48_000),
            11 => Some(96_000),
            12 => Some(extra(1)? * 1000),
            13 => Some(extra(2)?),
            _ => Some(extra(2)? * 10),
        };
        let crc = *data.get(at)?;
        if crc8(&data[..at]) != crc {
            return None;
        }
        Some(Self {
            number,
            variable,
            block_size,
            sample_rate,
            channels: if ch_code < 8 { ch_code + 1 } else { 2 },
            bits_per_sample: match ss_code {
                0 => None,
                1 => Some(8),
                2 => Some(12),
                4 => Some(16),
                5 => Some(20),
                6 => Some(24),
                _ => Some(32),
            },
        })
    }

    /// Whether the header agrees with the stream (rules out most false
    /// syncs inside audio data).
    fn matches(&self, info: &StreamInfoBlock) -> bool {
        self.channels == info.channels
            && self.sample_rate.is_none_or(|r| r == info.sample_rate)
            && self
                .bits_per_sample
                .is_none_or(|b| b == info.bits_per_sample)
            && (info.max_block_size == 0 || self.block_size <= u32::from(info.max_block_size))
    }

    /// The position of the frame's first sample.
    pub(crate) fn first_sample(&self, info: &StreamInfoBlock) -> u64 {
        if self.variable {
            self.number
        } else {
            self.number * info.fixed_block_size()
        }
    }
}

/// The UTF-8-style coded frame/sample number (up to 36 bits in 7 bytes).
fn coded_number(data: &[u8]) -> Option<(u64, usize)> {
    let (&first, rest) = data.split_first()?;
    let len = first.leading_ones() as usize;
    match len {
        0 => return Some((u64::from(first), 1)),
        1 | 8 => return None,
        _ => {}
    }
    let mut v = u64::from(first & (0x7F >> len));
    for &b in rest.get(..len - 1)? {
        if b & 0xC0 != 0x80 {
            return None;
        }
        v = (v << 6) | u64::from(b & 0x3F);
    }
    Some((v, len))
}

/// CRC-8, polynomial 0x07, initial value 0.
fn crc8(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |mut crc, &b| {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
        crc
    })
}

/// CRC-16 step, polynomial 0x8005, initial value 0. Over a whole frame
/// (including its stored CRC) the result is 0.
fn crc16_update(mut crc: u16, b: u8) -> u16 {
    crc ^= u16::from(b) << 8;
    for _ in 0..8 {
        crc = if crc & 0x8000 != 0 {
            (crc << 1) ^ 0x8005
        } else {
            crc << 1
        };
    }
    crc
}

pub(crate) struct FlacDemuxer {
    source: Box<dyn MediaSource>,
    streams: Vec<StreamInfo>,
    tags: Tags,
    info: StreamInfoBlock,
    /// File offset of the first frame.
    first_frame: u64,
    file_len: Option<u64>,
    /// Bytes read ahead; `buf[0]` is at file offset `buf_start`.
    buf: Vec<u8>,
    buf_start: u64,
    eof: bool,
    /// (sample, offset from `first_frame`) from SEEKTABLE.
    seek_points: Vec<(u64, u64)>,
}

impl std::fmt::Debug for FlacDemuxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlacDemuxer")
            .field("info", &self.info)
            .field("first_frame", &self.first_frame)
            .finish_non_exhaustive()
    }
}

impl FlacDemuxer {
    /// Opens a FLAC file whose `fLaC` marker is at `start` (after an ID3v2
    /// tag, if the file has one).
    pub(crate) fn open(mut source: Box<dyn MediaSource>, start: u64) -> Result<Self> {
        let file_len = source.byte_len();
        source.seek(SeekFrom::Start(start))?;
        if &source.read_byte_array::<4>()? != b"fLaC" {
            return Err(DemuxError::invalid(FMT, "missing fLaC marker"));
        }
        let mut info = None;
        let mut streaminfo_raw = Vec::new();
        let mut tags = Tags::new();
        let mut seek_points = Vec::new();
        loop {
            let header = source.read_u32_be()?;
            let (last, kind, len) = (header >> 31 == 1, (header >> 24) & 0x7F, header & 0xFF_FFFF);
            match kind {
                0 => {
                    let body = source.read_vec(u64::from(len))?;
                    info = Some(StreamInfoBlock::parse(&body)?);
                    // Decoders take `fLaC` + the STREAMINFO block, as in
                    // Matroska's CodecPrivate.
                    streaminfo_raw = b"fLaC".to_vec();
                    streaminfo_raw.push(0x80);
                    streaminfo_raw.extend(&len.to_be_bytes()[1..]);
                    streaminfo_raw.extend(&body);
                }
                3 => {
                    let body = source.read_vec(u64::from(len))?;
                    seek_points = body
                        .as_chunks::<18>()
                        .0
                        .iter()
                        .map(|p| {
                            // Sample number, byte offset, frame samples.
                            let n = |r: &[u8]| r.iter().fold(0u64, |a, &b| (a << 8) | u64::from(b));
                            (n(&p[..8]), n(&p[8..16]))
                        })
                        .filter(|&(sample, _)| sample != u64::MAX)
                        .collect();
                }
                4 => {
                    let body = source.read_vec(u64::from(len))?;
                    parse_comments(&body, &mut tags);
                }
                6 => {
                    let body = source.read_vec(u64::from(len))?;
                    if let Some(p) = crate::xiph::parse_picture(&body) {
                        tags.push_picture(p);
                    }
                }
                127 => return Err(DemuxError::invalid(FMT, "reserved metadata block type")),
                _ => source.skip(u64::from(len))?,
            }
            if last {
                break;
            }
        }
        let info = info.ok_or_else(|| DemuxError::invalid(FMT, "no STREAMINFO block"))?;
        let first_frame = source.position()?;

        let time_base = Rational::per_second(u64::from(info.sample_rate))
            .ok_or_else(|| DemuxError::invalid(FMT, "zero sample rate"))?;
        let mut codec = CodecParameters::new(CodecId::Flac);
        codec.params = MediaParams::Audio(info.audio_params());
        codec.extra_data = Some(streaminfo_raw.into());
        let mut stream = StreamInfo::new(0, codec, time_base);
        stream.start_time = Some(0);
        stream.is_default = true;
        stream.duration = (info.total_samples > 0)
            .then(|| i64::try_from(info.total_samples).ok())
            .flatten();
        if let (Some(len), Some(d)) = (file_len, stream.duration_as())
            && !d.is_zero()
        {
            stream.codec.bit_rate =
                Some((len.saturating_sub(first_frame) as f64 * 8.0 / d.as_secs_f64()) as u64);
        }

        Ok(Self {
            source,
            streams: vec![stream],
            tags,
            info,
            first_frame,
            file_len,
            buf: Vec::new(),
            buf_start: first_frame,
            eof: false,
            seek_points,
        })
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

    /// A valid frame header at `buf[i]`, reading more if needed.
    fn header_at(&mut self, i: usize) -> Result<Option<FrameHeader>> {
        // The longest header is 16 bytes.
        while self.buf.len() < i + 16 && self.fill()? {}
        Ok(self
            .buf
            .get(i..)
            .and_then(FrameHeader::parse)
            .filter(|h| h.matches(&self.info)))
    }

    /// Drops bytes before the first valid frame header in the buffer
    /// (junk after a seek, or a trailing ID3v1 tag). `None` at end.
    fn sync(&mut self) -> Result<Option<FrameHeader>> {
        let mut i = 0;
        loop {
            if i + 1 >= self.buf.len() && !self.fill()? {
                self.consume(self.buf.len());
                return Ok(None);
            }
            if self.buf[i] == 0xFF
                && let Some(h) = self.header_at(i)?
            {
                self.consume(i);
                return Ok(Some(h));
            }
            i += 1;
            if i > MAX_FRAME {
                return Err(DemuxError::invalid(FMT, "no frame header found"));
            }
        }
    }

    fn consume(&mut self, n: usize) {
        self.buf.drain(..n);
        self.buf_start += n as u64;
    }

    /// The next frame: (header, file offset, bytes).
    fn next_frame(&mut self) -> Result<Option<(FrameHeader, u64, Vec<u8>)>> {
        let Some(header) = self.sync()? else {
            return Ok(None);
        };
        // Scan for the next frame header where the CRC-16 of everything
        // before it is zero (the footer of this frame checks out).
        let mut crc = 0u16;
        let mut i = 0;
        let end = loop {
            if i >= self.buf.len() && !self.fill()? {
                // The last frame runs to the end of the file.
                break self.buf.len();
            }
            if i >= 2
                && crc == 0
                && self.buf[i] == 0xFF
                && self.buf.get(i + 1).is_none_or(|b| b & 0xFE == 0xF8)
                && self.header_at(i)?.is_some()
            {
                break i;
            }
            crc = crc16_update(crc, self.buf[i]);
            i += 1;
            if i > MAX_FRAME {
                return Err(DemuxError::invalid(FMT, "frame larger than 4 MiB"));
            }
        };
        let pos = self.buf_start;
        let data = self.buf[..end].to_vec();
        self.consume(end);
        Ok(Some((header, pos, data)))
    }

    /// The first valid frame header at or after `pos`: (offset, first sample).
    fn probe(&mut self, pos: u64) -> Result<Option<(u64, u64)>> {
        self.reposition(pos)?;
        Ok(self
            .sync()?
            .map(|h| (self.buf_start, h.first_sample(&self.info))))
    }

    fn reposition(&mut self, pos: u64) -> Result<()> {
        self.source.seek(SeekFrom::Start(pos))?;
        self.buf.clear();
        self.buf_start = pos;
        self.eof = false;
        Ok(())
    }
}

impl Demuxer for FlacDemuxer {
    fn format(&self) -> ContainerFormat {
        ContainerFormat::Flac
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
        let Some((header, pos, data)) = self.next_frame()? else {
            return Ok(None);
        };
        let pts = i64::try_from(header.first_sample(&self.info)).ok();
        Ok(Some(Packet {
            stream_index: 0,
            pts,
            dts: pts,
            duration: Some(i64::from(header.block_size)),
            time_base: self.streams[0].time_base,
            is_keyframe: true,
            byte_pos: Some(pos),
            discard_padding: Duration::ZERO,
            data,
        }))
    }

    /// Lands on the frame that contains `target`: every FLAC frame decodes
    /// on its own, so no pre-roll is needed.
    fn seek(&mut self, target: Duration) -> Result<()> {
        let sample =
            u64::try_from(self.streams[0].time_base.duration_to_ticks(target)).unwrap_or(0);
        if self.info.total_samples > 0 && sample >= self.info.total_samples {
            let end = self.file_len.unwrap_or(u64::MAX);
            self.reposition(end)?;
            self.eof = true;
            return Ok(());
        }
        // Narrow the byte window with the seek table, then bisect on the
        // sample numbers in frame headers.
        let mut lo = self.first_frame;
        let mut hi = self.file_len.unwrap_or(lo);
        for &(s, off) in &self.seek_points {
            let at = self.first_frame.saturating_add(off);
            if s <= sample {
                lo = lo.max(at);
            } else {
                hi = hi.min(at);
                break;
            }
        }
        while hi > lo + BISECT_WINDOW {
            let mid = lo + (hi - lo) / 2;
            match self.probe(mid)? {
                Some((pos, s)) if pos < hi && s <= sample => lo = pos,
                _ => hi = mid,
            }
        }
        // Walk forward to the frame that contains the target.
        self.reposition(lo)?;
        loop {
            let Some(h) = self.sync()? else {
                return Ok(());
            };
            let first = h.first_sample(&self.info);
            if first + u64::from(h.block_size) > sample {
                return Ok(());
            }
            let pos = self.buf_start;
            if self.next_frame()?.is_none() {
                return Ok(());
            }
            debug_assert!(self.buf_start > pos);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coded_numbers() {
        assert_eq!(coded_number(&[0x05]), Some((5, 1)));
        assert_eq!(coded_number(&[0xC2, 0x80]), Some((128, 2)));
        assert_eq!(coded_number(&[0xE0, 0xA0, 0x80]), Some((0x800, 3)));
        assert_eq!(
            coded_number(&[0xFE, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF]),
            Some((0xF_FFFF_FFFF, 7))
        );
        assert_eq!(coded_number(&[0x80]), None);
        assert_eq!(coded_number(&[0xC2, 0x40]), None);
        assert_eq!(coded_number(&[0xE0, 0x80]), None);
    }

    #[test]
    fn crc_check_values() {
        // The standard check values for "123456789".
        assert_eq!(crc8(b"123456789"), 0xF4);
        assert_eq!(
            b"123456789".iter().fold(0, |c, &b| crc16_update(c, b)),
            0xFEE8
        );
    }

    #[test]
    fn frame_header_round_trip() {
        // Fixed blocking, block size code 12 (4096), 44.1 kHz, stereo
        // independent, 16-bit, frame 3.
        let mut h = vec![0xFF, 0xF8, 0xC9, 0x18, 0x03];
        h.push(crc8(&h));
        let Some(p) = FrameHeader::parse(&h) else {
            panic!("valid header rejected");
        };
        assert_eq!(
            (
                p.number,
                p.variable,
                p.block_size,
                p.sample_rate,
                p.channels
            ),
            (3, false, 4096, Some(44_100), 2)
        );
        assert_eq!(p.bits_per_sample, Some(16));
        let mut bad = h.clone();
        bad[5] ^= 1;
        assert!(FrameHeader::parse(&bad).is_none());
        assert!(FrameHeader::parse(&h[..5]).is_none());
    }
}
