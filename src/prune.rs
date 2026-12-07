//! Pruning: plan a liveness-preserving rewrite of a fact stream (ADR-004).
//!
//! A [`Pruner`] observes every line of a stream, in log order, with a
//! caller-chosen position `K` (a slice index, a
//! [`StreamPosition`](crate::StreamPosition), ...). [`Pruner::plan`] then asks
//! a [`PruneRule`] which entities to keep and returns a [`Plan`]: the sorted
//! positions of the lines to keep, and a [`PruneReport`]. For a slice of
//! facts, [`prune`] does all of it in one call.
//!
//! # The reduction
//!
//! Each entity's lines are grouped by value (`Attr<V>`, compared with `==`,
//! as in ADR-001). For each group, look at the asserts after the group's last
//! Retract:
//!
//! - **none**: the value is not live, and every line of the group is dropped;
//! - **otherwise** two lines are kept: **F**, the first such assert in log
//!   order (it sets [`first`](LiveValue::first)), and **L**, the one with the
//!   greatest `(timestamp, log order)` (it sets [`last`](LiveValue::last) and
//!   [`source`](LiveValue::source)). F may be L. Every Retract is dropped.
//!
//! [`Attr::Unknown`] values follow the same rule, with
//! [`UnknownAttribute`] equality, so JSON `1` and `1.0` are different
//! values.
//!
//! An entity with no live value is dropped ([`DropReason::Empty`]) without
//! asking the rule. Every other entity is offered to the rule, in plan order
//! (below); on [`Verdict::Drop`] all its lines go ([`DropReason::Rule`]).
//!
//! # Plan order
//!
//! Entities are decided, and reported in [`PruneReport::dropped`], in order
//! of the position of their first line that would be kept if the rule kept
//! them: the earliest F of a live value, or the first line of a
//! [`Retention::AllLines`] group. An entity with no live value is placed by
//! its first line. This is not the order of first appearance, because an
//! entity's first line may be dropped (a no-op retract, say). Plan order is
//! preserved by a prune, so pruning the output again asks the rule about
//! the same entities in the same order.
//!
//! # Equivalence
//!
//! For every kept entity, any aggregate that splits its facts into
//! [`LiveSet`]s by a function of the whole value re-folds to the same live
//! values, `first.at`, `last.at`, sources and stamp order, so the
//! [`LatestWins`](crate::LatestWins), [`EarliestWins`](crate::EarliestWins)
//! and [`Union`](crate::Union) views are unchanged. Only [`Stamp::seq`] is
//! renumbered. History-dependent aggregates (counters, multisets) see fewer
//! lines; a rule keeps every line of a value's group by returning
//! [`Retention::AllLines`] from [`PruneRule::retention`].
//!
//! See ADR-004 in the repository:
//! docs/adr/004-prune-liveness-preserving-rewrite.md
//!
//! # Example
//!
//! Keep the tracks whose latest live value was asserted at or after a
//! cut-off:
//!
//! ```
//! use chrono::DateTime;
//! use stainless_facts::{prune, Attr, Context, EntityView, Fact, Operation, Verdict};
//!
//! let at = |s: i64| DateTime::from_timestamp(1_700_000_000 + s, 0).unwrap();
//! let fact = |e: u32, v: u16, s, op| Fact::new(e, Attr::Known(v), at(s), "me", op);
//! let facts = vec![
//!     fact(1, 120, 1, Operation::Assert),
//!     fact(2, 90, 5, Operation::Assert),
//!     fact(2, 90, 6, Operation::Assert), // redundant, but sets `last`
//!     fact(2, 90, 7, Operation::Assert), // redundant, and now L
//!     fact(3, 100, 8, Operation::Assert),
//!     fact(3, 100, 9, Operation::Retract), // entity 3 is empty
//! ];
//!
//! let cut_off = at(4);
//! let (kept, report) = prune(
//!     &facts,
//!     |_: &u32, view: &EntityView<'_, u16, &str>, _: &Context<'_, u32, u16, &str>| {
//!         match view.latest() {
//!             Some(live) if live.last.at >= cut_off => Verdict::Keep,
//!             _ => Verdict::Drop,
//!         }
//!     },
//! );
//!
//! let kept: Vec<_> = kept.collect();
//! assert_eq!(kept, vec![&facts[1], &facts[3]]);
//! assert_eq!((report.lines, report.kept_lines, report.kept_entities), (6, 2, 1));
//! ```

use crate::live::{Asserted, Live, LiveSet, Retracted, Stamp};
use crate::{Attr, Fact, OpenFact, Operation, UnknownAttribute};
use chrono::{DateTime, Utc};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::marker::PhantomData;

/// What a [`PruneRule`] decides for an entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// Keep the entity: its reduced lines stay in the stream.
    Keep,
    /// Drop the entity: every line of it goes.
    Drop,
}

/// Which lines of a value's group a kept entity keeps; see
/// [`PruneRule::retention`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Retention {
    /// Keep only what the live view needs: F and L of a live value, nothing
    /// of a value that is not live. See the [module docs](mod@crate::prune).
    #[default]
    Live,
    /// Keep every line of the group, asserts and retracts alike, for
    /// history-dependent aggregates such as counters. Only on kept entities.
    AllLines,
}

/// Decides which entities a prune keeps.
///
/// A rule is a pure predicate over the folded view of an entity. It is asked
/// once per entity that has at least one live value, in
/// [plan order](mod@crate::prune#plan-order): by the position of the
/// entity's first line that would be kept, which a prune preserves. So a
/// stateful rule asked about a pruned stream sees the same entities in the
/// same order. [`retention`](Self::retention) is consulted to compute that
/// order, before any verdict, and should depend on the value alone.
/// A cut-off belongs in the rule as a parameter; the rule should
/// not read the clock, and must not depend on [`Stamp::seq`] values, which
/// are renumbered by a prune.
///
/// Any `FnMut(&E, &EntityView<'_, V, S>, &Context<'_, E, V, S>) -> Verdict`
/// is a rule with [`Retention::Live`] for every value. A closure passed
/// straight to [`Pruner::plan`] or [`prune`] needs its parameter types
/// written out.
pub trait PruneRule<E, V, S> {
    /// Keep or drop `entity`, whose live values are `view`. `ctx` gives the
    /// views of other entities.
    fn verdict(
        &mut self,
        entity: &E,
        view: &EntityView<'_, V, S>,
        ctx: &Context<'_, E, V, S>,
    ) -> Verdict;

