use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::{FileSource, MediaSource};

/// What to play or inspect: the description of an input, before it is
/// opened.
///
/// The engine works with local media only, so today the one kind of source
/// is a file. The enum is `#[non_exhaustive]` so that other *local* inputs
/// (a memory-mapped file, an in-memory buffer) can be added later without
/// breaking callers.
///
/// Anything path-like converts into a `Source`, so APIs that take
/// `impl Into<Source>` accept a `&str`, `String`, `&OsStr`, `OsString`,
/// `&Path` or `PathBuf`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Source {
    /// A file on the local filesystem.
    File(PathBuf),
}

impl Source {
    /// A local file.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self::File(path.into())
    }

    /// The file path, for sources backed by a file.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::File(p) => Some(p),
        }
    }

    /// Opens the source for reading.
    pub fn open(&self) -> io::Result<Box<dyn MediaSource>> {
        match self {
            Self::File(p) => Ok(Box::new(FileSource::open(p)?)),
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(p) => write!(f, "{}", p.display()),
        }
    }
}

impl From<PathBuf> for Source {
    fn from(path: PathBuf) -> Self {
        Self::File(path)
    }
}

impl From<&PathBuf> for Source {
    fn from(path: &PathBuf) -> Self {
        Self::File(path.clone())
    }
}

impl From<&Path> for Source {
    fn from(path: &Path) -> Self {
        Self::File(path.to_path_buf())
    }
}

impl From<String> for Source {
    fn from(path: String) -> Self {
        Self::File(path.into())
    }
}

impl From<&str> for Source {
    fn from(path: &str) -> Self {
        Self::File(path.into())
    }
}

impl From<&String> for Source {
    fn from(path: &String) -> Self {
        Self::File(path.into())
    }
}

impl From<OsString> for Source {
    fn from(path: OsString) -> Self {
        Self::File(path.into())
    }
}

impl From<&OsString> for Source {
    fn from(path: &OsString) -> Self {
        Self::File(path.into())
    }
}

impl From<&OsStr> for Source {
    fn from(path: &OsStr) -> Self {
        Self::File(path.into())
    }
}

impl From<&Source> for Source {
    fn from(source: &Source) -> Self {
        source.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_like_values_convert_to_file_sources() {
        let expected = Source::File(PathBuf::from("a/b.mkv"));
        assert_eq!(Source::from("a/b.mkv"), expected);
        assert_eq!(Source::from(String::from("a/b.mkv")), expected);
        assert_eq!(Source::from(Path::new("a/b.mkv")), expected);
        assert_eq!(Source::from(PathBuf::from("a/b.mkv")), expected);
        assert_eq!(Source::from(OsString::from("a/b.mkv")), expected);
        assert_eq!(Source::from(OsStr::new("a/b.mkv")), expected);
        assert_eq!(Source::file("a/b.mkv").path(), Some(Path::new("a/b.mkv")));
    }

    #[test]
    fn opening_a_missing_file_fails() {
        let missing = Source::file("this/file/does/not/exist.mp4");
        assert!(missing.open().is_err());
    }

    #[test]
    fn opens_an_existing_file() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("cadence-source-{}.bin", std::process::id()));
        std::fs::write(&path, b"0123456789")?;
        let opened = Source::file(&path).open().map(|s| s.byte_len());
        std::fs::remove_file(&path)?;
        assert_eq!(opened?, Some(10));
        Ok(())
    }
}
