//! MP3 (and MPEG-1/2 Layer I/II) decoding through the pure-Rust `rusty_mp3` crate.

use engine_audio::AudioFrame;
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use rusty_mp3::{Error as Mp3Error, Mp3Decoder};

use crate::{
    AudioDecoder, BackendKind, DecodeError, DecoderBackend, DecoderOptions, Result, SampleClock,
};

#[derive(Debug, Clone, Copy, Default)]
pub struct Mp3Backend;

impl DecoderBackend for Mp3Backend {
    fn name(&self) -> &'static str {
        "rusty-mp3"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        matches!(codec, CodecId::Mp3 | CodecId::Mp2)
    }
    fn open_audio(&self, stream: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn AudioDecoder>> {
        let declared_rate = stream.codec.audio().map_or(0, |a| a.sample_rate);
        Ok(Box::new(Mp3StreamDecoder {
            inner: Mp3Decoder::new(),
            declared_rate,
            clock: SampleClock::default(),
            anchor: None,
        }))
    }
}

/// Wraps `rusty_mp3`'s byte-stream decoder. MP3 frames carry no timestamps
/// and the decoder resynchronises on frame headers internally, so output
/// timestamps come from a [`SampleClock`] anchored on the first packet.
struct Mp3StreamDecoder {
    inner: Mp3Decoder,
    declared_rate: u32,
    clock: SampleClock,
    /// Timestamp and time base of the first packet since a reset, kept until
    /// the first decoded frame reveals the real sample rate.
    anchor: Option<(Option<i64>, Rational)>,
}

impl std::fmt::Debug for Mp3StreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mp3StreamDecoder").finish_non_exhaustive()
    }
}

impl AudioDecoder for Mp3StreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if self.anchor.is_none() {
            self.anchor = Some((packet.pts.or(packet.dts), packet.time_base));
        }
        self.inner.push(&packet.data);
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<AudioFrame>> {
        match self.inner.next_frame() {
            Ok(d) => {
                let rate = if d.sample_rate > 0 {
                    d.sample_rate
                } else {
                    self.declared_rate
                };
                if let Some((pts, tb)) = self.anchor {
                    self.clock.observe(pts, tb, rate);
                }
                let frame = AudioFrame {
                    pts: None,
                    sample_rate: rate,
                    channels: d.channels,
                    samples: d.samples,
                };
                let pts = self.clock.stamp(frame.frames());
                Ok(Some(AudioFrame { pts, ..frame }))
            }
            Err(Mp3Error::Again | Mp3Error::Eof) => Ok(None),
            Err(Mp3Error::InvalidData(m)) => Err(DecodeError::InvalidData(m)),
            Err(e) => Err(DecodeError::Backend {
                backend: "rusty-mp3",
                message: e.to_string(),
            }),
        }
    }

    fn send_eof(&mut self) -> Result<()> {
        self.inner.flush();
        Ok(())
    }

    fn flush(&mut self) {
        // rusty_mp3 has no reset; a fresh decoder is cheap (no allocation
        // until bytes arrive) and guarantees no stale bit-reservoir state.
        self.inner = Mp3Decoder::new();
        self.clock.reset();
        self.anchor = None;
    }
}
