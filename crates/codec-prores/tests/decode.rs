//! Decodes the ProRes fixtures.
//!
//! ProRes is not bit-exact by specification: RDD 36 bounds the inverse DCT's
//! error instead of fixing its arithmetic, so decoders may differ by one
//! code value. The first frame of each fixture is therefore compared with
//! FFmpeg's decode within that tolerance (references in
//! `tests/fixtures/*.frame0.yuv`: yuv422p10le for 422, yuva444p12le for
//! 4444 with alpha), and every frame is pinned to our own hashes to catch regressions
//! when oxideav-prores is upgraded.

use std::path::PathBuf;
use std::time::Duration;

use engine_codec::{DecoderBackend, DecoderOptions};
use engine_demux::open_file;
use engine_media::{CodecId, MediaType};
use engine_video::{PixelFormat, VideoFrame};

/// oxideav-prores 0.1.3 output, frame by frame.
const HQ: [u64; 5] = [
    0xaeb946a08435b782,
    0xaeb946a08435b782,
    0xaeb946a08435b782,
    0xaeb946a08435b782,
    0xd9eda43ada6dd2a7,
];
const P4444: [u64; 5] = [
    0x9f8b0652aed63813,
    0x9f8b0652aed63813,
    0x9f8b0652aed63813,
    0x9f8b0652aed63813,
    0xcd086d84e0d244bc,
];

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn decode(name: &str, seek: Option<Duration>) -> Vec<VideoFrame> {
    let mut demuxer = open_file(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let stream = demuxer
        .streams()
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
        .unwrap_or_else(|| panic!("{name}: no video"));
    assert_eq!(stream.codec.codec, CodecId::ProRes);
    let mut dec = codec_prores::ProResBackend
        .open_video(&stream, &DecoderOptions::default())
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
    // Frames decode on worker threads; the last ones arrive after the end.
    dec.send_eof().unwrap_or_else(|e| panic!("{e}"));
    while let Some(f) = dec.receive_frame().unwrap_or_else(|e| panic!("{e}")) {
        frames.push(f);
    }
    frames
}

fn hashes(name: &str, format: PixelFormat) -> Vec<u64> {
    let frames = decode(name, None);
    for f in &frames {
        assert_eq!((f.width, f.height, f.format), (48, 32, format), "{name}");
    }
    assert!(
        frames.windows(2).all(|w| w[0].pts < w[1].pts),
        "{name}: pts"
    );
    frames.iter().filter_map(VideoFrame::content_hash).collect()
}

/// Every sample of the first frame within one code value of FFmpeg's.
fn close_to_ffmpeg(name: &str, reference: &str) {
    let frames = decode(name, None);
    let Some(rows) = frames.first().and_then(VideoFrame::visible_rows) else {
        panic!("{name}: no frame");
    };
    let ours: Vec<u8> = rows.concat();
    let theirs = std::fs::read(fixture(reference)).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(ours.len(), theirs.len(), "{name}: size");
    let samples = |b: &[u8]| -> Vec<i32> {
        b.as_chunks::<2>()
            .0
            .iter()
            .map(|c| i32::from(u16::from_le_bytes([c[0], c[1]])))
            .collect()
    };
    let (a, b) = (samples(&ours), samples(&theirs));
    let max = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).max();
    let differing = a.iter().zip(&b).filter(|(x, y)| x != y).count();
    assert!(max <= Some(1), "{name}: max difference {max:?}");
    assert!(
        differing * 5 < a.len(),
        "{name}: {differing} samples differ"
    );
}

#[test]
fn prores_422_hq_is_within_one_code_value_of_ffmpeg() {
    close_to_ffmpeg("prores-hq.mov", "prores-hq.frame0.yuv");
}

#[test]
fn prores_4444_with_alpha_is_within_one_code_value_of_ffmpeg() {
    close_to_ffmpeg("prores-4444.mov", "prores-4444.frame0.yuv");
}

