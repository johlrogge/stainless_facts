//! [`FoldingAggregates`]: your [`FactAggregator`]s over folded entities.

use super::{EntityStatus, FoldKey, FoldPolicy, FoldedEntity, Folding, FoldingCheckpoint, Lineage};
use crate::live::Stamp;
use crate::refs::RefSchema;
use crate::sealed::FoldItem;
use crate::{fold_into_with, Attr, Fact, FactAggregator, OpenFact, Operation};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;

/// One aggregate per head: your [`FactAggregator`] over folded entities.
/// See the [module docs](crate::folding).
///
/// It keeps a [`Folding`] and a map from each live entity, head or not
/// folded, to its aggregate. Feed it every fact in log order with
/// [`apply_facts`](Self::apply_facts) or
/// [`apply_open_facts`](Self::apply_open_facts), which keep the contract of
/// [`aggregate_facts_into_with`](crate::aggregate_facts_into_with).
///
/// # How facts reach an aggregate
///
/// - An entity nothing is folded into gets its facts passed straight
///   through, Retracts and [`is_retired`](FactAggregator::is_retired)
///   included: exactly what `aggregate_facts_into_with` does. If no absorb
///   edge is ever asserted, the map is exactly that function's.
/// - A head with members gets a fact on one of its members passed through
///   when the view changes exactly as the fact says. The fact's entity is
///   then the *origin*, the member it was written to; the map key (and the
///   key `init` gets) is the head. That is:
///   - under [`Merge`](Lineage::Merge), an Assert that leaves the value's
///     earliest stamp in the class where it was, and a Retract that
///     cancels a value no other member holds;
///   - under [`KeepTarget`](Lineage::KeepTarget) or [`Drop`](Lineage::Drop),
///     a fact on the head while the head has its own live entries for the
///     attribute, before and after it.
///
///   After a Retract passed through, an aggregate reporting
///   [`is_retired`](FactAggregator::is_retired) is removed, as
///   `aggregate_facts_into_with` does.
/// - A fact the view does not read is skipped: under `Drop`, a fact on a
///   member; under `KeepTarget`, a fact on a member while the head has its
///   own live entries for the attribute.
/// - Anything else on a class with members (for example a Retract of a
///   value another member holds, the head's last own entry under
///   `KeepTarget`, or an Assert that would make the value's earliest stamp
///   earlier) marks the head for a rebuild, and so does a change of the
///   classes: an absorb edge asserted or retracted marks every head whose
///   members changed, and the entities freed or absorbed.
///
/// Each of these is decided from the folding's state alone, so the result
/// does not depend on how the log is split into batches.
///
/// A head marked for a rebuild is rebuilt before the next fact on any of
/// its members reaches it, and at the end of every batch: `init(&head)`,
/// then the live values [`Folding::view`] allows, replayed as Asserts in
/// order of their stamps: for each origin of each value, the assert that
/// made it live (`first`) and its latest assert (`last`, if it is another
/// one). If nothing was replayed, or the aggregate then reports
/// [`is_retired`](FactAggregator::is_retired), the entry is removed. An
/// entity folded into another head has no entry.
///
/// # What a rebuild replays (F5)
///
/// A rebuild replays two lines per live value and origin, not the history:
/// an aggregate whose state depends on more than the live values, their
/// first and last stamps and their sources (a counter of every assert, say)
/// sees that reduction once a class is folded or un-folded, as after a
/// [prune](mod@crate::prune) (ADR-004). The ledger keeps only the source of
/// a value's latest assert, so the replayed `first` line carries that
/// source too. Until an entity is folded, its facts pass through
/// unreduced.
///
/// An aggregate built on [`LiveSet`](crate::LiveSet)s (or [`LatestWins`],
/// [`EarliestWins`], [`Union`]) agrees with the view: its live values,
/// stamps' timestamps and sources are the view's.
///
/// # Touched set
///
/// The touched set returned has the contract of
/// [`aggregate_facts_into`](crate::aggregate_facts_into): a key not in it
/// kept its aggregate (or its absence). It also holds every entity whose
/// [`status`](Self::status) changed: such an entity may be absent from the
/// map afterwards, like a retired key, for example because it was folded.
/// Fed by `Checkpointed`, it collects those sets for
/// [`take_touched`](Self::take_touched); none is ever saved.
///
/// # Checkpoints
///
/// It serializes as a [`FoldingAggregatesCheckpoint`]: the folding's
/// checkpoint and the aggregates, so `A` must be `Serialize` and
/// `Deserialize` to checkpoint. Resume with [`resume`](Self::resume) and
/// the same policy, like [`Folding::resume`], and keep passing the same
/// `init`: applying a prefix, checkpointing, resuming and applying the rest
/// gives exactly the state of applying the whole log, however it is split
/// into batches. That is the resume story of
/// [`aggregate_facts_into`](crate::aggregate_facts_into), with the folding
/// carried along.
///
/// # Bounds
///
/// Like [`Folding::view`]: `E: Eq + Hash + Clone`,
/// `V: RefSchema<E> + Eq + Clone`, `S: Clone` and
/// `K: FoldKey<V> + Eq + Clone`; `A: FactAggregator<E, V, S>`.
///
/// [`LatestWins`]: crate::LatestWins
/// [`EarliestWins`]: crate::EarliestWins
/// [`Union`]: crate::Union
///
/// # Example
///
/// A re-hashed file: the new hash absorbs the old one, and a play written
/// to the old hash afterwards counts for the new one.
///
/// ```
/// use chrono::DateTime;
/// use stainless_facts::{
///     EntityStatus, Fact, FactAggregator, FoldPolicy, FoldingAggregates, Operation, RefKind,
///     RefSchema, Union,
/// };
///
/// #[derive(Debug, Clone, PartialEq, Eq)]
/// enum Value {
///     Play(u32),
///     Replaces(u32),
/// }
///
/// #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
/// enum RefAttr {
///     Replaces,
/// }
///
/// impl RefSchema<u32> for Value {
///     type Attr = RefAttr;
///     const REF_TAGS: &'static [&'static str] = &["Replaces"];
///     fn ref_target(&self) -> Option<(RefAttr, &u32)> {
///         match self {
///             Value::Replaces(old) => Some((RefAttr::Replaces, old)),
///             _ => None,
///         }
///     }
///     fn kind(_: RefAttr) -> RefKind {
///         RefKind::Ref
///     }
/// }
///
/// /// Every play, with the hash it was written to.
/// #[derive(Default)]
/// struct Plays(Union<(u32, u32), &'static str>);
///
/// impl FactAggregator<u32, Value, &'static str> for Plays {
///     fn apply(&mut self, fact: &Fact<u32, Value, &'static str>) {
///         if let Value::Play(id) = fact.value() {
///             let play = (*id, *fact.entity());
///             self.0.update(fact.operation(), &play, *fact.timestamp(), fact.source());
///         }
///     }
///     fn assert(&mut self, _: &Value, _: &&'static str) {}
///     fn retract(&mut self, _: &Value, _: &&'static str) {}
/// }
///
/// let at = |s: i64| DateTime::from_timestamp(1_700_000_000 + s, 0).unwrap();
/// let fact = |e, v, s| Fact::new(e, v, at(s), "player", Operation::Assert);
/// let mut tracks = FoldingAggregates::new(
///     FoldPolicy::new().absorbs(|a| a == RefAttr::Replaces),
/// );
/// let init = |_: &u32| Plays::default();
/// tracks.apply_facts([fact(1, Value::Play(7), 1), fact(2, Value::Replaces(1), 2)], init);
/// tracks.apply_facts([fact(1, Value::Play(8), 3)], init);
///
/// assert_eq!(tracks.status(&1), EntityStatus::FoldedInto(&2));
/// assert!(tracks.get(&1).is_none());
/// let (head, plays) = tracks.get_resolved(&1).unwrap();
/// assert_eq!(*head, 2);
/// // Each play keeps its origin: the old hash.
/// assert_eq!(plays.0.values().collect::<Vec<_>>(), vec![&(7, 1), &(8, 1)]);
/// ```
pub struct FoldingAggregates<E, V: RefSchema<E>, S, A, K = ()> {
    folding: Folding<E, V, S, K>,
    /// Live entities, heads or not folded, to their aggregates.
    aggregates: HashMap<E, A>,
    /// Entities to rebuild. Always empty between batches.
    dirty: HashSet<E>,
    /// Entities touched by the facts a `Checkpointed` fed it, since the
    /// last [`take_touched`](Self::take_touched). Not serialized.
    touched: HashSet<E>,
}

