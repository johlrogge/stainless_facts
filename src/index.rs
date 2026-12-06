//! An index from entity to the positions of its lines in a fact stream.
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
//! rebuilds a stale index; [`read`](EntityIndex::read) reports
//! [`IndexError::Stale`].
//!
//! The check is cheap, not exhaustive: a change that keeps the stream at
//! least as long and leaves those last 4 KiB intact is not detected.
//!
//! # Async
//!
//! The index does blocking file I/O. From async code, call it inside
//! `tokio::task::spawn_blocking`.

use crate::codec::peek_entity_bytes;
use crate::io::{lines_at, LineCursor, ReadError};
use crate::{Fact, StreamPosition};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::fs::File;
use std::hash::Hash;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use thiserror::Error;

/// How many bytes before [`EntityIndex::end`] the staleness check hashes.
const ANCHOR_WINDOW: u64 = 4096;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a, 64 bit.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET_BASIS, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

/// A fingerprint of the bytes `[end - len, end)` of the stream, where `len`
/// is `min(end, 4096)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Anchor {
    len: u64,
    fnv1a64: u64,
}

impl Anchor {
    /// The anchor of an empty prefix.
    const EMPTY: Self = Self {
        len: 0,
        fnv1a64: FNV_OFFSET_BASIS,
    };

    /// The anchor of `file` at `end`. Fails with
    /// [`io::ErrorKind::UnexpectedEof`] if the file is shorter than `end`.
    fn read(mut file: &File, end: u64) -> io::Result<Self> {
        let len = end.min(ANCHOR_WINDOW);
        let mut window = vec![0; len as usize];
        file.seek(SeekFrom::Start(end - len))?;
        file.read_exact(&mut window)?;
        Ok(Self {
            len,
            fnv1a64: fnv1a64(&window),
        })
    }
}

/// Why an index no longer describes its stream.
///
/// New variants may be added in minor releases, so a `match` needs a
/// wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Staleness {
    /// The stream is shorter than the indexed part. A missing stream has
    /// length 0.
    Truncated {
        /// The end of the indexed part.
        end: StreamPosition,
        /// The length of the stream.
        len: u64,
    },
    /// The bytes just before the end of the indexed part changed.
    Replaced {
        /// The end of the indexed part.
        end: StreamPosition,
    },
    /// A line recorded as skipped now decodes with the index's entity type,
    /// so the entity type changed since the index was built.
    EntityTypeChanged {
        /// The first skipped line that now decodes.
        at: StreamPosition,
    },
}

/// What [`EntityIndex::update`] did.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Update {
    /// The index was current, and the lines appended since were added.
    Extended {
        /// Lines added to an entity.
        indexed: u64,
        /// Lines added to [`EntityIndex::skipped`].
        skipped: u64,
    },
    /// The index was stale and was rebuilt from the start of the stream.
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
    /// Whether the update changed the index's entities, positions or
    /// skipped lines: always for [`Rebuilt`](Self::Rebuilt), and for
    /// [`Extended`](Self::Extended) when it added a line.
    ///
    /// An update that only passed over blank lines moves
    /// [`EntityIndex::end`] but reports `false`. Rescanning those lines
    /// later adds nothing, so treating it as unchanged is harmless.
    pub fn changed(&self) -> bool {
        match *self {
            Update::Extended { indexed, skipped } => indexed + skipped > 0,
            Update::Rebuilt { .. } => true,
        }
    }
}

/// An error from building, updating or reading through an
/// [`EntityIndex`].
///
/// New variants may be added in minor releases, so a `match` needs a
/// wildcard arm.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IndexError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    /// The index file is not valid JSON or does not match the format.
    #[error("Invalid index JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// The index file is JSON, but not an entity index.
    #[error("Not an entity index")]
    NotAnIndex,

    /// The index file has a format version this crate does not read.
    #[error("Unsupported index version {found} (expected {expected})")]
    UnsupportedVersion { found: u64, expected: u64 },

    /// The index file was written for a different entity type.
    #[error("Index was built for entity type {found}, not {expected}")]
    EntityTypeMismatch { found: String, expected: String },

    /// The index file lists the same entity twice.
    #[error("Index lists an entity more than once")]
    DuplicateEntity,

    /// The index no longer describes the stream; see [`Staleness`].
    #[error("Index is stale: {0:?}")]
    Stale(Staleness),
}

