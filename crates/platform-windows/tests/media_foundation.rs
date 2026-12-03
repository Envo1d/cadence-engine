//! Media Foundation decoding against FFmpeg reference output.
//!
//! H.264, HEVC, VP8, VP9 and AV1 decoding is bit-exact by specification, so
//! every frame we decode must hash identically to FFmpeg's decode of the same
//! fixture
//! (reference hashes generated with
//! `ffmpeg -i <fixture> -fps_mode passthrough -f rawvideo -pix_fmt nv12`).
#![cfg(windows)]

use std::path::PathBuf;
use std::time::Duration;

use std::num::NonZeroUsize;

use engine_codec::{BackendKind, DecodeError, DecoderOptions, HardwarePolicy, Registry};
use engine_demux::open_file;
use engine_media::MediaType;
use engine_video::{PixelFormat, VideoFrame};

const H264_MP4: [u64; 25] = [
    0x25f9574a3586c263,
    0x25f9574a3586c263,
    0x25f9574a3586c263,
    0xa01678c6b6573ab5,
    0x1758ce8a482131d7,
    0x1758ce8a482131d7,
    0x90940b6266195ad2,
    0xed2ac4bfdc53dc89,
    0x2187afb3f80beddc,
    0x23f5e6ecd8dd8a91,
    0x7388db47762d6f4a,
    0x63754d1c9dfeedc1,
    0x63754d1c9dfeedc1,
    0x5add38684ae5fde7,
    0x5add38684ae5fde7,
    0x545807ab8083a6a3,
    0x550e903170f27cc2,
    0x550e903170f27cc2,
    0xcfcb6e94167b224e,
    0x7f663d06c140a582,
    0x74d28e32f3cac18a,
    0xbebdfad65d5027ac,
    0x842d2c888303d150,
    0xe5820523dd015970,
    0x112a07229929d16b,
];

const HEVC_MKV: [u64; 25] = [
    0x6880a5ef6c0f9ace,
    0xd99e7f9021717179,
    0x0e964006eb7cdb84,
    0xcab2077b0aca6d9a,
    0x6d2fc0c85935f697,
    0x6d2fc0c85935f697,
    0x6d2fc0c85935f697,
    0x6d2fc0c85935f697,
    0x6d2fc0c85935f697,
    0x166c261ca0ef8ee6,
    0x8eace59f23dbddae,
    0x8eace59f23dbddae,
    0x8eace59f23dbddae,
    0x8eace59f23dbddae,
    0x8eace59f23dbddae,
    0xbbdbaed3695bcaf4,
    0x6485a7814eca996b,
    0x7717e119b506f18b,
    0x764e7deaf17de7f2,
    0x2d69997c8e8d4b3a,
    0x1d124d0c41322a16,
    0x1d124d0c41322a16,
    0x1d124d0c41322a16,
    0x1d124d0c41322a16,
    0x1d124d0c41322a16,
];

const VP9_WEBM: [u64; 25] = [
    0xbcfb0f28bd9dc76e,
    0xbcfb0f28bd9dc76e,
    0xbcfb0f28bd9dc76e,
    0x340a5252e782dfa6,
    0xb5541453a9ee5761,
    0xb5541453a9ee5761,
    0xea566eadb3cc8c28,
    0xab51299bad6a816c,
    0xbc7c6275d72df5d6,
    0x21facb15cdeabd0a,
    0xc06a94c3d3ea6aa5,
    0xbb9c6ce95045e1e4,
    0xbb9c6ce95045e1e4,
    0x363fff7325ccdb9a,
    0x4fbd90c51b6d6ef1,
    0x7c61f6718ef031e3,
    0x2c8c6806d08cf7ad,
    0x2c8c6806d08cf7ad,
    0x1cadbbadd49f02f1,
    0x91c69bc78dde8f2b,
    0xa4ab7f439b0b4551,
    0x7ff132d39fecbc60,
    0xb09feb58004068ec,
    0x025d5d5277ca5aaa,
    0x92d7d41b419699ff,
];

