//! Robustness: corrupted and truncated inputs must produce errors, never
//! panics, hangs or unbounded allocations.

use std::io::Cursor;
use std::path::PathBuf;

use engine_demux::{DemuxError, open};
use engine_media::MediaType;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

/// Every media fixture, so a new one is covered without touching this file.
fn fixtures() -> Vec<String> {
    const MEDIA: [&str; 13] = [
        "wav", "flac", "oga", "ogg", "opus", "mp4", "m4a", "mov", "mkv", "webm", "mp3", "mp2",
        "aac",
    ];
    let dir = fixtures_dir();
    let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| {
            n.rsplit_once('.')
                .is_some_and(|(_, ext)| MEDIA.contains(&ext))
        })
        .collect();
    names.sort();
    assert!(names.len() >= 20, "fixtures missing: {names:?}");
    names
}

fn load(name: &str) -> Vec<u8> {
    let p = fixtures_dir().join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Opens the bytes and drains all packets, with a packet cap to catch loops.
fn exercise(bytes: Vec<u8>) -> Result<usize, DemuxError> {
    let _ = exercise_reading(bytes.clone(), Some(MediaType::Subtitle));
    exercise_reading(bytes, None)
}

fn exercise_reading(bytes: Vec<u8>, only: Option<MediaType>) -> Result<usize, DemuxError> {
    let mut d = open(Box::new(Cursor::new(bytes)))?;
    d.read_data_of(only);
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
    for name in fixtures() {
        let full = load(&name);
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
    for name in fixtures() {
        let original = load(&name);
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
