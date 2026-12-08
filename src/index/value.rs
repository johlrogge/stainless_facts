//! The value index (AVET): attribute and value to the entities holding it
//! and the positions of their lines, for opted-in attributes only.

use super::canon::{self, CanonError};
use super::sidecar::{check_entity_type, check_field, Class, IndexKind, Sidecar};
use super::{IndexError, InvalidValueReason, Opened, Staleness, Update};
use crate::codec::peek_entity_and_tag_bytes;
use crate::{Operation, StreamPosition};
use chrono::{DateTime, Utc};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value as JsonValue};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::path::{Path, PathBuf};

/// A line as the value index decodes it: the entity, the attribute as raw
/// JSON text, the timestamp (decoded only to check it), the line's
/// provenance (skipped unparsed) and the operation.
#[derive(Deserialize)]
struct ValueLineIn<E>(
    E,
    Box<RawValue>,
    #[expect(dead_code, reason = "decoded only to check it")] DateTime<Utc>,
    IgnoredAny,
    Operation,
);

/// What [`Avet::classify`](IndexKind::classify) extracts from a line of an
/// opted-in attribute.
pub(crate) struct ValueLine<E> {
    entity: E,
    tag: String,
    /// The canonical JSON of the attribute's `v`.
    key: String,
    op: Operation,
}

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

/// One value of an attribute, by its canonical JSON, with its holders in
/// the order they first appear. Stored as `[value, [holder, ..]]`, the
/// value as the canonical JSON itself.
#[derive(Clone)]
pub(crate) struct ValueEntry<E> {
    key: Box<RawValue>,
    holders: Vec<HolderEntry<E>>,
    /// Entity to its slot in `holders`.
    slot: HashMap<E, usize>,
}

impl<E: fmt::Debug> fmt::Debug for ValueEntry<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (self.key.get(), &self.holders).fmt(f)
    }
}

/// `slot` is derived from `holders`, so it is not compared.
impl<E: PartialEq> PartialEq for ValueEntry<E> {
    fn eq(&self, other: &Self) -> bool {
        self.key.get() == other.key.get() && self.holders == other.holders
    }
}

impl<E: Serialize> Serialize for ValueEntry<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (&self.key, &self.holders).serialize(serializer)
    }
}

/// One attribute, by its tag, with its values in the order they first
/// appear. Stored as `[tag, [value entry, ..]]`.
#[derive(Clone)]
pub(crate) struct TagEntry<E> {
    pub(super) tag: String,
    values: Vec<ValueEntry<E>>,
    /// Canonical value to its slot in `values`.
    slot: HashMap<String, usize>,
}

impl<E: fmt::Debug> fmt::Debug for TagEntry<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (&self.tag, &self.values).fmt(f)
    }
}

/// `slot` is derived from `values`, so it is not compared.
impl<E: PartialEq> PartialEq for TagEntry<E> {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag && self.values == other.values
    }
}

impl<E: Serialize> Serialize for TagEntry<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (&self.tag, &self.values).serialize(serializer)
    }
}

/// The entries of a value index: the opted-in tags (its configuration),
/// and each tag's values and their holders, tags in first-appearance
/// order. Stored as `[[tag, [[value, [holder, ..]], ..]], ..]`.
#[derive(Clone)]
pub(crate) struct Avet<E> {
    /// The opted-in tags, sorted and without duplicates.
    tags: Vec<String>,
    pub(super) entries: Vec<TagEntry<E>>,
    /// Tag to its slot in `entries`.
    slot: HashMap<String, usize>,
}

/// `slot` is derived from `entries`, so it is not compared.
impl<E: PartialEq> PartialEq for Avet<E> {
    fn eq(&self, other: &Self) -> bool {
        self.tags == other.tags && self.entries == other.entries
    }
}

impl<E: Eq> Eq for Avet<E> {}

impl<E: Serialize> Serialize for Avet<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.entries.serialize(serializer)
    }
}

