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
//! * `anchor`: the media time of the first sample of this callback, and
//!   `anchor_at`, when that sample becomes audible (when the callback ran
//!   plus the output latency); callbacks that write only silence leave the
//!   previous values in place, so the last real samples keep their timing
//!   while they play out;
//! * `end`: the media time after the last sample written so far (silence
//!   written during an underrun does not count);
//! * `speed`: media time per device frame (see below).
//!
//! A reader then computes
//!
//! ```text
//! position = base + anchor + (now - anchor_at) · speed      clamped to [0, end]
//! ```
//!
//! Interpolating from the anchor makes the clock advance smoothly between
//! callbacks (which arrive every 10 ms or so), and the clamp to `end` freezes
//! it when the device runs out of data instead of running ahead of the sound.
//!
//! # Playback speed
//!
//! At a speed other than 1.0 each device frame carries `speed` media frames
//! (the audio was time-stretched before it was written). Media time is
//! counted in units of 2⁻¹⁶ media frames ([`Speed::media_units`]), exact
//! fixed point, so the clock stays in step with the time stretcher over any
//! length of file. When the speed changes, the output reports how many
//! frames of the callback were played at each speed. The change becomes
//! the anchor until it is heard: samples written before it are still
//! playing during the output latency, so before `anchor_at` the old speed
//! applies and after it the new one. Without that, speeding up would make
//! the clock jump back by `latency · (new - old)`.
//!
//! Files without audio use a [`SystemClock`] instead. [`latest_due`] is the
//! rule that decides which video frame belongs on screen at a given clock
//! position.
//!
//! The fields are published with a *sequence lock* so a reader never mixes
//! values from two different callbacks; everything is atomics, nothing
//! blocks, and the writer never waits for readers (it is real-time code).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering, fence};
use std::time::{Duration, Instant};

use engine_core::{Rational, Speed, Timestamp};

/// Sentinel for "not frozen".
const NOT_FROZEN: i64 = i64::MIN;

#[derive(Debug)]
struct Shared {
    epoch: Instant,
    sample_rate: u32,
    /// Even: stable. Odd: a write is in progress.
    seq: AtomicU64,
    base_ns: AtomicI64,
    /// The anchor: media time `anchor` (in media units since the base, see
    /// [`Speed::media_units`]) is audible at `anchor_ns` (since `epoch`).
    anchor_ns: AtomicU64,
    anchor: AtomicU64,
    /// Speeds ([`Speed::to_bits`]) before and after the anchor. Equal
    /// unless the anchor is a speed change.
    before: AtomicU32,
    after: AtomicU32,
    /// Media units handed to the device since the base.
    end: AtomicU64,
    /// Device frames played since the base.
    played: AtomicU64,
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
    let one = Speed::ONE.to_bits();
    let shared = Arc::new(Shared {
        epoch: Instant::now(),
        sample_rate,
        seq: AtomicU64::new(0),
        base_ns: AtomicI64::new(0),
        anchor_ns: AtomicU64::new(0),
        anchor: AtomicU64::new(0),
        before: AtomicU32::new(one),
        after: AtomicU32::new(one),
        end: AtomicU64::new(0),
        played: AtomicU64::new(0),
        at_ns: AtomicU64::new(0),
        latency_ns: AtomicU64::new(0),
        frozen_ns: AtomicI64::new(NOT_FROZEN),
        until_reset: AtomicBool::new(false),
    });
    Some((
        ClockWriter {
            shared: Arc::clone(&shared),
            frames: 0,
            media: 0,
            speed: Speed::ONE,
            switch: None,
        },
        AudioClock { shared },
    ))
}

/// The writing side, owned by the audio callback. Not `Clone`: there must be
/// exactly one writer for the sequence lock to be sound.
#[derive(Debug)]
pub struct ClockWriter {
    shared: Arc<Shared>,
    /// Device frames played since the last reset (private copy of `played`).
    frames: u64,
    /// Media units played since the last reset (private copy of `end`).
    media: u64,
    /// Speed of the last frames played.
    speed: Speed,
    /// The last speed change as published: (audible at, media units, before).
    switch: Option<(u64, u64, Speed)>,
}

