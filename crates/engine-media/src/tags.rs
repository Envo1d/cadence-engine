use std::fmt;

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

/// An ordered list of metadata entries. Order follows the file; duplicate keys
/// are allowed because several formats permit repeated fields (e.g. artists).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tags {
    entries: Vec<(TagKey, String)>,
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

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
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
}
