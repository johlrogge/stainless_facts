//! Pruning a fact stream file in place: [`PruneFile`] (ADR-004).
//!
//! A [`PruneFile`] runs a [`Pruner`] over a stream file and rewrites the
//! file to the lines the plan keeps, as a byte-for-byte copy, through a
//! temporary file renamed over the stream. See the
//! [prune module](mod@crate::prune) for what is kept.

use super::atomic::{faults, write_atomically};
use super::common::{acquire_lock_blocking, same_file, MAX_REOPENS};
use super::{LineCursor, ReadError, WriteError};
use crate::codec::peek_entity_bytes;
use crate::prune::RefState;
use crate::refs::RefSchema;
use crate::store::DEFAULT_LOCK_TIMEOUT;
use crate::{Fact, NoRefs, PruneReport, PruneRule, Pruner, RefPolicy, Refs, StreamPosition};
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use std::fmt;
use std::fs::File;
use std::hash::Hash;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use thiserror::Error;

/// How many unreadable lines [`PruneError::Unreadable`] lists; the rest are
/// only counted.
const MAX_LISTED_UNREADABLE: usize = 100;

/// What a [`PruneFile`] does with lines that do not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Unreadable {
    /// Fail with [`PruneError::Unreadable`] before writing anything.
    #[default]
    Fail,
    /// Keep them: copy each verbatim, in place, into the rewritten stream.
    Keep,
}

/// Whether a [`PruneFile::run`] rewrote the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Outcome {
    /// The stream was replaced by the kept lines.
    Rewritten,
    /// Nothing would be dropped, so the stream was left as it was: the same
    /// file, and every position in it stays valid.
    Unchanged,
}

/// What a [`PruneFile::run`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FilePruneReport<E> {
    /// Whether the stream was rewritten.
    pub outcome: Outcome,
    /// What the plan kept and dropped.
    pub plan: PruneReport<E>,
    /// The length of the stream before.
    pub old_len: u64,
    /// The length of the stream after (`old_len` if unchanged).
    pub new_len: u64,
    /// The first byte of the old stream that is not where it was: the start
    /// of the first dropped (or blank) line, or the end of the stream if
    /// nothing moved. Positions at or before it are still valid in the new
    /// stream and point at the same lines; a reader holding a later position
    /// must re-read from [`StreamPosition::START`].
    ///
    /// The library cannot tell a stale position from a good one: a position
    /// past `first_change` may well land on a line boundary of the new
    /// stream, and a reader opened there resumes silently somewhere else,
    /// skipping or repeating facts. Compare stored positions with this
    /// yourself. (Anchored checkpoints that can tell are a planned
    /// follow-up.)
    pub first_change: StreamPosition,
    /// Lines kept verbatim because they did not decode
    /// ([`Unreadable::Keep`]).
    pub unreadable_kept: usize,
}

/// Why a line of a stream could not be read; see [`UnreadableLine`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LineError {
    /// The line does not decode as a fact.
    #[error("the line does not decode: {0}")]
    Decode(#[from] serde_json::Error),
    /// The stream ends in a line without `'\n'`, as when a writer crashed
    /// mid-write.
    #[error("the stream ends in an unterminated line")]
    TornTail,
}

/// A line a [`PruneFile`] could not read.
#[derive(Debug)]
#[non_exhaustive]
pub struct UnreadableLine {
    /// Where the line starts.
    pub at: StreamPosition,
    /// Why it could not be read.
    pub error: LineError,
}

/// An error from [`PruneFile::run`] or [`PruneFile::dry_run`]. The stream
/// is unchanged after every error except an [`Io`](Self::Io) error from
/// flushing the directory after the rename.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PruneError {
    /// An I/O error, including a missing stream.
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    /// The stream's lock could not be taken
    /// ([`WriteError::LockTimeout`], [`WriteError::AlreadyLocked`]), or the
    /// stream kept being replaced ([`WriteError::Replaced`]).
    #[error("Lock error: {0}")]
    Lock(WriteError),
    /// Lines did not decode, under [`Unreadable::Fail`]. Nothing was
    /// written.
    #[error("{total} line(s) of the stream could not be read")]
    Unreadable {
        /// How many lines could not be read.
        total: usize,
        /// The first of them, at most 100, in stream order.
        lines: Vec<UnreadableLine>,
    },
    /// The [`approve`](PruneFile::approve) hook declined. Nothing was
    /// written.
    #[error("The prune was not approved")]
    NotApproved,
}

type Approve<E> = Box<dyn FnOnce(&PruneReport<E>) -> bool + Send>;

