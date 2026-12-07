//! The reverse index (VAET): ref target to the referrers and the positions
//! of their lines.

use super::sidecar::{check_entity_type, read_verified, Class, IndexKind, Sidecar};
use super::{IndexError, Opened, Staleness, Update};
use crate::codec::{peek_entity_and_tag_bytes, peek_entity_bytes};
use crate::io::ReadError;
use crate::{Fact, Operation, Owner, RefKind, RefSchema, StreamPosition};
use chrono::{DateTime, Utc};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value as JsonValue};
use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::io::BufReader;
use std::path::{Path, PathBuf};

/// A ref line as the reverse index decodes it: the referring entity, the
/// value, the timestamp (decoded only to check it), the line's provenance
/// (skipped unparsed) and the operation.
#[derive(Deserialize)]
struct RefLineIn<E, V>(
    E,
    V,
    #[expect(dead_code, reason = "decoded only to check it")] DateTime<Utc>,
    IgnoredAny,
    Operation,
);

/// What [`Vaet::classify`](IndexKind::classify) extracts from a ref line.
pub(crate) struct RefLine<E, V: RefSchema<E>> {
    source: E,
    target: E,
    attr: V::Attr,
    value: V,
    op: Operation,
}

/// One referrer of a target: an entity and a ref value on it, with the
/// positions of its lines and whether the value is live (ADR-001: the last
/// line is an Assert). Stored as `[source, value, live, [position, ..]]`.
#[derive(Debug)]
pub(crate) struct RefEntry<E, V: RefSchema<E>> {
    source: E,
    value: V,
    /// Derived from `value`; not stored.
    attr: V::Attr,
    live: bool,
    positions: Vec<StreamPosition>,
}

impl<E: Clone, V: RefSchema<E> + Clone> Clone for RefEntry<E, V> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            value: self.value.clone(),
            attr: self.attr,
            live: self.live,
            positions: self.positions.clone(),
        }
    }
}

/// `attr` is derived from `value`, so it is not compared.
impl<E: PartialEq, V: RefSchema<E> + PartialEq> PartialEq for RefEntry<E, V> {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
            && self.value == other.value
            && self.live == other.live
            && self.positions == other.positions
    }
}

impl<E: Serialize, V: RefSchema<E> + Serialize> Serialize for RefEntry<E, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (&self.source, &self.value, self.live, &self.positions).serialize(serializer)
    }
}

/// The entries of a reverse index: each target's referrers, targets in
/// first-appearance order and each target's referrers in the order they
/// first appear. Stored as `[[target, [referrer, ..]], ..]`.
pub(crate) struct Vaet<E, V: RefSchema<E>> {
    targets: Vec<(E, Vec<RefEntry<E, V>>)>,
    /// Target to its slot in `targets`.
    slot: HashMap<E, usize>,
    /// `(target slot, source, attribute)` to the referrers of that target
    /// with that source and attribute. The values among them are compared
    /// with `==`, so `V` needs only `Eq`, as in [`RefIndex`](crate::RefIndex).
    by_ref: HashMap<(usize, E, V::Attr), Vec<usize>>,
}

impl<E, V: RefSchema<E>> Default for Vaet<E, V> {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            slot: HashMap::new(),
            by_ref: HashMap::new(),
        }
    }
}

impl<E: Clone, V: RefSchema<E> + Clone> Clone for Vaet<E, V> {
    fn clone(&self) -> Self {
        Self {
            targets: self.targets.clone(),
            slot: self.slot.clone(),
            by_ref: self.by_ref.clone(),
        }
    }
}

/// `slot` and `by_ref` are derived from `targets`, so only `targets` is
/// compared.
impl<E: PartialEq, V: RefSchema<E> + PartialEq> PartialEq for Vaet<E, V> {
    fn eq(&self, other: &Self) -> bool {
        self.targets == other.targets
    }
}

impl<E: Eq, V: RefSchema<E> + Eq> Eq for Vaet<E, V> {}

impl<E: Serialize, V: RefSchema<E> + Serialize> Serialize for Vaet<E, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.targets.serialize(serializer)
    }
}

impl<E: Eq + Hash, V: RefSchema<E>> Vaet<E, V> {
    fn referrers<Q>(&self, target: &Q) -> &[RefEntry<E, V>]
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.slot
            .get(target)
            .map_or(&[], |&slot| self.targets[slot].1.as_slice())
    }
}

