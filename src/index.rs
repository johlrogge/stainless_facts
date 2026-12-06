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

use crate::codec::peek_entity_bytes;
use crate::io::{lines_at, LineCursor, ReadError};
use crate::{Fact, OpenFact, RefIndex, RefSchema, StreamPosition};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::hash::Hash;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// The sidecar's `format` field.
const FORMAT: &str = "stainless-facts/entity-index";
/// The sidecar format version this crate writes and reads.
const VERSION: u64 = 1;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
        /// Whether [`EntityIndex::end`] moved. It can move with no lines
        /// added, past blank lines.
        end_moved: bool,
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

    /// The index file's fields contradict each other; the message names
    /// the failed check.
    #[error("Index is inconsistent: {0}")]
    Inconsistent(&'static str),

    /// The index no longer describes the stream; see [`Staleness`].
    #[error("Index is stale: {0:?}")]
    Stale(Staleness),
}

/// What [`EntityIndex::open_or_build`] did.
#[derive(Debug)]
pub enum Opened {
    /// The sidecar was loaded and brought up to date with the stream.
    Updated(Update),
    /// The sidecar could not be used, so the index was built from the
    /// stream.
    Built(Unusable),
}

/// Why [`EntityIndex::open_or_build`] could not use the sidecar.
#[derive(Debug)]
pub enum Unusable {
    /// There was no sidecar.
    Missing,
    /// The sidecar could not be read or loaded: torn, not an index, a
    /// different version or entity type, and so on.
    Unreadable(IndexError),
}

/// The sidecar as written: borrowed from the index.
#[derive(Serialize)]
struct SidecarOut<'a, E> {
    format: &'static str,
    version: u64,
    entity_type: &'static str,
    end: StreamPosition,
    anchor: Anchor,
    indexed: u64,
    skipped: &'a [StreamPosition],
    entries: &'a [(E, Vec<StreamPosition>)],
}

/// The sidecar fields read once the header (format, version and entity
/// type) has been checked. Other fields are ignored.
#[derive(Deserialize)]
struct SidecarIn<E> {
    end: StreamPosition,
    anchor: Anchor,
    indexed: u64,
    skipped: Vec<StreamPosition>,
    entries: Vec<(E, Vec<StreamPosition>)>,
}

/// Check the sidecar header: a JSON object with this crate's format,
/// version and the expected entity type.
fn check_header(json: &JsonValue, expected: &str) -> Result<(), IndexError> {
    let header = json.as_object().ok_or(IndexError::NotAnIndex)?;
    if header.get("format").and_then(JsonValue::as_str) != Some(FORMAT) {
        return Err(IndexError::NotAnIndex);
    }
    let version = header
        .get("version")
        .and_then(JsonValue::as_u64)
        .ok_or(IndexError::NotAnIndex)?;
    if version != VERSION {
        return Err(IndexError::UnsupportedVersion {
            found: version,
            expected: VERSION,
        });
    }
    let found = header
        .get("entity_type")
        .and_then(JsonValue::as_str)
        .ok_or(IndexError::NotAnIndex)?;
    if found != expected {
        return Err(IndexError::EntityTypeMismatch {
            found: found.to_owned(),
            expected: expected.to_owned(),
        });
    }
    Ok(())
}

/// Check that a loaded sidecar's fields agree with each other, naming the
/// first failed check.
fn check_consistency<E>(sidecar: &SidecarIn<E>) -> Result<(), &'static str> {
    let end = sidecar.end;
    let mut indexed = HashSet::new();
    for (_, positions) in &sidecar.entries {
        let last = positions.last().ok_or("empty positions list")?;
        if !positions.windows(2).all(|w| w[0] < w[1]) {
            return Err("positions not strictly ascending");
        }
        if *last >= end {
            return Err("position at or past end");
        }
        for &position in positions {
            if !indexed.insert(position) {
                return Err("position under two entities");
            }
        }
    }
    if sidecar.indexed != indexed.len() as u64 {
        return Err("indexed does not match the number of positions");
    }
    if !sidecar.skipped.windows(2).all(|w| w[0] < w[1]) {
        return Err("skipped not strictly ascending");
    }
    if sidecar.skipped.last().is_some_and(|&last| last >= end) {
        return Err("skipped position at or past end");
    }
    if sidecar.skipped.iter().any(|p| indexed.contains(p)) {
        return Err("skipped position is also indexed");
    }
    if sidecar.anchor.len != end.offset().min(ANCHOR_WINDOW) {
        return Err("anchor length is not min(end, 4096)");
    }
    Ok(())
}

