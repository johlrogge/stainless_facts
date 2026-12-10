//! Entity folding: read one entity as the union of several (ADR-005).
//!
//! An *absorb edge* `T absorbs X` is an ordinary ref fact on `T`: a plain
//! ref attribute of your [`RefSchema`] that the reader declares absorbing
//! with [`FoldPolicy::absorbs`], just as
//! [`RefPolicy::pins`](crate::RefPolicy::pins) declares pins. While the edge
//! is live, `X` is *folded into* `T`. Folding is a view: a pure function of
//! the log prefix. It writes nothing, rewrites nothing, and never rewrites
//! refs to `X`; resolve them with [`Folding::head`]. To un-fold, retract the
//! edge.
//!
//! [`Folding`] observes every fact in log order and derives, from the live
//! absorb edges, which entity is the *head* of each class of folded
//! entities.
//!
//! # The procedure
//!
//! Live absorb edges `O → X` are taken in order of their first assert's
//! [`Stamp`]: by timestamp, then by log order. For each, with `H` the head
//! of `O` and `R` the head of `X`:
//!
//! - `R == H`: the edge is inert. That covers self edges, repeated edges and
//!   cycles: the first edge of a cycle folds, the one closing it does not;
//! - `X` is already folded into another head: the edge is inert, and is
//!   reported as a competing [`Claim`] by [`Folding::claims`]. The first
//!   claim wins;
//! - otherwise `X`'s whole class is folded into `H`, after `H`'s members.
//!
//! Edges are directed and there is no symmetric closure. Only **live** edges
//! count, so retracting the winning edge hands `X` to the next claim, in the
//! same order. An edge whose timestamp is earlier than edges already seen
//! re-evaluates the edges it is connected to, so the result does not depend
//! on the order facts arrive in beyond what their stamps say.
//!
//! A target with no facts of its own still folds: it is then
//! [`EntityStatus::FoldedInto`] its head.
//!
//! # Retraction stays per entity
//!
//! A Retract cancels the equal live value only on the entity it is written
//! to (ADR-001): the facts of `X` stay on `X`, folded or not. Refs inside
//! [`Attr::Unknown`] values are never absorb edges: a reader that cannot
//! decode an attribute cannot see a ref in it.
//!
//! # Views
//!
//! [`Folding::view`] reads a head's class as one entity, computed on read.
//! Values are grouped by attribute, the [`AttrKey`] of each value: your
//! [`FoldKey`] for a known value, the tag for an unknown one.
//! [`FoldPolicy::rule`] gives each attribute an [`AttrRule`] with two
//! independent axes:
//!
//! - [`Lineage`] decides which members contribute: all of them
//!   ([`Merge`](Lineage::Merge)), the head's own if it has any
//!   ([`KeepTarget`](Lineage::KeepTarget)), or only the head's
//!   ([`Drop`](Lineage::Drop));
//! - [`Projection`] decides which value is
//!   [`current`](FoldedAttr::current): `Latest`, `Earliest` or `Union`.
//!
//! Each [`FoldedLive`] value lists its [`Origin`]s: the members it is live
//! on, with their own stamps and sources. Stamps compare across entities,
//! so a view reads as if every contributing assert had been made on one
//! entity. Retracts do not: remove a value with one Retract per origin,
//! which [`retract_folded`] writes.
//!
//! # Aggregates
//!
//! [`FoldingAggregates`] keeps your [`FactAggregator`](crate::FactAggregator)
//! per head over a `Folding`: facts on an entity nothing is folded into
//! pass straight through, as in
//! [`aggregate_facts_into_with`](crate::aggregate_facts_into_with), and a
//! head with members is rebuilt from its view when a fold changes it.
//!
//! # Checkpoints
//!
//! A `Folding` serializes as a [`FoldingCheckpoint`]: the per-entity
//! ledgers, the fold-local clock and the touched set. The policy holds
//! closures and is not serialized, so resume with [`Folding::resume`] and
//! the same policy. The heads, members and claims are derived again, and
//! folding a prefix, checkpointing and folding the rest gives exactly the
//! state of folding the whole log.
//!
//! Kept by `Checkpointed` (the `index` feature), a `Folding` saves no
//! touched set (ADR-007): see its `Checkpointable` impl.
//!
//! # What is live: [`LiveView`]
//!
//! A `Folding` whose policy absorbs nothing folds no entity, so every
//! class is one entity and its view is that entity's own live values, per
//! attribute, under the rule's [`Projection`], with provenance. That is
//! [`LiveView`], built with [`Folding::view_only`]; list the entities with
//! [`Folding::entities`] and [`Folding::entities_with`]. With the `index`
//! feature, `Checkpointed<LiveView<..>>` keeps it next to the stream.
//!
//! See ADR-005 in the repository:
//! docs/adr/005-entity-folding-view.md
//!
//! # Example
//!
//! A re-hashed file: the new hash absorbs the old one.
//!
//! ```
//! use chrono::DateTime;
//! use stainless_facts::{EntityStatus, Fact, FoldPolicy, Folding, Operation, RefKind, RefSchema};
//!
//! #[derive(Debug, Clone, PartialEq, Eq)]
//! enum Value {
//!     Title(String),
//!     Absorbs(u32),
//! }
//!
//! #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
//! enum RefAttr {
//!     Absorbs,
//! }
//!
//! impl RefSchema<u32> for Value {
//!     type Attr = RefAttr;
//!     const REF_TAGS: &'static [&'static str] = &["Absorbs"];
//!     fn ref_target(&self) -> Option<(RefAttr, &u32)> {
//!         match self {
//!             Value::Absorbs(target) => Some((RefAttr::Absorbs, target)),
//!             _ => None,
//!         }
//!     }
//!     fn kind(_: RefAttr) -> RefKind {
//!         RefKind::Ref
//!     }
//! }
//!
//! let at = |s: i64| DateTime::from_timestamp(1_700_000_000 + s, 0).unwrap();
//! let fact = |e, v, s, op| Fact::new(e, v, at(s), "me", op);
//! let mut folding = Folding::new(FoldPolicy::new().absorbs(|a| a == RefAttr::Absorbs));
//! folding.observe(&fact(1, Value::Title("Song".into()), 1, Operation::Assert));
//! folding.observe(&fact(2, Value::Title("Song".into()), 2, Operation::Assert));
//! folding.observe(&fact(2, Value::Absorbs(1), 3, Operation::Assert));
//!
//! assert_eq!(folding.status(&1), EntityStatus::FoldedInto(&2));
//! assert_eq!(folding.head(&1), &2);
//! assert_eq!(folding.members(&2), &[2, 1]);
//!
//! // Un-fold by retracting the edge.
//! folding.observe(&fact(2, Value::Absorbs(1), 4, Operation::Retract));
//! assert_eq!(folding.status(&1), EntityStatus::Live);
//! assert_eq!(folding.members(&2), &[2]);
//! ```

use crate::ledger::{AttrRef, Ledger};
use crate::live::{Asserted, Retracted, Stamp};
use crate::refs::RefSchema;
use crate::{Attr, Fact, OpenFact, Operation};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::sync::Arc;

mod aggregates;
pub use aggregates::{FoldingAggregates, FoldingAggregatesCheckpoint};
#[cfg(test)]
mod prune_tests;

type AttrPredicate<A> = Arc<dyn Fn(A) -> bool + Send + Sync>;
type RuleFn<K> = dyn Fn(&AttrKey<K>) -> AttrRule + Send + Sync;

/// How a [`Folding`] reads absorb edges and folds attributes; see the
/// [module docs](crate::folding).
///
/// `A` is the value type's [`RefSchema::Attr`]. `K` is the attribute key
/// views group values by (see [`FoldKey`]); the default `()` puts every
/// known attribute under one key. The default policy absorbs nothing, so
/// nothing folds, and reads every attribute with [`AttrRule::default`].
/// Built with chained calls, so options can be added without breaking
/// callers.
///
/// It is `Clone` whatever `A` and `K`: a clone shares the closures.
pub struct FoldPolicy<A, K = ()> {
    absorbs: Option<AttrPredicate<A>>,
    rule: Option<Arc<RuleFn<K>>>,
}

impl<A, K> Clone for FoldPolicy<A, K> {
    fn clone(&self) -> Self {
        Self {
            absorbs: self.absorbs.clone(),
            rule: self.rule.clone(),
        }
    }
}

impl<A, K> Default for FoldPolicy<A, K> {
    fn default() -> Self {
        Self {
            absorbs: None,
            rule: None,
        }
    }
}

impl<A, K> fmt::Debug for FoldPolicy<A, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FoldPolicy")
            .field("absorbs", &self.absorbs.is_some())
            .field("rule", &self.rule.is_some())
            .finish_non_exhaustive()
    }
}

impl<A> FoldPolicy<A> {
    /// The default policy: nothing absorbs, and every attribute is read
    /// with [`AttrRule::default`]. Choose a key type with
    /// [`rule`](Self::rule).
    pub fn new() -> Self {
        Self::default()
    }
}

impl<A, K> FoldPolicy<A, K> {
    /// Which ref attributes are absorb edges: a live ref `T → X` with such
    /// an attribute folds `X` into `T`. The attribute should be a plain ref
    /// ([`RefKind::Ref`](crate::RefKind::Ref)), not a component.
    pub fn absorbs(mut self, absorbs: impl Fn(A) -> bool + Send + Sync + 'static) -> Self {
        self.absorbs = Some(Arc::new(absorbs));
        self
    }

    /// How views read each attribute: its [`AttrRule`], by key. The key
    /// type `K2` of `rule` becomes the policy's key type; the values are
    /// keyed with [`FoldKey`], so `K2` must implement `FoldKey<V>` for the
    /// folding's value type `V`. This replaces any earlier rule.
    ///
    /// # Example
    ///
    /// Tags from every member, but a file only from the head if it has one:
    ///
    /// ```
    /// use stainless_facts::{AttrKey, AttrRule, FoldKey, FoldPolicy, Lineage, Projection};
    ///
    /// enum Value {
    ///     Tag(String),
    ///     File(String),
    /// }
    ///
    /// #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    /// enum Kind {
    ///     Tag,
    ///     File,
    /// }
    ///
    /// impl FoldKey<Value> for Kind {
    ///     fn fold_key(value: &Value) -> Self {
    ///         match value {
    ///             Value::Tag(_) => Kind::Tag,
    ///             Value::File(_) => Kind::File,
    ///         }
    ///     }
    /// }
    ///
    /// // `A` is your RefSchema::Attr; `()` stands in for it here.
    /// let policy = FoldPolicy::<()>::new().rule(|key| match key {
    ///     AttrKey::Known(Kind::Tag) => AttrRule::new(Projection::Union, Lineage::Merge),
    ///     AttrKey::Known(Kind::File) => AttrRule::new(Projection::Latest, Lineage::KeepTarget),
    ///     AttrKey::Unknown(_) => AttrRule::default(),
    /// });
    /// # let _: FoldPolicy<(), Kind> = policy;
    /// ```
    pub fn rule<K2>(
        self,
        rule: impl Fn(&AttrKey<K2>) -> AttrRule + Send + Sync + 'static,
    ) -> FoldPolicy<A, K2> {
        FoldPolicy {
            absorbs: self.absorbs,
            rule: Some(Arc::new(rule)),
        }
    }

    fn is_absorb(&self, attr: A) -> bool {
        self.absorbs.as_ref().is_some_and(|absorbs| absorbs(attr))
    }
}

/// The attribute key of a value, which folded views group values by and
/// [`FoldPolicy::rule`] chooses an [`AttrRule`] for.
///
/// Implement it for your own attribute kind, typically a fieldless enum
/// with one variant per attribute of your value type `V`. `()` implements
/// it for every `V`, putting every known attribute under one key: the
/// default.
pub trait FoldKey<V> {
    /// The key of `value`.
    fn fold_key(value: &V) -> Self;
}

impl<V> FoldKey<V> for () {
    fn fold_key(_: &V) -> Self {}
}

/// The key of an attribute in a folded view: [`FoldKey`] for a known
/// value, the tag `t` for an [`Attr::Unknown`] one. Unknown attributes get
/// the rule their key gets, typically [`AttrRule::default`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AttrKey<K> {
    /// The key of a value this reader decodes.
    Known(K),
    /// The tag `t` of an attribute this reader cannot decode.
    Unknown(String),
}

impl<K> AttrKey<K> {
    /// The key of `value`.
    fn of<V>(value: &Attr<V>) -> Self
    where
        K: FoldKey<V>,
    {
        match value {
            Attr::Known(known) => AttrKey::Known(K::fold_key(known)),
            Attr::Unknown(unknown) => AttrKey::Unknown(unknown.t.clone()),
        }
    }
}

/// Which folded value is current: the axis of [`LatestWins`],
/// [`EarliestWins`] and [`Union`](crate::Union) (#13). It only decides
/// [`FoldedAttr::current`].
///
/// [`LatestWins`]: crate::LatestWins
/// [`EarliestWins`]: crate::EarliestWins
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Projection {
    /// The value with the greatest `last` stamp, like
    /// [`LatestWins`](crate::LatestWins).
    #[default]
    Latest,
    /// The value with the least `first` stamp, like
    /// [`EarliestWins`](crate::EarliestWins).
    Earliest,
    /// Every value, in order of their `first` stamps, like
    /// [`Union`](crate::Union).
    Union,
}

/// Which members of a class contribute to an attribute of its view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Lineage {
    /// Every member contributes: as if every value had been asserted on
    /// the head.
    #[default]
    Merge,
    /// The head's own live entries for the attribute, if it has any;
    /// otherwise every member, as under [`Merge`](Self::Merge).
    KeepTarget,
    /// Only the head's own: absorbed members never contribute.
    Drop,
}

/// How a folded view reads one attribute: a [`Projection`] and a
/// [`Lineage`]. The default is [`Projection::Latest`] and
/// [`Lineage::Merge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct AttrRule {
    /// Which value is [`current`](FoldedAttr::current).
    pub projection: Projection,
    /// Which members contribute.
    pub lineage: Lineage,
}

impl AttrRule {
    /// A rule with this projection and lineage.
    pub fn new(projection: Projection, lineage: Lineage) -> Self {
        Self {
            projection,
            lineage,
        }
    }
}

/// What an entity is, as seen by a [`Folding`]; see [`Folding::status`].
///
/// Every entity has exactly one status. It is `#[non_exhaustive]`: a later
/// version may tell more statuses apart, so match it with a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EntityStatus<'a, E> {
    /// Seen, not folded, and with at least one live value. A head with
    /// members is always live: it carries a live absorb edge.
    Live,
    /// Folded into this head, whatever the entity's own values. Its head is
    /// always [`Live`](Self::Live).
    FoldedInto(&'a E),
    /// Seen (a fact was observed on it), not folded, and with no live value:
    /// everything asserted on it was retracted, or it only ever saw
    /// retracts.
    Retired,
    /// Never seen: no fact was observed on it, and no live absorb edge
    /// folds it.
    Unknown,
}

/// A competing claim: a live absorb edge that is inert because its target
/// was already folded into another head; see [`Folding::claims`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Claim<'a, E> {
    /// The entity carrying the inert edge.
    pub by: &'a E,
    /// The entity it claims.
    pub target: &'a E,
    /// The head `target` is folded into now.
    pub holder: &'a E,
}

/// The state of a [`Folding`], as serialized: per-entity ledgers, the
/// fold-local clock and the touched set. Deserialize it and pass it to
/// [`Folding::resume`].
///
/// Deserializing does not validate it, so only deserialize what a
/// `Folding` serialized.
#[derive(Debug, Clone, Deserialize)]
#[serde(bound(deserialize = "E: Deserialize<'de>, V: DeserializeOwned, S: Deserialize<'de>"))]
pub struct FoldingCheckpoint<E, V, S> {
    /// Every seen entity with its ledger, in first-seen order.
    entities: Vec<(E, Ledger<V, S>)>,
    /// The `seq` of the next fact.
    clock: u64,
    /// Entities touched since the last [`Folding::take_touched`], each
    /// once, in the order they were first touched: so the checkpoint
    /// serializes the same way every time.
    touched: Vec<E>,
}

/// A borrowed [`FoldingCheckpoint`], to serialize one: with its own
/// touched list, or (for a `Checkpointed` folding) an empty one. The one
/// definition of the format, so both write the same bytes.
#[derive(Serialize)]
#[serde(
    rename = "FoldingCheckpoint",
    bound(serialize = "E: Serialize, V: Serialize, S: Serialize")
)]
struct CheckpointRef<'a, E, V, S> {
    entities: &'a [(E, Ledger<V, S>)],
    clock: u64,
    touched: &'a [E],
}

