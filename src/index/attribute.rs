//! The attribute index (AEVT): attribute to the entities that have it,
//! their live values and the positions of their lines, for every
//! attribute.

use super::blind::{decode_line, BlindLine, CanonFields};
use super::canon;
use super::sidecar::{check_entity_type, Class, IndexKind, Sidecar};
use super::{IndexError, Opened, Staleness, Update};
use crate::{Operation, StreamPosition};
use serde::de::DeserializeOwned;
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value as JsonValue};
use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::path::{Path, PathBuf};

/// One entity seen with an attribute: the entity, the values of the
/// attribute live on it now (ADR-001: each value's last line with this
/// entity is an Assert), as canonical JSON in the log order of the Assert
/// that made each live, and the positions of every line with this entity
/// and tag. Stored as `[entity, [value, ..], [position, ..]]`, each value
/// as the canonical JSON itself.
///
/// The live values are kept as plain strings in memory and written as raw
/// JSON only when the sidecar is saved, so applying a line does not
/// validate JSON.
#[derive(Clone, PartialEq)]
pub(crate) struct HoldingEntry<E> {
    entity: E,
    live: Vec<Box<str>>,
    positions: Vec<StreamPosition>,
}

impl<E: fmt::Debug> fmt::Debug for HoldingEntry<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let live: Vec<&str> = self.live.iter().map(|key| &**key).collect();
        (&self.entity, live, &self.positions).fmt(f)
    }
}

/// Canonical JSON values, serialized as raw JSON.
struct RawKeys<'a>(&'a [Box<str>]);

impl Serialize for RawKeys<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error as _, SerializeSeq as _};
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for key in self.0 {
            let raw = serde_json::from_str::<&RawValue>(key)
                .map_err(|_| S::Error::custom("a live value is not JSON"))?;
            seq.serialize_element(raw)?;
        }
        seq.end()
    }
}

impl<E: Serialize> Serialize for HoldingEntry<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (&self.entity, RawKeys(&self.live), &self.positions).serialize(serializer)
    }
}

impl<E> HoldingEntry<E> {
    /// Apply one line's operation on the value with canonical JSON `key`:
    /// an Assert makes it live (no change if it already is), a Retract
    /// makes it not live (no change if it was not).
    fn apply(&mut self, key: String, op: Operation) {
        let found = self.live.iter().position(|live| **live == *key);
        match (op, found) {
            (Operation::Assert, None) => self.live.push(key.into_boxed_str()),
            (Operation::Retract, Some(i)) => {
                self.live.remove(i);
            }
            (Operation::Assert, Some(_)) | (Operation::Retract, None) => {}
        }
    }
}

/// One attribute, by its tag, with the entities seen with it in the order
/// they first appear. Stored as `[tag, [holding, ..]]`.
#[derive(Clone)]
pub(crate) struct AttrEntry<E> {
    tag: String,
    holdings: Vec<HoldingEntry<E>>,
    /// Entity to its slot in `holdings`.
    slot: HashMap<E, usize>,
}

impl<E: fmt::Debug> fmt::Debug for AttrEntry<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (&self.tag, &self.holdings).fmt(f)
    }
}

/// `slot` is derived from `holdings`, so it is not compared.
impl<E: PartialEq> PartialEq for AttrEntry<E> {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag && self.holdings == other.holdings
    }
}

impl<E: Serialize> Serialize for AttrEntry<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (&self.tag, &self.holdings).serialize(serializer)
    }
}

/// The entries of an attribute index: each tag's entities, tags in
/// first-appearance order. Stored as
/// `[[tag, [[entity, [value, ..], [position, ..]], ..]], ..]`.
#[derive(Clone)]
pub(crate) struct Aevt<E> {
    entries: Vec<AttrEntry<E>>,
    /// Tag to its slot in `entries`.
    slot: HashMap<String, usize>,
}

impl<E> Default for Aevt<E> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            slot: HashMap::new(),
        }
    }
}

/// `slot` is derived from `entries`, so it is not compared.
impl<E: PartialEq> PartialEq for Aevt<E> {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl<E: Eq> Eq for Aevt<E> {}

impl<E: Serialize> Serialize for Aevt<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.entries.serialize(serializer)
    }
}

impl<E: Eq + Hash> Aevt<E> {
    /// The entities seen with `tag`; empty if none were.
    fn holdings(&self, tag: &str) -> &[HoldingEntry<E>] {
        self.slot
            .get(tag)
            .map_or(&[], |&slot| self.entries[slot].holdings.as_slice())
    }

    /// The entry of `entity` under `tag`, if it was seen with it.
    fn holding<Q>(&self, tag: &str, entity: &Q) -> Option<&HoldingEntry<E>>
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
    entity_type: &'static str,
    #[serde(flatten)]
    canon: CanonFields,
}