impl<E> Avet<E> {
    /// Empty entries for the opted-in `tags`.
    fn new(tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let mut tags: Vec<String> = tags.into_iter().map(Into::into).collect();
        tags.sort_unstable();
        tags.dedup();
        Self {
            tags,
            entries: Vec::new(),
            slot: HashMap::new(),
        }
    }

    fn opted_in(&self, tag: &str) -> bool {
        self.tags.binary_search_by(|t| t.as_str().cmp(tag)).is_ok()
    }

    /// The values of `tag`; empty if none were seen.
    fn values(&self, tag: &str) -> &[ValueEntry<E>] {
        self.slot
            .get(tag)
            .map_or(&[], |&slot| self.entries[slot].values.as_slice())
    }

    /// The holders of the value with canonical JSON `key` of `tag`.
    fn holders(&self, tag: &str, key: &str) -> &[HolderEntry<E>] {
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
    entity_type: &'static str,
    tags: Vec<String>,
    canon_version: u64,
    canon: String,
}

/// A line as decoded when the tag peek fails: the entity and the attribute
/// as raw JSON text, with the other three elements skipped unparsed.
#[derive(Deserialize)]
struct AttrHead<'a, E>(
    E,
    #[serde(borrow)] &'a RawValue,
    IgnoredAny,
    IgnoredAny,
    IgnoredAny,
);

/// The canonical JSON `key` as a raw JSON value.
fn raw(key: String) -> Box<RawValue> {
    RawValue::from_string(key).expect("a canonical value is JSON")
}

impl<E> IndexKind for Avet<E>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
{
    const FORMAT: &'static str = "stainless-facts/value-index";
    const VERSION: u64 = 1;
    const SUFFIX: &'static str = ".avet";

    type Header = AvetHeader;
    type Stored = Vec<(
        String,
        Vec<(Box<RawValue>, Vec<(E, bool, Vec<StreamPosition>)>)>,
    )>;
    type Line = ValueLine<E>;

    fn emptied(&self) -> Self {
        Self::new(self.tags.iter().cloned())
    }

    fn header(&self) -> AvetHeader {
        AvetHeader {
            entity_type: std::any::type_name::<E>(),
            tags: self.tags.clone(),
            canon_version: canon::CANON_VERSION,
            canon: canon::probe(),
        }
    }

    /// The entity type as for the entity index
    /// ([`IndexError::EntityTypeMismatch`]), then the tags, the version of
    /// the canonical encoding and its probe ([`IndexError::HeaderMismatch`]).
    fn check_header(&self, header: &Map<String, JsonValue>) -> Result<(), IndexError> {
        check_entity_type::<E>(header)?;
        check_field(header, "tags", self.tags.clone().into())?;
        check_field(header, "canon_version", canon::CANON_VERSION.into())?;
        check_field(header, "canon", canon::probe().into())
    }