const VP8_WEBM: [u64; 25] = [
    0x791f1092a265beee,
    0xeed400a884c77eb8,
    0xf270681dfb635482,
    0xf65578b51db3e73e,
    0xe401c9f9ede75170,
    0xe401c9f9ede75170,
    0x3c89140062c60980,
    0xb3410d56fd0cfba0,
    0x221a3c37625183b2,
    0x2122a0769cd63638,
    0xaa0020a3bd85dae0,
    0xbed22f49bb1129b5,
    0xc865df247017903e,
    0xfaf3d546e18a33ef,
    0xa7f35ac76c262852,
    0xa9c7468dd491f148,
    0x9f7a57b0319b6529,
    0x9b088a61be20192f,
    0x403f12fca65dd0de,
    0x831e21d5484cb08c,
    0x8cfe00c446f312ab,
    0x37902898063d2d00,
    0x3a1ac2979ba0d0bf,
    0x7e6d78f0741aa86f,
    0x1b5406806a29422f,
];

const AV1_MKV: [u64; 25] = [
    0xe11c09f19fac89cb,
    0xe11c09f19fac89cb,
    0xe11c09f19fac89cb,
    0x442e9740dc80f708,
    0x104ba0ff40084d8b,
    0x104ba0ff40084d8b,
    0x104ba0ff40084d8b,
    0x104ba0ff40084d8b,
    0x3df4a5ad12f61cf8,
    0x3df4a5ad12f61cf8,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x73a82b5b8a9b8dc4,
    0x73a82b5b8a9b8dc4,
    0x73a82b5b8a9b8dc4,
    0x73a82b5b8a9b8dc4,
    0x8f3849c4aac561a8,
    0x8f3849c4aac561a8,
    0x3eaacbae4e819887,
    0xcdea2af499e7b701,
    0xcdea2af499e7b701,
];

const AV1_MP4: [u64; 25] = [
    0xe11c09f19fac89cb,
    0xe11c09f19fac89cb,
    0xe11c09f19fac89cb,
    0x442e9740dc80f708,
    0x104ba0ff40084d8b,
    0x104ba0ff40084d8b,
    0x104ba0ff40084d8b,
    0x104ba0ff40084d8b,
    0x3df4a5ad12f61cf8,
    0x3df4a5ad12f61cf8,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x7110bc62d3574138,
    0x73a82b5b8a9b8dc4,
    0x73a82b5b8a9b8dc4,
    0x73a82b5b8a9b8dc4,
    0x73a82b5b8a9b8dc4,
    0x8f3849c4aac561a8,
    0x8f3849c4aac561a8,
    0x3eaacbae4e819887,
    0xcdea2af499e7b701,
    0xcdea2af499e7b701,
];

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn registry() -> Registry {
    let mut r = Registry::new();
    platform_windows::register(&mut r);
    r
}

/// Hardware decoders on a shared device, frames left on the GPU.
fn gpu_registry() -> Option<Registry> {
    let gpu = match platform_windows::GpuContext::new() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("SKIPPED: no D3D11 device: {e}");
            return None;
        }
    };
    let mut r = Registry::new();
    platform_windows::register_with_gpu(&mut r, &gpu);
    Some(r)
}

/// Decoded frames, with GPU frames copied to system memory as they arrive
/// (holding on to GPU frames would exhaust the decoder's texture pool).
/// Returns the frames and how many arrived on the GPU.
fn collect(frame: VideoFrame, frames: &mut Vec<VideoFrame>, gpu: &mut usize) {
    if frame.is_gpu() {
        *gpu += 1;
        assert_eq!(frame.gpu_surface().map(|s| s.api()), Some("d3d11"));
        frames.push(frame.to_cpu().unwrap_or_else(|e| panic!("readback: {e}")));
    } else {
        frames.push(frame);
    }
}

/// Decodes the video stream; `None` if no backend allowed by `policy` can
/// open it (reason printed), so machines without HEVC support or without a
/// GPU skip instead of failing.
fn decode(
    name: &str,
    policy: HardwarePolicy,
    seek: Option<Duration>,
) -> Option<(BackendKind, Vec<VideoFrame>)> {
    decode_with(registry(), name, options(policy, None), seek).map(|(k, f, _)| (k, f))
}

