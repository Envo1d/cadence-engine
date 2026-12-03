//! Playback clocks for `cadence-engine`.
//!
//! During playback the engine needs one answer, many times per second:
//! **which media timestamp is the listener hearing right now?** Video frames
//! are shown when their PTS matches that answer; the progress bar displays it.
//!
//! The sound card is the natural source. It consumes samples at a fixed rate
//! driven by its own crystal, it cannot be "late" (it would glitch audibly),
//! and the ear is much less forgiving of audio drop-outs than the eye is of
//! a repeated or skipped video frame. So the audio output is the **master
//! clock** and video follows it (see ADR 0006).
//!
//! # How the position is computed
//!
//! The audio callback is the only writer. On every callback it records:
//!
//! * `start`: media frames handed to the device before this callback;
//!   callbacks that write only silence leave the previous values in place,
//!   so the last real samples keep their timing while they play out;
//! * `end`: `start` plus the media frames written in this callback
//!   (silence written during an underrun does not count);
//! * `at`: when the callback ran;
//! * `latency`: how long until the first sample of this callback is audible.
//!
//! A reader then computes
//!
//! ```text
//! playing = start + (now - at - latency) · rate      clamped to [0, end]
//! position = base + playing / rate
//! ```
//!
//! Interpolating with `now - at` makes the clock advance smoothly between
//! callbacks (which arrive every 10 ms or so), and the clamp to `end` freezes
//! it when the device runs out of data instead of running ahead of the sound.
//!
//! Files without audio use a [`SystemClock`] instead. [`latest_due`] is the
//! rule that decides which video frame belongs on screen at a given clock
//! position.
//!
//! The fields are published with a *sequence lock* so a reader never mixes
//! values from two different callbacks; everything is atomics, nothing
//! blocks, and the writer never waits for readers (it is real-time code).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering, fence};
use std::time::{Duration, Instant};

use engine_core::{Rational, Timestamp};

/// Sentinel for "not frozen".
const NOT_FROZEN: i64 = i64::MIN;

#[derive(Debug)]
struct Shared {
    epoch: Instant,
    sample_rate: u32,
    /// Even: stable. Odd: a write is in progress.
    seq: AtomicU64,
    base_ns: AtomicI64,
    start: AtomicU64,
    end: AtomicU64,
    at_ns: AtomicU64,
    latency_ns: AtomicU64,
    /// Position held while paused or seeking, in ns; [`NOT_FROZEN`] otherwise.
    frozen_ns: AtomicI64,
    /// `true` for a seek hold: only a `reset` (the output applying the
    /// flush) releases it. `false` for a pause freeze, which the next
    /// callback releases.
    until_reset: AtomicBool,
}

/// Creates a clock for a device running at `sample_rate`, starting at media time zero.
///
/// Returns `None` for a zero sample rate.
pub fn audio_clock(sample_rate: u32) -> Option<(ClockWriter, AudioClock)> {
    if sample_rate == 0 {
        return None;
    }
    let shared = Arc::new(Shared {
        epoch: Instant::now(),
        sample_rate,
        seq: AtomicU64::new(0),
        base_ns: AtomicI64::new(0),
        start: AtomicU64::new(0),
        end: AtomicU64::new(0),
        at_ns: AtomicU64::new(0),
        latency_ns: AtomicU64::new(0),
        frozen_ns: AtomicI64::new(NOT_FROZEN),
        until_reset: AtomicBool::new(false),
    });
    Some((
        ClockWriter {
            shared: Arc::clone(&shared),
            frames: 0,
        },
        AudioClock { shared },
    ))
}

/// The writing side, owned by the audio callback. Not `Clone`: there must be
/// exactly one writer for the sequence lock to be sound.
#[derive(Debug)]
pub struct ClockWriter {
    shared: Arc<Shared>,
    /// Media frames played since the last reset (private copy of `end`).
    frames: u64,
}

