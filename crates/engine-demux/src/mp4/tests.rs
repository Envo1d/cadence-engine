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
