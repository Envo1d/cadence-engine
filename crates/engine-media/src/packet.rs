use std::time::Duration;

use engine_core::{Rational, Timestamp};

/// One compressed unit of an elementary stream.
///
/// For video this is normally one encoded frame (an access unit); for audio
/// one or more encoded frames, or a block of PCM samples.
///
/// Timestamps are in ticks of `time_base` (copied from the stream so that a
/// packet is self-describing when it travels through queues):
///
/// * `dts` (decode timestamp) is the order the decoder must receive packets.
/// * `pts` (presentation timestamp) is when the decoded frame should be shown
///   or heard. They differ for video with B-frames, where a frame is decoded
///   before frames that are displayed earlier than it.
#[derive(Clone, PartialEq, Eq)]
pub struct Packet {
    pub stream_index: usize,
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub duration: Option<i64>,
    pub time_base: Rational,
    /// A decoder can start from this packet without any earlier one.
    pub is_keyframe: bool,
    /// Byte offset of the payload in the source file, for diagnostics.
    pub byte_pos: Option<u64>,
    /// Decoded audio at the end of this packet that is encoder padding and
    /// must be dropped (Matroska `DiscardPadding`; zero for most packets).
    /// Audio decoders that support it trim this packet's output.
    pub discard_padding: Duration,
    pub data: Vec<u8>,
}

impl Packet {
    pub fn pts_timestamp(&self) -> Option<Timestamp> {
        self.pts.map(|t| Timestamp::new(t, self.time_base))
    }

    pub fn dts_timestamp(&self) -> Option<Timestamp> {
        self.dts.map(|t| Timestamp::new(t, self.time_base))
    }
}

impl std::fmt::Debug for Packet {
    // Payload bytes are omitted: a debug print of a 200 KiB frame is useless.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Packet")
            .field("stream_index", &self.stream_index)
            .field("pts", &self.pts)
            .field("dts", &self.dts)
            .field("duration", &self.duration)
            .field("time_base", &self.time_base)
            .field("is_keyframe", &self.is_keyframe)
            .field("byte_pos", &self.byte_pos)
            .field("discard_padding", &self.discard_padding)
            .field("size", &self.data.len())
            .finish()
    }
}
