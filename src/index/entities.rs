//! The entity index (EAVT): entity to the positions of its lines.

use super::sidecar::{read_verified, Class, IndexKind, Sidecar};
use super::{IndexError, Opened, Staleness, Update};
use crate::codec::peek_entity_bytes;
use crate::io::ReadError;
use crate::{Fact, OpenFact, RefIndex, RefSchema, StreamPosition};
use serde::de::DeserializeOwned;
use serde::{Serialize, Serializer};
use serde_json::{Map, Value as JsonValue};
use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::io::BufReader;
use std::path::{Path, PathBuf};

/// The entries of an entity index: each entity's positions, entities in
/// first-appearance order. Stored as `[[entity, [position, ..]], ..]`.
#[derive(Clone)]
pub(crate) struct Eavt<E> {
    entries: Vec<(E, Vec<StreamPosition>)>,
    /// Entity to its slot in `entries`.
    slot: HashMap<E, usize>,
}

impl<E> Default for Eavt<E> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            slot: HashMap::new(),
        }
    }
}

/// `slot` is derived from `entries`, so only `entries` is compared.
impl<E: PartialEq> PartialEq for Eavt<E> {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl<E: Eq> Eq for Eavt<E> {}

impl<E: Serialize> Serialize for Eavt<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.entries.serialize(serializer)
    }
}

/// The entity index's header field.
#[derive(Serialize)]
pub(crate) struct EavtHeader {
    entity_type: &'static str,
}

impl<E> Eavt<E>
where
    E: Eq + Hash,
{
    fn positions<Q>(&self, entity: &Q) -> &[StreamPosition]
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.slot
            .get(entity)
            .map_or(&[], |&slot| self.entries[slot].1.as_slice())
    }
}

impl<E> IndexKind for Eavt<E>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
{
    const FORMAT: &'static str = "stainless-facts/entity-index";
    const VERSION: u64 = 1;
    const SUFFIX: &'static str = ".entities";

    type Header = EavtHeader;
    type Stored = Vec<(E, Vec<StreamPosition>)>;
    type Line = E;

    fn header() -> EavtHeader {
        EavtHeader {
            entity_type: std::any::type_name::<E>(),
        }
    }

    fn check_header(header: &Map<String, JsonValue>) -> Result<(), IndexError> {
        let expected = std::any::type_name::<E>();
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

    fn from_stored(entries: Self::Stored) -> Result<Self, IndexError> {
        let mut slot = HashMap::with_capacity(entries.len());
        for (i, (entity, _)) in entries.iter().enumerate() {
            if slot.insert(entity.clone(), i).is_some() {
                return Err(IndexError::DuplicateEntity);
            }
        }
        Ok(Self { entries, slot })
    }

    /// Indexed under its entity if the entity decodes as `E`, else skipped.
    fn classify(line: &[u8]) -> Class<E> {
        match peek_entity_bytes::<E>(line) {
            Ok(entity) => Class::Indexed(entity),
            Err(_) => Class::Skipped,
        }
    }

    fn apply(&mut self, at: StreamPosition, entity: E) {
        match self.slot.get(&entity) {
            Some(&slot) => self.entries[slot].1.push(at),
            None => {
                self.slot.insert(entity.clone(), self.entries.len());
                self.entries.push((entity, vec![at]));
            }
        }
    }

    fn check_entries(&self, end: StreamPosition) -> Result<HashSet<StreamPosition>, &'static str> {
        let mut indexed = HashSet::new();
        for (_, positions) in &self.entries {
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
        Ok(indexed)
    }

    fn rechecked(at: StreamPosition) -> Staleness {
        Staleness::EntityTypeChanged { at }
    }
}

/// Decode `line`, which the index lists under `entity`. `Ok(None)` if the
/// line belongs to another entity: it decodes to a different one, or does
/// not decode and its entity peeks as a different one or not as `E` at all.
/// A line whose entity still matches but that does not decode is an inner
/// [`ReadError::Deserialization`].
fn decode_indexed<E, V, S, Q>(line: &[u8], entity: &Q) -> Result<Option<Fact<E, V, S>>, ReadError>
where
    E: DeserializeOwned + Borrow<Q>,
    Q: Eq + ?Sized,
    V: DeserializeOwned,
    S: DeserializeOwned,
{
    match Fact::<E, V, S>::decode_bytes(line) {
        Ok(fact) if fact.entity().borrow() == entity => Ok(Some(fact)),
        Ok(_) => Ok(None),
        Err(e) => match peek_entity_bytes::<E>(line) {
            Ok(found) if found.borrow() == entity => Err(ReadError::Deserialization(e)),
            _ => Ok(None),
        },
    }
}

/// The positions of each entity's lines in a fact stream.
///
/// Entities are kept in the order they first appear in the stream, and each
/// entity's positions in ascending (log) order. See the [module
/// documentation](crate::index) for what is indexed and how staleness is
/// detected.
///
/// Two indexes are equal when they have the same entities, positions,
/// skipped lines, count, end and anchor.
#[derive(Clone)]
pub struct EntityIndex<E>(pub(super) Sidecar<Eavt<E>>);

impl<E: PartialEq> PartialEq for EntityIndex<E> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<E: Eq> Eq for EntityIndex<E> {}

/// The same output as the derived `Debug` of the index before it was split
/// into a generic sidecar and its entries.
impl<E: std::fmt::Debug> std::fmt::Debug for EntityIndex<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let index = &self.0;
        f.debug_struct("EntityIndex")
            .field("entries", &index.entries.entries)
            .field("slot", &index.entries.slot)
            .field("end", &index.end)
            .field("anchor", &index.anchor)
            .field("indexed", &index.indexed)
            .field("skipped", &index.skipped)
            .field("skipped_verified", &index.skipped_verified)
            .finish()
    }
}

