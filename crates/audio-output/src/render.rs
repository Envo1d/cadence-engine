//! The real-time half: what runs inside the device callback.
//!
//! Kept separate from cpal so it can be unit-tested with plain slices.
//! Rules for everything in here: no allocation, no locks, no syscalls that
//! may block, no unbounded loops.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use cpal::{FromSample, Sample};
use engine_audio::RingConsumer;
use engine_core::{Rational, Speed, Timestamp};
use engine_sync::ClockWriter;

use crate::Control;

/// Samples converted per inner iteration. The scratch buffer is allocated
/// once, up front; larger device buffers are processed in several passes.
const SCRATCH: usize = 4096;

pub(crate) struct Renderer {
    consumer: RingConsumer,
    clock: ClockWriter,
    control: Arc<Control>,
    channels: usize,
    sample_rate: u32,
    seen_gen: u64,
    /// Speed of the samples being played.
    speed: Speed,
    /// A speed change waiting for its first sample: (ring position, speed).
    pending_speed: Option<(usize, Speed)>,
    seen_speed_gen: u64,
    scratch: Box<[f32]>,
    /// While [`Control::muted`]: frames still to write before the device
    /// buffer holds nothing but silence (`None` until the first muted run).
    residue: Option<u64>,
}

impl Renderer {
    pub(crate) fn new(
        consumer: RingConsumer,
        clock: ClockWriter,
        control: Arc<Control>,
        channels: u16,
        sample_rate: u32,
    ) -> Self {
        let channels = usize::from(channels.max(1));
        // A whole number of frames, so a pass never splits one.
        let scratch_len = (SCRATCH / channels).max(1) * channels;
        Self {
            consumer,
            clock,
            control,
            channels,
            sample_rate,
            seen_gen: 0,
            speed: Speed::ONE,
            pending_speed: None,
            seen_speed_gen: 0,
            scratch: vec![0.0; scratch_len].into_boxed_slice(),
            residue: None,
        }
    }

    /// Fills `out` (interleaved device samples) from the ring.
    pub(crate) fn render<T>(&mut self, out: &mut [T], now: Instant, latency: Duration)
    where
        T: Sample + FromSample<f32>,
    {
        let c = Arc::clone(&self.control);
        c.callbacks.fetch_add(1, Ordering::Relaxed);
        if c.muted.load(Ordering::Acquire) {
            self.render_muted(out, latency);
            return;
        }
        self.residue = None;
        self.apply_flush();
        self.take_speed_change();

        let volume = f32::from_bits(c.volume_bits.load(Ordering::Relaxed));
        // Only whole frames are taken from the ring, so channels never shift.
        let wanted = out.len() - out.len() % self.channels;
        let mut filled = 0;
        let speed_before = self.speed;
        // Samples played before the speed changed in this callback.
        let mut switched_at = None;
        while filled < wanted {
            // Stop at a pending speed change, so each sample is counted at
            // the speed it was produced for.
            let before_change = self.apply_speed_if_reached();
            if self.speed != speed_before && switched_at.is_none() {
                switched_at = Some(filled);
            }
            let n = (wanted - filled).min(self.scratch.len()).min(before_change);
            let got = self.consumer.pop(&mut self.scratch[..n]);
            for (o, &s) in out[filled..filled + got]
                .iter_mut()
                .zip(&self.scratch[..got])
            {
                *o = T::from_sample(s * volume);
            }
            filled += got;
            if got < n {
                break;
            }
        }
        for o in &mut out[filled..] {
            *o = T::EQUILIBRIUM;
        }

        let frames = (filled / self.channels) as u64;
        // Silence before the first sample after a start or seek is expected.
        let had_audio = self.clock.frames() + frames > 0;
        let ended = c.ended.load(Ordering::Acquire);
        c.drained
            .store(ended && self.consumer.available() == 0, Ordering::Release);
        if filled < wanted && had_audio && !ended {
            c.underruns.fetch_add(1, Ordering::Relaxed);
        }
        if filled > 0 {
            c.dirty.store(true, Ordering::Release);
        }
        match switched_at {
            Some(first) if first > 0 => {
                let first = (first / self.channels) as u64;
                self.clock.advance_switching(
                    first,
                    speed_before,
                    frames - first,
                    self.speed,
                    now,
                    latency,
                );
            }
            _ => self.clock.advance(frames, self.speed, now, latency),
        }
    }

