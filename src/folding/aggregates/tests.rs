use super::super::tests::{t, view_policy, Id, Kind, Val, A, B, C};
use super::*;
use crate::folding::AttrKey;
use crate::{LiveSet, Operation, UnknownAttribute};
use chrono::{DateTime, Utc};

type FA<Agg> = FoldingAggregates<Id, Val, u8, Agg, Kind>;

/// Every live value of the entity, over the whole `Attr`: agrees with a
/// view when fed the replay.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Set(LiveSet<Attr<Val>, u8>);

impl FactAggregator<Id, Val, u8> for Set {
    fn assert(&mut self, _: &Val, _: &u8) {
        unreachable!("apply handles every fact")
    }

    fn retract(&mut self, _: &Val, _: &u8) {
        unreachable!("apply handles every fact")
    }

    fn apply(&mut self, fact: &Fact<Id, Val, u8>) {
        let value = Attr::Known(fact.value().clone());
        self.0
            .update(fact.operation(), &value, *fact.timestamp(), fact.source());
    }

    fn apply_unknown(&mut self, fact: &Fact<Id, UnknownAttribute, u8>) {
        let value = Attr::Unknown(fact.value().clone());
        self.0
            .update(fact.operation(), &value, *fact.timestamp(), fact.source());
    }

    fn is_retired(&self) -> bool {
        self.0.is_empty()
    }
}

/// `(origin, value, timestamp, source, assert)`.
type Line = (Id, Attr<Val>, i64, u8, bool);

/// History-dependent: every line it saw, with the origin, and a count of
/// asserts minus retracts. Retires at zero; knows its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Log {
    key: Id,
    lines: Vec<Line>,
    count: i32,
}

impl Log {
    fn new(key: &Id) -> Self {
        Log {
            key: *key,
            lines: Vec::new(),
            count: 0,
        }
    }

    fn push(
        &mut self,
        entity: Id,
        value: Attr<Val>,
        at: &DateTime<Utc>,
        source: u8,
        op: Operation,
    ) {
        let assert = op == Operation::Assert;
        self.count += if assert { 1 } else { -1 };
        self.lines
            .push((entity, value, at.timestamp(), source, assert));
    }
}

impl FactAggregator<Id, Val, u8> for Log {
    fn assert(&mut self, _: &Val, _: &u8) {
        unreachable!("apply handles every fact")
    }

    fn retract(&mut self, _: &Val, _: &u8) {
        unreachable!("apply handles every fact")
    }

    fn apply(&mut self, fact: &Fact<Id, Val, u8>) {
        let value = Attr::Known(fact.value().clone());
        self.push(
            *fact.entity(),
            value,
            fact.timestamp(),
            *fact.source(),
            fact.operation(),
        );
    }

    fn apply_unknown(&mut self, fact: &Fact<Id, UnknownAttribute, u8>) {
        let value = Attr::Unknown(fact.value().clone());
        self.push(
            *fact.entity(),
            value,
            fact.timestamp(),
            *fact.source(),
            fact.operation(),
        );
    }

    fn is_retired(&self) -> bool {
        self.count <= 0
    }
}

fn set(_: &Id) -> Set {
    Set::default()
}

fn put(entity: Id, value: Val, at: i64) -> Fact<Id, Val, u8> {
    Fact::new(entity, value, t(at), 0, Operation::Assert)
}

fn unput(entity: Id, value: Val) -> Fact<Id, Val, u8> {
    Fact::new(entity, value, t(9), 1, Operation::Retract)
}

fn values(set: &Set) -> Vec<Attr<Val>> {
    set.0.iter().map(|live| live.value.clone()).collect()
}

fn known_values(items: &[Val]) -> Vec<Attr<Val>> {
    items.iter().cloned().map(Attr::Known).collect()
}

fn ids(items: &[Id]) -> HashSet<Id> {
    items.iter().copied().collect()
}

#[test]
fn a_fold_reads_the_target_under_the_head_and_an_unfold_gives_it_back() {
    let mut fa = FA::new(view_policy());
    fa.apply_facts([put(B, Val::Tag(2), 1), put(A, Val::Tag(1), 1)], set);
    let touched = fa.apply_facts([put(A, Val::Absorbs(B), 2)], set);

    assert!(touched.is_superset(&ids(&[A, B])));
    assert_eq!(fa.status(&B), EntityStatus::FoldedInto(&A));
    assert!(fa.get(&B).is_none());
    let (head, folded) = fa.get_resolved(&B).expect("resolved to the head");
    assert_eq!(*head, A);
    assert_eq!(
        values(folded),
        known_values(&[Val::Tag(2), Val::Tag(1), Val::Absorbs(B)])
    );
    assert_eq!(
        fa.aggregates().keys().copied().collect::<HashSet<_>>(),
        ids(&[A])
    );

    let touched = fa.apply_facts([unput(A, Val::Absorbs(B))], set);
    assert!(touched.is_superset(&ids(&[A, B])));
    assert_eq!(values(fa.get(&A).expect("A")), known_values(&[Val::Tag(1)]));
    assert_eq!(values(fa.get(&B).expect("B")), known_values(&[Val::Tag(2)]));
}