/// Prunes a fact stream file: rewrites it to the lines a [`Pruner`] keeps.
///
/// Build it with [`new`](Self::new) and the builder methods (with
/// [`with_refs`](Self::with_refs) to follow component refs), then call
/// [`run`](Self::run), or [`dry_run`](Self::dry_run) to see the plan
/// without writing. It builds its own [`Pruner`], so the planner always
/// starts fresh.
///
/// # How a run works
///
/// 0. Resolve the path ([`std::fs::canonicalize`]): if it is a symbolic
///    link, the link is left as it is and the file it points to is the
///    stream that is locked, read and replaced.
/// 1. Open the stream and take its exclusive lock, waiting up to the
///    [`lock_timeout`](Self::lock_timeout). Writers wait for it, and may
///    fail with [`WriteError::LockTimeout`] while a prune runs.
/// 2. Check that the open file is still the file at the path (reopening and
///    retrying if it was replaced), as the writers do.
/// 3. Read every line into the pruner as [`Pruner::observe_raw`] does, but
///    from the line's raw text (so integers wider than 64 bits are not
///    rounded): the
///    value is decoded as an [`OpenFact`](crate::OpenFact) would be, and its
///    raw JSON feeds the
///    [conflation guard](mod@crate::prune#the-conflation-guard), so an
///    entity whose values this schema conflates is kept verbatim. Lines
///    that do not decode, and an unterminated last line, are unreadable:
///    under [`Unreadable::Fail`] (the default) the run fails here.
/// 4. Plan with the rule, and ask the [`approve`](Self::approve) hook.
/// 5. If nothing would be dropped, stop: [`Outcome::Unchanged`].
/// 6. Otherwise copy the raw bytes of the kept lines (and, under
///    [`Unreadable::Keep`], of the unreadable ones) into a temporary file
///    next to the stream, named `<stream>.prune.tmp.<pid>.<n>`, with the
///    stream's permissions; flush it, rename it over the stream and flush
///    the directory. Blank lines are not copied. The new file is locked
///    from before the rename until the directory is flushed, so a writer
///    that opens the new stream in between waits until the rename is
///    durable.
/// 7. Release the lock, only now: this is the rewriter protocol of
///    [`FactStreamWriter`](crate::FactStreamWriter#replaced-streams), so a
///    writer that opened the old file before the rename appends to the new
///    one (on Unix).
///
/// Nothing is re-encoded, so formatting, key order, `"\r\n"` endings and
/// unknown attributes survive. A crash leaves the old stream or the new
/// one, and at worst a stray temporary file.
///
/// # Positions
///
/// A rewrite moves lines. [`FilePruneReport::first_change`] says which
/// positions survive; consumers holding later ones re-read from the start.
/// An entity index notices the rewrite and rebuilds on its next update.
///
/// # Async
///
/// There is no async twin: the whole prune holds the lock and blocks, so
/// from async code run it with `tokio::task::spawn_blocking`.
///
/// # Example
///
/// Drop the tracks not played since a cut-off; tracks whose values were
/// all retracted go anyway:
///
/// ```
/// use chrono::{DateTime, Utc};
/// use serde::{Deserialize, Serialize};
/// use stainless_facts::{
///     rule, Fact, FactStreamWriter, Operation, Outcome, PruneFile, StreamPosition, Verdict,
/// };
///
/// #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// #[serde(tag = "t", content = "v")]
/// enum Value {
///     Played(u32),
/// }
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("explore.stream");
/// let at = |s: i64| DateTime::<Utc>::from_timestamp(1_700_000_000 + s, 0).unwrap();
/// let fact = |e: &str, n, s, op| Fact::new(e.to_owned(), Value::Played(n), at(s), "me".to_owned(), op);
/// FactStreamWriter::open(&path)?.write_batch(&[
///     fact("old", 1, 0, Operation::Assert),
///     fact("recent", 1, 10, Operation::Assert),
///     fact("gone", 1, 11, Operation::Assert),
///     fact("gone", 1, 12, Operation::Retract),
/// ])?;
///
/// let cut_off = at(5);
/// // The types name the stream's entity, value and source.
/// let report = PruneFile::<String, Value, String>::new(&path).run(rule(|_, view, _| {
///     match view.latest() {
///         Some(live) if live.last.at >= cut_off => Verdict::Keep,
///         _ => Verdict::Drop,
///     }
/// }))?;
///
/// assert_eq!(report.outcome, Outcome::Rewritten);
/// assert_eq!(report.plan.kept_entities, 1);
/// // The first line, "old", was dropped: every stored position re-syncs.
/// assert_eq!(report.first_change, StreamPosition::START);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct PruneFile<E, V, S, R = NoRefs> {
    path: PathBuf,
    pruner: Pruner<E, V, S, StreamPosition, R>,
    lock_timeout: Duration,
    unreadable: Unreadable,
    approve: Option<Approve<E>>,
}

impl<E, V, S, R> fmt::Debug for PruneFile<E, V, S, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PruneFile")
            .field("path", &self.path)
            .field("lock_timeout", &self.lock_timeout)
            .field("unreadable", &self.unreadable)
            .field("approve", &self.approve.is_some())
            .finish_non_exhaustive()
    }
}

impl<E, V, S> PruneFile<E, V, S> {
    /// Prune the stream at `path`, without refs: every entity with a live
    /// value is a root, decided by the rule. Use
    /// [`with_refs`](Self::with_refs) to follow component refs.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            pruner: Pruner::new(),
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
            unreadable: Unreadable::Fail,
            approve: None,
        }
    }
}

impl<E, V: RefSchema<E>, S> PruneFile<E, V, S> {
    /// Follow component refs and pins under `policy`, as
    /// [`Pruner::with_refs`] does: owned entities follow their owner, and
    /// only roots are asked of the rule.
    pub fn with_refs(self, policy: RefPolicy<E, V::Attr>) -> PruneFile<E, V, S, Refs<E, V>> {
        PruneFile {
            path: self.path,
            pruner: Pruner::with_refs(policy),
            lock_timeout: self.lock_timeout,
            unreadable: self.unreadable,
            approve: self.approve,
        }
    }
}

impl<E, V, S, R> PruneFile<E, V, S, R> {
    /// How long to wait for the stream's lock: [`DEFAULT_LOCK_TIMEOUT`]
    /// unless set. One deadline covers every attempt, across reopens.
    pub fn lock_timeout(mut self, timeout: Duration) -> Self {
        self.lock_timeout = timeout;
        self
    }

    /// What to do with lines that do not decode: [`Unreadable::Fail`]
    /// unless set.
    pub fn unreadable(mut self, unreadable: Unreadable) -> Self {
        self.unreadable = unreadable;
        self
    }

    /// Look at the plan before anything is written: if `approve` returns
    /// `false`, the run fails with [`PruneError::NotApproved`] and the
    /// stream is left as it was. It is called under the lock, so keep it
    /// short.
    pub fn approve(
        mut self,
        approve: impl FnOnce(&PruneReport<E>) -> bool + Send + 'static,
    ) -> Self {
        self.approve = Some(Box::new(approve));
        self
    }
}

