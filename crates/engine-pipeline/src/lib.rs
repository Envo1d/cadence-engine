//! The playback pipeline of `cadence-engine`.
//!
//! ```text
//!                    ┌──────────── audio packets ──► [audio thread] decode → convert → AudioSink
//!  [demux thread] ───┤   (bounded PacketQueue)
//!   file → packets   └──────────── video packets ──► [video thread] decode ──► FrameQueue ──► consumer
//!                        (bounded PacketQueue)                                 (bounded)     (player)
//! ```
//!
//! * **Threads.** Demuxing, audio decoding and video decoding run on their
//!   own threads, so a slow video decoder never starves audio and file I/O
//!   never blocks decoding. The consumer (the player, on the UI thread)
//!   only takes ready frames; it never decodes.
//! * **Backpressure.** Every queue is bounded. The demuxer blocks when a
//!   packet queue is full, the video thread blocks when the frame queue is
//!   full, the audio thread waits while the sink is full. Memory stays
//!   bounded and the whole pipeline runs only as fast as playback consumes.
//! * **Seeking** is versioned by a *generation* counter. [`Pipeline::seek`]
//!   bumps it, empties the queues and tells the demuxer; the demuxer seeks
//!   and sends a `Flush` marker down each packet queue. Decode threads flush
//!   their decoders when the marker arrives. Anything still in flight from
//!   the old generation is recognised by its number and discarded, so no
//!   thread ever has to be interrupted mid-operation.
//! * **Exact seek.** The demuxer lands on a keyframe *before* the target.
//!   The audio thread drops samples before the target; the video thread
//!   keeps only the last frame at or before the target and everything after.
//! * **Shutdown** is deterministic: dropping the [`Pipeline`] raises a stop
//!   flag, wakes every waiting thread and joins them. The flag is the
//!   [`CancelToken`] the file is read with, so this holds even while the
//!   disk does not answer: only the source's own helper thread, which is
//!   never joined, stays behind in the read (ADR 0030).

mod audio_tracks;
mod fallback;
mod queue;
mod stats;
mod subtitle_reader;
mod subtitles;
mod threads;

pub use audio_tracks::{AudioSwitch, AudioTrack};
pub use engine_subtitle::{Cue, TrackId};
pub use stats::DecoderInfo;
pub use subtitles::{SubtitleSource, SubtitleTrack};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use engine_audio::AudioSink;
use engine_codec::{AudioDecoder, BackendKind, DecoderOptions, Opened, Registry, VideoDecoder};
use engine_core::{Rational, Speed, Timestamp};
use engine_demux::Demuxer;
use engine_io::{CancelToken, IoOptions, Source, SourceStatus};
use engine_media::{MediaType, StreamInfo, Tags};
use engine_subtitle::{CueStore, FileTrack, SidecarFile, SubtitleError};
use engine_video::VideoFrame;

use queue::{FrameQueue, PacketQueue};
use stats::DecoderStats;
use subtitle_reader::SubtitleReader;

#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error(transparent)]
    Demux(#[from] engine_demux::DemuxError),
    #[error("nothing to play: {0}")]
    NothingToPlay(String),
    #[error("failed to start a pipeline thread: {0}")]
    Thread(String),
    /// No audio stream with this id ([`AudioTrack::id`]).
    #[error("no audio track {0}")]
    UnknownAudioTrack(usize),
    /// The track cannot be decoded: no backend, or opening its decoder failed.
    #[error("audio track {id} cannot be decoded: {reason}")]
    AudioTrackUnsupported { id: usize, reason: String },
    /// Audio is not being played (no sound device, audio disabled, or no
    /// audio stream could be decoded at open), so there is no track to switch.
    #[error("no audio is playing")]
    NoAudio,
    /// The file did not answer within [`IoOptions::timeout`] while it was
    /// opened.
    #[error("the file did not answer in time")]
    TimedOut,
}

/// How to build a pipeline.
#[derive(Debug)]
pub struct PipelineConfig {
    /// Decoder backends to use.
    pub registry: Registry,
    /// How decoders are chosen (hardware policy) and configured (threads).
    pub decoder: DecoderOptions,
    /// Decode audio. `false` ignores the audio stream. Audio plays only
    /// when a sink is given too ([`Prepared::start`]).
    pub audio: bool,
    /// Decode video. `false` ignores the video stream.
    pub video: bool,
    /// Decoded frames buffered ahead of presentation. GPU frames hold a
    /// decoder surface each, so keep this small (the default is 4).
    pub frame_queue: usize,
    /// Packets buffered per stream ahead of decoding.
    pub packet_queue: usize,
    /// Play an audio track in this language when the file has one (ISO
    /// 639-2 such as `"rus"`, as Matroska and MP4 store it, or BCP 47 such
    /// as `"en-US"`). `None`: the track the file marks as default, else the
    /// first. Either way a track that cannot be decoded is passed over.
    pub audio_language: Option<String>,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            registry: Registry::with_builtin(),
            decoder: DecoderOptions::default(),
            audio: true,
            video: true,
            frame_queue: 4,
            packet_queue: 128,
            audio_language: None,
        }
    }
}

