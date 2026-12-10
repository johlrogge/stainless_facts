//! Check the laws of a [`Checkpointable`] over a stream you give it: a
//! test helper for your own projections (ADR-007).
//!
//! [`check_laws`] builds, saves, resumes and rebuilds your projection
//! with [`Checkpointed`] over every prefix of a stream and compares the
//! results. A violation almost always means the projection breaks its
//! [side of the contract](Checkpointable#your-side-of-the-contract): it
//! depends on something besides the facts and their order, or it does not
//! resume to what its
//! [`serialize_checkpoint`](Checkpointable::serialize_checkpoint) wrote, or
//! that does not write deterministically.
//!
//! States are compared as `serialize_checkpoint` writes them, so what it
//! leaves out (such as the touched set of a [`Folding`](crate::Folding))
//! is never compared: two projections that differ only there pass.
//!
//! It needs no test framework: call it from a unit test with streams you
//! write by hand, or from a property test with generated ones. Include
//! what your projection must survive: retracts, backdated timestamps,
//! attributes your value type does not know, lines the reader rejects,
//! blank lines, and a torn last line.
//!
//! # Example
//!
//! ```
//! use serde::{Deserialize, Serialize};
//! use stainless_facts::index::projection_laws::check_laws;
//! use stainless_facts::index::{Aggregates, CheckpointId};
//! use stainless_facts::{Fact, FactAggregator, Operation, SchemaVersion};
//!
//! #[derive(Debug, Clone, Serialize, Deserialize)]
//! #[serde(tag = "t", content = "v")]
//! enum Track {
//!     Title(String),
//! }
//!
//! impl SchemaVersion for Track {}
//!
//! #[derive(Default, Serialize, Deserialize)]
//! struct Titles(Vec<String>);
//!
//! impl FactAggregator<u64, Track, String> for Titles {
//!     fn assert(&mut self, Track::Title(title): &Track, _: &String) {
//!         self.0.push(title.clone());
//!     }
//!     fn retract(&mut self, Track::Title(title): &Track, _: &String) {
//!         self.0.retain(|t| t != title);
//!     }
//! }
//!
//! let at = "2024-01-01T00:00:00Z".parse().unwrap();
//! let line = |e: u64, title: &str, op| {
//!     let fact = Fact::new(e, Track::Title(title.into()), at, "me".to_owned(), op);
//!     format!("{}\n", fact.to_line().unwrap())
//! };
//! let stream = [
//!     line(1, "Song", Operation::Assert),
//!     // A newer writer's attribute, and a line no reader accepts.
//!     r#"[2,{"t":"Rating","v":5},"2024-01-01T00:00:00Z","me","Assert"]"#.to_owned() + "\n",
//!     "junk\n".to_owned(),
//!     line(1, "Song", Operation::Retract),
//!     line(2, "Other", Operation::Assert),
//! ]
//! .concat();
//!
//! let id = CheckpointId::new("titles", 1).unwrap();
//! check_laws::<Aggregates<u64, Titles>, u64, Track, String>(stream, id).unwrap();
//! ```

use super::projection::{AsCheckpoint, Checkpointable, Checkpointed};
use super::{IndexError, Opened, Saved, Staleness, Unusable, Update};
use crate::io::{FactStreamReader, ReadError};
use crate::{Attr, SchemaVersion, StreamPosition};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// One of the laws of ADR-007 that [`check_laws`] checks.
///
/// New variants may be added in minor releases, so a `match` needs a
/// wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Law {
    /// Law 1: a checkpoint saved after a prefix and updated to the end
    /// equals a cold build, without a rebuild.
    Split,
    /// Law 2: a cold build equals the projection's origin folded over
    /// every fact an `OpenFact` reader accepts, in log order.
    Reader,
    /// Law 3: a checkpoint of a stream that was truncated or replaced, a
    /// torn checkpoint, or one for another projection version or type, is
    /// rebuilt, and equals law 2.
    Rebuild,
    /// Law 4: an update with no new lines changes nothing and saves
    /// nothing.
    Idempotent,
}

