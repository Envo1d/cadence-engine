//! Reads that can be given up on.
//!
//! A blocking file read cannot be interrupted portably: when the disk stops
//! answering, the thread stays in the kernel until it does. So the thread
//! that blocks is never one anybody waits for. A [`CancellableSource`] gives
//! the real source to a helper thread of its own and waits for the answers
//! with one eye on a [`CancelToken`] and a timeout. When it gives up, the
//! helper is abandoned: it ends by itself once the read returns, and is
//! never joined. See ADR 0030.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::{FileSource, MediaSource};

/// How much is asked of the helper thread at a time. Parsers read a few
/// bytes at a time; a round trip between threads for each would be slow.
const CHUNK: usize = 64 * 1024;

/// How often a wait looks at the token: the longest a cancelled call takes
/// to return (plus the system's timer resolution, about 15 ms on Windows).
const SLICE: Duration = Duration::from_millis(10);

/// How long dropping a source waits for the helper to close it. On a disk
/// that works this takes microseconds, so the file is closed when the drop
/// returns; a disk that does not is left behind.
const CLOSE_WAIT: Duration = Duration::from_millis(50);

/// Tells everything that reads one media file to stop. Clones share the
/// flag; it cannot be reset.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// How to wait for a source that may not answer.
///
/// The clones of one value share its token, so make a new one for each
/// media file: cancelling it ends everything opened with it.
#[derive(Clone, Debug, Default)]
pub struct IoOptions {
    pub cancel: CancelToken,
    /// The longest one operation (opening, or reading one chunk) may take.
    /// `None` waits until it is done or cancelled.
    pub timeout: Option<Duration>,
}

impl IoOptions {
    /// A new token and this timeout.
    pub fn with_timeout(timeout: Option<Duration>) -> Self {
        Self {
            cancel: CancelToken::new(),
            timeout,
        }
    }
}

/// What the [`io::Error`] of a cancelled operation wraps
/// (`error.get_ref()` is a `Cancelled`).
///
/// Its kind is [`io::ErrorKind::Other`], deliberately not `Interrupted`:
/// `read_exact` and `read_to_end` silently retry on that one, so a parser
/// would spin on a cancelled source for ever instead of returning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the operation was cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Why a wait for a helper thread ended without an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Cancelled,
    TimedOut,
    /// The helper thread is gone: the source panicked.
    Ended,
}

impl From<Failure> for io::Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Cancelled => Self::other(Cancelled),
            Failure::TimedOut => Self::new(
                io::ErrorKind::TimedOut,
                "the media source did not answer in time",
            ),
            Failure::Ended => Self::new(io::ErrorKind::BrokenPipe, "the media source panicked"),
        }
    }
}

