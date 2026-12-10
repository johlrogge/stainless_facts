//! The value index (AVET): attribute and value to the entities holding it
//! and the positions of their lines, for opted-in attributes only.

use super::attr_line::{
    attr_tag, check_retagged, decode_line, payload_attr, restore_key, schema_changed,
    still_retagged, AttrLine, DecodeFields, Key, StoredKey, TypeFields, Undecoded,
};
use super::sidecar::{check_field, Class, IndexKind, Sidecar};
use super::{IndexError, InvalidValueReason, Opened, Staleness, Update};
use crate::{Attr, Operation, SchemaVersion, StreamPosition};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value as JsonValue};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

/// One holder of a value: an entity, whether the value is live on it
/// (ADR-001: its last line is an Assert) and the positions of its lines.
/// Stored as `[entity, live, [position, ..]]`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HolderEntry<E> {
    entity: E,
    live: bool,
    positions: Vec<StreamPosition>,
}

impl<E: Serialize> Serialize for HolderEntry<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (&self.entity, self.live, &self.positions).serialize(serializer)
    }
}

/// One value of an attribute with its holders in the order they first
/// appear. Stored as `[value, known, [holder, ..]]`, the value as the
/// attribute text of the line it was first read from ([`StoredKey`]).
#[derive(Clone)]
pub(crate) struct ValueEntry<E, V> {
    key: Key<V>,
    holders: Vec<HolderEntry<E>>,
    /// Entity to its slot in `holders`.
    slot: HashMap<E, usize>,
}

impl<E: fmt::Debug, V: fmt::Debug> fmt::Debug for ValueEntry<E, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (&self.key.attr, &self.holders).fmt(f)
    }
}

/// `slot` is derived from `holders`, so it is not compared.
impl<E: PartialEq, V: PartialEq> PartialEq for ValueEntry<E, V> {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.holders == other.holders
    }
}

impl<E: Serialize, V: Serialize> Serialize for ValueEntry<E, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (StoredKey(&self.key), self.key.is_known(), &self.holders).serialize(serializer)
    }
}

/// One attribute, by its serialized tag, with its values in the order they
/// first appear. Stored as `[tag, [value entry, ..]]`.
#[derive(Clone)]
pub(crate) struct TagEntry<E, V> {
    pub(super) tag: String,
    values: Vec<ValueEntry<E, V>>,
    /// Key to its slot in `values`.
    slot: HashMap<Key<V>, usize>,
}

impl<E: fmt::Debug, V: fmt::Debug> fmt::Debug for TagEntry<E, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (&self.tag, &self.values).fmt(f)
    }
}

/// `slot` is derived from `values`, so it is not compared.
impl<E: PartialEq, V: PartialEq> PartialEq for TagEntry<E, V> {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag && self.values == other.values
    }
}

impl<E: Serialize, V: Serialize> Serialize for TagEntry<E, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (&self.tag, &self.values).serialize(serializer)
    }
}

/// The entries of a value index: the opted-in tags (its configuration),
/// each tag's values and their holders (tags in first-appearance order),
/// the positions of every line read as an attribute `V` does not know, and
/// of every line read as a known value under another tag than its own (an
/// alias, a catch-all variant) or with no serialized tag. Stored as
/// `{"attributes": [[tag, [[value, known, [holder, ..]], ..]], ..],
/// "unknown": [position, ..], "retagged": [position, ..]}`.
pub(crate) struct Avet<E, V, S> {
    /// The opted-in tags, sorted and without duplicates.
    tags: Vec<String>,
    pub(super) entries: Vec<TagEntry<E, V>>,
    /// Tag to its slot in `entries`.
    slot: HashMap<String, usize>,
    /// Lines read as unknown attributes, opted in or not, ascending.
    pub(super) unknown: Vec<StreamPosition>,
    /// Lines read as known values under another tag than their own, or
    /// with no serialized tag, opted in or not, ascending.
    pub(super) retagged: Vec<StreamPosition>,
    source: PhantomData<fn() -> S>,
}

impl<E: Clone, V: Clone, S> Clone for Avet<E, V, S> {
    fn clone(&self) -> Self {
        Self {
            tags: self.tags.clone(),
            entries: self.entries.clone(),
            slot: self.slot.clone(),
            unknown: self.unknown.clone(),
            retagged: self.retagged.clone(),
            source: PhantomData,
        }
    }
}

