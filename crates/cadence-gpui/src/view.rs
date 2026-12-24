use std::sync::Arc;
use std::time::Duration;

use std::path::{Path, PathBuf};

use crate::subtitles::{Placed, SubtitleStyle};
use cadence::{
    AudioTrack, Camera, Cue, FrameConverter, PipelineError, Player, PlayerEvent, PlayerState,
    SubtitleTrack, Timestamp, TrackId, ViewMode,
};
use gpui::{
    App, Bounds, Context, Corners, Entity, EventEmitter, IntoElement, ParentElement, Pixels, Point,
    Render, RenderImage, Styled, Task, Window, black, canvas, div, fill, point, px, size,
};

/// A frame due sooner than this is waited for with animation frames (in
/// step with the display); later ones with a timer.
const ANIMATION_FRAME_WINDOW: Duration = Duration::from_millis(20);

/// Events a [`VideoPlayer`] emits; subscribe with `cx.subscribe(&player, ...)`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum VideoPlayerEvent {
    /// Playback reached the end of the file.
    Ended,
    /// Something went wrong but playback continues.
    Warning(String),
    /// The audio device failed; playback continues without sound.
    AudioLost(String),
    /// A decoder failed mid-stream and another backend took over.
    DecoderChanged {
        media: cadence::MediaType,
        from: &'static str,
        to: &'static str,
        reason: String,
    },
    /// Play/pause/ended state changed.
    StateChanged(PlayerState),
    /// The position crossed into a new second (for time labels), or a seek
    /// happened.
    PositionChanged(Duration),
    /// A new video frame is on screen (at most one per drawn frame); `pts`
    /// is its presentation time.
    FrameReady(Option<Duration>),
    /// The subtitles on screen changed (a cue started or ended, or another
    /// track was selected).
    SubtitlesChanged,
    /// Another audio track plays; the value is its `AudioTrack::id`.
    AudioTrackChanged(usize),
    /// The file stopped answering (see `cadence::PlayerConfig::io_timeout`)
    /// and playback ends; open it anew to go on.
    ReadTimedOut,
    /// [`VideoPlayer::load_subtitle_file`] added the file and shows it.
    SubtitleFileLoaded { path: PathBuf, track: TrackId },
    /// [`VideoPlayer::load_subtitle_file`] could not read or parse it.
    SubtitleFileFailed { path: PathBuf, error: String },
}

/// Which frame an image was made from, and at what size.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ImageKey {
    pts: Option<Timestamp>,
    shown: u64,
    size: (u32, u32),
    view: ViewMode,
}

impl ImageKey {
    /// Whether both images show the same frame, maybe seen differently.
    fn same_frame(&self, other: &Self) -> bool {
        (self.pts, self.shown) == (other.pts, other.shown)
    }
}

/// A gpui entity that plays a media file.
///
/// It is driven by the [`video_view`] element: each time the element is
/// painted it calls the player's `update`, converts the frame that is due
/// and draws it. It redraws only when needed: while playing, when the next
/// frame is due (`Player::next_wakeup`); otherwise when the decoder threads
/// wake it (a frame after a seek, an event, the end). A paused player costs
/// nothing. Control methods (`play`, `seek`, ...) notify the entity so views
/// that observe it re-render.
///
/// # Closing
///
/// Dropping the entity drops the player, on the UI thread: that takes
/// milliseconds (the decoder threads are joined), also while the disk does
/// not answer. To spare the UI thread even that, take the player out with
/// [`take_player`](Self::take_player) and drop it on a background thread:
///
/// ```ignore
/// if let Some(player) = video.update(cx, |v, _| v.take_player()) {
///     cx.background_executor().spawn(async move { drop(player) }).detach();
/// }
/// ```
///
/// Without its player the entity stays usable but empty: the view is
/// black, queries return what an empty player would (paused at zero, no
/// tracks), and controls do nothing.
pub struct VideoPlayer {
    /// `None` once taken.
    player: Option<Player>,
    converter: FrameConverter,
    image: Option<(ImageKey, Arc<RenderImage>)>,
    /// Images replaced since the last paint; the element removes them from
    /// the window's sprite atlas (which needs the window).
    retired: Vec<Arc<RenderImage>>,
    /// Subtitle pictures on screen, as gpui images.
    pictures: crate::subtitles::Pictures,
    /// How text subtitles are drawn.
    subtitle_style: SubtitleStyle,
    /// Whether the view draws subtitles; `false` when the app does.
    draw_subtitles: bool,
    /// Where the picture was last drawn, in window coordinates.
    picture_bounds: Option<Bounds<Pixels>>,
    /// Redraws when the next frame is due (dropping it cancels the timer).
    timer: Option<Task<()>>,
    /// Turns wake-ups from the decoder threads into redraws.
    _wake: Task<()>,
    /// Wakes it from this side.
    redraw: async_channel::Sender<()>,
    last_state: PlayerState,
    last_second: u64,
    last_error: Option<String>,
}

