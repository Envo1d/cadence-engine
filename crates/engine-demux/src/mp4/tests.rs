// Synthetic-file tests for the MP4 demuxer live in tests/; this module holds
// unit tests that need crate-private access.
use super::*;
use std::io::Cursor;

fn open(bytes: Vec<u8>) -> Result<Mp4Demuxer> {
    Mp4Demuxer::open(Box::new(Cursor::new(bytes)))
}

#[test]
fn missing_moov_is_invalid() {
    let mut f = Vec::new();
    f.extend_from_slice(&16u32.to_be_bytes());
    f.extend_from_slice(b"ftypisom");
    f.extend_from_slice(&[0, 0, 2, 0]);
    f.extend_from_slice(&8u32.to_be_bytes());
    f.extend_from_slice(b"mdat");
    assert!(matches!(open(f), Err(DemuxError::InvalidData { .. })));
}

#[test]
fn overrunning_box_is_invalid() {
    let mut f = Vec::new();
    f.extend_from_slice(&100u32.to_be_bytes());
    f.extend_from_slice(b"moov");
    f.extend_from_slice(&[0; 8]);
    assert!(open(f).is_err());
}

fn cand(track: usize, offset: u64, dts_ms: i64) -> Candidate {
    Candidate {
        track,
        offset,
        dts_ns: dts_ms * 1_000_000,
    }
}

#[test]
fn interleaved_tracks_are_read_in_file_order() {
    // Audio slightly ahead in time but later in the file: keep file order.
    let c = [cand(0, 100, 500), cand(1, 200, 400)];
    assert_eq!(pick_next(c.into_iter()), Some(0));
}

#[test]
fn long_run_of_one_track_yields_to_the_lagging_track() {
    // Seconds of video stored before the first audio sample.
    let c = [cand(0, 100, 2_000), cand(1, 50_000_000, 0)];
    assert_eq!(pick_next(c.into_iter()), Some(1));
    // Within the skew, file order wins again.
    let c = [cand(0, 100, 900), cand(1, 50_000_000, 0)];
    assert_eq!(pick_next(c.into_iter()), Some(0));
}

#[test]
fn no_candidates_is_end_of_file() {
    assert_eq!(pick_next(std::iter::empty()), None);
}
