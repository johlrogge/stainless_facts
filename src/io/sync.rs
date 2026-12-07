// stainless_facts/src/io/sync.rs

use super::common;
use super::{ReadError, WriteError};
use crate::{Fact, StreamPosition};
use serde::{de::DeserializeOwned, Serialize};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Appends batches of facts to a fact stream file.
///
/// # Locking
///
/// Each [`write_batch`](Self::write_batch) takes an exclusive advisory file
/// lock (via `fs2`) for the duration of the write and releases it
/// afterwards. The lock serializes writers to the same file, including
/// writers in other processes, so their batches never interleave. Readers
/// take no lock and are never blocked by it on Unix; see
/// [`FactStreamReader`].
///
/// On Windows, the lock is taken with `LockFileEx`, which is *mandatory*
/// locking: while a write is in progress, reads of the file can block or
/// fail.
///
/// # Replaced streams
///
/// The lock belongs to the open file, not to the path. A rewrite that
/// renames a new file over the path replaces the file, and a writer still
/// holding the old one would append to a file that is no longer reachable:
/// its facts would be lost. So the writer remembers its path, and on Unix
/// each write checks under the lock that the open file is still the file at
/// the path (same device and inode). If it is not, the writer reopens the
/// path and retries, so the batch lands in the new file. If the path is
/// missing (the stream was deleted), it is not recreated: the write fails
/// with [`WriteError::Replaced`] and writes nothing, and a later write
/// appends once a stream file is back at the path.
///
/// The check is only half of the protocol. A rewriter must take the
/// stream's exclusive lock, check that its open file is still the file at
/// the path, and keep the lock until after the rename; otherwise a write
/// can land on the unlinked file. (A writer that took the old file's lock
/// and checked the path just before the rename would append to the old
/// file once the rename is done.)
///
/// The lock timeout bounds the whole write, including any reopens: a write
/// waits at most that long in total for locks.
///
/// On other platforms, replacement is not detected: replace a stream only
/// while no writer has it open.
pub struct FactStreamWriter {
    file: File,
    path: PathBuf,
    lock_timeout: Duration,
}

impl FactStreamWriter {
    /// Open a fact stream file for writing.
    ///
    /// The lock is acquired only during write operations, not continuously.
    /// The lock timeout is zero: a write fails at once with
    /// [`WriteError::AlreadyLocked`] if another writer holds the lock. Use
    /// [`open_with_timeout`](Self::open_with_timeout) to wait instead.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, WriteError> {
        Self::open_with_timeout(path, Duration::from_secs(0))
    }

    /// Open with a timeout for acquiring the lock during writes.
    ///
    /// A write waits up to `timeout` for another writer to release the lock,
    /// then fails with [`WriteError::LockTimeout`].
    pub fn open_with_timeout(
        path: impl AsRef<Path>,
        timeout: Duration,
    ) -> Result<Self, WriteError> {
        // Read access lets a writer check for a torn tail before appending.
        let path = path.as_ref().to_path_buf();
        let file = common::open_for_append(&path, true)?;
        Ok(Self {
            file,
            path,
            lock_timeout: timeout,
        })
    }

    /// Write a batch of facts.
    ///
    /// All facts are serialized to memory first. If serialization fails,
    /// no facts are written. The batch is then appended contiguously under
    /// the exclusive lock, and fsync ensures durability. The append is not
    /// atomic for concurrent readers (they may observe a prefix) or across
    /// a crash (a torn tail is repaired by the next writer: if the file
    /// ends in an unterminated line, a `'\n'` is written first, so the
    /// fragment becomes a single malformed line that readers report and
    /// skip).
    ///
    /// Returns the position just past the last written line, taken under
    /// the write lock: the end of the stream once this batch is on disk.
    /// Reading from it (with [`FactStreamReader::open_at`]) yields exactly
    /// the facts written after this batch.
    ///
    /// If the stream was replaced by a rename since the writer opened it,
    /// the batch goes to the new file; see [Replaced
    /// streams](Self#replaced-streams).
    ///
    /// # Errors
    ///
    /// See [`WriteError`]. [`WriteError::Replaced`] if the path is missing
    /// or kept being replaced; nothing is written then.
    pub fn write_batch<E, V, S>(
        &mut self,
        facts: &[Fact<E, V, S>],
    ) -> Result<StreamPosition, WriteError>
    where
        E: Serialize,
        V: Serialize,
        S: Serialize,
    {
        let buffer = common::serialize_batch(facts)?;
        common::append_locked(&mut self.file, &self.path, self.lock_timeout, buffer)
    }

    /// The current end of the stream, taken under the exclusive lock (so no
    /// write is in progress) after repairing a torn tail. The result is a
    /// line boundary.
    pub(crate) fn end_position(&mut self) -> Result<StreamPosition, WriteError> {
        common::append_locked(&mut self.file, &self.path, self.lock_timeout, Vec::new())
    }
}