impl std::fmt::Debug for VideoPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoPlayer")
            .field("player", &self.player)
            .field("converter", &self.converter)
            .field("image", &self.image.as_ref().map(|(k, _)| *k))
            .finish_non_exhaustive()
    }
}

impl EventEmitter<VideoPlayerEvent> for VideoPlayer {}

impl VideoPlayer {
    /// Wraps an opened player (see `cadence::Player::open`). It starts
    /// paused, showing the first frame.
    pub fn new(player: Player, cx: &mut Context<Self>) -> Self {
        let converter = FrameConverter::new(&player);
        let last_state = player.state();
        // The waker runs on a decoder thread: it only signals a task on
        // gpui's foreground executor, which notifies the entity. A full
        // channel means a redraw is already on its way.
        let (tx, rx) = async_channel::bounded::<()>(1);
        let redraw = tx.clone();
        player.set_waker(Some(Arc::new(move || {
            let _ = tx.try_send(());
        })));
        let wake = cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            player: Some(player),
            converter,
            image: None,
            retired: Vec::new(),
            pictures: crate::subtitles::Pictures::default(),
            subtitle_style: SubtitleStyle::default(),
            draw_subtitles: true,
            picture_bounds: None,
            timer: None,
            _wake: wake,
            redraw,
            last_state,
            last_second: u64::MAX,
            last_error: None,
        }
    }

    /// The underlying player, for everything this wrapper does not expose;
    /// `None` once [taken](Self::take_player).
    pub fn player(&self) -> Option<&Player> {
        self.player.as_ref()
    }

    pub fn player_mut(&mut self) -> Option<&mut Player> {
        self.player.as_mut()
    }

    /// Takes the player out, for example to drop it on another thread (see
    /// "Closing" in the type's docs). It goes on as it was, so a playing
    /// one is still heard until it is paused or dropped. The view turns
    /// black; `None` if it was taken before.
    pub fn take_player(&mut self) -> Option<Player> {
        let player = self.player.take()?;
        player.set_waker(None);
        // The old picture leaves the sprite atlas at the next paint.
        self.retired.extend(self.image.take().map(|(_, i)| i));
        self.picture_bounds = None;
        self.timer = None;
        self.last_error = None;
        // Full means a redraw is on its way already.
        let _ = self.redraw.try_send(());
        Some(player)
    }

    /// [`take_player`](Self::take_player) for a `VideoPlayer` that is not
    /// (or no longer) in a gpui entity.
    pub fn into_player(mut self) -> Option<Player> {
        self.take_player()
    }

    pub fn state(&self) -> PlayerState {
        self.player
            .as_ref()
            .map_or(PlayerState::Paused, |p| p.state())
    }

    pub fn is_playing(&self) -> bool {
        self.state() == PlayerState::Playing
    }

    pub fn position(&self) -> Duration {
        self.player
            .as_ref()
            .map_or(Duration::ZERO, |p| p.position())
    }

    pub fn duration(&self) -> Option<Duration> {
        self.player.as_ref()?.duration()
    }

    pub fn volume(&self) -> f32 {
        self.player.as_ref().map_or(1.0, |p| p.volume())
    }

    /// The playback speed (1.0 is normal).
    pub fn speed(&self) -> f64 {
        self.player.as_ref().map_or(1.0, |p| p.speed())
    }

    /// Which backend decodes the video, with counters; its `Display` is a
    /// log line.
    pub fn video_decoder(&self) -> Option<cadence::DecoderInfo> {
        self.player.as_ref()?.video_decoder()
    }

    /// The last frame conversion error, if converting failed (the view
    /// then shows the previous frame).
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn play(&mut self, cx: &mut Context<Self>) -> Result<(), cadence::PlayerError> {
        self.control(cx, Ok(()), |p| p.play())
    }

    pub fn pause(&mut self, cx: &mut Context<Self>) -> Result<(), cadence::PlayerError> {
        self.control(cx, Ok(()), |p| p.pause())
    }

    pub fn toggle_pause(&mut self, cx: &mut Context<Self>) -> Result<(), cadence::PlayerError> {
        self.control(cx, Ok(()), |p| p.toggle_pause())
    }

    pub fn seek(&mut self, to: Duration, cx: &mut Context<Self>) {
        self.control(cx, (), |p| p.seek(to));
    }

    pub fn seek_by(&mut self, seconds: f64, cx: &mut Context<Self>) {
        self.control(cx, (), |p| p.seek_by(seconds));
    }

    pub fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.player {
            p.set_volume(volume);
            cx.notify();
        }
    }

    /// Plays faster or slower without changing the pitch, 0.25 to 4.0 (see
    /// `cadence::Player::set_speed`).
    pub fn set_speed(&mut self, speed: f64, cx: &mut Context<Self>) {
        // Redraws, so the next wake-up is scheduled for the new speed.
        self.control(cx, (), |p| p.set_speed(speed));
    }

    /// The subtitle tracks (see `cadence::Player::subtitle_tracks`).
    pub fn subtitle_tracks(&self) -> &[SubtitleTrack] {
        self.player.as_ref().map_or(&[], |p| p.subtitle_tracks())
    }

    /// The subtitle track shown, if any.
    pub fn subtitle_track(&self) -> Option<TrackId> {
        self.player.as_ref()?.subtitle_track()
    }

    /// Shows `track`'s subtitles, or none; `false` for an unknown track.
    pub fn select_subtitle_track(
        &mut self,
        track: Option<TrackId>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.control(cx, false, |p| p.select_subtitle_track(track))
    }

    /// Shows the next subtitle track, then none, then the first again.
    pub fn cycle_subtitle_track(&mut self, cx: &mut Context<Self>) -> Option<TrackId> {
        self.control(cx, None, |p| p.cycle_subtitle_track())
    }

    /// How much later than the file says subtitles are shown, in
    /// milliseconds; negative is earlier.
    pub fn subtitle_delay_ms(&self) -> i64 {
        self.player.as_ref().map_or(0, |p| p.subtitle_delay_ms())
    }

    /// Shows subtitles `delay_ms` later (or, negative, earlier) than the
    /// file says, on every track, also while paused (see
    /// `cadence::Player::set_subtitle_delay_ms`).
    pub fn set_subtitle_delay_ms(&mut self, delay_ms: i64, cx: &mut Context<Self>) {
        self.control(cx, (), |p| p.set_subtitle_delay_ms(delay_ms));
    }

    /// The audio tracks of the file (see `cadence::Player::audio_tracks`);
    /// `AudioTrack::label` makes a menu entry.
    pub fn audio_tracks(&self) -> &[AudioTrack] {
        self.player.as_ref().map_or(&[], |p| p.audio_tracks())
    }

    /// The id of the audio track playing, `None` without sound.
    pub fn audio_track(&self) -> Option<usize> {
        self.player.as_ref()?.audio_track()
    }

    /// Plays the audio track `id` from the current position, keeping play
    /// or pause (see `cadence::Player::select_audio_track`). Emits
    /// [`VideoPlayerEvent::AudioTrackChanged`] when it changed. Does not
    /// wait for the disk.
    pub fn select_audio_track(
        &mut self,
        id: usize,
        cx: &mut Context<Self>,
    ) -> Result<(), cadence::PlayerError> {
        let gone = Err(PipelineError::NoAudio.into());
        self.control(cx, gone, |p| p.select_audio_track(id))
    }

    /// Plays the next audio track that can be decoded, after the last the
    /// first again. Returns the track now playing.
    pub fn cycle_audio_track(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Option<usize>, cadence::PlayerError> {
        self.control(cx, Ok(None), |p| p.cycle_audio_track())
    }

    /// How text subtitles are drawn.
    pub fn subtitle_style(&self) -> &SubtitleStyle {
        &self.subtitle_style
    }

    /// Changes how text subtitles are drawn, from the next frame on.
    pub fn set_subtitle_style(&mut self, style: SubtitleStyle, cx: &mut Context<Self>) {
        if style != self.subtitle_style {
            self.subtitle_style = style;
            cx.notify();
        }
    }

    /// Whether [`video_view`] draws the subtitles (the default).
    pub fn draws_subtitles(&self) -> bool {
        self.draw_subtitles
    }

    /// With `false`, [`video_view`] draws no subtitles, text or bitmap,
    /// and the app draws them itself: the selected track still runs, its
    /// cues are in [`subtitles`](Self::subtitles), and
    /// [`VideoPlayerEvent::SubtitlesChanged`] says when they change.
    /// [`picture_bounds`](Self::picture_bounds) says where the picture is.
    pub fn set_draw_subtitles(&mut self, draw: bool, cx: &mut Context<Self>) {
        if draw != self.draw_subtitles {
            self.draw_subtitles = draw;
            cx.notify();
        }
    }

    /// The cues on screen now, lowest layer first (empty with no track
    /// selected). Text cues carry their spans, placement and size; bitmap
    /// cues their picture (`Cue::image`) and its rectangle on the picture.
    pub fn subtitles(&self) -> &[Cue] {
        self.player.as_ref().map_or(&[], |p| p.subtitles())
    }

    /// The rectangle the video picture occupied when [`video_view`] last
    /// drew it, in window coordinates (inside the letterbox bars); `None`
    /// before the first frame. Subtitle positions and sizes are fractions
    /// of this rectangle. It is one frame late after a resize.
    pub fn picture_bounds(&self) -> Option<Bounds<Pixels>> {
        self.picture_bounds
    }

    /// How the video's frames are laid out and what of them is shown (see
    /// [`set_view_mode`](Self::set_view_mode)).
    pub fn view_mode(&self) -> ViewMode {
        self.converter.view()
    }

    /// Shows a stereo (side-by-side or top-bottom) or VR video as an
    /// ordinary flat one: one eye's picture, and for VR what a camera
    /// inside it sees. The default mode shows the frames as they are. Also
    /// works while paused.
    ///
    /// A VR view fills the whole element. To look around, call
    /// [`drag_camera`](Self::drag_camera) from a mouse handler and
    /// [`zoom_camera`](Self::zoom_camera) from a scroll handler: which
    /// buttons and keys do so is the application's choice.
    pub fn set_view_mode(&mut self, view: ViewMode, cx: &mut Context<Self>) {
        let view = ViewMode {
            camera: view.camera.normalized(),
            ..view
        };
        if view != self.view_mode() {
            self.converter.set_view(view);
            cx.notify();
        }
    }

    /// Where the camera in a VR video looks.
    pub fn camera(&self) -> Camera {
        self.view_mode().camera
    }

    /// Points the camera of a VR view, keeping the rest of the mode.
    pub fn set_camera(&mut self, camera: Camera, cx: &mut Context<Self>) {
        let view = self.view_mode();
        self.set_view_mode(ViewMode { camera, ..view }, cx);
    }

    /// Turns the camera of a VR view as if the scene was dragged by
    /// `delta`, the way the pointer moved since the last call: the scene
    /// follows the pointer. Does nothing in a flat view.
    pub fn drag_camera(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(bounds) = self.picture_bounds
            && self.view_mode().is_projected()
        {
            let camera = self.camera().dragged(
                f32::from(delta.x),
                f32::from(delta.y),
                f32::from(bounds.size.width),
            );
            self.set_camera(camera, cx);
        }
    }

    /// Zooms a VR view: multiplies the field of view by `factor`, so a
    /// factor below 1 zooms in. Does nothing in a flat view.
    pub fn zoom_camera(&mut self, factor: f32, cx: &mut Context<Self>) {
        if self.view_mode().is_projected() {
            self.set_camera(self.camera().zoomed(factor), cx);
        }
    }

    /// Loads a subtitle file as a new track and shows it. Reads the file on
    /// this thread and so blocks for as long as the disk takes: prefer
    /// [`load_subtitle_file`](Self::load_subtitle_file).
    pub fn add_subtitle_file(
        &mut self,
        path: impl AsRef<Path>,
        cx: &mut Context<Self>,
    ) -> Result<TrackId, cadence::PlayerError> {
        // Without a player there is nothing playing to add it to.
        let gone = Err(PipelineError::NothingToPlay("the player was taken".into()).into());
        self.control(cx, gone, |p| p.add_subtitle_file(path))
    }

    /// Loads a subtitle file on a thread of its own and then shows it.
    /// Emits [`VideoPlayerEvent::SubtitleFileLoaded`] or
    /// [`VideoPlayerEvent::SubtitleFileFailed`] when that is done (neither
    /// without a player).
    pub fn load_subtitle_file(&mut self, path: impl Into<PathBuf>) {
        if let Some(p) = &mut self.player {
            p.load_subtitle_file(path);
        }
    }

    /// Runs a control call, then reports and redraws; `gone` is the result
    /// once the player was taken.
    fn control<T>(
        &mut self,
        cx: &mut Context<Self>,
        gone: T,
        call: impl FnOnce(&mut Player) -> T,
    ) -> T {
        let Some(player) = &mut self.player else {
            return gone;
        };
        let result = call(player);
        self.changed(cx);
        result
    }

    /// After any control call: report state and position and redraw.
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.last_second = u64::MAX;
        self.report(cx);
        cx.notify();
    }

    /// Emits state and position changes, and the player's own events.
    fn report(&mut self, cx: &mut Context<Self>) {
        while let Some(event) = self.player.as_mut().and_then(|p| p.poll_event()) {
            cx.emit(match event {
                PlayerEvent::Ended => VideoPlayerEvent::Ended,
                PlayerEvent::Warning(w) => VideoPlayerEvent::Warning(w),
                PlayerEvent::AudioLost(e) => VideoPlayerEvent::AudioLost(e),
                PlayerEvent::FrameReady { pts } => VideoPlayerEvent::FrameReady(pts),
                PlayerEvent::SubtitlesChanged => VideoPlayerEvent::SubtitlesChanged,
                PlayerEvent::AudioTrackChanged(id) => VideoPlayerEvent::AudioTrackChanged(id),
                PlayerEvent::ReadTimedOut => VideoPlayerEvent::ReadTimedOut,
                PlayerEvent::SubtitleFileLoaded { path, track } => {
                    VideoPlayerEvent::SubtitleFileLoaded { path, track }
                }
                PlayerEvent::SubtitleFileFailed { path, error } => {
                    VideoPlayerEvent::SubtitleFileFailed { path, error }
                }
                PlayerEvent::DecoderChanged {
                    media,
                    from,
                    to,
                    reason,
                } => VideoPlayerEvent::DecoderChanged {
                    media,
                    from,
                    to,
                    reason,
                },
                other => VideoPlayerEvent::Warning(format!("{other:?}")),
            });
        }
        let state = self.state();
        if state != self.last_state {
            self.last_state = state;
            cx.emit(VideoPlayerEvent::StateChanged(state));
            cx.notify();
        }
        let Some(position) = self.player.as_ref().map(|p| p.position()) else {
            return;
        };
        if position.as_secs() != self.last_second {
            self.last_second = position.as_secs();
            cx.emit(VideoPlayerEvent::PositionChanged(position));
            cx.notify();
        }
    }

    /// Advances the player and returns the image to draw in a box of
    /// `max` device pixels, plus whether the view should keep redrawing.
    fn tick(&mut self, max: (u32, u32), cx: &mut Context<Self>) -> Tick {
        if let Some(player) = &mut self.player {
            player.update();
        }
        self.report(cx);
        if let Some(player) = &self.player
            && let Some(frame) = player.current_frame()
        {
            let aspect = player.display_aspect();
            let rotation = player.video_rotation();
            if let Some(out) = self.converter.view_size(frame, aspect, rotation, max) {
                let key = ImageKey {
                    pts: frame.pts_timestamp(),
                    shown: player.stats().frames_shown,
                    size: out,
                    view: self.converter.view(),
                };
                let old = self.image.as_ref().map(|(k, _)| *k);
                if old != Some(key) {
                    let converted = if old.is_some_and(|o| o.same_frame(&key)) {
                        self.converter.convert_again(frame, aspect, rotation, max)
                    } else {
                        self.converter.convert(frame, aspect, rotation, max)
                    };
                    match converted {
                        Ok(bgra) => {
                            self.last_error = None;
                            if let Some(image) = to_render_image(bgra)
                                && let Some((_, old)) = self.image.replace((key, image))
                            {
                                self.retired.push(old);
                            }
                        }
                        Err(e) => self.last_error = Some(e.to_string()),
                    }
                }
            }
        }
        // Schedule the next redraw: animation frames when a frame is due
        // within a display refresh or two, a timer when it is further off,
        // nothing while paused (the waker covers that).
        self.timer = None;
        let keep_drawing = match self.player.as_ref().and_then(|p| p.next_wakeup()) {
            Some(wait) if wait <= ANIMATION_FRAME_WINDOW => true,
            Some(wait) => {
                self.timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |_, cx| cx.notify());
                }));
                false
            }
            None => false,
        };
        let cues = if self.draw_subtitles {
            self.subtitles().to_vec()
        } else {
            Vec::new()
        };
        // Without cues this also releases the pictures on screen.
        let pictures = self.pictures.update(&cues, &mut self.retired);
        Tick {
            image: self.image.as_ref().map(|(_, i)| i.clone()),
            cues,
            pictures,
            style: self.subtitle_style.clone(),
            keep_drawing,
            retired: Vec::new(),
        }
    }

    fn take_retired(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.retired)
    }
}

