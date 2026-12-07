//! Pruning: plan a liveness-preserving rewrite of a fact stream (ADR-004).
//!
//! A [`Pruner`] observes every line of a stream, in log order, with a
//! caller-chosen position `K` (a slice index, a
//! [`StreamPosition`](crate::StreamPosition), ...). [`Pruner::plan`] then asks
//! a [`PruneRule`] which entities to keep and returns a [`Plan`]: the sorted
//! positions of the lines to keep, and a [`PruneReport`]. For a slice of
//! facts, [`prune`] (or [`prune_with_refs`]) does all of it in one call.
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
//! asking the rule. Without refs ([`Pruner::new`]), every other entity is
//! offered to the rule, in plan order (below); on [`Verdict::Drop`] all its
//! lines go ([`DropReason::Rule`]). With refs, only roots are (next).
//!
//! # Component refs
//!
//! A pruner made with [`Pruner::with_refs`] follows the component refs of
//! ADR-002, through a [`RefIndex`] of the observed facts, under a
//! [`RefPolicy`]. The rule decides only for roots; ownership decides the
//! rest. For an entity with at least one live value:
//!
//! 1. owned by one entity ([`Owner::One`]): it follows its owner, and the
//!    rule is not asked. Dropped as [`DropReason::Owner`]. The cascade is
//!    transitive, so a dropped track takes its positions and their markers
//!    with it;
//! 2. owned by several ([`Owner::Conflicted`]): the
//!    [`conflicted`](RefPolicy::conflicted) disposition. Kept (the
//!    default), it still follows its owners: kept while one of them is,
//!    dropped as [`DropReason::Owner`] when all are;
//! 3. an orphan for which [`expects_owner`](RefPolicy::expects_owner) holds:
//!    the [`orphans`](RefPolicy::orphans) disposition (default: kept);
//! 4. any other orphan is a root: the rule decides, in plan order.
//!
//! A [`Disposition::AskRule`] asks the rule like a root. Component cycles
//! that no decided owner reaches are kept, with everything they own, and
//! listed in [`PruneReport::cycles`].
//!
//! [`Context::owner`] lets a rule look at ownership. Refs inside
//! [`Attr::Unknown`] values are invisible, as for [`RefIndex`].
//!
//! # Pins
//!
//! Plain refs ([`RefKind::Ref`]) never cascade. A ref attribute can opt in
//! to pinning with [`RefPolicy::pins`]: a live ref with that attribute, on
//! a kept entity, keeps its target, whatever the rule, its owner or its
//! disposition said, and so, through the cascade, what the target owns.
//! Pins win over the cascade. Pinning repeats to a fixpoint, since a pinned
//! entity may pin others; a pin on a dropped entity pins nothing.
//!
//! # Dangling refs
//!
//! A live ref on a kept entity whose target the prune drops is **kept**,
//! and listed in [`PruneReport::dangling`] as a [`DanglingRef`]; a component
//! ref to a conflicted entity dropped by its disposition is too. Removing
//! the ref would change the fold of the kept entity, breaking the
//! equivalence below. This deliberately departs from Datomic excision,
//! which removes "all inbound references to the excised entity". The caller
//! decides what to do with a dangling ref, for example retract it later.
//!
//! # Defaults
//!
//! [`RefPolicy::new`]: nothing expects an owner, so every orphan is a root;
//! nothing pins; conflicted entities and orphans that expect an owner are
//! kept ([`Disposition::Keep`]). Without refs, every entity is an orphan
//! root.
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
//! # The conflation guard
//!
//! Prune compares values with the pruner's `V`, so it is only as fine as
//! that schema. **Prune with the newest schema.** An older one may decode
//! two values a newer reader tells apart into the same `V`, most often
//! because serde ignores fields it does not know: `{"x":1,"extra":2}` and
//! `{"x":1}` both become `At { x: 1 }`. A retract of one would then seem to
//! cancel the other, and a re-assert of one would seem redundant with the
//! other, so the reduction would destroy a value the newer reader still
//! sees.
//!
//! [`Pruner::observe_raw`] keeps the raw JSON of each value. For every live
//! value it remembers the JSON of the assert that made it live; a redundant
//! re-assert, or a retract that cancels the value, with different JSON
//! marks the entity **conflated**. A conflated entity is not reduced:
//!
//! - if it is kept, every one of its lines is kept verbatim, and it is
//!   listed in [`PruneReport::conflated`];
//! - it is still decided like any other entity, by the rule, its owner or
//!   its disposition, and dropped whole if so: dropping a whole entity
//!   loses nothing a finer schema would have kept and this one would not;
//! - it is never dropped as [`DropReason::Empty`], since it may only look
//!   empty under this schema, and the rule, which cannot judge an empty
//!   view, is not asked about such an entity: it is kept;
//! - if it is kept, it holds the target of every ref value it ever
//!   asserted, component or plain, as a pin would (and so what those own):
//!   a newer reader may still see the ref live, so its children and
//!   referenced entities are not dropped out from under it.
//!
//! Otherwise ownership, the cascade and dangling refs are computed under
//! the pruner's schema, from the refs it sees live.
//!
//! A line that does not decode as a fact at all, but whose entity does
//! (as [`peek_entity`](crate::peek_entity) reads it), is treated the same
//! way by `PruneFile` under its `Unreadable::Keep` option: its entity is
//! conflated, so the line is kept with it or dropped with it.
//!
//! A second prune sees the same lines and decides the same. Values whose
//! JSON differs but which any reader treats as equal (`1` and `1.0` in a
//! float field, say) make an entity conflated too: a false alarm that only
//! costs a few lines. `PruneFile` (`io` feature) always observes raw
//! JSON; [`Pruner::observe`] and [`Pruner::observe_open`] cannot check.
//!
//! The guard covers decoding that loses information, such as dropped
//! unknown fields. It cannot help a reader whose identity is coarser than
//! the pruner's (one that treats values as equal that the pruner's `V`
//! tells apart): such a reader is never guaranteed the same view.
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
//! use stainless_facts::{prune, rule, Attr, Fact, Operation, Verdict};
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
//!     rule(|_, view, _| match view.latest() {
//!         Some(live) if live.last.at >= cut_off => Verdict::Keep,
//!         _ => Verdict::Drop,
//!     }),
//! );
//!
//! let kept: Vec<_> = kept.collect();
//! assert_eq!(kept, vec![&facts[1], &facts[3]]);
//! assert_eq!((report.lines, report.kept_lines, report.kept_entities), (6, 2, 1));
//! ```

use crate::live::{Asserted, Live, LiveSet, Retracted, Stamp};
use crate::refs::{Owner, RefIndex, RefKind, RefSchema};
use crate::{Attr, Fact, OpenFact, Operation, UnknownAttribute};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::hash::Hash;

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
/// once per root: without refs, every entity that has at least one live
/// value; with refs, only those no owner decides for (see
/// [component refs](mod@crate::prune#component-refs)). Roots are asked in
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
/// is a rule with [`Retention::Live`] for every value. Wrap a closure in
/// [`rule`] (or [`by_view`]) so its parameter types are inferred; passed
/// straight to [`Pruner::plan`] or [`prune`], it needs them written out.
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

/// Make a closure a [`PruneRule`], so its parameter types are inferred:
/// `rule(|entity, view, ctx| ...)` instead of writing out
/// `|entity: &E, view: &EntityView<'_, V, S>, ctx: &Context<'_, E, V, S>|`.
/// It returns the closure unchanged.
pub fn rule<E, V, S, F>(f: F) -> F
where
    F: FnMut(&E, &EntityView<'_, V, S>, &Context<'_, E, V, S>) -> Verdict,
{
    f
}

/// A [`PruneRule`] that looks only at the entity and its view, not at the
/// [`Context`]: `by_view(|entity, view| ...)`.
pub fn by_view<E, V, S, F>(
    mut f: F,
) -> impl FnMut(&E, &EntityView<'_, V, S>, &Context<'_, E, V, S>) -> Verdict
where
    F: FnMut(&E, &EntityView<'_, V, S>) -> Verdict,
{
    move |entity, view, _| f(entity, view)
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
    refs: &'a (dyn RefState<E, V> + 'a),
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

    /// The owner of `entity` through live component refs, as
    /// [`RefIndex::owner`] sees it. Without refs (a pruner made with
    /// [`Pruner::new`]) every entity is an [`Owner::Orphan`], which is why
    /// every non-empty entity is then a root.
    pub fn owner(&self, entity: &E) -> Owner<'a, E> {
        self.refs.owner(entity).unwrap_or(Owner::Orphan)
    }
}

/// Why an entity was dropped; see [`PruneReport::dropped`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DropReason<E> {
    /// It had no live value. The rule was not asked.
    Empty,
    /// The rule returned [`Verdict::Drop`].
    Rule,
    /// Its owner through a component ref, here, was dropped: the cascade.
    /// For a conflicted entity, every owner was dropped and this is the
    /// first of them, sorted by `E`. Only with refs.
    Owner(E),
    /// It should have an owner, has none, and the
    /// [`orphans`](RefPolicy::orphans) disposition is [`Disposition::Drop`].
    /// Only with refs.
    Orphan,
    /// It has more than one owner, and the
    /// [`conflicted`](RefPolicy::conflicted) disposition is
    /// [`Disposition::Drop`]. Only with refs.
    Conflicted,
}

/// A live ref on a kept entity whose target the prune dropped; see
/// [`PruneReport::dangling`].
///
/// The ref fact is kept: removing it would change the fold of the kept
/// entity. This deliberately departs from Datomic excision, which removes
/// inbound refs; see the [module docs](mod@crate::prune#dangling-refs).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DanglingRef<E> {
    /// The kept entity carrying the ref.
    pub from: E,
    /// The dropped target.
    pub to: E,
    /// Whether the ref is a component ref ([`RefKind::Component`]).
    pub component: bool,
}

/// What a prune keeps and drops.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PruneReport<E> {
    /// Lines observed, including lines that did not decode but whose entity
    /// did (which `PruneFile` keeps with their entity).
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
    /// Every live ref, on a kept entity, to an entity the prune dropped:
    /// one per ref value, by `from` in plan order. The refs are kept. A ref
    /// to an entity with no live value ([`DropReason::Empty`]) or to one
    /// never observed is not listed: the prune did not change what it
    /// points at.
    pub dangling: Vec<DanglingRef<E>>,
    /// Component cycles that no root reaches, each in plan order, ordered
    /// by their first member. Their members are kept, and so is everything
    /// they own. Only with refs.
    pub cycles: Vec<Vec<E>>,
    /// Kept entities whose lines were all kept verbatim, unreduced, because
    /// this schema treats different raw values as one (see the
    /// [conflation guard](mod@crate::prune#the-conflation-guard)), in plan
    /// order. Only facts observed with [`Pruner::observe_raw`] (as
    /// `PruneFile` does) are checked. A conflated entity
    /// that was dropped is listed in [`dropped`](Self::dropped) only.
    pub conflated: Vec<E>,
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

    /// The kept positions and the report.
    #[cfg_attr(not(feature = "io"), allow(dead_code))]
    pub(crate) fn into_parts(self) -> (Vec<K>, PruneReport<E>) {
        (self.kept, self.report)
    }
}

