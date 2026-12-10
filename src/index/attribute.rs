//! The attribute index (AEVT): attribute to the entities that have it,
//! their live values and the positions of their lines, for every
//! attribute.

use super::attr_line::{
    check_retagged, decode_line, restore_key, schema_changed, still_retagged, AttrLine,
    DecodeFields, Key, StoredKey, TypeFields, Undecoded,
};
use super::sidecar::{Class, IndexKind, Sidecar};
use super::{IndexError, Opened, Staleness, Update};
use crate::live::{Live, LiveSet, Stamp};
use crate::{Attr, Operation, SchemaVersion, StreamPosition};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value as JsonValue};
use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

/// One entity seen with an attribute: the entity, the values of the
/// attribute live on it now as a [`LiveSet`] fed every line with this
/// entity and tag (so in exactly the order a reader's `LiveSet` lists
/// them, and told apart by the same `Eq`), and the positions of those
/// lines. Stored as `[entity, next_seq, [[value, known, at, seq], ..],
/// [position, ..]]`: each live value as stored by [`StoredKey`], with the stamp of
/// the assert that made it live, and the set's assert counter.
///
/// The stamp of a live value's latest assert is not stored, as nothing the
/// index answers depends on it: a loaded set has it equal to the first, and
/// equality ignores it.
#[derive(Clone)]
pub(crate) struct HoldingEntry<E, V> {
    entity: E,
    live: LiveSet<Key<V>, ()>,
    positions: Vec<StreamPosition>,
}

impl<E: PartialEq, V: PartialEq> PartialEq for HoldingEntry<E, V> {
    fn eq(&self, other: &Self) -> bool {
        let (ours, theirs) = (self.live.as_slice(), other.live.as_slice());
        self.entity == other.entity
            && self.positions == other.positions
            && self.live.next_seq() == other.live.next_seq()
            && ours.len() == theirs.len()
            && ours
                .iter()
                .zip(theirs)
                .all(|(a, b)| a.value == b.value && a.first == b.first)
    }
}

impl<E: fmt::Debug, V: fmt::Debug> fmt::Debug for HoldingEntry<E, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let live: Vec<(&Attr<V>, Stamp)> = self
            .live
            .as_slice()
            .iter()
            .map(|live| (&live.value.attr, live.first))
            .collect();
        (&self.entity, live, &self.positions).fmt(f)
    }
}

/// The live values of a holding, serialized as `[[value, known, at, seq],
/// ..]`.
struct LiveOut<'a, V>(&'a LiveSet<Key<V>, ()>);

impl<V: Serialize> Serialize for LiveOut<'_, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.as_slice().iter().map(|live| {
            (
                StoredKey(&live.value),
                live.value.is_known(),
                live.first.at,
                live.first.seq,
            )
        }))
    }
}

impl<E: Serialize, V: Serialize> Serialize for HoldingEntry<E, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (
            &self.entity,
            self.live.next_seq(),
            LiveOut(&self.live),
            &self.positions,
        )
            .serialize(serializer)
    }
}

/// One attribute, by its serialized tag, with the entities seen with it in
/// the order they first appear. Stored as `[tag, [holding, ..]]`.
#[derive(Clone)]
pub(crate) struct AttrEntry<E, V> {
    tag: String,
    holdings: Vec<HoldingEntry<E, V>>,
    /// Entity to its slot in `holdings`.
    slot: HashMap<E, usize>,
}

impl<E: fmt::Debug, V: fmt::Debug> fmt::Debug for AttrEntry<E, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (&self.tag, &self.holdings).fmt(f)
    }
}

/// `slot` is derived from `holdings`, so it is not compared.
impl<E: PartialEq, V: PartialEq> PartialEq for AttrEntry<E, V> {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag && self.holdings == other.holdings
    }
}

impl<E: Serialize, V: Serialize> Serialize for AttrEntry<E, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (&self.tag, &self.holdings).serialize(serializer)
    }
}

/// The entries of an attribute index: each tag's entities (tags in
/// first-appearance order), the positions of every line read as an
/// attribute `V` does not know, and of every line read as a known value
/// under another tag than its own (an alias, a catch-all variant). Stored
/// as `{"attributes": [[tag, [holding, ..]], ..], "unknown": [position,
/// ..], "retagged": [position, ..]}`.
pub(crate) struct Aevt<E, V, S> {
    entries: Vec<AttrEntry<E, V>>,
    /// Tag to its slot in `entries`.
    slot: HashMap<String, usize>,
    /// Lines read as unknown attributes, ascending.
    pub(super) unknown: Vec<StreamPosition>,
    /// Lines read as known values under another tag than their own,
    /// ascending.
    pub(super) retagged: Vec<StreamPosition>,
    source: PhantomData<fn() -> S>,
}

