//! Vorbis comments: the tag format shared by Ogg Vorbis, Ogg Opus and FLAC.
//!
//! Layout (all lengths 32-bit little-endian): vendor string length, vendor
//! string, comment count, then each comment as length + `KEY=value` UTF-8.
//! Keys are case-insensitive.

use engine_media::{TagKey, Tags};

/// Parses a comment block into `tags`. The vendor string becomes the
/// encoder unless an `ENCODER` comment is present. Malformed trailing data
/// ends the list instead of failing: tags are never worth rejecting a file.
pub(crate) fn parse_comments(data: &[u8], tags: &mut Tags) {
    let mut r = Reader(data);
    let Some(vendor) = r.string() else {
        return;
    };
    let vendor = String::from_utf8_lossy(vendor).into_owned();
    let count = r.len().unwrap_or(0);
    let mut has_encoder = false;
    for _ in 0..count {
        let Some(entry) = r.string() else {
            break;
        };
        let entry = String::from_utf8_lossy(entry);
        let Some((key, value)) = entry.split_once('=') else {
            continue;
        };
        // Embedded cover art (base64 FLAC picture blocks) is not text.
        if key.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE")
            || key.eq_ignore_ascii_case("COVERART")
        {
            continue;
        }
        let key = tag_key(key);
        has_encoder |= key == TagKey::Encoder;
        tags.push(key, value);
    }
    if !has_encoder && !vendor.is_empty() {
        tags.push(TagKey::Encoder, vendor);
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }

    fn len(&mut self) -> Option<usize> {
        let b = self.bytes(4)?;
        usize::try_from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok()
    }

    /// A length-prefixed byte string.
    fn string(&mut self) -> Option<&'a [u8]> {
        let n = self.len()?;
        self.bytes(n)
    }
}

fn tag_key(name: &str) -> TagKey {
    match name.to_ascii_uppercase().as_str() {
        "TITLE" => TagKey::Title,
        "ARTIST" | "PERFORMER" => TagKey::Artist,
        "ALBUM" => TagKey::Album,
        "ALBUMARTIST" | "ALBUM ARTIST" | "ALBUM_ARTIST" => TagKey::AlbumArtist,
        "COMPOSER" => TagKey::Composer,
        "GENRE" => TagKey::Genre,
        "DATE" | "YEAR" => TagKey::Date,
        "TRACKNUMBER" => TagKey::TrackNumber,
        "COMMENT" | "DESCRIPTION" => TagKey::Comment,
        "COPYRIGHT" => TagKey::Copyright,
        "ENCODER" => TagKey::Encoder,
        _ => TagKey::Other(name.to_owned()),
    }
}

#[cfg(test)]
pub(crate) fn build_comments(vendor: &str, entries: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend((vendor.len() as u32).to_le_bytes());
    out.extend(vendor.as_bytes());
    out.extend((entries.len() as u32).to_le_bytes());
    for e in entries {
        out.extend((e.len() as u32).to_le_bytes());
        out.extend(e.as_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keys_case_insensitively() {
        let data = build_comments(
            "Lavf",
            &[
                "title=Song",
                "ARTIST=Band",
                "TrackNumber=3",
                "X-Custom=1",
                "junk",
            ],
        );
        let mut tags = Tags::new();
        parse_comments(&data, &mut tags);
        assert_eq!(tags.get(&TagKey::Title), Some("Song"));
        assert_eq!(tags.get(&TagKey::Artist), Some("Band"));
        assert_eq!(tags.get(&TagKey::TrackNumber), Some("3"));
        assert_eq!(tags.get(&TagKey::Other("X-Custom".into())), Some("1"));
        assert_eq!(tags.get(&TagKey::Encoder), Some("Lavf"));
    }

    #[test]
    fn truncated_block_keeps_what_was_read() {
        let mut data = build_comments("v", &["TITLE=A", "ARTIST=B"]);
        data.truncate(data.len() - 3);
        let mut tags = Tags::new();
        parse_comments(&data, &mut tags);
        assert_eq!(tags.get(&TagKey::Title), Some("A"));
        assert_eq!(tags.get(&TagKey::Artist), None);
        parse_comments(&[1, 2], &mut tags);
    }
}
