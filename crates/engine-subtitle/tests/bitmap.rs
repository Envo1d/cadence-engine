//! PGS and VobSub fixtures (built by `tests/fixtures/make_bitmap_subs.js`)
//! decoded from their files and from Matroska, and drawn over black
//! compared with FFmpeg's rendering of the same subtitles
//! (`pgs.ref.rgb`, `vobsub.ref.rgb`: 64x48 RGB24 frames).

use std::path::PathBuf;
use std::time::Duration;

use engine_demux::open_file;
use engine_media::{CodecId, MediaType};
use engine_subtitle::{Cue, Decoder, load_file, load_file_tracks};

const W: usize = 64;
const H: usize = 48;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

/// Start, end, and the image rectangle of each cue.
fn summary(cues: &[Cue]) -> Vec<(Duration, Duration, [u32; 4])> {
    cues.iter()
        .map(|c| {
            let i = c.image.as_ref().unwrap_or_else(|| panic!("not an image"));
            assert_eq!(i.canvas, (64, 48));
            (c.start, c.end, [i.x, i.y, i.width, i.height])
        })
        .collect()
}

/// The cues active at `t` drawn over a black 64x48 canvas, as RGB24.
fn draw(cues: &[Cue], t: Duration) -> Vec<u8> {
    let mut canvas = vec![0f32; W * H * 3];
    for c in cues.iter().filter(|c| c.is_active(t)) {
        let Some(image) = &c.image else { continue };
        let rgba = image.to_rgba().unwrap_or_else(|e| panic!("{e}"));
        let (w, h) = (image.width as usize, image.height as usize);
        for y in 0..h {
            for x in 0..w {
                let (cx, cy) = (image.x as usize + x, image.y as usize + y);
                if cx >= W || cy >= H {
                    continue;
                }
                let p = &rgba[(y * w + x) * 4..][..4];
                let a = f32::from(p[3]) / 255.0;
                for k in 0..3 {
                    let d = &mut canvas[(cy * W + cx) * 3 + k];
                    *d = *d * (1.0 - a) + f32::from(p[k]) * a;
                }
            }
        }
    }
    canvas.iter().map(|v| v.round() as u8).collect()
}

/// Every channel within `tolerance` of FFmpeg's frame `n` of `reference`.
fn matches_ffmpeg(ours: &[u8], reference: &str, n: usize, tolerance: u8) {
    let all = std::fs::read(fixture(reference)).unwrap_or_else(|e| panic!("{e}"));
    let theirs = &all[n * W * H * 3..][..W * H * 3];
    let worst = ours
        .iter()
        .zip(theirs)
        .enumerate()
        .max_by_key(|(_, (a, b))| a.abs_diff(**b));
    if let Some((i, (a, b))) = worst {
        assert!(
            a.abs_diff(*b) <= tolerance,
            "{reference} frame {n}: pixel ({}, {}) channel {}: ours {a}, FFmpeg {b}",
            (i / 3) % W,
            i / 3 / W,
            i % 3
        );
    }
    // Not trivially equal: there is a subtitle in the frame.
    assert!(
        theirs.iter().any(|&v| v > 0),
        "{reference} frame {n} is black"
    );
}

#[test]
fn pgs_file_cues_and_pixels() {
    let cues = load_file(&fixture("pgs.sup")).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        summary(&cues),
        [
            (ms(1000), ms(2000), [8, 30, 48, 12]),
            // Two objects, the second split over two segments.
            (ms(2500), ms(3500), [2, 2, 20, 8]),
            (ms(2500), ms(3500), [30, 36, 30, 10]),
            // Same objects with an updated palette.
            (ms(3500), ms(4000), [2, 2, 20, 8]),
            (ms(3500), ms(4000), [30, 36, 30, 10]),
        ]
    );
    for (n, t) in [1500, 3000, 3700].into_iter().enumerate() {
        matches_ffmpeg(&draw(&cues, ms(t)), "pgs.ref.rgb", n, 2);
    }
    assert!(draw(&cues, ms(2200)).iter().all(|&v| v == 0));
}