/// Check that `at` is a line boundary of `file` and leave the file's cursor
/// there.
///
/// A position is valid if it is within the file and is either the start or
/// directly follows a `'\n'`.
fn seek_to_line_boundary(file: &mut File, at: StreamPosition) -> Result<(), ReadError> {
    let offset = at.offset();
    if offset > file.metadata()?.len() {
        return Err(ReadError::InvalidPosition(at));
    }
    if offset == 0 {
        file.seek(SeekFrom::Start(0))?;
        return Ok(());
    }
    file.seek(SeekFrom::Start(offset - 1))?;
    let mut previous = [0u8];
    file.read_exact(&mut previous)?;
    if previous[0] != b'\n' {
        return Err(ReadError::InvalidPosition(at));
    }
    Ok(())
}

/// Reads complete (newline-terminated) lines and tracks the position after
/// the last one.
///
/// A trailing line without `'\n'` may still be being written, so it is kept
/// in `buf` without advancing `pos`. The next call continues reading into
/// the same buffer. Whitespace-only lines are skipped, but `pos` still
/// advances past them. I/O errors do not advance `pos`.
pub(crate) struct LineCursor {
    reader: BufReader<File>,
    /// The line being read: a complete line (ending in `'\n'`) that was
    /// returned by the last call, or a partial line still waiting for its
    /// newline.
    buf: Vec<u8>,
    /// Offset just past the last complete line consumed.
    pos: u64,
}

impl LineCursor {
    /// Start reading `file` at `at`, which is checked to be a line boundary.
    pub(crate) fn open_at(mut file: File, at: StreamPosition) -> Result<Self, ReadError> {
        seek_to_line_boundary(&mut file, at)?;
        Ok(Self {
            reader: BufReader::new(file),
            buf: Vec::new(),
            pos: at.offset(),
        })
    }

    pub(crate) fn position(&self) -> StreamPosition {
        StreamPosition::from_offset(self.pos)
    }

    /// The underlying file, at an unspecified offset.
    #[cfg(feature = "index")]
    pub(crate) fn into_file(self) -> File {
        self.reader.into_inner()
    }

    /// The next complete, non-blank line, including its `'\n'`.
    ///
    /// `None` means no complete line is available yet. More may become
    /// available once the writer appends, so calling again later can
    /// return `Some`.
    fn next_line(&mut self) -> Option<io::Result<&[u8]>> {
        self.next_line_with_start()
            .map(|line| line.map(|(_, line)| line))
    }

    /// Like [`next_line`](Self::next_line), also returning the offset of
    /// the line's first byte.
    ///
    /// The start is correct when the line was accumulated over several
    /// calls (a partial line completed later) and when blank lines were
    /// skipped before it.
    pub(crate) fn next_line_with_start(&mut self) -> Option<io::Result<(u64, &[u8])>> {
        if self.buf.last() == Some(&b'\n') {
            // Consumed by the previous call.
            self.buf.clear();
        }
        loop {
            match self.reader.read_until(b'\n', &mut self.buf) {
                Err(e) => return Some(Err(e)),
                // EOF, or a partial line still waiting for its newline.
                Ok(_) if self.buf.last() != Some(&b'\n') => return None,
                Ok(_) => {
                    self.pos += self.buf.len() as u64;
                    if self.buf.trim_ascii().is_empty() {
                        self.buf.clear();
                        continue;
                    }
                    let start = self.pos - self.buf.len() as u64;
                    return Some(Ok((start, &self.buf)));
                }
            }
        }
    }
}