/// What one paint of [`video_view`] draws.
struct Tick {
    image: Option<Arc<RenderImage>>,
    cues: Vec<Cue>,
    pictures: Vec<Placed>,
    style: SubtitleStyle,
    keep_drawing: bool,
    /// Images to drop from the sprite atlas.
    retired: Vec<Arc<RenderImage>>,
}

impl Render for VideoPlayer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(video_view(cx.entity()).size_full())
    }
}

/// Wraps BGRA pixels in a gpui image (gpui's image buffers are BGRA even
/// though the container type is called `RgbaImage`).
fn to_render_image(frame: cadence::BgraFrame) -> Option<Arc<RenderImage>> {
    let buffer = image::RgbaImage::from_raw(frame.width, frame.height, frame.data)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// The largest rectangle with `aspect` (width / height) centred in `bounds`.
pub fn fit_in(bounds: Bounds<Pixels>, aspect: f32) -> Bounds<Pixels> {
    let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    if !(aspect.is_finite() && aspect > 0.0) || bw <= 0.0 || bh <= 0.0 {
        return bounds;
    }
    let (w, h) = if bw / bh > aspect {
        (bh * aspect, bh)
    } else {
        (bw, bw / aspect)
    };
    Bounds::new(
        point(
            bounds.origin.x + px((bw - w) / 2.0),
            bounds.origin.y + px((bh - h) / 2.0),
        ),
        size(px(w), px(h)),
    )
}

/// An element that draws `player`'s video, letterboxed on black, filling
/// the space the layout gives it. Give it a size (`.size_full()`, `.w()`,
/// `.h()`, ...) as you would a `div`.
pub fn video_view(player: Entity<VideoPlayer>) -> impl IntoElement + Styled {
    let painted = player.clone();
    canvas(
        move |bounds, window, cx: &mut App| {
            let scale = window.scale_factor();
            let device = |v: Pixels| (f32::from(v) * scale).round().max(0.0) as u32;
            let max = (device(bounds.size.width), device(bounds.size.height));
            player.update(cx, |p, cx| {
                let mut tick = p.tick(max, cx);
                tick.retired = p.take_retired();
                tick
            })
        },
        move |bounds, tick, window, cx| {
            let Tick {
                image,
                cues,
                pictures,
                style,
                keep_drawing,
                retired,
            } = tick;
            for old in retired {
                // Frees an old frame's or subtitle picture's space in the
                // sprite atlas.
                let _ = window.drop_image(old);
            }
            window.paint_quad(fill(bounds, black()));
            if let Some(image) = image {
                // The image already has the display aspect (anamorphic
                // video was stretched when it was converted).
                let rect = fit_in(bounds, aspect_of(&image).unwrap_or(1.0));
                let _ = window.paint_image(rect, rect, Corners::default(), image, 0, false);
                crate::subtitles::paint_pictures(rect, &pictures, window);
                crate::subtitles::paint(rect, &cues, &style, window, cx);
                painted.update(cx, |p, _| p.picture_bounds = Some(rect));
            }
            if keep_drawing {
                window.request_animation_frame();
            }
        },
    )
}

fn aspect_of(image: &RenderImage) -> Option<f32> {
    let s = image.size(0);
    let (w, h) = (s.width.0, s.height.0);
    (w > 0 && h > 0).then(|| w as f32 / h as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    fn close(a: Bounds<Pixels>, e: Bounds<Pixels>) -> bool {
        let v = |r: Bounds<Pixels>| {
            [r.origin.x, r.origin.y, r.size.width, r.size.height].map(f32::from)
        };
        v(a).iter().zip(v(e)).all(|(x, y)| (x - y).abs() < 1e-3)
    }

    #[test]
    fn fit_in_letterboxes_and_pillarboxes() {
        // 16:9 in a square at (10, 20): bars top and bottom.
        let r = fit_in(b(10.0, 20.0, 160.0, 160.0), 16.0 / 9.0);
        assert!(close(r, b(10.0, 55.0, 160.0, 90.0)), "{r:?}");
        // 4:3 in 16:9: bars left and right.
        let r = fit_in(b(0.0, 0.0, 160.0, 90.0), 4.0 / 3.0);
        assert!(close(r, b(20.0, 0.0, 120.0, 90.0)), "{r:?}");
        // Degenerate aspect: unchanged.
        let r = fit_in(b(0.0, 0.0, 10.0, 10.0), 0.0);
        assert!(close(r, b(0.0, 0.0, 10.0, 10.0)), "{r:?}");
    }

    #[test]
    fn bgra_frames_become_render_images() {
        let frame = cadence::BgraFrame {
            width: 2,
            height: 1,
            data: vec![1, 2, 3, 255, 4, 5, 6, 255],
            pts: None,
        };
        let image = to_render_image(frame);
        assert!(
            image
                .as_ref()
                .is_some_and(|i| i.as_bytes(0) == Some(&[1, 2, 3, 255, 4, 5, 6, 255][..]))
        );
        assert!(image.as_ref().is_some_and(|i| aspect_of(i) == Some(2.0)));
        // Wrong buffer length is rejected, not a panic.
        let bad = cadence::BgraFrame {
            width: 4,
            height: 4,
            data: vec![0; 3],
            pts: None,
        };
        assert!(to_render_image(bad).is_none());
    }
}