impl<E, V, S, R> PruneFile<E, V, S, R>
where
    E: DeserializeOwned + Eq + Hash + Clone,
    V: DeserializeOwned + Eq + Clone,
    S: DeserializeOwned + Clone,
    R: RefState<E, V>,
{
    /// Plan without writing: read the stream, plan with `rule`, and return
    /// the report. No lock is taken, so writers are never blocked, and an
    /// unterminated last line (perhaps a write in progress) is ignored
    /// rather than reported. The [`approve`](Self::approve) hook is not
    /// called.
    ///
    /// # Errors
    ///
    /// [`PruneError::Io`], and [`PruneError::Unreadable`] under
    /// [`Unreadable::Fail`].
    pub fn dry_run<P: PruneRule<E, V, S>>(self, rule: P) -> Result<PruneReport<E>, PruneError> {
        let PruneFile {
            path,
            mut pruner,
            unreadable,
            ..
        } = self;
        let file = File::open(&path)?;
        let mut scanned = scan(&file, &mut pruner, false)?;
        scanned.check(unreadable)?;
        Ok(pruner.plan(rule).into_report())
    }

    /// Prune the stream; see [How a run works](Self#how-a-run-works).
    ///
    /// # Errors
    ///
    /// See [`PruneError`]. The stream is unchanged after any error but an
    /// I/O error flushing the directory after the rename.
    pub fn run<P: PruneRule<E, V, S>>(self, rule: P) -> Result<FilePruneReport<E>, PruneError> {
        // Resolved once, so a symlinked stream keeps its link and its
        // target is what is locked, checked and replaced.
        let path = std::fs::canonicalize(&self.path)?;
        // One deadline for every attempt, across reopens.
        let started = Instant::now();
        let mut file = File::open(&path)?;
        for _ in 0..=MAX_REOPENS {
            let lock = acquire_lock_blocking(&file, self.lock_timeout, started)
                .map_err(PruneError::Lock)?;
            if same_file(&file, &path)? {
                faults::hit(faults::Stage::Locked)?;
                // The lock is held until the rename and the directory flush
                // are done, and released on every way out.
                let result = self.prune_locked(&file, &path, rule);
                drop(lock);
                return result;
            }
            // Replaced while we waited: release, reopen and try again.
            drop(lock);
            file = File::open(&path)?;
        }
        Err(PruneError::Lock(WriteError::Replaced))
    }

    /// Everything after taking the lock on `file`, the stream's file at
    /// the resolved `path`.
    fn prune_locked<P: PruneRule<E, V, S>>(
        mut self,
        file: &File,
        path: &Path,
        rule: P,
    ) -> Result<FilePruneReport<E>, PruneError> {
        let mut scanned = scan(file, &mut self.pruner, true)?;
        scanned.check(self.unreadable)?;
        let (kept, plan) = self.pruner.plan(rule).into_parts();
        if let Some(approve) = self.approve.take() {
            if !approve(&plan) {
                return Err(PruneError::NotApproved);
            }
        }

        let keep_unreadable = self.unreadable == Unreadable::Keep;
        // Lines with no readable entity are kept where they are; the others
        // went with their entity.
        let unreadable_kept = if keep_unreadable {
            let with_entity = scanned
                .with_entity
                .iter()
                .filter(|at| kept.binary_search(at).is_ok())
                .count();
            scanned.at.len() + usize::from(scanned.torn.is_some()) + with_entity
        } else {
            0
        };
        let old_len = scanned.len;
        if plan.dropped_lines == 0 {
            return Ok(FilePruneReport {
                outcome: Outcome::Unchanged,
                plan,
                old_len,
                new_len: old_len,
                first_change: StreamPosition::from_offset(old_len),
                unreadable_kept,
            });
        }

        let keep = Keep {
            kept: &kept,
            unreadable: if keep_unreadable { &scanned.at } else { &[] },
            torn: scanned.torn.as_deref().filter(|_| keep_unreadable),
            len: old_len,
        };
        let mut copied = None;
        // The new file's lock, held until the rename is durable: a writer
        // that opens the new stream right after the rename waits until the
        // directory is flushed, so its append cannot outlive a crash that
        // undoes the rename.
        let mut new_file_lock = None;
        write_atomically(
            path,
            "prune",
            |out| {
                let lock = out.try_clone()?;
                fs2::FileExt::try_lock_exclusive(&lock)?;
                new_file_lock = Some(lock);
                copied = Some(copy(file, out, &keep)?);
                Ok(())
            },
            true,
        )?;
        drop(new_file_lock);
        let copied = copied.expect("written before the rename");
        Ok(FilePruneReport {
            outcome: Outcome::Rewritten,
            plan,
            old_len,
            new_len: copied.len,
            first_change: StreamPosition::from_offset(copied.first_change),
            unreadable_kept,
        })
    }
}

/// What pass 1 found besides the facts.
struct Scanned {
    /// The length of the stream.
    len: u64,
    /// Unreadable lines, counting a torn tail.
    total: usize,
    /// The first unreadable lines, at most [`MAX_LISTED_UNREADABLE`].
    listed: Vec<UnreadableLine>,
    /// The start of every unreadable complete line whose entity could not
    /// be read either: kept where it is under [`Unreadable::Keep`].
    at: Vec<u64>,
    /// The unreadable complete lines whose entity could be read: they go
    /// with their entity.
    with_entity: Vec<StreamPosition>,
    /// The unterminated last line, if it is not blank (and counted).
    torn: Option<Vec<u8>>,
}

impl Scanned {
    fn unreadable(&mut self, at: u64, error: LineError) {
        self.total += 1;
        if self.listed.len() < MAX_LISTED_UNREADABLE {
            self.listed.push(UnreadableLine {
                at: StreamPosition::from_offset(at),
                error,
            });
        }
    }

    /// Fail under [`Unreadable::Fail`] if anything was unreadable.
    fn check(&mut self, unreadable: Unreadable) -> Result<(), PruneError> {
        if unreadable == Unreadable::Fail && self.total > 0 {
            return Err(PruneError::Unreadable {
                total: self.total,
                lines: std::mem::take(&mut self.listed),
            });
        }
        Ok(())
    }
}

/// Convert an error opening a [`LineCursor`] at the start: only I/O
/// errors can happen there.
fn cursor_error(e: ReadError) -> io::Error {
    match e {
        ReadError::Io(e) => e,
        other => io::Error::other(other),
    }
}

