//! The facade opens real files with the platform's decoders.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use cadence::{AudioMode, HardwarePolicy, Player, PlayerConfig, PlayerState, Rotation};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn silent() -> PlayerConfig {
    PlayerConfig {
        audio: AudioMode::Disabled,
        ..PlayerConfig::default()
    }
}

#[test]
fn missing_file_is_an_error() {
    assert!(Player::open_with(fixture("does-not-exist.mp4"), silent()).is_err());
}

/// Needs a video decoder for H.264, which only the platform crates provide
/// today (Windows: Media Foundation).
#[cfg(windows)]
#[test]
fn plays_h264_to_the_end_with_gpu_frames() {
    let mut p = match Player::open_with(fixture("h264-aac.mp4"), silent()) {
        Ok(p) => p,
        Err(e) => panic!("open: {e}"),
    };
    assert_eq!(p.video_size(), Some((64, 48)));
    assert!(p.play().is_ok());
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut gpu_frames = 0;
    let mut last = None;
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline, "did not finish");
        if p.update()
            && let Some(f) = p.current_frame()
        {
            if cadence::d3d11_texture(f).is_some() {
                gpu_frames += 1;
            }
            last = f.pts_timestamp();
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let Some(decoder) = p.video_decoder() else {
        panic!("no video decoder");
    };
    println!("{decoder}; gpu frames {gpu_frames}, stats {:?}", p.stats());
    let backend = Some(decoder.backend);
    assert_eq!(
        (decoder.packets, decoder.frames, decoder.errors),
        (25, 25, 0)
    );
    assert_eq!(decoder.pixel_format, Some(cadence::PixelFormat::Nv12));
    assert_eq!(
        decoder.gpu_frames,
        Some(p.gpu().is_some() && decoder.kind == cadence::BackendKind::Hardware)
    );
    assert!(last.is_some_and(|t| (t.as_secs_f64() - 0.96).abs() < 1e-6));
    if p.gpu().is_some() && backend == Some("media-foundation-d3d11") {
        assert!(gpu_frames > 0);
    }
}