impl<E, V, S> Default for Aevt<E, V, S> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            slot: HashMap::new(),
            unknown: Vec::new(),
            retagged: Vec::new(),
            source: PhantomData,
        }
    }
}

impl<E: Clone, V: Clone, S> Clone for Aevt<E, V, S> {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            slot: self.slot.clone(),
            unknown: self.unknown.clone(),
            retagged: self.retagged.clone(),
            source: PhantomData,
        }
    }
}

/// `slot` is derived from `entries`, so it is not compared.
impl<E: PartialEq, V: PartialEq, S> PartialEq for Aevt<E, V, S> {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
            && self.unknown == other.unknown
            && self.retagged == other.retagged
    }
}

impl<E: Eq, V: Eq, S> Eq for Aevt<E, V, S> {}

impl<E: Serialize, V: Serialize, S> Serialize for Aevt<E, V, S> {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        #[derive(Serialize)]
        struct Out<'a, T> {
            attributes: &'a T,
            unknown: &'a [StreamPosition],
            retagged: &'a [StreamPosition],
        }
        Out {
            attributes: &self.entries,
            unknown: &self.unknown,
            retagged: &self.retagged,
        }
        .serialize(serializer)
    }
}

/// One stored holding: entity, next seq, live values, positions.
type StoredHolding<E> = (
    E,
    u64,
    Vec<(Box<RawValue>, bool, DateTime<Utc>, u64)>,
    Vec<StreamPosition>,
);

/// The stored form of the entries.
#[derive(Deserialize)]
pub(crate) struct AevtStored<E> {
    attributes: Vec<(String, Vec<StoredHolding<E>>)>,
    unknown: Vec<StreamPosition>,
    retagged: Vec<StreamPosition>,
}

impl<E: Eq + Hash, V, S> Aevt<E, V, S> {
    /// The entities seen with `tag`; empty if none were.
    fn holdings(&self, tag: &str) -> &[HoldingEntry<E, V>] {
        self.slot
            .get(tag)
            .map_or(&[], |&slot| self.entries[slot].holdings.as_slice())
    }

    /// The entry of `entity` under `tag`, if it was seen with it.
    fn holding<Q>(&self, tag: &str, entity: &Q) -> Option<&HoldingEntry<E, V>>
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let entry = &self.entries[*self.slot.get(tag)?];
        entry.slot.get(entity).map(|&slot| &entry.holdings[slot])
    }
}

/// The attribute index's header fields.
#[derive(Serialize)]
pub(crate) struct AevtHeader {
    #[serde(flatten)]
    types: TypeFields,
    #[serde(flatten)]
    decode: DecodeFields,
}

/// Restore one stored holding of `tag`.
fn restore_holding<E, V>(
    tag: &str,
    stored: StoredHolding<E>,
) -> Result<HoldingEntry<E, V>, IndexError>
where
    V: Serialize + DeserializeOwned + Eq,
{
    let (entity, next_seq, live, positions) = stored;
    let mut values: Vec<Live<Key<V>, ()>> = Vec::with_capacity(live.len());
    let mut raws: Vec<String> = Vec::with_capacity(live.len());
    for (raw, known, at, seq) in live {
        let first_position = || {
            positions
                .first()
                .copied()
                .ok_or(IndexError::Inconsistent("empty positions list"))
        };
        let text = raw.get().to_owned();
        let Some(key) = restore_key::<V>(raw, known, tag)? else {
            return Err(schema_changed(first_position()?));
        };
        if let Some(i) = values.iter().position(|live| live.value == key) {
            // One value written twice, or two values the value type now
            // reads as one.
            return Err(if raws[i] == text {
                IndexError::Inconsistent("live value listed twice")
            } else {
                schema_changed(first_position()?)
            });
        }
        let stamp = Stamp { at, seq };
        values.push(Live {
            value: key,
            first: stamp,
            last: stamp,
            source: (),
        });
        raws.push(text);
    }
    let live = LiveSet::from_parts(values, next_seq).map_err(IndexError::Inconsistent)?;
    Ok(HoldingEntry {
        entity,
        live,
        positions,
    })
}