/// Something the caller may want to know about; never blocks the pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PipelineEvent {
    /// A stream could not be decoded and is skipped (e.g. no decoder).
    StreamSkipped { media: MediaType, reason: String },
    /// A packet failed to decode; playback continues.
    DecodeError { media: MediaType, message: String },
    /// A decoder failed mid-stream and another backend took over (e.g. a
    /// hardware decoder that cannot handle the stream, or a lost GPU).
    DecoderChanged {
        media: MediaType,
        from: &'static str,
        to: &'static str,
        reason: String,
    },
    /// Reading the file failed; treated as end of file.
    ReadError(String),
    /// A read took longer than [`IoOptions::timeout`]; treated as end of
    /// file. The file cannot be read any more, so a seek only brings this
    /// event again: open it anew.
    ReadTimedOut,
}

/// A callback the pipeline threads run when the consumer has something new
/// to pick up: the first frame after open, a seek or an underrun; an
/// event; the end of a stream. It runs on a pipeline thread, so it should
/// only signal (post to an event loop, unpark a thread) and return.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// Coalesces wake-ups: after one call the waker stays quiet until the
/// consumer re-arms it ([`Pipeline::rearm_waker`]), so a burst of frames or
/// events costs the consumer one wake-up.
#[derive(Default)]
pub(crate) struct Wake {
    pending: AtomicBool,
    waker: RwLock<Option<Waker>>,
}

impl Wake {
    pub(crate) fn wake(&self) {
        if self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let waker = self
            .waker
            .read()
            .map_or_else(|e| e.into_inner().clone(), |w| w.clone());
        if let Some(w) = waker {
            w();
        }
    }
}

impl std::fmt::Debug for Wake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wake")
            .field("pending", &self.pending.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// The event channel of the pipeline threads; every event also wakes the
/// consumer.
#[derive(Clone, Debug)]
pub(crate) struct Events {
    pub(crate) tx: mpsc::Sender<PipelineEvent>,
    pub(crate) wake: Arc<Wake>,
}

impl Events {
    pub(crate) fn send(&self, event: PipelineEvent) -> Result<(), mpsc::SendError<PipelineEvent>> {
        let r = self.tx.send(event);
        self.wake.wake();
        r
    }
}

/// State shared by all pipeline threads.
#[derive(Debug)]
pub(crate) struct Shared {
    pub(crate) wake: Arc<Wake>,
    /// Cancelled to shut down, which also ends any read of the file.
    pub(crate) stop: CancelToken,
    pub(crate) generation: AtomicU64,
    /// Playback speed ([`Speed::to_bits`]), applied by the audio thread.
    pub(crate) speed: AtomicU32,
    pub(crate) audio_q: Option<PacketQueue>,
    pub(crate) video_q: Option<PacketQueue>,
    pub(crate) frames: FrameQueue,
    pub(crate) audio_stats: Option<DecoderStats>,
    pub(crate) video_stats: Option<DecoderStats>,
    /// Generation whose audio has fully reached the sink (`u64::MAX`: none).
    pub(crate) audio_done: AtomicU64,
    /// Generation whose last video frame has been queued (`u64::MAX`: none).
    pub(crate) video_done: AtomicU64,
    /// Cues of every subtitle track (see the `subtitles` module).
    pub(crate) subtitles: Mutex<CueStore>,
    /// The subtitle reader, not the demux thread, decodes the subtitle
    /// streams. Written with `subtitles` locked.
    pub(crate) subtitle_reader: AtomicBool,
    /// The decoder of a newly selected audio track, until the audio thread
    /// takes it over (see the `audio_tracks` module).
    pub(crate) new_audio: Mutex<Option<audio_tracks::NewAudio>>,
}

impl Shared {
    fn is_done(flag: &AtomicU64, generation: u64) -> bool {
        flag.load(Ordering::Acquire) == generation
    }
}

/// Where a seek lands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SeekMode {
    /// Exactly at the target: the picture on screen at the target, and
    /// the sound from there. Decodes from the keyframe before the target.
    #[default]
    Exact,
    /// At the last keyframe at or before the target (for stepping back).
    /// Nothing before the keyframe is decoded, so it costs least.
    PreviousKeyframe,
    /// At the first keyframe at or after the target (for stepping
    /// forward), or exactly at the target if there is none.
    NextKeyframe,
}

pub(crate) enum Command {
    /// Seek to `target`; with `audio`, also route that stream to the audio
    /// thread from now on (another audio track was selected).
    Seek {
        generation: u64,
        target: Duration,
        mode: SeekMode,
        audio: Option<usize>,
    },
}