    /// Which lines of `value`'s group a kept entity keeps. The default is
    /// [`Retention::Live`] for every value.
    fn retention(&self, value: &Attr<V>) -> Retention {
        let _ = value;
        Retention::Live
    }
}

impl<E, V, S, F> PruneRule<E, V, S> for F
where
    F: FnMut(&E, &EntityView<'_, V, S>, &Context<'_, E, V, S>) -> Verdict,
{
    fn verdict(
        &mut self,
        entity: &E,
        view: &EntityView<'_, V, S>,
        ctx: &Context<'_, E, V, S>,
    ) -> Verdict {
        self(entity, view, ctx)
    }
}

/// The folded state of one entity: its distinct values, and the live ones
/// by index into `values`.
#[derive(Debug, Clone)]
struct Core<V, S> {
    /// Every distinct value seen on the entity, in first-seen order. A
    /// value's index is its group id.
    values: Vec<Attr<V>>,
    /// The live group ids, under the ADR-001 rule.
    live: LiveSet<usize, S>,
}

/// A live value of an entity, as a [`PruneRule`] sees it.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LiveValue<'a, V, S> {
    /// The value.
    pub value: &'a Attr<V>,
    /// The assert that made the value live (F).
    pub first: Stamp,
    /// The most recent assert of the value since `first` (L).
    pub last: Stamp,
    /// The source of the assert in `last`.
    pub source: &'a S,
}

impl<V, S> Clone for LiveValue<'_, V, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V, S> Copy for LiveValue<'_, V, S> {}

fn live_value<'a, V, S>(core: &'a Core<V, S>, live: &'a Live<usize, S>) -> LiveValue<'a, V, S> {
    LiveValue {
        value: &core.values[live.value],
        first: live.first,
        last: live.last,
        source: &live.source,
    }
}

/// The live values of one entity, as folded by a [`Pruner`]: like a
/// [`LiveSet`] over every attribute of the entity.
pub struct EntityView<'a, V, S> {
    core: &'a Core<V, S>,
}

impl<V, S> Clone for EntityView<'_, V, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V, S> Copy for EntityView<'_, V, S> {}

impl<V: fmt::Debug, S: fmt::Debug> fmt::Debug for EntityView<'_, V, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<'a, V, S> EntityView<'a, V, S> {
    /// Every live value, in first-assert order: sorted by
    /// [`first`](LiveValue::first).
    pub fn iter(&self) -> impl Iterator<Item = LiveValue<'a, V, S>> + 'a {
        let core = self.core;
        core.live.iter().map(move |live| live_value(core, live))
    }

    /// The most recently asserted live value: the greatest
    /// [`last`](LiveValue::last) stamp.
    pub fn latest(&self) -> Option<LiveValue<'a, V, S>> {
        self.core
            .live
            .latest()
            .map(|live| live_value(self.core, live))
    }

    /// The first asserted live value: the least
    /// [`first`](LiveValue::first) stamp.
    pub fn earliest(&self) -> Option<LiveValue<'a, V, S>> {
        self.core
            .live
            .earliest()
            .map(|live| live_value(self.core, live))
    }

    /// The number of live values.
    pub fn len(&self) -> usize {
        self.core.live.len()
    }

    /// Whether no value is live. A rule is never asked about such an entity,
    /// but [`Context::get`] can return one.
    pub fn is_empty(&self) -> bool {
        self.core.live.is_empty()
    }
}

impl<'a, V: Eq, S> EntityView<'a, V, S> {
    /// The live value equal to `value`, if any.
    pub fn get(&self, value: &Attr<V>) -> Option<LiveValue<'a, V, S>> {
        let group = self.core.values.iter().position(|v| v == value)?;
        self.core
            .live
            .get(&group)
            .map(|live| live_value(self.core, live))
    }
}

/// What a [`PruneRule`] can see besides the entity it decides on.
pub struct Context<'a, E, V, S> {
    index: &'a HashMap<E, usize>,
    cores: &'a [Core<V, S>],
}

impl<E, V, S> fmt::Debug for Context<'_, E, V, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("entities", &self.cores.len())
            .finish_non_exhaustive()
    }
}

impl<'a, E: Eq + Hash, V, S> Context<'a, E, V, S> {
    /// The view of any observed entity, live or not; `None` if the pruner
    /// never saw it.
    pub fn get(&self, entity: &E) -> Option<EntityView<'a, V, S>> {
        self.index.get(entity).map(|&id| EntityView {
            core: &self.cores[id],
        })
    }
}

/// Why an entity was dropped; see [`PruneReport::dropped`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReason<E> {
    /// It had no live value. The rule was not asked.
    Empty,
    /// The rule returned [`Verdict::Drop`].
    Rule,
    /// Its owner through a component ref was dropped. Produced only with
    /// component refs.
    Owner(E),
    /// It should have an owner and has none. Produced only with component
    /// refs.
    Orphan,
    /// It has more than one owner. Produced only with component refs.
    Conflicted,
}

/// What a prune keeps and drops.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PruneReport<E> {
    /// Lines observed.
    pub lines: usize,
    /// Lines kept.
    pub kept_lines: usize,
    /// Lines dropped: `lines - kept_lines`.
    pub dropped_lines: usize,
    /// Entities kept.
    pub kept_entities: usize,
    /// Every dropped entity with the reason, in
    /// [plan order](mod@crate::prune#plan-order), the order the rule was
    /// asked in; an empty entity is placed by its first line.
    pub dropped: Vec<(E, DropReason<E>)>,
    /// The `t` of every [`Attr::Unknown`] value observed: attributes this
    /// reader could not decode, which a reader with a newer schema might
    /// group differently.
    pub unknown_tags: BTreeSet<String>,
}