/// The reverse index's header fields.
#[derive(Serialize)]
pub(crate) struct VaetHeader {
    entity_type: &'static str,
    value_type: &'static str,
    ref_tags: Vec<&'static str>,
    schema_version: u32,
}

/// `V::REF_TAGS`, sorted and without duplicates.
fn ref_tags<E, V: RefSchema<E>>() -> Vec<&'static str> {
    let mut tags = V::REF_TAGS.to_vec();
    tags.sort_unstable();
    tags.dedup();
    tags
}

/// Check that the header field `field` is `expected`. A missing field is
/// [`IndexError::NotAnIndex`], another value [`IndexError::HeaderMismatch`].
fn check_field(
    header: &Map<String, JsonValue>,
    field: &'static str,
    expected: JsonValue,
) -> Result<(), IndexError> {
    let found = header.get(field).ok_or(IndexError::NotAnIndex)?;
    if *found == expected {
        return Ok(());
    }
    let text = |value: &JsonValue| match (value, &expected) {
        (JsonValue::String(s), JsonValue::String(_)) => s.clone(),
        _ => value.to_string(),
    };
    Err(IndexError::HeaderMismatch {
        field,
        found: text(found),
        expected: text(&expected),
    })
}

impl<E, V> IndexKind for Vaet<E, V>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
    V: RefSchema<E> + Serialize + DeserializeOwned + Eq + Clone,
{
    const FORMAT: &'static str = "stainless-facts/reverse-index";
    const VERSION: u64 = 1;
    const SUFFIX: &'static str = ".vaet";

    type Header = VaetHeader;
    #[allow(clippy::type_complexity)]
    type Stored = Vec<(E, Vec<(E, V, bool, Vec<StreamPosition>)>)>;
    type Line = RefLine<E, V>;

    fn header() -> VaetHeader {
        VaetHeader {
            entity_type: std::any::type_name::<E>(),
            value_type: std::any::type_name::<V>(),
            ref_tags: ref_tags::<E, V>(),
            schema_version: V::SCHEMA_VERSION,
        }
    }

    /// The entity type as for the entity index
    /// ([`IndexError::EntityTypeMismatch`]), then the value type, the ref
    /// tags and the schema version ([`IndexError::HeaderMismatch`]).
    fn check_header(header: &Map<String, JsonValue>) -> Result<(), IndexError> {
        check_entity_type::<E>(header)?;
        check_field(header, "value_type", std::any::type_name::<V>().into())?;
        check_field(header, "ref_tags", ref_tags::<E, V>().into())?;
        check_field(header, "schema_version", V::SCHEMA_VERSION.into())
    }

    fn from_stored(stored: Self::Stored) -> Result<Self, IndexError> {
        let mut index = Self::default();
        for (target, referrers) in stored {
            let slot = index.targets.len();
            if index.slot.insert(target.clone(), slot).is_some() {
                return Err(IndexError::DuplicateEntity);
            }
            let mut entries: Vec<RefEntry<E, V>> = Vec::with_capacity(referrers.len());
            for (source, value, live, positions) in referrers {
                let attr = match value.ref_target() {
                    Some((attr, to)) if *to == target => attr,
                    _ => {
                        return Err(IndexError::Inconsistent(
                            "value does not refer to its target",
                        ))
                    }
                };
                let same = index
                    .by_ref
                    .entry((slot, source.clone(), attr))
                    .or_default();
                if same.iter().any(|&i| entries[i].value == value) {
                    return Err(IndexError::Inconsistent(
                        "referrer listed twice under one target",
                    ));
                }
                same.push(entries.len());
                entries.push(RefEntry {
                    source,
                    value,
                    attr,
                    live,
                    positions,
                });
            }
            index.targets.push((target, entries));
        }
        Ok(index)
    }

    /// A line whose tag is not one of `V::REF_TAGS` is irrelevant, without
    /// decoding more than its entity and tag. A ref-tagged line is decoded
    /// (entity, value, timestamp and operation): if that fails it is
    /// skipped, and otherwise it is indexed if its value is a ref and
    /// irrelevant if not. A line whose entity does not decode as `E`, or
    /// that is not a well-formed five-element line, is skipped.
    ///
    /// A line whose attribute has no string tag but whose entity decodes is
    /// decoded whole too, since `V` may still accept its attribute (serde's
    /// adjacently tagged enums also accept the sequence form `[tag,
    /// content]`, and so does [`Attr<V>`](crate::Attr), and with it
    /// [`RefIndex`](crate::RefIndex)): it is indexed if it decodes to a
    /// ref, and irrelevant otherwise, also if it does not decode, as it is
    /// then not an open fact either.
    fn classify(line: &[u8]) -> Class<RefLine<E, V>> {
        match peek_entity_and_tag_bytes::<E>(line) {
            Ok((_, tag)) if !V::REF_TAGS.iter().any(|&t| t == tag.as_ref()) => Class::Irrelevant,
            Ok(_) => decode_ref_line(line).unwrap_or(Class::Skipped),
            Err(_) if peek_entity_bytes::<E>(line).is_ok() => {
                decode_ref_line(line).unwrap_or(Class::Irrelevant)
            }
            Err(_) => Class::Skipped,
        }
    }

    fn apply(&mut self, at: StreamPosition, line: RefLine<E, V>) {
        let RefLine {
            source,
            target,
            attr,
            value,
            op,
        } = line;
        let slot = match self.slot.get(&target) {
            Some(&slot) => slot,
            None => {
                let slot = self.targets.len();
                self.slot.insert(target.clone(), slot);
                self.targets.push((target, Vec::new()));
                slot
            }
        };
        let live = op == Operation::Assert;
        let referrers = &mut self.targets[slot].1;
        let same = self.by_ref.entry((slot, source.clone(), attr)).or_default();
        match same.iter().find(|&&i| referrers[i].value == value) {
            Some(&i) => {
                let entry = &mut referrers[i];
                entry.positions.push(at);
                entry.live = live;
            }
            None => {
                same.push(referrers.len());
                referrers.push(RefEntry {
                    source,
                    value,
                    attr,
                    live,
                    positions: vec![at],
                });
            }
        }
    }

    fn check_entries(&self, end: StreamPosition) -> Result<HashSet<StreamPosition>, &'static str> {
        let mut indexed = HashSet::new();
        for (_, referrers) in &self.targets {
            if referrers.is_empty() {
                return Err("empty referrer list");
            }
            for entry in referrers {
                let positions = &entry.positions;
                let last = positions.last().ok_or("empty positions list")?;
                if !positions.windows(2).all(|w| w[0] < w[1]) {
                    return Err("positions not strictly ascending");
                }
                if *last >= end {
                    return Err("position at or past end");
                }
                for &position in positions {
                    if !indexed.insert(position) {
                        return Err("position under two referrers");
                    }
                }
            }
        }
        Ok(indexed)
    }

    fn rechecked(at: StreamPosition) -> Staleness {
        Staleness::SchemaChanged { at }
    }
}