impl Command {
    /// One command doing what `self` and then `newer` would: the newer
    /// seek wins, an audio stream change is kept unless replaced.
    pub(crate) fn then(self, newer: Self) -> Self {
        let (
            Self::Seek { audio: old, .. },
            Self::Seek {
                generation,
                target,
                mode,
                audio,
            },
        ) = (self, newer);
        Self::Seek {
            generation,
            target,
            mode,
            audio: audio.or(old),
        }
    }
}

/// A running pipeline. Dropping it stops and joins every thread; it does
/// not wait for a disk that stopped answering.
pub struct Pipeline {
    shared: Arc<Shared>,
    commands: Option<mpsc::Sender<Command>>,
    events: mpsc::Receiver<PipelineEvent>,
    threads: Vec<JoinHandle<()>>,
    audio: Option<StreamInfo>,
    video: Option<StreamInfo>,
    subtitles: Vec<SubtitleTrack>,
    /// Reads subtitles apart from playback, once something asked for it.
    subtitle_reader: Option<SubtitleReader>,
    source: Source,
    /// How everything of this file is read; `cancel` is `Shared::stop`.
    io: IoOptions,
    /// Subtitle files read by [`load_subtitle_file`](Self::load_subtitle_file).
    loaded_tx: mpsc::Sender<LoadedFile>,
    loaded: mpsc::Receiver<LoadedFile>,
    /// For the subtitle reader.
    events_tx: Events,
    audio_tracks: Vec<AudioTrack>,
    /// Every audio stream of the file, to open another track's decoder.
    audio_streams: Vec<StreamInfo>,
    registry: Registry,
    decoder_options: DecoderOptions,
    duration: Option<Duration>,
    tags: Tags,
}

struct LoadedFile {
    path: PathBuf,
    tracks: Result<Vec<FileTrack>, SubtitleError>,
}

impl std::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline")
            .field("audio", &self.audio)
            .field("video", &self.video)
            .field("duration", &self.duration)
            .finish_non_exhaustive()
    }
}

/// A file opened and its streams found, before any decoder is opened: the
/// first step of [`Pipeline::open`], separate so that the caller can set
/// up the rest from what the file holds (open an audio device only for a
/// file with sound, a GPU device only for one with video).
///
/// [`prepare`](Self::prepare) opens the decoders, [`Prepared::start`] the
/// threads. Between the two the caller can do other slow work, such as
/// opening the audio device on another thread while the decoders open.
pub struct Probe {
    source: Source,
    io: IoOptions,
    status: SourceStatus,
    demuxer: Box<dyn Demuxer>,
    streams: Vec<StreamInfo>,
    audio: Option<StreamInfo>,
    video: Option<StreamInfo>,
    duration: Option<Duration>,
    tags: Tags,
}

impl std::fmt::Debug for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Probe")
            .field("audio", &self.audio)
            .field("video", &self.video)
            .field("duration", &self.duration)
            .finish_non_exhaustive()
    }
}

impl Probe {
    /// Opens `source` and reads its headers. Picks the first (or default)
    /// audio and video stream. Waits for the disk without a limit.
    pub fn open(source: &Source) -> Result<Self, PipelineError> {
        Self::open_with(source, IoOptions::default())
    }

