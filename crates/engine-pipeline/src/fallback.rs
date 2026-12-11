//! Video decoding with mid-stream fallback to another backend.
//!
//! The registry already falls back when a backend refuses to *open* a
//! decoder. Some failures only show up once data flows: a hardware decoder
//! accepts the stream configuration and then fails on the first picture (an
//! unusual profile, a driver bug), or the GPU device is lost mid-playback.
//! [`VideoDecoding`] wraps the active decoder and, when it fails, opens the
//! next backend that has not been tried yet and carries on.
//!
//! # Not losing pictures
//!
//! A decoder can only start at a keyframe, so the packets since the last
//! keyframe are kept (moved, not copied, after they were sent). On a switch
//! they are replayed into the new decoder. Frames the old decoder already
//! delivered come out a second time; everything up to the newest delivered
//! timestamp is dropped. If the group of pictures is too large to keep, the
//! new decoder waits for the next keyframe instead: the picture freezes
//! briefly, but memory stays bounded.
//!
//! # When to switch
//!
//! * A backend failure ([`DecodeError::Backend`]) or an unsupported stream
//!   ([`DecodeError::Unsupported`]) switches at once.
//! * Invalid data ([`DecodeError::InvalidData`]) is normally a damaged
//!   packet: it is reported and decoding continues. Only if a decoder has
//!   not produced a single frame yet do a few of them in a row count as the
//!   decoder not understanding the stream.
//! * A decoder that swallows packets without ever producing a frame is
//!   treated as failed after [`STALL_PACKETS`] packets.
//!
//! If no other backend can open the stream, the current decoder stays and
//! errors are reported as before.

use engine_codec::{DecodeError, DecoderOptions, Registry, VideoDecoder};
use engine_media::{MediaType, Packet, StreamInfo};
use engine_video::{PixelFormat, VideoFrame};

use crate::PipelineEvent;
use crate::stats::DecoderStats;
use crate::threads::Meter;

/// Packets since the last keyframe kept for replay, by payload size.
const REPLAY_LIMIT_BYTES: usize = 64 * 1024 * 1024;

/// Packets (counted from the first keyframe) a decoder may take without
/// producing a frame. Reordering delays output by at most 16 frames in
/// H.264/HEVC, so this is generous.
pub(crate) const STALL_PACKETS: u32 = 48;

/// Invalid-data errors in a row, before the first frame, that count as the
/// decoder not understanding the stream.
const EARLY_ERRORS: u32 = 3;

/// What is needed to open another decoder for the stream.
#[derive(Debug)]
pub(crate) struct Reopen {
    pub(crate) registry: Registry,
    pub(crate) options: DecoderOptions,
    pub(crate) stream: StreamInfo,
}

/// Where decoded frames and notices go.
pub(crate) struct Output<'a> {
    pub(crate) meter: Meter<'a>,
    pub(crate) stats: Option<&'a DecoderStats>,
    pub(crate) events: &'a crate::Events,
}

impl Output<'_> {
    fn report(&self, e: &DecodeError) {
        let _ = self.events.send(PipelineEvent::DecodeError {
            media: MediaType::Video,
            message: e.to_string(),
        });
    }
}

pub(crate) struct VideoDecoding {
    decoder: Box<dyn VideoDecoder>,
    backend: &'static str,
    reopen: Reopen,
    /// Backends that failed on this stream, never tried again.
    excluded: Vec<&'static str>,
    /// No other backend could open the stream; stop trying.
    exhausted: bool,
    /// Number of switches so far (lets `eof` notice a switch).
    switches: u32,

    replay: Vec<Packet>,
    replay_bytes: usize,
    replay_overflow: bool,
    /// Drop packets until the next keyframe (after a switch without replay).
    wait_keyframe: bool,

    /// The current decoder has delivered at least one frame.
    produced: bool,
    early_errors: u32,
    /// Packets sent to the current decoder since its first keyframe.
    packets_since_key: Option<u32>,

    /// Newest timestamp delivered since the last flush, by any decoder.
    newest_pts: Option<i64>,
    /// After a switch: frames at or before this were already delivered.
    resume_after: Option<i64>,
    /// Last seen frame layout, so stats lock only on a change.
    seen: Option<(PixelFormat, bool)>,
}

impl std::fmt::Debug for VideoDecoding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoDecoding")
            .field("backend", &self.backend)
            .field("excluded", &self.excluded)
            .field("replay", &self.replay.len())
            .finish_non_exhaustive()
    }
}

