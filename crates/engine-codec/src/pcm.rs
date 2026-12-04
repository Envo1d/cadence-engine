//! Uncompressed PCM: conversion of every [`PcmEncoding`] to `f32`.

use std::collections::VecDeque;

use engine_audio::AudioFrame;
use engine_media::{CodecId, Packet, PcmEncoding, StreamInfo};

use crate::{
    AudioDecoder, BackendKind, DecodeError, DecoderBackend, DecoderOptions, Result, SampleClock,
};

/// Backend for all PCM layouts. Pure Rust, always available.
#[derive(Debug, Clone, Copy, Default)]
pub struct PcmBackend;

impl DecoderBackend for PcmBackend {
    fn name(&self) -> &'static str {
        "pcm"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        matches!(codec, CodecId::Pcm(_))
    }
    fn open_audio(&self, stream: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn AudioDecoder>> {
        let CodecId::Pcm(encoding) = stream.codec.codec else {
            return Err(DecodeError::Unsupported("not PCM".into()));
        };
        let a = stream.codec.audio().ok_or_else(|| {
            DecodeError::InvalidData("PCM stream without audio parameters".into())
        })?;
        if a.channels == 0 || a.sample_rate == 0 {
            return Err(DecodeError::InvalidData(
                "zero channels or sample rate".into(),
            ));
        }
        Ok(Box::new(PcmDecoder {
            encoding,
            sample_rate: a.sample_rate,
            channels: a.channels,
            clock: SampleClock::default(),
            out: VecDeque::new(),
        }))
    }
}

#[derive(Debug)]
struct PcmDecoder {
    encoding: PcmEncoding,
    sample_rate: u32,
    channels: u16,
    clock: SampleClock,
    out: VecDeque<AudioFrame>,
}

impl AudioDecoder for PcmDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        let bytes_per_frame =
            usize::from(self.encoding.bits_per_sample() / 8) * usize::from(self.channels);
        // Ignore a trailing partial sample frame instead of rejecting the packet.
        let usable = packet.data.len() - packet.data.len() % bytes_per_frame;
        let mut samples =
            Vec::with_capacity(usable / (bytes_per_frame / usize::from(self.channels)));
        convert(self.encoding, &packet.data[..usable], &mut samples);
        // PCM packets carry exact timestamps; re-anchor on each one.
        self.clock.reset();
        self.clock.observe(
            packet.pts.or(packet.dts),
            packet.time_base,
            self.sample_rate,
        );
        let frames = samples.len() / usize::from(self.channels);
        self.out.push_back(AudioFrame {
            pts: self.clock.stamp(frames),
            sample_rate: self.sample_rate,
            channels: self.channels,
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
        self.out.clear();
        self.clock.reset();
    }
}

/// Appends `bytes` decoded as `encoding` to `out`, one `f32` per sample.
///
/// Integer formats are scaled so that full scale maps to `[-1.0, 1.0)`
/// (dividing by 2^(bits-1)), the same convention FFmpeg uses.
pub fn convert(encoding: PcmEncoding, bytes: &[u8], out: &mut Vec<f32>) {
    use PcmEncoding as E;
    match encoding {
        E::U8 => out.extend(bytes.iter().map(|&b| (f32::from(b) - 128.0) / 128.0)),
        E::S16Le => out.extend(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) / 32_768.0),
        ),
        E::S16Be => out.extend(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| f32::from(i16::from_be_bytes([c[0], c[1]])) / 32_768.0),
        ),
        E::S24Le => out.extend(
            bytes
                .as_chunks::<3>()
                .0
                .iter()
                .map(|c| (i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8) as f32 / 8_388_608.0),
        ),
        E::S24Be => out.extend(
            bytes
                .as_chunks::<3>()
                .0
                .iter()
                .map(|c| (i32::from_be_bytes([c[0], c[1], c[2], 0]) >> 8) as f32 / 8_388_608.0),
        ),
        E::S32Le => out.extend(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0),
        ),
        E::S32Be => out.extend(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0),
        ),
        E::F32Le => out.extend(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])),
        ),
        E::F32Be => out.extend(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_be_bytes([c[0], c[1], c[2], c[3]])),
        ),
        E::F64Le => out.extend(bytes.as_chunks::<8>().0.iter().map(|c| {
            let mut a = [0u8; 8];
            a.copy_from_slice(c);
            f64::from_le_bytes(a) as f32
        })),
        E::F64Be => out.extend(bytes.as_chunks::<8>().0.iter().map(|c| {
            let mut a = [0u8; 8];
            a.copy_from_slice(c);
            f64::from_be_bytes(a) as f32
        })),
        E::ALaw => out.extend(bytes.iter().map(|&b| f32::from(alaw_to_i16(b)) / 32_768.0)),
        E::MuLaw => out.extend(bytes.iter().map(|&b| f32::from(mulaw_to_i16(b)) / 32_768.0)),
    }
}

/// G.711 A-law expansion (ITU-T G.711, as in the reference `alaw2linear`).
fn alaw_to_i16(a: u8) -> i16 {
    let a = a ^ 0x55;
    let mut t = i16::from(a & 0x0F) << 4;
    let seg = (a & 0x70) >> 4;
    match seg {
        0 => t += 8,
        1 => t += 0x108,
        _ => {
            t += 0x108;
            t <<= seg - 1;
        }
    }
    if a & 0x80 != 0 { t } else { -t }
}

/// G.711 µ-law expansion (reference `ulaw2linear`).
fn mulaw_to_i16(u: u8) -> i16 {
    let u = !u;
    let mut t = ((i16::from(u & 0x0F)) << 3) + 0x84;
    t <<= (u & 0x70) >> 4;
    if u & 0x80 != 0 { 0x84 - t } else { t - 0x84 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conv(e: PcmEncoding, b: &[u8]) -> Vec<f32> {
        let mut v = Vec::new();
        convert(e, b, &mut v);
        v
    }

    #[test]
    fn integer_scaling() {
        assert_eq!(
            conv(PcmEncoding::U8, &[0, 128, 255]),
            vec![-1.0, 0.0, 127.0 / 128.0]
        );
        assert_eq!(
            conv(PcmEncoding::S16Le, &[0x00, 0x80, 0xFF, 0x7F]),
            vec![-1.0, 32767.0 / 32768.0]
        );
        assert_eq!(conv(PcmEncoding::S16Be, &[0x80, 0x00]), vec![-1.0]);
        assert_eq!(conv(PcmEncoding::S24Le, &[0x00, 0x00, 0x80]), vec![-1.0]);
        assert_eq!(conv(PcmEncoding::S24Be, &[0x40, 0x00, 0x00]), vec![0.5]);
        assert_eq!(conv(PcmEncoding::S32Le, &[0, 0, 0, 0x80]), vec![-1.0]);
    }

    #[test]
    fn float_passthrough() {
        assert_eq!(conv(PcmEncoding::F32Le, &0.25f32.to_le_bytes()), vec![0.25]);
        assert_eq!(
            conv(PcmEncoding::F64Be, &(-0.5f64).to_be_bytes()),
            vec![-0.5]
        );
    }

    #[test]
    fn g711_reference_values() {
        // Values from the ITU-T G.191 reference implementation.
        assert_eq!(alaw_to_i16(0xD5), 8);
        assert_eq!(alaw_to_i16(0x55), -8);
        assert_eq!(alaw_to_i16(0xAA), 32256);
        assert_eq!(mulaw_to_i16(0xFF), 0);
        assert_eq!(mulaw_to_i16(0x80), 32124);
        assert_eq!(mulaw_to_i16(0x00), -32124);
    }
}
