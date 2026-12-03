//! The facade opens real files with the platform's decoders.

use std::path::PathBuf;
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use cadence::PlayerState;
use cadence::{AudioMode, Options, Player};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn silent() -> Options {
    Options {
        audio: AudioMode::Disabled,
        ..Options::default()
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
        if p.update() {
            if let Some(f) = p.current_frame() {
                if cadence::d3d11_texture(f).is_some() {
                    gpu_frames += 1;
                }
                last = f.pts_timestamp();
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let backend = p.video_stream().map(|s| s.backend);
    println!(
        "backend {backend:?}, gpu frames {gpu_frames}, stats {:?}",
        p.stats()
    );
    assert!(last.is_some_and(|t| (t.as_secs_f64() - 0.96).abs() < 1e-6));
    if p.gpu().is_some() && backend == Some("media-foundation-d3d11") {
        assert!(gpu_frames > 0);
    }
}