impl VideoDecoding {
    pub(crate) fn new(
        decoder: Box<dyn VideoDecoder>,
        backend: &'static str,
        reopen: Reopen,
    ) -> Self {
        Self {
            decoder,
            backend,
            reopen,
            excluded: Vec::new(),
            exhausted: false,
            switches: 0,
            replay: Vec::new(),
            replay_bytes: 0,
            replay_overflow: false,
            wait_keyframe: false,
            produced: false,
            early_errors: 0,
            packets_since_key: None,
            newest_pts: None,
            resume_after: None,
            seen: None,
        }
    }

    /// The stream being decoded.
    pub(crate) fn stream(&self) -> &StreamInfo {
        &self.reopen.stream
    }

    /// Discards all state before a seek.
    pub(crate) fn flush(&mut self) {
        self.decoder.flush();
        self.clear_replay();
        self.wait_keyframe = false;
        self.early_errors = 0;
        self.newest_pts = None;
        self.resume_after = None;
    }

    /// Decodes one packet; frames go to `emit`.
    pub(crate) fn packet(
        &mut self,
        packet: Packet,
        out: &Output<'_>,
        emit: &mut dyn FnMut(VideoFrame),
    ) {
        if self.wait_keyframe {
            if !packet.is_keyframe {
                return;
            }
            self.wait_keyframe = false;
        }
        if packet.is_keyframe {
            self.clear_replay();
            self.packets_since_key.get_or_insert(0);
        }
        out.meter.packet();
        let sent = out.meter.call(|| self.decoder.send_packet(&packet));
        if let Some(n) = &mut self.packets_since_key {
            *n += 1;
        }
        self.remember(packet);
        let switches = self.switches;
        if let Err(e) = sent {
            self.failed(&e, out, emit);
        }
        if switches == self.switches {
            self.drain(out, emit);
        }
        if !self.produced && self.packets_since_key.is_some_and(|n| n >= STALL_PACKETS) {
            let reason = format!("no picture after {STALL_PACKETS} packets");
            // Without an alternative, stop checking: the decoder stays.
            if !self.switch(reason, out, emit) {
                self.packets_since_key = None;
            }
        }
    }

    /// Signals the end of the stream and delivers the remaining frames.
    pub(crate) fn eof(&mut self, out: &Output<'_>, emit: &mut dyn FnMut(VideoFrame)) {
        loop {
            let switches = self.switches;
            if let Err(e) = out.meter.call(|| self.decoder.send_eof()) {
                self.failed(&e, out, emit);
            }
            if switches == self.switches {
                self.drain(out, emit);
            }
            // A switch replayed the packets into a new decoder, which has
            // not seen the end yet.
            if switches == self.switches {
                return;
            }
        }
    }

    fn drain(&mut self, out: &Output<'_>, emit: &mut dyn FnMut(VideoFrame)) {
        loop {
            match out.meter.call(|| self.decoder.receive_frame()) {
                Ok(Some(frame)) => self.frame(frame, out, emit),
                Ok(None) => return,
                Err(e) => {
                    // A switch drains the new decoder itself.
                    self.failed(&e, out, emit);
                    return;
                }
            }
        }
    }

    fn frame(&mut self, mut frame: VideoFrame, out: &Output<'_>, emit: &mut dyn FnMut(VideoFrame)) {
        out.meter.frame();
        // The bitstream wins; the container fills what it leaves out.
        if let Some(v) = self.reopen.stream.codec.video() {
            frame.color = frame.color.or(v.color);
        }
        self.produced = true;
        self.early_errors = 0;
        if let Some(s) = out.stats {
            s.video_frame(&frame, &mut self.seen);
        }
        if let Some(pts) = frame.pts {
            if self.resume_after.is_some_and(|r| pts <= r) {
                return; // already delivered by the previous decoder
            }
            self.newest_pts = Some(self.newest_pts.map_or(pts, |n| n.max(pts)));
        }
        emit(frame);
    }

    /// Handles a decoder error: switches backend if it is fatal and another
    /// backend can take over, otherwise reports it.
    fn failed(&mut self, e: &DecodeError, out: &Output<'_>, emit: &mut dyn FnMut(VideoFrame)) {
        let fatal = match e {
            DecodeError::InvalidData(_) => {
                if self.produced {
                    false
                } else {
                    self.early_errors += 1;
                    self.early_errors >= EARLY_ERRORS
                }
            }
            DecodeError::Backend { .. }
            | DecodeError::Unsupported(_)
            | DecodeError::NoDecoder { .. } => true,
        };
        if !(fatal && self.switch(e.to_string(), out, emit)) {
            out.report(e);
        }
    }