impl ClockWriter {
    /// Restarts the clock at media time `base` with nothing played yet. Called
    /// when the output discards its buffer for a seek.
    pub fn reset(&mut self, base: Timestamp) {
        self.frames = 0;
        let base_ns = base.rescale(Rational::NANOSECOND).ticks;
        self.publish(|s| {
            s.base_ns.store(base_ns, Ordering::Relaxed);
            s.start.store(0, Ordering::Relaxed);
            s.end.store(0, Ordering::Relaxed);
            s.at_ns.store(0, Ordering::Relaxed);
        });
        // The flush that a seek hold waited for has now been applied.
        self.shared.until_reset.store(false, Ordering::Relaxed);
        self.shared.frozen_ns.store(NOT_FROZEN, Ordering::Release);
    }

    /// Records a callback that handed `media_frames` real samples to the
    /// device at `at`, the first of them audible after `latency`.
    pub fn advance(&mut self, media_frames: u64, at: Instant, latency: Duration) {
        if media_frames == 0 {
            // Only silence went out (underrun or end of stream). The media
            // frames already handed over are still timed by the callback that
            // carried them, so keep that one published: re-anchoring here
            // would subtract the latency again and pull the clock back by up
            // to `latency` while the last real samples are still playing.
            self.release_hold();
            return;
        }
        let start = self.frames;
        self.frames += media_frames;
        let end = self.frames;
        let at_ns = duration_ns(at.saturating_duration_since(self.shared.epoch));
        let latency_ns = duration_ns(latency);
        self.publish(|s| {
            s.start.store(start, Ordering::Relaxed);
            s.end.store(end, Ordering::Relaxed);
            s.at_ns.store(at_ns, Ordering::Relaxed);
            s.latency_ns.store(latency_ns, Ordering::Relaxed);
        });
        // Done after publishing, so readers switch straight to the new state.
        self.release_hold();
    }

    /// A callback means the device is running again: release a pause
    /// freeze (but not a seek hold, which waits for `reset`).
    fn release_hold(&self) {
        if self.shared.until_reset.load(Ordering::Acquire) {
            return;
        }
        if self.shared.frozen_ns.load(Ordering::Relaxed) != NOT_FROZEN {
            self.shared.frozen_ns.store(NOT_FROZEN, Ordering::Release);
        }
    }

    /// Media frames played since the last reset.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    fn publish(&self, write: impl FnOnce(&Shared)) {
        let s = &*self.shared;
        let seq = s.seq.load(Ordering::Relaxed);
        s.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        // Orders the odd sequence number before the field stores below.
        fence(Ordering::Release);
        write(s);
        s.seq.store(seq.wrapping_add(2), Ordering::Release);
    }
}

/// A snapshot of the writer's state, read consistently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Snapshot {
    base_ns: i64,
    start: u64,
    end: u64,
    at_ns: u64,
    latency_ns: u64,
}

/// The reading side: cheap to clone, safe to query from any thread.
#[derive(Clone, Debug)]
pub struct AudioClock {
    shared: Arc<Shared>,
}

impl AudioClock {
    pub fn sample_rate(&self) -> u32 {
        self.shared.sample_rate
    }

    /// The media time being heard now.
    pub fn position(&self) -> Timestamp {
        self.position_at(Instant::now())
    }

    /// The media time being heard at `now` (exposed for deterministic tests).
    pub fn position_at(&self, now: Instant) -> Timestamp {
        let frozen = self.shared.frozen_ns.load(Ordering::Acquire);
        if frozen != NOT_FROZEN {
            return Timestamp::new(frozen, Rational::NANOSECOND);
        }
        Timestamp::new(self.compute_ns(now), Rational::NANOSECOND)
    }

    /// Media frames handed to the device since the last reset (excluding silence).
    pub fn frames_played(&self) -> u64 {
        self.snapshot().end
    }

    /// The output latency reported by the last callback.
    pub fn latency(&self) -> Duration {
        Duration::from_nanos(self.snapshot().latency_ns)
    }

    /// Holds the position at its current value until the next callback (or
    /// [`resume`](Self::resume)). Called by the output when it pauses the
    /// device, so the clock does not interpolate past audio that is not
    /// being played.
    pub fn freeze(&self, now: Instant) {
        let ns = self.compute_ns(now);
        self.shared.until_reset.store(false, Ordering::Relaxed);
        // NOT_FROZEN is i64::MIN, which no real position reaches.
        self.shared
            .frozen_ns
            .store(ns.max(i64::MIN + 1), Ordering::Release);
    }

