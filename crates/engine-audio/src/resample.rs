//! Sample-rate conversion for streams of interleaved `f32` audio.
//!
//! The heavy lifting is done by [`rubato`]'s synchronous FFT resampler, which
//! is high quality (steep anti-aliasing filter), fast, and real-time safe once
//! constructed. This module adds what a playback engine needs around it:
//!
//! * **Arbitrary input sizes.** Decoders hand out frames of 1024 (AAC), 1152
//!   (MP3) or any other number of samples, while the FFT works on fixed
//!   chunks. Input is staged until a full chunk is available.
//! * **Delay compensation.** Any filter delays its output; rubato reports the
//!   delay and we drop exactly that many leading output frames, so output
//!   frame `k` corresponds to input time `k / out_rate`. Timestamps therefore
//!   rescale exactly: `out_pts = in_pts · out_rate / in_rate`.
//! * **Draining.** [`Resampler::finish`] pushes the staged tail through with
//!   zero padding and stops at exactly `round(in_frames · ratio)` frames.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler as _};

/// Target FFT chunk length in input frames (about 21 ms at 48 kHz).
const CHUNK_FRAMES: usize = 1024;

/// Largest reduced rate ratio component accepted. Standard rates reduce to
/// small numbers (44100→48000 is 147:160); a pathological pair such as
/// 44100→44101 would need an FFT of 44101 points per channel.
const MAX_RATIO_TERM: u64 = 8192;

#[derive(Debug, thiserror::Error)]
pub enum ResampleError {
    #[error("invalid resampler parameters: {0}")]
    InvalidParameters(String),
    #[error("resampler failed: {0}")]
    Process(String),
}

/// Streaming converter from `in_rate` to `out_rate` for a fixed channel count.
pub struct Resampler {
    in_rate: u32,
    out_rate: u32,
    channels: usize,
    /// `None` when the rates are equal: samples pass through untouched.
    inner: Option<Inner>,
}

struct Inner {
    fft: Fft<f32>,
    chunk_in: usize,
    /// Staged input, interleaved; always fewer than `chunk_in` frames between calls.
    pending: Vec<f32>,
    /// Scratch for one output chunk.
    scratch: Vec<f32>,
    /// Output frames still to drop at the start (filter delay).
    to_skip: usize,
    frames_in: u64,
    frames_out: u64,
}

