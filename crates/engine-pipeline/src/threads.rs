//! The bodies of the pipeline threads.

use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use engine_audio::{AudioConverter, AudioSink, TimeStretch};
use engine_codec::AudioDecoder;
use engine_codec::disposable::DisposableFilter;
use engine_core::{Rational, Speed, Timestamp};
use engine_demux::Demuxer;
use engine_io::SourceStatus;
use engine_media::{MediaType, Packet};
use engine_video::VideoFrame;

use crate::fallback::{Output, VideoDecoding};
use crate::queue::Item;
use crate::stats::DecoderStats;
use crate::subtitles::StreamDecoders;
use crate::{Command, Events, PipelineEvent, SeekMode, Shared};

/// How long the audio thread sleeps while the sink is full. A tenth of the
/// sink's typical 200 ms buffer: frequent enough to keep it topped up,
/// rare enough to cost nothing.
const SINK_POLL: Duration = Duration::from_millis(10);

pub(crate) struct Routes {
    pub(crate) audio: Option<usize>,
    pub(crate) video: Option<usize>,
    pub(crate) subtitles: StreamDecoders,
}

fn current(shared: &Shared) -> u64 {
    shared.generation.load(Ordering::Acquire)
}

fn stopped(shared: &Shared) -> bool {
    shared.stop.is_cancelled()
}

/// Feeds a stream's [`DecoderStats`], if the pipeline keeps them.
#[derive(Clone, Copy)]
pub(crate) struct Meter<'a>(pub(crate) Option<&'a DecoderStats>);

impl Meter<'_> {
    /// Runs a decoder call, adding its duration to the decode time and
    /// counting a failure as an error.
    pub(crate) fn call<T, E>(self, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let start = Instant::now();
        let result = f();
        if let Some(s) = self.0 {
            s.busy(start.elapsed());
            if result.is_err() {
                s.error();
            }
        }
        result
    }

    pub(crate) fn packet(self) {
        if let Some(s) = self.0 {
            s.packet();
        }
    }

    pub(crate) fn frame(self) {
        if let Some(s) = self.0 {
            s.frame();
        }
    }
}

fn ns(d: Duration) -> Timestamp {
    Timestamp::new(
        i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Rational::NANOSECOND,
    )
}

