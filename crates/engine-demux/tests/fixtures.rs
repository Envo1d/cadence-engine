//! Integration tests against real files produced by FFmpeg
//! (see `scripts/gen-fixtures.sh`). Expected values were cross-checked with
//! `ffprobe` when the fixtures were generated.

use std::path::PathBuf;
use std::time::Duration;

use engine_core::{
    ColorInfo, ColorPrimaries, ColorRange, ContentLightLevel, MasteringDisplay, MatrixCoefficients,
    Rational, TransferFunction,
};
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
    // CodecDelay (MP3 encoder delay, 1105 samples): the first packet starts
    // exactly at -25.057 ms, so it is stamped in nanoseconds.
    let audio = of_stream(&packets, 1);
    assert_eq!(audio[0].time_base, Rational::NANOSECOND);
    assert_eq!(audio[0].pts, Some(-25_056_689));
    // Later packets keep the file's millisecond ticks.
    assert_eq!(audio[1].time_base, streams[1].time_base);
    assert_eq!(audio[1].pts, Some(1));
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
    // A seek before the first frame lands on the first frame.
    let video_start = video
        .and_then(|v| {
            let s = &d.streams()[v];
            s.time_base.ticks_to_duration(s.start_time?.max(0))
        })
        .map_or(0.0, |t| t.as_secs_f64());
    // 780 ms: the keyframe at 0.8 s is decoded before the B-frame shown at
    // 0.76 s (h264-aac.mp4), so it must not be chosen.
    for target_ms in [0u64, 500, 900, 300, 780] {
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
                t <= target_s.max(video_start) + 1e-6,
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
fn mp4_ipcm() {
    // FFmpeg stores PCM in MP4 as `ipcm` with one sample per audio frame
    // (3200 here); the demuxer packs them per chunk instead.
    let mut d = open("h264-ipcm.mp4");
    let s = &d.streams()[1];
    assert_eq!(s.media_type, MediaType::Audio);
    assert_eq!(s.codec.codec, CodecId::Pcm(PcmEncoding::S16Le));
    assert_eq!(
        s.codec
            .audio()
            .map(|a| (a.sample_rate, a.channels, a.bits_per_sample)),
        Some((8000, 2, Some(16)))
    );
    assert_close(s.duration_as(), 400);
    let packets = read_all(&mut *d);
    let audio = of_stream(&packets, 1);
    assert!(audio.len() < 10, "{} audio packets", audio.len());
    let bytes: usize = audio.iter().map(|p| p.data.len()).sum();
    assert_eq!(bytes, 3200 * 4);
    // Packets are contiguous on the audio timeline.
    let mut next = 0;
    for p in &audio {
        assert_eq!(p.pts, Some(next));
        next += p.data.len() as i64 / 4;
    }
}

#[test]
fn seek_mp4() {
    check_seek("h264-aac.mp4");
}

#[test]
fn seek_fragmented_mp4() {
    check_seek("h264-aac-frag.mp4");
    check_seek("h264-aac-frag-moov.mp4");
}

/// Two layouts of the same fragmented content: every sample in `moof`
/// boxes with offsets relative to each `moof`, and the first fragment in
/// `moov` with explicit base offsets. Both give the samples FFmpeg reports.
#[test]
fn fragmented_mp4_samples() {
    let mut layouts = Vec::new();
    for name in ["h264-aac-frag.mp4", "h264-aac-frag-moov.mp4"] {
        let mut d = open(name);
        assert_eq!(d.format(), ContainerFormat::Mp4, "{name}");
        // No `mehd`: the duration comes from the tracks.
        assert_close(d.duration(), 1080);
        let streams = d.streams().to_vec();
        assert_eq!(streams.len(), 2, "{name}");
        assert_eq!(streams[0].packet_count, Some(25), "{name}");
        assert_eq!(streams[1].packet_count, Some(48), "{name}");
        // No edit list: the B-frame delay stays in the video timestamps.
        assert_eq!(streams[0].start_time, Some(1024), "{name}");
        assert_eq!(
            streams[0].frame_rate.map(|r| (r.num(), r.den())),
            Some((25, 1)),
            "{name}"
        );

        let packets = read_all(&mut *d);
        let video = of_stream(&packets, 0);
        let keyframes: Vec<usize> = (0..video.len()).filter(|&i| video[i].is_keyframe).collect();
        assert_eq!(keyframes, [0, 10, 20], "{name}");
        let audio = of_stream(&packets, 1);
        // FFmpeg stretches the first sample to 3840 ticks.
        let pts: Vec<i64> = audio.iter().take(3).filter_map(|p| p.pts).collect();
        assert_eq!(pts, [0, 3840, 4864], "{name}");
        assert_eq!(audio.last().and_then(|p| p.pts), Some(50_944), "{name}");
        // The interleaving follows each file's layout; compare per stream.
        let mut summary: Vec<_> = packets
            .iter()
            .map(|p| (p.stream_index, p.pts, p.dts, p.is_keyframe, p.data.to_vec()))
            .collect();
        summary.sort_by_key(|p| (p.0, p.2));
        layouts.push(summary);
    }
    assert!(layouts[0] == layouts[1], "the two layouts differ");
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

/// Audio packets in order, with no gaps between timestamps.
fn assert_contiguous(name: &str, packets: &[&Packet]) {
    for w in packets.windows(2) {
        assert_eq!(
            w[0].pts.zip(w[0].duration).map(|(p, d)| p + d),
            w[1].pts,
            "{name}: gap between packets"
        );
    }
}

/// Seeks into the middle of an audio-only file: the first packet starts
/// no later than the target and at most `slack_ms` before it.
fn check_audio_seek(name: &str, target_ms: u64, slack_ms: u64) {
    let mut d = open(name);
    let tb = d.streams()[0].time_base;
    let target = tb.duration_to_ticks(Duration::from_millis(target_ms));
    d.seek(Duration::from_millis(target_ms))
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let packets = read_all(&mut *d);
    let Some(first) = packets.iter().find(|p| p.pts.is_some()) else {
        panic!("{name}: no timed packets after seek");
    };
    let pts = first.pts.unwrap_or(0);
    let slack = tb.duration_to_ticks(Duration::from_millis(slack_ms));
    assert!(
        pts <= target && pts + slack >= target,
        "{name}: seek to {target} landed at {pts}"
    );
    d.seek(Duration::ZERO)
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let again = read_all(&mut *d);
    assert_eq!(
        again.first().and_then(|p| p.pts),
        read_all(&mut *open(name)).first().and_then(|p| p.pts)
    );
    d.seek(Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(read_all(&mut *d).is_empty(), "{name}: packets past the end");
}

#[test]
fn native_flac() {
    let mut d = open("sine.flac");
    assert_eq!(d.format(), ContainerFormat::Flac);
    assert_eq!(d.tags().get(&TagKey::Title), Some("Fixture FLAC"));
    assert_eq!(d.tags().get(&TagKey::Artist), Some("Cadence"));
    assert_eq!(d.duration(), Some(Duration::from_secs(1)));
    let s = d.streams()[0].clone();
    assert_eq!(s.codec.codec, CodecId::Flac);
    assert_eq!(
        s.codec
            .audio()
            .map(|a| (a.sample_rate, a.channels, a.bits_per_sample)),
        Some((44_100, 1, Some(16)))
    );
    assert!(
        s.codec
            .extra_data
            .as_deref()
            .is_some_and(|e| e.starts_with(b"fLaC\x80\0\0\x22"))
    );
    let packets = read_all(&mut *d);
    let refs: Vec<&Packet> = packets.iter().collect();
    assert_eq!(packets[0].pts, Some(0));
    assert_contiguous("sine.flac", &refs);
    assert_eq!(
        packets.iter().filter_map(|p| p.duration).sum::<i64>(),
        44_100
    );
    // The frame that contains the target (up to 4608 samples).
    check_audio_seek("sine.flac", 500, 110);
}

#[test]
fn flac_after_an_id3v2_tag() {
    let flac = std::fs::read(fixture("sine.flac")).unwrap_or_else(|e| panic!("{e}"));
    // ID3v2.4 header with a syncsafe size of 300 (2 × 128 + 44) bytes.
    let mut file = b"ID3\x04\0\0\0\0\x02\x2C".to_vec();
    file.extend(std::iter::repeat_n(0u8, 300));
    file.extend(&flac);
    let mut d =
        engine_demux::open(Box::new(std::io::Cursor::new(file))).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(d.format(), ContainerFormat::Flac);
    assert_eq!(
        read_all(&mut *d).len(),
        read_all(&mut *open("sine.flac")).len()
    );
}

#[test]
fn ogg_vorbis() {
    let mut d = open("vorbis.ogg");
    assert_eq!(d.format(), ContainerFormat::Ogg);
    assert_eq!(d.tags().get(&TagKey::Title), Some("Fixture Vorbis"));
    assert_close(d.duration(), 1000);
    let s = d.streams()[0].clone();
    assert_eq!(s.codec.codec, CodecId::Vorbis);
    assert_eq!(
        s.codec.audio().map(|a| (a.sample_rate, a.channels)),
        Some((44_100, 2))
    );
    // Xiph-laced headers, as in Matroska's CodecPrivate.
    assert!(
        s.codec
            .extra_data
            .as_deref()
            .is_some_and(|e| e[0] == 2 && e[3..].starts_with(b"\x01vorbis"))
    );
    let packets = read_all(&mut *d);
    let refs: Vec<&Packet> = packets.iter().collect();
    assert_contiguous("vorbis.ogg", &refs);
    let Some((last, rest)) = packets.split_last() else {
        panic!("no packets");
    };
    assert!(rest.iter().all(|p| p.discard_padding.is_zero()));
    let end = last.pts.unwrap_or(0) + last.duration.unwrap_or(0);
    let padding = (last.discard_padding.as_secs_f64() * 44_100.0).round() as i64;
    assert_eq!(end - padding, 44_100, "granule of the last page");
    // Ogg lands on the page before the target (pages are 100 ms here).
    check_audio_seek("vorbis.ogg", 500, 250);
}

#[test]
fn ogg_opus() {
    let mut d = open("opus.opus");
    assert_eq!(d.format(), ContainerFormat::Ogg);
    assert_eq!(d.tags().get(&TagKey::Title), Some("Fixture Opus"));
    assert_eq!(d.duration(), Some(Duration::from_secs(1)));
    let s = d.streams()[0].clone();
    assert_eq!(s.codec.codec, CodecId::Opus);
    assert!(
        s.codec
            .extra_data
            .as_deref()
            .is_some_and(|e| e.starts_with(b"OpusHead"))
    );
    let packets = read_all(&mut *d);
    let refs: Vec<&Packet> = packets.iter().collect();
    // Pre-skip: playback starts 312 samples into the first packet.
    assert_eq!(packets[0].pts, Some(-312));
    assert_contiguous("opus.opus", &refs);
    // Same trimming FFmpeg reports: 648 samples of padding at the end.
    assert_eq!(
        packets.last().map(|p| p.discard_padding),
        Some(Duration::from_micros(13_500))
    );
    // Plus 80 ms of Opus pre-roll.
    check_audio_seek("opus.opus", 500, 250);
}

#[test]
fn flac_in_ogg() {
    let mut d = open("flac.oga");
    assert_eq!(d.format(), ContainerFormat::Ogg);
    assert_eq!(d.duration(), Some(Duration::from_secs(1)));
    let s = d.streams()[0].clone();
    assert_eq!(s.codec.codec, CodecId::Flac);
    assert!(
        s.codec
            .extra_data
            .as_deref()
            .is_some_and(|e| e.starts_with(b"fLaC"))
    );
    let packets = read_all(&mut *d);
    let refs: Vec<&Packet> = packets.iter().collect();
    assert_eq!(packets[0].pts, Some(0));
    assert_contiguous("flac.oga", &refs);
    assert_eq!(
        packets.iter().filter_map(|p| p.duration).sum::<i64>(),
        44_100
    );
    check_audio_seek("flac.oga", 500, 250);
}

#[test]
fn mp3_with_lame_gapless_header() {
    let mut d = open("mp3-vbr.mp3");
    assert_eq!(d.format(), ContainerFormat::Mp3);
    assert_eq!(d.tags().get(&TagKey::Title), Some("Fixture MP3"));
    let s = d.streams()[0].clone();
    assert_eq!(s.codec.codec, CodecId::Mp3);
    // LAME tag: 576 samples of encoder delay + 529 of decoder delay come
    // first, and 1404 - 529 samples of padding are not part of the duration.
    assert_eq!(s.start_time, Some(-1105));
    assert_eq!(s.duration, Some(44_100));
    let packets = read_all(&mut *d);
    // The Xing frame is not audio.
    assert_eq!(packets.len(), 40);
    assert_eq!(packets[0].pts, Some(-1105));
    assert!(
        packets
            .windows(2)
            .all(|w| w[1].pts == w[0].pts.map(|p| p + 1152))
    );
}

#[test]
fn adts_aac_duration_is_estimated() {
    let mut d = open("aac-adts.aac");
    assert_eq!(d.format(), ContainerFormat::Adts);
    let s = d.streams()[0].clone();
    assert_eq!(s.codec.codec, CodecId::Aac);
    assert_eq!(s.codec.profile.as_deref(), Some("LC"));
    assert_eq!(s.codec.extra_data, None, "packets are whole ADTS frames");
    assert_close(d.duration(), 1024);
    assert_eq!(read_all(&mut *d).len(), 48);
}

/// A long stream: seeking past what has been read indexes the frames up to
/// the target, and lands with the pre-roll the decoder needs before it.
#[test]
fn mp3_seek_beyond_read_frames_is_frame_exact() {
    let Ok(one) = std::fs::read(fixture("mp3-cbr-22k.mp3")) else {
        panic!("fixture");
    };
    // 20 copies: 820 frames of 576 samples at 22.05 kHz, about 21 s.
    let bytes = one.repeat(20);
    let mut d = match engine_demux::open(Box::new(std::io::Cursor::new(bytes))) {
        Ok(d) => d,
        Err(e) => panic!("{e}"),
    };
    assert_close(d.duration(), 21_420);
    for target_ms in [15_000u64, 2_000, 20_000] {
        let target = Duration::from_millis(target_ms);
        if let Err(e) = d.seek(target) {
            panic!("{e}");
        }
        let packets = read_all(&mut *d);
        let first = packets[0].pts.unwrap_or(-1);
        let wanted = (target_ms * 22_050 / 1000) as i64;
        // Every frame is 576 samples from the start; the frame that holds
        // the target is the last one starting at or before it.
        let holding = wanted / 576 * 576;
        assert!(
            first <= holding && first % 576 == 0,
            "{target_ms} ms: first frame {first}"
        );
        // The 32 kbit/s frames are 104 bytes: 511 bytes of reservoir are 5
        // frames before the one before the target.
        assert!(
            holding - first <= 7 * 576,
            "{target_ms} ms: pre-roll from {first}"
        );
        assert_eq!(packets.len() as i64, (820 * 576 - first) / 576);
    }
}

/// HDR10 colour description: MP4 `colr`/`mdcv`/`clli` and Matroska
/// `Colour`/`MasteringMetadata` give the same values.
#[test]
fn hdr10_colour_metadata() {
    let expected = ColorInfo {
        primaries: ColorPrimaries::Bt2020,
        transfer: TransferFunction::Pq,
        matrix: MatrixCoefficients::Bt2020Ncl,
        range: ColorRange::Limited,
        mastering: Some(MasteringDisplay {
            primaries: [(34_000, 16_000), (13_250, 34_500), (7_500, 3_000)],
            white_point: (15_635, 16_450),
            max_luminance: 10_000_000,
            min_luminance: 1,
        }),
        light_level: Some(ContentLightLevel {
            max_cll: 1000,
            max_fall: 400,
        }),
    };
    for name in ["hevc-hdr10.mp4", "hevc-hdr10.mkv"] {
        let d = open(name);
        let video = d.streams()[0].codec.video().map(|v| v.color);
        assert_eq!(video, Some(expected), "{name}");
    }
    // Untagged streams stay unspecified.
    let d = open("hevc-main10.mkv");
    let color = d.streams()[0].codec.video().map(|v| v.color);
    assert!(color.is_some_and(|c| !c.is_hdr() && c.mastering.is_none()));
}

/// (language, title, sample rate, channels, default) of each audio stream.
type TrackSummary<'a> = (Option<&'a str>, Option<&'a str>, u32, u16, bool);

fn audio_tracks(d: &dyn Demuxer) -> Vec<TrackSummary<'_>> {
    d.streams()
        .iter()
        .filter(|s| s.media_type == MediaType::Audio)
        .map(|s| {
            let a = s.codec.audio().copied().unwrap_or_else(|| panic!("{s:?}"));
            assert_eq!(s.codec.codec, CodecId::Aac);
            (
                s.language.as_deref(),
                s.title.as_deref(),
                a.sample_rate,
                a.channels,
                s.is_default,
            )
        })
        .collect()
}

#[test]
fn several_audio_tracks_carry_language_title_and_default() {
    let expected = vec![
        (Some("eng"), Some("English Stereo"), 44_100, 2, true),
        (Some("rus"), Some("Russian Mono"), 48_000, 1, false),
    ];
    for name in ["multi-audio.mkv", "multi-audio.mp4"] {
        let d = open(name);
        assert_eq!(audio_tracks(d.as_ref()), expected, "{name}");
        let video = d
            .streams()
            .iter()
            .find(|s| s.media_type == MediaType::Video);
        // FFmpeg's MP4 "VideoHandler" is no title.
        assert!(video.is_some_and(|v| v.title.is_none()), "{name}");
    }
}

/// After a seek, audio starts one packet before the video keyframe: an AAC
/// decoder needs the packet before the first one it plays. A seek to 0
/// therefore returns the priming packet again.
#[test]
fn seek_keeps_one_audio_packet_of_preroll() {
    for name in ["multi-audio.mkv", "multi-audio.mp4", "h264-aac.mp4"] {
        let mut d = open(name);
        let first_audio = |d: &mut dyn Demuxer| {
            let packets = read_all(d);
            let audio: Vec<f64> = of_stream(&packets, 1)
                .into_iter()
                .take(2)
                .map(secs)
                .collect();
            audio
        };
        let at_open = first_audio(d.as_mut());
        assert!(at_open[0] < 0.0, "{name}: {at_open:?}");
        if let Err(e) = d.seek(Duration::ZERO) {
            panic!("{name}: {e}");
        }
        assert_eq!(first_audio(d.as_mut()), at_open, "{name}");
    }
}

#[test]
fn reading_subtitle_data_only_skips_the_rest() {
    use engine_media::MediaType::Subtitle;
    for name in [
        "h264-subs.mkv",
        "h264-bitmap-subs.mkv",
        "h264-movtext.mp4",
        "h264-long-subs.mkv",
        "h264-long-subs.mp4",
        "vp9-webvtt.webm",
        "multi-audio.mkv",
    ] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(name);
        let read = |only, from: Option<u64>| {
            let mut d = engine_demux::open_file(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            d.read_data_of(only);
            if let Some(ms) = from {
                d.seek(std::time::Duration::from_millis(ms))
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
            }
            let media: Vec<_> = d.streams().iter().map(|s| s.media_type).collect();
            let packets = std::iter::from_fn(|| d.read_packet().transpose())
                .collect::<Result<Vec<_>, _>>()
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            packets
                .into_iter()
                .partition::<Vec<_>, _>(|p| media[p.stream_index] == Subtitle)
        };
        for from in [None, Some(600)] {
            let (subtitles, others) = read(None, from);
            let (only_subtitles, skipped) = read(Some(Subtitle), from);
            assert_eq!(only_subtitles, subtitles, "{name} from {from:?}");
            assert!(skipped.iter().all(|p| p.data.is_empty()), "{name}");
            // They still tell how far the file has been read.
            let last = |p: &[engine_media::Packet]| {
                p.iter()
                    .filter_map(|p| p.pts_timestamp()?.to_duration())
                    .max()
            };
            assert_eq!(last(&skipped), last(&others), "{name} from {from:?}");
        }
    }
}
