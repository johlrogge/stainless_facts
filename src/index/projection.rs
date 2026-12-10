//! Checkpointed projections (ADR-007): a fold of a fact stream, saved
//! next to it and resumed from where it stopped.
//!
//! A [`Checkpointable`] is a fold over the [`OpenFact`]s of a stream.
//! [`Checkpointed`] drives it with the sidecar machinery the indexes use:
//! the anchor check, incremental updates, atomic saves, and the
//! schema-evolution checks that keep a resumed fold equal to a fresh one.

use super::attr_line::{check_retagged, is_retagged, serialized_tag, DecodeFields, TypeFields};
use super::sidecar::{check_field, with_suffix, Class, IndexKind, Replace, Sidecar};
use super::{IndexError, Opened, Staleness, Update};
use crate::folding::{
    FoldKey, FoldPolicy, Folding, FoldingAggregates, FoldingAggregatesCheckpoint, FoldingCheckpoint,
};
use crate::refs::RefSchema;
use crate::{
    aggregate_open_facts_into, Attr, Fact, FactAggregator, OpenFact, SchemaVersion, StreamPosition,
};
use serde::de::{DeserializeOwned, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value as JsonValue};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::marker::PhantomData;
use std::ops::Deref;
use std::path::{Path, PathBuf};

/// A fold of a fact stream that [`Checkpointed`] can save and resume: the
/// public face of a checkpoint (ADR-007).
///
/// A checkpointable fold (a *projection*) sees every fact an
/// [`OpenFact<E, V, S>`] reader accepts, in log order, through
/// [`observe`](Self::observe). It starts from [`origin`](Self::origin),
/// is saved by [`serialize_checkpoint`](Self::serialize_checkpoint) (by
/// default its `Serialize`), is read back as its
/// [`Checkpoint`](Self::Checkpoint), and comes back with
/// [`resume`](Self::resume).
/// `Checkpointed` decides when to start over, resume or replay: you write
/// the fold only.
///
/// Ready-made: [`Aggregates`] (any [`FactAggregator`]), [`Folding`] and
/// [`FoldingAggregates`]. Each takes a [`CheckpointId`] in its
/// configuration, so every use has its own file and version.
///
/// # Name and version
///
/// The checkpoint's file is `<stream>.proj.<name>`, and its name and
/// version are recorded in it. They are [`name`](Self::name) and
/// [`version`](Self::version) of the configuration, which give
/// [`NAME`](Self::NAME) and [`VERSION`](Self::VERSION) unless overridden:
/// override them when one type serves several projections of a stream,
/// as the ready-made ones do.
///
/// # Your side of the contract
///
/// `Checkpointed` guarantees, for every projection that keeps this
/// contract, the laws of ADR-007:
///
/// 1. **Split:** opening a checkpoint saved after any prefix of the stream
///    and updating to the end equals a cold build.
/// 2. **Reader:** a cold build equals [`origin`](Self::origin) folded over
///    every fact an `OpenFact` reader accepts, in log order.
/// 3. **Rebuild:** after the stream was truncated or replaced, the
///    projection's name, version or types changed, the file was torn, or
///    a newly known variant appears, the result equals law 2.
/// 4. **Idempotent:** an update with no new lines changes nothing and
///    saves nothing.
/// 5. **Snapshot:** an update takes the stream's length when it starts and
///    reads the complete lines that start before it. A line that starts
///    at or after that length (appended during the update) is left to the
///    next update; a line that starts before it is read if its `'\n'` is
///    there when the update reaches it, even if it was written during the
///    update, and left to the next update otherwise.
///
/// They hold only if:
///
/// - [`observe`](Self::observe) is deterministic and depends only on the
///   facts and their order: no wall clock, no randomness, no `HashMap`
///   iteration order leaking into the state;
/// - `resume(deserialize(serialize_checkpoint(p)), config)` behaves like
///   `p`: it observes the next facts exactly as `p` would. Mind values of `V` or
///   [`Attr<V>`] kept in the state: an unknown attribute whose `v` had a
///   duplicate key serializes like the known value without it, so an
///   `Attr<V>` does not always read back as itself. Keep whether a value
///   was known (as [`Folding`] does), or the line's text;
/// - the version is bumped whenever what `observe` does with a fact
///   changes, or the configuration is changed in a way that changes it
///   (the configuration is not saved, so a checkpoint made under another
///   configuration cannot be told apart);
/// - the name is unique among the projections of one stream (it names
///   the file), also when compared without case on a file system that
///   ignores it (macOS and Windows by default), where names that differ
///   only in case name one file.
///
/// [`projection_laws`](super::projection_laws) checks the laws for your
/// projection over a stream you give it; use it in your tests. It
/// compares states as `serialize_checkpoint` writes them, so it also needs
/// that to be deterministic: serialize maps in a fixed order (sorted, or
/// as a list in an order the facts decide).
///
/// # Schema evolution
///
/// The checkpoint records the name, the version, the type names of `E`,
/// `V`, `S`, the projection and its [`Checkpoint`](Self::Checkpoint),
/// [`SchemaVersion::SCHEMA_VERSION`] of `V` and how this crate decodes a
/// line, and is rebuilt when any differ. It also records the lines the
/// reader rejected, the lines it read as attributes `V` does not know, and
/// the lines it read as a known value under another tag than the line's
/// own `t` (through an alias, or a catch-all variant such as
/// `#[serde(other)]`); if one of them reads differently after a load (no
/// longer rejected, no longer unknown, no longer under another tag), the
/// checkpoint is rebuilt ([`Staleness::SchemaChanged`]). So adding a
/// variant to `V` needs no version bump, with or without a catch-all. A
/// change that no recorded line reveals needs a bump of the version or of
/// `V::SCHEMA_VERSION`: a payload that still decodes but means something
/// else, an alias removed, a stricter `Deserialize`, or a variant added to
/// a `V` whose catch-all serializes the line's own tag back (an untagged
/// variant holding the whole attribute), which reads a new attribute as
/// known under its own tag before and after.
///
/// # Example
///
/// The number of facts per entity, checkpointed:
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use stainless_facts::index::{Checkpointable, Checkpointed};
/// use stainless_facts::{Fact, FactStreamWriter, OpenFact, Operation, SchemaVersion};
/// use std::collections::BTreeMap;
///
/// #[derive(Debug, Clone, Serialize, Deserialize)]
/// #[serde(tag = "t", content = "v")]
/// enum Track {
///     Title(String),
/// }
///
/// impl SchemaVersion for Track {}
///
/// /// Facts per entity. A `BTreeMap`, so it serializes in a fixed order.
/// #[derive(Default, Serialize, Deserialize)]
/// struct Counts(BTreeMap<u64, u64>);
///
/// impl Checkpointable<u64, Track, String> for Counts {
///     type Checkpoint = Counts;
///     type Config = ();
///     const NAME: &'static str = "counts";
///     const VERSION: u32 = 1;
///
///     fn origin((): ()) -> Self {
///         Counts::default()
///     }
///     fn resume(checkpoint: Counts, (): ()) -> Self {
///         checkpoint
///     }
///     fn observe(&mut self, fact: OpenFact<u64, Track, String>) {
///         *self.0.entry(*fact.entity()).or_default() += 1;
///     }
/// }
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("facts.stream");
/// let at = "2024-01-01T00:00:00Z".parse()?;
/// let fact = |e: u64, title: &str| {
///     Fact::new(e, Track::Title(title.into()), at, "me".to_owned(), Operation::Assert)
/// };
/// let mut writer = FactStreamWriter::open(&path)?;
/// writer.write_batch(&[fact(1, "Song"), fact(2, "Other"), fact(1, "Song (live)")])?;
///
/// // Built from the stream and saved to `facts.stream.proj.counts`.
/// let (counts, _) = Checkpointed::<Counts, u64, Track, String>::open_or_build(&path, ())?;
/// assert_eq!(counts.get().0[&1], 2);
///
/// // Later: loaded, and only the new line is read.
/// writer.write_batch(&[fact(2, "Other (remix)")])?;
/// let (counts, _) = Checkpointed::<Counts, u64, Track, String>::open_or_build(&path, ())?;
/// assert_eq!(counts.get().0[&2], 2);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub trait Checkpointable<E, V, S>: Serialize + Sized {
    /// What [`serialize_checkpoint`](Self::serialize_checkpoint) writes
    /// (by default, what `Self` serializes as): the saved state, read back
    /// for [`resume`](Self::resume). Often `Self`.
    type Checkpoint: DeserializeOwned;

    /// The runtime configuration the fold needs, such as a
    /// [`FoldPolicy`]; `()` if none. It is not saved: pass the same one
    /// every time, or bump the version.
    type Config: Clone;

    /// The projection's stable name, unless [`name`](Self::name) is
    /// overridden. It names the file (`<stream>.proj.<NAME>`) and is
    /// recorded in it, so keep it unique among the projections of one
    /// stream. Only ASCII letters, digits, `-`, `_` and `.` are allowed,
    /// not first `.`, at most 255 bytes ([`IndexError::InvalidName`]).
    const NAME: &'static str;

    /// The version of the fold's logic, unless [`version`](Self::version)
    /// is overridden, recorded in the file: bump it when what
    /// [`observe`](Self::observe) does with a fact changes, and a saved
    /// checkpoint is rebuilt rather than resumed.
    const VERSION: u32;

    /// The name under `config`: [`NAME`](Self::NAME) by default.
    fn name(config: &Self::Config) -> Cow<'static, str> {
        let _ = config;
        Cow::Borrowed(Self::NAME)
    }

    /// The version under `config`: [`VERSION`](Self::VERSION) by default.
    fn version(config: &Self::Config) -> u32 {
        let _ = config;
        Self::VERSION
    }

    /// The projection of an empty stream.
    fn origin(config: Self::Config) -> Self;

    /// The projection a checkpoint describes, as written by
    /// [`serialize_checkpoint`](Self::serialize_checkpoint) for a
    /// projection with the same configuration.
    fn resume(checkpoint: Self::Checkpoint, config: Self::Config) -> Self;

    /// Observe one fact, in log order. The fact is yours: keep its parts
    /// without cloning them.
    fn observe(&mut self, fact: OpenFact<E, V, S>);

    /// Write the state a checkpoint saves, read back as a
    /// [`Checkpoint`](Self::Checkpoint): by default, `Self` as it
    /// serializes. Override it to save less than `Self`'s own `Serialize`
    /// writes, such as nothing of what [`resume`](Self::resume) would
    /// discard anyway. Write the same bytes for the same state. What it
    /// leaves out is neither saved nor compared by
    /// [`check_laws`](super::projection_laws::check_laws).
    ///
    /// # Errors
    ///
    /// What `serializer` fails with.
    fn serialize_checkpoint<Ser: Serializer>(
        &self,
        serializer: Ser,
    ) -> Result<Ser::Ok, Ser::Error> {
        self.serialize(serializer)
    }
}

