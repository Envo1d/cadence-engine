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
//! # Smoothing
//!
//! Each callback's timing wobbles: callbacks run a little early or late,
//! and WASAPI reports a latency that grows over the first callbacks after a
//! start (re-anchoring directly stepped the clock back by up to 17 ms). So a
//! new anchor does not replace the old one abruptly: the difference between
//! the position shown at the callback and the new line is kept as a *slew*
//! that shrinks linearly to zero, the clock running at most 10 % faster or
//! slower meanwhile. It never moves backwards. Differences over 50 ms are
//! real discontinuities and apply at once. After the device ran dry or
//! stalled (everything written has been heard), the clock instead waits at
//! the start of the next samples until they are audible.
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

/// The clock absorbs timing differences between callbacks by running at
/// most 1 / `SLEW_RATE_INV` (10 %) faster or slower than the audio.
const SLEW_RATE_INV: u64 = 10;
/// The shortest time over which a difference is absorbed.
const SLEW_MIN: Duration = Duration::from_millis(20);
/// Larger differences are discontinuities (a device stall, a lost
/// callback) and are applied at once.
const SLEW_LIMIT: Duration = Duration::from_millis(50);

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
    /// Slew: media units added to the computed position at `at_ns`,
    /// shrinking linearly to zero at `slew_end_ns` (see [`ClockWriter::advance_switching`]).
    slew: AtomicI64,
    slew_end_ns: AtomicU64,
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
        slew: AtomicI64::new(0),
        slew_end_ns: AtomicU64::new(0),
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
            s.slew.store(0, Ordering::Relaxed);
            s.slew_end_ns.store(0, Ordering::Relaxed);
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
        let current = self.current();
        let anchor = match self.switch {
            // Until it is heard, a change stays the anchor: earlier samples,
            // at the old speed, are playing before it.
            Some((ns, media, before)) if ns > at_ns => (ns, media, before.to_bits()),
            _ => {
                self.switch = None;
                // If everything handed over before has been heard already
                // (the device ran dry or stalled), nothing plays until these
                // samples are audible: the clock waits at their start (speed
                // 0 before the anchor) instead of extrapolating back.
                let starved = current.heard(at_ns, self.shared.sample_rate) >= current.end;
                (audible_ns, start, if starved { 0 } else { speed.to_bits() })
            }
        };
        let mut next = Snapshot {
            base_ns: 0,
            anchor_ns: anchor.0,
            anchor: anchor.1,
            before: anchor.2,
            after: speed.to_bits(),
            end: self.media,
            played: self.frames,
            at_ns,
            latency_ns,
            slew: 0,
            slew_end_ns: 0,
        };
        (next.slew, next.slew_end_ns) = self.slew(&current, &next, speed);
        self.publish(|s| {
            s.anchor_ns.store(next.anchor_ns, Ordering::Relaxed);
            s.anchor.store(next.anchor, Ordering::Relaxed);
            s.before.store(next.before, Ordering::Relaxed);
            s.after.store(next.after, Ordering::Relaxed);
            s.end.store(next.end, Ordering::Relaxed);
            s.played.store(next.played, Ordering::Relaxed);
            s.at_ns.store(at_ns, Ordering::Relaxed);
            s.latency_ns.store(latency_ns, Ordering::Relaxed);
            s.slew.store(next.slew, Ordering::Relaxed);
            s.slew_end_ns.store(next.slew_end_ns, Ordering::Relaxed);
        });
        // Done after publishing, so readers switch straight to the new state.
        self.release_hold();
    }

    /// The slew that keeps the published position continuous when `next`
    /// replaces the current state: `(media units, until)`.
    ///
    /// Each callback re-anchors the clock on its own timing (when it ran,
    /// the latency the device reports), and those wobble: callbacks run a
    /// millisecond early or late, and WASAPI reports a growing latency over
    /// the first callbacks after a start (13 ms in practice). Re-anchoring
    /// directly would make the position jump, backwards too. Instead the
    /// difference at this callback is kept as an offset that shrinks to
    /// zero, so the clock runs at most 10 % ([`SLEW_RATE_INV`]) faster or slower until
    /// it is back on the new line, and never moves backwards. A difference
    /// above [`SLEW_LIMIT`] is a real discontinuity and is applied at once.
    fn slew(&self, current: &Snapshot, next: &Snapshot, speed: Speed) -> (i64, u64) {
        let rate = self.shared.sample_rate;
        let shown = current.heard(next.at_ns, rate);
        // Nothing heard yet (start, seek): nothing to keep continuous.
        if shown == 0 {
            return (0, 0);
        }
        let target = next.unclamped(next.at_ns, rate);
        let error = i128::from(shown) - target;
        let units_per_s = i128::from(rate) * i128::from(Speed::UNITS_PER_FRAME);
        let error_ns = error.abs() * 1_000_000_000 / units_per_s;
        if error == 0 || error_ns > SLEW_LIMIT.as_nanos() as i128 {
            return (0, 0);
        }
        // Wall time to absorb it at SLEW_RATE of the playback speed.
        let wall_ns = error_ns * i128::from(Speed::UNITS_PER_FRAME) * i128::from(SLEW_RATE_INV)
            / i128::from(speed.to_bits());
        let span = u64::try_from(wall_ns)
            .unwrap_or(u64::MAX)
            .max(duration_ns(SLEW_MIN));
        // |error| < SLEW_LIMIT in media units fits an i64.
        (error as i64, next.at_ns.saturating_add(span))
    }

    /// The state as last published. The writer is the only one storing, so
    /// no sequence check is needed.
    fn current(&self) -> Snapshot {
        let s = &*self.shared;
        Snapshot {
            base_ns: s.base_ns.load(Ordering::Relaxed),
            anchor_ns: s.anchor_ns.load(Ordering::Relaxed),
            anchor: s.anchor.load(Ordering::Relaxed),
            before: s.before.load(Ordering::Relaxed),
            after: s.after.load(Ordering::Relaxed),
            end: s.end.load(Ordering::Relaxed),
            played: s.played.load(Ordering::Relaxed),
            at_ns: s.at_ns.load(Ordering::Relaxed),
            latency_ns: s.latency_ns.load(Ordering::Relaxed),
            slew: s.slew.load(Ordering::Relaxed),
            slew_end_ns: s.slew_end_ns.load(Ordering::Relaxed),
        }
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
    slew: i64,
    slew_end_ns: u64,
}