/// Decode `line` whole (entity, value, timestamp and operation): indexed if
/// its value is a ref, irrelevant if not, and `None` if it does not decode.
fn decode_ref_line<E, V>(line: &[u8]) -> Option<Class<RefLine<E, V>>>
where
    E: DeserializeOwned + Clone,
    V: RefSchema<E> + DeserializeOwned,
{
    let RefLineIn::<E, V>(source, value, _, _, op) =
        serde_json::from_slice(line.trim_ascii()).ok()?;
    Some(match value.ref_target() {
        Some((attr, target)) => {
            let target = target.clone();
            Class::Indexed(RefLine {
                source,
                target,
                attr,
                value,
                op,
            })
        }
        None => Class::Irrelevant,
    })
}

/// One line [`ReverseIndex::read_referrers`] expects: the referrer it is
/// listed for, and, for the referrer's last line, the operation its
/// liveness was derived from.
struct Expected<'a, E, V: RefSchema<E>> {
    entry: &'a RefEntry<E, V>,
    last_op: Option<Operation>,
}

/// Decode `line`, which the index lists as `expected`. `Ok(None)` if the
/// line no longer matches: its source or value differ, or, for the last
/// line, its operation, whether it decodes or, if it does not, its ref
/// part decodes to others or not at all. A line whose ref part still
/// matches but that does not decode (its provenance is not an `S`) is an
/// inner [`ReadError::Deserialization`].
fn decode_referrer<E, V, S>(
    line: &[u8],
    expected: &Expected<'_, E, V>,
) -> Result<Option<Fact<E, V, S>>, ReadError>
where
    E: DeserializeOwned + Eq,
    V: RefSchema<E> + DeserializeOwned + Eq,
    S: DeserializeOwned,
{
    let matches = |source: &E, value: &V, op: Operation| {
        *source == expected.entry.source
            && *value == expected.entry.value
            && expected.last_op.is_none_or(|last| last == op)
    };
    match Fact::<E, V, S>::decode_bytes(line) {
        Ok(fact) if matches(fact.entity(), fact.value(), fact.operation()) => Ok(Some(fact)),
        Ok(_) => Ok(None),
        Err(e) => match serde_json::from_slice::<RefLineIn<E, V>>(line.trim_ascii()) {
            Ok(RefLineIn(s, v, _, _, op)) if matches(&s, &v, op) => {
                Err(ReadError::Deserialization(e))
            }
            _ => Ok(None),
        },
    }
}

