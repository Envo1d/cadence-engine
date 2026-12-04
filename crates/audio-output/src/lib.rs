//! Sound card output for `cadence-engine`.
//!
//! [`AudioOutput`] opens a device through [`cpal`] (WASAPI shared mode on
//! Windows) and plays interleaved `f32` samples written into it from any
//! non-real-time thread:
//!
//! ```text
//!  decode thread                         audio callback (real-time)
//!  ─────────────                         ──────────────────────────
//!  AudioConverter ─► AudioWriter::write ─► RingConsumer ─► device buffer
//!                     (RingProducer)         │
//!                                            └─► ClockWriter ─► AudioClock
//! ```
//!
//! The callback never blocks, allocates or locks: it pops samples from a
//! lock-free ring, applies volume, converts to the device's sample type and
//! advances the [`AudioClock`]. When the ring runs dry it plays silence and
//! counts an underrun. Seeking is a [`flush`](AudioWriter::flush): the
//! callback discards everything written before the flush and restarts the
//! clock at the new position.
//!
//! The device's own mix format is used as is (on Windows that is what the
//! audio engine runs at, typically 48 kHz stereo); callers convert to it
//! with [`engine_audio::AudioConverter`]. See ADR 0006.

mod render;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use engine_audio::{AudioSink, RingProducer, sample_ring};
use engine_core::{Rational, Speed, Timestamp};
use engine_sync::{AudioClock, audio_clock};

use render::Renderer;

#[derive(Debug, thiserror::Error)]
pub enum OutputError {
    #[error("no audio output device available")]
    NoDevice,
    #[error("no output device matches {0:?}")]
    DeviceNotFound(String),
    #[error("device sample format {0} is not supported")]
    UnsupportedFormat(String),
    #[error("audio backend error: {0}")]
    Backend(String),
}

impl From<cpal::Error> for OutputError {
    fn from(e: cpal::Error) -> Self {
        Self::Backend(e.to_string())
    }
}

/// How to open the output.
#[derive(Clone, Debug)]
pub struct OutputConfig {
    /// Case-insensitive substring of the device name; `None` for the system default.
    pub device: Option<String>,
    /// Ring buffer length. Longer survives decoder hiccups better, shorter
    /// makes seeking and volume changes apply sooner. 200 ms by default.
    pub buffer: Duration,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            device: None,
            buffer: Duration::from_millis(200),
        }
    }
}

/// The format the device consumes. Everything written must be interleaved
/// `f32` in this rate and channel count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputFormat {
    pub sample_rate: u32,
    pub channels: u16,
    /// The device's native sample type; conversion from `f32` happens in the callback.
    pub device_sample: &'static str,
}

/// Counters for diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputStats {
    pub callbacks: u64,
    /// Callbacks that found less data than the device asked for, while
    /// playing and before [`AudioWriter::finish`].
    pub underruns: u64,
}

/// State shared between the controlling thread and the audio callback. All
/// fields are atomics so the callback never waits.
#[derive(Debug)]
pub(crate) struct Control {
    /// Incremented by every flush; the callback compares it with the last value it saw.
    pub(crate) flush_gen: AtomicU64,
    /// Producer position at the flush: samples before it are discarded.
    pub(crate) flush_mark: AtomicUsize,
    /// New clock base after the flush, in nanoseconds.
    pub(crate) flush_base_ns: AtomicI64,
    /// Incremented by every speed change; the callback stores the value it
    /// applied in `speed_ack`. Unequal: a change is pending.
    pub(crate) speed_gen: AtomicU64,
    pub(crate) speed_ack: AtomicU64,
    /// Producer position from which the pending speed applies.
    pub(crate) speed_mark: AtomicUsize,
    pub(crate) speed_bits: AtomicU32,
    pub(crate) volume_bits: AtomicU32,
    /// Set by `finish`: an empty ring is the end of the stream, not an underrun.
    pub(crate) ended: AtomicBool,
    /// Set by the callback once `ended` is set and the ring is empty.
    pub(crate) drained: AtomicBool,
    pub(crate) callbacks: AtomicU64,
    pub(crate) underruns: AtomicU64,
}