    /// [`open`](Self::open), giving up with [`PipelineError::TimedOut`] when
    /// one read takes longer than `io.timeout`, or with a
    /// [`Cancelled`](engine_io::Cancelled) I/O error when `io.cancel` is
    /// cancelled.
    ///
    /// The pipeline made from the probe goes on reading with `io`, and
    /// cancels it when dropped: pass a new value for each file. Cancelling
    /// it earlier stops playback for good.
    pub fn open_with(source: &Source, io: IoOptions) -> Result<Self, PipelineError> {
        let input = source.open_cancellable(&io).map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut {
                PipelineError::TimedOut
            } else {
                PipelineError::Demux(e.into())
            }
        })?;
        let status = input.status();
        let demuxer = engine_demux::open(Box::new(input));
        // Whatever the demuxer made of it: some parts of a file it can do
        // without.
        if status.timed_out() {
            return Err(PipelineError::TimedOut);
        }
        let demuxer = demuxer?;
        let streams = demuxer.streams().to_vec();
        let pick = |media: MediaType| {
            let mut of_type = streams.iter().filter(|s| s.media_type == media);
            let first = of_type.clone().next().cloned();
            of_type.find(|s| s.is_default).cloned().or(first)
        };
        Ok(Self {
            source: source.clone(),
            io,
            status,
            audio: pick(MediaType::Audio),
            video: pick(MediaType::Video),
            duration: demuxer.duration(),
            tags: demuxer.tags().clone(),
            streams,
            demuxer,
        })
    }

    /// What was opened.
    pub fn source(&self) -> &Source {
        &self.source
    }

    /// The audio stream that would be played, if the file has one.
    pub fn audio_stream(&self) -> Option<&StreamInfo> {
        self.audio.as_ref()
    }

    /// The video stream that would be played, if the file has one.
    pub fn video_stream(&self) -> Option<&StreamInfo> {
        self.video.as_ref()
    }

    /// Every stream of the file.
    pub fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    /// Opens the decoders of the chosen streams (those `config` asks for).
    /// A stream whose decoder fails to open is skipped with a
    /// [`PipelineEvent::StreamSkipped`]; if no stream is left, this fails.
    pub fn prepare(self, config: PipelineConfig) -> Result<Prepared, PipelineError> {
        let (tx, events) = mpsc::channel();
        let wake = Arc::new(Wake::default());
        let events_tx = Events {
            tx,
            wake: Arc::clone(&wake),
        };

        let mut cues = CueStore::new();
        let (subtitle_tracks, subtitle_decoders) =
            subtitles::open_streams(&self.streams, &mut cues, &events_tx);

        // The preferred track first; one that fails to open is passed over
        // for the next, and only if none opens is the audio skipped.
        let mut audio = None;
        if config.audio {
            let mut first_error = None;
            let order = audio_tracks::candidates(
                &self.streams,
                self.audio.as_ref(),
                config.audio_language.as_deref(),
            );
            for stream in order {
                match config.registry.open_audio(stream, &config.decoder) {
                    Ok(o) => {
                        audio = Some((stream.clone(), o));
                        break;
                    }
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
            if let (None, Some(e)) = (&audio, first_error) {
                let _ = events_tx.send(PipelineEvent::StreamSkipped {
                    media: MediaType::Audio,
                    reason: e.to_string(),
                });
            }
        }
        let audio_streams: Vec<StreamInfo> = self
            .streams
            .iter()
            .filter(|s| s.media_type == MediaType::Audio)
            .cloned()
            .collect();
        let mut video = None;
        if let Some(stream) = self.video.filter(|_| config.video) {
            match config.registry.open_video(&stream, &config.decoder) {
                Ok(o) => video = Some((stream, o)),
                Err(e) => {
                    let _ = events_tx.send(PipelineEvent::StreamSkipped {
                        media: MediaType::Video,
                        reason: e.to_string(),
                    });
                }
            }
        }
        let prepared = Prepared {
            source: self.source,
            io: self.io,
            status: self.status,
            demuxer: self.demuxer,
            config,
            events,
            events_tx,
            wake,
            cues,
            subtitle_tracks,
            subtitle_decoders,
            audio,
            audio_streams,
            video,
            duration: self.duration,
            tags: self.tags,
        };
        prepared.check_playable(prepared.audio.is_some())?;
        Ok(prepared)
    }
}

type OpenedAudio = (StreamInfo, Opened<Box<dyn AudioDecoder>>);
type OpenedVideo = (StreamInfo, Opened<Box<dyn VideoDecoder>>);

/// A file with its decoders open, ready to [`start`](Self::start); see
/// [`Probe`].
pub struct Prepared {
    source: Source,
    io: IoOptions,
    status: SourceStatus,
    demuxer: Box<dyn Demuxer>,
    config: PipelineConfig,
    events: mpsc::Receiver<PipelineEvent>,
    events_tx: Events,
    wake: Arc<Wake>,
    cues: CueStore,
    subtitle_tracks: Vec<SubtitleTrack>,
    subtitle_decoders: subtitles::StreamDecoders,
    audio: Option<OpenedAudio>,
    audio_streams: Vec<StreamInfo>,
    video: Option<OpenedVideo>,
    duration: Option<Duration>,
    tags: Tags,
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field(
                "audio",
                &self.audio.as_ref().map(|(s, o)| (s.index, o.backend)),
            )
            .field(
                "video",
                &self.video.as_ref().map(|(s, o)| (s.index, o.backend)),
            )
            .finish_non_exhaustive()
    }
}

impl Prepared {
    /// The audio stream whose decoder is open, if any.
    pub fn audio_stream(&self) -> Option<&StreamInfo> {
        self.audio.as_ref().map(|(s, _)| s)
    }

    /// The video stream whose decoder is open, if any.
    pub fn video_stream(&self) -> Option<&StreamInfo> {
        self.video.as_ref().map(|(s, _)| s)
    }

    /// Fails with the reasons streams were skipped if nothing would play.
    fn check_playable(&self, audio: bool) -> Result<(), PipelineError> {
        if audio || self.video.is_some() {
            return Ok(());
        }
        let why: Vec<String> = self.events.try_iter().map(|e| format!("{e:?}")).collect();
        Err(PipelineError::NothingToPlay(if why.is_empty() {
            "no audio or video stream".into()
        } else {
            why.join("; ")
        }))
    }

