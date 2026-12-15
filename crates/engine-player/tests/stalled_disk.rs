//! Players whose file stops answering: reads that block until the test says
//! otherwise, as on a failing disk or a lost network drive.

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use engine_codec::{BackendKind, DecoderBackend, DecoderOptions, Registry, VideoDecoder};
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_player::{
    AudioMode, MediaSource, Player, PlayerConfig, PlayerError, PlayerEvent, PlayerState, Source,
};
use engine_video::{FrameData, PixelFormat, VideoFrame};

/// Well under a second, with room for a busy test machine.
const PROMPT: Duration = Duration::from_millis(300);

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

#[derive(Debug, Default)]
struct DiskState {
    stalled: bool,
    /// Reads waiting in the "kernel" right now.
    blocked: usize,
}

/// The disk all sources of one test read from. Dropping the last handle of
/// the test does not end a stall: [`Disk::recover`] does.
#[derive(Clone, Debug, Default)]
struct Disk(Arc<(Mutex<DiskState>, Condvar)>);

impl Disk {
    fn state(&self) -> MutexGuard<'_, DiskState> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stall(&self) {
        self.state().stalled = true;
    }

    fn recover(&self) {
        self.state().stalled = false;
        self.0.1.notify_all();
    }

    fn blocked(&self) -> usize {
        self.state().blocked
    }

    fn access(&self) {
        let mut state = self.state();
        state.blocked += 1;
        while state.stalled {
            state = self.0.1.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        state.blocked -= 1;
    }

    fn open(&self, name: &str) -> Box<dyn MediaSource> {
        let data = std::fs::read(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        Box::new(OnDisk {
            data: Cursor::new(data),
            disk: self.clone(),
        })
    }

    /// `name` as a source that can be opened again.
    fn source(&self, name: &'static str) -> Source {
        let disk = self.clone();
        Source::custom(move || Ok(disk.open(name)))
    }
}

/// The fixtures fit in one 64 KiB chunk; short reads make the player come
/// back to the disk all the time.
const SHORT: usize = 256;

struct OnDisk {
    data: Cursor<Vec<u8>>,
    disk: Disk,
}

impl Read for OnDisk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.disk.access();
        let n = buf.len().min(SHORT);
        self.data.read(&mut buf[..n])
    }
}

impl Seek for OnDisk {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.data.seek(to)
    }
}

impl MediaSource for OnDisk {
    fn byte_len(&self) -> Option<u64> {
        self.data.byte_len()
    }
}

/// One empty picture per packet.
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
        *codec == CodecId::H264
    }
    fn open_video(
        &self,
        stream: &StreamInfo,
        _: &DecoderOptions,
    ) -> engine_codec::Result<Box<dyn VideoDecoder>> {
        Ok(Box::new(FakeDecoder(stream.time_base, None)))
    }
}

#[derive(Debug)]
struct FakeDecoder(Rational, Option<i64>);

impl VideoDecoder for FakeDecoder {
    fn send_packet(&mut self, packet: &Packet) -> engine_codec::Result<()> {
        self.1 = packet.pts;
        Ok(())
    }
    fn receive_frame(&mut self) -> engine_codec::Result<Option<VideoFrame>> {
        Ok(self.1.take().map(|pts| VideoFrame {
            pts: Some(pts),
            time_base: self.0,
            width: 64,
            height: 48,
            format: PixelFormat::Nv12,
            color: Default::default(),
            data: FrameData::Cpu(Vec::new()),
        }))
    }
    fn send_eof(&mut self) -> engine_codec::Result<()> {
        Ok(())
    }
    fn flush(&mut self) {
        self.1 = None;
    }
}

/// Short packet queues, so the demux thread keeps reading while playing.
fn config() -> PlayerConfig {
    PlayerConfig {
        audio: AudioMode::Disabled,
        packet_queue: 2,
        ..PlayerConfig::default()
    }
}

fn try_open(source: Source, config: PlayerConfig) -> Result<Player, PlayerError> {
    let mut registry = Registry::with_builtin();
    registry.register(FakeBackend);
    Player::open_with_registry(source, config, registry)
}

fn open(source: Source, config: PlayerConfig) -> Player {
    try_open(source, config).unwrap_or_else(|e| panic!("{e}"))
}

/// Updates the player until `done` holds; returns the events on
/// the way, except the routine ones.
fn run_until(p: &mut Player, mut done: impl FnMut(&Player, &[PlayerEvent]) -> bool) -> Events {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut events = Vec::new();
    loop {
        p.update();
        events.extend(std::iter::from_fn(|| p.poll_event()).filter(|e| {
            !matches!(
                e,
                PlayerEvent::FrameReady { .. } | PlayerEvent::SubtitlesChanged
            )
        }));
        if done(p, &events) {
            return events;
        }
        assert!(Instant::now() < deadline, "{:?}, {events:?}", p.state());
        std::thread::sleep(Duration::from_millis(4));
    }
}

