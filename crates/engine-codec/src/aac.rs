//! AAC decoding (LC, Main, LTP, HE-AAC v1/v2, LD/ELD) through the pure-Rust
//! `rusty_aac` crate.

use std::collections::VecDeque;

use engine_audio::AudioFrame;
use engine_core::{Rational, rescale};
use engine_media::{CodecId, Packet, StreamInfo};
use rusty_aac::{AacDecoder, Error as AacError};

use crate::{AudioDecoder, BackendKind, DecodeError, DecoderBackend, DecoderOptions, Result};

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
            next_pts: None,
        }))
    }
}

struct AacStreamDecoder {
    inner: AacDecoder,
    config: Option<std::sync::Arc<[u8]>>,
    out: VecDeque<AudioFrame>,
    /// Extrapolated timestamp for packets that carry none.
    next_pts: Option<i64>,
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
        let pts = packet
            .pts
            .zip(Rational::per_second(u64::from(rate)))
            .map(|(p, tb)| rescale(p, packet.time_base, tb))
            .or(self.next_pts);
        let frame = AudioFrame {
            pts,
            sample_rate: rate,
            channels: decoded.channels,
            samples: decoded.samples,
        };
        self.next_pts = pts.map(|p| p + frame.frames() as i64);
        self.out.push_back(frame);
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
        self.next_pts = None;
    }
}
