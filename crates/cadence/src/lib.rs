//! `cadence`: the one crate an application depends on.
//!
//! It wires the engine together the way a player application wants it:
//! the built-in decoders plus this platform's hardware decoders, a shared
//! GPU device so decoded frames stay on the GPU (Windows: D3D11 textures),
//! the default audio device, and A/V sync. The engine's crates stay
//! separate underneath; this crate only re-exports and assembles them.
//!
//! ```no_run
//! let mut player = cadence::Player::open("movie.mp4")?;
//! player.play()?;
//! // In the UI's frame callback:
//! if player.update() {
//!     if let Some(frame) = player.current_frame() {
//!         // On Windows with a hardware decoder this is a D3D11 texture
//!         // slice: see `cadence::d3d11_texture`.
//!         let _ = frame;
//!     }
//! }
//! # Ok::<(), cadence::PlayerError>(())
//! ```
//!
//! [`Player`] dereferences to [`engine_player::Player`], so the whole player
//! API (`play`, `pause`, `seek`, `position`, `current_frame`, ...) is
//! available on it.

pub use engine_codec::{BackendKind, HardwarePolicy, Registry};
pub use engine_core::{Rational, Rotation, Timestamp};
pub use engine_media::{CodecId, MediaType, StreamInfo};
pub use engine_player::{
    AudioMode, AudioTrack, Cue, CustomSource, DecoderInfo, HAlign, MediaSource, Picture,
    PictureKind, PipelineError, Placement, PlayerConfig, PlayerError, PlayerEvent, PlayerState,
    PlayerStats, Rgba, SeekMode, Source, Span, SpanStyle, SubtitleImage, SubtitleSource,
    SubtitleTrack, TagKey, Tags, Text, TrackId, VAlign, Waker, release_audio_device,
};
pub use engine_video::{
    Camera, ChromaSubsampling, ColorMatrix, Eye, FrameData, GpuSurface, PixelFormat, Plane,
    Projection, StereoLayout, VideoFrame, ViewMode,
};
pub use video_renderer::{Rect, RenderError, fit_rect, output_size};

/// FFmpeg, when the user has it installed (`ffmpeg` feature, on by
/// default).
///
/// The application does not ship FFmpeg: the H.264/HEVC decoder loads
/// the user's FFmpeg shared libraries when the first video opens, and
/// without them (or with an unsupported major version) the platform's
/// decoders are used. [`ffmpeg::load`] tells up front whether FFmpeg is
/// there; [`ffmpeg::load_from`] uses a folder of the application's
/// choosing. See ADR 0026.
#[cfg(feature = "ffmpeg")]
pub mod ffmpeg {
    pub use codec_ffmpeg::{FfmpegInfo, LoadError, load, load_from};
}

/// Windows: the D3D11 device, decoded-texture type, renderer, and the
/// `windows` crate version they use.
#[cfg(windows)]
pub mod windows {
    pub use platform_windows::windows as api;
    pub use platform_windows::{D3D11Surface, GpuContext};
    pub use video_renderer::d3d11::{
        FrameConverter as GpuFrameConverter, HdrOutput, OffscreenTarget, VideoRenderer,
        WindowSurface,
    };
}

/// Pays the one-time costs of the first open ahead of it: Media Foundation,
/// the shared GPU device (when `config` allows hardware decoding) and the
/// audio device stream that `config` selects, left idle for the first
/// player with the same audio settings.
///
/// It blocks for tens of milliseconds, so call it on a background thread,
/// for example at application start. The platform part runs on a thread of
/// its own, in parallel with the audio device, and leaves the caller's COM
/// apartment alone. Nothing breaks if it is skipped or fails: opening a
/// file does the same work itself. An error means only that the audio
/// device could not be opened. The idle stream is kept until
/// [`release_audio_device`] or until a player with other audio settings
/// opens.
pub fn prewarm(config: &PlayerConfig) -> Result<(), PlayerError> {
    std::thread::scope(|scope| {
        #[cfg(windows)]
        let platform = std::thread::Builder::new()
            .name("cadence-prewarm".into())
            .spawn_scoped(scope, || prewarm_platform(config));
        #[cfg(not(windows))]
        let _ = scope;
        let audio = engine_player::prewarm_audio(config);
        #[cfg(windows)]
        match platform {
            // A panic there only means that part is not warm.
            Ok(thread) => drop(thread.join()),
            // No thread to spare: do it here, after the audio device.
            Err(_) => prewarm_platform(config),
        }
        audio
    })
}