/// Reads facts from a fact stream file.
///
/// The reader yields only complete, newline-terminated lines: a trailing
/// line without `'\n'` may still be being written, so it is neither yielded
/// nor advanced past. Blank lines are skipped. A line that fails to decode
/// is yielded as `Err` and skipped, so iteration can continue past it.
///
/// The iterator is **not fused**: after it returns `None` at the end of the
/// stream, it returns `Some` again once more lines are appended. Calling
/// [`next`](Iterator::next) again later tails the stream.
///
/// [`position`](Self::position) is where to resume reading later with
/// [`open_at`](Self::open_at).
///
/// # Concurrency
///
/// The reader takes no file lock, so it never blocks writers, and writers
/// can append while it is open (it tails what they write). A reader that
/// races a writer may observe only a prefix of an in-progress batch: the
/// lines written so far. Its [`position`](Self::position) always stays on
/// a line boundary, so the rest of the batch is yielded by a later call or
/// by a reader reopened at that position.
///
/// On Windows, writers lock with `LockFileEx`, which is mandatory locking,
/// so a read can block or fail while a write is in progress; see
/// [`FactStreamWriter`].
///
/// # Replaced streams
///
/// The reader keeps reading the file it opened. If the stream is rewritten
/// by renaming a new file over its path, the reader goes on reading the
/// old, unlinked file and never sees what is appended to the new one. A
/// tailing reader can call [`is_replaced`](Self::is_replaced) (for example
/// when it reaches the end of the stream) and reopen the path if it
/// returns `true`. Positions from the old file are not valid in the new
/// one, so reopen from [`StreamPosition::START`] unless the rewriter says
/// otherwise.
pub struct FactStreamReader<E, V, S> {
    cursor: LineCursor,
    path: PathBuf,
    _phantom: std::marker::PhantomData<(E, V, S)>,
}

impl<E, V, S> FactStreamReader<E, V, S> {
    /// Open a fact stream file for reading from the start.
    ///
    /// Equivalent to [`open_at`](Self::open_at) with
    /// [`StreamPosition::START`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ReadError> {
        Self::open_at(path, StreamPosition::START)
    }

    /// Open a fact stream file for reading, starting at `at`.
    ///
    /// `at` should be a position returned by this stream's writer or
    /// reader. No lock is taken.
    ///
    /// # Errors
    ///
    /// [`ReadError::InvalidPosition`] if `at` is past the end of the file or
    /// is not at the start of a line.
    pub fn open_at(path: impl AsRef<Path>, at: StreamPosition) -> Result<Self, ReadError> {
        let path = path.as_ref().to_path_buf();
        Ok(Self {
            cursor: LineCursor::open_at(File::open(&path)?, at)?,
            path,
            _phantom: std::marker::PhantomData,
        })
    }

    /// The position just past the last complete line consumed.
    ///
    /// Blank lines and lines that failed to decode count as consumed. At
    /// the end of the stream this is the length of the file, unless the
    /// file ends in an unterminated line.
    pub fn position(&self) -> StreamPosition {
        self.cursor.position()
    }

    /// Whether the file this reader has open is no longer the file at the
    /// path it was opened with: the stream was replaced (for example by a
    /// rewrite that renamed a new file over the path) or deleted.
    ///
    /// Appends do not replace the stream. On Unix, the files are compared
    /// by device and inode. On other platforms, replacement is not
    /// detected: this returns `true` only if the path is missing.
    ///
    /// # Errors
    ///
    /// An I/O error reading the metadata of the open file or the path,
    /// other than the path being missing.
    pub fn is_replaced(&self) -> io::Result<bool> {
        let file = self.cursor.reader.get_ref();
        Ok(!common::same_file(file, &self.path)?)
    }
}

