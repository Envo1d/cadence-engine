//! Media Foundation decoding against FFmpeg reference output.
//!
//! H.264 and HEVC decoding is bit-exact by specification, so every frame we
//! decode must hash identically to FFmpeg's decode of the same fixture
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