impl<E> EntityIndex<E>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
{
    #[cfg(test)]
    pub(super) fn empty() -> Self {
        Self(Sidecar::empty())
    }

    /// Index the whole stream at `stream`. A missing stream is indexed as
    /// empty.
    pub fn build(stream: impl AsRef<Path>) -> Result<Self, IndexError> {
        Sidecar::build(stream.as_ref()).map(Self)
    }

    /// The sidecar path for `stream`: its path with `.entities` appended,
    /// so `facts.stream` has the sidecar `facts.stream.entities` in the
    /// same directory.
    pub fn sidecar_path(stream: impl AsRef<Path>) -> PathBuf {
        Sidecar::<Eavt<E>>::sidecar_path(stream.as_ref())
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
        Sidecar::load(sidecar.as_ref()).map(Self)
    }

    /// Save the index to `sidecar`, replacing it atomically.
    ///
    /// The sidecar is one JSON object (format version 1). It is written to
    /// `<sidecar>.tmp.<process id>.<sequence>`, flushed to disk, and renamed
    /// over `sidecar`, so a reader sees either the old sidecar or the new
    /// one, and a crash leaves at worst a stray temporary file, which is
    /// ignored. The temporary file is created exclusively, and a name that
    /// is already taken (such as a stray from a crashed process whose id was
    /// reused) is skipped for the next sequence number, so saves from
    /// several threads or processes never share a temporary file and an
    /// existing file is never truncated or removed. No lock is taken, and
    /// the last rename wins. The directory is not flushed. On Unix, an
    /// existing sidecar's permission bits are kept.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if writing fails; `sidecar` is then unchanged.
    pub fn save(&self, sidecar: impl AsRef<Path>) -> Result<(), IndexError> {
        self.0.save(sidecar.as_ref())
    }

    /// Open the index for `stream` from its sidecar
    /// ([`sidecar_path`](Self::sidecar_path)), bringing it up to date.
    ///
    /// If the sidecar loads, it is [updated](Self::update) and the result
    /// is [`Opened::Updated`]. If it is missing or cannot be loaded, the
    /// index is [built](Self::build) and the result is [`Opened::Built`]
    /// with the reason. The sidecar is saved when the index changed: after
    /// a build, or an update that [changed](Update::changed) it. Either
    /// variant reports what happened to the sidecar as a
    /// [`Saved`](super::Saved).
    ///
    /// A missing stream is treated as empty, and then no sidecar is
    /// written, on either path ([`Saved::Skipped`](super::Saved::Skipped)):
    /// the empty index is returned, and an existing sidecar is left as it
    /// is. So a stream whose directory does not exist is not an error.
    ///
    /// A failed save does not fail the call: the index is current, so it
    /// is returned with [`Saved::Failed`](super::Saved::Failed), and the
    /// sidecar is unchanged.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read.
    pub fn open_or_build(stream: impl AsRef<Path>) -> Result<(Self, Opened), IndexError> {
        let (index, opened) = Sidecar::open_or_build(stream.as_ref())?;
        Ok((Self(index), opened))
    }

    /// The sidecar's bytes, as [`save`](Self::save) writes them.
    #[cfg(test)]
    pub(super) fn sidecar_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        self.0.sidecar_bytes()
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
    /// If the stream changes between the check and the scan so that
    /// [`end`](Self::end) is no longer the start of a line, the index is
    /// rebuilt once, with [`Staleness::Truncated`] if the stream is now
    /// shorter than `end` and [`Staleness::Replaced`] otherwise.
    ///
    /// The update only checks the anchor window, not every line; a line
    /// rewritten in place further back is found by [`read`](Self::read)
    /// ([`Staleness::Moved`]).
    ///
    /// On error, the index is left as it was before the call: lines are
    /// collected first and added only once the scan has finished, and a
    /// rebuild works on a fresh index that replaces this one only on
    /// success.
    pub fn update(&mut self, stream: impl AsRef<Path>) -> Result<Update, IndexError> {
        self.0.update(stream.as_ref())
    }

