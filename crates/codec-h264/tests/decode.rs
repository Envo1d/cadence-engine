//! Decodes the H.264 fixtures with oxideav-h264 and compares every frame
//! with FFmpeg's decode of the same file. H.264 decoding is bit-exact by
//! specification, so the hashes must match exactly.
//!
//! The deep and 4:2:2 / 4:4:4 references hash the planar picture as FFmpeg
//! writes it (`-f rawvideo -pix_fmt <native>`, the layout of
//! `VideoFrame::content_hash`); the 8-bit 4:2:0 one is the shared NV12
//! reference.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use engine_codec::{DecoderBackend, DecoderOptions};
use engine_demux::open_file;
use engine_media::{CodecId, MediaType};
use engine_video::{PixelFormat, VideoFrame, to_semi_planar};

#[allow(dead_code)]
mod reference {
    include!("../../../tests/fixtures/reference_hashes.rs");
}

/// `ffmpeg -i h264-high10.mp4 -f rawvideo -pix_fmt yuv420p10le`, per frame.
const HIGH10: [u64; 10] = [
    0x614ba97e9a0f6f0c,
    0x614ba97e9a0f6f0c,
    0x614ba97e9a0f6f0c,
    0xe9dc2b1aea31a0ab,
    0x661360409b297ae8,
    0x0a2712a582933c91,
    0x24dbb2ea47b806fb,
    0x3ae36a52d7012a04,
    0x0e2067b24ca76c02,
    0x75ead41ff7af7880,
];
/// `ffmpeg -i h264-high422.mkv -f rawvideo -pix_fmt yuv422p10le`.
const HIGH422: [u64; 10] = [
    0x8fc010f2347c60d6,
    0x8fc010f2347c60d6,
    0x8fc010f2347c60d6,
    0x147e0d648ae2a227,
    0x147e0d648ae2a227,
    0x147e0d648ae2a227,
    0x877cdf495f3bfef8,
    0x58230a0a4099042b,
    0x58230a0a4099042b,
    0x5ca5c668aad2ccec,
];
/// `ffmpeg -i h264-high444.mp4 -f rawvideo -pix_fmt yuv444p`.
const HIGH444: [u64; 10] = [
    0x7c619143c8c1e5e7,
    0x7c619143c8c1e5e7,
    0x7c619143c8c1e5e7,
    0x37013ff44113c65f,
    0x26bc66f352657f71,
    0x26bc66f352657f71,
    0xf026dea7b17b1acf,
    0x3361f361c0bf9f0f,
    0x656b1b64f22d972f,
    0x57241cadae15a8c4,
];

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn decode(name: &str, threads: usize, seek: Option<Duration>) -> Vec<VideoFrame> {
    let mut demuxer = open_file(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let stream = demuxer
        .streams()
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
        .unwrap_or_else(|| panic!("{name}: no video"));
    assert_eq!(stream.codec.codec, CodecId::H264);
    let options = DecoderOptions {
        threads: NonZeroUsize::new(threads),
        ..DecoderOptions::default()
    };
    let mut dec = codec_h264::H264Backend
        .open_video(&stream, &options)
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    if let Some(t) = seek {
        demuxer.seek(t).unwrap_or_else(|e| panic!("{e}"));
        dec.flush();
    }
    let mut frames = Vec::new();
    while let Some(p) = demuxer.read_packet().unwrap_or_else(|e| panic!("{e}")) {
        if p.stream_index == stream.index {
            dec.send_packet(&p)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            while let Some(f) = dec.receive_frame().unwrap_or_else(|e| panic!("{e}")) {
                frames.push(f);
            }
        }
    }
    dec.send_eof().unwrap_or_else(|e| panic!("{e}"));
    while let Some(f) = dec.receive_frame().unwrap_or_else(|e| panic!("{e}")) {
        frames.push(f);
    }
    frames
}

fn hashes(name: &str, threads: usize, format: PixelFormat) -> Vec<u64> {
    let frames = decode(name, threads, None);
    for f in &frames {
        assert_eq!((f.width, f.height, f.format), (64, 48, format), "{name}");
    }
    assert!(
        frames.windows(2).all(|w| w[0].pts < w[1].pts),
        "{name}: pts out of order"
    );
    frames.iter().filter_map(VideoFrame::content_hash).collect()
}

fn nv12_hash(frame: &VideoFrame) -> u64 {
    let packed = to_semi_planar(frame, (frame.width, frame.height))
        .unwrap_or_else(|e| panic!("repack: {e}"));
    assert_eq!(packed.format, PixelFormat::Nv12);
    packed
        .data
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |h: u64, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

#[test]
fn high_10_matches_ffmpeg_on_one_and_four_threads() {
    for threads in [1, 4] {
        assert_eq!(
            hashes("h264-high10.mp4", threads, PixelFormat::Yuv420p10),
            HIGH10
        );
    }
}

#[test]
fn high_422_matches_ffmpeg() {
    for threads in [1, 4] {
        assert_eq!(
            hashes("h264-high422.mkv", threads, PixelFormat::Yuv422p10),
            HIGH422
        );
    }
}

#[test]
fn high_444_matches_ffmpeg() {
    assert_eq!(hashes("h264-high444.mp4", 2, PixelFormat::Yuv444p), HIGH444);
}

#[test]
fn eight_bit_high_matches_ffmpeg() {
    let frames = decode("h264-aac.mp4", 4, None);
    let ours: Vec<u64> = frames.iter().map(nv12_hash).collect();
    assert_eq!(ours, reference::H264_MP4);
}

#[test]
fn seeking_resumes_at_a_keyframe_with_matching_pictures() {
    let frames = decode("h264-high10.mp4", 4, Some(Duration::from_millis(200)));
    assert!(!frames.is_empty());
    let ours: Vec<u64> = frames.iter().filter_map(VideoFrame::content_hash).collect();
    // Whatever the keyframe the demuxer resumes from, the pictures that
    // follow are the tail of the full decode.
    assert_eq!(ours[..], HIGH10[HIGH10.len() - ours.len()..]);
}