/// One referrer of a target, as listed by [`ReverseIndex::refs_to`] and
/// [`ReverseIndex::ref_history`]: an entity with a ref value to the target.
///
/// The identity of a referrer is `(source, value)`, as in ADR-001, so one
/// source can refer to the same target through several values (for
/// example two ref attributes, or two payloads of one attribute), each a
/// referrer of its own.
///
/// New fields may be added in minor releases: read the fields directly, or
/// use `..` when destructuring. `Referrer` is `Copy` and stays `Copy`: any
/// field added later will be `Copy` too.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Referrer<'a, E, V: RefSchema<E>> {
    /// The entity carrying the ref value.
    pub source: &'a E,
    /// The ref attribute, from [`RefSchema::ref_target`].
    pub attr: V::Attr,
    /// Whether the attribute is a plain or a component ref, from
    /// [`RefSchema::kind`].
    pub kind: RefKind,
    /// The ref value.
    pub value: &'a V,
    /// Whether the value is live on the source: the last line with this
    /// source and value is an Assert.
    pub live: bool,
    /// The positions of the lines with this source and value, ascending.
    pub positions: &'a [StreamPosition],
}

impl<E, V: RefSchema<E>> Clone for Referrer<'_, E, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E, V: RefSchema<E>> Copy for Referrer<'_, E, V> {}

impl<'a, E, V: RefSchema<E>> Referrer<'a, E, V> {
    fn of(entry: &'a RefEntry<E, V>) -> Self {
        Self {
            source: &entry.source,
            attr: entry.attr,
            kind: V::kind(entry.attr),
            value: &entry.value,
            live: entry.live,
            positions: &entry.positions,
        }
    }
}

