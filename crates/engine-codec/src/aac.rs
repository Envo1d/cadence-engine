//! AAC decoding (LC, Main, LTP, HE-AAC v1/v2, LD/ELD) through the pure-Rust
//! `rusty_aac` crate.

use std::collections::VecDeque;

use engine_audio::AudioFrame;
use engine_media::{CodecId, Packet, StreamInfo};
use rusty_aac::{AacDecoder, Error as AacError};

use crate::{
    AudioDecoder, BackendKind, DecodeError, DecoderBackend, DecoderOptions, Result, SampleClock,
};

#[derive(Debug, Clone, Copy, Default)]
pub struct AacBackend;

impl DecoderBackend for AacBackend {
    fn name(&self) -> &'static str {
        "rusty-aac"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::Aac
    }
    fn open_audio(&self, stream: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn AudioDecoder>> {
        let config = stream.codec.extra_data.clone();
        let make = || -> Result<AacDecoder> {
            match config.as_deref() {
                // MP4 / Matroska: raw access units + AudioSpecificConfig.
                Some(cfg) if !cfg.is_empty() => AacDecoder::with_config_bytes(cfg)
                    .map_err(|e| DecodeError::Unsupported(format!("AAC config: {e}"))),
                // No config: the packets must be ADTS frames, which carry it.
                _ => Ok(AacDecoder::new()),
            }
        };
        let inner = make()?;
        Ok(Box::new(AacStreamDecoder {
            inner,
            config,
            out: VecDeque::new(),
            clock: SampleClock::default(),
        }))
    }
}

struct AacStreamDecoder {
    inner: AacDecoder,
    config: Option<std::sync::Arc<[u8]>>,
    out: VecDeque<AudioFrame>,
    /// Anchored on the first packet, then counts samples: Matroska rounds
    /// packet timestamps to whole milliseconds, which would make frames
    /// overlap or leave gaps of a few samples.
    clock: SampleClock,
}

impl std::fmt::Debug for AacStreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AacStreamDecoder")
            .field("queued", &self.out.len())
            .finish_non_exhaustive()
    }
}

impl AudioDecoder for AacStreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        let decoded = match self.inner.decode(&packet.data, None) {
            Ok(d) => d,
            Err(AacError::Again) => return Ok(()),
            Err(AacError::InvalidData(m)) => return Err(DecodeError::InvalidData(m)),
            Err(e) => {
                return Err(DecodeError::Backend {
                    backend: "rusty-aac",
                    message: e.to_string(),
                });
            }
        };
        let rate = decoded.sample_rate;
        let mut samples = decoded.samples;
        // Matroska marks encoder padding on the last packet.
        if !packet.discard_padding.is_zero() {
            let ch = usize::from(decoded.channels.max(1));
            let padding = (packet.discard_padding.as_secs_f64() * f64::from(rate)).round() as usize;
            let keep = (samples.len() / ch).saturating_sub(padding);
            samples.truncate(keep * ch);
        }
        self.clock.observe(packet.pts, packet.time_base, rate);
        let frame = AudioFrame {
            pts: None,
            sample_rate: rate,
            channels: decoded.channels,
            samples,
        };
        let pts = self.clock.stamp(frame.frames());
        self.out.push_back(AudioFrame { pts, ..frame });
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<AudioFrame>> {
        Ok(self.out.pop_front())
    }

    fn send_eof(&mut self) -> Result<()> {
        Ok(())
    }

    fn flush(&mut self) {
        // Rebuild so that overlap-add and SBR state from before the seek
        // cannot leak into the first frame after it.
        let fresh = match self.config.as_deref() {
            Some(cfg) if !cfg.is_empty() => AacDecoder::with_config_bytes(cfg).ok(),
            _ => Some(AacDecoder::new()),
        };
        if let Some(d) = fresh {
            self.inner = d;
        }
        self.out.clear();
        self.clock.reset();
    }
}
