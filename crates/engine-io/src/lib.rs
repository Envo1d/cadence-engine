//! Local, seekable byte input for `cadence-engine`.
//!
//! Every demuxer reads through the [`MediaSource`] trait instead of a concrete
//! `File`. That keeps parsers testable against in-memory buffers
//! (`std::io::Cursor`) and lets the engine add other *local* sources later
//! (a memory-mapped file, for instance) without touching any parser.
//!
//! Reading a disk that stopped answering blocks the thread for as long as it
//! likes. [`CancellableSource`] wraps any source so that its user never
//! waits longer than it wants to: until a [`CancelToken`] or a timeout says
//! so. Playback reads everything through it.
//!
//! This crate is intentionally limited to the local filesystem. It does not
//! and must not provide network transports.
//!
//! [`ReadBytesExt`] adds the fixed-width big/little-endian integer reads that
//! container parsers need, plus [`ReadBytesExt::read_vec`], which never
//! pre-allocates more memory than the input actually holds. That matters
//! because a malformed file can claim a 4 GiB box size in four bytes.

mod cancel;
mod file;
mod read_ext;
mod source;

pub use cancel::{
    CancelToken, CancellableSource, Cancelled, IoOptions, SourceStatus, run_cancellable,
};
pub use file::FileSource;
pub use read_ext::ReadBytesExt;
pub use source::{CustomSource, Source};

use std::io::{self, Cursor, Read, Seek, SeekFrom};

/// A seekable, local byte stream that a demuxer can parse.
///
/// `Send` is required so that a demuxer, which owns its source, can be moved
/// to a dedicated demux thread.
pub trait MediaSource: Read + Seek + Send {
    /// Total length in bytes, if known.
    fn byte_len(&self) -> Option<u64>;

    /// Moves the read position forward by `n` bytes.
    ///
    /// Implementations should override this when they can skip more cheaply
    /// than a full seek (for example without discarding a read buffer).
    fn skip(&mut self, n: u64) -> io::Result<()> {
        let n = i64::try_from(n)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "skip distance too large"))?;
        self.seek(SeekFrom::Current(n)).map(|_| ())
    }

    /// The current read position.
    fn position(&mut self) -> io::Result<u64> {
        self.stream_position()
    }
}

impl<T: AsRef<[u8]> + Send> MediaSource for Cursor<T> {
    fn byte_len(&self) -> Option<u64> {
        Some(self.get_ref().as_ref().len() as u64)
    }
}

impl<S: MediaSource + ?Sized> MediaSource for Box<S> {
    fn byte_len(&self) -> Option<u64> {
        (**self).byte_len()
    }

    fn skip(&mut self, n: u64) -> io::Result<()> {
        (**self).skip(n)
    }

    fn position(&mut self) -> io::Result<u64> {
        (**self).position()
    }
}
