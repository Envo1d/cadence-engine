use std::ffi::{OsStr, OsString};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::{CancellableSource, FileSource, IoOptions, MediaSource};

/// What to play or inspect: the description of an input, before it is
/// opened.
///
/// The engine works with local media only: a file, or a [`MediaSource`] of
/// the application's own over local data (a buffer in memory, an entry of
/// an archive). The enum is `#[non_exhaustive]` so that other *local*
/// inputs can be added later without breaking callers.
///
/// Anything path-like converts into a `Source`, so APIs that take
/// `impl Into<Source>` accept a `&str`, `String`, `&OsStr`, `OsString`,
/// `&Path` or `PathBuf`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Source {
    /// A file on the local filesystem.
    File(PathBuf),
    /// Input the application implements (see [`Source::custom`] and
    /// [`Source::once`]).
    Custom(CustomSource),
}

/// A [`MediaSource`] supplied by the application, or a way to open one.
/// Two are equal if one is a clone of the other.
#[derive(Clone)]
pub struct CustomSource(Arc<Opener>);

type Opener = dyn Fn() -> io::Result<Box<dyn MediaSource>> + Send + Sync;

impl fmt::Debug for CustomSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CustomSource").finish_non_exhaustive()
    }
}

impl CustomSource {
    fn id(&self) -> *const () {
        Arc::as_ptr(&self.0).cast()
    }
}

impl PartialEq for CustomSource {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

impl Eq for CustomSource {}

impl Hash for CustomSource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id().hash(state);
    }
}

impl Source {
    /// A local file.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self::File(path.into())
    }

    /// Input read through the application's own [`MediaSource`]. `open` is
    /// called for every reader, each needing a position of its own:
    /// playback is one, and a subtitle delay adds a second one. It runs on
    /// the thread that does the reading, so it may block.
    pub fn custom(
        open: impl Fn() -> io::Result<Box<dyn MediaSource>> + Send + Sync + 'static,
    ) -> Self {
        Self::Custom(CustomSource(Arc::new(open)))
    }

    /// Input from one [`MediaSource`] that cannot be opened again. The
    /// first reader gets it and any later one an
    /// [`Unsupported`](io::ErrorKind::Unsupported) error: the source plays
    /// once, and with a subtitle delay the cues of its own subtitle streams
    /// are found only as far as playback has read. Seeking and switching
    /// audio tracks need no second reader. Prefer [`custom`](Self::custom)
    /// where it can be had.
    pub fn once(source: Box<dyn MediaSource>) -> Self {
        let source = Mutex::new(Some(source));
        Self::custom(move || {
            let taken = source.lock().unwrap_or_else(PoisonError::into_inner).take();
            taken.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "this source can be opened only once",
                )
            })
        })
    }

    /// The file path, for sources backed by a file.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::File(p) => Some(p),
            Self::Custom(_) => None,
        }
    }

    /// Opens the source for reading on the calling thread, which blocks for
    /// as long as the disk takes.
    pub fn open(&self) -> io::Result<Box<dyn MediaSource>> {
        match self {
            Self::File(p) => Ok(Box::new(FileSource::open(p)?)),
            Self::Custom(c) => (c.0)(),
        }
    }

    /// Opens the source so that opening and reading it can be cancelled and
    /// time out, as `io` says.
    pub fn open_cancellable(&self, io: &IoOptions) -> io::Result<CancellableSource> {
        let source = self.clone();
        CancellableSource::open(move || source.open(), io)
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(p) => write!(f, "{}", p.display()),
            Self::Custom(_) => f.write_str("custom source"),
        }
    }
}

impl From<Box<dyn MediaSource>> for Source {
    /// See [`Source::once`].
    fn from(source: Box<dyn MediaSource>) -> Self {
        Self::once(source)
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
    fn custom_sources_open_again_unless_made_from_one() -> io::Result<()> {
        use std::io::{Cursor, Read};
        let custom = Source::custom(|| Ok(Box::new(Cursor::new(vec![1, 2, 3]))));
        for _ in 0..2 {
            let mut read = Vec::new();
            custom
                .open_cancellable(&IoOptions::default())?
                .read_to_end(&mut read)?;
            assert_eq!(read, [1, 2, 3]);
        }
        assert_eq!(custom, custom.clone());
        assert_eq!(custom.path(), None);

        let media: Box<dyn MediaSource> = Box::new(Cursor::new(vec![1]));
        let once = Source::from(media);
        assert_ne!(custom, once);
        assert_eq!(once.clone().open()?.byte_len(), Some(1));
        let again = once.open().err().map(|e| e.kind());
        assert_eq!(again, Some(io::ErrorKind::Unsupported));
        Ok(())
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
