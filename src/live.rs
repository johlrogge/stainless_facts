//! Live sets: the ADR-001 liveness rule as a reusable fold primitive.
//!
//! [`LiveSet`] holds the live values of one attribute on one entity, with
//! when each was first and last asserted and by whom. The fold strategies are
//! thin views over it:
//!
//! - [`LatestWins`]: a single-valued attribute whose current value is the
//!   most recently asserted live one;
//! - [`EarliestWins`]: a single-valued attribute whose current value is the
//!   first asserted live one;
//! - [`Union`]: a multi-valued attribute, every live value in first-assert
//!   order.
//!
//! # Rules
//!
//! These implement the ADR-001 liveness rule: a value is live iff the last
//! fact on it in log order is an Assert.
//!
//! - **A retract matches on value only**, with `V: Eq`. Its timestamp and
//!   source are never compared: they describe the retraction, not the
//!   assertion it cancels. A retract of a value that is not live is a no-op,
//!   not an error.
//! - **A redundant re-assert adds no copy.** There is never more than one
//!   live copy of a value, so one retract always removes it. The re-assert
//!   refreshes the value's [`last`](Live::last) stamp and its
//!   [`source`](Live::source) if it is more recent (its [`Stamp`] is
//!   greater), and always keeps its [`first`](Live::first) stamp. So Bpm 120
//!   (t1), Bpm 130 (t2), Bpm 120 (t3) gives a [`LatestWins`] current value
//!   of 120, while a backdated re-assert of 120 at t0 would change nothing.
//! - **Recency is by [`Stamp`]:** the fact's timestamp first, then the
//!   set's own assert counter. Ties on equal timestamps are broken by log
//!   order within this set. That order is fold-local: two folds agree on it
//!   if their sets saw the same-timestamp asserts in the same relative order,
//!   as byte-identical replicas do.
//! - **Cardinality-one is a view, not a write-time constraint.** Asserting a
//!   new value never removes the old one, and retracting the current value
//!   falls back to the previous live one (retracting a user BPM override
//!   restores the scanned BPM). A writer that means "replace" emits
//!   `Retract(old)` and `Assert(new)` in one batch. A live set grows until
//!   old values are retracted.
//!
//! The rule needs `V: Eq` only, not `Hash` or `Ord`, so float payloads (with
//! a structural, hand-written `Eq`) and [`Attr`](crate::Attr) with
//! [`UnknownAttribute`](crate::UnknownAttribute) work. For unknown
//! attributes the identity is `t` plus the JSON `v`, so JSON `1` and `1.0`
//! are different values.
//!
//! The state, including the assert counter, is plain data: folding a prefix,
//! checkpointing the set (it is `Serialize` and `Deserialize`) and folding
//! the rest gives the same set as folding the whole log.
//!
//! See ADR-001 in the repository:
//! docs/adr/001-retraction-identity-and-occurrence-modelling.md
//!
//! # Example
//!
//! An aggregate holding a [`LatestWins`] for a scalar and a [`Union`] for a
//! multi-valued attribute. It overrides
//! [`FactAggregator::apply`](crate::FactAggregator::apply) to see each fact's
//! timestamp, routes each attribute to its set with
//! [`update`](LiveSet::update), and is retired when both are empty:
//!
//! ```
//! use chrono::{DateTime, Utc};
//! use stainless_facts::{aggregate_facts, Fact, FactAggregator, LatestWins, Operation, Union};
//!
//! #[derive(Debug, Clone, PartialEq, Eq)]
//! enum Value {
//!     Bpm(u16),
//!     Tag(String),
//! }
//!
//! type Source = &'static str;
//!
//! #[derive(Default)]
//! struct Track {
//!     bpm: LatestWins<u16, Source>,
//!     tags: Union<String, Source>,
//! }
//!
//! impl FactAggregator<u64, Value, Source> for Track {
//!     fn apply(&mut self, fact: &Fact<u64, Value, Source>) {
//!         let (op, at, by) = (fact.operation(), *fact.timestamp(), fact.source());
//!         match fact.value() {
//!             Value::Bpm(bpm) => {
//!                 self.bpm.update(op, bpm, at, by);
//!             }
//!             Value::Tag(tag) => {
//!                 self.tags.update(op, tag, at, by);
//!             }
//!         }
//!     }
//!
//!     fn assert(&mut self, _: &Value, _: &Source) {
//!         unreachable!("apply handles every fact")
//!     }
//!
//!     fn retract(&mut self, _: &Value, _: &Source) {
//!         unreachable!("apply handles every fact")
//!     }
//!
//!     fn is_retired(&self) -> bool {
//!         self.bpm.is_empty() && self.tags.is_empty()
//!     }
//! }
//!
//! let at = |s: i64| DateTime::<Utc>::from_timestamp(1_700_000_000 + s, 0).unwrap();
//! let fact = |e, v, s, by, op| Fact::new(e, v, at(s), by, op);
//! let tracks = aggregate_facts::<_, _, _, Track, _>(vec![
//!     fact(1, Value::Bpm(120), 1, "scanner", Operation::Assert),
//!     fact(1, Value::Bpm(128), 2, "user", Operation::Assert),
//!     fact(1, Value::Tag("rock".into()), 3, "user", Operation::Assert),
//!     fact(1, Value::Tag("live".into()), 4, "user", Operation::Assert),
//!     // Undo the user's override: falls back to the scanned BPM.
//!     fact(1, Value::Bpm(128), 5, "user", Operation::Retract),
//!     fact(1, Value::Tag("live".into()), 6, "user", Operation::Retract),
//!     // Everything on track 2 is retracted, so it is retired.
//!     fact(2, Value::Bpm(90), 7, "scanner", Operation::Assert),
//!     fact(2, Value::Bpm(90), 8, "cleanup", Operation::Retract),
//! ]);
//!
//! let track = &tracks[&1];
//! assert_eq!(track.bpm.current(), Some(&120));
//! assert_eq!(track.bpm.current_live().map(|live| live.source), Some("scanner"));
//! assert_eq!(track.tags.values().collect::<Vec<_>>(), vec!["rock"]);
//! assert!(!tracks.contains_key(&2));
//! ```