impl ClockWriter {
    /// Restarts the clock at media time `base` with nothing played yet. Called
    /// when the output discards its buffer for a seek. The speed stays.
    pub fn reset(&mut self, base: Timestamp) {
        self.frames = 0;
        self.media = 0;
        self.switch = None;
        let base_ns = base.rescale(Rational::NANOSECOND).ticks;
        let speed = self.speed.to_bits();
        self.publish(|s| {
            s.base_ns.store(base_ns, Ordering::Relaxed);
            s.anchor_ns.store(0, Ordering::Relaxed);
            s.anchor.store(0, Ordering::Relaxed);
            s.before.store(speed, Ordering::Relaxed);
            s.after.store(speed, Ordering::Relaxed);
            s.end.store(0, Ordering::Relaxed);
            s.played.store(0, Ordering::Relaxed);
            s.at_ns.store(0, Ordering::Relaxed);
        });
        // The flush that a seek hold waited for has now been applied.
        self.shared.until_reset.store(false, Ordering::Relaxed);
        self.shared.frozen_ns.store(NOT_FROZEN, Ordering::Release);
    }

    /// Records a callback that handed `frames` real device frames, played
    /// at `speed`, to the device at `at`, the first of them audible after
    /// `latency`.
    pub fn advance(&mut self, frames: u64, speed: Speed, at: Instant, latency: Duration) {
        self.advance_switching(0, self.speed, frames, speed, at, latency);
    }

    /// Like [`advance`](Self::advance) for a callback in which the speed
    /// changed: its first `first` frames were played at `first_speed`, the
    /// following `rest` at `speed`.
    ///
    /// Samples handed over earlier are still being heard during the output
    /// latency, so the clock keeps counting at the old speed until the
    /// first sample at the new one is audible, and only then switches.
    pub fn advance_switching(
        &mut self,
        first: u64,
        first_speed: Speed,
        rest: u64,
        speed: Speed,
        at: Instant,
        latency: Duration,
    ) {
        let frames = first + rest;
        if frames == 0 {
            // Only silence went out (underrun or end of stream). The media
            // frames already handed over are still timed by the callback that
            // carried them, so keep that one published: re-anchoring here
            // would subtract the latency again and pull the clock back by up
            // to `latency` while the last real samples are still playing.
            self.release_hold();
            return;
        }
        let rate = u64::from(self.shared.sample_rate);
        let at_ns = duration_ns(at.saturating_duration_since(self.shared.epoch));
        let latency_ns = duration_ns(latency);
        let audible_ns = at_ns.saturating_add(latency_ns);
        let start = self.media;
        // Where the speed changes, if it does: at the callback start (the
        // previous frames were at another speed) or after `first` frames.
        let before = if first > 0 { first_speed } else { self.speed };
        let switch_media = start.saturating_add(before.media_units(first));
        self.media = switch_media.saturating_add(speed.media_units(rest));
        self.frames += frames;
        self.speed = speed;
        if before != speed {
            let switch_ns = audible_ns.saturating_add(first * 1_000_000_000 / rate);
            self.switch = Some((switch_ns, switch_media, before));
        }
        let anchor = match self.switch {
            // Until it is heard, a change stays the anchor: earlier samples,
            // at the old speed, are playing before it.
            Some((ns, media, before)) if ns > at_ns => (ns, media, before),
            _ => {
                self.switch = None;
                (audible_ns, start, speed)
            }
        };
        let (end, played) = (self.media, self.frames);
        self.publish(|s| {
            s.anchor_ns.store(anchor.0, Ordering::Relaxed);
            s.anchor.store(anchor.1, Ordering::Relaxed);
            s.before.store(anchor.2.to_bits(), Ordering::Relaxed);
            s.after.store(speed.to_bits(), Ordering::Relaxed);
            s.end.store(end, Ordering::Relaxed);
            s.played.store(played, Ordering::Relaxed);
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

    /// Device frames played since the last reset.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The speed of the frames played last.
    pub fn speed(&self) -> Speed {
        self.speed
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
    anchor_ns: u64,
    anchor: u64,
    before: u32,
    after: u32,
    end: u64,
    played: u64,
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

    /// Device frames handed to the device since the last reset (excluding silence).
    pub fn frames_played(&self) -> u64 {
        self.snapshot().played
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
            // Time since the anchor became audible; before it, the speed
            // of the samples that were playing then applies.
            let since = i128::from(now_ns) - i128::from(snap.anchor_ns);
            let speed = if since >= 0 { snap.after } else { snap.before };
            let advanced = since * rate as i128 * i128::from(speed) / 1_000_000_000;
            (i128::from(snap.anchor) + advanced).clamp(0, i128::from(snap.end)) as u128
        };
        let played_ns = playing * 1_000_000_000 / (rate * u128::from(Speed::UNITS_PER_FRAME));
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
                anchor_ns: s.anchor_ns.load(Ordering::Relaxed),
                anchor: s.anchor.load(Ordering::Relaxed),
                before: s.before.load(Ordering::Relaxed),
                after: s.after.load(Ordering::Relaxed),
                end: s.end.load(Ordering::Relaxed),
                played: s.played.load(Ordering::Relaxed),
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
    speed: Speed,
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
            speed: Speed::ONE,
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

    pub fn speed(&self) -> Speed {
        self.speed
    }

    /// Media time from now on passes `speed` times as fast as wall-clock time.
    pub fn set_speed(&mut self, speed: Speed, now: Instant) {
        self.base_ns = self.position_ns(now);
        if self.started.is_some() {
            self.started = Some(now);
        }
        self.speed = speed;
    }

    pub fn position_at(&self, now: Instant) -> Timestamp {
        Timestamp::new(self.position_ns(now), Rational::NANOSECOND)
    }

    fn position_ns(&self, now: Instant) -> i64 {
        let elapsed = self
            .started
            .map_or(0, |t| duration_ns(now.saturating_duration_since(t)));
        let media = u128::from(elapsed) * u128::from(self.speed.to_bits())
            / u128::from(Speed::UNITS_PER_FRAME);
        self.base_ns
            .saturating_add(i64::try_from(media).unwrap_or(i64::MAX))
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

    fn one(frames: u64) -> u64 {
        Speed::ONE.media_units(frames)
    }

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
        w.advance(480, Speed::ONE, t0, 20 * MS);
        assert!((ms(c.position_at(t0)) - 0.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 20 * MS)) - 0.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 25 * MS)) - 5.0).abs() < 0.05);
        // Clamped at the end of what was written: 10 ms.
        assert!((ms(c.position_at(t0 + 100 * MS)) - 10.0).abs() < 0.05);
        // Next callback continues seamlessly.
        w.advance(480, Speed::ONE, t0 + 10 * MS, 20 * MS);
        assert!((ms(c.position_at(t0 + 37 * MS)) - 17.0).abs() < 0.05);
        assert_eq!(c.frames_played(), 960);
        assert_eq!(c.latency(), 20 * MS);
    }