type Events = Vec<PlayerEvent>;

fn play(p: &mut Player) {
    p.play().unwrap_or_else(|e| panic!("{e}"));
    run_until(p, |p, _| p.position() > Duration::from_millis(200));
}

fn assert_drops_at_once(p: Player) {
    let start = Instant::now();
    drop(p);
    let took = start.elapsed();
    assert!(took < PROMPT, "dropping took {took:?}");
}

#[test]
fn dropping_a_playing_player_does_not_wait_for_the_disk() {
    for name in ["h264-long-subs.mkv", "h264-long-subs.mp4"] {
        let disk = Disk::default();
        let mut p = open(disk.source(name), config());
        play(&mut p);
        disk.stall();
        run_until(&mut p, |_, _| disk.blocked() == 1);
        assert_eq!(p.state(), PlayerState::Playing);
        assert_drops_at_once(p);
        // The read is still there, on the thread that was left behind.
        assert_eq!(disk.blocked(), 1);
        disk.recover();
    }
}

#[test]
fn dropping_a_source_that_opens_once_does_not_wait_either() {
    let disk = Disk::default();
    let mut p = open(Source::once(disk.open("h264-long-subs.mkv")), config());
    play(&mut p);
    disk.stall();
    run_until(&mut p, |_, _| disk.blocked() == 1);
    assert_drops_at_once(p);
    disk.recover();
}

#[test]
fn the_subtitle_reader_does_not_hold_up_a_drop() {
    let disk = Disk::default();
    let mut p = open(disk.source("h264-long-subs.mkv"), config());
    assert!(p.select_subtitle_track(Some(p.subtitle_tracks()[0].id)));
    play(&mut p);
    disk.stall();
    // Its thread opens the source a second time.
    p.set_subtitle_delay_ms(-30_000);
    run_until(&mut p, |_, _| disk.blocked() == 2);
    assert_drops_at_once(p);
    disk.recover();
}

#[test]
fn controls_do_not_wait_for_the_disk() {
    let disk = Disk::default();
    let mut p = open(disk.source("h264-long-subs.mkv"), config());
    play(&mut p);
    disk.stall();
    run_until(&mut p, |_, _| disk.blocked() == 1);
    let start = Instant::now();
    p.seek(Duration::from_secs(30));
    p.update();
    assert!(p.pause().is_ok());
    assert!(p.play().is_ok());
    assert!(start.elapsed() < PROMPT);
    // Without a timeout playback goes on once the disk answers.
    disk.recover();
    let events = run_until(&mut p, |p, _| p.position() > Duration::from_millis(30_100));
    assert!(events.is_empty(), "{events:?}");
}

/// Needs an audio device; without one there is nothing to select.
#[test]
fn selecting_an_audio_track_does_not_wait_for_the_disk() {
    let disk = Disk::default();
    let audible = PlayerConfig {
        audio: AudioMode::Default,
        ..config()
    };
    let mut p = open(disk.source("multi-audio.mkv"), audible);
    let other = p.audio_tracks().iter().map(|t| t.id).find(|&id| {
        // The one not playing.
        Some(id) != p.audio_track()
    });
    let (true, Some(other)) = (p.has_audio_output(), other) else {
        return;
    };
    p.set_volume(0.0);
    disk.stall();
    let start = Instant::now();
    assert!(p.select_audio_track(other).is_ok());
    assert_eq!(p.audio_track(), Some(other));
    assert!(start.elapsed() < PROMPT);
    assert_drops_at_once(p);
    disk.recover();
}

