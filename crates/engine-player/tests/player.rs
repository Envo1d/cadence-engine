//! Player behaviour without an audio device (system clock) and with a fake
//! video decoder, so it runs on every OS.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use engine_codec::{BackendKind, DecoderBackend, DecoderOptions, Registry, VideoDecoder};
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_player::{
    AudioMode, PipelineError, Player, PlayerConfig, PlayerError, PlayerEvent, PlayerState,
    START_TIMEOUT, SeekMode, Source, SubtitleSource,
};
use engine_video::{FrameData, PixelFormat, VideoFrame};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

/// One frame per packet, sorted by timestamp with a two-frame delay.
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
        options: &DecoderOptions,
    ) -> engine_codec::Result<Box<dyn VideoDecoder>> {
        // Lets a test check that the configured thread count arrives here.
        if options.threads.is_some_and(|n| n.get() == 13) {
            return Err(engine_codec::DecodeError::Unsupported(
                "13 threads requested".into(),
            ));
        }
        Ok(Box::new(FakeDecoder {
            time_base: stream.time_base,
            pending: Vec::new(),
            draining: false,
        }))
    }
}

#[derive(Debug)]
struct FakeDecoder {
    time_base: Rational,
    pending: Vec<i64>,
    draining: bool,
}

impl VideoDecoder for FakeDecoder {
    fn send_packet(&mut self, packet: &Packet) -> engine_codec::Result<()> {
        self.pending.extend(packet.pts);
        self.pending.sort_unstable_by(|a, b| b.cmp(a));
        Ok(())
    }
    fn receive_frame(&mut self) -> engine_codec::Result<Option<VideoFrame>> {
        if self.pending.len() <= 2 && !self.draining {
            return Ok(None);
        }
        Ok(self.pending.pop().map(|pts| VideoFrame {
            pts: Some(pts),
            time_base: self.time_base,
            width: 64,
            height: 48,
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
        self.pending.clear();
        self.draining = false;
    }
}

fn fake_registry() -> Registry {
    let mut registry = Registry::with_builtin();
    registry.register(FakeBackend);
    registry
}

fn silent() -> PlayerConfig {
    PlayerConfig {
        audio: AudioMode::Disabled,
        ..PlayerConfig::default()
    }
}

fn open(name: &str) -> Player {
    Player::open_with_registry(fixture(name), silent(), fake_registry())
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn frame_secs(p: &Player) -> f64 {
    p.current_frame()
        .and_then(VideoFrame::pts_timestamp)
        .map_or(f64::NAN, |t| t.as_secs_f64())
}

/// The next event other than `FrameReady`.
fn next_non_frame_event(p: &mut Player) -> Option<PlayerEvent> {
    std::iter::from_fn(|| p.poll_event()).find(|e| !matches!(e, PlayerEvent::FrameReady { .. }))
}

/// Calls `update` like a 250 Hz display until `cond` holds.
fn run_until(p: &mut Player, cond: impl Fn(&Player) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cond(p) {
        assert!(Instant::now() < deadline, "timed out in {:?}", p.state());
        p.update();
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[test]
fn opens_paused_and_previews_first_frame() {
    let mut p = open("h264-aac.mp4");
    assert_eq!(p.state(), PlayerState::Paused);
    assert!(!p.has_audio_output());
    run_until(&mut p, |p| p.current_frame().is_some());
    assert_eq!(frame_secs(&p), 0.0);
    assert_eq!(p.video_size(), Some((64, 48)));
    // Paused: time does not move.
    std::thread::sleep(Duration::from_millis(50));
    p.update();
    assert_eq!(p.position(), Duration::ZERO);
    assert_eq!(frame_secs(&p), 0.0);
}

#[test]
fn plays_in_sync_with_the_clock_to_the_end() {
    let mut p = open("h264-aac.mp4");
    assert!(p.play().is_ok());
    let mut max_lag: f64 = 0.0;
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline);
        p.update();
        if p.current_frame().is_some() {
            // The frame on screen is never ahead of the clock and at most
            // one frame interval (+ scheduling slack) behind it.
            let lag = p.position().as_secs_f64() - frame_secs(&p);
            assert!(lag > -0.005, "frame ahead of clock by {lag}");
            max_lag = max_lag.max(lag);
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    assert!(max_lag < 0.04 + 0.03, "max lag {max_lag}");
    assert_eq!(next_non_frame_event(&mut p), Some(PlayerEvent::Ended));
    assert!((frame_secs(&p) - 0.96).abs() < 1e-9);
    assert_eq!(p.position(), Duration::from_secs(1));
    let stats = p.stats();
    assert!(stats.frames_shown >= 20, "{stats:?}");
}

#[test]
fn seek_while_paused_shows_target_frame() {
    let mut p = open("h264-aac.mp4");
    run_until(&mut p, |p| p.current_frame().is_some());
    p.seek(Duration::from_millis(500));
    assert_eq!(p.position(), Duration::from_millis(500));
    run_until(&mut p, |p| (frame_secs(p) - 0.48).abs() < 1e-9);
    assert_eq!(p.state(), PlayerState::Paused);
}

#[test]
fn keyframe_seeks_move_the_position_to_the_keyframe() {
    // Keyframes at 0.0, 0.4 and 0.8 s.
    let mut p = open("h264-aac.mp4");
    run_until(&mut p, |p| p.current_frame().is_some());
    p.seek_by_with(0.5, SeekMode::NextKeyframe);
    run_until(&mut p, |p| (frame_secs(p) - 0.8).abs() < 1e-9);
    assert_eq!(p.position(), Duration::from_millis(800));
    p.seek_by_with(-0.1, SeekMode::PreviousKeyframe);
    run_until(&mut p, |p| (frame_secs(p) - 0.4).abs() < 1e-9);
    assert_eq!(p.position(), Duration::from_millis(400));
    // Playing on from the keyframe.
    assert!(p.play().is_ok());
    run_until(&mut p, |p| frame_secs(p) > 0.5);
    assert!(p.position() > Duration::from_millis(500));
}

#[test]
fn play_after_end_restarts() {
    let mut p = open("h264-aac.mp4");
    p.seek(Duration::from_millis(900));
    assert!(p.play().is_ok());
    run_until(&mut p, |p| p.state() == PlayerState::Ended);
    assert!(p.play().is_ok());
    assert_eq!(p.state(), PlayerState::Playing);
    assert!(p.position() < Duration::from_millis(100));
    run_until(&mut p, |p| frame_secs(p) < 0.1);
}

#[test]
fn seek_clamps_to_duration_and_relative_seeks_floor_at_zero() {
    let mut p = open("h264-aac.mp4");
    p.seek(Duration::from_secs(60));
    assert_eq!(p.position(), Duration::from_secs(1));
    p.seek_by(-10.0);
    assert_eq!(p.position(), Duration::ZERO);
}

#[test]
fn audio_only_file_with_audio_disabled_is_an_error() {
    let config = PlayerConfig {
        audio: AudioMode::Disabled,
        ..PlayerConfig::default()
    };
    assert!(Player::open(fixture("sine-8k-s16.wav"), config).is_err());
}

#[test]
fn opens_an_explicit_file_source() {
    let source = Source::file(fixture("h264-aac.mp4"));
    let p = Player::open_with_registry(&source, silent(), fake_registry());
    assert!(p.is_ok_and(|p| p.video_stream().is_some()));
}

#[test]
fn missing_file_is_an_error() {
    let source = Source::file(fixture("does-not-exist.mkv"));
    assert!(Player::open_with_registry(source, silent(), fake_registry()).is_err());
}

#[test]
fn decoder_threads_reach_the_backend() {
    let config = PlayerConfig {
        decoder_threads: NonZeroUsize::new(13),
        ..silent()
    };
    // The fake backend refuses 13 threads, so the video stream is skipped
    // (the file has audio, but audio output is disabled): nothing to play.
    assert!(Player::open_with_registry(fixture("h264-aac.mp4"), config, fake_registry()).is_err());
}

#[test]
fn queue_sizes_are_configurable() {
    let config = PlayerConfig {
        frame_queue: 1,
        packet_queue: 2,
        ..silent()
    };
    let mut p = Player::open_with_registry(fixture("h264-aac.mp4"), config, fake_registry())
        .unwrap_or_else(|e| panic!("{e}"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.current_frame().is_none() && Instant::now() < deadline {
        p.update();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(p.current_frame().is_some());
}

/// A "hardware" decoder that accepts the stream but fails on every picture.
#[derive(Debug)]
struct BrokenHardware;

#[derive(Debug)]
struct BrokenDecoder;

impl DecoderBackend for BrokenHardware {
    fn name(&self) -> &'static str {
        "broken-hw"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Hardware
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::H264
    }
    fn open_video(
        &self,
        _: &StreamInfo,
        _: &DecoderOptions,
    ) -> engine_codec::Result<Box<dyn VideoDecoder>> {
        Ok(Box::new(BrokenDecoder))
    }
}

impl VideoDecoder for BrokenDecoder {
    fn send_packet(&mut self, _: &Packet) -> engine_codec::Result<()> {
        Ok(())
    }
    fn receive_frame(&mut self) -> engine_codec::Result<Option<VideoFrame>> {
        Err(engine_codec::DecodeError::Backend {
            backend: "broken-hw",
            message: "CopyDecodedFrame failed".into(),
        })
    }
    fn send_eof(&mut self) -> engine_codec::Result<()> {
        Ok(())
    }
    fn flush(&mut self) {}
}

#[test]
fn failing_hardware_decoder_falls_back_and_plays_every_frame() {
    let mut registry = fake_registry();
    registry.register(BrokenHardware);
    let mut p = Player::open_with_registry(fixture("h264-aac.mp4"), silent(), registry)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(p.play().is_ok());
    let mut shown = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline, "did not finish");
        if p.update() {
            shown.push(frame_secs(&p));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let events: Vec<_> = std::iter::from_fn(|| next_non_frame_event(&mut p)).collect();
    assert!(
        matches!(
            events.first(),
            Some(PlayerEvent::DecoderChanged {
                from: "broken-hw",
                to: "fake-video",
                ..
            })
        ),
        "{events:?}"
    );
    assert_eq!(p.video_decoder().map(|d| d.backend), Some("fake-video"));
    // Nothing lost or repeated across the switch.
    assert!(shown.windows(2).all(|w| w[0] < w[1]), "{shown:?}");
    assert_eq!(shown.first().copied(), Some(0.0));
    assert!((frame_secs(&p) - 0.96).abs() < 1e-9);
    assert_eq!(p.stats().frames_dropped + p.stats().frames_shown, 25);
}

/// A paused player needs no polling: the waker reports the first frame
/// after opening and after a seek.
#[test]
fn waker_delivers_previews_while_paused() {
    let mut p = open("h264-aac.mp4");
    let (tx, rx) = std::sync::mpsc::channel();
    p.set_waker(Some(std::sync::Arc::new(move || {
        let _ = tx.send(());
    })));
    let wait_for = |p: &mut Player, cond: &dyn Fn(&Player) -> bool| {
        while !cond(p) {
            assert!(
                rx.recv_timeout(Duration::from_secs(2)).is_ok(),
                "no wake-up while waiting in {:?}",
                p.state()
            );
            p.update();
            assert_eq!(p.next_wakeup(), None, "a paused player needs no timer");
        }
    };
    wait_for(&mut p, &|p| p.current_frame().is_some());
    assert_eq!(frame_secs(&p), 0.0);
    p.seek(Duration::from_millis(500));
    wait_for(&mut p, &|p| (frame_secs(p) - 0.48).abs() < 1e-9);
}

/// Driven only by `next_wakeup` and the waker, playback stays in sync and
/// reaches the end with far fewer `update` calls than a display loop.
#[test]
fn next_wakeup_paces_playback() {
    let mut p = open("h264-aac.mp4");
    let (tx, rx) = std::sync::mpsc::channel();
    p.set_waker(Some(std::sync::Arc::new(move || {
        let _ = tx.send(());
    })));
    assert!(p.play().is_ok());
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut updates, mut max_lag) = (0, 0f64);
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline, "did not finish");
        p.update();
        updates += 1;
        if p.current_frame().is_some() {
            let lag = p.position().as_secs_f64() - frame_secs(&p);
            assert!(lag > -0.005, "frame ahead of clock by {lag}");
            max_lag = max_lag.max(lag);
        }
        match p.next_wakeup() {
            Some(wait) => {
                assert!(wait <= Duration::from_millis(100));
                // A wake-up (new frame after an underrun, end) cuts it short.
                let _ = rx.recv_timeout(wait);
            }
            None => assert_eq!(p.state(), PlayerState::Ended),
        }
    }
    // 25 fps for 1 s: about one update per frame, not one per display refresh.
    assert!(updates < 120, "{updates} updates");
    assert!(max_lag < 0.04 + 0.03, "max lag {max_lag}");
    assert!(p.stats().frames_shown >= 20);
}

/// Every new picture is reported; unread `FrameReady` events merge, so a
/// host that never polls events keeps a short queue.
#[test]
fn frame_ready_events_merge() {
    let mut p = open("h264-aac.mp4");
    assert!(p.play().is_ok());
    run_until(&mut p, |p| p.state() == PlayerState::Ended);
    let events: Vec<_> = std::iter::from_fn(|| p.poll_event()).collect();
    let frames = events
        .iter()
        .filter(|e| matches!(e, PlayerEvent::FrameReady { .. }))
        .count();
    assert!(frames >= 1 && events.len() <= 3, "{events:?}");
    assert!(events.contains(&PlayerEvent::Ended));
    // Polled every update instead, each picture comes with its timestamp.
    let mut p = open("h264-aac.mp4");
    assert!(p.play().is_ok());
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline);
        let changed = p.update();
        let ready: Vec<_> = std::iter::from_fn(|| p.poll_event())
            .filter_map(|e| match e {
                PlayerEvent::FrameReady { pts } => Some(pts),
                _ => None,
            })
            .collect();
        assert_eq!(ready.len(), usize::from(changed));
        seen.extend(ready);
        std::thread::sleep(Duration::from_millis(4));
    }
    assert_eq!(seen.first(), Some(&Some(Duration::ZERO)));
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
}

#[test]
fn speed_is_clamped_and_shortens_playback() {
    let mut p = open("h264-aac.mp4");
    assert_eq!(p.speed(), 1.0);
    p.set_speed(10.0);
    assert_eq!(p.speed(), 4.0);
    p.set_speed(f64::NAN);
    assert_eq!(p.speed(), 1.0);
    p.set_speed(2.0);
    let (tx, rx) = std::sync::mpsc::channel();
    p.set_waker(Some(std::sync::Arc::new(move || {
        let _ = tx.send(());
    })));
    let start = Instant::now();
    assert!(p.play().is_ok());
    // Paced by the waker and next_wakeup, as a host that redraws on
    // demand would be: the frames still keep up with the faster clock.
    let deadline = start + Duration::from_secs(5);
    let mut max_lag = 0f64;
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline);
        p.update();
        if p.current_frame().is_some() {
            let lag = p.position().as_secs_f64() - frame_secs(&p);
            assert!(lag > -0.01, "frame ahead of clock by {lag}");
            max_lag = max_lag.max(lag);
        }
        if let Some(wait) = p.next_wakeup() {
            let _ = rx.recv_timeout(wait);
        }
    }
    // One frame interval (40 ms of media) plus 2x the scheduling slack.
    assert!(max_lag < 0.04 + 0.06, "max lag {max_lag}");
    let took = start.elapsed();
    // One second of media at 2x.
    assert!(
        took >= Duration::from_millis(480) && took < Duration::from_millis(800),
        "{took:?}"
    );
    assert_eq!(p.position(), Duration::from_secs(1));
}

#[test]
fn changing_speed_while_playing_keeps_the_position() {
    let mut p = open("h264-aac.mp4");
    assert!(p.play().is_ok());
    run_until(&mut p, |p| p.position() >= Duration::from_millis(200));
    let before = p.position();
    p.set_speed(0.5);
    let after = p.position();
    assert!(
        after.abs_diff(before) < Duration::from_millis(5),
        "{before:?} -> {after:?}"
    );
    std::thread::sleep(Duration::from_millis(100));
    let moved = p.position() - after;
    assert!(
        moved >= Duration::from_millis(45) && moved < Duration::from_millis(70),
        "{moved:?} in 100 ms at 0.5x"
    );
    // Pausing and resuming keeps the speed.
    assert!(p.pause().is_ok());
    assert!(p.play().is_ok());
    assert_eq!(p.speed(), 0.5);
}

/// The plain text of the cues shown.
fn shown(p: &Player) -> Vec<String> {
    p.subtitles().iter().map(|c| c.text.to_plain()).collect()
}

#[test]
fn subtitle_tracks_are_listed_and_the_forced_one_is_shown() {
    let mut p = open("h264-subs.mkv");
    let tracks = p.subtitle_tracks().to_vec();
    assert_eq!(tracks.len(), 2, "{tracks:?}");
    assert_eq!(tracks[0].codec, CodecId::SubRip);
    assert!(tracks[0].is_default && !tracks[0].is_forced);
    assert_eq!(tracks[1].codec, CodecId::Ass);
    assert_eq!(tracks[1].title.as_deref(), Some("Signs"));
    assert!(tracks[1].is_forced);
    assert!(matches!(
        tracks[0].source,
        SubtitleSource::Stream { index: 1 }
    ));
    // A forced track wins over a default one.
    assert_eq!(p.subtitle_track(), Some(tracks[1].id));

    p.seek(Duration::from_millis(600));
    run_until(&mut p, |p| !p.subtitles().is_empty());
    assert_eq!(shown(&p), ["SIGN"]);
    assert_eq!(
        next_non_frame_event(&mut p),
        Some(PlayerEvent::SubtitlesChanged)
    );

    // Switching is immediate: the other track's cues are already read.
    assert!(p.select_subtitle_track(Some(tracks[0].id)));
    p.update();
    assert_eq!(shown(&p), ["Second line\nПривет"]);
    assert!(p.select_subtitle_track(None));
    p.update();
    assert!(shown(&p).is_empty());
    assert!(!p.select_subtitle_track(Some(engine_player::TrackId(99))));

    assert_eq!(p.cycle_subtitle_track(), Some(tracks[0].id));
    assert_eq!(p.cycle_subtitle_track(), Some(tracks[1].id));
    assert_eq!(p.cycle_subtitle_track(), None);
}

#[test]
fn cues_follow_the_clock() {
    let mut p = open("h264-subs.mkv");
    let srt = p.subtitle_tracks()[0].id;
    p.select_subtitle_track(Some(srt));
    assert!(p.play().is_ok());
    // Every distinct set of cues shown while playing, in order.
    let mut seen: Vec<Vec<String>> = vec![Vec::new()];
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline);
        p.update();
        let now = shown(&p);
        if seen.last() != Some(&now) {
            seen.push(now);
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let expected: Vec<Vec<String>> = [
        &[][..],
        &["Hello there"],
        &[],
        &["Second line\nПривет"],
        &[],
    ]
    .iter()
    .map(|c| c.iter().map(|s| s.to_string()).collect())
    .collect();
    assert_eq!(seen, expected);
}

/// Seeks the paused player to `at` ms and returns the cues shown there.
fn shown_at(p: &mut Player, at: u64) -> Vec<String> {
    p.seek(Duration::from_millis(at));
    p.update();
    shown(p)
}

#[test]
fn subtitle_delay_shifts_cues() {
    // Cues at 100..400 ms and 500..900 ms, from a file (known at once).
    let mut p = open("h264-aac.mp4");
    assert_eq!(p.subtitle_delay_ms(), 0);
    assert!(p.add_subtitle_file(fixture("subs.srt")).is_ok());
    assert_eq!(shown_at(&mut p, 300), ["Hello there"]);

    // Takes effect at the next update, without a seek and while paused.
    p.set_subtitle_delay_ms(250);
    assert_eq!(p.subtitle_delay_ms(), 250);
    assert!(p.update());
    assert!(shown(&p).is_empty());

    // Later: 350..650 ms, start inclusive and end exclusive; seeks keep it.
    assert!(shown_at(&mut p, 349).is_empty());
    assert_eq!(shown_at(&mut p, 350), ["Hello there"]);
    assert_eq!(shown_at(&mut p, 649), ["Hello there"]);
    assert!(shown_at(&mut p, 650).is_empty());
    // Nothing before the delay has passed.
    assert!(shown_at(&mut p, 0).is_empty());

    // Earlier: 0..200 ms and 300..700 ms.
    p.set_subtitle_delay_ms(-200);
    assert_eq!(shown_at(&mut p, 0), ["Hello there"]);
    assert!(shown_at(&mut p, 200).is_empty());
    assert_eq!(shown_at(&mut p, 300), ["Second line\nПривет"]);
    assert!(shown_at(&mut p, 700).is_empty());

    p.set_subtitle_delay_ms(0);
    assert_eq!(shown_at(&mut p, 300), ["Hello there"]);
}

#[test]
fn subtitle_delay_applies_to_streams() {
    let mut p = open("h264-subs.mkv");
    let srt = p.subtitle_tracks()[0].id;
    p.select_subtitle_track(Some(srt));
    p.seek(Duration::from_millis(600));
    run_until(&mut p, |p| !p.subtitles().is_empty());
    assert_eq!(shown(&p), ["Second line\nПривет"]);
    p.set_subtitle_delay_ms(300);
    p.update();
    assert_eq!(shown(&p), ["Hello there"]);
    // Another track keeps the delay.
    p.set_subtitle_delay_ms(5000);
    p.select_subtitle_track(Some(p.subtitle_tracks()[1].id));
    p.update();
    assert!(shown(&p).is_empty());
}

/// Runs the paused player until `text` is the cue shown.
fn wait_shown(p: &mut Player, text: &str) {
    run_until(p, |p| shown(p) == [text]);
}

/// Opens a copy of `h264-long-subs.mkv` changed by `edit`.
fn open_edited(tag: &str, edit: impl FnOnce(&mut Vec<u8>)) -> (Player, PathBuf) {
    let mut bytes = std::fs::read(fixture("h264-long-subs.mkv")).unwrap_or_else(|e| panic!("{e}"));
    edit(&mut bytes);
    let path = std::env::temp_dir().join(format!("cadence-{tag}-{}.mkv", std::process::id()));
    std::fs::write(&path, bytes).unwrap_or_else(|e| panic!("{e}"));
    let p = Player::open_with_registry(&path, silent(), fake_registry())
        .unwrap_or_else(|e| panic!("{e}"));
    (p, path)
}

/// Where `needle` starts in `bytes`, from `from` on.
fn find(bytes: &[u8], needle: &[u8], from: usize) -> usize {
    bytes[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map_or_else(|| panic!("{needle:?} not found"), |i| from + i)
}

/// Any delay, in both directions and across seeks. In the fixture "one N"
/// shows from 5N to 5N+1 s and "two N" from 5N+2 to 5N+3 s.
fn check_any_delay(p: &mut Player) {
    let tracks = p.subtitle_tracks().to_vec();
    assert!(p.select_subtitle_track(Some(tracks[0].id)));

    // Far ahead of what the demuxer reads while paused at the start.
    p.set_subtitle_delay_ms(-50_500);
    wait_shown(p, "one 10");
    // The other track's cues were read along.
    assert!(p.select_subtitle_track(Some(tracks[1].id)));
    p.set_subtitle_delay_ms(-52_500);
    p.update();
    assert_eq!(shown(p), ["two 10"]);

    // Late, after a seek into a part that was never played.
    assert!(p.select_subtitle_track(Some(tracks[0].id)));
    p.set_subtitle_delay_ms(20_000);
    p.seek(Duration::from_millis(45_500));
    wait_shown(p, "one 5");
    // Back again, now before the subtitles start.
    p.seek(Duration::from_millis(19_999));
    p.update();
    assert!(shown(p).is_empty());
    p.seek(Duration::from_millis(20_000));
    wait_shown(p, "one 0");

    // Without a delay the same reader goes on supplying cues.
    p.set_subtitle_delay_ms(0);
    p.seek(Duration::from_millis(35_200));
    wait_shown(p, "one 7");

    // Beyond either end there is nothing, and nothing breaks.
    for delay in [i64::MAX, i64::MIN, -3_600_000] {
        p.set_subtitle_delay_ms(delay);
        p.update();
        assert!(shown(p).is_empty());
    }
    p.set_subtitle_delay_ms(-10_000);
    p.seek(Duration::from_millis(5_500));
    wait_shown(p, "one 3");
}

#[test]
fn any_delay_works_for_streams_of_the_file() {
    for name in ["h264-long-subs.mkv", "h264-long-subs.mp4"] {
        check_any_delay(&mut open(name));
    }
}

#[test]
fn bitmap_streams_follow_the_delay() {
    let mut p = open("h264-bitmap-subs.mkv");
    let pgs = p.subtitle_tracks()[0].id;
    assert!(p.select_subtitle_track(Some(pgs)));
    // What is written for 3.0 s, 1.2 s and 2.2 s (nothing), shown early
    // and late.
    p.set_subtitle_delay_ms(-2_900);
    p.seek(Duration::from_millis(100));
    run_until(&mut p, |p| p.subtitles().len() == 2);
    assert_eq!(pictures(&p), [[2, 2, 20, 8], [30, 36, 30, 10]]);
    p.set_subtitle_delay_ms(2_000);
    p.seek(Duration::from_millis(3_200));
    run_until(&mut p, |p| pictures(p) == [[8, 30, 48, 12]]);
    p.seek(Duration::from_millis(4_200));
    run_until(&mut p, |p| p.subtitles().is_empty());
}

#[test]
fn any_delay_works_without_an_index() {
    let (mut p, path) = open_edited("no-cues", |b| {
        // The Cues element becomes a Void of the same size (a 4-byte ID
        // cannot be one, so an unknown ID, which readers skip as well).
        let cues = [0x1C, 0x53, 0xBB, 0x6B];
        let mut at = 0;
        while let Some(i) = b[at..].windows(4).position(|w| w == cues) {
            b[at + i + 3] = 0x6A;
            at += i + 4;
        }
        assert!(at > 0);
    });
    check_any_delay(&mut p);
    drop(p);
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_damaged_spot_costs_only_the_subtitles_around_it() {
    let (mut p, path) = open_edited("damaged", |b| {
        // "one 4" (20 s): garbage where its block group starts.
        let text = find(b, b"one 4", 0);
        b[text - 16..text + 5].fill(0);
    });
    p.set_subtitle_delay_ms(-15_400);
    run_until(&mut p, |p| shown(p) == ["one 3"]);
    p.set_subtitle_delay_ms(-50_400);
    wait_shown(&mut p, "one 10");
    drop(p);
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_file_gone_while_playing_is_reported() {
    let (mut p, path) = open_edited("gone", |_| {});
    run_until(&mut p, |p| p.current_frame().is_some());
    // Windows keeps the open file readable under its new name.
    let moved = path.with_extension("moved");
    if std::fs::rename(&path, &moved).is_err() {
        let _ = std::fs::remove_file(path);
        return;
    }
    p.set_subtitle_delay_ms(-50_500);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline);
        p.update();
        if let Some(PlayerEvent::Warning(w)) = next_non_frame_event(&mut p) {
            assert!(w.contains("reading subtitles"), "{w}");
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    // What the demux thread reads still shows.
    p.set_subtitle_delay_ms(-5_500);
    wait_shown(&mut p, "one 1");
    drop(p);
    let _ = std::fs::remove_file(moved);
}

#[test]
fn closing_while_subtitles_are_read_does_not_hang() {
    for delay in [-50_000, 30_000, -1] {
        let mut p = open("h264-long-subs.mkv");
        p.set_subtitle_delay_ms(delay);
        p.seek(Duration::from_secs(30));
        p.update();
        let t = Instant::now();
        drop(p);
        assert!(t.elapsed() < Duration::from_secs(2));
    }
}

#[test]
fn a_paused_host_is_woken_for_cues_read_for_a_delay() {
    let mut p = open("h264-long-subs.mkv");
    run_until(&mut p, |p| p.current_frame().is_some());
    let (tx, rx) = std::sync::mpsc::channel();
    p.set_waker(Some(Arc::new(move || {
        let _ = tx.send(());
    })));
    p.set_subtitle_delay_ms(-50_500);
    p.update();
    // Updates only when woken, like an event-driven host.
    while shown(&p) != ["one 10"] {
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        p.update();
    }
}

#[test]
fn delayed_subtitles_schedule_the_wakeup() {
    let mut p = open("h264-aac.mp4");
    assert!(p.add_subtitle_file(fixture("subs.srt")).is_ok());
    run_until(&mut p, |p| p.current_frame().is_some());
    assert!(p.play().is_ok());
    // The first cue starts 1 ms after any position below; without the
    // delay the next change would be up to 100 ms away.
    let position = i64::try_from(p.position().as_millis()).unwrap_or(0);
    p.set_subtitle_delay_ms(position - 99);
    let wait = p.next_wakeup().unwrap_or(Duration::MAX);
    assert!(wait <= Duration::from_millis(2), "{wait:?}");
}

/// The rectangles of the subtitle pictures shown.
fn pictures(p: &Player) -> Vec<[u32; 4]> {
    p.subtitles()
        .iter()
        .filter_map(|c| c.image.as_ref())
        .map(|i| [i.x, i.y, i.width, i.height])
        .collect()
}

#[test]
fn bitmap_subtitles_from_the_file_and_from_an_index() {
    let mut p = open("h264-bitmap-subs.mkv");
    let tracks = p.subtitle_tracks().to_vec();
    let codecs: Vec<&CodecId> = tracks.iter().map(|t| &t.codec).collect();
    assert_eq!(codecs, [&CodecId::Pgs, &CodecId::VobSub, &CodecId::VobSub]);
    assert!(p.select_subtitle_track(Some(tracks[0].id)));
    p.seek(Duration::from_millis(1200));
    run_until(&mut p, |p| !p.subtitles().is_empty());
    assert_eq!(pictures(&p), [[8, 30, 48, 12]]);
    // Ended by the next display set, which clears the screen.
    p.seek(Duration::from_millis(2200));
    run_until(&mut p, |p| p.position() >= Duration::from_millis(2200));
    p.update();
    assert!(p.subtitles().is_empty(), "{:?}", pictures(&p));
    p.seek(Duration::from_millis(3000));
    run_until(&mut p, |p| p.subtitles().len() == 2);
    assert_eq!(pictures(&p), [[2, 2, 20, 8], [30, 36, 30, 10]]);

    // A VobSub index adds a track per language and shows the first.
    let added = p
        .add_subtitle_file(fixture("vobsub.idx"))
        .unwrap_or_else(|e| panic!("{e}"));
    let tracks = p.subtitle_tracks().to_vec();
    assert_eq!(tracks.len(), 5);
    let langs: Vec<Option<&str>> = tracks[3..].iter().map(|t| t.language.as_deref()).collect();
    assert_eq!(langs, [Some("en"), Some("de")]);
    assert_eq!(p.subtitle_track(), Some(added));
    assert_eq!(added, tracks[3].id);
    p.update();
    assert_eq!(pictures(&p), [[0, 40, 64, 8]]);
}

#[test]
fn subtitle_files_next_to_the_video_are_loaded_and_preferred() {
    let dir = std::env::temp_dir().join(format!("cadence-sidecar-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    let video = dir.join("movie.mp4");
    std::fs::copy(fixture("h264-aac.mp4"), &video).unwrap_or_else(|e| panic!("{e}"));
    std::fs::copy(fixture("subs.srt"), dir.join("movie.en.srt")).unwrap_or_else(|e| panic!("{e}"));
    std::fs::copy(fixture("subs.vtt"), dir.join("unrelated.vtt")).unwrap_or_else(|e| panic!("{e}"));

    let mut p = Player::open_with_registry(&video, silent(), fake_registry())
        .unwrap_or_else(|e| panic!("{e}"));
    let tracks = p.subtitle_tracks().to_vec();
    assert_eq!(tracks.len(), 1, "{tracks:?}");
    assert_eq!(tracks[0].language.as_deref(), Some("en"));
    assert_eq!(
        tracks[0].source,
        SubtitleSource::File(dir.join("movie.en.srt"))
    );
    assert_eq!(p.subtitle_track(), Some(tracks[0].id));
    p.seek(Duration::from_millis(300));
    p.update();
    assert_eq!(shown(&p), ["Hello there"]);

    // An added file becomes a new track and is shown.
    let added = p
        .add_subtitle_file(dir.join("unrelated.vtt"))
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(p.subtitle_track(), Some(added));
    assert!(p.add_subtitle_file(dir.join("missing.srt")).is_err());
    assert_eq!(p.subtitle_tracks().len(), 2);

    let off = PlayerConfig {
        subtitle_files: false,
        ..silent()
    };
    let p =
        Player::open_with_registry(&video, off, fake_registry()).unwrap_or_else(|e| panic!("{e}"));
    assert!(p.subtitle_tracks().is_empty());
    assert_eq!(p.subtitle_track(), None);
    drop(p);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Wraps the fake decoder; while the gate is closed, `send_packet` blocks
/// like a decoder still working through a long GOP after a seek.
#[derive(Debug)]
struct GatedBackend(Arc<AtomicBool>);

#[derive(Debug)]
struct GatedDecoder {
    open: Arc<AtomicBool>,
    inner: Box<dyn VideoDecoder>,
}

impl DecoderBackend for GatedBackend {
    fn name(&self) -> &'static str {
        "gated-video"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::H264
    }
    fn open_video(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
    ) -> engine_codec::Result<Box<dyn VideoDecoder>> {
        Ok(Box::new(GatedDecoder {
            open: Arc::clone(&self.0),
            inner: FakeBackend.open_video(stream, options)?,
        }))
    }
}

impl VideoDecoder for GatedDecoder {
    fn send_packet(&mut self, packet: &Packet) -> engine_codec::Result<()> {
        // Bounded, so a failing test cannot hang the pipeline's shutdown.
        let give_up = Instant::now() + Duration::from_secs(5);
        while !self.open.load(Ordering::Acquire) && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.inner.send_packet(packet)
    }
    fn receive_frame(&mut self) -> engine_codec::Result<Option<VideoFrame>> {
        self.inner.receive_frame()
    }
    fn send_eof(&mut self) -> engine_codec::Result<()> {
        self.inner.send_eof()
    }
    fn flush(&mut self) {
        self.inner.flush();
    }
}

/// A player whose video decoder stalls while the returned gate is closed.
fn open_gated(config: PlayerConfig) -> (Player, Arc<AtomicBool>) {
    let gate = Arc::new(AtomicBool::new(true));
    let mut registry = Registry::with_builtin();
    registry.register(GatedBackend(Arc::clone(&gate)));
    let p = Player::open_with_registry(fixture("h264-aac.mp4"), config, registry)
        .unwrap_or_else(|e| panic!("{e}"));
    (p, gate)
}

/// Plays until the clock runs, then seeks to 500 ms with the video
/// decoder stalled.
fn seek_with_stalled_video(p: &mut Player, gate: &AtomicBool) {
    assert!(p.play().is_ok());
    run_until(p, |p| p.position() >= Duration::from_millis(100));
    gate.store(false, Ordering::Release);
    p.seek(Duration::from_millis(500));
}

/// Calls `update` like a 250 Hz display for `time`, checking that the
/// clock stays at `at` throughout.
fn assert_waits(p: &mut Player, at: Duration, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        p.update();
        assert_eq!(p.position(), at);
        assert_eq!(p.state(), PlayerState::Playing);
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[test]
fn seek_while_playing_starts_the_clock_with_the_picture() {
    let (mut p, gate) = open_gated(silent());
    seek_with_stalled_video(&mut p, &gate);
    let target = Duration::from_millis(500);
    // The decoder is stuck: the clock does not run ahead of the picture.
    assert_waits(&mut p, target, Duration::from_millis(200));
    assert!(
        p.next_wakeup()
            .is_some_and(|w| w <= Duration::from_millis(100))
    );
    gate.store(true, Ordering::Release);
    run_until(&mut p, |p| (frame_secs(p) - 0.48).abs() < 1e-9);
    // Started together with the picture, not 200 ms earlier.
    assert!(
        p.position() < target + Duration::from_millis(50),
        "{:?}",
        p.position()
    );
    run_until(&mut p, |p| {
        p.position() >= target + Duration::from_millis(100)
    });
    let lag = p.position().as_secs_f64() - frame_secs(&p);
    assert!((0.0..0.04 + 0.03).contains(&lag), "lag {lag}");
}

#[test]
fn the_clock_starts_without_the_picture_after_the_timeout() {
    let (mut p, gate) = open_gated(silent());
    seek_with_stalled_video(&mut p, &gate);
    let start = Instant::now();
    let target = Duration::from_millis(500);
    assert_waits(&mut p, target, START_TIMEOUT - Duration::from_millis(150));
    run_until(&mut p, |p| p.position() > target);
    let waited = start.elapsed();
    assert!(
        waited >= START_TIMEOUT && waited < START_TIMEOUT + Duration::from_millis(100),
        "{waited:?}"
    );
    gate.store(true, Ordering::Release);
}

#[test]
fn pausing_while_waiting_keeps_the_player_paused() {
    let (mut p, gate) = open_gated(silent());
    seek_with_stalled_video(&mut p, &gate);
    assert!(p.pause().is_ok());
    let target = Duration::from_millis(500);
    // Past the timeout: a paused player never starts on its own.
    let end = Instant::now() + START_TIMEOUT + Duration::from_millis(100);
    while Instant::now() < end {
        p.update();
        std::thread::sleep(Duration::from_millis(4));
    }
    assert_eq!(p.state(), PlayerState::Paused);
    assert_eq!(p.position(), target);
    assert_eq!(p.next_wakeup(), None);
    // The picture arrives while paused; `play` then starts at once.
    gate.store(true, Ordering::Release);
    run_until(&mut p, |p| (frame_secs(p) - 0.48).abs() < 1e-9);
    assert!(p.play().is_ok());
    std::thread::sleep(Duration::from_millis(50));
    assert!(p.position() > target);
}

/// `play` right after a seek while paused waits for the picture too.
#[test]
fn play_before_the_picture_waits_for_it() {
    let (mut p, gate) = open_gated(silent());
    run_until(&mut p, |p| p.current_frame().is_some());
    gate.store(false, Ordering::Release);
    p.seek(Duration::from_millis(500));
    assert!(p.play().is_ok());
    assert_waits(
        &mut p,
        Duration::from_millis(500),
        Duration::from_millis(150),
    );
    gate.store(true, Ordering::Release);
    run_until(&mut p, |p| p.position() > Duration::from_millis(500));
    assert!((frame_secs(&p) - 0.48).abs() < 1e-9 || frame_secs(&p) > 0.48);
}

/// With a real audio device, if there is one: the device stays paused (the
/// clock held at the target) until the picture is shown.
#[test]
fn seek_holds_the_audio_device_until_the_picture() {
    let (mut p, gate) = open_gated(PlayerConfig::default());
    if !p.has_audio_output() {
        eprintln!("no audio device, skipped");
        return;
    }
    seek_with_stalled_video(&mut p, &gate);
    let target = Duration::from_millis(500);
    assert_waits(&mut p, target, Duration::from_millis(200));
    gate.store(true, Ordering::Release);
    run_until(&mut p, |p| (frame_secs(p) - 0.48).abs() < 1e-9);
    let shown = Instant::now();
    run_until(&mut p, |p| p.position() > target);
    // The device starts within its latency, plus a callback or two.
    assert!(
        shown.elapsed() < Duration::from_millis(150),
        "{:?}",
        shown.elapsed()
    );
    assert!(
        p.position() < target + Duration::from_millis(150),
        "{:?}",
        p.position()
    );
}

/// Files without video never wait.
#[test]
fn audio_only_seek_starts_at_once() {
    let Ok(mut p) = Player::open(fixture("flac.oga"), PlayerConfig::default()) else {
        eprintln!("no audio device, skipped");
        return;
    };
    if !p.has_audio_output() {
        eprintln!("no audio device, skipped");
        return;
    }
    assert!(p.play().is_ok());
    run_until(&mut p, |p| p.position() > Duration::ZERO);
    let target = Duration::from_millis(500);
    p.seek(target);
    let start = Instant::now();
    run_until(&mut p, |p| p.position() > target);
    assert!(
        start.elapsed() < Duration::from_millis(300),
        "{:?}",
        start.elapsed()
    );
}

// ---- audio tracks ---------------------------------------------------------

/// Opens with the default sound device; `None` (test skipped) on a machine
/// without one.
fn open_with_sound(name: &str, language: Option<&str>) -> Option<Player> {
    let config = PlayerConfig {
        audio_language: language.map(str::to_owned),
        ..PlayerConfig::default()
    };
    let p = Player::open_with_registry(fixture(name), config, fake_registry())
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    if !p.has_audio_output() {
        eprintln!("no audio device: skipped");
        return None;
    }
    Some(p)
}

fn audio_track_events(p: &mut Player) -> Vec<usize> {
    std::iter::from_fn(|| p.poll_event())
        .filter_map(|e| match e {
            PlayerEvent::AudioTrackChanged(id) => Some(id),
            _ => None,
        })
        .collect()
}

#[test]
fn audio_tracks_are_listed_without_sound_but_cannot_be_selected() {
    let mut p = open("multi-audio.mkv");
    let tracks: Vec<_> = p
        .audio_tracks()
        .iter()
        .map(|t| (t.id, t.language.clone(), t.title.clone(), t.is_default))
        .collect();
    assert_eq!(
        tracks,
        [
            (1, Some("eng".into()), Some("English Stereo".into()), true),
            (2, Some("rus".into()), Some("Russian Mono".into()), false)
        ]
    );
    assert_eq!(p.audio_track(), None);
    assert!(matches!(
        p.select_audio_track(2),
        Err(PlayerError::Pipeline(PipelineError::NoAudio))
    ));
    assert!(audio_track_events(&mut p).is_empty());
}

#[test]
fn default_or_preferred_language_track_plays_at_open() {
    for name in ["multi-audio.mkv", "multi-audio.mp4"] {
        let Some(p) = open_with_sound(name, None) else {
            return;
        };
        assert_eq!(p.audio_track(), Some(1), "{name}");
        let Some(p) = open_with_sound(name, Some("rus")) else {
            return;
        };
        assert_eq!(p.audio_track(), Some(2), "{name}");
        assert_eq!(
            p.audio_stream().and_then(|s| s.language.as_deref()),
            Some("rus")
        );
    }
}

#[test]
fn selecting_an_audio_track_while_paused_keeps_position_and_picture() {
    let Some(mut p) = open_with_sound("multi-audio.mp4", None) else {
        return;
    };
    p.seek(Duration::from_millis(500));
    run_until(&mut p, |p| (frame_secs(p) - 0.48).abs() < 1e-9);
    audio_track_events(&mut p);
    let shown = p.stats().frames_shown;
    assert!(p.select_audio_track(2).is_ok());
    assert_eq!(p.audio_track(), Some(2));
    assert_eq!(p.state(), PlayerState::Paused);
    assert_eq!(p.position(), Duration::from_millis(500));
    // The picture at the position comes back, not an earlier one.
    run_until(&mut p, |p| p.stats().frames_shown > shown);
    assert!((frame_secs(&p) - 0.48).abs() < 1e-9, "{}", frame_secs(&p));
    assert_eq!(p.position(), Duration::from_millis(500));
    assert_eq!(audio_track_events(&mut p), [2]);
    assert_eq!(p.audio_decoder().map(|d| d.codec), Some(CodecId::Aac));
    // The same track again: nothing happens.
    assert!(p.select_audio_track(2).is_ok());
    assert!(audio_track_events(&mut p).is_empty());
    // Not audio tracks.
    for id in [0, 9] {
        assert!(matches!(
            p.select_audio_track(id),
            Err(PlayerError::Pipeline(PipelineError::UnknownAudioTrack(i))) if i == id
        ));
    }
    assert_eq!(p.audio_track(), Some(2));
}

#[test]
fn selecting_audio_tracks_while_playing_keeps_playing_to_the_end() {
    for name in ["multi-audio.mkv", "multi-audio.mp4"] {
        let Some(mut p) = open_with_sound(name, None) else {
            return;
        };
        assert!(p.play().is_ok());
        run_until(&mut p, |p| p.position() >= Duration::from_millis(300));
        let before = p.position();
        assert!(p.select_audio_track(2).is_ok());
        assert_eq!(p.state(), PlayerState::Playing);
        // The clock holds at the position until the new audio starts.
        let after = p.position();
        assert!(
            after.abs_diff(before) < Duration::from_millis(50),
            "{before:?} -> {after:?}"
        );
        // Twice more in quick succession, then to the end.
        assert!(p.cycle_audio_track().is_ok_and(|t| t == Some(1)));
        assert!(p.cycle_audio_track().is_ok_and(|t| t == Some(2)));
        assert_eq!(audio_track_events(&mut p), [2, 1, 2]);
        run_until(&mut p, |p| p.state() == PlayerState::Ended);
        assert_eq!(p.audio_track(), Some(2));
        // At the end the player stays ended; play starts over.
        assert!(p.select_audio_track(1).is_ok());
        assert_eq!(p.state(), PlayerState::Ended);
        assert!(p.play().is_ok());
        run_until(&mut p, |p| p.state() == PlayerState::Ended);
        assert_eq!(p.audio_track(), Some(1), "{name}");
    }
}