    #[test]
    fn underrun_freezes_the_clock() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        w.advance(480, Speed::ONE, t0, Duration::ZERO);
        // Device ran dry: callbacks with no media frames.
        w.advance(0, Speed::ONE, t0 + 10 * MS, Duration::ZERO);
        w.advance(0, Speed::ONE, t0 + 20 * MS, Duration::ZERO);
        assert!((ms(c.position_at(t0 + 30 * MS)) - 10.0).abs() < 0.05);
    }

    #[test]
    fn end_of_stream_plays_out_the_latency() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        // 300 ms of audio in 10 ms callbacks, 32 ms output latency ...
        for i in 0..30u32 {
            w.advance(480, Speed::ONE, t0 + i * 10 * MS, 32 * MS);
        }
        // ... then the ring is empty and callbacks write silence.
        for i in 30..40u32 {
            w.advance(0, Speed::ONE, t0 + i * 10 * MS, 32 * MS);
        }
        // Last real callback at 290 ms, audible from 322 ms, ends at 332 ms.
        assert!((ms(c.position_at(t0 + 325 * MS)) - 293.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 395 * MS)) - 300.0).abs() < 0.05);
    }

    #[test]
    fn reset_rebases_after_seek() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        w.advance(48_000, Speed::ONE, t0, Duration::ZERO);
        let Some(ms_base) = Rational::new(1, 1000) else {
            panic!("rational");
        };
        w.reset(Timestamp::new(30_000, ms_base));
        assert!((ms(c.position_at(t0 + 500 * MS)) - 30_000.0).abs() < 0.05);
        w.advance(480, Speed::ONE, t0 + 600 * MS, Duration::ZERO);
        assert!((ms(c.position_at(t0 + 605 * MS)) - 30_005.0).abs() < 0.05);
    }

    #[test]
    fn freeze_holds_position() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        w.advance(4800, Speed::ONE, t0, Duration::ZERO);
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
        w.advance(4800, Speed::ONE, t0, Duration::ZERO);
        let Some(secs) = Rational::per_second(1) else {
            panic!("rational");
        };
        c.hold(Timestamp::new(9, secs));
        // Old samples still playing: callbacks must not release the hold.
        w.advance(480, Speed::ONE, t0 + 100 * MS, Duration::ZERO);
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
        w.advance(480, Speed::ONE, t0, Duration::ZERO);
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
    fn audio_clock_runs_at_the_speed_of_the_samples() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        // 10 ms of device time at 2x carry 20 ms of media.
        let fast = Speed::new(2.0);
        w.advance(480, fast, t0, Duration::ZERO);
        assert!((ms(c.position_at(t0 + 5 * MS)) - 10.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 50 * MS)) - 20.0).abs() < 0.05);
        // Halfway through the next callback the speed drops to 0.5x: 240
        // frames of each, 10 + 2.5 ms of media.
        let slow = Speed::new(0.5);
        w.advance_switching(240, fast, 240, slow, t0 + 10 * MS, Duration::ZERO);
        assert!((ms(c.position_at(t0 + 15 * MS)) - 30.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 19 * MS)) - 32.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 50 * MS)) - 32.5).abs() < 0.05);
        assert_eq!(c.frames_played(), 960);
    }

    #[test]
    fn speeding_up_never_moves_the_clock_back() {
        // 30 ms of output latency, 10 ms callbacks: when the first 2x
        // samples are written, three callbacks of 1x samples are still
        // ahead of them in the device.
        let (mut w, c) = clock();
        let t0 = Instant::now();
        let latency = 30 * MS;
        let mut last = 0.0;
        let mut check = |c: &AudioClock, from: u64, to: u64| {
            for t in from..to {
                let pos = ms(c.position_at(t0 + Duration::from_micros(t * 250)));
                assert!(
                    pos >= last - 1e-6,
                    "back from {last} to {pos} at {} ms",
                    t / 4
                );
                last = pos;
            }
        };
        for i in 0..5u32 {
            w.advance(480, Speed::ONE, t0 + i * 10 * MS, latency);
            check(&c, u64::from(i) * 40, u64::from(i + 1) * 40);
        }
        let fast = Speed::new(3.0);
        for i in 5..12u32 {
            w.advance(480, fast, t0 + i * 10 * MS, latency);
            // 1x until the first 3x sample is heard at 50 + 30 ms, 3x after.
            let now = t0 + i * 10 * MS;
            match i {
                7 => assert!((ms(c.position_at(now)) - 40.0).abs() < 0.05),
                9 => assert!((ms(c.position_at(now)) - 80.0).abs() < 0.05),
                _ => {}
            }
            check(&c, u64::from(i) * 40, u64::from(i + 1) * 40);
        }
    }

    #[test]
    fn system_clock_speed_changes_keep_the_position() {
        let t0 = Instant::now();
        let mut c = SystemClock::new();
        c.play(t0);
        c.set_speed(Speed::new(2.0), t0 + 100 * MS);
        assert!((ms(c.position_at(t0 + 100 * MS)) - 100.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 200 * MS)) - 300.0).abs() < 0.05);
        c.pause(t0 + 200 * MS);
        c.set_speed(Speed::new(0.5), t0 + 300 * MS);
        assert!((ms(c.position_at(t0 + 400 * MS)) - 300.0).abs() < 0.05);
        c.play(t0 + 400 * MS);
        assert!((ms(c.position_at(t0 + 500 * MS)) - 350.0).abs() < 0.05);
    }

    #[test]
    fn readers_never_see_torn_state() {
        let (mut w, c) = clock();
        let reader = std::thread::spawn(move || {
            for _ in 0..200_000 {
                let s = c.snapshot();
                // The writer always keeps end = anchor + 480 frames and
                // latency = played - 480 (both from the same callback).
                assert!(s.end == 0 || s.end == s.anchor + one(480), "{s:?}");
                assert!(s.end == 0 || s.latency_ns + 480 == s.played, "{s:?}");
            }
        });
        let t0 = Instant::now();
        for i in 0..200_000u64 {
            w.frames = i * 480;
            w.media = one(i * 480);
            w.advance(480, Speed::ONE, t0, Duration::from_nanos(i * 480));
        }
        assert!(reader.join().is_ok());
    }
}