#[test]
fn a_merge_assert_on_a_member_passes_through_with_the_member_as_origin() {
    let mut fa: FA<Log> = FA::new(view_policy());
    fa.apply_facts(
        [put(B, Val::Tag(2), 1), put(A, Val::Absorbs(B), 2)],
        Log::new,
    );
    let before = fa.get(&A).expect("head").clone();
    assert_eq!(before.key, A);

    let touched = fa.apply_facts([put(B, Val::Tag(3), 3)], Log::new);
    assert_eq!(touched, ids(&[A]));
    let after = fa.get(&A).expect("head");
    // Passed through: one more line, not a replay.
    assert_eq!(after.lines[..before.lines.len()], before.lines[..]);
    assert_eq!(
        after.lines[before.lines.len()..],
        [(B, Attr::Known(Val::Tag(3)), t(3).timestamp(), 0, true)]
    );
}

#[test]
fn a_retract_on_a_member_rebuilds_the_head_and_keeps_other_origins() {
    let mut fa = FA::new(view_policy());
    fa.apply_facts(
        [
            put(B, Val::Tag(1), 1),
            put(A, Val::Tag(1), 2),
            put(A, Val::Absorbs(B), 3),
        ],
        set,
    );
    fa.apply_facts([unput(B, Val::Tag(1))], set);
    let head = fa.get(&A).expect("head");
    let tag = head.0.get(&Attr::Known(Val::Tag(1))).expect("still on A");
    assert_eq!(tag.first.at, t(2));

    // A history-dependent aggregate sees the replay: F/L lines only.
    let mut log: FA<Log> = FA::new(view_policy());
    log.apply_facts(
        [
            put(B, Val::Tag(1), 1),
            put(B, Val::Tag(1), 2),
            put(B, Val::Tag(1), 3),
            put(A, Val::Absorbs(B), 4),
        ],
        Log::new,
    );
    let lines = &log.get(&A).expect("head").lines;
    assert_eq!(
        lines,
        &[
            (B, Attr::Known(Val::Tag(1)), t(1).timestamp(), 0, true),
            (B, Attr::Known(Val::Tag(1)), t(3).timestamp(), 0, true),
            (A, Attr::Known(Val::Absorbs(B)), t(4).timestamp(), 0, true),
        ]
    );
}

#[test]
fn keep_target_and_drop_follow_the_lineage() {
    let mut fa = FA::new(view_policy());
    fa.apply_facts(
        [
            put(B, Val::File(2), 1),
            put(B, Val::Secret(2), 1),
            put(A, Val::Absorbs(B), 2),
        ],
        set,
    );
    // No file of its own: the lineage's. Secrets: never the member's.
    assert_eq!(
        values(fa.get(&A).expect("head")),
        known_values(&[Val::File(2), Val::Absorbs(B)])
    );
    fa.apply_facts([put(A, Val::File(1), 3)], set);
    assert_eq!(
        values(fa.get(&A).expect("head")),
        known_values(&[Val::Absorbs(B), Val::File(1)])
    );
}

#[test]
fn a_backdated_assert_on_the_head_agrees_with_the_view() {
    let mut fa = FA::new(view_policy());
    fa.apply_facts([put(B, Val::Tag(1), 5), put(A, Val::Absorbs(B), 6)], set);
    fa.apply_facts([put(A, Val::Tag(1), 1)], set);
    let tag = fa
        .get(&A)
        .expect("head")
        .0
        .get(&Attr::Known(Val::Tag(1)))
        .expect("live")
        .clone();
    let view = fa.folding().view(&A).expect("live head");
    let attr = view.attr(&AttrKey::Known(Kind::Tag));
    let folded = &attr.union()[0];
    assert_eq!(
        (tag.first.at, tag.last.at),
        (folded.first.at, folded.last.at)
    );
    assert_eq!(tag.first.at, t(1));
}

/// Apply `facts` to `fa` and return how many times `init` ran: once per
/// rebuild (or new entity).
fn inits(fa: &mut FA<Set>, facts: impl IntoIterator<Item = Fact<Id, Val, u8>>) -> usize {
    let mut calls = 0;
    fa.apply_facts(facts, |key| {
        calls += 1;
        set(key)
    });
    calls
}

/// The head's values, in order, as its view has them: every attribute,
/// sorted by `first`.
fn view_order(fa: &FA<Set>, head: Id) -> Vec<Attr<Val>> {
    let view = fa.folding().view(&head).expect("a live head");
    let attrs = view.attrs();
    let mut lives: Vec<_> = attrs.iter().flat_map(|attr| attr.union()).collect();
    lives.sort_by_key(|live| live.first);
    lives.into_iter().map(|live| live.value.clone()).collect()
}

