//! Opus decoding through the pure-Rust `opus-rs` crate, a port of libopus
//! (its output matches libopus to float rounding).
//!
//! The stream header comes from the extra data: an Ogg-style `OpusHead`
//! (Matroska's CodecPrivate, and the Ogg demuxer) or an MP4 `dOps` box,
//! which holds the same fields big-endian. Output is always 48 kHz.
//!
//! Pre-skip is not applied here: containers already shift timestamps by it
//! (Matroska `CodecDelay`, the MP4 edit list, the Ogg granule position), so
//! the first `pre_skip` samples get negative timestamps and the pipeline
//! drops them like any other audio before the start. Padding at the end is
//! trimmed through [`Packet::discard_padding`].

use std::collections::VecDeque;

use engine_audio::AudioFrame;
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use opus_rs::OpusDecoder;
use opus_rs::multistream::{ChannelMappingTable, MultistreamDecoder};

use crate::vorbis::wave_order;
use crate::{
    AudioDecoder, BackendKind, DecodeError, DecoderBackend, DecoderOptions, Result, SampleClock,
};

/// Opus always decodes at 48 kHz here (the codec's native rate).
const RATE: u32 = 48_000;
/// The longest Opus packet: 120 ms.
const MAX_FRAMES: usize = 5_760;

#[derive(Debug, Clone, Copy, Default)]
pub struct OpusBackend;

impl DecoderBackend for OpusBackend {
    fn name(&self) -> &'static str {
        "opus-rs"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::Opus
    }
    fn open_audio(&self, stream: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn AudioDecoder>> {
        let extra = stream
            .codec
            .extra_data
            .as_deref()
            .ok_or_else(|| DecodeError::InvalidData("Opus without a header".into()))?;
        let head = OpusHead::parse(extra)?;
        let channels = usize::from(head.channels);
        let table = match &head.mapping {
            None => None,
            Some(m) => {
                // Mapping family 1 lists channels in Vorbis order; reorder
                // the table itself so the decoder writes WAVE order. Family
                // 255 channels have no defined meaning and are kept as they
                // are (the mixer treats them like any unknown layout).
                let mapping = if m.family == 1 {
                    let order = wave_order(head.channels).ok_or_else(|| {
                        DecodeError::Unsupported(format!("Opus with {} channels", head.channels))
                    })?;
                    order.iter().map(|&i| m.table[i]).collect()
                } else {
                    m.table.clone()
                };
                Some(ChannelMappingTable {
                    channels: head.channels,
                    stream_count: m.streams,
                    coupled_count: m.coupled,
                    mapping,
                })
            }
        };
        let inner = Inner::new(channels, table.as_ref())?;
        Ok(Box::new(OpusStreamDecoder {
            inner,
            table,
            channels: head.channels,
            gain: head.linear_gain(),
            pre_skip: i64::from(head.pre_skip),
            buffer: vec![0.0; MAX_FRAMES * channels],
            clock: SampleClock::default(),
            out: VecDeque::new(),
        }))
    }
}

enum Inner {
    Single(Box<OpusDecoder>),
    Multi(Box<MultistreamDecoder>),
}

impl Inner {
    fn new(channels: usize, table: Option<&ChannelMappingTable>) -> Result<Self> {
        let rate = RATE as i32;
        match table {
            None => OpusDecoder::new(rate, channels).map(|d| Self::Single(Box::new(d))),
            Some(t) => MultistreamDecoder::new(rate, t.clone()).map(|d| Self::Multi(Box::new(d))),
        }
        .map_err(opus_error)
    }
}

struct OpusStreamDecoder {
    inner: Inner,
    /// The multistream layout, kept to rebuild the decoder on `flush`.
    table: Option<ChannelMappingTable>,
    channels: u8,
    /// Output gain from the header, as a factor (1.0 for almost all files).
    gain: f32,
    pre_skip: i64,
    buffer: Vec<f32>,
    clock: SampleClock,
    out: VecDeque<AudioFrame>,
}

impl std::fmt::Debug for OpusStreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusStreamDecoder")
            .field("channels", &self.channels)
            .field("gain", &self.gain)
            .finish_non_exhaustive()
    }
}