/// `P` as its [`Checkpointable::serialize_checkpoint`] writes it.
pub(crate) struct AsCheckpoint<'a, P, E, V, S>(&'a P, PhantomData<Types<E, V, S>>);

impl<'a, P, E, V, S> AsCheckpoint<'a, P, E, V, S> {
    pub(crate) fn new(projection: &'a P) -> Self {
        Self(projection, PhantomData)
    }
}

impl<P, E, V, S> Serialize for AsCheckpoint<'_, P, E, V, S>
where
    P: Checkpointable<E, V, S>,
{
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        self.0.serialize_checkpoint(serializer)
    }
}

/// Check that `name` can name a checkpoint file: non-empty, at most 255
/// bytes, ASCII letters, digits, `-`, `_` and `.` only, and not starting
/// with `.`. Case is kept, but a file system that ignores it gives names
/// that differ only in case one file.
fn check_name(name: &str) -> Result<(), IndexError> {
    let safe = !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if safe {
        Ok(())
    } else {
        Err(IndexError::InvalidName {
            name: name.to_owned(),
        })
    }
}

/// The name and version of one use of a ready-made [`Checkpointable`]
/// ([`Aggregates`], [`Folding`], [`FoldingAggregates`]): the checkpoint is
/// `<stream>.proj.<name>`, and is rebuilt when the version differs.
///
/// Give each aggregator or folding of a stream its own name, and bump the
/// version when what it does with a fact changes: what your aggregator
/// does, or the [`FoldPolicy`] (neither is saved, so neither can be
/// checked). On a file system that ignores case (macOS and Windows by
/// default), names that differ only in case name one file: don't use
/// both.
///
/// ```
/// use stainless_facts::index::{CheckpointId, IndexError};
///
/// let id = CheckpointId::new("tracks", 1)?;
/// assert_eq!((id.name(), id.version()), ("tracks", 1));
/// assert!(matches!(CheckpointId::new("../tracks", 1), Err(IndexError::InvalidName { .. })));
/// # Ok::<(), IndexError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CheckpointId {
    name: Cow<'static, str>,
    version: u32,
}