    /// Opens the next backend and replays the current group of pictures
    /// into it. `false` if no other backend can open the stream.
    fn switch(
        &mut self,
        reason: String,
        out: &Output<'_>,
        emit: &mut dyn FnMut(VideoFrame),
    ) -> bool {
        if self.exhausted {
            return false;
        }
        self.excluded.push(self.backend);
        let r = &self.reopen;
        let opened = match r
            .registry
            .open_video_excluding(&r.stream, &r.options, &self.excluded)
        {
            Ok(o) => o,
            Err(_) => {
                self.exhausted = true;
                return false;
            }
        };
        let from = std::mem::replace(&mut self.backend, opened.backend);
        // The old decoder is dropped here, releasing its device resources.
        self.decoder = opened.decoder;
        self.switches += 1;
        if let Some(s) = out.stats {
            s.switched(opened.backend, opened.kind);
        }
        self.seen = None;
        let _ = out.events.send(PipelineEvent::DecoderChanged {
            media: MediaType::Video,
            from,
            to: opened.backend,
            reason,
        });
        self.produced = false;
        self.early_errors = 0;
        self.packets_since_key = None;
        self.resume_after = self.newest_pts;

        if self.replay_overflow || self.replay.is_empty() {
            self.clear_replay();
            self.wait_keyframe = true;
        } else {
            let packets = std::mem::take(&mut self.replay);
            self.replay_bytes = 0;
            for p in packets {
                self.packet(p, out, emit);
            }
        }
        true
    }

    fn remember(&mut self, packet: Packet) {
        if self.replay_overflow {
            return;
        }
        self.replay_bytes += packet.data.len();
        if self.replay_bytes > REPLAY_LIMIT_BYTES {
            self.clear_replay();
            self.replay_overflow = true;
        } else {
            self.replay.push(packet);
        }
    }

    fn clear_replay(&mut self) {
        self.replay.clear();
        self.replay_bytes = 0;
        self.replay_overflow = false;
    }

    /// The backend decoding now.
    #[cfg(test)]
    pub(crate) fn backend(&self) -> &'static str {
        self.backend
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_codec::{BackendKind, DecoderBackend, Result};
    use engine_core::Rational;
    use engine_media::{CodecId, CodecParameters};
    use engine_video::FrameData;