impl<E, V, S> FoldingCheckpoint<E, V, S> {
    /// This checkpoint, borrowed, with `touched` as its touched list.
    fn with_touched<'a>(&'a self, touched: &'a [E]) -> CheckpointRef<'a, E, V, S> {
        CheckpointRef {
            entities: &self.entities,
            clock: self.clock,
            touched,
        }
    }
}

impl<E: Serialize, V: Serialize, S: Serialize> Serialize for FoldingCheckpoint<E, V, S> {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        self.with_touched(&self.touched).serialize(serializer)
    }
}

impl<E, V, S> Default for FoldingCheckpoint<E, V, S> {
    fn default() -> Self {
        Self {
            entities: Vec::new(),
            clock: 0,
            touched: Vec::new(),
        }
    }
}

impl<E: Eq, V: Eq, S: Eq> PartialEq for FoldingCheckpoint<E, V, S> {
    fn eq(&self, other: &Self) -> bool {
        self.entities == other.entities
            && self.clock == other.clock
            && self.touched == other.touched
    }
}

impl<E: Eq, V: Eq, S: Eq> Eq for FoldingCheckpoint<E, V, S> {}

/// A live absorb edge.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Edge<E> {
    origin: E,
    target: E,
}

/// What the live absorb edges derive: a pure function of the ledgers.
#[derive(Debug, Clone)]
struct Structure<E> {
    /// Live absorb edges, by their first stamp (unique: the clock is
    /// global).
    edges: BTreeMap<Stamp, Edge<E>>,
    /// The stamps of the live edges at each endpoint, in either direction.
    incident: HashMap<E, BTreeSet<Stamp>>,
    /// Folded entity -> its head. Heads and unfolded entities are absent.
    head: HashMap<E, E>,
    /// Head -> the head, then its members in fold order. Only heads with
    /// members.
    members: HashMap<E, Vec<E>>,
    /// Inert competing claims `(by, target)`, by the edge's first stamp.
    claims: BTreeMap<Stamp, (E, E)>,
    /// Head -> the greatest stamp of any live edge, inert ones included,
    /// incident to a member of its class. Only heads with members: for an
    /// entity in no class, it is the last of its `incident` stamps.
    class_max: HashMap<E, Stamp>,
}

impl<E> Default for Structure<E> {
    fn default() -> Self {
        Self {
            edges: BTreeMap::new(),
            incident: HashMap::new(),
            head: HashMap::new(),
            members: HashMap::new(),
            claims: BTreeMap::new(),
            class_max: HashMap::new(),
        }
    }
}

impl<E: Eq + Hash + Clone> Structure<E> {
    /// The head of `entity`: itself unless folded.
    fn find<'a>(&'a self, entity: &'a E) -> &'a E {
        self.head.get(entity).unwrap_or(entity)
    }

    fn insert_edge(&mut self, stamp: Stamp, origin: E, target: E) {
        for end in [&origin, &target] {
            self.incident.entry(end.clone()).or_default().insert(stamp);
        }
        self.edges.insert(stamp, Edge { origin, target });
    }

    fn remove_edge(&mut self, stamp: Stamp) -> Option<Edge<E>> {
        let edge = self.edges.remove(&stamp)?;
        for end in [&edge.origin, &edge.target] {
            if let Some(stamps) = self.incident.get_mut(end) {
                stamps.remove(&stamp);
                if stamps.is_empty() {
                    self.incident.remove(end);
                }
            }
        }
        Some(edge)
    }

    /// The entities weakly connected to `seeds` through live edges, seeds
    /// included.
    fn component(&self, seeds: [&E; 2]) -> Vec<E> {
        let mut seen: HashSet<E> = HashSet::new();
        let mut queue: Vec<E> = Vec::new();
        for seed in seeds {
            if seen.insert(seed.clone()) {
                queue.push(seed.clone());
            }
        }
        let mut nodes = Vec::new();
        while let Some(node) = queue.pop() {
            for stamp in self.incident.get(&node).into_iter().flatten() {
                let edge = &self.edges[stamp];
                for end in [&edge.origin, &edge.target] {
                    if seen.insert(end.clone()) {
                        queue.push(end.clone());
                    }
                }
            }
            nodes.push(node);
        }
        nodes
    }

    /// The stamps of every live edge incident to `nodes`, in order.
    fn edges_of(&self, nodes: &[E]) -> BTreeSet<Stamp> {
        nodes
            .iter()
            .filter_map(|node| self.incident.get(node))
            .flatten()
            .copied()
            .collect()
    }

    /// The greatest stamp of any live edge incident to a member of the
    /// class headed by `head`, if any.
    fn class_max(&self, head: &E) -> Option<Stamp> {
        if self.members.contains_key(head) {
            return self.class_max.get(head).copied();
        }
        self.incident
            .get(head)
            .and_then(|stamps| stamps.last().copied())
    }

    /// One step of the procedure, for the live edge `stamp`. Every live
    /// edge must be in `incident` already, for `class_max`.
    fn step(&mut self, stamp: Stamp) {
        let Edge { origin, target } = self.edges[&stamp].clone();
        let h = self.find(&origin).clone();
        let r = self.find(&target).clone();
        if r == h {
            return; // Self, repeated or cycle-closing: inert.
        }
        if target != r {
            // Already folded into another head: the first claim won.
            self.claims.insert(stamp, (origin, target));
            return;
        }
        let max = self.class_max(&h).max(self.class_max(&r));
        let absorbed = self.members.remove(&r).unwrap_or_else(|| vec![r]);
        for member in &absorbed {
            self.head.insert(member.clone(), h.clone());
        }
        self.class_max.remove(&absorbed[0]);
        self.class_max
            .insert(h.clone(), max.expect("the edge is incident to both"));
        self.members
            .entry(h.clone())
            .or_insert_with(|| vec![h])
            .extend(absorbed);
    }

    /// Run the procedure again over the edges of `nodes`, a union of whole
    /// components, from scratch.
    fn rebuild(&mut self, nodes: &[E]) {
        let set: HashSet<&E> = nodes.iter().collect();
        for node in nodes {
            self.head.remove(node);
            self.members.remove(node);
            self.class_max.remove(node);
        }
        self.claims.retain(|_, (by, _)| !set.contains(by));
        for stamp in self.edges_of(nodes) {
            self.step(stamp);
        }
    }

    /// Add the live edge `stamp`, recording in `touched` every entity whose
    /// head changed, with its old and new heads, in a deterministic order.
    fn connect(&mut self, stamp: Stamp, origin: E, target: E, touched: &mut Vec<E>) {
        let h = self.find(&origin).clone();
        let r = self.find(&target).clone();
        // The fast path: no live edge incident to `h`'s or `r`'s class,
        // inert ones included, sorts after this one. Then no later edge
        // meets either class, so each is taken as it was, and the
        // procedure would take this edge last.
        let last = [&h, &r]
            .into_iter()
            .all(|head| self.class_max(head).is_none_or(|max| max < stamp));
        if !last {
            // Re-run the procedure over the whole component.
            let nodes = self.component([&origin, &target]);
            let before = self.heads_of(&nodes);
            self.insert_edge(stamp, origin, target);
            self.rebuild(&nodes);
            self.diff(before, touched);
            return;
        }
        let folds = r != h && target == r;
        self.insert_edge(stamp, origin, target);
        for head in [&h, &r] {
            if let Some(max) = self.class_max.get_mut(head) {
                *max = stamp;
            }
        }
        if folds {
            // Only `r`'s class changes head: to `h`.
            let absorbed = self
                .members
                .get(&r)
                .map_or(std::slice::from_ref(&r), Vec::as_slice);
            for member in absorbed {
                touched.extend([h.clone(), r.clone(), member.clone()]);
            }
        }
        self.step(stamp);
    }

    /// Remove the live edge `stamp`, like [`connect`](Self::connect).
    fn disconnect(&mut self, stamp: Stamp, touched: &mut Vec<E>) {
        let Some(edge) = self.remove_edge(stamp) else {
            return;
        };
        // The old component is the union of the endpoints' components now.
        let nodes = self.component([&edge.origin, &edge.target]);
        let before = self.heads_of(&nodes);
        self.rebuild(&nodes);
        self.diff(before, touched);
    }

    fn heads_of(&self, nodes: &[E]) -> Vec<(E, E)> {
        nodes
            .iter()
            .map(|node| (node.clone(), self.find(node).clone()))
            .collect()
    }

    fn diff(&self, before: Vec<(E, E)>, touched: &mut Vec<E>) {
        for (node, old) in before {
            let new = self.find(&node);
            if *new != old {
                touched.extend([new.clone(), old, node]);
            }
        }
    }
}

impl<E: Eq + Hash> PartialEq for Structure<E> {
    fn eq(&self, other: &Self) -> bool {
        self.edges == other.edges
            && self.incident == other.incident
            && self.head == other.head
            && self.members == other.members
            && self.claims == other.claims
            && self.class_max == other.class_max
    }
}

/// Entity folding over a fact stream: per-entity ledgers, and the classes
/// of folded entities they derive. See the [module docs](crate::folding).
///
/// Feed it every fact in log order with [`observe`](Self::observe) or
/// [`observe_open`](Self::observe_open). Read the structure with
/// [`status`](Self::status), [`head`](Self::head),
/// [`members`](Self::members) and [`claims`](Self::claims), and a class
/// as one entity with [`view`](Self::view).
///
/// # Memory
///
/// It keeps a ledger per seen entity: every distinct value, and the live
/// ones with their stamps and sources, like a prune's first pass.
///
/// # Bounds
///
/// The methods need `E: Eq + Hash + Clone`, `V: RefSchema<E> + Eq + Clone`
/// and `S: Clone`; [`view`](Self::view) also needs
/// `K: FoldKey<V> + Eq + Clone`. Values are compared with `==` only.
///
/// `K` is the policy's attribute key type; see [`FoldPolicy::rule`].
pub struct Folding<E, V: RefSchema<E>, S, K = ()> {
    policy: FoldPolicy<V::Attr, K>,
    state: FoldingCheckpoint<E, V, S>,
    /// Entity -> index into `state.entities`.
    index: HashMap<E, usize>,
    /// The entities of `state.touched`, to keep them distinct.
    touched: HashSet<E>,
    structure: Structure<E>,
}

/// What is live, per entity and attribute, with provenance: a [`Folding`]
/// that absorbs nothing (ADR-007).
///
/// Build it with [`Folding::view_only`], feed it every fact in log order
/// ([`observe`](Folding::observe), [`observe_open`](Folding::observe_open)),
/// and read it with:
///
/// - [`view`](Folding::view): an entity's live values, per attribute (by
///   your [`FoldKey`] `K`, or the tag of an unknown attribute), with the
///   current value(s) under the attribute's [`Projection`]
///   ([`FoldedAttr::current`]) and, for each value, its first and last
///   assert and the source of the last ([`FoldedLive`]);
/// - [`entities`](Folding::entities): the entities with a live value, in
///   first-seen order, and [`entities_with`](Folding::entities_with): those
///   with a live value under one key;
/// - [`status`](Folding::status): `Live`, `Retired` (seen, nothing live) or
///   `Unknown`.
///
/// Its answers are those of an [`OpenFact`] reader folding each entity's
/// attribute into a [`LiveSet`](crate::LiveSet) and picking the current
/// value with [`LatestWins`](crate::LatestWins),
/// [`EarliestWins`](crate::EarliestWins) or [`Union`](crate::Union): the
/// ADR-001 liveness rule, so a Retract cancels the equal live value on its
/// own entity, whoever asserted it. For claims that must be retractable
/// per source, model them as separate attributes or put the source in the
/// value (ADR-007, decision 9).
///
/// It is a `Folding`, so everything a `Folding` does works: it serializes
/// as a [`FoldingCheckpoint`], resumes with [`Folding::resume`], and with
/// the `index` feature is a `Checkpointable`, so
/// `Checkpointed<LiveView<E, V, S, K>, E, V, S>` keeps it next to the
/// stream, configured with a `CheckpointId` and the policy
/// (`FoldPolicy::new().rule(..)`, which absorbs nothing). Turning on
/// [`FoldPolicy::absorbs`] makes it the folded view of ADR-005, with no
/// other change.
///
/// The value type must implement [`RefSchema<E>`], as for any `Folding`; a
/// value type with no refs implements it with no ref tags and a
/// `ref_target` that is always `None` (see the example).
///
/// # Example
///
/// ```
/// use chrono::DateTime;
/// use stainless_facts::{
///     Attr, AttrKey, AttrRule, Fact, FoldKey, Lineage, LiveView, Operation, Projection,
///     RefKind, RefSchema,
/// };
///
/// #[derive(Debug, Clone, PartialEq, Eq)]
/// enum Value {
///     Title(String),
///     Tag(String),
/// }
///
/// // No refs, so nothing can fold.
/// impl RefSchema<u32> for Value {
///     type Attr = ();
///     const REF_TAGS: &'static [&'static str] = &[];
///     fn ref_target(&self) -> Option<((), &u32)> {
///         None
///     }
///     fn kind((): ()) -> RefKind {
///         RefKind::Ref
///     }
/// }
///
/// #[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// enum Kind {
///     Title,
///     Tag,
/// }
///
/// impl FoldKey<Value> for Kind {
///     fn fold_key(value: &Value) -> Self {
///         match value {
///             Value::Title(_) => Kind::Title,
///             Value::Tag(_) => Kind::Tag,
///         }
///     }
/// }
///
/// let mut live: LiveView<u32, Value, &str, Kind> = LiveView::view_only(|key| match key {
///     AttrKey::Known(Kind::Tag) => AttrRule::new(Projection::Union, Lineage::Merge),
///     _ => AttrRule::default(), // Latest
/// });
///
/// let at = |s: i64| DateTime::from_timestamp(1_700_000_000 + s, 0).unwrap();
/// let title = |s: &str| Value::Title(s.into());
/// let tag = |s: &str| Value::Tag(s.into());
/// for (e, value, s, by, op) in [
///     (1, title("Song"), 1, "scanner", Operation::Assert),
///     (1, title("Song (remaster)"), 2, "user", Operation::Assert),
///     (1, tag("rock"), 3, "user", Operation::Assert),
///     (2, tag("jazz"), 4, "scanner", Operation::Assert),
///     (2, tag("jazz"), 5, "user", Operation::Retract),
/// ] {
///     live.observe(&Fact::new(e, value, at(s), by, op));
/// }
///
/// // Entity 2 has nothing live: everything asserted on it was retracted.
/// assert_eq!(live.entities().collect::<Vec<_>>(), [&1]);
/// assert_eq!(live.entities_with(&AttrKey::Known(Kind::Tag)).collect::<Vec<_>>(), [&1]);
///
/// let track = live.view(&1).unwrap();
/// let titles = track.attr(&AttrKey::Known(Kind::Title));
/// let current = &titles.current()[0];
/// assert_eq!(current.value, &Attr::Known(title("Song (remaster)")));
/// assert_eq!((*current.source, current.first.at), ("user", at(2)));
/// // Both titles are live; Latest picks one.
/// assert_eq!(titles.union().len(), 2);
/// ```
pub type LiveView<E, V, S, K = ()> = Folding<E, V, S, K>;

impl<E, V: RefSchema<E>, S, K> fmt::Debug for Folding<E, V, S, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Folding")
            .field("policy", &self.policy)
            .field("entities", &self.state.entities.len())
            .field("edges", &self.structure.edges.len())
            .finish_non_exhaustive()
    }
}

impl<E, V, S, K> Serialize for Folding<E, V, S, K>
where
    E: Serialize,
    V: RefSchema<E> + Serialize,
    S: Serialize,
{
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        self.state.serialize(serializer)
    }
}

impl<E, V, S, K> Folding<E, V, S, K>
where
    E: Serialize,
    V: RefSchema<E> + Serialize,
    S: Serialize,
{
    /// Serialize as a [`FoldingCheckpoint`] with an empty touched list:
    /// what a `Checkpointed` folding saves (ADR-007).
    #[cfg_attr(not(feature = "index"), allow(dead_code))]
    pub(crate) fn serialize_untouched<Ser: Serializer>(
        &self,
        serializer: Ser,
    ) -> Result<Ser::Ok, Ser::Error> {
        self.state.with_touched(&[]).serialize(serializer)
    }
}

