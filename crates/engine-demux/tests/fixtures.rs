//! Integration tests against real files produced by FFmpeg
//! (see `scripts/gen-fixtures.sh`). Expected values were cross-checked with
//! `ffprobe` when the fixtures were generated.

use std::path::PathBuf;
use std::time::Duration;

use engine_demux::{Demuxer, open_file};
use engine_media::{CodecId, ContainerFormat, MediaType, Packet, PcmEncoding, TagKey};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn open(name: &str) -> Box<dyn Demuxer> {
    match open_file(fixture(name)) {
        Ok(d) => d,
        Err(e) => panic!("{name}: {e}"),
    }
}

fn read_all(d: &mut dyn Demuxer) -> Vec<Packet> {
    let mut out = Vec::new();
    loop {
        match d.read_packet() {
            Ok(Some(p)) => out.push(p),
            Ok(None) => return out,
            Err(e) => panic!("read_packet failed: {e}"),
        }
    }
}

fn of_stream(packets: &[Packet], index: usize) -> Vec<&Packet> {
    packets.iter().filter(|p| p.stream_index == index).collect()
}

fn secs(p: &Packet) -> f64 {
    p.pts_timestamp().map_or(f64::NAN, |t| t.as_secs_f64())
}

fn assert_close(actual: Option<Duration>, expected_ms: u64) {
    let a = actual.map(|d| d.as_millis() as i64);
    assert!(
        a.is_some_and(|a| (a - expected_ms as i64).abs() <= 2),
        "duration {a:?} ms, expected ~{expected_ms} ms"
    );
}

#[test]
fn wav_pcm() {
    let mut d = open("sine-8k-s16.wav");
    assert_eq!(d.format(), ContainerFormat::Wav);
    let s = &d.streams()[0];
    assert_eq!(s.codec.codec, CodecId::Pcm(PcmEncoding::S16Le));
    assert_eq!(
        s.codec.audio().map(|a| (a.sample_rate, a.channels)),
        Some((8000, 2))
    );
    assert_eq!(d.tags().get(&TagKey::Title), Some("Fixture Tone"));
    assert_close(d.duration(), 1000);
    let packets = read_all(&mut *d);
    let bytes: usize = packets.iter().map(|p| p.data.len()).sum();
    assert_eq!(bytes, 8000 * 4);
}

#[test]
fn mp4_h264_aac() {
    let mut d = open("h264-aac.mp4");
    assert_eq!(d.format(), ContainerFormat::Mp4);
    assert_eq!(d.tags().get(&TagKey::Title), Some("Fixture MP4"));
    assert_close(d.duration(), 1000);

    let streams = d.streams().to_vec();
    assert_eq!(streams.len(), 2);
    let v = &streams[0];
    assert_eq!(v.codec.codec, CodecId::H264);
    assert_eq!(v.codec.video().map(|v| (v.width, v.height)), Some((64, 48)));
    assert_eq!(v.frame_rate.map(|r| (r.num(), r.den())), Some((25, 1)));
    assert!(
        v.codec.extra_data.as_deref().is_some_and(|x| x[0] == 1),
        "avcC version 1"
    );
    let a = &streams[1];
    assert_eq!(a.codec.codec, CodecId::Aac);
    assert_eq!(a.codec.profile.as_deref(), Some("LC"));
    assert_eq!(
        a.codec.audio().map(|a| (a.sample_rate, a.channels)),
        Some((44100, 1))
    );
    // Edit list trims AAC priming: presented duration is exactly 1 s.
    assert_close(a.duration_as(), 1000);

    let packets = read_all(&mut *d);
    let video = of_stream(&packets, 0);
    let audio = of_stream(&packets, 1);
    assert_eq!(video.len(), 25);
    assert_eq!(audio.len(), 45);
    assert_eq!(video.iter().filter(|p| p.is_keyframe).count(), 3);
    // B-frames: decode order differs from presentation order, but DTS is
    // strictly increasing and never after PTS.
    assert!(video.windows(2).all(|w| w[0].dts < w[1].dts));
    assert!(video.iter().all(|p| p.dts <= p.pts));
    assert!(video.windows(2).any(|w| w[0].pts > w[1].pts));
    // Priming: the first AAC packet starts before zero.
    assert_eq!(audio[0].pts, Some(-1024));
}

#[test]
fn mkv_hevc_mp3() {
    let mut d = open("hevc-mp3.mkv");
    assert_eq!(d.format(), ContainerFormat::Matroska);
    assert_eq!(d.tags().get(&TagKey::Title), Some("Fixture MKV"));
    assert_close(d.duration(), 1025);
    let streams = d.streams().to_vec();
    assert_eq!(streams[0].codec.codec, CodecId::Hevc);
    assert_eq!(streams[0].codec.profile.as_deref(), Some("Main"));
    assert_eq!(streams[1].codec.codec, CodecId::Mp3);
    assert_eq!(streams[1].media_type, MediaType::Audio);
    // Per-track DURATION tags written by FFmpeg are used.
    assert_close(streams[0].duration_as(), 1000);

    let packets = read_all(&mut *d);
    assert_eq!(of_stream(&packets, 0).len(), 25);
    assert_eq!(of_stream(&packets, 1).len(), 40);
    // CodecDelay (MP3 encoder delay) is subtracted: the first frame starts before 0.
    assert_eq!(of_stream(&packets, 1)[0].pts, Some(-25));
}

#[test]
fn mkv_live_unknown_size_without_cues() {
    let mut d = open("h264-aac-live.mkv");
    assert_eq!(d.streams().len(), 2);
    assert_eq!(d.duration(), None, "live files carry no duration");
    let packets = read_all(&mut *d);
    assert_eq!(of_stream(&packets, 0).len(), 25);
    assert_eq!(of_stream(&packets, 1).len(), 45);
}