    /// Holds the clock at `position` until the writer's next
    /// [`ClockWriter::reset`]. Used for a seek: the output keeps playing
    /// old samples until its callback applies the flush, and the clock must
    /// not report their (pre-seek) time meanwhile. Call this *before*
    /// requesting the flush, so the reset cannot come first.
    pub fn hold(&self, position: Timestamp) {
        let ns = position.rescale(Rational::NANOSECOND).ticks;
        self.shared.until_reset.store(true, Ordering::Relaxed);
        self.shared
            .frozen_ns
            .store(ns.max(i64::MIN + 1), Ordering::Release);
    }

    /// Releases any freeze or hold immediately.
    pub fn resume(&self) {
        self.shared.until_reset.store(false, Ordering::Relaxed);
        self.shared.frozen_ns.store(NOT_FROZEN, Ordering::Release);
    }

    pub fn is_frozen(&self) -> bool {
        self.shared.frozen_ns.load(Ordering::Acquire) != NOT_FROZEN
    }

    fn compute_ns(&self, now: Instant) -> i64 {
        let snap = self.snapshot();
        let rate = u128::from(self.shared.sample_rate);
        let playing = if snap.at_ns == 0 && snap.end == 0 {
            0
        } else {
            let now_ns = duration_ns(now.saturating_duration_since(self.shared.epoch));
            // Time since the first sample of the last callback became audible.
            let since = i128::from(now_ns) - i128::from(snap.at_ns) - i128::from(snap.latency_ns);
            let advanced = since * rate as i128 / 1_000_000_000;
            (i128::from(snap.start) + advanced).clamp(0, i128::from(snap.end)) as u128
        };
        let played_ns = playing * 1_000_000_000 / rate;
        let played_ns = i64::try_from(played_ns).unwrap_or(i64::MAX);
        snap.base_ns.saturating_add(played_ns)
    }

    fn snapshot(&self) -> Snapshot {
        let s = &*self.shared;
        loop {
            let before = s.seq.load(Ordering::Acquire);
            if before % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let snap = Snapshot {
                base_ns: s.base_ns.load(Ordering::Relaxed),
                start: s.start.load(Ordering::Relaxed),
                end: s.end.load(Ordering::Relaxed),
                at_ns: s.at_ns.load(Ordering::Relaxed),
                latency_ns: s.latency_ns.load(Ordering::Relaxed),
            };
            // Orders the field loads before the second sequence load.
            fence(Ordering::Acquire);
            if s.seq.load(Ordering::Relaxed) == before {
                return snap;
            }
        }
    }
}

/// A clock driven by the system timer, for files without audio (or when no
/// audio device is available). Owned by one thread; not shared.
#[derive(Clone, Copy, Debug)]
pub struct SystemClock {
    /// Media time at `started` (or the frozen position while paused), in ns.
    base_ns: i64,
    started: Option<Instant>,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    /// A paused clock at media time zero.
    pub fn new() -> Self {
        Self {
            base_ns: 0,
            started: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.started.is_some()
    }

    pub fn play(&mut self, now: Instant) {
        if self.started.is_none() {
            self.started = Some(now);
        }
    }

    pub fn pause(&mut self, now: Instant) {
        self.base_ns = self.position_ns(now);
        self.started = None;
    }

    /// Jumps to `position`, keeping the running/paused state.
    pub fn set(&mut self, position: Timestamp, now: Instant) {
        self.base_ns = position.rescale(Rational::NANOSECOND).ticks;
        if self.started.is_some() {
            self.started = Some(now);
        }
    }

    pub fn position_at(&self, now: Instant) -> Timestamp {
        Timestamp::new(self.position_ns(now), Rational::NANOSECOND)
    }

    fn position_ns(&self, now: Instant) -> i64 {
        let elapsed = self
            .started
            .map_or(0, |t| duration_ns(now.saturating_duration_since(t)));
        self.base_ns
            .saturating_add(i64::try_from(elapsed).unwrap_or(i64::MAX))
    }
}

/// The A/V sync rule for video: of the queued frames (in presentation
/// order, timestamps in ns), which one belongs on screen at `clock_ns`?
///
/// Returns the index of the newest frame whose timestamp is at most
/// `clock_ns + tolerance_ns`; frames before it are late and should be
/// dropped. `None` means the head of the queue is still in the future and
/// the current picture stays. The tolerance lets a frame be shown slightly
/// early (up to half a display refresh is typical), which avoids showing it
/// one refresh late because of timer jitter.
pub fn latest_due(
    queue_pts_ns: impl IntoIterator<Item = i64>,
    clock_ns: i64,
    tolerance_ns: i64,
) -> Option<usize> {
    let limit = clock_ns.saturating_add(tolerance_ns);
    let mut due = None;
    for (i, pts) in queue_pts_ns.into_iter().enumerate() {
        if pts > limit {
            break;
        }
        due = Some(i);
    }
    due
}

fn duration_ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const MS: Duration = Duration::from_millis(1);

