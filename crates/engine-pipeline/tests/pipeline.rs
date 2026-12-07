//! Pipeline behaviour with the shared fixtures, a fake video decoder (so the
//! tests run on every OS) and an in-memory audio sink.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine_audio::AudioSink;
use engine_codec::{BackendKind, DecoderBackend, DecoderOptions, Registry, VideoDecoder};
use engine_core::{Rational, Speed, Timestamp};
use engine_io::Source;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_pipeline::{Pipeline, PipelineConfig, PipelineError, Probe};
use engine_video::{FrameData, PixelFormat, VideoFrame};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

// ---- in-memory sink -------------------------------------------------------

#[derive(Debug, Default)]
struct SinkState {
    samples_since_flush: usize,
    flushes: Vec<Timestamp>,
    speeds: Vec<Speed>,
    finished: bool,
}

#[derive(Debug)]
struct MemorySink {
    state: Arc<Mutex<SinkState>>,
    /// `false`: refuse every write, like a sink that never drains.
    accept: bool,
}

impl AudioSink for MemorySink {
    fn sample_rate(&self) -> u32 {
        48_000
    }
    fn channels(&self) -> u16 {
        2
    }
    fn write(&mut self, samples: &[f32]) -> usize {
        if !self.accept {
            return 0;
        }
        if let Ok(mut s) = self.state.lock() {
            s.samples_since_flush += samples.len();
        }
        samples.len()
    }
    fn flush(&mut self, position: Timestamp) {
        if let Ok(mut s) = self.state.lock() {
            s.samples_since_flush = 0;
            s.flushes.push(position);
            s.finished = false;
        }
    }
    fn finish(&mut self) {
        if let Ok(mut s) = self.state.lock() {
            s.finished = true;
        }
    }
    fn is_drained(&self) -> bool {
        self.state.lock().is_ok_and(|s| s.finished)
    }
    fn set_speed(&mut self, speed: Speed) -> bool {
        if let Ok(mut s) = self.state.lock() {
            s.speeds.push(speed);
        }
        true
    }
}

// ---- fake video decoder ---------------------------------------------------

/// Emits a tiny frame per packet, reordered into presentation order with a
/// small delay, the way a real decoder handles B-frames.
#[derive(Debug)]
struct FakeBackend;

impl DecoderBackend for FakeBackend {
    fn name(&self) -> &'static str {
        "fake-video"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        matches!(codec, CodecId::H264 | CodecId::Hevc)
    }
    fn open_video(
        &self,
        stream: &StreamInfo,
        _: &DecoderOptions,
    ) -> engine_codec::Result<Box<dyn VideoDecoder>> {
        Ok(Box::new(FakeDecoder {
            time_base: stream.time_base,
            heap: BinaryHeap::new(),
            draining: false,
        }))
    }
}

#[derive(Debug)]
struct FakeDecoder {
    time_base: Rational,
    heap: BinaryHeap<Reverse<i64>>,
    draining: bool,
}

impl VideoDecoder for FakeDecoder {
    fn send_packet(&mut self, packet: &Packet) -> engine_codec::Result<()> {
        if let Some(p) = packet.pts {
            self.heap.push(Reverse(p));
        }
        Ok(())
    }
    fn receive_frame(&mut self) -> engine_codec::Result<Option<VideoFrame>> {
        if self.heap.len() <= 3 && !self.draining {
            return Ok(None);
        }
        Ok(self.heap.pop().map(|Reverse(pts)| VideoFrame {
            pts: Some(pts),
            time_base: self.time_base,
            width: 2,
            height: 2,
            format: PixelFormat::Nv12,
            color: Default::default(),
            data: FrameData::Cpu(Vec::new()),
        }))
    }
    fn send_eof(&mut self) -> engine_codec::Result<()> {
        self.draining = true;
        Ok(())
    }
    fn flush(&mut self) {
        self.heap.clear();
        self.draining = false;
    }
}

// ---- helpers --------------------------------------------------------------

