//! Robustness: corrupted and truncated inputs must produce errors, never
//! panics, hangs or unbounded allocations.

use std::io::Cursor;
use std::path::PathBuf;

use engine_demux::{DemuxError, open};

const FIXTURES: [&str; 8] = [
    "sine.flac",
    "flac.oga",
    "vorbis.ogg",
    "opus.opus",
    "sine-8k-s16.wav",
    "h264-aac.mp4",
    "hevc-mp3.mkv",
    "h264-aac-live.mkv",
];

fn load(name: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Opens the bytes and drains all packets, with a packet cap to catch loops.
fn exercise(bytes: Vec<u8>) -> Result<usize, DemuxError> {
    let mut d = open(Box::new(Cursor::new(bytes)))?;
    let mut n = 0;
    while d.read_packet()?.is_some() {
        n += 1;
        assert!(n < 100_000, "demuxer does not terminate");
    }
    let _ = d.seek(std::time::Duration::from_millis(500));
    Ok(n)
}

#[test]
fn truncated_files_do_not_panic() {
    for name in FIXTURES {
        let full = load(name);
        let step = (full.len() / 97).max(1);
        for cut in (0..full.len()).step_by(step) {
            let _ = exercise(full[..cut].to_vec());
        }
    }
}

#[test]
fn corrupted_files_do_not_panic() {
    // Deterministic xorshift so failures are reproducible.
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for name in FIXTURES {
        let original = load(name);
        for _ in 0..300 {
            let mut bytes = original.clone();
            // Corrupt a few bytes, biased towards the header region where
            // structural fields live.
            for _ in 0..4 {
                let limit = if next() % 2 == 0 {
                    bytes.len().min(2048)
                } else {
                    bytes.len()
                };
                let i = (next() as usize) % limit;
                bytes[i] = next() as u8;
            }
            let _ = exercise(bytes);
        }
    }
}

#[test]
fn unknown_format_is_reported() {
    let r = open(Box::new(Cursor::new(b"definitely not media".to_vec())));
    assert!(matches!(r, Err(DemuxError::UnknownFormat)));
    let r = open(Box::new(Cursor::new(Vec::<u8>::new())));
    assert!(matches!(r, Err(DemuxError::UnknownFormat)));
}