impl<E> IndexKind for Aevt<E>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
{
    const FORMAT: &'static str = "stainless-facts/attribute-index";
    const VERSION: u64 = 1;
    const SUFFIX: &'static str = ".aevt";

    type Header = AevtHeader;
    type Stored = Vec<(String, Vec<(E, Vec<Box<RawValue>>, Vec<StreamPosition>)>)>;
    type Line = BlindLine<E>;

    fn emptied(&self) -> Self {
        Self::default()
    }

    fn header(&self) -> AevtHeader {
        AevtHeader {
            entity_type: std::any::type_name::<E>(),
            canon: CanonFields::current(),
        }
    }

    /// The entity type as for the entity index
    /// ([`IndexError::EntityTypeMismatch`]), then the version of the
    /// canonical encoding and its probe ([`IndexError::HeaderMismatch`]).
    fn check_header(&self, header: &Map<String, JsonValue>) -> Result<(), IndexError> {
        check_entity_type::<E>(header)?;
        CanonFields::check(header)
    }

    fn restored(&self, stored: Self::Stored) -> Result<Self, IndexError> {
        let mut index = Self::default();
        for (tag, holdings) in stored {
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
            for (entity, live, positions) in holdings {
                let mut seen = HashSet::with_capacity(live.len());
                for key in &live {
                    if canon::canonical(key.get()).ok().as_deref() != Some(key.get()) {
                        return Err(IndexError::Inconsistent("live value is not canonical"));
                    }
                    if !seen.insert(key.get()) {
                        return Err(IndexError::Inconsistent("live value listed twice"));
                    }
                }
                if entry
                    .slot
                    .insert(entity.clone(), entry.holdings.len())
                    .is_some()
                {
                    return Err(IndexError::DuplicateEntity);
                }
                entry.holdings.push(HoldingEntry {
                    entity,
                    live: live.into_iter().map(Box::<str>::from).collect(),
                    positions,
                });
            }
            index.entries.push(entry);
        }
        Ok(index)
    }

    /// Every attribute is indexed, so every line is decoded: entity,
    /// attribute as raw text, timestamp and operation, not the provenance,
    /// and the attribute's `v` canonicalised, other keys of the attribute
    /// ignored. A line where any of that fails is skipped: an entity that
    /// does not decode as `E`, an attribute that is not an object with a
    /// string `t` nor a pair `[tag, v]`, `t` or `v` twice, a `v` without a
    /// canonical form, a bad timestamp or operation, or a line that is not
    /// a well-formed five-element line. Nothing is irrelevant.
    fn classify(&self, line: &[u8]) -> Class<BlindLine<E>> {
        decode_line(line).map_or(Class::Skipped, Class::Indexed)
    }

