//! Indexes from entity, or from ref target, to the positions of lines in
//! a fact stream.
//!
//! An [`EntityIndex`] lets a reader fetch the facts of one entity without
//! scanning the whole stream: [`EntityIndex::read`] seeks straight to that
//! entity's lines. The index is built by one scan
//! ([`EntityIndex::build`]) and kept current by scanning only what was
//! appended since ([`EntityIndex::update`]).
//!
//! Each line is classified by decoding only its entity (as
//! [`peek_entity`](crate::peek_entity) does), so lines whose value type
//! this reader does not know are still indexed. A line whose entity does
//! not decode as `E`, or that is not a well-formed five-element line, is
//! recorded in [`EntityIndex::skipped`]. Blank lines are neither. The cost
//! of a scan is proportional to the bytes scanned: the parts of a line
//! after the entity are skipped without being decoded, but are still
//! tokenized.
//!
//! # Staleness
//!
//! A fact stream is append-only, so an index stays valid as the stream
//! grows. Before using the stream, the index checks that it still covers a
//! prefix of it: the stream must be at least as long as the indexed part
//! (else [`Staleness::Truncated`]), and the last 4 KiB before
//! [`EntityIndex::end`] must hash (FNV-1a, 64 bit) to what they did when
//! indexed (else [`Staleness::Replaced`]). [`update`](EntityIndex::update)
//! rebuilds a stale index; [`read`](EntityIndex::read) and
//! [`read_subtree`] report [`IndexError::Stale`].
//!
//! The check is cheap, not exhaustive: a change that keeps the stream at
//! least as long and leaves those last 4 KiB intact is not detected by
//! `update`. Reading also checks that each line it reads still belongs to
//! the entity it is listed under (else [`Staleness::Moved`]), so a line
//! rewritten in place for another entity is not returned as this one's.
//! A rewrite that keeps the entity is still not detected.
//!
//! # Persistence
//!
//! [`update`](EntityIndex::update) works in memory. To keep an index
//! between runs, [`save`](EntityIndex::save) it to a sidecar file next to
//! the stream ([`sidecar_path`](EntityIndex::sidecar_path)) and
//! [`load`](EntityIndex::load) it later, or let
//! [`open_or_build`](EntityIndex::open_or_build) do all of it: load the
//! sidecar and update it, or build from the stream if the sidecar is
//! missing or unusable, then save if anything changed. If the stream is
//! missing, nothing is saved.
//!
//! The sidecar is a single JSON object, version 1. Saving replaces it
//! atomically. A sidecar for a different entity type (by
//! [`std::any::type_name`]), or whose fields contradict each other, is not
//! loaded.
//!
//! # Reverse index
//!
//! A [`ReverseIndex`] (Datomic's VAET, for refs only) answers "who refers
//! to this entity?" from memory: for each ref target it lists the
//! referring entities and their ref values, with liveness and the
//! positions of their lines. It is built, updated, checked and saved like
//! the entity index, in its own sidecar (`<stream>.vaet`), and also
//! records the value type, the ref tags and
//! [`SchemaVersion::SCHEMA_VERSION`](crate::SchemaVersion::SCHEMA_VERSION),
//! so a sidecar written for another schema is rebuilt.
//!
//! # Value index
//!
//! A [`ValueIndex`] (Datomic's AVET, for the attributes you opt in by tag)
//! answers "which entity has this value?" from memory: for each opted-in
//! attribute and each of its values it lists the entities holding it, with
//! liveness and the positions of their lines. It agrees with a reader:
//! each line is decoded as an [`OpenFact<E, V, S>`](crate::OpenFact)
//! decodes it and values are told apart by [`Attr<V>`](crate::Attr)'s own
//! `Eq`, so serde aliases, unknown attributes and integers wider than 64
//! bits mean what they mean to the reader, and a value is live on an
//! entity iff it is in that entity's [`LiveSet`](crate::LiveSet) for the
//! attribute. The value type must be `Eq + Hash`. It is built, updated,
//! checked and saved like the entity index, in its own sidecar
//! (`<stream>.avet`), stores each value as the attribute text of the line
//! it was first read from and decodes it back on load as the reader does,
//! and also records the entity, value and provenance types,
//! [`SchemaVersion::SCHEMA_VERSION`](crate::SchemaVersion::SCHEMA_VERSION),
//! the opted-in tags and the version of this crate's decoding (with a
//! probe of serde_json's), so a sidecar for others is rebuilt.
//!
//! # Attribute index
//!
//! An [`AttributeIndex`] (Datomic's AEVT, for every attribute) answers
//! "which entities have this attribute?" from memory: for each attribute
//! it lists the entities seen with it, the values live on each now, in
//! exactly the order of a reader's [`LiveSet`](crate::LiveSet), and the
//! positions of their lines. It decodes lines as the value index does,
//! needs no list of attributes, and is built, updated, checked and saved
//! like the entity index, in its own sidecar (`<stream>.aevt`), with the
//! same header fields as the value index but the tags.
//!
//! Both re-check, on the first update after a load, the lines they read as
//! attributes the value type did not know, and the lines it read under
//! another tag than their own (a catch-all variant, or an alias), so a
//! variant added to it rebuilds them ([`Staleness::SchemaChanged`]) without
//! a version bump; and
//! both fail the load with [`Staleness::SchemaChanged`] (so
//! `open_or_build` rebuilds) when a stored value no longer decodes as the
//! value type, for example after a variant was removed.
//!
//! # Subtrees
//!
//! [`read_subtree`] reads an entity and everything it owns through
//! component refs (ADR-002), transitively, without folding the whole
//! stream. Conflicts with owners outside the subtree are not visible; see
//! its documentation.
//!
//! # Async
//!
//! The index does blocking file I/O. From async code, call it inside
//! `tokio::task::spawn_blocking`.

mod attr_line;
mod attribute;
mod entities;
mod projection;
pub mod projection_laws;
mod reverse;
mod sidecar;
mod value;

pub use attribute::{AttributeIndex, Holding};
pub use entities::{read_subtree, EntityIndex, Subtree};
pub use projection::{Aggregates, CheckpointId, Checkpointable, Checkpointed};
pub use reverse::{Referrer, ReverseIndex};
pub use value::{HeldValue, Holder, ValueIndex};

use crate::StreamPosition;
use std::io;
use std::path::PathBuf;
use thiserror::Error;

/// Why an index no longer describes its stream.
///
/// New variants, and new fields in a variant, may be added in minor
/// releases, so a `match` needs a wildcard arm and variant patterns need
/// `..`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Staleness {
    /// The stream is shorter than the indexed part. A missing stream has
    /// length 0.
    #[non_exhaustive]
    Truncated {
        /// The end of the indexed part.
        end: StreamPosition,
        /// The length of the stream.
        len: u64,
    },
    /// The bytes just before the end of the indexed part changed.
    #[non_exhaustive]
    Replaced {
        /// The end of the indexed part.
        end: StreamPosition,
    },
    /// A line recorded as skipped now decodes with the index's entity type,
    /// so the entity type changed since the index was built. Reported by
    /// an [`EntityIndex`], which decodes nothing but the entity.
    #[non_exhaustive]
    EntityTypeChanged {
        /// The first skipped line that now decodes.
        at: StreamPosition,
    },
    /// A line the index lists under an entity now belongs to another
    /// entity, or no longer has an entity of type `E`, or its position is
    /// no longer the start of a line: an older line was rewritten in place.
    /// Found by [`EntityIndex::read`] and
    /// [`read_subtree`], which check each line they read; not by
    /// [`EntityIndex::update`], which only checks the anchor window.
    ///
    /// For a [`ReverseIndex`], found by
    /// [`read_referrers`](ReverseIndex::read_referrers): a line it lists
    /// for a referrer no longer has that referrer's source and value, the
    /// last line of a referrer no longer has the operation its liveness
    /// was derived from, or a position is no longer the start of a line.
    #[non_exhaustive]
    Moved {
        /// The line that changed.
        at: StreamPosition,
    },
    /// A line a [`ReverseIndex`], a [`ValueIndex`] or an [`AttributeIndex`]
    /// recorded as skipped is no longer skipped, so what the index decodes
    /// changed since it was built. For a `ReverseIndex`, for example, a ref
    /// attribute's payload that did not decode now does: the value type, or
    /// the entity type, changed. For a `ValueIndex` or an `AttributeIndex`,
    /// the entity, value or provenance type may have changed, or how this
    /// build reads a line (a newer crate or dependency that accepts more).
    ///
    /// For a `ValueIndex` or an `AttributeIndex`, it also fires when a line
    /// the index read as an attribute the value type did not know (an
    /// [`UnknownAttribute`](crate::UnknownAttribute)) now decodes as a
    /// known value: a variant was added to the value type. Adding a variant
    /// therefore needs no
    /// [`SCHEMA_VERSION`](crate::SchemaVersion::SCHEMA_VERSION) bump. It
    /// fires too when a line the index read as a known value under another
    /// tag than the line's own (a `#[serde(other)]` catch-all, or an
    /// alias) no longer does: a variant was added beside a catch-all. (A
    /// `Checkpointed` projection re-checks the same lines.) And
    /// [`ValueIndex::load`] and [`AttributeIndex::load`] fail with it when
    /// a stored value no longer decodes as the value type (a variant was
    /// removed, a payload type changed), or no longer serializes under its
    /// tag, or two stored values now decode to one; `at` is then the first
    /// line of the value.
    ///
    /// It also fires when the line is now irrelevant rather than indexed
    /// (for a `ReverseIndex`, it decodes to a value that is not a ref). The
    /// rebuild then changes only the skipped lines, so it costs one rebuild
    /// that a finer check could have avoided, but never gives a wrong
    /// answer.
    #[non_exhaustive]
    SchemaChanged {
        /// The first line, skipped, read as unknown, read under another
        /// tag, or with a stored value that no longer decodes, that the
        /// index now reads differently.
        at: StreamPosition,
    },
}

impl std::fmt::Display for Staleness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Staleness::Truncated { end, len } => write!(
                f,
                "the stream is {len} bytes long, shorter than the indexed {} bytes",
                end.offset()
            ),
            Staleness::Replaced { end } => write!(
                f,
                "the bytes before byte {} changed since they were indexed",
                end.offset()
            ),
            Staleness::EntityTypeChanged { at } => write!(
                f,
                "the skipped line at byte {} now decodes with the entity type",
                at.offset()
            ),
            Staleness::Moved { at } => write!(
                f,
                "the line at byte {} is no longer what the index lists there",
                at.offset()
            ),
            Staleness::SchemaChanged { at } => write!(
                f,
                "the line at byte {} is read differently than when it was indexed, so the schema changed",
                at.offset()
            ),
        }
    }
}

/// What [`EntityIndex::update`] did.
///
/// New variants, and new fields in a variant, may be added in minor
/// releases, so a `match` needs a wildcard arm and variant patterns need
/// `..`.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Update {
    /// The index was current, and the lines appended since were added.
    #[non_exhaustive]
    Extended {
        /// Lines added to an entity.
        indexed: u64,
        /// Lines added to [`EntityIndex::skipped`].
        skipped: u64,
        /// Whether [`EntityIndex::end`] moved. It can move with no lines
        /// added, past blank lines.
        end_moved: bool,
    },
    /// The index was stale and was rebuilt from the start of the stream.
    #[non_exhaustive]
    Rebuilt {
        /// Why the index was stale.
        reason: Staleness,
        /// Lines indexed by the rebuild.
        indexed: u64,
        /// Lines skipped by the rebuild.
        skipped: u64,
    },
}

