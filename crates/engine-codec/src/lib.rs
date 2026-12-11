//! Decoding for `cadence-engine`: the decoder interfaces, the backend
//! registry, and the built-in pure-Rust audio backends.
//!
//! # Model
//!
//! A *backend* is a provider of decoders: "pure Rust PCM", "rusty_aac",
//! "Media Foundation with D3D11" ... Each backend declares which codecs it
//! handles and whether it is hardware accelerated. The [`Registry`] holds
//! backends in priority order and, given a stream, opens a decoder from the
//! first backend that both claims the codec *and* succeeds in creating a
//! decoder. Failures are collected, so when nothing works the error lists
//! every backend that was tried and why it declined.
//!
//! Platform crates (`platform-windows`, later `platform-macos` and
//! `platform-linux`) implement [`DecoderBackend`] and register themselves;
//! this crate never depends on them (dependency inversion).
//!
//! # Decoder protocol
//!
//! Decoders use a push/pull protocol, the same shape as FFmpeg's
//! `send_packet`/`receive_frame`, because one packet does not always produce
//! exactly one frame: video decoders with B-frames hold several packets
//! before emitting the first picture, and some audio packets decode to
//! nothing (or to several frames).
//!
//! ```text
//! for packet in demuxer {
//!     decoder.send_packet(&packet)?;
//!     while let Some(frame) = decoder.receive_frame()? { use(frame) }
//! }
//! decoder.send_eof()?;                       // drain delayed frames
//! while let Some(frame) = decoder.receive_frame()? { use(frame) }
//! ```
//!
//! After a seek, call `flush()` to discard all buffered state, then continue
//! with packets from the new position.

pub mod bitstream;
pub mod disposable;
mod error;
pub mod h264;
mod registry;

pub mod aac;
pub mod flac;
pub mod mp3;
pub mod opus;
pub mod pcm;
pub mod vorbis;

use std::num::NonZeroUsize;

use engine_audio::AudioFrame;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::VideoFrame;

pub use error::{DecodeError, Result};
pub use registry::{HardwarePolicy, Opened, Registry};

/// Whether a backend decodes on dedicated hardware or on the CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackendKind {
    Hardware,
    Software,
}

/// How decoders are chosen and configured.
///
/// The registry reads [`hardware`](Self::hardware) to order and filter
/// backends; backends read the rest when they create a decoder. A backend
/// ignores options it has no use for (a PCM decoder has no threads).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecoderOptions {
    pub hardware: HardwarePolicy,
    /// Worker threads for software decoders that can decode in parallel.
    /// `None` lets each decoder choose (usually one per CPU core, capped).
    pub threads: Option<NonZeroUsize>,
}

impl DecoderOptions {
    /// The thread count to use: the configured one, or `auto` if none is set.
    pub fn threads_or(&self, auto: impl FnOnce() -> usize) -> usize {
        self.threads.map_or_else(auto, NonZeroUsize::get)
    }
}

/// A decoder for one audio stream.
pub trait AudioDecoder: Send + std::fmt::Debug {
    /// Feeds one packet. A packet the decoder cannot parse returns
    /// [`DecodeError::InvalidData`]; the decoder stays usable and the caller
    /// may continue with the next packet.
    fn send_packet(&mut self, packet: &Packet) -> Result<()>;

    /// Returns the next decoded frame, or `None` if more input is needed (or,
    /// after [`send_eof`](Self::send_eof), if the decoder is fully drained).
    fn receive_frame(&mut self) -> Result<Option<AudioFrame>>;

    /// Signals end of input so that delayed frames are released.
    fn send_eof(&mut self) -> Result<()>;

    /// Discards all buffered input and output. Used before seeking.
    fn flush(&mut self);
}

/// A decoder for one video stream.
pub trait VideoDecoder: Send + std::fmt::Debug {
    fn send_packet(&mut self, packet: &Packet) -> Result<()>;
    fn receive_frame(&mut self) -> Result<Option<VideoFrame>>;
    fn send_eof(&mut self) -> Result<()>;
    fn flush(&mut self);
}

/// A provider of decoders.
///
/// Implementations must be cheap to construct; expensive initialisation
/// (loading system libraries, creating devices) belongs in `open_*`, so that
/// registering a backend never fails and never slows start-up.
pub trait DecoderBackend: Send + Sync + std::fmt::Debug {
    /// Stable identifier shown in logs and diagnostics, e.g. `"rusty-aac"`.
    fn name(&self) -> &'static str;

    fn kind(&self) -> BackendKind;

    /// A cheap, static check: could this backend decode `codec` at all?
    /// Returning `true` does not guarantee that opening succeeds (the system
    /// may lack a driver, or the profile may be unsupported).
    fn supports(&self, codec: &CodecId) -> bool;

    fn open_audio(
        &self,
        stream: &StreamInfo,
        _options: &DecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>> {
        Err(DecodeError::Unsupported(format!(
            "{} does not decode audio ({})",
            self.name(),
            stream.codec.codec
        )))
    }

    fn open_video(
        &self,
        stream: &StreamInfo,
        _options: &DecoderOptions,
    ) -> Result<Box<dyn VideoDecoder>> {
        Err(DecodeError::Unsupported(format!(
            "{} does not decode video ({})",
            self.name(),
            stream.codec.codec
        )))
    }
}

/// Keeps audio output timestamps continuous for decoders that do not carry
/// timestamps themselves (e.g. MP3, whose frames hold no time information).
///
/// The first packet with a timestamp after a reset anchors the clock; every
/// emitted frame then advances it by its sample count, so timestamps stay
/// sample-exact even if the container's are rounded (Matroska uses 1 ms).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SampleClock {
    next: Option<i64>,
}

impl SampleClock {
    /// Anchors the clock on a packet timestamp unless it is already anchored.
    pub(crate) fn observe(
        &mut self,
        pts: Option<i64>,
        time_base: engine_core::Rational,
        sample_rate: u32,
    ) {
        if self.next.is_none()
            && let (Some(pts), Some(tb)) = (
                pts,
                engine_core::Rational::per_second(u64::from(sample_rate)),
            )
        {
            self.next = Some(engine_core::rescale(pts, time_base, tb));
        }
    }

    /// Whether a timestamp has been observed since the last reset.
    pub(crate) fn is_anchored(&self) -> bool {
        self.next.is_some()
    }

    /// Anchors the clock on a sample position (in 1/rate units).
    pub(crate) fn anchor(&mut self, sample: i64) {
        self.next = Some(sample);
    }

    /// Returns the timestamp of a frame of `frames` samples and advances.
    pub(crate) fn stamp(&mut self, frames: usize) -> Option<i64> {
        let pts = self.next?;
        self.next = Some(pts + frames as i64);
        Some(pts)
    }

    pub(crate) fn reset(&mut self) {
        self.next = None;
    }
}