impl CheckpointId {
    /// The id `name`, version `version`.
    ///
    /// # Errors
    ///
    /// [`IndexError::InvalidName`] if `name` is empty, longer than 255
    /// bytes, starts with `.`, or has a character other than an ASCII
    /// letter, a digit, `-`, `_` or `.`.
    pub fn new(name: impl Into<Cow<'static, str>>, version: u32) -> Result<Self, IndexError> {
        let name = name.into();
        check_name(&name)?;
        Ok(Self { name, version })
    }

    /// The name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The version.
    pub fn version(&self) -> u32 {
        self.version
    }
}

/// The sidecar kind of a projection: the projection, its configuration
/// (for a rebuild), and the positions of the lines read as unknown
/// attributes and as known values under another tag than their own.
/// Stored as `{"unknown": [position, ..], "retagged": [position, ..],
/// "state": <P, as its `serialize_checkpoint` writes it>}`.
pub(crate) struct ProjKind<P, E, V, S>
where
    P: Checkpointable<E, V, S>,
{
    projection: P,
    config: P::Config,
    /// Lines read as unknown attributes, ascending.
    pub(super) unknown: Vec<StreamPosition>,
    /// Lines read as known values under another tag than their own, or
    /// with no serialized tag, ascending.
    pub(super) retagged: Vec<StreamPosition>,
    types: PhantomData<Types<E, V, S>>,
}

/// Why a line a projection observes is re-checked after a load, if it is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recheck {
    /// A known value under its own tag: not re-checked.
    No,
    /// An unknown attribute.
    Unknown,
    /// A known value under another tag than the line's own, or with no
    /// serialized tag.
    Retagged,
}

/// The stream's types, for a `PhantomData` that owns none of them.
type Types<E, V, S> = fn() -> (E, V, S);

impl<P, E, V, S> ProjKind<P, E, V, S>
where
    P: Checkpointable<E, V, S>,
{
    fn origin(config: P::Config) -> Self {
        Self {
            projection: P::origin(config.clone()),
            config,
            unknown: Vec::new(),
            retagged: Vec::new(),
            types: PhantomData,
        }
    }
}

impl<P, E, V, S> Serialize for ProjKind<P, E, V, S>
where
    P: Checkpointable<E, V, S>,
{
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        #[derive(Serialize)]
        struct Out<'a, T> {
            unknown: &'a [StreamPosition],
            retagged: &'a [StreamPosition],
            state: T,
        }
        Out {
            unknown: &self.unknown,
            retagged: &self.retagged,
            state: AsCheckpoint::<P, E, V, S>::new(&self.projection),
        }
        .serialize(serializer)
    }
}

/// The stored form of a projection's entries.
#[derive(Deserialize)]
#[serde(bound(deserialize = "C: DeserializeOwned"))]
pub(crate) struct ProjStored<C> {
    unknown: Vec<StreamPosition>,
    retagged: Vec<StreamPosition>,
    state: C,
}

/// A projection's header fields.
#[derive(Serialize)]
pub(crate) struct ProjHeader {
    name: Cow<'static, str>,
    projection_version: u32,
    #[serde(flatten)]
    types: TypeFields,
    projection_type: &'static str,
    checkpoint_type: &'static str,
    #[serde(flatten)]
    decode: DecodeFields,
}

/// Decode `line` exactly as an [`OpenFact<E, V, S>`] reader does (the
/// line as `Fact<E, Box<RawValue>, S>`, then its attribute with
/// [`Attr::from_json_str`]), and say whether it is re-checked after a
/// load.
fn decode<E, V, S>(line: &[u8]) -> Option<(OpenFact<E, V, S>, Recheck)>
where
    E: DeserializeOwned,
    V: Serialize + DeserializeOwned,
    S: DeserializeOwned,
{
    let fact = Fact::<E, Box<RawValue>, S>::decode_bytes(line).ok()?;
    let (entity, raw, at, source, op) = fact.into_parts();
    let attr = Attr::<V>::from_json_str(raw.get()).ok()?;
    let recheck = match &attr {
        Attr::Unknown(_) => Recheck::Unknown,
        Attr::Known(value) => {
            let tag = serialized_tag(value).ok();
            if is_retagged(&attr, tag.as_deref(), raw.get()) {
                Recheck::Retagged
            } else {
                Recheck::No
            }
        }
    };
    Some((Fact::new(entity, attr, at, source, op), recheck))
}