use crate::{Fact, Operation};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// When a value was asserted, as seen by one [`LiveSet`].
///
/// Ordered by `(at, seq)`: by the fact's timestamp, then by `seq`, a counter
/// increasing in log order across the sets compared, which breaks ties on
/// equal timestamps by log order. A lone [`LiveSet`] uses its own assert
/// counter: every assert the set sees, new or redundant, takes the next
/// `seq`, so no two stamps in one set are equal.
///
/// `seq` is fold-local: it is never written to the log or used as identity.
/// It is carried in the fold's state (a set's counter is part of the set),
/// so a fold resumed from a checkpoint continues the count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Stamp {
    /// The timestamp of the asserting fact.
    pub at: DateTime<Utc>,
    /// A counter increasing in log order across the sets compared; a lone
    /// [`LiveSet`] uses its own: 0 for the first assert the set saw, 1 for
    /// the next, and so on.
    pub seq: u64,
}

/// A live value in a [`LiveSet`], with its provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Live<V, S> {
    /// The value.
    pub value: V,
    /// The assert that made the value live. A redundant re-assert keeps it;
    /// an assert after a retract starts a new one.
    pub first: Stamp,
    /// The most recent assert of the value since `first`, redundant or not:
    /// the one with the greatest [`Stamp`]. Never less than `first`.
    pub last: Stamp,
    /// The source of the assert in `last`. Retract sources are never
    /// recorded.
    pub source: S,
}

/// What [`LiveSet::assert`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Asserted {
    /// The value was not live, and now is.
    New,
    /// The value was already live. No copy was added; its `last` stamp and
    /// source were refreshed if this assert is more recent.
    Redundant,
}

/// What [`LiveSet::retract`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Retracted<V, S> {
    /// The equal live value was cancelled; here it is, as it was.
    Cancelled(Live<V, S>),
    /// No equal value was live: a no-op.
    Absent,
}

/// The live values of one attribute on one entity, under the ADR-001
/// liveness rule; see the [module docs](crate::live) for the rules.
///
/// Feed it the facts of one attribute on one entity, in log order, with
/// [`apply`](Self::apply) or [`assert`](Self::assert) and
/// [`retract`](Self::retract). Read it directly, or through a view:
/// [`LatestWins`], [`EarliestWins`] or [`Union`].
///
/// To route a fact whose value type is your attribute enum, unpack it and
/// call [`update`](Self::update) with the operation, one arm per attribute.
///
/// # Complexity
///
/// It is backed by a `Vec` kept in first-assert order, and matching is a
/// linear scan with `==`. That keeps the bound at `V: Eq` and suits the few
/// live values an attribute usually has. Each assert, retract,
/// [`get`](Self::get) and [`latest`](Self::latest) is O(n) in the number of
/// live values, so a fold is O(n²) in the number of distinct live values.
/// A hashed variant (needing `V: Hash`) could be added later if large live
/// sets turn out to need it.
///
/// The sets need `V: Eq` for anything that matches values (`assert`,
/// `retract`, `apply`, `update`, `get`, `contains`); reading needs no bounds.
///
/// # Equality
///
/// `PartialEq` compares the whole state: the live values with their stamps
/// and sources, *and* the assert counter. Two sets with the same live values
/// can differ in their stamps' `seq` (for example when one saw an extra
/// redundant assert) and so be unequal. To compare liveness, compare views
/// ([`Union::values`], [`LatestWins::current`]) or projections of
/// [`iter`](Self::iter), such as the values alone.
///
/// It derives `Serialize` and `Deserialize` for checkpoints. Deserializing
/// does not validate the state, so only deserialize what a `LiveSet`
/// serialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSet<V, S> {
    /// The live values, sorted by `first`.
    live: Vec<Live<V, S>>,
    /// The `seq` of the next assert.
    next_seq: u64,
}

impl<V, S> Default for LiveSet<V, S> {
    fn default() -> Self {
        Self {
            live: Vec::new(),
            next_seq: 0,
        }
    }
}

impl<V, S> LiveSet<V, S> {
    /// Every live value, in first-assert order: sorted by
    /// [`first`](Live::first).
    pub fn iter(&self) -> impl Iterator<Item = &Live<V, S>> {
        self.live.iter()
    }

    /// Every live value, in first-assert order, as a slice.
    #[cfg_attr(not(feature = "index"), allow(dead_code))]
    pub(crate) fn as_slice(&self) -> &[Live<V, S>] {
        &self.live
    }

    /// The `seq` the next assert takes.
    #[cfg_attr(not(feature = "index"), allow(dead_code))]
    pub(crate) fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// The most recently asserted live value: the one with the greatest
    /// [`last`](Live::last) stamp. A redundant re-assert counts as an assert.
    pub fn latest(&self) -> Option<&Live<V, S>> {
        self.live.iter().max_by_key(|live| live.last)
    }

    /// The first asserted live value: the one with the least
    /// [`first`](Live::first) stamp.
    pub fn earliest(&self) -> Option<&Live<V, S>> {
        self.live.first()
    }

    /// The number of live values.
    pub fn len(&self) -> usize {
        self.live.len()
    }

