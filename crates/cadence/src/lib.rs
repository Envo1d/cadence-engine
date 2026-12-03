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
pub use engine_video::{FrameData, GpuSurface, PixelFormat, Plane, VideoFrame};
pub use video_renderer::{ColorMatrix, Rect, RenderError, fit_rect};

/// Windows: the D3D11 device, decoded-texture type, renderer, and the
/// `windows` crate version they use.
#[cfg(windows)]
pub mod windows {
    pub use platform_windows::windows as api;
    pub use platform_windows::{D3D11Surface, GpuContext};
    pub use video_renderer::d3d11::{OffscreenTarget, VideoRenderer, WindowSurface};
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
