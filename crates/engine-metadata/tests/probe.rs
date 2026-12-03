use std::path::PathBuf;

use engine_media::ContainerFormat;
use engine_metadata::{ProbeOptions, probe_file};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

#[test]
fn header_probe_reports_overall_bitrate() {
    let info = probe_file(fixture("h264-aac.mp4"), ProbeOptions::default())
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(info.format, ContainerFormat::Mp4);
    assert!(info.stats.is_none());
    // ffprobe reports 138800 b/s for this file.
    assert_eq!(info.bit_rate.map(|b| b / 100), Some(1388));
}

#[test]
fn scan_fills_missing_stream_fields() {
    let fast = probe_file(fixture("h264-aac-live.mkv"), ProbeOptions::default())
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(fast.duration.is_none());
    assert!(fast.streams.iter().all(|s| s.duration.is_none()));

    let full = probe_file(
        fixture("h264-aac-live.mkv"),
        ProbeOptions { scan_packets: true },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let stats = full.stats.as_deref().unwrap_or_default();
    assert_eq!(
        stats.iter().map(|s| s.packets).collect::<Vec<_>>(),
        vec![25, 45]
    );
    assert_eq!(stats[0].keyframes, 3);
    assert!(
        full.streams
            .iter()
            .all(|s| s.duration.is_some() && s.codec.bit_rate.is_some())
    );
    assert!(full.duration.is_some_and(|d| d.as_millis() >= 1000));
}

#[test]
fn missing_file_is_an_io_error() {
    let r = probe_file(fixture("does-not-exist.mp4"), ProbeOptions::default());
    assert!(matches!(r, Err(engine_metadata::ProbeError::Io(_))));
}