    /// Whether no value is live. Use it for
    /// [`FactAggregator::is_retired`](crate::FactAggregator::is_retired).
    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }
}

impl<V: Eq, S> LiveSet<V, S> {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Assert `value`, recorded at `at` by `source`.
    ///
    /// If an equal value is live, this is redundant: no copy is added, the
    /// live value's [`last`](Live::last) stamp and [`source`](Live::source)
    /// are refreshed if this assert is more recent (its [`Stamp`] is
    /// greater), and its [`first`](Live::first) stamp is kept. A backdated
    /// re-assert, with an earlier timestamp than `last`, changes neither.
    /// Otherwise the value becomes live with both stamps set to this assert.
    /// Either way the assert takes the next [`seq`](Stamp::seq).
    pub fn assert(&mut self, value: V, at: DateTime<Utc>, source: S) -> Asserted {
        let stamp = Stamp {
            at,
            seq: self.next_seq,
        };
        self.assert_stamped(value, stamp, source)
    }

    /// Assert `value` with a caller-supplied `stamp`, as
    /// [`assert`](Self::assert) does with the set's own counter.
    ///
    /// The caller guarantees that `stamp.seq` strictly increases in log
    /// order across every set whose stamps are compared, for example by
    /// feeding them all from one counter. Within this set the ordering is
    /// then identical to `assert`'s; the set's own counter moves past
    /// `stamp.seq`, so a later `assert` still sorts after it.
    pub(crate) fn assert_stamped(&mut self, value: V, stamp: Stamp, source: S) -> Asserted {
        debug_assert!(
            stamp.seq >= self.next_seq,
            "seq must strictly increase in log order"
        );
        self.next_seq = stamp.seq + 1;
        if let Some(live) = self.live.iter_mut().find(|live| live.value == value) {
            // A backdated re-assert must not move `last` backwards.
            if stamp > live.last {
                live.last = stamp;
                live.source = source;
            }
            return Asserted::Redundant;
        }
        let index = self.live.partition_point(|live| live.first < stamp);
        self.live.insert(
            index,
            Live {
                value,
                first: stamp,
                last: stamp,
                source,
            },
        );
        Asserted::New
    }

    /// A set from stored parts: the live values with their stamps, in
    /// first-assert order, and the `seq` of the next assert. Checked:
    /// sorted strictly by `first`, `first <= last` (also by `seq`), every
    /// `seq` below `next_seq`, the `first` seqs distinct, and no value
    /// twice.
    #[cfg_attr(not(feature = "index"), allow(dead_code))]
    pub(crate) fn from_parts(live: Vec<Live<V, S>>, next_seq: u64) -> Result<Self, &'static str> {
        if !live.windows(2).all(|w| w[0].first < w[1].first) {
            return Err("live values not sorted by their first assert");
        }
        let mut seqs = std::collections::BTreeSet::new();
        for (i, value) in live.iter().enumerate() {
            if value.first > value.last || value.first.seq > value.last.seq {
                return Err("live value asserted last before first");
            }
            if value.last.seq >= next_seq {
                return Err("live value stamped at or past the next seq");
            }
            if !seqs.insert(value.first.seq) {
                return Err("live values share a seq");
            }
            if live[..i].iter().any(|other| other.value == value.value) {
                return Err("live value listed twice");
            }
        }
        Ok(Self { live, next_seq })
    }

    /// Retract `value`: cancel the live value equal to it, if any.
    ///
    /// Matching is by `==` on the value only; there is no timestamp or
    /// source to compare, because those describe the retraction, not the
    /// assertion it cancels. A retract of a value that is not live is a
    /// no-op and returns [`Retracted::Absent`].
    pub fn retract(&mut self, value: &V) -> Retracted<V, S> {
        match self.live.iter().position(|live| &live.value == value) {
            Some(index) => Retracted::Cancelled(self.live.remove(index)),
            None => Retracted::Absent,
        }
    }

    /// Apply one fact: an Assert is [`assert`](Self::assert)ed with the
    /// fact's timestamp and source, a Retract is
    /// [`retract`](Self::retract)ed, ignoring its timestamp and source. The
    /// entity is not looked at: feed a set the facts of one entity.
    pub fn apply<E>(&mut self, fact: &Fact<E, V, S>)
    where
        V: Clone,
        S: Clone,
    {
        self.update(
            fact.operation(),
            fact.value(),
            *fact.timestamp(),
            fact.source(),
        );
    }

    /// Route one operation to [`assert`](Self::assert) or
    /// [`retract`](Self::retract), for an aggregate that has unpacked a fact
    /// whose value type differs from the set's (one arm per attribute).
    ///
    /// On [`Operation::Assert`] it clones `value` and `source` and returns
    /// what the assert did. On [`Operation::Retract`] it retracts `value`,
    /// ignoring `at` and `source`, clones nothing and returns `None`, whether
    /// or not the value was live; call [`retract`](Self::retract) to find
    /// out.
    pub fn update(
        &mut self,
        op: Operation,
        value: &V,
        at: DateTime<Utc>,
        source: &S,
    ) -> Option<Asserted>
    where
        V: Clone,
        S: Clone,
    {
        match op {
            Operation::Assert => Some(self.assert(value.clone(), at, source.clone())),
            Operation::Retract => {
                self.retract(value);
                None
            }
        }
    }

    /// The live value equal to `value`, if any.
    pub fn get(&self, value: &V) -> Option<&Live<V, S>> {
        self.live.iter().find(|live| &live.value == value)
    }

    /// Whether a value equal to `value` is live.
    pub fn contains(&self, value: &V) -> bool {
        self.get(value).is_some()
    }
}

