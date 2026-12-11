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
use engine_pipeline::{Pipeline, PipelineConfig, PipelineError, Probe, SeekMode};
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
    /// What was written since the last flush (48 kHz stereo).
    data: Vec<f32>,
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
            s.data.extend_from_slice(samples);
        }
        samples.len()
    }
    fn flush(&mut self, position: Timestamp) {
        if let Ok(mut s) = self.state.lock() {
            s.samples_since_flush = 0;
            s.data.clear();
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
#[derive(Debug, Default)]
struct FakeBackend {
    /// Presentation times of the packets sent since the last flush.
    sent: Arc<Mutex<Vec<i64>>>,
}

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
            sent: Arc::clone(&self.sent),
            time_base: stream.time_base,
            heap: BinaryHeap::new(),
            draining: false,
        }))
    }
}

#[derive(Debug)]
struct FakeDecoder {
    sent: Arc<Mutex<Vec<i64>>>,
    time_base: Rational,
    heap: BinaryHeap<Reverse<i64>>,
    draining: bool,
}

impl VideoDecoder for FakeDecoder {
    fn send_packet(&mut self, packet: &Packet) -> engine_codec::Result<()> {
        if let Some(p) = packet.pts {
            if let Ok(mut s) = self.sent.lock() {
                s.push(p);
            }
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
        if let Ok(mut s) = self.sent.lock() {
            s.clear();
        }
        self.heap.clear();
        self.draining = false;
    }
}

// ---- helpers --------------------------------------------------------------

fn open(name: &str, accept: bool) -> (Pipeline, Arc<Mutex<SinkState>>) {
    let state = Arc::new(Mutex::new(SinkState::default()));
    let mut registry = Registry::with_builtin();
    registry.register(FakeBackend::default());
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
fn seek_skips_disposable_pictures_before_the_target() {
    let backend = FakeBackend::default();
    let sent = Arc::clone(&backend.sent);
    let mut config = PipelineConfig::default();
    config.registry.register(backend);
    let (p, _state) = open_with("h264-aac.mp4", config);
    std::thread::sleep(Duration::from_millis(20));
    // Keyframe at 0.40 s. With x264's B-pyramid the first B-frame of each
    // pair is a reference; the second (0.48 and 0.60) is not, and ends at
    // least a frame before 0.78 s.
    p.seek(Duration::from_millis(780));
    let frames = drain_frames(&p);
    // The picture is exactly as without skipping: 0.76 covers the target.
    let expected = [0.76, 0.8, 0.84, 0.88, 0.92, 0.96];
    assert_eq!(frames.len(), expected.len(), "{frames:?}");
    assert!(
        frames
            .iter()
            .zip(expected)
            .all(|(a, b)| (a - b).abs() < 1e-6),
        "{frames:?}"
    );
    // The file's time base is 1/12800.
    let mut ms: Vec<i64> = sent
        .lock()
        .map(|s| s.iter().map(|&t| t * 1000 / 12_800).collect())
        .unwrap_or_default();
    ms.sort_unstable();
    // The B-frame at 0.72 is not a reference either, but ends too close to
    // the target to be left out.
    assert_eq!(
        ms,
        [
            400, 440, 520, 560, 640, 680, 720, 760, 800, 840, 880, 920, 960
        ]
    );
}

#[test]
fn keyframe_seeks_land_on_keyframes() {
    // Keyframes at 0.0, 0.4 and 0.8 s; 25 fps, 1 s.
    let (p, state) = open("h264-aac.mp4", true);
    let flushed = || {
        state
            .lock()
            .ok()
            .and_then(|s| s.flushes.last().map(|t| t.as_secs_f64()))
    };
    let cases = [
        (700, SeekMode::PreviousKeyframe, 0.4, 15),
        (500, SeekMode::NextKeyframe, 0.8, 5),
        (800, SeekMode::NextKeyframe, 0.8, 5),
        // No keyframe after 0.9 s: exact, 0.88 is on screen at 0.9.
        (900, SeekMode::NextKeyframe, 0.88, 3),
        (700, SeekMode::Exact, 0.68, 8),
    ];
    for (ms, mode, first, count) in cases {
        p.seek_with(Duration::from_millis(ms), mode);
        let frames = drain_frames(&p);
        assert!(
            (frames[0] - first).abs() < 1e-6 && frames.len() == count,
            "{ms} ms {mode:?}: {frames:?}"
        );
        // The sound starts where the picture does (the exact case keeps
        // the target, between two frames).
        wait(|| p.audio_finished());
        let expected = if mode == SeekMode::Exact || ms == 900 {
            ms as f64 / 1000.0
        } else {
            first
        };
        let at = flushed().unwrap_or(f64::NAN);
        assert!(
            (at - expected).abs() < 1e-6,
            "{ms} ms {mode:?}: flushed at {at}"
        );
    }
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
    registry.register(FakeBackend::default());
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

// ---- audio tracks ---------------------------------------------------------

fn open_with(name: &str, config: PipelineConfig) -> (Pipeline, Arc<Mutex<SinkState>>) {
    let state = Arc::new(Mutex::new(SinkState::default()));
    let sink = MemorySink {
        state: Arc::clone(&state),
        accept: true,
    };
    let mut config = config;
    config.registry.register(FakeBackend::default());
    match Pipeline::open(&Source::from(fixture(name)), config, Some(Box::new(sink))) {
        Ok(p) => (p, state),
        Err(e) => panic!("{name}: {e}"),
    }
}

/// The sink's audio since the last flush: (seconds, frequency of the left
/// channel from its zero crossings).
fn heard(state: &Mutex<SinkState>) -> (f64, f64) {
    let Ok(s) = state.lock() else {
        panic!("sink state");
    };
    let left: Vec<f32> = s.data.iter().step_by(2).copied().collect();
    let crossings = left
        .windows(2)
        .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
        .count();
    let secs = left.len() as f64 / 48_000.0;
    (secs, crossings as f64 / 2.0 / secs.max(1e-9))
}

fn last_flush(state: &Mutex<SinkState>) -> Option<f64> {
    state
        .lock()
        .ok()
        .and_then(|s| s.flushes.last().map(|t| t.as_secs_f64()))
}

#[test]
fn audio_tracks_are_listed_and_the_default_one_plays() {
    for name in ["multi-audio.mkv", "multi-audio.mp4"] {
        let (p, state) = open(name, true);
        let tracks: Vec<_> = p
            .audio_tracks()
            .iter()
            .map(|t| {
                (
                    t.id,
                    t.language.as_deref(),
                    t.sample_rate,
                    t.channels,
                    t.is_default,
                    t.supported,
                )
            })
            .collect();
        assert_eq!(
            tracks,
            [
                (1, Some("eng"), 44_100, 2, true, true),
                (2, Some("rus"), 48_000, 1, false, true)
            ],
            "{name}"
        );
        assert_eq!(p.audio_tracks()[1].label(), "rus · Russian Mono · AAC 1ch");
        assert_eq!(p.audio_stream().map(|s| s.index), Some(1), "{name}");
        wait(|| p.audio_finished());
        let (secs, hz) = heard(&state);
        assert!((secs - 1.0).abs() < 0.03, "{name}: {secs} s");
        assert!((400.0..480.0).contains(&hz), "{name}: {hz} Hz");
    }
}

#[test]
fn preferred_language_picks_the_track_at_open() {
    let config = PipelineConfig {
        audio_language: Some("rus".into()),
        ..PipelineConfig::default()
    };
    let (p, state) = open_with("multi-audio.mkv", config);
    assert_eq!(p.audio_stream().map(|s| s.index), Some(2));
    wait(|| p.audio_finished());
    let (_, hz) = heard(&state);
    assert!((830.0..930.0).contains(&hz), "{hz} Hz");
    // A language the file lacks falls back to the default track.
    let config = PipelineConfig {
        audio_language: Some("fre".into()),
        ..PipelineConfig::default()
    };
    let (p, _) = open_with("multi-audio.mp4", config);
    assert_eq!(p.audio_stream().map(|s| s.index), Some(1));
}

#[test]
fn switching_the_audio_track_restarts_at_the_position_with_the_new_stream() {
    for name in ["multi-audio.mkv", "multi-audio.mp4"] {
        let (mut p, state) = open(name, true);
        // Played to the end first: switching after EOF must work too.
        wait(|| p.audio_finished());
        let switch = match p.open_audio_track(2) {
            Ok(s) => s,
            Err(e) => panic!("{name}: {e}"),
        };
        assert_eq!(switch.stream().index, 2);
        let generation = p.generation();
        p.switch_audio(switch, Duration::from_millis(500));
        assert_eq!(p.generation(), generation + 1);
        assert_eq!(p.audio_stream().map(|s| s.index), Some(2));
        let decoder = p.audio_decoder();
        assert_eq!(decoder.map(|d| (d.packets, d.frames)), Some((0, 0)));
        wait(|| p.audio_finished());
        assert_eq!(last_flush(&state), Some(0.5), "{name}");
        let (secs, hz) = heard(&state);
        assert!((secs - 0.5).abs() < 0.03, "{name}: {secs} s");
        assert!((830.0..930.0).contains(&hz), "{name}: {hz} Hz");
        // Video restarted at the position too: the frame showing at 0.5 s.
        let frames = drain_frames(&p);
        assert_eq!(frames.first().copied(), Some(0.48), "{name}: {frames:?}");
    }
}

#[test]
fn rapid_switches_and_seeks_settle_on_the_last_track() {
    let (mut p, state) = open("multi-audio.mkv", true);
    for (id, at) in [(2, 100), (1, 200), (2, 300)] {
        let switch = p.open_audio_track(id).unwrap_or_else(|e| panic!("{e}"));
        p.switch_audio(switch, Duration::from_millis(at));
    }
    // A plain seek right after must keep the last switch.
    p.seek(Duration::from_millis(400));
    wait(|| p.audio_finished());
    assert_eq!(last_flush(&state), Some(0.4));
    let (secs, hz) = heard(&state);
    assert!((secs - 0.6).abs() < 0.03, "{secs} s");
    assert!((830.0..930.0).contains(&hz), "{hz} Hz");
    // And back to the first track.
    let switch = p.open_audio_track(1).unwrap_or_else(|e| panic!("{e}"));
    p.switch_audio(switch, Duration::ZERO);
    wait(|| p.audio_finished());
    let (_, hz) = heard(&state);
    assert!((400.0..480.0).contains(&hz), "{hz} Hz");
}

#[test]
fn unknown_or_unplayable_audio_tracks_are_refused() {
    let (p, _) = open("multi-audio.mkv", true);
    // Stream 0 is the video, 9 does not exist.
    for id in [0, 9] {
        assert!(matches!(
            p.open_audio_track(id),
            Err(PipelineError::UnknownAudioTrack(i)) if i == id
        ));
    }
    // Without a sink nothing plays audio, so there is nothing to switch.
    let mut registry = Registry::with_builtin();
    registry.register(FakeBackend::default());
    let config = PipelineConfig {
        registry,
        ..PipelineConfig::default()
    };
    let p = Pipeline::open(&Source::from(fixture("multi-audio.mkv")), config, None)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(p.audio_tracks().len(), 2);
    assert!(matches!(p.open_audio_track(2), Err(PipelineError::NoAudio)));
    // A registry without an AAC decoder: listed, but not supported.
    let mut registry = Registry::new();
    registry.register(FakeBackend::default());
    let config = PipelineConfig {
        registry,
        ..PipelineConfig::default()
    };
    let p = Pipeline::open(&Source::from(fixture("multi-audio.mp4")), config, None)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(p.audio_tracks().iter().all(|t| !t.supported));
}