/// Write `bytes` to a new file at `path` and flush it to disk.
fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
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

    /// The sidecar path for `stream`: its path with `.entities` appended,
    /// so `facts.stream` has the sidecar `facts.stream.entities` in the
    /// same directory.
    pub fn sidecar_path(stream: impl AsRef<Path>) -> PathBuf {
        let mut path = stream.as_ref().as_os_str().to_owned();
        path.push(".entities");
        PathBuf::from(path)
    }

    /// Load an index saved with [`save`](Self::save).
    ///
    /// The stream is not checked here; the next [`update`](Self::update)
    /// or [`read`](Self::read) checks it. The first `update` after a load
    /// also re-checks the skipped lines, in case `E` changed so that they
    /// now decode (see [`Staleness::EntityTypeChanged`]).
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the file cannot be read (`NotFound` if it does
    /// not exist), [`IndexError::Json`] if it is not valid JSON (for
    /// example torn) or its fields don't decode,
    /// [`IndexError::NotAnIndex`], [`IndexError::UnsupportedVersion`],
    /// [`IndexError::EntityTypeMismatch`] if it was saved for another
    /// entity type (by [`std::any::type_name`]),
    /// [`IndexError::DuplicateEntity`], and [`IndexError::Inconsistent`] if
    /// the fields contradict each other: each entity's positions must be
    /// non-empty, strictly ascending and before `end`, no position may be
    /// under two entities, `indexed` must equal the number of positions,
    /// the skipped positions must be strictly ascending, before `end` and
    /// not indexed, and the anchor must cover `min(end, 4096)` bytes.
    pub fn load(sidecar: impl AsRef<Path>) -> Result<Self, IndexError> {
        let bytes = fs::read(sidecar)?;
        let json: JsonValue = serde_json::from_slice(&bytes)?;
        check_header(&json, std::any::type_name::<E>())?;
        let sidecar: SidecarIn<E> = serde_json::from_value(json)?;

        let mut slot = HashMap::with_capacity(sidecar.entries.len());
        for (i, (entity, _)) in sidecar.entries.iter().enumerate() {
            if slot.insert(entity.clone(), i).is_some() {
                return Err(IndexError::DuplicateEntity);
            }
        }
        check_consistency(&sidecar).map_err(IndexError::Inconsistent)?;
        Ok(Self {
            entries: sidecar.entries,
            slot,
            end: sidecar.end,
            anchor: sidecar.anchor,
            indexed: sidecar.indexed,
            skipped: sidecar.skipped,
            skipped_verified: false,
        })
    }

    /// Save the index to `sidecar`, replacing it atomically.
    ///
    /// The sidecar is one JSON object (format version 1). It is written to
    /// `<sidecar>.tmp.<process id>`, flushed to disk, and renamed over
    /// `sidecar`, so a reader sees either the old sidecar or the new one,
    /// and a crash leaves at worst a stray temporary file, which is
    /// ignored. The directory is not flushed, and no lock is taken: save
    /// from one thread at a time.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if writing fails; `sidecar` is then unchanged.
    pub fn save(&self, sidecar: impl AsRef<Path>) -> Result<(), IndexError> {
        let sidecar = sidecar.as_ref();
        let bytes = self.sidecar_bytes()?;
        let mut tmp = sidecar.as_os_str().to_owned();
        tmp.push(format!(".tmp.{}", std::process::id()));
        let tmp = PathBuf::from(tmp);

        let result = write_synced(&tmp, &bytes).and_then(|()| fs::rename(&tmp, sidecar));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        Ok(result?)
    }

    /// Open the index for `stream` from its sidecar
    /// ([`sidecar_path`](Self::sidecar_path)), bringing it up to date.
    ///
    /// If the sidecar loads, it is [updated](Self::update) and the result
    /// is [`Opened::Updated`]. If it is missing or cannot be loaded, the
    /// index is [built](Self::build) and the result is [`Opened::Built`]
    /// with the reason. The sidecar is saved when the index changed: after
    /// a build, or an update that [changed](Update::changed) it.
    ///
    /// A missing stream is treated as empty, and then no sidecar is
    /// written, on either path: the empty index is returned, and an
    /// existing sidecar is left as it is. So a stream whose directory does
    /// not exist is not an error.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read or the sidecar
    /// cannot be saved.
    pub fn open_or_build(stream: impl AsRef<Path>) -> Result<(Self, Opened), IndexError> {
        let stream = stream.as_ref();
        let sidecar = Self::sidecar_path(stream);
        let (index, opened, changed) = match Self::load(&sidecar) {
            Ok(mut index) => {
                let update = index.update(stream)?;
                (index, Opened::Updated(update), update.changed())
            }
            Err(e) => {
                let unusable = match e {
                    IndexError::Io(e) if e.kind() == io::ErrorKind::NotFound => Unusable::Missing,
                    e => Unusable::Unreadable(e),
                };
                (Self::build(stream)?, Opened::Built(unusable), true)
            }
        };
        if changed && stream.try_exists()? {
            index.save(&sidecar)?;
        }
        Ok((index, opened))
    }

    /// The sidecar's bytes, as [`save`](Self::save) writes them.
    fn sidecar_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(&SidecarOut {
            format: FORMAT,
            version: VERSION,
            entity_type: std::any::type_name::<E>(),
            end: self.end,
            anchor: self.anchor,
            indexed: self.indexed,
            skipped: &self.skipped,
            entries: &self.entries,
        })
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

        let end_before = self.end;
        let (indexed, skipped) = match file {
            Some(file) => self.scan(file, len)?,
            None => (0, 0),
        };
        Ok(match reason {
            None => Update::Extended {
                indexed,
                skipped,
                end_moved: self.end != end_before,
            },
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
    /// [`OpenFact`]'s value type `Attr<V>` to tolerate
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

/// An entity and everything it owns, transitively, as read by
/// [`read_subtree`].
#[derive(Debug, Clone)]
pub struct Subtree<E, V: RefSchema<E>, S> {
    /// The facts of every entity in [`entities`](Self::entities), in log
    /// order.
    pub facts: Vec<OpenFact<E, V, S>>,
    /// The component refs of [`facts`](Self::facts), with
    /// [`RefIndex::take_changed_parents`] already drained.
    pub refs: RefIndex<E, V>,
    /// The root first, then the entities reached from it, in breadth-first
    /// order (each entity's targets in ascending `E` order).
    pub entities: Vec<E>,
    /// The positions of lines of these entities that the index lists but
    /// that do not decode as `OpenFact<E, V, S>`, ascending.
    pub undecodable: Vec<StreamPosition>,
}

/// Read `root` and every entity it owns through component refs
/// (ADR-002), transitively, from `stream` through `index`.
///
/// The stream is opened once and checked to still match the index (see
/// [Staleness](self#staleness)); facts after [`EntityIndex::end`] are not
/// read. Starting at `root`, each entity's facts are read at its indexed
/// positions and decoded as [`OpenFact`], so attributes this reader does
/// not know do not fail the read. The walk then continues to the targets
/// of the entity's live [`RefKind::Component`](crate::RefKind::Component)
/// edges that it has not visited yet, so cycles terminate. Plain refs are
/// not followed.
///
/// Every live component edge is followed, also to a child that is
/// [`Owner::Conflicted`](crate::Owner::Conflicted). Its facts are then in
/// the result and [`Subtree::refs`] reports the conflict, rather than the
/// child silently missing.
///
/// A root with no facts gives an empty subtree whose
/// [`entities`](Subtree::entities) is just `[root]`: `entities` always
/// starts with the root.
///
/// Project the result like a full fold:
///
/// ```text
/// let sub = read_subtree::<E, V, S>(&index, store.path(), &root)?;
/// let mut nodes = HashMap::new();
/// aggregate_open_facts_into_with(&mut nodes, sub.facts, init);
/// let view = ordered_children(&sub.refs, &root, &nodes, key);
/// ```
///
/// # Blind spot
///
/// Only the subtree's own entities are read. A component edge from a
/// parent *outside* the subtree to a child inside it is never seen, so
/// such a conflict is invisible: the child looks owned by its parent in
/// the subtree. Seeing it needs a fold of the whole stream (or a reverse
/// index, issue #22).
///
/// # Errors
///
/// [`IndexError::Stale`] if the stream no longer matches the index, and
/// [`IndexError::Io`] if it cannot be read.
pub fn read_subtree<E, V, S>(
    index: &EntityIndex<E>,
    stream: impl AsRef<Path>,
    root: &E,
) -> Result<Subtree<E, V, S>, IndexError>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Ord + Clone,
    V: RefSchema<E> + DeserializeOwned + Eq + Clone,
    S: DeserializeOwned,
{
    let (file, len) = open_stream(stream.as_ref())?;
    if let Some(reason) = index.staleness(file.as_ref(), len)? {
        return Err(IndexError::Stale(reason));
    }

    let mut entities = vec![root.clone()];
    let mut undecodable = Vec::new();
    let mut read: Vec<(StreamPosition, OpenFact<E, V, S>)> = Vec::new();
    // Not stale, so a missing stream means an empty index: nothing to read.
    if let Some(file) = file {
        let mut reader = BufReader::new(file);
        let mut visited: HashSet<E> = HashSet::from([root.clone()]);
        // Edge liveness depends only on the parent's own facts, so
        // observing each entity's facts as a block is enough here.
        let mut walk = RefIndex::<E, V>::new();
        let mut next = 0;
        while let Some(entity) = entities.get(next).cloned() {
            next += 1;
            let positions = index.positions(&entity);
            let decoded = lines_at(&mut reader, positions, |line| {
                Fact::decode_bytes(line).map_err(ReadError::Deserialization)
            })?;
            for (&at, fact) in positions.iter().zip(decoded) {
                match fact {
                    Ok(fact) => {
                        walk.observe_open(&fact);
                        read.push((at, fact));
                    }
                    Err(_) => undecodable.push(at),
                }
            }
            for target in walk.component_targets(&entity) {
                if visited.insert(target.clone()) {
                    entities.push(target.clone());
                }
            }
        }
    }

    // Positions are unique, so this is the log order.
    read.sort_unstable_by_key(|(at, _)| *at);
    undecodable.sort_unstable();
    let facts: Vec<_> = read.into_iter().map(|(_, fact)| fact).collect();
    let mut refs = RefIndex::new();
    for fact in &facts {
        refs.observe_open(fact);
    }
    let _ = refs.take_changed_parents();
    Ok(Subtree {
        facts,
        refs,
        entities,
        undecodable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{read_lines_at, FactStreamReader, FactStreamWriter, ReadError};
    use crate::{Attr, Fact, Operation, StreamPosition};
    use proptest::prelude::*;
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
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
        assert!(!wide.skipped_verified);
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
        assert!(wide.skipped_verified);
    }

    #[test]
    fn skipped_lines_that_still_fail_are_verified_once_without_a_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join("stream");
        let num = r#"[7,{"t":"Plays","v":1},"2024-01-15T10:00:00Z","bob","Assert"]"#;
        write_lines(path, &[&format!("{num}\n"), "junk\n"]);

        let mut wide = load_as_wide(path);
        assert!(!wide.skipped_verified);
        assert_eq!(wide.update(path).unwrap(), extended(0, 0, false));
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
        assert!(!loaded.skipped_verified);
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

    #[test]
    fn fnv1a64_matches_the_reference_values() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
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
                Opened::Built(Unusable::Unreadable(IndexError::Inconsistent(_)))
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
            matches!(opened, Opened::Built(Unusable::Missing)),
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
            matches!(opened, Opened::Built(Unusable::Missing)),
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
            matches!(opened, Opened::Built(Unusable::Missing)),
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
                Opened::Updated(Update::Rebuilt {
                    reason: Staleness::Truncated { len: 0, .. },
                    ..
                })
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
            matches!(opened, Opened::Updated(u) if u == extended(0, 0, false)),
            "{opened:?}"
        );
        assert!(std::fs::read_to_string(&sidecar).unwrap().contains("probe"));
        assert_eq!(index, Index::build(&path).unwrap());

        // Appended: extended and saved.
        append(&path, line("c", 1).as_bytes());
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(opened, Opened::Updated(u) if u == extended(1, 0, true)),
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
            matches!(opened, Opened::Updated(u) if u == extended(0, 0, true)),
            "{opened:?}"
        );
        assert_eq!(Index::load(&sidecar).unwrap().end(), index.end());

        // Replaced: rebuilt and saved.
        write_lines(&path, &[&line("z", 1), &line("y", 1), &line("x", 1)]);
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(opened, Opened::Updated(Update::Rebuilt { .. })),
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
                matches!(opened, Opened::Built(Unusable::Unreadable(_))),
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
            matches!(opened, Opened::Built(Unusable::Missing)),
            "{opened:?}"
        );
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(matches!(opened, Opened::Updated(_)), "{opened:?}");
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
        assert!(matches!(opened, Err(IndexError::Io(_))), "{opened:?}");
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
            prop_assert!(matches!(opened, Opened::Built(Unusable::Unreadable(_))), "k = {}: {:?}", k, opened);
            prop_assert_eq!(&index, &built);
            prop_assert_eq!(std::fs::read(&sidecar).unwrap(), sidecar_bytes);
        }
    }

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

        const IDS: [Id; 6] = [1, 2, 3, 4, 5, 6];

        #[derive(Debug, Clone, Copy)]
        enum Kind {
            Part,
            Link,
            At,
            Label,
        }

        /// Like the refs `split_fold` strategy, but any entity may own any
        /// other (or itself), so trees nest, conflict and cycle.
        fn tree_facts() -> impl Strategy<Value = Vec<TreeFact>> {
            let kind = prop_oneof![
                4 => Just(Kind::Part),
                1 => Just(Kind::Link),
                1 => Just(Kind::At),
                1 => Just(Kind::Label),
            ];
            prop::collection::vec(
                (
                    kind,
                    0..IDS.len(),
                    0..IDS.len(),
                    0..3u64,
                    prop::bool::weighted(0.65),
                ),
                0..40,
            )
            .prop_map(|raw| {
                raw.into_iter()
                    .map(|(kind, a, b, n, is_assert)| {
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
                        f(IDS[a], value, op)
                    })
                    .collect()
            })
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
                facts in tree_facts(),
                root in 0..IDS.len(),
            ) {
                let root = IDS[root];
                let mut sub = read(&facts, root);
                let reached = oracle_reach(&facts, root);
                prop_assert_eq!(&sub.entities, &reached);
                prop_assert_eq!(sub.facts.clone(), facts_of(&facts, &reached));
                prop_assert!(sub.undecodable.is_empty());
                prop_assert!(sub.refs.take_changed_parents().is_empty());
            }
        }
    }
}