    /// Starts the threads; decoding begins immediately and runs until the
    /// queues are full. Decoded audio goes to `audio`; without a sink the
    /// audio stream is dropped (and the pipeline fails if that leaves
    /// nothing to play).
    pub fn start(self, audio: Option<Box<dyn AudioSink>>) -> Result<Pipeline, PipelineError> {
        let has_audio = self.audio.is_some() && audio.is_some();
        self.check_playable(has_audio)?;
        let Self {
            source,
            io,
            status,
            demuxer,
            config,
            events,
            events_tx,
            wake,
            cues,
            subtitle_tracks,
            subtitle_decoders,
            audio: audio_decoder,
            audio_streams,
            video,
            duration,
            tags,
        } = self;
        let audio = match (audio_decoder, audio) {
            (Some((stream, opened)), Some(sink)) => Some((stream, opened, sink)),
            _ => None,
        };

        let shared = Arc::new(Shared {
            stop: io.cancel.clone(),
            generation: AtomicU64::new(0),
            speed: AtomicU32::new(Speed::ONE.to_bits()),
            audio_q: audio
                .as_ref()
                .map(|_| PacketQueue::new(config.packet_queue)),
            video_q: video
                .as_ref()
                .map(|_| PacketQueue::new(config.packet_queue)),
            frames: FrameQueue::new(config.frame_queue),
            audio_stats: audio
                .as_ref()
                .map(|(s, o, _)| stats_for(MediaType::Audio, s, o.backend, o.kind)),
            video_stats: video
                .as_ref()
                .map(|(s, o)| stats_for(MediaType::Video, s, o.backend, o.kind)),
            audio_done: AtomicU64::new(u64::MAX),
            video_done: AtomicU64::new(u64::MAX),
            subtitles: Mutex::new(cues),
            subtitle_reader: AtomicBool::new(false),
            new_audio: Mutex::new(None),
            wake,
        });
        let (commands, command_rx) = mpsc::channel();
        let (loaded_tx, loaded) = mpsc::channel();
        let mut pipeline = Pipeline {
            shared: Arc::clone(&shared),
            commands: Some(commands),
            events,
            threads: Vec::new(),
            audio: audio.as_ref().map(|(s, _, _)| s.clone()),
            video: video.as_ref().map(|(s, _)| s.clone()),
            subtitles: subtitle_tracks,
            subtitle_reader: None,
            source,
            io,
            loaded_tx,
            loaded,
            events_tx: events_tx.clone(),
            audio_tracks: audio_streams
                .iter()
                .map(|s| AudioTrack::new(s, &config.registry))
                .collect(),
            audio_streams,
            registry: config.registry.clone(),
            decoder_options: config.decoder,
            duration,
            tags,
        };

        let routes = threads::Routes {
            audio: audio.as_ref().map(|(s, _, _)| s.index),
            video: video.as_ref().map(|(s, _)| s.index),
            subtitles: subtitle_decoders,
        };
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(f)
                .map_err(|e| PipelineError::Thread(e.to_string()))
        };
        // On a spawn failure `pipeline` is dropped, which stops the threads
        // already started.
        if let Some((stream, opened, sink)) = audio {
            let (sh, ev) = (Arc::clone(&shared), events_tx.clone());
            let end = stream.end_as();
            let t = spawn(
                "cadence-audio",
                Box::new(move || threads::audio(&sh, end, opened.decoder, sink, &ev)),
            )?;
            pipeline.threads.push(t);
        }
        if let Some((stream, opened)) = video {
            let (sh, ev) = (Arc::clone(&shared), events_tx.clone());
            let decoding = fallback::VideoDecoding::new(
                opened.decoder,
                opened.backend,
                fallback::Reopen {
                    registry: config.registry.clone(),
                    options: config.decoder,
                    stream,
                },
            );
            let t = spawn(
                "cadence-video",
                Box::new(move || threads::video(&sh, decoding, &ev)),
            )?;
            pipeline.threads.push(t);
        }
        let sh = Arc::clone(&shared);
        let t = spawn(
            "cadence-demux",
            Box::new(move || {
                threads::demux(&sh, demuxer, &status, routes, &command_rx, &events_tx);
            }),
        )?;
        pipeline.threads.push(t);
        Ok(pipeline)
    }
}

impl Pipeline {
    /// Opens `source`, picks the first (or default) audio and video stream,
    /// opens decoders and starts the threads, all in one go: [`Probe::open`],
    /// [`Probe::prepare`], [`Prepared::start`]. Decoding begins immediately
    /// and runs until the queues are full. Decoded audio goes to `audio`;
    /// `None` ignores the audio stream.
    pub fn open(
        source: &Source,
        mut config: PipelineConfig,
        audio: Option<Box<dyn AudioSink>>,
    ) -> Result<Self, PipelineError> {
        config.audio &= audio.is_some();
        Probe::open(source)?.prepare(config)?.start(audio)
    }

    /// The file's metadata: title, artist, ... and embedded cover art.
    pub fn tags(&self) -> &Tags {
        &self.tags
    }

    /// The audio stream being decoded, if any.
    pub fn audio_stream(&self) -> Option<&StreamInfo> {
        self.audio.as_ref()
    }

    /// The video stream being decoded, if any.
    pub fn video_stream(&self) -> Option<&StreamInfo> {
        self.video.as_ref()
    }

    /// The subtitle tracks: the file's supported subtitle streams, then the
    /// files added with [`add_subtitle_file`](Self::add_subtitle_file).
    pub fn subtitle_tracks(&self) -> &[SubtitleTrack] {
        &self.subtitles
    }

