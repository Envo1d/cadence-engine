//! FLAC decoding through the pure-Rust `claxon` crate, one frame per packet
//! (containers split FLAC streams at frame boundaries).
//!
//! The stream parameters come from the STREAMINFO block in the extra data:
//! Matroska's CodecPrivate (`fLaC` followed by metadata blocks) or MP4's
//! `dfLa` (metadata blocks only). FLAC's channel order is already the WAVE
//! order the engine uses.

use std::collections::VecDeque;
use std::io::Cursor;

use claxon::frame::FrameReader;
use engine_audio::AudioFrame;
use engine_media::{CodecId, Packet, StreamInfo};

use crate::{
    AudioDecoder, BackendKind, DecodeError, DecoderBackend, DecoderOptions, Result, SampleClock,
};

#[derive(Debug, Clone, Copy, Default)]
pub struct FlacBackend;

impl DecoderBackend for FlacBackend {
    fn name(&self) -> &'static str {
        "claxon"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::Flac
    }
    fn open_audio(&self, stream: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn AudioDecoder>> {
        let info = stream
            .codec
            .extra_data
            .as_deref()
            .ok_or_else(|| DecodeError::InvalidData("FLAC without STREAMINFO".into()))
            .and_then(StreamInfoBlock::parse)?;
        if !(1..=32).contains(&info.bits_per_sample) {
            return Err(DecodeError::Unsupported(format!(
                "FLAC with {} bits per sample",
                info.bits_per_sample
            )));
        }
        Ok(Box::new(FlacStreamDecoder {
            info,
            scale: 1.0 / (1u64 << (info.bits_per_sample - 1)) as f32,
            buffer: Vec::new(),
            clock: SampleClock::default(),
            out: VecDeque::new(),
        }))
    }
}

/// The fields of STREAMINFO the decoder needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StreamInfoBlock {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) bits_per_sample: u32,
}

impl StreamInfoBlock {
    /// Parses STREAMINFO from `fLaC` + metadata blocks, or metadata blocks
    /// alone. STREAMINFO is always the first block.
    pub(crate) fn parse(data: &[u8]) -> Result<Self> {
        let bad = || DecodeError::InvalidData("malformed FLAC STREAMINFO".into());
        let data = data.strip_prefix(b"fLaC").unwrap_or(data);
        // Block header: last-block flag and 7-bit type, 24-bit length.
        let (&kind, rest) = data.split_first().ok_or_else(bad)?;
        let body = rest.get(3..3 + 34).ok_or_else(bad)?;
        if kind & 0x7F != 0 {
            return Err(bad());
        }
        // After min/max block size (2 + 2) and min/max frame size (3 + 3):
        // 20 bits sample rate, 3 bits channels - 1, 5 bits bits/sample - 1.
        let packed = u32::from_be_bytes([body[10], body[11], body[12], body[13]]);
        let sample_rate = packed >> 12;
        let channels = ((packed >> 9) & 0x7) as u16 + 1;
        let bits_per_sample = ((packed >> 4) & 0x1F) + 1;
        if sample_rate == 0 {
            return Err(bad());
        }
        Ok(Self {
            sample_rate,
            channels,
            bits_per_sample,
        })
    }
}

struct FlacStreamDecoder {
    info: StreamInfoBlock,
    /// 1 / 2^(bits - 1): integer samples to [-1, 1).
    scale: f32,
    /// Sample buffer reused between frames.
    buffer: Vec<i32>,
    clock: SampleClock,
    out: VecDeque<AudioFrame>,
}

impl std::fmt::Debug for FlacStreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlacStreamDecoder")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl AudioDecoder for FlacStreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let mut reader = FrameReader::new(Cursor::new(&packet.data[..]));
        let block = match reader.read_next_or_eof(std::mem::take(&mut self.buffer)) {
            Ok(Some(block)) => block,
            Ok(None) => return Ok(()),
            Err(claxon::Error::Unsupported(m)) => {
                return Err(DecodeError::Unsupported(format!("FLAC: {m}")));
            }
            Err(e) => return Err(DecodeError::InvalidData(format!("FLAC: {e}"))),
        };
        let channels = block.channels();
        if channels != u32::from(self.info.channels) {
            let found = channels;
            self.buffer = block.into_buffer();
            return Err(DecodeError::InvalidData(format!(
                "FLAC frame with {found} channels in a {}-channel stream",
                self.info.channels
            )));
        }
        let frames = block.duration() as usize;
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for i in 0..block.duration() {
            for ch in 0..channels {
                samples.push(block.sample(ch, i) as f32 * self.scale);
            }
        }
        self.buffer = block.into_buffer();
        self.clock
            .observe(packet.pts, packet.time_base, self.info.sample_rate);
        self.out.push_back(AudioFrame {
            pts: self.clock.stamp(frames),
            sample_rate: self.info.sample_rate,
            channels: self.info.channels,
            samples,
        });
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<AudioFrame>> {
        Ok(self.out.pop_front())
    }

    fn send_eof(&mut self) -> Result<()> {
        Ok(())
    }

    fn flush(&mut self) {
        self.clock.reset();
        self.out.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streaminfo(rate: u32, channels: u32, bits: u32) -> Vec<u8> {
        let mut body = vec![0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0];
        let packed = (rate << 12) | ((channels - 1) << 9) | ((bits - 1) << 4);
        body.extend(packed.to_be_bytes());
        body.resize(34, 0);
        let mut block = vec![0x80, 0, 0, 34];
        block.extend(body);
        block
    }

    #[test]
    fn streaminfo_with_and_without_magic() {
        let blocks = streaminfo(96_000, 6, 24);
        let want = StreamInfoBlock {
            sample_rate: 96_000,
            channels: 6,
            bits_per_sample: 24,
        };
        assert_eq!(StreamInfoBlock::parse(&blocks).ok(), Some(want));
        let mut matroska = b"fLaC".to_vec();
        matroska.extend(&blocks);
        assert_eq!(StreamInfoBlock::parse(&matroska).ok(), Some(want));
        assert!(StreamInfoBlock::parse(&blocks[..20]).is_err());
        assert!(StreamInfoBlock::parse(&streaminfo(0, 2, 16)).is_err());
    }
}