impl AudioDecoder for OpusStreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        // An empty packet would ask the decoder for loss concealment; a
        // container never means that.
        if packet.data.is_empty() {
            return Ok(());
        }
        let frames = match &mut self.inner {
            Inner::Single(d) => d.decode(&packet.data, MAX_FRAMES, &mut self.buffer),
            Inner::Multi(d) => d.decode(&packet.data, MAX_FRAMES, &mut self.buffer),
        }
        .map_err(opus_error)?;
        let padding = (packet.discard_padding.as_secs_f64() * f64::from(RATE)).round() as usize;
        let kept = frames.saturating_sub(padding);
        if kept == 0 {
            return Ok(());
        }
        if !self.clock.is_anchored()
            && let (Some(pts), Some(tb)) = (packet.pts, Rational::per_second(u64::from(RATE)))
        {
            let mut start = engine_core::rescale(pts, packet.time_base, tb);
            // The stream's first packet starts at -pre_skip by definition;
            // Matroska rounds that to 1 ms (-7 ms for 312 samples).
            if (start + self.pre_skip).abs() <= i64::from(RATE / 1000) {
                start = -self.pre_skip;
            }
            self.clock.anchor(start);
        }
        let mut samples = self.buffer[..kept * usize::from(self.channels)].to_vec();
        if self.gain != 1.0 {
            samples.iter_mut().for_each(|s| *s *= self.gain);
        }
        self.out.push_back(AudioFrame {
            pts: self.clock.stamp(kept),
            sample_rate: RATE,
            channels: u16::from(self.channels),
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
        // The decoders have no reset; a new one is cheap and the layout
        // was valid when the stream was opened.
        if let Ok(inner) = Inner::new(usize::from(self.channels), self.table.as_ref()) {
            self.inner = inner;
        }
        self.clock.reset();
        self.out.clear();
    }
}

fn opus_error(e: &'static str) -> DecodeError {
    DecodeError::InvalidData(format!("Opus: {e}"))
}

/// The Opus identification header (RFC 7845 §5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
struct OpusHead {
    channels: u8,
    /// Samples (at 48 kHz) of decoder warm-up at the start of the stream.
    pre_skip: u16,
    /// Output gain in Q7.8 dB.
    gain_q8: i16,
    /// `None` for mapping family 0 (mono or stereo, one stream).
    mapping: Option<ChannelMapping>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChannelMapping {
    /// 1 (Vorbis channel order) or 255 (unidentified channels).
    family: u8,
    streams: u8,
    coupled: u8,
    table: Vec<u8>,
}

impl OpusHead {
    /// Parses an `OpusHead` packet (little-endian) or an MP4 `dOps` box
    /// payload (big-endian, no magic).
    fn parse(data: &[u8]) -> Result<Self> {
        let bad = |what: &str| DecodeError::InvalidData(format!("Opus header: {what}"));
        let (body, le) = match data.strip_prefix(b"OpusHead") {
            Some(rest) => (rest, true),
            None => (data, false),
        };
        // version, channels, pre-skip, input rate, gain, family
        let [
            version,
            channels,
            s0,
            s1,
            _,
            _,
            _,
            _,
            g0,
            g1,
            family,
            rest @ ..,
        ] = body
        else {
            return Err(bad("too short"));
        };
        // Major version 0; minor versions are compatible (RFC 7845 §5.1).
        // dOps uses version 0 only.
        if version >> 4 != 0 || (!le && *version != 0) {
            return Err(DecodeError::Unsupported(format!(
                "Opus header version {version}"
            )));
        }
        let u16_of = |a: u8, b: u8| if le { [a, b] } else { [b, a] };
        if *channels == 0 {
            return Err(bad("zero channels"));
        }
        let mapping = match family {
            0 if *channels <= 2 => None,
            0 => return Err(bad("family 0 with more than 2 channels")),
            // Family 2 and 3 (ambisonics) would need a renderer to speakers.
            1 | 255 => {
                let [streams, coupled, table @ ..] = rest else {
                    return Err(bad("truncated channel mapping"));
                };
                let table = table
                    .get(..usize::from(*channels))
                    .ok_or_else(|| bad("truncated channel mapping"))?
                    .to_vec();
                Some(ChannelMapping {
                    family: *family,
                    streams: *streams,
                    coupled: *coupled,
                    table,
                })
            }
            f => {
                return Err(DecodeError::Unsupported(format!(
                    "Opus channel mapping family {f}"
                )));
            }
        };
        Ok(Self {
            channels: *channels,
            pre_skip: u16::from_le_bytes(u16_of(*s0, *s1)),
            gain_q8: i16::from_le_bytes(u16_of(*g0, *g1)),
            mapping,
        })
    }

