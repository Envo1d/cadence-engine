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
use engine_core::{Rational, Timestamp};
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
    seen_gen: u64,
    scratch: Box<[f32]>,
}

impl Renderer {
    pub(crate) fn new(
        consumer: RingConsumer,
        clock: ClockWriter,
        control: Arc<Control>,
        channels: u16,
    ) -> Self {
        let channels = usize::from(channels.max(1));
        // A whole number of frames, so a pass never splits one.
        let scratch_len = (SCRATCH / channels).max(1) * channels;
        Self {
            consumer,
            clock,
            control,
            channels,
            seen_gen: 0,
            scratch: vec![0.0; scratch_len].into_boxed_slice(),
        }
    }

    /// Fills `out` (interleaved device samples) from the ring.
    pub(crate) fn render<T>(&mut self, out: &mut [T], now: Instant, latency: Duration)
    where
        T: Sample + FromSample<f32>,
    {
        let c = Arc::clone(&self.control);
        c.callbacks.fetch_add(1, Ordering::Relaxed);
        self.apply_flush();

        let volume = f32::from_bits(c.volume_bits.load(Ordering::Relaxed));
        // Only whole frames are taken from the ring, so channels never shift.
        let wanted = out.len() - out.len() % self.channels;
        let mut filled = 0;
        while filled < wanted {
            let n = (wanted - filled).min(self.scratch.len());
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
        self.clock.advance(frames, now, latency);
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
            renderer: Renderer::new(consumer, writer, Arc::clone(&control), 2),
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
        let mut renderer = Renderer::new(consumer, writer, control, 2);
        let data: Vec<f32> = (0..10_000).map(|i| (i % 100) as f32 / 100.0).collect();
        assert_eq!(producer.push(&data), 10_000);
        let mut out = vec![0.0f32; 10_000];
        renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert_eq!(out, data);
        assert_eq!(clock.frames_played(), 5_000);
    }

    #[test]
    fn partial_trailing_frame_is_never_split() {
        let mut r = rig();
        r.producer.push(&[0.1, 0.2, 0.3]);
        let mut out = [0.0f32; 3];
        r.renderer.render(&mut out, Instant::now(), Duration::ZERO);
        assert_eq!(out, [0.1, 0.2, 0.0]);
    }
}
