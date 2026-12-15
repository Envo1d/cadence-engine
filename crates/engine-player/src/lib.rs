//! The high-level player of `cadence-engine`.
//!
//! [`Player`] ties the pieces together: the [`Pipeline`] decodes on its own
//! threads, the audio output plays and drives the master clock, and the
//! player hands out the video frame that belongs on screen *now*.
//!
//! It is built for a host that renders on its own schedule (a UI framework
//! such as gpui, or the `cadence-player` window): call [`Player::update`]
//! once per displayed frame, then draw [`Player::current_frame`]. The player
//! never blocks the caller and never owns a window.
//!
//! ```no_run
//! # use engine_player::{Player, PlayerConfig};
//! let mut player = Player::open("movie.mp4", PlayerConfig::default())?;
//! player.play()?;
//! loop {
//!     if player.update() {
//!         if let Some(frame) = player.current_frame() {
//!             // draw `frame` (a D3D11 texture or CPU planes)
//!         }
//!     }
//!     # break;
//! }
//! # Ok::<(), engine_player::PlayerError>(())
//! ```
//!
//! # Waking the host
//!
//! Calling `update` every display frame is simple but keeps the host busy
//! even while paused. Instead a host can redraw on demand: register a
//! [`Player::set_waker`] callback (decoder threads call it when a frame or
//! event arrives while the host is idle) and, after each `update`, schedule
//! the next one after [`Player::next_wakeup`] (until the next frame is due
//! while playing, nothing while paused). Each new picture is also reported
//! as [`PlayerEvent::FrameReady`].
//!
//! # Speed
//!
//! [`Player::set_speed`] plays faster or slower (0.25x to 4x) without
//! changing the pitch: the audio thread time-stretches the sound
//! (`engine_audio::TimeStretch`) and the clock counts each played sample
//! at the speed it was stretched for, so video stays in sync. The change
//! is heard once the audio already buffered for the device has played
//! (about [`PlayerConfig::audio_buffer`]); without audio it is immediate.
//!
//! # Clocks
//!
//! With audio, the sound card is the master clock (`engine_sync::AudioClock`)
//! and video follows it. Without audio (no stream, no device, or
//! [`AudioMode::Disabled`]) a [`SystemClock`] takes over. If the audio ends
//! before the video, the player switches to a system clock at that point so
//! the remaining video keeps moving.
//!
//! # Starting together
//!
//! After a seek the video decoder has to work up from the keyframe before
//! the target, which for 4K or long GOPs takes longer than the audio needs.
//! Had the clock started at once, the picture would appear late and jump
//! ahead to catch up. So when playback starts or resumes at a new position
//! (a seek while playing, `play` before the picture is there) and the file
//! has video, the clock waits: the audio device stays paused (or the system
//! clock stopped) until [`update`](Player::update) shows the frame at the
//! position, then both start together. The wait ends after at most
//! [`START_TIMEOUT`] even without a picture, so a stuck video decoder never
//! silences the sound. Files without video start at once.
//!
//! # Disks that stop answering
//!
//! A read from a failing disk or a lost network drive can block for minutes
//! and cannot be interrupted. The player therefore never waits for one
//! unless asked to (ADR 0030):
//!
//! * Dropping a player takes milliseconds even while its reads are blocked.
//!   The thread in the read is left behind and ends when the disk answers.
//! * `open` waits for the disk, because it returns what it read. Set
//!   [`PlayerConfig::io_timeout`] to get [`PlayerError::TimedOut`] instead.
//! * With that timeout a read that blocks during playback ends it with
//!   [`PlayerEvent::ReadTimedOut`]; without it playback waits, paused in
//!   effect, until the disk answers, and everything else keeps working.
//! * Of the other methods only [`Player::add_subtitle_file`] reads on the
//!   calling thread; [`Player::load_subtitle_file`] does not.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Closes the audio device stream kept for the next player (see
/// [`Player::open_probed`]), e.g. when the application stops playing for a
/// while. The next open creates a new one.
pub use audio_output::release_idle as release_audio_device;
use audio_output::{AudioOutput, OutputConfig, OutputError};
use engine_codec::{DecoderOptions, HardwarePolicy, Registry};
use engine_core::{Rational, Rotation, Speed, Timestamp};
use engine_media::{MediaType, StreamInfo};
pub use engine_media::{Picture, PictureKind, TagKey, Tags};
pub use engine_pipeline::PipelineError;
pub use engine_pipeline::Probe;
use engine_pipeline::{AudioSwitch, Pipeline, PipelineConfig, PipelineEvent};
use engine_subtitle::SubtitleError;
use engine_sync::{AudioClock, SystemClock};
use engine_video::VideoFrame;

pub use engine_io::{CancelToken, CustomSource, IoOptions, MediaSource, Source};
pub use engine_pipeline::{
    AudioTrack, Cue, DecoderInfo, SeekMode, SubtitleSource, SubtitleTrack, TrackId, Waker,
};
pub use engine_subtitle::{HAlign, Placement, Rgba, Span, SpanStyle, SubtitleImage, Text, VAlign};