impl<E, V, S> IndexKind for Aevt<E, V, S>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
    V: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion,
    S: DeserializeOwned,
{
    const FORMAT: &'static str = "stainless-facts/attribute-index";
    const VERSION: u64 = 1;

    const SUFFIX: &'static str = ".aevt";

    type Header = AevtHeader;
    type Stored = AevtStored<E>;
    type Line = AttrLine<E, V>;

    fn emptied(&self) -> Self {
        Self::default()
    }

    fn header(&self) -> AevtHeader {
        AevtHeader {
            types: TypeFields::current::<E, V, S>(),
            decode: DecodeFields::current(),
        }
    }

    /// The entity type as for the entity index
    /// ([`IndexError::EntityTypeMismatch`]), then the value and provenance
    /// types, the schema version, the decode version and the probe
    /// ([`IndexError::HeaderMismatch`]).
    fn check_header(&self, header: &Map<String, JsonValue>) -> Result<(), IndexError> {
        TypeFields::check::<E, V, S>(header)?;
        DecodeFields::check(header)
    }

    fn restored(&self, stored: AevtStored<E>) -> Result<Self, IndexError> {
        let mut index = Self::default();
        for (tag, holdings) in stored.attributes {
            if index
                .slot
                .insert(tag.clone(), index.entries.len())
                .is_some()
            {
                return Err(IndexError::Inconsistent("tag listed twice"));
            }
            let mut entry = AttrEntry {
                tag,
                holdings: Vec::with_capacity(holdings.len()),
                slot: HashMap::with_capacity(holdings.len()),
            };
            for stored in holdings {
                let holding = restore_holding(&entry.tag, stored)?;
                if entry
                    .slot
                    .insert(holding.entity.clone(), entry.holdings.len())
                    .is_some()
                {
                    return Err(IndexError::DuplicateEntity);
                }
                entry.holdings.push(holding);
            }
            index.entries.push(entry);
        }
        index.unknown = stored.unknown;
        index.retagged = stored.retagged;
        Ok(index)
    }

    /// Every line is decoded as an [`OpenFact<E, V, S>`](crate::OpenFact)
    /// reader decodes it: a line the reader rejects is skipped, any other
    /// is indexed. Nothing is irrelevant. A known value with no serialized
    /// tag (a bug in `V`'s `Serialize`) cannot be placed, so it fails the
    /// scan.
    fn classify(&self, line: &[u8]) -> Class<AttrLine<E, V>> {
        match decode_line::<E, V, S>(line) {
            Err(Undecoded::Rejected) => Class::Skipped,
            Err(Undecoded::NoTag(reason)) => Class::Unindexable(reason),
            Ok(line) => Class::Indexed(line),
        }
    }

    fn apply(&mut self, at: StreamPosition, line: AttrLine<E, V>) {
        let AttrLine {
            entity,
            tag,
            key,
            at: timestamp,
            op,
            retagged,
        } = line;
        if !key.is_known() {
            self.unknown.push(at);
        }
        if retagged {
            self.retagged.push(at);
        }
        let slot = match self.slot.get(&tag) {
            Some(&slot) => slot,
            None => {
                let slot = self.entries.len();
                self.slot.insert(tag.clone(), slot);
                self.entries.push(AttrEntry {
                    tag,
                    holdings: Vec::new(),
                    slot: HashMap::new(),
                });
                slot
            }
        };
        let entry = &mut self.entries[slot];
        let slot = match entry.slot.get(&entity) {
            Some(&slot) => slot,
            None => {
                let slot = entry.holdings.len();
                entry.slot.insert(entity.clone(), slot);
                entry.holdings.push(HoldingEntry {
                    entity,
                    live: LiveSet::new(),
                    positions: Vec::new(),
                });
                slot
            }
        };
        let holding = &mut entry.holdings[slot];
        holding.positions.push(at);
        match op {
            Operation::Assert => {
                holding.live.assert(key, timestamp, ());
            }
            Operation::Retract => {
                holding.live.retract(&key);
            }
        }
    }

    fn check_entries(&self, end: StreamPosition) -> Result<HashSet<StreamPosition>, &'static str> {
        if !self.unknown.windows(2).all(|w| w[0] < w[1]) {
            return Err("unknown positions not strictly ascending");
        }
        let unknown: HashSet<StreamPosition> = self.unknown.iter().copied().collect();
        let mut indexed = HashSet::new();
        for entry in &self.entries {
            if entry.holdings.is_empty() {
                return Err("empty entity list");
            }
            for holding in &entry.holdings {
                let positions = &holding.positions;
                let last = positions.last().ok_or("empty positions list")?;
                if holding.live.next_seq() > positions.len() as u64 {
                    // Each assert takes a seq and has a line of its own.
                    return Err("more asserts than positions");
                }
                if !positions.windows(2).all(|w| w[0] < w[1]) {
                    return Err("positions not strictly ascending");
                }
                if *last >= end {
                    return Err("position at or past end");
                }
                for &position in positions {
                    // A line has one tag and one entity.
                    if !indexed.insert(position) {
                        return Err("position under two entries");
                    }
                }
                if holding.live.iter().any(|live| !live.value.is_known())
                    && !positions.iter().any(|p| unknown.contains(p))
                {
                    return Err("unknown live value without an unknown position");
                }
            }
        }
        if !unknown.is_subset(&indexed) {
            return Err("unknown position is not indexed");
        }
        check_retagged(&self.retagged, &unknown, end)?;
        if !self.retagged.iter().all(|p| indexed.contains(p)) {
            return Err("retagged position is not indexed");
        }
        Ok(indexed)
    }

    /// As for the value index: [`Staleness::SchemaChanged`].
    fn rechecked(at: StreamPosition) -> Staleness {
        Staleness::SchemaChanged { at }
    }

    fn unknown_positions(&self) -> &[StreamPosition] {
        &self.unknown
    }

    fn still_unknown(&self, line: &[u8]) -> bool {
        decode_line::<E, V, S>(line).is_ok_and(|line| !line.key.is_known())
    }

    fn retagged_positions(&self) -> &[StreamPosition] {
        &self.retagged
    }

    fn still_retagged(&self, line: &[u8]) -> bool {
        still_retagged::<E, V, S>(line)
    }
}