#[test]
fn opening_times_out() {
    let timeout = PlayerConfig {
        io_timeout: Some(Duration::from_millis(50)),
        ..config()
    };
    // From the first read on.
    let disk = Disk::default();
    disk.stall();
    let start = Instant::now();
    let r = try_open(disk.source("h264-aac.mp4"), timeout.clone());
    assert!(matches!(r, Err(PlayerError::TimedOut)), "{r:?}");
    // While the source itself is opened.
    let blocker = disk.clone();
    let source = Source::custom(move || {
        blocker.access();
        Err(io::Error::other("never seen"))
    });
    let r = try_open(source, timeout.clone());
    assert!(matches!(r, Err(PlayerError::TimedOut)), "{r:?}");
    assert!(start.elapsed() < PROMPT, "{:?}", start.elapsed());
    disk.recover();

    // Anywhere in the headers, including where a demuxer takes a failed
    // read for the end of the file.
    for name in ["h264-aac.mp4", "h264-long-subs.mkv", "sine-8k-s16.wav"] {
        for served in 1..6 {
            let disk = Disk::default();
            let source = {
                let (disk, name) = (disk.clone(), name.to_owned());
                Source::custom(move || {
                    Ok(Box::new(StallsAfter {
                        inner: disk.open(&name),
                        disk: disk.clone(),
                        served,
                    }))
                })
            };
            match try_open(source, timeout.clone()) {
                Err(PlayerError::TimedOut) => {}
                // Opened before that many reads.
                Ok(_) => {}
                // With audio disabled, as without a timeout.
                Err(PlayerError::Pipeline(_)) if name.ends_with(".wav") && disk.blocked() == 0 => {}
                Err(e) => panic!("{name} after {served} reads: {e}"),
            }
            disk.recover();
        }
    }

    // A disk that works is not affected.
    assert!(try_open(Disk::default().source("h264-aac.mp4"), timeout.clone()).is_ok());
    let file = Source::file(fixture("h264-aac.mp4"));
    assert!(try_open(file, timeout).is_ok());
}

/// Stalls the disk once `served` reads were answered.
struct StallsAfter {
    inner: Box<dyn MediaSource>,
    disk: Disk,
    served: usize,
}

impl Read for StallsAfter {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.served.checked_sub(1) {
            Some(left) => self.served = left,
            None => self.disk.stall(),
        }
        self.inner.read(buf)
    }
}

impl Seek for StallsAfter {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.inner.seek(to)
    }
}

impl MediaSource for StallsAfter {
    fn byte_len(&self) -> Option<u64> {
        self.inner.byte_len()
    }
}

#[test]
fn a_read_that_times_out_ends_playback_with_an_event() {
    for name in ["h264-long-subs.mkv", "h264-long-subs.mp4"] {
        let disk = Disk::default();
        let timeout = PlayerConfig {
            io_timeout: Some(Duration::from_millis(50)),
            ..config()
        };
        let mut p = open(disk.source(name), timeout);
        play(&mut p);
        disk.stall();
        let events = run_until(&mut p, |_, e| !e.is_empty());
        assert_eq!(events, [PlayerEvent::ReadTimedOut], "{name}");
        // The source stays unusable, also when the disk is back, and says
        // so after every seek, once.
        disk.recover();
        p.seek(Duration::from_secs(1));
        let events = run_until(&mut p, |_, e| !e.is_empty());
        assert_eq!(events, [PlayerEvent::ReadTimedOut], "{name}");
        assert_drops_at_once(p);
    }
}

#[test]
fn a_custom_source_serves_the_subtitle_delay_if_it_opens_again() {
    let disk = Disk::default();
    let mut p = open(disk.source("h264-long-subs.mkv"), config());
    assert!(p.select_subtitle_track(Some(p.subtitle_tracks()[0].id)));
    p.set_subtitle_delay_ms(-50_500);
    run_until(&mut p, |p, _| {
        p.subtitles().iter().any(|c| c.text.to_plain() == "one 10")
    });

    let mut p = open(Source::once(disk.open("h264-long-subs.mkv")), config());
    assert!(p.select_subtitle_track(Some(p.subtitle_tracks()[0].id)));
    p.set_subtitle_delay_ms(-50_500);
    let events = run_until(&mut p, |_, e| !e.is_empty());
    assert!(
        matches!(&events[..], [PlayerEvent::Warning(w)] if w.contains("only once")),
        "{events:?}"
    );
    // Playback has the cues it reads itself.
    p.set_subtitle_delay_ms(0);
    run_until(&mut p, |p, _| {
        p.subtitles().iter().any(|c| c.text.to_plain() == "one 0")
    });
}

#[test]
fn subtitle_files_load_in_the_background() {
    let mut p = open(Disk::default().source("h264-long-subs.mkv"), config());
    let streams = p.subtitle_tracks().len();
    let path = fixture("subs.srt");
    p.load_subtitle_file(&path);
    let events = run_until(&mut p, |_, e| !e.is_empty());
    let track = p.subtitle_tracks()[streams].id;
    assert_eq!(events[0], PlayerEvent::SubtitleFileLoaded { path, track });
    assert_eq!(p.subtitle_track(), Some(track));

    let missing = fixture("no-such.srt");
    p.load_subtitle_file(&missing);
    let events = run_until(&mut p, |_, e| !e.is_empty());
    assert!(
        matches!(&events[..], [PlayerEvent::SubtitleFileFailed { path, .. }] if *path == missing),
        "{events:?}"
    );
    assert_eq!(p.subtitle_tracks().len(), streams + 1);
    assert_eq!(p.subtitle_track(), Some(track), "still shown");
}