/// Opens the audio device a player with `config` would use and leaves its
/// stream idle (see [`AudioOutput::open_reusable`]), so the first file with
/// sound takes it instead of building one. Does nothing with
/// [`AudioMode::Disabled`]; [`release_audio_device`] closes the stream.
pub fn prewarm_audio(config: &PlayerConfig) -> Result<(), PlayerError> {
    let Some(device) = config.output_config() else {
        return Ok(());
    };
    let (output, writer) = AudioOutput::open_reusable(&device)?;
    // The writer first: the stream is only kept once its writer is gone.
    drop(writer);
    drop(output);
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum PlayerError {
    #[error(transparent)]
    Pipeline(PipelineError),
    #[error(transparent)]
    Output(#[from] OutputError),
    #[error(transparent)]
    Subtitle(SubtitleError),
    /// The file did not answer within [`PlayerConfig::io_timeout`]. Every
    /// operation that hits the timeout returns this, never one of the
    /// errors above.
    #[error("the file did not answer in time")]
    TimedOut,
}

impl From<PipelineError> for PlayerError {
    fn from(e: PipelineError) -> Self {
        match e {
            PipelineError::TimedOut => Self::TimedOut,
            e => Self::Pipeline(e),
        }
    }
}

impl From<SubtitleError> for PlayerError {
    fn from(e: SubtitleError) -> Self {
        match e {
            SubtitleError::Io(e) if e.kind() == std::io::ErrorKind::TimedOut => Self::TimedOut,
            e => Self::Subtitle(e),
        }
    }
}

/// Which audio device to play on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AudioMode {
    /// The system's default output device.
    #[default]
    Default,
    /// The first device whose name contains this text (case-insensitive).
    Device(String),
    /// Ignore the audio stream; video runs on the system clock.
    Disabled,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlayerConfig {
    /// Whether video may, must or must not be decoded in hardware.
    pub hardware: HardwarePolicy,
    /// Worker threads for software decoders that decode in parallel.
    /// `None` lets each decoder choose.
    pub decoder_threads: Option<NonZeroUsize>,
    /// Keep hardware-decoded frames in GPU memory, so a renderer on the
    /// same device presents them without a copy. `false` reads them back
    /// into system memory. Applied by whoever sets up the platform
    /// decoders: the `cadence` facade honours it, while a registry passed to
    /// [`Player::open_with_registry`] has already made this choice.
    pub gpu_frames: bool,
    pub audio: AudioMode,
    /// Audio buffered ahead of the device. Larger survives hiccups better;
    /// smaller makes seeking and volume react sooner.
    pub audio_buffer: Duration,
    /// Decoded video frames buffered ahead of presentation. GPU frames hold
    /// a decoder surface each, so keep this small.
    pub frame_queue: usize,
    /// Compressed packets buffered per stream ahead of decoding.
    pub packet_queue: usize,
    /// How early a frame may be shown; half the display's refresh interval
    /// is ideal (the default, 4 ms, suits 120 Hz and is fine at 60 Hz).
    pub frame_tolerance: Duration,
    /// Load subtitle files next to the video (`movie.srt`, `movie.en.ass`,
    /// `movie.rus.forced.vtt` for `movie.mkv`) as extra tracks.
    pub subtitle_files: bool,
    /// Play the audio track in this language when the file has several
    /// (ISO 639-2 such as `"rus"`, as Matroska and MP4 store it, or BCP 47
    /// such as `"en-US"`). `None` (the default): the track the file marks
    /// as default, else the first. A track that cannot be decoded is
    /// passed over. [`Player::select_audio_track`] switches later.
    pub audio_language: Option<String>,
    /// The longest the file may take to answer: to be opened, or for one
    /// read (of up to 64 KiB). Opening then fails with
    /// [`PlayerError::TimedOut`] and playback ends with
    /// [`PlayerEvent::ReadTimedOut`]. Subtitle files are read with it too.
    /// `None` (the default) waits as long as it takes; dropping the player
    /// never does. Leave time for a sleeping hard disk to spin up (up to
    /// about 10 s).
    ///
    /// [`Player::open_probed`] takes it from the probe instead
    /// ([`Probe::open_with`]).
    pub io_timeout: Option<Duration>,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            hardware: HardwarePolicy::Prefer,
            decoder_threads: None,
            gpu_frames: true,
            audio: AudioMode::Default,
            audio_buffer: Duration::from_millis(200),
            frame_queue: 4,
            packet_queue: 128,
            frame_tolerance: Duration::from_millis(4),
            subtitle_files: true,
            audio_language: None,
            io_timeout: None,
        }
    }
}

impl PlayerConfig {
    /// The decoder settings this configuration implies.
    pub fn decoder_options(&self) -> DecoderOptions {
        DecoderOptions {
            hardware: self.hardware,
            threads: self.decoder_threads,
        }
    }

    /// How to read one file with this configuration, for
    /// [`Probe::open_with`]. Each call returns a new [`CancelToken`]; use
    /// one per file.
    pub fn io_options(&self) -> IoOptions {
        IoOptions::with_timeout(self.io_timeout)
    }

