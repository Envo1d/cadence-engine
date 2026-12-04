//! MP3 (and MPEG-1/2 Layer I/II) decoding through the pure-Rust `rusty_mp3` crate.

use std::collections::VecDeque;
use std::time::Duration;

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
            padding: None,
            held: VecDeque::new(),
            eof: false,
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
    /// Encoder padding to cut from the end, from the last packet's
    /// `discard_padding` (Matroska). The decoder's output lags its input
    /// (bit reservoir, frame resynchronisation), so once the padding is
    /// known every later frame is held until end of stream and the padding
    /// is cut from the tail of what is held.
    padding: Option<Duration>,
    held: VecDeque<AudioFrame>,
    eof: bool,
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
        if !packet.discard_padding.is_zero() {
            self.padding = Some(packet.discard_padding);
        }
        self.inner.push(&packet.data);
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<AudioFrame>> {
        let Some(padding) = self.padding else {
            // Frames left over from a trimmed tail come first.
            if let Some(f) = self.held.pop_front() {
                return Ok(Some(f));
            }
            return self.decode_frame();
        };
        while let Some(f) = self.decode_frame()? {
            self.held.push_back(f);
        }
        if !self.eof {
            return Ok(None);
        }
        trim_tail(&mut self.held, padding);
        self.padding = None;
        Ok(self.held.pop_front())
    }

    fn send_eof(&mut self) -> Result<()> {
        self.inner.flush();
        self.eof = true;
        Ok(())
    }

    fn flush(&mut self) {
        // rusty_mp3 has no reset; a fresh decoder is cheap (no allocation
        // until bytes arrive) and guarantees no stale bit-reservoir state.
        self.inner = Mp3Decoder::new();
        self.clock.reset();
        self.anchor = None;
        self.padding = None;
        self.held.clear();
        self.eof = false;
    }
}

impl Mp3StreamDecoder {
    fn decode_frame(&mut self) -> Result<Option<AudioFrame>> {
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
}

/// Cuts `padding` worth of frames from the end of `frames`.
fn trim_tail(frames: &mut VecDeque<AudioFrame>, padding: Duration) {
    let Some(rate) = frames.back().map(|f| f.sample_rate) else {
        return;
    };
    let mut cut = (padding.as_secs_f64() * f64::from(rate)).round() as usize;
    while cut > 0 {
        let Some(last) = frames.back_mut() else {
            return;
        };
        let n = last.frames();
        if n > cut {
            last.samples
                .truncate((n - cut) * usize::from(last.channels.max(1)));
            return;
        }
        cut -= n;
        frames.pop_back();
    }
}
