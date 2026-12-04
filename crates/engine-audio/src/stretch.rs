//! Time stretching: changing the playback speed without changing the pitch.
//!
//! The algorithm is WSOLA (waveform-similarity overlap-add). The output is
//! built from Hann-windowed segments of `2 · hop` frames that overlap by
//! half, so it advances `hop` frames per segment. In the input, the
//! segments advance `speed · hop` frames: faster than they are laid out
//! when speeding up (input is skipped), slower when slowing down (input is
//! repeated). Taking a segment exactly at its nominal input position would
//! cut waveforms mid-period and produce a rough, phasey sound, so each
//! segment start is moved by up to ±`seek` frames to where the input looks
//! most like the natural continuation of the previous segment (highest
//! normalised cross-correlation). The overlapping halves then add up
//! coherently.
//!
//! Exactness: every segment consumes `speed · hop` input frames in total
//! and produces `hop` output frames, with `speed` the same 16.16 fixed-point
//! [`Speed`] the playback clock uses, so `frames · speed` of the output is
//! the media time it represents, up to the ±`seek` choice of each segment
//! (which does not accumulate).
//!
//! At normal speed the stretcher is a plain copy until the speed is first
//! changed, so normal playback is bit-exact and costs nothing. Once active
//! it stays active (at normal speed it then takes every segment at its
//! natural position, which reconstructs the input exactly, up to float
//! rounding) until [`reset`](TimeStretch::reset), which a seek does.

use engine_core::Speed;

/// Output segment advance, in milliseconds. Segments are twice as long.
/// Long enough to hold a couple of periods of a low voice, short enough
/// that repeated or skipped pieces do not sound like an echo.
const HOP_MS: u32 = 16;
/// How far a segment may move to find a matching waveform: a little more
/// than the period of an 85 Hz tone.
const SEEK_MS: u32 = 12;

/// The WSOLA time stretcher for one interleaved stream. See the module docs.
pub struct TimeStretch {
    channels: usize,
    speed: Speed,
    hop: usize,
    seek: usize,
    /// Periodic Hann window of `2 · hop` frames: `w[i] + w[i + hop] == 1`.
    window: Box<[f32]>,
    /// `false`: input is copied straight to the output.
    active: bool,
    /// Buffered input (interleaved); `input[0]` is frame `origin`.
    input: Vec<f32>,
    origin: u64,
    /// Frames received since activation.
    received: u64,
    /// Nominal input position of the next segment.
    pos: f64,
    /// Where the previous segment started; `None` before the first.
    prev: Option<u64>,
    /// Second half of the previous segment, already windowed (`hop` frames).
    tail: Vec<f32>,
    /// Scratch: mono reference and candidates for the similarity search.
    reference: Vec<f32>,
    candidates: Vec<f32>,
}