impl Snapshot {
    /// Media units heard at `now_ns` (since the epoch), before the clamp:
    /// interpolated from the anchor, plus what is left of the slew.
    fn unclamped(&self, now_ns: u64, sample_rate: u32) -> i128 {
        // Time since the anchor became audible; before it, the speed of
        // the samples that were playing then applies.
        let since = i128::from(now_ns) - i128::from(self.anchor_ns);
        let speed = if since >= 0 { self.after } else { self.before };
        let advanced = since * i128::from(sample_rate) * i128::from(speed) / 1_000_000_000;
        i128::from(self.anchor) + advanced + self.slew_at(now_ns)
    }

    /// The slew left at `now_ns`: all of it up to the callback that set it,
    /// then shrinking linearly to zero at `slew_end_ns`.
    fn slew_at(&self, now_ns: u64) -> i128 {
        if self.slew == 0 || now_ns >= self.slew_end_ns {
            return 0;
        }
        let span = self.slew_end_ns.saturating_sub(self.at_ns).max(1);
        let left = self.slew_end_ns - now_ns.max(self.at_ns);
        i128::from(self.slew) * i128::from(left) / i128::from(span)
    }

    /// Media units heard at `now_ns`: nothing before audio has flowed, and
    /// never more than what was handed to the device.
    fn heard(&self, now_ns: u64, sample_rate: u32) -> u64 {
        if self.at_ns == 0 && self.end == 0 {
            return 0;
        }
        // In range after the clamp.
        self.unclamped(now_ns, sample_rate)
            .clamp(0, i128::from(self.end)) as u64
    }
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
        let now_ns = duration_ns(now.saturating_duration_since(self.shared.epoch));
        let playing = snap.heard(now_ns, self.shared.sample_rate) as u128;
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
                slew: s.slew.load(Ordering::Relaxed),
                slew_end_ns: s.slew_end_ns.load(Ordering::Relaxed),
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