/// After a seek, the first video packet must be a keyframe at or before the
/// target, and close to it (the fixtures have a keyframe every 0.4 s).
fn check_seek(name: &str) {
    let mut d = open(name);
    let video = d
        .streams()
        .iter()
        .position(|s| s.media_type == MediaType::Video);
    for target_ms in [0u64, 500, 900, 300] {
        let target = Duration::from_millis(target_ms);
        if let Err(e) = d.seek(target) {
            panic!("{name}: seek to {target_ms} ms failed: {e}");
        }
        let packets = read_all(&mut *d);
        assert!(
            !packets.is_empty(),
            "{name}: no packets after seek to {target_ms} ms"
        );
        if let Some(v) = video {
            let first = of_stream(&packets, v)[0];
            let t = secs(first);
            assert!(
                first.is_keyframe,
                "{name}: first video packet after seek is not a keyframe"
            );
            let target_s = target_ms as f64 / 1000.0;
            assert!(
                t <= target_s + 1e-6,
                "{name}: landed at {t}s, after target {target_s}s"
            );
            assert!(
                t > target_s - 0.45,
                "{name}: landed at {t}s, too far before {target_s}s"
            );
        }
    }
    d.seek(Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(
        read_all(&mut *d).is_empty(),
        "{name}: packets after seeking past the end"
    );
}

#[test]
fn seek_mp4() {
    check_seek("h264-aac.mp4");
}

#[test]
fn seek_mkv_with_cues() {
    check_seek("hevc-mp3.mkv");
}

#[test]
fn seek_wav() {
    check_seek("sine-8k-s16.wav");
}

#[test]
fn seek_mkv_without_cues_scans_clusters() {
    let mut d = open("h264-aac-live.mkv");
    for target_ms in [0u64, 500, 900] {
        d.seek(Duration::from_millis(target_ms))
            .unwrap_or_else(|e| panic!("{e}"));
        let packets = read_all(&mut *d);
        let first = of_stream(&packets, 0)[0];
        assert!(first.is_keyframe);
        assert!(secs(first) <= target_ms as f64 / 1000.0 + 1e-6);
    }
}

/// Expected audio of a fixture: codec, sample rate, extra-data prefix.
type Audio = Option<(CodecId, u32, &'static [u8])>;

/// Codec, picture size, audio format and extra data of each stream of the
/// WebM/Matroska/MP4 fixtures with VP8, VP9 and AV1.
#[test]
fn vp8_vp9_av1_fixtures() {
    // (file, container, video codec, audio codec + rate, audio extra-data prefix)
    let cases: [(&str, ContainerFormat, CodecId, Audio); 4] = [
        (
            "vp9-opus.webm",
            ContainerFormat::WebM,
            CodecId::Vp9,
            Some((CodecId::Opus, 48_000, b"OpusHead")),
        ),
        (
            "vp8-vorbis.webm",
            ContainerFormat::WebM,
            CodecId::Vp8,
            Some((CodecId::Vorbis, 44_100, &[2])),
        ),
        (
            "av1-flac.mkv",
            ContainerFormat::Matroska,
            CodecId::Av1,
            Some((CodecId::Flac, 44_100, b"fLaC")),
        ),
        ("av1.mp4", ContainerFormat::Mp4, CodecId::Av1, None),
    ];
    for (name, format, video, audio) in cases {
        let mut d = open(name);
        assert_eq!(d.format(), format, "{name}");
        let streams = d.streams().to_vec();
        let v = &streams[0];
        assert_eq!(v.codec.codec, video, "{name}");
        assert_eq!(
            v.codec.video().map(|v| (v.width, v.height)),
            Some((64, 48)),
            "{name}"
        );
        if video == CodecId::Av1 {
            // av1C: marker/version byte 0x81.
            assert_eq!(
                v.codec.extra_data.as_deref().and_then(|x| x.first()),
                Some(&0x81)
            );
        }
        match audio {
            Some((codec, rate, prefix)) => {
                let a = &streams[1];
                assert_eq!(a.codec.codec, codec, "{name}");
                assert_eq!(
                    a.codec.audio().map(|a| (a.sample_rate, a.channels)),
                    Some((rate, 2)),
                    "{name}"
                );
                let extra = a.codec.extra_data.as_deref().unwrap_or_default();
                assert!(extra.starts_with(prefix), "{name}: extra data {extra:02x?}");
            }
            None => assert_eq!(streams.len(), 1, "{name}"),
        }
        let packets = read_all(&mut *d);
        assert_eq!(of_stream(&packets, 0).len(), 25, "{name}");
        assert!(of_stream(&packets, 0)[0].is_keyframe, "{name}");
    }
}

#[test]
fn seek_webm_and_av1() {
    check_seek("vp9-opus.webm");
    check_seek("vp8-vorbis.webm");
    check_seek("av1-flac.mkv");
    check_seek("av1.mp4");
}

/// Matroska DiscardPadding reaches the last packet of the stream only:
/// 648 samples at 48 kHz for Opus, 508 at 44.1 kHz for Vorbis.
#[test]
fn mkv_discard_padding_on_the_last_packet() {
    for (name, ns) in [
        ("vp9-opus.webm", 13_500_000),
        ("vp8-vorbis.webm", 11_519_274),
    ] {
        let mut d = open(name);
        let packets = read_all(&mut *d);
        let audio = of_stream(&packets, 1);
        let Some((last, rest)) = audio.split_last() else {
            panic!("{name}: no audio");
        };
        assert!(rest.iter().all(|p| p.discard_padding.is_zero()), "{name}");
        assert_eq!(last.discard_padding, Duration::from_nanos(ns), "{name}");
    }
}
