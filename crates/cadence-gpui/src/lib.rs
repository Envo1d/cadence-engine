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
//! The crate builds on Windows and macOS; gpui 0.2.2 does not currently
//! build on Linux, so there it contains nothing but this documentation.

pub use cadence;

#[cfg(any(windows, target_os = "macos"))]
mod subtitles;
#[cfg(any(windows, target_os = "macos"))]
mod view;

#[cfg(any(windows, target_os = "macos"))]
pub use subtitles::{SubtitleShadow, SubtitleStyle};
#[cfg(any(windows, target_os = "macos"))]
pub use view::{VideoPlayer, VideoPlayerEvent, fit_in, video_view};