/// Media Foundation, and the GPU device hardware decoders use (with or
/// without GPU frames). Failures are ignored: they show up again, with
/// their context, when a file opens.
#[cfg(windows)]
fn prewarm_platform(config: &PlayerConfig) {
    let _ = platform_windows::prewarm();
    if config.hardware != HardwarePolicy::Disable {
        let _ = platform_windows::GpuContext::shared();
    }
}

/// A media player with platform decoders and GPU frames set up.
#[derive(Debug)]
pub struct Player {
    inner: engine_player::Player,
    #[cfg(windows)]
    gpu: Option<platform_windows::GpuContext>,
}

impl Player {
    /// Opens a source (a path converts into one) with
    /// [`PlayerConfig::default`]. Starts paused; the first frame becomes
    /// available after a few [`update`] calls.
    ///
    /// [`update`]: engine_player::Player::update
    pub fn open(source: impl Into<Source>) -> Result<Self, PlayerError> {
        Self::open_with(source, PlayerConfig::default())
    }

    /// Opens a source with an explicit configuration: hardware policy,
    /// decoder threads, GPU frames, audio device, queue sizes.
    ///
    /// Waits for the disk to read the file's headers;
    /// [`PlayerConfig::io_timeout`] limits that, and then this fails with
    /// [`PlayerError::TimedOut`].
    ///
    /// With [`PlayerConfig::gpu_frames`] on (the default) and hardware
    /// decoding allowed, hardware decoders share one GPU device and frames
    /// stay on it. When it is off, or no GPU device can be created, frames
    /// arrive in system memory.
    ///
    /// The GPU device is the process-wide one (`GpuContext::shared` on
    /// Windows), created on the first open of a file with video and
    /// reused by every later open; the audio device is opened only for a
    /// file with sound, while the decoders open.
    pub fn open_with(source: impl Into<Source>, config: PlayerConfig) -> Result<Self, PlayerError> {
        let probe = engine_player::Probe::open_with(&source.into(), config.io_options())?;
        #[cfg(windows)]
        let want_gpu = config.gpu_frames
            && config.hardware != HardwarePolicy::Disable
            && probe.video_stream().is_some();
        #[cfg(windows)]
        let mut gpu = None;
        // Runs while the audio device opens on another thread, so creating
        // the GPU device (tens of milliseconds the first time) overlaps it.
        let registry = || {
            let mut registry = Registry::with_builtin();
            // Pure-Rust software decoders rank before the platform's
            // software decoders; hardware decoders are still tried first.
            codec_av1::register(&mut registry);
            codec_vp9::register(&mut registry);
            codec_vp8::register(&mut registry);
            codec_prores::register(&mut registry);
            // Optional FFmpeg: before the platform, so it outranks Media
            // Foundation's software decoder; hardware still comes first.
            #[cfg(feature = "ffmpeg")]
            codec_ffmpeg::register(&mut registry);
            #[cfg(windows)]
            {
                gpu = want_gpu
                    .then(|| platform_windows::GpuContext::shared().ok())
                    .flatten();
                match &gpu {
                    Some(gpu) => platform_windows::register_with_gpu(&mut registry, gpu),
                    None => platform_windows::register(&mut registry),
                }
            }
            #[cfg(not(windows))]
            platform_windows::register(&mut registry);
            // After the platform: Media Foundation keeps the H.264 it
            // decodes (mature, and hardware where available); oxideav-h264
            // takes what it refuses (High 10, 4:2:2, 4:4:4), and everything
            // elsewhere.
            codec_h264::register(&mut registry);
            registry
        };
        let inner = engine_player::Player::open_probed(probe, config, registry)?;
        Ok(Self {
            inner,
            #[cfg(windows)]
            gpu,
        })
    }

    /// The D3D11 device decoded textures live on; create renderers and
    /// shared textures on it. `None` when frames are in system memory.
    #[cfg(windows)]
    pub fn gpu(&self) -> Option<&platform_windows::GpuContext> {
        self.gpu.as_ref()
    }

    pub fn into_inner(self) -> engine_player::Player {
        self.inner
    }
}