/// Reads packets and routes them to the decode threads. At end of file it
/// waits for a seek (or shutdown).
///
/// Shutdown cancels the source, so a read or seek that blocks returns at
/// once with an error (or what the demuxer makes of one: the end of the
/// file), which is not reported. `source` tells a timeout from both.
pub(crate) fn demux(
    shared: &Shared,
    mut demuxer: Box<dyn Demuxer>,
    source: &SourceStatus,
    mut routes: Routes,
    commands: &mpsc::Receiver<Command>,
    events: &Events,
) {
    let mut generation = 0u64;
    let mut at_eof = false;
    let broadcast = |item: &dyn Fn() -> Item| {
        for q in [&shared.audio_q, &shared.video_q].into_iter().flatten() {
            q.push(item(), shared);
        }
    };
    loop {
        if stopped(shared) {
            return;
        }
        // At EOF there is nothing to do but wait for a command.
        let command = if at_eof {
            match commands.recv_timeout(Duration::from_millis(100)) {
                Ok(c) => Some(c),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            commands.try_recv().ok()
        };
        // Only the newest of several queued seeks matters, but an audio
        // track change in an older one still applies.
        let command = command.map(|c| commands.try_iter().fold(c, Command::then));
        if let Some(Command::Seek {
            generation: g,
            target,
            mode,
            audio,
        }) = command
        {
            generation = g;
            if audio.is_some() {
                // From the seek on, the new track's packets go to the audio
                // thread, which takes its decoder at this seek's flush.
                routes.audio = audio;
            }
            at_eof = false;
            // A keyframe seek becomes an exact seek to the keyframe's time.
            let target = match (mode, routes.video) {
                (SeekMode::Exact, _) | (_, None) => target,
                (mode, Some(video)) => {
                    keyframe_near(&mut *demuxer, video, target, mode == SeekMode::NextKeyframe)
                        .unwrap_or(target)
                }
            };
            let sought = demuxer.seek(target);
            if stopped(shared) {
                return;
            }
            // After a timeout the next read fails too and reports it.
            if let Err(e) = sought
                && !source.timed_out()
            {
                let _ = events.send(PipelineEvent::ReadError(format!("seek: {e}")));
            }
            routes.subtitles.reset(shared);
            broadcast(&|| Item::Flush {
                generation: g,
                target,
            });
            continue;
        }
        if generation < current(shared) {
            // A seek is on its way through the command channel.
            std::thread::yield_now();
            continue;
        }
        let packet = match demuxer.read_packet() {
            Ok(Some(p)) => p,
            end => {
                if stopped(shared) {
                    return;
                }
                if source.timed_out() {
                    let _ = events.send(PipelineEvent::ReadTimedOut);
                } else if let Err(e) = end {
                    let _ = events.send(PipelineEvent::ReadError(e.to_string()));
                } else {
                    routes.subtitles.finish(shared);
                }
                broadcast(&|| Item::Eof { generation });
                at_eof = true;
                continue;
            }
        };
        let queue = if Some(packet.stream_index) == routes.audio {
            shared.audio_q.as_ref()
        } else if Some(packet.stream_index) == routes.video {
            shared.video_q.as_ref()
        } else {
            // Subtitles are decoded here, into the shared store.
            routes.subtitles.decode(&packet, shared, events);
            None
        };
        if let Some(q) = queue {
            q.push(Item::Packet { generation, packet }, shared);
        }
    }
}

/// The longest run of video packets read looking for the next keyframe
/// (beyond it the seek is exact): a few minutes of video at typical
/// keyframe intervals.
const KEYFRAME_SCAN_LIMIT: usize = 10_000;

/// The presentation time of the keyframe a keyframe seek to `target` lands
/// on: the last one at or before it, or with `forward` the first one at or
/// after it. `None` (seek exactly) when there is none, on a read error, or
/// when the demuxer's keyframe lies after the target. Leaves the demuxer
/// at an arbitrary position: the caller seeks again.
fn keyframe_near(
    demuxer: &mut dyn Demuxer,
    video: usize,
    target: Duration,
    forward: bool,
) -> Option<Duration> {
    demuxer.seek(target).ok()?;
    let mut scanned = 0;
    while scanned < KEYFRAME_SCAN_LIMIT {
        let packet = demuxer.read_packet().ok()??;
        if packet.stream_index != video {
            continue;
        }
        scanned += 1;
        let at = packet.pts_timestamp().and_then(|t| t.to_duration());
        if scanned == 1 && !forward {
            // The demuxer starts at the keyframe before the target.
            return at.filter(|&t| packet.is_keyframe && t <= target);
        }
        if packet.is_keyframe && at.is_some_and(|t| t >= target) {
            return at;
        }
    }
    None
}

/// Decodes audio, converts it to the sink's format, stretches it to the
/// playback speed and writes it.
pub(crate) fn audio(
    shared: &Shared,
    mut end: Option<Duration>,
    mut decoder: Box<dyn AudioDecoder>,
    mut sink: Box<dyn AudioSink>,
    events: &Events,
) {
    let Some(queue) = shared.audio_q.as_ref() else {
        return;
    };
    let meter = Meter(shared.audio_stats.as_ref());
    let mut converter = match AudioConverter::new(sink.sample_rate(), sink.channels()) {
        Ok(c) => c,
        Err(e) => {
            let _ = events.send(PipelineEvent::StreamSkipped {
                media: MediaType::Audio,
                reason: e.to_string(),
            });
            return;
        }
    };
    let mut stretch = TimeStretch::new(sink.sample_rate(), sink.channels());
    let mut converted = Vec::new();
    let mut out = Vec::new();
    // Samples before this time are dropped: encoder pre-roll at the start,
    // the overshoot of a keyframe seek after one.
    let mut trim = Duration::ZERO;
    let report = |message: String| {
        let _ = events.send(PipelineEvent::DecodeError {
            media: MediaType::Audio,
            message,
        });
    };

    while let Some(item) = queue.pop(shared) {
        let generation = item.generation();
        if generation < current(shared) {
            continue;
        }
        // A new speed applies from the next samples written; the sink may
        // ask to wait while its previous change is still buffered.
        let speed = Speed::from_bits(shared.speed.load(Ordering::Relaxed));
        if speed != stretch.speed() && sink.set_speed(speed) {
            stretch.set_speed(speed);
        }
        let at_eof = match item {
            Item::Flush { target, .. } => {
                // Another audio track was selected: its decoder takes over.
                let new = {
                    let mut slot = crate::queue::lock(&shared.new_audio);
                    match slot.take() {
                        Some(n) if n.generation > generation => {
                            *slot = Some(n);
                            None
                        }
                        other => other,
                    }
                };
                if let Some(new) = new {
                    decoder = new.decoder;
                    end = new.end;
                }
                decoder.flush();
                converter.reset();
                stretch.reset();
                sink.flush(ns(target));
                trim = target;
                continue;
            }
            Item::Packet { packet, .. } => {
                meter.packet();
                if let Err(e) = meter.call(|| decoder.send_packet(&packet)) {
                    report(e.to_string());
                }
                false
            }
            Item::Eof { .. } => {
                if let Err(e) = meter.call(|| decoder.send_eof()) {
                    report(e.to_string());
                }
                true
            }
        };
        out.clear();
        converted.clear();
        loop {
            match meter.call(|| decoder.receive_frame()) {
                Ok(Some(frame)) => {
                    meter.frame();
                    let rate = f64::from(frame.sample_rate);
                    let from = (trim.as_secs_f64() * rate).round() as i64;
                    // Encoders pad the last frame; the container's duration
                    // says where the real audio ends.
                    let to = end.map_or(i64::MAX, |e| (e.as_secs_f64() * rate).round() as i64);
                    let samples = frame.samples_between(from, to);
                    if !samples.is_empty()
                        && let Err(e) = converter.push(&frame, samples, &mut converted)
                    {
                        report(e.to_string());
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    report(e.to_string());
                    break;
                }
            }
        }
        if at_eof && let Err(e) = converter.finish(&mut converted) {
            report(e.to_string());
        }
        stretch.push(&converted, &mut out);
        if at_eof {
            stretch.finish(&mut out);
        }
        if !write_all(shared, sink.as_mut(), &out, generation) {
            continue;
        }
        if at_eof {
            sink.finish();
            shared.audio_done.store(generation, Ordering::Release);
            shared.wake.wake();
        }
    }
}

/// Writes everything, sleeping while the sink is full. `false` if a seek or
/// shutdown made the data obsolete.
fn write_all(shared: &Shared, sink: &mut dyn AudioSink, mut data: &[f32], generation: u64) -> bool {
    while !data.is_empty() {
        if stopped(shared) || generation < current(shared) {
            return false;
        }
        let n = sink.write(data);
        data = &data[n..];
        if !data.is_empty() {
            std::thread::sleep(SINK_POLL);
        }
    }
    true
}

/// Decodes video into the frame queue, implementing exact seeking.
pub(crate) fn video(shared: &Shared, mut decoding: VideoDecoding, events: &Events) {
    let Some(queue) = shared.video_q.as_ref() else {
        return;
    };
    let stats = shared.video_stats.as_ref();
    let out = Output {
        meter: Meter(stats),
        stats,
        events,
    };
    let mut seek = SeekFilter::new(Duration::ZERO);
    seek.active = false;
    let disposable = DisposableFilter::for_stream(&decoding.stream().codec);

    while let Some(item) = queue.pop(shared) {
        let generation = item.generation();
        if generation < current(shared) {
            continue;
        }
        // Before a seek target, pictures nothing refers to need not be
        // decoded at all (ADR 0027).
        let skip = matches!(&item, Item::Packet { packet, .. }
            if seek.before_target(packet)
                && disposable.is_some_and(|d| d.is_disposable(&packet.data)));
        // Frames of a superseded generation are refused by the queue; the
        // rest of the batch is then dropped too.
        let mut stale = false;
        let mut emit = |frame: VideoFrame| {
            for f in seek.accept(frame) {
                if stale || !shared.frames.push(generation, f, shared) {
                    stale = true;
                }
            }
        };
        match item {
            Item::Flush { target, .. } => {
                decoding.flush();
                seek = SeekFilter::new(target);
            }
            Item::Packet { packet, .. } => {
                if !skip {
                    decoding.packet(packet, &out, &mut emit);
                }
            }
            Item::Eof { .. } => {
                decoding.eof(&out, &mut emit);
                if let Some(f) = seek.finish() {
                    shared.frames.push(generation, f, shared);
                }
                shared.video_done.store(generation, Ordering::Release);
                shared.wake.wake();
            }
        }
    }
}

/// After a seek, keeps the last frame at or before the target and every
/// frame after it; earlier frames (decoded only because the seek landed on
/// an earlier keyframe) are dropped.
pub(crate) struct SeekFilter {
    target_ns: i64,
    active: bool,
    pending: Option<VideoFrame>,
}

impl SeekFilter {
    pub(crate) fn new(target: Duration) -> Self {
        Self {
            target_ns: i64::try_from(target.as_nanos()).unwrap_or(i64::MAX),
            active: true,
            pending: None,
        }
    }

    /// Whether `packet`'s picture ends at least one frame before the target,
    /// so it cannot be the one on screen at the target even if the frame
    /// after it comes late (variable frame rate). `false` without a
    /// timestamp or duration.
    pub(crate) fn before_target(&self, packet: &Packet) -> bool {
        let (Some(pts), Some(duration)) = (packet.pts_timestamp(), packet.duration) else {
            return false;
        };
        if duration <= 0 {
            return false;
        }
        let ns = |t: Timestamp| t.rescale(Rational::NANOSECOND).ticks;
        let pts = ns(pts);
        let duration = ns(Timestamp::new(duration, packet.time_base));
        self.active && pts.saturating_add(duration.saturating_mul(2)) <= self.target_ns
    }

    /// Returns the frames to queue (zero, one or two).
    pub(crate) fn accept(&mut self, frame: VideoFrame) -> Vec<VideoFrame> {
        if !self.active {
            return vec![frame];
        }
        let pts = crate::frame_ns(&frame);
        if pts < self.target_ns {
            // A newer candidate for "the frame on screen at the target".
            self.pending = Some(frame);
            return Vec::new();
        }
        self.active = false;
        if pts == self.target_ns {
            self.pending = None;
            return vec![frame];
        }
        match self.pending.take() {
            Some(p) => vec![p, frame],
            None => vec![frame],
        }
    }

    /// At end of stream: a seek past the last frame still shows the last frame.
    pub(crate) fn finish(&mut self) -> Option<VideoFrame> {
        self.active = false;
        self.pending.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_video::{FrameData, PixelFormat};

    fn frame(ms: i64) -> VideoFrame {
        VideoFrame {
            pts: Some(ms),
            time_base: Rational::new(1, 1000).unwrap_or(Rational::NANOSECOND),
            width: 2,
            height: 2,
            format: PixelFormat::Nv12,
            data: FrameData::Cpu(Vec::new()),
            color: Default::default(),
        }
    }

    fn pts(v: &[VideoFrame]) -> Vec<i64> {
        v.iter().filter_map(|f| f.pts).collect()
    }

    #[test]
    fn seek_filter_keeps_frame_covering_target() {
        let mut s = SeekFilter::new(Duration::from_millis(100));
        assert!(s.accept(frame(0)).is_empty());
        assert!(s.accept(frame(40)).is_empty());
        assert!(s.accept(frame(80)).is_empty());
        assert_eq!(pts(&s.accept(frame(120))), vec![80, 120]);
        assert_eq!(pts(&s.accept(frame(160))), vec![160]);
    }

    #[test]
    fn seek_filter_exact_hit_drops_pending() {
        let mut s = SeekFilter::new(Duration::from_millis(80));
        assert!(s.accept(frame(40)).is_empty());
        assert_eq!(pts(&s.accept(frame(80))), vec![80]);
    }

    #[test]
    fn seek_past_end_shows_last_frame() {
        let mut s = SeekFilter::new(Duration::from_secs(10));
        assert!(s.accept(frame(40)).is_empty());
        assert!(s.accept(frame(80)).is_empty());
        assert_eq!(s.finish().and_then(|f| f.pts), Some(80));
    }
}