impl<P, E, V, S> IndexKind for ProjKind<P, E, V, S>
where
    P: Checkpointable<E, V, S>,
    E: DeserializeOwned,
    V: Serialize + DeserializeOwned + SchemaVersion,
    S: DeserializeOwned,
{
    const FORMAT: &'static str = "stainless-facts/projection";
    const VERSION: u64 = 1;
    /// The start of the suffix only: [`Checkpointed::checkpoint_path`]
    /// appends `.` and the name, which depends on the configuration.
    const SUFFIX: &'static str = ".proj";

    type Header = ProjHeader;
    type Stored = ProjStored<P::Checkpoint>;
    type Line = (OpenFact<E, V, S>, Recheck);

    fn emptied(&self) -> Self {
        Self::origin(self.config.clone())
    }

    fn header(&self) -> ProjHeader {
        ProjHeader {
            name: P::name(&self.config),
            projection_version: P::version(&self.config),
            types: TypeFields::current::<E, V, S>(),
            projection_type: std::any::type_name::<P>(),
            checkpoint_type: std::any::type_name::<P::Checkpoint>(),
            decode: DecodeFields::current(),
        }
    }

    /// The name and the projection version, then the types as for the
    /// value index (the entity type as [`IndexError::EntityTypeMismatch`]),
    /// the projection and checkpoint types, the decode version and the
    /// probe.
    fn check_header(&self, header: &Map<String, JsonValue>) -> Result<(), IndexError> {
        check_field(header, "name", P::name(&self.config).as_ref().into())?;
        check_field(
            header,
            "projection_version",
            P::version(&self.config).into(),
        )?;
        TypeFields::check::<E, V, S>(header)?;
        check_field(header, "projection_type", std::any::type_name::<P>().into())?;
        check_field(
            header,
            "checkpoint_type",
            std::any::type_name::<P::Checkpoint>().into(),
        )?;
        DecodeFields::check(header)
    }

    fn restored(&self, stored: ProjStored<P::Checkpoint>) -> Result<Self, IndexError> {
        Ok(Self {
            projection: P::resume(stored.state, self.config.clone()),
            config: self.config.clone(),
            unknown: stored.unknown,
            retagged: stored.retagged,
            types: PhantomData,
        })
    }

    /// A line the reader accepts is observed; any other is skipped.
    fn classify(&self, line: &[u8]) -> Class<(OpenFact<E, V, S>, Recheck)> {
        match decode(line) {
            Some(line) => Class::Indexed(line),
            None => Class::Skipped,
        }
    }

    fn apply(&mut self, at: StreamPosition, (fact, recheck): (OpenFact<E, V, S>, Recheck)) {
        match recheck {
            Recheck::No => {}
            Recheck::Unknown => self.unknown.push(at),
            Recheck::Retagged => self.retagged.push(at),
        }
        self.projection.observe(fact);
    }

    fn check_entries(&self, end: StreamPosition) -> Result<HashSet<StreamPosition>, &'static str> {
        if !self.unknown.windows(2).all(|w| w[0] < w[1]) {
            return Err("unknown positions not strictly ascending");
        }
        if self.unknown.last().is_some_and(|&last| last >= end) {
            return Err("unknown position at or past end");
        }
        let mut positions: HashSet<StreamPosition> = self.unknown.iter().copied().collect();
        check_retagged(&self.retagged, &positions, end)?;
        positions.extend(self.retagged.iter().copied());
        Ok(positions)
    }

    /// A projection lists only the lines it re-checks (read as unknown, or
    /// under another tag), so it observed at least that many.
    fn check_count(indexed: u64, positions: &HashSet<StreamPosition>) -> Result<(), &'static str> {
        if indexed < positions.len() as u64 {
            return Err("fewer lines observed than recorded positions");
        }
        Ok(())
    }

    fn rechecked(at: StreamPosition) -> Staleness {
        Staleness::SchemaChanged { at }
    }

    fn unknown_positions(&self) -> &[StreamPosition] {
        &self.unknown
    }

    fn still_unknown(&self, line: &[u8]) -> bool {
        decode::<E, V, S>(line).is_some_and(|(_, recheck)| recheck == Recheck::Unknown)
    }

    fn retagged_positions(&self) -> &[StreamPosition] {
        &self.retagged
    }

    fn still_retagged(&self, line: &[u8]) -> bool {
        decode::<E, V, S>(line).is_some_and(|(_, recheck)| recheck == Recheck::Retagged)
    }
}

/// A [`Checkpointable`] fold of a fact stream (a projection), kept up to
/// date with it and saved next to it, so a fold resumes where it stopped
/// instead of re-reading the stream (ADR-007, issue #18).
///
/// `P` is the projection, and `E`, `V`, `S` the stream's entity, value and
/// provenance types: name a `Checkpointed` with a type alias if you use it
/// in several places.
///
/// It works like the indexes, in a file next to the stream
/// (`<stream>.proj.<name>`, see [`checkpoint_path`](Self::checkpoint_path)):
///
/// - [`open_or_build`](Self::open_or_build) loads the checkpoint, checks
///   it against the stream, observes only the lines appended since it was
///   saved, and saves it if anything changed; or builds the projection
///   from the whole stream if the file is missing or unusable;
/// - [`update`](Self::update) brings it up to date in memory, and
///   [`save`](Self::save) writes it, atomically: a TUI should save on exit
///   or debounce saves, as each save rewrites the whole file;
/// - [`get`](Self::get) reads the projection.
///
/// Several processes may share one file without a lock: each save
/// describes a valid prefix of the stream, and if saves race, the last one
/// wins and the next open replays the difference.
///
/// # Agreeing with the reader
///
/// Every line is decoded exactly as an [`OpenFact<E, V, S>`] reader
/// decodes it, and the lines it accepts are observed in log order; the
/// others are [skipped](Self::skipped). The staleness checks are the
/// indexes': the stream truncated or replaced rebuilds the projection from
/// [`origin`](Checkpointable::origin). So does a checkpoint saved for
/// another name ([`Checkpointable::name`]), version
/// ([`Checkpointable::version`]), entity, value, provenance or checkpoint
/// type, or [`SchemaVersion::SCHEMA_VERSION`]; so does a skipped line, or
/// a line read as an attribute `V` did not know, that reads differently
/// after a load ([`Staleness::SchemaChanged`]). See
/// [Schema evolution](Checkpointable#schema-evolution).
///
/// A cold build reads the whole stream before it observes the facts, as
/// the indexes do.
///
/// # Example
///
/// See [`Checkpointable`] for your own fold, and [`Aggregates`] for an
/// existing [`FactAggregator`].
pub struct Checkpointed<P, E, V, S>(pub(super) Sidecar<ProjKind<P, E, V, S>>)
where
    P: Checkpointable<E, V, S>;

impl<P, E, V, S> fmt::Debug for Checkpointed<P, E, V, S>
where
    P: Checkpointable<E, V, S> + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sidecar = &self.0;
        f.debug_struct("Checkpointed")
            .field("projection", &sidecar.entries.projection)
            .field("unknown", &sidecar.entries.unknown)
            .field("retagged", &sidecar.entries.retagged)
            .field("end", &sidecar.end)
            .field("observed", &sidecar.indexed)
            .field("skipped", &sidecar.skipped)
            .finish_non_exhaustive()
    }
}

