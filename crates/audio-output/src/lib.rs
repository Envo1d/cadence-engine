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

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// Set with a flush when an idle output is handed to a new player: the
    /// callback also forgets the last speed and any pending change.
    pub(crate) reset_speed: AtomicBool,
    /// Set by [`AudioOutput::silence`]: the callback plays silence and
    /// leaves the ring alone.
    pub(crate) muted: AtomicBool,
    /// Set by the callback when it hands samples to the device; cleared
    /// once, muted, it has written enough silence after them that the
    /// device buffer holds nothing else. A stopped stream keeps what its
    /// device buffer holds and plays it when started again, so only a clean
    /// stream may be handed to another player.
    pub(crate) dirty: AtomicBool,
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
            reset_speed: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
        }
    }
}

/// The output [`AudioOutput::open_reusable`] left behind, if any.
static IDLE: Mutex<Option<AudioOutput>> = Mutex::new(None);

/// Longest a playing reusable output waits, when dropped, for its device
/// buffer to fill with silence (a few callback periods, normally 10-30 ms).
/// Past it the stream is closed instead of kept.
const SILENCE_TIMEOUT: Duration = Duration::from_millis(250);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Closes the idle output kept by [`AudioOutput::open_reusable`], if any,
/// releasing the device until the next open.
pub fn release_idle() {
    let idle = lock(&IDLE).take();
    if let Some(mut idle) = idle {
        idle.reusable = None;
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
    // `None` only while dropping.
    stream: Option<cpal::Stream>,
    control: Arc<Control>,
    clock: AudioClock,
    format: OutputFormat,
    device_name: String,
    host_name: &'static str,
    errors: mpsc::Receiver<cpal::Error>,
    playing: bool,
    /// Where the writer leaves its ring producer when it is dropped.
    returned: Arc<Mutex<Option<RingProducer>>>,
    /// Most samples the writer queues (the configured buffer).
    limit: usize,
    /// What it was opened with; set for an output from
    /// [`open_reusable`](Self::open_reusable), which is kept for reuse when
    /// dropped.
    reusable: Option<OutputConfig>,
    /// The backend reported an error: never reuse this stream.
    failed: AtomicBool,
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
        // Twice the buffer: after a flush the writer refills at once, while
        // the discarded samples still occupy the ring until the callback
        // skips them (on its next run, which while paused is only after
        // `play`).
        let (producer, consumer) = sample_ring(ring_samples.saturating_mul(2));
        let control = Arc::new(Control::new());
        let renderer = Renderer::new(
            consumer,
            writer,
            Arc::clone(&control),
            format.channels,
            format.sample_rate,
        );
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
        let output = Self {
            stream: Some(stream),
            control,
            clock,
            format,
            device_name: device.to_string(),
            host_name: host.id().name(),
            errors,
            playing: false,
            returned: Arc::new(Mutex::new(None)),
            limit,
            reusable: None,
            failed: AtomicBool::new(false),
        };
        let writer = output.writer(producer);
        Ok((output, writer))
    }

    /// Like [`open`](Self::open), but takes the output a previous
    /// `open_reusable` left behind when it was dropped, if it was opened with
    /// the same configuration and is still usable, and leaves this one
    /// behind in turn. Building a device stream costs about 10 ms (WASAPI
    /// activates and initialises an audio client); taking the idle one,
    /// well under one.
    ///
    /// The idle output is the same paused stream, rewound: queued samples
    /// discarded, clock held at zero, speed 1, volume 1, counters at zero.
    /// It is kept only if its [`AudioWriter`] was dropped first, the
    /// device reported no error (for the system default device, a change of
    /// default device is such an error) and none of its sound can still be
    /// heard: the device buffer survives a stop, so a playing output is
    /// muted until the device has played what it had queued (a few
    /// milliseconds; dropping waits for it), and one paused with sound
    /// still buffered is closed. One output is kept per process;
    /// [`release_idle`] closes it.
    pub fn open_reusable(config: &OutputConfig) -> Result<(Self, AudioWriter), OutputError> {
        let idle = lock(&IDLE).take();
        if let Some(mut idle) = idle {
            if idle.reusable.as_ref() == Some(config) {
                if let Some(reused) = idle.revive() {
                    return Ok(reused);
                }
            } else {
                idle.reusable = None;
            }
        }
        let (mut output, writer) = Self::open(config)?;
        output.reusable = Some(config.clone());
        Ok((output, writer))
    }

    /// Rewinds an idle output for a new user; `None` if it cannot be used.
    fn revive(mut self) -> Option<(Self, AudioWriter)> {
        let producer = lock(&self.returned).take();
        let Some(producer) = producer.filter(|_| self.errors.try_recv().is_err()) else {
            // Close it rather than leave it behind again.
            self.reusable = None;
            return None;
        };
        let c = &*self.control;
        c.volume_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
        c.callbacks.store(0, Ordering::Relaxed);
        c.underruns.store(0, Ordering::Relaxed);
        c.speed_bits.store(Speed::ONE.to_bits(), Ordering::Relaxed);
        c.muted.store(false, Ordering::Relaxed);
        // Published by the flush below (its generation store is Release).
        c.reset_speed.store(true, Ordering::Relaxed);
        let mut writer = self.writer(producer);
        writer.flush(Timestamp::new(0, Rational::NANOSECOND));
        self.playing = false;
        Some((self, writer))
    }

    fn writer(&self, producer: RingProducer) -> AudioWriter {
        let producer_written = producer.written();
        AudioWriter {
            producer: Some(producer),
            limit: self.limit,
            control: Arc::clone(&self.control),
            clock: self.clock.clone(),
            format: self.format,
            speed: Speed::ONE,
            flushed_at: producer_written,
            returned: Arc::clone(&self.returned),
        }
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
            if let Some(s) = &self.stream {
                s.play()?;
            }
            self.playing = true;
        }
        Ok(())
    }

    pub fn pause(&mut self) -> Result<(), OutputError> {
        if self.playing {
            if let Some(s) = &self.stream {
                s.pause()?;
            }
            self.clock.freeze(Instant::now());
            self.playing = false;
        }
        Ok(())
    }

    /// Stops the sound at once, for shutting down: from its next run the
    /// callback plays silence and leaves the queued samples, the clock and
    /// the counters alone. It lasts until the output is dropped. Call it
    /// before stopping whatever writes into the output (a player's decoder
    /// threads), so nothing more is heard while that winds down; dropping
    /// a playing reusable output does it too.
    pub fn silence(&self) {
        self.control.muted.store(true, Ordering::Release);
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
        let error = self.errors.try_recv().ok().map(OutputError::from);
        if error.is_some() {
            self.failed.store(true, Ordering::Relaxed);
        }
        error
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        let Some(config) = self.reusable.take() else {
            return;
        };
        let Some(stream) = self.stream.take() else {
            return;
        };
        // Keep only a healthy stream whose writer is gone; otherwise it
        // closes here.
        if lock(&self.returned).is_none()
            || self.failed.load(Ordering::Relaxed)
            || self.errors.try_recv().is_ok()
        {
            return;
        }
        // Stopping a stream does not empty the device buffer: whatever is
        // in it would be the first thing the next player plays. A playing
        // stream is muted until the device has taken everything queued
        // before the silence; one stopped with sound in its buffer is
        // closed.
        if self.playing {
            self.control.muted.store(true, Ordering::Release);
            let start = Instant::now();
            while self.control.dirty.load(Ordering::Acquire) && start.elapsed() < SILENCE_TIMEOUT {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        if stream.pause().is_err() || self.control.dirty.load(Ordering::Acquire) {
            return;
        }
        self.clock.freeze(Instant::now());
        let idle = AudioOutput {
            stream: Some(stream),
            control: Arc::clone(&self.control),
            clock: self.clock.clone(),
            format: self.format,
            device_name: std::mem::take(&mut self.device_name),
            host_name: self.host_name,
            errors: std::mem::replace(&mut self.errors, mpsc::channel().1),
            playing: false,
            returned: Arc::clone(&self.returned),
            limit: self.limit,
            reusable: Some(config),
            failed: AtomicBool::new(false),
        };
        let previous = lock(&IDLE).replace(idle);
        // Closed outside the lock, and not left behind again.
        if let Some(mut previous) = previous {
            previous.reusable = None;
        }
    }
}

/// The writing half of an [`AudioOutput`]: a lock-free queue into the
/// device callback. `Send`, so it can be moved to the decoding thread.
pub struct AudioWriter {
    // `None` only while dropping.
    producer: Option<RingProducer>,
    /// Most samples queued at once: the configured buffer length.
    limit: usize,
    control: Arc<Control>,
    clock: AudioClock,
    format: OutputFormat,
    /// The speed of the samples written last.
    speed: Speed,
    /// Producer position at the last flush; samples before it no longer
    /// count as queued.
    flushed_at: usize,
    /// Where the producer goes when this writer is dropped, so that a
    /// reusable [`AudioOutput`] can hand it to its next writer.
    returned: Arc<Mutex<Option<RingProducer>>>,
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
    fn producer(&self) -> &RingProducer {
        match &self.producer {
            Some(p) => p,
            None => unreachable!("producer taken before drop"),
        }
    }

    fn producer_mut(&mut self) -> &mut RingProducer {
        match &mut self.producer {
            Some(p) => p,
            None => unreachable!("producer taken before drop"),
        }
    }

    pub fn format(&self) -> OutputFormat {
        self.format
    }

    /// Writes as many samples as fit and returns how many were taken. Never
    /// blocks; the caller decides whether to wait and retry.
    pub fn write(&mut self, samples: &[f32]) -> usize {
        let n = samples.len().min(self.free());
        self.producer_mut().push(&samples[..n])
    }

    /// Samples that [`write`](Self::write) would accept now.
    pub fn free(&self) -> usize {
        self.limit
            .saturating_sub(self.queued())
            .min(self.producer().free())
    }

    /// Samples queued to play (not yet handed to the device), not counting
    /// those a [`flush`](Self::flush) discarded that the callback has not
    /// skipped yet.
    pub fn queued(&self) -> usize {
        let p = self.producer();
        (p.capacity() - p.free()).min(p.written().wrapping_sub(self.flushed_at))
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
        self.flushed_at = self.producer().written();
        c.flush_mark.store(self.flushed_at, Ordering::Relaxed);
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
            .store(self.producer().written(), Ordering::Relaxed);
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

impl Drop for AudioWriter {
    fn drop(&mut self) {
        if let Some(p) = self.producer.take() {
            *lock(&self.returned) = Some(p);
        }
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