/// The referrers of each ref target in a fact stream: Datomic's VAET
/// index, for refs only.
///
/// For every line whose value is a ref ([`RefSchema::ref_target`] is
/// `Some`), the index records the target, the referring entity (the
/// line's entity, called the *source*) and the value, with the positions of
/// the lines that have them. Plain refs and component refs are both
/// indexed. Each referrer keeps its own liveness (ADR-001): it is live iff
/// its last line is an Assert, so [`refs_to`](Self::refs_to) answers for the
/// current state from memory. Referrers that are no longer live are kept,
/// so [`ref_history`](Self::ref_history) gives every referrer ever seen,
/// and [`read_referrers`](Self::read_referrers) reads their lines.
///
/// Targets are kept in the order they first appear in the stream, and each
/// target's referrers in the order they first appear. Values are compared
/// with `V`'s `Eq`, like [`RefIndex`](crate::RefIndex), so `V` need not be
/// `Hash`.
///
/// # Classifying lines
///
/// Only the entity and the attribute's tag of each line are decoded first
/// ([`peek_entity_and_tag`](crate::peek_entity_and_tag)). A line whose tag
/// is not in [`RefSchema::REF_TAGS`] is skipped over without decoding more.
/// A ref-tagged line is decoded, entity, value, timestamp and operation; if
/// that fails, it is recorded in [`skipped`](Self::skipped). So refs inside
/// attributes this reader does not know ([`Attr::Unknown`](crate::Attr))
/// are invisible, as for [`RefIndex`](crate::RefIndex). A line whose entity
/// does not decode as `E`, or that is not a well-formed five-element line,
/// is skipped too. An attribute without a string tag, such as the sequence
/// form `["Part", 10]` that serde's adjacently tagged enums also accept, is
/// decoded whole and indexed if it is a ref, as
/// [`RefIndex`](crate::RefIndex) would see it.
///
/// So [`owner`](Self::owner) agrees with
/// [`RefIndex::owner`](crate::RefIndex::owner) over a fold of every line
/// whose entity, value, timestamp and operation decode; the provenance is
/// never decoded. A ref whose tag is missing from
/// [`RefSchema::REF_TAGS`] is invisible to the index until the tags are
/// fixed, which then rebuilds it (the sidecar records them): check them
/// with [`assert_ref_schema!`](crate::assert_ref_schema).
///
/// # Staleness and schema changes
///
/// The stream is checked as for an [`EntityIndex`](crate::EntityIndex) (see
/// [Staleness](crate::index#staleness)). The sidecar also records the value
/// type (by [`std::any::type_name`]), the sorted ref tags and
/// [`RefSchema::SCHEMA_VERSION`]; a sidecar for others is not loaded
/// ([`IndexError::HeaderMismatch`]), so
/// [`open_or_build`](Self::open_or_build) rebuilds. The first
/// [`update`](Self::update) after a [`load`](Self::load) also re-checks the
/// skipped lines: if one now classifies, the index is rebuilt with
/// [`Staleness::SchemaChanged`]. So a changed payload is caught without a
/// version bump.
///
/// Two indexes are equal when they have the same targets, referrers,
/// skipped lines, count, end and anchor.
///
/// # Example
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use stainless_facts::{
///     Fact, FactStreamWriter, Operation, Owner, RefKind, RefSchema, ReverseIndex,
/// };
///
/// #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// #[serde(tag = "t", content = "v")]
/// enum Value {
///     Title(String),
///     // A setlist owns its entries (a component ref).
///     Entry(u64),
///     // An entry refers to a track (a plain ref).
///     Track(u64),
/// }
///
/// #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
/// enum Ref {
///     Entry,
///     Track,
/// }
///
/// impl RefSchema<u64> for Value {
///     type Attr = Ref;
///     const REF_TAGS: &'static [&'static str] = &["Entry", "Track"];
///     fn ref_target(&self) -> Option<(Ref, &u64)> {
///         match self {
///             Value::Entry(id) => Some((Ref::Entry, id)),
///             Value::Track(id) => Some((Ref::Track, id)),
///             Value::Title(_) => None,
///         }
///     }
///     fn kind(attr: Ref) -> RefKind {
///         match attr {
///             Ref::Entry => RefKind::Component,
///             Ref::Track => RefKind::Ref,
///         }
///     }
/// }
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("facts.stream");
/// let fact = |e, v, op| Fact::new(e, v, "2024-01-01T00:00:00Z".parse().unwrap(), "me".to_owned(), op);
/// FactStreamWriter::open(&path)?.write_batch(&[
///     fact(7, Value::Title("Song".into()), Operation::Assert),
///     fact(21, Value::Track(7), Operation::Assert),
///     fact(1, Value::Entry(21), Operation::Assert),
///     fact(22, Value::Track(7), Operation::Assert),
///     fact(22, Value::Track(7), Operation::Retract),
/// ])?;
///
/// // Load the sidecar and bring it up to date, or build it.
/// let (index, _) = ReverseIndex::<u64, Value>::open_or_build(&path)?;
///
/// // Who refers to track 7 now, and who ever did.
/// let now: Vec<u64> = index.refs_to(&7).map(|r| *r.source).collect();
/// assert_eq!(now, [21]);
/// assert_eq!(index.ref_history(&7).count(), 2);
/// // Who owns entry 21.
/// assert_eq!(index.owner(&21), Owner::One(&1));
///
/// // The lines themselves, in log order.
/// let lines = index.read_referrers::<String, _>(&path, &7)?;
/// assert_eq!(lines.len(), 3);
/// assert_eq!(lines[2].as_ref().unwrap().operation(), Operation::Retract);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct ReverseIndex<E, V: RefSchema<E>>(pub(super) Sidecar<Vaet<E, V>>);

impl<E: PartialEq, V: RefSchema<E> + PartialEq> PartialEq for ReverseIndex<E, V> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<E: Eq, V: RefSchema<E> + Eq> Eq for ReverseIndex<E, V> {}

impl<E: fmt::Debug, V: RefSchema<E> + fmt::Debug> fmt::Debug for ReverseIndex<E, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let index = &self.0;
        f.debug_struct("ReverseIndex")
            .field("targets", &index.entries.targets)
            .field("end", &index.end)
            .field("anchor", &index.anchor)
            .field("indexed", &index.indexed)
            .field("skipped", &index.skipped)
            .field("skipped_verified", &index.skipped_verified)
            .finish()
    }
}