/// One entity seen with an attribute, as listed by
/// [`AttributeIndex::entities_with`] and [`AttributeIndex::history`].
///
/// New fields may be added in minor releases: read the fields directly, or
/// use `..` when destructuring. `Holding` is `Copy` and stays `Copy`: any
/// field added later will be `Copy` too.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Holding<'a, E> {
    /// The entity.
    pub entity: &'a E,
    /// Whether the entity has the attribute now: at least one of its
    /// values is live on it. The values are
    /// [`live_values`](AttributeIndex::live_values).
    pub live: bool,
    /// The positions of every line with this entity and tag, whatever the
    /// value, ascending.
    pub positions: &'a [StreamPosition],
}

impl<E> Clone for Holding<'_, E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E> Copy for Holding<'_, E> {}

impl<'a, E> Holding<'a, E> {
    fn of<V>(entry: &'a HoldingEntry<E, V>) -> Self {
        Self {
            entity: &entry.entity,
            live: !entry.live.is_empty(),
            positions: &entry.positions,
        }
    }
}

/// The entities that have each attribute of a fact stream, with the values
/// live on them: Datomic's AEVT index, for every attribute.
///
/// For every line the index records the attribute's tag, the entity, the
/// positions of its lines, and which of its values are live on the entity
/// now. Unlike the [`ValueIndex`](crate::ValueIndex), it needs no list of
/// attributes: every attribute is indexed, but a value is kept only while
/// it is live, so the sidecar grows with the current state and the number
/// of lines, not with every value ever written. An entity has the
/// attribute now iff at least one value is live
/// ([`entities_with`](Self::entities_with), [`has`](Self::has)). Entities
/// that no longer have it are kept, so [`history`](Self::history) gives
/// every entity ever seen with it; one with only Retract lines is recorded
/// too, as the other indexes do.
///
/// Tags are kept in the order they first appear in the stream, and each
/// tag's entities in the order they first appear.
///
/// # Agreeing with the reader
///
/// The index answers as a reader of the stream does: decode every line as
/// an [`OpenFact<E, V, S>`](crate::OpenFact), keep the lines it accepts,
/// and feed each (entity, serialized tag) its lines in a
/// [`LiveSet`](crate::LiveSet). [`live_values`](Self::live_values) gives
/// exactly that set's values, in exactly its order
/// ([`LiveSet::iter`](crate::LiveSet::iter): by the timestamp of the
/// assert that made each live, then log order), because the index keeps a
/// `LiveSet` of its own, fed the same lines and comparing values with the
/// same [`Attr<V>`] `Eq`. Lines are decoded, and values stored and
/// restored, as for the
/// [`ValueIndex`](crate::ValueIndex#agreeing-with-the-reader) (a live value
/// as the attribute text of the assert that made it live); so `V` must be
/// `Eq + Hash`, attributes your value type does not know are indexed too,
/// and a value written under a serde alias is the value its serialized
/// name has. A line the reader rejects is [skipped](Self::skipped). A line
/// whose value `V` knows but that has no serialized tag (a bug in `V`'s
/// `Serialize`, such as an untagged variant) cannot be placed under a tag,
/// so [`build`](Self::build) and [`update`](Self::update) fail with
/// [`IndexError::UnindexableLine`] rather than skip it.
///
/// # Staleness and schema changes
///
/// As for the [`ValueIndex`](crate::ValueIndex#staleness-and-schema-changes):
/// the sidecar records the entity, value and provenance types,
/// [`SchemaVersion::SCHEMA_VERSION`](crate::SchemaVersion::SCHEMA_VERSION),
/// the decode version and the probe, and a sidecar for others is rebuilt;
/// loading decodes the stored live values' line text with `V` again, and
/// fails with [`Staleness::SchemaChanged`] if one now decodes differently;
/// and the first
/// [`update`](Self::update) after a [`load`](Self::load) re-checks the
/// skipped lines and the lines read as unknown attributes, and rebuilds
/// with [`Staleness::SchemaChanged`] if one is now read differently. So
/// adding a variant, or a field with a default, needs no version bump; the
/// changes that do are the value index's.
///
/// Two indexes are equal when they have the same entries, unknown lines,
/// skipped lines, count, end and anchor.
///
/// # Example
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use stainless_facts::{Attr, AttributeIndex, Fact, FactStreamWriter, Operation, SchemaVersion};
///
/// #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
/// #[serde(tag = "t", content = "v")]
/// enum Track {
///     Title(String),
///     Tag(String),
///     Purchased(bool),
/// }
///
/// impl SchemaVersion for Track {}
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("facts.stream");
/// let at = |day: u32| format!("2024-01-{day:02}T00:00:00Z").parse().unwrap();
/// let fact = |e: u64, v, day, op| Fact::new(e, v, at(day), "me".to_owned(), op);
/// FactStreamWriter::open(&path)?.write_batch(&[
///     fact(1, Track::Title("Song".into()), 1, Operation::Assert),
///     fact(1, Track::Tag("live".into()), 2, Operation::Assert),
///     // Backdated: first in a reader's live set, so first here too.
///     fact(1, Track::Tag("rare".into()), 1, Operation::Assert),
///     fact(2, Track::Tag("live".into()), 1, Operation::Assert),
///     fact(2, Track::Tag("live".into()), 2, Operation::Retract),
///     fact(3, Track::Purchased(true), 1, Operation::Assert),
/// ])?;
///
/// // Load the sidecar and bring it up to date, or build it.
/// let (index, _) = AttributeIndex::<u64, Track, String>::open_or_build(&path)?;
///
/// // Which tracks have a tag now, and which ever had one.
/// let now: Vec<u64> = index.entities_with("Tag").map(|h| *h.entity).collect();
/// assert_eq!(now, [1]);
/// assert_eq!(index.history("Tag").count(), 2);
///
/// // The live values, as the reader decodes them, in the reader's order.
/// let tags: Vec<&Attr<Track>> = index.live_values("Tag", &1).collect();
/// assert_eq!(
///     tags,
///     [&Attr::Known(Track::Tag("rare".into())), &Attr::Known(Track::Tag("live".into()))]
/// );
/// assert!(!index.has("Tag", &2));
///
/// // Every attribute is indexed, and the attributes of one entity are cheap.
/// assert_eq!(index.tags().collect::<Vec<_>>(), ["Title", "Tag", "Purchased"]);
/// assert_eq!(index.attributes_of(&1).collect::<Vec<_>>(), ["Title", "Tag"]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct AttributeIndex<E, V, S>(pub(super) Sidecar<Aevt<E, V, S>>);