/// GPU and CPU conversion agree on a real decoded frame.
#[cfg(windows)]
#[test]
fn bgra_conversion_gpu_matches_cpu() {
    use cadence::FrameConverter;
    let mut p = match Player::open_with(fixture("h264-aac.mp4"), silent()) {
        Ok(p) => p,
        Err(e) => panic!("open: {e}"),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.current_frame().is_none() {
        assert!(Instant::now() < deadline, "no frame");
        p.update();
        std::thread::sleep(Duration::from_millis(4));
    }
    let Some(frame) = p.current_frame().cloned() else {
        return;
    };
    let mut gpu = FrameConverter::new(&p);
    let mut cpu = FrameConverter::cpu_only();
    let a = gpu
        .convert(&frame, None, Rotation::None, (1000, 1000))
        .unwrap_or_else(|e| panic!("{e}"));
    let b = cpu
        .convert(&frame, None, Rotation::None, (1000, 1000))
        .unwrap_or_else(|e| panic!("{e}"));
    // Native size: no upscaling.
    assert_eq!((a.width, a.height), (64, 48));
    assert_eq!((b.width, b.height), (64, 48));
    println!("converter on GPU: {}", gpu.uses_gpu());
    // Same colours overall: the average of each channel agrees within a
    // few levels (exact colours are checked on flat frames in
    // video-renderer's tests; on a real picture filtering shifts averages).
    // (Pixel by pixel they differ at sharp edges, because the GPU filters
    // chroma while the CPU takes the nearest sample.)
    for c in 0..3 {
        let avg =
            |d: &[u8]| d.chunks(4).map(|p| f64::from(p[c])).sum::<f64>() / (d.len() / 4) as f64;
        let (ga, ca) = (avg(&a.data), avg(&b.data));
        assert!(
            (ga - ca).abs() < 8.0,
            "channel {c}: gpu {ga:.1} cpu {ca:.1}"
        );
    }
    let total: u64 = a
        .data
        .iter()
        .zip(&b.data)
        .map(|(x, y)| u64::from(x.abs_diff(*y)))
        .sum();
    let mean = total as f64 / a.data.len() as f64;
    println!("mean per-byte difference gpu vs cpu: {mean:.2}");
    assert!(mean < 16.0, "mean difference {mean}");
    // Downscaled output keeps the aspect.
    let small = gpu
        .convert(&frame, None, Rotation::None, (32, 100))
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!((small.width, small.height), (32, 24));
    assert_eq!(small.data.len(), 32 * 24 * 4);
}

/// VP9, VP8 and AV1 play through the facade with Media Foundation (the
/// audio streams have no decoder yet and are skipped with a warning).
#[cfg(windows)]
#[test]
fn plays_vp9_vp8_and_av1_to_the_end() {
    for name in [
        "vp9-opus.webm",
        "vp8-vorbis.webm",
        "av1-flac.mkv",
        "av1.mp4",
    ] {
        let mut p = match Player::open_with(fixture(name), silent()) {
            Ok(p) => p,
            Err(e) => {
                // Machines without the Store codec extensions.
                eprintln!("SKIPPED {name}: {e}");
                continue;
            }
        };
        assert!(p.play().is_ok());
        let deadline = Instant::now() + Duration::from_secs(10);
        while p.state() != PlayerState::Ended {
            assert!(Instant::now() < deadline, "{name}: did not finish");
            p.update();
            std::thread::sleep(Duration::from_millis(4));
        }
        let Some(decoder) = p.video_decoder() else {
            panic!("{name}: no video decoder");
        };
        println!("{name}: {decoder}");
        assert_eq!((decoder.frames, decoder.errors), (25, 0), "{name}");
        let shown = p.stats().frames_shown + p.stats().frames_dropped;
        assert_eq!(shown, 25, "{name}: {:?}", p.stats());
    }
}

/// Without hardware decoding, AV1, VP9 and VP8 use the pure-Rust decoders, which
/// need no system codec packages; frames arrive in system memory as planar
/// YUV.
#[test]
fn software_av1_vp9_and_vp8_use_the_rust_decoders() {
    for (name, backend) in [
        ("av1-flac.mkv", "rav1d"),
        ("av1.mp4", "rav1d"),
        ("vp9-opus.webm", "vp9-mt"),
        ("vp8-vorbis.webm", "vp8-decoder"),
    ] {
        let config = PlayerConfig {
            hardware: HardwarePolicy::Disable,
            ..silent()
        };
        let mut p = Player::open_with(fixture(name), config).unwrap_or_else(|e| panic!("{e}"));
        assert!(p.play().is_ok());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut checked = false;
        while p.state() != PlayerState::Ended {
            assert!(Instant::now() < deadline, "{name}: did not finish");
            p.update();
            if let Some(f) = p.current_frame() {
                assert_eq!(f.format, cadence::PixelFormat::Yuv420p, "{name}");
                assert!(!f.is_gpu(), "{name}");
                checked = true;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        assert!(checked, "{name}: no frame shown");
        let Some(decoder) = p.video_decoder() else {
            panic!("{name}: no video decoder");
        };
        assert_eq!(decoder.backend, backend, "{name}");
        assert_eq!((decoder.frames, decoder.errors), (25, 0), "{name}");
    }
}

/// ProRes decodes in software only; its 10-bit 4:2:2 frames reach the
/// application as such.
#[test]
fn plays_prores_to_the_end() {
    let mut p =
        Player::open_with(fixture("prores-hq.mov"), silent()).unwrap_or_else(|e| panic!("{e}"));
    assert!(p.play().is_ok());
    let deadline = Instant::now() + Duration::from_secs(10);
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline, "did not finish");
        p.update();
        if let Some(f) = p.current_frame() {
            assert_eq!(f.format, cadence::PixelFormat::Yuv422p10);
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let Some(decoder) = p.video_decoder() else {
        panic!("no video decoder");
    };
    assert_eq!(decoder.backend, "oxideav-prores");
    assert_eq!((decoder.frames, decoder.errors), (5, 0));
}

/// Portrait video stored as landscape frames with a display rotation
/// (MP4 track matrix, Matroska projection roll) is converted upright, and
/// the GPU turns it the same way as the CPU.
#[cfg(windows)]
#[test]
fn rotated_video_is_converted_upright() {
    use cadence::FrameConverter;
    for (name, rotation) in [
        ("h264-rot90.mp4", Rotation::Cw90),
        ("h264-rot270.mkv", Rotation::Cw270),
    ] {
        let mut p = match Player::open_with(fixture(name), silent()) {
            Ok(p) => p,
            Err(e) => panic!("{name}: open: {e}"),
        };
        assert_eq!(p.video_rotation(), rotation, "{name}");
        // The frames are not turned; what is shown is.
        assert_eq!(p.video_size(), Some((64, 48)), "{name}");
        assert_eq!(p.display_aspect(), Some(48.0 / 64.0), "{name}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.current_frame().is_none() {
            assert!(Instant::now() < deadline, "{name}: no frame");
            p.update();
            std::thread::sleep(Duration::from_millis(4));
        }
        let Some(frame) = p.current_frame().cloned() else {
            return;
        };
        let aspect = p.display_aspect();
        let mut gpu = FrameConverter::new(&p);
        let mut cpu = FrameConverter::cpu_only();
        let convert = |c: &mut FrameConverter, max| {
            c.convert(&frame, aspect, rotation, max)
                .unwrap_or_else(|e| panic!("{name}: {e}"))
        };
        let (a, b) = (
            convert(&mut gpu, (1000, 1000)),
            convert(&mut cpu, (1000, 1000)),
        );
        assert_eq!((a.width, a.height), (48, 64), "{name}");
        assert_eq!((b.width, b.height), (48, 64), "{name}");
        // Turned the wrong way, the picture would differ everywhere.
        let total: u64 = a
            .data
            .iter()
            .zip(&b.data)
            .map(|(x, y)| u64::from(x.abs_diff(*y)))
            .sum();
        let mean = total as f64 / a.data.len() as f64;
        println!("{name}: gpu {}, mean difference {mean:.2}", gpu.uses_gpu());
        assert!(mean < 16.0, "{name}: mean difference {mean}");
        let small = convert(&mut gpu, (100, 32));
        assert_eq!((small.width, small.height), (24, 32), "{name}");
    }
}

/// ProRes 4444 alpha reaches the BGRA image on both converters: the CPU
/// path converts it, the GPU path fills it in after the video processor.
#[test]
fn prores_alpha_survives_conversion() {
    use cadence::FrameConverter;
    let name = "prores-4444.mov";
    let mut p = match Player::open_with(fixture(name), silent()) {
        Ok(p) => p,
        Err(e) => panic!("{name}: open: {e}"),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.current_frame().is_none() {
        assert!(Instant::now() < deadline, "{name}: no frame");
        p.update();
        std::thread::sleep(Duration::from_millis(4));
    }
    let Some(frame) = p.current_frame().cloned() else {
        return;
    };
    let alphas: Vec<Vec<u8>> = [FrameConverter::new(&p), FrameConverter::cpu_only()]
        .into_iter()
        .map(|mut c| {
            let out = c
                .convert(&frame, None, Rotation::None, (48, 32))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((out.width, out.height), (48, 32));
            out.data.as_chunks::<4>().0.iter().map(|p| p[3]).collect()
        })
        .collect();
    assert_eq!(alphas[0], alphas[1], "GPU and CPU alpha differ");
    let a = &alphas[1];
    // The fixture's alpha runs from transparent to opaque.
    assert_eq!((a.iter().min(), a.iter().max()), (Some(&0), Some(&255)));
    assert!(a.iter().filter(|&&v| v != 0 && v != 255).count() > 100);
}

/// The audio track API reaches through the facade: listing, choosing by
/// language at open, switching while playing.
#[cfg(windows)]
#[test]
fn audio_tracks_switch_through_the_facade() {
    use cadence::{AudioTrack, PipelineError, PlayerError, PlayerEvent};

    let silent_player = Player::open_with(fixture("multi-audio.mp4"), silent());
    let Ok(mut p) = silent_player else {
        panic!("open failed");
    };
    let tracks: &[AudioTrack] = p.audio_tracks();
    assert_eq!(
        tracks.iter().map(|t| t.label()).collect::<Vec<_>>(),
        [
            "eng · English Stereo · AAC 2ch",
            "rus · Russian Mono · AAC 1ch"
        ]
    );
    assert!(matches!(
        p.select_audio_track(2),
        Err(PlayerError::Pipeline(PipelineError::NoAudio))
    ));

    let config = PlayerConfig {
        audio_language: Some("rus".into()),
        ..PlayerConfig::default()
    };
    let mut p = match Player::open_with(fixture("multi-audio.mkv"), config) {
        Ok(p) => p,
        Err(e) => panic!("{e}"),
    };
    if !p.has_audio_output() {
        eprintln!("no audio device: skipped");
        return;
    }
    assert_eq!(p.audio_track(), Some(2));
    assert!(p.play().is_ok());
    assert!(p.select_audio_track(1).is_ok());
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut changed = Vec::new();
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline, "did not end");
        p.update();
        changed.extend(
            std::iter::from_fn(|| p.poll_event()).filter_map(|e| match e {
                PlayerEvent::AudioTrackChanged(id) => Some(id),
                _ => None,
            }),
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    assert_eq!(changed, [1]);
    assert_eq!(p.audio_track(), Some(1));
}

/// So that an application can drop a player on a thread of its choosing.
#[test]
fn players_can_move_to_another_thread() {
    fn assert_send<T: Send>() {}
    assert_send::<Player>();
}

/// Bytes of a file, 512 at a time, until the test stops the disk: from then
/// on reads block until `gate`'s sender is gone.
struct Stalling {
    data: std::io::Cursor<Vec<u8>>,
    stalled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    blocked: std::sync::mpsc::Sender<()>,
    gate: std::sync::mpsc::Receiver<()>,
}

impl std::io::Read for Stalling {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.stalled.load(std::sync::atomic::Ordering::Acquire) {
            let _ = self.blocked.send(());
            let _ = self.gate.recv();
        }
        let n = buf.len().min(512);
        self.data.read(&mut buf[..n])
    }
}

impl std::io::Seek for Stalling {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.data.seek(to)
    }
}

impl cadence::MediaSource for Stalling {
    fn byte_len(&self) -> Option<u64> {
        self.data.byte_len()
    }
}

/// The whole engine with the platform's decoders: a blocked read does not
/// hold up dropping the player.
#[cfg(windows)]
#[test]
fn drops_at_once_while_the_disk_does_not_answer() {
    let data = std::fs::read(fixture("h264-long-subs.mkv")).unwrap_or_else(|e| panic!("{e}"));
    let stalled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (blocked_tx, blocked) = std::sync::mpsc::channel();
    let (gate, gate_rx) = std::sync::mpsc::channel::<()>();
    let source = cadence::Source::once(Box::new(Stalling {
        data: std::io::Cursor::new(data),
        stalled: stalled.clone(),
        blocked: blocked_tx,
        gate: gate_rx,
    }));
    let config = PlayerConfig {
        packet_queue: 2,
        ..silent()
    };
    let mut p = Player::open_with(source, config).unwrap_or_else(|e| panic!("{e}"));
    assert!(p.play().is_ok());
    let deadline = Instant::now() + Duration::from_secs(10);
    while p.position() < Duration::from_millis(200) || blocked.try_recv().is_err() {
        assert!(Instant::now() < deadline, "no read was blocked");
        p.update();
        if p.position() >= Duration::from_millis(200) {
            stalled.store(true, std::sync::atomic::Ordering::Release);
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    assert!(p.current_frame().is_some());
    let start = Instant::now();
    drop(p);
    let took = start.elapsed();
    println!("dropped in {took:?}");
    assert!(took < Duration::from_millis(300), "{took:?}");
    drop(gate);
}

/// Every view mode gives the same size and picture on the GPU and the CPU.
#[cfg(windows)]
#[test]
fn views_gpu_match_cpu() {
    use cadence::{
        Camera, Eye, FrameConverter, FrameData, PixelFormat, Plane, Projection, Rational,
        StereoLayout, VideoFrame, ViewMode,
    };
    let p = match Player::open_with(fixture("h264-aac.mp4"), silent()) {
        Ok(p) => p,
        Err(e) => panic!("open: {e}"),
    };
    let (w, h) = (512u32, 256u32);
    let frame = VideoFrame {
        pts: Some(0),
        time_base: Rational::NANOSECOND,
        width: w,
        height: h,
        format: PixelFormat::Nv12,
        color: Default::default(),
        data: FrameData::Cpu(vec![
            Plane {
                data: (0..w * h)
                    .map(|i| (40 + (i % w) / 4 + (i / w) / 4) as u8)
                    .collect(),
                stride: w as usize,
            },
            Plane {
                data: [100u8, 150].repeat((w * h / 4) as usize),
                stride: w as usize,
            },
        ]),
    };
    let mut gpu = FrameConverter::new(&p);
    let mut cpu = FrameConverter::cpu_only();
    let on_gpu = gpu.uses_gpu();
    let max = (200, 100);
    let sizes = [
        (Projection::Flat, StereoLayout::Mono, (200, 100)),
        (Projection::Flat, StereoLayout::SideBySide, (100, 100)),
        (Projection::Flat, StereoLayout::HalfSideBySide, (200, 100)),
        (Projection::Flat, StereoLayout::TopBottom, (200, 50)),
        (Projection::Flat, StereoLayout::HalfTopBottom, (200, 100)),
        (
            Projection::HalfEquirectangular,
            StereoLayout::SideBySide,
            max,
        ),
        (Projection::Equirectangular, StereoLayout::TopBottom, max),
        (
            Projection::Fisheye { fov: 200.0 },
            StereoLayout::SideBySide,
            max,
        ),
    ];
    for (projection, layout, size) in sizes {
        for eye in [Eye::Left, Eye::Right] {
            for rotation in [Rotation::None, Rotation::Cw180] {
                let view = ViewMode {
                    projection,
                    layout,
                    eye,
                    camera: Camera::default().turned(20.0, 10.0),
                };
                let convert = |c: &mut FrameConverter| {
                    c.set_view(view);
                    c.convert(&frame, None, rotation, max)
                        .unwrap_or_else(|e| panic!("{view:?}: {e}"))
                };
                let (a, b) = (convert(&mut gpu), convert(&mut cpu));
                assert_eq!((a.width, a.height), size, "{view:?}");
                assert_eq!((b.width, b.height), size, "{view:?}");
                assert_eq!(a.data.len(), b.data.len());
                let total: u64 = a
                    .data
                    .iter()
                    .zip(&b.data)
                    .map(|(x, y)| u64::from(x.abs_diff(*y)))
                    .sum();
                let mean = total as f64 / a.data.len() as f64;
                assert!(mean < 2.0, "{view:?} {rotation:?}: mean difference {mean}");
            }
        }
    }
    assert_eq!(gpu.uses_gpu(), on_gpu, "the GPU path failed");
}