/// Pass 1: read every line of `file` into `pruner`, with its start as its
/// position, and collect what cannot be read. With `torn_unreadable`, a
/// non-blank unterminated last line counts as unreadable; without (a dry
/// run, which takes no lock), it may be a write in progress and is ignored.
fn scan<E, V, S, R>(
    file: &File,
    pruner: &mut Pruner<E, V, S, StreamPosition, R>,
    torn_unreadable: bool,
) -> io::Result<Scanned>
where
    E: DeserializeOwned + Eq + Hash + Clone,
    V: DeserializeOwned + Eq + Clone,
    S: DeserializeOwned + Clone,
    R: RefState<E, V>,
{
    let len = file.metadata()?.len();
    let mut scanned = Scanned {
        len,
        total: 0,
        listed: Vec::new(),
        at: Vec::new(),
        with_entity: Vec::new(),
        torn: None,
    };
    let mut cursor =
        LineCursor::open_at(file.try_clone()?, StreamPosition::START).map_err(cursor_error)?;
    while let Some(line) = cursor.next_line_with_start() {
        let (start, bytes) = line?;
        // The value stays raw JSON text so the pruner's conflation guard can
        // compare it; `observe_raw_text` derives the `Attr<V>` from the text,
        // so integers wider than 64 bits are not rounded to `f64` first.
        let at = StreamPosition::from_offset(start);
        let observed = Fact::<E, Box<RawValue>, S>::decode_bytes(bytes)
            .and_then(|fact| pruner.observe_raw_text(at, &fact));
        if let Err(e) = observed {
            // A line a newer writer wrote, say, may still name its entity:
            // then it stays with that entity, which is kept whole or
            // dropped whole.
            match peek_entity_bytes::<E>(bytes) {
                Ok(entity) => {
                    pruner.observe_unreadable(at, &entity);
                    scanned.with_entity.push(at);
                }
                Err(_) => scanned.at.push(start),
            }
            scanned.unreadable(start, LineError::Decode(e));
        }
    }
    let end = cursor.position().offset();
    if torn_unreadable && end < len {
        let mut tail = Vec::new();
        let mut reader = file.try_clone()?;
        reader.seek(SeekFrom::Start(end))?;
        reader.take(len - end).read_to_end(&mut tail)?;
        if !tail.trim_ascii().is_empty() {
            scanned.unreadable(end, LineError::TornTail);
            scanned.torn = Some(tail);
        }
    }
    Ok(scanned)
}

/// What pass 2 copies.
struct Keep<'a> {
    /// The starts of the kept fact lines, sorted.
    kept: &'a [StreamPosition],
    /// The starts of the unreadable lines to keep, sorted.
    unreadable: &'a [u64],
    /// The unterminated last line, to copy at the end.
    torn: Option<&'a [u8]>,
    /// The length of the stream.
    len: u64,
}

/// What pass 2 wrote.
struct Copied {
    len: u64,
    first_change: u64,
}

/// Pass 2: copy the raw bytes of the kept lines of `file` to `out`, in
/// order. Blank lines are not copied.
fn copy(file: &File, out: &mut File, keep: &Keep<'_>) -> io::Result<Copied> {
    let mut out = BufWriter::new(out);
    let mut kept = keep.kept.iter().map(|p| p.offset()).peekable();
    let mut unreadable = keep.unreadable.iter().copied().peekable();
    // While the output is still a prefix of the input, `in_sync` is the
    // end of that prefix; `first_change` is where they part.
    let mut in_sync = 0u64;
    let mut first_change = None;
    let mut written = 0u64;
    let mut mid_write_hit = false;

    let mut cursor =
        LineCursor::open_at(file.try_clone()?, StreamPosition::START).map_err(cursor_error)?;
    while let Some(line) = cursor.next_line_with_start() {
        let (start, bytes) = line?;
        let keep_line = if kept.peek() == Some(&start) {
            kept.next();
            true
        } else if unreadable.peek() == Some(&start) {
            unreadable.next();
            true
        } else {
            false
        };
        if first_change.is_none() {
            // A gap is a skipped blank line.
            if keep_line && start == in_sync {
                in_sync = start + bytes.len() as u64;
            } else {
                first_change = Some(in_sync);
            }
        }
        if keep_line {
            out.write_all(bytes)?;
            written += bytes.len() as u64;
            if !mid_write_hit {
                mid_write_hit = true;
                out.flush()?;
                faults::hit(faults::Stage::MidWrite)?;
            }
        }
    }
    debug_assert!(kept.next().is_none(), "a kept line was not found");
    let end = cursor.position().offset();
    if let Some(torn) = keep.torn {
        if first_change.is_none() && end != in_sync {
            first_change = Some(in_sync);
        }
        out.write_all(torn)?;
        written += torn.len() as u64;
        in_sync = end + torn.len() as u64;
    }
    if first_change.is_none() && in_sync != keep.len {
        // Blank lines (or a blank unterminated tail) at the end.
        first_change = Some(in_sync);
    }
    out.flush()?;
    Ok(Copied {
        len: written,
        first_change: first_change.unwrap_or(keep.len),
    })
}