impl<E, V, S, K> Folding<E, V, S, K>
where
    E: Eq + Hash + Clone,
    V: RefSchema<E> + Eq + Clone,
    S: Clone,
{
    /// A folding that has observed nothing, reading absorb edges under
    /// `policy`.
    pub fn new(policy: FoldPolicy<V::Attr, K>) -> Self {
        Self {
            policy,
            state: FoldingCheckpoint::default(),
            index: HashMap::new(),
            touched: HashSet::new(),
            structure: Structure::default(),
        }
    }

    /// A [`LiveView`]: a folding whose policy absorbs nothing, reading
    /// each attribute under `rule` (its [`Projection`] decides which values
    /// are [`current`](FoldedAttr::current); the [`Lineage`] does not
    /// matter, as every class is one entity). The same as
    /// `Folding::new(FoldPolicy::new().rule(rule))`.
    ///
    /// For the default rule ([`Projection::Latest`] for every attribute),
    /// pass `|_| AttrRule::default()`. See [`LiveView`] for an example.
    pub fn view_only(rule: impl Fn(&AttrKey<K>) -> AttrRule + Send + Sync + 'static) -> Self {
        Self::new(FoldPolicy::<V::Attr>::new().rule(rule))
    }

    /// Resume from a checkpoint, as serialized from a `Folding`, under
    /// `policy`. Use the policy the checkpointed folding had: the heads,
    /// members and claims are derived again under it.
    pub fn resume(checkpoint: FoldingCheckpoint<E, V, S>, policy: FoldPolicy<V::Attr, K>) -> Self {
        let index = checkpoint
            .entities
            .iter()
            .enumerate()
            .map(|(id, (entity, _))| (entity.clone(), id))
            .collect();
        let mut structure = Structure::default();
        for (entity, ledger) in &checkpoint.entities {
            for live in ledger.live().iter() {
                if let Attr::Known(value) = ledger.value_of(live) {
                    if let Some(target) = absorb_target(&policy, value) {
                        structure.insert_edge(live.first, entity.clone(), target.clone());
                    }
                }
            }
        }
        // Every component at once: they do not interact.
        let stamps: Vec<Stamp> = structure.edges.keys().copied().collect();
        for stamp in stamps {
            structure.step(stamp);
        }
        let touched = checkpoint.touched.iter().cloned().collect();
        Self {
            policy,
            state: checkpoint,
            index,
            touched,
            structure,
        }
    }

    /// Observe one fact, in log order.
    pub fn observe(&mut self, fact: &Fact<E, V, S>) {
        self.observe_parts(
            fact.entity(),
            AttrRef::Known(fact.value()),
            *fact.timestamp(),
            fact.source(),
            fact.operation(),
        );
    }

    /// Observe one [`OpenFact`], in log order; like
    /// [`observe`](Self::observe). An [`Attr::Unknown`] value goes into its
    /// entity's ledger like any other, but is never an absorb edge.
    pub fn observe_open(&mut self, fact: &OpenFact<E, V, S>) {
        self.observe_open_tracked(fact);
    }

    /// [`observe_open`](Self::observe_open), reporting the fact's `seq` and
    /// what changed structurally.
    fn observe_open_tracked(&mut self, fact: &OpenFact<E, V, S>) -> Observed<E> {
        self.observe_parts(
            fact.entity(),
            AttrRef::from(fact.value()),
            *fact.timestamp(),
            fact.source(),
            fact.operation(),
        )
    }

    fn observe_parts(
        &mut self,
        entity: &E,
        value: AttrRef<'_, V>,
        at: DateTime<Utc>,
        source: &S,
        operation: Operation,
    ) -> Observed<E> {
        // Every fact takes the next tick, so stamps compare across entities.
        let seq = self.state.clock;
        self.state.clock += 1;
        let target = match value {
            AttrRef::Known(known) => absorb_target(&self.policy, known).cloned(),
            AttrRef::Unknown(_) => None,
        };
        let id = self.slot(entity);
        let ledger = &mut self.state.entities[id].1;
        let mut changed = Vec::new();
        let mut cancelled = false;
        match operation {
            Operation::Assert => {
                let (group, _) = ledger.group_or_insert(|v| value.matches(v), || value.to_attr());
                let stamp = Stamp { at, seq };
                let asserted = ledger.assert_stamped(group, stamp, source.clone());
                if let (Asserted::New, Some(target)) = (asserted, target) {
                    self.structure
                        .connect(stamp, entity.clone(), target, &mut changed);
                }
            }
            Operation::Retract => {
                let retracted = match ledger.group_of(|v| value.matches(v)) {
                    Some(group) => ledger.retract(group),
                    None => Retracted::Absent,
                };
                cancelled = matches!(retracted, Retracted::Cancelled(_));
                if let (Retracted::Cancelled(live), Some(_)) = (retracted, target) {
                    self.structure.disconnect(live.first, &mut changed);
                }
            }
        }
        let head = self.structure.find(entity).clone();
        for touched in [entity.clone(), head]
            .into_iter()
            .chain(changed.iter().cloned())
        {
            if !self.touched.contains(&touched) {
                self.touched.insert(touched.clone());
                self.state.touched.push(touched);
            }
        }
        Observed {
            seq,
            changed,
            cancelled,
        }
    }

    /// The ledger of `entity`, if it was seen.
    fn ledger(&self, entity: &E) -> Option<&Ledger<V, S>> {
        self.index.get(entity).map(|&id| &self.state.entities[id].1)
    }

    /// The index of `entity`'s ledger, adding an empty one if it is new.
    fn slot(&mut self, entity: &E) -> usize {
        if let Some(&id) = self.index.get(entity) {
            return id;
        }
        let id = self.state.entities.len();
        self.index.insert(entity.clone(), id);
        self.state.entities.push((entity.clone(), Ledger::new()));
        id
    }

    /// Drain the entities touched since the last call.
    ///
    /// It over-approximates: an entity not in it has the same
    /// [`status`](Self::status) and [`head`](Self::head) as at the last
    /// call. It holds every entity a fact was observed on and its head, and,
    /// for every entity whose head changed, the entity and its old and new
    /// heads (whose members changed).
    pub fn take_touched(&mut self) -> HashSet<E> {
        self.state.touched.clear();
        std::mem::take(&mut self.touched)
    }

    /// The status of `entity`; see [`EntityStatus`].
    pub fn status(&self, entity: &E) -> EntityStatus<'_, E> {
        if let Some(head) = self.structure.head.get(entity) {
            return EntityStatus::FoldedInto(head);
        }
        match self.index.get(entity) {
            Some(&id) if self.state.entities[id].1.live().is_empty() => EntityStatus::Retired,
            Some(_) => EntityStatus::Live,
            None => EntityStatus::Unknown,
        }
    }

    /// The head `entity` is folded into, or `entity` itself if it is not
    /// folded (or unknown). Resolve refs with it.
    pub fn head<'a>(&'a self, entity: &'a E) -> &'a E {
        self.structure.find(entity)
    }

    /// The class headed by `head`: `head` first, then its members in fold
    /// order. Just `[head]` for a seen entity with no members; empty if
    /// `head` is folded into another head, or unknown.
    pub fn members<'a>(&'a self, head: &'a E) -> &'a [E] {
        if let Some(members) = self.structure.members.get(head) {
            return members;
        }
        match self.status(head) {
            EntityStatus::Live | EntityStatus::Retired => std::slice::from_ref(head),
            EntityStatus::FoldedInto(_) | EntityStatus::Unknown => &[],
        }
    }

    /// The inert competing claims, in order of their edges' first stamps:
    /// live absorb edges whose target was already folded into another
    /// head when the edge was taken. See the [module docs](crate::folding).
    pub fn claims(&self) -> impl Iterator<Item = Claim<'_, E>> + '_ {
        self.structure
            .claims
            .values()
            .map(move |(by, target)| Claim {
                by,
                target,
                holder: self.head(target),
            })
    }

    /// The live heads, in first-seen order: exactly the entities whose
    /// [`status`](Self::status) is [`EntityStatus::Live`], so exactly those
    /// with a [`view`](Self::view). An entity is seen when the first fact
    /// on it is observed, whatever the fact.
    ///
    /// For a [`LiveView`], which folds nothing, these are the entities with
    /// at least one live value: an entity whose every assert was
    /// retracted, or that only saw retracts, is
    /// [`Retired`](EntityStatus::Retired) and not listed. With absorb
    /// edges, an entity folded into another head is not listed either (its
    /// head is), and a head is always listed.
    ///
    /// It walks the seen entities, so a call costs time in their number,
    /// not in the stream's length; it reads no file.
    pub fn entities(&self) -> impl Iterator<Item = &E> + '_ {
        self.state
            .entities
            .iter()
            .filter(|(entity, ledger)| {
                !ledger.live().is_empty() && !self.structure.head.contains_key(entity)
            })
            .map(|(entity, _)| entity)
    }
}

impl<E, V, S, K> Folding<E, V, S, K>
where
    E: Eq + Hash + Clone,
    V: RefSchema<E> + Eq + Clone,
    S: Clone,
    K: FoldKey<V> + Eq + Clone,
{
    /// The folded view of `entity`: its class read as one entity.
    ///
    /// `Some` exactly when `entity` is [`EntityStatus::Live`]: a head with
    /// members, or a live entity nothing is folded into, whose view is a
    /// class of one (its own live values). `None` for an entity folded
    /// into another head (view its [`head`](Self::head)), retired or
    /// unknown.
    ///
    /// The view is computed on read from the members' live values, so it
    /// costs a pass over them; keep it while you read several attributes.
    pub fn view(&self, entity: &E) -> Option<FoldedEntity<'_, E, V, S, K>> {
        if !matches!(self.status(entity), EntityStatus::Live) {
            return None;
        }
        // A live entity has a ledger.
        let head = &self.state.entities[self.index[entity]].0;
        let mut entries = Vec::new();
        for member in self.members(head) {
            // A folded target with no facts has no ledger.
            let Some(&id) = self.index.get(member) else {
                continue;
            };
            let (origin, ledger) = &self.state.entities[id];
            for live in ledger.live().iter() {
                let value = ledger.value_of(live);
                entries.push(Entry {
                    key: KeyRef::of(value),
                    origin: Origin {
                        entity: origin,
                        first: live.first,
                        last: live.last,
                        source: &live.source,
                    },
                    value,
                });
            }
        }
        Some(FoldedEntity {
            head,
            entries,
            rule: self.policy.rule.as_deref(),
        })
    }

    /// The live heads whose view has a value under `key`, in first-seen
    /// order: the [`entities`](Self::entities) `e` for which
    /// `view(&e).unwrap().attr(key)` is not empty.
    ///
    /// For a [`LiveView`], these are the entities with at least one live
    /// value under `key`, a known attribute's [`FoldKey`] or an unknown
    /// one's tag ([`AttrKey::Unknown`]). With absorb edges, a head is
    /// listed when a member its rule's [`Lineage`] lets contribute has
    /// one: under [`Drop`](Lineage::Drop) the head itself, otherwise any
    /// member.
    ///
    /// It walks the live values of the seen entities, so a call costs time
    /// in their number, not in the stream's length; it reads no file.
    pub fn entities_with<'a>(&'a self, key: &'a AttrKey<K>) -> impl Iterator<Item = &'a E> + 'a {
        let lineage = self
            .policy
            .rule
            .as_deref()
            .map_or_else(AttrRule::default, |rule| rule(key))
            .lineage;
        self.entities().filter(move |head| match lineage {
            Lineage::Drop => self.has_live_under(head, key),
            Lineage::Merge | Lineage::KeepTarget => self
                .members(head)
                .iter()
                .any(|member| self.has_live_under(member, key)),
        })
    }

    /// Whether `entity` has a live value under `key`.
    fn has_live_under(&self, entity: &E, key: &AttrKey<K>) -> bool {
        self.ledger(entity).is_some_and(|ledger| {
            ledger
                .live()
                .iter()
                .any(|live| KeyRef::of(ledger.value_of(live)).is(key))
        })
    }

    /// Whether `entity` has a live value with the attribute of `value`.
    fn has_live_of_key(&self, entity: &E, value: &Attr<V>) -> bool {
        self.ledger(entity).is_some_and(|ledger| {
            ledger
                .live()
                .iter()
                .any(|live| same_key::<K, V>(ledger.value_of(live), value))
        })
    }

    /// The [`Lineage`] the policy gives the attribute of `value`.
    fn lineage(&self, value: &Attr<V>) -> Lineage {
        self.policy
            .rule
            .as_deref()
            .map_or_else(AttrRule::default, |rule| rule(&AttrKey::of(value)))
            .lineage
    }
}

/// What observing one fact did, for [`FoldingAggregates`].
struct Observed<E> {
    /// The fact's tick of the clock.
    seq: u64,
    /// Every entity whose head changed, with its old and new heads.
    changed: Vec<E>,
    /// Whether the fact was a Retract that cancelled a live value.
    cancelled: bool,
}

/// Whether `a` and `b` have the same [`AttrKey`], without building either.
fn same_key<K: FoldKey<V> + Eq, V>(a: &Attr<V>, b: &Attr<V>) -> bool {
    match (a, b) {
        (Attr::Known(a), Attr::Known(b)) => K::fold_key(a) == K::fold_key(b),
        (Attr::Unknown(a), Attr::Unknown(b)) => a.t == b.t,
        _ => false,
    }
}

/// The target of `value` if it is an absorb edge under `policy`.
fn absorb_target<'v, E, V: RefSchema<E>, K>(
    policy: &FoldPolicy<V::Attr, K>,
    value: &'v V,
) -> Option<&'v E> {
    let (attr, target) = value.ref_target()?;
    policy.is_absorb(attr).then_some(target)
}

/// One live value of one member, keyed.
struct Entry<'a, E, V, S, K> {
    key: KeyRef<'a, K>,
    origin: Origin<'a, E, S>,
    value: &'a Attr<V>,
}

/// An [`AttrKey`] that borrows the tag of an unknown value.
#[derive(PartialEq)]
enum KeyRef<'a, K> {
    Known(K),
    Unknown(&'a str),
}

impl<'a, K> KeyRef<'a, K> {
    /// The key of `value`.
    fn of<V>(value: &'a Attr<V>) -> Self
    where
        K: FoldKey<V>,
    {
        match value {
            Attr::Known(known) => KeyRef::Known(K::fold_key(known)),
            Attr::Unknown(unknown) => KeyRef::Unknown(&unknown.t),
        }
    }

    /// Whether this is `key`.
    fn is(&self, key: &AttrKey<K>) -> bool
    where
        K: PartialEq,
    {
        match (self, key) {
            (KeyRef::Known(a), AttrKey::Known(b)) => a == b,
            (KeyRef::Unknown(a), AttrKey::Unknown(b)) => *a == b,
            _ => false,
        }
    }

    /// The owned key.
    fn to_key(&self) -> AttrKey<K>
    where
        K: Clone,
    {
        match self {
            KeyRef::Known(k) => AttrKey::Known(k.clone()),
            KeyRef::Unknown(t) => AttrKey::Unknown((*t).to_owned()),
        }
    }
}

/// A class read as one entity: the folded view of a head; see
/// [`Folding::view`].
///
/// Read an attribute with [`attr`](Self::attr), or every non-empty one with
/// [`attrs`](Self::attrs). It borrows the [`Folding`].
pub struct FoldedEntity<'a, E, V, S, K = ()> {
    head: &'a E,
    /// Every live value of every member: member by member, so each
    /// member's values are contiguous (see [`group`]).
    entries: Vec<Entry<'a, E, V, S, K>>,
    rule: Option<&'a RuleFn<K>>,
}

impl<E: fmt::Debug, V, S, K> fmt::Debug for FoldedEntity<'_, E, V, S, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FoldedEntity")
            .field("head", self.head)
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl<'a, E: Eq, V: Eq, S, K: Eq + Clone> FoldedEntity<'a, E, V, S, K> {
    /// The head of the class.
    pub fn head(&self) -> &'a E {
        self.head
    }

    /// The attribute `key`, read under its [`AttrRule`]: the members its
    /// [`Lineage`] lets contribute, their live values grouped by `==`.
    /// Empty if no contributing member has a live value for it.
    pub fn attr(&self, key: &AttrKey<K>) -> FoldedAttr<'a, E, V, S, K> {
        let rule = self.rule.map_or_else(AttrRule::default, |rule| rule(key));
        let of_key = || self.entries.iter().filter(move |entry| entry.key.is(key));
        let own = |entry: &&Entry<'a, E, V, S, K>| entry.origin.entity == self.head;
        let has_own = || of_key().any(|entry| own(&entry));
        let values = match rule.lineage {
            Lineage::Merge => group(of_key()),
            Lineage::KeepTarget if !has_own() => group(of_key()),
            Lineage::KeepTarget | Lineage::Drop => group(of_key().filter(own)),
        };
        FoldedAttr {
            key: key.clone(),
            rule,
            values,
        }
    }

    /// Every attribute with at least one value, in order of their least
    /// `first` stamps.
    pub fn attrs(&self) -> Vec<FoldedAttr<'a, E, V, S, K>> {
        let mut keys: Vec<&KeyRef<'a, K>> = Vec::new();
        for entry in &self.entries {
            if !keys.contains(&&entry.key) {
                keys.push(&entry.key);
            }
        }
        let mut attrs: Vec<_> = keys
            .into_iter()
            .map(|key| self.attr(&key.to_key()))
            .filter(|attr| !attr.values.is_empty())
            .collect();
        attrs.sort_by_key(|attr| attr.values[0].first);
        attrs
    }
}