impl<P, E, V, S> Checkpointed<P, E, V, S>
where
    P: Checkpointable<E, V, S>,
    E: DeserializeOwned,
    V: Serialize + DeserializeOwned + SchemaVersion,
    S: DeserializeOwned,
{
    /// The projection of the whole stream at `stream`, built from
    /// [`origin`](Checkpointable::origin). A missing stream is empty.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read.
    pub fn build(stream: impl AsRef<Path>, config: P::Config) -> Result<Self, IndexError> {
        Sidecar::build(stream.as_ref(), ProjKind::origin(config)).map(Self)
    }

    /// The default checkpoint file of `stream` under `config`: its path
    /// with `.proj.<name>` appended, so `facts.stream` has the checkpoint
    /// `facts.stream.proj.counts` for a projection named `counts`.
    ///
    /// # Errors
    ///
    /// [`IndexError::InvalidName`] if the name
    /// ([`Checkpointable::name`]) is not safe in a file name; see
    /// [`NAME`](Checkpointable::NAME).
    pub fn checkpoint_path(
        stream: impl AsRef<Path>,
        config: &P::Config,
    ) -> Result<PathBuf, IndexError> {
        let name = P::name(config);
        check_name(&name)?;
        Ok(with_suffix(
            stream.as_ref(),
            &format!("{}.{name}", <ProjKind<P, E, V, S> as IndexKind>::SUFFIX),
        ))
    }

    /// Load a checkpoint saved with [`save`](Self::save), resuming the
    /// projection under `config`.
    ///
    /// The stream is not checked here; the next [`update`](Self::update)
    /// checks it, and re-checks the skipped lines and the lines read as
    /// unknown attributes ([`Staleness::SchemaChanged`]).
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the file cannot be read (`NotFound` if it does
    /// not exist), [`IndexError::Json`] if it is not valid JSON (for
    /// example torn) or its fields, the state included, don't decode,
    /// [`IndexError::NotAnIndex`] if it is not a checkpoint (also if a
    /// header field is missing), [`IndexError::UnsupportedVersion`],
    /// [`IndexError::EntityTypeMismatch`] if it was saved for another
    /// entity type, [`IndexError::HeaderMismatch`] if it was saved for
    /// another projection (`name`), projection version
    /// (`projection_version`), value, provenance, projection or checkpoint
    /// type (`value_type`, `source_type`, `projection_type`,
    /// `checkpoint_type`), schema version (`schema_version`) or by a build
    /// that decodes differently (`decode_version` or `probe`), and
    /// [`IndexError::Inconsistent`] if its fields contradict each other:
    /// the unknown, retagged and skipped positions must be strictly
    /// ascending and before `end`, apart, and no more than the lines
    /// observed, and the anchor must cover `min(end, 4096)` bytes.
    pub fn load(path: impl AsRef<Path>, config: P::Config) -> Result<Self, IndexError> {
        Sidecar::load(path.as_ref(), &ProjKind::origin(config)).map(Self)
    }

    /// Save the checkpoint to `path`, replacing it atomically, as
    /// [`EntityIndex::save`](crate::EntityIndex::save) does.
    ///
    /// Whatever is at `path` is replaced: unlike
    /// [`open_or_build_at`](Self::open_or_build_at), `save` knows neither
    /// the stream nor what the file held. Save to the path you opened.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if writing fails; `path` is then unchanged.
    /// [`IndexError::Json`] if the projection does not serialize.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), IndexError> {
        self.0.save(path.as_ref())
    }

    /// The checkpoint's bytes, as [`save`](Self::save) writes them.
    #[cfg(test)]
    pub(crate) fn checkpoint_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        self.0.sidecar_bytes()
    }

    /// Open the projection of `stream` from its checkpoint
    /// ([`checkpoint_path`](Self::checkpoint_path)), bringing it up to
    /// date, as [`EntityIndex::open_or_build`](crate::EntityIndex::open_or_build)
    /// does: load and [update](Self::update), or [build](Self::build) if
    /// the file is missing or cannot be loaded (see [`load`](Self::load)),
    /// then save if the projection changed and the stream exists.
    ///
    /// [`Opened`] says which happened, and whether the save succeeded: a
    /// failed save leaves the projection current, and the next open tries
    /// again.
    ///
    /// # Errors
    ///
    /// [`IndexError::InvalidName`] if the name is not safe in a file name,
    /// [`IndexError::SidecarIsStream`] if the checkpoint file is the
    /// stream itself (a hard link), [`IndexError::Io`] if the stream
    /// cannot be read.
    pub fn open_or_build(
        stream: impl AsRef<Path>,
        config: P::Config,
    ) -> Result<(Self, Opened), IndexError> {
        let stream = stream.as_ref();
        let path = Self::checkpoint_path(stream, &config)?;
        let (sidecar, opened) =
            Sidecar::open_or_build_at(stream, &path, ProjKind::origin(config), Replace::Any)?;
        Ok((Self(sidecar), opened))
    }

    /// [`open_or_build`](Self::open_or_build) with the checkpoint at
    /// `path`, to keep checkpoints elsewhere.
    ///
    /// As `path` may hold anything, an existing file there that cannot be
    /// loaded is replaced only if this crate wrote it as a checkpoint (a
    /// torn one, or one for another projection, version or type). Any
    /// other file is left as it is: the projection is built, and the save
    /// fails with [`IndexError::ForeignFile`] ([`Saved::Failed`]).
    ///
    /// # Errors
    ///
    /// [`IndexError::SidecarIsStream`] if `path` is the stream itself (the
    /// same path, a symlink to it or, on Unix, a hard link), before
    /// anything is read or written; [`IndexError::Io`] if the stream cannot
    /// be read.
    ///
    /// [`Saved::Failed`]: super::Saved::Failed
    pub fn open_or_build_at(
        stream: impl AsRef<Path>,
        path: impl AsRef<Path>,
        config: P::Config,
    ) -> Result<(Self, Opened), IndexError> {
        let (sidecar, opened) = Sidecar::open_or_build_at(
            stream.as_ref(),
            path.as_ref(),
            ProjKind::origin(config),
            Replace::Ours,
        )?;
        Ok((Self(sidecar), opened))
    }

    /// Bring the projection up to date with `stream`, in memory: observe
    /// the complete lines appended since [`end`](Self::end), up to the
    /// stream's length when the update starts, or rebuild from
    /// [`origin`](Checkpointable::origin) if the checkpoint is stale. The
    /// first update after a [`load`](Self::load) also re-checks the
    /// skipped and unknown lines ([`Staleness::SchemaChanged`]). On error,
    /// the projection is left as it was.
    ///
    /// In [`Update`], `indexed` counts the facts observed.
    ///
    /// # Errors
    ///
    /// [`IndexError::Io`] if the stream cannot be read.
    pub fn update(&mut self, stream: impl AsRef<Path>) -> Result<Update, IndexError> {
        self.0.update(stream.as_ref())
    }
}