/// `slot` is derived from `entries`, so it is not compared.
impl<E: PartialEq, V: PartialEq, S> PartialEq for Avet<E, V, S> {
    fn eq(&self, other: &Self) -> bool {
        self.tags == other.tags
            && self.entries == other.entries
            && self.unknown == other.unknown
            && self.retagged == other.retagged
    }
}

impl<E: Eq, V: Eq, S> Eq for Avet<E, V, S> {}

impl<E: Serialize, V: Serialize, S> Serialize for Avet<E, V, S> {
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

/// The stored form of the entries.
#[derive(Deserialize)]
#[allow(clippy::type_complexity)]
pub(crate) struct AvetStored<E> {
    attributes: Vec<(
        String,
        Vec<(Box<RawValue>, bool, Vec<(E, bool, Vec<StreamPosition>)>)>,
    )>,
    unknown: Vec<StreamPosition>,
    retagged: Vec<StreamPosition>,
}

impl<E, V, S> Avet<E, V, S> {
    /// Empty entries for the opted-in `tags`.
    fn new(tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let mut tags: Vec<String> = tags.into_iter().map(Into::into).collect();
        tags.sort_unstable();
        tags.dedup();
        Self {
            tags,
            entries: Vec::new(),
            slot: HashMap::new(),
            unknown: Vec::new(),
            retagged: Vec::new(),
            source: PhantomData,
        }
    }

    fn opted_in(&self, tag: &str) -> bool {
        self.tags.binary_search_by(|t| t.as_str().cmp(tag)).is_ok()
    }