macro_rules! view {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name<V, S>(LiveSet<V, S>);

        impl<V, S> Default for $name<V, S> {
            fn default() -> Self {
                Self(LiveSet::default())
            }
        }

        impl<V, S> From<LiveSet<V, S>> for $name<V, S> {
            fn from(set: LiveSet<V, S>) -> Self {
                Self(set)
            }
        }

        impl<V, S> $name<V, S> {
            /// The underlying [`LiveSet`], with every live value.
            pub fn as_set(&self) -> &LiveSet<V, S> {
                &self.0
            }

            /// Unwrap the underlying [`LiveSet`].
            pub fn into_set(self) -> LiveSet<V, S> {
                self.0
            }

            /// The number of live values; see [`LiveSet::len`].
            pub fn len(&self) -> usize {
                self.0.len()
            }

            /// Whether no value is live; see [`LiveSet::is_empty`].
            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }
        }

        impl<V: Eq, S> $name<V, S> {
            /// An empty view.
            pub fn new() -> Self {
                Self::default()
            }

            /// Assert `value`; see [`LiveSet::assert`].
            pub fn assert(&mut self, value: V, at: DateTime<Utc>, source: S) -> Asserted {
                self.0.assert(value, at, source)
            }

            /// Retract `value`, matched by value only; see [`LiveSet::retract`].
            pub fn retract(&mut self, value: &V) -> Retracted<V, S> {
                self.0.retract(value)
            }

            /// Apply one fact; see [`LiveSet::apply`].
            pub fn apply<E>(&mut self, fact: &Fact<E, V, S>)
            where
                V: Clone,
                S: Clone,
            {
                self.0.apply(fact)
            }

            /// Route one operation to `assert` or `retract`; see
            /// [`LiveSet::update`].
            pub fn update(
                &mut self,
                op: Operation,
                value: &V,
                at: DateTime<Utc>,
                source: &S,
            ) -> Option<Asserted>
            where
                V: Clone,
                S: Clone,
            {
                self.0.update(op, value, at, source)
            }
        }
    };
}

view! {
    /// A single-valued attribute whose current value is the most recently
    /// asserted live value: a view over a [`LiveSet`].
    ///
    /// Cardinality-one is a view, not a write-time constraint (ADR-001):
    /// every asserted value stays live until it is retracted, so retracting
    /// the current value falls back to the previous live one. A writer that
    /// means "replace" emits `Retract(old)` and `Assert(new)` in one batch.
    /// A redundant re-assert makes a value current again if it is more
    /// recent: Bpm 120 (t1), Bpm 130 (t2), Bpm 120 (t3) gives 120. Ties on equal timestamps go to
    /// the later assert in log order. See the [module docs](crate::live).
    LatestWins
}

impl<V, S> LatestWins<V, S> {
    /// The current value: the live value with the greatest
    /// [`last`](Live::last) stamp ([`LiveSet::latest`]).
    pub fn current(&self) -> Option<&V> {
        self.current_live().map(|live| &live.value)
    }

    /// The current value with its stamps and source.
    pub fn current_live(&self) -> Option<&Live<V, S>> {
        self.0.latest()
    }
}

view! {
    /// A single-valued attribute whose current value is the first asserted
    /// live value: a view over a [`LiveSet`].
    ///
    /// A redundant re-assert does not move a value's first assert; a
    /// retract and a new assert do. Retracting the current value falls back
    /// to the next earliest live one. Ties on equal timestamps go to the
    /// earlier assert in log order. See the [module docs](crate::live).
    EarliestWins
}

impl<V, S> EarliestWins<V, S> {
    /// The current value: the live value with the least
    /// [`first`](Live::first) stamp ([`LiveSet::earliest`]).
    pub fn current(&self) -> Option<&V> {
        self.current_live().map(|live| &live.value)
    }

    /// The current value with its stamps and source.
    pub fn current_live(&self) -> Option<&Live<V, S>> {
        self.0.earliest()
    }
}

view! {
    /// A multi-valued attribute: every live value, as a view over a
    /// [`LiveSet`].
    ///
    /// Retracting a value removes only that value. A redundant re-assert
    /// adds no copy and keeps the value's place. See the
    /// [module docs](crate::live).
    Union
}