/// The outcome of [`Pruner::plan`]: which lines to keep, and a report.
#[derive(Debug, Clone)]
pub struct Plan<E, K> {
    /// Kept positions, sorted.
    kept: Vec<K>,
    kept_entities: HashSet<E>,
    report: PruneReport<E>,
}

impl<E, K> Plan<E, K> {
    /// The positions of the kept lines, sorted, so a second pass can walk
    /// the stream and the plan together.
    pub fn kept(&self) -> &[K] {
        &self.kept
    }

    /// The report.
    pub fn report(&self) -> &PruneReport<E> {
        &self.report
    }

    /// Unwrap the report.
    pub fn into_report(self) -> PruneReport<E> {
        self.report
    }
}

impl<E: Eq + Hash, K: Ord> Plan<E, K> {
    /// Whether the line observed at `at`, on `entity`, is kept.
    pub fn keeps(&self, at: &K, entity: &E) -> bool {
        self.kept_entities.contains(entity) && self.kept.binary_search(at).is_ok()
    }
}

/// The ref policy of a [`Pruner`] without component refs: the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NoRefs;

/// The positions of one value's lines on one entity.
#[derive(Debug, Clone)]
struct Group<K> {
    /// F, while the value is live.
    first: Option<K>,
    /// L, while the value is live.
    last: Option<K>,
    /// Every line, for [`Retention::AllLines`].
    all: Vec<K>,
}

/// The positions of one entity's lines, by group id.
#[derive(Debug, Clone)]
struct Lines<K> {
    groups: Vec<Group<K>>,
    /// The asserts seen: mirrors the `LiveSet`'s `seq` counter.
    asserts: u64,
}

/// A value borrowed from a [`Fact`] or an [`OpenFact`].
enum AttrRef<'a, V> {
    Known(&'a V),
    Unknown(&'a UnknownAttribute),
}

impl<V> Clone for AttrRef<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V> Copy for AttrRef<'_, V> {}

impl<V: Eq + Clone> AttrRef<'_, V> {
    fn matches(self, attr: &Attr<V>) -> bool {
        match (self, attr) {
            (AttrRef::Known(a), Attr::Known(b)) => a == b,
            (AttrRef::Unknown(a), Attr::Unknown(b)) => a == b,
            _ => false,
        }
    }

    fn to_attr(self) -> Attr<V> {
        match self {
            AttrRef::Known(v) => Attr::Known(v.clone()),
            AttrRef::Unknown(u) => Attr::Unknown(u.clone()),
        }
    }
}

/// Pass 1 of a prune: observes every line of a stream, then plans which to
/// keep. See the [module docs](mod@crate::prune).
///
/// `K` is the caller's position of a line: a slice index, a
/// [`StreamPosition`](crate::StreamPosition) or anything `Ord`. Positions
/// must be strictly increasing in log order (checked in debug builds).
/// They also decide [plan order](mod@crate::prune#plan-order), the order in
/// which the rule is asked.
///
/// # Memory
///
/// It holds every distinct value of every entity, the live ones' stamps and
/// sources, and the position of every observed line (so that
/// [`Retention::AllLines`] can keep a whole group).
pub struct Pruner<E, V, S, K, R = NoRefs> {
    /// Entity -> id, an index into the vectors below.
    index: HashMap<E, usize>,
    /// Entities, in order of first appearance.
    entities: Vec<E>,
    cores: Vec<Core<V, S>>,
    lines: Vec<Lines<K>>,
    observed: usize,
    unknown_tags: BTreeSet<String>,
    /// The last position observed.
    last: Option<K>,
    refs: PhantomData<R>,
}

impl<E, V, S, K, R> fmt::Debug for Pruner<E, V, S, K, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pruner")
            .field("entities", &self.entities.len())
            .field("lines", &self.observed)
            .finish_non_exhaustive()
    }
}

impl<E, V, S, K> Default for Pruner<E, V, S, K> {
    fn default() -> Self {
        Self {
            index: HashMap::new(),
            entities: Vec::new(),
            cores: Vec::new(),
            lines: Vec::new(),
            observed: 0,
            unknown_tags: BTreeSet::new(),
            last: None,
            refs: PhantomData,
        }
    }
}

