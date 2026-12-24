//! Video playback for [gpui](https://gpui.rs) applications.
//!
//! * [`VideoPlayer`] is a gpui entity that owns a `cadence::Player`, turns
//!   its frames into images and emits [`VideoPlayerEvent`]s.
//! * [`video_view`] is an element that draws a player's video, scaled to
//!   fit (letterboxed) in whatever box the layout gives it. Style it like a
//!   `div`: `video_view(player.clone()).size_full()`.
//!
//! ```ignore
//! let player = cadence::Player::open("movie.mp4")?;
//! let video = cx.new(|cx| cadence_gpui::VideoPlayer::new(player, cx));
//! video.update(cx, |v, cx| v.play(cx))?;
//! // in a render function:
//! div().size_full().child(cadence_gpui::video_view(video.clone()).size_full())
//! ```
//!
//! # How frames reach the screen
//!
//! gpui draws images (`RenderImage`, BGRA in system memory) through its
//! sprite atlas. Whenever it is drawn the element asks the player for the
//! frame due now, sized to the element's on-screen pixel size (never above
//! the video's native size). `cadence::FrameConverter` scales and converts
//! it on the GPU (Windows: D3D11 video processor) and reads it back, so a
//! 4K video in a 960x540 view only moves 960x540 pixels to the CPU. The
//! previous image is released from the atlas when a new one replaces it.
//!
//! The view redraws only when needed. The player wakes it when a new frame
//! is decoded or an event arrives, and `Player::next_wakeup` says when the
//! next frame is due: waits of up to 20 ms keep requesting animation
//! frames, longer ones arm a timer, and a paused or stopped player draws
//! nothing until something changes.
//!
//! # Closing a video
//!
//! Dropping a `VideoPlayer` never waits for the disk. To move even the
//! joining of its decoder threads off the UI thread, take the engine out
//! with `VideoPlayer::take_player` and drop it elsewhere.
//!
//! # Subtitles
//!
//! `video_view` draws the selected subtitle track over the picture. How
//! text subtitles look (font, size, colours, outline, shadow, background
//! box, margins, whether the file's own styling counts) is a
//! [`SubtitleStyle`], set with `VideoPlayer::set_subtitle_style`. An app that wants to draw
//! subtitles itself turns the built-in drawing off with
//! `VideoPlayer::set_draw_subtitles(false)` and reads the cues from
//! `VideoPlayer::subtitles` and the picture's rectangle from
//! `VideoPlayer::picture_bounds`.
//!
//! # Stereo and VR videos
//!
//! `VideoPlayer::set_view_mode` shows a side-by-side (SBS) or top-bottom
//! video as an ordinary flat one: one eye of a 3D film, or a VR180/VR360
//! video through a camera that `VideoPlayer::drag_camera` turns and
//! `VideoPlayer::zoom_camera` zooms.
//!
//! ```ignore
//! use cadence::{Projection, StereoLayout, ViewMode};
//! let vr180 = ViewMode::new(Projection::HalfEquirectangular, StereoLayout::SideBySide);
//! video.update(cx, |v, cx| v.set_view_mode(vr180, cx));
//! // in the element around the video, while the button is held:
//! v.drag_camera(event.position - last_position, cx);
//! ```
//!
//! The crate is for Windows and macOS; on Linux it contains nothing but this
//! documentation (gpui 0.3 has not been tried there).
//!
//! # gpui version
//!
//! The crate uses gpui 0.3, and the application must use the same 0.3 line:
//! types of another gpui version do not fit. Since 0.3 the platform backend
//! is a crate of its own, so an application also depends on `gpui_platform`
//! and starts with `gpui_platform::application()`.

pub use cadence;

#[cfg(any(windows, target_os = "macos"))]
mod subtitles;
#[cfg(any(windows, target_os = "macos"))]
mod view;

#[cfg(any(windows, target_os = "macos"))]
pub use subtitles::{SubtitleShadow, SubtitleStyle};
#[cfg(any(windows, target_os = "macos"))]
pub use view::{VideoPlayer, VideoPlayerEvent, fit_in, video_view};