fn options(hardware: HardwarePolicy, threads: Option<usize>) -> DecoderOptions {
    DecoderOptions {
        hardware,
        threads: threads.and_then(NonZeroUsize::new),
    }
}

fn decode_with(
    registry: Registry,
    name: &str,
    options: DecoderOptions,
    seek: Option<Duration>,
) -> Option<(BackendKind, Vec<VideoFrame>, usize)> {
    let mut demuxer = open_file(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let stream = demuxer
        .streams()
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
        .unwrap_or_else(|| panic!("{name}: no video"));
    let opened = match registry.open_video(&stream, &options) {
        Ok(o) => o,
        Err(e @ DecodeError::NoDecoder { .. }) => {
            eprintln!("SKIPPED {name} ({options:?}): {e}");
            return None;
        }
        Err(e) => panic!("{name}: {e}"),
    };
    eprintln!("{name}: decoding with {}", opened.backend);
    let mut dec = opened.decoder;
    if let Some(t) = seek {
        // Decode a few packets first so the flush has state to discard.
        for _ in 0..5 {
            if let Ok(Some(p)) = demuxer.read_packet() {
                if p.stream_index == stream.index {
                    let _ = dec.send_packet(&p);
                }
            }
        }
        demuxer.seek(t).unwrap_or_else(|e| panic!("{e}"));
        dec.flush();
    }
    let mut frames = Vec::new();
    let mut gpu = 0;
    while let Some(p) = demuxer.read_packet().unwrap_or_else(|e| panic!("{e}")) {
        if p.stream_index != stream.index {
            continue;
        }
        dec.send_packet(&p)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        while let Some(f) = dec
            .receive_frame()
            .unwrap_or_else(|e| panic!("{name}: {e}"))
        {
            collect(f, &mut frames, &mut gpu);
        }
    }
    dec.send_eof().unwrap_or_else(|e| panic!("{name}: {e}"));
    while let Some(f) = dec
        .receive_frame()
        .unwrap_or_else(|e| panic!("{name}: {e}"))
    {
        collect(f, &mut frames, &mut gpu);
    }
    frames.sort_by_key(|f| f.pts.unwrap_or(i64::MIN));
    Some((opened.kind, frames, gpu))
}

fn check(name: &str, policy: HardwarePolicy, expected: &[u64]) {
    let Some((kind, frames)) = decode(name, policy, None) else {
        return;
    };
    check_frames(name, policy, kind, &frames, expected);
}

/// Zero-copy path: frames stay in D3D11 textures; their readback must be
/// bit-identical to FFmpeg too.
fn check_gpu(name: &str, expected: &[u64]) {
    let Some(registry) = gpu_registry() else {
        return;
    };
    let Some((kind, frames, gpu)) =
        decode_with(registry, name, options(HardwarePolicy::Require, None), None)
    else {
        return;
    };
    assert_eq!(gpu, frames.len(), "{name}: every frame on the GPU");
    check_frames(name, HardwarePolicy::Require, kind, &frames, expected);
}

fn check_frames(
    name: &str,
    policy: HardwarePolicy,
    kind: BackendKind,
    frames: &[VideoFrame],
    expected: &[u64],
) {
    if policy == HardwarePolicy::Require {
        assert_eq!(kind, BackendKind::Hardware);
    }
    assert_eq!(frames.len(), expected.len(), "{name}: frame count");
    for (i, (f, want)) in frames.iter().zip(expected).enumerate() {
        assert_eq!(
            (f.width, f.height, f.format),
            (64, 48, PixelFormat::Nv12),
            "{name} frame {i}"
        );
        assert_eq!(
            f.content_hash(),
            Some(*want),
            "{name}: frame {i} differs from FFmpeg"
        );
    }
    // Presentation timestamps are strictly increasing after reordering.
    assert!(
        frames.windows(2).all(|w| w[0].pts < w[1].pts),
        "{name}: pts not increasing"
    );
}

#[test]
fn h264_software_matches_ffmpeg() {
    check("h264-aac.mp4", HardwarePolicy::Disable, &H264_MP4);
}

#[test]
fn h264_software_with_worker_threads_matches_ffmpeg() {
    let opts = options(HardwarePolicy::Disable, Some(2));
    let Some((kind, frames, _)) = decode_with(registry(), "h264-aac.mp4", opts, None) else {
        return;
    };
    check_frames(
        "h264-aac.mp4",
        HardwarePolicy::Disable,
        kind,
        &frames,
        &H264_MP4,
    );
}

#[test]
fn h264_hardware_matches_ffmpeg() {
    check("h264-aac.mp4", HardwarePolicy::Require, &H264_MP4);
}

#[test]
fn h264_gpu_frames_match_ffmpeg() {
    check_gpu("h264-aac.mp4", &H264_MP4);
}

#[test]
fn hevc_gpu_frames_match_ffmpeg() {
    check_gpu("hevc-mp3.mkv", &HEVC_MKV);
}

#[test]
fn hevc_software_matches_ffmpeg() {
    check("hevc-mp3.mkv", HardwarePolicy::Disable, &HEVC_MKV);
}

#[test]
fn hevc_hardware_matches_ffmpeg() {
    check("hevc-mp3.mkv", HardwarePolicy::Require, &HEVC_MKV);
}

#[test]
fn flush_after_seek_resumes_at_keyframe() {
    // Keyframes every 10 frames (0.4 s): seeking to 0.5 s resumes at frame 10.
    let Some((_, frames)) = decode(
        "h264-aac.mp4",
        HardwarePolicy::Prefer,
        Some(Duration::from_millis(500)),
    ) else {
        return;
    };
    let hashes: Vec<u64> = frames.iter().filter_map(VideoFrame::content_hash).collect();
    assert_eq!(hashes, H264_MP4[10..].to_vec());
}

#[test]
fn vp9_software_matches_ffmpeg() {
    check("vp9-opus.webm", HardwarePolicy::Disable, &VP9_WEBM);
}

#[test]
fn vp9_hardware_matches_ffmpeg() {
    check("vp9-opus.webm", HardwarePolicy::Require, &VP9_WEBM);
}

#[test]
fn vp9_gpu_frames_match_ffmpeg() {
    check_gpu("vp9-opus.webm", &VP9_WEBM);
}

/// VP8 has no DXVA decoder on most GPUs; the software one must match.
#[test]
fn vp8_software_matches_ffmpeg() {
    check("vp8-vorbis.webm", HardwarePolicy::Disable, &VP8_WEBM);
}

#[test]
fn vp8_prefers_hardware_but_falls_back_to_software() {
    check("vp8-vorbis.webm", HardwarePolicy::Prefer, &VP8_WEBM);
}

#[test]
fn av1_software_matches_ffmpeg() {
    check("av1-flac.mkv", HardwarePolicy::Disable, &AV1_MKV);
    check("av1.mp4", HardwarePolicy::Disable, &AV1_MP4);
}

#[test]
fn av1_hardware_matches_ffmpeg() {
    check("av1-flac.mkv", HardwarePolicy::Require, &AV1_MKV);
    check("av1.mp4", HardwarePolicy::Require, &AV1_MP4);
}

#[test]
fn av1_gpu_frames_match_ffmpeg() {
    check_gpu("av1-flac.mkv", &AV1_MKV);
}

#[test]
fn vp9_and_av1_flush_after_seek_resume_at_keyframe() {
    // Keyframes every 10 frames: seeking to 0.5 s resumes at frame 10.
    for (name, expected) in [("vp9-opus.webm", &VP9_WEBM), ("av1-flac.mkv", &AV1_MKV)] {
        let Some((_, frames)) = decode(
            name,
            HardwarePolicy::Prefer,
            Some(Duration::from_millis(500)),
        ) else {
            continue;
        };
        let hashes: Vec<u64> = frames.iter().filter_map(VideoFrame::content_hash).collect();
        assert_eq!(hashes, expected[10..].to_vec(), "{name}");
    }
}