impl<P, E, V, S> Checkpointed<P, E, V, S>
where
    P: Checkpointable<E, V, S>,
{
    /// The projection.
    pub fn get(&self) -> &P {
        &self.0.entries.projection
    }

    /// The projection, mutably: for what does not change the fold, such
    /// as draining a touched set. A change to what the projection observed
    /// would no longer agree with the stream, and would be saved as if it
    /// did.
    ///
    /// # Touched sets
    ///
    /// The ready-made projections ([`Aggregates`], [`Folding`] and so
    /// [`LiveView`](crate::LiveView), [`FoldingAggregates`]) keep a touched
    /// set under one rule (ADR-007): **a checkpoint never saves it**, and
    /// a projection resumed from one starts without it, even from a
    /// checkpoint that lists touched entities. (A [`Folding`] you
    /// serialize yourself still keeps its touched set, as it always has.)
    /// A projection built from [`origin`](Checkpointable::origin) has touched every
    /// entity its facts touched; one resumed from a checkpoint has touched
    /// nothing, and each update adds what the lines it reads touch. So
    /// after [`open_or_build`](Self::open_or_build), or a
    /// [`load`](Self::load) and [`update`](Self::update)s, the set holds
    /// what changed since the checkpoint was loaded, and after a rebuild
    /// ([`Opened::Built`], [`Update::Rebuilt`]) every entity the stream
    /// touches. Drain it with `take_touched` when you have refreshed what
    /// depends on it; saving neither needs nor records that.
    ///
    /// After a rebuild, also treat entities you knew before as changed:
    /// one the rebuilt projection no longer has is not in the set.
    pub fn get_mut(&mut self) -> &mut P {
        &mut self.0.entries.projection
    }

    /// Just past the last complete line read: where the next
    /// [`update`](Self::update) continues.
    pub fn end(&self) -> StreamPosition {
        self.0.end
    }

    /// The number of facts observed: every line that is neither blank nor
    /// [skipped](Self::skipped).
    pub fn observed(&self) -> u64 {
        self.0.indexed
    }

    /// The positions of the lines an [`OpenFact<E, V, S>`] reader rejects,
    /// ascending: never observed.
    pub fn skipped(&self) -> &[StreamPosition] {
        &self.0.skipped
    }

    /// The projection, without the checkpoint.
    pub fn into_inner(self) -> P {
        self.0.entries.projection
    }
}

// ----------------------------------------------------------------------
// Aggregates
// ----------------------------------------------------------------------

/// Your [`FactAggregator`] per entity, as a [`Checkpointable`]: a map from
/// entity to aggregate, folded with
/// [`aggregate_open_facts_into`](crate::aggregate_open_facts_into), so an
/// existing aggregator checkpoints with no rewrite.
///
/// It reads like the `HashMap<E, A>` that function folds into (it
/// dereferences to it), and also keeps the entities touched since the
/// last [`take_touched`](Self::take_touched): after
/// [`Checkpointed::open_or_build`] or [`Checkpointed::update`], those are
/// the entities the lines read since changed (the touched-set contract of
/// [`aggregate_facts_into`](crate::aggregate_facts_into)). After an
/// [`Update::Rebuilt`], treat every entity as changed: the rebuild starts
/// from an empty map, so an entity it no longer has is not in the set.
///
/// It serializes as a list of `[entity, aggregate]` pairs, sorted by
/// entity (so `E: Ord`), and `A` must serialize and deserialize. It
/// deserializes from such a list, and fails on an entity listed twice
/// (so a checkpoint that lists one twice is rebuilt, not resumed). The
/// touched set is not saved: a resumed `Aggregates` starts with an empty
/// one, and the update that follows fills it.
///
/// Its configuration is a [`CheckpointId`]: the file is
/// `<stream>.proj.<name>`, so give each aggregator of a stream its own
/// name, and bump the version when what your aggregator does with a fact
/// changes (the type name of `A` is recorded, but a change inside it is
/// not seen).
///
/// # Example
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use stainless_facts::index::{Aggregates, CheckpointId, Checkpointed};
/// use stainless_facts::{Fact, FactAggregator, FactStreamWriter, Operation, SchemaVersion};
/// use std::collections::HashSet;
///
/// #[derive(Debug, Clone, Serialize, Deserialize)]
/// #[serde(tag = "t", content = "v")]
/// enum Track {
///     Title(String),
/// }
///
/// impl SchemaVersion for Track {}
///
/// /// An aggregator you already have, now also `Serialize` and `Deserialize`.
/// #[derive(Default, Serialize, Deserialize)]
/// struct Summary {
///     title: Option<String>,
/// }
///
/// impl FactAggregator<u64, Track, String> for Summary {
///     fn assert(&mut self, Track::Title(title): &Track, _: &String) {
///         self.title = Some(title.clone());
///     }
///     fn retract(&mut self, Track::Title(title): &Track, _: &String) {
///         if self.title.as_ref() == Some(title) {
///             self.title = None;
///         }
///     }
/// }
///
/// type Summaries = Checkpointed<Aggregates<u64, Summary>, u64, Track, String>;
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("facts.stream");
/// let at = "2024-01-01T00:00:00Z".parse()?;
/// let fact = |e: u64, title: &str| {
///     Fact::new(e, Track::Title(title.into()), at, "me".to_owned(), Operation::Assert)
/// };
/// let mut writer = FactStreamWriter::open(&path)?;
/// writer.write_batch(&[fact(1, "Song"), fact(2, "Other")])?;
///
/// // Saved to `facts.stream.proj.summary`; bump 1 when `Summary` changes.
/// let id = CheckpointId::new("summary", 1)?;
/// let (mut summaries, _) = Summaries::open_or_build(&path, id.clone())?;
/// assert_eq!(summaries.get()[&1].title.as_deref(), Some("Song"));
/// summaries.get_mut().take_touched();
///
/// writer.write_batch(&[fact(2, "Other (remix)")])?;
/// let _ = summaries.update(&path)?;
/// assert_eq!(summaries.get_mut().take_touched(), HashSet::from([2]));
/// summaries.save(Summaries::checkpoint_path(&path, &id)?)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Aggregates<E, A> {
    aggregates: HashMap<E, A>,
    touched: HashSet<E>,
}

