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
//! # Checkpoints
//!
//! A `Folding` serializes as a [`FoldingCheckpoint`]: the per-entity
//! ledgers, the fold-local clock and the touched set. The policy holds
//! closures and is not serialized, so resume with [`Folding::resume`] and
//! the same policy. The heads, members and claims are derived again, and
//! folding a prefix, checkpointing and folding the rest gives exactly the
//! state of folding the whole log.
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

type AttrPredicate<A> = Box<dyn Fn(A) -> bool + Send + Sync>;

/// How a [`Folding`] reads absorb edges; see the
/// [module docs](crate::fold).
///
/// `A` is the value type's [`RefSchema::Attr`]. The default absorbs
/// nothing, so nothing folds. Built with chained calls, so options can be
/// added without breaking callers.
pub struct FoldPolicy<A> {
    absorbs: Option<AttrPredicate<A>>,
}

impl<A> Default for FoldPolicy<A> {
    fn default() -> Self {
        Self { absorbs: None }
    }
}

impl<A> fmt::Debug for FoldPolicy<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FoldPolicy")
            .field("absorbs", &self.absorbs.is_some())
            .finish_non_exhaustive()
    }
}

impl<A> FoldPolicy<A> {
    /// The default policy: nothing absorbs.
    pub fn new() -> Self {
        Self::default()
    }

    /// Which ref attributes are absorb edges: a live ref `T → X` with such
    /// an attribute folds `X` into `T`. The attribute should be a plain ref
    /// ([`RefKind::Ref`](crate::RefKind::Ref)), not a component.
    pub fn absorbs(mut self, absorbs: impl Fn(A) -> bool + Send + Sync + 'static) -> Self {
        self.absorbs = Some(Box::new(absorbs));
        self
    }

    fn is_absorb(&self, attr: A) -> bool {
        self.absorbs.as_ref().is_some_and(|absorbs| absorbs(attr))
    }
}

/// What an entity is, as seen by a [`Folding`]; see [`Folding::status`].
///
/// Every entity has exactly one status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "E: Serialize, V: Serialize, S: Serialize",
    deserialize = "E: Deserialize<'de> + Eq + Hash, V: DeserializeOwned, S: Deserialize<'de>"
))]
pub struct FoldingCheckpoint<E, V, S> {
    /// Every seen entity with its ledger, in first-seen order.
    entities: Vec<(E, Ledger<V, S>)>,
    /// The `seq` of the next fact.
    clock: u64,
    /// Entities touched since the last [`Folding::take_touched`].
    touched: HashSet<E>,
}

impl<E, V, S> Default for FoldingCheckpoint<E, V, S> {
    fn default() -> Self {
        Self {
            entities: Vec::new(),
            clock: 0,
            touched: HashSet::new(),
        }
    }
}

impl<E: Eq + Hash, V: Eq, S: Eq> PartialEq for FoldingCheckpoint<E, V, S> {
    fn eq(&self, other: &Self) -> bool {
        self.entities == other.entities
            && self.clock == other.clock
            && self.touched == other.touched
    }
}

impl<E: Eq + Hash, V: Eq, S: Eq> Eq for FoldingCheckpoint<E, V, S> {}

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
}

impl<E> Default for Structure<E> {
    fn default() -> Self {
        Self {
            edges: BTreeMap::new(),
            incident: HashMap::new(),
            head: HashMap::new(),
            members: HashMap::new(),
            claims: BTreeMap::new(),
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

    /// One step of the procedure, for the live edge `stamp`.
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
        let absorbed = self.members.remove(&r).unwrap_or_else(|| vec![r]);
        for member in &absorbed {
            self.head.insert(member.clone(), h.clone());
        }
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
        }
        self.claims.retain(|_, (by, _)| !set.contains(by));
        for stamp in self.edges_of(nodes) {
            self.step(stamp);
        }
    }

    /// Add the live edge `stamp`, recording in `touched` every entity whose
    /// head changed, with its old and new heads.
    fn connect(&mut self, stamp: Stamp, origin: E, target: E, touched: &mut HashSet<E>) {
        let nodes = self.component([&origin, &target]);
        // The fast path: the edge sorts after every live edge it connects
        // to, so the procedure would take it last.
        let last = self.edges_of(&nodes).last().is_none_or(|max| *max < stamp);
        let before = self.heads_of(&nodes);
        self.insert_edge(stamp, origin, target);
        if last {
            self.step(stamp);
        } else {
            self.rebuild(&nodes);
        }
        self.diff(before, touched);
    }