/// The positions of each entity's lines in a fact stream.
///
/// Entities are kept in the order they first appear in the stream, and each
/// entity's positions in ascending (log) order. See the [module
/// documentation](self) for what is indexed and how staleness is detected.
///
/// Two indexes are equal when they have the same entities, positions,
/// skipped lines, count, end and anchor.
#[derive(Debug, Clone)]
pub struct EntityIndex<E> {
    entries: Vec<(E, Vec<StreamPosition>)>,
    /// Entity to its slot in `entries`.
    slot: HashMap<E, usize>,
    /// Just past the last complete line scanned.
    end: StreamPosition,
    anchor: Anchor,
    /// The number of positions in `entries`.
    indexed: u64,
    skipped: Vec<StreamPosition>,
    /// Whether the skipped lines are known not to decode as `E`. Set after a
    /// scan; cleared when the index comes from elsewhere and `E` may have
    /// changed.
    skipped_verified: bool,
}

impl<E: PartialEq> PartialEq for EntityIndex<E> {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
            && self.end == other.end
            && self.anchor == other.anchor
            && self.indexed == other.indexed
            && self.skipped == other.skipped
    }
}

impl<E: Eq> Eq for EntityIndex<E> {}

/// Open `path`, treating a missing file as an empty stream (`None`).
fn open_stream(path: &Path) -> io::Result<(Option<File>, u64)> {
    match File::open(path) {
        Ok(file) => {
            let len = file.metadata()?.len();
            Ok((Some(file), len))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((None, 0)),
        Err(e) => Err(e),
    }
}

impl<E> EntityIndex<E>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
{
    fn empty() -> Self {
        Self {
            entries: Vec::new(),
            slot: HashMap::new(),
            end: StreamPosition::START,
            anchor: Anchor::EMPTY,
            indexed: 0,
            skipped: Vec::new(),
            skipped_verified: true,
        }
    }

    /// Index the whole stream at `stream`. A missing stream is indexed as
    /// empty.
    pub fn build(stream: impl AsRef<Path>) -> Result<Self, IndexError> {
        let mut index = Self::empty();
        let _ = index.update(stream)?;
        Ok(index)
    }

    /// Bring the index up to date with `stream`, in memory.
    ///
    /// If the index still covers a prefix of the stream, the complete lines
    /// appended since [`end`](Self::end) are added and the result is
    /// [`Update::Extended`]. Otherwise the index is rebuilt from the start
    /// and the result is [`Update::Rebuilt`] with the reason. A missing
    /// stream is treated as empty.
    ///
    /// Only complete lines are added; a trailing line without `'\n'` is
    /// left for a later update. The scan stops at the length the stream
    /// had when the update started, so it finishes even while a writer
    /// keeps appending.
    ///
    /// On error, the index is left as it was before the call, or empty if
    /// the error came while rebuilding.
    pub fn update(&mut self, stream: impl AsRef<Path>) -> Result<Update, IndexError> {
        let (file, len) = open_stream(stream.as_ref())?;
        let mut reason = self.staleness(file.as_ref(), len)?;
        if reason.is_none() && !self.skipped_verified {
            if let Some(file) = &file {
                reason = self.entity_type_changed(file)?;
            }
        }
        self.skipped_verified = true;
        if reason.is_some() {
            *self = Self::empty();
        }

        let (indexed, skipped) = match file {
            Some(file) => self.scan(file, len)?,
            None => (0, 0),
        };
        Ok(match reason {
            None => Update::Extended { indexed, skipped },
            Some(reason) => Update::Rebuilt {
                reason,
                indexed,
                skipped,
            },
        })
    }

    /// The positions of `entity`'s lines, in ascending order. Empty for an
    /// entity that is not in the index.
    pub fn positions<Q>(&self, entity: &Q) -> &[StreamPosition]
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.slot
            .get(entity)
            .map_or(&[], |&slot| self.entries[slot].1.as_slice())
    }

    /// The indexed entities, in the order they first appear in the stream.
    pub fn entities(&self) -> impl ExactSizeIterator<Item = &E> {
        self.entries.iter().map(|(entity, _)| entity)
    }

    /// Read `entity`'s facts from `stream`, in log order.
    ///
    /// The stream is opened once, checked to still match the index (see
    /// [Staleness](self#staleness)), and read at the entity's positions.
    /// Facts appended after [`end`](Self::end) are not included; call
    /// [`update`](Self::update) first to include them. A line that does
    /// not decode as `Fact<E, V, S>` is an inner
    /// [`ReadError::Deserialization`]; read with
    /// [`OpenFact`](crate::OpenFact)'s value type `Attr<V>` to tolerate
    /// attributes this reader does not know.
    ///
    /// # Errors
    ///
    /// [`IndexError::Stale`] if the stream no longer matches the index, and
    /// [`IndexError::Io`] if it cannot be read.
    // The nested result is the point: outer for the stream, inner per line.
    #[allow(clippy::type_complexity)]
    pub fn read<V, S, Q>(
        &self,
        stream: impl AsRef<Path>,
        entity: &Q,
    ) -> Result<Vec<Result<Fact<E, V, S>, ReadError>>, IndexError>
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        V: DeserializeOwned,
        S: DeserializeOwned,
    {
        let (file, len) = open_stream(stream.as_ref())?;
        if let Some(reason) = self.staleness(file.as_ref(), len)? {
            return Err(IndexError::Stale(reason));
        }
        let Some(file) = file else {
            // Not stale, so the index is empty too.
            return Ok(Vec::new());
        };
        let mut reader = BufReader::new(file);
        Ok(lines_at(&mut reader, self.positions(entity), |line| {
            Fact::decode_bytes(line).map_err(ReadError::Deserialization)
        })?)
    }

    /// Just past the last complete line indexed: where the next
    /// [`update`](Self::update) continues.
    pub fn end(&self) -> StreamPosition {
        self.end
    }

    /// The number of lines indexed under an entity.
    pub fn indexed(&self) -> u64 {
        self.indexed
    }

    /// The positions of lines that are neither blank nor indexable: their
    /// entity does not decode as `E`, or they are not a well-formed
    /// five-element line. Ascending.
    pub fn skipped(&self) -> &[StreamPosition] {
        &self.skipped
    }

    /// Why the index does not cover a prefix of the stream, if it doesn't.
    /// `file` is the open stream (`None` if missing) and `len` its length.
    fn staleness(&self, file: Option<&File>, len: u64) -> io::Result<Option<Staleness>> {
        let end = self.end;
        if len < end.offset() {
            return Ok(Some(Staleness::Truncated { end, len }));
        }
        let Some(file) = file else {
            return Ok(None);
        };
        match Anchor::read(file, end.offset()) {
            Ok(anchor) if anchor == self.anchor => Ok(None),
            Ok(_) => Ok(Some(Staleness::Replaced { end })),
            // Shrank since `len` was taken.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                Ok(Some(Staleness::Replaced { end }))
            }
            Err(e) => Err(e),
        }
    }

    /// The first skipped line that now decodes as `E`, if any.
    fn entity_type_changed(&self, file: &File) -> io::Result<Option<Staleness>> {
        let mut reader = BufReader::new(file);
        let decodes = lines_at(&mut reader, &self.skipped, |line| {
            Ok(peek_entity_bytes::<E>(line).is_ok())
        })?;
        Ok(self
            .skipped
            .iter()
            .zip(decodes)
            .find(|(_, decodes)| matches!(decodes, Ok(true)))
            .map(|(&at, _)| Staleness::EntityTypeChanged { at }))
    }

    /// Add the complete lines from `end` up to (about) `len`. Returns the
    /// number of lines indexed and skipped. Nothing changes on error.
    fn scan(&mut self, file: File, len: u64) -> Result<(u64, u64), IndexError> {
        let mut cursor = LineCursor::open_at(file, self.end).map_err(|e| match e {
            ReadError::Io(e) => IndexError::Io(e),
            ReadError::Deserialization(e) => IndexError::Json(e),
            ReadError::InvalidPosition(_) => {
                IndexError::Stale(Staleness::Replaced { end: self.end })
            }
        })?;

        let mut lines = Vec::new();
        while cursor.position().offset() < len {
            let Some(line) = cursor.next_line_with_start() else {
                break;
            };
            let (start, line) = line?;
            lines.push((
                StreamPosition::from_offset(start),
                peek_entity_bytes::<E>(line).ok(),
            ));
        }
        let end = cursor.position();
        let anchor = if end == self.end {
            self.anchor
        } else {
            Anchor::read(&cursor.into_file(), end.offset())?
        };

        let (mut indexed, mut skipped) = (0, 0);
        for (at, entity) in lines {
            match entity {
                Some(entity) => {
                    self.push(entity, at);
                    indexed += 1;
                }
                None => {
                    self.skipped.push(at);
                    skipped += 1;
                }
            }
        }
        self.indexed += indexed;
        self.end = end;
        self.anchor = anchor;
        Ok((indexed, skipped))
    }

    fn push(&mut self, entity: E, at: StreamPosition) {
        match self.slot.get(&entity) {
            Some(&slot) => self.entries[slot].1.push(at),
            None => {
                self.slot.insert(entity.clone(), self.entries.len());
                self.entries.push((entity, vec![at]));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{read_lines_at, FactStreamReader, FactStreamWriter, ReadError};
    use crate::{Attr, Fact, Operation, StreamPosition};
    use proptest::prelude::*;
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use std::io::Write as _;
    use std::path::Path;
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
        assert_eq!(
            update,
            Update::Extended {
                indexed: 0,
                skipped: 0
            }
        );
        assert!(!update.changed());
        assert_eq!(index, before);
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

        assert_eq!(
            update,
            Update::Extended {
                indexed: 2,
                skipped: 1
            }
        );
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
        assert_eq!(
            index.update(path).unwrap(),
            Update::Extended {
                indexed: 0,
                skipped: 0
            }
        );
        assert_eq!(index.end(), pos(first.len()));

        append(path, b"\n");
        assert_eq!(
            index.update(path).unwrap(),
            Update::Extended {
                indexed: 1,
                skipped: 0
            }
        );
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
        assert_eq!(
            index.update(path).unwrap(),
            Update::Extended {
                indexed: 0,
                skipped: 0
            }
        );
        // The stale position still points at the changed line.
        let first = index.read::<Song, String, str>(path, "a").unwrap();
        assert_eq!(first[0].as_ref().unwrap().entity(), "z");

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

    /// `index` as if it had been loaded with entity type `Wide`: the same
    /// positions, with the skipped lines not yet re-checked.
    fn widen(index: EntityIndex<u64>) -> EntityIndex<Wide> {
        let entries: Vec<(Wide, Vec<StreamPosition>)> = index
            .entries
            .into_iter()
            .map(|(e, p)| (Wide::Num(e), p))
            .collect();
        let slot = entries
            .iter()
            .enumerate()
            .map(|(i, (e, _))| (e.clone(), i))
            .collect();
        EntityIndex {
            entries,
            slot,
            end: index.end,
            anchor: index.anchor,
            indexed: index.indexed,
            skipped: index.skipped,
            skipped_verified: false,
        }
    }

    #[test]
    fn skipped_line_that_now_decodes_rebuilds_with_entity_type_changed() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let num = r#"[7,{"t":"Plays","v":1},"2024-01-15T10:00:00Z","bob","Assert"]"#;
        let starts = write_lines(path, &[&format!("{num}\n"), &line("a", 1), "junk\n"]);

        let narrow = EntityIndex::<u64>::build(path).unwrap();
        assert_eq!(narrow.skipped(), &[starts[1], starts[2]]);

        let mut wide = widen(narrow);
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
        assert!(wide.skipped_verified);
    }

    #[test]
    fn skipped_lines_that_still_fail_are_verified_once_without_a_rebuild() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path();
        let num = r#"[7,{"t":"Plays","v":1},"2024-01-15T10:00:00Z","bob","Assert"]"#;
        write_lines(path, &[&format!("{num}\n"), "junk\n"]);

        let mut wide = widen(EntityIndex::<u64>::build(path).unwrap());
        assert!(!wide.skipped_verified);
        assert_eq!(
            wide.update(path).unwrap(),
            Update::Extended {
                indexed: 0,
                skipped: 0
            }
        );
        assert!(wide.skipped_verified);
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

            for k in 0..=bytes.len() {
                std::fs::write(path, &bytes[..k]).unwrap();
                let mut index = Index::build(path).unwrap();
                let indexed_before = index.indexed();
                let skipped_before = index.skipped().len() as u64;
                append(path, &bytes[k..]);

                let update = index.update(path).unwrap();
                match update {
                    Update::Extended { indexed, skipped } => {
                        prop_assert_eq!(indexed_before + indexed, full.indexed(), "k = {}", k);
                        prop_assert_eq!(skipped_before + skipped, full.skipped().len() as u64, "k = {}", k);
                    }
                    other => prop_assert!(false, "k = {}: {:?}", k, other),
                }
                prop_assert_eq!(&index, &full, "k = {}", k);
            }
        }
    }
}