impl<E, V, S, K> Pruner<E, V, S, K> {
    /// A pruner that has observed nothing, without component refs.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<E, V, S, K, R> Pruner<E, V, S, K, R>
where
    E: Eq + Hash + Clone,
    V: Eq + Clone,
    S: Clone,
    K: Ord + Clone,
{
    /// Observe the fact at position `at`, in log order.
    pub fn observe(&mut self, at: K, fact: &Fact<E, V, S>) {
        self.observe_parts(
            at,
            fact.entity(),
            AttrRef::Known(fact.value()),
            *fact.timestamp(),
            fact.source(),
            fact.operation(),
        );
    }

    /// Observe the [`OpenFact`] at position `at`, in log order. An
    /// [`Attr::Unknown`] value is reduced like a known one, and its `t` is
    /// listed in [`PruneReport::unknown_tags`].
    pub fn observe_open(&mut self, at: K, fact: &OpenFact<E, V, S>) {
        let value = match fact.value() {
            Attr::Known(value) => AttrRef::Known(value),
            Attr::Unknown(unknown) => {
                if !self.unknown_tags.contains(&unknown.t) {
                    self.unknown_tags.insert(unknown.t.clone());
                }
                AttrRef::Unknown(unknown)
            }
        };
        self.observe_parts(
            at,
            fact.entity(),
            value,
            *fact.timestamp(),
            fact.source(),
            fact.operation(),
        );
    }

    fn observe_parts(
        &mut self,
        at: K,
        entity: &E,
        value: AttrRef<'_, V>,
        timestamp: DateTime<Utc>,
        source: &S,
        operation: Operation,
    ) {
        debug_assert!(
            self.last.as_ref().is_none_or(|last| *last < at),
            "positions must be strictly increasing in log order"
        );
        self.last = Some(at.clone());
        self.observed += 1;

        let id = match self.index.get(entity) {
            Some(&id) => id,
            None => {
                let id = self.entities.len();
                self.index.insert(entity.clone(), id);
                self.entities.push(entity.clone());
                self.cores.push(Core {
                    values: Vec::new(),
                    live: LiveSet::new(),
                });
                self.lines.push(Lines {
                    groups: Vec::new(),
                    asserts: 0,
                });
                id
            }
        };
        let core = &mut self.cores[id];
        let lines = &mut self.lines[id];
        let group_id = match core.values.iter().position(|v| value.matches(v)) {
            Some(group_id) => group_id,
            None => {
                core.values.push(value.to_attr());
                lines.groups.push(Group {
                    first: None,
                    last: None,
                    all: Vec::new(),
                });
                core.values.len() - 1
            }
        };
        let group = &mut lines.groups[group_id];

        match operation {
            Operation::Assert => {
                // The `seq` this assert takes in the set.
                let seq = lines.asserts;
                lines.asserts += 1;
                match core.live.assert(group_id, timestamp, source.clone()) {
                    Asserted::New => {
                        group.first = Some(at.clone());
                        group.last = Some(at.clone());
                    }
                    Asserted::Redundant => {
                        // The set moved `last` to this assert iff it is more
                        // recent: then this line is the new L.
                        let refreshed = core
                            .live
                            .get(&group_id)
                            .is_some_and(|live| live.last.seq == seq);
                        if refreshed {
                            group.last = Some(at.clone());
                        }
                    }
                }
            }
            Operation::Retract => {
                if let Retracted::Cancelled(_) = core.live.retract(&group_id) {
                    group.first = None;
                    group.last = None;
                }
            }
        }
        group.all.push(at);
    }

    /// Decide every entity and plan which lines to keep.
    ///
    /// Entities with no live value are dropped as [`DropReason::Empty`]
    /// without asking `rule`; `rule` decides the others, in
    /// [plan order](mod@crate::prune#plan-order). A kept entity keeps, per
    /// value, the lines its [`PruneRule::retention`] asks for.
    pub fn plan<P: PruneRule<E, V, S>>(&self, mut rule: P) -> Plan<E, K> {
        let ctx = Context {
            index: &self.index,
            cores: &self.cores,
        };
        // Plan order: by each entity's first would-be-kept line, which a
        // re-prune preserves; an empty entity by its first line. Each line
        // belongs to one entity, so no two keys are equal.
        let mut order: Vec<(&K, usize)> = (0..self.entities.len())
            .map(|id| (self.order_key(id, &rule), id))
            .collect();
        order.sort_by(|a, b| a.0.cmp(b.0));

        let mut kept = Vec::new();
        let mut kept_entities = HashSet::new();
        let mut dropped = Vec::new();
        for (_, id) in order {
            let entity = &self.entities[id];
            let core = &self.cores[id];
            if core.live.is_empty() {
                dropped.push((entity.clone(), DropReason::Empty));
                continue;
            }
            if rule.verdict(entity, &EntityView { core }, &ctx) == Verdict::Drop {
                dropped.push((entity.clone(), DropReason::Rule));
                continue;
            }
            kept_entities.insert(entity.clone());
            for (value, group) in core.values.iter().zip(&self.lines[id].groups) {
                match rule.retention(value) {
                    Retention::AllLines => kept.extend(group.all.iter().cloned()),
                    Retention::Live => {
                        if let (Some(first), Some(last)) = (&group.first, &group.last) {
                            kept.push(first.clone());
                            if last != first {
                                kept.push(last.clone());
                            }
                        }
                    }
                }
            }
        }
        kept.sort();

        let report = PruneReport {
            lines: self.observed,
            kept_lines: kept.len(),
            dropped_lines: self.observed - kept.len(),
            kept_entities: kept_entities.len(),
            dropped,
            unknown_tags: self.unknown_tags.clone(),
        };
        Plan {
            kept,
            kept_entities,
            report,
        }
    }

    /// Where entity `id` goes in plan order: the position of its first line
    /// that would be kept if the rule kept it, or of its first line if it
    /// has no live value.
    ///
    /// F is the first line kept of a live value (L never precedes it), and
    /// the first line of an [`Retention::AllLines`] group is kept.
    fn order_key<P: PruneRule<E, V, S>>(&self, id: usize, rule: &P) -> &K {
        let core = &self.cores[id];
        let groups = &self.lines[id].groups;
        let key = if core.live.is_empty() {
            groups.iter().filter_map(|group| group.all.first()).min()
        } else {
            core.values
                .iter()
                .zip(groups)
                .filter_map(|(value, group)| match rule.retention(value) {
                    Retention::AllLines => group.all.first(),
                    Retention::Live => group.first.as_ref(),
                })
                .min()
        };
        key.expect("an observed entity has a line, and a live one a kept line")
    }
}

/// The facts [`prune`] keeps, in log order.
#[derive(Debug, Clone)]
pub struct PrunedFacts<'a, T> {
    facts: &'a [T],
    kept: std::vec::IntoIter<usize>,
}

impl<'a, T> Iterator for PrunedFacts<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<&'a T> {
        self.kept.next().map(|i| &self.facts[i])
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.kept.size_hint()
    }
}

impl<T> ExactSizeIterator for PrunedFacts<'_, T> {}