    fn restored(&self, stored: Self::Stored) -> Result<Self, IndexError> {
        let mut index = self.emptied();
        for (tag, values) in stored {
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
            for (key, holders) in values {
                if canon::canonical(key.get()).ok().as_deref() != Some(key.get()) {
                    return Err(IndexError::Inconsistent("value is not canonical"));
                }
                if entry
                    .slot
                    .insert(key.get().to_owned(), entry.values.len())
                    .is_some()
                {
                    return Err(IndexError::Inconsistent("value listed twice under one tag"));
                }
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
        Ok(index)
    }

    /// A line whose tag is not opted in is irrelevant, without decoding
    /// more than its entity and tag. A line of an opted-in tag is decoded
    /// (entity, attribute as raw text, timestamp and operation) and its
    /// `v` canonicalised, other keys of the attribute ignored: if that
    /// fails it is skipped, and otherwise indexed. A line whose entity does
    /// not decode as `E`, or that is not a well-formed five-element line,
    /// is skipped.
    ///
    /// If the tag peek fails but the entity decodes, the attribute may be
    /// in the sequence form `[tag, v]` that serde's adjacently tagged enums
    /// also accept: its tag is read, and the line classified as above, so
    /// it is indexed under the same value as `{"t": tag, "v": v}` if its
    /// tag is opted in. An object with `t` twice is skipped, since its tag
    /// cannot be told and so may be opted in. Any other attribute (no
    /// string `t`, not an object or pair) is irrelevant.
    fn classify(&self, line: &[u8]) -> Class<ValueLine<E>> {
        let tag: Cow<'_, str> = match peek_entity_and_tag_bytes::<E>(line) {
            Ok((_, tag)) => tag,
            Err(_) => {
                let Ok(AttrHead(_, attr, ..)) =
                    serde_json::from_slice::<AttrHead<'_, E>>(line.trim_ascii())
                else {
                    return Class::Skipped;
                };
                match serde_json::from_str::<(String, IgnoredAny)>(attr.get()) {
                    Ok((tag, _)) => Cow::Owned(tag),
                    Err(_) if canon::attribute(attr.get()) == Err(CanonError::DuplicateKey) => {
                        return Class::Skipped;
                    }
                    Err(_) => return Class::Irrelevant,
                }
            }
        };
        if !self.opted_in(&tag) {
            return Class::Irrelevant;
        }
        decode_value_line(line).map_or(Class::Skipped, Class::Indexed)
    }

    fn apply(&mut self, at: StreamPosition, line: ValueLine<E>) {
        let ValueLine {
            entity,
            tag,
            key,
            op,
        } = line;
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
                    key: raw(key),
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
                    }
                }
            }
        }
        Ok(indexed)
    }

    /// A skipped line that now classifies may mean that the entity type
    /// changed, but also that this build reads more of a line (a relaxed
    /// encoding, a timestamp or operation it did not read before), so the
    /// neutral [`Staleness::SchemaChanged`].
    fn rechecked(at: StreamPosition) -> Staleness {
        Staleness::SchemaChanged { at }
    }
}

/// Decode `line` whole (entity, attribute, timestamp and operation) and
/// canonicalise the attribute's `v`; `None` if any of it fails.
fn decode_value_line<E: DeserializeOwned>(line: &[u8]) -> Option<ValueLine<E>> {
    let ValueLineIn::<E>(entity, attr, _, _, op) =
        serde_json::from_slice(line.trim_ascii()).ok()?;
    let (tag, key) = canon::attribute(attr.get()).ok()?;
    Some(ValueLine {
        entity,
        tag,
        key,
        op,
    })
}

fn invalid(reason: impl Into<InvalidValueReason>) -> IndexError {
    IndexError::InvalidValue {
        reason: reason.into(),
    }
}

/// `value` serialized with serde_json.
fn to_json<T: Serialize + ?Sized>(value: &T) -> Result<String, IndexError> {
    serde_json::to_string(value).map_err(|_| invalid(InvalidValueReason::NotJson))
}

