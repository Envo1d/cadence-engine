//! Decodes fixtures with libavcodec and compares every frame with the
//! reference hashes of FFmpeg's own decode (H.264 and HEVC decoding is
//! bit-exact by specification). Also checks flushing for a seek and
//! timestamps through frame threading.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use engine_codec::{DecoderBackend, DecoderOptions};
use engine_demux::open_file;
use engine_media::MediaType;
use engine_video::{PixelFormat, VideoFrame, to_semi_planar};

#[allow(dead_code)]
mod reference {
    include!("../../../tests/fixtures/reference_hashes.rs");
}
use reference::{H264_MP4, HEVC_MKV};

/// `ffmpeg -i h264-high10.mp4 -f rawvideo -pix_fmt yuv420p10le`, per frame
/// (as in the codec-h264 tests).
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
    let options = DecoderOptions {
        threads: NonZeroUsize::new(threads),
        ..DecoderOptions::default()
    };
    let mut dec = codec_ffmpeg::FfmpegBackend
        .open_video(&stream, &options)
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    if let Some(t) = seek {
        // Decode a few packets first so the flush has state to discard.
        for _ in 0..5 {
            if let Ok(Some(p)) = demuxer.read_packet()
                && p.stream_index == stream.index
            {
                let _ = dec.send_packet(&p);
            }
        }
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
    assert!(
        frames.windows(2).all(|w| w[0].pts < w[1].pts),
        "{name}: pts missing or out of order"
    );
    frames
}

fn nv12_hash(frame: &VideoFrame) -> u64 {
    let packed = to_semi_planar(frame, (frame.width, frame.height))
        .unwrap_or_else(|e| panic!("repack: {e}"));
    packed
        .data
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |h: u64, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

fn nv12_hashes(frames: &[VideoFrame]) -> Vec<u64> {
    frames.iter().map(nv12_hash).collect()
}

#[test]
fn h264_matches_ffmpeg_on_one_and_four_threads() {
    for threads in [1, 4] {
        let frames = decode("h264-aac.mp4", threads, None);
        assert!(frames.iter().all(|f| f.format == PixelFormat::Yuv420p));
        assert_eq!(nv12_hashes(&frames), H264_MP4, "{threads} threads");
    }
}

#[test]
fn hevc_matches_ffmpeg() {
    assert_eq!(nv12_hashes(&decode("hevc-mp3.mkv", 0, None)), HEVC_MKV);
}

#[test]
fn h264_high_10_and_422_match_ffmpeg() {
    let hashes = |name, format| {
        let frames = decode(name, 2, None);
        assert!(frames.iter().all(|f| f.format == format), "{name}");
        frames
            .iter()
            .filter_map(VideoFrame::content_hash)
            .collect::<Vec<_>>()
    };
    assert_eq!(hashes("h264-high10.mp4", PixelFormat::Yuv420p10), HIGH10);
    assert_eq!(hashes("h264-high422.mkv", PixelFormat::Yuv422p10), HIGH422);
}

#[test]
fn flush_after_seek_resumes_at_keyframe() {
    // Keyframes every 10 frames (0.4 s): seeking to 0.5 s resumes at frame 10.
    let frames = decode("h264-aac.mp4", 4, Some(Duration::from_millis(500)));
    assert_eq!(nv12_hashes(&frames), H264_MP4[10..].to_vec());
}