#[test]
fn vobsub_files_cues_and_pixels() {
    let tracks = load_file_tracks(&fixture("vobsub.idx")).unwrap_or_else(|e| panic!("{e}"));
    let langs: Vec<Option<&str>> = tracks.iter().map(|t| t.language.as_deref()).collect();
    assert_eq!(langs, [Some("en"), Some("de")]);
    let (en, de) = (&tracks[0].cues, &tracks[1].cues);
    // Stop commands at 88 and 44 units of 1024/90000 s.
    let stop = |units: u64| Duration::from_nanos(units * 1024 * 100_000 / 9);
    assert_eq!(
        summary(en),
        [
            (ms(1000), ms(1000) + stop(88), [10, 28, 32, 10]),
            // No stop command: shown until the next subtitle.
            (ms(2500), ms(3000), [6, 20, 50, 20]),
            (ms(3000), ms(3000) + stop(44), [0, 40, 64, 8]),
        ]
    );
    assert_eq!(
        summary(de),
        [(ms(1500), ms(1500) + stop(88), [4, 4, 40, 8])]
    );
    for (n, t) in [1500, 2700, 3200].into_iter().enumerate() {
        matches_ffmpeg(&draw(en, ms(t)), "vobsub.ref.rgb", n, 0);
    }
    matches_ffmpeg(&draw(de, ms(2000)), "vobsub.ref.rgb", 3, 0);
}

/// The Matroska tracks give the same cues as the files they were muxed
/// from, whether a block holds a display set or a single segment.
#[test]
fn matroska_tracks_match_the_files() {
    let mut demuxer = open_file(fixture("h264-bitmap-subs.mkv")).unwrap_or_else(|e| panic!("{e}"));
    let subs: Vec<_> = demuxer
        .streams()
        .iter()
        .filter(|s| s.media_type == MediaType::Subtitle)
        .cloned()
        .collect();
    let codecs: Vec<&CodecId> = subs.iter().map(|s| &s.codec.codec).collect();
    assert_eq!(codecs, [&CodecId::Pgs, &CodecId::VobSub, &CodecId::VobSub]);
    let mut decoders: Vec<(usize, Decoder, Vec<Cue>)> = subs
        .iter()
        .map(|s| {
            let d = Decoder::new(s).unwrap_or_else(|e| panic!("{e}"));
            (s.index, d, Vec::new())
        })
        .collect();
    while let Some(p) = demuxer.read_packet().unwrap_or_else(|e| panic!("{e}")) {
        if let Some((_, d, cues)) = decoders.iter_mut().find(|(i, _, _)| *i == p.stream_index) {
            cues.extend(d.decode(&p).unwrap_or_else(|e| panic!("{e}")));
        }
    }
    let got: Vec<Vec<Cue>> = decoders
        .into_iter()
        .map(|(_, mut d, mut cues)| {
            cues.extend(d.finish());
            cues.sort_by_key(|c| c.start);
            cues
        })
        .collect();
    let pgs = load_file(&fixture("pgs.sup")).unwrap_or_else(|e| panic!("{e}"));
    let vob = load_file_tracks(&fixture("vobsub.idx")).unwrap_or_else(|e| panic!("{e}"));
    // Images are compared whole: the same runs, palette and position.
    let key = |cues: &[Cue]| -> Vec<(Duration, Duration, Option<_>)> {
        cues.iter()
            .map(|c| (c.start, c.end, c.image.clone()))
            .collect()
    };
    assert_eq!(key(&got[0]), key(&pgs));
    assert_eq!(key(&got[1]), key(&vob[0].cues));
    assert_eq!(key(&got[2]), key(&vob[1].cues));
}

#[test]
fn decoder_closes_open_cues_and_forgets_them_on_reset() {
    let mut demuxer = open_file(fixture("h264-bitmap-subs.mkv")).unwrap_or_else(|e| panic!("{e}"));
    let Some(stream) = demuxer.streams().get(1).cloned() else {
        panic!("no PGS stream");
    };
    let mut d = Decoder::new(&stream).unwrap_or_else(|e| panic!("{e}"));
    let mut emitted = Vec::new();
    while let Some(p) = demuxer.read_packet().unwrap_or_else(|e| panic!("{e}")) {
        if p.stream_index != 1 {
            continue;
        }
        emitted.extend(d.decode(&p).unwrap_or_else(|e| panic!("{e}")));
        if p.pts_timestamp()
            .is_some_and(|t| t.to_duration() >= Some(ms(2500)))
        {
            break;
        }
    }
    // The 2.5 s display set is open (its end is not known yet).
    assert_eq!(emitted.len(), 1);
    d.reset();
    assert!(d.finish().is_empty());
}