/// Group `entries`, each member's contiguous, by value: one [`FoldedLive`]
/// per distinct value, in order of first stamps, its origins too.
///
/// One member's live values are distinct already (one live entry per
/// value), so an entry is only compared with the values of the members
/// before its own: a class of one groups in one pass.
fn group<'a, 'e, E, V, S, K>(
    entries: impl Iterator<Item = &'e Entry<'a, E, V, S, K>>,
) -> Vec<FoldedLive<'a, E, V, S>>
where
    'a: 'e,
    V: Eq + 'a,
    E: Eq + 'a,
    S: 'a,
    K: 'e,
{
    let mut values: Vec<FoldedLive<'a, E, V, S>> = Vec::new();
    let mut member: Option<&'a E> = None;
    // The values grouped before `member`'s entries.
    let mut earlier = 0;
    for entry in entries {
        let origin = entry.origin;
        if member != Some(origin.entity) {
            member = Some(origin.entity);
            earlier = values.len();
        }
        match values[..earlier]
            .iter_mut()
            .find(|live| live.value == entry.value)
        {
            Some(live) => live.add(origin),
            None => values.push(FoldedLive {
                value: entry.value,
                first: origin.first,
                last: origin.last,
                source: origin.source,
                origins: vec![origin],
            }),
        }
    }
    // Stamps are unique: every fact takes the next tick.
    for live in &mut values {
        live.origins.sort_by_key(|origin| origin.first);
    }
    values.sort_by_key(|live| live.first);
    values
}

/// One attribute of a [`FoldedEntity`]: its values, and its projections.
#[derive(Debug, PartialEq, Eq)]
pub struct FoldedAttr<'a, E, V, S, K = ()> {
    key: AttrKey<K>,
    rule: AttrRule,
    /// By first stamp.
    values: Vec<FoldedLive<'a, E, V, S>>,
}

/// Needs only `K: Clone`: the values are borrowed.
impl<E, V, S, K: Clone> Clone for FoldedAttr<'_, E, V, S, K> {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            rule: self.rule,
            values: self.values.clone(),
        }
    }
}

impl<'a, E, V, S, K> FoldedAttr<'a, E, V, S, K> {
    /// The attribute's key.
    pub fn key(&self) -> &AttrKey<K> {
        &self.key
    }

    /// The rule it was read under.
    pub fn rule(&self) -> AttrRule {
        self.rule
    }

    /// The value with the greatest [`last`](FoldedLive::last) stamp, as
    /// [`LatestWins`](crate::LatestWins) would pick it had every
    /// contributing value been asserted on one entity.
    pub fn latest(&self) -> Option<&FoldedLive<'a, E, V, S>> {
        self.values.iter().max_by_key(|live| live.last)
    }

    /// The value with the least [`first`](FoldedLive::first) stamp, like
    /// [`EarliestWins`](crate::EarliestWins).
    pub fn earliest(&self) -> Option<&FoldedLive<'a, E, V, S>> {
        self.values.first()
    }

    /// Every value, in order of [`first`](FoldedLive::first) stamps, like
    /// [`Union`](crate::Union).
    pub fn union(&self) -> &[FoldedLive<'a, E, V, S>] {
        &self.values
    }

    /// The current values under the rule's [`Projection`]: at most one for
    /// [`Latest`](Projection::Latest) and
    /// [`Earliest`](Projection::Earliest), every value for
    /// [`Union`](Projection::Union).
    pub fn current(&self) -> &[FoldedLive<'a, E, V, S>] {
        let one = match self.rule.projection {
            Projection::Union => return &self.values,
            Projection::Latest => self.latest(),
            Projection::Earliest => self.earliest(),
        };
        one.map_or(&[], std::slice::from_ref)
    }

    /// Whether no value contributes.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// A value in a folded view, with the members it is live on.
///
/// Its stamps and source are those of one entity that had every origin's
/// asserts: `first` is the least origin `first`, `last` the greatest origin
/// `last`, and `source` the source of that `last`. Stamps compare across
/// entities: their `seq` is the folding's clock.
///
/// To remove it from the view, retract it on every origin;
/// [`retract_folded`] writes those facts.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FoldedLive<'a, E, V, S> {
    /// The value.
    pub value: &'a Attr<V>,
    /// The least `first` stamp of its origins.
    pub first: Stamp,
    /// The greatest `last` stamp of its origins.
    pub last: Stamp,
    /// The source of the assert in `last`.
    pub source: &'a S,
    /// The contributing members it is live on, by their `first` stamps.
    pub origins: Vec<Origin<'a, E, S>>,
}

/// No bounds: everything but the origins is borrowed or `Copy`.
impl<E, V, S> Clone for FoldedLive<'_, E, V, S> {
    fn clone(&self) -> Self {
        Self {
            value: self.value,
            first: self.first,
            last: self.last,
            source: self.source,
            origins: self.origins.clone(),
        }
    }
}

impl<'a, E, V, S> FoldedLive<'a, E, V, S> {
    fn add(&mut self, origin: Origin<'a, E, S>) {
        self.first = self.first.min(origin.first);
        if origin.last > self.last {
            self.last = origin.last;
            self.source = origin.source;
        }
        self.origins.push(origin);
    }
}

/// One member a [`FoldedLive`] value is live on, with that member's own
/// [`Live`](crate::Live) stamps and source.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Origin<'a, E, S> {
    /// The member.
    pub entity: &'a E,
    /// The assert that made the value live on it.
    pub first: Stamp,
    /// Its most recent assert of the value since `first`.
    pub last: Stamp,
    /// The source of the assert in `last`.
    pub source: &'a S,
}

impl<E, S> Clone for Origin<'_, E, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E, S> Copy for Origin<'_, E, S> {}