impl std::fmt::Debug for Resampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resampler")
            .field("in_rate", &self.in_rate)
            .field("out_rate", &self.out_rate)
            .field("channels", &self.channels)
            .field("passthrough", &self.inner.is_none())
            .finish()
    }
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32, channels: u16) -> Result<Self, ResampleError> {
        if in_rate == 0 || out_rate == 0 || channels == 0 {
            return Err(ResampleError::InvalidParameters(format!(
                "{in_rate} Hz -> {out_rate} Hz, {channels} channels"
            )));
        }
        let channels = usize::from(channels);
        let inner = if in_rate == out_rate {
            None
        } else {
            let g = gcd(u64::from(in_rate), u64::from(out_rate));
            let (a, b) = (u64::from(in_rate) / g, u64::from(out_rate) / g);
            if a > MAX_RATIO_TERM || b > MAX_RATIO_TERM {
                return Err(ResampleError::InvalidParameters(format!(
                    "{in_rate} Hz -> {out_rate} Hz reduces to {a}:{b}, too large for exact resampling"
                )));
            }
            // u32 -> usize is lossless on every supported target (>= 32-bit).
            let fft = Fft::<f32>::new(
                in_rate as usize,
                out_rate as usize,
                CHUNK_FRAMES,
                channels,
                FixedSync::Both,
            )
            .map_err(|e| ResampleError::InvalidParameters(e.to_string()))?;
            let chunk_in = fft.input_frames_next();
            let chunk_out = fft.output_frames_max();
            let to_skip = fft.output_delay();
            Some(Inner {
                chunk_in,
                pending: Vec::with_capacity(chunk_in * channels),
                scratch: vec![0.0; chunk_out * channels],
                to_skip,
                frames_in: 0,
                frames_out: 0,
                fft,
            })
        };
        Ok(Self {
            in_rate,
            out_rate,
            channels,
            inner,
        })
    }

    pub fn input_rate(&self) -> u32 {
        self.in_rate
    }

    pub fn output_rate(&self) -> u32 {
        self.out_rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn is_passthrough(&self) -> bool {
        self.inner.is_none()
    }

    /// Resamples interleaved `input` and appends the result to `out`. Output
    /// lags input by up to one chunk; call [`finish`](Self::finish) at the end
    /// of the stream to get the remainder.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<(), ResampleError> {
        let ch = self.channels;
        let input = &input[..input.len() - input.len() % ch];
        let Some(inner) = self.inner.as_mut() else {
            out.extend_from_slice(input);
            return Ok(());
        };
        inner.frames_in += (input.len() / ch) as u64;
        let chunk_len = inner.chunk_in * ch;
        let mut rest = input;
        while !rest.is_empty() {
            let take = (chunk_len - inner.pending.len()).min(rest.len());
            inner.pending.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if inner.pending.len() == chunk_len {
                inner.run_chunk(ch, out, None)?;
                inner.pending.clear();
            }
        }
        Ok(())
    }

    /// Flushes the staged input and the filter tail. After this the total
    /// output is `round(total_input · out_rate / in_rate)` frames. The
    /// resampler is reset and can be reused for a new stream.
    pub fn finish(&mut self, out: &mut Vec<f32>) -> Result<(), ResampleError> {
        let ch = self.channels;
        let (in_rate, out_rate) = (u64::from(self.in_rate), u64::from(self.out_rate));
        let Some(inner) = self.inner.as_mut() else {
            return Ok(());
        };
        let expected = (inner.frames_in * out_rate + in_rate / 2) / in_rate;
        // Each zero-padded chunk advances the output by a full chunk, so this
        // terminates after at most delay/chunk_out + 2 iterations.
        let mut guard = 0;
        while inner.frames_out < expected && guard < 64 {
            inner.run_chunk(ch, out, Some(expected))?;
            inner.pending.clear();
            guard += 1;
        }
        self.reset();
        Ok(())
    }

    /// Drops all staged input and filter state (use after a seek).
    pub fn reset(&mut self) {
        if let Some(inner) = self.inner.as_mut() {
            inner.fft.reset();
            inner.pending.clear();
            inner.to_skip = inner.fft.output_delay();
            inner.frames_in = 0;
            inner.frames_out = 0;
        }
    }
}