/// The canonical JSON of `value` serialized with serde_json.
fn value_key<T: Serialize + ?Sized>(value: &T) -> Result<String, IndexError> {
    canon::canonical(&to_json(value)?).map_err(invalid)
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
    /// entity, tag and value is an Assert.
    pub live: bool,
    /// The positions of the lines with this entity, tag and value,
    /// ascending.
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
/// as a holder that is not live, as the [`ReverseIndex`](crate::ReverseIndex)
/// does.
///
/// Tags are kept in the order they first appear in the stream, each tag's
/// values in the order they first appear, and each value's holders in the
/// order they first appear.
///
/// # Values without a value type
///
/// The index never decodes a value with your value type, so it needs none
/// (it has only the entity type `E`), and it indexes attributes your value
/// type does not know ([`Attr::Unknown`](crate::Attr)) as well as known
/// ones. A value is identified by a canonical JSON encoding of the
/// attribute's `v`, computed from the line's raw text: whitespace removed,
/// object keys sorted, strings decoded and re-encoded, an integer kept with
/// its exact digits (also wider than 64 bits, so two `u128` ids never
/// collide), and any other number written as the nearest `f64` (so `1.0`
/// and `1` are the same value, and `-0.0` is `0`). A number outside the
/// range of `f64`, also an integer, has no canonical form, as serde_json
/// does not read it either. A missing `v` (a unit variant, `{"t":"Flag"}`)
/// is the same value as `"v":null`. Keys of the attribute besides `t` and
/// `v` are ignored, as serde's adjacently tagged enums ignore them.
///
/// For a known attribute this can differ from your value type's `Eq`, in
/// both directions. It is finer when serde reads two different JSON texts
/// as one value: a field your type ignores, or two integers beyond `f64`'s
/// precision in an `f64` field, are two values to the index. It is coarser
/// when your type keeps a distinction the encoding drops: a
/// [`serde_json::Value`] payload tells `1` from `1.0`, the index does not.
/// A live set from the index can then be a subset or a superset of a
/// fold's; this is the conflation of ADR-004. Values written by one value
/// type, which serializes each value one way, are not affected. For
/// unknown attributes the identity is ADR-001's, `t` plus the JSON `v`, up
/// to the same number normalisation.
///
/// An [`OpenFact`](crate::OpenFact) reader also rejects some lines the
/// index takes: an attribute your value type does not know, read as an
/// [`UnknownAttribute`](crate::UnknownAttribute), must be an object with no
/// keys besides `t` and `v`, while the index takes extra keys and the
/// sequence form for it too. And with `v` before `t`, serde buffers `v` in
/// a form without 128-bit integers, so a `u128` payload written that way
/// does not decode as your value type and the reader takes it as unknown,
/// its `v` the nearest `f64`; the index keeps the exact digits.
///
/// # Classifying lines
///
/// Only the entity and the attribute's tag of each line are decoded first
/// ([`peek_entity_and_tag`](crate::peek_entity_and_tag)). A line whose tag
/// is not opted in is skipped over without decoding more. A line of an
/// opted-in tag is decoded: entity, attribute, timestamp and operation (so
/// a line an [`OpenFact`](crate::OpenFact) reader would reject is not
/// indexed), but not the provenance. It is recorded in
/// [`skipped`](Self::skipped) if that fails, or if its attribute has `t`
/// or `v` twice, or if its `v` has no canonical form (an object with the
/// same key twice, a number outside the range of `f64`, or nesting deeper
/// than 128). A line whose entity does not decode as `E`, or that is not a
/// well-formed five-element line, is skipped too. An attribute in the
/// sequence form `["Isrc", "US…"]` that serde's adjacently tagged enums
/// also accept is classified the same way by its tag, and indexed as
/// `{"t":"Isrc", "v":"US…"}`. An attribute object with `t` twice is
/// skipped whatever its tags, as they cannot be told apart and so may be
/// opted in. Any other attribute without a string tag is irrelevant.
///
/// # Staleness and changes
///
/// The stream is checked as for an [`EntityIndex`](crate::EntityIndex) (see
/// [Staleness](crate::index#staleness)). The sidecar also records the
/// opted-in tags, the version of the canonical encoding (`canon_version`)
/// and, as a safety net, the canonical encoding of a fixed set of sample
/// values (`canon`); a sidecar for other tags, or written by a build that
/// encodes values differently, is not loaded
/// ([`IndexError::HeaderMismatch`]), so
/// [`open_or_build`](Self::open_or_build) rebuilds. The first
/// [`update`](Self::update) after a [`load`](Self::load) also re-checks the
/// skipped lines: if one now classifies, what the index reads changed (the
/// entity type, or how this build reads a line) and the index is rebuilt
/// with [`Staleness::SchemaChanged`].
///
/// Two indexes are equal when they have the same tags, entries, skipped
/// lines, count, end and anchor.
///
/// # Example
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use stainless_facts::{Fact, FactStreamWriter, IndexError, Operation, ValueIndex};
///
/// #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// #[serde(tag = "t", content = "v")]
/// enum Track {
///     Title(String),
///     Isrc(String),
///     ContentHash(u128),
/// }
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
/// let (index, _) = ValueIndex::<u64>::open_or_build(&path, ["Isrc", "ContentHash"])?;
///
/// // Which track has this ISRC now, and which ever did.
/// let now: Vec<u64> = index.holders("Isrc", "GBAYE0601498")?.map(|h| *h.entity).collect();
/// assert_eq!(now, [3]);
/// assert_eq!(index.history("Isrc", "GBAYE0601498")?.count(), 2);
///
/// // A whole attribute works too, and wide integers stay exact.
/// let hash = Track::ContentHash(u128::MAX);
/// assert_eq!(index.holders_of(&hash)?.map(|h| *h.entity).collect::<Vec<_>>(), [3]);
/// assert_eq!(index.holders("ContentHash", &(u128::MAX - 1))?.count(), 0);
///
/// // A tag that is not indexed is an error, not an empty answer.
/// assert!(matches!(
///     index.holders("Title", "Song"),
///     Err(IndexError::NotIndexed { .. })
/// ));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct ValueIndex<E>(pub(super) Sidecar<Avet<E>>);

impl<E: PartialEq> PartialEq for ValueIndex<E> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<E: Eq> Eq for ValueIndex<E> {}

impl<E: fmt::Debug> fmt::Debug for ValueIndex<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let index = &self.0;
        f.debug_struct("ValueIndex")
            .field("tags", &index.entries.tags)
            .field("entries", &index.entries.entries)
            .field("end", &index.end)
            .field("anchor", &index.anchor)
            .field("indexed", &index.indexed)
            .field("skipped", &index.skipped)
            .field("skipped_verified", &index.skipped_verified)
            .finish()
    }
}

