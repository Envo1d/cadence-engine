//! Subtitle tracks of the fixture files (see `scripts/gen-fixtures.sh`)
//! and the subtitle files they were made from, decoded to cues.

use std::path::PathBuf;
use std::time::Duration;

use engine_demux::open_file;
use engine_media::{CodecId, MediaType};
use engine_subtitle::{Cue, Decoder, VAlign, load_file};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

/// Every cue of subtitle stream `index`, in packet order.
fn track_cues(file: &str, index: usize) -> Vec<Cue> {
    let mut d = open_file(fixture(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
    let stream = d.streams()[index].clone();
    assert_eq!(stream.media_type, MediaType::Subtitle, "{file} #{index}");
    let mut dec = Decoder::new(&stream).unwrap_or_else(|e| panic!("{file}: {e}"));
    let mut cues = Vec::new();
    while let Some(p) = d.read_packet().unwrap_or_else(|e| panic!("{file}: {e}")) {
        if p.stream_index == index {
            cues.extend(dec.decode(&p).unwrap_or_else(|e| panic!("{file}: {e}")));
        }
    }
    cues
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The two cues every fixture carries: "Hello there" (Hello in italics)
/// from 0.1 to 0.4 s and a two-line cue from 0.5 to 0.9 s.
fn check_common(what: &str, cues: &[Cue], top: bool) {
    let summary: Vec<_> = cues
        .iter()
        .map(|c| (c.start, c.end, c.text.to_plain()))
        .collect();
    assert_eq!(
        summary,
        [
            (ms(100), ms(400), "Hello there".to_owned()),
            (ms(500), ms(900), "Second line\nПривет".to_owned()),
        ],
        "{what}"
    );
    assert!(
        cues[0].text.spans[0].style.italic,
        "{what}: {:?}",
        cues[0].text
    );
    assert_eq!(cues[0].text.spans[0].text, "Hello", "{what}");
    let vertical = if top { VAlign::Top } else { VAlign::Bottom };
    assert_eq!(cues[1].placement.vertical, vertical, "{what}");
}

#[test]
fn matroska_subrip_and_ass_tracks() {
    let d = open_file(fixture("h264-subs.mkv")).unwrap_or_else(|e| panic!("{e}"));
    let s = d.streams();
    assert_eq!(s[1].codec.codec, CodecId::SubRip);
    assert_eq!(s[1].language.as_deref(), Some("eng"));
    assert!(s[1].is_default && !s[1].is_forced);
    assert_eq!(s[2].codec.codec, CodecId::Ass);
    assert_eq!(s[2].language.as_deref(), Some("rus"));
    assert_eq!(s[2].title.as_deref(), Some("Signs"));
    assert!(s[2].is_forced && !s[2].is_default);

    check_common("mkv srt", &track_cues("h264-subs.mkv", 1), true);

    let ass = track_cues("h264-subs.mkv", 2);
    assert_eq!(ass.len(), 2);
    assert_eq!(ass[0].text.to_plain(), "Hello, world");
    assert!(ass[0].text.spans[1].style.italic);
    assert_eq!(ass[1].text.to_plain(), "SIGN");
    assert_eq!((ass[1].start, ass[1].end), (ms(500), ms(900)));
    assert_eq!(ass[1].placement.position, Some((0.5, 0.1)));
    assert_eq!(ass[1].layer, 1);
    assert!(ass[1].text.spans[0].style.bold);
}

#[test]
fn mp4_timed_text_track() {
    let d = open_file(fixture("h264-movtext.mp4")).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(d.streams()[1].codec.codec, CodecId::MovText);
    // mov_text has no alignment: FFmpeg drops the {\an8}.
    check_common("mp4 tx3g", &track_cues("h264-movtext.mp4", 1), false);
}

#[test]
fn webm_webvtt_track() {
    check_common("webm vtt", &track_cues("vp9-webvtt.webm", 1), false);
}

#[test]
fn sidecar_files() {
    for (file, top) in [("subs.srt", true), ("subs.vtt", true)] {
        let cues = load_file(&fixture(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        check_common(file, &cues, top);
    }
    let ass = load_file(&fixture("subs.ass")).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(ass.len(), 2);
    assert_eq!(ass[1].placement.position, Some((0.5, 0.1)));
}