impl fmt::Display for Law {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Law::Split => "split",
            Law::Reader => "reader",
            Law::Rebuild => "rebuild",
            Law::Idempotent => "idempotent",
        })
    }
}

/// A law [`check_laws`] found broken, where, and how.
///
/// New fields may be added in minor releases.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LawViolation {
    /// The law.
    pub law: Law,
    /// The line boundary of the stream it was broken at, if it depends on
    /// one: the length of the prefix the checkpoint was saved for (split)
    /// or truncated to (rebuild).
    pub at: Option<StreamPosition>,
    /// What differed: for a state, both serialized as JSON.
    pub detail: String,
}

impl fmt::Display for LawViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the {} law is broken", self.law)?;
        if let Some(at) = self.at {
            write!(f, " at byte {}", at.offset())?;
        }
        write!(f, ": {}", self.detail)
    }
}

impl std::error::Error for LawViolation {}

/// A directory under the system's temporary directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        loop {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let name = format!(
                "stainless-facts-laws-{}-{}-{nanos}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let dir = base.join(name);
            match std::fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("cannot create a scratch directory in {base:?}: {e}"),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The projection's state, as saved: what the laws compare.
fn state<P, E, V, S>(checkpointed: &Checkpointed<P, E, V, S>) -> String
where
    P: Checkpointable<E, V, S>,
{
    saved(checkpointed.get())
}

/// `projection` as its [`Checkpointable::serialize_checkpoint`] writes it.
fn saved<P, E, V, S>(projection: &P) -> String
where
    P: Checkpointable<E, V, S>,
{
    serde_json::to_string(&AsCheckpoint::<P, E, V, S>::new(projection))
        .expect("the projection serializes")
}

fn ok<T>(result: Result<T, IndexError>, what: &str) -> T {
    result.unwrap_or_else(|e| panic!("{what} failed: {e}"))
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap_or_else(|e| panic!("cannot write {path:?}: {e}"));
}

/// The state, end, skipped lines and count of a checkpoint, as compared.
fn summary<P, E, V, S>(checkpointed: &Checkpointed<P, E, V, S>) -> (String, String)
where
    P: Checkpointable<E, V, S>,
{
    let rest = format!(
        "end {}, {} observed, skipped {:?}",
        checkpointed.end().offset(),
        checkpointed.observed(),
        checkpointed
            .skipped()
            .iter()
            .map(|p| p.offset())
            .collect::<Vec<_>>()
    );
    (state(checkpointed), rest)
}

fn differs(expected: &(String, String), found: &(String, String)) -> Option<String> {
    (expected != found).then(|| {
        format!(
            "expected {} ({}), found {} ({})",
            expected.0, expected.1, found.0, found.1
        )
    })
}