impl std::ops::Deref for Player {
    type Target = engine_player::Player;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl std::ops::DerefMut for Player {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// The D3D11 texture and array slice of a GPU frame, or `None` for a
/// frame in system memory.
#[cfg(windows)]
pub fn d3d11_texture(
    frame: &VideoFrame,
) -> Option<(
    &platform_windows::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    u32,
)> {
    let surface = frame
        .gpu_surface()?
        .as_any()
        .downcast_ref::<platform_windows::D3D11Surface>()?;
    Some((surface.texture(), surface.subresource()))
}

/// A frame converted to BGRA pixels in system memory.
#[derive(Clone, PartialEq, Eq)]
pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    /// `height` rows of `width * 4` bytes: B, G, R, A. Alpha is 255 unless
    /// the video carries straight (not premultiplied) alpha, such as
    /// ProRes 4444.
    pub data: Vec<u8>,
    /// Presentation time of the source frame.
    pub pts: Option<Timestamp>,
}

impl std::fmt::Debug for BgraFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BgraFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pts", &self.pts)
            .finish_non_exhaustive()
    }
}

/// Turns decoded frames into BGRA images sized for display, for hosts that
/// draw images rather than GPU textures (e.g. gpui).
///
/// On Windows the GPU video processor scales and converts (fast, filtered);
/// elsewhere, or if the GPU path fails, a CPU converter is used.
#[derive(Debug)]
pub struct FrameConverter {
    #[cfg(windows)]
    gpu: Option<video_renderer::d3d11::FrameConverter>,
    view: ViewMode,
}