    /// The values of `tag`; empty if none were seen.
    fn values(&self, tag: &str) -> &[ValueEntry<E, V>] {
        self.slot
            .get(tag)
            .map_or(&[], |&slot| self.entries[slot].values.as_slice())
    }
}

impl<E, V: Eq + Hash, S> Avet<E, V, S> {
    /// The holders of the value `key` of `tag`.
    fn holders(&self, tag: &str, key: &Key<V>) -> &[HolderEntry<E>] {
        let Some(&slot) = self.slot.get(tag) else {
            return &[];
        };
        let entry = &self.entries[slot];
        entry
            .slot
            .get(key)
            .map_or(&[], |&slot| entry.values[slot].holders.as_slice())
    }
}

/// The value index's header fields.
#[derive(Serialize)]
pub(crate) struct AvetHeader {
    #[serde(flatten)]
    types: TypeFields,
    tags: Vec<String>,
    #[serde(flatten)]
    decode: DecodeFields,
}

/// What the value index extracts from a line.
pub(crate) enum AvetLine<E, V> {
    /// A line of an opted-in attribute.
    Value(AttrLine<E, V>),
    /// A line of an attribute that is not opted in and that `V` does not
    /// know: only its position is recorded, for the re-check after a load.
    Unknown,
    /// A line that is not opted in, read as a known value under another
    /// tag than its own or with no serialized tag: only its position is
    /// recorded, for the re-check after a load.
    Retagged,
}

impl<E, V, S> IndexKind for Avet<E, V, S>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
    V: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion,
    S: DeserializeOwned,
{
    const FORMAT: &'static str = "stainless-facts/value-index";
    const VERSION: u64 = 1;

    const SUFFIX: &'static str = ".avet";

    type Header = AvetHeader;
    type Stored = AvetStored<E>;
    type Line = AvetLine<E, V>;

    fn emptied(&self) -> Self {
        Self::new(self.tags.iter().cloned())
    }

    fn header(&self) -> AvetHeader {
        AvetHeader {
            types: TypeFields::current::<E, V, S>(),
            tags: self.tags.clone(),
            decode: DecodeFields::current(),
        }
    }

    /// The entity type as for the entity index
    /// ([`IndexError::EntityTypeMismatch`]), then the value and provenance
    /// types, the schema version, the tags, the decode version and the
    /// probe ([`IndexError::HeaderMismatch`]).
    fn check_header(&self, header: &Map<String, JsonValue>) -> Result<(), IndexError> {
        TypeFields::check::<E, V, S>(header)?;
        check_field(header, "tags", self.tags.clone().into())?;
        DecodeFields::check(header)
    }

    fn restored(&self, stored: AvetStored<E>) -> Result<Self, IndexError> {
        let mut index = self.emptied();
        for (tag, values) in stored.attributes {
            if !index.opted_in(&tag) {
                return Err(IndexError::Inconsistent("tag is not opted in"));
            }
            if index
                .slot
                .insert(tag.clone(), index.entries.len())
                .is_some()
            {
                return Err(IndexError::Inconsistent("tag listed twice"));
            }
            let mut entry = TagEntry {
                tag,
                values: Vec::with_capacity(values.len()),
                slot: HashMap::with_capacity(values.len()),
            };
            let mut raws: Vec<String> = Vec::with_capacity(values.len());
            for (raw, known, holders) in values {
                // The value's first line, where a schema change is reported.
                let changed = || {
                    holders
                        .first()
                        .and_then(|holder| holder.2.first().copied())
                        .map_or(
                            IndexError::Inconsistent("empty positions list"),
                            schema_changed,
                        )
                };
                let text = raw.get().to_owned();
                let Some(key) = restore_key::<V>(raw, known, &entry.tag)? else {
                    return Err(changed());
                };
                if let Some(&slot) = entry.slot.get(&key) {
                    // One value written twice, or two values the value type
                    // now reads as one.
                    return Err(if raws[slot] == text {
                        IndexError::Inconsistent("value listed twice under one tag")
                    } else {
                        changed()
                    });
                }
                entry.slot.insert(key.clone(), entry.values.len());
                raws.push(text);
                let mut value = ValueEntry {
                    key,
                    holders: Vec::with_capacity(holders.len()),
                    slot: HashMap::with_capacity(holders.len()),
                };
                for (entity, live, positions) in holders {
                    if value
                        .slot
                        .insert(entity.clone(), value.holders.len())
                        .is_some()
                    {
                        return Err(IndexError::DuplicateEntity);
                    }
                    value.holders.push(HolderEntry {
                        entity,
                        live,
                        positions,
                    });
                }
                entry.values.push(value);
            }
            index.entries.push(entry);
        }
        index.unknown = stored.unknown;
        index.retagged = stored.retagged;
        Ok(index)
    }

    /// Every line is decoded as an [`OpenFact<E, V, S>`](crate::OpenFact)
    /// reader decodes it: a line the reader rejects is skipped. A line of
    /// an opted-in (serialized) tag is indexed; a line of another tag that
    /// `V` does not know, or reads under another tag than the line's own,
    /// only recorded for the re-check; and any other line is irrelevant. A
    /// known value with no serialized tag (a bug in `V`'s `Serialize`, or
    /// an untagged catch-all) cannot be under any opted-in tag, so it is
    /// only recorded too: the value index never fails on a line.
    fn classify(&self, line: &[u8]) -> Class<AvetLine<E, V>> {
        match decode_line::<E, V, S>(line) {
            Err(Undecoded::Rejected) => Class::Skipped,
            Err(Undecoded::NoTag(_)) => Class::Indexed(AvetLine::Retagged),
            Ok(line) if self.opted_in(&line.tag) => Class::Indexed(AvetLine::Value(line)),
            Ok(line) if !line.key.is_known() => Class::Indexed(AvetLine::Unknown),
            Ok(line) if line.retagged => Class::Indexed(AvetLine::Retagged),
            Ok(_) => Class::Irrelevant,
        }
    }

    fn apply(&mut self, at: StreamPosition, line: AvetLine<E, V>) {
        let AttrLine {
            entity,
            tag,
            key,
            op,
            retagged,
            ..
        } = match line {
            AvetLine::Value(line) => line,
            AvetLine::Unknown => {
                self.unknown.push(at);
                return;
            }
            AvetLine::Retagged => {
                self.retagged.push(at);
                return;
            }
        };
        if !key.is_known() {
            self.unknown.push(at);
        }
        if retagged {
            self.retagged.push(at);
        }
        let live = op == Operation::Assert;
        let slot = match self.slot.get(&tag) {
            Some(&slot) => slot,
            None => {
                let slot = self.entries.len();
                self.slot.insert(tag.clone(), slot);
                self.entries.push(TagEntry {
                    tag,
                    values: Vec::new(),
                    slot: HashMap::new(),
                });
                slot
            }
        };
        let entry = &mut self.entries[slot];
        let slot = match entry.slot.get(&key) {
            Some(&slot) => slot,
            None => {
                let slot = entry.values.len();
                entry.slot.insert(key.clone(), slot);
                entry.values.push(ValueEntry {
                    key,
                    holders: Vec::new(),
                    slot: HashMap::new(),
                });
                slot
            }
        };
        let value = &mut entry.values[slot];
        match value.slot.get(&entity) {
            Some(&slot) => {
                let holder = &mut value.holders[slot];
                holder.positions.push(at);
                holder.live = live;
            }
            None => {
                value.slot.insert(entity.clone(), value.holders.len());
                value.holders.push(HolderEntry {
                    entity,
                    live,
                    positions: vec![at],
                });
            }
        }
    }

    fn check_entries(&self, end: StreamPosition) -> Result<HashSet<StreamPosition>, &'static str> {
        if !self.unknown.windows(2).all(|w| w[0] < w[1]) {
            return Err("unknown positions not strictly ascending");
        }
        if self.unknown.last().is_some_and(|&last| last >= end) {
            return Err("unknown position at or past end");
        }
        let unknown: HashSet<StreamPosition> = self.unknown.iter().copied().collect();
        let mut indexed = HashSet::new();
        for entry in &self.entries {
            if entry.values.is_empty() {
                return Err("empty value list");
            }
            for value in &entry.values {
                if value.holders.is_empty() {
                    return Err("empty holder list");
                }
                for holder in &value.holders {
                    let positions = &holder.positions;
                    let last = positions.last().ok_or("empty positions list")?;
                    if !positions.windows(2).all(|w| w[0] < w[1]) {
                        return Err("positions not strictly ascending");
                    }
                    if *last >= end {
                        return Err("position at or past end");
                    }
                    for &position in positions {
                        if !indexed.insert(position) {
                            return Err("position under two holders");
                        }
                        if unknown.contains(&position) == value.key.is_known() {
                            return Err("unknown positions do not match the values");
                        }
                    }
                }
            }
        }
        check_retagged(&self.retagged, &unknown, end)?;
        indexed.extend(unknown);
        indexed.extend(self.retagged.iter().copied());
        Ok(indexed)
    }