    /// Samples the position every 0.5 ms from `from` to `to`.
    fn trace(c: &AudioClock, from: Instant, to: Instant) -> Vec<f64> {
        let mut out = Vec::new();
        let mut t = from;
        while t <= to {
            out.push(ms(c.position_at(t)));
            t += Duration::from_micros(500);
        }
        out
    }

    fn assert_monotonic(positions: &[f64]) {
        for w in positions.windows(2) {
            assert!(
                w[1] >= w[0] - 1e-6,
                "clock moved back: {} -> {}",
                w[0],
                w[1]
            );
        }
    }

    #[test]
    fn growing_start_latency_is_absorbed_without_moving_back() {
        // WASAPI after a start: the reported latency grows from 20 to 33 ms
        // over the first callbacks. Re-anchoring directly would step back.
        let (mut w, c) = clock();
        let t0 = Instant::now();
        let latency = |i: u32| if i < 3 { 20 * MS } else { 33 * MS };
        let mut positions = Vec::new();
        for i in 0..40u32 {
            let at = t0 + i * 10 * MS;
            w.advance(480, Speed::ONE, at, latency(i));
            positions.extend(trace(&c, at, at + 10 * MS - Duration::from_micros(1)));
        }
        assert_monotonic(&positions);
        // 13 ms absorbed at 10 % takes 130 ms; by 400 ms the clock is on the
        // new line: 400 ms - 33 ms.
        let t = t0 + 395 * MS;
        assert!(
            (ms(c.position_at(t)) - 362.0).abs() < 0.05,
            "{}",
            ms(c.position_at(t))
        );
    }

    #[test]
    fn callback_jitter_is_smoothed() {
        let (mut w, c) = clock();
        let t0 = Instant::now();
        let jitter: [i64; 8] = [0, 900, -700, 300, -1000, 600, 0, -400];
        let at = |i: u32| {
            let j = jitter[i as usize % jitter.len()];
            let base = t0 + Duration::from_millis(5) + i * 10 * MS;
            let shift = Duration::from_micros(j.unsigned_abs());
            if j >= 0 { base + shift } else { base - shift }
        };
        let mut positions = Vec::new();
        for i in 0..64u32 {
            w.advance(480, Speed::ONE, at(i), 20 * MS);
            // Read until the next callback runs.
            positions.extend(trace(&c, at(i), at(i + 1) - Duration::from_micros(1)));
        }
        assert_monotonic(&positions);
    }

    #[test]
    fn a_stalled_device_waits_for_new_samples() {
        // The device stalls for 100 ms: everything written has been heard,
        // and the clock waits at the end of it until the next samples are
        // audible instead of stepping back to meet their timing.
        let (mut w, c) = clock();
        let t0 = Instant::now();
        w.advance(480, Speed::ONE, t0, 20 * MS);
        w.advance(480, Speed::ONE, t0 + 10 * MS, 20 * MS);
        w.advance(480, Speed::ONE, t0 + 120 * MS, 20 * MS);
        // The third callback's first sample (10 ms of media) is heard at 140 ms.
        assert_monotonic(&trace(&c, t0 + 120 * MS, t0 + 200 * MS));
        assert!((ms(c.position_at(t0 + 125 * MS)) - 20.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 140 * MS)) - 20.0).abs() < 0.05);
        assert!((ms(c.position_at(t0 + 145 * MS)) - 25.0).abs() < 0.05);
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
