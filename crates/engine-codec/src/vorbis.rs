//! Vorbis decoding through the pure-Rust `lewton` crate (without its Ogg
//! reader: containers hand us raw packets).
//!
//! The three Vorbis header packets come from the stream's extra data in
//! Xiph lacing, as Matroska's CodecPrivate stores them (and as the Ogg
//! demuxer will provide them). Output channels are reordered from Vorbis
//! order to the WAVE order the rest of the engine uses.

use std::collections::VecDeque;

use engine_audio::AudioFrame;
use engine_media::{CodecId, Packet, StreamInfo};
use lewton::audio::{AudioReadError, PreviousWindowRight, read_audio_packet_generic};
use lewton::header::{IdentHeader, SetupHeader, read_header_ident, read_header_setup};

use crate::{
    AudioDecoder, BackendKind, DecodeError, DecoderBackend, DecoderOptions, Result, SampleClock,
};

#[derive(Debug, Clone, Copy, Default)]
pub struct VorbisBackend;

impl DecoderBackend for VorbisBackend {
    fn name(&self) -> &'static str {
        "lewton"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::Vorbis
    }
    fn open_audio(&self, stream: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn AudioDecoder>> {
        let extra = stream
            .codec
            .extra_data
            .as_deref()
            .ok_or_else(|| DecodeError::InvalidData("Vorbis without header packets".into()))?;
        let [ident, _comment, setup] = split_xiph_lacing(extra)?;
        let ident = read_header_ident(ident).map_err(|e| {
            DecodeError::InvalidData(format!("Vorbis identification header: {e:?}"))
        })?;
        let setup = read_header_setup(
            setup,
            ident.audio_channels,
            (ident.blocksize_0, ident.blocksize_1),
        )
        .map_err(|e| DecodeError::InvalidData(format!("Vorbis setup header: {e:?}")))?;
        let order = wave_order(ident.audio_channels).ok_or_else(|| {
            DecodeError::Unsupported(format!("Vorbis with {} channels", ident.audio_channels))
        })?;
        Ok(Box::new(VorbisStreamDecoder {
            ident,
            setup,
            window: PreviousWindowRight::new(),
            order,
            clock: SampleClock::default(),
            out: VecDeque::new(),
        }))
    }
}

struct VorbisStreamDecoder {
    ident: IdentHeader,
    setup: SetupHeader,
    /// Overlap carried from the previous packet.
    window: PreviousWindowRight,
    /// For each output (WAVE-order) channel, its index in Vorbis order.
    order: &'static [usize],
    clock: SampleClock,
    out: VecDeque<AudioFrame>,
}

impl std::fmt::Debug for VorbisStreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VorbisStreamDecoder")
            .field("channels", &self.ident.audio_channels)
            .field("sample_rate", &self.ident.audio_sample_rate)
            .finish_non_exhaustive()
    }
}

impl AudioDecoder for VorbisStreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let planes: Vec<Vec<f32>> = match read_audio_packet_generic(
            &self.ident,
            &self.setup,
            &packet.data,
            &mut self.window,
        ) {
            Ok(p) => p,
            // Header packets repeated in the stream carry no audio.
            Err(AudioReadError::AudioIsHeader) => return Ok(()),
            Err(e) => return Err(DecodeError::InvalidData(format!("Vorbis: {e:?}"))),
        };
        let rate = self.ident.audio_sample_rate;
        // Encoder padding at the end of the stream (Matroska DiscardPadding).
        let padding = (packet.discard_padding.as_secs_f64() * f64::from(rate)).round() as usize;
        let frames = planes.first().map_or(0, Vec::len).saturating_sub(padding);
        // The first packet after a reset only primes the overlap window.
        if frames == 0 {
            return Ok(());
        }
        // A packet's output starts at the packet's timestamp; following
        // frames continue sample-exactly (Matroska rounds to 1 ms).
        self.clock.observe(packet.pts, packet.time_base, rate);
        let mut samples = Vec::with_capacity(frames * self.order.len());
        for i in 0..frames {
            for &ch in self.order {
                samples.push(
                    planes
                        .get(ch)
                        .and_then(|p| p.get(i))
                        .copied()
                        .unwrap_or(0.0),
                );
            }
        }
        self.out.push_back(AudioFrame {
            pts: self.clock.stamp(frames),
            sample_rate: rate,
            channels: u16::from(self.ident.audio_channels),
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
        self.window = PreviousWindowRight::new();
        self.clock.reset();
        self.out.clear();
    }
}

/// Splits Xiph-laced extra data into the identification, comment and setup
/// header packets: a count byte (packets − 1), the sizes of all but the
/// last packet as runs of 255-valued bytes ending in one below 255, then
/// the packets back to back.
pub(crate) fn split_xiph_lacing(data: &[u8]) -> Result<[&[u8]; 3]> {
    let bad = || DecodeError::InvalidData("malformed Vorbis header lacing".into());
    let (&count, mut rest) = data.split_first().ok_or_else(bad)?;
    if count != 2 {
        return Err(bad());
    }
    let mut sizes = [0usize; 2];
    for size in &mut sizes {
        loop {
            let (&b, r) = rest.split_first().ok_or_else(bad)?;
            rest = r;
            *size += usize::from(b);
            if b < 255 {
                break;
            }
        }
    }
    let (ident, rest) = rest.split_at_checked(sizes[0]).ok_or_else(bad)?;
    let (comment, setup) = rest.split_at_checked(sizes[1]).ok_or_else(bad)?;
    Ok([ident, comment, setup])
}

/// Vorbis channel order (spec section 4.3.9) to WAVE order: entry `i` is the
/// Vorbis index of WAVE channel `i`.
pub(crate) fn wave_order(channels: u8) -> Option<&'static [usize]> {
    Some(match channels {
        1 => &[0],
        2 => &[0, 1],
        // L C R -> L R C
        3 => &[0, 2, 1],
        // FL FR RL RR: already WAVE order
        4 => &[0, 1, 2, 3],
        // FL C FR RL RR -> FL FR C RL RR
        5 => &[0, 2, 1, 3, 4],
        // FL C FR RL RR LFE -> FL FR C LFE RL RR
        6 => &[0, 2, 1, 5, 3, 4],
        // FL C FR SL SR RC LFE -> FL FR C LFE RC SL SR
        7 => &[0, 2, 1, 6, 5, 3, 4],
        // FL C FR SL SR RL RR LFE -> FL FR C LFE RL RR SL SR
        8 => &[0, 2, 1, 7, 5, 6, 3, 4],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xiph_lacing_splits_three_packets() {
        let mut data = vec![2, 255, 45, 3];
        data.extend(std::iter::repeat_n(1u8, 300));
        data.extend([2, 2, 2]);
        data.extend([3, 3, 3, 3]);
        let Ok([a, b, c]) = split_xiph_lacing(&data) else {
            panic!("split failed");
        };
        assert_eq!((a.len(), b.len(), c.len()), (300, 3, 4));
        assert_eq!((a[0], b[0], c[0]), (1, 2, 3));
        assert!(split_xiph_lacing(&[2, 10, 1]).is_err());
        assert!(split_xiph_lacing(&[1, 0]).is_err());
        assert!(split_xiph_lacing(&[]).is_err());
    }

    #[test]
    fn channel_orders_are_permutations() {
        for n in 1..=8u8 {
            let Some(order) = wave_order(n) else {
                panic!("{n} channels");
            };
            let mut sorted = order.to_vec();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..usize::from(n)).collect::<Vec<_>>());
        }
        assert!(wave_order(9).is_none());
    }
}
