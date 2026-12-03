//! Decodes the fixtures with rav1d and compares every frame with FFmpeg's
//! decode of the same file (shared reference hashes of the NV12 pictures).

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use engine_codec::{DecoderBackend, DecoderOptions, HardwarePolicy, VideoDecoder};
use engine_demux::open_file;
use engine_media::MediaType;
use engine_video::{PixelFormat, VideoFrame, to_semi_planar};

#[allow(dead_code)]
mod reference {
    include!("../../../tests/fixtures/reference_hashes.rs");
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

/// FNV-1a of the frame repacked as NV12, the layout the references use.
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

fn decode(name: &str, threads: Option<usize>, seek: Option<Duration>) -> Vec<u64> {
    let mut demuxer = open_file(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let stream = demuxer
        .streams()
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
        .unwrap_or_else(|| panic!("{name}: no video"));
    let options = DecoderOptions {
        hardware: HardwarePolicy::Disable,
        threads: threads.and_then(NonZeroUsize::new),
    };
    let mut dec = codec_av1::Av1Backend
        .open_video(&stream, &options)
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    if let Some(t) = seek {
        // Decode a few packets first so the flush has state to discard.
        for _ in 0..8 {
            if let Ok(Some(p)) = demuxer.read_packet() {
                if p.stream_index == stream.index {
                    let _ = dec.send_packet(&p);
                    while let Ok(Some(_)) = dec.receive_frame() {}
                }
            }
        }
        demuxer.seek(t).unwrap_or_else(|e| panic!("{e}"));
        dec.flush();
    }
    let mut frames = Vec::new();
    let drain = |dec: &mut Box<dyn VideoDecoder>, frames: &mut Vec<VideoFrame>| {
        while let Some(f) = dec
            .receive_frame()
            .unwrap_or_else(|e| panic!("{name}: {e}"))
        {
            frames.push(f);
        }
    };
    while let Some(p) = demuxer.read_packet().unwrap_or_else(|e| panic!("{e}")) {
        if p.stream_index == stream.index {
            dec.send_packet(&p)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            drain(&mut dec, &mut frames);
        }
    }
    dec.send_eof().unwrap_or_else(|e| panic!("{name}: {e}"));
    drain(&mut dec, &mut frames);
    assert!(
        frames.windows(2).all(|w| w[0].pts < w[1].pts),
        "{name}: pts not increasing"
    );
    for f in &frames {
        assert_eq!(
            (f.width, f.height, f.format),
            (64, 48, PixelFormat::Yuv420p)
        );
    }
    frames.iter().map(nv12_hash).collect()
}

#[test]
fn av1_matches_ffmpeg() {
    assert_eq!(decode("av1-flac.mkv", None, None), reference::AV1_MKV);
    assert_eq!(decode("av1.mp4", None, None), reference::AV1_MP4);
}

#[test]
fn av1_matches_ffmpeg_single_and_multi_threaded() {
    for threads in [1, 4] {
        assert_eq!(
            decode("av1-flac.mkv", Some(threads), None),
            reference::AV1_MKV,
            "{threads} threads"
        );
    }
}

#[test]
fn av1_flush_after_seek_resumes_at_keyframe() {
    // Keyframes every 10 frames: seeking to 0.5 s resumes at frame 10.
    let hashes = decode("av1-flac.mkv", None, Some(Duration::from_millis(500)));
    assert_eq!(hashes, reference::AV1_MKV[10..]);
}

#[test]
fn only_av1_is_claimed() {
    use engine_media::CodecId;
    let b = codec_av1::Av1Backend;
    assert!(b.supports(&CodecId::Av1));
    assert!(!b.supports(&CodecId::Vp9) && !b.supports(&CodecId::H264));
}
