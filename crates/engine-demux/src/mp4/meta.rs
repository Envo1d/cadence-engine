//! iTunes-style metadata (`moov/udta/meta/ilst`).

use engine_media::{TagKey, Tags};

use super::boxes::{Boxes, find};
use crate::Result;

pub(super) fn parse_movie_tags(moov: &[u8]) -> Result<Tags> {
    let mut tags = Tags::new();
    let Some(udta) = find(moov, b"udta")? else {
        return Ok(tags);
    };
    let Some(meta) = find(udta, b"meta")? else {
        return Ok(tags);
    };
    // ISO `meta` is a full box (4 bytes of version/flags); Apple QuickTime
    // writes it as a plain box. Distinguish by checking for a box header.
    let body = if meta.len() >= 8 && &meta[4..8] == b"hdlr" {
        meta
    } else {
        meta.get(4..).unwrap_or_default()
    };
    let Some(ilst) = find(body, b"ilst")? else {
        return Ok(tags);
    };
    for item in Boxes::new(ilst) {
        let Ok((kind, payload)) = item else { break };
        let key = match &kind {
            b"\xA9nam" => TagKey::Title,
            b"\xA9ART" => TagKey::Artist,
            b"aART" => TagKey::AlbumArtist,
            b"\xA9alb" => TagKey::Album,
            b"\xA9wrt" => TagKey::Composer,
            b"\xA9gen" => TagKey::Genre,
            b"\xA9day" => TagKey::Date,
            b"\xA9cmt" => TagKey::Comment,
            b"cprt" => TagKey::Copyright,
            b"\xA9too" => TagKey::Encoder,
            b"trkn" => TagKey::TrackNumber,
            b"----" => match freeform_name(payload) {
                Some(n) => TagKey::Other(n),
                None => continue,
            },
            _ => continue,
        };
        let Some(data) = find(payload, b"data").ok().flatten() else {
            continue;
        };
        if data.len() < 8 {
            continue;
        }
        let type_indicator = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) & 0xFF_FFFF;
        let value = &data[8..];
        let text = match (&key, type_indicator) {
            (TagKey::TrackNumber, _) if value.len() >= 6 => {
                let n = u16::from_be_bytes([value[2], value[3]]);
                let total = u16::from_be_bytes([value[4], value[5]]);
                if total > 0 {
                    format!("{n}/{total}")
                } else {
                    n.to_string()
                }
            }
            (_, 1) => String::from_utf8_lossy(value).into_owned(),
            _ => continue,
        };
        tags.push(key, text);
    }
    Ok(tags)
}

fn freeform_name(payload: &[u8]) -> Option<String> {
    let name = find(payload, b"name").ok().flatten()?;
    Some(String::from_utf8_lossy(name.get(4..)?).into_owned())
}