impl<E, A> Default for Aggregates<E, A> {
    fn default() -> Self {
        Self {
            aggregates: HashMap::new(),
            touched: HashSet::new(),
        }
    }
}

impl<E: Clone, A: Clone> Clone for Aggregates<E, A> {
    fn clone(&self) -> Self {
        Self {
            aggregates: self.aggregates.clone(),
            touched: self.touched.clone(),
        }
    }
}

impl<E: fmt::Debug, A: fmt::Debug> fmt::Debug for Aggregates<E, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Aggregates")
            .field("aggregates", &self.aggregates)
            .field("touched", &self.touched)
            .finish()
    }
}

impl<E, A> Deref for Aggregates<E, A> {
    type Target = HashMap<E, A>;

    fn deref(&self) -> &HashMap<E, A> {
        &self.aggregates
    }
}

impl<E, A> Aggregates<E, A> {
    /// No aggregates yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The aggregates, by entity.
    pub fn aggregates(&self) -> &HashMap<E, A> {
        &self.aggregates
    }

    /// The entities touched since the last
    /// [`take_touched`](Self::take_touched), or since this was built or
    /// resumed.
    pub fn touched(&self) -> &HashSet<E> {
        &self.touched
    }

    /// Drain the entities touched since the last call.
    pub fn take_touched(&mut self) -> HashSet<E> {
        std::mem::take(&mut self.touched)
    }

    /// The aggregates, without the touched set.
    pub fn into_inner(self) -> HashMap<E, A> {
        self.aggregates
    }
}

impl<E, A> Serialize for Aggregates<E, A>
where
    E: Serialize + Ord,
    A: Serialize,
{
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        let mut pairs: Vec<(&E, &A)> = self.aggregates.iter().collect();
        pairs.sort_unstable_by(|a, b| a.0.cmp(b.0));
        serializer.collect_seq(pairs)
    }
}

impl<'de, E, A> Deserialize<'de> for Aggregates<E, A>
where
    E: Deserialize<'de> + Eq + Hash,
    A: Deserialize<'de>,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Pairs<E, A>(PhantomData<fn() -> (E, A)>);

        impl<'de, E, A> Visitor<'de> for Pairs<E, A>
        where
            E: Deserialize<'de> + Eq + Hash,
            A: Deserialize<'de>,
        {
            type Value = Aggregates<E, A>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a list of [entity, aggregate] pairs")
            }

            fn visit_seq<Q: SeqAccess<'de>>(self, mut seq: Q) -> Result<Self::Value, Q::Error> {
                let mut aggregates = HashMap::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some((entity, aggregate)) = seq.next_element::<(E, A)>()? {
                    if aggregates.insert(entity, aggregate).is_some() {
                        return Err(serde::de::Error::custom("an entity is listed twice"));
                    }
                }
                Ok(Aggregates {
                    aggregates,
                    touched: HashSet::new(),
                })
            }
        }

        deserializer.deserialize_seq(Pairs(PhantomData))
    }
}

/// The name and version come from the [`CheckpointId`]; `NAME` and
/// `VERSION` are not used.
impl<E, V, S, A> Checkpointable<E, V, S> for Aggregates<E, A>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Ord + Clone,
    A: FactAggregator<E, V, S> + Default + Serialize + DeserializeOwned,
{
    type Checkpoint = Aggregates<E, A>;
    type Config = CheckpointId;
    const NAME: &'static str = "aggregates";
    const VERSION: u32 = 1;

    fn name(id: &CheckpointId) -> Cow<'static, str> {
        id.name.clone()
    }

    fn version(id: &CheckpointId) -> u32 {
        id.version
    }

    fn origin(_: CheckpointId) -> Self {
        Self::default()
    }

    fn resume(checkpoint: Aggregates<E, A>, _: CheckpointId) -> Self {
        Self {
            aggregates: checkpoint.aggregates,
            touched: HashSet::new(),
        }
    }

    fn observe(&mut self, fact: OpenFact<E, V, S>) {
        let touched = aggregate_open_facts_into(&mut self.aggregates, std::iter::once(fact));
        self.touched.extend(touched);
    }
}

// ----------------------------------------------------------------------
// Folding and FoldingAggregates
// ----------------------------------------------------------------------