impl Update {
    /// Whether the update changed the index, so a saved copy is out of
    /// date: always for [`Rebuilt`](Self::Rebuilt), and for
    /// [`Extended`](Self::Extended) when it added a line or moved
    /// [`EntityIndex::end`] (also past blank lines only).
    pub fn changed(&self) -> bool {
        match *self {
            Update::Extended {
                indexed,
                skipped,
                end_moved,
            } => end_moved || indexed + skipped > 0,
            Update::Rebuilt { .. } => true,
        }
    }
}

/// An error from building, updating, reading or querying an
/// [`EntityIndex`], a [`ReverseIndex`], a [`ValueIndex`] or an
/// [`AttributeIndex`].
///
/// New variants, and new fields in a struct variant, may be added in minor
/// releases, so a `match` needs a wildcard arm and struct variant patterns
/// need `..`.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IndexError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    /// The index file is not valid JSON or does not match the format.
    #[error("Invalid index JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// The index file is JSON, but not the index this reader expects (its `format` differs, or a required header field is missing).
    #[error("Not an index of this kind")]
    NotAnIndex,

    /// The index file has a format version this crate does not read.
    #[error("Unsupported index version {found} (expected {expected})")]
    #[non_exhaustive]
    UnsupportedVersion { found: u64, expected: u64 },

    /// The index file was written for a different entity type.
    #[error("Index was built for entity type {found}, not {expected}")]
    #[non_exhaustive]
    EntityTypeMismatch { found: String, expected: String },

    /// A header field of the index file, other than the entity type
    /// ([`EntityTypeMismatch`](Self::EntityTypeMismatch)), does not match
    /// this reader: for a [`ReverseIndex`], the `value_type`, `ref_tags` or
    /// `schema_version`; for a [`ValueIndex`] or an [`AttributeIndex`], the
    /// `value_type`, `source_type`, `schema_version`, `decode_version` or
    /// the `probe`, and for a `ValueIndex` also the `tags`. `found` and `expected` are
    /// the field's values as JSON, except that a string where a string is
    /// expected is given as it is, without quotes.
    #[error("Index header field {field} is {found}, expected {expected}")]
    #[non_exhaustive]
    HeaderMismatch {
        /// The name of the header field.
        field: &'static str,
        /// The value in the index file.
        found: String,
        /// The value this reader writes.
        expected: String,
    },

    /// The index file lists the same entity twice.
    #[error("Index lists an entity more than once")]
    DuplicateEntity,

    /// The index file's fields contradict each other; the message names
    /// the failed check.
    #[error("Index is inconsistent: {0}")]
    Inconsistent(&'static str),

    /// The index no longer describes the stream; see [`Staleness`].
    #[error("Index is stale: {0}")]
    Stale(Staleness),

    /// A [`ValueIndex`] was asked about an attribute whose tag it was not
    /// built for, so it cannot answer (rather than answering "none").
    #[error("Tag {tag} is not indexed")]
    #[non_exhaustive]
    NotIndexed {
        /// The tag asked about.
        tag: String,
    },

    /// A value to look up in a [`ValueIndex`] cannot be looked up; `reason`
    /// says why.
    #[error("Value cannot be looked up: {reason}")]
    #[non_exhaustive]
    InvalidValue {
        /// Why the value cannot be looked up.
        reason: InvalidValueReason,
    },

    /// A [`ValueIndex`] or an [`AttributeIndex`] met a line that an
    /// [`OpenFact`](crate::OpenFact) reader accepts, decoded as a value of
    /// your value type, but that value has no serialized tag: it does not
    /// serialize, or not to an object with a string `t` (`reason` says
    /// which). The index needs the tag to place the value, so it refuses
    /// to build or update rather than skip the line. This is a bug in the
    /// value type (for example an untagged variant), not in the data: an
    /// [`AttributeIndex`] reports it for any such line, a [`ValueIndex`]
    /// never (no tag it was built for can match the value, so the line is
    /// not one of its attributes).
    #[error("Line at byte {} cannot be indexed: {reason}", at.offset())]
    #[non_exhaustive]
    UnindexableLine {
        /// The line.
        at: StreamPosition,
        /// Why its value cannot be indexed.
        reason: InvalidValueReason,
    },

    /// A checkpoint name ([`CheckpointId::new`],
    /// [`Checkpointable::name`]) cannot name a file: it is empty, longer
    /// than 255 bytes, starts with `.`, or has a character other than an
    /// ASCII letter, a digit, `-`, `_` or `.`.
    #[error("Checkpoint name {name:?} is not safe in a file name")]
    #[non_exhaustive]
    InvalidName {
        /// The name.
        name: String,
    },

    /// The index or checkpoint file given is the stream itself (the same
    /// path, a symlink to it, or, on Unix, a hard link): saving it would
    /// replace the stream. Nothing was read or written.
    #[error("{} is the stream itself, so it cannot be its index or checkpoint", path.display())]
    #[non_exhaustive]
    SidecarIsStream {
        /// The index or checkpoint path given.
        path: PathBuf,
    },

    /// [`Checkpointed::open_or_build_at`] was given the path of an existing
    /// file that this crate did not write (not a checkpoint, not even a
    /// torn one), so it does not replace it. Reported as the
    /// [`Saved::Failed`] of the open: the projection is built and current.
    #[error("{} is not a checkpoint this crate wrote, so it is not replaced", path.display())]
    #[non_exhaustive]
    ForeignFile {
        /// The file.
        path: PathBuf,
    },
}

/// Why a value cannot be looked up in a [`ValueIndex`]
/// ([`IndexError::InvalidValue`]), or a line's value cannot be indexed
/// ([`IndexError::UnindexableLine`]).
///
/// New variants may be added in minor releases, so a `match` needs a
/// wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidValueReason {
    /// The value does not serialize to JSON with serde_json (for example a
    /// map whose keys are not strings).
    NotJson,
    /// A whole value does not serialize as an object with a string `t`, or
    /// `{"t": tag, "v": payload}` does not decode as an
    /// [`Attr`](crate::Attr) (for example a payload with a number outside
    /// the range of `f64`).
    NotAnAttribute,
}

impl std::fmt::Display for InvalidValueReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            InvalidValueReason::NotJson => "it does not serialize to JSON",
            InvalidValueReason::NotAnAttribute => {
                "not an attribute: an object with a string `t` that decodes as one"
            }
        })
    }
}

/// What [`EntityIndex::open_or_build`] did.
///
/// New variants, and new fields in a variant, may be added in minor
/// releases, so a `match` needs a wildcard arm and variant patterns need
/// `..`.
#[derive(Debug)]
#[non_exhaustive]
pub enum Opened {
    /// The sidecar was loaded and brought up to date with the stream.
    #[non_exhaustive]
    Updated {
        /// What the update did.
        update: Update,
        /// Whether the sidecar was saved.
        save: Saved,
    },
    /// The sidecar could not be used, so the index was built from the
    /// stream.
    #[non_exhaustive]
    Built {
        /// Why the sidecar could not be used.
        reason: Unusable,
        /// Whether the sidecar was saved.
        save: Saved,
    },
}

/// Whether [`EntityIndex::open_or_build`] saved the sidecar.
///
/// New variants may be added in minor releases, so a `match` needs a
/// wildcard arm.
#[derive(Debug)]
#[non_exhaustive]
pub enum Saved {
    /// The index changed, and the sidecar was written.
    Written,
    /// The index did not change, so the sidecar was not written.
    NotNeeded,
    /// The stream is missing, so no sidecar was written and an existing
    /// one was left as it is.
    Skipped,
    /// The index changed, but saving failed (or checking whether the
    /// stream exists failed). The sidecar is unchanged, and the returned
    /// index is still current; the next `open_or_build` tries again.
    Failed(IndexError),
}

/// Why [`EntityIndex::open_or_build`] could not use the sidecar.
///
/// New variants may be added in minor releases, so a `match` needs a
/// wildcard arm.
#[derive(Debug)]
#[non_exhaustive]
pub enum Unusable {
    /// There was no sidecar.
    Missing,
    /// The sidecar could not be read or loaded: torn, not an index, a
    /// different version or entity type, and so on.
    Unreadable(IndexError),
}