    fn apply(&mut self, at: StreamPosition, line: BlindLine<E>) {
        let BlindLine {
            entity,
            tag,
            key,
            op,
        } = line;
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
                    live: Vec::new(),
                    positions: Vec::new(),
                });
                slot
            }
        };
        let holding = &mut entry.holdings[slot];
        holding.positions.push(at);
        holding.apply(key, op);
    }

    fn check_entries(&self, end: StreamPosition) -> Result<HashSet<StreamPosition>, &'static str> {
        let mut indexed = HashSet::new();
        for entry in &self.entries {
            if entry.holdings.is_empty() {
                return Err("empty entity list");
            }
            for holding in &entry.holdings {
                let positions = &holding.positions;
                let last = positions.last().ok_or("empty positions list")?;
                if holding.live.len() > positions.len() {
                    // Each live value needs an Assert line of its own.
                    return Err("more live values than positions");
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
            }
        }
        Ok(indexed)
    }

    /// As for the value index: the entity type may have changed, or how
    /// this build reads a line, so the neutral
    /// [`Staleness::SchemaChanged`].
    fn rechecked(at: StreamPosition) -> Staleness {
        Staleness::SchemaChanged { at }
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
    /// values is live on it (the last line with this entity, tag and value
    /// is an Assert). The values are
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
    fn of(entry: &'a HoldingEntry<E>) -> Self {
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
/// of lines, not with every value ever written. Each value keeps its own
/// liveness (ADR-001): it is live on an entity iff its last line with that
/// entity is an Assert, so an Assert of a value already live changes
/// nothing and a Retract of a value that is not live changes nothing
/// (both lines are still recorded as positions). An entity has the
/// attribute now iff at least one value is live
/// ([`entities_with`](Self::entities_with), [`has`](Self::has)). Entities
/// that no longer have it are kept, so [`history`](Self::history) gives
/// every entity ever seen with it; one with only Retract lines is recorded
/// too, as the other indexes do.
///
/// Tags are kept in the order they first appear in the stream, each tag's
/// entities in the order they first appear, and each entity's live values
/// in the log order of the Assert that made each live (the first Assert
/// after its last Retract), so a value retracted and asserted again moves
/// to the end. That is the order of the lines, not of their timestamps: a
/// [`LiveSet`](crate::LiveSet) lists its values by the timestamp of their
/// first Assert, so a backdated Assert comes earlier there than here.
///
/// # Values without a value type
///
/// The index never decodes a value with your value type, so it needs none
/// (it has only the entity type `E`), and it indexes attributes your value
/// type does not know ([`Attr::Unknown`](crate::Attr)) as well as known
/// ones. A value is identified as in the
/// [`ValueIndex`](crate::ValueIndex#values-without-a-value-type), by a
/// canonical JSON encoding of the attribute's `v` computed from the line's
/// raw text, so integers wider than 64 bits stay exact, `1.0` and `1` are
/// one value, and keys of the attribute besides `t` and `v` are ignored.
/// For a known attribute this can differ from your value type's `Eq`, in
/// both directions, so the live values can be a subset or a superset of a
/// fold's; this is the conflation of ADR-004. The identity also includes
/// the literal tag: a variant your value type reads under several names
/// (serde's `alias`, or a `rename` that kept the old name as an alias) is
/// one attribute to a reader but one tag per name to the index, so an
/// Assert under `"ISRC"` and a Retract under `"Isrc"` leave the value live
/// under `"ISRC"` here while a fold has it retracted. An
/// [`OpenFact`](crate::OpenFact) reader also rejects a few lines the index
/// takes, as described there.
///
/// # Classifying lines
///
/// Every attribute is indexed, so every line is decoded: entity,
/// attribute, timestamp and operation (so a line an
/// [`OpenFact`](crate::OpenFact) reader would reject for them is not
/// indexed), but not the provenance. A line is recorded in
/// [`skipped`](Self::skipped) if that fails: its entity does not decode as
/// `E`, its attribute is neither an object with a string `t` nor a pair
/// `[tag, v]` (serde's sequence form, indexed like the object), the
/// attribute has `t` or `v` twice, its `v` has no canonical form (an object
/// with the same key twice, a number outside the range of `f64`, or nesting
/// deeper than 128), or it is not a well-formed five-element line.
///
/// # Staleness and changes
///
/// The stream is checked as for an [`EntityIndex`](crate::EntityIndex) (see
/// [Staleness](crate::index#staleness)). The sidecar also records the
/// version of the canonical encoding (`canon_version`) and, as a safety
/// net, the canonical encoding of a fixed set of sample values (`canon`); a
/// sidecar written by a build that encodes values differently is not
/// loaded ([`IndexError::HeaderMismatch`]), so
/// [`open_or_build`](Self::open_or_build) rebuilds. The first
/// [`update`](Self::update) after a [`load`](Self::load) also re-checks the
/// skipped lines: if one now classifies, what the index reads changed (the
/// entity type, or how this build reads a line) and the index is rebuilt
/// with [`Staleness::SchemaChanged`].
///
/// Two indexes are equal when they have the same entries, skipped lines,
/// count, end and anchor.
///
/// # Example
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use stainless_facts::{AttributeIndex, Fact, FactStreamWriter, Operation};
///
/// #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// #[serde(tag = "t", content = "v")]
/// enum Track {
///     Title(String),
///     Tag(String),
///     Purchased(bool),
/// }
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("facts.stream");
/// let fact = |e: u64, v, op| Fact::new(e, v, "2024-01-01T00:00:00Z".parse().unwrap(), "me".to_owned(), op);
/// FactStreamWriter::open(&path)?.write_batch(&[
///     fact(1, Track::Title("Song".into()), Operation::Assert),
///     fact(1, Track::Tag("live".into()), Operation::Assert),
///     fact(1, Track::Tag("rare".into()), Operation::Assert),
///     fact(2, Track::Tag("live".into()), Operation::Assert),
///     fact(2, Track::Tag("live".into()), Operation::Retract),
///     fact(3, Track::Purchased(true), Operation::Assert),
/// ])?;
///
/// // Load the sidecar and bring it up to date, or build it.
/// let (index, _) = AttributeIndex::<u64>::open_or_build(&path)?;
///
/// // Which tracks have a tag now, and which ever had one.
/// let now: Vec<u64> = index.entities_with("Tag").map(|h| *h.entity).collect();
/// assert_eq!(now, [1]);
/// assert_eq!(index.history("Tag").count(), 2);
///
/// // The live values, as canonical JSON.
/// assert_eq!(index.live_values("Tag", &1).collect::<Vec<_>>(), [r#""live""#, r#""rare""#]);
/// assert!(!index.has("Tag", &2));
///
/// // Every attribute is indexed, and the attributes of one entity are cheap.
/// assert_eq!(index.tags().collect::<Vec<_>>(), ["Title", "Tag", "Purchased"]);
/// assert_eq!(index.attributes_of(&1).collect::<Vec<_>>(), ["Title", "Tag"]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct AttributeIndex<E>(pub(super) Sidecar<Aevt<E>>);

impl<E: PartialEq> PartialEq for AttributeIndex<E> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<E: Eq> Eq for AttributeIndex<E> {}

impl<E: fmt::Debug> fmt::Debug for AttributeIndex<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let index = &self.0;
        f.debug_struct("AttributeIndex")
            .field("entries", &index.entries.entries)
            .field("end", &index.end)
            .field("anchor", &index.anchor)
            .field("indexed", &index.indexed)
            .field("skipped", &index.skipped)
            .field("skipped_verified", &index.skipped_verified)
            .finish()
    }
}

