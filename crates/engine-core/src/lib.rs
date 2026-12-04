//! Foundational types shared by every `cadence-engine` crate.
//!
//! This crate is deliberately tiny and dependency-free. It holds only the
//! vocabulary that *every* other crate needs, today that is time and speed:
//!
//! * [`Rational`]: an exact fraction, used as a stream *time base*
//!   (the length of one timestamp tick, in seconds).
//! * [`Timestamp`]: a tick count paired with its time base.
//! * [`Speed`]: a playback speed, exact enough for clocks and time stretching.
//!
//! Media containers never store time in seconds. MP4 counts in
//! "timescale" units (e.g. 1/90000 s), Matroska in nanoseconds multiplied by
//! a scale, WAV in samples. Keeping the original integer ticks and converting
//! only at the edges avoids the cumulative rounding error that floating-point
//! seconds would introduce over a long file.

mod speed;
mod time;

pub use speed::Speed;
pub use time::{Rational, Timestamp, rescale};