    /// A skipped line that now classifies, or an unknown attribute that now
    /// decodes, means that what the index reads changed (the value type,
    /// the entity or provenance type, or how this build reads a line), so
    /// [`Staleness::SchemaChanged`].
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

fn invalid(reason: InvalidValueReason) -> IndexError {
    IndexError::InvalidValue { reason }
}

/// One holder of a value, as listed by [`ValueIndex::holders`] and
/// [`ValueIndex::history`]: an entity on which the attribute had the value.
///
/// New fields may be added in minor releases: read the fields directly, or
/// use `..` when destructuring. `Holder` is `Copy` and stays `Copy`: any
/// field added later will be `Copy` too.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Holder<'a, E> {
    /// The entity.
    pub entity: &'a E,
    /// Whether the value is live on the entity: the last line with this
    /// entity and value is an Assert.
    pub live: bool,
    /// The positions of the lines with this entity and value, ascending.
    pub positions: &'a [StreamPosition],
}

impl<E> Clone for Holder<'_, E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E> Copy for Holder<'_, E> {}

impl<'a, E> Holder<'a, E> {
    fn of(entry: &'a HolderEntry<E>) -> Self {
        Self {
            entity: &entry.entity,
            live: entry.live,
            positions: &entry.positions,
        }
    }
}

/// One value of an attribute with its holders, as listed by
/// [`ValueIndex::values`].
///
/// New fields may be added in minor releases. `HeldValue` is `Copy` and
/// stays `Copy`.
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub struct HeldValue<'a, E, V> {
    /// The value, as a reader decodes it: [`Attr::Known`] for a value of
    /// your value type, [`Attr::Unknown`] for an attribute it does not
    /// know.
    pub value: &'a Attr<V>,
    holders: &'a [HolderEntry<E>],
}

impl<E, V> Clone for HeldValue<'_, E, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E, V> Copy for HeldValue<'_, E, V> {}

impl<'a, E, V> HeldValue<'a, E, V> {
    /// The entities that have the value now, in the order they first
    /// appear, as [`ValueIndex::holders`] lists them.
    pub fn holders(&self) -> impl Iterator<Item = Holder<'a, E>> + 'a {
        self.history().filter(|holder| holder.live)
    }

    /// Every entity that had the value, live or not, in the order they
    /// first appear, as [`ValueIndex::history`] lists them.
    pub fn history(&self) -> impl ExactSizeIterator<Item = Holder<'a, E>> + 'a {
        self.holders.iter().map(Holder::of)
    }
}