    /// Reads a subtitle file (`.srt`, `.ass`/`.ssa`, `.vtt`, PGS `.sup`,
    /// VobSub `.idx` with its `.sub`) into new tracks: one per file, but a
    /// VobSub index can hold several languages. `sidecar` carries what the
    /// file's name says (language, forced), when it was found next to the
    /// video. Returns the tracks added.
    ///
    /// Reads the file on the calling thread, so this takes as long as the
    /// disk does, up to the timeout of the [`IoOptions`] the pipeline was
    /// opened with ([`load_subtitle_file`](Self::load_subtitle_file) does
    /// not wait).
    pub fn add_subtitle_file(
        &mut self,
        path: &Path,
        sidecar: Option<&SidecarFile>,
    ) -> Result<&[SubtitleTrack], SubtitleError> {
        let tracks = subtitles::read_file(path, &self.io)?;
        Ok(self.add_tracks(path, sidecar, tracks))
    }

    fn add_tracks(
        &mut self,
        path: &Path,
        sidecar: Option<&SidecarFile>,
        tracks: Vec<FileTrack>,
    ) -> &[SubtitleTrack] {
        let first = self.subtitles.len();
        self.subtitles.extend(subtitles::add_file(
            path,
            sidecar,
            tracks,
            &self.shared.subtitles,
        ));
        &self.subtitles[first..]
    }

    /// [`add_subtitle_file`](Self::add_subtitle_file) without waiting: the
    /// file is read and parsed on a thread of its own. The waker fires when
    /// that is done and
    /// [`take_loaded_subtitles`](Self::take_loaded_subtitles) then adds the
    /// tracks.
    pub fn load_subtitle_file(&self, path: impl Into<PathBuf>) {
        let path = path.into();
        let (io, wake) = (self.io.clone(), Arc::clone(&self.shared.wake));
        let (tx, file) = (self.loaded_tx.clone(), path.clone());
        // Not joined at shutdown: the reads are cancelled then, but parsing
        // a large file is not. It holds nothing of the pipeline's threads.
        let thread = std::thread::Builder::new()
            .name("cadence-subtitle-file".into())
            .spawn(move || {
                let tracks = subtitles::read_file(&file, &io);
                if !io.cancel.is_cancelled() && tx.send(LoadedFile { path: file, tracks }).is_ok() {
                    wake.wake();
                }
            });
        if let Err(e) = thread {
            let _ = self.loaded_tx.send(LoadedFile {
                path,
                tracks: Err(e.into()),
            });
            self.shared.wake.wake();
        }
    }

    /// Adds the tracks of the next file that
    /// [`load_subtitle_file`](Self::load_subtitle_file) has finished with,
    /// if any. Returns the path given and the first of the tracks added, or
    /// why there are none.
    pub fn take_loaded_subtitles(&mut self) -> Option<(PathBuf, Result<TrackId, SubtitleError>)> {
        let LoadedFile { path, tracks } = self.loaded.try_recv().ok()?;
        let track = tracks.and_then(|tracks| {
            self.add_tracks(&path, None, tracks)
                .first()
                .map(|t| t.id)
                .ok_or_else(|| SubtitleError::Invalid("no subtitle track".into()))
        });
        Some((path, track))
    }

    /// How this pipeline reads its file. For reading something that goes
    /// with it: that ends, too, when the pipeline is dropped.
    pub fn io_options(&self) -> &IoOptions {
        &self.io
    }