impl Control {
    pub(crate) fn new() -> Self {
        Self {
            flush_gen: AtomicU64::new(0),
            flush_mark: AtomicUsize::new(0),
            flush_base_ns: AtomicI64::new(0),
            speed_gen: AtomicU64::new(0),
            speed_ack: AtomicU64::new(0),
            speed_mark: AtomicUsize::new(0),
            speed_bits: AtomicU32::new(Speed::ONE.to_bits()),
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            ended: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            callbacks: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
        }
    }
}

/// Names of the available output devices of the default host.
pub fn list_devices() -> Result<Vec<String>, OutputError> {
    let host = cpal::default_host();
    Ok(host.output_devices()?.map(|d| d.to_string()).collect())
}

/// The control half of an open, initially paused audio output: play,
/// pause, volume, clock and diagnostics. Samples go in through the
/// [`AudioWriter`] returned alongside it by [`AudioOutput::open`], which can
/// live on another thread (the decoder's).
pub struct AudioOutput {
    // Declared first so it is dropped first: the callback (which owns the
    // ring consumer and the clock writer) stops before anything else goes.
    stream: cpal::Stream,
    control: Arc<Control>,
    clock: AudioClock,
    format: OutputFormat,
    device_name: String,
    host_name: &'static str,
    errors: mpsc::Receiver<cpal::Error>,
    playing: bool,
}

impl std::fmt::Debug for AudioOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioOutput")
            .field("device", &self.device_name)
            .field("host", &self.host_name)
            .field("format", &self.format)
            .field("playing", &self.playing)
            .finish()
    }
}

impl AudioOutput {
    /// Opens the device and builds a paused stream. Call [`play`](Self::play)
    /// after pre-filling some audio through the writer, to avoid an initial
    /// underrun.
    pub fn open(config: &OutputConfig) -> Result<(Self, AudioWriter), OutputError> {
        let host = cpal::default_host();
        let device = match &config.device {
            None => host.default_output_device().ok_or(OutputError::NoDevice)?,
            Some(wanted) => {
                let needle = wanted.to_lowercase();
                host.output_devices()?
                    .find(|d| d.to_string().to_lowercase().contains(&needle))
                    .ok_or_else(|| OutputError::DeviceNotFound(wanted.clone()))?
            }
        };
        let supported = device.default_output_config()?;
        let sample_format = supported.sample_format();
        let stream_config: cpal::StreamConfig = supported.into();
        let format = OutputFormat {
            sample_rate: stream_config.sample_rate,
            channels: stream_config.channels,
            device_sample: sample_format_name(sample_format),
        };

        let (writer, clock) = audio_clock(format.sample_rate)
            .ok_or_else(|| OutputError::Backend("device reported 0 Hz".into()))?;
        let ring_samples = (config.buffer.as_secs_f64()
            * f64::from(format.sample_rate)
            * f64::from(format.channels))
        .ceil() as usize;
        let (producer, consumer) = sample_ring(ring_samples);
        let control = Arc::new(Control::new());
        let renderer = Renderer::new(consumer, writer, Arc::clone(&control), format.channels);
        let (err_tx, errors) = mpsc::channel();

        let stream = match sample_format {
            SampleFormat::F32 => build::<f32>(&device, stream_config, renderer, err_tx),
            SampleFormat::F64 => build::<f64>(&device, stream_config, renderer, err_tx),
            SampleFormat::I16 => build::<i16>(&device, stream_config, renderer, err_tx),
            SampleFormat::I24 => build::<cpal::I24>(&device, stream_config, renderer, err_tx),
            SampleFormat::I32 => build::<i32>(&device, stream_config, renderer, err_tx),
            SampleFormat::U8 => build::<u8>(&device, stream_config, renderer, err_tx),
            SampleFormat::U16 => build::<u16>(&device, stream_config, renderer, err_tx),
            SampleFormat::U32 => build::<u32>(&device, stream_config, renderer, err_tx),
            SampleFormat::I8 => build::<i8>(&device, stream_config, renderer, err_tx),
            other => return Err(OutputError::UnsupportedFormat(format!("{other:?}"))),
        }?;
        // Some backends start streams as soon as they are built; we want an
        // explicit `play` after pre-filling.
        let _ = stream.pause();

        // The ring rounds up to a power of two; fill only what was asked
        // for, so the configured buffer is what is queued ahead of the
        // device (and how long a speed change takes to be heard).
        let channels = usize::from(format.channels.max(1));
        let limit = (ring_samples.div_ceil(channels) * channels).min(producer.capacity());
        let writer = AudioWriter {
            producer,
            limit,
            control: Arc::clone(&control),
            clock: clock.clone(),
            format,
            speed: Speed::ONE,
        };
        let output = Self {
            stream,
            control,
            clock,
            format,
            device_name: device.to_string(),
            host_name: host.id().name(),
            errors,
            playing: false,
        };
        Ok((output, writer))
    }

