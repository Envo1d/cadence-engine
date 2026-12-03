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

use std::path::Path;
use std::time::Duration;

pub use engine_codec::{HardwarePolicy, Registry};
pub use engine_core::{Rational, Timestamp};
pub use engine_media::{CodecId, MediaType, StreamInfo};
pub use engine_player::{
    AudioMode, PlayerConfig, PlayerError, PlayerEvent, PlayerState, PlayerStats, StreamDecoder,
};
pub use engine_video::{ColorMatrix, FrameData, GpuSurface, PixelFormat, Plane, VideoFrame};
pub use video_renderer::{Rect, RenderError, fit_rect, output_size};

/// Windows: the D3D11 device, decoded-texture type, renderer, and the
/// `windows` crate version they use.
#[cfg(windows)]
pub mod windows {
    pub use platform_windows::windows as api;
    pub use platform_windows::{D3D11Surface, GpuContext};
    pub use video_renderer::d3d11::{
        FrameConverter as GpuFrameConverter, OffscreenTarget, VideoRenderer, WindowSurface,
    };
}

/// How to open a file. `Options::default()` is what most players want.
#[derive(Clone, Debug)]
pub struct Options {
    pub audio: AudioMode,
    pub hardware: HardwarePolicy,
    /// Keep hardware-decoded frames on the GPU (zero-copy). When off, or
    /// when no GPU device can be created, frames arrive in system memory.
    pub gpu_frames: bool,
    pub audio_buffer: Duration,
    pub frame_queue: usize,
    pub frame_tolerance: Duration,
}

impl Default for Options {
    fn default() -> Self {
        let base = PlayerConfig::default();
        Self {
            audio: base.audio,
            hardware: base.hardware,
            gpu_frames: true,
            audio_buffer: base.audio_buffer,
            frame_queue: base.frame_queue,
            frame_tolerance: base.frame_tolerance,
        }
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
    /// Opens a local file with [`Options::default`]. Starts paused; the
    /// first frame becomes available after a few [`update`] calls.
    ///
    /// [`update`]: engine_player::Player::update
    pub fn open(path: impl AsRef<Path>) -> Result<Self, PlayerError> {
        Self::open_with(path, Options::default())
    }

    pub fn open_with(path: impl AsRef<Path>, options: Options) -> Result<Self, PlayerError> {
        let mut registry = Registry::with_builtin();
        #[cfg(windows)]
        let gpu = if options.gpu_frames && options.hardware != HardwarePolicy::Disable {
            platform_windows::GpuContext::new().ok()
        } else {
            None
        };
        #[cfg(windows)]
        match &gpu {
            Some(gpu) => platform_windows::register_with_gpu(&mut registry, gpu),
            None => platform_windows::register(&mut registry),
        }
        #[cfg(not(windows))]
        platform_windows::register(&mut registry);

        let config = PlayerConfig {
            registry,
            hardware: options.hardware,
            audio: options.audio,
            audio_buffer: options.audio_buffer,
            frame_queue: options.frame_queue,
            frame_tolerance: options.frame_tolerance,
        };
        Ok(Self {
            inner: engine_player::Player::open(path, config)?,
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
    /// `height` rows of `width * 4` bytes: B, G, R, A (alpha 255).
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
                .or_else(|| platform_windows::GpuContext::new().ok())
                .and_then(|g| video_renderer::d3d11::FrameConverter::new(&g).ok());
            Self { gpu }
        }
        #[cfg(not(windows))]
        {
            let _ = player;
            Self {}
        }
    }

    /// A converter that always uses the CPU path.
    pub fn cpu_only() -> Self {
        Self {
            #[cfg(windows)]
            gpu: None,
        }
    }

    pub fn uses_gpu(&self) -> bool {
        #[cfg(windows)]
        return self.gpu.is_some();
        #[cfg(not(windows))]
        false
    }

    /// The size [`convert`](Self::convert) produces for `frame` shown with
    /// `aspect` (width / height; `None` = square pixels) in a box of
    /// `max` device pixels.
    pub fn output_size(
        frame: &VideoFrame,
        aspect: Option<f64>,
        max: (u32, u32),
    ) -> Option<(u32, u32)> {
        let aspect = aspect.unwrap_or(f64::from(frame.width) / f64::from(frame.height.max(1)));
        output_size(aspect, (frame.width, frame.height), max)
    }

    /// Converts `frame` to the largest size with the display aspect that
    /// fits in `max` device pixels, never above the native size.
    pub fn convert(
        &mut self,
        frame: &VideoFrame,
        aspect: Option<f64>,
        max: (u32, u32),
    ) -> Result<BgraFrame, RenderError> {
        let (width, height) = Self::output_size(frame, aspect, max)
            .ok_or_else(|| RenderError::Frame("empty frame or output size".into()))?;
        let data = self.convert_exact(frame, width, height)?;
        Ok(BgraFrame {
            width,
            height,
            data,
            pts: frame.pts_timestamp(),
        })
    }

    fn convert_exact(
        &mut self,
        frame: &VideoFrame,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, RenderError> {
        #[cfg(windows)]
        if let Some(gpu) = &mut self.gpu {
            match gpu.convert(frame, width, height) {
                Ok(data) => return Ok(data),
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
        engine_video::to_bgra(frame, width, height).map_err(RenderError::Frame)
    }
}