impl<E> ValueIndex<E>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
{
    /// Index the values of the attributes with the given `tags` in the
    /// whole stream at `stream`. A missing stream is indexed as empty. The
    /// order of `tags` and duplicates in it do not matter.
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
        Sidecar::<Avet<E>>::sidecar_path(stream.as_ref())
    }

    /// Load an index saved with [`save`](Self::save) for the given `tags`
    /// (in any order).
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
    /// entity type, [`IndexError::HeaderMismatch`] if it was saved for
    /// other tags (`tags`) or by a build that encodes values differently
    /// (`canon_version` or `canon`), [`IndexError::DuplicateEntity`] if it
    /// lists an entity
    /// twice under one value, and [`IndexError::Inconsistent`] if the
    /// fields contradict each other: each tag must be one of `tags` and be
    /// listed once and with a value, each value must be canonical, listed
    /// once under its tag and have a holder, each holder's positions must
    /// be non-empty, strictly ascending and before `end`, no position may
    /// be under two holders, `indexed` must equal the number of positions,
    /// the skipped positions must be strictly ascending, before `end` and
    /// not indexed, and the anchor must cover `min(end, 4096)` bytes.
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
    /// for other tags or by a build that encodes values differently), then
    /// save if the index changed and the stream exists.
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
    /// [`load`](Self::load) also re-checks the skipped lines
    /// ([`Staleness::SchemaChanged`]). On error, the index is left as it
    /// was.
    pub fn update(&mut self, stream: impl AsRef<Path>) -> Result<Update, IndexError> {
        self.0.update(stream.as_ref())
    }

    /// The opted-in tags, sorted and without duplicates.
    pub fn tags(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0.entries.tags.iter().map(String::as_str)
    }

    /// The distinct values of the attribute `tag`, as canonical JSON (see
    /// [Values without a value type](Self#values-without-a-value-type)),
    /// in the order they first appear. A value stays listed when none of
    /// its holders is live any more.
    ///
    /// # Errors
    ///
    /// [`IndexError::NotIndexed`] if `tag` is not opted in.
    pub fn values(&self, tag: &str) -> Result<impl ExactSizeIterator<Item = &str>, IndexError> {
        self.check_opted_in(tag)?;
        Ok(self
            .0
            .entries
            .values(tag)
            .iter()
            .map(|value| value.key.get()))
    }

    /// The entities on which the attribute `tag` has the value `value` now:
    /// the holders whose last line with that value is an Assert, in the
    /// order they first appear.
    ///
    /// `value` is the attribute's payload, its `v`, as your value type
    /// serializes it: a `&str` for a `String` payload, a `&u128` for a
    /// `u128` payload, and so on. It is serialized with serde_json and
    /// compared by its canonical encoding (see
    /// [Values without a value type](Self#values-without-a-value-type)).
    /// To look up by a whole attribute, use
    /// [`holders_of`](Self::holders_of).
    ///
    /// serde_json writes a non-finite float (NaN or an infinity) as `null`,
    /// so `holders("Score", &f64::NAN)` looks up the value `null`.
    ///
    /// # Errors
    ///
    /// [`IndexError::NotIndexed`] if `tag` is not opted in, and
    /// [`IndexError::InvalidValue`] if `value` does not serialize to JSON
    /// with a canonical form ([`InvalidValueReason`](crate::InvalidValueReason)
    /// says why).
    pub fn holders<T: Serialize + ?Sized>(
        &self,
        tag: &str,
        value: &T,
    ) -> Result<impl Iterator<Item = Holder<'_, E>> + '_, IndexError> {
        Ok(self.history(tag, value)?.filter(|holder| holder.live))
    }

    /// Every entity on which the attribute `tag` had the value `value`,
    /// live or not, in the order they first appear. `value` is as for
    /// [`holders`](Self::holders), also for a non-finite float, which looks
    /// up `null`.
    ///
    /// # Errors
    ///
    /// As for [`holders`](Self::holders).
    pub fn history<T: Serialize + ?Sized>(
        &self,
        tag: &str,
        value: &T,
    ) -> Result<impl Iterator<Item = Holder<'_, E>> + '_, IndexError> {
        self.check_opted_in(tag)?;
        let key = value_key(value)?;
        Ok(self.0.entries.holders(tag, &key).iter().map(Holder::of))
    }

    /// [`holders`](Self::holders) of a whole attribute: `attr` serializes as
    /// `{"t": tag, "v": value}`, as a value type with
    /// `#[serde(tag = "t", content = "v")]` does, so
    /// `holders_of(&Track::Isrc(isrc))` is `holders("Isrc", &isrc)`. Other
    /// keys are ignored, and the pair `[tag, value]` works too.
    ///
    /// # Errors
    ///
    /// [`IndexError::NotIndexed`] if the attribute's tag is not opted in,
    /// and [`IndexError::InvalidValue`] if `attr` does not serialize to
    /// such an object, has `t` or `v` twice, or its `v` has no canonical
    /// form.
    pub fn holders_of<A: Serialize + ?Sized>(
        &self,
        attr: &A,
    ) -> Result<impl Iterator<Item = Holder<'_, E>> + '_, IndexError> {
        Ok(self.history_of(attr)?.filter(|holder| holder.live))
    }

    /// [`history`](Self::history) of a whole attribute, as for
    /// [`holders_of`](Self::holders_of).
    ///
    /// # Errors
    ///
    /// As for [`holders_of`](Self::holders_of).
    pub fn history_of<A: Serialize + ?Sized>(
        &self,
        attr: &A,
    ) -> Result<impl Iterator<Item = Holder<'_, E>> + '_, IndexError> {
        let (tag, key) = canon::attribute(&to_json(attr)?).map_err(invalid)?;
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

    /// The number of lines of opted-in attributes indexed.
    pub fn indexed(&self) -> u64 {
        self.0.indexed
    }

    /// The positions of lines that are neither blank, nor indexed, nor of
    /// an attribute that is not opted in: a line of an opted-in attribute
    /// whose entity, attribute, timestamp or operation does not decode,
    /// whose attribute has `t` or `v` twice, or whose value has no
    /// canonical form, a line whose entity does not decode as `E`, or one
    /// that is not a well-formed five-element line. Ascending.
    pub fn skipped(&self) -> &[StreamPosition] {
        &self.0.skipped
    }
}