    fn linear_gain(&self) -> f32 {
        10f32.powf(f32::from(self.gain_q8) / (20.0 * 256.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head_le(channels: u8, family: u8, mapping: &[u8]) -> Vec<u8> {
        let mut h = b"OpusHead".to_vec();
        h.extend([1, channels]);
        h.extend(312u16.to_le_bytes());
        h.extend(44_100u32.to_le_bytes());
        h.extend((-256i16).to_le_bytes());
        h.push(family);
        h.extend(mapping);
        h
    }

    #[test]
    fn parses_ogg_and_mp4_headers() {
        let Ok(h) = OpusHead::parse(&head_le(2, 0, &[])) else {
            panic!("OpusHead");
        };
        assert_eq!((h.channels, h.pre_skip, h.gain_q8), (2, 312, -256));
        assert!(h.mapping.is_none());
        assert!((h.linear_gain() - 0.891).abs() < 0.001);

        // dOps: version 0, big-endian fields.
        let mut dops = vec![0, 6];
        dops.extend(312u16.to_be_bytes());
        dops.extend(48_000u32.to_be_bytes());
        dops.extend(0i16.to_be_bytes());
        dops.extend([1, 4, 2, 0, 4, 1, 2, 3, 5]);
        let Ok(h) = OpusHead::parse(&dops) else {
            panic!("dOps");
        };
        assert_eq!(
            h.mapping,
            Some(ChannelMapping {
                family: 1,
                streams: 4,
                coupled: 2,
                table: vec![0, 4, 1, 2, 3, 5],
            })
        );
    }

    #[test]
    fn rejects_bad_headers() {
        assert!(OpusHead::parse(b"OpusHead").is_err());
        assert!(OpusHead::parse(&head_le(0, 0, &[])).is_err());
        assert!(OpusHead::parse(&head_le(3, 0, &[])).is_err());
        assert!(OpusHead::parse(&head_le(6, 1, &[4, 2, 0])).is_err());
        assert!(matches!(
            OpusHead::parse(&head_le(4, 2, &[])),
            Err(DecodeError::Unsupported(_))
        ));
    }

    #[test]
    fn family_255_keeps_its_channel_order() {
        // Three unidentified channels, one mono stream each.
        let h = OpusHead::parse(&head_le(3, 255, &[3, 0, 2, 0, 1]));
        assert_eq!(
            h.ok().and_then(|h| h.mapping),
            Some(ChannelMapping {
                family: 255,
                streams: 3,
                coupled: 0,
                table: vec![2, 0, 1],
            })
        );
        let mut codec = engine_media::CodecParameters::new(CodecId::Opus);
        codec.extra_data = Some(head_le(3, 255, &[3, 0, 2, 0, 1]).into());
        let stream = StreamInfo::new(0, codec, engine_core::Rational::NANOSECOND);
        assert!(
            OpusBackend
                .open_audio(&stream, &DecoderOptions::default())
                .is_ok()
        );
    }

    #[test]
    fn decodes_silence_and_trims_padding() {
        let backend = OpusBackend;
        let mut codec = engine_media::CodecParameters::new(CodecId::Opus);
        codec.extra_data = Some(head_le(1, 0, &[]).into());
        let stream = StreamInfo::new(0, codec, engine_core::Rational::NANOSECOND);
        let Ok(mut d) = backend.open_audio(&stream, &DecoderOptions::default()) else {
            panic!("open");
        };
        // TOC 0xF8: CELT fullband 20 ms, one frame; 0xFF 0xFE is silence.
        let mut packet = Packet {
            stream_index: 0,
            pts: Some(0),
            dts: None,
            duration: None,
            time_base: engine_core::Rational::NANOSECOND,
            is_keyframe: true,
            byte_pos: None,
            discard_padding: std::time::Duration::ZERO,
            data: vec![0xF8, 0xFF, 0xFE],
        };
        assert!(d.send_packet(&packet).is_ok());
        packet.pts = Some(20_000_000);
        packet.discard_padding = std::time::Duration::from_millis(15);
        assert!(d.send_packet(&packet).is_ok());
        let a = d.receive_frame().ok().flatten();
        let b = d.receive_frame().ok().flatten();
        assert_eq!(a.map(|f| (f.pts, f.samples.len())), Some((Some(0), 960)));
        assert_eq!(b.map(|f| (f.pts, f.samples.len())), Some((Some(960), 240)));
    }
}