fn folded_with(facts: impl IntoIterator<Item = Fact<Id, Val, u8>>) -> FA<Set> {
    let mut fa = FA::new(view_policy());
    fa.apply_facts(facts, set);
    fa
}

#[test]
fn a_drop_fact_on_a_member_is_skipped() {
    let mut fa = folded_with([put(B, Val::Secret(2), 1), put(A, Val::Absorbs(B), 2)]);
    let before = fa.get(&A).expect("head").clone();
    assert_eq!(inits(&mut fa, [put(B, Val::Secret(3), 3)]), 0);
    assert_eq!(inits(&mut fa, [unput(B, Val::Secret(2))]), 0);
    assert_eq!(fa.get(&A), Some(&before));
    assert_eq!(values(fa.get(&A).expect("head")), view_order(&fa, A));
}

#[test]
fn a_merge_retract_of_a_value_no_other_member_holds_passes_through() {
    let mut fa = folded_with([
        put(B, Val::Tag(1), 1),
        put(B, Val::Tag(2), 1),
        put(A, Val::Absorbs(B), 2),
    ]);
    assert_eq!(inits(&mut fa, [unput(B, Val::Tag(1))]), 0);
    assert_eq!(
        values(fa.get(&A).expect("head")),
        known_values(&[Val::Tag(2), Val::Absorbs(B)])
    );
    assert_eq!(values(fa.get(&A).expect("head")), view_order(&fa, A));

    // Held by another member too: its `first` may move, so a rebuild.
    let mut fa = folded_with([
        put(B, Val::Tag(1), 1),
        put(A, Val::Tag(1), 2),
        put(A, Val::Absorbs(B), 3),
    ]);
    assert_eq!(inits(&mut fa, [unput(B, Val::Tag(1))]), 1);
}

#[test]
fn a_keep_target_or_drop_fact_on_a_head_keeping_its_own_entries_passes_through() {
    let mut fa = folded_with([
        put(A, Val::File(1), 1),
        put(B, Val::File(2), 1),
        put(A, Val::Secret(1), 1),
        put(A, Val::Absorbs(B), 2),
    ]);
    assert_eq!(inits(&mut fa, [put(A, Val::File(3), 3)]), 0);
    assert_eq!(inits(&mut fa, [unput(A, Val::File(1))]), 0);
    assert_eq!(inits(&mut fa, [put(A, Val::Secret(2), 3)]), 0);
    assert_eq!(values(fa.get(&A).expect("head")), view_order(&fa, A));
    assert!(!values(fa.get(&A).expect("head")).contains(&Attr::Known(Val::File(2))));

    // Its last own file goes: the lineage's comes back, by a rebuild.
    assert_eq!(inits(&mut fa, [unput(A, Val::File(3))]), 1);
    assert!(values(fa.get(&A).expect("head")).contains(&Attr::Known(Val::File(2))));
}

#[test]
fn a_keep_target_fact_on_a_member_is_skipped_while_the_head_has_its_own() {
    let mut fa = folded_with([
        put(A, Val::File(1), 1),
        put(B, Val::File(2), 1),
        put(A, Val::Absorbs(B), 2),
    ]);
    let before = fa.get(&A).expect("head").clone();
    assert_eq!(inits(&mut fa, [put(B, Val::File(3), 3)]), 0);
    assert_eq!(inits(&mut fa, [unput(B, Val::File(2))]), 0);
    assert_eq!(fa.get(&A), Some(&before));
    assert_eq!(values(fa.get(&A).expect("head")), view_order(&fa, A));
}

#[test]
fn touched_holds_every_entity_whose_status_changed() {
    let mut fa = FA::new(view_policy());
    // A retract-only entity becomes Retired, with no aggregate.
    let touched = fa.apply_facts([unput(C, Val::Tag(1))], set);
    assert_eq!(fa.status(&C), EntityStatus::Retired);
    assert_eq!(touched, ids(&[C]));
    assert!(fa.get(&C).is_none());
}

#[test]
fn a_checkpoint_resumes_to_the_same_state() {
    let mut fa: FA<Log> = FA::new(view_policy());
    fa.apply_facts(
        [
            put(B, Val::Tag(1), 1),
            put(A, Val::Absorbs(B), 2),
            put(C, Val::Name(1), 3),
        ],
        Log::new,
    );
    let json = serde_json::to_string(&fa).expect("serialize");
    let checkpoint: FoldingAggregatesCheckpoint<Id, Val, u8, Log> =
        serde_json::from_str(&json).expect("deserialize");
    let mut resumed = FA::resume(checkpoint, view_policy());
    assert_eq!(resumed.aggregates, fa.aggregates);
    assert_eq!(resumed.folding.state, fa.folding.state);

    for f in [&mut fa, &mut resumed] {
        f.apply_facts(
            [unput(A, Val::Absorbs(B)), put(B, Val::Tag(2), 4)],
            Log::new,
        );
    }
    assert_eq!(resumed.aggregates, fa.aggregates);
}

mod laws;
mod mdma;