    /// The audio output this configuration selects; `None` with
    /// [`AudioMode::Disabled`]. Players and [`prewarm_audio`] must agree on
    /// it exactly, or the idle stream is not reused.
    fn output_config(&self) -> Option<OutputConfig> {
        let device = match &self.audio {
            AudioMode::Default => None,
            AudioMode::Device(name) => Some(name.clone()),
            AudioMode::Disabled => return None,
        };
        Some(OutputConfig {
            device,
            buffer: self.audio_buffer,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerState {
    Paused,
    Playing,
    /// Reached the end; `play` restarts from the beginning.
    Ended,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlayerEvent {
    /// Playback reached the end of the file.
    Ended,
    /// Something went wrong but playback continues (a stream was skipped,
    /// a packet failed to decode, no audio device).
    Warning(String),
    /// A decoder failed mid-stream and another backend took over; playback
    /// continues. `from` and `to` are backend names, as in
    /// [`DecoderInfo::backend`].
    DecoderChanged {
        media: MediaType,
        from: &'static str,
        to: &'static str,
        reason: String,
    },
    /// The audio device failed (e.g. unplugged). Playback continues on the
    /// system clock without sound.
    AudioLost(String),
    /// [`update`](Player::update) picked a new frame to show; `pts` is its
    /// presentation time. Consecutive `FrameReady` events that were not
    /// polled in between are merged into the newest, so the queue stays
    /// small for hosts that do not read events every frame.
    FrameReady { pts: Option<Duration> },
    /// The cues to show changed ([`Player::subtitles`]): a cue started or
    /// ended, or another track was selected.
    SubtitlesChanged,
    /// Another audio track plays ([`Player::select_audio_track`]); the
    /// value is its [`AudioTrack::id`].
    AudioTrackChanged(usize),
    /// A read took longer than [`PlayerConfig::io_timeout`]. What was read
    /// before still plays, then playback ends. The player cannot read the
    /// file any more (a seek brings this event again): open it anew.
    ReadTimedOut,
    /// [`Player::load_subtitle_file`] has added the file at `path` and
    /// shows it; `track` is its first track.
    SubtitleFileLoaded { path: PathBuf, track: TrackId },
    /// [`Player::load_subtitle_file`] could not read or parse `path`.
    SubtitleFileFailed { path: PathBuf, error: String },
}

/// Longest time [`Player::next_wakeup`] asks for while playing, so the end
/// of the file, audio device errors and the position keep being noticed
/// between frames (and in files without video).
const HEARTBEAT: Duration = Duration::from_millis(100);
/// Extra wait after the output latency before declaring the end.
const DRAIN_MARGIN: Duration = Duration::from_millis(20);
/// Longest time the clock waits for the picture before playback starts
/// without it (see "Starting together" in the module docs).
pub const START_TIMEOUT: Duration = Duration::from_secs(1);

/// Counters for an on-screen display or diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlayerStats {
    /// Frames that were due but skipped because a newer frame was due too.
    pub frames_dropped: u64,
    pub frames_shown: u64,
    pub audio_underruns: u64,
}

enum Clock {
    Audio(AudioClock),
    System(SystemClock),
}

pub struct Player {
    // The pipeline owns the audio writer; drop it (stop the threads) before
    // the output it writes into.
    pipeline: Pipeline,
    output: Option<AudioOutput>,
    clock: Clock,
    state: PlayerState,
    current: Option<VideoFrame>,
    /// Show the next frame regardless of the clock (after open and seek, so
    /// a paused player still displays the new position).
    want_preview: bool,
    /// After a keyframe seek: the position becomes the time of the first
    /// frame shown (the keyframe), not the requested target.
    snap_to_frame: bool,
    stats: PlayerStats,
    events: VecDeque<PlayerEvent>,
    tolerance: Duration,
    volume: f32,
    speed: Speed,
    /// When the audio output was first seen drained at the end.
    drained_at: Option<Instant>,
    /// Playing, but the clock waits for the picture at the position (see
    /// "Starting together"); since when.
    waiting_since: Option<Instant>,
    /// The subtitle track shown, if any.
    subtitle: Option<TrackId>,
    /// How much later than written the cues are shown, in milliseconds.
    subtitle_delay_ms: i64,
    /// The cues shown at the last `update`.
    cues: Vec<Cue>,
}

impl std::fmt::Debug for Player {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Player")
            .field("state", &self.state)
            .field("position", &self.position())
            .field("pipeline", &self.pipeline)
            .finish_non_exhaustive()
    }
}

fn ts(d: Duration) -> Timestamp {
    Timestamp::new(
        i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Rational::NANOSECOND,
    )
}

impl Player {
    /// Opens a source (a path converts into one), paused at the beginning,
    /// with this crate's built-in decoders only. Decoding starts at once,
    /// so the first frame is usually available after one or two `update`s.
    ///
    /// Applications normally go through the `cadence` facade, which adds
    /// the platform's hardware decoders.
    pub fn open(source: impl Into<Source>, config: PlayerConfig) -> Result<Self, PlayerError> {
        Self::open_with_registry(source, config, Registry::with_builtin())
    }

    /// Like [`open`](Self::open), with the decoder backends of `registry`.
    pub fn open_with_registry(
        source: impl Into<Source>,
        config: PlayerConfig,
        registry: Registry,
    ) -> Result<Self, PlayerError> {
        let probe = Probe::open_with(&source.into(), config.io_options())?;
        Self::open_probed(probe, config, || registry)
    }

    /// Like [`open_with_registry`](Self::open_with_registry), for a file
    /// already opened with [`Probe::open`], so the decoders can be chosen
    /// from its streams (as the `cadence` facade does: a GPU device only
    /// for a file with video).
    ///
    /// The audio device is opened only if the file has an audio stream to
    /// play, and on its own thread, while `registry` is built and the
    /// decoders open on this one: the waits overlap. `registry` runs once,
    /// on the calling thread.
    ///
    /// The device stream of the previous player is reused when it was
    /// opened with the same device and buffer settings and still works
    /// (`AudioOutput::open_reusable`); [`release_audio_device`] closes the
    /// one kept while no player is open.
    pub fn open_probed(
        probe: Probe,
        config: PlayerConfig,
        registry: impl FnOnce() -> Registry,
    ) -> Result<Self, PlayerError> {
        let source = probe.source().clone();
        let mut events = VecDeque::new();
        let device = config
            .output_config()
            .filter(|_| probe.audio_stream().is_some());
        let (prepared, opened) = std::thread::scope(|scope| {
            let audio = device.as_ref().map(|device| {
                std::thread::Builder::new()
                    .name("cadence-audio-open".into())
                    .spawn_scoped(scope, || AudioOutput::open_reusable(device))
                    .map_err(|_| device)
            });
            let prepared = probe.prepare(PipelineConfig {
                registry: registry(),
                decoder: config.decoder_options(),
                audio: device.is_some(),
                video: true,
                frame_queue: config.frame_queue,
                packet_queue: config.packet_queue,
                audio_language: config.audio_language.clone(),
            });
            let opened = audio.map(|audio| match audio {
                Ok(thread) => thread.join().unwrap_or_else(|_| {
                    Err(OutputError::Backend("opening the device panicked".into()))
                }),
                // No thread to spare: open it here, after the decoders.
                Err(device) => AudioOutput::open_reusable(device),
            });
            (prepared, opened)
        });
        let prepared = prepared?;
        let mut output = None;
        let mut sink = None;
        match opened {
            Some(Ok((o, w))) => {
                output = Some(o);
                sink = Some(Box::new(w) as Box<dyn engine_audio::AudioSink>);
            }
            Some(Err(e)) => events.push_back(PlayerEvent::Warning(format!(
                "no audio output, playing without sound: {e}"
            ))),
            None => {}
        }
        let mut pipeline = prepared.start(sink)?;
        if pipeline.audio_stream().is_none() {
            // No audio to play: the device would only play silence.
            output = None;
        }
        if config.subtitle_files
            && let Some(path) = source.path()
        {
            let path = path.to_path_buf();
            // Listing the folder can block like any read.
            let found = engine_io::run_cancellable(pipeline.io_options(), move || {
                engine_subtitle::find_sidecar_files(&path)
            })
            .map_err(SubtitleError::Io)?;
            for file in found {
                let added = pipeline.add_subtitle_file(&file.path, Some(&file));
                match added.err().map(PlayerError::from) {
                    None => {}
                    // The disk is gone, and with it the video.
                    Some(PlayerError::TimedOut) => return Err(PlayerError::TimedOut),
                    Some(e) => events.push_back(PlayerEvent::Warning(format!(
                        "subtitle file {} skipped: {e}",
                        file.path.display()
                    ))),
                }
            }
        }
        let subtitle = auto_subtitle(pipeline.subtitle_tracks());
        let clock = match &output {
            Some(o) => Clock::Audio(o.clock().clone()),
            None => Clock::System(SystemClock::new()),
        };
        Ok(Self {
            pipeline,
            output,
            clock,
            state: PlayerState::Paused,
            current: None,
            want_preview: true,
            snap_to_frame: false,
            stats: PlayerStats::default(),
            events,
            tolerance: config.frame_tolerance,
            volume: 1.0,
            speed: Speed::ONE,
            drained_at: None,
            waiting_since: None,
            subtitle,
            subtitle_delay_ms: 0,
            cues: Vec::new(),
        })
    }

    pub fn state(&self) -> PlayerState {
        self.state
    }

    pub fn is_playing(&self) -> bool {
        self.state == PlayerState::Playing
    }

    pub fn duration(&self) -> Option<Duration> {
        self.pipeline.duration()
    }

    /// The file's metadata: title, artist, ... and embedded cover art
    /// ([`Tags::cover`]).
    pub fn tags(&self) -> &Tags {
        self.pipeline.tags()
    }

    /// The audio stream being played, if any.
    pub fn audio_stream(&self) -> Option<&StreamInfo> {
        self.pipeline.audio_stream()
    }

    /// The video stream being played, if any.
    pub fn video_stream(&self) -> Option<&StreamInfo> {
        self.pipeline.video_stream()
    }

    /// Which backend decodes the audio, with counters (see [`DecoderInfo`]).
    pub fn audio_decoder(&self) -> Option<DecoderInfo> {
        self.pipeline.audio_decoder()
    }

    /// Which backend decodes the video: hardware or software, pixel format,
    /// GPU or system memory, frame and error counts, decode time. Its
    /// `Display` is one line meant for a log.
    pub fn video_decoder(&self) -> Option<DecoderInfo> {
        self.pipeline.video_decoder()
    }

    /// `true` if sound is playing through a device (as opposed to an
    /// audio-less file, a disabled or missing device).
    pub fn has_audio_output(&self) -> bool {
        self.output.is_some()
    }

    /// Size of the video picture, once the first frame has been decoded.
    /// Size of the picture: the displayed frame's, or before the first
    /// frame arrives, the coded size the container declares.
    pub fn video_size(&self) -> Option<(u32, u32)> {
        self.current
            .as_ref()
            .map(|f| (f.width, f.height))
            .or_else(|| {
                let v = self.video_stream()?.codec.video()?;
                (v.width > 0 && v.height > 0).then_some((v.width, v.height))
            })
    }

    /// How the picture must be turned to be shown upright, as the container
    /// declares it (portrait video from phones). [`video_size`](Self::video_size)
    /// and the frames are not turned; renderers and converters take this.
    pub fn video_rotation(&self) -> Rotation {
        self.video_stream()
            .and_then(|s| s.codec.video())
            .map_or(Rotation::None, |v| v.rotation)
    }

    /// Width / height of the picture as shown: the container's display
    /// size if it declares one (anamorphic video), otherwise the pixel size,
    /// turned by [`video_rotation`](Self::video_rotation).
    pub fn display_aspect(&self) -> Option<f64> {
        let declared = self
            .video_stream()
            .and_then(|s| s.codec.video())
            .and_then(|v| Some((v.display_width?, v.display_height?)));
        let size = declared.or_else(|| self.video_size())?;
        let (w, h) = self.video_rotation().apply(size);
        (w > 0 && h > 0).then(|| f64::from(w) / f64::from(h))
    }

    pub fn play(&mut self) -> Result<(), PlayerError> {
        match self.state {
            PlayerState::Playing => return Ok(()),
            PlayerState::Ended => self.seek(Duration::ZERO),
            PlayerState::Paused => {}
        }
        if self.awaits_picture() {
            // `update` starts the clock once the picture is shown.
            self.waiting_since = Some(Instant::now());
        } else {
            self.start_clock()?;
        }
        self.state = PlayerState::Playing;
        Ok(())
    }

    pub fn pause(&mut self) -> Result<(), PlayerError> {
        if self.state != PlayerState::Playing {
            return Ok(());
        }
        // While waiting for the picture the clock is already stopped, and a
        // seek hold must not be replaced by a pause freeze.
        if self.waiting_since.take().is_none() {
            self.stop_clock()?;
        }
        self.state = PlayerState::Paused;
        Ok(())
    }

    /// `true` while the frame for the position has not been shown yet in a
    /// file with video: a clock started now would run ahead of it.
    fn awaits_picture(&self) -> bool {
        self.want_preview && self.pipeline.video_stream().is_some()
    }

    fn start_clock(&mut self) -> Result<(), OutputError> {
        match &mut self.clock {
            Clock::Audio(_) => {
                if let Some(o) = &mut self.output {
                    o.play()?;
                }
            }
            Clock::System(c) => c.play(Instant::now()),
        }
        Ok(())
    }

    fn stop_clock(&mut self) -> Result<(), OutputError> {
        match &mut self.clock {
            Clock::Audio(_) => {
                if let Some(o) = &mut self.output {
                    o.pause()?;
                }
            }
            Clock::System(c) => c.pause(Instant::now()),
        }
        Ok(())
    }

    /// Starts the clock once the picture the player waits for is on
    /// screen, or after [`START_TIMEOUT`] without it.
    fn end_wait(&mut self) {
        let Some(since) = self.waiting_since else {
            return;
        };
        if self.awaits_picture() && since.elapsed() < START_TIMEOUT {
            return;
        }
        self.waiting_since = None;
        if let Err(e) = self.start_clock() {
            self.lose_audio(e.to_string());
        }
    }

    /// The audio device failed: continue on the system clock from where
    /// the sound stopped.
    fn lose_audio(&mut self, reason: String) {
        let running = self.state == PlayerState::Playing && self.waiting_since.is_none();
        self.clock = Clock::System(self.system_clock(ts(self.position()), running));
        self.output = None;
        self.events.push_back(PlayerEvent::AudioLost(reason));
    }

    pub fn toggle_pause(&mut self) -> Result<(), PlayerError> {
        if self.is_playing() {
            self.pause()
        } else {
            self.play()
        }
    }

    /// Jumps to `target` (clamped to the file's duration). The position
    /// updates immediately; the picture and sound follow as soon as the
    /// decoders reach the target, which for a local file is a few
    /// milliseconds. While playing a file with video, the sound waits for
    /// the picture (see "Starting together" in the module docs).
    pub fn seek(&mut self, target: Duration) {
        self.restart(target, SeekMode::Exact, None);
    }

    /// [`seek`](Self::seek) landing as `mode` says. With a keyframe mode
    /// the position first shows `target`, then moves to the keyframe's
    /// time when its picture arrives; it costs much less than an exact
    /// seek in long groups of pictures (the arrow keys of a player).
    pub fn seek_with(&mut self, target: Duration, mode: SeekMode) {
        self.restart(target, mode, None);
    }

    /// [`seek`](Self::seek), switching the audio to `audio` on the way.
    fn restart(&mut self, target: Duration, mode: SeekMode, audio: Option<AudioSwitch>) {
        let target = self.duration().map_or(target, |d| target.min(d));
        if self.output.is_none()
            && let Clock::Audio(_) = self.clock
        {
            self.clock = Clock::System(self.system_clock(ts(Duration::ZERO), false));
        }
        // Back to the audio clock if an earlier end-of-audio switched away.
        if let (Some(o), Clock::System(_)) = (&self.output, &self.clock)
            && self.pipeline.audio_stream().is_some()
        {
            self.clock = Clock::Audio(o.clock().clone());
        }
        if self.waiting_since.is_some() {
            // Seeking again while waiting: the wait starts over.
            self.waiting_since = Some(Instant::now());
        } else if self.state == PlayerState::Playing && self.pipeline.video_stream().is_some() {
            // Stop before the hold below: pausing the device freezes the
            // clock at the old position, which the hold then replaces.
            match self.stop_clock() {
                Ok(()) => self.waiting_since = Some(Instant::now()),
                Err(e) => self.lose_audio(e.to_string()),
            }
        }
        match &mut self.clock {
            // The writer's flush holds the clock too, but only once the
            // audio thread gets to it; hold now so the UI updates at once.
            Clock::Audio(c) => c.hold(ts(target)),
            Clock::System(c) => c.set(ts(target), Instant::now()),
        }
        match audio {
            Some(switch) => self.pipeline.switch_audio(switch, target),
            None => self.pipeline.seek_with(target, mode),
        }
        self.want_preview = true;
        self.snap_to_frame = mode != SeekMode::Exact;
        self.drained_at = None;
        if self.state == PlayerState::Ended {
            self.state = PlayerState::Paused;
        }
    }

    /// The file's audio tracks in file order, including ones that cannot be
    /// decoded ([`AudioTrack::supported`]). Listed even when no sound plays.
    pub fn audio_tracks(&self) -> &[AudioTrack] {
        self.pipeline.audio_tracks()
    }

    /// The [`AudioTrack::id`] of the track playing, `None` without sound
    /// (no audio stream, no device, [`AudioMode::Disabled`]). After opening:
    /// [`PlayerConfig::audio_language`] if the file has it, else the track
    /// the file marks as default, else the first one that decodes.
    pub fn audio_track(&self) -> Option<usize> {
        self.pipeline.audio_stream().map(|s| s.index)
    }

    /// Plays the audio track `id` ([`AudioTrack::id`]) from the current
    /// position, like changing the track in mpv: playing or paused stays as
    /// it is, the picture stays where it is, and the new track is heard
    /// within a few milliseconds (a seek to the position with the new
    /// decoder; while playing a file with video the clock waits for the
    /// picture, as after any seek). At the end of the file the player stays
    /// ended. Selecting the track already playing does nothing.
    ///
    /// Fails, changing nothing, for an id that is not an audio track
    /// ([`PipelineError::UnknownAudioTrack`]), a track that cannot be
    /// decoded ([`PipelineError::AudioTrackUnsupported`]), or when no
    /// sound plays ([`PipelineError::NoAudio`]). On success
    /// [`PlayerEvent::AudioTrackChanged`] follows.
    ///
    /// Does not wait for the disk: the decoder is opened here, from headers
    /// already read (milliseconds), and the demux thread reads the track.
    pub fn select_audio_track(&mut self, id: usize) -> Result<(), PlayerError> {
        if self.audio_track() == Some(id) {
            return Ok(());
        }
        let switch = self.pipeline.open_audio_track(id)?;
        let ended = self.state == PlayerState::Ended;
        let position = self.position();
        self.restart(position, SeekMode::Exact, Some(switch));
        if ended {
            // Nothing is left to play; `play` restarts from the beginning.
            self.state = PlayerState::Ended;
        }
        self.events.push_back(PlayerEvent::AudioTrackChanged(id));
        Ok(())
    }

    /// Switches to the next audio track that can be decoded, after the last
    /// back to the first (for an "audio track" key). Returns the track now
    /// playing; with fewer than two playable tracks it changes nothing.
    pub fn cycle_audio_track(&mut self) -> Result<Option<usize>, PlayerError> {
        let current = self.audio_track();
        let playable: Vec<usize> = self
            .audio_tracks()
            .iter()
            .filter(|t| t.supported)
            .map(|t| t.id)
            .collect();
        let next = match current.and_then(|c| playable.iter().position(|&id| id == c)) {
            Some(i) => playable.get(i + 1).or(playable.first()).copied(),
            None => playable.first().copied(),
        };
        if let Some(id) = next.filter(|&id| Some(id) != current) {
            self.select_audio_track(id)?;
        }
        Ok(self.audio_track())
    }

    /// Relative seek, e.g. `seek_by(5.0)` or `seek_by(-5.0)` seconds.
    pub fn seek_by(&mut self, seconds: f64) {
        self.seek_by_with(seconds, SeekMode::Exact);
    }

    /// [`seek_by`](Self::seek_by) landing as `mode` says. For stepping
    /// with keyframe seeks use [`SeekMode::NextKeyframe`] forward and
    /// [`SeekMode::PreviousKeyframe`] back, so every step moves.
    pub fn seek_by_with(&mut self, seconds: f64, mode: SeekMode) {
        let target = (self.position().as_secs_f64() + seconds).max(0.0);
        // Only an infinite offset fails to convert: go to the end.
        let target = Duration::try_from_secs_f64(target)
            .unwrap_or_else(|_| self.duration().unwrap_or_default());
        self.seek_with(target, mode);
    }

    /// The media time being presented now.
    pub fn position(&self) -> Duration {
        let now = Instant::now();
        let t = match &self.clock {
            Clock::Audio(c) => c.position_at(now),
            Clock::System(c) => c.position_at(now),
        };
        let d = t.to_duration().unwrap_or(Duration::ZERO);
        self.duration().map_or(d, |end| d.min(end))
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = if volume.is_finite() {
            volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        if let Some(o) = &self.output {
            o.set_volume(self.volume);
        }
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// Plays `speed` times as fast as normal (1.0) without changing the
    /// pitch. Clamped to 0.25..=4.0 (and rounded to 1/65536); not-a-number
    /// means 1.0. Works while paused too. See the module docs for when the
    /// change is heard.
    pub fn set_speed(&mut self, speed: f64) {
        let speed = Speed::new(speed);
        if speed == self.speed {
            return;
        }
        self.speed = speed;
        self.pipeline.set_speed(speed);
        if let Clock::System(c) = &mut self.clock {
            c.set_speed(speed, Instant::now());
        }
    }

    /// The playback speed, as applied by [`set_speed`](Self::set_speed).
    pub fn speed(&self) -> f64 {
        self.speed.as_f64()
    }

    /// A running or paused system clock at `position`, at the current speed.
    fn system_clock(&self, position: Timestamp, running: bool) -> SystemClock {
        let now = Instant::now();
        let mut c = SystemClock::new();
        c.set_speed(self.speed, now);
        c.set(position, now);
        if running {
            c.play(now);
        }
        c
    }

    /// Wall-clock time for `media` time to pass at the current speed.
    fn real_time(&self, media: Duration) -> Duration {
        media.div_f64(self.speed.as_f64())
    }

    pub fn stats(&self) -> PlayerStats {
        PlayerStats {
            audio_underruns: self.output.as_ref().map_or(0, |o| o.stats().underruns),
            ..self.stats
        }
    }

    /// The frame to display. Stays the same until [`update`](Self::update)
    /// replaces it.
    pub fn current_frame(&self) -> Option<&VideoFrame> {
        self.current.as_ref()
    }

    /// The subtitle tracks: the file's supported subtitle streams, then
    /// subtitle files (found next to the video, or added).
    pub fn subtitle_tracks(&self) -> &[SubtitleTrack] {
        self.pipeline.subtitle_tracks()
    }

    /// The subtitle track shown, if any. After opening: a subtitle file
    /// next to the video if there is one, else a forced track, else a
    /// track the file marks as default, else none.
    pub fn subtitle_track(&self) -> Option<TrackId> {
        self.subtitle
    }

    /// Shows the cues of `track`, or no subtitles with `None`. Returns
    /// `false` (and changes nothing) for an unknown track. Takes effect at
    /// the next [`update`](Self::update).
    pub fn select_subtitle_track(&mut self, track: Option<TrackId>) -> bool {
        if track.is_some_and(|t| !self.subtitle_tracks().iter().any(|s| s.id == t)) {
            return false;
        }
        self.subtitle = track;
        true
    }

    /// Shows the next subtitle track, then none, then the first again (for
    /// a "subtitles" key). Returns the track now shown.
    pub fn cycle_subtitle_track(&mut self) -> Option<TrackId> {
        let tracks = self.subtitle_tracks();
        let next = match self.subtitle {
            None => tracks.first(),
            Some(current) => tracks.iter().skip_while(|t| t.id != current).nth(1),
        };
        self.subtitle = next.map(|t| t.id);
        self.subtitle
    }

    /// How much later than the file says subtitles are shown, in
    /// milliseconds (see [`set_subtitle_delay_ms`](Self::set_subtitle_delay_ms)).
    pub fn subtitle_delay_ms(&self) -> i64 {
        self.subtitle_delay_ms
    }

    /// Shifts subtitles against the picture, for files whose timing is off:
    /// a positive delay shows every cue that much later, a negative one
    /// earlier. In media time, so it holds at any [`speed`](Self::speed).
    /// It applies to every track, text and bitmap, until changed (seeks and
    /// track switches keep it), and takes effect at the next
    /// [`update`](Self::update), also while paused.
    ///
    /// Any delay works. For a subtitle stream of the media file the first
    /// one starts a thread that reads the file's subtitles around the
    /// shifted time, so right after a change or a seek the cues can take a
    /// moment; the waker ([`set_waker`](Self::set_waker)) fires when they
    /// arrive.
    pub fn set_subtitle_delay_ms(&mut self, delay_ms: i64) {
        self.subtitle_delay_ms = delay_ms;
    }

    /// Loads a subtitle file (`.srt`, `.ass`/`.ssa`, `.vtt`, PGS `.sup`,
    /// VobSub `.idx` with its `.sub`) as new tracks and shows the first
    /// (a VobSub index can hold several languages).
    ///
    /// Reads and parses the file on the calling thread, so it blocks for as
    /// long as the disk takes, up to [`PlayerConfig::io_timeout`]. On a UI
    /// thread use [`load_subtitle_file`](Self::load_subtitle_file).
    pub fn add_subtitle_file(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<TrackId, PlayerError> {
        let tracks = self.pipeline.add_subtitle_file(path.as_ref(), None)?;
        let Some(id) = tracks.first().map(|t| t.id) else {
            return Err(PlayerError::Subtitle(SubtitleError::Invalid(
                "no subtitle track".into(),
            )));
        };
        self.subtitle = Some(id);
        Ok(id)
    }

    /// [`add_subtitle_file`](Self::add_subtitle_file) without waiting: a
    /// thread of its own reads and parses the file. When it is done the
    /// waker fires and the next [`update`](Self::update) adds the tracks,
    /// shows the first and reports [`PlayerEvent::SubtitleFileLoaded`], or
    /// [`PlayerEvent::SubtitleFileFailed`].
    pub fn load_subtitle_file(&mut self, path: impl Into<PathBuf>) {
        self.pipeline.load_subtitle_file(path);
    }

    /// The cues to draw over the current frame, lowest layer first. Updated
    /// by [`update`](Self::update).
    pub fn subtitles(&self) -> &[Cue] {
        &self.cues
    }

    /// Sets a callback that runs (on a decoder thread) when [`update`]
    /// has something new to do while the host is idle: the first frame
    /// after opening or seeking, the first frame after the decoder fell
    /// behind, an event, the end of a stream. It should only post a
    /// message to the host's event loop (gpui: notify the view). It fires
    /// at most once between two `update` calls.
    ///
    /// Together with [`next_wakeup`](Self::next_wakeup) this lets a host
    /// redraw only when something changes instead of every display frame.
    ///
    /// [`update`]: Self::update
    pub fn set_waker(&self, waker: Option<Waker>) {
        self.pipeline.set_waker(waker);
    }

    /// How long the host may wait before the next [`update`](Self::update)
    /// without missing anything: until the next frame is due while playing
    /// (at most 100 ms), `None` while paused or ended (the waker covers
    /// those). `Some(ZERO)` means call `update` now.
    pub fn next_wakeup(&self) -> Option<Duration> {
        if self.state != PlayerState::Playing {
            return None;
        }
        let mut wait = HEARTBEAT;
        if let Some(next) = self.pipeline.next_frame_time() {
            let due = next.rescale(Rational::NANOSECOND).ticks;
            let now = i64::try_from(self.position().as_nanos()).unwrap_or(i64::MAX);
            let tol = i64::try_from(self.tolerance.as_nanos()).unwrap_or(0);
            let ns = u64::try_from(due.saturating_sub(now).saturating_sub(tol)).unwrap_or(0);
            wait = wait.min(self.real_time(Duration::from_nanos(ns)));
        }
        if let Some(track) = self.subtitle {
            let left = match subtitle_time(self.position(), self.subtitle_delay_ms) {
                Ok(t) => self
                    .pipeline
                    .next_subtitle_change(track, t)
                    .map(|change| change.saturating_sub(t)),
                Err(until_start) => Some(until_start),
            };
            if let Some(left) = left {
                wait = wait.min(self.real_time(left));
            }
        }
        // Near the end, wake when it is reached (not more often than every
        // 5 ms while the device drains its last samples).
        if let Some(end) = self.duration() {
            let left = self.real_time(end.saturating_sub(self.position()));
            wait = wait.min(left.max(Duration::from_millis(5)));
        }
        if let (Some(since), Clock::Audio(c)) = (self.drained_at, &self.clock) {
            let end = c.latency() + DRAIN_MARGIN;
            wait = wait.min(end.saturating_sub(since.elapsed()));
        }
        if let Some(since) = self.waiting_since {
            wait = wait.min(START_TIMEOUT.saturating_sub(since.elapsed()));
        }
        Some(wait)
    }

    /// Advances playback bookkeeping: picks the video frame for the current
    /// clock, detects the end, collects events. Call once per displayed
    /// frame. Returns `true` if [`current_frame`](Self::current_frame) or
    /// [`subtitles`](Self::subtitles) changed and the screen should be
    /// redrawn.
    pub fn update(&mut self) -> bool {
        // Before taking anything, so what arrives during this step wakes again.
        self.pipeline.rearm_waker();
        self.collect_events();
        let mut changed = false;
        if self.want_preview {
            if let Some(f) = self.pipeline.take_next_frame() {
                if std::mem::take(&mut self.snap_to_frame) {
                    self.snap_clock(&f);
                }
                self.current = Some(f);
                self.want_preview = false;
                self.stats.frames_shown += 1;
                changed = true;
            } else if self.pipeline.video_decoded() {
                self.want_preview = false;
            }
        }
        self.end_wait();
        if self.state == PlayerState::Playing && !self.want_preview {
            let clock = ts(self.position());
            if let Some((frame, dropped)) = self.pipeline.take_due_frame(clock, self.tolerance) {
                self.current = Some(frame);
                self.stats.frames_dropped += dropped as u64;
                self.stats.frames_shown += 1;
                changed = true;
            }
            self.check_end();
        }
        let subtitle_time = subtitle_time(self.position(), self.subtitle_delay_ms);
        if self.pipeline.follows_subtitles()
            || (self.subtitle_delay_ms != 0 && self.shows_subtitle_stream())
        {
            self.pipeline
                .follow_subtitles(subtitle_time.unwrap_or_default());
        }
        let cues = match (self.subtitle, subtitle_time) {
            (Some(track), Ok(t)) => self.pipeline.subtitles_at(track, t),
            _ => Vec::new(),
        };
        let subtitles_changed = cues != self.cues;
        if subtitles_changed {
            self.cues = cues;
            self.events.push_back(PlayerEvent::SubtitlesChanged);
        }
        if changed {
            let pts = self
                .current
                .as_ref()
                .and_then(VideoFrame::pts_timestamp)
                .and_then(|t| t.to_duration());
            if let Some(PlayerEvent::FrameReady { pts: last }) = self.events.back_mut() {
                *last = pts;
            } else {
                self.events.push_back(PlayerEvent::FrameReady { pts });
            }
        }
        changed || subtitles_changed
    }

    /// The subtitle track shown is a stream of the media file.
    fn shows_subtitle_stream(&self) -> bool {
        self.subtitle_tracks().iter().any(|t| {
            Some(t.id) == self.subtitle && matches!(t.source, SubtitleSource::Stream { .. })
        })
    }

    /// After a keyframe seek: the position is the keyframe's time. The
    /// audio clock gets it from the pipeline's flush (the sound starts at
    /// the keyframe); the system clock is set here.
    fn snap_clock(&mut self, frame: &VideoFrame) {
        let Some(at) = frame.pts_timestamp().and_then(|t| t.to_duration()) else {
            return;
        };
        if let Clock::System(c) = &mut self.clock {
            c.set(ts(at), Instant::now());
        }
    }

    /// The next event, if any. Poll after `update`.
    pub fn poll_event(&mut self) -> Option<PlayerEvent> {
        self.events.pop_front()
    }

    fn collect_events(&mut self) {
        while let Some(e) = self.pipeline.poll_event() {
            let text = match e {
                PipelineEvent::DecoderChanged {
                    media,
                    from,
                    to,
                    reason,
                } => {
                    self.events.push_back(PlayerEvent::DecoderChanged {
                        media,
                        from,
                        to,
                        reason,
                    });
                    continue;
                }
                PipelineEvent::StreamSkipped { media, reason } => {
                    format!("{media:?} stream skipped: {reason}")
                }
                PipelineEvent::DecodeError { media, message } => {
                    format!("{media:?} decode error: {message}")
                }
                PipelineEvent::ReadError(m) => format!("read error: {m}"),
                PipelineEvent::ReadTimedOut => {
                    self.events.push_back(PlayerEvent::ReadTimedOut);
                    continue;
                }
            };
            self.events.push_back(PlayerEvent::Warning(text));
        }
        while let Some((path, loaded)) = self.pipeline.take_loaded_subtitles() {
            self.events.push_back(match loaded {
                Ok(track) => {
                    self.subtitle = Some(track);
                    PlayerEvent::SubtitleFileLoaded { path, track }
                }
                Err(e) => PlayerEvent::SubtitleFileFailed {
                    path,
                    error: e.to_string(),
                },
            });
        }
        let lost = self.output.as_ref().and_then(AudioOutput::poll_error);
        if let Some(e) = lost {
            self.lose_audio(e.to_string());
        }
    }

    fn check_end(&mut self) {
        let audio_done = self.pipeline.audio_finished()
            && self.output.as_ref().is_none_or(AudioOutput::is_drained);
        let video_done = self.pipeline.video_decoded() && self.pipeline.queued_frames() == 0;
        if let Clock::Audio(c) = &self.clock {
            if audio_done && !video_done {
                // Audio is over but video continues: keep time on the system clock.
                self.clock = Clock::System(self.system_clock(c.position(), true));
                return;
            }
            if audio_done && video_done {
                // Every sample is in the device; it becomes audible within
                // the output latency. End once that has passed.
                let wait = c.latency() + DRAIN_MARGIN;
                let since = *self.drained_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= wait {
                    self.finish();
                }
            }
            return;
        }
        if audio_done && video_done {
            let reached = self.duration().is_none_or(|d| self.position() >= d);
            if reached {
                self.finish();
            }
        }
    }

    fn finish(&mut self) {
        let _ = self.pause();
        self.state = PlayerState::Ended;
        self.events.push_back(PlayerEvent::Ended);
    }
}

impl Drop for Player {
    /// Silences the device first: the decoder threads stop (and the
    /// pipeline joins them) before the output closes, and nothing of this
    /// file may be heard meanwhile, nor by the next player that takes the
    /// output (see `AudioOutput::open_reusable`). The pipeline's drop
    /// cancels reads that are under way, so this does not wait for the disk.
    fn drop(&mut self) {
        if let Some(o) = &self.output {
            o.silence();
        }
    }
}

/// The time to look subtitles up at when the picture is at `position` and
/// they are `delay_ms` late. While that is before the start of the file
/// nothing is shown; the error is how long until then.
fn subtitle_time(position: Duration, delay_ms: i64) -> Result<Duration, Duration> {
    let delay = Duration::from_millis(delay_ms.unsigned_abs());
    if delay_ms < 0 {
        Ok(position.saturating_add(delay))
    } else {
        position.checked_sub(delay).ok_or_else(|| delay - position)
    }
}

/// The track shown after opening: a subtitle file next to the video (the
/// user put it there to see it), else a forced stream, else a stream the
/// file marks as default.
fn auto_subtitle(tracks: &[SubtitleTrack]) -> Option<TrackId> {
    let file = tracks
        .iter()
        .find(|t| matches!(t.source, SubtitleSource::File(_)) && !t.is_forced);
    file.or_else(|| tracks.iter().find(|t| t.is_forced))
        .or_else(|| tracks.iter().find(|t| t.is_default))
        .map(|t| t.id)
}

#[cfg(test)]
mod tests {
    use super::subtitle_time;
    use std::time::Duration;

    #[test]
    fn subtitle_time_is_shifted_by_the_delay() {
        let ms = Duration::from_millis;
        assert_eq!(subtitle_time(ms(1000), 0), Ok(ms(1000)));
        assert_eq!(subtitle_time(ms(1000), 300), Ok(ms(700)));
        assert_eq!(subtitle_time(ms(1000), -300), Ok(ms(1300)));
        // Before the subtitles' own start there is nothing to look up.
        assert_eq!(subtitle_time(ms(300), 300), Ok(ms(0)));
        assert_eq!(subtitle_time(ms(299), 300), Err(ms(1)));
        // The extremes do not overflow.
        assert!(subtitle_time(Duration::MAX, i64::MIN).is_ok());
        assert!(subtitle_time(Duration::ZERO, i64::MAX).is_err());
    }
}
