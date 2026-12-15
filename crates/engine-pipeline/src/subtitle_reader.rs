//! Reading the file's subtitle streams apart from playback.
//!
//! Normally the demux thread decodes subtitles as it passes them, a few
//! seconds ahead of playback. With a subtitle delay the cues wanted lie
//! elsewhere: later in the file than the demuxer has read, or before the
//! point a seek resumed from. The [`SubtitleReader`] then takes over: a
//! thread with its own demuxer on the same file that keeps the cues around
//! one time (the player's position less the delay) in the shared store.
//!
//! It reads a window, not the whole file, because Matroska need not index
//! its subtitles: finding them all would mean walking every block of a file
//! of many gigabytes. Within the window it asks the demuxer for subtitle
//! data only, so picture and sound are skipped over, not read.
//!
//! Once it has started it stays the only writer of the streams' cues (the
//! demux thread stops decoding them), whatever the delay becomes. See
//! ADR 0029.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use engine_demux::Demuxer;
use engine_io::{IoOptions, Source};
use engine_media::MediaType;

use crate::subtitles::StreamDecoders;
use crate::{Events, PipelineEvent, Shared, TrackId};

/// How far past the time followed the file is read. The reader goes on
/// when less than half of it is left.
const AHEAD: Duration = Duration::from_secs(20);
/// How far before the time followed reading starts after a jump, for cues
/// already on screen there in files that do not index them.
const LOOKBACK: Duration = Duration::from_secs(10);

/// The part of the file read since the last jump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Covered {
    from: Duration,
    /// `Duration::MAX` once the end of the file was reached.
    upto: Duration,
    /// Reading failed at `upto`: go on only after a jump past it.
    broken: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Wait,
    Read,
    Jump,
}

impl Covered {
    /// What it takes to have the cues from `t` to `ahead` after it.
    fn step(&self, t: Duration, ahead: Duration) -> Step {
        if t < self.from || t.saturating_sub(LOOKBACK) > self.upto {
            Step::Jump
        } else if !self.broken && t.saturating_add(ahead) > self.upto {
            Step::Read
        } else {
            Step::Wait
        }
    }
}

#[derive(Debug)]
struct State {
    stop: bool,
    /// The time followed.
    target: Duration,
    /// `None` until the first jump.
    covered: Option<Covered>,
}

impl State {
    fn step(&self, ahead: Duration) -> Step {
        self.covered
            .map_or(Step::Jump, |c| c.step(self.target, ahead))
    }
}

#[derive(Debug)]
struct Control {
    state: Mutex<State>,
    changed: Condvar,
}

impl Control {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Plain values: a panic cannot leave them inconsistent.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until there is something to do and says what, and for which
    /// time; `None` to stop.
    fn next(&self) -> Option<(Step, Duration)> {
        let mut state = self.lock();
        let mut ahead = AHEAD;
        loop {
            if state.stop {
                return None;
            }
            match state.step(ahead) {
                Step::Wait => {
                    ahead = AHEAD / 2;
                    state = self
                        .changed
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                step => return Some((step, state.target)),
            }
        }
    }
}

/// The reader's handle; dropping it stops and joins the thread. A read
/// that blocks ends only when the [`IoOptions`] given at the start are
/// cancelled, so do that first.
#[derive(Debug)]
pub(crate) struct SubtitleReader {
    control: Arc<Control>,
    /// `None` if the thread could not be started.
    thread: Option<JoinHandle<()>>,
}

impl SubtitleReader {
    /// Starts reading the streams of `tracks` (stream index, track) around
    /// `target`. Failures are reported as events and leave subtitles to
    /// the demux thread.
    pub(crate) fn start(
        source: Source,
        io: IoOptions,
        tracks: Vec<(usize, TrackId)>,
        target: Duration,
        shared: Arc<Shared>,
        events: Events,
    ) -> Self {
        let control = Arc::new(Control {
            state: Mutex::new(State {
                stop: false,
                target,
                covered: None,
            }),
            changed: Condvar::new(),
        });
        let (c, ev) = (Arc::clone(&control), events.clone());
        let thread = std::thread::Builder::new()
            .name("cadence-subtitles".into())
            .spawn(move || run(&source, &io, &tracks, &c, &shared, &ev))
            .map_err(|e| report(&events, &e.to_string()))
            .ok();
        Self { control, thread }
    }