/// The state of a [`FoldingAggregates`], as serialized: the folding's
/// [`FoldingCheckpoint`] and the aggregates. Deserialize it and pass it to
/// [`FoldingAggregates::resume`].
///
/// Deserializing does not validate it, so only deserialize what a
/// `FoldingAggregates` serialized.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "E: Serialize, V: Serialize, S: Serialize, A: Serialize",
    deserialize = "E: Deserialize<'de>, V: DeserializeOwned, S: Deserialize<'de>, \
                   A: Deserialize<'de>"
))]
pub struct FoldingAggregatesCheckpoint<E, V, S, A> {
    folding: FoldingCheckpoint<E, V, S>,
    /// Each entity with an aggregate, in the folding's first-seen order.
    aggregates: Vec<(E, A)>,
}

/// A borrowed [`FoldingAggregatesCheckpoint`], to serialize one.
#[derive(Serialize)]
#[serde(bound(serialize = "E: Serialize, V: Serialize, S: Serialize, A: Serialize"))]
struct CheckpointRef<'a, E, V, S, A> {
    folding: &'a FoldingCheckpoint<E, V, S>,
    aggregates: Vec<(&'a E, &'a A)>,
}

impl<E, V: RefSchema<E>, S, A, K> fmt::Debug for FoldingAggregates<E, V, S, A, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FoldingAggregates")
            .field("folding", &self.folding)
            .field("aggregates", &self.aggregates.len())
            .finish_non_exhaustive()
    }
}