    /// How a fake decoder misbehaves.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Mode {
        Works,
        /// `receive_frame` fails with a backend error from this packet on.
        FailsAt(usize),
        /// Accepts packets, never produces a frame.
        Silent,
    }

    #[derive(Debug)]
    struct Fake {
        name: &'static str,
        kind: BackendKind,
        mode: Mode,
    }

    #[derive(Debug)]
    struct FakeDecoder {
        mode: Mode,
        seen: usize,
        pending: Vec<i64>,
        started: bool,
    }

    impl VideoDecoder for FakeDecoder {
        fn send_packet(&mut self, p: &Packet) -> Result<()> {
            self.started |= p.is_keyframe;
            if self.started {
                self.pending.push(p.pts.unwrap_or(0));
            }
            self.seen += 1;
            Ok(())
        }
        fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
            match self.mode {
                Mode::FailsAt(n) if self.seen >= n => {
                    return Err(DecodeError::Backend {
                        backend: "fake",
                        message: "boom".into(),
                    });
                }
                Mode::Silent => return Ok(None),
                _ => {}
            }
            if self.pending.is_empty() {
                return Ok(None);
            }
            let pts = self.pending.remove(0);
            Ok(Some(VideoFrame {
                pts: Some(pts),
                time_base: Rational::NANOSECOND,
                width: 2,
                height: 2,
                format: PixelFormat::Nv12,
                color: Default::default(),
                data: FrameData::Cpu(Vec::new()),
            }))
        }
        fn send_eof(&mut self) -> Result<()> {
            Ok(())
        }
        fn flush(&mut self) {
            self.pending.clear();
            self.started = false;
        }
    }

    impl DecoderBackend for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn kind(&self) -> BackendKind {
            self.kind
        }
        fn supports(&self, _: &CodecId) -> bool {
            true
        }
        fn open_video(&self, _: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn VideoDecoder>> {
            Ok(Box::new(FakeDecoder {
                mode: self.mode,
                seen: 0,
                pending: Vec::new(),
                started: false,
            }))
        }
    }

    fn stream() -> StreamInfo {
        StreamInfo::new(0, CodecParameters::new(CodecId::H264), Rational::NANOSECOND)
    }

    fn packet(pts: i64, key: bool) -> Packet {
        Packet {
            stream_index: 0,
            pts: Some(pts),
            dts: Some(pts),
            duration: None,
            time_base: Rational::NANOSECOND,
            is_keyframe: key,
            byte_pos: None,
            discard_padding: std::time::Duration::ZERO,
            data: vec![0; 16],
        }
    }

    /// Decodes `count` packets with a keyframe every `gop`, returning the
    /// delivered timestamps and the events.
    fn run(
        backends: Vec<Fake>,
        count: i64,
        gop: i64,
    ) -> (Vec<i64>, Vec<PipelineEvent>, &'static str) {
        let mut registry = Registry::new();
        for b in backends {
            registry.register(b);
        }
        let reopen = Reopen {
            registry,
            options: DecoderOptions::default(),
            stream: stream(),
        };
        let Ok(first) = reopen.registry.open_video(&reopen.stream, &reopen.options) else {
            panic!("no first decoder");
        };
        let mut dec = VideoDecoding::new(first.decoder, first.backend, reopen);
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = crate::Events {
            tx,
            wake: std::sync::Arc::default(),
        };
        let stats = DecoderStats::new(MediaType::Video, CodecId::H264, first.backend, first.kind);
        let out = Output {
            meter: Meter(Some(&stats)),
            stats: Some(&stats),
            events: &tx,
        };
        let mut frames = Vec::new();
        for i in 0..count {
            dec.packet(packet(i, i % gop == 0), &out, &mut |f| {
                frames.push(f.pts.unwrap_or(-1));
            });
        }
        dec.eof(&out, &mut |f| frames.push(f.pts.unwrap_or(-1)));
        assert_eq!(stats.snapshot().backend, dec.backend());
        (frames, rx.try_iter().collect(), dec.backend())
    }

    fn hw(mode: Mode) -> Fake {
        Fake {
            name: "hw",
            kind: BackendKind::Hardware,
            mode,
        }
    }

    fn sw(mode: Mode) -> Fake {
        Fake {
            name: "sw",
            kind: BackendKind::Software,
            mode,
        }
    }

    #[test]
    fn working_decoder_is_kept() {
        let (frames, events, backend) = run(vec![hw(Mode::Works), sw(Mode::Works)], 10, 5);
        assert_eq!(frames, (0..10).collect::<Vec<_>>());
        assert!(events.is_empty());
        assert_eq!(backend, "hw");
    }

    #[test]
    fn failure_on_first_picture_falls_back_without_losing_frames() {
        let (frames, events, backend) = run(vec![hw(Mode::FailsAt(1)), sw(Mode::Works)], 10, 5);
        assert_eq!(frames, (0..10).collect::<Vec<_>>());
        assert_eq!(backend, "sw");
        assert!(matches!(
            events.as_slice(),
            [PipelineEvent::DecoderChanged {
                from: "hw",
                to: "sw",
                ..
            }]
        ));
    }

    #[test]
    fn failure_mid_stream_replays_the_gop_without_duplicates() {
        // Fails at packet 6: frames 0..=5 were delivered, the GOP started at 5.
        let (frames, events, backend) = run(vec![hw(Mode::FailsAt(7)), sw(Mode::Works)], 12, 5);
        assert_eq!(frames, (0..12).collect::<Vec<_>>());
        assert_eq!(backend, "sw");
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn silent_decoder_is_replaced() {
        let count = i64::from(STALL_PACKETS) + 10;
        let (frames, events, backend) = run(vec![hw(Mode::Silent), sw(Mode::Works)], count, 1000);
        assert_eq!(frames, (0..count).collect::<Vec<_>>());
        assert_eq!(backend, "sw");
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn without_alternative_errors_are_reported() {
        let (frames, events, backend) = run(vec![hw(Mode::FailsAt(3))], 6, 3);
        assert_eq!(frames, vec![0, 1]);
        assert_eq!(backend, "hw");
        assert!(!events.is_empty());
        assert!(
            events
                .iter()
                .all(|e| matches!(e, PipelineEvent::DecodeError { .. }))
        );
    }

    #[test]
    fn every_backend_failing_ends_on_the_last_one() {
        let (frames, events, backend) = run(vec![hw(Mode::FailsAt(2)), sw(Mode::FailsAt(4))], 8, 4);
        assert_eq!(backend, "sw");
        assert!(matches!(events[0], PipelineEvent::DecoderChanged { .. }));
        // hw delivers 0; sw replays 0..=1 (0 is dropped as a duplicate),
        // delivers 1 and 2, then fails on its 4th packet with nowhere to go.
        assert_eq!(frames, vec![0, 1, 2]);
        assert!(
            events[1..]
                .iter()
                .all(|e| matches!(e, PipelineEvent::DecodeError { .. }))
        );
    }
}