impl<E, V, S> Iterator for FactStreamReader<E, V, S>
where
    E: DeserializeOwned,
    V: DeserializeOwned,
    S: DeserializeOwned,
{
    type Item = Result<Fact<E, V, S>, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(match self.cursor.next_line()? {
            Ok(line) => Fact::decode_bytes(line).map_err(ReadError::Deserialization),
            Err(e) => Err(ReadError::Io(e)),
        })
    }
}

/// Read up to `limit` raw lines from a fact stream, starting at `at`.
///
/// This is a pass-through for relays that forward lines without decoding
/// them. Lines are returned without their trailing `'\n'` (or `"\r\n"`).
/// Blank lines are skipped and do not count toward `limit`. Only complete
/// lines are returned: a trailing line without `'\n'` may still be being
/// written, so it is left for a later call.
///
/// Returns the lines and the position to pass as `at` to read the next
/// page. When no more complete lines are available, the lines are empty and
/// the position is unchanged.
///
/// No lock is taken: the stream's writer appends each batch contiguously
/// under its exclusive lock, and only complete lines are read. As with [`FactStreamReader`],
/// a call that races a writer may return only a prefix of an in-progress
/// batch, and the returned position is always on a line boundary.
///
/// # Errors
///
/// [`ReadError::InvalidPosition`] if `at` is past the end of the file or is
/// not at the start of a line. A line that is not valid UTF-8 fails the
/// whole call with an [`io::ErrorKind::InvalidData`] error.
pub fn read_lines_at(
    path: impl AsRef<Path>,
    at: StreamPosition,
    limit: usize,
) -> Result<(Vec<String>, StreamPosition), ReadError> {
    let mut cursor = LineCursor::open_at(File::open(path)?, at)?;
    let mut lines = Vec::new();
    while lines.len() < limit {
        match cursor.next_line() {
            None => break,
            Some(line) => lines.push(common::line_to_string(line?)?),
        }
    }
    Ok((lines, cursor.position()))
}

/// Read the facts that start at `positions`, in the order given.
///
/// This is random access into a fact stream, for positions recorded
/// earlier (for example by an index). Positions may be in any order and
/// may repeat; the result has one item per position, in the same order.
///
/// Each position is checked on its own, and a bad one does not stop the
/// others from being read. An item is
/// [`ReadError::InvalidPosition`] if its position is not the start of a
/// complete, non-blank line: it is past the end of the file or exactly at
/// it, in the middle of a line, at a blank (whitespace-only) line, or at a
/// trailing line without `'\n'` (which may still be being written). An
/// item is [`ReadError::Deserialization`] if its line does not decode.
///
/// The file is opened once. No lock is taken.
///
/// # Errors
///
/// The outer `Err` is [`ReadError::Io`]: the file could not be opened, or
/// an I/O error occurred while reading it.
// The nested result is the point: outer for the file, inner per position.
#[allow(clippy::type_complexity)]
pub fn read_facts_at<E, V, S>(
    path: impl AsRef<Path>,
    positions: &[StreamPosition],
) -> Result<Vec<Result<Fact<E, V, S>, ReadError>>, ReadError>
where
    E: DeserializeOwned,
    V: DeserializeOwned,
    S: DeserializeOwned,
{
    let mut reader = BufReader::new(File::open(path)?);
    Ok(lines_at(&mut reader, positions, |line| {
        Fact::decode_bytes(line).map_err(ReadError::Deserialization)
    })?)
}

/// Call `f` on the line starting at each of `positions`, in order.
///
/// `f` receives the complete line, including its `'\n'`. A position that
/// is not the start of a complete, non-blank line yields
/// [`ReadError::InvalidPosition`] without calling `f`; see
/// [`read_facts_at`]. The outer `Err` is an I/O error.
pub(crate) fn lines_at<R, T>(
    reader: &mut R,
    positions: &[StreamPosition],
    mut f: impl FnMut(&[u8]) -> Result<T, ReadError>,
) -> io::Result<Vec<Result<T, ReadError>>>
where
    R: BufRead + Seek,
{
    let mut buf = Vec::new();
    let mut items = Vec::with_capacity(positions.len());
    for &at in positions {
        items.push(if read_line_at(reader, at, &mut buf)? {
            f(&buf)
        } else {
            Err(ReadError::InvalidPosition(at))
        });
    }
    Ok(items)
}