impl<E, V, S, A, K> Serialize for FoldingAggregates<E, V, S, A, K>
where
    E: Serialize + Eq + Hash,
    V: RefSchema<E> + Serialize,
    S: Serialize,
    A: Serialize,
{
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        let folding = &self.folding.state;
        // Every key is a seen entity; first-seen order keeps it stable.
        let aggregates: Vec<(&E, &A)> = folding
            .entities
            .iter()
            .filter_map(|(entity, _)| self.aggregates.get_key_value(entity))
            .collect();
        debug_assert_eq!(
            aggregates.len(),
            self.aggregates.len(),
            "every aggregate key has a ledger"
        );
        CheckpointRef {
            folding,
            aggregates,
        }
        .serialize(serializer)
    }
}

impl<E, V, S, A, K> FoldingAggregates<E, V, S, A, K>
where
    E: Eq + Hash + Clone,
    V: RefSchema<E> + Eq + Clone,
    S: Clone,
    A: FactAggregator<E, V, S>,
    K: FoldKey<V> + Eq + Clone,
{
    /// No facts yet, folding under `policy`.
    pub fn new(policy: FoldPolicy<V::Attr, K>) -> Self {
        Self {
            folding: Folding::new(policy),
            aggregates: HashMap::new(),
            dirty: HashSet::new(),
            touched: HashSet::new(),
        }
    }

    /// Resume from a checkpoint, as serialized from a `FoldingAggregates`,
    /// under `policy`: the policy the checkpointed one had.
    pub fn resume(
        checkpoint: FoldingAggregatesCheckpoint<E, V, S, A>,
        policy: FoldPolicy<V::Attr, K>,
    ) -> Self {
        Self {
            folding: Folding::resume(checkpoint.folding, policy),
            aggregates: checkpoint.aggregates.into_iter().collect(),
            dirty: HashSet::new(),
            touched: HashSet::new(),
        }
    }

    /// Drain the entities touched by the facts it observed as a
    /// `Checkpointable` (through `Checkpointed`, with the `index` feature)
    /// since the last call: the union of the sets
    /// [`apply_open_facts`](Self::apply_open_facts) returned for them.
    ///
    /// [`apply_facts`](Self::apply_facts) and `apply_open_facts` return
    /// their touched set and do not add to this one, so it stays empty if
    /// you feed it yourself. It is not serialized: a resumed
    /// `FoldingAggregates` has touched nothing.
    pub fn take_touched(&mut self) -> HashSet<E> {
        std::mem::take(&mut self.touched)
    }

    /// Add `touched` to the set [`take_touched`](Self::take_touched) drains.
    #[cfg_attr(not(feature = "index"), allow(dead_code))]
    pub(crate) fn add_touched(&mut self, touched: HashSet<E>) {
        self.touched.extend(touched);
    }

    /// Forget every touched entity, the folding's included, so that it
    /// serializes with none.
    #[cfg_attr(not(feature = "index"), allow(dead_code))]
    pub(crate) fn forget_touched(&mut self) {
        self.folding.take_touched();
        self.touched.clear();
    }

    /// Fold `facts`, in log order, and return the entities touched; see
    /// the [type docs](Self). New aggregates are built by `init`, which
    /// receives the key: the entity, or the head of its class.
    ///
    /// Like [`aggregate_facts_into_with`](crate::aggregate_facts_into_with),
    /// `init` is called when an Assert reaches an entity with no aggregate,
    /// and also for each rebuild.
    pub fn apply_facts<I>(&mut self, facts: I, init: impl FnMut(&E) -> A) -> HashSet<E>
    where
        I: IntoIterator<Item = Fact<E, V, S>>,
    {
        self.apply_open_facts(facts.into_iter().map(known), init)
    }

    /// Fold [`OpenFact`]s, in log order, like
    /// [`apply_facts`](Self::apply_facts): [`Attr::Unknown`] values reach
    /// [`FactAggregator::apply_unknown`], as in
    /// [`aggregate_open_facts_into_with`](crate::aggregate_open_facts_into_with).
    /// An unknown attribute's lineage is the one the policy's rule gives its
    /// tag.
    pub fn apply_open_facts<I>(&mut self, facts: I, mut init: impl FnMut(&E) -> A) -> HashSet<E>
    where
        I: IntoIterator<Item = OpenFact<E, V, S>>,
    {
        let mut touched = HashSet::new();
        for fact in facts {
            self.apply_one(fact, &mut init, &mut touched);
        }
        for entity in std::mem::take(&mut self.dirty) {
            self.rebuild(&entity, &mut init, &mut touched);
        }
        // Reported through `touched`; keep the checkpoint small.
        self.folding.take_touched();
        touched
    }

    fn apply_one(
        &mut self,
        fact: OpenFact<E, V, S>,
        init: &mut impl FnMut(&E) -> A,
        touched: &mut HashSet<E>,
    ) {
        let entity = fact.entity();
        let head = self.folding.head(entity).clone();
        if self.dirty.contains(&head) {
            self.rebuild(&head, init, touched);
        }
        let lineage = self.folding.lineage(fact.value());
        // Only the head's own entries count under KeepTarget and Drop.
        let own_before = *entity == head
            && matches!(lineage, Lineage::KeepTarget | Lineage::Drop)
            && self.folding.has_live_of_key(&head, fact.value());

        let status = Kind::of(self.folding.status(entity));
        let observed = self.folding.observe_open_tracked(&fact);
        if Kind::of(self.folding.status(entity)) != status {
            touched.insert(entity.clone());
        }
        touched.extend(observed.changed.iter().cloned());
        self.dirty.extend(observed.changed);

        let head = self.folding.head(entity).clone();
        if self.dirty.contains(&head) {
            return; // The rebuild replays the fact.
        }
        if !self.folding.structure.members.contains_key(&head) {
            // A class of one: exactly `aggregate_facts_into_with`.
            fold_into_with::<E, V, S, A, _>(
                &mut self.aggregates,
                std::iter::once(fact),
                &mut *init,
                |key| {
                    touched.insert(key);
                },
            );
            return;
        }
        match self.route(
            &fact,
            &head,
            lineage,
            own_before,
            (observed.seq, observed.cancelled),
        ) {
            Route::Skip => return,
            Route::Pass => {
                if let Some(aggregate) = self.aggregates.get_mut(&head) {
                    let retract = fact.operation() == Operation::Retract;
                    FoldItem::<E, V, S>::dispatch(fact, aggregate);
                    // As `aggregate_facts_into_with` does after a Retract.
                    if retract && aggregate.is_retired() {
                        self.aggregates.remove(&head);
                    }
                    touched.insert(head);
                    return;
                }
            }
            Route::Rebuild => {}
        }
        self.dirty.insert(head);
    }

    /// How `fact`, just observed on a member of `head`'s class (which has
    /// members, and kept its head), reaches the head's aggregate. Decided
    /// from the ledgers alone, so the same way however the log is split
    /// into batches. `own_before`: whether the head had a live value of
    /// the fact's attribute before the fact, when `lineage` reads only
    /// the head's own and the fact is on the head. `seq` is the fact's
    /// tick, and `cancelled` whether it was a Retract that cancelled a
    /// live value.
    fn route(
        &self,
        fact: &OpenFact<E, V, S>,
        head: &E,
        lineage: Lineage,
        own_before: bool,
        (seq, cancelled): (u64, bool),
    ) -> Route {
        let (origin, value) = (fact.entity(), fact.value());
        let pass_if = |pass: bool| if pass { Route::Pass } else { Route::Rebuild };
        match (lineage, fact.operation()) {
            (Lineage::Merge, Operation::Assert) => {
                pass_if(self.merge_assert_passes(fact, head, seq))
            }
            // The value leaves the view with its only origin.
            (Lineage::Merge, Operation::Retract) => {
                pass_if(cancelled && !self.held_elsewhere(origin, value, head))
            }
            // Members never contribute.
            (Lineage::Drop, _) if origin != head => Route::Skip,
            // Members do not contribute while the head has its own.
            (Lineage::KeepTarget, _) if origin != head => {
                if self.folding.has_live_of_key(head, value) {
                    Route::Skip
                } else {
                    Route::Rebuild
                }
            }
            // The head's own entries, before and after: they are the view.
            (Lineage::KeepTarget | Lineage::Drop, _) => {
                pass_if(own_before && self.folding.has_live_of_key(head, value))
            }
        }
    }

    /// Whether a member of `head`'s class other than `origin` holds `value`
    /// live.
    fn held_elsewhere(&self, origin: &E, value: &Attr<V>, head: &E) -> bool {
        self.folding
            .members(head)
            .iter()
            .filter(|member| *member != origin)
            .any(|member| {
                self.folding
                    .ledger(member)
                    .is_some_and(|ledger| ledger.get(value).is_some())
            })
    }

    /// Whether `fact`, an Assert under [`Lineage::Merge`] observed at `seq`
    /// on a member of `head`'s class, leaves the value's earliest stamp in
    /// the class where it was.
    fn merge_assert_passes(&self, fact: &OpenFact<E, V, S>, head: &E, seq: u64) -> bool {
        let value = fact.value();
        let origin = fact.entity();
        let live = self
            .folding
            .ledger(origin)
            .and_then(|ledger| ledger.get(value));
        let Some(live) = live else {
            return false;
        };
        if live.first.seq != seq {
            return true; // Already live on its origin: `first` stays.
        }
        // Newly live on its origin: its `first` is the class's unless
        // another member asserted it later in time.
        let stamp = live.first;
        let new_assert_is_earlier = |member: &E| -> bool {
            self.folding
                .ledger(member)
                .and_then(|ledger| ledger.get(value))
                .is_some_and(|other| other.first > stamp)
        };
        !self
            .folding
            .members(head)
            .iter()
            .filter(|member| *member != origin)
            .any(new_assert_is_earlier)
    }

    /// Rebuild `entity`'s aggregate from its view; see the
    /// [type docs](Self).
    fn rebuild(&mut self, entity: &E, init: &mut impl FnMut(&E) -> A, touched: &mut HashSet<E>) {
        self.dirty.remove(entity);
        touched.insert(entity.clone());
        let rebuilt = self
            .folding
            .view(entity)
            .and_then(|view| replay(&view, init));
        match rebuilt {
            Some(aggregate) => {
                self.aggregates.insert(entity.clone(), aggregate);
            }
            None => {
                self.aggregates.remove(entity);
            }
        }
    }

    /// The aggregate of `entity`, if it has one: `None` for an entity
    /// folded into another head (see [`get_resolved`](Self::get_resolved)),
    /// and for one with no aggregate.
    pub fn get(&self, entity: &E) -> Option<&A> {
        self.aggregates.get(entity)
    }

    /// The head of `entity`'s class (see [`Folding::head`]) and its
    /// aggregate, if it has one. Resolve refs with it.
    pub fn get_resolved<'a>(&'a self, entity: &'a E) -> Option<(&'a E, &'a A)> {
        self.aggregates.get_key_value(self.folding.head(entity))
    }

    /// The status of `entity`; see [`Folding::status`].
    pub fn status(&self, entity: &E) -> EntityStatus<'_, E> {
        self.folding.status(entity)
    }

    /// Every aggregate, by entity: heads and entities not folded, never an
    /// entity folded into another head.
    pub fn aggregates(&self) -> &HashMap<E, A> {
        &self.aggregates
    }

    /// The folding underneath, to read classes and views.
    pub fn folding(&self) -> &Folding<E, V, S, K> {
        &self.folding
    }
}