    pub fn format(&self) -> OutputFormat {
        self.format
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// The audio API in use, e.g. "WASAPI".
    pub fn host_name(&self) -> &'static str {
        self.host_name
    }

    /// The master clock driven by this output.
    pub fn clock(&self) -> &AudioClock {
        &self.clock
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn play(&mut self) -> Result<(), OutputError> {
        if !self.playing {
            // The clock stays held at the paused position until the first
            // callback reports real progress.
            self.stream.play()?;
            self.playing = true;
        }
        Ok(())
    }

    pub fn pause(&mut self) -> Result<(), OutputError> {
        if self.playing {
            self.stream.pause()?;
            self.clock.freeze(Instant::now());
            self.playing = false;
        }
        Ok(())
    }

    /// Linear gain applied in the callback, clamped to `0.0..=2.0`.
    pub fn set_volume(&self, volume: f32) {
        let v = if volume.is_finite() {
            volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.control
            .volume_bits
            .store(v.to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.control.volume_bits.load(Ordering::Relaxed))
    }

    /// `true` once the writer called `finish` and the callback has handed
    /// every sample to the device. The last samples are audible
    /// [`AudioClock::latency`] later; the clock accounts for that.
    pub fn is_drained(&self) -> bool {
        self.control.drained.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> OutputStats {
        OutputStats {
            callbacks: self.control.callbacks.load(Ordering::Relaxed),
            underruns: self.control.underruns.load(Ordering::Relaxed),
        }
    }

    /// The next error reported by the backend since the last call, e.g. the
    /// device was unplugged. Playback cannot continue after most of them.
    pub fn poll_error(&self) -> Option<OutputError> {
        self.errors.try_recv().ok().map(OutputError::from)
    }
}

/// The writing half of an [`AudioOutput`]: a lock-free queue into the
/// device callback. `Send`, so it can be moved to the decoding thread.
pub struct AudioWriter {
    producer: RingProducer,
    /// Most samples queued at once: the configured buffer length.
    limit: usize,
    control: Arc<Control>,
    clock: AudioClock,
    format: OutputFormat,
    /// The speed of the samples written last.
    speed: Speed,
}

impl std::fmt::Debug for AudioWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioWriter")
            .field("format", &self.format)
            .field("queued", &self.queued())
            .finish()
    }
}

impl AudioWriter {
    pub fn format(&self) -> OutputFormat {
        self.format
    }

    /// Writes as many samples as fit and returns how many were taken. Never
    /// blocks; the caller decides whether to wait and retry.
    pub fn write(&mut self, samples: &[f32]) -> usize {
        let n = samples.len().min(self.free());
        self.producer.push(&samples[..n])
    }

    /// Samples that [`write`](Self::write) would accept now.
    pub fn free(&self) -> usize {
        self.limit.saturating_sub(self.queued())
    }

    /// Samples queued in the ring (not yet handed to the device).
    pub fn queued(&self) -> usize {
        self.producer.capacity() - self.producer.free()
    }