    /// The positions of `entity`'s lines, in ascending order. Empty for an
    /// entity that is not in the index.
    pub fn positions<Q>(&self, entity: &Q) -> &[StreamPosition]
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.0.entries.positions(entity)
    }

    /// The indexed entities, in the order they first appear in the stream.
    pub fn entities(&self) -> impl ExactSizeIterator<Item = &E> {
        self.0.entries.entries.iter().map(|(entity, _)| entity)
    }

    /// Read `entity`'s facts from `stream`, in log order.
    ///
    /// The stream is opened once, checked to still match the index (see
    /// [Staleness](crate::index#staleness)), and read at the entity's
    /// positions. Facts appended after [`end`](Self::end) are not
    /// included; call [`update`](Self::update) first to include them. A
    /// line that does not decode as `Fact<E, V, S>` is an inner
    /// [`ReadError::Deserialization`]; read with
    /// [`OpenFact`]'s value type `Attr<V>` to tolerate
    /// attributes this reader does not know.
    ///
    /// Each line read is checked to still belong to `entity`: decoded, or,
    /// if it does not decode, by peeking its entity. Each position is also
    /// checked to still be the start of a line. This catches a line
    /// rewritten in place before the anchor window, which the staleness
    /// check misses. So the only inner error is
    /// [`ReadError::Deserialization`]; unlike
    /// [`read_facts_at`](crate::read_facts_at), a bad position is never an
    /// inner [`ReadError::InvalidPosition`].
    ///
    /// # Errors
    ///
    /// [`IndexError::Stale`] if the stream no longer matches the index
    /// ([`Staleness::Moved`] if a line read belongs to another entity or a
    /// position is no longer a line start), and [`IndexError::Io`] if it
    /// cannot be read.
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
        let Some(file) = self.0.open_checked(stream.as_ref())? else {
            // Not stale, so the index is empty too.
            return Ok(Vec::new());
        };
        let mut reader = BufReader::new(file);
        read_verified(&mut reader, self.positions(entity), |line| {
            decode_indexed(line, entity)
        })
    }

    /// Just past the last complete line indexed: where the next
    /// [`update`](Self::update) continues.
    pub fn end(&self) -> StreamPosition {
        self.0.end
    }

    /// The number of lines indexed under an entity.
    pub fn indexed(&self) -> u64 {
        self.0.indexed
    }

    /// The positions of lines that are neither blank nor indexable: their
    /// entity does not decode as `E`, or they are not a well-formed
    /// five-element line. Ascending.
    pub fn skipped(&self) -> &[StreamPosition] {
        &self.0.skipped
    }
}

/// An entity and everything it owns, transitively, as read by
/// [`read_subtree`].
///
/// New fields may be added in minor releases: read the fields directly, or
/// use `..` when destructuring.
#[derive(Debug, Clone)]
#[non_exhaustive]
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
/// [Staleness](crate::index#staleness)); facts after [`EntityIndex::end`]
/// are not read. Starting at `root`, each entity's facts are read at its
/// indexed positions and decoded as [`OpenFact`], so attributes this
/// reader does not know do not fail the read. The walk then continues to
/// the targets of the entity's live
/// [`RefKind::Component`](crate::RefKind::Component) edges that it has not
/// visited yet, so cycles terminate. Plain refs are not followed.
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
/// [`IndexError::Stale`] if the stream no longer matches the index
/// ([`Staleness::Moved`] if a line read belongs to another entity or a
/// position is no longer a line start, checked as in
/// [`EntityIndex::read`]), and [`IndexError::Io`] if it cannot be read.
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
    let file = index.0.open_checked(stream.as_ref())?;

    let mut entities = vec![root.clone()];
    let mut undecodable = Vec::new();
    let mut read: Vec<(StreamPosition, OpenFact<E, V, S>)> = Vec::new();
    // Each entity's facts are observed as a block, not in log order. That
    // gives the same index as a log-order fold: an edge is keyed by its
    // parent, and its liveness depends only on the parent's own facts,
    // which are observed in log order.
    let mut refs = RefIndex::<E, V>::new();
    // Not stale, so a missing stream means an empty index: nothing to read.
    if let Some(file) = file {
        let mut reader = BufReader::new(file);
        let mut visited: HashSet<E> = HashSet::from([root.clone()]);
        let mut next = 0;
        while let Some(entity) = entities.get(next).cloned() {
            next += 1;
            let positions = index.positions(&entity);
            let decoded =
                read_verified(&mut reader, positions, |line| decode_indexed(line, &entity))?;
            for (&at, fact) in positions.iter().zip(decoded) {
                match fact {
                    Ok(fact) => {
                        refs.observe_open(&fact);
                        read.push((at, fact));
                    }
                    Err(_) => undecodable.push(at),
                }
            }
            for target in refs.component_targets(&entity) {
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
    let _ = refs.take_changed_parents();
    Ok(Subtree {
        facts,
        refs,
        entities,
        undecodable,
    })
}