    /// Moves the time followed to `t`.
    pub(crate) fn follow(&self, t: Duration) {
        let mut state = self.control.lock();
        state.target = t;
        // Called for every displayed frame: wake the thread only for work.
        if state.step(AHEAD / 2) != Step::Wait {
            self.control.changed.notify_one();
        }
    }
}

impl Drop for SubtitleReader {
    fn drop(&mut self) {
        self.control.lock().stop = true;
        self.control.changed.notify_one();
        if let Some(t) = self.thread.take() {
            // A panicked thread has nothing left to clean up.
            let _ = t.join();
        }
    }
}

fn report(events: &Events, error: &str) {
    let _ = events.send(PipelineEvent::DecodeError {
        media: MediaType::Subtitle,
        message: format!("reading subtitles for the delay: {error}"),
    });
}

fn run(
    source: &Source,
    io: &IoOptions,
    tracks: &[(usize, TrackId)],
    control: &Control,
    shared: &Shared,
    events: &Events,
) {
    let opened = source
        .open_cancellable(io)
        .map_err(engine_demux::DemuxError::from)
        .and_then(|s| Ok((s.status(), engine_demux::open(Box::new(s))?)));
    let (status, mut demuxer) = match opened {
        Ok(opened) => opened,
        Err(_) if io.cancel.is_cancelled() => return,
        Err(e) => return report(events, &e.to_string()),
    };
    demuxer.read_data_of(Some(MediaType::Subtitle));
    let mut decoders = StreamDecoders::for_reader(demuxer.streams(), tracks);
    decoders.take_over(shared);
    // One damaged spot is met again after every jump before it; one report
    // is enough.
    let mut reported = false;
    while let Some((step, target)) = control.next() {
        let before = control.lock().covered;
        let done = match (step, before) {
            (Step::Read, Some(covered)) => {
                read(&mut *demuxer, covered, &mut decoders, shared, events)
            }
            _ => jump(&mut *demuxer, target, &mut decoders, shared),
        };
        // Neither is an end of the file, which demuxers may take it for.
        if io.cancel.is_cancelled() {
            return;
        }
        if status.timed_out() {
            return report(events, "the file did not answer in time");
        }
        let covered = done.unwrap_or_else(|e| {
            if !std::mem::replace(&mut reported, true) {
                report(events, &e.to_string());
            }
            // Try again past the damage, once playback is well beyond it.
            Covered {
                from: before
                    .filter(|_| step == Step::Read)
                    .map_or(target.saturating_sub(LOOKBACK), |c| c.from),
                upto: before
                    .filter(|_| step == Step::Read)
                    .map_or(target, |c| c.upto.max(target)),
                broken: true,
            }
        });
        control.lock().covered = Some(covered);
    }
}

/// Repositions to read from a little before `target`.
fn jump(
    demuxer: &mut dyn Demuxer,
    target: Duration,
    decoders: &mut StreamDecoders,
    shared: &Shared,
) -> engine_demux::Result<Covered> {
    let from = target.saturating_sub(LOOKBACK);
    demuxer.seek(from)?;
    decoders.reset(shared);
    Ok(Covered {
        from,
        upto: from,
        broken: false,
    })
}

/// Reads one packet. Those of picture and sound only tell how far the file
/// has been read; subtitles can be minutes apart.
fn read(
    demuxer: &mut dyn Demuxer,
    mut covered: Covered,
    decoders: &mut StreamDecoders,
    shared: &Shared,
    events: &Events,
) -> engine_demux::Result<Covered> {
    let Some(packet) = demuxer.read_packet()? else {
        decoders.finish(shared);
        shared.wake.wake();
        covered.upto = Duration::MAX;
        return Ok(covered);
    };
    if decoders.decode(&packet, shared, events) {
        // The consumer may be idle (paused), waiting for this cue.
        shared.wake.wake();
    } else if let Some(MediaType::Audio | MediaType::Video) = demuxer
        .streams()
        .get(packet.stream_index)
        .map(|s| s.media_type)
        && let Some(at) = packet.pts_timestamp().and_then(|t| t.to_duration())
    {
        covered.upto = covered.upto.max(at);
    }
    Ok(covered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_follow_the_window() {
        let s = Duration::from_secs;
        let c = Covered {
            from: s(100),
            upto: s(130),
            broken: false,
        };
        assert_eq!(c.step(s(110), s(20)), Step::Wait);
        assert_eq!(c.step(s(111), s(20)), Step::Read);
        // Just past what was read it is quicker to read on than to jump.
        assert_eq!(c.step(s(140), s(20)), Step::Read);
        assert_eq!(c.step(s(141), s(20)), Step::Jump);
        assert_eq!(c.step(s(99), s(20)), Step::Jump);

        // The end of the file: nothing more to read after it.
        let end = Covered {
            upto: Duration::MAX,
            ..c
        };
        assert_eq!(end.step(s(5000), s(20)), Step::Wait);
        assert_eq!(end.step(Duration::MAX, s(20)), Step::Wait);
        assert_eq!(end.step(s(10), s(20)), Step::Jump);

        // Damage is not read again until playback is past it.
        let broken = Covered { broken: true, ..c };
        assert_eq!(broken.step(s(140), s(20)), Step::Wait);
        assert_eq!(broken.step(s(141), s(20)), Step::Jump);
    }
}