    /// Most samples queued at once: the configured buffer length.
    pub fn capacity(&self) -> usize {
        self.limit
    }

    /// Discards everything written so far and restarts the clock at `position`.
    /// Samples written after this call are kept, so the caller can refill
    /// immediately. Until the callback applies the flush, the clock is held
    /// at `position`.
    pub fn flush(&mut self, position: Timestamp) {
        // Hold first: the callback's reset (which releases the hold) must
        // not be able to happen before it.
        self.clock.hold(position);
        let c = &*self.control;
        c.flush_mark
            .store(self.producer.written(), Ordering::Relaxed);
        c.flush_base_ns.store(
            position.rescale(Rational::NANOSECOND).ticks,
            Ordering::Relaxed,
        );
        c.ended.store(false, Ordering::Relaxed);
        c.drained.store(false, Ordering::Relaxed);
        // Release publishes mark and base together with the new generation.
        c.flush_gen.fetch_add(1, Ordering::Release);
    }

    /// The samples written from now on play at `speed` (see
    /// [`AudioSink::set_speed`]); the callback switches the clock to it when
    /// it reaches the first of them. `false` while the previous change is
    /// still on its way through the ring (at most the buffer length).
    pub fn set_speed(&mut self, speed: Speed) -> bool {
        if speed == self.speed {
            return true;
        }
        let c = &*self.control;
        let generation = c.speed_gen.load(Ordering::Relaxed);
        if c.speed_ack.load(Ordering::Acquire) != generation {
            return false;
        }
        c.speed_mark
            .store(self.producer.written(), Ordering::Relaxed);
        c.speed_bits.store(speed.to_bits(), Ordering::Relaxed);
        // Release publishes mark and speed together with the generation.
        c.speed_gen.store(generation + 1, Ordering::Release);
        self.speed = speed;
        true
    }

    /// Marks the end of the stream: once the ring drains, silence is expected
    /// and no longer counted as an underrun.
    pub fn finish(&mut self) {
        self.control.ended.store(true, Ordering::Release);
    }

    /// `true` after [`finish`](Self::finish) once every written sample has
    /// been handed to the device. The last of them are audible
    /// [`AudioClock::latency`] later.
    pub fn is_drained(&self) -> bool {
        self.control.ended.load(Ordering::Acquire) && self.queued() == 0
    }
}

impl AudioSink for AudioWriter {
    fn sample_rate(&self) -> u32 {
        self.format.sample_rate
    }

    fn channels(&self) -> u16 {
        self.format.channels
    }

    fn write(&mut self, samples: &[f32]) -> usize {
        AudioWriter::write(self, samples)
    }

    fn flush(&mut self, position: Timestamp) {
        AudioWriter::flush(self, position);
    }

    fn finish(&mut self) {
        AudioWriter::finish(self);
    }

    fn set_speed(&mut self, speed: Speed) -> bool {
        AudioWriter::set_speed(self, speed)
    }

    fn is_drained(&self) -> bool {
        AudioWriter::is_drained(self)
    }
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut renderer: Renderer,
    errors: mpsc::Sender<cpal::Error>,
) -> Result<cpal::Stream, OutputError>
where
    T: SizedSample + FromSample<f32>,
{
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
            let now = Instant::now();
            let ts = info.timestamp();
            let latency = ts.playback - ts.callback;
            renderer.render(data, now, latency);
        },
        move |err| {
            // A send only fails when the AudioOutput is gone, and then nobody cares.
            let _ = errors.send(err);
        },
        None,
    )?;
    Ok(stream)
}

fn sample_format_name(f: SampleFormat) -> &'static str {
    match f {
        SampleFormat::F32 => "f32",
        SampleFormat::F64 => "f64",
        SampleFormat::I16 => "i16",
        SampleFormat::I24 => "i24",
        SampleFormat::I32 => "i32",
        SampleFormat::U8 => "u8",
        SampleFormat::U16 => "u16",
        SampleFormat::U32 => "u32",
        SampleFormat::I8 => "i8",
        _ => "other",
    }
}