/// Check laws 1 to 4 of [`Checkpointable`] for `P` over `stream` (the bytes of
/// a fact stream, as [`Fact::to_line`](crate::Fact::to_line) plus `'\n'`
/// writes each line), with `config`:
///
/// - **reader:** a cold build equals [`Checkpointable::origin`] folded over
///   every fact a [`FactStreamReader<E, Attr<V>, S>`] yields;
/// - **idempotent:** opening a checkpoint of the whole stream again reads
///   nothing, changes nothing and saves nothing;
/// - **split:** for every line boundary `k` (the start, and just past each
///   `'\n'`), a checkpoint saved for the first `k` bytes, opened again
///   once the stream is whole, is extended, not rebuilt, to exactly the
///   cold build;
/// - **rebuild:** for every line boundary before the end, the checkpoint of
///   the whole stream, opened when the stream was truncated there, is
///   rebuilt to exactly a cold build of the prefix; the checkpoint opened
///   over a stream of the same length that was replaced (with blank lines)
///   is rebuilt to a cold build of that stream; and a torn checkpoint, and
///   one recorded for another projection version or projection type, are
///   rebuilt to the cold build.
///
/// States are compared as [`Checkpointable::serialize_checkpoint`] writes
/// them (what it leaves out is never compared), with the end,
/// the number of facts observed and the skipped lines. Law 5 (snapshot)
/// is a property of [`Checkpointed`], not of the projection, and is not
/// checked here.
///
/// It writes the stream and checkpoints to a fresh directory under
/// [`std::env::temp_dir`], removed afterwards, the checkpoint at
/// [`Checkpointed::checkpoint_path`]. It reads every prefix of the stream
/// a few times, so the cost grows with the square of the number of lines:
/// keep the streams small (tens of lines).
///
/// # Errors
///
/// The first [`LawViolation`] found.
///
/// # Panics
///
/// If the scratch directory cannot be written, or [`Checkpointed`] fails
/// with an [`IndexError`] (an I/O error, or
/// [`IndexError::InvalidName`] for a name that is not safe in a file
/// name), or the projection does not serialize.
pub fn check_laws<P, E, V, S>(
    stream: impl AsRef<[u8]>,
    config: P::Config,
) -> Result<(), LawViolation>
where
    P: Checkpointable<E, V, S>,
    E: DeserializeOwned,
    V: Serialize + DeserializeOwned + SchemaVersion,
    S: DeserializeOwned,
{
    let bytes = stream.as_ref();
    let scratch = Scratch::new();
    let path = scratch.0.join("facts.stream");
    let checkpoint = ok(
        Checkpointed::<P, E, V, S>::checkpoint_path(&path, &config),
        "checkpoint_path",
    );
    let open = |config: &P::Config| {
        ok(
            Checkpointed::<P, E, V, S>::open_or_build(&path, config.clone()),
            "open_or_build",
        )
    };
    let violation =
        |law, at: Option<StreamPosition>, detail: String| LawViolation { law, at, detail };

    write(&path, bytes);
    let cold = ok(
        Checkpointed::<P, E, V, S>::build(&path, config.clone()),
        "build",
    );
    let expected = summary(&cold);

    // Reader.
    let mut folded = P::origin(config.clone());
    let reader = FactStreamReader::<E, Attr<V>, S>::open(&path)
        .unwrap_or_else(|e| panic!("opening the reader failed: {e}"));
    for item in reader {
        match item {
            Ok(fact) => folded.observe(fact),
            Err(ReadError::Deserialization(_)) => {}
            Err(e) => panic!("reading the stream failed: {e}"),
        }
    }
    let folded = saved::<P, E, V, S>(&folded);
    if folded != expected.0 {
        return Err(violation(
            Law::Reader,
            None,
            format!("a reader's fold is {folded}, a cold build {}", expected.0),
        ));
    }

    // Idempotent.
    let (_, opened) = open(&config);
    if !matches!(
        opened,
        Opened::Built {
            save: Saved::Written,
            ..
        }
    ) {
        return Err(violation(
            Law::Idempotent,
            None,
            format!("the first open did not build and save: {opened:?}"),
        ));
    }
    let saved = std::fs::read(&checkpoint).expect("the checkpoint was saved");
    let (again, opened) = open(&config);
    let unchanged = matches!(
        &opened,
        Opened::Updated { update, save: Saved::NotNeeded } if !update.changed()
    );
    if !unchanged {
        return Err(violation(
            Law::Idempotent,
            None,
            format!("opening again changed something: {opened:?}"),
        ));
    }
    if let Some(detail) = differs(&expected, &summary(&again)) {
        return Err(violation(Law::Idempotent, None, detail));
    }
    if std::fs::read(&checkpoint).ok().as_deref() != Some(&saved[..]) {
        return Err(violation(
            Law::Idempotent,
            None,
            "opening again rewrote the checkpoint".to_owned(),
        ));
    }

    // A torn checkpoint, and one recorded for another projection version
    // or projection type (the header comes first, so the first occurrence
    // of a header field is the header's).
    let version = P::version(&config);
    let edited = |field: &str, from: String, to: String| {
        let text = String::from_utf8_lossy(&saved).into_owned();
        let from = format!("\"{field}\":{from}");
        let to = format!("\"{field}\":{to}");
        assert!(text.contains(&from), "the checkpoint has no {from}");
        text.replacen(&from, &to, 1).into_bytes()
    };
    let unusable = [
        ("a torn checkpoint", saved[..saved.len() / 2].to_vec()),
        (
            "a checkpoint of another projection version",
            edited(
                "projection_version",
                version.to_string(),
                version.wrapping_add(1).to_string(),
            ),
        ),
        (
            "a checkpoint of another projection type",
            edited(
                "projection_type",
                serde_json::to_string(std::any::type_name::<P>()).expect("a string serializes"),
                "\"other::Projection\"".to_owned(),
            ),
        ),
    ];
    for (what, file) in unusable {
        write(&checkpoint, &file);
        let (rebuilt, opened) = open(&config);
        if !matches!(
            opened,
            Opened::Built {
                reason: Unusable::Unreadable(_),
                save: Saved::Written,
            }
        ) {
            return Err(violation(
                Law::Rebuild,
                None,
                format!("{what} was not rebuilt and saved: {opened:?}"),
            ));
        }
        if let Some(detail) = differs(&expected, &summary(&rebuilt)) {
            return Err(violation(Law::Rebuild, None, format!("{what}: {detail}")));
        }
    }

    // A replaced stream of the same length: blank lines, if that changes
    // the bytes the staleness check hashes (the last 4 KiB before `end`).
    let end = cold.end().offset() as usize;
    let window = end - end.min(4096);
    if bytes[window..end].iter().any(|&b| b != b'\n') {
        let mut replaced = vec![b'\n'; end];
        replaced.extend_from_slice(&bytes[end..]);
        write(&checkpoint, &saved);
        write(&path, &replaced);
        let fresh = summary(&ok(
            Checkpointed::<P, E, V, S>::build(&path, config.clone()),
            "build",
        ));
        let (rebuilt, opened) = open(&config);
        let replaced_rebuilt = matches!(
            opened,
            Opened::Updated {
                update: Update::Rebuilt {
                    reason: Staleness::Replaced { .. },
                    ..
                },
                ..
            }
        );
        if !replaced_rebuilt {
            return Err(violation(
                Law::Rebuild,
                None,
                format!("a replaced stream was not rebuilt: {opened:?}"),
            ));
        }
        if let Some(detail) = differs(&fresh, &summary(&rebuilt)) {
            return Err(violation(
                Law::Rebuild,
                None,
                format!("a replaced stream: {detail}"),
            ));
        }
        write(&path, bytes);
    }

    let boundaries = std::iter::once(0).chain(
        bytes
            .iter()
            .enumerate()
            .filter(|(_, &b)| b == b'\n')
            .map(|(i, _)| i + 1),
    );
    for k in boundaries {
        let at = Some(StreamPosition::from_offset(k as u64));
        let prefix = &bytes[..k];

        // Rebuild: the whole stream's checkpoint over a truncated stream.
        if (k as u64) < cold.end().offset() {
            write(&checkpoint, &saved);
            write(&path, prefix);
            let fresh = summary(&ok(
                Checkpointed::<P, E, V, S>::build(&path, config.clone()),
                "build",
            ));
            let (truncated, opened) = open(&config);
            let rebuilt = matches!(
                opened,
                Opened::Updated {
                    update: Update::Rebuilt { .. },
                    ..
                }
            );
            if !rebuilt {
                return Err(violation(
                    Law::Rebuild,
                    at,
                    format!("a truncated stream was not rebuilt: {opened:?}"),
                ));
            }
            if let Some(detail) = differs(&fresh, &summary(&truncated)) {
                return Err(violation(Law::Rebuild, at, detail));
            }
        }

        // Split: a checkpoint of the prefix, opened over the whole stream.
        let _ = std::fs::remove_file(&checkpoint);
        write(&path, prefix);
        open(&config);
        write(&path, bytes);
        let (resumed, opened) = open(&config);
        let extended = matches!(
            opened,
            Opened::Updated {
                update: Update::Extended { .. },
                ..
            }
        );
        if !extended {
            return Err(violation(
                Law::Split,
                at,
                format!("the checkpoint was not extended: {opened:?}"),
            ));
        }
        if let Some(detail) = differs(&expected, &summary(&resumed)) {
            return Err(violation(Law::Split, at, detail));
        }
    }
    Ok(())
}