/// A [`Folding`] checkpoints as its [`FoldingCheckpoint`], resumed with
/// the same [`FoldPolicy`]. It observes with
/// [`observe_open`](Folding::observe_open).
///
/// Its configuration is a [`CheckpointId`], which gives the name and
/// version, and the policy. The policy is not saved: bump the version
/// when you change it.
///
/// The touched set is not saved (see [`Checkpointed::get_mut`]): the
/// checkpoint is a [`FoldingCheckpoint`] with an empty touched list, and
/// it resumes with an empty touched set even from one that lists touched
/// entities. So after a cold build, [`Folding::take_touched`] gives every
/// entity the stream touched; after a load, what the lines read since
/// changed. A `Folding` you serialize yourself still keeps its touched
/// set, and [`Folding::resume`] still restores it.
///
/// A [`LiveView`](crate::LiveView) is a `Folding`, so this makes
/// `Checkpointed<LiveView<E, V, S, K>, E, V, S>` the ready-made "what is
/// live", configured with a [`CheckpointId`] and
/// `FoldPolicy::new().rule(..)`.
///
/// # Example
///
/// What is live, per track, kept next to the stream:
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use stainless_facts::index::{CheckpointId, Checkpointed};
/// use stainless_facts::{
///     Attr, AttrKey, AttrRule, Fact, FactStreamWriter, FoldPolicy, LiveView, Operation, RefKind,
///     RefSchema, SchemaVersion,
/// };
///
/// #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// #[serde(tag = "t", content = "v")]
/// enum Track {
///     Title(String),
/// }
///
/// impl SchemaVersion for Track {}
///
/// // No refs: nothing folds.
/// impl RefSchema<u64> for Track {
///     type Attr = ();
///     const REF_TAGS: &'static [&'static str] = &[];
///     fn ref_target(&self) -> Option<((), &u64)> {
///         None
///     }
///     fn kind((): ()) -> RefKind {
///         RefKind::Ref
///     }
/// }
///
/// type Live = Checkpointed<LiveView<u64, Track, String>, u64, Track, String>;
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("facts.stream");
/// let at = "2024-01-01T00:00:00Z".parse()?;
/// let fact = |e: u64, title: &str, op| {
///     Fact::new(e, Track::Title(title.into()), at, "me".to_owned(), op)
/// };
/// let mut writer = FactStreamWriter::open(&path)?;
/// writer.write_batch(&[fact(1, "Song", Operation::Assert), fact(2, "Other", Operation::Assert)])?;
///
/// // `facts.stream.proj.live`; bump the 1 when the rule changes.
/// let config = || (CheckpointId::new("live", 1).unwrap(), FoldPolicy::new().rule(|_: &AttrKey<()>| AttrRule::default()));
/// let (live, _) = Live::open_or_build(&path, config())?;
/// assert_eq!(live.get().entities().collect::<Vec<_>>(), [&1, &2]);
///
/// writer.write_batch(&[fact(2, "Other", Operation::Retract)])?;
/// let (mut live, _) = Live::open_or_build(&path, config())?;
/// assert_eq!(live.get().entities().collect::<Vec<_>>(), [&1]);
/// // Only the line read since the checkpoint was loaded.
/// assert_eq!(live.get_mut().take_touched(), [2].into());
/// let one = live.get().view(&1).unwrap();
/// let titles = one.attr(&AttrKey::Known(()));
/// let title = &titles.current()[0];
/// assert_eq!((title.value, title.source.as_str()), (&Attr::Known(Track::Title("Song".into())), "me"));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
impl<E, V, S, K> Checkpointable<E, V, S> for Folding<E, V, S, K>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
    V: RefSchema<E> + Serialize + DeserializeOwned + Eq + Clone,
    S: Serialize + DeserializeOwned + Clone,
{
    type Checkpoint = FoldingCheckpoint<E, V, S>;
    type Config = (CheckpointId, FoldPolicy<V::Attr, K>);
    const NAME: &'static str = "folding";
    const VERSION: u32 = 1;

    fn name((id, _): &Self::Config) -> Cow<'static, str> {
        id.name.clone()
    }

    fn version((id, _): &Self::Config) -> u32 {
        id.version
    }

    fn origin((_, policy): Self::Config) -> Self {
        Folding::new(policy)
    }

    /// Starts with an empty touched set, also from a checkpoint that lists
    /// touched entities.
    fn resume(checkpoint: FoldingCheckpoint<E, V, S>, (_, policy): Self::Config) -> Self {
        let mut folding = Folding::resume(checkpoint, policy);
        folding.take_touched();
        folding
    }

    fn observe(&mut self, fact: OpenFact<E, V, S>) {
        self.observe_open(&fact);
    }

    /// The [`FoldingCheckpoint`], with an empty touched list.
    fn serialize_checkpoint<Ser: Serializer>(
        &self,
        serializer: Ser,
    ) -> Result<Ser::Ok, Ser::Error> {
        self.serialize_untouched(serializer)
    }
}

/// A [`FoldingAggregates`] checkpoints as its
/// [`FoldingAggregatesCheckpoint`], resumed with the same [`FoldPolicy`].
/// New aggregates start from `A::default()`. Each fact is applied as a
/// batch of its own, which gives the state of any other batching.
///
/// As for [`Folding`], the configuration is a [`CheckpointId`] and the
/// policy; bump the version when you change the policy, or what your
/// aggregator does with a fact.
///
/// The set [`apply_open_facts`](FoldingAggregates::apply_open_facts)
/// returns for each fact is collected, and drained with
/// [`FoldingAggregates::take_touched`]; it is not saved (see
/// [`Checkpointed::get_mut`]).
impl<E, V, S, A, K> Checkpointable<E, V, S> for FoldingAggregates<E, V, S, A, K>
where
    E: Serialize + DeserializeOwned + Eq + Hash + Clone,
    V: RefSchema<E> + Serialize + DeserializeOwned + Eq + Clone,
    S: Serialize + DeserializeOwned + Clone,
    A: FactAggregator<E, V, S> + Default + Serialize + DeserializeOwned,
    K: FoldKey<V> + Eq + Clone,
{
    type Checkpoint = FoldingAggregatesCheckpoint<E, V, S, A>;
    type Config = (CheckpointId, FoldPolicy<V::Attr, K>);
    const NAME: &'static str = "folding-aggregates";
    const VERSION: u32 = 1;

    fn name((id, _): &Self::Config) -> Cow<'static, str> {
        id.name.clone()
    }

    fn version((id, _): &Self::Config) -> u32 {
        id.version
    }

    fn origin((_, policy): Self::Config) -> Self {
        FoldingAggregates::new(policy)
    }

    /// Starts with an empty touched set, also from a checkpoint whose
    /// folding lists touched entities.
    fn resume(
        checkpoint: FoldingAggregatesCheckpoint<E, V, S, A>,
        (_, policy): Self::Config,
    ) -> Self {
        let mut aggregates = FoldingAggregates::resume(checkpoint, policy);
        aggregates.forget_touched();
        aggregates
    }

    fn observe(&mut self, fact: OpenFact<E, V, S>) {
        let touched = self.apply_open_facts(std::iter::once(fact), |_| A::default());
        self.add_touched(touched);
    }
}