impl Inner {
    fn run_chunk(
        &mut self,
        ch: usize,
        out: &mut Vec<f32>,
        limit: Option<u64>,
    ) -> Result<(), ResampleError> {
        // Only the final chunk of a stream is short; pad it with silence.
        // `pending` was allocated with a full chunk of capacity, so this never reallocates.
        self.pending.resize(self.chunk_in * ch, 0.0);
        let input: &[f32] = &self.pending;
        let adapter_in = InterleavedSlice::new(input, ch, self.chunk_in)
            .map_err(|e| ResampleError::Process(e.to_string()))?;
        let out_cap = self.scratch.len() / ch;
        let mut adapter_out = InterleavedSlice::new_mut(&mut self.scratch, ch, out_cap)
            .map_err(|e| ResampleError::Process(e.to_string()))?;
        let (_, written) = self
            .fft
            .process_into_buffer(&adapter_in, &mut adapter_out, None)
            .map_err(|e| ResampleError::Process(e.to_string()))?;
        let skip = self.to_skip.min(written);
        self.to_skip -= skip;
        let mut produced = written - skip;
        if let Some(limit) = limit {
            let room = usize::try_from(limit.saturating_sub(self.frames_out)).unwrap_or(usize::MAX);
            produced = produced.min(room);
        }
        out.extend_from_slice(&self.scratch[skip * ch..(skip + produced) * ch]);
        self.frames_out += produced as u64;
        Ok(())
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f32, frames: usize, channels: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let v = (std::f32::consts::TAU * freq * i as f32 / rate as f32).sin() * 0.5;
                std::iter::repeat_n(v, channels)
            })
            .collect()
    }

    /// Feeds `input` in pieces of `piece` frames.
    fn resample_all(r: &mut Resampler, input: &[f32], piece: usize) -> Vec<f32> {
        let mut out = Vec::new();
        for c in input.chunks(piece * r.channels()) {
            assert!(r.process(c, &mut out).is_ok());
        }
        assert!(r.finish(&mut out).is_ok());
        out
    }

    /// Estimates the frequency of a mono signal from zero crossings.
    fn zero_crossing_freq(x: &[f32], rate: u32) -> f32 {
        let crossings = x.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        crossings as f32 * rate as f32 / x.len() as f32
    }

    #[test]
    fn equal_rates_pass_through() {
        let Ok(mut r) = Resampler::new(48_000, 48_000, 2) else {
            panic!("resampler");
        };
        assert!(r.is_passthrough());
        let input = sine(48_000, 440.0, 100, 2);
        assert_eq!(resample_all(&mut r, &input, 7), input);
    }

    #[test]
    fn rejects_bad_parameters() {
        assert!(Resampler::new(0, 48_000, 2).is_err());
        assert!(Resampler::new(48_000, 48_000, 0).is_err());
        assert!(Resampler::new(44_100, 44_101, 2).is_err());
    }

    #[test]
    fn length_is_exact_for_common_rates() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (8_000, 48_000),
            (22_050, 44_100),
        ] {
            for frames in [0usize, 1, 500, 1024, 4410, 44_100] {
                let Ok(mut r) = Resampler::new(from, to, 2) else {
                    panic!("{from}->{to}");
                };
                let out = resample_all(&mut r, &sine(from, 440.0, frames, 2), 333);
                let expected =
                    (frames as u64 * u64::from(to) + u64::from(from) / 2) / u64::from(from);
                assert_eq!(
                    out.len(),
                    expected as usize * 2,
                    "{from}->{to}, {frames} frames"
                );
            }
        }
    }

    #[test]
    fn preserves_frequency_and_alignment() {
        let (from, to) = (44_100, 48_000);
        let Ok(mut r) = Resampler::new(from, to, 1) else {
            panic!("resampler");
        };
        let input = sine(from, 1000.0, from as usize, 1);
        let out = resample_all(&mut r, &input, 1152);
        let f = zero_crossing_freq(&out[2000..out.len() - 2000], to);
        assert!((f - 1000.0).abs() < 2.0, "measured {f} Hz");
        // Delay compensation: output sample k matches the ideal sine at
        // k / to to within one output sample (about 20 µs), far below any
        // A/V sync tolerance.
        for k in [3000usize, 10_000, 30_000] {
            let best = (-20..=20)
                .map(|d| {
                    let t = (k as f32 + d as f32 / 20.0) / to as f32;
                    let ideal = (std::f32::consts::TAU * 1000.0 * t).sin() * 0.5;
                    (out[k] - ideal).abs()
                })
                .fold(f32::INFINITY, f32::min);
            assert!(
                best < 0.005,
                "k={k}: no alignment within one sample ({best})"
            );
        }
    }

    #[test]
    fn reset_restarts_cleanly() {
        let Ok(mut r) = Resampler::new(48_000, 44_100, 2) else {
            panic!("resampler");
        };
        let input = sine(48_000, 440.0, 4800, 2);
        let a = resample_all(&mut r, &input, 960);
        let mut junk = Vec::new();
        assert!(r.process(&sine(48_000, 3000.0, 700, 2), &mut junk).is_ok());
        r.reset();
        let b = resample_all(&mut r, &input, 960);
        assert_eq!(a, b);
    }
}