fn wait<T>(answer: &mpsc::Receiver<T>, io: &IoOptions) -> Result<T, Failure> {
    // A timeout too long to represent is none.
    let deadline = io.timeout.and_then(|t| Instant::now().checked_add(t));
    loop {
        if io.cancel.is_cancelled() {
            return Err(Failure::Cancelled);
        }
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        match answer.recv_timeout(left.map_or(SLICE, |l| l.min(SLICE))) {
            Ok(answer) => return Ok(answer),
            Err(RecvTimeoutError::Disconnected) => return Err(Failure::Ended),
            Err(RecvTimeoutError::Timeout) if left.is_some_and(|l| l <= SLICE) => {
                return Err(Failure::TimedOut);
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Runs `work`, which may block on the disk, on a thread of its own and
/// waits for the result as `io` says. When the wait is given up the thread
/// is left to finish by itself and its result is dropped.
pub fn run_cancellable<T: Send + 'static>(
    io: &IoOptions,
    work: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    let (tx, rx) = mpsc::channel();
    spawn(move || {
        // Nobody listens any more after a timeout or cancellation.
        let _ = tx.send(work());
    })?;
    Ok(wait(&rx, io)?)
}

/// Starts a helper thread; its handle is dropped, as it is never joined.
fn spawn(body: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new()
        .name("cadence-io".into())
        .spawn(body)
        .map(drop)
}

enum Request {
    Read {
        at: u64,
        buf: Vec<u8>,
    },
    /// Where the end is, plus an offset, for a source of unknown length.
    FromEnd(i64),
}

enum Reply {
    Opened(io::Result<Opened>),
    Read {
        buf: Vec<u8>,
        result: io::Result<usize>,
    },
    FromEnd(io::Result<u64>),
}

struct Opened {
    len: Option<u64>,
    position: u64,
}

/// Whether a [`CancellableSource`] ran into its timeout.
///
/// Kept apart from the source because whoever parses it owns it, and
/// parsers of damaged files take some read errors for the end of the file:
/// this says which it was.
#[derive(Clone, Debug, Default)]
pub struct SourceStatus(Arc<AtomicBool>);

impl SourceStatus {
    pub fn timed_out(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// A [`MediaSource`] whose operations return when they are cancelled or
/// take too long, whatever the source underneath does.
///
/// The source lives on a helper thread (`cadence-io`); this side keeps the
/// read position and a 64 KiB buffer, so small reads, seeks and skips
/// rarely involve the helper.
///
/// * After [`CancelToken::cancel`] every call fails with an error wrapping
///   [`Cancelled`], within about 10 ms if it was already waiting.
/// * A call that takes longer than [`IoOptions::timeout`] fails with
///   [`io::ErrorKind::TimedOut`].
/// * Either way the source is of no more use: the helper may be stuck, so
///   every later call fails the same way at once. Open it again to go on.
/// * Other errors are passed on, and the source can still be used.
///
/// Dropping it closes the source on the helper thread and waits for that
/// only briefly (50 ms).
pub struct CancellableSource {
    /// `None` only while dropping.
    requests: Option<mpsc::Sender<Request>>,
    replies: mpsc::Receiver<Reply>,
    io: IoOptions,
    failed: Option<Failure>,
    status: SourceStatus,
    len: Option<u64>,
    position: u64,
    /// `buf[..buffered]` holds the bytes from `buf_at` on.
    buf: Vec<u8>,
    buf_at: u64,
    buffered: usize,
}

impl fmt::Debug for CancellableSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancellableSource")
            .field("len", &self.len)
            .field("position", &self.position)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl CancellableSource {
    /// Runs `open` on the helper thread and reads what it returns there.
    /// Opening, too, can be cancelled and time out.
    pub fn open(
        open: impl FnOnce() -> io::Result<Box<dyn MediaSource>> + Send + 'static,
        io: &IoOptions,
    ) -> io::Result<Self> {
        let (requests, request_rx) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        spawn(move || serve(open, &request_rx, reply_tx))?;
        let opened = match wait(&replies, io)? {
            Reply::Opened(opened) => opened?,
            _ => return Err(Failure::Ended.into()),
        };
        Ok(Self {
            requests: Some(requests),
            replies,
            io: io.clone(),
            failed: None,
            status: SourceStatus::default(),
            len: opened.len,
            position: opened.position,
            buf: vec![0; CHUNK],
            buf_at: 0,
            buffered: 0,
        })
    }

    /// Wraps a source that is already open, going on at its position.
    pub fn new(source: Box<dyn MediaSource>, io: &IoOptions) -> io::Result<Self> {
        Self::open(move || Ok(source), io)
    }

    /// Opens a local file (see [`FileSource::open`]).
    pub fn open_file(path: impl Into<PathBuf>, io: &IoOptions) -> io::Result<Self> {
        let path = path.into();
        Self::open(move || Ok(Box::new(FileSource::open(path)?)), io)
    }

    /// A handle that still tells about timeouts once the source has been
    /// given to a demuxer.
    pub fn status(&self) -> SourceStatus {
        self.status.clone()
    }

    fn check(&self) -> io::Result<()> {
        match self.failed {
            Some(failure) => Err(failure.into()),
            None if self.io.cancel.is_cancelled() => Err(Failure::Cancelled.into()),
            None => Ok(()),
        }
    }

    fn ask(&mut self, request: Request) -> io::Result<Reply> {
        let sent = self
            .requests
            .as_ref()
            .is_some_and(|r| r.send(request).is_ok());
        let reply = if sent {
            wait(&self.replies, &self.io)
        } else {
            Err(Failure::Ended)
        };
        reply.map_err(|failure| self.fail(failure))
    }

    /// Gives up on the helper: its next reply would answer an old request.
    fn fail(&mut self, failure: Failure) -> io::Error {
        self.failed = Some(failure);
        if failure == Failure::TimedOut {
            self.status.0.store(true, Ordering::Release);
        }
        failure.into()
    }

    /// The buffered bytes from the read position on.
    fn available(&self) -> &[u8] {
        self.position
            .checked_sub(self.buf_at)
            .and_then(|skip| usize::try_from(skip).ok())
            .and_then(|skip| self.buf[..self.buffered].get(skip..))
            .unwrap_or_default()
    }

    /// Replaces the buffer with the chunk at the read position.
    fn fill(&mut self) -> io::Result<()> {
        self.buffered = 0;
        let request = Request::Read {
            at: self.position,
            buf: std::mem::take(&mut self.buf),
        };
        let Reply::Read { buf, result } = self.ask(request)? else {
            return Err(self.fail(Failure::Ended));
        };
        self.buf = buf;
        self.buf_at = self.position;
        self.buffered = result?.min(self.buf.len());
        Ok(())
    }
}

impl Read for CancellableSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        if out.is_empty() {
            return Ok(0);
        }
        if self.available().is_empty() {
            self.fill()?;
        }
        let available = self.available();
        let n = available.len().min(out.len());
        out[..n].copy_from_slice(&available[..n]);
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for CancellableSource {
    /// Only notes the position (except from the end of a source of unknown
    /// length); the next read goes there.
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.check()?;
        let to = match (to, self.len) {
            (SeekFrom::Start(at), _) => Some(at),
            (SeekFrom::Current(by), _) => self.position.checked_add_signed(by),
            (SeekFrom::End(by), Some(len)) => len.checked_add_signed(by),
            (SeekFrom::End(by), None) => match self.ask(Request::FromEnd(by))? {
                Reply::FromEnd(at) => Some(at?),
                _ => return Err(self.fail(Failure::Ended)),
            },
        };
        self.position = to.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek to an invalid position")
        })?;
        Ok(self.position)
    }
}

impl MediaSource for CancellableSource {
    /// As it was when the source was opened.
    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

impl Drop for CancellableSource {
    fn drop(&mut self) {
        // The helper ends, closing the source, when it has no more requests
        // to wait for; its side of the replies goes last.
        self.requests = None;
        let deadline = Instant::now() + CLOSE_WAIT;
        while self
            .replies
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
        {}
    }
}

/// The helper thread: opens the source, then answers requests until the
/// [`CancellableSource`] is gone.
fn serve(
    open: impl FnOnce() -> io::Result<Box<dyn MediaSource>>,
    requests: &mpsc::Receiver<Request>,
    replies: mpsc::Sender<Reply>,
) {
    let opened = open().and_then(|mut source| {
        let opened = Opened {
            len: source.byte_len(),
            position: source.position()?,
        };
        Ok((source, opened))
    });
    let (mut source, position) = match opened {
        Ok((source, opened)) => {
            let position = opened.position;
            let _ = replies.send(Reply::Opened(Ok(opened)));
            (source, position)
        }
        Err(e) => {
            let _ = replies.send(Reply::Opened(Err(e)));
            return;
        }
    };
    // Where the source stands; `None` after an error.
    let mut position = Some(position);
    for request in requests {
        let reply = match request {
            Request::Read { at, mut buf } => {
                let result = read_at(&mut *source, &mut position, at, &mut buf);
                Reply::Read { buf, result }
            }
            Request::FromEnd(by) => {
                let result = source.seek(SeekFrom::End(by));
                position = result.as_ref().ok().copied();
                Reply::FromEnd(result)
            }
        };
        if replies.send(reply).is_err() {
            break;
        }
    }
    drop(source);
    // Tells a waiting `CancellableSource::drop` that the source is closed.
    drop(replies);
}

fn read_at(
    source: &mut dyn MediaSource,
    position: &mut Option<u64>,
    at: u64,
    buf: &mut [u8],
) -> io::Result<usize> {
    if position.take() != Some(at) {
        source.seek(SeekFrom::Start(at))?;
    }
    let n = source.read(buf)?;
    *position = at.checked_add(n as u64);
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReadBytesExt;
    use std::io::Cursor;

    const PROMPT: Duration = Duration::from_millis(300);

    /// Bytes 0, 1, 2, ... whose reads from `blocks_at` on wait until the
    /// sender of `gate` is dropped, like a disk that stopped answering.
    struct Stalling {
        data: Cursor<Vec<u8>>,
        blocks_at: u64,
        gate: mpsc::Receiver<()>,
        known_len: bool,
        closed: mpsc::Sender<()>,
    }

    impl Read for Stalling {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.data.position() >= self.blocks_at {
                let _ = self.gate.recv();
            }
            self.data.read(buf)
        }
    }

    impl Seek for Stalling {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.data.seek(to)
        }
    }

    impl MediaSource for Stalling {
        fn byte_len(&self) -> Option<u64> {
            self.known_len.then(|| self.data.get_ref().len() as u64)
        }
    }

    impl Drop for Stalling {
        fn drop(&mut self) {
            let _ = self.closed.send(());
        }
    }

    fn bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// The source, what unblocks it, and what tells that it was closed.
    fn stalling(blocks_at: u64) -> (Box<Stalling>, mpsc::Sender<()>, mpsc::Receiver<()>) {
        let (gate_tx, gate) = mpsc::channel();
        let (closed, closed_rx) = mpsc::channel();
        let source = Stalling {
            data: Cursor::new(bytes(3 * CHUNK)),
            blocks_at,
            gate,
            known_len: true,
            closed,
        };
        (Box::new(source), gate_tx, closed_rx)
    }

    fn cancelled(e: &io::Error) -> bool {
        e.get_ref().is_some_and(|e| e.is::<Cancelled>())
    }

    #[test]
    fn reads_seeks_and_skips_like_the_source() -> io::Result<()> {
        let all = bytes(3 * CHUNK + 100);
        let io = IoOptions::default();
        for known_len in [true, false] {
            let (mut inner, _gate, _) = stalling(u64::MAX);
            inner.data = Cursor::new(all.clone());
            inner.data.set_position(7);
            inner.known_len = known_len;
            let mut s = CancellableSource::new(inner, &io)?;
            assert_eq!(s.byte_len(), known_len.then_some(all.len() as u64));
            assert_eq!(s.position()?, 7, "goes on where the source was");
            assert_eq!(s.read_u8()?, 7);

            s.seek(SeekFrom::Start(0))?;
            assert_eq!(s.read_vec(all.len() as u64)?, all);
            assert_eq!(s.read(&mut [0; 4])?, 0, "end of file");

            // Within the buffer and out of it, both ways.
            for at in [CHUNK - 2, CHUNK + 5, 10, 2 * CHUNK + 9, 2 * CHUNK] {
                assert_eq!(s.seek(SeekFrom::Start(at as u64))?, at as u64);
                assert_eq!(s.read_vec(8)?, all[at..at + 8]);
                s.skip(90)?;
                assert_eq!(s.position()?, at as u64 + 98);
                assert_eq!(s.read_u8()?, all[at + 98]);
            }
            assert_eq!(s.seek(SeekFrom::End(-3))?, all.len() as u64 - 3);
            assert_eq!(s.read_vec(3)?, all[all.len() - 3..]);

            let e = s.seek(SeekFrom::Current(i64::MIN)).err().map(|e| e.kind());
            assert_eq!(e, Some(io::ErrorKind::InvalidInput));
            s.seek(SeekFrom::Start(u64::MAX - 1))?;
            assert!(s.skip(2).is_err());
            s.seek(SeekFrom::Start(1))?;
            assert_eq!(s.read_u8()?, 1, "a bad seek changes nothing");
        }
        Ok(())
    }

    #[test]
    fn cancelling_ends_a_blocked_read_and_every_later_call() -> io::Result<()> {
        let (inner, gate, closed) = stalling(CHUNK as u64);
        let io = IoOptions::default();
        let mut s = CancellableSource::new(inner, &io)?;
        let status = s.status();
        assert_eq!(s.read_u8()?, 0);

        let token = io.cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            token.cancel();
            Instant::now()
        });
        // `read_exact` retries `Interrupted`: with that kind this would
        // never return.
        let e = s.read_exact(&mut vec![0; 2 * CHUNK]).err();
        let returned = Instant::now();
        assert!(e.as_ref().is_some_and(cancelled), "{e:?}");
        let cancelled_at = canceller.join().map_err(|_| io::Error::other("panic"))?;
        assert!(returned.saturating_duration_since(cancelled_at) < PROMPT);

        let start = Instant::now();
        assert!(s.read(&mut [0]).err().as_ref().is_some_and(cancelled));
        assert!(s.seek(SeekFrom::Start(0)).is_err(), "poisoned");
        assert!(!status.timed_out());
        drop(s);
        assert!(start.elapsed() < PROMPT);

        // The helper is still in the read; it closes the source once that
        // returns.
        assert!(closed.try_recv().is_err());
        drop(gate);
        assert!(closed.recv_timeout(Duration::from_secs(5)).is_ok());
        Ok(())
    }

    #[test]
    fn a_slow_read_times_out_and_poisons_the_source() -> io::Result<()> {
        let (inner, gate, _) = stalling(CHUNK as u64);
        let io = IoOptions::with_timeout(Some(Duration::from_millis(60)));
        let mut s = CancellableSource::new(inner, &io)?;
        let status = s.status();
        assert_eq!(s.read_vec(CHUNK as u64)?.len(), CHUNK);
        assert!(!status.timed_out());

        let start = Instant::now();
        let e = s.read_u8().err().map(|e| e.kind());
        assert_eq!(e, Some(io::ErrorKind::TimedOut));
        assert!(start.elapsed() >= Duration::from_millis(55));
        assert!(start.elapsed() < PROMPT);
        assert!(status.timed_out());

        // Also after the disk came back: its late answer is not mixed up
        // with a new request.
        drop(gate);
        assert_eq!(
            s.seek(SeekFrom::Start(0)).err().map(|e| e.kind()),
            Some(io::ErrorKind::TimedOut)
        );
        Ok(())
    }

    #[test]
    fn opening_times_out_and_can_be_cancelled() {
        let blocked = || {
            let (gate, rx) = mpsc::channel::<()>();
            let open = move || {
                let _ = rx.recv();
                Err(io::Error::other("never seen"))
            };
            (gate, open)
        };
        let start = Instant::now();
        let (_gate, open) = blocked();
        let io = IoOptions::with_timeout(Some(Duration::from_millis(30)));
        let e = CancellableSource::open(open, &io).err().map(|e| e.kind());
        assert_eq!(e, Some(io::ErrorKind::TimedOut));

        let (_gate, open) = blocked();
        let io = IoOptions::default();
        io.cancel.cancel();
        let e = CancellableSource::open(open, &io).err();
        assert!(e.as_ref().is_some_and(cancelled));
        assert!(start.elapsed() < PROMPT);
    }

    #[test]
    fn errors_of_the_source_are_passed_on_and_do_not_poison_it() -> io::Result<()> {
        struct Flaky(Cursor<Vec<u8>>, bool);
        impl Read for Flaky {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if std::mem::take(&mut self.1) {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                self.0.read(buf)
            }
        }
        impl Seek for Flaky {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.0.seek(to)
            }
        }
        impl MediaSource for Flaky {
            fn byte_len(&self) -> Option<u64> {
                None
            }
        }
        let flaky = Flaky(Cursor::new(vec![1, 2, 3]), true);
        let mut s = CancellableSource::new(Box::new(flaky), &IoOptions::default())?;
        let e = s.read_u8().err().map(|e| e.kind());
        assert_eq!(e, Some(io::ErrorKind::PermissionDenied));
        assert_eq!(s.read_vec(3)?, [1, 2, 3]);

        let missing = CancellableSource::open_file("no/such/file", &IoOptions::default());
        let e = missing.err().map(|e| e.kind());
        assert_eq!(e, Some(io::ErrorKind::NotFound));
        Ok(())
    }

    #[test]
    fn dropping_closes_a_working_source() -> io::Result<()> {
        let (inner, _gate, closed) = stalling(u64::MAX);
        let mut s = CancellableSource::new(inner, &IoOptions::default())?;
        s.read_u8()?;
        drop(s);
        assert!(closed.try_recv().is_ok(), "closed when the drop returns");
        Ok(())
    }

    #[test]
    fn work_is_run_and_given_up_on() {
        let io = IoOptions::with_timeout(Some(Duration::from_millis(30)));
        assert_eq!(run_cancellable(&io, || 5).ok(), Some(5));
        let (_gate, rx) = mpsc::channel::<()>();
        let e = run_cancellable(&io, move || rx.recv().is_ok()).err();
        assert_eq!(e.map(|e| e.kind()), Some(io::ErrorKind::TimedOut));
    }
}
