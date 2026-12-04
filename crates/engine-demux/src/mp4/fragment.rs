//! Movie fragments (`moof`): the sample tables of a fragmented MP4.
//!
//! A fragmented file declares its tracks in `moov` (with an `mvex` box) but
//! lists their samples in a series of `moof` boxes, each followed by the
//! `mdat` that holds the media. Every `moof` has one `traf` per track with a
//! header (`tfhd`), an optional start time (`tfdt`) and runs of samples
//! (`trun`). Fields a box leaves out fall back to the track's defaults in
//! `tfhd`, then in `mvex/trex`.
//!
//! The fragments are merged into each track's flat sample table when the
//! file is opened, so reading and seeking work exactly as for a regular
//! file.

use super::boxes::{Boxes, FMT, find, full_box};
use super::track::{MAX_SAMPLES, Track};
use crate::{DemuxError, Result};

/// `trex`/`tfhd` sample defaults of one track.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Defaults {
    track_id: u32,
    duration: u32,
    size: u32,
    flags: u32,
}

/// `sample_is_non_sync_sample` in the sample flags.
const NON_SYNC: u32 = 0x1_0000;

/// Reads `mvex`: per-track defaults (`trex`) and the whole movie's duration
/// in the movie timescale (`mehd`), if the writer knew it.
pub(super) fn parse_mvex(mvex: &[u8]) -> Result<(Vec<Defaults>, Option<u64>)> {
    let mut defaults = Vec::new();
    let mut duration = None;
    for b in Boxes::new(mvex) {
        let (kind, payload) = b?;
        match &kind {
            b"trex" => {
                let (_, _, mut r) = full_box(payload)?;
                let track_id = r.u32_be()?;
                r.skip(4)?; // default_sample_description_index
                defaults.push(Defaults {
                    track_id,
                    duration: r.u32_be()?,
                    size: r.u32_be()?,
                    flags: r.u32_be()?,
                });
            }
            b"mehd" => {
                let (v, _, mut r) = full_box(payload)?;
                let d = if v == 1 {
                    r.u64_be()?
                } else {
                    u64::from(r.u32_be()?)
                };
                duration = (d > 0).then_some(d);
            }
            _ => {}
        }
    }
    Ok((defaults, duration))
}

/// Appends the samples of one `moof` (whose box starts at byte `start` of
/// the file) to `tracks`. Fragments of tracks not in `tracks` are skipped.
pub(super) fn append_moof(
    moof: &[u8],
    start: u64,
    trex: &[Defaults],
    tracks: &mut [Track],
) -> Result<()> {
    // Without an explicit base, a `traf`'s data follows the previous
    // `traf`'s data; the first one's base is the `moof` itself.
    let mut data_end = start;
    let mut first = true;
    for b in Boxes::new(moof) {
        let (kind, traf) = b?;
        if &kind != b"traf" {
            continue;
        }
        data_end = append_traf(
            traf,
            start,
            if first { start } else { data_end },
            trex,
            tracks,
        )?;
        first = false;
    }
    Ok(())
}

