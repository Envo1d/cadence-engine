//! The media data model shared by demuxers, decoders and the player.
//!
//! These are plain data types with no behaviour tied to a particular
//! container or codec library:
//!
//! * [`ContainerFormat`]: which file format a demuxer recognised.
//! * [`StreamInfo`] and [`CodecParameters`]: what each elementary stream holds.
//! * [`Packet`]: one compressed unit of a stream (an encoded video frame or
//!   a chunk of encoded audio), with timestamps in the stream's time base.
//! * [`Tags`]: human metadata such as title and artist, and embedded
//!   [`Picture`]s (cover art).
//!
//! A demuxer produces these; a decoder (in `engine-codec`) consumes them.
//! Neither side needs to know about the other, which is what lets the codec
//! backends (pure Rust crates, Media Foundation, ...) be swapped freely.

mod codec;
mod packet;
mod stream;
mod tags;

pub use codec::{AudioParams, CodecId, CodecParameters, MediaParams, PcmEncoding, VideoParams};
pub use packet::Packet;
pub use stream::{ContainerFormat, MediaType, StreamInfo};
pub use tags::{Picture, PictureKind, TagKey, Tags, sniff_image};

pub use engine_core::{
    ColorInfo, ColorPrimaries, ColorRange, ContentLightLevel, MasteringDisplay, MatrixCoefficients,
    Rational, Rotation, Timestamp, TransferFunction,
};