    /// Muted (see `AudioOutput::silence`): plays silence and leaves the
    /// ring, the clock and the counters alone. Once the silence written
    /// since the first muted run covers what the device had buffered then
    /// (`latency` is an upper bound of it), no sample of this output can be
    /// heard any more, even after the stream is stopped and started again:
    /// `dirty` is cleared.
    fn render_muted<T>(&mut self, out: &mut [T], latency: Duration)
    where
        T: Sample,
    {
        for o in out.iter_mut() {
            *o = T::EQUILIBRIUM;
        }
        let frames = (out.len() / self.channels) as u64;
        match &mut self.residue {
            None => {
                let ns = u64::try_from(latency.as_nanos()).unwrap_or(u64::MAX);
                let buffered = ns
                    .saturating_mul(u64::from(self.sample_rate))
                    .div_ceil(1_000_000_000);
                self.residue = Some(buffered);
            }
            Some(left) => {
                *left = left.saturating_sub(frames);
                // At least one run after the first, whatever the backend
                // reports as latency.
                if *left == 0 {
                    self.control.dirty.store(false, Ordering::Release);
                }
            }
        }
    }

    /// Picks up a speed change the writer published.
    fn take_speed_change(&mut self) {
        let c = &*self.control;
        let generation = c.speed_gen.load(Ordering::Acquire);
        if generation == self.seen_speed_gen {
            return;
        }
        self.seen_speed_gen = generation;
        let mark = c.speed_mark.load(Ordering::Relaxed);
        let speed = Speed::from_bits(c.speed_bits.load(Ordering::Relaxed));
        self.pending_speed = Some((mark, speed));
    }

    /// Switches to the pending speed once its first sample is next. Returns
    /// how many samples may be read before the next switch.
    fn apply_speed_if_reached(&mut self) -> usize {
        let Some((mark, speed)) = self.pending_speed else {
            return usize::MAX;
        };
        // Positions only grow; one behind the read position (skipped by a
        // flush) wraps to a huge distance.
        let ahead = mark.wrapping_sub(self.consumer.consumed());
        if ahead >= self.channels && ahead <= self.consumer.capacity() {
            return ahead - ahead % self.channels;
        }
        self.speed = speed;
        self.pending_speed = None;
        self.control
            .speed_ack
            .store(self.seen_speed_gen, Ordering::Release);
        usize::MAX
    }