/// The facts that remove `live` from its folded view: one Retract of its
/// value per origin, stamped `at` and `by`, in origin order.
///
/// A Retract cancels the value only on the entity it is written to
/// (ADR-001), so a value held by several members needs one each. Write
/// them in one batch.
///
/// Under [`Lineage::KeepTarget`] the origins are the head alone while it
/// has entries for the attribute: retracting its last one falls back to
/// the lineage, which may hold the value too. Retracting an absorb edge
/// changes the classes.
///
/// # Example
///
/// ```
/// use chrono::DateTime;
/// use stainless_facts::{retract_folded, Attr, AttrKey, Fact, FoldPolicy, Folding, Operation, RefKind, RefSchema};
///
/// #[derive(Debug, Clone, PartialEq, Eq)]
/// enum Value {
///     Tag(String),
///     Absorbs(u32),
/// }
///
/// #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
/// enum RefAttr {
///     Absorbs,
/// }
///
/// impl RefSchema<u32> for Value {
///     type Attr = RefAttr;
///     const REF_TAGS: &'static [&'static str] = &["Absorbs"];
///     fn ref_target(&self) -> Option<(RefAttr, &u32)> {
///         match self {
///             Value::Absorbs(target) => Some((RefAttr::Absorbs, target)),
///             _ => None,
///         }
///     }
///     fn kind(_: RefAttr) -> RefKind {
///         RefKind::Ref
///     }
/// }
///
/// let at = |s: i64| DateTime::from_timestamp(1_700_000_000 + s, 0).unwrap();
/// let rock = || Value::Tag("rock".into());
/// let mut folding = Folding::new(FoldPolicy::new().absorbs(|a| a == RefAttr::Absorbs));
/// for fact in [
///     Fact::new(1, rock(), at(1), "scanner", Operation::Assert),
///     Fact::new(2, rock(), at(2), "user", Operation::Assert),
///     Fact::new(2, Value::Absorbs(1), at(3), "user", Operation::Assert),
/// ] {
///     folding.observe(&fact);
/// }
///
/// // One value, live on both members: two Retracts.
/// let facts = {
///     let view = folding.view(&2).unwrap();
///     let attr = view.attr(&AttrKey::Known(()));
///     let live = attr.union().iter().find(|l| l.value == &Attr::Known(rock())).unwrap();
///     assert_eq!(live.origins.len(), 2);
///     retract_folded(live, at(4), "user")
/// };
/// assert_eq!(facts.len(), 2);
/// for fact in &facts {
///     folding.observe_open(fact);
/// }
///
/// let view = folding.view(&2).unwrap();
/// let attr = view.attr(&AttrKey::Known(()));
/// assert!(attr.union().iter().all(|l| l.value != &Attr::Known(rock())));
/// ```
pub fn retract_folded<E: Clone, V: Clone, S: Clone>(
    live: &FoldedLive<'_, E, V, S>,
    at: DateTime<Utc>,
    by: S,
) -> Vec<OpenFact<E, V, S>> {
    live.origins
        .iter()
        .map(|origin| {
            Fact::new(
                origin.entity.clone(),
                live.value.clone(),
                at,
                by.clone(),
                Operation::Retract,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RefKind, UnknownAttribute};
    use serde_json::json;

    pub(super) type Id = u8;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "t", content = "v")]
    pub(super) enum Val {
        Absorbs(Id),
        Link(Id),
        Name(u8),
        Tag(u8),
        File(u8),
        Secret(u8),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub(super) enum RefAttr {
        Absorbs,
        Link,
    }

    impl RefSchema<Id> for Val {
        type Attr = RefAttr;
        const REF_TAGS: &'static [&'static str] = &["Absorbs", "Link"];

        fn ref_target(&self) -> Option<(RefAttr, &Id)> {
            match self {
                Val::Absorbs(id) => Some((RefAttr::Absorbs, id)),
                Val::Link(id) => Some((RefAttr::Link, id)),
                Val::Name(_) | Val::Tag(_) | Val::File(_) | Val::Secret(_) => None,
            }
        }

        fn kind(_: RefAttr) -> RefKind {
            RefKind::Ref
        }
    }

    type F = Folding<Id, Val, u8>;

    pub(super) fn policy() -> FoldPolicy<RefAttr> {
        FoldPolicy::new().absorbs(|attr| attr == RefAttr::Absorbs)
    }

    /// The attribute of a [`Val`], for views.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub(super) enum Kind {
        Absorbs,
        Link,
        Name,
        Tag,
        File,
        Secret,
    }

    impl FoldKey<Val> for Kind {
        fn fold_key(value: &Val) -> Self {
            match value {
                Val::Absorbs(_) => Kind::Absorbs,
                Val::Link(_) => Kind::Link,
                Val::Name(_) => Kind::Name,
                Val::Tag(_) => Kind::Tag,
                Val::File(_) => Kind::File,
                Val::Secret(_) => Kind::Secret,
            }
        }
    }

    /// Tags: Union + Merge; files: Latest + KeepTarget; secrets: Earliest +
    /// Drop; the rest (names, links, edges, unknowns): the default.
    pub(super) fn rules(key: &AttrKey<Kind>) -> AttrRule {
        match key {
            AttrKey::Known(Kind::Tag) => AttrRule::new(Projection::Union, Lineage::Merge),
            AttrKey::Known(Kind::File) => AttrRule::new(Projection::Latest, Lineage::KeepTarget),
            AttrKey::Known(Kind::Secret) => AttrRule::new(Projection::Earliest, Lineage::Drop),
            _ => AttrRule::default(),
        }
    }

    type FV = Folding<Id, Val, u8, Kind>;

    pub(super) fn view_policy() -> FoldPolicy<RefAttr, Kind> {
        policy().rule(rules)
    }

    fn put(folding: &mut FV, entity: Id, value: Val, at: i64, source: u8) {
        folding.observe(&Fact::new(entity, value, t(at), source, Operation::Assert));
    }

    fn unput(folding: &mut FV, entity: Id, value: Val) {
        folding.observe(&Fact::new(entity, value, t(9), 9, Operation::Retract));
    }

    fn known(kind: Kind) -> AttrKey<Kind> {
        AttrKey::Known(kind)
    }

    /// `(value, origin entities)` of each value of `key` in `entity`'s view.
    fn values_of(folding: &FV, entity: Id, key: Kind) -> Vec<(Val, Vec<Id>)> {
        let view = folding.view(&entity).expect("a live head");
        view.attr(&known(key))
            .union()
            .iter()
            .map(|live| {
                let Attr::Known(value) = live.value else {
                    panic!("known key, known value");
                };
                let origins = live.origins.iter().map(|o| *o.entity).collect();
                (value.clone(), origins)
            })
            .collect()
    }

    #[test]
    fn a_view_is_some_only_for_a_live_head_and_a_singleton_is_a_class_of_one() {
        let mut folding = FV::new(view_policy());
        put(&mut folding, A, Val::Tag(1), 1, 0);
        put(&mut folding, B, Val::Tag(2), 1, 0);
        put(&mut folding, C, Val::Tag(3), 1, 0);
        unput(&mut folding, C, Val::Tag(3));
        assert_eq!(
            values_of(&folding, A, Kind::Tag),
            vec![(Val::Tag(1), vec![A])]
        );
        assert_eq!(folding.view(&A).map(|v| *v.head()), Some(A));

        put(&mut folding, A, Val::Absorbs(B), 2, 0);
        assert!(folding.view(&B).is_none(), "folded");
        assert!(folding.view(&C).is_none(), "retired");
        assert!(folding.view(&D).is_none(), "unknown");
        assert_eq!(
            values_of(&folding, A, Kind::Tag),
            vec![(Val::Tag(1), vec![A]), (Val::Tag(2), vec![B])]
        );
    }

    /// `entities` lists exactly the entities with a view, in first-seen
    /// order; `entities_with` those whose view has the key, by lineage.
    #[test]
    fn entities_lists_the_live_heads_and_entities_with_follows_the_lineage() {
        let mut folding = FV::new(view_policy());
        let listed = |folding: &FV| folding.entities().copied().collect::<Vec<_>>();
        let with = |folding: &FV, key: AttrKey<Kind>| {
            folding.entities_with(&key).copied().collect::<Vec<_>>()
        };
        // D only ever sees a retract: seen, retired, not listed.
        unput(&mut folding, D, Val::Tag(4));
        put(&mut folding, C, Val::Tag(3), 1, 0);
        put(&mut folding, A, Val::Secret(1), 1, 0);
        put(&mut folding, B, Val::Secret(2), 1, 0);
        put(&mut folding, B, Val::Tag(2), 1, 0);
        put(&mut folding, B, Val::Name(2), 1, 0);
        assert_eq!(listed(&folding), [C, A, B]);
        assert_eq!(with(&folding, known(Kind::Tag)), [C, B]);
        assert_eq!(with(&folding, known(Kind::Name)), [B]);
        assert!(with(&folding, AttrKey::Unknown("Mood".into())).is_empty());

        // C retires; A absorbs B.
        unput(&mut folding, C, Val::Tag(3));
        put(&mut folding, A, Val::Absorbs(B), 2, 0);
        assert_eq!(listed(&folding), [A]);
        // Tag: Merge, so B's tag counts for A. Secret: Drop, A's own only.
        assert_eq!(with(&folding, known(Kind::Tag)), [A]);
        assert_eq!(with(&folding, known(Kind::Secret)), [A]);
        unput(&mut folding, A, Val::Secret(1));
        assert!(
            with(&folding, known(Kind::Secret)).is_empty(),
            "B's is dropped"
        );
        for e in [A, B, C, D, X] {
            let in_list = listed(&folding).contains(&e);
            assert_eq!(in_list, folding.view(&e).is_some(), "entity {e}");
        }
    }

    /// `view_only` absorbs nothing: an absorb-shaped ref is an ordinary
    /// value.
    #[test]
    fn view_only_folds_nothing() {
        let mut live: LiveView<Id, Val, u8, Kind> = LiveView::view_only(rules);
        put(&mut live, A, Val::Absorbs(B), 1, 0);
        put(&mut live, B, Val::Tag(1), 1, 0);
        assert_eq!(live.status(&B), EntityStatus::Live);
        assert_eq!(live.entities().copied().collect::<Vec<_>>(), [A, B]);
        assert_eq!(
            live.entities_with(&known(Kind::Absorbs))
                .copied()
                .collect::<Vec<_>>(),
            [A]
        );
        assert_eq!(values_of(&live, B, Kind::Tag), vec![(Val::Tag(1), vec![B])]);
    }

    #[test]
    fn folded_values_and_attributes_clone_without_bounds_on_entity_or_source() {
        /// Neither `Clone` nor `Copy`.
        #[derive(Debug, PartialEq, Eq)]
        struct Opaque;
        let value: Attr<u8> = Attr::Known(1);
        let stamp = Stamp { at: t(1), seq: 0 };
        let origin = Origin {
            entity: &Opaque,
            first: stamp,
            last: stamp,
            source: &Opaque,
        };
        let live = FoldedLive {
            value: &value,
            first: stamp,
            last: stamp,
            source: &Opaque,
            origins: vec![origin],
        };
        assert_eq!(live.clone(), live);
        let attr: FoldedAttr<'_, Opaque, u8, Opaque> = FoldedAttr {
            key: AttrKey::Known(()),
            rule: AttrRule::default(),
            values: vec![live],
        };
        assert_eq!(attr.clone(), attr);
    }

    #[test]
    fn under_merge_one_value_on_several_origins_is_one_entry_listing_each() {
        let mut folding = FV::new(view_policy());
        put(&mut folding, B, Val::Tag(1), 1, 7);
        put(&mut folding, A, Val::Tag(1), 2, 8);
        put(&mut folding, B, Val::Tag(1), 3, 9);
        put(&mut folding, A, Val::Absorbs(B), 4, 0);

        let view = folding.view(&A).expect("live head");
        let tags = view.attr(&known(Kind::Tag));
        let [live] = tags.union() else {
            panic!("one value: {tags:?}");
        };
        assert_eq!(live.value, &Attr::Known(Val::Tag(1)));
        assert_eq!((live.first.at, live.last.at, *live.source), (t(1), t(3), 9));
        let origins: Vec<_> = live
            .origins
            .iter()
            .map(|o| (*o.entity, o.first.at, o.last.at, *o.source))
            .collect();
        // By first stamp: B's first assert came first.
        assert_eq!(origins, vec![(B, t(1), t(3), 9), (A, t(2), t(2), 8)]);
    }

    #[test]
    fn keep_target_prefers_the_heads_own_entries_and_falls_back_to_the_lineage() {
        let mut folding = FV::new(view_policy());
        put(&mut folding, B, Val::File(2), 1, 0);
        put(&mut folding, C, Val::File(3), 2, 0);
        put(&mut folding, A, Val::Absorbs(B), 3, 0);
        put(&mut folding, A, Val::Absorbs(C), 4, 0);
        // The head has no file: the whole lineage.
        assert_eq!(
            values_of(&folding, A, Kind::File),
            vec![(Val::File(2), vec![B]), (Val::File(3), vec![C])]
        );

        put(&mut folding, A, Val::File(1), 5, 0);
        assert_eq!(
            values_of(&folding, A, Kind::File),
            vec![(Val::File(1), vec![A])]
        );

        // Retracting the head's own falls back again.
        unput(&mut folding, A, Val::File(1));
        assert_eq!(values_of(&folding, A, Kind::File).len(), 2);
    }

    #[test]
    fn drop_never_shows_absorbed_entries() {
        let mut folding = FV::new(view_policy());
        put(&mut folding, B, Val::Secret(2), 1, 0);
        put(&mut folding, A, Val::Absorbs(B), 2, 0);
        assert!(values_of(&folding, A, Kind::Secret).is_empty());
        // An empty attribute is not listed.
        let view = folding.view(&A).expect("live head");
        assert!(view.attrs().iter().all(|a| a.key() != &known(Kind::Secret)));

        put(&mut folding, A, Val::Secret(1), 3, 0);
        assert_eq!(
            values_of(&folding, A, Kind::Secret),
            vec![(Val::Secret(1), vec![A])]
        );
    }

    #[test]
    fn projections_match_latest_wins_earliest_wins_and_union() {
        let mut folding = FV::new(view_policy());
        put(&mut folding, B, Val::Name(1), 1, 0);
        put(&mut folding, A, Val::Name(2), 2, 0);
        // A redundant re-assert on another origin makes 1 the latest.
        put(&mut folding, A, Val::Name(1), 3, 0);
        put(&mut folding, A, Val::Absorbs(B), 4, 0);
        put(&mut folding, A, Val::Tag(5), 0, 0);
        put(&mut folding, B, Val::Tag(6), 0, 0);

        let view = folding.view(&A).expect("live head");
        let names = view.attr(&known(Kind::Name));
        let value = |live: Option<&FoldedLive<'_, Id, Val, u8>>| live.map(|l| l.value.clone());
        assert_eq!(value(names.latest()), Some(Attr::Known(Val::Name(1))));
        assert_eq!(value(names.earliest()), Some(Attr::Known(Val::Name(1))));
        assert_eq!(
            names.current(),
            names.latest().map(std::slice::from_ref).unwrap_or(&[])
        );
        assert_eq!(names.rule(), AttrRule::default());

        let tags = view.attr(&known(Kind::Tag));
        assert_eq!(tags.current(), tags.union());
        let order: Vec<_> = tags.union().iter().map(|l| l.value.clone()).collect();
        // Equal timestamps: by log order.
        assert_eq!(
            order,
            vec![Attr::Known(Val::Tag(5)), Attr::Known(Val::Tag(6))]
        );

        // Earliest, for secrets: by first stamp.
        put(&mut folding, A, Val::Secret(2), 2, 0);
        put(&mut folding, A, Val::Secret(1), 1, 0);
        let view = folding.view(&A).expect("live head");
        let secrets = view.attr(&known(Kind::Secret));
        assert_eq!(
            secrets
                .current()
                .iter()
                .map(|l| l.value.clone())
                .collect::<Vec<_>>(),
            vec![Attr::Known(Val::Secret(1))]
        );
    }

    #[test]
    fn unknown_attributes_are_keyed_by_tag_with_the_default_rule() {
        let mut folding = FV::new(view_policy());
        let mood = |v| {
            Attr::Unknown(UnknownAttribute {
                t: "Mood".to_owned(),
                v: json!(v),
            })
        };
        folding.observe_open(&Fact::new(B, mood(1), t(1), 0, Operation::Assert));
        folding.observe_open(&Fact::new(A, mood(2), t(2), 0, Operation::Assert));
        put(&mut folding, A, Val::Absorbs(B), 3, 0);

        let view = folding.view(&A).expect("live head");
        let moods = view.attr(&AttrKey::Unknown("Mood".to_owned()));
        assert_eq!(moods.union().len(), 2);
        assert_eq!(moods.latest().map(|l| l.value), Some(&mood(2)));
        let keys: Vec<_> = view.attrs().iter().map(|a| a.key().clone()).collect();
        // By first stamp.
        assert_eq!(
            keys,
            vec![AttrKey::Unknown("Mood".to_owned()), known(Kind::Absorbs)]
        );
    }

    #[test]
    fn the_default_key_puts_every_known_attribute_under_one_rule() {
        let mut folding = F::new(policy());
        assert_at(&mut folding, B, Val::Name(1), 1);
        assert_at(&mut folding, A, Val::Tag(1), 2);
        absorbs(&mut folding, A, B, 3);
        let view = folding.view(&A).expect("live head");
        let attrs = view.attrs();
        let [all] = attrs.as_slice() else {
            panic!("one key: {attrs:?}");
        };
        assert_eq!(all.key(), &AttrKey::Known(()));
        assert_eq!(all.union().len(), 3);
        // Latest by last stamp: the edge.
        assert_eq!(
            all.latest().map(|l| l.value),
            Some(&Attr::Known(Val::Absorbs(B)))
        );
    }

    #[test]
    fn retract_folded_writes_one_retract_per_origin_and_removes_the_value() {
        let mut folding = FV::new(view_policy());
        put(&mut folding, B, Val::Tag(1), 1, 0);
        put(&mut folding, A, Val::Tag(1), 2, 0);
        put(&mut folding, A, Val::Tag(2), 2, 0);
        put(&mut folding, A, Val::Absorbs(B), 3, 0);

        let view = folding.view(&A).expect("live head");
        let tags = view.attr(&known(Kind::Tag));
        let facts = retract_folded(&tags.union()[0], t(5), 4);
        let expected: Vec<OpenFact<Id, Val, u8>> = [B, A]
            .into_iter()
            .map(|e| Fact::new(e, Attr::Known(Val::Tag(1)), t(5), 4, Operation::Retract))
            .collect();
        assert_eq!(facts, expected);

        for fact in &facts {
            folding.observe_open(fact);
        }
        assert_eq!(
            values_of(&folding, A, Kind::Tag),
            vec![(Val::Tag(2), vec![A])]
        );
    }

    pub(super) fn t(n: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + n, 0).expect("valid timestamp")
    }

    fn assert_at(folding: &mut F, entity: Id, value: Val, at: i64) {
        folding.observe(&Fact::new(entity, value, t(at), 0, Operation::Assert));
    }

    fn retract(folding: &mut F, entity: Id, value: Val) {
        folding.observe(&Fact::new(entity, value, t(9), 1, Operation::Retract));
    }

    fn absorbs(folding: &mut F, by: Id, target: Id, at: i64) {
        assert_at(folding, by, Val::Absorbs(target), at);
    }

    fn claims(folding: &F) -> Vec<(Id, Id, Id)> {
        folding
            .claims()
            .map(|c| (*c.by, *c.target, *c.holder))
            .collect()
    }

    fn set(items: &[Id]) -> HashSet<Id> {
        items.iter().copied().collect()
    }

    pub(super) const A: Id = 1;
    pub(super) const B: Id = 2;
    pub(super) const C: Id = 3;
    pub(super) const D: Id = 4;
    pub(super) const X: Id = 9;

    #[test]
    fn a_chain_folds_into_the_first_head_and_lists_each_member_once() {
        let mut folding = F::new(policy());
        assert_at(&mut folding, C, Val::Name(3), 0);
        absorbs(&mut folding, A, B, 1);
        absorbs(&mut folding, B, C, 2);

        assert_eq!(folding.members(&A), &[A, B, C]);
        assert_eq!(folding.status(&A), EntityStatus::Live);
        assert_eq!(folding.status(&B), EntityStatus::FoldedInto(&A));
        assert_eq!(folding.status(&C), EntityStatus::FoldedInto(&A));
        for e in [A, B, C] {
            assert_eq!(folding.head(&e), &A);
        }
        assert!(folding.members(&B).is_empty());
        assert!(folding.members(&C).is_empty());
        assert!(claims(&folding).is_empty());
    }

    #[test]
    fn a_chain_built_from_the_bottom_up_has_the_same_members() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, B, C, 1);
        assert_eq!(folding.members(&B), &[B, C]);
        absorbs(&mut folding, A, B, 2);
        assert_eq!(folding.members(&A), &[A, B, C]);
        assert!(folding.members(&B).is_empty());
        assert_eq!(folding.status(&C), EntityStatus::FoldedInto(&A));
    }

    #[test]
    fn a_class_with_members_folds_whole_after_the_heads_members() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, A, B, 1);
        absorbs(&mut folding, C, D, 2);
        absorbs(&mut folding, C, A, 3);
        assert_eq!(folding.members(&C), &[C, D, A, B]);
        assert_eq!(folding.head(&B), &C);
    }

    #[test]
    fn a_cycle_folds_once_and_the_closing_edge_is_inert() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, A, B, 1);
        absorbs(&mut folding, B, A, 2);

        assert_eq!(folding.status(&A), EntityStatus::Live);
        assert_eq!(folding.status(&B), EntityStatus::FoldedInto(&A));
        assert_eq!(folding.members(&A), &[A, B]);
        assert!(claims(&folding).is_empty());
    }

    #[test]
    fn a_self_edge_is_inert() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, A, A, 1);
        assert_eq!(folding.status(&A), EntityStatus::Live);
        assert_eq!(folding.head(&A), &A);
        assert_eq!(folding.members(&A), &[A]);
        assert!(claims(&folding).is_empty());
    }

    #[test]
    fn an_edge_to_an_entity_with_no_facts_still_folds_it() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, A, X, 1);
        assert_eq!(folding.status(&X), EntityStatus::FoldedInto(&A));
        assert_eq!(folding.members(&A), &[A, X]);

        // Without the edge it was never seen.
        retract(&mut folding, A, Val::Absorbs(X));
        assert_eq!(folding.status(&X), EntityStatus::Unknown);
        assert_eq!(folding.head(&X), &X);
        assert!(folding.members(&X).is_empty());
        assert_eq!(folding.members(&A), &[A]);

        // Facts on X after the fold stay folded, and come back on un-fold.
        absorbs(&mut folding, A, X, 2);
        assert_at(&mut folding, X, Val::Name(1), 3);
        assert_eq!(folding.status(&X), EntityStatus::FoldedInto(&A));
        retract(&mut folding, A, Val::Absorbs(X));
        assert_eq!(folding.status(&X), EntityStatus::Live);
        assert_eq!(folding.members(&X), &[X]);
    }

    #[test]
    fn the_earliest_claim_by_timestamp_wins_not_the_first_in_the_log() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, B, X, 5);
        absorbs(&mut folding, C, X, 3);
        // Same timestamp as C's, later in the log: loses to C.
        absorbs(&mut folding, D, X, 3);

        assert_eq!(folding.status(&X), EntityStatus::FoldedInto(&C));
        assert_eq!(folding.members(&C), &[C, X]);
        assert_eq!(folding.members(&B), &[B]);
        assert_eq!(claims(&folding), vec![(D, X, C), (B, X, C)]);
    }

    #[test]
    fn an_older_edge_arriving_late_takes_over_and_touches_both_heads() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, A, X, 5);
        assert_eq!(folding.head(&X), &A);
        folding.take_touched();

        absorbs(&mut folding, B, X, 1);
        assert_eq!(folding.head(&X), &B);
        assert_eq!(folding.members(&A), &[A]);
        assert_eq!(claims(&folding), vec![(A, X, B)]);
        assert!(folding.take_touched().is_superset(&set(&[A, B, X])));
    }

    #[test]
    fn retracting_the_winning_edge_hands_the_target_to_the_next_claim() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, B, X, 1);
        absorbs(&mut folding, C, X, 2);
        absorbs(&mut folding, D, X, 3);
        folding.take_touched();

        retract(&mut folding, B, Val::Absorbs(X));
        assert_eq!(folding.status(&X), EntityStatus::FoldedInto(&C));
        assert_eq!(claims(&folding), vec![(D, X, C)]);
        assert!(folding.take_touched().is_superset(&set(&[B, C, X])));
        // B's only value was the edge.
        assert_eq!(folding.status(&B), EntityStatus::Retired);
    }

    #[test]
    fn a_claim_on_a_member_is_inert_until_the_holding_edge_goes() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, A, B, 1);
        absorbs(&mut folding, C, B, 2);
        assert_eq!(claims(&folding), vec![(C, B, A)]);

        retract(&mut folding, A, Val::Absorbs(B));
        assert_eq!(folding.status(&B), EntityStatus::FoldedInto(&C));
        assert!(claims(&folding).is_empty());
    }

    #[test]
    fn retracting_an_edge_unfolds_and_leaves_the_head_retired_if_empty() {
        let mut folding = F::new(policy());
        assert_at(&mut folding, B, Val::Name(2), 0);
        absorbs(&mut folding, A, B, 1);
        folding.take_touched();

        retract(&mut folding, A, Val::Absorbs(B));
        assert_eq!(folding.status(&B), EntityStatus::Live);
        assert_eq!(folding.status(&A), EntityStatus::Retired);
        assert_eq!(folding.head(&B), &B);
        assert_eq!(folding.members(&A), &[A]);
        assert_eq!(folding.members(&B), &[B]);
        assert!(folding.take_touched().is_superset(&set(&[A, B])));
    }

    #[test]
    fn statuses_of_plain_entities() {
        let mut folding = F::new(policy());
        assert_at(&mut folding, A, Val::Name(1), 0);
        assert_at(&mut folding, B, Val::Name(1), 0);
        retract(&mut folding, B, Val::Name(1));
        // An absent retract still makes C seen.
        retract(&mut folding, C, Val::Name(1));

        assert_eq!(folding.status(&A), EntityStatus::Live);
        assert_eq!(folding.status(&B), EntityStatus::Retired);
        assert_eq!(folding.status(&C), EntityStatus::Retired);
        assert_eq!(folding.status(&D), EntityStatus::Unknown);
        assert_eq!(folding.members(&B), &[B]);
        assert!(folding.members(&D).is_empty());
        assert_eq!(folding.take_touched(), set(&[A, B, C]));
    }

    #[test]
    fn plain_refs_and_unknown_attributes_never_fold() {
        let mut folding = F::new(policy());
        assert_at(&mut folding, A, Val::Link(B), 1);
        let unknown = Attr::Unknown(UnknownAttribute {
            t: "Absorbs".to_owned(),
            v: json!(B),
        });
        folding.observe_open(&Fact::new(A, unknown, t(2), 0, Operation::Assert));

        assert_eq!(folding.status(&B), EntityStatus::Unknown);
        assert_eq!(folding.members(&A), &[A]);
        // A known absorb edge through `observe_open` does fold.
        folding.observe_open(&Fact::new(
            A,
            Attr::Known(Val::Absorbs(B)),
            t(3),
            0,
            Operation::Assert,
        ));
        assert_eq!(folding.status(&B), EntityStatus::FoldedInto(&A));
    }

    #[test]
    fn the_default_policy_folds_nothing() {
        let mut folding = F::new(FoldPolicy::new());
        absorbs(&mut folding, A, B, 1);
        assert_eq!(folding.status(&B), EntityStatus::Unknown);
        assert_eq!(folding.members(&A), &[A]);
    }

    #[test]
    fn a_checkpoint_serializes_deterministically_with_touched_in_first_seen_order() {
        let build = || {
            let mut folding = F::new(policy());
            for e in (10..60).rev() {
                assert_at(&mut folding, e, Val::Name(1), 0);
            }
            // X has no ledger: it is touched by the fold alone.
            absorbs(&mut folding, A, X, 1);
            folding
        };
        let (one, two) = (build(), build());
        assert_eq!(
            serde_json::to_string(&one).expect("serialize"),
            serde_json::to_string(&two).expect("serialize")
        );
        let expected: Vec<Id> = (10..60).rev().chain([A, X]).collect();
        assert_eq!(one.state.touched, expected);
    }

    /// The bytes of a `FoldingCheckpoint` are those 0.6 wrote.
    #[test]
    fn a_checkpoint_serializes_to_its_golden_bytes() {
        let mut folding = F::new(policy());
        assert_at(&mut folding, A, Val::Name(1), 0);
        absorbs(&mut folding, B, A, 1);
        let json = serde_json::to_string(&folding).expect("serialize");
        let golden = concat!(
            r#"{"entities":["#,
            r#"[1,{"values":[{"t":"Name","v":1}],"live":{"live":[{"value":0,"#,
            r#""first":{"at":"2023-11-14T22:13:20Z","seq":0},"#,
            r#""last":{"at":"2023-11-14T22:13:20Z","seq":0},"source":0}],"next_seq":1}}],"#,
            r#"[2,{"values":[{"t":"Absorbs","v":1}],"live":{"live":[{"value":0,"#,
            r#""first":{"at":"2023-11-14T22:13:21Z","seq":1},"#,
            r#""last":{"at":"2023-11-14T22:13:21Z","seq":1},"source":0}],"next_seq":2}}]],"#,
            r#""clock":2,"touched":[1,2]}"#
        );
        assert_eq!(json, golden);
        assert_eq!(
            serde_json::to_string(&folding.state).expect("serialize"),
            golden
        );
    }

    /// What a `Checkpointed` folding saves is its `FoldingCheckpoint` with
    /// the touched list cleared, byte for byte.
    #[cfg(feature = "index")]
    #[test]
    fn the_untouched_form_is_the_checkpoint_with_touched_cleared() {
        let mut folding = F::new(policy());
        assert_at(&mut folding, A, Val::Name(1), 0);
        absorbs(&mut folding, B, A, 1);
        assert!(!folding.state.touched.is_empty());
        let mut untouched = Vec::new();
        folding
            .serialize_untouched(&mut serde_json::Serializer::new(&mut untouched))
            .expect("serialize");
        let mut cleared = folding.state.clone();
        cleared.touched.clear();
        assert_eq!(
            String::from_utf8(untouched).expect("UTF-8"),
            serde_json::to_string(&cleared).expect("serialize")
        );
    }

    /// A `Folding` serialized by hand (the 0.5 and 0.6 API) keeps the
    /// entities touched and not yet drained: `resume` gives them back, and
    /// they are drained as before.
    #[test]
    fn a_hand_serialized_folding_round_trips_its_touched_set() {
        let mut folding = F::new(policy());
        assert_at(&mut folding, C, Val::Name(1), 0);
        folding.take_touched();
        assert_at(&mut folding, A, Val::Name(1), 0);
        absorbs(&mut folding, B, A, 1);
        let json = serde_json::to_string(&folding).expect("serialize");
        assert!(
            json.ends_with(&format!(r#""touched":[{A},{B}]}}"#)),
            "{json}"
        );

        let checkpoint = serde_json::from_str(&json).expect("deserialize");
        let mut resumed = F::resume(checkpoint, policy());
        assert_eq!(resumed.state.touched, [A, B]);
        assert_eq!(
            serde_json::to_string(&resumed).expect("serialize"),
            json,
            "it serializes back to the same checkpoint"
        );
        assert_eq!(resumed.take_touched(), set(&[A, B]));
        assert!(resumed.state.touched.is_empty());
        assert!(resumed.take_touched().is_empty());
    }

    /// A checkpoint listing touched entities (as one written by a 0.5 or
    /// 0.6 `Folding` does) resumes with them touched.
    #[test]
    fn a_checkpoint_listing_touched_entities_resumes_with_them_touched() {
        let mut folding = F::new(policy());
        assert_at(&mut folding, A, Val::Name(1), 0);
        absorbs(&mut folding, B, A, 1);
        folding.take_touched();
        let mut json: serde_json::Value = serde_json::to_value(&folding).expect("serialize");
        assert_eq!(json["touched"], serde_json::json!([]));
        json["touched"] = serde_json::json!([A, B]);
        let old: FoldingCheckpoint<Id, Val, u8> =
            serde_json::from_value(json).expect("deserialize");
        let mut resumed = F::resume(old, policy());
        assert_eq!(resumed.head(&A), &B);
        assert_eq!(resumed.entities().collect::<Vec<_>>(), [&B]);
        assert_eq!(resumed.state.touched, [A, B]);
        assert_eq!(resumed.take_touched(), set(&[A, B]));
        assert!(resumed.state.touched.is_empty());
    }

    #[test]
    fn a_checkpoint_resumes_to_the_same_state() {
        let mut folding = F::new(policy());
        absorbs(&mut folding, B, X, 5);
        absorbs(&mut folding, C, X, 3);
        assert_at(&mut folding, X, Val::Name(1), 4);

        let json = serde_json::to_string(&folding).expect("serialize");
        let checkpoint: FoldingCheckpoint<Id, Val, u8> =
            serde_json::from_str(&json).expect("deserialize");
        let mut resumed = F::resume(checkpoint, policy());
        assert_eq!(resumed.state, folding.state);
        assert_eq!(resumed.structure, folding.structure);
        assert_eq!(resumed.index, folding.index);

        for f in [&mut folding, &mut resumed] {
            retract(f, C, Val::Absorbs(X));
        }
        assert_eq!(resumed.state, folding.state);
        assert_eq!(resumed.structure, folding.structure);
        assert_eq!(resumed.head(&X), &B);
    }

    mod laws {
        use super::*;
        use proptest::prelude::*;

        /// Entities that carry facts.
        const ENTITIES: Id = 4;
        /// Every entity looked at: entity 4 is only ever an edge target.
        const ALL: Id = ENTITIES + 1;

        #[derive(Debug, Clone)]
        struct Op {
            assert: bool,
            entity: Id,
            value: Attr<Val>,
            at: i64,
            source: u8,
        }

        fn value() -> impl Strategy<Value = Attr<Val>> {
            prop_oneof![
                4 => (0..ALL).prop_map(|x| Attr::Known(Val::Absorbs(x))),
                2 => (0..2u8).prop_map(|n| Attr::Known(Val::Name(n))),
                1 => (0..ALL).prop_map(|x| Attr::Known(Val::Link(x))),
                // A ref from a newer writer that this reader cannot decode
                // (a decodable tag would come back Known through serde).
                1 => (0..ALL).prop_map(|x| Attr::Unknown(UnknownAttribute {
                    t: "Merges".to_owned(),
                    v: json!(x),
                })),
            ]
        }

        fn random_ops() -> impl Strategy<Value = Vec<Op>> {
            prop::collection::vec(
                (
                    prop::bool::weighted(0.6),
                    0..ENTITIES,
                    value(),
                    0..3i64,
                    0..2u8,
                )
                    .prop_map(|(assert, entity, value, at, source)| Op {
                        assert,
                        entity,
                        value,
                        at,
                        source,
                    }),
                0..32,
            )
        }

        fn assert_op(entity: Id, value: Val, at: i64) -> Op {
            Op {
                assert: true,
                entity,
                value: Attr::Known(value),
                at,
                source: 0,
            }
        }

        /// A three-member class `h ⊃ m1 ⊃ m2`, files on both members but
        /// none on the head (the KeepTarget fallback), and a competing
        /// claim `c → m2` taken last: the cases random logs rarely reach.
        /// Over the entities in some order, at random timestamps.
        fn skeleton() -> impl Strategy<Value = Vec<Op>> {
            (
                Just((0..ENTITIES).collect::<Vec<Id>>()).prop_shuffle(),
                [0..2i64, 0..2i64, 0..3i64, 0..3i64],
                0..2u8,
            )
                .prop_map(|(order, [t1, t2, t3, t4], file)| {
                    let [h, m1, m2, c] = [order[0], order[1], order[2], order[3]];
                    vec![
                        assert_op(h, Val::Absorbs(m1), t1),
                        assert_op(m1, Val::Absorbs(m2), t2),
                        assert_op(m1, Val::File(file), t3),
                        assert_op(m2, Val::File(1 - file), t4),
                        // Last in the log, at the latest timestamp.
                        assert_op(c, Val::Absorbs(m2), 2),
                    ]
                })
        }

        /// `noise` after a [`skeleton`].
        fn with_skeleton(noise: impl Strategy<Value = Vec<Op>>) -> impl Strategy<Value = Vec<Op>> {
            (skeleton(), noise).prop_map(|(mut ops, noise)| {
                ops.extend(noise);
                ops
            })
        }

        /// Random logs, and half the time a [`skeleton`] first.
        fn ops() -> impl Strategy<Value = Vec<Op>> {
            prop_oneof![random_ops(), with_skeleton(random_ops())]
        }

        fn fact(op: &Op) -> OpenFact<Id, Val, u8> {
            let operation = if op.assert {
                Operation::Assert
            } else {
                Operation::Retract
            };
            Fact::new(op.entity, op.value.clone(), t(op.at), op.source, operation)
        }

        fn observe_all(folding: &mut F, ops: &[Op]) {
            for op in ops {
                folding.observe_open(&fact(op));
            }
        }

        fn fold(ops: &[Op]) -> F {
            let mut folding = F::new(policy());
            observe_all(&mut folding, ops);
            folding
        }

        /// An owned [`EntityStatus`], to compare snapshots.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Status {
            Live,
            FoldedInto(Id),
            Retired,
            Unknown,
        }

        impl From<EntityStatus<'_, Id>> for Status {
            fn from(status: EntityStatus<'_, Id>) -> Self {
                match status {
                    EntityStatus::Live => Status::Live,
                    EntityStatus::FoldedInto(head) => Status::FoldedInto(*head),
                    EntityStatus::Retired => Status::Retired,
                    EntityStatus::Unknown => Status::Unknown,
                }
            }
        }

        /// What the structure looks like from outside: per entity its
        /// status, head and members, and the claims `(by, target, holder)`.
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct Shape {
            entities: Vec<(Status, Id, Vec<Id>)>,
            claims: Vec<(Id, Id, Id)>,
        }

        fn shape(folding: &F) -> Shape {
            Shape {
                entities: (0..ALL)
                    .map(|e| {
                        (
                            folding.status(&e).into(),
                            *folding.head(&e),
                            folding.members(&e).to_vec(),
                        )
                    })
                    .collect(),
                claims: claims(folding),
            }
        }

        /// The reference model, from log positions rather than replay.
        ///
        /// Liveness by ADR-001: a value on an entity is live iff the last
        /// fact on it is an Assert, and its first stamp is that of the
        /// first assert after its last retract. The live absorb edges are
        /// sorted by `(first.at, log index)` and the procedure is applied
        /// with a naive union-find: parent pointers, no compression, no
        /// relabelling.
        fn model(ops: &[Op]) -> Shape {
            let mut live_values = [0usize; ALL as usize];
            let mut edges: Vec<(i64, usize, Id, Id)> = Vec::new();
            for (i, op) in ops.iter().enumerate() {
                // Visit each (entity, value) once, at its first fact.
                let same = |o: &Op| o.entity == op.entity && o.value == op.value;
                if ops[..i].iter().any(same) {
                    continue;
                }
                let last = ops.iter().rposition(same).expect("op itself");
                if !ops[last].assert {
                    continue;
                }
                live_values[op.entity as usize] += 1;
                let after_retract = ops[..last]
                    .iter()
                    .rposition(|o| same(o) && !o.assert)
                    .map_or(0, |r| r + 1);
                let first = (after_retract..ops.len())
                    .find(|&j| same(&ops[j]) && ops[j].assert)
                    .expect("a live value has an assert");
                if let Attr::Known(Val::Absorbs(x)) = op.value {
                    edges.push((ops[first].at, first, op.entity, x));
                }
            }
            edges.sort();

            let mut parent: HashMap<Id, Id> = HashMap::new();
            let mut classes: HashMap<Id, Vec<Id>> = HashMap::new();
            let find = |parent: &HashMap<Id, Id>, mut e: Id| {
                while let Some(&p) = parent.get(&e) {
                    e = p;
                }
                e
            };
            let mut claims = Vec::new();
            for &(_, _, o, x) in &edges {
                let (h, r) = (find(&parent, o), find(&parent, x));
                if r == h {
                    continue;
                }
                if x != r {
                    claims.push((o, x));
                    continue;
                }
                parent.insert(r, h);
                let absorbed = classes.remove(&r).unwrap_or_else(|| vec![r]);
                classes.entry(h).or_insert_with(|| vec![h]).extend(absorbed);
            }

            let entities = (0..ALL)
                .map(|e| {
                    let head = find(&parent, e);
                    let has_facts = ops.iter().any(|op| op.entity == e);
                    let status = if head != e {
                        Status::FoldedInto(head)
                    } else if live_values[e as usize] > 0 {
                        Status::Live
                    } else if has_facts {
                        Status::Retired
                    } else {
                        Status::Unknown
                    };
                    let members = match (classes.get(&e), status) {
                        (Some(class), _) => class.clone(),
                        (None, Status::Live | Status::Retired) => vec![e],
                        (None, _) => vec![],
                    };
                    (status, head, members)
                })
                .collect();
            let claims = claims
                .into_iter()
                .map(|(by, x)| (by, x, find(&parent, x)))
                .collect();
            Shape { entities, claims }
        }

        /// L11 and the invariants every state satisfies: one status per
        /// entity, consistent with head and members, and every seen entity
        /// in exactly one class.
        fn check_invariants(folding: &F) -> Result<(), TestCaseError> {
            let mut listed: Vec<Id> = Vec::new();
            for e in 0..ALL {
                let head = *folding.head(&e);
                let members = folding.members(&e);
                match folding.status(&e) {
                    EntityStatus::FoldedInto(&h) => {
                        prop_assert_ne!(h, e);
                        prop_assert_eq!(head, h);
                        prop_assert_eq!(folding.status(&h), EntityStatus::Live);
                        prop_assert!(members.is_empty());
                        let class = folding.members(&h);
                        prop_assert_eq!(class.iter().filter(|m| **m == e).count(), 1);
                    }
                    EntityStatus::Live | EntityStatus::Retired => {
                        prop_assert_eq!(head, e);
                        prop_assert_eq!(members.first(), Some(&e));
                        listed.extend(members);
                    }
                    EntityStatus::Unknown => {
                        prop_assert_eq!(head, e);
                        prop_assert!(members.is_empty());
                    }
                }
            }
            // Members are distinct, across every class.
            let distinct: HashSet<Id> = listed.iter().copied().collect();
            prop_assert_eq!(distinct.len(), listed.len(), "members {:?}", listed);
            for e in 0..ALL {
                let seen = folding.status(&e) != EntityStatus::Unknown;
                prop_assert_eq!(seen, distinct.contains(&e));
            }
            Ok(())
        }

        fn same_state(a: &F, b: &F) -> Result<(), TestCaseError> {
            prop_assert_eq!(&a.state, &b.state);
            prop_assert_eq!(&a.index, &b.index);
            prop_assert!(
                a.structure == b.structure,
                "{:?} != {:?}",
                a.structure,
                b.structure
            );
            prop_assert_eq!(shape(a), shape(b));
            Ok(())
        }

        /// The live edge `(first stamp, origin)` of each claimant to
        /// `target`, by ADR-001 over `ops`, sorted.
        fn live_claims(ops: &[Op], target: Id) -> Vec<((i64, usize), Id)> {
            let edge = Attr::Known(Val::Absorbs(target));
            let mut live = Vec::new();
            for claimant in 0..ENTITIES {
                let same = |o: &Op| o.entity == claimant && o.value == edge;
                let Some(last) = ops.iter().rposition(same) else {
                    continue;
                };
                if !ops[last].assert {
                    continue;
                }
                let after_retract = ops[..last]
                    .iter()
                    .rposition(|o| same(o) && !o.assert)
                    .map_or(0, |r| r + 1);
                let first = (after_retract..ops.len())
                    .find(|&j| same(&ops[j]) && ops[j].assert)
                    .expect("a live value has an assert");
                live.push(((ops[first].at, first), claimant));
            }
            live.sort();
            live
        }

        // ---- Views (P4, P5) ----

        const MOOD: &str = "Mood";

        fn view_value() -> impl Strategy<Value = Attr<Val>> {
            prop_oneof![
                3 => (0..ALL).prop_map(|x| Attr::Known(Val::Absorbs(x))),
                3 => (0..3u8).prop_map(|n| Attr::Known(Val::Tag(n))),
                2 => (0..2u8).prop_map(|n| Attr::Known(Val::Name(n))),
                2 => (0..2u8).prop_map(|n| Attr::Known(Val::File(n))),
                2 => (0..2u8).prop_map(|n| Attr::Known(Val::Secret(n))),
                1 => (0..ALL).prop_map(|x| Attr::Known(Val::Link(x))),
                1 => (0..2u8).prop_map(|n| Attr::Unknown(UnknownAttribute {
                    t: MOOD.to_owned(),
                    v: json!(n),
                })),
            ]
        }

        /// Random logs, and half the time a [`skeleton`] first.
        fn view_ops() -> impl Strategy<Value = Vec<Op>> {
            prop_oneof![random_view_ops(), with_skeleton(random_view_ops())]
        }

        fn random_view_ops() -> impl Strategy<Value = Vec<Op>> {
            prop::collection::vec(
                (
                    prop::bool::weighted(0.6),
                    0..ENTITIES,
                    view_value(),
                    0..3i64,
                    0..2u8,
                )
                    .prop_map(|(assert, entity, value, at, source)| Op {
                        assert,
                        entity,
                        value,
                        at,
                        source,
                    }),
                0..32,
            )
        }

        fn fold_view(ops: &[Op]) -> FV {
            let mut folding = FV::new(view_policy());
            for op in ops {
                folding.observe_open(&fact(op));
            }
            folding
        }

        /// Every key the generator can produce.
        fn keys() -> Vec<AttrKey<Kind>> {
            let mut keys: Vec<AttrKey<Kind>> = [
                Kind::Absorbs,
                Kind::Link,
                Kind::Name,
                Kind::Tag,
                Kind::File,
                Kind::Secret,
            ]
            .into_iter()
            .map(AttrKey::Known)
            .collect();
            keys.push(AttrKey::Unknown(MOOD.to_owned()));
            keys
        }

        fn key_of(value: &Attr<Val>) -> AttrKey<Kind> {
            match value {
                Attr::Known(v) => AttrKey::Known(Kind::fold_key(v)),
                Attr::Unknown(u) => AttrKey::Unknown(u.t.clone()),
            }
        }

        /// An origin, owned: `(entity, first, last, source)`.
        type OriginSnap = (Id, Stamp, Stamp, u8);

        /// A folded live value, owned.
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct LiveSnap {
            value: Attr<Val>,
            first: Stamp,
            last: Stamp,
            source: u8,
            origins: Vec<OriginSnap>,
        }

        /// A folded attribute, owned: every value, and the projections.
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct AttrSnap {
            union: Vec<LiveSnap>,
            latest: Option<LiveSnap>,
            earliest: Option<LiveSnap>,
            current: Vec<LiveSnap>,
        }

        impl AttrSnap {
            /// From the values sorted by first, with the projections
            /// computed naively.
            fn from_union(union: Vec<LiveSnap>, projection: Projection) -> Self {
                let latest = union.iter().max_by_key(|l| l.last).cloned();
                let earliest = union.iter().min_by_key(|l| l.first).cloned();
                let current = match projection {
                    Projection::Latest => latest.iter().cloned().collect(),
                    Projection::Earliest => earliest.iter().cloned().collect(),
                    Projection::Union => union.clone(),
                };
                AttrSnap {
                    union,
                    latest,
                    earliest,
                    current,
                }
            }
        }

        /// A view, owned: the attribute of every key, empty ones included.
        type ViewSnap = Option<Vec<(AttrKey<Kind>, AttrSnap)>>;

        fn snap_live(live: &FoldedLive<'_, Id, Val, u8>, seq: &dyn Fn(u64) -> u64) -> LiveSnap {
            let stamp = |s: Stamp| Stamp {
                at: s.at,
                seq: seq(s.seq),
            };
            LiveSnap {
                value: live.value.clone(),
                first: stamp(live.first),
                last: stamp(live.last),
                source: *live.source,
                origins: live
                    .origins
                    .iter()
                    .map(|o| (*o.entity, stamp(o.first), stamp(o.last), *o.source))
                    .collect(),
            }
        }

        fn snap_attr(
            attr: &FoldedAttr<'_, Id, Val, u8, Kind>,
            seq: &dyn Fn(u64) -> u64,
        ) -> AttrSnap {
            let snap = |l: &FoldedLive<'_, Id, Val, u8>| snap_live(l, seq);
            AttrSnap {
                union: attr.union().iter().map(snap).collect(),
                latest: attr.latest().map(snap),
                earliest: attr.earliest().map(snap),
                current: attr.current().iter().map(snap).collect(),
            }
        }

        /// The view of `entity`, with every stamp's `seq` mapped by `seq`.
        fn snap_view_with(folding: &FV, entity: Id, seq: &dyn Fn(u64) -> u64) -> ViewSnap {
            let view = folding.view(&entity)?;
            Some(
                keys()
                    .into_iter()
                    .map(|key| {
                        let attr = view.attr(&key);
                        (key, snap_attr(&attr, seq))
                    })
                    .collect(),
            )
        }

        fn snap_view(folding: &FV, entity: Id) -> ViewSnap {
            snap_view_with(folding, entity, &|s| s)
        }

        fn snap_all(folding: &FV) -> Vec<ViewSnap> {
            (0..ALL).map(|e| snap_view(folding, e)).collect()
        }

        /// A live entry on one entity: `(entity, value, first, last, source)`.
        type Entry = (Id, Attr<Val>, Stamp, Stamp, u8);

        /// The live entries of every entity by ADR-001, from log positions.
        /// Every fact takes the next tick, so the fact at log index `i` has
        /// `seq == i`. `first` is the first assert after the last retract,
        /// `last` and `source` the assert with the greatest stamp.
        fn model_live(ops: &[Op]) -> Vec<Entry> {
            let stamp = |i: usize| Stamp {
                at: t(ops[i].at),
                seq: i as u64,
            };
            let mut live = Vec::new();
            for (i, op) in ops.iter().enumerate() {
                let same = |o: &Op| o.entity == op.entity && o.value == op.value;
                if ops[..i].iter().any(same) {
                    continue;
                }
                let after_retract = ops
                    .iter()
                    .rposition(|o| same(o) && !o.assert)
                    .map_or(0, |r| r + 1);
                let asserts: Vec<usize> = (after_retract..ops.len())
                    .filter(|&j| same(&ops[j]) && ops[j].assert)
                    .collect();
                let Some(&first) = asserts.first() else {
                    continue;
                };
                let last = *asserts
                    .iter()
                    .max_by_key(|&&j| stamp(j))
                    .expect("non-empty");
                live.push((
                    op.entity,
                    op.value.clone(),
                    stamp(first),
                    stamp(last),
                    ops[last].source,
                ));
            }
            live
        }

        /// The reference model of every entity's view: the classes from the
        /// structure model; per live head and key, the members' live
        /// entries filtered by lineage (with the KeepTarget fallback),
        /// grouped by value, `first` the least, `last` and `source` from
        /// the greatest, then projected.
        fn model_views(ops: &[Op]) -> Vec<ViewSnap> {
            let shape = model(ops);
            let live = model_live(ops);
            (0..ALL)
                .map(|head| {
                    let (status, _, members) = &shape.entities[head as usize];
                    if *status != Status::Live {
                        return None;
                    }
                    let class: Vec<&Entry> = live
                        .iter()
                        .filter(|entry| members.contains(&entry.0))
                        .collect();
                    Some(
                        keys()
                            .into_iter()
                            .map(|key| {
                                let rule = rules(&key);
                                let of_key: Vec<&Entry> = class
                                    .iter()
                                    .copied()
                                    .filter(|e| key_of(&e.1) == key)
                                    .collect();
                                let own: Vec<&Entry> =
                                    of_key.iter().copied().filter(|e| e.0 == head).collect();
                                let allowed = match rule.lineage {
                                    Lineage::Merge => of_key,
                                    Lineage::Drop => own,
                                    Lineage::KeepTarget if own.is_empty() => of_key,
                                    Lineage::KeepTarget => own,
                                };
                                let union = model_group(&allowed);
                                (key, AttrSnap::from_union(union, rule.projection))
                            })
                            .collect(),
                    )
                })
                .collect()
        }

        fn model_group(entries: &[&Entry]) -> Vec<LiveSnap> {
            let mut values: Vec<&Attr<Val>> = Vec::new();
            for entry in entries {
                if !values.contains(&&entry.1) {
                    values.push(&entry.1);
                }
            }
            let mut union: Vec<LiveSnap> = values
                .into_iter()
                .map(|value| {
                    let mut origins: Vec<OriginSnap> = entries
                        .iter()
                        .filter(|e| &e.1 == value)
                        .map(|e| (e.0, e.2, e.3, e.4))
                        .collect();
                    origins.sort_by_key(|o| o.1);
                    live_from_origins(value.clone(), origins).expect("at least one origin")
                })
                .collect();
            union.sort_by_key(|l| l.first);
            union
        }

        /// A folded value from its origins: `first` the least, `last` and
        /// `source` from the greatest. `None` without origins.
        fn live_from_origins(value: Attr<Val>, origins: Vec<OriginSnap>) -> Option<LiveSnap> {
            let first = origins.iter().map(|o| o.1).min()?;
            let latest = origins.iter().max_by_key(|o| o.2)?;
            Some(LiveSnap {
                value,
                first,
                last: latest.2,
                source: latest.3,
                origins,
            })
        }

        /// L11 and L7 for views: a view exactly for live heads, headed by
        /// the entity, non-empty attributes listed once, origins distinct
        /// and members of the class.
        fn check_view_invariants(folding: &FV) -> Result<(), TestCaseError> {
            for e in 0..ALL {
                let live = folding.status(&e) == EntityStatus::Live;
                let view = folding.view(&e);
                prop_assert_eq!(view.is_some(), live, "view of {}", e);
                let Some(view) = view else { continue };
                prop_assert_eq!(*view.head(), e);
                let attrs = view.attrs();
                let listed: Vec<&AttrKey<Kind>> = attrs.iter().map(|a| a.key()).collect();
                let expected: Vec<AttrKey<Kind>> = keys()
                    .into_iter()
                    .filter(|k| !view.attr(k).union().is_empty())
                    .collect();
                prop_assert_eq!(listed.len(), expected.len());
                prop_assert!(expected.iter().all(|k| listed.contains(&k)));
                for attr in &attrs {
                    for live in attr.union() {
                        let origins: Vec<Id> = live.origins.iter().map(|o| *o.entity).collect();
                        let distinct: HashSet<Id> = origins.iter().copied().collect();
                        prop_assert_eq!(distinct.len(), origins.len());
                        prop_assert!(origins.iter().all(|o| folding.members(&e).contains(o)));
                    }
                }
                // Listed by their least first stamp.
                let firsts: Vec<Stamp> = attrs.iter().map(|a| a.union()[0].first).collect();
                prop_assert!(firsts.windows(2).all(|w| w[0] < w[1]), "{:?}", firsts);
            }
            Ok(())
        }

        /// `(head, key, value, origin entities)`.
        type Candidate = (Id, AttrKey<Kind>, Attr<Val>, Vec<Id>);

        /// A value, its key and its origins, in some live head's view, that
        /// L6 and P5 apply to: lineage Merge or Drop (under KeepTarget a
        /// retract can bring in the fallback), and not an absorb edge (a
        /// retract would change the classes).
        fn candidates(folding: &FV) -> Vec<Candidate> {
            let mut found = Vec::new();
            for e in 0..ALL {
                let Some(view) = folding.view(&e) else {
                    continue;
                };
                for key in keys() {
                    if key == AttrKey::Known(Kind::Absorbs)
                        || rules(&key).lineage == Lineage::KeepTarget
                    {
                        continue;
                    }
                    for live in view.attr(&key).union() {
                        let origins = live.origins.iter().map(|o| *o.entity).collect();
                        found.push((e, key.clone(), live.value.clone(), origins));
                    }
                }
            }
            found
        }

        /// `before` with `value` of `key` in `head`'s view losing the
        /// origins `gone`, and the projections recomputed.
        fn without(
            before: &ViewSnap,
            key: &AttrKey<Kind>,
            value: &Attr<Val>,
            gone: &[Id],
        ) -> ViewSnap {
            let attrs = before.as_ref().expect("a live head");
            Some(
                attrs
                    .iter()
                    .map(|(k, attr)| {
                        if k != key {
                            return (k.clone(), attr.clone());
                        }
                        let mut union: Vec<LiveSnap> = attr
                            .union
                            .iter()
                            .filter_map(|live| {
                                if &live.value != value {
                                    return Some(live.clone());
                                }
                                let origins = live
                                    .origins
                                    .iter()
                                    .filter(|o| !gone.contains(&o.0))
                                    .cloned()
                                    .collect();
                                live_from_origins(live.value.clone(), origins)
                            })
                            .collect();
                        // Losing an origin can move the value's `first`.
                        union.sort_by_key(|l| l.first);
                        (k.clone(), AttrSnap::from_union(union, rules(k).projection))
                    })
                    .collect(),
            )
        }

        /// `expected`, or no view if the head `retired`: a singleton whose
        /// last value went. Then `expected` must have no values left.
        fn unless_retired(retired: bool, expected: ViewSnap) -> Result<ViewSnap, TestCaseError> {
            if !retired {
                return Ok(expected);
            }
            let attrs = expected.expect("a live head before");
            prop_assert!(
                attrs.iter().all(|(_, a)| a.union.is_empty()),
                "retired with values: {:?}",
                attrs
            );
            Ok(None)
        }

        /// The view generator reaches, often, a class of three or more
        /// whose head reads its files from the lineage (the KeepTarget
        /// fallback) while a claim competes. Deterministic: a fixed seed.
        #[test]
        fn the_view_generator_often_reaches_fallback_classes_with_a_claim() {
            use proptest::strategy::ValueTree;
            use proptest::test_runner::TestRunner;

            let mut runner = TestRunner::deterministic();
            let strategy = view_ops();
            let n = 200;
            let reached = (0..n)
                .filter(|_| {
                    let ops = strategy.new_tree(&mut runner).expect("a log").current();
                    let folding = fold_view(&ops);
                    let fallback = (0..ALL).any(|h| {
                        folding.members(&h).len() >= 3
                            && folding.view(&h).is_some_and(|view| {
                                let files = view.attr(&AttrKey::Known(Kind::File));
                                !files.is_empty()
                                    && files
                                        .union()
                                        .iter()
                                        .all(|l| l.origins.iter().all(|o| *o.entity != h))
                            })
                    });
                    fallback && folding.claims().next().is_some()
                })
                .count();
            assert!(reached >= n / 10, "reached {reached} of {n}");
        }

        /// `entities()` lists exactly the entities with a view, in the order
        /// the log first names them; `entities_with(key)` those of them
        /// with a value under `key`, for every key (every lineage).
        fn check_listings(folding: &FV, ops: &[Op]) -> Result<(), TestCaseError> {
            let mut first_seen: Vec<Id> = Vec::new();
            for op in ops {
                if !first_seen.contains(&op.entity) {
                    first_seen.push(op.entity);
                }
            }
            let expected: Vec<Id> = first_seen
                .into_iter()
                .filter(|e| folding.view(e).is_some())
                .collect();
            let listed: Vec<Id> = folding.entities().copied().collect();
            prop_assert_eq!(&listed, &expected);
            for key in keys() {
                let with: Vec<Id> = expected
                    .iter()
                    .copied()
                    .filter(|e| {
                        let view = folding.view(e).expect("a listed entity has a view");
                        !view.attr(&key).union().is_empty()
                    })
                    .collect();
                let listed: Vec<Id> = folding.entities_with(&key).copied().collect();
                prop_assert_eq!(listed, with, "key {:?}", key);
            }
            Ok(())
        }

        fn retract_op(entity: Id, value: Attr<Val>) -> Op {
            Op {
                assert: false,
                entity,
                value,
                at: 0,
                source: 1,
            }
        }

        proptest! {
            /// L1 (views): every entity's view, every key with its values,
            /// origins and projections, agrees with the reference model;
            /// and the view invariants hold. `entities` and `entities_with`
            /// list what the views say.
            #[test]
            fn l1_views_agree_with_the_model(ops in view_ops()) {
                let folding = fold_view(&ops);
                prop_assert_eq!(snap_all(&folding), model_views(&ops));
                check_view_invariants(&folding)?;
                check_listings(&folding, &ops)?;
            }

            /// L4: folding then un-folding restores every view: asserting
            /// an edge, more facts, then retracting the edge reads like the
            /// facts alone (up to `seq`). Facts on the target made while it
            /// was folded go back to it.
            #[test]
            fn l4_unfolding_restores_the_views(
                ops in view_ops(),
                more in view_ops(),
                a in 0..ENTITIES,
                b in 0..ALL,
                at in 0..3i64,
            ) {
                let edge = Attr::Known(Val::Absorbs(b));
                // The edge must not be live already.
                let mut ops = ops;
                if model_live(&ops).iter().any(|e| e.0 == a && e.1 == edge) {
                    ops.push(retract_op(a, edge.clone()));
                }
                let more: Vec<Op> =
                    more.into_iter().filter(|o| !(o.entity == a && o.value == edge)).collect();
                let n = ops.len() as u64;

                let mut base = ops.clone();
                base.extend(more.iter().cloned());
                let mut with = ops.clone();
                with.push(Op { assert: true, entity: a, value: edge.clone(), at, source: 0 });
                with.extend(more.iter().cloned());
                with.push(retract_op(a, edge.clone()));

                let (base, with) = (fold_view(&base), fold_view(&with));
                for e in 0..ALL {
                    let unshift = |s: u64| if s > n { s - 1 } else { s };
                    prop_assert_eq!(
                        snap_view_with(&with, e, &unshift),
                        snap_view(&base, e),
                        "entity {}", e
                    );
                }
            }

            /// L5: moving an edge's line (same timestamp, same order among
            /// edge facts) leaves every view unchanged, up to `seq`.
            #[test]
            fn l5_moving_an_edge_line_leaves_the_views(
                ops in view_ops(),
                which in any::<prop::sample::Index>(),
                to in any::<prop::sample::Index>(),
            ) {
                let is_edge = |o: &Op| matches!(o.value, Attr::Known(Val::Absorbs(_)));
                let edges: Vec<usize> = (0..ops.len()).filter(|&i| is_edge(&ops[i])).collect();
                if edges.is_empty() {
                    return Ok(());
                }
                let k = which.index(edges.len());
                let i = edges[k];
                // Insertion points in the log without line `i`, between the
                // neighbouring edge facts.
                let lo = if k == 0 { 0 } else { edges[k - 1] + 1 };
                let hi = if k + 1 == edges.len() { ops.len() - 1 } else { edges[k + 1] - 1 };
                let j = lo + to.index(hi - lo + 1);

                let mut moved: Vec<(usize, Op)> = ops.iter().cloned().enumerate().collect();
                let line = moved.remove(i);
                moved.insert(j, line);
                let perm: Vec<u64> = moved.iter().map(|(old, _)| *old as u64).collect();
                let moved: Vec<Op> = moved.into_iter().map(|(_, op)| op).collect();

                let (original, moved) = (fold_view(&ops), fold_view(&moved));
                for e in 0..ALL {
                    let back = |s: u64| perm[s as usize];
                    prop_assert_eq!(
                        snap_view_with(&moved, e, &back),
                        snap_view(&original, e),
                        "entity {}", e
                    );
                }
            }

            /// L6: retracting a value on one origin removes only that
            /// origin's contribution: the value stays iff another origin
            /// holds it, and nothing else changes.
            #[test]
            fn l6_a_retract_removes_only_its_origins_contribution(
                ops in view_ops(),
                which in any::<prop::sample::Index>(),
                origin in any::<prop::sample::Index>(),
            ) {
                let folding = fold_view(&ops);
                let found = candidates(&folding);
                if found.is_empty() {
                    return Ok(());
                }
                let (head, key, value, origins) = &found[which.index(found.len())];
                let o = origins[origin.index(origins.len())];
                let before = snap_all(&folding);

                let mut ops = ops.clone();
                ops.push(retract_op(o, value.clone()));
                let after = snap_all(&fold_view(&ops));
                for e in 0..ALL {
                    let expected = if e == *head {
                        let expected = without(&before[e as usize], key, value, &[o]);
                        unless_retired(after[e as usize].is_none(), expected)?
                    } else {
                        before[e as usize].clone()
                    };
                    prop_assert_eq!(&after[e as usize], &expected, "entity {}", e);
                }
            }

            /// P5 (L6 via the helper): applying `retract_folded`'s output
            /// removes the value from the view, and nothing else changes.
            #[test]
            fn p5_retract_folded_removes_the_value(
                ops in view_ops(),
                which in any::<prop::sample::Index>(),
            ) {
                let mut folding = fold_view(&ops);
                let found = candidates(&folding);
                if found.is_empty() {
                    return Ok(());
                }
                let (head, key, value, origins) = found[which.index(found.len())].clone();
                let before = snap_all(&folding);
                let facts = {
                    let view = folding.view(&head).expect("a live head");
                    let attr = view.attr(&key);
                    let live = attr.union().iter().find(|l| l.value == &value).expect("listed");
                    retract_folded(live, t(7), 3)
                };
                prop_assert_eq!(facts.len(), origins.len());
                for fact in &facts {
                    prop_assert_eq!(fact.operation(), Operation::Retract);
                    prop_assert_eq!(fact.value(), &value);
                    folding.observe_open(fact);
                }
                let after = snap_all(&folding);
                for e in 0..ALL {
                    let expected = if e == head {
                        let expected = without(&before[e as usize], &key, &value, &origins);
                        unless_retired(after[e as usize].is_none(), expected)?
                    } else {
                        before[e as usize].clone()
                    };
                    prop_assert_eq!(&after[e as usize], &expected, "entity {}", e);
                }
            }

            /// L10 (views): an entity not in `take_touched` kept its view,
            /// after every single fact.
            #[test]
            fn l10_touched_over_approximates_view_changes(ops in view_ops()) {
                let mut folding = FV::new(view_policy());
                for op in &ops {
                    let before = snap_all(&folding);
                    folding.observe_open(&fact(op));
                    let touched = folding.take_touched();
                    let after = snap_all(&folding);
                    for e in (0..ALL).filter(|e| !touched.contains(e)) {
                        prop_assert_eq!(&before[e as usize], &after[e as usize], "untouched {} changed", e);
                    }
                }
            }
        }

        proptest! {
            /// L1 (structure): status, head, members and claims agree with
            /// the reference model; and the invariants of L11 hold.
            #[test]
            fn l1_structure_agrees_with_the_model(ops in ops()) {
                let folding = fold(&ops);
                prop_assert_eq!(shape(&folding), model(&ops));
                check_invariants(&folding)?;
            }

            /// L2: folding a prefix, checkpointing through serde, resuming
            /// and folding the rest gives exactly the whole fold's state.
            #[test]
            fn l2_split_point_through_serde_is_exact(ops in ops()) {
                let whole = fold(&ops);
                for k in 0..=ops.len() {
                    let prefix = fold(&ops[..k]);
                    let json = serde_json::to_string(&prefix).expect("serialize");
                    let checkpoint = serde_json::from_str(&json).expect("deserialize");
                    let mut resumed = F::resume(checkpoint, policy());
                    same_state(&resumed, &prefix)?;
                    observe_all(&mut resumed, &ops[k..]);
                    same_state(&resumed, &whole)?;
                }
            }

            /// L7: an edge between two entities already in one class
            /// (self, reverse or duplicate), taken last, changes nothing
            /// but the edge value; members stay distinct.
            #[test]
            fn l7_an_edge_within_a_class_changes_nothing(
                ops in ops(),
                a in 0..ALL,
                b in 0..ALL,
                at in 0..3i64,
            ) {
                let mut folding = fold(&ops);
                let b = if folding.head(&a) == folding.head(&b) { b } else { a };
                // A self edge is inert at any timestamp; another edge must
                // sort after every edge so far.
                let at = if a == b { at } else { 5 };
                let before = shape(&folding);
                folding.take_touched();
                folding.observe(&Fact::new(a, Val::Absorbs(b), t(at), 0, Operation::Assert));

                let after = shape(&folding);
                prop_assert_eq!(&after.claims, &before.claims);
                for e in 0..ALL {
                    let (old, new) = (&before.entities[e as usize], &after.entities[e as usize]);
                    prop_assert_eq!(old.1, new.1, "head of {}", e);
                    // The origin gains a live value: Retired or Unknown
                    // becomes Live, with itself as its class.
                    let expected = match old.0 {
                        Status::Retired | Status::Unknown if e == a => {
                            (Status::Live, vec![e])
                        }
                        status => (status, old.2.clone()),
                    };
                    prop_assert_eq!((new.0, new.2.clone()), expected, "entity {}", e);
                }
                let id = folding.index[&a];
                prop_assert!(folding.state.entities[id].1.get(&Attr::Known(Val::Absorbs(b))).is_some());
                check_invariants(&folding)?;
            }

            /// L8: of the live claims on one target, the earliest by first
            /// stamp (timestamp, then log order) wins, the others are inert
            /// claims in order, and retracting the winner hands the target
            /// to the next.
            #[test]
            fn l8_the_earliest_live_claim_wins_and_hands_over(
                raw in prop::collection::vec(
                    (prop::bool::weighted(0.6), 0..ENTITIES, prop::bool::weighted(0.7), 0..3i64),
                    0..24,
                ),
            ) {
                // Claimants 0..4 claim X, which never claims back; plus noise.
                let mut ops: Vec<Op> = raw
                    .into_iter()
                    .map(|(assert, entity, edge, at)| Op {
                        assert,
                        entity,
                        value: Attr::Known(if edge { Val::Absorbs(X) } else { Val::Name(0) }),
                        at,
                        source: 0,
                    })
                    .collect();
                let mut folding = fold(&ops);
                loop {
                    let live = live_claims(&ops, X);
                    let Some(&(_, winner)) = live.first() else {
                        prop_assert_eq!(folding.status(&X), EntityStatus::Unknown);
                        prop_assert!(claims(&folding).is_empty());
                        break;
                    };
                    prop_assert_eq!(folding.status(&X), EntityStatus::FoldedInto(&winner));
                    prop_assert_eq!(folding.members(&winner), &[winner, X]);
                    let losers: Vec<(Id, Id, Id)> =
                        live[1..].iter().map(|&(_, by)| (by, X, winner)).collect();
                    prop_assert_eq!(claims(&folding), losers);

                    // Retract the winner's edge.
                    let op = Op {
                        assert: false,
                        entity: winner,
                        value: Attr::Known(Val::Absorbs(X)),
                        at: 0,
                        source: 1,
                    };
                    folding.observe_open(&fact(&op));
                    ops.push(op);
                }
            }

            /// L8 with claimants that are themselves folded or chained: the
            /// earliest live claim on X wins, X joins the winner's class
            /// (under its head), the other live claims on X are listed in
            /// order unless their claimant is in that class, and
            /// retracting the winner hands X over. The model agrees at
            /// every step.
            #[test]
            fn l8_claims_by_folded_and_chained_claimants_hand_over(
                chain in prop::option::of((
                    Just((0..ENTITIES).collect::<Vec<Id>>()).prop_shuffle(),
                    [0..3i64, 0..3i64, 0..3i64, 0..3i64],
                )),
                raw in prop::collection::vec(
                    (
                        prop::bool::weighted(0.6),
                        0..ENTITIES,
                        prop_oneof![3 => Just(0u8), 2 => Just(1u8), 1 => Just(2u8)],
                        0..ENTITIES,
                        0..3i64,
                    ),
                    0..24,
                ),
            ) {
                // A chain a ⊃ b ⊃ c claiming X, and d claiming X too.
                let mut ops: Vec<Op> = chain
                    .map(|(order, [t1, t2, t3, t4])| {
                        let [a, b, c, d] = [order[0], order[1], order[2], order[3]];
                        vec![
                            assert_op(a, Val::Absorbs(b), t1),
                            assert_op(b, Val::Absorbs(c), t2),
                            assert_op(c, Val::Absorbs(X), t3),
                            assert_op(d, Val::Absorbs(X), t4),
                        ]
                    })
                    .unwrap_or_default();
                ops.extend(raw.into_iter().map(|(assert, entity, kind, other, at)| Op {
                    assert,
                    entity,
                    value: Attr::Known(match kind {
                        0 => Val::Absorbs(X),
                        1 => Val::Absorbs(other),
                        _ => Val::Name(0),
                    }),
                    at,
                    source: 0,
                }));
                let mut folding = fold(&ops);
                loop {
                    prop_assert_eq!(shape(&folding), model(&ops));
                    check_invariants(&folding)?;
                    let live = live_claims(&ops, X);
                    let on_x: Vec<(Id, Id)> = folding
                        .claims()
                        .filter(|c| *c.target == X)
                        .map(|c| (*c.by, *c.holder))
                        .collect();
                    let Some(&(_, winner)) = live.first() else {
                        prop_assert_eq!(folding.status(&X), EntityStatus::Unknown);
                        prop_assert!(on_x.is_empty());
                        break;
                    };
                    let head = *folding.head(&winner);
                    prop_assert_eq!(folding.status(&X), EntityStatus::FoldedInto(&head));
                    prop_assert!(folding.members(&head).contains(&X));

                    let losers: Vec<Id> = live[1..].iter().map(|&(_, by)| by).collect();
                    let listed: Vec<Id> = on_x.iter().map(|&(by, _)| by).collect();
                    prop_assert!(on_x.iter().all(|&(_, holder)| holder == head));
                    let in_order: Vec<Id> =
                        losers.iter().copied().filter(|by| listed.contains(by)).collect();
                    prop_assert_eq!(&listed, &in_order, "listed claims are losers, in order");
                    for by in &losers {
                        prop_assert!(
                            listed.contains(by) || *folding.head(by) == head,
                            "loser {} unlisted outside the class", by
                        );
                    }

                    // Retract the winner's edge.
                    let op = Op {
                        assert: false,
                        entity: winner,
                        value: Attr::Known(Val::Absorbs(X)),
                        at: 0,
                        source: 1,
                    };
                    folding.observe_open(&fact(&op));
                    ops.push(op);
                }
            }

            /// Reordering the log leaves status, head, members and claims
            /// unchanged as long as it keeps: the order of the non-edge
            /// facts of each entity; the order of the facts of each edge
            /// (entity and value), which decides its liveness and first
            /// assert; and the order among edge facts with equal
            /// timestamps, which breaks ties between stamps.
            #[test]
            fn a_reordering_keeping_edge_order_by_stamp_leaves_the_structure(
                ops in ops(),
                priority in prop::collection::vec(any::<u32>(), 48),
            ) {
                let is_edge = |o: &Op| matches!(o.value, Attr::Known(Val::Absorbs(_)));
                // Whether line `i` must stay before line `j > i`.
                let keeps = |i: usize, j: usize| {
                    let (a, b) = (&ops[i], &ops[j]);
                    match (is_edge(a), is_edge(b)) {
                        (false, false) => a.entity == b.entity,
                        (true, true) => {
                            (a.entity == b.entity && a.value == b.value) || a.at == b.at
                        }
                        _ => false,
                    }
                };
                let n = ops.len();
                let mut placed = vec![false; n];
                let mut reordered = Vec::with_capacity(n);
                while reordered.len() < n {
                    let next = (0..n)
                        .filter(|&j| !placed[j] && (0..j).all(|i| placed[i] || !keeps(i, j)))
                        .min_by_key(|&j| (priority[j % priority.len()], j))
                        .expect("the earliest unplaced line is free");
                    placed[next] = true;
                    reordered.push(ops[next].clone());
                }
                prop_assert_eq!(shape(&fold(&reordered)), shape(&fold(&ops)));
            }

            /// L10: an entity not in `take_touched` kept its status and its
            /// head, after every single fact.
            #[test]
            fn l10_touched_over_approximates_status_and_head_changes(ops in ops()) {
                let mut folding = F::new(policy());
                for op in &ops {
                    let before = shape(&folding);
                    folding.observe_open(&fact(op));
                    let touched = folding.take_touched();
                    prop_assert!(touched.contains(&op.entity));
                    let after = shape(&folding);
                    for e in (0..ALL).filter(|e| !touched.contains(e)) {
                        let (old, new) = (&before.entities[e as usize], &after.entities[e as usize]);
                        prop_assert_eq!(old, new, "untouched {} changed", e);
                    }
                }
            }
        }
    }
}