/// Read the line starting at `at` into `buf`. Returns whether `at` is the
/// start of a complete (newline-terminated), non-blank line.
fn read_line_at<R: BufRead + Seek>(
    reader: &mut R,
    at: StreamPosition,
    buf: &mut Vec<u8>,
) -> io::Result<bool> {
    let offset = at.offset();
    // No file can be this long, and seeking there may fail outright.
    if offset > i64::MAX as u64 {
        return Ok(false);
    }
    buf.clear();
    if offset == 0 {
        reader.seek(SeekFrom::Start(0))?;
    } else {
        // `at` is a boundary iff the byte before it is a '\n'. Past the end
        // of the file this reads nothing; in the middle of a line it reads
        // the rest of that line.
        reader.seek(SeekFrom::Start(offset - 1))?;
        reader.read_until(b'\n', buf)?;
        if buf.as_slice() != b"\n" {
            return Ok(false);
        }
        buf.clear();
    }
    reader.read_until(b'\n', buf)?;
    Ok(buf.last() == Some(&b'\n') && !buf.trim_ascii().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write as _;
    use tempfile::NamedTempFile;

    fn append(path: &Path, bytes: &[u8]) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    fn cursor_at(path: &Path, at: u64) -> LineCursor {
        LineCursor::open_at(File::open(path).unwrap(), StreamPosition::from_offset(at)).unwrap()
    }

    /// Every (start, line) the cursor yields until it returns `None`.
    fn drain(cursor: &mut LineCursor) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(item) = cursor.next_line_with_start() {
            let (start, line) = item.unwrap();
            out.push((start, line.to_vec()));
        }
        out
    }

    #[test]
    fn next_line_with_start_skips_blank_and_crlf_lines_with_correct_starts() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        // offsets: "a\n" 0..2, "\n" 2..3, " \t\r\n" 3..7, "bb\r\n" 7..11,
        // "\r\n" 11..13, "c\n" 13..15
        append(path, b"a\n\n \t\r\nbb\r\n\r\nc\n");

        let mut cursor = cursor_at(path, 0);
        assert_eq!(
            drain(&mut cursor),
            vec![
                (0, b"a\n".to_vec()),
                (7, b"bb\r\n".to_vec()),
                (13, b"c\n".to_vec()),
            ]
        );
        assert_eq!(cursor.position(), StreamPosition::from_offset(15));

        // Opened mid-stream, starts are still absolute.
        let mut cursor = cursor_at(path, 3);
        assert_eq!(
            drain(&mut cursor),
            vec![(7, b"bb\r\n".to_vec()), (13, b"c\n".to_vec())]
        );
    }

    #[test]
    fn next_line_with_start_of_a_partial_line_completed_later() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        append(path, b"first\n\n");

        let mut cursor = cursor_at(path, 0);
        assert_eq!(drain(&mut cursor), vec![(0, b"first\n".to_vec())]);

        // A partial line arrives in pieces; nothing is yielded until '\n'.
        append(path, b"sec");
        assert!(cursor.next_line_with_start().is_none());
        append(path, b"ond");
        assert!(cursor.next_line_with_start().is_none());
        assert_eq!(cursor.position(), StreamPosition::from_offset(7));

        append(path, b"\n\nthird\n");
        assert_eq!(
            drain(&mut cursor),
            vec![(7, b"second\n".to_vec()), (15, b"third\n".to_vec())]
        );
        assert_eq!(cursor.position(), StreamPosition::from_offset(21));
    }

    #[test]
    fn next_line_matches_next_line_with_start() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        append(path, b"a\n\nbb\r\n  \nc\npartial");

        let mut with_start = cursor_at(path, 0);
        let mut plain = cursor_at(path, 0);
        loop {
            let a = with_start
                .next_line_with_start()
                .map(|r| r.unwrap().1.to_vec());
            let b = plain.next_line().map(|r| r.unwrap().to_vec());
            assert_eq!(a, b);
            assert_eq!(with_start.position(), plain.position());
            if a.is_none() {
                break;
            }
        }
    }
}