#[cfg(test)]
mod tests {
    use super::faults::Stage;
    use super::*;
    use crate::store::FactStore;
    use crate::{Context, EntityView, FactStreamReader, FactStreamWriter, Operation, Verdict};
    use chrono::DateTime;
    use serde::{Deserialize, Serialize};
    use std::panic::AssertUnwindSafe;
    use std::path::Path;
    use std::sync::{mpsc, Arc, Mutex};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "t", content = "v")]
    enum Val {
        Bpm(u16),
        Tag(String),
        At { x: u8 },
        Part(String),
    }

    impl crate::RefSchema<String> for Val {
        type Attr = ();
        const REF_TAGS: &'static [&'static str] = &["Part"];

        fn ref_target(&self) -> Option<((), &String)> {
            match self {
                Val::Part(child) => Some(((), child)),
                _ => None,
            }
        }

        fn kind(_: ()) -> crate::RefKind {
            crate::RefKind::Component
        }
    }

    type F = Fact<String, Val, String>;
    type View<'a> = EntityView<'a, Val, String>;
    type Ctx<'a> = Context<'a, String, Val, String>;

    fn keep_all(_: &String, _: &View<'_>, _: &Ctx<'_>) -> Verdict {
        Verdict::Keep
    }

    fn dropping(entity: &'static str) -> impl FnMut(&String, &View<'_>, &Ctx<'_>) -> Verdict {
        move |e, _, _| {
            if e == entity {
                Verdict::Drop
            } else {
                Verdict::Keep
            }
        }
    }

    fn fact(e: &str, v: Val, sec: i64, op: Operation) -> F {
        let at = DateTime::from_timestamp(1_700_000_000 + sec, 0).unwrap();
        Fact::new(e.to_owned(), v, at, "me".to_owned(), op)
    }

    fn line(f: &F) -> String {
        format!("{}\n", f.to_line().unwrap())
    }

    fn stream(dir: &tempfile::TempDir, content: &str) -> PathBuf {
        let path = dir.path().join("facts.stream");
        std::fs::write(&path, content).unwrap();
        path
    }

    fn names(dir: &tempfile::TempDir) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn read(path: &Path) -> String {
        String::from_utf8(std::fs::read(path).unwrap()).unwrap()
    }

    /// t1 stays live; t2 is asserted and retracted, so it is empty.
    fn t1_and_empty_t2() -> (String, String) {
        let a = line(&fact("t1", Val::Bpm(120), 0, Operation::Assert));
        let b = line(&fact("t2", Val::Bpm(90), 1, Operation::Assert));
        let c = line(&fact("t2", Val::Bpm(90), 2, Operation::Retract));
        let content = format!("{a}{b}{c}");
        (content, a)
    }

    #[test]
    fn wide_integer_values_are_read_as_known_and_kept_distinct() {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(tag = "t", content = "v")]
        enum Wide {
            Big(u128),
        }
        type WideFact = Fact<String, Wide, String>;
        let wide = |v: u128, sec: i64, op: Operation| -> String {
            let at = DateTime::from_timestamp(1_700_000_000 + sec, 0).unwrap();
            let fact: WideFact = Fact::new("w".to_owned(), Wide::Big(v), at, "me".to_owned(), op);
            format!("{}\n", fact.to_line().unwrap())
        };
        // Two values that are equal once rounded to `f64`: the retract must
        // not cancel the assert.
        let kept = wide(u128::MAX, 0, Operation::Assert);
        let noop = wide(u128::MAX - 1, 1, Operation::Retract);
        let dir = tempfile::tempdir().unwrap();
        let path = stream(&dir, &format!("{kept}{noop}"));
        let keep = |_: &String,
                    _: &EntityView<'_, Wide, String>,
                    _: &Context<'_, String, Wide, String>| Verdict::Keep;

        let report = PruneFile::new(&path).run(keep).unwrap();

        assert!(report.plan.unknown_tags.is_empty(), "{report:?}");
        assert!(read(&path).starts_with(&kept), "{}", read(&path));
    }

    #[test]
    fn kept_lines_are_copied_byte_for_byte_and_blank_lines_go() {
        let l0 =
            "[\"t1\",{\"v\":120,\"t\":\"Bpm\"},\"2023-11-14T22:13:20Z\",\"me\",\"Assert\"]\r\n";
        let l1 = "\n";
        let l2 = line(&fact("t2", Val::Bpm(90), 1, Operation::Assert));
        let l3 = "   \n";
        let l4 = line(&fact("t2", Val::Bpm(90), 2, Operation::Retract));
        let l5 = "[ \"t1\" , {\"t\":\"Tag\",\"v\":\"x\"} , \"2023-11-14T22:13:23Z\" , \"me\" , \"Assert\" ]\n";
        let dir = tempfile::tempdir().unwrap();
        let path = stream(&dir, &format!("{l0}{l1}{l2}{l3}{l4}{l5}"));
        let old_len = std::fs::metadata(&path).unwrap().len();

        let report = PruneFile::new(&path).run(keep_all).unwrap();

        assert_eq!(read(&path), format!("{l0}{l5}"));
        assert_eq!(report.outcome, Outcome::Rewritten);
        assert_eq!(report.old_len, old_len);
        assert_eq!(report.new_len, (l0.len() + l5.len()) as u64);
        assert_eq!(
            report.first_change,
            StreamPosition::from_offset(l0.len() as u64)
        );
        assert_eq!(report.plan.lines, 4);
        assert_eq!(report.plan.dropped_lines, 2);
        assert_eq!(report.unreadable_kept, 0);
        assert_eq!(names(&dir), vec!["facts.stream"]);
    }

    #[test]
    fn an_entity_whose_values_only_this_schema_conflates_is_kept_verbatim() {
        // A newer writer added `extra`; this schema ignores it, so the
        // retract looks like it cancels the assert.
        let c0 = "[\"c1\",{\"t\":\"At\",\"v\":{\"x\":1,\"extra\":2}},\"2023-11-14T22:13:20Z\",\"me\",\"Assert\"]\n";
        let c1 =
            "[\"c1\",{\"t\":\"At\",\"v\":{\"x\":1}},\"2023-11-14T22:13:21Z\",\"me\",\"Retract\"]\n";
        let (content, kept) = t1_and_empty_t2();
        let dir = tempfile::tempdir().unwrap();
        let path = stream(&dir, &format!("{c0}{c1}{content}"));

        let report = PruneFile::new(&path).run(keep_all).unwrap();

        assert_eq!(read(&path), format!("{c0}{c1}{kept}"));
        assert_eq!(report.plan.conflated, vec!["c1".to_owned()]);
        assert_eq!(
            report.first_change,
            StreamPosition::from_offset((c0.len() + c1.len() + kept.len()) as u64)
        );

        // And a second prune agrees.
        let again = PruneFile::new(&path).run(keep_all).unwrap();
        assert_eq!(again.outcome, Outcome::Unchanged);
        assert_eq!(again.plan.conflated, vec!["c1".to_owned()]);
    }

    #[test]
    fn a_second_run_is_unchanged_and_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (content, kept) = t1_and_empty_t2();
        let path = stream(&dir, &content);
        PruneFile::new(&path).run(keep_all).unwrap();
        let before = std::fs::metadata(&path).unwrap();

        let report = PruneFile::new(&path).run(keep_all).unwrap();

        assert_eq!(report.outcome, Outcome::Unchanged);
        assert_eq!(report.plan.dropped_lines, 0);
        assert_eq!(report.new_len, report.old_len);
        assert_eq!(
            report.first_change,
            StreamPosition::from_offset(kept.len() as u64)
        );
        assert_eq!(read(&path), kept);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let after = std::fs::metadata(&path).unwrap();
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        }
        let _ = before;
    }

    #[test]
    fn an_unreadable_line_fails_by_default_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (content, a) = t1_and_empty_t2();
        let content = format!("{a}garbage\n{}", &content[a.len()..]);
        let path = stream(&dir, &content);

        let result = PruneFile::new(&path).run(keep_all);

        match result {
            Err(PruneError::Unreadable { total, lines }) => {
                assert_eq!(total, 1);
                assert_eq!(lines.len(), 1);
                assert_eq!(lines[0].at, StreamPosition::from_offset(a.len() as u64));
                assert!(matches!(lines[0].error, LineError::Decode(_)));
            }
            other => panic!("expected Unreadable, got {other:?}"),
        }
        assert_eq!(read(&path), content);
        assert_eq!(names(&dir), vec!["facts.stream"]);
    }

    #[test]
    fn unreadable_keep_copies_the_line_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let (content, a) = t1_and_empty_t2();
        let content = format!("{a}garbage\n{}", &content[a.len()..]);
        let path = stream(&dir, &content);

        let report = PruneFile::new(&path)
            .unreadable(Unreadable::Keep)
            .run(keep_all)
            .unwrap();

        assert_eq!(read(&path), format!("{a}garbage\n"));
        assert_eq!(report.unreadable_kept, 1);
        assert_eq!(report.outcome, Outcome::Rewritten);
    }

    #[test]
    fn a_torn_tail_fails_by_default_is_kept_verbatim_or_ignored_by_a_dry_run() {
        let dir = tempfile::tempdir().unwrap();
        let (content, a) = t1_and_empty_t2();
        let torn = "[\"t9\",{\"t\":\"Bpm\"";
        let content = format!("{content}{torn}");
        let path = stream(&dir, &content);

        match PruneFile::new(&path).run(keep_all) {
            Err(PruneError::Unreadable { total: 1, lines }) => {
                assert_eq!(
                    lines[0].at,
                    StreamPosition::from_offset((content.len() - torn.len()) as u64)
                );
                assert!(matches!(lines[0].error, LineError::TornTail));
            }
            other => panic!("expected a torn tail, got {other:?}"),
        }
        assert_eq!(read(&path), content);

        let plan = PruneFile::new(&path).dry_run(keep_all).unwrap();
        assert_eq!(plan.dropped_lines, 2);

        let report = PruneFile::new(&path)
            .unreadable(Unreadable::Keep)
            .run(keep_all)
            .unwrap();
        assert_eq!(read(&path), format!("{a}{torn}"));
        assert_eq!(report.unreadable_kept, 1);
    }

    #[test]
    fn a_crash_before_the_rename_leaves_the_stream_and_no_temporary_file() {
        let (content, kept) = t1_and_empty_t2();
        for stage in [Stage::MidWrite, Stage::AfterTempSync, Stage::BeforeRename] {
            for panics in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = stream(&dir, &content);
                faults::install(move |at| {
                    if at != stage {
                        Ok(())
                    } else if panics {
                        panic!("crash at {at:?}")
                    } else {
                        Err(io::Error::other("crash"))
                    }
                });
                let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    PruneFile::new(&path).run(keep_all)
                }));
                faults::clear();

                match (panics, result) {
                    (true, Err(_)) | (false, Ok(Err(PruneError::Io(_)))) => {}
                    (_, other) => panic!("{stage:?}, panics {panics}: got {other:?}"),
                }
                assert_eq!(read(&path), content, "{stage:?}");
                assert_eq!(names(&dir), vec!["facts.stream"], "{stage:?}");

                // The lock was released: the next prune goes through.
                let report = PruneFile::new(&path).run(keep_all).unwrap();
                assert_eq!(report.outcome, Outcome::Rewritten);
                assert_eq!(read(&path), kept);
            }
        }
    }

    /// Run a prune that pauses once it holds the lock; `during` runs while
    /// it is paused, and its result is returned with the prune's.
    #[cfg(unix)]
    fn with_paused_prune<T: Send>(
        path: &Path,
        during: impl FnOnce() -> T + Send,
    ) -> (FilePruneReport<String>, T) {
        let (report, during, ()) = with_paused_prune_at(path, Stage::Locked, during, || {});
        (report, during)
    }

    /// Run a prune that pauses at `stage`; `during` starts while it is
    /// paused, and `while_paused` runs after a while, still paused. Its
    /// result is returned rather than asserted on here, so the prune is
    /// always resumed (a panic while it is paused would hang the test).
    #[cfg(unix)]
    fn with_paused_prune_at<T: Send, W>(
        path: &Path,
        stage: Stage,
        during: impl FnOnce() -> T + Send,
        while_paused: impl FnOnce() -> W,
    ) -> (FilePruneReport<String>, T, W) {
        let (paused_tx, paused_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let pruning = scope.spawn(move || {
                faults::install(move |at| {
                    if at == stage {
                        paused_tx.send(()).unwrap();
                        go_rx.recv().unwrap();
                    }
                    Ok(())
                });
                let report = PruneFile::new(path).run(keep_all);
                faults::clear();
                report
            });
            paused_rx.recv().unwrap();
            let during = scope.spawn(during);
            std::thread::sleep(Duration::from_millis(300));
            let seen = while_paused();
            go_tx.send(()).unwrap();
            (
                pruning.join().unwrap().unwrap(),
                during.join().unwrap(),
                seen,
            )
        })
    }

    /// Between the rename and the directory flush, a writer that opens the
    /// new stream waits: the prune holds the new file's lock until the
    /// rename is durable.
    #[cfg(unix)]
    #[test]
    fn a_writer_of_the_new_stream_waits_until_the_rename_is_durable() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let (content, kept) = t1_and_empty_t2();
        let path = stream(&dir, &content);
        let late = fact("t3", Val::Bpm(1), 10, Operation::Assert);
        let appended = AtomicBool::new(false);

        let (report, written, appended_while_paused) = with_paused_prune_at(
            &path,
            Stage::AfterRename,
            || {
                let mut writer =
                    FactStreamWriter::open_with_timeout(&path, Duration::from_secs(10)).unwrap();
                let written = writer.write_batch(std::slice::from_ref(&late));
                appended.store(true, Ordering::SeqCst);
                written
            },
            || appended.load(Ordering::SeqCst),
        );

        assert!(
            !appended_while_paused,
            "appended before the directory flush"
        );
        written.unwrap();
        assert_eq!(report.outcome, Outcome::Rewritten);
        assert_eq!(read(&path), format!("{kept}{}", line(&late)));
    }

    #[test]
    fn an_undecodable_line_whose_entity_decodes_goes_with_its_entity() {
        // A newer writer's operation this reader cannot decode.
        let upsert = |e: &str| {
            format!(
                "[\"{e}\",{{\"t\":\"Bpm\",\"v\":1}},\"2023-11-14T22:13:30Z\",\"me\",\"Upsert\"]\n"
            )
        };
        let t1 = line(&fact("t1", Val::Bpm(120), 0, Operation::Assert));
        let t3 = line(&fact("t3", Val::Bpm(3), 3, Operation::Assert));
        let (empty_t2, _) = t1_and_empty_t2();
        let empty_t2 = &empty_t2[t1.len()..];
        let content = format!(
            "{t1}{}{empty_t2}{t3}{}garbage\n",
            upsert("t1"),
            upsert("t3")
        );
        let dir = tempfile::tempdir().unwrap();
        let path = stream(&dir, &content);

        let report = PruneFile::new(&path)
            .unreadable(Unreadable::Keep)
            .run(dropping("t3"))
            .unwrap();

        // t1 is kept whole, its new line included; t3 goes whole; the line
        // with no readable entity is kept where it was.
        assert_eq!(read(&path), format!("{t1}{}garbage\n", upsert("t1")));
        assert_eq!(report.plan.conflated, vec!["t1".to_owned()]);
        assert_eq!(report.unreadable_kept, 2);

        // Under the default, all three unreadable lines fail the run.
        std::fs::write(&path, &content).unwrap();
        match PruneFile::new(&path).run(dropping("t3")) {
            Err(PruneError::Unreadable { total: 3, .. }) => {}
            other => panic!("expected Unreadable, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_stream_keeps_its_link_and_its_target_is_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let (content, kept) = t1_and_empty_t2();
        let target = stream(&dir, &content);
        let link = dir.path().join("link.stream");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let report = PruneFile::new(&link).run(keep_all).unwrap();

        assert_eq!(report.outcome, Outcome::Rewritten);
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert_eq!(read(&target), kept);
    }

    #[test]
    fn with_refs_cascades_through_component_refs() {
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            line(&fact("pos", Val::At { x: 1 }, 0, Operation::Assert)),
            line(&fact(
                "track",
                Val::Part("pos".into()),
                1,
                Operation::Assert,
            )),
            line(&fact("other", Val::Bpm(1), 2, Operation::Assert)),
        ];
        let path = stream(&dir, &lines.concat());

        let report = PruneFile::new(&path)
            .with_refs(crate::RefPolicy::new())
            .run(dropping("track"))
            .unwrap();

        assert_eq!(read(&path), lines[2]);
        assert_eq!(
            report.plan.dropped,
            vec![
                (
                    "pos".to_owned(),
                    crate::DropReason::Owner("track".to_owned())
                ),
                ("track".to_owned(), crate::DropReason::Rule)
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_append_waiting_for_the_prune_lands_in_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let (content, kept) = t1_and_empty_t2();
        let path = stream(&dir, &content);
        let late = fact("t3", Val::Bpm(1), 10, Operation::Assert);

        let (report, appended) = with_paused_prune(&path, || {
            let mut writer =
                FactStreamWriter::open_with_timeout(&path, Duration::from_secs(10)).unwrap();
            writer.write_batch(std::slice::from_ref(&late))
        });

        appended.unwrap();
        assert_eq!(report.outcome, Outcome::Rewritten);
        assert_eq!(read(&path), format!("{kept}{}", line(&late)));
    }

    #[cfg(unix)]
    #[test]
    fn a_writer_with_a_short_timeout_times_out_during_the_prune() {
        let dir = tempfile::tempdir().unwrap();
        let (content, kept) = t1_and_empty_t2();
        let path = stream(&dir, &content);
        let late = fact("t3", Val::Bpm(1), 10, Operation::Assert);

        let (_, appended) = with_paused_prune(&path, || {
            let mut writer =
                FactStreamWriter::open_with_timeout(&path, Duration::from_millis(100)).unwrap();
            writer.write_batch(std::slice::from_ref(&late))
        });

        assert!(
            matches!(appended, Err(WriteError::LockTimeout(_))),
            "{appended:?}"
        );
        assert_eq!(read(&path), kept);
    }

    #[cfg(unix)]
    #[test]
    fn a_writer_opened_before_the_prune_appends_to_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let (content, kept) = t1_and_empty_t2();
        let path = stream(&dir, &content);
        let mut writer =
            FactStreamWriter::open_with_timeout(&path, Duration::from_secs(5)).unwrap();

        PruneFile::new(&path).run(keep_all).unwrap();
        let late = fact("t3", Val::Bpm(1), 10, Operation::Assert);
        writer.write_batch(std::slice::from_ref(&late)).unwrap();

        assert_eq!(read(&path), format!("{kept}{}", line(&late)));
    }

    /// A prune that opened the stream and waits for its lock while the
    /// stream is replaced by rename reopens it and prunes the new file.
    #[cfg(unix)]
    #[test]
    fn a_prune_waiting_for_the_lock_across_a_replace_prunes_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let (content, kept) = t1_and_empty_t2();
        let path = stream(&dir, "old\n");
        let holder = File::open(&path).unwrap();
        fs2::FileExt::try_lock_exclusive(&holder).unwrap();

        let report = std::thread::scope(|scope| {
            let pruning = scope.spawn(|| {
                PruneFile::new(&path)
                    .lock_timeout(Duration::from_secs(10))
                    .run(keep_all)
            });
            std::thread::sleep(Duration::from_millis(300));
            let tmp = dir.path().join("replacement");
            std::fs::write(&tmp, &content).unwrap();
            std::fs::rename(&tmp, &path).unwrap();
            fs2::FileExt::unlock(&holder).unwrap();
            pruning.join().unwrap()
        })
        .unwrap();

        assert_eq!(report.outcome, Outcome::Rewritten);
        assert_eq!(read(&path), kept);
    }

    #[test]
    fn positions_up_to_first_change_stay_valid() {
        let dir = tempfile::tempdir().unwrap();
        let a = fact("t1", Val::Bpm(1), 0, Operation::Assert);
        let b = fact("t2", Val::Bpm(2), 1, Operation::Assert);
        let c = fact("t3", Val::Bpm(3), 2, Operation::Assert);
        let d = fact("t3", Val::Bpm(3), 3, Operation::Retract);
        let path = stream(&dir, &[&a, &b, &c, &d].map(line).concat());
        let mut reader = FactStreamReader::<String, Val, String>::open(&path).unwrap();
        reader.next().unwrap().unwrap();
        let after_a = reader.position();
        reader.next().unwrap().unwrap();
        let after_b = reader.position();

        let report = PruneFile::new(&path).run(keep_all).unwrap();

        assert_eq!(report.first_change, after_b);
        assert_eq!(report.new_len, after_b.offset());
        let from_a: Vec<F> = FactStreamReader::open_at(&path, after_a)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(from_a, vec![b]);
        assert!(
            FactStreamReader::<String, Val, String>::open_at(&path, after_b)
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[cfg(feature = "index")]
    #[test]
    fn the_entity_index_rebuilds_after_a_rewrite_and_extends_after_unchanged() {
        use crate::{EntityIndex, Update};
        let dir = tempfile::tempdir().unwrap();
        let (content, _) = t1_and_empty_t2();
        let path = stream(&dir, &content);
        let (mut index, _) = EntityIndex::<String>::open_or_build(&path).unwrap();

        let report = PruneFile::new(&path).run(keep_all).unwrap();
        assert!(report.first_change.offset() < report.old_len);
        let update = index.update(&path).unwrap();
        assert!(matches!(update, Update::Rebuilt { .. }), "{update:?}");

        let report = PruneFile::new(&path).run(keep_all).unwrap();
        assert_eq!(report.outcome, Outcome::Unchanged);
        let mut writer = FactStreamWriter::open(&path).unwrap();
        writer
            .write_batch(&[fact("t3", Val::Bpm(1), 10, Operation::Assert)])
            .unwrap();
        let update = index.update(&path).unwrap();
        assert!(matches!(update, Update::Extended { .. }), "{update:?}");
    }

    #[cfg(unix)]
    #[test]
    fn permissions_are_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (content, _) = t1_and_empty_t2();
        let path = stream(&dir, &content);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        PruneFile::new(&path).run(keep_all).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[test]
    fn a_declined_approval_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (content, kept) = t1_and_empty_t2();
        let path = stream(&dir, &content);
        let seen = Arc::new(Mutex::new(None));
        let seen_by_hook = Arc::clone(&seen);

        let result = PruneFile::new(&path)
            .approve(move |report| {
                *seen_by_hook.lock().unwrap() = Some(report.dropped_lines);
                false
            })
            .run(keep_all);

        assert!(matches!(result, Err(PruneError::NotApproved)), "{result:?}");
        assert_eq!(*seen.lock().unwrap(), Some(2));
        assert_eq!(read(&path), content);
        assert_eq!(names(&dir), vec!["facts.stream"]);

        let report = PruneFile::new(&path)
            .approve(|_| true)
            .run(keep_all)
            .unwrap();
        assert_eq!(report.outcome, Outcome::Rewritten);
        assert_eq!(read(&path), kept);
    }

    #[test]
    fn a_dry_run_takes_no_lock_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (content, _) = t1_and_empty_t2();
        let path = stream(&dir, &content);
        let holder = File::open(&path).unwrap();
        fs2::FileExt::try_lock_exclusive(&holder).unwrap();

        let plan = PruneFile::new(&path).dry_run(dropping("t1")).unwrap();
        assert_eq!(plan.dropped_lines, 3);
        assert_eq!(plan.kept_entities, 0);
        assert_eq!(read(&path), content);

        let result = PruneFile::new(&path)
            .lock_timeout(Duration::from_millis(100))
            .run(keep_all);
        assert!(
            matches!(result, Err(PruneError::Lock(WriteError::LockTimeout(_)))),
            "{result:?}"
        );
        fs2::FileExt::unlock(&holder).unwrap();
        assert_eq!(read(&path), content);
    }

    #[test]
    fn a_missing_stream_is_an_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.stream");
        let result = PruneFile::new(&path).run(keep_all);
        assert!(
            matches!(&result, Err(PruneError::Io(e)) if e.kind() == io::ErrorKind::NotFound),
            "{result:?}"
        );
    }

    #[test]
    fn a_store_prunes_its_stream_and_keeps_appending() {
        let dir = tempfile::tempdir().unwrap();
        let store: FactStore<String, Val, String> =
            FactStore::open_or_create(dir.path().join("facts.stream")).unwrap();
        let a = fact("t1", Val::Tag("x".into()), 0, Operation::Assert);
        store
            .append_batch(&[
                a.clone(),
                fact("t2", Val::Bpm(90), 1, Operation::Assert),
                fact("t2", Val::Bpm(90), 2, Operation::Retract),
            ])
            .unwrap();

        let report = store.prune(keep_all).unwrap();

        assert_eq!(report.outcome, Outcome::Rewritten);
        let later = fact("t3", Val::Bpm(1), 3, Operation::Assert);
        store.append(later.clone()).unwrap();
        let facts: Vec<F> = store.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(facts, vec![a, later]);
    }

    #[test]
    fn a_store_prunes_with_refs() {
        let dir = tempfile::tempdir().unwrap();
        let store: FactStore<String, Val, String> =
            FactStore::open_or_create(dir.path().join("facts.stream")).unwrap();
        let other = fact("other", Val::Bpm(1), 2, Operation::Assert);
        store
            .append_batch(&[
                fact("pos", Val::At { x: 1 }, 0, Operation::Assert),
                fact("track", Val::Part("pos".into()), 1, Operation::Assert),
                other.clone(),
            ])
            .unwrap();

        let report = store
            .prune_with_refs(crate::RefPolicy::new(), dropping("track"))
            .unwrap();

        assert_eq!(report.plan.kept_entities, 1);
        let facts: Vec<F> = store.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(facts, vec![other]);
    }
}
