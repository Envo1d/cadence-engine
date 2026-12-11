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

#[allow(dead_code)]
mod reference {
    include!("../../../tests/fixtures/reference_hashes.rs");
}
use reference::*;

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
/// (the readback is what is compared with FFmpeg).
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

/// Playback keeps decoded GPU frames alive (the frame queue, the picture on
/// screen, whatever the host keeps) while it feeds the decoder. The
/// Microsoft H.264 decoder keeps only about eight pictures in its pool and
/// blocks inside `ProcessOutput` for good when all are held, so frames are
/// copied out of it; holding more than its pool must not stall decoding.
#[test]
fn gpu_decoding_continues_while_frames_are_held() {
    const HELD: usize = 20;
    for name in ["h264-aac.mp4", "hevc-mp3.mkv"] {
        let Some(registry) = gpu_registry() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        // On a thread, so a deadlock fails the test instead of hanging it.
        std::thread::spawn(move || {
            let mut demuxer = open_file(fixture(name)).unwrap_or_else(|e| panic!("{e}"));
            let Some(stream) = demuxer
                .streams()
                .iter()
                .find(|s| s.media_type == MediaType::Video)
                .cloned()
            else {
                panic!("{name}: no video");
            };
            let opened = match registry.open_video(&stream, &options(HardwarePolicy::Require, None))
            {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("SKIPPED {name}: {e}");
                    let _ = tx.send(None);
                    return;
                }
            };
            let mut dec = opened.decoder;
            let mut held = std::collections::VecDeque::new();
            let mut count = 0;
            let mut take = |f: VideoFrame| {
                count += 1;
                held.push_back(f);
                if held.len() > HELD {
                    held.pop_front();
                }
            };
            while let Some(p) = demuxer.read_packet().unwrap_or_else(|e| panic!("{e}")) {
                if p.stream_index == stream.index {
                    dec.send_packet(&p).unwrap_or_else(|e| panic!("{e}"));
                    while let Some(f) = dec.receive_frame().unwrap_or_else(|e| panic!("{e}")) {
                        take(f);
                    }
                }
            }
            dec.send_eof().unwrap_or_else(|e| panic!("{e}"));
            while let Some(f) = dec.receive_frame().unwrap_or_else(|e| panic!("{e}")) {
                take(f);
            }
            let _ = tx.send(Some(count));
        });
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Some(n)) => assert!(n > 0, "{name}: no frames"),
            Ok(None) => {}
            Err(_) => panic!("{name}: decoding stalled while {HELD} frames were held"),
        }
    }
}

#[test]
fn shared_gpu_context_is_reused() {
    let (a, b) = match (
        platform_windows::GpuContext::shared(),
        platform_windows::GpuContext::shared(),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("SKIPPED: no D3D11 device: {e}");
            return;
        }
    };
    use platform_windows::windows::core::Interface;
    assert!(!a.is_lost());
    assert_eq!(a.device().as_raw(), b.device().as_raw());
}

/// A stream like `h264-aac.mp4` but whose `avcC` carries the SPS of a level
/// 6.0, 16-reference 3840x2160 stream (x264; the same fields as the file of
/// ADR 0025). Only opened, never decoded.
fn uhd_level_6_stream() -> engine_media::StreamInfo {
    const SPS: [u8; 28] = [
        0x67, 0x64, 0x00, 0x3c, 0xac, 0x76, 0x11, 0x00, 0xf0, 0x01, 0x0f, 0xb0, 0x11, 0x00, 0x00,
        0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x0f, 0x08, 0x04, 0x18, 0x46,
    ];
    let demuxer = open_file(fixture("h264-aac.mp4")).unwrap_or_else(|e| panic!("{e}"));
    let mut stream = demuxer
        .streams()
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
        .unwrap_or_else(|| panic!("no video"));
    let mut avcc = vec![1, 0x64, 0x00, 0x3c, 0xFF, 0xE1];
    avcc.extend_from_slice(&(SPS.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&SPS);
    avcc.extend_from_slice(&[1, 0, 4, 0x68, 0xeb, 0xe3, 0xcb]);
    stream.codec.extra_data = Some(avcc.into());
    if let engine_media::MediaParams::Video(v) = &mut stream.codec.params {
        v.width = 3840;
        v.height = 2160;
    }
    stream
}

/// The Microsoft decoder accepts such a stream on DXVA and decodes it with
/// corrupted, run-to-run different pictures; it must go to the software
/// decoder instead (ADR 0025).
#[test]
fn h264_beyond_level_5_2_picture_buffer_avoids_hardware() {
    let stream = uhd_level_6_stream();
    let mut registries = vec![("own device", registry())];
    registries.extend(gpu_registry().map(|r| ("shared device", r)));
    for (what, r) in registries {
        match r.open_video(&stream, &options(HardwarePolicy::Require, None)) {
            Ok(o) => panic!("{what}: opened on {} despite the DPB", o.backend),
            Err(e) => assert!(
                e.to_string().contains("level 5.2"),
                "{what}: unexpected error {e}"
            ),
        }
        let opened = r
            .open_video(&stream, &options(HardwarePolicy::Prefer, None))
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(opened.kind, BackendKind::Software, "{what}");
        assert_eq!(opened.backend, "media-foundation", "{what}");
    }
}