impl<V, S> Union<V, S> {
    /// Every live value, in first-assert order: sorted by
    /// [`first`](Live::first), so by timestamp, then log order. This order
    /// is deterministic for a given log.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.0.iter().map(|live| &live.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{aggregate_facts_into, Attr, FactAggregator, UnknownAttribute};
    use proptest::prelude::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn t(n: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + n, 0).expect("valid timestamp")
    }

    fn stamp(n: i64, seq: u64) -> Stamp {
        Stamp { at: t(n), seq }
    }

    #[test]
    fn redundant_reassert_refreshes_last_and_source_and_keeps_first() {
        let mut bpm = LatestWins::new();
        assert_eq!(bpm.assert(120, t(1), "scan"), Asserted::New);
        assert_eq!(bpm.assert(130, t(2), "user"), Asserted::New);
        assert_eq!(bpm.assert(120, t(3), "user"), Asserted::Redundant);

        assert_eq!(bpm.current(), Some(&120));
        assert_eq!(bpm.len(), 2);
        let live = bpm.current_live().expect("120 is live");
        assert_eq!(live.first, stamp(1, 0));
        assert_eq!(live.last, stamp(3, 2));
        assert_eq!(live.source, "user");
    }

    #[test]
    fn a_backdated_redundant_reassert_does_not_move_last_backwards() {
        let mut bpm = LatestWins::new();
        bpm.assert(120, t(5), "user");
        bpm.assert(130, t(4), "scan");
        assert_eq!(bpm.assert(120, t(1), "late-import"), Asserted::Redundant);

        assert_eq!(bpm.current(), Some(&120));
        let live = bpm.current_live().expect("120 is live");
        assert_eq!(live.first, stamp(5, 0));
        assert_eq!(live.last, stamp(5, 0));
        assert_eq!(live.source, "user");
    }

    #[test]
    fn latest_wins_falls_back_to_the_next_latest_on_retract_of_current() {
        let mut bpm = LatestWins::new();
        bpm.assert(120, t(1), "scan");
        bpm.assert(128, t(2), "scan");
        bpm.assert(130, t(3), "user");

        let cancelled = bpm.retract(&130);
        assert!(matches!(
            cancelled,
            Retracted::Cancelled(Live { value: 130, .. })
        ));
        assert_eq!(bpm.current(), Some(&128));
        bpm.retract(&128);
        assert_eq!(bpm.current(), Some(&120));
        bpm.retract(&120);
        assert_eq!(bpm.current(), None);
        assert!(bpm.is_empty());
    }

    #[test]
    fn retract_of_a_non_current_value_does_not_change_current() {
        let mut bpm = LatestWins::new();
        bpm.assert(120, t(1), "scan");
        bpm.assert(128, t(2), "scan");
        bpm.assert(130, t(3), "user");

        bpm.retract(&128);
        assert_eq!(bpm.current(), Some(&130));
        bpm.retract(&120);
        assert_eq!(bpm.current(), Some(&130));
        assert_eq!(bpm.len(), 1);
    }

    #[test]
    fn a_tie_on_equal_timestamps_is_decided_by_log_order() {
        let mut latest = LatestWins::new();
        let mut earliest = EarliestWins::new();
        for (value, source) in [(120, "a"), (130, "b")] {
            latest.assert(value, t(0), source);
            earliest.assert(value, t(0), source);
        }
        assert_eq!(latest.current(), Some(&130));
        assert_eq!(earliest.current(), Some(&120));

        // A redundant re-assert at the same timestamp is later in the log.
        latest.assert(120, t(0), "c");
        earliest.assert(130, t(0), "c");
        assert_eq!(latest.current(), Some(&120));
        assert_eq!(earliest.current(), Some(&120));
    }

    #[test]
    fn recency_is_by_timestamp_before_log_order() {
        let mut bpm = LatestWins::new();
        bpm.assert(130, t(5), "user");
        // Later in the log, but with an earlier timestamp.
        bpm.assert(120, t(1), "scan");
        assert_eq!(bpm.current(), Some(&130));
        assert_eq!(bpm.as_set().earliest().map(|l| l.value), Some(120));
    }

    #[test]
    fn earliest_wins_keeps_the_first_assert_across_redundant_reasserts() {
        let mut origin = EarliestWins::new();
        origin.assert("scanner", t(1), 1);
        origin.assert("import", t(2), 2);
        origin.assert("scanner", t(3), 3);
        assert_eq!(origin.current(), Some(&"scanner"));
        let live = origin.current_live().expect("live");
        assert_eq!(
            (live.first, live.last, live.source),
            (stamp(1, 0), stamp(3, 2), 3)
        );

        origin.retract(&"scanner");
        assert_eq!(origin.current(), Some(&"import"));
        // Re-asserted after a retract: a new first.
        origin.assert("scanner", t(4), 4);
        assert_eq!(origin.current(), Some(&"import"));
        assert_eq!(
            origin.as_set().get(&"scanner").map(|l| l.first),
            Some(stamp(4, 3))
        );
    }

    #[test]
    fn union_retracting_one_removes_only_that_one() {
        let mut tags = Union::new();
        for (i, tag) in ["rock", "live", "90s"].into_iter().enumerate() {
            tags.assert(tag.to_owned(), t(i as i64), "me");
        }

        tags.retract(&"live".to_owned());

        assert_eq!(tags.values().collect::<Vec<_>>(), vec!["rock", "90s"]);
        assert!(!tags.as_set().contains(&"live".to_owned()));
    }

    #[test]
    fn union_values_are_ordered_by_first_assert() {
        let mut tags = Union::new();
        tags.assert("b", t(2), ());
        tags.assert("a", t(1), ());
        tags.assert("c", t(2), ());
        // A redundant re-assert keeps the value's place.
        tags.assert("a", t(9), ());
        assert_eq!(
            tags.values().copied().collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn union_reassert_after_a_retract_moves_the_value_to_the_end() {
        let mut tags = Union::new();
        tags.assert("a", t(1), ());
        tags.assert("b", t(2), ());
        tags.assert("c", t(3), ());
        tags.retract(&"a");
        tags.assert("a", t(4), ());
        assert_eq!(
            tags.values().copied().collect::<Vec<_>>(),
            vec!["b", "c", "a"]
        );
    }

    #[test]
    fn an_absent_retract_is_a_noop() {
        let mut set = LiveSet::new();
        set.assert(1, t(1), "a");
        let before = set.clone();

        assert_eq!(set.retract(&2), Retracted::Absent);
        assert_eq!(set, before);
        set.retract(&1);
        assert_eq!(set.retract(&1), Retracted::Absent);
        assert!(set.is_empty());
    }

    #[test]
    fn apply_dispatches_on_operation_and_matches_retracts_on_value_only() {
        let fact = |value, n, source, op| Fact::new("track", value, t(n), source, op);
        let mut set = LiveSet::new();
        set.apply(&fact(120u16, 1, "scan", Operation::Assert));
        set.apply(&fact(130, 2, "user", Operation::Assert));
        // Another source and timestamp: still cancels the equal value.
        set.apply(&fact(130, 0, "cleanup-tool-v2", Operation::Retract));
        // Absent: a no-op.
        set.apply(&fact(140, 3, "user", Operation::Retract));

        assert_eq!(set.iter().map(|l| l.value).collect::<Vec<_>>(), vec![120]);
        let live = set.get(&120).expect("live");
        assert_eq!(
            (live.first, live.last, live.source),
            (stamp(1, 0), stamp(1, 0), "scan")
        );
        assert_eq!(set.latest(), set.earliest());
    }

    #[test]
    fn update_routes_on_operation_and_clones_only_on_assert() {
        let mut set = LiveSet::new();
        let by = "user".to_owned();
        assert_eq!(
            set.update(Operation::Assert, &120u16, t(1), &by),
            Some(Asserted::New)
        );
        assert_eq!(
            set.update(Operation::Assert, &120, t(2), &by),
            Some(Asserted::Redundant)
        );
        assert_eq!(set.update(Operation::Retract, &120, t(3), &by), None);
        assert!(set.is_empty());
        // An absent retract is a no-op, and still returns None.
        assert_eq!(set.update(Operation::Retract, &120, t(4), &by), None);
        assert!(set.is_empty());
        // Only asserts take a seq.
        set.update(Operation::Assert, &130, t(5), &by);
        assert_eq!(set.get(&130).map(|l| l.first), Some(stamp(5, 2)));
    }

    #[test]
    fn update_on_the_views_delegates_to_the_set() {
        let by = "me";
        let mut latest = LatestWins::new();
        let mut earliest = EarliestWins::new();
        let mut union = Union::new();
        for (op, value, n) in [
            (Operation::Assert, 1, 1),
            (Operation::Assert, 2, 2),
            (Operation::Assert, 3, 3),
            (Operation::Retract, 3, 4),
        ] {
            let a = latest.update(op, &value, t(n), &by);
            let b = earliest.update(op, &value, t(n), &by);
            let c = union.update(op, &value, t(n), &by);
            assert_eq!((a, b), (c, c));
        }
        assert_eq!(latest.current(), Some(&2));
        assert_eq!(earliest.current(), Some(&1));
        assert_eq!(union.values().copied().collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(latest.as_set(), union.as_set());
    }

    /// A float payload with a hand-written `Eq` (NaN-free here) and no `Hash`.
    #[derive(Debug, Clone, PartialEq)]
    enum Gain {
        Db(f64),
    }

    impl Eq for Gain {}

    #[test]
    fn a_float_payload_without_hash() {
        let mut gain = LatestWins::new();
        gain.assert(Gain::Db(-3.5), t(1), "scan");
        gain.assert(Gain::Db(1.25), t(2), "user");
        assert_eq!(
            gain.assert(Gain::Db(1.25), t(3), "user"),
            Asserted::Redundant
        );

        assert_eq!(gain.retract(&Gain::Db(2.0)), Retracted::Absent);
        assert_eq!(gain.current(), Some(&Gain::Db(1.25)));
        gain.retract(&Gain::Db(1.25));
        assert_eq!(gain.current(), Some(&Gain::Db(-3.5)));
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Val {
        Tag(String),
    }

    #[test]
    fn unknown_attributes_match_on_t_and_json_v() {
        let unknown = |v| {
            Attr::<Val>::Unknown(UnknownAttribute {
                t: "Section".to_owned(),
                v,
            })
        };
        let mut set = Union::new();
        set.assert(unknown(json!(1)), t(1), "new-writer");
        set.assert(Attr::Known(Val::Tag("x".to_owned())), t(2), "me");
        set.assert(unknown(json!(1)), t(3), "new-writer");
        assert_eq!(set.len(), 2);

        // JSON `1.0` is not `1`: absent.
        assert_eq!(set.retract(&unknown(json!(1.0))), Retracted::Absent);
        assert!(matches!(
            set.retract(&unknown(json!(1))),
            Retracted::Cancelled(_)
        ));
        assert_eq!(
            set.values().collect::<Vec<_>>(),
            vec![&Attr::Known(Val::Tag("x".to_owned()))]
        );
    }

    #[test]
    fn a_checkpoint_round_trips_through_serde() {
        let mut bpm = LatestWins::new();
        bpm.assert(120u16, t(1), "scan".to_owned());
        bpm.assert(130, t(2), "user".to_owned());
        bpm.retract(&130);

        let json = serde_json::to_string(&bpm).expect("serialize");
        let back: LatestWins<u16, String> = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, bpm);
        // The assert counter is part of the state.
        let mut a = bpm.into_set();
        let mut b = back.into_set();
        a.assert(140, t(3), "x".to_owned());
        b.assert(140, t(3), "x".to_owned());
        assert_eq!(a, b);
        assert_eq!(a.get(&140).map(|l| l.first.seq), Some(2));
    }

    #[test]
    fn assert_stamped_with_increasing_seqs_orders_like_assert() {
        let ops = [
            (120, 1, "scan"),
            (130, 0, "user"),
            (120, 1, "user"),
            (140, 1, "late"),
            (120, 0, "backdated"),
        ];
        let mut plain = LiveSet::new();
        let mut stamped = LiveSet::new();
        // Seqs with gaps, as from a counter shared with other sets.
        for (i, (value, n, source)) in ops.into_iter().enumerate() {
            let seq = 10 + 3 * i as u64;
            assert_eq!(
                stamped.assert_stamped(value, stamp(n, seq), source),
                plain.assert(value, t(n), source)
            );
        }
        stamped.retract(&130);
        plain.retract(&130);

        fn state(
            set: &LiveSet<i32, &'static str>,
        ) -> Vec<(i32, DateTime<Utc>, DateTime<Utc>, &'static str)> {
            set.iter()
                .map(|l| (l.value, l.first.at, l.last.at, l.source))
                .collect()
        }
        assert_eq!(state(&stamped), state(&plain));
        assert_eq!(
            stamped.latest().map(|l| l.value),
            plain.latest().map(|l| l.value)
        );
        assert_eq!(
            stamped.earliest().map(|l| l.value),
            plain.earliest().map(|l| l.value)
        );
        let live = stamped.get(&120).expect("120 is live");
        assert_eq!((live.first, live.last), (stamp(1, 10), stamp(1, 16)));
    }

    #[test]
    fn stamps_from_sets_fed_by_one_counter_compare_in_log_order() {
        let mut a = LiveSet::new();
        let mut b = LiveSet::new();
        let mut clock = 0;
        let mut next = || {
            let seq = clock;
            clock += 1;
            seq
        };
        // One log, equal timestamps, interleaved over two sets.
        a.assert_stamped("x", stamp(0, next()), "a1");
        b.assert_stamped("y", stamp(0, next()), "b1");
        a.assert_stamped("x", stamp(0, next()), "a2");
        b.assert_stamped("z", stamp(0, next()), "b2");

        let stamps = |set: &LiveSet<&str, &str>, value| {
            let live = set.get(&value).expect("live");
            (live.first, live.last)
        };
        let ((x_first, x_last), (y_first, _), (z_first, _)) =
            (stamps(&a, "x"), stamps(&b, "y"), stamps(&b, "z"));
        assert!(x_first < y_first);
        assert!(y_first < x_last);
        assert!(x_last < z_first);
        // A later plain assert continues after the last supplied seq.
        a.assert("w", t(0), "a3");
        assert!(stamps(&a, "w").0 > x_last);
    }

    mod laws {
        use super::*;

        const VALUES: u8 = 4;
        const SOURCES: u8 = 3;
        const ENTITIES: u8 = 2;

        #[derive(Debug, Clone, Copy)]
        struct Op {
            assert: bool,
            entity: u8,
            value: u8,
            at: i64,
            source: u8,
        }

        type Set = LiveSet<u8, u8>;

        fn ops() -> impl Strategy<Value = Vec<Op>> {
            prop::collection::vec(
                (
                    prop::bool::weighted(0.6),
                    0..ENTITIES,
                    0..VALUES,
                    // Few timestamps, so many are equal, and out of order.
                    0..3i64,
                    0..SOURCES,
                )
                    .prop_map(|(assert, entity, value, at, source)| Op {
                        assert,
                        entity,
                        value,
                        at,
                        source,
                    }),
                0..40,
            )
        }

        fn fact(op: &Op) -> Fact<u8, u8, u8> {
            let operation = if op.assert {
                Operation::Assert
            } else {
                Operation::Retract
            };
            Fact::new(op.entity, op.value, t(op.at), op.source, operation)
        }

        /// Fold every op into one set, ignoring entities.
        fn fold(ops: &[Op]) -> Set {
            let mut set = Set::new();
            for op in ops {
                set.apply(&fact(op));
            }
            set
        }

        /// The stamp of the assert at log index `i`: its timestamp, and the
        /// number of asserts before it.
        fn stamp_of(ops: &[Op], i: usize) -> Stamp {
            let seq = ops[..i].iter().filter(|op| op.assert).count() as u64;
            stamp(ops[i].at, seq)
        }

        /// The reference model: `(value, first, last, source)` of every live
        /// value, sorted by `first`, computed from log positions rather than
        /// by replay. For each value, the asserts after its last retract
        /// decide: it is live iff there is one, `first` is the earliest of
        /// them in the log, and `last` and `source` come from the one with
        /// the greatest stamp.
        fn model(ops: &[Op]) -> Vec<(u8, Stamp, Stamp, u8)> {
            let mut live = Vec::new();
            for v in 0..VALUES {
                let after_retract = ops
                    .iter()
                    .rposition(|op| op.value == v && !op.assert)
                    .map_or(0, |r| r + 1);
                let asserts: Vec<usize> = (after_retract..ops.len())
                    .filter(|&i| ops[i].value == v && ops[i].assert)
                    .collect();
                let Some(&earliest) = asserts.first() else {
                    continue;
                };
                let latest = *asserts
                    .iter()
                    .max_by_key(|&&i| stamp_of(ops, i))
                    .expect("non-empty");
                live.push((
                    v,
                    stamp_of(ops, earliest),
                    stamp_of(ops, latest),
                    ops[latest].source,
                ));
            }
            live.sort_by_key(|(_, first, ..)| *first);
            live
        }

        fn views(set: &Set) -> (Option<u8>, Option<u8>, Vec<u8>) {
            (
                LatestWins::from(set.clone()).current().copied(),
                EarliestWins::from(set.clone()).current().copied(),
                Union::from(set.clone()).values().copied().collect(),
            )
        }

        #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
        struct Agg(Set);

        impl FactAggregator<u8, u8, u8> for Agg {
            fn apply(&mut self, fact: &Fact<u8, u8, u8>) {
                self.0.apply(fact);
            }
            fn assert(&mut self, _: &u8, _: &u8) {
                unreachable!("apply handles every fact")
            }
            fn retract(&mut self, _: &u8, _: &u8) {
                unreachable!("apply handles every fact")
            }
            fn is_retired(&self) -> bool {
                self.0.is_empty()
            }
        }

        proptest! {
            #[test]
            fn liveness_is_last_op_on_the_value_is_an_assert(ops in ops()) {
                let set = fold(&ops);
                for v in 0..VALUES {
                    let last = ops.iter().rev().find(|op| op.value == v);
                    prop_assert_eq!(set.contains(&v), last.is_some_and(|op| op.assert));
                }
                let state: Vec<_> = set
                    .iter()
                    .map(|l| (l.value, l.first, l.last, l.source))
                    .collect();
                prop_assert_eq!(state, model(&ops));
            }

            #[test]
            fn assert_assert_retract_is_not_live(
                ops in ops(),
                v in 0..VALUES,
                at in (0..3i64, 0..3i64),
                source in (0..SOURCES, 0..SOURCES),
            ) {
                let mut set = fold(&ops);
                let before = set.clone();
                set.assert(v, t(at.0), source.0);
                set.assert(v, t(at.1), source.1);
                prop_assert!(matches!(set.retract(&v), Retracted::Cancelled(_)));
                prop_assert!(!set.contains(&v));
                for w in (0..VALUES).filter(|w| *w != v) {
                    prop_assert_eq!(set.get(&w), before.get(&w));
                }
            }

            #[test]
            fn an_absent_retract_changes_nothing(ops in ops(), v in 0..VALUES) {
                let mut set = fold(&ops);
                set.retract(&v);
                let before = set.clone();
                prop_assert_eq!(set.retract(&v), Retracted::Absent);
                prop_assert_eq!(&set, &before);
            }

            #[test]
            fn retract_sources_and_timestamps_never_matter(
                ops in ops(),
                relabel in prop::collection::vec((0..SOURCES, 0..3i64), 40),
            ) {
                let relabelled: Vec<Op> = ops
                    .iter()
                    .zip(&relabel)
                    .map(|(op, (source, at))| {
                        if op.assert {
                            *op
                        } else {
                            Op { source: *source, at: *at, ..*op }
                        }
                    })
                    .collect();
                let (a, b) = (fold(&ops), fold(&relabelled));
                prop_assert_eq!(views(&a), views(&b));
                prop_assert_eq!(&a, &b);
            }

            #[test]
            fn latest_and_earliest_follow_the_log(ops in ops()) {
                let set = fold(&ops);
                let model = model(&ops);
                // Latest: the live value whose most recent assert has the
                // greatest (at, seq); earliest: the least first assert.
                let latest = model.iter().max_by_key(|(_, _, last, _)| *last).map(|m| m.0);
                let earliest = model.iter().min_by_key(|(_, first, ..)| *first).map(|m| m.0);
                prop_assert_eq!(set.latest().map(|l| l.value), latest);
                prop_assert_eq!(set.earliest().map(|l| l.value), earliest);
                let (latest_view, earliest_view, union) = views(&set);
                prop_assert_eq!(latest_view, latest);
                prop_assert_eq!(earliest_view, earliest);
                prop_assert_eq!(union, model.iter().map(|m| m.0).collect::<Vec<_>>());
                prop_assert_eq!(set.len(), model.len());
                prop_assert_eq!(set.is_empty(), model.is_empty());
            }

            #[test]
            fn update_folds_like_apply(ops in ops()) {
                let mut set = Set::new();
                for op in &ops {
                    let fact = fact(op);
                    let outcome =
                        set.update(fact.operation(), fact.value(), *fact.timestamp(), fact.source());
                    prop_assert_eq!(outcome.is_some(), op.assert);
                }
                prop_assert_eq!(set, fold(&ops));
            }

            #[test]
            fn assert_stamped_with_increasing_seqs_folds_like_assert(
                ops in ops(),
                gaps in prop::collection::vec(1..4u64, 40),
            ) {
                let mut stamped = Set::new();
                let mut seq = 0;
                for (op, gap) in ops.iter().zip(&gaps) {
                    seq += gap;
                    if op.assert {
                        stamped.assert_stamped(op.value, stamp(op.at, seq), op.source);
                    } else {
                        stamped.retract(&op.value);
                    }
                }
                let state = |set: &Set| {
                    set.iter()
                        .map(|l| (l.value, l.first.at, l.last.at, l.source))
                        .collect::<Vec<_>>()
                };
                let plain = fold(&ops);
                prop_assert_eq!(state(&stamped), state(&plain));
                prop_assert_eq!(views(&stamped), views(&plain));
            }

            #[test]
            fn first_is_never_after_last(ops in ops()) {
                for live in fold(&ops).iter() {
                    prop_assert!(live.first <= live.last, "{:?}", live);
                }
            }

            #[test]
            fn split_fold_equals_whole_fold_at_every_k(ops in ops()) {
                let whole = fold(&ops);
                let facts: Vec<_> = ops.iter().map(fact).collect();
                let mut whole_map: HashMap<u8, Agg> = HashMap::new();
                aggregate_facts_into(&mut whole_map, facts.clone());

                for k in 0..=ops.len() {
                    // One set, checkpointed through serde at `k`.
                    let prefix = fold(&ops[..k]);
                    let json = serde_json::to_string(&prefix).expect("serialize");
                    let mut set: Set = serde_json::from_str(&json).expect("deserialize");
                    for op in &ops[k..] {
                        set.apply(&fact(op));
                    }
                    prop_assert_eq!(&set, &whole, "k = {}", k);

                    // One set per entity, retired when empty.
                    let mut map: HashMap<u8, Agg> = HashMap::new();
                    aggregate_facts_into(&mut map, facts[..k].to_vec());
                    aggregate_facts_into(&mut map, facts[k..].to_vec());
                    prop_assert_eq!(&map, &whole_map, "k = {}", k);
                }
            }
        }
    }
}