fn open(name: &str, accept: bool) -> (Pipeline, Arc<Mutex<SinkState>>) {
    let state = Arc::new(Mutex::new(SinkState::default()));
    let mut registry = Registry::with_builtin();
    registry.register(FakeBackend);
    let config = PipelineConfig {
        registry,
        ..PipelineConfig::default()
    };
    let sink = MemorySink {
        state: Arc::clone(&state),
        accept,
    };
    match Pipeline::open(&Source::from(fixture(name)), config, Some(Box::new(sink))) {
        Ok(p) => (p, state),
        Err(e) => panic!("{name}: {e}"),
    }
}

fn secs(t: Option<Timestamp>) -> f64 {
    t.map_or(f64::NAN, Timestamp::as_secs_f64)
}

/// Takes frames until the decoder is done and the queue is empty.
fn drain_frames(p: &Pipeline) -> Vec<f64> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match p.take_next_frame() {
            Some(f) => out.push(secs(f.pts_timestamp())),
            None if p.video_decoded() && p.queued_frames() == 0 => return out,
            None => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    panic!("video did not finish; got {} frames", out.len());
}

fn wait(cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

// ---- tests ----------------------------------------------------------------

#[test]
fn audio_only_file_reaches_the_sink_resampled() {
    let (p, state) = open("sine-8k-s16.wav", true);
    assert!(p.video_stream().is_none());
    assert_eq!(p.audio_decoder().map(|a| a.backend), Some("pcm"));
    wait(|| p.audio_finished());
    let s = state.lock().map(|s| (s.samples_since_flush, s.finished));
    // 1 s of 8 kHz audio becomes exactly 1 s at 48 kHz, stereo.
    assert_eq!(s.ok(), Some((48_000 * 2, true)));
}

#[test]
fn audio_is_stretched_to_the_playback_speed() {
    let (p, state) = open("sine-8k-s16.wav", true);
    p.set_speed(Speed::new(2.0));
    assert_eq!(p.speed(), Speed::new(2.0));
    // Restart, so all of the audio goes through at the new speed.
    p.seek(Duration::ZERO);
    wait(|| p.audio_finished());
    let Ok(s) = state.lock() else {
        panic!("sink state");
    };
    assert_eq!(s.speeds, [Speed::new(2.0)]);
    // 1 s at 48 kHz stereo, played twice as fast: half a second.
    let frames = s.samples_since_flush / 2;
    assert!(frames.abs_diff(24_000) <= 2, "{frames} frames");
    assert!(s.finished);
}

#[test]
fn video_frames_arrive_in_presentation_order() {
    let (p, state) = open("h264-aac.mp4", true);
    assert_eq!(p.video_decoder().map(|v| v.backend), Some("fake-video"));
    let frames = drain_frames(&p);
    assert_eq!(frames.len(), 25);
    let decoder = p.video_decoder();
    assert_eq!(
        decoder.map(|d| (d.packets, d.frames, d.errors, d.pixel_format)),
        Some((25, 25, 0, Some(PixelFormat::Nv12)))
    );
    assert!(frames.windows(2).all(|w| w[0] < w[1]), "{frames:?}");
    assert!((frames[0] - 0.0).abs() < 1e-9);
    wait(|| p.audio_finished());
    // AAC pre-roll (negative timestamps) is trimmed: exactly 1 s remains.
    let n = state.lock().map(|s| s.samples_since_flush).unwrap_or(0);
    assert_eq!(n, 48_000 * 2);
}

#[test]
fn seek_is_exact_for_audio_and_video() {
    let (p, state) = open("h264-aac.mp4", true);
    // Let the pipeline get going, then jump.
    std::thread::sleep(Duration::from_millis(20));
    let generation = p.generation();
    p.seek(Duration::from_millis(500));
    assert_eq!(p.generation(), generation + 1);
    let frames = drain_frames(&p);
    // 25 fps: frames at 0.48 and 0.52 straddle the target; 0.48 is on
    // screen at 0.5 s, so it comes first, then everything after.
    assert!((frames[0] - 0.48).abs() < 1e-6, "{frames:?}");
    assert_eq!(frames.len(), 13);
    wait(|| p.audio_finished());
    let (n, flushes) = state
        .lock()
        .map(|s| (s.samples_since_flush, s.flushes.clone()))
        .unwrap_or_default();
    assert!(
        flushes
            .last()
            .is_some_and(|t| (t.as_secs_f64() - 0.5).abs() < 1e-9)
    );
    // Half a second remains after the target.
    assert_eq!(n, 24_000 * 2);
}

#[test]
fn take_due_frame_drops_late_frames() {
    let (p, _state) = open("h264-aac.mp4", true);
    wait(|| p.queued_frames() >= 4);
    let Some(ms) = Rational::new(1, 1000) else {
        panic!("rational");
    };
    // Nothing due before the first frame.
    assert!(
        p.take_due_frame(Timestamp::new(-10, ms), Duration::ZERO)
            .is_none()
    );
    // At 100 ms the frames at 0, 40 and 80 ms are due: show 80, drop two.
    let due = p.take_due_frame(Timestamp::new(100, ms), Duration::ZERO);
    let (frame, dropped) = due.unwrap_or_else(|| panic!("no frame due"));
    assert!((secs(frame.pts_timestamp()) - 0.08).abs() < 1e-9);
    assert_eq!(dropped, 2);
}

#[test]
fn drop_never_hangs_with_full_queues() {
    // The sink never accepts audio and nobody takes frames, so every
    // thread ends up blocked on backpressure.
    let (p, _state) = open("h264-aac.mp4", false);
    wait(|| p.queued_frames() >= 4);
    std::thread::sleep(Duration::from_millis(50));
    let start = Instant::now();
    drop(p);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn repeated_seeks_settle_on_the_last_one() {
    let (p, state) = open("hevc-mp3.mkv", true);
    for ms in [800, 100, 600, 300] {
        p.seek(Duration::from_millis(ms));
    }
    let frames = drain_frames(&p);
    assert!((frames[0] - 0.28).abs() < 1e-6, "{frames:?}");
    wait(|| p.audio_finished());
    let last = state
        .lock()
        .ok()
        .and_then(|s| s.flushes.last().map(|t| t.as_secs_f64()));
    assert!(last.is_some_and(|t| (t - 0.3).abs() < 1e-9), "{last:?}");
}

/// The waker fires once until re-armed, however many frames arrive.
#[test]
fn waker_coalesces_until_rearmed() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (p, _) = open("h264-aac.mp4", true);
    let count = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&count);
    p.set_waker(Some(Arc::new(move || {
        c.fetch_add(1, Ordering::SeqCst);
    })));
    wait(|| p.queued_frames() > 0);
    // Setting it wakes once; frames arriving afterwards do not wake again.
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    // Consumer step: re-arm, then empty the queue; the next frame wakes.
    p.rearm_waker();
    while p.take_next_frame().is_some() {}
    wait(|| count.load(Ordering::SeqCst) == 2);
    p.set_waker(None);
}