/// The entities holding each value of the opted-in attributes of a fact
/// stream: Datomic's AVET index, for the attributes you choose.
///
/// You choose the attributes by their tags when you construct the index
/// ([`build`](Self::build), [`load`](Self::load),
/// [`open_or_build`](Self::open_or_build)): as in Datomic, where AVET
/// covers only attributes with `:db/index`, indexing every value would
/// bloat the sidecar. For every line of an opted-in attribute the index
/// records the value, the entity and the positions of the lines that have
/// them. Each holder keeps its own liveness (ADR-001): it is live iff its
/// last line is an Assert, so [`holders`](Self::holders) answers "which
/// entity has this value now?" from memory. Holders that are no longer
/// live are kept, so [`history`](Self::history) gives every entity that
/// ever had the value. A Retract with no Assert before it is recorded too,
/// as a holder that is not live.
///
/// Tags are kept in the order they first appear in the stream, each tag's
/// values in the order they first appear, and each value's holders in the
/// order they first appear.
///
/// # Agreeing with the reader
///
/// The index answers as a reader of the stream does: decode every line as
/// an [`OpenFact<E, V, S>`](crate::OpenFact), keep the lines it accepts,
/// and fold each entity's attribute into a [`LiveSet`](crate::LiveSet). A
/// value is live on an entity in the index iff it is in that fold.
///
/// So each line is decoded with your value type `V` (through
/// [`Attr<V>`], so attributes `V` does not know are indexed too, as
/// [`UnknownAttribute`](crate::UnknownAttribute)s) and your provenance
/// type `S`, and values are told apart by [`Attr<V>`]'s own `Eq`: `V`'s
/// `Eq` for a known value, [`serde_json::Value`]'s for an unknown one's
/// `v`. A line the reader rejects is [skipped](Self::skipped). Serde's
/// renames and aliases, extra keys of an adjacently tagged attribute, the
/// sequence form `["Isrc", "US1"]` and a `v` written before its `t` all
/// mean what they mean to the reader. As for a `LiveSet`, `V` must be
/// `Eq`, and also `Hash`; a value type that cannot be (one with a `f64` or
/// a `HashSet` field) does not compile with the index rather than give
/// answers that differ from the reader's.
///
/// The tag of a value is the `t` of its serialized form, so the tags you
/// opt in are serialized names: opting in an alias matches nothing (its
/// [`values`](Self::values) are empty), and lines written under an alias
/// are indexed under the name `V` serializes.
///
/// The sidecar stores each value, known or unknown, as the attribute text
/// of the line it was first read from, and decodes it back on
/// [`load`](Self::load) as the reader does, so it is exactly what the
/// reader read, whatever `V`'s serialization does (a field skipped when
/// serializing, a float that does not read back exactly). `V` is
/// serialized only to learn a known value's tag; a known value with no
/// tag (a bug in `V`'s `Serialize`, such as an untagged variant) is not
/// under any opted-in tag, so the value index never fails on a line.
///
/// # Staleness and schema changes
///
/// The stream is checked as for an [`EntityIndex`](crate::EntityIndex) (see
/// [Staleness](crate::index#staleness)). The sidecar also records the
/// entity, value and provenance types (by [`std::any::type_name`]),
/// [`SchemaVersion::SCHEMA_VERSION`](crate::SchemaVersion::SCHEMA_VERSION),
/// the opted-in tags, the version of this crate's decoding
/// (`decode_version`) and, as a safety net against serde_json features
/// changing how numbers and keys are read, the round trip of a fixed JSON
/// sample (`probe`); a sidecar for others is not loaded
/// ([`IndexError::HeaderMismatch`]), so
/// [`open_or_build`](Self::open_or_build) rebuilds.
///
/// Loading decodes every stored value's line text with `V` again, exactly
/// as the reader does, so a field added with a default needs nothing: the
/// loaded values are what their first lines decode to now. A stored value
/// that now decodes differently (a variant removed, a payload type
/// changed, an alias removed, a known value now under another tag, as
/// when a variant is renamed and keeps its old name as an alias, or an
/// unknown value that `V` now knows) makes [`load`](Self::load) fail with
/// [`Staleness::SchemaChanged`], so
/// [`open_or_build`](Self::open_or_build) rebuilds, with no version bump
/// (if the opted-in tags change too, the load fails with
/// [`IndexError::HeaderMismatch`] first). The first
/// [`update`](Self::update) after a load also re-checks the skipped lines
/// and every line read as an attribute `V` did not know (opted in or not):
/// if a skipped line is now accepted, or an unknown attribute now decodes
/// as `V`, the index is rebuilt with [`Staleness::SchemaChanged`]. So
/// adding a variant needs no version bump. A change that keeps every line
/// decoding but changes what it means does: bump
/// [`SCHEMA_VERSION`](crate::SchemaVersion::SCHEMA_VERSION). So does any
/// change in place (same type name) that makes a line read differently
/// while no stored value does, since only each value's first line is
/// stored: an entity or provenance type whose `Deserialize` rejects lines
/// it accepted, an alias removed that a later line of a value used, or a
/// field added that a later line of a value carries, which the old type
/// ignored. Or delete the sidecar.
///
/// Two indexes are equal when they have the same tags, entries, unknown
/// lines, skipped lines, count, end and anchor.
///
/// # Example
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use stainless_facts::{
///     Attr, Fact, FactStreamWriter, IndexError, Operation, SchemaVersion, ValueIndex,
/// };
///
/// #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
/// #[serde(tag = "t", content = "v")]
/// enum Track {
///     Title(String),
///     #[serde(alias = "ISRC")]
///     Isrc(String),
///     ContentHash(u128),
/// }
///
/// impl SchemaVersion for Track {}
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("facts.stream");
/// let fact = |e: u64, v, op| Fact::new(e, v, "2024-01-01T00:00:00Z".parse().unwrap(), "me".to_owned(), op);
/// FactStreamWriter::open(&path)?.write_batch(&[
///     fact(1, Track::Title("Song".into()), Operation::Assert),
///     fact(1, Track::Isrc("USRC17607839".into()), Operation::Assert),
///     fact(2, Track::Isrc("GBAYE0601498".into()), Operation::Assert),
///     fact(2, Track::Isrc("GBAYE0601498".into()), Operation::Retract),
///     fact(3, Track::Isrc("GBAYE0601498".into()), Operation::Assert),
///     fact(3, Track::ContentHash(u128::MAX), Operation::Assert),
/// ])?;
///
/// // Load the sidecar and bring it up to date, or build it, for two tags.
/// let (index, _) =
///     ValueIndex::<u64, Track, String>::open_or_build(&path, ["Isrc", "ContentHash"])?;
///
/// // Which track has this ISRC now, and which ever did.
/// let now: Vec<u64> = index.holders("Isrc", "GBAYE0601498")?.map(|h| *h.entity).collect();
/// assert_eq!(now, [3]);
/// assert_eq!(index.history("Isrc", "GBAYE0601498")?.count(), 2);
/// // An alias is the same attribute, as it is to a reader.
/// assert_eq!(index.holders("ISRC", "GBAYE0601498")?.count(), 1);
///
/// // A whole value works too, and wide integers stay exact.
/// let hash = Track::ContentHash(u128::MAX);
/// assert_eq!(index.holders_of(&hash)?.map(|h| *h.entity).collect::<Vec<_>>(), [3]);
/// assert_eq!(index.holders("ContentHash", &(u128::MAX - 1))?.count(), 0);
///
/// // The values themselves, as the reader decodes them.
/// let values: Vec<&Attr<Track>> = index.values("ContentHash")?.map(|v| v.value).collect();
/// assert_eq!(values, [&Attr::Known(hash)]);
///
/// // A tag that is not indexed is an error, not an empty answer.
/// assert!(matches!(
///     index.holders("Title", "Song"),
///     Err(IndexError::NotIndexed { .. })
/// ));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct ValueIndex<E, V, S>(pub(super) Sidecar<Avet<E, V, S>>);

impl<E: Clone, V: Clone, S> Clone for ValueIndex<E, V, S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<E: PartialEq, V: PartialEq, S> PartialEq for ValueIndex<E, V, S> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<E: Eq, V: Eq, S> Eq for ValueIndex<E, V, S> {}

impl<E: fmt::Debug, V: fmt::Debug, S> fmt::Debug for ValueIndex<E, V, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let index = &self.0;
        f.debug_struct("ValueIndex")
            .field("tags", &index.entries.tags)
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

impl<E, V, S> ValueIndex<E, V, S>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
    V: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion,
    S: DeserializeOwned,
{
    /// Index the values of the attributes with the given (serialized)
    /// `tags` in the whole stream at `stream`. A missing stream is indexed
    /// as empty. The order of `tags` and duplicates in it do not matter. A
    /// tag that is only an alias of a serialized tag matches nothing.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read.
    pub fn build(
        stream: impl AsRef<Path>,
        tags: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Self, IndexError> {
        Sidecar::build(stream.as_ref(), Avet::new(tags)).map(Self)
    }

    /// The sidecar path for `stream`: its path with `.avet` appended, so
    /// `facts.stream` has the sidecar `facts.stream.avet` in the same
    /// directory.
    pub fn sidecar_path(stream: impl AsRef<Path>) -> PathBuf {
        Sidecar::<Avet<E, V, S>>::sidecar_path(stream.as_ref())
    }

    /// Load an index saved with [`save`](Self::save) for the given `tags`
    /// (in any order).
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
    /// schema version (`schema_version`), other tags (`tags`) or by a build
    /// that decodes differently (`decode_version` or `probe`),
    /// [`IndexError::Stale`] with [`Staleness::SchemaChanged`] if a stored
    /// value no longer decodes as `V` under its tag, or two now decode to
    /// one, [`IndexError::DuplicateEntity`] if it lists an entity twice
    /// under one value, and [`IndexError::Inconsistent`] if the fields
    /// contradict each other: each tag must be one of `tags` and be listed
    /// once and with a value, each unknown value must be an attribute with
    /// that tag, each value listed once under it and have a holder, each
    /// holder's positions must be non-empty, strictly ascending and before
    /// `end`, no position may be under two holders, the unknown positions
    /// must be strictly ascending, before `end` and be exactly the
    /// positions of the unknown values among those listed, `indexed` must
    /// equal the number of positions, the skipped positions must be
    /// strictly ascending, before `end` and not indexed, and the anchor
    /// must cover `min(end, 4096)` bytes.
    pub fn load(
        sidecar: impl AsRef<Path>,
        tags: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Self, IndexError> {
        Sidecar::load(sidecar.as_ref(), &Avet::new(tags)).map(Self)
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

    /// Open the index of the attributes with the given `tags` for `stream`
    /// from its sidecar ([`sidecar_path`](Self::sidecar_path)), bringing it
    /// up to date, as
    /// [`EntityIndex::open_or_build`](crate::EntityIndex::open_or_build)
    /// does: load and [update](Self::update), or [build](Self::build) if
    /// the sidecar is missing or cannot be loaded (also when it was saved
    /// for other types, another schema version, other tags or by a build
    /// that decodes differently, or when a stored value no longer decodes),
    /// then save if the index changed and the stream exists.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read.
    pub fn open_or_build(
        stream: impl AsRef<Path>,
        tags: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<(Self, Opened), IndexError> {
        let (index, opened) = Sidecar::open_or_build(stream.as_ref(), Avet::new(tags))?;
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
    /// [`IndexError::Io`] if the stream cannot be read.
    pub fn update(&mut self, stream: impl AsRef<Path>) -> Result<Update, IndexError> {
        self.0.update(stream.as_ref())
    }

    /// The opted-in tags, sorted and without duplicates.
    pub fn tags(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0.entries.tags.iter().map(String::as_str)
    }

    /// The distinct values of the attribute `tag`, with their holders, in
    /// the order they first appear. A value stays listed when none of its
    /// holders is live any more. Empty for an opted-in tag that is not a
    /// serialized tag of `V` (an alias).
    ///
    /// # Errors
    ///
    /// [`IndexError::NotIndexed`] if `tag` is not opted in.
    pub fn values(
        &self,
        tag: &str,
    ) -> Result<impl ExactSizeIterator<Item = HeldValue<'_, E, V>>, IndexError> {
        self.check_opted_in(tag)?;
        Ok(self.0.entries.values(tag).iter().map(|value| HeldValue {
            value: &value.key.attr,
            holders: &value.holders,
        }))
    }

    /// The entities on which the attribute `tag` has the value `payload`
    /// now: the holders whose last line with that value is an Assert, in
    /// the order they first appear.
    ///
    /// `payload` is the attribute's `v`, as your value type serializes it:
    /// a `&str` for a `String` payload, a `&u128` for a `u128` payload, and
    /// so on. The attribute `{"t": tag, "v": payload}` is decoded as a line
    /// is ([`Attr<V>`]), so `tag` may be an alias, and a value `V` does not
    /// know is looked up as the unknown attribute it is. To look up by a
    /// whole value, use [`holders_of`](Self::holders_of).
    ///
    /// This assumes an adjacently tagged value type (`{"t": .., "v": ..}`,
    /// `#[serde(tag = "t", content = "v")]`); for a value type tagged
    /// otherwise (for example internally, `#[serde(tag = "t")]`), use
    /// [`holders_of`](Self::holders_of).
    ///
    /// serde_json writes a non-finite float (NaN or an infinity) as `null`,
    /// so `holders("Score", &f64::NAN)` looks up the payload `null`.
    ///
    /// # Errors
    ///
    /// [`IndexError::InvalidValue`] if `payload` does not serialize to JSON
    /// or the attribute does not decode
    /// ([`InvalidValueReason`](crate::InvalidValueReason) says why), and
    /// [`IndexError::NotIndexed`] if the attribute's serialized tag is not
    /// opted in.
    pub fn holders<T: Serialize + ?Sized>(
        &self,
        tag: &str,
        payload: &T,
    ) -> Result<impl Iterator<Item = Holder<'_, E>> + '_, IndexError> {
        Ok(self.history(tag, payload)?.filter(|holder| holder.live))
    }

    /// Every entity on which the attribute `tag` had the value `payload`,
    /// live or not, in the order they first appear. `payload` is as for
    /// [`holders`](Self::holders).
    ///
    /// # Errors
    ///
    /// As for [`holders`](Self::holders).
    pub fn history<T: Serialize + ?Sized>(
        &self,
        tag: &str,
        payload: &T,
    ) -> Result<impl ExactSizeIterator<Item = Holder<'_, E>> + '_, IndexError> {
        let attr = payload_attr::<V, T>(tag, payload).map_err(invalid)?;
        self.lookup(Key::of(attr))
    }

    /// [`holders`](Self::holders) of a whole value of your value type, so
    /// `holders_of(&Track::Isrc(isrc))` is `holders("Isrc", &isrc)`.
    ///
    /// # Errors
    ///
    /// [`IndexError::InvalidValue`] if `value` does not serialize to an
    /// object with a string `t`, and [`IndexError::NotIndexed`] if its tag
    /// is not opted in.
    pub fn holders_of(
        &self,
        value: &V,
    ) -> Result<impl Iterator<Item = Holder<'_, E>> + '_, IndexError> {
        Ok(self.history_of(value)?.filter(|holder| holder.live))
    }

    /// [`history`](Self::history) of a whole value, as for
    /// [`holders_of`](Self::holders_of).
    ///
    /// # Errors
    ///
    /// As for [`holders_of`](Self::holders_of).
    pub fn history_of(
        &self,
        value: &V,
    ) -> Result<impl ExactSizeIterator<Item = Holder<'_, E>> + '_, IndexError> {
        self.lookup(Key::of(Attr::Known(value.clone())))
    }

    /// [`holders`](Self::holders) of a value as a reader decodes it, known
    /// or not: the values in an [`OpenFact`](crate::OpenFact) reader's
    /// [`LiveSet`](crate::LiveSet) look up exactly.
    ///
    /// # Errors
    ///
    /// As for [`holders_of`](Self::holders_of).
    pub fn holders_of_attr(
        &self,
        attr: &Attr<V>,
    ) -> Result<impl Iterator<Item = Holder<'_, E>> + '_, IndexError> {
        Ok(self.history_of_attr(attr)?.filter(|holder| holder.live))
    }

    /// [`history`](Self::history) of a value as a reader decodes it, as for
    /// [`holders_of_attr`](Self::holders_of_attr).
    ///
    /// # Errors
    ///
    /// As for [`holders_of`](Self::holders_of).
    pub fn history_of_attr(
        &self,
        attr: &Attr<V>,
    ) -> Result<impl ExactSizeIterator<Item = Holder<'_, E>> + '_, IndexError> {
        self.lookup(Key::of(attr.clone()))
    }

    fn lookup(
        &self,
        key: Key<V>,
    ) -> Result<impl ExactSizeIterator<Item = Holder<'_, E>> + '_, IndexError> {
        let tag = attr_tag(&key.attr).map_err(invalid)?;
        self.check_opted_in(&tag)?;
        Ok(self.0.entries.holders(&tag, &key).iter().map(Holder::of))
    }

    fn check_opted_in(&self, tag: &str) -> Result<(), IndexError> {
        if self.0.entries.opted_in(tag) {
            Ok(())
        } else {
            Err(IndexError::NotIndexed {
                tag: tag.to_owned(),
            })
        }
    }

    /// Just past the last complete line indexed: where the next
    /// [`update`](Self::update) continues.
    pub fn end(&self) -> StreamPosition {
        self.0.end
    }

    /// The number of lines indexed: the lines of opted-in attributes, plus
    /// the lines of other attributes your value type does not know, which
    /// are recorded so that a value type that learns them rebuilds the
    /// index.
    pub fn indexed(&self) -> u64 {
        self.0.indexed
    }

    /// The positions of the lines an [`OpenFact<E, V, S>`](crate::OpenFact)
    /// reader rejects, whatever their tag (a line that is not JSON, not a
    /// five-element line, or whose entity, attribute, timestamp, provenance
    /// or operation does not decode). Ascending.
    pub fn skipped(&self) -> &[StreamPosition] {
        &self.0.skipped
    }
}