impl<E: Clone, V: Clone, S> Clone for AttributeIndex<E, V, S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<E: PartialEq, V: PartialEq, S> PartialEq for AttributeIndex<E, V, S> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<E: Eq, V: Eq, S> Eq for AttributeIndex<E, V, S> {}

impl<E: fmt::Debug, V: fmt::Debug, S> fmt::Debug for AttributeIndex<E, V, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let index = &self.0;
        f.debug_struct("AttributeIndex")
            .field("entries", &index.entries.entries)
            .field("unknown", &index.entries.unknown)
            .field("retagged", &index.entries.retagged)
            .field("end", &index.end)
            .field("anchor", &index.anchor)
            .field("indexed", &index.indexed)
            .field("skipped", &index.skipped)
            .field("skipped_verified", &index.skipped_verified)
            .finish()
    }
}

impl<E, V, S> AttributeIndex<E, V, S>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
    V: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion,
    S: DeserializeOwned,
{
    /// Index every attribute in the whole stream at `stream`. A missing
    /// stream is indexed as empty.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read, and
    /// [`IndexError::UnindexableLine`] for a line whose value `V` knows
    /// but has no serialized tag (see
    /// [Agreeing with the reader](Self#agreeing-with-the-reader)).
    pub fn build(stream: impl AsRef<Path>) -> Result<Self, IndexError> {
        Sidecar::build(stream.as_ref(), Aevt::default()).map(Self)
    }

    /// The sidecar path for `stream`: its path with `.aevt` appended, so
    /// `facts.stream` has the sidecar `facts.stream.aevt` in the same
    /// directory.
    pub fn sidecar_path(stream: impl AsRef<Path>) -> PathBuf {
        Sidecar::<Aevt<E, V, S>>::sidecar_path(stream.as_ref())
    }

    /// Load an index saved with [`save`](Self::save).
    ///
    /// The stream is not checked here; the next [`update`](Self::update)
    /// checks it, and also re-checks the skipped lines and the lines read
    /// as unknown attributes (see [`Staleness::SchemaChanged`]).
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the file cannot be read (`NotFound` if it does
    /// not exist), [`IndexError::Json`] if it is not valid JSON (for
    /// example torn) or its fields don't decode,
    /// [`IndexError::NotAnIndex`] (also if a header field is missing),
    /// [`IndexError::UnsupportedVersion`],
    /// [`IndexError::EntityTypeMismatch`] if it was saved for another
    /// entity type, [`IndexError::HeaderMismatch`] if it was saved for
    /// another value or provenance type (`value_type`, `source_type`),
    /// schema version (`schema_version`) or by a build that decodes
    /// differently (`decode_version` or `probe`), [`IndexError::Stale`]
    /// with [`Staleness::SchemaChanged`] if a stored live value no longer
    /// decodes as `V` under its tag, or two of one entity now decode to
    /// one, [`IndexError::DuplicateEntity`] if it lists an entity twice
    /// under one tag, and [`IndexError::Inconsistent`] if the fields
    /// contradict each other: each tag must be listed once and with an
    /// entity, each unknown live value must be an attribute with that tag,
    /// each live value listed once for its entity, in first-assert order,
    /// with distinct seqs below the next seq, each entity's positions must
    /// be non-empty, at least as many as its asserts (the next seq),
    /// strictly ascending and before `end`, no position may be under two
    /// entries (a line has one tag and one entity), the unknown positions
    /// must be strictly ascending and indexed, an entity with an unknown
    /// live value must have an unknown position, `indexed` must equal the
    /// number of positions, the skipped positions must be strictly
    /// ascending, before `end` and not indexed, and the anchor must cover
    /// `min(end, 4096)` bytes.
    pub fn load(sidecar: impl AsRef<Path>) -> Result<Self, IndexError> {
        Sidecar::load(sidecar.as_ref(), &Aevt::default()).map(Self)
    }

    /// Save the index to `sidecar`, replacing it atomically, as
    /// [`EntityIndex::save`](crate::EntityIndex::save) does.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if writing fails; `sidecar` is then unchanged.
    pub fn save(&self, sidecar: impl AsRef<Path>) -> Result<(), IndexError> {
        self.0.save(sidecar.as_ref())
    }

    /// Open the index for `stream` from its sidecar
    /// ([`sidecar_path`](Self::sidecar_path)), bringing it up to date, as
    /// [`EntityIndex::open_or_build`](crate::EntityIndex::open_or_build)
    /// does: load and [update](Self::update), or [build](Self::build) if
    /// the sidecar is missing or cannot be loaded (also when it was saved
    /// for other types, another schema version or by a build that decodes
    /// differently, or when a stored value no longer decodes), then save if
    /// the index changed and the stream exists.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read, and
    /// [`IndexError::UnindexableLine`] as for [`build`](Self::build).
    pub fn open_or_build(stream: impl AsRef<Path>) -> Result<(Self, Opened), IndexError> {
        let (index, opened) = Sidecar::open_or_build(stream.as_ref(), Aevt::default())?;
        Ok((Self(index), opened))
    }

    /// The sidecar's bytes, as [`save`](Self::save) writes them.
    #[cfg(test)]
    pub(super) fn sidecar_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        self.0.sidecar_bytes()
    }

    /// Bring the index up to date with `stream`, in memory, as
    /// [`EntityIndex::update`](crate::EntityIndex::update) does: add the
    /// complete lines appended since [`end`](Self::end), or rebuild from the
    /// start if the index is stale. The first update after a
    /// [`load`](Self::load) also re-checks the skipped and unknown lines
    /// ([`Staleness::SchemaChanged`]). On error, the index is left as it
    /// was.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read, and
    /// [`IndexError::UnindexableLine`] as for [`build`](Self::build).
    pub fn update(&mut self, stream: impl AsRef<Path>) -> Result<Update, IndexError> {
        self.0.update(stream.as_ref())
    }

    /// The distinct (serialized) tags of the attributes in the stream, in
    /// the order they first appear. A tag stays listed when no entity has
    /// the attribute any more.
    pub fn tags(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0
            .entries
            .entries
            .iter()
            .map(|entry| entry.tag.as_str())
    }

    /// The entities that have the attribute `tag` now: those with at least
    /// one live value of it, in the order they first appear. Empty for a
    /// tag that never appeared; as every attribute is indexed, that is a
    /// real answer.
    pub fn entities_with(&self, tag: &str) -> impl Iterator<Item = Holding<'_, E>> + '_ {
        self.history(tag).filter(|holding| holding.live)
    }

    /// Every entity seen with the attribute `tag`, whether it has it now or
    /// not, in the order they first appear.
    pub fn history(&self, tag: &str) -> impl ExactSizeIterator<Item = Holding<'_, E>> + '_ {
        self.0.entries.holdings(tag).iter().map(Holding::of)
    }

    /// The values of the attribute `tag` live on `entity`, as a reader
    /// decodes them, in the order of [`LiveSet::iter`](crate::LiveSet::iter)
    /// for a reader's fold of the same lines: by the stamp (timestamp, then
    /// log order) of the assert that made each live. Empty if the entity
    /// does not have the attribute.
    pub fn live_values<Q>(
        &self,
        tag: &str,
        entity: &Q,
    ) -> impl ExactSizeIterator<Item = &Attr<V>> + '_
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.0
            .entries
            .holding(tag, entity)
            .map_or(&[][..], |holding| holding.live.as_slice())
            .iter()
            .map(|live| &live.value.attr)
    }

    /// Whether `entity` has the attribute `tag` now: at least one of its
    /// values is live on it.
    pub fn has<Q>(&self, tag: &str, entity: &Q) -> bool
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.0
            .entries
            .holding(tag, entity)
            .is_some_and(|holding| !holding.live.is_empty())
    }

    /// The tags of the attributes `entity` has now, in the order the tags
    /// first appear in the stream. One lookup per distinct tag, from
    /// memory: no line is read.
    pub fn attributes_of<'a, Q>(&'a self, entity: &'a Q) -> impl Iterator<Item = &'a str> + 'a
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.0.entries.entries.iter().filter_map(move |entry| {
            let slot = *entry.slot.get(entity)?;
            (!entry.holdings[slot].live.is_empty()).then_some(entry.tag.as_str())
        })
    }

    /// Just past the last complete line indexed: where the next
    /// [`update`](Self::update) continues.
    pub fn end(&self) -> StreamPosition {
        self.0.end
    }

    /// The number of lines indexed: every line that is neither blank nor
    /// [skipped](Self::skipped).
    pub fn indexed(&self) -> u64 {
        self.0.indexed
    }

    /// The positions of the lines an [`OpenFact<E, V, S>`](crate::OpenFact)
    /// reader rejects (a line that is not JSON, not a five-element line, or
    /// whose entity, attribute, timestamp, provenance or operation does not
    /// decode). Ascending.
    pub fn skipped(&self) -> &[StreamPosition] {
        &self.0.skipped
    }
}