/// `init(head)` with `view`'s allowed first and last lines replayed in
/// order of their stamps; `None` if nothing was replayed or the aggregate
/// is then retired.
fn replay<E, V, S, A, K>(
    view: &FoldedEntity<'_, E, V, S, K>,
    init: &mut impl FnMut(&E) -> A,
) -> Option<A>
where
    E: Eq + Clone,
    V: Eq + Clone,
    S: Clone,
    A: FactAggregator<E, V, S>,
    K: Eq + Clone,
{
    let attrs = view.attrs();
    let mut lines: Vec<(Stamp, &E, &Attr<V>, &S)> = Vec::new();
    for attr in &attrs {
        for live in attr.union() {
            for origin in &live.origins {
                lines.push((origin.first, origin.entity, live.value, origin.source));
                if origin.last != origin.first {
                    lines.push((origin.last, origin.entity, live.value, origin.source));
                }
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    // Stamps are unique: every fact takes the next tick.
    lines.sort_by_key(|line| line.0);
    let mut aggregate = init(view.head());
    for (stamp, origin, value, source) in lines {
        let fact = Fact::new(
            origin.clone(),
            value.clone(),
            stamp.at,
            source.clone(),
            Operation::Assert,
        );
        FoldItem::<E, V, S>::dispatch(fact, &mut aggregate);
    }
    (!aggregate.is_retired()).then_some(aggregate)
}

/// How a fact on a class with members reaches the head's aggregate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// Not at all: the view does not change.
    Skip,
    /// Dispatched as is, with its own entity as the origin.
    Pass,
    /// The head is rebuilt from its view.
    Rebuild,
}

/// The kind of an [`EntityStatus`], without the head: a change of head is
/// a structural change, reported on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Live,
    FoldedInto,
    Retired,
    Unknown,
}

impl Kind {
    fn of<E>(status: EntityStatus<'_, E>) -> Self {
        match status {
            EntityStatus::Live => Kind::Live,
            EntityStatus::FoldedInto(_) => Kind::FoldedInto,
            EntityStatus::Retired => Kind::Retired,
            EntityStatus::Unknown => Kind::Unknown,
        }
    }
}

/// `fact` as an [`OpenFact`] with a known value.
fn known<E, V, S>(fact: Fact<E, V, S>) -> OpenFact<E, V, S> {
    let (entity, value, at, source, operation) = fact.into_parts();
    Fact::new(entity, Attr::Known(value), at, source, operation)
}

#[cfg(test)]
mod tests;