#[cfg(test)]
mod tests {
    use super::sidecar::{fnv1a64, open_stream, ANCHOR_WINDOW};
    use super::*;
    use crate::io::{read_lines_at, FactStreamReader, FactStreamWriter, ReadError};
    use crate::{Attr, Fact, Operation, StreamPosition};
    use proptest::prelude::*;
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use std::io::Write;
    use std::path::Path;
    use std::path::PathBuf;
    use tempfile::NamedTempFile;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "t", content = "v")]
    enum Song {
        Title(String),
        Plays(u16),
    }

    type Index = EntityIndex<String>;
    type SongFact = Fact<String, Song, String>;

    const TS: &str = "2024-01-15T10:00:00Z";

    fn fact(entity: &str, n: u16) -> SongFact {
        Fact::new(
            entity.to_string(),
            Song::Plays(n),
            TS.parse().unwrap(),
            "alice".to_string(),
            Operation::Assert,
        )
    }

    fn line(entity: &str, n: u16) -> String {
        format!("{}\n", fact(entity, n).to_line().unwrap())
    }

    fn append(path: &Path, bytes: &[u8]) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(bytes).unwrap();
    }

    fn pos(offset: usize) -> StreamPosition {
        StreamPosition::from_offset(offset as u64)
    }

    fn file_len(path: &Path) -> StreamPosition {
        StreamPosition::from_offset(std::fs::metadata(path).unwrap().len())
    }

    /// Write `lines` to `path` (replacing it) and return each line's start.
    fn write_lines(path: &Path, lines: &[&str]) -> Vec<StreamPosition> {
        let mut starts = Vec::new();
        let mut at = 0;
        for line in lines {
            starts.push(pos(at));
            at += line.len();
        }
        std::fs::write(path, lines.concat()).unwrap();
        starts
    }

    fn extended(indexed: u64, skipped: u64, end_moved: bool) -> Update {
        Update::Extended {
            indexed,
            skipped,
            end_moved,
        }
    }

    fn ok_facts<V>(
        items: Vec<Result<Fact<String, V, String>, ReadError>>,
    ) -> Vec<Fact<String, V, String>> {
        items.into_iter().filter_map(Result::ok).collect()
    }

    // ------------------------------------------------------------------
    // Building and querying
    // ------------------------------------------------------------------

    #[test]
    fn build_records_positions_per_entity_in_first_appearance_order() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let (b1, a1, b2, a2) = (line("b", 1), line("a", 1), line("b", 2), line("a", 2));
        let starts = write_lines(path, &[&b1, &a1, "garbage\n", &b2, "  \r\n", &a2]);

        let index = Index::build(path).unwrap();

        let entities: Vec<&String> = index.entities().collect();
        assert_eq!(entities, ["b", "a"]);
        assert_eq!(index.entities().len(), 2);
        assert_eq!(index.positions("b"), &[starts[0], starts[3]]);
        assert_eq!(index.positions("a"), &[starts[1], starts[5]]);
        assert!(index.positions("missing").is_empty());
        assert_eq!(index.skipped(), &[starts[2]]);
        assert_eq!(index.indexed(), 4);
        assert_eq!(index.end(), file_len(path));
    }

    #[test]
    fn build_on_a_missing_stream_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::build(dir.path().join("missing")).unwrap();
        assert_eq!(index.entities().len(), 0);
        assert_eq!(index.end(), StreamPosition::START);
        assert_eq!(index.indexed(), 0);
        assert!(index.skipped().is_empty());
    }

    #[test]
    fn read_returns_the_entity_facts_in_log_order() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let lines = [line("a", 1), line("b", 1), line("a", 2), line("a", 3)];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_lines(path, &refs);

        let index = Index::build(path).unwrap();
        let facts = ok_facts(index.read::<Song, String, str>(path, "a").unwrap());
        assert_eq!(facts, vec![fact("a", 1), fact("a", 2), fact("a", 3)]);
        assert!(index
            .read::<Song, String, str>(path, "missing")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn update_without_changes_is_extended_and_unchanged() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1)]);
        let mut index = Index::build(path).unwrap();
        let before = index.clone();

        let update = index.update(path).unwrap();
        assert_eq!(update, extended(0, 0, false));
        assert!(!update.changed());
        assert_eq!(index, before);
    }

    #[test]
    fn update_past_blank_lines_only_moves_end_and_is_a_change() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1)]);
        let mut index = Index::build(path).unwrap();

        append(path, b"\n  \r\n");
        let update = index.update(path).unwrap();
        assert_eq!(update, extended(0, 0, true));
        assert!(update.changed());
        assert_eq!(index.end(), file_len(path));
        assert_eq!(index, Index::build(path).unwrap());
    }

    #[test]
    fn update_indexes_appended_lines_and_reports_counts() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1)]);
        let mut index = Index::build(path).unwrap();

        append(path, line("b", 1).as_bytes());
        append(path, b"not a fact\n\n");
        append(path, line("a", 2).as_bytes());
        let update = index.update(path).unwrap();

        assert_eq!(update, extended(2, 1, true));
        assert!(update.changed());
        assert_eq!(index, Index::build(path).unwrap());
        assert_eq!(index.indexed(), 3);
        assert_eq!(index.end(), file_len(path));
    }

    #[test]
    fn torn_tail_is_not_indexed_until_its_newline_arrives() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let first = line("a", 1);
        let second = line("b", 2);
        let (head, tail) = second.split_at(second.len() / 2);
        write_lines(path, &[&first, head]);

        let mut index = Index::build(path).unwrap();
        assert_eq!(index.end(), pos(first.len()));
        assert!(index.positions("b").is_empty());

        append(path, &tail.as_bytes()[..tail.len() - 1]);
        assert_eq!(index.update(path).unwrap(), extended(0, 0, false));
        assert_eq!(index.end(), pos(first.len()));

        append(path, b"\n");
        assert_eq!(index.update(path).unwrap(), extended(1, 0, true));
        assert_eq!(index.positions("b"), &[pos(first.len())]);
        assert_eq!(index.end(), file_len(path));
    }

    #[test]
    fn unknown_value_types_are_indexed_and_read_back_as_unknown() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let rating = r#"["a",{"t":"Rating","v":5},"2024-01-15T10:00:00Z","bob","Assert"]"#;
        write_lines(path, &[&line("a", 1), &format!("{rating}\n")]);

        let index = Index::build(path).unwrap();
        assert_eq!(index.positions("a").len(), 2);
        assert!(index.skipped().is_empty());

        let open = index.read::<Attr<Song>, String, str>(path, "a").unwrap();
        let open: Vec<_> = open.into_iter().map(Result::unwrap).collect();
        assert_eq!(open[0].value(), &Attr::Known(Song::Plays(1)));
        assert!(matches!(open[1].value(), Attr::Unknown(u) if u.t == "Rating"));

        let plain = index.read::<Song, String, str>(path, "a").unwrap();
        assert_eq!(plain[0].as_ref().unwrap(), &fact("a", 1));
        assert!(matches!(plain[1], Err(ReadError::Deserialization(_))));
    }

    // ------------------------------------------------------------------
    // Staleness
    // ------------------------------------------------------------------

    #[test]
    fn truncated_stream_is_rebuilt() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1), &line("b", 1), &line("a", 2)]);
        let mut index = Index::build(path).unwrap();
        let end = index.end();

        write_lines(path, &[&line("c", 1)]);
        let len = std::fs::metadata(path).unwrap().len();
        let update = index.update(path).unwrap();

        assert_eq!(
            update,
            Update::Rebuilt {
                reason: Staleness::Truncated { end, len },
                indexed: 1,
                skipped: 0
            }
        );
        assert!(update.changed());
        assert_eq!(index, Index::build(path).unwrap());
    }

    #[test]
    fn replaced_stream_of_the_same_length_is_rebuilt() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1), &line("b", 1)]);
        let mut index = Index::build(path).unwrap();
        let end = index.end();

        write_lines(path, &[&line("c", 1), &line("d", 1)]);
        assert_eq!(file_len(path), end);
        let update = index.update(path).unwrap();

        assert_eq!(
            update,
            Update::Rebuilt {
                reason: Staleness::Replaced { end },
                indexed: 2,
                skipped: 0
            }
        );
        assert_eq!(index, Index::build(path).unwrap());
        assert!(index.positions("a").is_empty());
    }

    #[test]
    fn replaced_longer_stream_is_rebuilt() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1)]);
        let mut index = Index::build(path).unwrap();
        let end = index.end();

        write_lines(path, &[&line("c", 1), &line("d", 1), &line("e", 1)]);
        let update = index.update(path).unwrap();

        assert_eq!(
            update,
            Update::Rebuilt {
                reason: Staleness::Replaced { end },
                indexed: 3,
                skipped: 0
            }
        );
        assert_eq!(index, Index::build(path).unwrap());
    }

    #[test]
    fn deleted_stream_rebuilds_to_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream");
        append(&path, line("a", 1).as_bytes());
        let mut index = Index::build(&path).unwrap();
        let end = index.end();

        std::fs::remove_file(&path).unwrap();
        let update = index.update(&path).unwrap();

        assert_eq!(
            update,
            Update::Rebuilt {
                reason: Staleness::Truncated { end, len: 0 },
                indexed: 0,
                skipped: 0
            }
        );
        assert_eq!(index, Index::build(&path).unwrap());
        assert_eq!(index.end(), StreamPosition::START);
        assert_eq!(index.entities().len(), 0);
    }

    /// Known limit: only the last 4 KiB before `end` are checked, so a
    /// same-length change further back goes unnoticed.
    #[test]
    fn change_before_the_anchor_window_is_not_detected() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let lines: Vec<String> = (0..100).map(|n| line("a", n)).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_lines(path, &refs);
        assert!(file_len(path).offset() > 4096 + lines[0].len() as u64);
        let mut index = Index::build(path).unwrap();

        // Same length, outside the window: "a" becomes "z" in line 0.
        let mut bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[..4], br#"["a""#);
        bytes[2] = b'z';
        std::fs::write(path, &bytes).unwrap();
        assert_eq!(index.update(path).unwrap(), extended(0, 0, false));
        // Reading notices: the indexed line now belongs to "z".
        let first = index.read::<Song, String, str>(path, "a");
        assert!(
            matches!(
                first,
                Err(IndexError::Stale(Staleness::Moved { at })) if at == StreamPosition::START
            ),
            "{first:?}"
        );

        // The same change inside the window is detected.
        let last = bytes.len() - lines[99].len();
        bytes[last + 2] = b'z';
        std::fs::write(path, &bytes).unwrap();
        assert!(matches!(
            index.update(path).unwrap(),
            Update::Rebuilt {
                reason: Staleness::Replaced { .. },
                ..
            }
        ));
        assert_eq!(index, Index::build(path).unwrap());
    }

    /// A stream whose first line is `first`, followed by more than 4 KiB
    /// of `b` lines, so the first line is outside the anchor window.
    fn long_stream_starting_with(path: &Path, first: &str) {
        let mut lines = vec![first.to_owned()];
        lines.extend((0..100).map(|n| line("b", n)));
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_lines(path, &refs);
        assert!(file_len(path).offset() > ANCHOR_WINDOW + first.len() as u64);
    }

    #[test]
    fn read_of_a_line_rewritten_in_place_outside_the_window_is_moved() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        long_stream_starting_with(path, &line("a", 1));
        let index = Index::build(path).unwrap();

        let mut bytes = std::fs::read(path).unwrap();
        bytes[2] = b'z';
        std::fs::write(path, &bytes).unwrap();

        let read = index.read::<Song, String, str>(path, "a");
        assert!(
            matches!(read, Err(IndexError::Stale(Staleness::Moved { at })) if at == pos(0)),
            "{read:?}"
        );
        // Other entities still read.
        assert_eq!(
            index.read::<Song, String, str>(path, "b").unwrap().len(),
            100
        );
    }

    #[test]
    fn read_of_a_rewritten_line_that_does_not_decode_is_still_moved() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let unknown = format!("[\"a\",{{\"t\":\"Rating\",\"v\":5}},\"{TS}\",\"bob\",\"Assert\"]\n");
        long_stream_starting_with(path, &unknown);
        let index = Index::build(path).unwrap();
        // Before the rewrite: an inner decode error for "a".
        let items = index.read::<Song, String, str>(path, "a").unwrap();
        assert!(matches!(items[..], [Err(ReadError::Deserialization(_))]));

        let mut bytes = std::fs::read(path).unwrap();
        bytes[2] = b'z';
        std::fs::write(path, &bytes).unwrap();
        let read = index.read::<Song, String, str>(path, "a");
        assert!(
            matches!(read, Err(IndexError::Stale(Staleness::Moved { at })) if at == pos(0)),
            "{read:?}"
        );
    }

    /// An in-place rewrite outside the anchor window moves a line start:
    /// the indexed position is now mid-line, which fails the whole read.
    #[test]
    fn read_of_a_position_that_is_no_longer_a_line_start_is_moved() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let (first, second) = (line("a", 1), line("a", 22));
        long_stream_starting_with(path, &format!("{first}{second}"));
        let index = Index::build(path).unwrap();
        let shifted = pos(first.len());
        assert_eq!(index.positions("a"), &[pos(0), shifted]);

        // Same length, but the second line now starts one byte later.
        let rewrite = format!("{}{}", line("a", 11), line("a", 2));
        assert_eq!(rewrite.len(), first.len() + second.len());
        let mut bytes = std::fs::read(path).unwrap();
        bytes[..rewrite.len()].copy_from_slice(rewrite.as_bytes());
        std::fs::write(path, &bytes).unwrap();
        assert_eq!(index.clone().update(path).unwrap(), extended(0, 0, false));

        let read = index.read::<Song, String, str>(path, "a");
        assert!(
            matches!(read, Err(IndexError::Stale(Staleness::Moved { at })) if at == shifted),
            "{read:?}"
        );
    }

    /// The manual `Debug` prints what the derived one did before the index
    /// was split into a generic sidecar and its entries.
    #[test]
    fn entity_index_debug_output_is_pinned() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let a = line("a", 1);
        write_lines(path, &[&a, "junk\n"]);
        let index = Index::build(path).unwrap();
        let (skipped, end) = (a.len(), a.len() + 5);
        let fnv = fnv1a64(&std::fs::read(path).unwrap());

        assert_eq!(
            format!("{index:?}"),
            format!(
                concat!(
                    r#"EntityIndex {{ entries: [("a", [StreamPosition(0)])], slot: {{"a": 0}}, "#,
                    "end: StreamPosition({end}), anchor: Anchor {{ len: {end}, fnv1a64: {fnv} }}, ",
                    "indexed: 1, skipped: [StreamPosition({skipped})], skipped_verified: true }}",
                ),
                end = end,
                fnv = fnv,
                skipped = skipped,
            )
        );
    }

    #[test]
    fn staleness_displays_readably() {
        let stale = IndexError::Stale(Staleness::Moved { at: pos(7) });
        assert_eq!(
            stale.to_string(),
            "Index is stale: the line at byte 7 is no longer what the index lists there"
        );
        let truncated = Staleness::Truncated {
            end: pos(10),
            len: 3,
        };
        assert_eq!(
            truncated.to_string(),
            "the stream is 3 bytes long, shorter than the indexed 10 bytes"
        );
    }

    /// The stream shrinks after the staleness check passed, so `end` is no
    /// longer a line start when the scan opens there: the scan rebuilds.
    #[test]
    fn scan_past_the_end_after_the_check_rebuilds_as_truncated() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1), &line("b", 1), &line("c", 1)]);
        let mut index = Index::build(path).unwrap();
        let end = index.end();

        write_lines(path, &[&line("d", 1)]);
        let (file, len) = open_stream(path).unwrap();
        let update = index.0.finish_update(path, file, len, None).unwrap();

        assert_eq!(
            update,
            Update::Rebuilt {
                reason: Staleness::Truncated {
                    end,
                    len: line("d", 1).len() as u64
                },
                indexed: 1,
                skipped: 0
            }
        );
        assert_eq!(index, Index::build(path).unwrap());
    }

    #[test]
    fn scan_mid_line_after_the_check_rebuilds_as_replaced() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1), &line("b", 1)]);
        let mut index = Index::build(path).unwrap();
        let end = index.end();

        // One long line: `end` now falls inside it.
        let long = line(&"x".repeat(200), 1);
        write_lines(path, &[&long]);
        let (file, len) = open_stream(path).unwrap();
        let update = index.0.finish_update(path, file, len, None).unwrap();

        assert_eq!(
            update,
            Update::Rebuilt {
                reason: Staleness::Replaced { end },
                indexed: 1,
                skipped: 0
            }
        );
        assert_eq!(index, Index::build(path).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_stream_leaves_the_index_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1)]);
        let mut index = Index::build(path).unwrap();
        let before = index.clone();
        append(path, line("b", 1).as_bytes());

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(path).is_ok() {
            // Running with privileges that bypass permissions.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }
        let update = index.update(path);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(matches!(update, Err(IndexError::Io(_))), "{update:?}");
        assert_eq!(index, before);
    }

    /// An error while scanning (here: the stream is a directory, which
    /// opens but cannot be read) leaves the index as it was.
    #[cfg(unix)]
    #[test]
    fn an_error_while_scanning_leaves_the_index_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("a-child-so-the-directory-has-a-size"), b"x").unwrap();
        if std::fs::metadata(&path).unwrap().len() == 0 {
            // A file system that reports directories as empty: no scan.
            return;
        }
        let mut index = Index::empty();
        let update = index.update(&path);
        assert!(matches!(update, Err(IndexError::Io(_))), "{update:?}");
        assert_eq!(index, Index::empty());
        assert!(index.0.skipped_verified);
    }

    #[test]
    fn concurrent_saves_of_one_sidecar_do_not_collide() {
        let (_dir, path) = stream_dir();
        let sidecar = Index::sidecar_path(&path);
        let index = Index::build(&path).unwrap();
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        for _ in 0..200 {
                            index.save(&sidecar).unwrap();
                        }
                    })
                })
                .collect();
            for worker in workers {
                worker.join().unwrap();
            }
        });
        assert_eq!(Index::load(&sidecar).unwrap(), index);
    }

    #[test]
    fn read_after_the_stream_changed_is_stale() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        write_lines(path, &[&line("a", 1), &line("b", 1)]);
        let index = Index::build(path).unwrap();
        let end = index.end();

        // Appending is fine.
        append(path, line("a", 2).as_bytes());
        assert_eq!(
            ok_facts(index.read::<Song, String, str>(path, "a").unwrap()),
            vec![fact("a", 1)]
        );

        write_lines(path, &[&line("c", 1), &line("d", 1), &line("a", 2)]);
        let replaced = index.read::<Song, String, str>(path, "a");
        assert!(
            matches!(replaced, Err(IndexError::Stale(Staleness::Replaced { end: e })) if e == end),
            "got {replaced:?}"
        );

        write_lines(path, &[&line("c", 1)]);
        let truncated = index.read::<Song, String, str>(path, "a");
        assert!(
            matches!(
                truncated,
                Err(IndexError::Stale(Staleness::Truncated { .. }))
            ),
            "got {truncated:?}"
        );
    }

    // ------------------------------------------------------------------
    // Entity type evolution
    // ------------------------------------------------------------------

    /// A wider entity type: accepts both numbers and strings.
    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(untagged)]
    enum Wide {
        Num(u64),
        Str(String),
    }

    /// Index `stream` with entity type `u64`, save it, then relabel the
    /// sidecar as written for `Wide` (as if `E` had evolved) and load it.
    fn load_as_wide(stream: &Path) -> EntityIndex<Wide> {
        let sidecar = EntityIndex::<u64>::sidecar_path(stream);
        let narrow = EntityIndex::<u64>::build(stream).unwrap();
        narrow.save(&sidecar).unwrap();
        let text = std::fs::read_to_string(&sidecar).unwrap();
        let relabelled = text.replace(
            &format!(r#""entity_type":"{}""#, std::any::type_name::<u64>()),
            &format!(r#""entity_type":"{}""#, std::any::type_name::<Wide>()),
        );
        assert_ne!(relabelled, text);
        std::fs::write(&sidecar, relabelled).unwrap();
        EntityIndex::<Wide>::load(&sidecar).unwrap()
    }

    #[test]
    fn skipped_line_that_now_decodes_rebuilds_with_entity_type_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join("stream");
        let num = r#"[7,{"t":"Plays","v":1},"2024-01-15T10:00:00Z","bob","Assert"]"#;
        let starts = write_lines(path, &[&format!("{num}\n"), &line("a", 1), "junk\n"]);

        let narrow = EntityIndex::<u64>::build(path).unwrap();
        assert_eq!(narrow.skipped(), &[starts[1], starts[2]]);

        let mut wide = load_as_wide(path);
        assert!(!wide.0.skipped_verified);
        assert_eq!(wide.positions(&Wide::Num(7)), &[starts[0]]);
        let update = wide.update(path).unwrap();
        assert_eq!(
            update,
            Update::Rebuilt {
                reason: Staleness::EntityTypeChanged { at: starts[1] },
                indexed: 2,
                skipped: 1
            }
        );
        assert_eq!(wide, EntityIndex::<Wide>::build(path).unwrap());
        assert!(wide.0.skipped_verified);
    }

    #[test]
    fn skipped_lines_that_still_fail_are_verified_once_without_a_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join("stream");
        let num = r#"[7,{"t":"Plays","v":1},"2024-01-15T10:00:00Z","bob","Assert"]"#;
        write_lines(path, &[&format!("{num}\n"), "junk\n"]);

        let mut wide = load_as_wide(path);
        assert!(!wide.0.skipped_verified);
        assert_eq!(wide.update(path).unwrap(), extended(0, 0, false));
        assert!(wide.0.skipped_verified);
        assert_eq!(wide, EntityIndex::<Wide>::build(path).unwrap());
    }

    // ------------------------------------------------------------------
    // Concurrency
    // ------------------------------------------------------------------

    #[test]
    fn updates_racing_a_writer_stay_on_line_boundaries_and_converge() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        const BATCHES: u16 = 200;
        const PER_BATCH: u16 = 3;

        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let mut writer = FactStreamWriter::open(path).unwrap();
                for b in 0..BATCHES {
                    let batch: Vec<SongFact> = (0..PER_BATCH)
                        .map(|i| fact(["a", "b", "c"][usize::from((b + i) % 3)], b))
                        .collect();
                    writer.write_batch(&batch).unwrap();
                }
            });

            let mut index = Index::build(path).unwrap();
            let mut rounds = 0;
            while !writer.is_finished() {
                let update = index.update(path).unwrap();
                assert!(matches!(update, Update::Extended { .. }), "{update:?}");
                // Every intermediate end is a line boundary.
                read_lines_at(path, index.end(), 0).unwrap();
                rounds += 1;
            }
            writer.join().unwrap();
            assert!(rounds > 0);

            let _ = index.update(path).unwrap();
            assert_eq!(index, Index::build(path).unwrap());
            assert_eq!(index.indexed(), u64::from(BATCHES * PER_BATCH));
            assert_eq!(index.end(), file_len(path));
        });
    }

    // ------------------------------------------------------------------
    // Property tests
    // ------------------------------------------------------------------

    const ENTITIES: [&str; 3] = ["a", "b", "c"];

    #[derive(Debug, Clone)]
    enum LineKind {
        Fact(usize, u16),
        UnknownTag(usize),
        BadTimestamp(usize),
        Garbage,
        WrongArity(usize),
        WrongEntityType,
        NonUtf8,
        Blank,
    }

    impl LineKind {
        /// The line without its terminator.
        fn body(&self) -> Vec<u8> {
            match self {
                LineKind::Fact(e, n) => fact(ENTITIES[*e], *n).to_line().unwrap().into_bytes(),
                LineKind::UnknownTag(e) => format!(
                    r#"["{}",{{"t":"Rating","v":5}},"{TS}","bob","Assert"]"#,
                    ENTITIES[*e]
                )
                .into_bytes(),
                LineKind::BadTimestamp(e) => format!(
                    r#"["{}",{{"t":"Plays","v":1}},"yesterday","bob","Assert"]"#,
                    ENTITIES[*e]
                )
                .into_bytes(),
                LineKind::Garbage => b"not json".to_vec(),
                LineKind::WrongArity(e) => {
                    format!(r#"["{}",{{"t":"Plays","v":1}},"{TS}","bob"]"#, ENTITIES[*e])
                        .into_bytes()
                }
                LineKind::WrongEntityType => {
                    format!(r#"[42,{{"t":"Plays","v":1}},"{TS}","bob","Assert"]"#).into_bytes()
                }
                LineKind::NonUtf8 => b"\xff\xfe".to_vec(),
                LineKind::Blank => b"  ".to_vec(),
            }
        }

        /// The entity this line is indexed under, if any.
        fn indexed_entity(&self) -> Option<usize> {
            match self {
                LineKind::Fact(e, _) | LineKind::UnknownTag(e) | LineKind::BadTimestamp(e) => {
                    Some(*e)
                }
                _ => None,
            }
        }
    }

    fn line_kind() -> impl Strategy<Value = LineKind> {
        let e = 0..ENTITIES.len();
        prop_oneof![
            3 => (e.clone(), any::<u16>()).prop_map(|(e, n)| LineKind::Fact(e, n)),
            1 => e.clone().prop_map(LineKind::UnknownTag),
            1 => e.clone().prop_map(LineKind::BadTimestamp),
            1 => Just(LineKind::Garbage),
            1 => e.prop_map(LineKind::WrongArity),
            1 => Just(LineKind::WrongEntityType),
            1 => Just(LineKind::NonUtf8),
            1 => Just(LineKind::Blank),
        ]
    }

    /// Lines (each with a CRLF flag), and an optional torn tail: a fact
    /// line cut short before its newline.
    type Stream = (Vec<(LineKind, bool)>, Option<(usize, u16, usize)>);

    fn stream(max_lines: usize) -> impl Strategy<Value = Stream> {
        (
            prop::collection::vec((line_kind(), any::<bool>()), 0..max_lines),
            prop::option::of((0..ENTITIES.len(), any::<u16>(), any::<usize>())),
        )
    }

    struct Expected {
        entities: Vec<String>,
        positions: HashMap<String, Vec<StreamPosition>>,
        skipped: Vec<StreamPosition>,
        indexed: u64,
        end: StreamPosition,
    }

    /// The stream's bytes and what an index of it must contain, worked out
    /// from the line kinds alone.
    fn render((lines, torn): &Stream) -> (Vec<u8>, Expected) {
        let mut bytes = Vec::new();
        let mut expected = Expected {
            entities: Vec::new(),
            positions: HashMap::new(),
            skipped: Vec::new(),
            indexed: 0,
            end: StreamPosition::START,
        };
        for (kind, crlf) in lines {
            let start = pos(bytes.len());
            bytes.extend(kind.body());
            bytes.extend_from_slice(if *crlf { b"\r\n" } else { b"\n" });
            match (kind, kind.indexed_entity()) {
                (LineKind::Blank, _) => {}
                (_, Some(e)) => {
                    let entity = ENTITIES[e].to_string();
                    if !expected.entities.contains(&entity) {
                        expected.entities.push(entity.clone());
                    }
                    expected.positions.entry(entity).or_default().push(start);
                    expected.indexed += 1;
                }
                (_, None) => expected.skipped.push(start),
            }
        }
        expected.end = pos(bytes.len());
        if let Some((e, n, cut)) = torn {
            let body = fact(ENTITIES[*e], *n).to_line().unwrap();
            bytes.extend_from_slice(&body.as_bytes()[..=cut % body.len()]);
        }
        (bytes, expected)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn index_matches_the_stream_and_read_matches_a_full_scan(s in stream(24)) {
            let (bytes, expected) = render(&s);
            let temp = NamedTempFile::new().unwrap();
            let path = temp.path();
            std::fs::write(path, &bytes).unwrap();

            let index = Index::build(path).unwrap();

            let entities: Vec<String> = index.entities().cloned().collect();
            prop_assert_eq!(&entities, &expected.entities);
            for entity in ENTITIES {
                let want = expected.positions.get(entity).map_or(&[][..], Vec::as_slice);
                prop_assert_eq!(index.positions(entity), want, "entity {}", entity);
            }
            prop_assert_eq!(index.skipped(), expected.skipped.as_slice());
            prop_assert_eq!(index.indexed(), expected.indexed);
            prop_assert_eq!(index.end(), expected.end);

            let all: Vec<_> = FactStreamReader::<String, Attr<Song>, String>::open(path)
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            for entity in ENTITIES {
                let items = index.read::<Attr<Song>, String, str>(path, entity).unwrap();
                prop_assert_eq!(items.len(), index.positions(entity).len());
                for item in &items {
                    prop_assert!(
                        matches!(item, Ok(_) | Err(ReadError::Deserialization(_))),
                        "{:?}", item
                    );
                }
                let want: Vec<_> = all.iter().filter(|f| f.entity() == entity).cloned().collect();
                prop_assert_eq!(ok_facts(items), want, "entity {}", entity);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn update_at_every_byte_split_equals_build(s in stream(8)) {
            let (bytes, _) = render(&s);
            let temp = NamedTempFile::new().unwrap();
            let path = temp.path();
            std::fs::write(path, &bytes).unwrap();
            let full = Index::build(path).unwrap();
            let full_bytes = full.sidecar_bytes().unwrap();

            for k in 0..=bytes.len() {
                std::fs::write(path, &bytes[..k]).unwrap();
                let mut index = Index::build(path).unwrap();
                let indexed_before = index.indexed();
                let skipped_before = index.skipped().len() as u64;
                let end_before = index.end();
                append(path, &bytes[k..]);

                let update = index.update(path).unwrap();
                match update {
                    Update::Extended { indexed, skipped, end_moved } => {
                        prop_assert_eq!(indexed_before + indexed, full.indexed(), "k = {}", k);
                        prop_assert_eq!(skipped_before + skipped, full.skipped().len() as u64, "k = {}", k);
                        prop_assert_eq!(end_moved, end_before != full.end(), "k = {}", k);
                    }
                    other => prop_assert!(false, "k = {}: {:?}", k, other),
                }
                prop_assert_eq!(&index, &full, "k = {}", k);
                prop_assert_eq!(index.sidecar_bytes().unwrap(), full_bytes.clone(), "k = {}", k);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Build at `k1`, update at `k2`, update at the full stream: the
        /// same as one build, and never a rebuild.
        #[test]
        fn chained_updates_at_two_splits_equal_build(
            s in stream(12),
            a in any::<prop::sample::Index>(),
            b in any::<prop::sample::Index>(),
        ) {
            let (bytes, _) = render(&s);
            let (k1, k2) = {
                let (x, y) = (a.index(bytes.len() + 1), b.index(bytes.len() + 1));
                (x.min(y), x.max(y))
            };
            let temp = NamedTempFile::new().unwrap();
            let path = temp.path();
            std::fs::write(path, &bytes).unwrap();
            let full = Index::build(path).unwrap();

            std::fs::write(path, &bytes[..k1]).unwrap();
            let mut index = Index::build(path).unwrap();
            append(path, &bytes[k1..k2]);
            let first = index.update(path).unwrap();
            prop_assert!(matches!(first, Update::Extended { .. }), "k1 = {}, k2 = {}: {:?}", k1, k2, first);
            append(path, &bytes[k2..]);
            let second = index.update(path).unwrap();
            prop_assert!(matches!(second, Update::Extended { .. }), "k1 = {}, k2 = {}: {:?}", k1, k2, second);

            prop_assert_eq!(&index, &full, "k1 = {}, k2 = {}", k1, k2);
            prop_assert_eq!(index.sidecar_bytes().unwrap(), full.sidecar_bytes().unwrap());
        }
    }

    // ------------------------------------------------------------------
    // Persistence
    // ------------------------------------------------------------------

    /// A stream in a fresh directory, with a mix of lines.
    fn stream_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("facts.stream");
        write_lines(
            &path,
            &[&line("b", 1), &line("a", 1), "junk\n", "\n", &line("b", 2)],
        );
        (dir, path)
    }

    #[test]
    fn sidecar_path_appends_entities_to_the_file_name() {
        assert_eq!(
            Index::sidecar_path("/data/facts.stream"),
            PathBuf::from("/data/facts.stream.entities")
        );
        assert_eq!(
            Index::sidecar_path("facts"),
            PathBuf::from("facts.entities")
        );
    }

    #[test]
    fn save_and_load_round_trip() {
        let (_dir, path) = stream_dir();
        let sidecar = Index::sidecar_path(&path);
        let index = Index::build(&path).unwrap();
        index.save(&sidecar).unwrap();

        let loaded = Index::load(&sidecar).unwrap();
        assert_eq!(loaded, index);
        assert!(!loaded.0.skipped_verified);
        assert_eq!(loaded.positions("b"), index.positions("b"));
        let entities: Vec<&String> = loaded.entities().collect();
        assert_eq!(entities, ["b", "a"]);
        assert_eq!(
            std::fs::read(&sidecar).unwrap(),
            index.sidecar_bytes().unwrap()
        );
    }

    #[test]
    fn sidecar_is_the_documented_json_object() {
        let (_dir, path) = stream_dir();
        let index = Index::build(&path).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let end = bytes.len() as u64;

        let b = line("b", 1).len() as u64;
        let a = line("a", 1).len() as u64;
        assert_eq!(
            json,
            serde_json::json!({
                "format": "stainless-facts/entity-index",
                "version": 1,
                "entity_type": std::any::type_name::<String>(),
                "end": end,
                "anchor": {"len": end, "fnv1a64": fnv1a64(&bytes)},
                "indexed": 3,
                "skipped": [b + a],
                "entries": [["b", [0, b + a + 5 + 1]], ["a", [b]]],
            })
        );
        let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 8);
    }

    /// A stream for the golden sidecar test: two entities (one needing
    /// escaping and non-ASCII), an unknown tag, CRLF, a junk line, a blank
    /// line, a line with an entity of another type, and a torn tail.
    const GOLDEN_STREAM: &str = concat!(
        r#"["b",{"t":"Plays","v":1},"2024-01-15T10:00:00Z","alice","Assert"]"#,
        "\n",
        r#"["q\"é",{"t":"Rating","v":5},"2024-01-15T10:00:00Z","bob","Assert"]"#,
        "\r\n",
        "junk\n",
        "\n",
        r#"[42,{"t":"Plays","v":1},"2024-01-15T10:00:00Z","bob","Assert"]"#,
        "\n",
        r#"["b",{"t":"Plays","v":2},"2024-01-15T10:00:00Z","alice","Retract"]"#,
        "\n",
        r#"["a","#,
    );

    /// The exact sidecar bytes for [`GOLDEN_STREAM`]. Pinned so that a
    /// refactor of the sidecar code cannot change the file format.
    fn golden_sidecar() -> String {
        format!(
            concat!(
                r#"{{"format":"stainless-facts/entity-index","version":1,"#,
                r#""entity_type":"{}","end":272,"#,
                r#""anchor":{{"len":272,"fnv1a64":1726102688990848993}},"#,
                r#""indexed":3,"skipped":[136,142],"#,
                r#""entries":[["b",[0,205]],["q\"é",[66]]]}}"#,
            ),
            std::any::type_name::<String>()
        )
    }

    #[test]
    fn sidecar_bytes_are_pinned_by_a_golden_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("facts.stream");
        std::fs::write(&path, GOLDEN_STREAM).unwrap();
        let index = Index::build(&path).unwrap();
        let sidecar = Index::sidecar_path(&path);
        index.save(&sidecar).unwrap();

        assert_eq!(
            fnv1a64(&GOLDEN_STREAM.as_bytes()[..272]),
            1_726_102_688_990_848_993
        );
        let written = String::from_utf8(std::fs::read(&sidecar).unwrap()).unwrap();
        assert_eq!(written, golden_sidecar());
        assert_eq!(index.sidecar_bytes().unwrap(), golden_sidecar().as_bytes());
    }

    #[test]
    fn load_then_save_reproduces_the_sidecar_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("facts.stream");
        let sidecar = Index::sidecar_path(&path);
        std::fs::write(&sidecar, golden_sidecar()).unwrap();

        let loaded = Index::load(&sidecar).unwrap();
        let resaved = dir.path().join("resaved.entities");
        loaded.save(&resaved).unwrap();
        assert_eq!(
            std::fs::read(&resaved).unwrap(),
            golden_sidecar().into_bytes()
        );

        // Also for a long stream, whose anchor is capped at the window.
        let lines: Vec<String> = (0..400).map(|n| line("e", n)).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_lines(&path, &refs);
        let built = Index::build(&path).unwrap();
        built.save(&sidecar).unwrap();
        Index::load(&sidecar).unwrap().save(&resaved).unwrap();
        assert_eq!(
            std::fs::read(&resaved).unwrap(),
            std::fs::read(&sidecar).unwrap()
        );
    }

    #[test]
    fn fnv1a64_matches_the_reference_values() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    /// An entity holding an integer wider than 64 bits, like the ULID-style
    /// ids the `refs` documentation suggests.
    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
    enum Big {
        Position(u128),
    }

    /// Above `u64::MAX`, so it only decodes as a `u128`.
    const BIG: u128 = 0x0190_6A3C_0000_0000_0000_0000_0000_0001;

    #[test]
    fn an_entity_wider_than_64_bits_loads_and_is_not_rebuilt() {
        assert!(BIG > u128::from(u64::MAX));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("facts.stream");
        let big = Fact::new(
            Big::Position(BIG),
            Song::Plays(1),
            TS.parse().unwrap(),
            "alice".to_string(),
            Operation::Assert,
        );
        let big_line = format!("{}\n", big.to_line().unwrap());
        write_lines(&path, &[&big_line, "junk\n"]);
        let sidecar = EntityIndex::<Big>::sidecar_path(&path);
        let index = EntityIndex::<Big>::build(&path).unwrap();
        assert_eq!(index.positions(&Big::Position(BIG)), &[pos(0)]);
        index.save(&sidecar).unwrap();

        assert_eq!(EntityIndex::<Big>::load(&sidecar).unwrap(), index);
        let (opened_index, opened) = EntityIndex::<Big>::open_or_build(&path).unwrap();
        assert!(
            matches!(opened, Opened::Updated { update, save: Saved::NotNeeded } if update == extended(0, 0, false)),
            "{opened:?}"
        );
        assert_eq!(opened_index, index);
    }

    #[test]
    fn load_ignores_unknown_fields() {
        let (_dir, path) = stream_dir();
        let index = Index::build(&path).unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
        json["future"] = serde_json::json!({"anything": [1, 2]});
        let sidecar = Index::sidecar_path(&path);
        std::fs::write(&sidecar, json.to_string()).unwrap();

        assert_eq!(Index::load(&sidecar).unwrap(), index);
    }

    /// Edit the saved sidecar's JSON with `edit` and load it.
    fn load_edited(edit: impl FnOnce(&mut serde_json::Value)) -> Result<Index, IndexError> {
        let (_dir, path) = stream_dir();
        let index = Index::build(&path).unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
        edit(&mut json);
        let sidecar = Index::sidecar_path(&path);
        std::fs::write(&sidecar, json.to_string()).unwrap();
        Index::load(&sidecar)
    }

    #[test]
    fn load_rejects_each_kind_of_bad_sidecar() {
        let not_an_index = load_edited(|j| j["format"] = "something-else".into());
        assert!(
            matches!(not_an_index, Err(IndexError::NotAnIndex)),
            "{not_an_index:?}"
        );

        let no_format = load_edited(|j| {
            j.as_object_mut().unwrap().remove("format");
        });
        assert!(
            matches!(no_format, Err(IndexError::NotAnIndex)),
            "{no_format:?}"
        );

        let not_object = load_edited(|j| *j = serde_json::json!([1, 2, 3]));
        assert!(
            matches!(not_object, Err(IndexError::NotAnIndex)),
            "{not_object:?}"
        );

        let version = load_edited(|j| j["version"] = 2.into());
        assert!(
            matches!(
                version,
                Err(IndexError::UnsupportedVersion {
                    found: 2,
                    expected: 1
                })
            ),
            "{version:?}"
        );

        let entity_type = load_edited(|j| j["entity_type"] = "u64".into());
        assert!(
            matches!(&entity_type, Err(IndexError::EntityTypeMismatch { found, expected })
                if found == "u64" && expected == std::any::type_name::<String>()),
            "{entity_type:?}"
        );

        let duplicate = load_edited(|j| {
            let entries = j["entries"].as_array_mut().unwrap();
            let first = entries[0].clone();
            entries.push(first);
        });
        assert!(
            matches!(duplicate, Err(IndexError::DuplicateEntity)),
            "{duplicate:?}"
        );

        let bad_body = load_edited(|j| j["entries"] = "nope".into());
        assert!(matches!(bad_body, Err(IndexError::Json(_))), "{bad_body:?}");

        let missing = Index::load("/definitely/not/here.entities");
        assert!(
            matches!(&missing, Err(IndexError::Io(e)) if e.kind() == io::ErrorKind::NotFound),
            "{missing:?}"
        );
    }

    /// Load the saved sidecar edited by `edit` and expect
    /// [`IndexError::Inconsistent`] naming `check`.
    fn assert_inconsistent(check: &str, edit: impl FnOnce(&mut serde_json::Value)) {
        let loaded = load_edited(edit);
        assert!(
            matches!(loaded, Err(IndexError::Inconsistent(c)) if c == check),
            "expected {check:?}: {loaded:?}"
        );
    }

    /// The `end` and the skipped line's position of the [`stream_dir`]
    /// sidecar.
    fn end_and_skipped(j: &serde_json::Value) -> (u64, u64) {
        (
            j["end"].as_u64().unwrap(),
            j["skipped"][0].as_u64().unwrap(),
        )
    }

    #[test]
    fn load_rejects_an_empty_positions_list() {
        assert_inconsistent("empty positions list", |j| {
            j["entries"][1][1] = serde_json::json!([]);
        });
    }

    #[test]
    fn load_rejects_positions_that_are_not_strictly_ascending() {
        assert_inconsistent("positions not strictly ascending", |j| {
            j["entries"][0][1].as_array_mut().unwrap().reverse();
        });
        assert_inconsistent("positions not strictly ascending", |j| {
            j["entries"][0][1] = serde_json::json!([0, 0]);
            j["indexed"] = 3.into();
        });
    }

    #[test]
    fn load_rejects_a_position_at_or_past_end() {
        assert_inconsistent("position at or past end", |j| {
            let (end, _) = end_and_skipped(j);
            j["entries"][1][1] = serde_json::json!([end]);
        });
    }

    #[test]
    fn load_rejects_a_position_under_two_entities() {
        assert_inconsistent("position under two entities", |j| {
            j["entries"][1][1] = serde_json::json!([0]);
        });
    }

    #[test]
    fn load_rejects_an_indexed_count_that_does_not_match() {
        assert_inconsistent("indexed does not match the number of positions", |j| {
            j["indexed"] = 4.into();
        });
    }

    #[test]
    fn load_rejects_skipped_that_is_not_strictly_ascending() {
        assert_inconsistent("skipped not strictly ascending", |j| {
            let (_, s) = end_and_skipped(j);
            j["skipped"] = serde_json::json!([s, s]);
        });
    }

    #[test]
    fn load_rejects_a_skipped_position_at_or_past_end() {
        assert_inconsistent("skipped position at or past end", |j| {
            let (end, s) = end_and_skipped(j);
            j["skipped"] = serde_json::json!([s, end]);
        });
    }

    #[test]
    fn load_rejects_a_skipped_position_that_is_also_indexed() {
        assert_inconsistent("skipped position is also indexed", |j| {
            let (_, s) = end_and_skipped(j);
            j["skipped"] = serde_json::json!([0, s]);
        });
    }

    #[test]
    fn load_rejects_an_anchor_length_other_than_min_of_end_and_window() {
        assert_inconsistent("anchor length is not min(end, 4096)", |j| {
            let (end, _) = end_and_skipped(j);
            j["anchor"]["len"] = (end - 1).into();
        });
    }

    #[test]
    fn load_accepts_an_anchor_capped_at_the_window_on_a_long_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.stream");
        let lines: Vec<String> = (0..400).map(|n| line("e", n)).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_lines(&path, &refs);
        assert!(std::fs::metadata(&path).unwrap().len() > ANCHOR_WINDOW);
        let sidecar = Index::sidecar_path(&path);
        let index = Index::build(&path).unwrap();
        index.save(&sidecar).unwrap();
        assert_eq!(Index::load(&sidecar).unwrap(), index);
    }

    #[test]
    fn open_or_build_rebuilds_from_an_inconsistent_sidecar() {
        let (_dir, path) = stream_dir();
        let sidecar = Index::sidecar_path(&path);
        let built = Index::build(&path).unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&built.sidecar_bytes().unwrap()).unwrap();
        json["indexed"] = 99.into();
        std::fs::write(&sidecar, json.to_string()).unwrap();

        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(
                opened,
                Opened::Built {
                    reason: Unusable::Unreadable(IndexError::Inconsistent(_)),
                    save: Saved::Written,
                }
            ),
            "{opened:?}"
        );
        assert_eq!(index, built);
        assert_eq!(
            std::fs::read(&sidecar).unwrap(),
            built.sidecar_bytes().unwrap()
        );
    }

    #[test]
    fn open_or_build_without_a_sidecar_builds_and_saves() {
        let (_dir, path) = stream_dir();
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(
                opened,
                Opened::Built {
                    reason: Unusable::Missing,
                    save: Saved::Written
                }
            ),
            "{opened:?}"
        );
        assert_eq!(index, Index::build(&path).unwrap());
        assert_eq!(Index::load(Index::sidecar_path(&path)).unwrap(), index);
    }

    #[test]
    fn open_or_build_on_a_missing_stream_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.stream");
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(
                opened,
                Opened::Built {
                    reason: Unusable::Missing,
                    save: Saved::Skipped
                }
            ),
            "{opened:?}"
        );
        assert_eq!(index.end(), StreamPosition::START);
        assert_eq!(index.entities().len(), 0);
        assert!(
            !Index::sidecar_path(&path).exists(),
            "no sidecar is written"
        );
    }

    #[test]
    fn open_or_build_on_a_stream_in_a_missing_directory_is_empty_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-such-dir").join("facts.stream");
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(
                opened,
                Opened::Built {
                    reason: Unusable::Missing,
                    save: Saved::Skipped
                }
            ),
            "{opened:?}"
        );
        assert_eq!(index.end(), StreamPosition::START);
        assert_eq!(index.entities().len(), 0);
        assert!(!dir.path().join("no-such-dir").exists());
    }

    #[test]
    fn open_or_build_after_the_stream_was_deleted_keeps_the_old_sidecar() {
        let (_dir, path) = stream_dir();
        let sidecar = Index::sidecar_path(&path);
        let _ = Index::open_or_build(&path).unwrap();
        let old = std::fs::read(&sidecar).unwrap();

        std::fs::remove_file(&path).unwrap();
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(
                opened,
                Opened::Updated {
                    update: Update::Rebuilt {
                        reason: Staleness::Truncated { len: 0, .. },
                        ..
                    },
                    save: Saved::Skipped,
                }
            ),
            "{opened:?}"
        );
        assert_eq!(index.end(), StreamPosition::START);
        assert_eq!(index.entities().len(), 0);
        assert_eq!(std::fs::read(&sidecar).unwrap(), old);
    }

    #[test]
    fn open_or_build_updates_a_saved_sidecar_and_saves_only_when_changed() {
        let (_dir, path) = stream_dir();
        let sidecar = Index::sidecar_path(&path);
        let _ = Index::open_or_build(&path).unwrap();

        // Unchanged: not rewritten, so an extra field survives.
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        json["probe"] = serde_json::json!(true);
        std::fs::write(&sidecar, json.to_string()).unwrap();
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(opened, Opened::Updated { update, save: Saved::NotNeeded } if update == extended(0, 0, false)),
            "{opened:?}"
        );
        assert!(std::fs::read_to_string(&sidecar).unwrap().contains("probe"));
        assert_eq!(index, Index::build(&path).unwrap());

        // Appended: extended and saved.
        append(&path, line("c", 1).as_bytes());
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(opened, Opened::Updated { update, save: Saved::Written } if update == extended(1, 0, true)),
            "{opened:?}"
        );
        assert_eq!(index, Index::build(&path).unwrap());
        assert_eq!(
            std::fs::read(&sidecar).unwrap(),
            index.sidecar_bytes().unwrap()
        );

        // Blank lines only: end moved, saved.
        append(&path, b"\n\n");
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(opened, Opened::Updated { update, save: Saved::Written } if update == extended(0, 0, true)),
            "{opened:?}"
        );
        assert_eq!(Index::load(&sidecar).unwrap().end(), index.end());

        // Replaced: rebuilt and saved.
        write_lines(&path, &[&line("z", 1), &line("y", 1), &line("x", 1)]);
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(
                opened,
                Opened::Updated {
                    update: Update::Rebuilt { .. },
                    save: Saved::Written
                }
            ),
            "{opened:?}"
        );
        assert_eq!(index, Index::build(&path).unwrap());
        assert_eq!(Index::load(&sidecar).unwrap(), index);
    }

    #[test]
    fn open_or_build_rebuilds_from_each_kind_of_unreadable_sidecar() {
        type Edit = fn(&mut serde_json::Value);
        let edits: [(&str, Edit); 5] = [
            ("format", |j| j["format"] = "other".into()),
            ("version", |j| j["version"] = 99.into()),
            ("entity_type", |j| j["entity_type"] = "u64".into()),
            ("duplicate", |j| {
                let entries = j["entries"].as_array_mut().unwrap();
                let first = entries[0].clone();
                entries.push(first);
            }),
            ("body", |j| j["skipped"] = "nope".into()),
        ];
        for (name, edit) in edits {
            let (_dir, path) = stream_dir();
            let sidecar = Index::sidecar_path(&path);
            let built = Index::build(&path).unwrap();
            let mut json: serde_json::Value =
                serde_json::from_slice(&built.sidecar_bytes().unwrap()).unwrap();
            edit(&mut json);
            std::fs::write(&sidecar, json.to_string()).unwrap();

            let (index, opened) = Index::open_or_build(&path).unwrap();
            assert!(
                matches!(
                    opened,
                    Opened::Built {
                        reason: Unusable::Unreadable(_),
                        save: Saved::Written
                    }
                ),
                "{name}: {opened:?}"
            );
            assert_eq!(index, built, "{name}");
            // The bad sidecar was replaced with a good one.
            assert_eq!(Index::load(&sidecar).unwrap(), built, "{name}");
        }
    }

    #[test]
    fn stray_temporary_file_is_ignored() {
        let (_dir, path) = stream_dir();
        let sidecar = Index::sidecar_path(&path);
        let mut stray = sidecar.clone().into_os_string();
        stray.push(".tmp.999999");
        let stray = PathBuf::from(stray);
        std::fs::write(&stray, b"{\"half\": ").unwrap();

        let (_, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(
                opened,
                Opened::Built {
                    reason: Unusable::Missing,
                    ..
                }
            ),
            "{opened:?}"
        );
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(matches!(opened, Opened::Updated { .. }), "{opened:?}");
        assert_eq!(index, Index::build(&path).unwrap());
        assert_eq!(std::fs::read(&stray).unwrap(), b"{\"half\": ");
    }

    #[test]
    fn save_leaves_no_temporary_file_behind() {
        let (dir, path) = stream_dir();
        let _ = Index::open_or_build(&path).unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[cfg(unix)]
    #[test]
    fn save_into_a_read_only_directory_fails_and_keeps_the_old_sidecar() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path) = stream_dir();
        let sidecar = Index::sidecar_path(&path);
        let _ = Index::open_or_build(&path).unwrap();
        let old = std::fs::read(&sidecar).unwrap();
        append(&path, line("c", 1).as_bytes());

        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.path().join("probe");
        if std::fs::write(&probe, b"").is_ok() {
            // Running with privileges that bypass permissions.
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let mut index = Index::load(&sidecar).unwrap();
        let _ = index.update(&path).unwrap();
        let saved = index.save(&sidecar);
        let opened = Index::open_or_build(&path);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(matches!(saved, Err(IndexError::Io(_))), "{saved:?}");
        // The good index is still returned; the failed save is reported.
        let (opened_index, opened) = opened.unwrap();
        assert!(
            matches!(
                opened,
                Opened::Updated {
                    update: Update::Extended { .. },
                    save: Saved::Failed(IndexError::Io(_)),
                }
            ),
            "{opened:?}"
        );
        assert_eq!(opened_index, Index::build(&path).unwrap());
        assert_eq!(std::fs::read(&sidecar).unwrap(), old);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn torn_sidecar_is_rebuilt(s in stream(10), cut in any::<prop::sample::Index>()) {
            let (bytes, _) = render(&s);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("facts.stream");
            std::fs::write(&path, &bytes).unwrap();
            let built = Index::build(&path).unwrap();
            let sidecar_bytes = built.sidecar_bytes().unwrap();
            let k = cut.index(sidecar_bytes.len());
            let sidecar = Index::sidecar_path(&path);
            std::fs::write(&sidecar, &sidecar_bytes[..k]).unwrap();

            let (index, opened) = Index::open_or_build(&path).unwrap();
            prop_assert!(
                matches!(opened, Opened::Built { reason: Unusable::Unreadable(_), save: Saved::Written }),
                "k = {}: {:?}", k, opened
            );
            prop_assert_eq!(&index, &built);
            prop_assert_eq!(std::fs::read(&sidecar).unwrap(), sidecar_bytes);
        }
    }

    // ------------------------------------------------------------------
    // The reverse index (VAET)
    // ------------------------------------------------------------------

    mod reverse;

    // ------------------------------------------------------------------
    // The value index (AVET)
    // ------------------------------------------------------------------

    mod attr_lines;
    mod value;

    // ------------------------------------------------------------------
    // The attribute index (AEVT)
    // ------------------------------------------------------------------

    mod attribute;

    // ------------------------------------------------------------------
    // Checkpointed projections
    // ------------------------------------------------------------------

    mod projection;

    // ------------------------------------------------------------------
    // LiveView
    // ------------------------------------------------------------------

    mod live_view;

    // ------------------------------------------------------------------
    // read_subtree
    // ------------------------------------------------------------------

    mod subtree {
        use super::*;
        use crate::{OpenFact, Owner, RefIndex, RefKind, RefSchema};
        use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

        type Id = u64;

        /// `Part` is a component ref on the parent, `Link` a plain ref.
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(tag = "t", content = "v")]
        enum Val {
            Part(Id),
            Link(Id),
            At(u64),
            Label(String),
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        enum RefAttr {
            Part,
            Link,
        }

        impl RefSchema<Id> for Val {
            type Attr = RefAttr;
            const REF_TAGS: &'static [&'static str] = &["Part", "Link"];

            fn ref_target(&self) -> Option<(RefAttr, &Id)> {
                match self {
                    Val::Part(id) => Some((RefAttr::Part, id)),
                    Val::Link(id) => Some((RefAttr::Link, id)),
                    _ => None,
                }
            }

            fn kind(attr: RefAttr) -> RefKind {
                match attr {
                    RefAttr::Part => RefKind::Component,
                    RefAttr::Link => RefKind::Ref,
                }
            }
        }

        type TreeFact = Fact<Id, Val, String>;
        type OpenTreeFact = OpenFact<Id, Val, String>;
        type Tree = Subtree<Id, Val, String>;

        fn f(entity: Id, value: Val, op: Operation) -> TreeFact {
            Fact::new(entity, value, TS.parse().unwrap(), "test".to_owned(), op)
        }

        fn assert(entity: Id, value: Val) -> TreeFact {
            f(entity, value, Operation::Assert)
        }

        fn retract(entity: Id, value: Val) -> TreeFact {
            f(entity, value, Operation::Retract)
        }

        fn tree_line(fact: &TreeFact) -> String {
            format!("{}\n", fact.to_line().unwrap())
        }

        fn open(fact: &TreeFact) -> OpenTreeFact {
            serde_json::from_str(&fact.to_line().unwrap()).unwrap()
        }

        /// Write `lines` to a new stream and read the subtree of `root`.
        fn read_lines(lines: &[String], root: Id) -> Tree {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("facts.stream");
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            write_lines(&path, &refs);
            let index = EntityIndex::<Id>::build(&path).unwrap();
            read_subtree(&index, &path, &root).unwrap()
        }

        fn read(facts: &[TreeFact], root: Id) -> Tree {
            let lines: Vec<String> = facts.iter().map(tree_line).collect();
            read_lines(&lines, root)
        }

        /// The facts of `facts` whose entity is in `entities`, as open
        /// facts, in log order.
        fn facts_of(facts: &[TreeFact], entities: &[Id]) -> Vec<OpenTreeFact> {
            facts
                .iter()
                .filter(|fact| entities.contains(fact.entity()))
                .map(open)
                .collect()
        }

        fn kids(refs: &RefIndex<Id, Val>, parent: Id) -> Vec<Id> {
            refs.children(&parent).copied().collect()
        }

        #[test]
        fn reads_children_and_a_nested_grandchild_in_log_order() {
            let facts = vec![
                assert(1, Val::Label("root".into())),
                assert(10, Val::At(2)),
                assert(1, Val::Part(10)),
                assert(2, Val::Label("other root".into())),
                assert(100, Val::At(1)),
                assert(10, Val::Part(100)),
                assert(11, Val::At(1)),
                assert(1, Val::Part(11)),
                assert(20, Val::At(9)),
                assert(2, Val::Part(20)),
                // A plain ref is not followed.
                assert(1, Val::Link(2)),
            ];
            let mut sub = read(&facts, 1);

            assert_eq!(sub.entities, vec![1, 10, 11, 100]);
            assert_eq!(sub.facts, facts_of(&facts, &sub.entities));
            assert!(sub.undecodable.is_empty());
            assert_eq!(kids(&sub.refs, 1), vec![10, 11]);
            assert_eq!(kids(&sub.refs, 10), vec![100]);
            assert!(sub.refs.take_changed_parents().is_empty());
        }

        #[test]
        fn usage_with_aggregate_and_ordered_children() {
            #[derive(Default)]
            struct Node {
                at: Option<u64>,
            }
            impl crate::FactAggregator<Id, Val, String> for Node {
                fn assert(&mut self, value: &Val, _: &String) {
                    if let Val::At(at) = value {
                        self.at = Some(*at);
                    }
                }
                fn retract(&mut self, _: &Val, _: &String) {}
            }

            let facts = vec![
                assert(10, Val::At(2)),
                assert(1, Val::Part(10)),
                assert(11, Val::At(1)),
                assert(1, Val::Part(11)),
            ];
            let sub = read(&facts, 1);
            let mut nodes: HashMap<Id, Node> = HashMap::new();
            crate::aggregate_open_facts_into_with(&mut nodes, sub.facts, |_| Node::default());
            let ordered = crate::ordered_children(&sub.refs, &1, &nodes, |_, n| n.at);
            let order: Vec<Id> = ordered.placed.iter().map(|(e, _)| **e).collect();
            assert_eq!(order, vec![11, 10]);
        }

        #[test]
        fn a_retracted_part_edge_excludes_the_child() {
            let facts = vec![
                assert(10, Val::At(1)),
                assert(1, Val::Part(10)),
                assert(11, Val::At(2)),
                assert(1, Val::Part(11)),
                retract(1, Val::Part(11)),
            ];
            let sub = read(&facts, 1);
            assert_eq!(sub.entities, vec![1, 10]);
            assert_eq!(sub.facts, facts_of(&facts, &[1, 10]));
            assert_eq!(kids(&sub.refs, 1), vec![10]);
        }

        #[test]
        fn a_cycle_terminates() {
            let facts = vec![
                assert(1, Val::Part(2)),
                assert(2, Val::Part(3)),
                assert(3, Val::Part(1)),
                assert(2, Val::Part(2)),
            ];
            let sub = read(&facts, 1);
            assert_eq!(sub.entities, vec![1, 2, 3]);
            assert_eq!(sub.facts, facts_of(&facts, &[1, 2, 3]));
        }

        #[test]
        fn a_child_conflicted_inside_the_subtree_is_included_and_reported() {
            let facts = vec![
                assert(100, Val::At(1)),
                assert(1, Val::Part(10)),
                assert(1, Val::Part(11)),
                assert(10, Val::Part(100)),
                assert(11, Val::Part(100)),
            ];
            let sub = read(&facts, 1);
            assert_eq!(sub.entities, vec![1, 10, 11, 100]);
            assert_eq!(sub.facts, facts_of(&facts, &sub.entities));
            assert_eq!(sub.refs.owner(&100), Owner::Conflicted(vec![&10, &11]));
            assert!(kids(&sub.refs, 10).is_empty());
        }

        /// Known limit: a parent outside the subtree is never read, so its
        /// edge to a child inside is invisible and the conflict is missed.
        #[test]
        fn a_conflict_with_a_parent_outside_the_subtree_is_invisible() {
            let facts = vec![
                assert(10, Val::At(1)),
                assert(1, Val::Part(10)),
                assert(2, Val::Part(10)),
            ];
            let sub = read(&facts, 1);
            assert_eq!(sub.entities, vec![1, 10]);
            assert_eq!(sub.refs.owner(&10), Owner::One(&1));
            assert_eq!(sub.refs.conflicts().count(), 0);

            // A full fold sees it.
            let mut full = RefIndex::new();
            facts.iter().for_each(|fact| full.observe(fact));
            assert_eq!(full.owner(&10), Owner::Conflicted(vec![&1, &2]));
        }

        #[test]
        fn unknown_attributes_in_children_do_not_fail_the_read() {
            let lines = vec![
                tree_line(&assert(1, Val::Part(10))),
                format!("[10,{{\"t\":\"Mood\",\"v\":\"calm\"}},\"{TS}\",\"test\",\"Assert\"]\n"),
                tree_line(&assert(10, Val::At(1))),
            ];
            let sub = read_lines(&lines, 1);
            assert_eq!(sub.entities, vec![1, 10]);
            assert_eq!(sub.facts.len(), 3);
            assert!(matches!(sub.facts[1].value(), Attr::Unknown(_)));
            assert!(sub.undecodable.is_empty());
        }

        #[test]
        fn a_line_that_peeks_but_does_not_decode_is_recorded() {
            let bad = tree_line(&assert(10, Val::At(7))).replace(TS, "not-a-time");
            let lines = vec![
                tree_line(&assert(1, Val::Part(10))),
                bad.clone(),
                tree_line(&assert(10, Val::At(1))),
            ];
            let sub = read_lines(&lines, 1);
            assert_eq!(sub.entities, vec![1, 10]);
            assert_eq!(sub.facts.len(), 2);
            assert_eq!(sub.undecodable, vec![pos(lines[0].len())]);
        }

        #[test]
        fn a_root_with_no_facts_is_an_empty_subtree_listing_the_root() {
            let sub = read(&[assert(2, Val::Part(20))], 1);
            assert_eq!(sub.entities, vec![1]);
            assert!(sub.facts.is_empty());
            assert!(sub.undecodable.is_empty());
            assert_eq!(sub.refs.conflicts().count(), 0);
        }

        #[test]
        fn a_missing_stream_with_an_empty_index_is_an_empty_subtree() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("missing.stream");
            let index = EntityIndex::<Id>::build(&path).unwrap();
            let sub: Tree = read_subtree(&index, &path, &1).unwrap();
            assert_eq!(sub.entities, vec![1]);
            assert!(sub.facts.is_empty());
        }

        #[test]
        fn a_stale_stream_is_an_error() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("facts.stream");
            let first = tree_line(&assert(1, Val::Part(10)));
            write_lines(&path, &[&first]);
            let index = EntityIndex::<Id>::build(&path).unwrap();

            write_lines(&path, &[&tree_line(&assert(2, Val::Part(20)))]);
            let replaced = read_subtree::<Id, Val, String>(&index, &path, &1);
            assert!(
                matches!(replaced, Err(IndexError::Stale(Staleness::Replaced { .. }))),
                "{replaced:?}"
            );

            std::fs::write(&path, b"").unwrap();
            let truncated = read_subtree::<Id, Val, String>(&index, &path, &1);
            assert!(
                matches!(
                    truncated,
                    Err(IndexError::Stale(Staleness::Truncated { .. }))
                ),
                "{truncated:?}"
            );
        }

        /// As for `EntityIndex::read`: a rewrite outside the anchor window
        /// that leaves an indexed position mid-line fails the subtree read.
        #[test]
        fn a_position_that_is_no_longer_a_line_start_is_moved() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("facts.stream");
            let (first, second) = (
                tree_line(&assert(1, Val::At(1))),
                tree_line(&assert(1, Val::At(22))),
            );
            let mut lines = vec![first.clone(), second.clone()];
            lines.extend((0..100).map(|n| tree_line(&assert(2, Val::At(n)))));
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            write_lines(&path, &refs);
            assert!(file_len(&path).offset() > ANCHOR_WINDOW + (first.len() + second.len()) as u64);
            let index = EntityIndex::<Id>::build(&path).unwrap();
            let shifted = pos(first.len());
            assert_eq!(index.positions(&1), &[pos(0), shifted]);

            let rewrite = format!(
                "{}{}",
                tree_line(&assert(1, Val::At(11))),
                tree_line(&assert(1, Val::At(2)))
            );
            assert_eq!(rewrite.len(), first.len() + second.len());
            let mut bytes = std::fs::read(&path).unwrap();
            bytes[..rewrite.len()].copy_from_slice(rewrite.as_bytes());
            std::fs::write(&path, &bytes).unwrap();

            let read = read_subtree::<Id, Val, String>(&index, &path, &1);
            assert!(
                matches!(read, Err(IndexError::Stale(Staleness::Moved { at })) if at == shifted),
                "{read:?}"
            );
        }

        const IDS: [Id; 6] = [1, 2, 3, 4, 5, 6];

        #[derive(Debug, Clone, Copy)]
        enum Kind {
            Part,
            Link,
            At,
            Label,
        }

        /// A line of a generated stream.
        #[derive(Debug, Clone)]
        enum Item {
            /// A fact this reader decodes.
            Fact(TreeFact),
            /// A fact with an attribute this reader does not know: decodes
            /// as an open fact with [`Attr::Unknown`].
            Unknown(Id),
            /// A line whose entity peeks but that does not decode.
            Bad(Id),
        }

        impl Item {
            fn entity(&self) -> Id {
                match self {
                    Item::Fact(fact) => *fact.entity(),
                    Item::Unknown(id) | Item::Bad(id) => *id,
                }
            }

            fn line(&self) -> String {
                match self {
                    Item::Fact(fact) => tree_line(fact),
                    Item::Unknown(id) => {
                        format!("[{id},{{\"t\":\"Mood\",\"v\":\"calm\"}},\"{TS}\",\"test\",\"Assert\"]\n")
                    }
                    Item::Bad(id) => tree_line(&assert(*id, Val::At(7))).replace(TS, "not-a-time"),
                }
            }
        }

        /// Like the refs `split_fold` strategy, but any entity may own any
        /// other (or itself), so trees nest, conflict and cycle. Some lines
        /// have an unknown attribute or do not decode.
        fn tree_items() -> impl Strategy<Value = Vec<Item>> {
            let kind = prop_oneof![
                4 => Just(Kind::Part),
                1 => Just(Kind::Link),
                1 => Just(Kind::At),
                1 => Just(Kind::Label),
            ];
            let fact = (
                kind,
                0..IDS.len(),
                0..IDS.len(),
                0..3u64,
                prop::bool::weighted(0.65),
            )
                .prop_map(|(kind, a, b, n, is_assert)| {
                    let op = if is_assert {
                        Operation::Assert
                    } else {
                        Operation::Retract
                    };
                    let value = match kind {
                        Kind::Part => Val::Part(IDS[b]),
                        Kind::Link => Val::Link(IDS[b]),
                        Kind::At => Val::At(n),
                        Kind::Label => Val::Label(format!("l{n}")),
                    };
                    Item::Fact(f(IDS[a], value, op))
                });
            let item = prop_oneof![
                8 => fact,
                1 => (0..IDS.len()).prop_map(|a| Item::Unknown(IDS[a])),
                1 => (0..IDS.len()).prop_map(|a| Item::Bad(IDS[a])),
            ];
            prop::collection::vec(item, 0..40)
        }

        /// What `read_subtree` of `root` must return for `items`: the
        /// entities reached, the decodable lines of those entities as open
        /// facts in log order, and the positions of their lines that do
        /// not decode.
        fn expected(items: &[Item], root: Id) -> (Vec<Id>, Vec<OpenTreeFact>, Vec<StreamPosition>) {
            let facts: Vec<TreeFact> = items
                .iter()
                .filter_map(|item| match item {
                    Item::Fact(fact) => Some(fact.clone()),
                    _ => None,
                })
                .collect();
            let reached = oracle_reach(&facts, root);
            let mut open_facts = Vec::new();
            let mut undecodable = Vec::new();
            let mut at = 0;
            for item in items {
                let line = item.line();
                if reached.contains(&item.entity()) {
                    match item {
                        Item::Bad(_) => undecodable.push(pos(at)),
                        _ => open_facts.push(serde_json::from_str(&line).unwrap()),
                    }
                }
                at += line.len();
            }
            (reached, open_facts, undecodable)
        }

        /// The entities reached from `root` by a breadth-first walk over
        /// the live `Part` edges of the whole stream (conflicted or not),
        /// targets in ascending order.
        fn oracle_reach(facts: &[TreeFact], root: Id) -> Vec<Id> {
            let mut last: HashMap<(Id, Val), Operation> = HashMap::new();
            for fact in facts {
                last.insert((*fact.entity(), fact.value().clone()), fact.operation());
            }
            let mut edges: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
            for ((parent, value), op) in last {
                if let (Val::Part(child), Operation::Assert) = (value, op) {
                    edges.entry(parent).or_default().insert(child);
                }
            }
            let mut order = vec![root];
            let mut seen = HashSet::from([root]);
            let mut queue = VecDeque::from([root]);
            while let Some(entity) = queue.pop_front() {
                for &child in edges.get(&entity).into_iter().flatten() {
                    if seen.insert(child) {
                        order.push(child);
                        queue.push_back(child);
                    }
                }
            }
            order
        }

        proptest! {
            #[test]
            fn subtree_is_the_stream_filtered_to_the_entities_reached(
                items in tree_items(),
                root in 0..IDS.len(),
            ) {
                let root = IDS[root];
                let lines: Vec<String> = items.iter().map(Item::line).collect();
                let mut sub = read_lines(&lines, root);
                let (reached, facts, undecodable) = expected(&items, root);
                prop_assert_eq!(&sub.entities, &reached);
                prop_assert_eq!(&sub.facts, &facts);
                prop_assert_eq!(&sub.undecodable, &undecodable);

                // The walk's index equals one folded from the facts in log
                // order.
                let mut log = RefIndex::<Id, Val>::new();
                for fact in &facts {
                    log.observe_open(fact);
                }
                for id in IDS {
                    prop_assert_eq!(sub.refs.owner(&id), log.owner(&id), "owner of {}", id);
                    prop_assert_eq!(kids(&sub.refs, id), kids(&log, id), "children of {}", id);
                    let targets: Vec<Id> = sub.refs.component_targets(&id).copied().collect();
                    let want: Vec<Id> = log.component_targets(&id).copied().collect();
                    prop_assert_eq!(targets, want, "targets of {}", id);
                }
                let conflicts: Vec<_> = sub.refs.conflicts().collect();
                let want: Vec<_> = log.conflicts().collect();
                prop_assert_eq!(conflicts, want);
                prop_assert!(sub.refs.take_changed_parents().is_empty());
            }
        }
    }
}