/// Prune a slice of facts in log order: the kept facts, in order, and the
/// report. Positions are slice indices. See the [module docs](mod@crate::prune).
pub fn prune<'a, E, V, S, P>(
    facts: &'a [OpenFact<E, V, S>],
    rule: P,
) -> (PrunedFacts<'a, OpenFact<E, V, S>>, PruneReport<E>)
where
    E: Eq + Hash + Clone,
    V: Eq + Clone,
    S: Clone,
    P: PruneRule<E, V, S>,
{
    let mut pruner = Pruner::new();
    for (i, fact) in facts.iter().enumerate() {
        pruner.observe_open(i, fact);
    }
    let Plan { kept, report, .. } = pruner.plan(rule);
    (
        PrunedFacts {
            facts,
            kept: kept.into_iter(),
        },
        report,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StreamPosition;
    use proptest::prelude::*;
    use serde_json::{json, Value as JsonValue};
    use std::collections::BTreeMap;

    type F = OpenFact<u8, u8, u8>;
    type View<'a> = EntityView<'a, u8, u8>;
    type Ctx<'a> = Context<'a, u8, u8, u8>;

    fn t(n: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + n, 0).expect("valid timestamp")
    }

    fn known(v: u8) -> Attr<u8> {
        Attr::Known(v)
    }

    fn unknown(v: JsonValue) -> Attr<u8> {
        Attr::Unknown(UnknownAttribute {
            t: "Section".to_owned(),
            v,
        })
    }

    fn a(e: u8, v: Attr<u8>, at: i64) -> F {
        Fact::new(e, v, t(at), 0, Operation::Assert)
    }

    fn a_by(e: u8, v: Attr<u8>, at: i64, by: u8) -> F {
        Fact::new(e, v, t(at), by, Operation::Assert)
    }

    fn r(e: u8, v: Attr<u8>, at: i64) -> F {
        Fact::new(e, v, t(at), 0, Operation::Retract)
    }

    fn keep_all(_: &u8, _: &View<'_>, _: &Ctx<'_>) -> Verdict {
        Verdict::Keep
    }

    /// The indices of the kept facts.
    fn plan_of(facts: &[F], rule: impl PruneRule<u8, u8, u8>) -> (Vec<usize>, PruneReport<u8>) {
        let mut pruner = Pruner::new();
        for (i, fact) in facts.iter().enumerate() {
            pruner.observe_open(i, fact);
        }
        let plan = pruner.plan(rule);
        (plan.kept().to_vec(), plan.into_report())
    }

    #[test]
    fn the_issue_case_an_ephemeral_explore_log_shrinks_to_recent_live_entities() {
        // Track 1 was browsed long ago, track 2 recently, and track 3's only
        // value was retracted.
        let facts = vec![
            a(1, known(10), 0),
            a(2, known(10), 5),
            a(1, known(10), 1),
            a(3, known(20), 2),
            r(3, known(20), 3),
            a(2, known(11), 6),
        ];
        let cut_off = t(4);
        let (out, report) = prune(&facts, |_: &u8, view: &View<'_>, _: &Ctx<'_>| {
            match view.latest() {
                Some(live) if live.last.at >= cut_off => Verdict::Keep,
                _ => Verdict::Drop,
            }
        });

        assert_eq!(out.collect::<Vec<_>>(), vec![&facts[1], &facts[5]]);
        assert_eq!(report.lines, 6);
        assert_eq!(report.kept_lines, 2);
        assert_eq!(report.dropped_lines, 4);
        assert_eq!(report.kept_entities, 1);
        assert_eq!(
            report.dropped,
            vec![(1, DropReason::Rule), (3, DropReason::Empty)]
        );
        assert!(report.unknown_tags.is_empty());
    }

    #[test]
    fn bpm_120_130_120_keeps_all_three_lines() {
        let facts = vec![
            a(1, known(120), 1),
            a(1, known(130), 2),
            a(1, known(120), 3),
        ];
        assert_eq!(plan_of(&facts, keep_all).0, vec![0, 1, 2]);
    }

    #[test]
    fn a_backdated_redundant_reassert_is_dropped() {
        let facts = vec![a(1, known(120), 5), a(1, known(120), 1)];
        assert_eq!(plan_of(&facts, keep_all).0, vec![0]);
    }

    #[test]
    fn a_later_redundant_reassert_is_l_and_middle_ones_are_dropped() {
        let facts = vec![
            a(1, known(120), 1),
            a(1, known(120), 2),
            a(1, known(120), 3),
            // A tie on the timestamp: later in the log, so this is L.
            a_by(1, known(120), 3, 7),
        ];
        assert_eq!(plan_of(&facts, keep_all).0, vec![0, 3]);
    }

    #[test]
    fn a_noop_retract_is_dropped() {
        let facts = vec![a(1, known(120), 1), r(1, known(130), 2)];
        assert_eq!(plan_of(&facts, keep_all).0, vec![0]);
    }

    #[test]
    fn assert_retract_assert_keeps_only_the_last_assert() {
        let facts = vec![
            a(1, known(120), 1),
            r(1, known(120), 2),
            a(1, known(120), 3),
        ];
        assert_eq!(plan_of(&facts, keep_all).0, vec![2]);
    }

    #[test]
    fn an_unknown_retract_of_1_0_does_not_cancel_an_assert_of_1() {
        let facts = vec![a(1, unknown(json!(1)), 1), r(1, unknown(json!(1.0)), 2)];
        let (kept, report) = plan_of(&facts, keep_all);
        assert_eq!(kept, vec![0]);
        assert_eq!(report.unknown_tags, BTreeSet::from(["Section".to_owned()]));
        // And an equal unknown retract does cancel it.
        let facts = vec![a(1, unknown(json!(1)), 1), r(1, unknown(json!(1)), 2)];
        assert_eq!(plan_of(&facts, keep_all).0, Vec::<usize>::new());
    }

    #[test]
    fn an_empty_entity_is_not_asked_and_is_dropped_as_empty() {
        let facts = vec![a(1, known(1), 1), r(1, known(1), 2), r(2, known(9), 3)];
        let (kept, report) = plan_of(&facts, |e: &u8, _: &View<'_>, _: &Ctx<'_>| {
            panic!("asked about {e}")
        });
        assert!(kept.is_empty());
        assert_eq!(
            report.dropped,
            vec![(1, DropReason::Empty), (2, DropReason::Empty)]
        );
        assert_eq!(report.kept_entities, 0);
    }

    #[test]
    fn the_rule_sees_other_entities() {
        let facts = vec![
            a(3, known(1), 1),
            a(1, known(2), 2),
            a(2, known(3), 3),
            a(3, known(4), 4),
        ];
        let mut asked = Vec::new();
        let (kept, report) = plan_of(&facts, |e: &u8, view: &View<'_>, ctx: &Ctx<'_>| {
            asked.push(*e);
            assert_eq!(ctx.get(e).map(|v| v.len()), Some(view.len()));
            assert!(ctx.get(&99).is_none());
            // Keep 2 only if 3 has two live values.
            let three = ctx.get(&3).expect("3 was observed");
            if *e == 2 && three.len() == 2 {
                Verdict::Keep
            } else {
                Verdict::Drop
            }
        });
        assert_eq!(asked, vec![3, 1, 2]);
        assert_eq!(kept, vec![2]);
        assert_eq!(
            report.dropped,
            vec![(3, DropReason::Rule), (1, DropReason::Rule)]
        );
    }

    /// Asks a rule that keeps everything and records whom it was asked.
    fn asking_order(facts: &[F], rule: impl Fn(&Attr<u8>) -> Retention) -> Vec<u8> {
        struct Recording<R> {
            asked: Vec<u8>,
            retention: R,
        }
        impl<R: Fn(&Attr<u8>) -> Retention> PruneRule<u8, u8, u8> for &mut Recording<R> {
            fn verdict(&mut self, e: &u8, _: &View<'_>, _: &Ctx<'_>) -> Verdict {
                self.asked.push(*e);
                Verdict::Keep
            }
            fn retention(&self, value: &Attr<u8>) -> Retention {
                (self.retention)(value)
            }
        }
        let mut recording = Recording {
            asked: Vec::new(),
            retention: rule,
        };
        plan_of(facts, &mut recording);
        recording.asked
    }

    #[test]
    fn roots_are_asked_by_their_first_kept_line_not_their_first_line() {
        // Entity 2 appears first, but through a no-op retract that a prune
        // drops; its first kept line comes after entity 1's.
        let facts = vec![r(2, known(9), 0), a(1, known(1), 1), a(2, known(2), 2)];
        let live = |_: &Attr<u8>| Retention::Live;
        assert_eq!(asking_order(&facts, live), vec![1, 2]);

        // The same order on the pruned output.
        let (out, report) = prune(&facts, keep_all);
        let out: Vec<F> = out.cloned().collect();
        assert_eq!(out, vec![facts[1].clone(), facts[2].clone()]);
        assert_eq!(asking_order(&out, live), vec![1, 2]);
        assert!(report.dropped.is_empty());

        // Under `AllLines` the retract is kept, so entity 2 comes first.
        let all = |_: &Attr<u8>| Retention::AllLines;
        assert_eq!(asking_order(&facts, all), vec![2, 1]);
    }

    #[test]
    fn dropped_entities_are_reported_in_plan_order() {
        // Entity 3 is empty: ordered by its first line. Entity 2's first
        // line is a dropped no-op retract: ordered by its first kept line.
        let facts = vec![
            r(2, known(9), 0),
            a(3, known(5), 1),
            a(1, known(1), 2),
            r(3, known(5), 3),
            a(2, known(2), 4),
        ];
        let (_, report) = plan_of(&facts, |_: &u8, _: &View<'_>, _: &Ctx<'_>| Verdict::Drop);
        assert_eq!(
            report.dropped,
            vec![
                (3, DropReason::Empty),
                (1, DropReason::Rule),
                (2, DropReason::Rule)
            ]
        );
    }

    #[test]
    fn the_view_shows_first_last_and_source() {
        let facts = vec![
            a_by(1, known(120), 1, 1),
            a_by(1, known(130), 2, 2),
            a_by(1, known(120), 3, 3),
            r(1, known(130), 4),
        ];
        let mut seen = None;
        plan_of(&facts, |_: &u8, view: &View<'_>, _: &Ctx<'_>| {
            let live = view.get(&known(120)).expect("120 is live");
            seen = Some((
                live.first.at,
                live.last.at,
                *live.source,
                view.len(),
                view.get(&known(130)).is_none(),
                view.latest().map(|l| l.value.clone()),
                view.earliest().map(|l| l.value.clone()),
            ));
            Verdict::Keep
        });
        assert_eq!(
            seen,
            Some((t(1), t(3), 3, 1, true, Some(known(120)), Some(known(120))))
        );
    }

    /// Keeps every line of `Section` values.
    struct KeepSections;

    impl PruneRule<u8, u8, u8> for KeepSections {
        fn verdict(&mut self, _: &u8, _: &View<'_>, _: &Ctx<'_>) -> Verdict {
            Verdict::Keep
        }

        fn retention(&self, value: &Attr<u8>) -> Retention {
            match value {
                Attr::Unknown(_) => Retention::AllLines,
                Attr::Known(_) => Retention::Live,
            }
        }
    }

    #[test]
    fn all_lines_keeps_the_whole_group_on_kept_entities_only() {
        let facts = vec![
            a(1, unknown(json!(1)), 1),
            a(1, known(5), 1),
            a(1, unknown(json!(1)), 2),
            r(1, unknown(json!(1)), 3),
            a(1, known(5), 0),
            // Entity 2 is empty: its sections go too.
            a(2, unknown(json!(2)), 1),
            r(2, unknown(json!(2)), 2),
        ];
        let (kept, report) = plan_of(&facts, KeepSections);
        assert_eq!(kept, vec![0, 1, 2, 3]);
        assert_eq!(report.dropped, vec![(2, DropReason::Empty)]);
    }

    #[test]
    fn observe_takes_known_facts_and_any_ordered_position() {
        let mut pruner = Pruner::new();
        let at = |n| StreamPosition::from_offset(n);
        let fact = |v, op| Fact::new(1u8, v, t(0), (), op);
        pruner.observe(at(0), &fact(1u8, Operation::Assert));
        pruner.observe(at(10), &fact(2, Operation::Assert));
        pruner.observe(at(20), &fact(1, Operation::Retract));
        let plan = pruner
            .plan(|_: &u8, _: &EntityView<'_, u8, ()>, _: &Context<'_, u8, u8, ()>| Verdict::Keep);
        assert_eq!(plan.kept(), &[at(10)]);
        assert!(plan.keeps(&at(10), &1));
        assert!(!plan.keeps(&at(0), &1));
        assert!(!plan.keeps(&at(10), &2));
        assert_eq!(plan.report().kept_lines, 1);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "strictly increasing")]
    fn positions_must_increase() {
        let mut pruner = Pruner::<u8, u8, u8, usize>::new();
        pruner.observe_open(1, &a(1, known(1), 0));
        pruner.observe_open(1, &a(1, known(2), 0));
    }

    mod laws {
        use super::*;

        const ENTITIES: u8 = 3;
        const VALUES: u8 = 4;
        const SOURCES: u8 = 3;

        /// Two known values and two unknown ones that differ only in JSON
        /// `1` against `1.0`.
        fn value(i: u8) -> Attr<u8> {
            match i {
                0 | 1 => known(i),
                2 => unknown(json!(1)),
                _ => unknown(json!(1.0)),
            }
        }

        fn facts() -> impl Strategy<Value = Vec<F>> {
            prop::collection::vec(
                (
                    prop::bool::weighted(0.6),
                    0..ENTITIES,
                    0..VALUES,
                    // Few timestamps, so ties and backdating are common.
                    0..3i64,
                    0..SOURCES,
                )
                    .prop_map(|(assert, e, v, at, by)| {
                        let op = if assert {
                            Operation::Assert
                        } else {
                            Operation::Retract
                        };
                        Fact::new(e, value(v), t(at), by, op)
                    }),
                0..40,
            )
        }

        /// The projection of a set of live values that ignores `seq`: each
        /// value with its `first.at`, `last.at` and source in first-assert
        /// order, and the relative order of every first and last stamp.
        type Proj = (
            Vec<(Attr<u8>, DateTime<Utc>, DateTime<Utc>, u8)>,
            Vec<(Attr<u8>, bool)>,
        );

        fn proj<'a>(items: impl Iterator<Item = (&'a Attr<u8>, Stamp, Stamp, u8)>) -> Proj {
            let items: Vec<_> = items.collect();
            let values = items
                .iter()
                .map(|(v, first, last, by)| ((*v).clone(), first.at, last.at, *by))
                .collect();
            let mut order: Vec<(Stamp, bool, Attr<u8>)> = items
                .iter()
                .flat_map(|(v, first, last, _)| {
                    [(*first, false, (*v).clone()), (*last, true, (*v).clone())]
                })
                .collect();
            order.sort_by_key(|(stamp, is_last, _)| (*stamp, *is_last));
            (values, order.into_iter().map(|(_, k, v)| (v, k)).collect())
        }

        fn view_proj(view: &View<'_>) -> Proj {
            proj(view.iter().map(|l| (l.value, l.first, l.last, *l.source)))
        }

        /// Re-fold `facts` into one `LiveSet` per entity and bucket, and
        /// project the non-empty ones.
        fn refold(facts: &[F], bucket: fn(&Attr<u8>) -> u8) -> BTreeMap<(u8, u8), Proj> {
            let mut sets: BTreeMap<(u8, u8), LiveSet<Attr<u8>, u8>> = BTreeMap::new();
            for fact in facts {
                sets.entry((*fact.entity(), bucket(fact.value())))
                    .or_default()
                    .apply(fact);
            }
            sets.into_iter()
                .filter(|(_, set)| !set.is_empty())
                .map(|(key, set)| {
                    let p = proj(set.iter().map(|l| (&l.value, l.first, l.last, l.source)));
                    (key, p)
                })
                .collect()
        }

        fn whole(_: &Attr<u8>) -> u8 {
            0
        }

        fn bucketed(value: &Attr<u8>) -> u8 {
            match value {
                Attr::Known(v) => v % 2,
                Attr::Unknown(u) => 2 + u8::from(u.v.is_f64()),
            }
        }

        /// Drops the entities in `dropped`, keeps every line of unknown
        /// values if `all_lines`, and records what it was asked.
        #[derive(Clone)]
        struct Rule {
            dropped: [bool; 3],
            all_lines: bool,
            asked: Vec<(u8, Proj)>,
        }

        impl Rule {
            fn new(dropped: [bool; 3], all_lines: bool) -> Self {
                Rule {
                    dropped,
                    all_lines,
                    asked: Vec::new(),
                }
            }
        }

        impl PruneRule<u8, u8, u8> for &mut Rule {
            fn verdict(&mut self, e: &u8, view: &View<'_>, _: &Ctx<'_>) -> Verdict {
                assert!(!view.is_empty(), "asked about empty entity {e}");
                self.asked.push((*e, view_proj(view)));
                if self.dropped[usize::from(*e)] {
                    Verdict::Drop
                } else {
                    Verdict::Keep
                }
            }

            fn retention(&self, value: &Attr<u8>) -> Retention {
                if self.all_lines && matches!(value, Attr::Unknown(_)) {
                    Retention::AllLines
                } else {
                    Retention::Live
                }
            }
        }

        fn run(facts: &[F], rule: &mut Rule) -> (Vec<usize>, Vec<F>, PruneReport<u8>) {
            let (indices, _) = plan_of(facts, &mut rule.clone());
            let (out, report) = prune(facts, rule);
            let out: Vec<&F> = out.collect();
            assert_eq!(out.len(), indices.len());
            for (fact, &i) in out.iter().zip(&indices) {
                assert!(std::ptr::eq(*fact, &facts[i]), "not the input fact {i}");
            }
            (indices, out.into_iter().cloned().collect(), report)
        }

        /// The kept entities: live in the input, and not dropped.
        fn kept_entities(facts: &[F], dropped: [bool; 3]) -> BTreeSet<u8> {
            refold(facts, whole)
                .keys()
                .map(|(e, _)| *e)
                .filter(|e| !dropped[usize::from(*e)])
                .collect()
        }

        /// The reference model of the kept indices, from log positions
        /// rather than by replay.
        fn model(facts: &[F], dropped: [bool; 3], all_lines: bool) -> Vec<usize> {
            let kept = kept_entities(facts, dropped);
            let mut out = Vec::new();
            for e in kept {
                for v in (0..VALUES).map(value) {
                    let group: Vec<usize> = (0..facts.len())
                        .filter(|&i| *facts[i].entity() == e && *facts[i].value() == v)
                        .collect();
                    if all_lines && matches!(v, Attr::Unknown(_)) {
                        out.extend(&group);
                        continue;
                    }
                    let after = group
                        .iter()
                        .rposition(|&i| facts[i].operation() == Operation::Retract)
                        .map_or(0, |p| p + 1);
                    let asserts = &group[after..];
                    let Some(&first) = asserts.first() else {
                        continue;
                    };
                    let last = *asserts
                        .iter()
                        .max_by_key(|&&i| (*facts[i].timestamp(), i))
                        .expect("non-empty");
                    out.push(first);
                    if last != first {
                        out.push(last);
                    }
                }
            }
            out.sort();
            out
        }

        proptest! {
            /// Law 1: kept entities re-fold to the same projections, per
            /// entity and per bucket of a function of the whole value.
            #[test]
            fn law1_refold_equivalence(
                facts in facts(),
                dropped in any::<[bool; 3]>(),
                all_lines in any::<bool>(),
            ) {
                let (_, out, report) = run(&facts, &mut Rule::new(dropped, all_lines));
                let kept = kept_entities(&facts, dropped);
                for bucket in [whole as fn(&Attr<u8>) -> u8, bucketed] {
                    let input: BTreeMap<_, _> = refold(&facts, bucket)
                        .into_iter()
                        .filter(|((e, _), _)| kept.contains(e))
                        .collect();
                    prop_assert_eq!(&refold(&out, bucket), &input);
                }
                prop_assert_eq!(report.kept_entities, kept.len());
                prop_assert_eq!(report.lines, facts.len());
                prop_assert_eq!(report.kept_lines, out.len());
                prop_assert_eq!(report.dropped_lines, facts.len() - out.len());
            }

            /// Law 2: pruning the output again with the same rule drops
            /// nothing.
            #[test]
            fn law2_idempotence(
                facts in facts(),
                dropped in any::<[bool; 3]>(),
                all_lines in any::<bool>(),
            ) {
                let (_, once, _) = run(&facts, &mut Rule::new(dropped, all_lines));
                let (_, twice, report) = run(&once, &mut Rule::new(dropped, all_lines));
                prop_assert_eq!(&twice, &once);
                prop_assert_eq!(report.dropped_lines, 0);
                prop_assert!(report.dropped.is_empty());
            }

            /// Law 3: the output is exactly F and L of every live value on
            /// kept entities, and never a retract.
            #[test]
            fn law3_minimality(facts in facts(), dropped in any::<[bool; 3]>()) {
                let (indices, out, _) = run(&facts, &mut Rule::new(dropped, false));
                prop_assert_eq!(&indices, &model(&facts, dropped, false));
                prop_assert!(out.iter().all(|f| f.operation() == Operation::Assert));
                // At most two lines per live value.
                let live: usize = refold(&out, whole).values().map(|p| p.0.len()).sum();
                prop_assert!(out.len() <= 2 * live);
            }

            /// Law 4: the output is a subsequence of the input.
            #[test]
            fn law4_subsequence(
                facts in facts(),
                dropped in any::<[bool; 3]>(),
                all_lines in any::<bool>(),
            ) {
                let (indices, _, _) = run(&facts, &mut Rule::new(dropped, all_lines));
                prop_assert!(indices.windows(2).all(|w| w[0] < w[1]));
                prop_assert!(indices.iter().all(|&i| i < facts.len()));
            }

            /// Law 5: `AllLines` keeps every line of its groups on kept
            /// entities, and reduces the rest as usual.
            #[test]
            fn law5_all_lines(facts in facts(), dropped in any::<[bool; 3]>()) {
                let (indices, out, _) = run(&facts, &mut Rule::new(dropped, true));
                prop_assert_eq!(&indices, &model(&facts, dropped, true));
                let kept = kept_entities(&facts, dropped);
                let sections = |fs: &[F]| -> Vec<F> {
                    fs.iter()
                        .filter(|f| matches!(f.value(), Attr::Unknown(_)))
                        .filter(|f| kept.contains(f.entity()))
                        .cloned()
                        .collect()
                };
                prop_assert_eq!(sections(&out), sections(&facts));
            }

            /// Law 6: the rule is asked about the kept entities in the same
            /// order on the output as on the input, sees the same views, and
            /// so decides the same.
            #[test]
            fn law6_verdict_stability(
                facts in facts(),
                dropped in any::<[bool; 3]>(),
                all_lines in any::<bool>(),
            ) {
                let mut first = Rule::new(dropped, all_lines);
                let (_, out, _) = run(&facts, &mut first);
                let mut second = Rule::new(dropped, all_lines);
                run(&out, &mut second);
                let kept: Vec<_> = first
                    .asked
                    .into_iter()
                    .filter(|(e, _)| !dropped[usize::from(*e)])
                    .collect();
                prop_assert_eq!(second.asked, kept);
            }
        }
    }
}
