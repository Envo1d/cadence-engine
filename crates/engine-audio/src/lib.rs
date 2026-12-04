//! Decoded audio for `cadence-engine`.
//!
//! Every audio decoder produces [`AudioFrame`]s in one canonical format:
//! **interleaved `f32`**, nominally in `[-1.0, 1.0]`. See ADR 0004 for why the
//! engine converts at the decoder instead of carrying many sample formats
//! through the pipeline.
//!
//! Around that format the crate provides the building blocks of the audio
//! path between decoder and sound card:
//!
//! * [`ChannelMixer`]: channel count conversion (mono→stereo, 5.1→stereo, ...).
//! * [`Resampler`]: sample-rate conversion with exact timing.
//! * [`AudioConverter`]: both of the above, driven by decoder frames.
//! * [`TimeStretch`]: playback speed changes that keep the pitch (WSOLA).
//! * [`sample_ring`]: the lock-free hand-off to the real-time audio callback.

mod convert;
mod mix;
mod resample;
mod ring;
mod stretch;

pub use convert::AudioConverter;
pub use mix::ChannelMixer;
pub use resample::{ResampleError, Resampler};
pub use ring::{RingConsumer, RingProducer, sample_ring};
pub use stretch::TimeStretch;

/// Where decoded, converted audio goes: the writing end of an audio output.
///
/// Implemented by `audio_output::AudioWriter` for real devices; the pipeline
/// only knows this trait, so it can be tested with an in-memory sink and
/// never depends on a particular output backend.
pub trait AudioSink: Send + std::fmt::Debug {
    /// Rate the sink consumes, in Hz.
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;
    /// Writes as many interleaved samples as fit, returns how many. Never blocks.
    fn write(&mut self, samples: &[f32]) -> usize;
    /// Drops everything written so far; playback continues at `position`
    /// with the samples written after this call.
    fn flush(&mut self, position: Timestamp);
    /// The samples written from now on play at `speed`: each carries `speed`
    /// times its duration of media time, which the playback clock counts.
    /// Returns `false` (and changes nothing) while a previous change has not
    /// reached the device yet; the caller keeps its speed and asks again.
    /// Never blocks.
    fn set_speed(&mut self, speed: Speed) -> bool;
    /// No more samples will follow (until the next `flush`).
    fn finish(&mut self);
    /// `true` after `finish` once every sample has been consumed.
    fn is_drained(&self) -> bool;
}

use std::time::Duration;

use engine_core::{Rational, Speed, Timestamp};

/// A block of decoded, interleaved `f32` PCM.
///
/// `pts` is measured in sample frames (`time_base == 1/sample_rate`), which
/// makes it trivial to compute the timestamp of any sample in the block and
/// to trim pre-roll samples with negative timestamps exactly.
#[derive(Clone, PartialEq)]
pub struct AudioFrame {
    pub pts: Option<i64>,
    pub sample_rate: u32,
    pub channels: u16,
    /// `frames() * channels` samples, channel-interleaved (L R L R ...).
    pub samples: Vec<f32>,
}

impl AudioFrame {
    /// Number of sample frames (samples per channel).
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels.max(1))
    }

    /// `1 / sample_rate`. `None` only for a zero sample rate, which decoders never emit.
    pub fn time_base(&self) -> Option<Rational> {
        Rational::per_second(u64::from(self.sample_rate))
    }

    pub fn pts_timestamp(&self) -> Option<Timestamp> {
        Some(Timestamp::new(self.pts?, self.time_base()?))
    }

    /// The samples at or after `pts` (in `1/sample_rate` ticks). Used to drop
    /// encoder pre-roll (negative timestamps) and the part of the first frame
    /// after a seek that lies before the seek target. A frame without a
    /// timestamp is returned whole.
    pub fn samples_from(&self, pts: i64) -> &[f32] {
        let Some(start) = self.pts else {
            return &self.samples;
        };
        let skip = usize::try_from(pts.saturating_sub(start))
            .unwrap_or(0)
            .min(self.frames());
        &self.samples[skip * usize::from(self.channels)..]
    }

    /// The samples in `[from, to)` (both in `1/sample_rate` ticks). Like
    /// [`samples_from`](Self::samples_from), plus trimming of the encoder
    /// padding after the end of the stream.
    pub fn samples_between(&self, from: i64, to: i64) -> &[f32] {
        let tail = self.samples_from(from);
        let Some(start) = self.pts else {
            return tail;
        };
        let first = start.max(from);
        let keep = usize::try_from(to.saturating_sub(first)).unwrap_or(0);
        let ch = usize::from(self.channels.max(1));
        &tail[..tail.len().min(keep.saturating_mul(ch))]
    }

    pub fn duration(&self) -> Duration {
        if self.sample_rate == 0 {
            return Duration::ZERO;
        }
        Duration::from_secs_f64(self.frames() as f64 / f64::from(self.sample_rate))
    }
}

impl std::fmt::Debug for AudioFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioFrame")
            .field("pts", &self.pts)
            .field("sample_rate", &self.sample_rate)
            .field("channels", &self.channels)
            .field("frames", &self.frames())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_math() {
        let f = AudioFrame {
            pts: Some(48_000),
            sample_rate: 48_000,
            channels: 2,
            samples: vec![0.0; 960 * 2],
        };
        assert_eq!(f.frames(), 960);
        assert_eq!(f.duration(), Duration::from_millis(20));
        assert_eq!(f.pts_timestamp().map(|t| t.as_secs_f64()), Some(1.0));
    }

    #[test]
    fn samples_from_trims_leading_frames() {
        let f = AudioFrame {
            pts: Some(-2),
            sample_rate: 8_000,
            channels: 2,
            samples: vec![1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0],
        };
        assert_eq!(f.samples_from(0), &[3.0, 3.0, 4.0, 4.0]);
        assert_eq!(f.samples_from(-10), &f.samples[..]);
        assert!(f.samples_from(100).is_empty());
        assert_eq!(f.samples_between(0, 1), &[3.0, 3.0]);
        assert_eq!(f.samples_between(-1, 100), &[2.0, 2.0, 3.0, 3.0, 4.0, 4.0]);
        assert!(f.samples_between(0, -5).is_empty());
    }
}