    /// Remove the live edge `stamp`, like [`connect`](Self::connect).
    fn disconnect(&mut self, stamp: Stamp, touched: &mut HashSet<E>) {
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

    fn diff(&self, before: Vec<(E, E)>, touched: &mut HashSet<E>) {
        for (node, old) in before {
            let new = self.find(&node);
            if *new != old {
                touched.insert(new.clone());
                touched.insert(old);
                touched.insert(node);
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
    }
}

/// Entity folding over a fact stream: per-entity ledgers, and the classes
/// of folded entities they derive. See the [module docs](crate::fold).
///
/// Feed it every fact in log order with [`observe`](Self::observe) or
/// [`observe_open`](Self::observe_open). Read the structure with
/// [`status`](Self::status), [`head`](Self::head),
/// [`members`](Self::members) and [`claims`](Self::claims).
///
/// # Memory
///
/// It keeps a ledger per seen entity: every distinct value, and the live
/// ones with their stamps and sources, like a prune's first pass.
///
/// # Bounds
///
/// The methods need `E: Eq + Hash + Clone`, `V: RefSchema<E> + Eq + Clone`
/// and `S: Clone`. Values are compared with `==` only.
pub struct Folding<E, V: RefSchema<E>, S> {
    policy: FoldPolicy<V::Attr>,
    state: FoldingCheckpoint<E, V, S>,
    /// Entity -> index into `state.entities`.
    index: HashMap<E, usize>,
    structure: Structure<E>,
}

impl<E, V: RefSchema<E>, S> fmt::Debug for Folding<E, V, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Folding")
            .field("policy", &self.policy)
            .field("entities", &self.state.entities.len())
            .field("edges", &self.structure.edges.len())
            .finish_non_exhaustive()
    }
}

impl<E, V, S> Serialize for Folding<E, V, S>
where
    E: Serialize,
    V: RefSchema<E> + Serialize,
    S: Serialize,
{
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        self.state.serialize(serializer)
    }
}

impl<E, V, S> Folding<E, V, S>
where
    E: Eq + Hash + Clone,
    V: RefSchema<E> + Eq + Clone,
    S: Clone,
{
    /// A folding that has observed nothing, reading absorb edges under
    /// `policy`.
    pub fn new(policy: FoldPolicy<V::Attr>) -> Self {
        Self {
            policy,
            state: FoldingCheckpoint::default(),
            index: HashMap::new(),
            structure: Structure::default(),
        }
    }

    /// Resume from a checkpoint, as serialized from a `Folding`, under
    /// `policy`. Use the policy the checkpointed folding had: the heads,
    /// members and claims are derived again under it.
    pub fn resume(checkpoint: FoldingCheckpoint<E, V, S>, policy: FoldPolicy<V::Attr>) -> Self {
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
        Self {
            policy,
            state: checkpoint,
            index,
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
        self.observe_parts(
            fact.entity(),
            AttrRef::from(fact.value()),
            *fact.timestamp(),
            fact.source(),
            fact.operation(),
        );
    }

    fn observe_parts(
        &mut self,
        entity: &E,
        value: AttrRef<'_, V>,
        at: DateTime<Utc>,
        source: &S,
        operation: Operation,
    ) {
        // Every fact takes the next tick, so stamps compare across entities.
        let seq = self.state.clock;
        self.state.clock += 1;
        let target = match value {
            AttrRef::Known(known) => absorb_target(&self.policy, known).cloned(),
            AttrRef::Unknown(_) => None,
        };
        let id = self.slot(entity);
        let ledger = &mut self.state.entities[id].1;
        let touched = &mut self.state.touched;
        touched.insert(entity.clone());
        match operation {
            Operation::Assert => {
                let (group, _) = ledger.group_or_insert(|v| value.matches(v), || value.to_attr());
                let stamp = Stamp { at, seq };
                let asserted = ledger.assert_stamped(group, stamp, source.clone());
                if let (Asserted::New, Some(target)) = (asserted, target) {
                    self.structure
                        .connect(stamp, entity.clone(), target, touched);
                }
            }
            Operation::Retract => {
                let cancelled = match ledger.group_of(|v| value.matches(v)) {
                    Some(group) => ledger.retract(group),
                    None => Retracted::Absent,
                };
                if let (Retracted::Cancelled(live), Some(_)) = (cancelled, target) {
                    self.structure.disconnect(live.first, touched);
                }
            }
        }
        touched.insert(self.structure.find(entity).clone());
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
        std::mem::take(&mut self.state.touched)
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
    /// head when the edge was taken. See the [module docs](crate::fold).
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
}

/// The target of `value` if it is an absorb edge under `policy`.
fn absorb_target<'v, E, V: RefSchema<E>>(
    policy: &FoldPolicy<V::Attr>,
    value: &'v V,
) -> Option<&'v E> {
    let (attr, target) = value.ref_target()?;
    policy.is_absorb(attr).then_some(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RefKind, UnknownAttribute};
    use serde_json::json;

    type Id = u8;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "t", content = "v")]
    enum Val {
        Absorbs(Id),
        Link(Id),
        Name(u8),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    enum RefAttr {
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
                Val::Name(_) => None,
            }
        }

        fn kind(_: RefAttr) -> RefKind {
            RefKind::Ref
        }
    }

    type F = Folding<Id, Val, u8>;

    fn policy() -> FoldPolicy<RefAttr> {
        FoldPolicy::new().absorbs(|attr| attr == RefAttr::Absorbs)
    }

    fn t(n: i64) -> DateTime<Utc> {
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

    const A: Id = 1;
    const B: Id = 2;
    const C: Id = 3;
    const D: Id = 4;
    const X: Id = 9;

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

        fn ops() -> impl Strategy<Value = Vec<Op>> {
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