impl<E: Eq + Hash, K: Ord> Plan<E, K> {
    /// Whether the line observed at `at`, on `entity`, is kept.
    pub fn keeps(&self, at: &K, entity: &E) -> bool {
        self.kept_entities.contains(entity) && self.kept.binary_search(at).is_ok()
    }
}

/// The refs of a [`Pruner`] made with [`Pruner::new`]: none. Every entity
/// is an orphan, so every non-empty entity is a root asked of the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NoRefs;

/// What happens to an entity whose ownership is off: an orphan that should
/// have an owner, or a conflicted entity; see [`RefPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Disposition {
    /// Keep it, without asking the rule.
    #[default]
    Keep,
    /// Drop it, without asking the rule.
    Drop,
    /// Ask the rule, like a root.
    AskRule,
}

type EntityPredicate<E> = Box<dyn Fn(&E) -> bool + Send + Sync>;
type AttrPredicate<A> = Box<dyn Fn(A) -> bool + Send + Sync>;

/// How a [`Pruner`] made with [`Pruner::with_refs`] treats component refs
/// and pins; see the [module docs](mod@crate::prune#component-refs).
///
/// `A` is the value type's [`RefSchema::Attr`]. The defaults: nothing
/// expects an owner, nothing pins, and orphans and conflicted entities are
/// kept ([`Disposition::Keep`]).
pub struct RefPolicy<E, A> {
    expects_owner: Option<EntityPredicate<E>>,
    pins: Option<AttrPredicate<A>>,
    orphans: Disposition,
    conflicted: Disposition,
}

impl<E, A> Default for RefPolicy<E, A> {
    fn default() -> Self {
        Self {
            expects_owner: None,
            pins: None,
            orphans: Disposition::Keep,
            conflicted: Disposition::Keep,
        }
    }
}

impl<E, A> fmt::Debug for RefPolicy<E, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RefPolicy")
            .field("expects_owner", &self.expects_owner.is_some())
            .field("pins", &self.pins.is_some())
            .field("orphans", &self.orphans)
            .field("conflicted", &self.conflicted)
            .finish()
    }
}

impl<E, A> RefPolicy<E, A> {
    /// The default policy.
    pub fn new() -> Self {
        Self::default()
    }

    /// Which entities should have an owner, for example sub-entities such
    /// as `|e| matches!(e, Entity::Position(_))`. Such an entity with no
    /// owner gets the [`orphans`](Self::orphans) disposition instead of
    /// being asked of the rule as a root.
    pub fn expects_owner(
        mut self,
        expects_owner: impl Fn(&E) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.expects_owner = Some(Box::new(expects_owner));
        self
    }

    /// Which ref attributes pin: a live ref with such an attribute, on a
    /// kept entity, keeps its target (and, through the cascade, what the
    /// target owns), whatever else would drop it.
    pub fn pins(mut self, pins: impl Fn(A) -> bool + Send + Sync + 'static) -> Self {
        self.pins = Some(Box::new(pins));
        self
    }

    /// What happens to an entity that should have an owner and has none.
    pub fn orphans(mut self, disposition: Disposition) -> Self {
        self.orphans = disposition;
        self
    }

    /// What happens to an entity with more than one owner.
    /// [`Disposition::Drop`] drops it whatever its owners
    /// ([`DropReason::Conflicted`]). [`Disposition::Keep`], or
    /// [`Disposition::AskRule`] when the rule keeps it, keeps it only while
    /// at least one owner is kept: if every owner is dropped, so is the
    /// entity ([`DropReason::Owner`]), as an owned entity would be.
    pub fn conflicted(mut self, disposition: Disposition) -> Self {
        self.conflicted = disposition;
        self
    }
}

/// The refs of a [`Pruner`] made with [`Pruner::with_refs`]: the live
/// component edges, and the [`RefPolicy`].
pub struct Refs<E, V: RefSchema<E>> {
    index: RefIndex<E, V>,
    policy: RefPolicy<E, V::Attr>,
}

impl<E, V: RefSchema<E>> fmt::Debug for Refs<E, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Refs")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

mod sealed {
    use super::{Disposition, Operation, Owner};

    /// What a `Pruner` needs from its refs: `NoRefs` or `Refs`. Sealed.
    pub trait RefState<E, V> {
        /// Observe a known value, in log order.
        fn observe(&mut self, entity: &E, value: &V, operation: Operation);
        /// The owner of `entity`, or `None` without refs.
        fn owner(&self, entity: &E) -> Option<Owner<'_, E>>;
        /// The target of a ref value, whether it is a component ref, and
        /// whether it pins.
        fn edge<'v>(&self, value: &'v V) -> Option<(&'v E, bool, bool)>;
        fn expects_owner(&self, entity: &E) -> bool;
        fn orphans(&self) -> Disposition;
        fn conflicted(&self) -> Disposition;
    }
}

pub(crate) use sealed::RefState;

impl<E, V> RefState<E, V> for NoRefs {
    fn observe(&mut self, _: &E, _: &V, _: Operation) {}

    fn owner(&self, _: &E) -> Option<Owner<'_, E>> {
        None
    }

    fn edge<'v>(&self, _: &'v V) -> Option<(&'v E, bool, bool)> {
        None
    }

    fn expects_owner(&self, _: &E) -> bool {
        false
    }

    fn orphans(&self) -> Disposition {
        Disposition::Keep
    }

    fn conflicted(&self) -> Disposition {
        Disposition::Keep
    }
}

impl<E, V> RefState<E, V> for Refs<E, V>
where
    E: Eq + Hash + Ord + Clone,
    V: RefSchema<E> + Eq + Clone,
{
    fn observe(&mut self, entity: &E, value: &V, operation: Operation) {
        self.index.apply(entity, value, operation);
    }

    fn owner(&self, entity: &E) -> Option<Owner<'_, E>> {
        Some(self.index.owner(entity))
    }

    fn edge<'v>(&self, value: &'v V) -> Option<(&'v E, bool, bool)> {
        let (attr, target) = value.ref_target()?;
        let pins = self.policy.pins.as_ref().is_some_and(|pins| pins(attr));
        Some((target, V::kind(attr) == RefKind::Component, pins))
    }

    fn expects_owner(&self, entity: &E) -> bool {
        self.policy
            .expects_owner
            .as_ref()
            .is_some_and(|expects| expects(entity))
    }

    fn orphans(&self) -> Disposition {
        self.policy.orphans
    }

    fn conflicted(&self) -> Disposition {
        self.policy.conflicted
    }
}

/// The positions of one value's lines on one entity.
#[derive(Debug, Clone)]
struct Group<K> {
    /// F, while the value is live.
    first: Option<K>,
    /// L, while the value is live.
    last: Option<K>,
    /// Every line, for [`Retention::AllLines`].
    all: Vec<K>,
    /// The raw JSON of the assert that made the value live, while it is,
    /// for the conflation guard; only from [`Pruner::observe_raw`].
    representative: Option<JsonValue>,
    /// Whether the value was ever asserted: a conflated entity holds the
    /// targets of every ref it ever asserted.
    asserted: bool,
}

/// The positions of one entity's lines, by group id.
#[derive(Debug, Clone)]
struct Lines<K> {
    groups: Vec<Group<K>>,
    /// The asserts seen: mirrors the `LiveSet`'s `seq` counter.
    asserts: u64,
    /// Whether two different raw values were treated as one, or a line of
    /// the entity could not be read: see the
    /// [conflation guard](mod@crate::prune#the-conflation-guard).
    conflated: bool,
    /// Lines of the entity that could not be decoded, kept with it.
    unreadable: Vec<K>,
}

impl<K> Lines<K> {
    /// Every line of the entity.
    fn all(&self) -> impl Iterator<Item = &K> + '_ {
        self.groups
            .iter()
            .flat_map(|g| g.all.iter())
            .chain(&self.unreadable)
    }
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
    refs: R,
}

impl<E, V, S, K, R> fmt::Debug for Pruner<E, V, S, K, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pruner")
            .field("entities", &self.entities.len())
            .field("lines", &self.observed)
            .finish_non_exhaustive()
    }
}

impl<E, V, S, K, R> Pruner<E, V, S, K, R> {
    fn with(refs: R) -> Self {
        Self {
            index: HashMap::new(),
            entities: Vec::new(),
            cores: Vec::new(),
            lines: Vec::new(),
            observed: 0,
            unknown_tags: BTreeSet::new(),
            last: None,
            refs,
        }
    }
}

impl<E, V, S, K> Default for Pruner<E, V, S, K> {
    fn default() -> Self {
        Self::with(NoRefs)
    }
}

impl<E, V, S, K> Pruner<E, V, S, K> {
    /// A pruner that has observed nothing, without refs: every non-empty
    /// entity is a root, decided by the rule.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<E, V: RefSchema<E>, S, K> Pruner<E, V, S, K, Refs<E, V>> {
    /// A pruner that has observed nothing, with component refs and pins
    /// under `policy`: owned entities follow their owner, and only roots
    /// are asked of the rule. See the
    /// [module docs](mod@crate::prune#component-refs).
    pub fn with_refs(policy: RefPolicy<E, V::Attr>) -> Self {
        Self::with(Refs {
            index: RefIndex::default(),
            policy,
        })
    }
}

