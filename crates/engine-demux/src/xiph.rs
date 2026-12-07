//! Vorbis comments: the tag format shared by Ogg Vorbis, Ogg Opus and FLAC.
//!
//! Layout (all lengths 32-bit little-endian): vendor string length, vendor
//! string, comment count, then each comment as length + `KEY=value` UTF-8.
//! Keys are case-insensitive.

use engine_media::{Picture, PictureKind, TagKey, Tags, sniff_image};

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
        // Embedded cover art: a base64 FLAC picture block, or (an older
        // convention) a base64 image.
        if key.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE") {
            if let Some(p) = base64(value).as_deref().and_then(parse_picture) {
                tags.push_picture(p);
            }
            continue;
        }
        if key.eq_ignore_ascii_case("COVERART") {
            if let Some(data) = base64(value) {
                tags.push_picture(Picture::new(PictureKind::FrontCover, data));
            }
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

/// Parses a FLAC `PICTURE` metadata block body (RFC 9639 §8.8; also the
/// payload of `METADATA_BLOCK_PICTURE`). All numbers are big-endian.
pub(crate) fn parse_picture(data: &[u8]) -> Option<Picture> {
    let mut r = data;
    let mut u32_be = || {
        let (head, rest) = r.split_first_chunk::<4>()?;
        r = rest;
        Some(u32::from_be_bytes(*head))
    };
    let kind = PictureKind::from_id3(u32_be()?);
    let mime_len = usize::try_from(u32_be()?).ok()?;
    let (mime, rest) = r.split_at_checked(mime_len)?;
    r = rest;
    let (desc_len, rest) = r.split_first_chunk::<4>()?;
    let (description, rest) =
        rest.split_at_checked(usize::try_from(u32::from_be_bytes(*desc_len)).ok()?)?;
    // Width, height, colour depth, palette size: not needed.
    let (len, rest) = rest.get(16..)?.split_first_chunk::<4>()?;
    let image = rest.get(..usize::try_from(u32::from_be_bytes(*len)).ok()?)?;
    let mime = match String::from_utf8_lossy(mime).into_owned() {
        // "-->" means the data is a URL, which a local engine does not follow.
        m if m == "-->" => return None,
        m if m.is_empty() => sniff_image(image).unwrap_or_default().to_owned(),
        m => m,
    };
    Some(Picture {
        kind,
        mime,
        description: String::from_utf8_lossy(description).into_owned(),
        data: image.into(),
    })
}

/// Decodes standard base64 (RFC 4648 §4), ignoring whitespace; `None` on
/// any other invalid character.
fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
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

    pub(crate) fn build_picture(kind: u32, mime: &str, image: &[u8]) -> Vec<u8> {
        let mut out = kind.to_be_bytes().to_vec();
        out.extend((mime.len() as u32).to_be_bytes());
        out.extend(mime.as_bytes());
        out.extend(5u32.to_be_bytes());
        out.extend(b"Cover");
        out.extend([0u8; 16]);
        out.extend((image.len() as u32).to_be_bytes());
        out.extend(image);
        out
    }

    #[test]
    fn base64_decodes_with_and_without_padding() {
        assert_eq!(base64("aGVsbG8="), Some(b"hello".to_vec()));
        assert_eq!(base64("aGVs\nbG8"), Some(b"hello".to_vec()));
        assert_eq!(base64("aGVsbA=="), Some(b"hell".to_vec()));
        assert_eq!(base64("a*b"), None);
    }

    #[test]
    fn reads_pictures_from_comments() {
        let block = build_picture(3, "image/png", b"\x89PNG data");
        // base64 of the block, as METADATA_BLOCK_PICTURE stores it.
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::new();
        for chunk in block.chunks(3) {
            let n =
                chunk.iter().fold(0u32, |a, &b| (a << 8) | u32::from(b)) << (8 * (3 - chunk.len()));
            for i in 0..=chunk.len() {
                b64.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        let entry = format!("METADATA_BLOCK_PICTURE={b64}");
        let data = build_comments("v", &["TITLE=A", &entry]);
        let mut tags = Tags::new();
        parse_comments(&data, &mut tags);
        let cover = tags.cover().cloned();
        assert_eq!(
            cover.as_ref().map(|p| p.kind),
            Some(PictureKind::FrontCover)
        );
        assert_eq!(cover.as_ref().map(|p| p.mime.as_str()), Some("image/png"));
        assert_eq!(
            cover.as_ref().map(|p| p.description.as_str()),
            Some("Cover")
        );
        assert_eq!(
            cover.map(|p| p.data.to_vec()),
            Some(b"\x89PNG data".to_vec())
        );
        assert_eq!(tags.len(), 2); // title + encoder; the picture is not text
        assert!(parse_picture(&block[..block.len() - 1]).is_none());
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