#[test]
fn prores_4444_alpha_matches_ffmpeg() {
    // Alpha is coded losslessly (RDD 36 7.1.2); the fixture codes it at 16
    // bits, and the conversion to the 12-bit surface may round one code
    // value apart from FFmpeg's. Compared with the last plane of the
    // yuva444p12le reference.
    let frames = decode("prores-4444.mov", None);
    let Some(rows) = frames.first().and_then(VideoFrame::visible_rows) else {
        panic!("no frame");
    };
    let ours = rows[rows.len() - 32..].concat();
    let theirs = std::fs::read(fixture("prores-4444.frame0.yuv")).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(ours.len(), 48 * 32 * 2);
    let samples = |b: &[u8]| -> Vec<i32> {
        b.as_chunks::<2>()
            .0
            .iter()
            .map(|c| i32::from(u16::from_le_bytes(*c)))
            .collect()
    };
    let (a, b) = (
        samples(&ours),
        samples(&theirs[theirs.len() - ours.len()..]),
    );
    let max = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).max();
    assert_eq!(max, Some(1), "largest difference from FFmpeg");
    // The fixture has a real gradient, from transparent to opaque.
    assert_eq!((a.iter().min(), a.iter().max()), (Some(&0), Some(&4095)));
}

#[test]
fn prores_frames_are_stable_in_mov_and_matroska() {
    assert_eq!(hashes("prores-hq.mov", PixelFormat::Yuv422p10), HQ);
    assert_eq!(hashes("prores-hq.mkv", PixelFormat::Yuv422p10), HQ);
    assert_eq!(hashes("prores-4444.mov", PixelFormat::Yuva444p12), P4444);
}

#[test]
fn every_frame_is_a_keyframe_so_seeking_is_exact() {
    // Frame 3 starts at 0.12 s.
    let frames = decode("prores-hq.mov", Some(Duration::from_millis(120)));
    let hashes: Vec<u64> = frames.iter().filter_map(VideoFrame::content_hash).collect();
    assert_eq!(hashes, HQ[3..]);
}

#[test]
fn only_prores_is_claimed() {
    let b = codec_prores::ProResBackend;
    assert!(b.supports(&CodecId::ProRes));
    assert!(!b.supports(&CodecId::H264));
}

/// Frames decoded on worker threads come out in packet order, identical to
/// inline decoding, and a flush in the middle drops frames still decoding.
#[test]
fn threaded_decoding_keeps_order_and_flushes() {
    let name = "prores-hq.mov";
    let mut demuxer = open_file(fixture(name)).unwrap_or_else(|e| panic!("{e}"));
    let stream = demuxer
        .streams()
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
        .unwrap_or_else(|| panic!("no video"));
    let mut packets = Vec::new();
    while let Some(p) = demuxer.read_packet().unwrap_or_else(|e| panic!("{e}")) {
        if p.stream_index == stream.index {
            packets.push(p);
        }
    }
    for threads in [1, 2, 4] {
        let options = DecoderOptions {
            threads: std::num::NonZeroUsize::new(threads),
            ..DecoderOptions::default()
        };
        let mut dec = codec_prores::ProResBackend
            .open_video(&stream, &options)
            .unwrap_or_else(|e| panic!("{e}"));
        // Half the stream, then a flush (a seek back to the start).
        for p in &packets[..3] {
            dec.send_packet(p).unwrap_or_else(|e| panic!("{e}"));
        }
        dec.flush();
        let mut out = Vec::new();
        for p in &packets {
            dec.send_packet(p).unwrap_or_else(|e| panic!("{e}"));
            while let Some(f) = dec.receive_frame().unwrap_or_else(|e| panic!("{e}")) {
                out.push(f);
            }
        }
        dec.send_eof().unwrap_or_else(|e| panic!("{e}"));
        while let Some(f) = dec.receive_frame().unwrap_or_else(|e| panic!("{e}")) {
            out.push(f);
        }
        let pts: Vec<_> = out.iter().map(|f| f.pts).collect();
        let expected: Vec<_> = packets.iter().map(|p| p.pts).collect();
        assert_eq!(pts, expected, "{threads} threads: order");
        let hashes: Vec<u64> = out.iter().filter_map(VideoFrame::content_hash).collect();
        assert_eq!(hashes, HQ, "{threads} threads: pictures");
    }
}