    fn apply_flush(&mut self) {
        let c = &*self.control;
        let generation = c.flush_gen.load(Ordering::Acquire);
        if generation == self.seen_gen {
            return;
        }
        self.seen_gen = generation;
        let mark = c.flush_mark.load(Ordering::Relaxed);
        let base_ns = c.flush_base_ns.load(Ordering::Relaxed);
        if c.reset_speed.swap(false, Ordering::Relaxed) {
            // A new user: forget the last speed and any change still on its
            // way, and acknowledge it so the new writer may change speed.
            self.speed = Speed::ONE;
            self.pending_speed = None;
            self.seen_speed_gen = c.speed_gen.load(Ordering::Acquire);
            c.speed_ack.store(self.seen_speed_gen, Ordering::Release);
        }
        self.consumer.skip_to(mark);
        self.clock
            .reset(Timestamp::new(base_ns, Rational::NANOSECOND));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_audio::{RingProducer, sample_ring};
    use engine_sync::{AudioClock, audio_clock};

    struct Rig {
        renderer: Renderer,
        producer: RingProducer,
        control: Arc<Control>,
        clock: AudioClock,
    }

    fn rig() -> Rig {
        let Some((writer, clock)) = audio_clock(1000) else {
            panic!("clock");
        };
        let (producer, consumer) = sample_ring(64);
        let control = Arc::new(Control::new());
        Rig {
            renderer: Renderer::new(consumer, writer, Arc::clone(&control), 2, 1000),
            producer,
            control,
            clock,
        }
    }

    #[test]
    fn plays_queued_samples_then_silence() {
        let mut r = rig();
        r.producer.push(&[0.5, -0.5, 0.25, -0.25]);
        let mut out = [9.0f32; 8];
        let t0 = Instant::now();
        r.renderer.render(&mut out, t0, Duration::ZERO);
        assert_eq!(out, [0.5, -0.5, 0.25, -0.25, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(r.clock.frames_played(), 2);
        // Ran dry while playing: one underrun.
        assert_eq!(r.control.underruns.load(Ordering::Relaxed), 1);
        assert_eq!(r.control.callbacks.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn silence_before_start_and_after_finish_is_not_an_underrun() {
        let mut r = rig();
        let mut out = [0i16; 8];
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert_eq!(r.control.underruns.load(Ordering::Relaxed), 0);
        r.producer.push(&[0.1; 4]);
        r.control.ended.store(true, Ordering::Release);
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert_eq!(r.control.underruns.load(Ordering::Relaxed), 0);
        assert!(r.control.drained.load(Ordering::Acquire));
    }

    #[test]
    fn converts_to_integer_formats_and_applies_volume() {
        let mut r = rig();
        r.control
            .volume_bits
            .store(0.5f32.to_bits(), Ordering::Relaxed);
        r.producer.push(&[1.0, -1.0]);
        let mut out = [0i16; 2];
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert_eq!(out, [16384, -16384]);
        let mut out = [1u16; 2];
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert_eq!(out, [32768, 32768], "unsigned silence is mid-scale");
    }

    #[test]
    fn flush_discards_old_samples_and_rebases_clock() {
        let mut r = rig();
        r.producer.push(&[1.0; 6]);
        let mark = r.producer.written();
        r.control.flush_mark.store(mark, Ordering::Relaxed);
        r.control
            .flush_base_ns
            .store(5_000_000_000, Ordering::Relaxed);
        r.control.flush_gen.fetch_add(1, Ordering::Release);
        // Written after the flush: must survive.
        r.producer.push(&[0.5, 0.5]);
        let mut out = [0.0f32; 4];
        let t0 = Instant::now();
        r.renderer.render(&mut out, t0, Duration::ZERO);
        assert_eq!(out, [0.5, 0.5, 0.0, 0.0]);
        let pos = r.clock.position_at(t0 + Duration::from_millis(1));
        assert!((pos.as_secs_f64() - 5.001).abs() < 1e-6, "{pos:?}");
    }

    #[test]
    fn large_device_buffers_take_several_passes() {
        let Some((writer, clock)) = audio_clock(48_000) else {
            panic!("clock");
        };
        let (mut producer, consumer) = sample_ring(20_000);
        let control = Arc::new(Control::new());
        let mut renderer = Renderer::new(consumer, writer, control, 2, 48_000);
        let data: Vec<f32> = (0..10_000).map(|i| (i % 100) as f32 / 100.0).collect();
        assert_eq!(producer.push(&data), 10_000);
        let mut out = vec![0.0f32; 10_000];
        renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert_eq!(out, data);
        assert_eq!(clock.frames_played(), 5_000);
    }

    #[test]
    fn speed_changes_apply_at_their_sample() {
        let mut r = rig();
        r.producer.push(&[0.1; 8]);
        // What `AudioWriter::set_speed` publishes: 2x from here on.
        r.control
            .speed_mark
            .store(r.producer.written(), Ordering::Relaxed);
        r.control
            .speed_bits
            .store(Speed::new(2.0).to_bits(), Ordering::Relaxed);
        r.control.speed_gen.store(1, Ordering::Release);
        r.producer.push(&[0.2; 8]);
        let mut out = [0.0f32; 16];
        let t0 = Instant::now();
        r.renderer.render(&mut out, t0, Duration::ZERO);
        assert_eq!(r.clock.frames_played(), 8);
        assert_eq!(r.control.speed_ack.load(Ordering::Acquire), 1);
        // 4 frames at 1x and 4 at 2x: 12 ms of media at 1 kHz.
        let pos = r.clock.position_at(t0 + Duration::from_secs(1));
        assert!((pos.as_secs_f64() - 0.012).abs() < 1e-6, "{pos:?}");
    }

    #[test]
    fn a_flush_applies_a_pending_speed_at_once() {
        let mut r = rig();
        r.producer.push(&[0.1; 8]);
        r.control
            .speed_mark
            .store(r.producer.written(), Ordering::Relaxed);
        r.control
            .speed_bits
            .store(Speed::new(0.5).to_bits(), Ordering::Relaxed);
        r.control.speed_gen.store(1, Ordering::Release);
        r.control
            .flush_mark
            .store(r.producer.written(), Ordering::Relaxed);
        r.control.flush_gen.fetch_add(1, Ordering::Release);
        r.producer.push(&[0.2; 4]);
        let mut out = [0.0f32; 4];
        let t0 = Instant::now();
        r.renderer.render(&mut out, t0, Duration::ZERO);
        assert_eq!(out, [0.2; 4]);
        let pos = r.clock.position_at(t0 + Duration::from_secs(1));
        assert!((pos.as_secs_f64() - 0.001).abs() < 1e-6, "{pos:?}");
    }

    #[test]
    fn a_reset_flush_drops_the_speed_and_any_pending_change() {
        let mut r = rig();
        // The previous user played at 2x and left a 0.5x change pending.
        r.control
            .speed_bits
            .store(Speed::new(2.0).to_bits(), Ordering::Relaxed);
        r.control.speed_gen.store(1, Ordering::Release);
        r.producer.push(&[0.1; 4]);
        let mut out = [0.0f32; 4];
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        r.control
            .speed_mark
            .store(r.producer.written() + 4, Ordering::Relaxed);
        r.control
            .speed_bits
            .store(Speed::new(0.5).to_bits(), Ordering::Relaxed);
        r.control.speed_gen.store(2, Ordering::Release);
        // What `AudioOutput::open_reusable` publishes for the next user.
        r.control.reset_speed.store(true, Ordering::Relaxed);
        r.control
            .flush_mark
            .store(r.producer.written(), Ordering::Relaxed);
        r.control.flush_gen.fetch_add(1, Ordering::Release);
        r.producer.push(&[0.2; 8]);
        let t0 = Instant::now();
        let mut out = [0.0f32; 8];
        r.renderer.render(&mut out, t0, Duration::ZERO);
        assert_eq!(r.control.speed_ack.load(Ordering::Acquire), 2);
        // 4 frames at 1x: 4 ms of media at 1 kHz.
        let pos = r.clock.position_at(t0 + Duration::from_secs(1));
        assert!((pos.as_secs_f64() - 0.004).abs() < 1e-6, "{pos:?}");
    }

    #[test]
    fn partial_trailing_frame_is_never_split() {
        let mut r = rig();
        r.producer.push(&[0.1, 0.2, 0.3]);
        let mut out = [0.0f32; 3];
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert_eq!(out, [0.1, 0.2, 0.0]);
    }

    #[test]
    fn audible_output_is_dirty_until_silence_covers_the_device_buffer() {
        let mut r = rig();
        let dirty = |r: &Rig| r.control.dirty.load(Ordering::Acquire);
        let mut out = [0.0f32; 8];
        // Nothing played yet: the device holds no sample of ours.
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert!(!dirty(&r));
        r.producer.push(&[0.5; 16]);
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert!(dirty(&r));

        // Muted with 6 ms (6 frames at 1 kHz) buffered in the device.
        r.control.muted.store(true, Ordering::Release);
        let played = r.clock.frames_played();
        let underruns = r.control.underruns.load(Ordering::Relaxed);
        let mut out = [9.0f32; 8];
        r.renderer
            .render(&mut out, Instant::now(), Duration::from_millis(6));
        assert_eq!(out, [0.0; 8], "muted: silence at once");
        assert!(dirty(&r), "the device still holds 6 frames of sound");
        // 4 more frames of silence: 2 frames of sound still ahead of them.
        r.renderer
            .render(&mut out, Instant::now(), Duration::from_millis(6));
        assert!(dirty(&r));
        r.renderer
            .render(&mut out, Instant::now(), Duration::from_millis(6));
        assert!(!dirty(&r), "only silence left in the device");
        // The ring, the clock and the counters were left alone.
        assert_eq!(r.clock.frames_played(), played);
        assert_eq!(r.control.underruns.load(Ordering::Relaxed), underruns);
        r.control.muted.store(false, Ordering::Release);
        let mut out = [0.0f32; 8];
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert_eq!(out, [0.5; 8], "the queued samples play once unmuted");
    }

    #[test]
    fn muted_without_reported_latency_still_waits_one_more_run() {
        let mut r = rig();
        r.producer.push(&[0.5; 4]);
        let mut out = [0.0f32; 4];
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        r.control.muted.store(true, Ordering::Release);
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert!(r.control.dirty.load(Ordering::Acquire));
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert!(!r.control.dirty.load(Ordering::Acquire));
    }
}