// ---- probe, prepare, start ------------------------------------------------

#[test]
fn probe_reports_streams_before_any_decoder_opens() {
    let source = Source::from(fixture("sine.flac"));
    let probe = Probe::open(&source).unwrap_or_else(|e| panic!("{e}"));
    assert!(probe.audio_stream().is_some());
    assert!(probe.video_stream().is_none());
    assert_eq!(probe.source(), &source);
}

#[test]
fn prepared_audio_without_a_sink_is_dropped() {
    let probe =
        Probe::open(&Source::from(fixture("h264-aac.mp4"))).unwrap_or_else(|e| panic!("{e}"));
    let mut registry = Registry::with_builtin();
    registry.register(FakeBackend);
    let config = PipelineConfig {
        registry,
        ..PipelineConfig::default()
    };
    let prepared = probe.prepare(config).unwrap_or_else(|e| panic!("{e}"));
    assert!(prepared.audio_stream().is_some());
    let pipeline = prepared.start(None).unwrap_or_else(|e| panic!("{e}"));
    assert!(pipeline.audio_stream().is_none());
    assert!(pipeline.video_stream().is_some());
}

#[test]
fn audio_only_file_without_a_sink_has_nothing_to_play() {
    let prepared = Probe::open(&Source::from(fixture("sine.flac")))
        .and_then(|p| p.prepare(PipelineConfig::default()))
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(matches!(
        prepared.start(None),
        Err(PipelineError::NothingToPlay(_))
    ));
}
