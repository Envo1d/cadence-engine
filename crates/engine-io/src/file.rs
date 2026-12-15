use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::MediaSource;

/// Buffer size for file reads. Container headers are read in small pieces and
/// packet payloads in larger ones; 64 KiB amortises syscalls for both.
const BUFFER_SIZE: usize = 64 * 1024;

/// A buffered local file.
#[derive(Debug)]
pub struct FileSource {
    reader: BufReader<File>,
    len: u64,
    path: PathBuf,
}

impl FileSource {
    /// Opens `path` for reading. Fails if it is not a regular file.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let file = File::open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        Ok(Self {
            reader: BufReader::with_capacity(BUFFER_SIZE, file),
            len: meta.len(),
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Read for FileSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Seek for FileSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.reader.seek(pos)
    }

    /// Keeps the read buffer; the default implementation seeks by zero,
    /// which discards it.
    fn stream_position(&mut self) -> io::Result<u64> {
        self.reader.stream_position()
    }
}

impl MediaSource for FileSource {
    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }

    /// Skips inside the read buffer when possible instead of discarding it,
    /// which a plain `BufReader::seek` would always do.
    fn skip(&mut self, n: u64) -> io::Result<()> {
        let n = i64::try_from(n)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "skip distance too large"))?;
        self.reader.seek_relative(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn open_read_skip_and_len() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("engine-io-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("bytes.bin");
        File::create(&path)?.write_all(&[0, 1, 2, 3, 4, 5, 6, 7])?;

        let mut src = FileSource::open(&path)?;
        assert_eq!(src.byte_len(), Some(8));
        let mut b = [0u8; 2];
        src.read_exact(&mut b)?;
        assert_eq!(b, [0, 1]);
        src.skip(3)?;
        assert_eq!(src.position()?, 5);
        assert!(
            !src.reader.buffer().is_empty(),
            "asking for the position keeps the buffer"
        );
        src.read_exact(&mut b)?;
        assert_eq!(b, [5, 6]);

        assert!(FileSource::open(&dir).is_err(), "directories are rejected");
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