impl std::fmt::Debug for TimeStretch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimeStretch")
            .field("channels", &self.channels)
            .field("speed", &self.speed)
            .field("hop", &self.hop)
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl TimeStretch {
    /// A stretcher for `channels`-channel audio at `sample_rate`, at normal speed.
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        let per_ms = (sample_rate / 1000).max(1) as usize;
        // Even, so the coarse search's two-sample stride lines up.
        let hop = (per_ms * HOP_MS as usize).max(16) & !1;
        let seek = (per_ms * SEEK_MS as usize).max(4);
        let n = 2 * hop;
        let window = (0..n)
            .map(|i| {
                let phase = std::f64::consts::TAU * i as f64 / n as f64;
                (0.5 - 0.5 * phase.cos()) as f32
            })
            .collect();
        let channels = usize::from(channels.max(1));
        Self {
            channels,
            speed: Speed::ONE,
            hop,
            seek,
            window,
            active: false,
            input: Vec::new(),
            origin: 0,
            received: 0,
            pos: 0.0,
            prev: None,
            tail: vec![0.0; hop * channels],
            reference: Vec::with_capacity(hop),
            candidates: Vec::with_capacity(hop + 2 * seek + 4),
        }
    }

    pub fn speed(&self) -> Speed {
        self.speed
    }

    /// Takes effect from the next output segment. The output written so far
    /// was produced at the previous speed.
    pub fn set_speed(&mut self, speed: Speed) {
        self.speed = speed;
    }

    /// Appends the stretched version of `input` (whole interleaved frames)
    /// to `out`. Up to one segment plus the search range of input is held
    /// back until more arrives or [`finish`](Self::finish).
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        debug_assert_eq!(input.len() % self.channels, 0, "partial frame");
        if !self.active {
            if self.speed.is_normal() {
                out.extend_from_slice(input);
                return;
            }
            self.active = true;
        }
        self.input.extend_from_slice(input);
        self.received += (input.len() / self.channels) as u64;
        while self.ready() {
            self.segment(out);
        }
    }

    /// The input has ended: appends the rest of the output, as long as the
    /// remaining input lasts at the current speed, then [`reset`](Self::reset)s.
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        if self.active {
            let end = self.received;
            // Silence after the end lets the last segments be taken.
            let pad = (2 * self.hop + self.seek + 4 + (self.hop * 4)) * self.channels;
            self.input.resize(self.input.len() + pad, 0.0);
            let step = self.speed.as_f64() * self.hop as f64;
            while self.pos + step <= end as f64 && self.ready() {
                self.segment(out);
            }
            // Part of a segment for what is left.
            let left = (end as f64 - self.pos).max(0.0) / self.speed.as_f64();
            let frames = (left.round() as usize).min(self.hop);
            if frames > 0 && self.ready() {
                let before = out.len();
                self.segment(out);
                out.truncate(before + frames * self.channels);
            }
        }
        self.reset();
    }

    /// Drops all buffered audio (after a seek) and returns to copying until
    /// the speed is next found to be other than normal. Keeps the speed.
    pub fn reset(&mut self) {
        self.active = false;
        self.input.clear();
        self.origin = 0;
        self.received = 0;
        self.pos = 0.0;
        self.prev = None;
        self.tail.fill(0.0);
    }

    fn buffered_end(&self) -> u64 {
        self.origin + (self.input.len() / self.channels) as u64
    }

    /// Whether the input holds everything the next segment may need.
    fn ready(&self) -> bool {
        let need = match self.prev {
            None => self.pos.round() as u64 + 2 * self.hop as u64,
            Some(prev) => {
                let natural_end = prev + 2 * self.hop as u64;
                let search_end = self.pos.round() as u64 + (self.seek + 2 + 2 * self.hop) as u64;
                natural_end.max(search_end)
            }
        };
        self.buffered_end() >= need
    }

    /// Picks, windows and overlap-adds one segment, emitting `hop` frames.
    fn segment(&mut self, out: &mut Vec<f32>) {
        let (hop, ch) = (self.hop, self.channels);
        let start = match self.prev {
            None => self.pos.round() as u64,
            Some(prev) if self.speed.is_normal() => prev + hop as u64,
            Some(prev) => self.best_match(prev + hop as u64),
        };
        let at = |frame: u64| (frame - self.origin) as usize * ch;
        let seg = &self.input[at(start)..at(start) + 2 * hop * ch];
        out.reserve(hop * ch);
        if self.prev.is_none() {
            // Nothing to cross-fade with: the first half goes out as is,
            // exactly continuing what was copied before activation.
            out.extend_from_slice(&seg[..hop * ch]);
        } else {
            for i in 0..hop {
                let w = self.window[i];
                for c in 0..ch {
                    out.push(self.tail[i * ch + c] + w * seg[i * ch + c]);
                }
            }
        }
        for i in 0..hop {
            let w = self.window[hop + i];
            for c in 0..ch {
                self.tail[i * ch + c] = w * seg[(hop + i) * ch + c];
            }
        }
        self.prev = Some(start);
        self.pos += self.speed.as_f64() * hop as f64;
        // Keep what the next segment can still reach.
        let keep_from = (start + hop as u64)
            .min((self.pos.floor() as u64).saturating_sub(self.seek as u64 + 2))
            .max(self.origin);
        let drop = (keep_from - self.origin) as usize * ch;
        self.input.drain(..drop);
        self.origin = keep_from;
    }

    /// The segment start within ±`seek` of the nominal position whose first
    /// half best matches the natural continuation at `natural`.
    fn best_match(&mut self, natural: u64) -> u64 {
        let (hop, ch) = (self.hop, self.channels);
        let target = self.pos.round() as u64;
        let lo = target.saturating_sub(self.seek as u64).max(self.origin);
        let hi = target + self.seek as u64;
        let mono = |input: &[f32], origin: u64, frame: u64| -> f32 {
            let i = (frame - origin) as usize * ch;
            input[i..i + ch].iter().sum()
        };
        self.reference.clear();
        self.reference
            .extend((0..hop as u64).map(|i| mono(&self.input, self.origin, natural + i)));
        self.candidates.clear();
        self.candidates
            .extend((lo..hi + hop as u64 + 2).map(|f| mono(&self.input, self.origin, f)));
        let (r, m) = (&self.reference, &self.candidates);

        // Coarse pass: every other offset, every other sample. The energy
        // of the candidate window slides: drop m[k]², add m[k + hop]².
        let score = |corr: f64, energy: f64| corr / (energy + 1e-9).sqrt();
        let mut energy: f64 = (0..hop).step_by(2).map(|i| f64::from(m[i] * m[i])).sum();
        let span = (hi - lo) as usize;
        let mut best = (target - lo) as usize & !1;
        let mut best_score = f64::NEG_INFINITY;
        let mut k = 0;
        while k <= span {
            let corr: f32 = (0..hop).step_by(2).map(|i| r[i] * m[k + i]).sum();
            let s = score(f64::from(corr), energy);
            // Ties (silence) keep the offset nearest the nominal position.
            let nearer = k.abs_diff(target as usize - lo as usize)
                < best.abs_diff(target as usize - lo as usize);
            if s > best_score || (s == best_score && nearer) {
                best_score = s;
                best = k;
            }
            energy += f64::from(m[k + hop] * m[k + hop]) - f64::from(m[k] * m[k]);
            k += 2;
        }
        // Fine pass around the coarse winner, every sample.
        let mut fine = best;
        let mut fine_score = f64::NEG_INFINITY;
        for k in best.saturating_sub(1)..=(best + 1).min(span) {
            let corr: f32 = (0..hop).map(|i| r[i] * m[k + i]).sum();
            let energy: f32 = (0..hop).map(|i| m[k + i] * m[k + i]).sum();
            let s = score(f64::from(corr), f64::from(energy));
            if s > fine_score {
                fine_score = s;
                fine = k;
            }
        }
        lo + fine as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn sine(freq: f64, frames: usize, channels: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let v = (std::f64::consts::TAU * freq * i as f64 / f64::from(RATE)).sin() as f32;
                std::iter::repeat_n(v * 0.5, channels)
            })
            .collect()
    }

    /// Runs `input` through in uneven chunks, as decoders deliver it.
    fn stretch(input: &[f32], channels: u16, speed: f64) -> Vec<f32> {
        let mut s = TimeStretch::new(RATE, channels);
        s.set_speed(Speed::new(speed));
        let mut out = Vec::new();
        let frame = usize::from(channels);
        for chunk in input.chunks(1153 * frame) {
            s.push(chunk, &mut out);
        }
        s.finish(&mut out);
        out
    }

    /// Frequency of a mono signal from its upward zero crossings.
    fn frequency(signal: &[f32]) -> f64 {
        let crossings: Vec<usize> = signal
            .windows(2)
            .enumerate()
            .filter(|(_, w)| w[0] < 0.0 && w[1] >= 0.0)
            .map(|(i, _)| i)
            .collect();
        let (first, last) = (crossings[0], crossings[crossings.len() - 1]);
        (crossings.len() - 1) as f64 * f64::from(RATE) / (last - first) as f64
    }

    #[test]
    fn normal_speed_is_a_bit_exact_copy() {
        let input = sine(440.0, 10_000, 2);
        assert_eq!(stretch(&input, 2, 1.0), input);
    }

    #[test]
    fn length_follows_the_speed_and_pitch_stays() {
        let input = sine(440.0, RATE as usize * 2, 1);
        for speed in [0.5, 0.75, 1.5, 2.0, 3.0] {
            let out = stretch(&input, 1, speed);
            let expected = input.len() as f64 / speed;
            assert!(
                (out.len() as f64 - expected).abs() <= 2.0,
                "{speed}x: {} frames, expected {expected}",
                out.len()
            );
            let f = frequency(&out[RATE as usize / 10..out.len() - RATE as usize / 10]);
            assert!((f - 440.0).abs() < 2.0, "{speed}x: {f} Hz");
        }
    }

    #[test]
    fn output_is_smooth() {
        // A clean sine stays a clean sine: no clicks at segment joins and
        // no dips in level from badly aligned overlaps.
        let input = sine(220.0, RATE as usize, 2);
        for speed in [0.6, 1.3, 2.5] {
            let out = stretch(&input, 2, speed);
            let max_step = out
                .chunks(2)
                .collect::<Vec<_>>()
                .windows(2)
                .map(|w| (w[1][0] - w[0][0]).abs())
                .fold(0.0f32, f32::max);
            // A 220 Hz sine at amplitude 0.5 changes by at most 0.0145 per sample.
            assert!(max_step < 0.02, "{speed}x: step {max_step}");
            let peak = out[4800..out.len() - 4800]
                .chunks(2)
                .map(|f| f[0].abs())
                .fold(0.0f32, f32::max);
            assert!((peak - 0.5).abs() < 0.02, "{speed}x: peak {peak}");
        }
    }

    #[test]
    fn changing_speed_mid_stream_is_seamless() {
        let input = sine(330.0, RATE as usize, 1);
        let mut s = TimeStretch::new(RATE, 1);
        let mut out = Vec::new();
        let mut consumed = 0;
        for (i, chunk) in input.chunks(960).enumerate() {
            match i {
                10 => s.set_speed(Speed::new(1.5)),
                25 => s.set_speed(Speed::new(0.75)),
                40 => s.set_speed(Speed::ONE),
                _ => {}
            }
            s.push(chunk, &mut out);
            consumed += chunk.len();
        }
        s.finish(&mut out);
        assert_eq!(consumed, input.len());
        let max_step = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        // 330 Hz at 0.5: at most 0.0216 per sample.
        assert!(max_step < 0.03, "step {max_step}");
        // The first 10 chunks were copied untouched.
        assert_eq!(out[..9600], input[..9600]);
    }

    #[test]
    fn reset_returns_to_copying() {
        let input = sine(440.0, 4800, 2);
        let mut s = TimeStretch::new(RATE, 2);
        let mut out = Vec::new();
        s.set_speed(Speed::new(2.0));
        s.push(&input, &mut out);
        s.reset();
        s.set_speed(Speed::ONE);
        out.clear();
        s.push(&input, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn silence_and_tiny_inputs() {
        let silence = vec![0.0; 4000];
        let out = stretch(&silence, 2, 2.0);
        assert_eq!(out.len(), 2000);
        assert!(out.iter().all(|&s| s == 0.0));
        assert!(stretch(&[], 2, 0.5).is_empty());
        assert_eq!(stretch(&[0.1, 0.1], 2, 0.5).len(), 4);
    }
}