    /// The cues of `track` shown at `t`, in drawing order. Cues of
    /// streams arrive as the file is read, a little ahead of playback.
    pub fn subtitles_at(&self, track: TrackId, t: Duration) -> Vec<Cue> {
        subtitles::lock(&self.shared.subtitles)
            .active(track, t)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Reads the file's subtitle streams around `t`, wherever the picture
    /// is: for showing them with a delay. Call it with every step of
    /// playback; it only notes the time and returns at once, and the waker
    /// fires when cues arrive.
    ///
    /// The first call starts a thread that reads the file a second time
    /// (subtitle data only) and from then on supplies these streams' cues,
    /// so keep calling it ([`follows_subtitles`](Self::follows_subtitles)).
    /// Does nothing for a file without subtitle streams.
    pub fn follow_subtitles(&mut self, t: Duration) {
        // Past the end there is nothing to look for.
        let t = self.duration.map_or(t, |d| t.min(d));
        if let Some(reader) = &self.subtitle_reader {
            reader.follow(t);
            return;
        }
        let tracks: Vec<(usize, TrackId)> = self
            .subtitles
            .iter()
            .filter_map(|s| match s.source {
                SubtitleSource::Stream { index } => Some((index, s.id)),
                SubtitleSource::File(_) => None,
            })
            .collect();
        if !tracks.is_empty() {
            self.subtitle_reader = Some(SubtitleReader::start(
                self.source.clone(),
                self.io.clone(),
                tracks,
                t,
                Arc::clone(&self.shared),
                self.events_tx.clone(),
            ));
        }
    }

    /// Whether [`follow_subtitles`](Self::follow_subtitles) has taken over
    /// reading the subtitle streams.
    pub fn follows_subtitles(&self) -> bool {
        self.subtitle_reader.is_some()
    }

    /// When the cues of `track` change next after `t`, as far as known.
    pub fn next_subtitle_change(&self, track: TrackId, t: Duration) -> Option<Duration> {
        subtitles::lock(&self.shared.subtitles).next_change(track, t)
    }

    /// Which backend decodes the audio stream, with counters.
    pub fn audio_decoder(&self) -> Option<DecoderInfo> {
        self.shared.audio_stats.as_ref().map(DecoderStats::snapshot)
    }

    /// Which backend decodes the video stream (hardware or software, pixel
    /// format, GPU or system memory), with counters.
    pub fn video_decoder(&self) -> Option<DecoderInfo> {
        self.shared.video_stats.as_ref().map(DecoderStats::snapshot)
    }

    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    /// Sets the callback run when there is something new for the consumer
    /// (see [`Waker`]), replacing any earlier one. It fires at most once
    /// until [`rearm_waker`](Self::rearm_waker) is called; this call re-arms
    /// it and wakes once at once, so frames or events that arrived earlier
    /// are picked up.
    pub fn set_waker(&self, waker: Option<Waker>) {
        match self.shared.wake.waker.write() {
            Ok(mut w) => *w = waker,
            Err(e) => *e.into_inner() = waker,
        }
        self.rearm_waker();
        self.shared.wake.wake();
    }

    /// Lets the waker fire again. Call it at the start of each update step,
    /// before taking frames and events, so nothing that arrives during the
    /// step is missed.
    pub fn rearm_waker(&self) {
        self.shared.wake.pending.store(false, Ordering::Release);
    }

    /// Plays the audio at `speed` without changing its pitch (time
    /// stretching on the audio thread). The audio already buffered for the
    /// device plays out at the old speed first, so the change is heard
    /// within the output buffer length; the sink's clock follows the
    /// samples exactly. Without an audio stream this only records the
    /// speed: the caller's clock decides how fast video runs.
    pub fn set_speed(&self, speed: Speed) {
        self.shared.speed.store(speed.to_bits(), Ordering::Relaxed);
    }

    pub fn speed(&self) -> Speed {
        Speed::from_bits(self.shared.speed.load(Ordering::Relaxed))
    }

    /// The current seek generation (increases with every [`seek`](Self::seek)).
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// Restarts decoding at `target`. Returns immediately; queued data from
    /// before the seek is discarded and new data arrives shortly.
    pub fn seek(&self, target: Duration) {
        self.seek_with(target, SeekMode::Exact);
    }

    /// [`seek`](Self::seek) landing as `mode` says. With a keyframe mode
    /// the first frame after the seek is the keyframe and the sound starts
    /// at its time; without video every mode is exact.
    pub fn seek_with(&self, target: Duration, mode: SeekMode) {
        let generation = self.shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.restart(generation, target, mode, None);
    }

    /// The audio tracks of the file, in file order, whether or not they can
    /// be decoded (see [`AudioTrack::supported`]).
    pub fn audio_tracks(&self) -> &[AudioTrack] {
        &self.audio_tracks
    }

    /// Opens a decoder for the audio track `id` ([`AudioTrack::id`]), the
    /// first half of switching to it: fails, with nothing changed, for an
    /// unknown track, one that cannot be decoded, or when no audio plays.
    /// Hand the result to [`switch_audio`](Self::switch_audio).
    ///
    /// The decoder is opened on the calling thread, from the stream's
    /// headers read when the file was opened. The file itself is not read
    /// (the demux thread does that after the switch), so this does not wait
    /// for the disk.
    pub fn open_audio_track(&self, id: usize) -> Result<AudioSwitch, PipelineError> {
        let stream = self
            .audio_streams
            .iter()
            .find(|s| s.index == id)
            .ok_or(PipelineError::UnknownAudioTrack(id))?;
        if self.shared.audio_q.is_none() {
            return Err(PipelineError::NoAudio);
        }
        let opened = self
            .registry
            .open_audio(stream, &self.decoder_options)
            .map_err(|e| PipelineError::AudioTrackUnsupported {
                id,
                reason: e.to_string(),
            })?;
        Ok(AudioSwitch {
            stream: stream.clone(),
            opened,
        })
    }

    /// Plays the track `switch` was opened for, from `target`: a seek to
    /// `target` (normally the current position) after which the audio
    /// thread decodes the new stream. Queued audio and video are discarded
    /// as for [`seek`](Self::seek); [`audio_stream`](Self::audio_stream)
    /// and [`audio_decoder`](Self::audio_decoder) describe the new track at
    /// once. Several switches in a row are safe: the newest one wins and no
    /// packet of another stream reaches its decoder.
    pub fn switch_audio(&mut self, switch: AudioSwitch, target: Duration) {
        let AudioSwitch { stream, opened } = switch;
        // The slot first, tagged with the generation about to start, so the
        // audio thread can only take it at that generation's flush or later.
        let generation = self.shared.generation.load(Ordering::Acquire) + 1;
        *queue::lock(&self.shared.new_audio) = Some(audio_tracks::NewAudio {
            generation,
            decoder: opened.decoder,
            end: stream.end_as(),
        });
        if let Some(stats) = &self.shared.audio_stats {
            stats.replaced(stream.codec.codec.clone(), opened.backend, opened.kind);
        }
        let index = stream.index;
        self.audio = Some(stream);
        // Only this thread bumps the generation, so `generation` is still next.
        self.shared.generation.store(generation, Ordering::Release);
        self.restart(generation, target, SeekMode::Exact, Some(index));
    }

    /// Empties the queues for `generation` and sends the seek command.
    fn restart(&self, generation: u64, target: Duration, mode: SeekMode, audio: Option<usize>) {
        if let Some(q) = &self.shared.audio_q {
            q.clear();
        }
        if let Some(q) = &self.shared.video_q {
            q.clear();
        }
        self.shared.frames.clear();
        if let Some(tx) = &self.commands {
            // Fails only if the demux thread is gone (shutdown).
            let _ = tx.send(Command::Seek {
                generation,
                target,
                mode,
                audio,
            });
        }
    }

    /// The A/V sync step: removes frames that are due at `clock` and returns
    /// the newest of them (the one to display), plus how many older due
    /// frames were dropped because they were late. `None` if the next frame
    /// is still in the future (keep showing the current one).
    ///
    /// `tolerance` lets a frame be taken slightly early; half a display
    /// refresh interval is a good value.
    pub fn take_due_frame(
        &self,
        clock: Timestamp,
        tolerance: Duration,
    ) -> Option<(VideoFrame, usize)> {
        let clock_ns = clock.rescale(Rational::NANOSECOND).ticks;
        let tol = i64::try_from(tolerance.as_nanos()).unwrap_or(i64::MAX);
        self.shared.frames.with_current(self.generation(), |q| {
            let idx = engine_sync::latest_due(q.iter().map(|(_, f)| frame_ns(f)), clock_ns, tol)?;
            let mut taken = None;
            for _ in 0..=idx {
                taken = q.pop_front();
            }
            taken.map(|(_, f)| (f, idx))
        })
    }

    /// Removes and returns the next frame regardless of the clock. Used to
    /// show a picture right after opening or seeking while paused.
    pub fn take_next_frame(&self) -> Option<VideoFrame> {
        self.shared
            .frames
            .with_current(self.generation(), |q| q.pop_front().map(|(_, f)| f))
    }

    /// Timestamp of the next queued frame, if any.
    pub fn next_frame_time(&self) -> Option<Timestamp> {
        self.shared.frames.with_current(self.generation(), |q| {
            q.front()
                .map(|(_, f)| Timestamp::new(frame_ns(f), Rational::NANOSECOND))
        })
    }

    pub fn queued_frames(&self) -> usize {
        self.shared
            .frames
            .with_current(self.generation(), |q| q.len())
    }

    /// All audio of the current generation has been handed to the sink
    /// (and `finish` was called on it). `true` if there is no audio.
    pub fn audio_finished(&self) -> bool {
        self.audio.is_none() || Shared::is_done(&self.shared.audio_done, self.generation())
    }

    /// The decoder has produced its last frame for the current generation.
    /// Frames may still be queued. `true` if there is no video.
    pub fn video_decoded(&self) -> bool {
        self.video.is_none() || Shared::is_done(&self.shared.video_done, self.generation())
    }

    /// The next pending event, if any.
    pub fn poll_event(&self) -> Option<PipelineEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // Stops the threads and ends every read of the file they wait for;
        // the subtitle reader, dropped after this, too.
        self.io.cancel.cancel();
        // A subtitle file still being parsed has nobody to wake any more.
        self.set_waker(None);
        // Closing the command channel wakes a demuxer waiting at EOF.
        self.commands = None;
        if let Some(q) = &self.shared.audio_q {
            q.wake();
        }
        if let Some(q) = &self.shared.video_q {
            q.wake();
        }
        self.shared.frames.wake();
        for t in self.threads.drain(..) {
            // A panicked thread has nothing left to clean up.
            let _ = t.join();
        }
    }
}

/// A frame's presentation time in ns; frames without a timestamp are due at once.
fn frame_ns(f: &VideoFrame) -> i64 {
    f.pts_timestamp()
        .map_or(i64::MIN, |t| t.rescale(Rational::NANOSECOND).ticks)
}

fn stats_for(
    media: MediaType,
    stream: &StreamInfo,
    backend: &'static str,
    kind: BackendKind,
) -> DecoderStats {
    DecoderStats::new(media, stream.codec.codec.clone(), backend, kind)
}
