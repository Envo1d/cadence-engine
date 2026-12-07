use std::fmt;
use std::sync::Arc;

/// A metadata field name. Containers use different spellings for the same
/// concept (`©nam` in MP4, `INAM` in WAV, `TITLE` in Matroska); demuxers map
/// them to these common keys and keep anything else as [`TagKey::Other`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TagKey {
    Title,
    Artist,
    Album,
    AlbumArtist,
    Composer,
    Genre,
    Date,
    TrackNumber,
    Comment,
    Copyright,
    Encoder,
    Other(String),
}

impl TagKey {
    pub fn name(&self) -> &str {
        match self {
            Self::Title => "title",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::AlbumArtist => "album_artist",
            Self::Composer => "composer",
            Self::Genre => "genre",
            Self::Date => "date",
            Self::TrackNumber => "track",
            Self::Comment => "comment",
            Self::Copyright => "copyright",
            Self::Encoder => "encoder",
            Self::Other(s) => s,
        }
    }
}

impl fmt::Display for TagKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What an embedded picture shows: the picture types of ID3v2 `APIC` and
/// FLAC `PICTURE` (the same list). Formats without a type report
/// [`PictureKind::FrontCover`] for their cover and [`PictureKind::Other`]
/// otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PictureKind {
    Other,
    FrontCover,
    BackCover,
    Artist,
    /// Any other ID3v2/FLAC picture type, by number (1 = 32x32 icon,
    /// 5 = leaflet page, 6 = media, ...).
    Id3(u8),
}

impl PictureKind {
    /// Maps an ID3v2/FLAC picture type number.
    pub fn from_id3(n: u32) -> Self {
        match n {
            0 => Self::Other,
            3 => Self::FrontCover,
            4 => Self::BackCover,
            8 => Self::Artist,
            n => u8::try_from(n).map_or(Self::Other, Self::Id3),
        }
    }
}

/// A picture embedded in the file (cover art). The bytes are the encoded
/// image as stored (JPEG, PNG, ...); decoding is left to the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub kind: PictureKind,
    /// MIME type such as `image/jpeg`, from the file or guessed from the
    /// image's signature; empty if unknown.
    pub mime: String,
    pub description: String,
    pub data: Arc<[u8]>,
}

impl Picture {
    /// A picture whose MIME type is guessed from its first bytes.
    pub fn new(kind: PictureKind, data: impl Into<Arc<[u8]>>) -> Self {
        let data = data.into();
        let mime = sniff_image(&data).unwrap_or_default().to_owned();
        Self {
            kind,
            mime,
            description: String::new(),
            data,
        }
    }
}

/// The MIME type of common image formats, from their signature.
pub fn sniff_image(data: &[u8]) -> Option<&'static str> {
    match data {
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'B', b'M', ..] => Some("image/bmp"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

/// An ordered list of metadata entries. Order follows the file; duplicate keys
/// are allowed because several formats permit repeated fields (e.g. artists).
/// Embedded pictures (cover art) are kept alongside the text entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tags {
    entries: Vec<(TagKey, String)>,
    pictures: Vec<Picture>,
}

impl Tags {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an entry. Empty values are ignored.
    pub fn push(&mut self, key: TagKey, value: impl Into<String>) {
        let value = value.into();
        let trimmed = value.trim_end_matches('\0').trim();
        if !trimmed.is_empty() {
            self.entries.push((key, trimmed.to_owned()));
        }
    }

    /// The first value for `key`.
    pub fn get(&self, key: &TagKey) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&TagKey, &str)> {
        self.entries.iter().map(|(k, v)| (k, v.as_str()))
    }

    /// Adds an embedded picture. Empty pictures are ignored.
    pub fn push_picture(&mut self, picture: Picture) {
        if !picture.data.is_empty() {
            self.pictures.push(picture);
        }
    }

    /// The embedded pictures, in file order.
    pub fn pictures(&self) -> &[Picture] {
        &self.pictures
    }

    /// The cover: the front cover if marked as such, else the first picture.
    pub fn cover(&self) -> Option<&Picture> {
        self.pictures
            .iter()
            .find(|p| p.kind == PictureKind::FrontCover)
            .or_else(|| self.pictures.first())
    }

    /// Number of text entries (pictures are not counted).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No text entries and no pictures.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.pictures.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_trims_and_skips_empty() {
        let mut t = Tags::new();
        t.push(TagKey::Title, "Song\0\0");
        t.push(TagKey::Artist, "   ");
        assert_eq!(t.get(&TagKey::Title), Some("Song"));
        assert_eq!(t.get(&TagKey::Artist), None);
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn cover_prefers_front_cover() {
        let mut t = Tags::new();
        assert!(t.cover().is_none());
        t.push_picture(Picture::new(PictureKind::Other, vec![]));
        t.push_picture(Picture::new(
            PictureKind::BackCover,
            vec![0x89, b'P', b'N', b'G'],
        ));
        assert_eq!(t.cover().map(|p| p.kind), Some(PictureKind::BackCover));
        t.push_picture(Picture::new(
            PictureKind::FrontCover,
            vec![0xFF, 0xD8, 0xFF, 0xE0],
        ));
        let cover = t.cover();
        assert_eq!(cover.map(|p| p.mime.as_str()), Some("image/jpeg"));
        assert_eq!(t.pictures().len(), 2);
        assert_eq!(PictureKind::from_id3(3), PictureKind::FrontCover);
        assert_eq!(PictureKind::from_id3(6), PictureKind::Id3(6));
    }
}