impl<E, V, S, K, R> Pruner<E, V, S, K, R>
where
    E: Eq + Hash + Clone,
    V: Eq + Clone,
    S: Clone,
    K: Ord + Clone,
    R: RefState<E, V>,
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
            None,
        );
    }

    /// Observe the [`OpenFact`] at position `at`, in log order. An
    /// [`Attr::Unknown`] value is reduced like a known one, and its `t` is
    /// listed in [`PruneReport::unknown_tags`].
    ///
    /// Without the raw JSON there is no conflation guard; prefer
    /// [`observe_raw`](Self::observe_raw) when the lines come from a stream
    /// that newer writers may write.
    pub fn observe_open(&mut self, at: K, fact: &OpenFact<E, V, S>) {
        self.observe_attr(at, fact, fact.value(), None);
    }

    /// Observe a fact whose value is still raw JSON at position `at`, in log
    /// order: decode the value as an [`Attr`], as an [`OpenFact`] would, and
    /// observe it with the [conflation
    /// guard](mod@crate::prune#the-conflation-guard), which compares the
    /// raw JSON of values the schema treats as equal. This is what
    /// `PruneFile` (`io` feature) uses.
    ///
    /// # Errors
    ///
    /// The value does not decode as an [`Attr`] (see its
    /// [classification](Attr#classification)); nothing is observed then.
    pub fn observe_raw(&mut self, at: K, fact: &Fact<E, JsonValue, S>) -> serde_json::Result<()>
    where
        V: DeserializeOwned,
    {
        let attr = Attr::<V>::deserialize(fact.value())?;
        self.observe_attr(at, fact, &attr, Some(fact.value()));
        Ok(())
    }

    fn observe_attr<T>(
        &mut self,
        at: K,
        fact: &Fact<E, T, S>,
        attr: &Attr<V>,
        json: Option<&JsonValue>,
    ) {
        let value = match attr {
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
            json,
        );
    }

    /// Note a line that does not decode as a fact but whose entity does, at
    /// position `at`: the entity is treated as conflated, so it is kept
    /// whole (this line included) or dropped whole.
    #[cfg_attr(not(feature = "io"), allow(dead_code))]
    pub(crate) fn observe_unreadable(&mut self, at: K, entity: &E) {
        self.advance(&at);
        let id = self.slot(entity);
        let lines = &mut self.lines[id];
        lines.conflated = true;
        lines.unreadable.push(at);
    }

    /// Count a line at `at`, checking that positions increase.
    fn advance(&mut self, at: &K) {
        debug_assert!(
            self.last.as_ref().is_none_or(|last| last < at),
            "positions must be strictly increasing in log order"
        );
        self.last = Some(at.clone());
        self.observed += 1;
    }

    /// The id of `entity`, adding it if it is new.
    fn slot(&mut self, entity: &E) -> usize {
        if let Some(&id) = self.index.get(entity) {
            return id;
        }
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
            conflated: false,
            unreadable: Vec::new(),
        });
        id
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_parts(
        &mut self,
        at: K,
        entity: &E,
        value: AttrRef<'_, V>,
        timestamp: DateTime<Utc>,
        source: &S,
        operation: Operation,
        json: Option<&JsonValue>,
    ) {
        self.advance(&at);
        // Refs inside unknown attributes are invisible, as for `RefIndex`.
        if let AttrRef::Known(known) = value {
            self.refs.observe(entity, known, operation);
        }

        let id = self.slot(entity);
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
                    representative: None,
                    asserted: false,
                });
                core.values.len() - 1
            }
        };
        let group = &mut lines.groups[group_id];
        // The conflation guard: a line the schema matches with the live
        // value, but whose raw JSON differs from the one that made it live.
        let differs = |group: &Group<K>| match (json, &group.representative) {
            (Some(json), Some(representative)) => json != representative,
            _ => false,
        };

        match operation {
            Operation::Assert => {
                group.asserted = true;
                // The `seq` this assert takes in the set: `LiveSet::assert`
                // gives every assert, new or redundant, the next `seq`
                // (see `Stamp`), so counting asserts here mirrors it.
                let seq = lines.asserts;
                lines.asserts += 1;
                match core.live.assert(group_id, timestamp, source.clone()) {
                    Asserted::New => {
                        group.first = Some(at.clone());
                        group.last = Some(at.clone());
                        group.representative = json.cloned();
                    }
                    Asserted::Redundant => {
                        lines.conflated |= differs(group);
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
                    lines.conflated |= differs(group);
                    group.first = None;
                    group.last = None;
                    group.representative = None;
                }
            }
        }
        group.all.push(at);
    }

    /// Decide every entity and plan which lines to keep.
    ///
    /// Entities with no live value are dropped as [`DropReason::Empty`]
    /// without asking `rule`; `rule` decides the roots, in
    /// [plan order](mod@crate::prune#plan-order), and with refs the cascade
    /// and pins decide the rest (see
    /// [component refs](mod@crate::prune#component-refs)). A kept entity
    /// keeps, per value, the lines its [`PruneRule::retention`] asks for.
    pub fn plan<P: PruneRule<E, V, S>>(&self, mut rule: P) -> Plan<E, K> {
        let ctx = Context {
            index: &self.index,
            cores: &self.cores,
            refs: &self.refs,
        };
        // Plan order: by each entity's first would-be-kept line, which a
        // re-prune preserves; an empty entity by its first line. Each line
        // belongs to one entity, so no two keys are equal.
        let mut keyed: Vec<(&K, usize)> = (0..self.entities.len())
            .map(|id| (self.order_key(id, &rule), id))
            .collect();
        keyed.sort_by(|a, b| a.0.cmp(b.0));
        let order: Vec<usize> = keyed.into_iter().map(|(_, id)| id).collect();

        // Who owns whom, and the direct decisions: the rule is asked about
        // roots (and `AskRule` dispositions), in plan order, and only once.
        let class: Vec<Class> = (0..self.entities.len())
            .map(|id| self.classify(id))
            .collect();
        let mut children = vec![Vec::new(); self.entities.len()];
        for (id, class) in class.iter().enumerate() {
            match class {
                Class::Owned(owner) => children[*owner].push(id),
                Class::Conflicted(owners) => owners.iter().for_each(|o| children[*o].push(id)),
                Class::Empty | Class::Orphan { .. } => {}
            }
        }
        let mut direct = vec![State::Undecided; self.entities.len()];
        for &id in &order {
            let (disposition, reason) = match &class[id] {
                Class::Empty => {
                    direct[id] = State::Drop(DropReason::Empty);
                    continue;
                }
                Class::Owned(_) => continue,
                Class::Orphan { expects: false } => (Disposition::AskRule, DropReason::Rule),
                Class::Orphan { expects: true } => (self.refs.orphans(), DropReason::Orphan),
                Class::Conflicted(_) => (self.refs.conflicted(), DropReason::Conflicted),
            };
            direct[id] = match disposition {
                Disposition::Keep => State::Keep,
                Disposition::Drop => State::Drop(reason),
                // Only a conflated entity has no live value here: the rule
                // cannot judge it, so it is kept.
                Disposition::AskRule if self.cores[id].live.is_empty() => State::Keep,
                Disposition::AskRule => {
                    let view = EntityView {
                        core: &self.cores[id],
                    };
                    match rule.verdict(&self.entities[id], &view, &ctx) {
                        Verdict::Keep => State::Keep,
                        Verdict::Drop => State::Drop(DropReason::Rule),
                    }
                }
            };
        }

        let mut rank = vec![0; self.entities.len()];
        for (r, &id) in order.iter().enumerate() {
            rank[id] = r;
        }

        // The cascade and cycles. Members of a component cycle that no
        // decided owner reaches are held kept, and the cascade runs again
        // to decide what hangs off them.
        let mut held = vec![false; self.entities.len()];
        let mut found: Vec<Vec<usize>> = Vec::new();
        let mut state = loop {
            let state = self.cascade(&class, &direct, &children, &held);
            let undecided: Vec<usize> = order
                .iter()
                .copied()
                .filter(|&id| state[id] == State::Undecided)
                .collect();
            if undecided.is_empty() {
                break state;
            }
            // Every undecided entity hangs off a cycle of undecided ones.
            let cycles = self.cycles(&rank, &undecided, &children);
            debug_assert!(!cycles.is_empty(), "undecided entities without a cycle");
            if cycles.is_empty() {
                undecided.iter().for_each(|&id| held[id] = true);
            }
            for &member in cycles.iter().flatten() {
                held[member] = true;
            }
            found.extend(cycles);
        };

        // Pins and conflated holds, to a fixpoint, by a worklist: a kept
        // entity keeps what it holds, and what that owns, which may hold
        // more. Every step only turns a dropped entity into a kept one, so
        // this terminates, and (the cascade being monotone) it gives what
        // re-running the cascade with the held entities would.
        let mut queue: Vec<usize> = (0..self.entities.len())
            .filter(|&id| state[id] == State::Keep)
            .collect();
        while let Some(id) = queue.pop() {
            let held: Vec<usize> = self
                .holds(id)
                .filter_map(|target| self.index.get(target).copied())
                .collect();
            for target in held {
                if state[target].is_dropped_live() {
                    revive(target, &class, &direct, &children, &mut state, &mut queue);
                }
            }
        }
        found.sort_by_key(|cycle| rank[cycle[0]]);
        let cycles: Vec<Vec<E>> = found
            .into_iter()
            .map(|cycle| {
                cycle
                    .into_iter()
                    .map(|m| self.entities[m].clone())
                    .collect()
            })
            .collect();

        let mut kept = Vec::new();
        let mut kept_entities = HashSet::new();
        let mut dropped = Vec::new();
        let mut dangling = Vec::new();
        let mut conflated = Vec::new();
        for &id in &order {
            let entity = &self.entities[id];
            let core = &self.cores[id];
            if let State::Drop(reason) = &state[id] {
                dropped.push((entity.clone(), reason.clone()));
                continue;
            }
            for (target, component, _) in self.live_refs(id) {
                let dropped_target = self
                    .index
                    .get(target)
                    .is_some_and(|&t| state[t].is_dropped_live());
                if dropped_target {
                    dangling.push(DanglingRef {
                        from: entity.clone(),
                        to: target.clone(),
                        component,
                    });
                }
            }
            kept_entities.insert(entity.clone());
            let lines = &self.lines[id];
            if lines.conflated {
                // The reduction is unsafe here: keep every line verbatim.
                conflated.push(entity.clone());
                kept.extend(lines.all().cloned());
                continue;
            }
            for (value, group) in core.values.iter().zip(&lines.groups) {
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
            dangling,
            cycles,
            conflated,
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
    /// the first line of an [`Retention::AllLines`] group is kept. A
    /// conflated entity keeps all its lines, so its first line.
    fn order_key<P: PruneRule<E, V, S>>(&self, id: usize, rule: &P) -> &K {
        let core = &self.cores[id];
        let groups = &self.lines[id].groups;
        let key = if core.live.is_empty() || self.lines[id].conflated {
            self.lines[id].all().min()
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

    /// How entity `id` is decided.
    fn classify(&self, id: usize) -> Class {
        // A conflated entity may look empty only under this schema.
        if self.cores[id].live.is_empty() && !self.lines[id].conflated {
            return Class::Empty;
        }
        let entity = &self.entities[id];
        let orphan = Class::Orphan {
            expects: self.refs.expects_owner(entity),
        };
        match self.refs.owner(entity) {
            None | Some(Owner::Orphan) => orphan,
            // An owner has a live edge, so it was observed.
            Some(Owner::One(owner)) => self.index.get(owner).map_or(orphan, |&o| Class::Owned(o)),
            Some(Owner::Conflicted(owners)) => Class::Conflicted(
                owners
                    .into_iter()
                    .filter_map(|o| self.index.get(o).copied())
                    .collect(),
            ),
        }
    }

    /// The target, componentness and pinning of every live ref value of
    /// entity `id`, in first-assert order.
    fn live_refs(&self, id: usize) -> impl Iterator<Item = (&E, bool, bool)> + '_ {
        let core = &self.cores[id];
        core.live
            .iter()
            .filter_map(move |live| match &core.values[live.value] {
                Attr::Known(value) => self.refs.edge(value),
                Attr::Unknown(_) => None,
            })
    }

    /// What kept entity `id` keeps besides what it owns: the targets of its
    /// live pinning refs, and, if it is conflated, the targets of every ref
    /// value it ever asserted (a finer schema may still see them live).
    fn holds(&self, id: usize) -> impl Iterator<Item = &E> + '_ {
        let pins = self
            .live_refs(id)
            .filter(|(_, _, pins)| *pins)
            .map(|(target, _, _)| target);
        let core = &self.cores[id];
        let lines = &self.lines[id];
        let conflated = core
            .values
            .iter()
            .zip(&lines.groups)
            .filter(move |(_, group)| lines.conflated && group.asserted)
            .filter_map(move |(value, _)| match value {
                Attr::Known(value) => self.refs.edge(value).map(|(target, _, _)| target),
                Attr::Unknown(_) => None,
            });
        pins.chain(conflated)
    }

    /// Propagate the direct decisions down component refs: an owned entity
    /// follows its owner; a conflicted one that its disposition (or the
    /// rule) keeps is kept if an owner is kept and dropped if all are.
    /// `held` entities (pinned targets and cycle members) are kept.
    ///
    /// Every step is monotone (more kept owners or held entities never
    /// drop anything), which makes the fixpoint in `plan` well defined
    /// and a re-prune decide the same.
    ///
    /// Entities no decided owner reaches (component cycles and what hangs
    /// off them) are left undecided.
    fn cascade(
        &self,
        class: &[Class],
        direct: &[State<E>],
        children: &[Vec<usize>],
        held: &[bool],
    ) -> Vec<State<E>> {
        let mut state = vec![State::Undecided; class.len()];
        let mut queue = Vec::new();
        for (id, class) in class.iter().enumerate() {
            state[id] = match class {
                _ if held[id] => State::Keep,
                Class::Owned(_) => continue,
                // A kept conflicted entity still needs a kept owner; a
                // dropped one is dropped whatever its owners.
                Class::Conflicted(_) if direct[id] == State::Keep => continue,
                Class::Empty | Class::Orphan { .. } | Class::Conflicted(_) => direct[id].clone(),
            };
            queue.push(id);
        }
        while let Some(decided) = queue.pop() {
            for &child in &children[decided] {
                if state[child] != State::Undecided {
                    continue;
                }
                let next = match &class[child] {
                    Class::Owned(owner) => match state[*owner] {
                        State::Keep => State::Keep,
                        State::Drop(_) => {
                            State::Drop(DropReason::Owner(self.entities[*owner].clone()))
                        }
                        State::Undecided => continue,
                    },
                    Class::Conflicted(owners) => {
                        if owners.iter().any(|o| state[*o] == State::Keep) {
                            State::Keep
                        } else if owners.iter().all(|o| matches!(state[*o], State::Drop(_))) {
                            // Owners are sorted by `E`.
                            State::Drop(DropReason::Owner(self.entities[owners[0]].clone()))
                        } else {
                            continue;
                        }
                    }
                    Class::Empty | Class::Orphan { .. } => continue,
                };
                state[child] = next;
                queue.push(child);
            }
        }
        state
    }

    /// The component cycles among the `undecided` entities: their strongly
    /// connected components with a cycle (more than one member, or a
    /// self-loop), each in plan order, ordered by their first member.
    ///
    /// Tarjan's algorithm, iterative so a long chain of owners cannot
    /// overflow the stack: linear in the undecided entities and their
    /// component refs.
    fn cycles(
        &self,
        rank: &[usize],
        undecided: &[usize],
        children: &[Vec<usize>],
    ) -> Vec<Vec<usize>> {
        const UNSEEN: usize = usize::MAX;
        let n = self.entities.len();
        let mut in_scope = vec![false; n];
        undecided.iter().for_each(|&id| in_scope[id] = true);
        let mut index = vec![UNSEEN; n];
        let mut low = vec![0; n];
        let mut on_stack = vec![false; n];
        let mut stack = Vec::new();
        let mut next = 0;
        let mut cycles = Vec::new();

        for &root in undecided {
            if index[root] != UNSEEN {
                continue;
            }
            // (entity, how many of its children were looked at)
            let mut work = vec![(root, 0)];
            index[root] = next;
            low[root] = next;
            next += 1;
            stack.push(root);
            on_stack[root] = true;
            while let Some(&mut (id, ref mut seen)) = work.last_mut() {
                if let Some(&child) = children[id].get(*seen) {
                    *seen += 1;
                    if !in_scope[child] {
                        continue;
                    }
                    if index[child] == UNSEEN {
                        index[child] = next;
                        low[child] = next;
                        next += 1;
                        stack.push(child);
                        on_stack[child] = true;
                        work.push((child, 0));
                    } else if on_stack[child] {
                        low[id] = low[id].min(index[child]);
                    }
                    continue;
                }
                work.pop();
                if let Some(&(parent, _)) = work.last() {
                    low[parent] = low[parent].min(low[id]);
                }
                if low[id] != index[id] {
                    continue;
                }
                let mut members = Vec::new();
                loop {
                    let member = stack.pop().expect("the component is on the stack");
                    on_stack[member] = false;
                    members.push(member);
                    if member == id {
                        break;
                    }
                }
                if members.len() > 1 || children[id].contains(&id) {
                    members.sort_by_key(|&m| rank[m]);
                    cycles.push(members);
                }
            }
        }
        cycles.sort_by_key(|cycle| rank[cycle[0]]);
        cycles
    }
}

/// Keep the dropped entity `id`, and propagate down component refs what
/// the cascade would: an owned entity follows it, and a conflicted one its
/// disposition keeps now has a kept owner. Every entity kept is queued.
fn revive<E>(
    id: usize,
    class: &[Class],
    direct: &[State<E>],
    children: &[Vec<usize>],
    state: &mut [State<E>],
    queue: &mut Vec<usize>,
) where
    E: PartialEq,
{
    state[id] = State::Keep;
    queue.push(id);
    let mut stack = vec![id];
    while let Some(owner) = stack.pop() {
        for &child in &children[owner] {
            if !matches!(state[child], State::Drop(_)) {
                continue;
            }
            let follows = match &class[child] {
                Class::Owned(_) => true,
                Class::Conflicted(_) => direct[child] == State::Keep,
                Class::Empty | Class::Orphan { .. } => false,
            };
            if follows {
                state[child] = State::Keep;
                queue.push(child);
                stack.push(child);
            }
        }
    }
}

/// How an entity is decided; see [`Pruner::plan`].
#[derive(Debug, Clone)]
enum Class {
    /// No live value: dropped.
    Empty,
    /// Owned by this one entity: follows it.
    Owned(usize),
    /// Owned by these entities, sorted by `E`.
    Conflicted(Vec<usize>),
    /// No owner: a root unless it `expects` one.
    Orphan { expects: bool },
}

/// An entity's decision while planning.
#[derive(Debug, Clone, PartialEq, Eq)]
enum State<E> {
    Undecided,
    Keep,
    Drop(DropReason<E>),
}

impl<E> State<E> {
    /// Dropped, though it had a live value: what a ref can dangle to.
    fn is_dropped_live(&self) -> bool {
        matches!(self, State::Drop(reason) if !matches!(reason, DropReason::Empty))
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
    prune_slice(Pruner::new(), facts, rule)
}

/// [`prune`] with component refs and pins under `policy`; see
/// [`Pruner::with_refs`].
pub fn prune_with_refs<'a, E, V, S, P>(
    facts: &'a [OpenFact<E, V, S>],
    policy: RefPolicy<E, V::Attr>,
    rule: P,
) -> (PrunedFacts<'a, OpenFact<E, V, S>>, PruneReport<E>)
where
    E: Eq + Hash + Ord + Clone,
    V: RefSchema<E> + Eq + Clone,
    S: Clone,
    P: PruneRule<E, V, S>,
{
    prune_slice(Pruner::with_refs(policy), facts, rule)
}

fn prune_slice<'a, E, V, S, R, P>(
    mut pruner: Pruner<E, V, S, usize, R>,
    facts: &'a [OpenFact<E, V, S>],
    rule: P,
) -> (PrunedFacts<'a, OpenFact<E, V, S>>, PruneReport<E>)
where
    E: Eq + Hash + Clone,
    V: Eq + Clone,
    S: Clone,
    R: RefState<E, V>,
    P: PruneRule<E, V, S>,
{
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

    #[test]
    fn rule_and_by_view_need_no_annotations() {
        let facts = vec![a(1, known(1), 0), a(2, known(2), 1), a(2, known(3), 2)];
        let (out, report) = prune(
            &facts,
            by_view(|_, view| {
                if view.len() == 1 {
                    Verdict::Keep
                } else {
                    Verdict::Drop
                }
            }),
        );
        assert_eq!(out.collect::<Vec<_>>(), vec![&facts[0]]);
        assert_eq!(report.dropped, vec![(2, DropReason::Rule)]);

        let mut asked = 0;
        let (out, _) = prune(
            &facts,
            rule(|_, _, ctx| {
                asked += 1;
                assert_eq!(ctx.owner(&1), Owner::Orphan);
                Verdict::Keep
            }),
        );
        assert_eq!(out.len(), 3);
        assert_eq!(asked, 2);
    }

    #[test]
    fn without_refs_every_entity_is_an_orphan_root() {
        let facts = vec![a(1, known(1), 0), a(2, known(2), 1)];
        let mut asked = Vec::new();
        plan_of(&facts, |e: &u8, _: &View<'_>, ctx: &Ctx<'_>| {
            assert_eq!(ctx.owner(e), Owner::Orphan);
            asked.push(*e);
            Verdict::Keep
        });
        assert_eq!(asked, vec![1, 2]);
    }

    mod conflation {
        use super::*;
        use serde::{Deserialize, Serialize};

        /// A schema that has not heard of the `extra` field a newer writer
        /// adds, and ignores it.
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(tag = "t", content = "v")]
        enum Cue {
            At { x: u8 },
        }

        type Raw = Fact<u8, JsonValue, u8>;
        type CView<'a> = EntityView<'a, Cue, u8>;
        type CCtx<'a> = Context<'a, u8, Cue, u8>;

        fn cue(x: u8, extra: Option<u8>) -> JsonValue {
            match extra {
                None => json!({"t": "At", "v": {"x": x}}),
                Some(extra) => json!({"t": "At", "v": {"x": x, "extra": extra}}),
            }
        }

        fn ra(e: u8, v: JsonValue, at: i64) -> Raw {
            Fact::new(e, v, t(at), 0, Operation::Assert)
        }

        fn rr(e: u8, v: JsonValue, at: i64) -> Raw {
            Fact::new(e, v, t(at), 0, Operation::Retract)
        }

        /// Plan raw facts with a rule that keeps everything if `keep`:
        /// the kept indices, the report, and whom the rule was asked about.
        fn plan_raw(facts: &[Raw], keep: bool) -> (Vec<usize>, PruneReport<u8>, Vec<u8>) {
            let mut pruner = Pruner::new();
            for (i, fact) in facts.iter().enumerate() {
                pruner.observe_raw(i, fact).unwrap();
            }
            let mut asked = Vec::new();
            let plan = pruner.plan(|e: &u8, view: &CView<'_>, _: &CCtx<'_>| {
                assert!(!view.is_empty(), "asked about empty entity {e}");
                asked.push(*e);
                if keep {
                    Verdict::Keep
                } else {
                    Verdict::Drop
                }
            });
            (plan.kept().to_vec(), plan.into_report(), asked)
        }

        #[test]
        fn a_retract_equal_only_under_the_old_schema_keeps_the_entity_verbatim() {
            // A newer reader sees {x:1, extra:2} still live.
            let facts = vec![ra(1, cue(1, Some(2)), 0), rr(1, cue(1, None), 1)];
            let (kept, report, asked) = plan_raw(&facts, true);
            assert_eq!(kept, vec![0, 1]);
            assert_eq!(report.conflated, vec![1]);
            assert!(report.dropped.is_empty());
            // Empty under the old schema: the rule cannot judge it.
            assert!(asked.is_empty());
        }

        /// 1 re-asserts with another extra field; 2 re-asserts the same JSON.
        fn redundant() -> Vec<Raw> {
            vec![
                ra(1, cue(1, Some(2)), 0),
                ra(1, cue(1, Some(3)), 1),
                ra(2, cue(5, Some(0)), 5),
                ra(2, cue(5, Some(0)), 1),
            ]
        }

        #[test]
        fn a_redundant_reassert_with_another_extra_field_conflates_only_its_entity() {
            let (kept, report, asked) = plan_raw(&redundant(), true);
            // 2's backdated re-assert is reduced away as usual.
            assert_eq!(kept, vec![0, 1, 2]);
            assert_eq!(report.conflated, vec![1]);
            assert_eq!(asked, vec![1, 2]);
        }

        #[test]
        fn identical_json_is_not_conflated_and_is_reduced() {
            let facts = vec![
                ra(1, cue(1, Some(2)), 5),
                ra(1, cue(1, Some(2)), 1),
                // A no-op retract, whatever its JSON.
                rr(1, cue(2, Some(0)), 2),
                ra(1, cue(3, None), 3),
                rr(1, cue(3, None), 4),
            ];
            let (kept, report, _) = plan_raw(&facts, true);
            assert_eq!(kept, vec![0]);
            assert!(report.conflated.is_empty());
        }

        #[test]
        fn a_reprune_keeps_a_conflated_entity_and_decides_the_same() {
            let facts = redundant();
            let (kept, first, _) = plan_raw(&facts, true);
            let out: Vec<Raw> = kept.iter().map(|&i| facts[i].clone()).collect();
            let (again, second, _) = plan_raw(&out, true);
            assert_eq!(again, (0..out.len()).collect::<Vec<_>>());
            assert_eq!(second.conflated, first.conflated);
            assert!(second.dropped.is_empty());
        }

        #[test]
        fn a_conflated_entity_the_rule_drops_is_dropped_whole() {
            let (kept, report, _) = plan_raw(&redundant(), false);
            assert!(kept.is_empty());
            assert_eq!(
                report.dropped,
                vec![(1, DropReason::Rule), (2, DropReason::Rule)]
            );
            assert!(report.conflated.is_empty());
        }

        #[test]
        fn observe_raw_rejects_a_malformed_attribute_and_lists_unknown_tags() {
            let mut pruner = Pruner::<u8, Cue, u8, usize>::new();
            assert!(pruner.observe_raw(0, &ra(1, json!(5), 0)).is_err());
            pruner
                .observe_raw(1, &ra(1, json!({"t": "Rating", "v": 5}), 0))
                .unwrap();
            let report = pruner
                .plan(|_: &u8, _: &CView<'_>, _: &CCtx<'_>| Verdict::Keep)
                .into_report();
            assert_eq!(report.unknown_tags, BTreeSet::from(["Rating".to_owned()]));
            // The malformed line was not observed.
            assert_eq!(report.lines, 1);
        }
    }

    mod with_refs {
        use super::*;
        use serde::{Deserialize, Serialize};

        /// Data, a component ref, a plain ref, a pinning plain ref, and a
        /// struct whose schema ignores the fields it does not know.
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(tag = "t", content = "v")]
        pub(in super::super) enum Val {
            N(u8),
            Part(u8),
            Link(u8),
            Pin(u8),
            S { x: u8 },
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub(in super::super) enum RAttr {
            Part,
            Link,
            Pin,
        }

        impl RefSchema<u8> for Val {
            type Attr = RAttr;
            const REF_TAGS: &'static [&'static str] = &["Part", "Link", "Pin"];

            fn ref_target(&self) -> Option<(RAttr, &u8)> {
                match self {
                    Val::N(_) | Val::S { .. } => None,
                    Val::Part(e) => Some((RAttr::Part, e)),
                    Val::Link(e) => Some((RAttr::Link, e)),
                    Val::Pin(e) => Some((RAttr::Pin, e)),
                }
            }

            fn kind(attr: RAttr) -> RefKind {
                match attr {
                    RAttr::Part => RefKind::Component,
                    RAttr::Link | RAttr::Pin => RefKind::Ref,
                }
            }
        }

        pub(in super::super) type RF = OpenFact<u8, Val, u8>;
        pub(in super::super) type RView<'a> = EntityView<'a, Val, u8>;
        pub(in super::super) type RCtx<'a> = Context<'a, u8, Val, u8>;
        type Policy = RefPolicy<u8, RAttr>;

        fn ra(e: u8, v: Val, at: i64) -> RF {
            Fact::new(e, Attr::Known(v), t(at), 0, Operation::Assert)
        }

        fn rr(e: u8, v: Val, at: i64) -> RF {
            Fact::new(e, Attr::Known(v), t(at), 0, Operation::Retract)
        }

        fn pins() -> Policy {
            RefPolicy::new().pins(|attr| attr == RAttr::Pin)
        }

        /// Plan `facts` with `policy`, asking a rule that keeps the
        /// entities in `keep`: the kept indices, the report, and whom the
        /// rule was asked about.
        fn plan_refs(
            facts: &[RF],
            policy: Policy,
            keep: &[u8],
        ) -> (Vec<usize>, PruneReport<u8>, Vec<u8>) {
            let mut asked = Vec::new();
            let mut pruner = Pruner::with_refs(policy);
            for (i, fact) in facts.iter().enumerate() {
                pruner.observe_open(i, fact);
            }
            let plan = pruner.plan(|e: &u8, view: &RView<'_>, _: &RCtx<'_>| {
                assert!(!view.is_empty(), "asked about empty entity {e}");
                asked.push(*e);
                if keep.contains(e) {
                    Verdict::Keep
                } else {
                    Verdict::Drop
                }
            });
            (plan.kept().to_vec(), plan.into_report(), asked)
        }

        /// A track (1) owns a position (2), which owns a marker (3).
        fn family() -> Vec<RF> {
            vec![
                ra(3, Val::N(0), 0),
                ra(2, Val::N(0), 1),
                ra(2, Val::Part(3), 2),
                ra(1, Val::N(0), 3),
                ra(1, Val::Part(2), 4),
            ]
        }

        #[test]
        fn a_dropped_root_drops_its_children_and_grandchildren() {
            let (kept, report, asked) = plan_refs(&family(), Policy::new(), &[]);
            assert_eq!(asked, vec![1]);
            assert!(kept.is_empty());
            assert_eq!(
                report.dropped,
                vec![
                    (3, DropReason::Owner(2)),
                    (2, DropReason::Owner(1)),
                    (1, DropReason::Rule)
                ]
            );
            assert!(report.dangling.is_empty());
        }

        #[test]
        fn a_kept_parent_keeps_its_children_without_asking_about_them() {
            let mut asked = Vec::new();
            let mut pruner = Pruner::with_refs(Policy::new());
            for (i, fact) in family().iter().enumerate() {
                pruner.observe_open(i, fact);
            }
            let plan = pruner.plan(|e: &u8, _: &RView<'_>, ctx: &RCtx<'_>| {
                asked.push(*e);
                assert_eq!(ctx.owner(e), Owner::Orphan);
                assert_eq!(ctx.owner(&2), Owner::One(&1));
                assert_eq!(ctx.owner(&3), Owner::One(&2));
                Verdict::Keep
            });
            assert_eq!(asked, vec![1]);
            assert_eq!(plan.kept(), &[0, 1, 2, 3, 4]);
            assert!(plan.report().dropped.is_empty());
        }

        #[test]
        fn orphans_are_kept_by_default_dropped_or_asked_by_disposition() {
            let facts = vec![ra(1, Val::N(0), 0), ra(5, Val::N(0), 1)];
            let expects = || Policy::new().expects_owner(|e: &u8| *e >= 5);

            let (kept, report, asked) = plan_refs(&facts, expects(), &[]);
            assert_eq!((kept, asked), (vec![1], vec![1]));
            assert_eq!(report.dropped, vec![(1, DropReason::Rule)]);

            let drop = expects().orphans(Disposition::Drop);
            let (kept, report, asked) = plan_refs(&facts, drop, &[]);
            assert_eq!((kept, asked), (vec![], vec![1]));
            assert_eq!(
                report.dropped,
                vec![(1, DropReason::Rule), (5, DropReason::Orphan)]
            );

            let ask = expects().orphans(Disposition::AskRule);
            let (kept, report, asked) = plan_refs(&facts, ask, &[5]);
            assert_eq!((kept, asked), (vec![1], vec![1, 5]));
            assert_eq!(report.dropped, vec![(1, DropReason::Rule)]);

            // Without `expects_owner`, an orphan is a root.
            let (_, _, asked) = plan_refs(&facts, Policy::new(), &[]);
            assert_eq!(asked, vec![1, 5]);
        }

        /// A child (10) owned by both 1 and 2.
        fn conflict() -> Vec<RF> {
            vec![
                ra(10, Val::N(0), 0),
                ra(1, Val::Part(10), 1),
                ra(2, Val::Part(10), 2),
            ]
        }

        #[test]
        fn a_conflicted_child_is_kept_by_default_without_asking() {
            let (kept, report, asked) = plan_refs(&conflict(), Policy::new(), &[2]);
            assert_eq!(asked, vec![1, 2]);
            assert_eq!(kept, vec![0, 2]);
            assert_eq!(report.dropped, vec![(1, DropReason::Rule)]);
            assert!(report.dangling.is_empty());
        }

        #[test]
        fn a_conflicted_child_is_dropped_or_asked_by_disposition() {
            let drop = Policy::new().conflicted(Disposition::Drop);
            let (kept, report, asked) = plan_refs(&conflict(), drop, &[2]);
            assert_eq!(asked, vec![1, 2]);
            assert_eq!(kept, vec![2]);
            assert_eq!(
                report.dropped,
                vec![(10, DropReason::Conflicted), (1, DropReason::Rule)]
            );
            // The kept owner's component ref is kept, and dangles.
            assert_eq!(
                report.dangling,
                vec![DanglingRef {
                    from: 2,
                    to: 10,
                    component: true
                }]
            );

            let ask = Policy::new().conflicted(Disposition::AskRule);
            let (kept, report, asked) = plan_refs(&conflict(), ask, &[2]);
            assert_eq!(asked, vec![10, 1, 2]);
            assert_eq!(kept, vec![2]);
            assert_eq!(report.dropped[0], (10, DropReason::Rule));
        }

        #[test]
        fn a_conflicted_child_of_only_dropped_owners_is_dropped() {
            let (kept, report, _) = plan_refs(&conflict(), Policy::new(), &[]);
            assert!(kept.is_empty());
            assert_eq!(
                report.dropped,
                vec![
                    (10, DropReason::Owner(1)),
                    (1, DropReason::Rule),
                    (2, DropReason::Rule)
                ]
            );
        }

        #[test]
        fn a_conflicted_drop_is_dropped_whatever_its_owners_and_a_reprune_agrees() {
            // 0 owns itself and, with 3, the conflicted 2, which pins 3.
            let facts = vec![
                ra(0, Val::Part(0), 0),
                ra(3, Val::Part(2), 1),
                ra(0, Val::Part(2), 2),
                rr(0, Val::N(0), 3),
                ra(2, Val::Pin(3), 4),
            ];
            let policy = || {
                pins()
                    .expects_owner(|e: &u8| *e >= 2)
                    .orphans(Disposition::Drop)
                    .conflicted(Disposition::Drop)
            };
            let (kept, report, asked) = plan_refs(&facts, policy(), &[]);
            assert!(asked.is_empty());
            // 2 is dropped although its owner 0 is kept (as a cycle), so
            // its pin keeps nothing.
            assert_eq!(kept, vec![0, 2]);
            assert_eq!(
                report.dropped,
                vec![(3, DropReason::Orphan), (2, DropReason::Conflicted)]
            );
            assert_eq!(report.cycles, vec![vec![0]]);
            assert_eq!(
                report.dangling,
                vec![DanglingRef {
                    from: 0,
                    to: 2,
                    component: true
                }]
            );

            let out: Vec<RF> = kept.iter().map(|&i| facts[i].clone()).collect();
            let (again, report, _) = plan_refs(&out, policy(), &[]);
            assert_eq!(again, vec![0, 1]);
            assert!(report.dropped.is_empty());
        }

        #[test]
        fn a_cycle_no_root_reaches_is_kept_and_reported() {
            let facts = vec![
                ra(1, Val::Part(2), 0),
                ra(2, Val::Part(1), 1),
                ra(3, Val::N(0), 2),
                ra(4, Val::Part(4), 3),
                ra(5, Val::N(0), 4),
                ra(1, Val::Part(5), 5),
            ];
            let (kept, report, asked) = plan_refs(&facts, Policy::new(), &[]);
            assert_eq!(asked, vec![3]);
            assert_eq!(kept, vec![0, 1, 3, 4, 5]);
            assert_eq!(report.dropped, vec![(3, DropReason::Rule)]);
            // 5 hangs off the cycle: kept, not a member.
            assert_eq!(report.cycles, vec![vec![1, 2], vec![4]]);
        }

        #[test]
        fn a_plain_ref_to_a_dropped_entity_is_kept_and_reported_as_dangling() {
            let facts = vec![
                ra(1, Val::Link(2), 0),
                ra(2, Val::N(0), 1),
                ra(3, Val::Link(4), 2),
                ra(4, Val::N(1), 3),
                rr(4, Val::N(1), 4),
            ];
            let (kept, report, asked) = plan_refs(&facts, Policy::new(), &[1, 3]);
            assert_eq!(asked, vec![1, 2, 3]);
            assert_eq!(kept, vec![0, 2]);
            assert_eq!(
                report.dropped,
                vec![(2, DropReason::Rule), (4, DropReason::Empty)]
            );
            // 4 was empty: the prune did not change what 3 points at.
            assert_eq!(
                report.dangling,
                vec![DanglingRef {
                    from: 1,
                    to: 2,
                    component: false
                }]
            );
        }

        #[test]
        fn a_pin_keeps_its_target_and_the_targets_components() {
            let facts = vec![
                ra(1, Val::Pin(2), 0),
                ra(2, Val::N(0), 1),
                ra(2, Val::Part(3), 2),
                ra(3, Val::N(0), 3),
                ra(4, Val::Part(5), 4),
                ra(5, Val::N(0), 5),
                ra(1, Val::Pin(5), 6),
            ];
            let (kept, report, asked) = plan_refs(&facts, pins(), &[1]);
            assert_eq!(asked, vec![1, 2, 4]);
            // 2 is pinned, and 3 follows it; 5 is pinned though its owner
            // 4 is dropped: pins win over the cascade.
            assert_eq!(kept, vec![0, 1, 2, 3, 5, 6]);
            assert_eq!(report.dropped, vec![(4, DropReason::Rule)]);

            // A pin on a dropped entity pins nothing.
            let (kept, report, _) = plan_refs(&facts, pins(), &[]);
            assert!(kept.is_empty());
            assert_eq!(
                report.dropped,
                vec![
                    (1, DropReason::Rule),
                    (2, DropReason::Rule),
                    (3, DropReason::Owner(2)),
                    (4, DropReason::Rule),
                    (5, DropReason::Owner(4))
                ]
            );

            // Without `pins`, a `Pin` is a plain ref: kept, and dangling.
            let (kept, report, _) = plan_refs(&facts, Policy::new(), &[1]);
            assert_eq!(kept, vec![0, 6]);
            assert_eq!(report.dangling.len(), 2);
        }

        #[test]
        fn pins_reach_a_fixpoint_through_the_cascade() {
            // 1 pins 2; 2 owns 3; 3 pins 4.
            let facts = vec![
                ra(1, Val::Pin(2), 0),
                ra(2, Val::Part(3), 1),
                ra(3, Val::Pin(4), 2),
                ra(4, Val::N(0), 3),
            ];
            let (kept, report, _) = plan_refs(&facts, pins(), &[1]);
            assert_eq!(kept, vec![0, 1, 2, 3]);
            assert!(report.dropped.is_empty());
        }

        #[test]
        fn a_kept_conflated_entity_holds_every_ref_it_ever_asserted() {
            // Under this schema 1's retracts cancel its Part(2) and
            // Link(3); a newer reader, which sees `extra`, keeps both refs.
            let raw = |e: u8, v: JsonValue, at: i64, op| Fact::new(e, v, t(at), 0u8, op);
            let facts = [
                raw(1, json!({"t": "N", "v": 0}), 0, Operation::Assert),
                raw(1, json!({"t": "Part", "v": 2}), 1, Operation::Assert),
                raw(1, json!({"t": "Link", "v": 3}), 2, Operation::Assert),
                raw(2, json!({"t": "N", "v": 0}), 3, Operation::Assert),
                raw(3, json!({"t": "N", "v": 0}), 4, Operation::Assert),
                raw(
                    1,
                    json!({"t": "Part", "v": 2, "extra": 0}),
                    5,
                    Operation::Retract,
                ),
                raw(
                    1,
                    json!({"t": "Link", "v": 3, "extra": 0}),
                    6,
                    Operation::Retract,
                ),
            ];
            let mut pruner = Pruner::with_refs(Policy::new());
            for (i, fact) in facts.iter().enumerate() {
                pruner.observe_raw(i, fact).unwrap();
            }
            let mut asked = Vec::new();
            let plan = pruner.plan(|e: &u8, _: &RView<'_>, _: &RCtx<'_>| {
                asked.push(*e);
                if *e == 1 {
                    Verdict::Keep
                } else {
                    Verdict::Drop
                }
            });
            // 2 is an orphan under this schema, so the rule is asked.
            assert_eq!(asked, vec![1, 2, 3]);
            assert_eq!(plan.kept(), &[0, 1, 2, 3, 4, 5, 6]);
            assert_eq!(plan.report().conflated, vec![1]);
            assert!(plan.report().dropped.is_empty());
        }

        #[test]
        fn an_empty_entity_is_not_asked_with_refs() {
            let facts = vec![
                ra(1, Val::Part(2), 0),
                rr(1, Val::Part(2), 1),
                ra(2, Val::N(0), 2),
            ];
            let (kept, report, asked) = plan_refs(&facts, Policy::new(), &[2]);
            assert_eq!(asked, vec![2]);
            assert_eq!(kept, vec![2]);
            assert_eq!(report.dropped, vec![(1, DropReason::Empty)]);
        }

        #[test]
        fn refs_inside_unknown_attributes_are_invisible() {
            let unknown_part = Fact::new(
                1,
                Attr::Unknown(UnknownAttribute {
                    t: "Part".to_owned(),
                    v: json!(2),
                }),
                t(0),
                0,
                Operation::Assert,
            );
            let facts = vec![unknown_part, ra(2, Val::N(0), 1)];
            let (_, _, asked) = plan_refs(&facts, Policy::new(), &[]);
            assert_eq!(asked, vec![1, 2]);
        }
    }

    mod laws {
        use super::with_refs::{RAttr, RCtx, RView, Val, RF as F};
        use super::*;
        use crate::RefIndex;

        const ENTITIES: u8 = 4;
        const SOURCES: u8 = 3;

        type A = Attr<Val>;
        /// A fact as written: its value is raw JSON, which a newer writer
        /// may have given fields this schema ignores.
        type R = Fact<u8, JsonValue, u8>;

        fn unknown(v: JsonValue) -> A {
            Attr::Unknown(UnknownAttribute {
                t: "Section".to_owned(),
                v,
            })
        }

        /// Two data values, two unknown ones that differ only in JSON `1`
        /// against `1.0`, a component ref, a plain ref, a pinning ref and a
        /// struct.
        fn value(kind: u8, target: u8) -> A {
            match kind {
                0 | 1 => Attr::Known(Val::N(kind)),
                2 => unknown(json!(1)),
                3 => unknown(json!(1.0)),
                4 => Attr::Known(Val::Part(target)),
                5 => Attr::Known(Val::Link(target)),
                6 => Attr::Known(Val::Pin(target)),
                _ => Attr::Known(Val::S { x: target % 2 }),
            }
        }

        /// The JSON of `value(kind, target)`, sometimes with an `extra`
        /// field this schema ignores: inside a struct, or next to the tag
        /// of a component or pinning ref.
        fn raw_value(kind: u8, target: u8, extra: Option<u8>) -> JsonValue {
            let mut json = serde_json::to_value(value(kind, target)).unwrap();
            let fields = match kind {
                7 => json["v"].as_object_mut(),
                4 | 6 => json.as_object_mut(),
                _ => None,
            };
            if let (Some(extra), Some(fields)) = (extra, fields) {
                fields.insert("extra".to_owned(), json!(extra));
            }
            json
        }

        fn facts() -> impl Strategy<Value = Vec<R>> {
            let kind = prop_oneof![
                3 => 0..2u8,
                2 => 2..4u8,
                3 => Just(4u8),
                1 => Just(5u8),
                1 => Just(6u8),
                2 => Just(7u8),
            ];
            prop::collection::vec(
                (
                    prop::bool::weighted(0.65),
                    0..ENTITIES,
                    kind,
                    0..ENTITIES,
                    // Few timestamps, so ties and backdating are common.
                    0..3i64,
                    0..SOURCES,
                    prop::option::of(0..2u8),
                )
                    .prop_map(|(assert, e, kind, target, at, by, extra)| {
                        let op = if assert {
                            Operation::Assert
                        } else {
                            Operation::Retract
                        };
                        Fact::new(e, raw_value(kind, target, extra), t(at), by, op)
                    }),
                0..40,
            )
        }

        /// The facts as this schema reads them.
        fn open(raw: &[R]) -> Vec<F> {
            raw.iter()
                .map(|f| {
                    let value = A::deserialize(f.value()).unwrap();
                    Fact::new(
                        *f.entity(),
                        value,
                        *f.timestamp(),
                        *f.source(),
                        f.operation(),
                    )
                })
                .collect()
        }

        /// The model of the conflation guard: the entities where a line
        /// this schema matches with a live value has other JSON than the
        /// assert that made it live.
        fn conflated(raw: &[R]) -> BTreeSet<u8> {
            let facts = open(raw);
            // (entity, value) -> the JSON that made it live, while it is.
            let mut live: Vec<((u8, A), JsonValue)> = Vec::new();
            let mut out = BTreeSet::new();
            for (fact, raw) in facts.iter().zip(raw) {
                let key = (*fact.entity(), fact.value().clone());
                let slot = live.iter().position(|(k, _)| *k == key);
                match (fact.operation(), slot) {
                    (Operation::Assert, None) => live.push((key, raw.value().clone())),
                    (Operation::Assert, Some(i)) => {
                        if live[i].1 != *raw.value() {
                            out.insert(*fact.entity());
                        }
                    }
                    (Operation::Retract, Some(i)) => {
                        if live[i].1 != *raw.value() {
                            out.insert(*fact.entity());
                        }
                        live.remove(i);
                    }
                    (Operation::Retract, None) => {}
                }
            }
            out
        }

        /// The ref policy of a run: `Pin` always pins.
        #[derive(Debug, Clone, Copy)]
        struct Cfg {
            orphans: Disposition,
            conflicted: Disposition,
            /// Whether entities 2 and 3 expect an owner.
            expects: bool,
        }

        fn disposition() -> impl Strategy<Value = Disposition> {
            prop_oneof![
                Just(Disposition::Keep),
                Just(Disposition::Drop),
                Just(Disposition::AskRule),
            ]
        }

        fn cfg() -> impl Strategy<Value = Cfg> {
            (disposition(), disposition(), any::<bool>()).prop_map(
                |(orphans, conflicted, expects)| Cfg {
                    orphans,
                    conflicted,
                    expects,
                },
            )
        }

        fn expects(cfg: Cfg, e: u8) -> bool {
            cfg.expects && e >= 2
        }

        fn policy(cfg: Cfg) -> RefPolicy<u8, RAttr> {
            let policy = RefPolicy::new()
                .pins(|attr| attr == RAttr::Pin)
                .orphans(cfg.orphans)
                .conflicted(cfg.conflicted);
            if cfg.expects {
                policy.expects_owner(move |e: &u8| expects(cfg, *e))
            } else {
                policy
            }
        }

        /// The projection of a set of live values that ignores `seq`: each
        /// value with its `first.at`, `last.at` and source in first-assert
        /// order, and the relative order of every first and last stamp.
        type Proj<T = A> = (Vec<(T, DateTime<Utc>, DateTime<Utc>, u8)>, Vec<(T, bool)>);

        fn proj<'a, T: Clone + 'a>(
            items: impl Iterator<Item = (&'a T, Stamp, Stamp, u8)>,
        ) -> Proj<T> {
            let items: Vec<_> = items.collect();
            let values = items
                .iter()
                .map(|(v, first, last, by)| ((*v).clone(), first.at, last.at, *by))
                .collect();
            let mut order: Vec<(Stamp, bool, T)> = items
                .iter()
                .flat_map(|(v, first, last, _)| {
                    [(*first, false, (*v).clone()), (*last, true, (*v).clone())]
                })
                .collect();
            order.sort_by_key(|(stamp, is_last, _)| (*stamp, *is_last));
            (values, order.into_iter().map(|(_, k, v)| (v, k)).collect())
        }

        fn view_proj(view: &RView<'_>) -> Proj {
            proj(view.iter().map(|l| (l.value, l.first, l.last, *l.source)))
        }

        /// Re-fold `facts` into one `LiveSet` per entity and bucket, and
        /// project the non-empty ones.
        fn refold(facts: &[F], bucket: fn(&A) -> u8) -> BTreeMap<(u8, u8), Proj> {
            let mut sets: BTreeMap<(u8, u8), LiveSet<A, u8>> = BTreeMap::new();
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

        /// Re-fold the raw facts with the raw JSON as the identity, as a
        /// reader with a finer schema would, and project the non-empty
        /// entities.
        fn refold_json(raw: &[R]) -> BTreeMap<u8, Proj<JsonValue>> {
            let mut sets: BTreeMap<u8, LiveSet<JsonValue, u8>> = BTreeMap::new();
            for fact in raw {
                sets.entry(*fact.entity()).or_default().apply(fact);
            }
            sets.into_iter()
                .filter(|(_, set)| !set.is_empty())
                .map(|(e, set)| {
                    (
                        e,
                        proj(set.iter().map(|l| (&l.value, l.first, l.last, l.source))),
                    )
                })
                .collect()
        }

        fn whole(_: &A) -> u8 {
            0
        }

        fn bucketed(value: &A) -> u8 {
            match value {
                Attr::Known(Val::N(v)) => v % 2,
                Attr::Known(_) => 2,
                Attr::Unknown(u) => 3 + u8::from(u.v.is_f64()),
            }
        }

        /// The live values of every non-empty entity.
        fn live(facts: &[F]) -> BTreeMap<u8, Vec<A>> {
            refold(facts, whole)
                .into_iter()
                .map(|((e, _), p)| (e, p.0.into_iter().map(|v| v.0).collect()))
                .collect()
        }

        /// Drops the entities in `dropped`, keeps every line of unknown
        /// values if `all_lines`, and records what it was asked.
        #[derive(Clone)]
        struct Rule {
            dropped: [bool; 4],
            all_lines: bool,
            asked: Vec<(u8, Proj)>,
        }

        impl Rule {
            fn new(dropped: [bool; 4], all_lines: bool) -> Self {
                Rule {
                    dropped,
                    all_lines,
                    asked: Vec::new(),
                }
            }
        }

        impl PruneRule<u8, Val, u8> for &mut Rule {
            fn verdict(&mut self, e: &u8, view: &RView<'_>, _: &RCtx<'_>) -> Verdict {
                assert!(!view.is_empty(), "asked about empty entity {e}");
                self.asked.push((*e, view_proj(view)));
                if self.dropped[usize::from(*e)] {
                    Verdict::Drop
                } else {
                    Verdict::Keep
                }
            }

            fn retention(&self, value: &A) -> Retention {
                if self.all_lines && matches!(value, Attr::Unknown(_)) {
                    Retention::AllLines
                } else {
                    Retention::Live
                }
            }
        }

        /// Plan the raw facts with the guard: the kept indices, the kept
        /// raw facts and the report. `rule` records what it was asked.
        ///
        /// Where nothing is conflated, the slice convenience over the
        /// decoded facts (no guard) must agree, returning the input facts.
        fn run(raw: &[R], rule: &mut Rule, cfg: Cfg) -> (Vec<usize>, Vec<R>, PruneReport<u8>) {
            let mut pruner = Pruner::with_refs(policy(cfg));
            for (i, fact) in raw.iter().enumerate() {
                pruner.observe_raw(i, fact).unwrap();
            }
            let plan = pruner.plan(&mut *rule);
            let indices = plan.kept().to_vec();
            let report = plan.into_report();

            if conflated(raw).is_empty() {
                let facts = open(raw);
                let (out, plain) = prune_with_refs(&facts, policy(cfg), &mut rule.clone());
                assert_eq!(plain, report);
                let out: Vec<&F> = out.collect();
                assert_eq!(out.len(), indices.len());
                for (fact, &i) in out.iter().zip(&indices) {
                    assert!(std::ptr::eq(*fact, &facts[i]), "not the input fact {i}");
                }
            }
            let out = indices.iter().map(|&i| raw[i].clone()).collect();
            (indices, out, report)
        }

        /// The kept entities: observed, and not dropped.
        fn kept_set(facts: &[R], report: &PruneReport<u8>) -> BTreeSet<u8> {
            let dropped: BTreeSet<u8> = report.dropped.iter().map(|(e, _)| *e).collect();
            facts
                .iter()
                .map(|f| *f.entity())
                .filter(|e| !dropped.contains(e))
                .collect()
        }

        /// The reference model of the kept indices given the kept entities,
        /// from log positions rather than by replay. A conflated entity
        /// keeps every line.
        fn model(raw: &[R], kept: &BTreeSet<u8>, all_lines: bool) -> Vec<usize> {
            let facts = open(raw);
            let conflated = conflated(raw);
            let mut out = Vec::new();
            for &e in kept {
                if conflated.contains(&e) {
                    out.extend((0..facts.len()).filter(|&i| *facts[i].entity() == e));
                    continue;
                }
                let mut values: Vec<&A> = Vec::new();
                for fact in facts.iter().filter(|f| *f.entity() == e) {
                    if !values.contains(&fact.value()) {
                        values.push(fact.value());
                    }
                }
                for v in values {
                    let group: Vec<usize> = (0..facts.len())
                        .filter(|&i| *facts[i].entity() == e && facts[i].value() == v)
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

        fn has_pins(raw: &[R]) -> bool {
            open(raw)
                .iter()
                .any(|f| matches!(f.value(), Attr::Known(Val::Pin(_))))
        }

        fn ref_index(raw: &[R]) -> RefIndex<u8, Val> {
            let mut refs = RefIndex::new();
            for fact in open(raw) {
                refs.observe_open(&fact);
            }
            refs
        }

        proptest! {
            /// Law 1: kept entities re-fold to the same projections, per
            /// entity and per bucket of a function of the whole value, and
            /// also with the raw JSON as the identity (as a reader whose
            /// schema knows the extra fields would): the conflation guard.
            #[test]
            fn law1_refold_equivalence(
                facts in facts(),
                dropped in any::<[bool; 4]>(),
                all_lines in any::<bool>(),
                cfg in cfg(),
            ) {
                let (_, out, report) = run(&facts, &mut Rule::new(dropped, all_lines), cfg);
                let kept = kept_set(&facts, &report);
                let conflated = conflated(&facts);
                let live = live(&open(&facts));
                prop_assert!(kept.iter().all(|e| live.contains_key(e) || conflated.contains(e)));
                for bucket in [whole as fn(&A) -> u8, bucketed] {
                    let input: BTreeMap<_, _> = refold(&open(&facts), bucket)
                        .into_iter()
                        .filter(|((e, _), _)| kept.contains(e))
                        .collect();
                    prop_assert_eq!(&refold(&open(&out), bucket), &input);
                }
                let input: BTreeMap<_, _> = refold_json(&facts)
                    .into_iter()
                    .filter(|(e, _)| kept.contains(e))
                    .collect();
                prop_assert_eq!(&refold_json(&out), &input);
                let listed: BTreeSet<u8> = report.conflated.iter().copied().collect();
                prop_assert_eq!(listed.len(), report.conflated.len());
                prop_assert_eq!(listed, &conflated & &kept);
                prop_assert_eq!(report.kept_entities, kept.len());
                prop_assert_eq!(report.lines, facts.len());
                prop_assert_eq!(report.kept_lines, out.len());
                prop_assert_eq!(report.dropped_lines, facts.len() - out.len());
            }

            /// Law 2: pruning the output again with the same rule and
            /// policy drops nothing, and decides the same cascade.
            #[test]
            fn law2_idempotence(
                facts in facts(),
                dropped in any::<[bool; 4]>(),
                all_lines in any::<bool>(),
                cfg in cfg(),
            ) {
                let (_, once, first) = run(&facts, &mut Rule::new(dropped, all_lines), cfg);
                let (_, twice, report) = run(&once, &mut Rule::new(dropped, all_lines), cfg);
                prop_assert_eq!(&twice, &once);
                prop_assert_eq!(report.dropped_lines, 0);
                prop_assert!(report.dropped.is_empty());
                prop_assert!(report.dangling.is_empty());
                // The same entities, all kept. `cycles` may differ: a cycle
                // reached through an owner the first prune dropped is no
                // longer reached in the output, so it is reported there.
                prop_assert_eq!(report.kept_entities, first.kept_entities);
                prop_assert_eq!(report.conflated, first.conflated);
            }

            /// Law 3: the output is exactly F and L of every live value on
            /// kept entities, and never a retract, except on conflated
            /// entities, which keep every line.
            #[test]
            fn law3_minimality(
                facts in facts(),
                dropped in any::<[bool; 4]>(),
                cfg in cfg(),
            ) {
                let (indices, out, report) = run(&facts, &mut Rule::new(dropped, false), cfg);
                let kept = kept_set(&facts, &report);
                prop_assert_eq!(&indices, &model(&facts, &kept, false));
                let conflated = conflated(&facts);
                let reduced: Vec<R> = out
                    .into_iter()
                    .filter(|f| !conflated.contains(f.entity()))
                    .collect();
                prop_assert!(reduced.iter().all(|f| f.operation() == Operation::Assert));
                // At most two lines per live value.
                let live: usize = refold(&open(&reduced), whole).values().map(|p| p.0.len()).sum();
                prop_assert!(reduced.len() <= 2 * live);
            }

            /// Law 4: the output is a subsequence of the input.
            #[test]
            fn law4_subsequence(
                facts in facts(),
                dropped in any::<[bool; 4]>(),
                all_lines in any::<bool>(),
                cfg in cfg(),
            ) {
                let (indices, _, _) = run(&facts, &mut Rule::new(dropped, all_lines), cfg);
                prop_assert!(indices.windows(2).all(|w| w[0] < w[1]));
                prop_assert!(indices.iter().all(|&i| i < facts.len()));
            }

            /// Law 5: `AllLines` keeps every line of its groups on kept
            /// entities, and reduces the rest as usual.
            #[test]
            fn law5_all_lines(
                facts in facts(),
                dropped in any::<[bool; 4]>(),
                cfg in cfg(),
            ) {
                let (indices, out, report) = run(&facts, &mut Rule::new(dropped, true), cfg);
                let kept = kept_set(&facts, &report);
                prop_assert_eq!(&indices, &model(&facts, &kept, true));
                let sections = |fs: &[R]| -> Vec<F> {
                    open(fs)
                        .into_iter()
                        .filter(|f| matches!(f.value(), Attr::Unknown(_)))
                        .filter(|f| kept.contains(f.entity()))
                        .collect()
                };
                prop_assert_eq!(sections(&out), sections(&facts));
            }

            /// Law 6: the rule is asked about the kept entities in the same
            /// order on the output as on the input, sees the same views, and
            /// so decides the same.
            ///
            /// Exactly the same entities unless a pin (or a conflated
            /// entity's hold) or an `AskRule` conflicted entity is
            /// involved: a pinned entity whose owner was dropped is an
            /// orphan in the output, and a conflicted
            /// entity may have a single owner left. Then the entities asked
            /// in both runs are asked in the same order with the same views.
            #[test]
            fn law6_verdict_stability(
                facts in facts(),
                dropped in any::<[bool; 4]>(),
                all_lines in any::<bool>(),
                cfg in cfg(),
            ) {
                let mut first = Rule::new(dropped, all_lines);
                let (_, out, report) = run(&facts, &mut first, cfg);
                let mut second = Rule::new(dropped, all_lines);
                run(&out, &mut second, cfg);
                let kept = kept_set(&facts, &report);
                let first: Vec<_> = first
                    .asked
                    .into_iter()
                    .filter(|(e, _)| kept.contains(e))
                    .collect();
                // A conflated entity's holds act like pins.
                let strict = !has_pins(&facts)
                    && conflated(&facts).is_empty()
                    && cfg.conflicted != Disposition::AskRule;
                if strict {
                    prop_assert_eq!(second.asked, first);
                } else {
                    let in_first: BTreeSet<u8> = first.iter().map(|(e, _)| *e).collect();
                    let in_second: BTreeSet<u8> = second.asked.iter().map(|(e, _)| *e).collect();
                    let both = |asked: Vec<(u8, Proj)>, other: &BTreeSet<u8>| -> Vec<(u8, Proj)> {
                        asked.into_iter().filter(|(e, _)| other.contains(e)).collect()
                    };
                    prop_assert_eq!(both(second.asked, &in_first), both(first, &in_second));
                }
            }

            /// Law 7: the cascade, pins and dangling refs follow the refs
            /// of the input.
            #[test]
            fn law7_cascade(
                facts in facts(),
                dropped in any::<[bool; 4]>(),
                cfg in cfg(),
            ) {
                let mut rule = Rule::new(dropped, false);
                let (_, _, report) = run(&facts, &mut rule, cfg);
                let kept = kept_set(&facts, &report);
                let live = live(&open(&facts));
                let conflated = conflated(&facts);
                let refs = ref_index(&facts);
                let asked: BTreeSet<u8> = rule.asked.iter().map(|(e, _)| *e).collect();
                prop_assert_eq!(asked.len(), rule.asked.len(), "asked twice");
                // Live values of a kept entity (a conflated one may have none).
                let live_of = |k: &u8| live.get(k).into_iter().flatten();
                // Held by a kept entity: a live pin, or any ref a kept
                // conflated entity ever asserted.
                let open_facts = open(&facts);
                let pinned = |t: u8| {
                    let pin = kept
                        .iter()
                        .any(|k| live_of(k).any(|v| *v == Attr::Known(Val::Pin(t))));
                    let conflated_ref = open_facts.iter().any(|f| {
                        kept.contains(f.entity())
                            && conflated.contains(f.entity())
                            && f.operation() == Operation::Assert
                            && matches!(f.value(), Attr::Known(v)
                                if v.ref_target().is_some_and(|(_, to)| *to == t))
                    });
                    pin || conflated_ref
                };
                let had_data = |e: &u8| live.contains_key(e) || conflated.contains(e);
                // An entity empty only under this schema cannot be judged.
                for e in conflated.iter().filter(|e| !live.contains_key(e)) {
                    prop_assert!(!asked.contains(e), "asked about conflated empty {}", e);
                }

                for &e in live.keys() {
                    let owner = refs.owner(&e);
                    let ask = match &owner {
                        Owner::One(_) => false,
                        Owner::Conflicted(_) => cfg.conflicted == Disposition::AskRule,
                        Owner::Orphan => {
                            !expects(cfg, e) || cfg.orphans == Disposition::AskRule
                        }
                    };
                    prop_assert_eq!(asked.contains(&e), ask, "asked about {}", e);
                    if let Owner::One(p) = owner {
                        if kept.contains(p) {
                            prop_assert!(kept.contains(&e), "{} left its kept owner", e);
                        } else if kept.contains(&e) {
                            prop_assert!(pinned(e), "{} outlived its owner unpinned", e);
                        }
                    }
                }
                for e in facts.iter().map(|f| *f.entity()) {
                    if pinned(e) && had_data(&e) {
                        prop_assert!(kept.contains(&e), "held {} dropped", e);
                    }
                }

                // Every kept entity is kept for a reason.
                let mut from_cycles: BTreeSet<u8> =
                    report.cycles.iter().flatten().copied().collect();
                loop {
                    let reached: Vec<u8> = facts
                        .iter()
                        .map(|f| *f.entity())
                        .filter(|e| !from_cycles.contains(e))
                        .filter(|e| match refs.owner(e) {
                            Owner::One(p) => from_cycles.contains(p),
                            Owner::Conflicted(os) => os.iter().any(|o| from_cycles.contains(o)),
                            Owner::Orphan => false,
                        })
                        .collect();
                    if reached.is_empty() {
                        break;
                    }
                    from_cycles.extend(reached);
                }
                for e in &kept {
                    let owner = refs.owner(e);
                    let rule_kept = asked.contains(e) && !dropped[usize::from(*e)];
                    let disposition_kept = match &owner {
                        Owner::Orphan => expects(cfg, *e) && cfg.orphans == Disposition::Keep,
                        Owner::Conflicted(os) => {
                            cfg.conflicted == Disposition::Keep
                                && os.iter().any(|o| kept.contains(o))
                        }
                        Owner::One(_) => false,
                    };
                    let owned = matches!(owner, Owner::One(p) if kept.contains(p));
                    let unjudged =
                        conflated.contains(e) && !live.contains_key(e) && !asked.contains(e);
                    prop_assert!(
                        rule_kept
                            || disposition_kept
                            || owned
                            || pinned(*e)
                            || from_cycles.contains(e)
                            || unjudged,
                        "{} kept for no reason, owner {:?}",
                        e,
                        owner
                    );
                }

                for (e, reason) in &report.dropped {
                    let owner = refs.owner(e);
                    let ok = match reason {
                        DropReason::Empty => !live.contains_key(e) && !conflated.contains(e),
                        DropReason::Rule => asked.contains(e) && dropped[usize::from(*e)],
                        DropReason::Owner(p) => match &owner {
                            Owner::One(o) => *o == p,
                            Owner::Conflicted(os) => os.contains(&p),
                            Owner::Orphan => false,
                        },
                        DropReason::Orphan => {
                            owner == Owner::Orphan
                                && expects(cfg, *e)
                                && cfg.orphans == Disposition::Drop
                        }
                        DropReason::Conflicted => {
                            matches!(owner, Owner::Conflicted(_))
                                && cfg.conflicted == Disposition::Drop
                        }
                    };
                    prop_assert!(ok, "{} dropped as {:?} with owner {:?}", e, reason, owner);
                }

                let mut expected = Vec::new();
                for k in &kept {
                    for value in live_of(k) {
                        let Attr::Known(v) = value else { continue };
                        let Some((attr, to)) = v.ref_target() else { continue };
                        // A conflated target may be live for a newer reader.
                        let had_data = live.contains_key(to) || conflated.contains(to);
                        if had_data && !kept.contains(to) {
                            expected.push((*k, *to, Val::kind(attr) == RefKind::Component));
                        }
                    }
                }
                let mut dangling: Vec<_> = report
                    .dangling
                    .iter()
                    .map(|d| (d.from, d.to, d.component))
                    .collect();
                expected.sort();
                dangling.sort();
                prop_assert_eq!(dangling, expected);

                for cycle in &report.cycles {
                    prop_assert!(cycle.iter().all(|e| kept.contains(e)));
                }
            }
        }
    }
}