/// Appends one `traf` and returns the file offset just past its data.
fn append_traf(
    traf: &[u8],
    moof_start: u64,
    implicit_base: u64,
    trex: &[Defaults],
    tracks: &mut [Track],
) -> Result<u64> {
    let tfhd = find(traf, b"tfhd")?.ok_or_else(|| DemuxError::invalid(FMT, "traf without tfhd"))?;
    let (_, flags, mut r) = full_box(tfhd)?;
    let track_id = r.u32_be()?;
    let mut d = trex
        .iter()
        .find(|d| d.track_id == track_id)
        .copied()
        .unwrap_or_default();
    let explicit_base = if flags & 0x1 != 0 {
        Some(r.u64_be()?)
    } else {
        None
    };
    if flags & 0x2 != 0 {
        r.skip(4)?; // sample_description_index
    }
    if flags & 0x8 != 0 {
        d.duration = r.u32_be()?;
    }
    if flags & 0x10 != 0 {
        d.size = r.u32_be()?;
    }
    if flags & 0x20 != 0 {
        d.flags = r.u32_be()?;
    }
    // default-base-is-moof
    let base = explicit_base.unwrap_or(if flags & 0x2_0000 != 0 {
        moof_start
    } else {
        implicit_base
    });

    let mut track = tracks.iter_mut().find(|t| t.track_id() == track_id);
    let mut decode_time = match find(traf, b"tfdt")? {
        Some(tfdt) => {
            let (v, _, mut r) = full_box(tfdt)?;
            let t = if v == 1 {
                r.u64_be()?
            } else {
                u64::from(r.u32_be()?)
            };
            i64::try_from(t).map_err(|_| DemuxError::invalid(FMT, "tfdt out of range"))?
        }
        None => track.as_deref().map_or(0, Track::next_decode_time),
    };

    let mut offset = base;
    for b in Boxes::new(traf) {
        let (kind, trun) = b?;
        if &kind != b"trun" {
            continue;
        }
        let (_, tf, mut r) = full_box(trun)?;
        let count = r.u32_be()?;
        if tf & 0x1 != 0 {
            offset = base
                .checked_add_signed(i64::from(r.i32_be()?))
                .ok_or_else(|| DemuxError::invalid(FMT, "trun data offset out of range"))?;
        }
        let first_flags = if tf & 0x4 != 0 {
            Some(r.u32_be()?)
        } else {
            None
        };
        let entry_size = 4 * u64::from((tf & 0xF00).count_ones());
        if u64::from(count) > MAX_SAMPLES || u64::from(count) * entry_size > r.remaining() as u64 {
            return Err(DemuxError::invalid(
                FMT,
                "trun sample count overruns the box",
            ));
        }
        for i in 0..count {
            let duration = if tf & 0x100 != 0 {
                r.u32_be()?
            } else {
                d.duration
            };
            let size = if tf & 0x200 != 0 { r.u32_be()? } else { d.size };
            let sample_flags = if tf & 0x400 != 0 {
                r.u32_be()?
            } else {
                d.flags
            };
            let sample_flags = match first_flags {
                Some(f) if i == 0 => f,
                _ => sample_flags,
            };
            // Version 0 declares the offset unsigned, but writers store
            // negative offsets there too; read both versions as signed.
            let composition = if tf & 0x800 != 0 { r.i32_be()? } else { 0 };
            if let Some(t) = track.as_deref_mut() {
                t.push_fragment_sample(
                    offset,
                    size,
                    duration,
                    decode_time,
                    composition,
                    sample_flags & NON_SYNC == 0,
                )?;
            }
            offset = offset
                .checked_add(u64::from(size))
                .ok_or_else(|| DemuxError::invalid(FMT, "fragment data out of range"))?;
            decode_time = decode_time
                .checked_add(i64::from(duration))
                .ok_or_else(|| DemuxError::invalid(FMT, "fragment decode time overflows"))?;
        }
    }
    Ok(offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::track::parse_trak;

    fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).unwrap_or(u32::MAX);
        let mut b = size.to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(payload);
        b
    }

    fn full(kind: &[u8; 4], version: u8, flags: u32, fields: &[u32]) -> Vec<u8> {
        let mut p = ((u32::from(version) << 24) | flags).to_be_bytes().to_vec();
        for f in fields {
            p.extend_from_slice(&f.to_be_bytes());
        }
        bx(kind, &p)
    }

    /// The two (empty) tracks of the FFmpeg fixture.
    fn tracks() -> Result<Vec<Track>> {
        let file = include_bytes!("../../../../tests/fixtures/h264-aac-frag.mp4");
        let moov = find(file, b"moov")?.ok_or_else(|| DemuxError::invalid(FMT, "no moov"))?;
        let mut tracks = Vec::new();
        for b in Boxes::new(moov) {
            let (kind, trak) = b?;
            if &kind == b"trak"
                && let Some(t) = parse_trak(trak, tracks.len(), 1000, true)?
            {
                tracks.push(t);
            }
        }
        assert_eq!(tracks.len(), 2);
        Ok(tracks)
    }

    /// One `traf`: defaults in `tfhd` (duration, size), no `tfdt`, no base
    /// offset and one `trun` without a data offset whose first sample is not
    /// a sync sample.
    fn traf(track_id: u32, duration: u32, size: u32, count: u32) -> Vec<u8> {
        let mut p = full(b"tfhd", 0, 0x18, &[track_id, duration, size]);
        p.extend(full(b"trun", 0, 0x4, &[count, NON_SYNC]));
        bx(b"traf", &p)
    }

    #[test]
    fn implicit_offsets_and_times_continue() -> Result<()> {
        let mut tracks = tracks()?;
        assert!(tracks.iter().all(|t| t.samples.is_empty()));
        let mut moof = traf(1, 512, 10, 2);
        moof.extend(traf(2, 1024, 5, 3));
        // The first `traf`'s data starts at the `moof`, the second's right
        // after it; times start at zero without `tfdt`.
        append_moof(&moof, 1000, &[], &mut tracks)?;
        // A second fragment continues each track's times.
        append_moof(&moof, 5000, &[], &mut tracks)?;

        let video: Vec<(u64, u32, i64, bool)> = tracks[0]
            .samples
            .iter()
            .map(|s| (s.offset, s.size, s.dts, s.keyframe))
            .collect();
        assert_eq!(
            video,
            [
                (1000, 10, 0, false),
                (1010, 10, 512, true),
                (5000, 10, 1024, false),
                (5010, 10, 1536, true)
            ]
        );
        let audio: Vec<(u64, i64)> = tracks[1]
            .samples
            .iter()
            .map(|s| (s.offset, s.dts))
            .collect();
        assert_eq!(
            audio,
            [
                (1020, 0),
                (1025, 1024),
                (1030, 2048),
                (5020, 3072),
                (5025, 4096),
                (5030, 5120)
            ]
        );
        Ok(())
    }

    #[test]
    fn explicit_offsets_override_the_base() -> Result<()> {
        let mut tracks = tracks()?;
        // tfhd: base-data-offset 0x10_0000 (as u64) and default duration;
        // tfdt v1; trun: data offset -16, sizes, signed composition offsets.
        let mut p = full(b"tfhd", 0, 0x9, &[2, 0, 0x10_0000, 1024]);
        p.extend(full(b"tfdt", 1, 0, &[0, 48_000]));
        p.extend(full(
            b"trun",
            1,
            0xA01,
            &[
                2,
                (-16i32).cast_unsigned(),
                7,
                0,
                9,
                (-1024i32).cast_unsigned(),
            ],
        ));
        append_moof(&bx(b"traf", &p), 0, &[], &mut tracks)?;
        let s: Vec<(u64, u32, i64, i64)> = tracks[1]
            .samples
            .iter()
            .map(|s| (s.offset, s.size, s.dts, s.pts))
            .collect();
        assert_eq!(
            s,
            [
                (0x10_0000 - 16, 7, 48_000, 48_000),
                (0x10_0000 - 9, 9, 49_024, 48_000)
            ]
        );
        Ok(())
    }

    #[test]
    fn overlong_trun_is_invalid() -> Result<()> {
        let mut tracks = tracks()?;
        let mut p = full(b"tfhd", 0, 0, &[1]);
        p.extend(full(b"trun", 0, 0x200, &[1000, 1]));
        assert!(append_moof(&bx(b"traf", &p), 0, &[], &mut tracks).is_err());
        Ok(())
    }
}