impl FrameConverter {
    /// A converter on `player`'s GPU device when it has one (so GPU frames
    /// convert without a copy), otherwise on a new device if possible.
    pub fn new(player: &Player) -> Self {
        #[cfg(windows)]
        {
            let gpu = player
                .gpu()
                .cloned()
                .or_else(|| platform_windows::GpuContext::shared().ok())
                .and_then(|g| video_renderer::d3d11::FrameConverter::new(&g).ok());
            Self {
                gpu,
                view: ViewMode::default(),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = player;
            Self {
                view: ViewMode::default(),
            }
        }
    }

    /// A converter that always uses the CPU path.
    pub fn cpu_only() -> Self {
        Self {
            #[cfg(windows)]
            gpu: None,
            view: ViewMode::default(),
        }
    }

    /// What to show of the frames: the default shows them as they are,
    /// others show one eye of a stereo (side-by-side or top-bottom) video
    /// or what a camera sees inside a VR video. The picture is then opaque
    /// even if the video has alpha.
    pub fn set_view(&mut self, view: ViewMode) {
        self.view = view;
    }

    pub fn view(&self) -> ViewMode {
        self.view
    }

    /// The size [`convert`](Self::convert) produces with the current
    /// [view](Self::set_view): `max` itself for a VR view, which has no
    /// shape of its own, otherwise [`output_size`](Self::output_size) of
    /// the shown part.
    pub fn view_size(
        &self,
        frame: &VideoFrame,
        aspect: Option<f64>,
        rotation: Rotation,
        max: (u32, u32),
    ) -> Option<(u32, u32)> {
        let whole = rotation.apply((frame.width, frame.height));
        if whole.0 == 0 || whole.1 == 0 {
            return None;
        }
        if self.view.is_projected() {
            return (max.0 > 0 && max.1 > 0).then_some(max);
        }
        let aspect = aspect.unwrap_or(f64::from(whole.0) / f64::from(whole.1));
        let (_, _, w, h) = self.view.eye_rect(whole);
        output_size(self.view.eye_aspect(aspect), (w, h), max)
    }

    pub fn uses_gpu(&self) -> bool {
        #[cfg(windows)]
        return self.gpu.is_some();
        #[cfg(not(windows))]
        false
    }

    /// The size [`convert`](Self::convert) produces without a
    /// [view](Self::view_size) for `frame` turned by
    /// `rotation` and shown with `aspect` (width / height as shown; `None` =
    /// square pixels) in a box of `max` device pixels. Pass the player's
    /// [`display_aspect`](Player::display_aspect) and
    /// [`video_rotation`](Player::video_rotation).
    pub fn output_size(
        frame: &VideoFrame,
        aspect: Option<f64>,
        rotation: Rotation,
        max: (u32, u32),
    ) -> Option<(u32, u32)> {
        let native = rotation.apply((frame.width, frame.height));
        let aspect = aspect.unwrap_or(f64::from(native.0) / f64::from(native.1.max(1)));
        output_size(aspect, native, max)
    }

    /// Converts `frame`, turned upright by `rotation`, to the largest size
    /// with the display aspect that fits in `max` device pixels, never
    /// above the native size. See [`output_size`](Self::output_size), and
    /// [`view_size`](Self::view_size) once a [view](Self::set_view) is set.
    pub fn convert(
        &mut self,
        frame: &VideoFrame,
        aspect: Option<f64>,
        rotation: Rotation,
        max: (u32, u32),
    ) -> Result<BgraFrame, RenderError> {
        self.convert_inner(frame, aspect, rotation, max, false)
    }

    /// Like [`convert`](Self::convert), for the frame the previous call
    /// converted, unchanged, when only the view or the size differ. Cheaper
    /// on the GPU: looking around in a paused VR video neither uploads nor
    /// converts the frame again. The caller must know that the frame is the
    /// same (e.g. from the player's `frames_shown`).
    pub fn convert_again(
        &mut self,
        frame: &VideoFrame,
        aspect: Option<f64>,
        rotation: Rotation,
        max: (u32, u32),
    ) -> Result<BgraFrame, RenderError> {
        self.convert_inner(frame, aspect, rotation, max, true)
    }

    fn convert_inner(
        &mut self,
        frame: &VideoFrame,
        aspect: Option<f64>,
        rotation: Rotation,
        max: (u32, u32),
        again: bool,
    ) -> Result<BgraFrame, RenderError> {
        let (width, height) = self
            .view_size(frame, aspect, rotation, max)
            .ok_or_else(|| RenderError::Frame("empty frame or output size".into()))?;
        let data = self.convert_exact(frame, rotation, (width, height), again)?;
        Ok(BgraFrame {
            width,
            height,
            data,
            pts: frame.pts_timestamp(),
        })
    }

    /// `width` x `height` is the size as shown, after the rotation.
    fn convert_exact(
        &mut self,
        frame: &VideoFrame,
        rotation: Rotation,
        (width, height): (u32, u32),
        again: bool,
    ) -> Result<Vec<u8>, RenderError> {
        #[cfg(not(windows))]
        let _ = again;
        #[cfg(windows)]
        if let Some(gpu) = &mut self.gpu {
            gpu.set_view(self.view);
            let converted = if again {
                gpu.convert_again(frame, rotation, width, height)
            } else {
                gpu.convert(frame, rotation, width, height)
            };
            match converted {
                Ok(data) if !self.view.is_plain() => return Ok(data),
                // The video processor drops alpha; it comes from the
                // frame's alpha plane, sampled like the CPU path does.
                Ok(mut data) => {
                    engine_video::fill_alpha(frame, rotation, &mut data, width, height)
                        .map_err(RenderError::Frame)?;
                    return Ok(data);
                }
                // Fall back to the CPU for good; a device that failed once
                // (e.g. removed) will keep failing.
                Err(_) => self.gpu = None,
            }
        }
        let cpu;
        let frame = if frame.is_gpu() {
            cpu = frame.to_cpu().map_err(RenderError::Frame)?;
            &cpu
        } else {
            frame
        };
        convert_on_cpu(frame, rotation, &self.view, (width, height)).map_err(RenderError::Frame)
    }
}

/// What `view` shows of a frame in system memory, as `size` pixels of BGRA.
fn convert_on_cpu(
    frame: &VideoFrame,
    rotation: Rotation,
    view: &ViewMode,
    size: (u32, u32),
) -> Result<Vec<u8>, String> {
    let whole = rotation.apply((frame.width, frame.height));
    let (_, _, eye_w, eye_h) = view.eye_rect(whole);
    let rays = view.rays(size.0 as f32 / size.1.max(1) as f32);
    // The size to convert the shown eye's picture at, and from it that of
    // the whole one.
    let (w, h) = match &rays {
        Some(r) => r.picture_size(size.0, (eye_w, eye_h)),
        None => size,
    };
    let whole = (
        w * if eye_w < whole.0 { 2 } else { 1 },
        h * if eye_h < whole.1 { 2 } else { 1 },
    );
    // Scale in the frame's own orientation, then turn.
    let (stored_w, stored_h) = rotation.apply(whole);
    let scaled = engine_video::to_bgra(frame, stored_w, stored_h)?;
    let upright = engine_video::rotate_bgra(scaled, stored_w, stored_h, rotation)?;
    if view.is_plain() {
        return Ok(upright);
    }
    let mut eye = engine_video::view::crop_eye(view, upright, whole)?;
    match rays {
        Some(r) => engine_video::view::project_bgra(&r, &eye, (w, h), size),
        None => {
            for pixel in eye.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
            Ok(eye)
        }
    }
}