impl<E, V> ReverseIndex<E, V>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
    V: RefSchema<E> + Serialize + DeserializeOwned + Eq + Clone,
{
    /// Index the whole stream at `stream`. A missing stream is indexed as
    /// empty.
    pub fn build(stream: impl AsRef<Path>) -> Result<Self, IndexError> {
        Sidecar::build(stream.as_ref()).map(Self)
    }

    /// The sidecar path for `stream`: its path with `.vaet` appended, so
    /// `facts.stream` has the sidecar `facts.stream.vaet` in the same
    /// directory.
    pub fn sidecar_path(stream: impl AsRef<Path>) -> PathBuf {
        Sidecar::<Vaet<E, V>>::sidecar_path(stream.as_ref())
    }

    /// Load an index saved with [`save`](Self::save).
    ///
    /// The stream is not checked here; the next [`update`](Self::update)
    /// or [`read_referrers`](Self::read_referrers) checks it. The first
    /// `update` after a load also re-checks the skipped lines, in case `V`
    /// changed so that they now decode (see [`Staleness::SchemaChanged`]).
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
    /// another value type, other ref tags or another schema version,
    /// [`IndexError::DuplicateEntity`] if it lists a target twice, and
    /// [`IndexError::Inconsistent`] if the fields contradict each other:
    /// each referrer's value must refer to its target and be listed once
    /// under it, each target must have a referrer, each referrer's
    /// positions must be non-empty, strictly ascending and before `end`, no
    /// position may be under two referrers, `indexed` must equal the number
    /// of positions, the skipped positions must be strictly ascending,
    /// before `end` and not indexed, and the anchor must cover
    /// `min(end, 4096)` bytes.
    pub fn load(sidecar: impl AsRef<Path>) -> Result<Self, IndexError> {
        Sidecar::load(sidecar.as_ref()).map(Self)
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
    /// for another value type, other ref tags or another schema version),
    /// then save if the index changed and the stream exists.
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

    /// The targets, in the order they first appear in the stream. A
    /// target stays listed when none of its referrers is live any more.
    pub fn targets(&self) -> impl ExactSizeIterator<Item = &E> {
        self.0.entries.targets.iter().map(|(target, _)| target)
    }

    /// The live referrers of `target`: those whose last line is an Assert,
    /// in the order they first appear. Empty for a target that is not in
    /// the index.
    pub fn refs_to<Q>(&self, target: &Q) -> impl Iterator<Item = Referrer<'_, E, V>> + '_
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.ref_history(target).filter(|referrer| referrer.live)
    }

    /// Every referrer of `target` the index has seen, live or not, in the
    /// order they first appear. Empty for a target that is not in the
    /// index.
    pub fn ref_history<Q>(&self, target: &Q) -> impl Iterator<Item = Referrer<'_, E, V>> + '_
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.0.entries.referrers(target).iter().map(Referrer::of)
    }

    /// The owner of `child` through live component refs: the sources of the
    /// live [`RefKind::Component`] referrers of `child`, each once, sorted
    /// by `E`.
    ///
    /// It agrees with [`RefIndex::owner`](crate::RefIndex::owner) over a
    /// fold of every line of the stream (up to [`end`](Self::end)) whose
    /// entity, value, timestamp and operation decode. The provenance `S` is
    /// not decoded, as for the [`EntityIndex`](crate::EntityIndex), so a
    /// line whose provenance a reader's `S` rejects still counts here.
    ///
    /// This holds only if [`RefSchema::REF_TAGS`] lists the tag of every
    /// ref attribute: refs whose tag is missing are invisible to the index
    /// until it is fixed (the sidecar records the tags, so fixing them
    /// rebuilds it). Check the schema with
    /// [`assert_ref_schema!`](crate::assert_ref_schema) in a unit test.
    pub fn owner<Q>(&self, child: &Q) -> Owner<'_, E>
    where
        E: Borrow<Q> + Ord,
        Q: Hash + Eq + ?Sized,
    {
        let mut owners: Vec<&E> = self
            .refs_to(child)
            .filter(|referrer| referrer.kind == RefKind::Component)
            .map(|referrer| referrer.source)
            .collect();
        owners.sort_unstable();
        owners.dedup();
        match owners.len() {
            0 => Owner::Orphan,
            1 => Owner::One(owners[0]),
            _ => Owner::Conflicted(owners),
        }
    }

    /// Read the lines of every referrer of `target` from `stream`, live or
    /// not, in log order: fold them, or filter by
    /// [`refs_to`](Self::refs_to), to get the current state.
    ///
    /// The stream is opened once, checked to still match the index (see
    /// [Staleness](crate::index#staleness)), and read at the referrers'
    /// positions. Lines appended after [`end`](Self::end) are not
    /// included; call [`update`](Self::update) first to include them.
    ///
    /// Each line read is checked to still have its referrer's source and
    /// value, the last line of each referrer to still have the operation
    /// its [`live`](Referrer::live) flag was derived from, and each position
    /// to still be the start of a line, which catches a line rewritten in
    /// place before the anchor window. So the only inner error is
    /// [`ReadError::Deserialization`], for a line that still matches but
    /// whose provenance does not decode as `S`.
    ///
    /// # Errors
    ///
    /// [`IndexError::Stale`] if the stream no longer matches the index
    /// ([`Staleness::Moved`] if a line read no longer has its referrer's
    /// source and value, a referrer's last line no longer has its
    /// operation, or a position is no longer a line start), and
    /// [`IndexError::Io`] if it cannot be read.
    // The nested result is the point: outer for the stream, inner per line.
    #[allow(clippy::type_complexity)]
    pub fn read_referrers<S, Q>(
        &self,
        stream: impl AsRef<Path>,
        target: &Q,
    ) -> Result<Vec<Result<Fact<E, V, S>, ReadError>>, IndexError>
    where
        E: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        S: DeserializeOwned,
    {
        let Some(file) = self.0.open_checked(stream.as_ref())? else {
            // Not stale, so the index is empty too.
            return Ok(Vec::new());
        };
        let mut lines: Vec<(StreamPosition, Expected<'_, E, V>)> = self
            .0
            .entries
            .referrers(target)
            .iter()
            .flat_map(|entry| {
                let last = entry.positions.len() - 1;
                let last_op = if entry.live {
                    Operation::Assert
                } else {
                    Operation::Retract
                };
                entry.positions.iter().enumerate().map(move |(i, &at)| {
                    let last_op = (i == last).then_some(last_op);
                    (at, Expected { entry, last_op })
                })
            })
            .collect();
        // Positions are unique, so this is the log order.
        lines.sort_unstable_by_key(|&(at, _)| at);
        let (positions, expected): (Vec<StreamPosition>, Vec<_>) = lines.into_iter().unzip();
        // `verify` is called in position order, but not for a position that
        // is not a line start. Such a position fails the whole read with
        // `Moved` at itself, before any later position, so the lines after
        // it, which `expected` may then no longer line up with, never
        // decide the result.
        let mut expected = expected.iter();
        let mut reader = BufReader::new(file);
        read_verified(&mut reader, &positions, |line| match expected.next() {
            Some(expected) => decode_referrer(line, expected),
            None => Ok(None),
        })
    }

    /// Just past the last complete line indexed: where the next
    /// [`update`](Self::update) continues.
    pub fn end(&self) -> StreamPosition {
        self.0.end
    }

    /// The number of ref lines indexed.
    pub fn indexed(&self) -> u64 {
        self.0.indexed
    }

    /// The positions of lines that are neither blank, nor indexed, nor
    /// known not to be refs: a ref-tagged line that does not decode with
    /// `V` (or whose timestamp or operation does not decode), a line whose
    /// entity does not decode as `E`, or one that is not a well-formed
    /// five-element line. Ascending.
    pub fn skipped(&self) -> &[StreamPosition] {
        &self.0.skipped
    }
}