    fn ms(ts: Timestamp) -> f64 {
        ts.as_secs_f64() * 1e3
    }

    fn clock() -> (ClockWriter, AudioClock) {
        match audio_clock(RATE) {
            Some(c) => c,
            None => panic!("clock"),
        }
    }

    #[test]
    fn zero_rate_rejected() {
        assert!(audio_clock(0).is_none());
    }

    #[test]
    fn starts_at_base_before_audio_flows() {
        let (mut w, c) = clock();
        assert!((ms(c.position()) - 0.0).abs() < 0.05);
        let Some(secs) = Rational::per_second(1) else {
            panic!("rational");
        };
        w.reset(Timestamp::new(5, secs));
        assert!((ms(c.position()) - 5000.0).abs() < 0.05);
    }

    #[test]
    fn interpolates_between_callbacks_and_honours_latency() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        // 10 ms callback, audible 20 ms later.
        w.advance(480, t0, 20 * MS);
        assert!((ms(c.position_at(t0)) - 0.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 20 * MS)) - 0.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 25 * MS)) - 5.0).abs() < 0.05);
        // Clamped at the end of what was written: 10 ms.
        assert!((ms(c.position_at(t0 + 100 * MS)) - 10.0).abs() < 0.05);
        // Next callback continues seamlessly.
        w.advance(480, t0 + 10 * MS, 20 * MS);
        assert!((ms(c.position_at(t0 + 37 * MS)) - 17.0).abs() < 0.05);
        assert_eq!(c.frames_played(), 960);
        assert_eq!(c.latency(), 20 * MS);
    }

    #[test]
    fn underrun_freezes_the_clock() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        w.advance(480, t0, Duration::ZERO);
        // Device ran dry: callbacks with no media frames.
        w.advance(0, t0 + 10 * MS, Duration::ZERO);
        w.advance(0, t0 + 20 * MS, Duration::ZERO);
        assert!((ms(c.position_at(t0 + 30 * MS)) - 10.0).abs() < 0.05);
    }

    #[test]
    fn end_of_stream_plays_out_the_latency() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        // 300 ms of audio in 10 ms callbacks, 32 ms output latency ...
        for i in 0..30u32 {
            w.advance(480, t0 + i * 10 * MS, 32 * MS);
        }
        // ... then the ring is empty and callbacks write silence.
        for i in 30..40u32 {
            w.advance(0, t0 + i * 10 * MS, 32 * MS);
        }
        // Last real callback at 290 ms, audible from 322 ms, ends at 332 ms.
        assert!((ms(c.position_at(t0 + 325 * MS)) - 293.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 395 * MS)) - 300.0).abs() < 0.05);
    }

    #[test]
    fn reset_rebases_after_seek() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        w.advance(48_000, t0, Duration::ZERO);
        let Some(ms_base) = Rational::new(1, 1000) else {
            panic!("rational");
        };
        w.reset(Timestamp::new(30_000, ms_base));
        assert!((ms(c.position_at(t0 + 500 * MS)) - 30_000.0).abs() < 0.05);
        w.advance(480, t0 + 600 * MS, Duration::ZERO);
        assert!((ms(c.position_at(t0 + 605 * MS)) - 30_005.0).abs() < 0.05);
    }

    #[test]
    fn freeze_holds_position() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        w.advance(4800, t0, Duration::ZERO);
        c.freeze(t0 + 50 * MS);
        assert!(c.is_frozen());
        assert!((ms(c.position_at(t0 + 90 * MS)) - 50.0).abs() < 0.05);
        c.resume();
        assert!((ms(c.position_at(t0 + 90 * MS)) - 90.0).abs() < 0.05);
    }

    #[test]
    fn seek_hold_survives_callbacks_until_reset() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        w.advance(4800, t0, Duration::ZERO);
        let Some(secs) = Rational::per_second(1) else {
            panic!("rational");
        };
        c.hold(Timestamp::new(9, secs));
        // Old samples still playing: callbacks must not release the hold.
        w.advance(480, t0 + 100 * MS, Duration::ZERO);
        assert!((ms(c.position_at(t0 + 105 * MS)) - 9_000.0).abs() < 0.05);
        w.reset(Timestamp::new(9, secs));
        assert!(!c.is_frozen());
    }

    #[test]
    fn next_callback_releases_hold() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        let Some(ms_base) = Rational::new(1, 1000) else {
            panic!("rational");
        };
        // Seek while paused: the hold shows the target before audio flows ...
        c.hold(Timestamp::new(7_000, ms_base));
        w.reset(Timestamp::new(7_000, ms_base));
        assert!((ms(c.position_at(t0)) - 7_000.0).abs() < 0.05);
        // ... and the first callback after `play` takes over.
        w.advance(480, t0, Duration::ZERO);
        assert!(!c.is_frozen());
        assert!((ms(c.position_at(t0 + 5 * MS)) - 7_005.0).abs() < 0.05);
    }

    #[test]
    fn system_clock_runs_pauses_and_seeks() {
        let t0 = Instant::now();
        let mut c = SystemClock::new();
        assert_eq!(ms(c.position_at(t0 + 50 * MS)), 0.0);
        c.play(t0);
        assert!((ms(c.position_at(t0 + 50 * MS)) - 50.0).abs() < 1e-6);
        c.pause(t0 + 60 * MS);
        assert!((ms(c.position_at(t0 + 500 * MS)) - 60.0).abs() < 1e-6);
        let Some(secs) = Rational::per_second(1) else {
            panic!("rational");
        };
        c.set(Timestamp::new(3, secs), t0 + 500 * MS);
        assert!((ms(c.position_at(t0 + 600 * MS)) - 3000.0).abs() < 1e-6);
        c.play(t0 + 600 * MS);
        assert!((ms(c.position_at(t0 + 610 * MS)) - 3010.0).abs() < 1e-6);
        assert!(c.is_running());
    }

    #[test]
    fn latest_due_picks_newest_frame_not_in_future() {
        let q = [0, 40, 80, 120];
        assert_eq!(latest_due(q, -10, 0), None);
        assert_eq!(latest_due(q, 0, 0), Some(0));
        assert_eq!(latest_due(q, 39, 0), Some(0));
        assert_eq!(latest_due(q, 39, 2), Some(1));
        // Far behind: everything but the last due frame is dropped.
        assert_eq!(latest_due(q, 1000, 0), Some(3));
        assert_eq!(latest_due([], 1000, 0), None);
    }

    #[test]
    fn readers_never_see_torn_state() {
        let (mut w, c) = clock();
        let reader = std::thread::spawn(move || {
            for _ in 0..200_000 {
                let s = c.snapshot();
                // The writer always keeps end = start + 480 and latency = start.
                assert!(s.end == 0 || s.end == s.start + 480, "{s:?}");
                assert!(s.end == 0 || s.latency_ns == s.start, "{s:?}");
            }
        });
        let t0 = Instant::now();
        for i in 0..200_000u64 {
            w.frames = i * 480;
            w.advance(480, t0, Duration::from_nanos(i * 480));
        }
        assert!(reader.join().is_ok());
    }
}