impl<E> AttributeIndex<E>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
{
    /// Index every attribute in the whole stream at `stream`. A missing
    /// stream is indexed as empty.
    pub fn build(stream: impl AsRef<Path>) -> Result<Self, IndexError> {
        Sidecar::build(stream.as_ref(), Aevt::default()).map(Self)
    }

    /// The sidecar path for `stream`: its path with `.aevt` appended, so
    /// `facts.stream` has the sidecar `facts.stream.aevt` in the same
    /// directory.
    pub fn sidecar_path(stream: impl AsRef<Path>) -> PathBuf {
        Sidecar::<Aevt<E>>::sidecar_path(stream.as_ref())
    }

    /// Load an index saved with [`save`](Self::save).
    ///
    /// The stream is not checked here; the next [`update`](Self::update)
    /// checks it. The first `update` after a load also re-checks the
    /// skipped lines, in case `E` or how this build reads a line changed so
    /// that they now classify (see [`Staleness::SchemaChanged`]).
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the file cannot be read (`NotFound` if it does
    /// not exist), [`IndexError::Json`] if it is not valid JSON (for
    /// example torn) or its fields don't decode,
    /// [`IndexError::NotAnIndex`] (also if a header field is missing),
    /// [`IndexError::UnsupportedVersion`],
    /// [`IndexError::EntityTypeMismatch`] if it was saved for another
    /// entity type, [`IndexError::HeaderMismatch`] if it was saved by a
    /// build that encodes values differently (`canon_version` or `canon`),
    /// [`IndexError::DuplicateEntity`] if it lists an entity twice under
    /// one tag, and [`IndexError::Inconsistent`] if the fields contradict
    /// each other: each tag must be listed once and with an entity, each
    /// live value must be canonical and listed once for its entity, each
    /// entity's positions must be non-empty, at least as many as its live
    /// values, strictly ascending and before `end`, no position may be
    /// under two entries (a line has one tag and one entity), `indexed`
    /// must equal the number of positions, the skipped positions must be
    /// strictly ascending, before `end` and not indexed, and the anchor
    /// must cover `min(end, 4096)` bytes.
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
    /// by a build that encodes values differently), then save if the index
    /// changed and the stream exists.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read.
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
    /// [`load`](Self::load) also re-checks the skipped lines
    /// ([`Staleness::SchemaChanged`]). On error, the index is left as it
    /// was.
    pub fn update(&mut self, stream: impl AsRef<Path>) -> Result<Update, IndexError> {
        self.0.update(stream.as_ref())
    }

    /// The distinct tags of the attributes in the stream, in the order they
    /// first appear. A tag stays listed when no entity has the attribute
    /// any more.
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

    /// The values of the attribute `tag` live on `entity`, as canonical
    /// JSON (see [Values without a value
    /// type](Self#values-without-a-value-type)), in the log order of the
    /// Assert that made each live (not by timestamp, unlike
    /// [`LiveSet::iter`](crate::LiveSet::iter)). Empty if the entity does
    /// not have the attribute.
    pub fn live_values<Q>(&self, tag: &str, entity: &Q) -> impl ExactSizeIterator<Item = &str>
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.0
            .entries
            .holding(tag, entity)
            .map_or(&[][..], |holding| holding.live.as_slice())
            .iter()
            .map(|key| &**key)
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

    /// The positions of lines that are neither blank nor indexed: a line
    /// whose entity does not decode as `E`, whose attribute is neither an
    /// object with a string `t` nor a pair `[tag, v]`, has `t` or `v` twice
    /// or a `v` without a canonical form, whose timestamp or operation
    /// does not decode, or that is not a well-formed five-element line.
    /// Ascending.
    pub fn skipped(&self) -> &[StreamPosition] {
        &self.0.skipped
    }
}
