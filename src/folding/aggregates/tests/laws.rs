//! Laws of `FoldingAggregates`: L2 (split point through serde), L3 (exact
//! pass-through when nothing folds), agreement with `Folding::view`, L11,
//! and the touched-set contract.

use super::*;
use crate::{aggregate_open_facts_into_with, FoldedLive};
use proptest::prelude::*;
use serde_json::json;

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
        3 => (0..ALL).prop_map(|x| Attr::Known(Val::Absorbs(x))),
        3 => (0..3u8).prop_map(|n| Attr::Known(Val::Tag(n))),
        2 => (0..2u8).prop_map(|n| Attr::Known(Val::Name(n))),
        2 => (0..2u8).prop_map(|n| Attr::Known(Val::File(n))),
        2 => (0..2u8).prop_map(|n| Attr::Known(Val::Secret(n))),
        1 => (0..ALL).prop_map(|x| Attr::Known(Val::Link(x))),
        1 => (0..2u8).prop_map(|n| Attr::Unknown(UnknownAttribute {
            t: "Mood".to_owned(),
            v: json!(n),
        })),
    ]
}

/// Random logs, and half the time a [`skeleton`] first.
fn ops() -> impl Strategy<Value = Vec<Op>> {
    prop_oneof![
        random_ops(),
        (skeleton(), random_ops()).prop_map(|(mut ops, noise)| {
            ops.extend(noise);
            ops
        }),
    ]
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

/// A three-member class `h ⊃ m1 ⊃ m2`, files on both members but none on
/// the head (the KeepTarget fallback), tags and secrets across the class,
/// and a competing claim `c → m2` taken last: the cases random logs rarely
/// reach, and where most of the pass-through rules apply.
fn skeleton() -> impl Strategy<Value = Vec<Op>> {
    (
        Just((0..ENTITIES).collect::<Vec<Id>>()).prop_shuffle(),
        [0..2i64, 0..2i64, 0..3i64, 0..3i64],
        0..2u8,
    )
        .prop_map(|(order, [t1, t2, t3, t4], n)| {
            let [h, m1, m2, c] = [order[0], order[1], order[2], order[3]];
            vec![
                assert_op(h, Val::Absorbs(m1), t1),
                assert_op(m1, Val::Absorbs(m2), t2),
                assert_op(m1, Val::File(n), t3),
                assert_op(m2, Val::File(1 - n), t4),
                assert_op(m2, Val::Tag(n), t3),
                assert_op(m1, Val::Secret(n), t4),
                // Last in the log, at the latest timestamp.
                assert_op(c, Val::Absorbs(m2), 2),
            ]
        })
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

/// `ops` with no absorb edge.
fn unfolded_ops() -> impl Strategy<Value = Vec<Op>> {
    ops().prop_map(|ops| {
        ops.into_iter()
            .filter(|op| !matches!(op.value, Attr::Known(Val::Absorbs(_))))
            .collect()
    })
}

fn fact(op: &Op) -> OpenFact<Id, Val, u8> {
    let operation = if op.assert {
        Operation::Assert
    } else {
        Operation::Retract
    };
    Fact::new(op.entity, op.value.clone(), t(op.at), op.source, operation)
}

fn run<Agg: FactAggregator<Id, Val, u8>>(ops: &[Op], init: fn(&Id) -> Agg) -> FA<Agg> {
    let mut fa = FA::new(view_policy());
    fa.apply_open_facts(ops.iter().map(fact), init);
    fa
}

fn same_state<Agg>(a: &FA<Agg>, b: &FA<Agg>) -> Result<(), TestCaseError>
where
    Agg: PartialEq + fmt::Debug,
{
    prop_assert_eq!(&a.aggregates, &b.aggregates);
    prop_assert_eq!(&a.folding.state, &b.folding.state);
    prop_assert!(a.folding.structure == b.folding.structure);
    prop_assert!(a.dirty.is_empty() && b.dirty.is_empty());
    Ok(())
}

/// L2: a prefix, checkpointed through serde and resumed, then the rest,
/// gives exactly the whole fold; so does one batch per fact.
fn split_point_is_exact<Agg>(ops: &[Op], init: fn(&Id) -> Agg) -> Result<(), TestCaseError>
where
    Agg: FactAggregator<Id, Val, u8> + Serialize + DeserializeOwned + PartialEq + fmt::Debug,
{
    let whole = run(ops, init);
    for k in 0..=ops.len() {
        let prefix = run(&ops[..k], init);
        let json = serde_json::to_string(&prefix).expect("serialize");
        let checkpoint = serde_json::from_str(&json).expect("deserialize");
        let mut resumed = FA::resume(checkpoint, view_policy());
        same_state(&resumed, &prefix)?;
        resumed.apply_open_facts(ops[k..].iter().map(fact), init);
        same_state(&resumed, &whole)?;
    }
    let mut each = FA::new(view_policy());
    for op in ops {
        each.apply_open_facts([fact(op)], init);
    }
    same_state(&each, &whole)
}

/// L3: with no absorb edge, the map is exactly
/// `aggregate_open_facts_into_with`'s, and the touched set holds its touched
/// set.
fn passes_through_exactly<Agg>(ops: &[Op], init: fn(&Id) -> Agg) -> Result<(), TestCaseError>
where
    Agg: FactAggregator<Id, Val, u8> + PartialEq + fmt::Debug,
{
    let mut fa = FA::new(view_policy());
    let mut expected = HashMap::new();
    for chunk in ops.chunks(3) {
        let touched = fa.apply_open_facts(chunk.iter().map(fact), init);
        let plain = aggregate_open_facts_into_with(&mut expected, chunk.iter().map(fact), init);
        prop_assert_eq!(fa.aggregates(), &expected);
        prop_assert!(touched.is_superset(&plain), "{:?} vs {:?}", touched, plain);
    }
    Ok(())
}

/// A live value without its fold-local `seq`: `(value, first, last, source)`.
type Snap = (Attr<Val>, DateTime<Utc>, DateTime<Utc>, u8);

fn same_values(mut a: Vec<Snap>, b: Vec<Snap>) -> Result<(), TestCaseError> {
    prop_assert_eq!(a.len(), b.len(), "{:?} vs {:?}", a, b);
    a.retain(|x| !b.contains(x));
    prop_assert!(a.is_empty(), "missing from the view: {:?}", a);
    Ok(())
}

/// The view's values, every attribute: what replaying its F/L lines into
/// one live set gives.
fn view_values(fa: &FA<Set>, entity: Id) -> Option<Vec<Snap>> {
    let view = fa.folding().view(&entity)?;
    let mut snaps = Vec::new();
    for attr in view.attrs() {
        for live in attr.union() {
            snaps.push((
                live.value.clone(),
                live.first.at,
                live.last.at,
                *live.source,
            ));
        }
    }
    Some(snaps)
}

fn set_values(set: &Set) -> Vec<Snap> {
    set.0
        .iter()
        .map(|l| (l.value.clone(), l.first.at, l.last.at, l.source))
        .collect()
}

/// What a single live set over every attribute picks: its values in
/// `first` order, its latest and its earliest.
#[derive(Debug, PartialEq, Eq)]
struct Picks {
    order: Vec<Attr<Val>>,
    latest: Option<Attr<Val>>,
    earliest: Option<Attr<Val>>,
}

/// The view's picks, from its own stamps (fold-local `seq` included): every
/// value sorted by full `first` stamp, and the latest and earliest of the
/// attributes' own `latest()` and `earliest()`.
fn view_picks(fa: &FA<Set>, entity: Id) -> Option<Picks> {
    let view = fa.folding().view(&entity)?;
    let attrs = view.attrs();
    let mut lives: Vec<_> = attrs.iter().flat_map(|attr| attr.union()).collect();
    lives.sort_by_key(|live| live.first);
    let value = |live: &FoldedLive<'_, Id, Val, u8>| live.value.clone();
    Some(Picks {
        order: lives.into_iter().map(value).collect(),
        latest: attrs
            .iter()
            .filter_map(|attr| attr.latest())
            .max_by_key(|live| live.last)
            .map(value),
        earliest: attrs
            .iter()
            .filter_map(|attr| attr.earliest())
            .min_by_key(|live| live.first)
            .map(value),
    })
}

fn set_picks(set: &Set) -> Picks {
    Picks {
        order: set.0.iter().map(|live| live.value.clone()).collect(),
        latest: set.0.latest().map(|live| live.value.clone()),
        earliest: set.0.earliest().map(|live| live.value.clone()),
    }
}

/// Agreement with the view and L11, after every fact.
fn check_against_views(fa: &FA<Set>) -> Result<(), TestCaseError> {
    for e in 0..ALL {
        let live = fa.status(&e) == EntityStatus::Live;
        prop_assert_eq!(fa.get(&e).is_some(), live, "L11 for {}", e);
        if let (Some(set), Some(view)) = (fa.get(&e), view_values(fa, e)) {
            same_values(set_values(set), view)?;
            // Order and picks agree with the view's full stamps too.
            prop_assert_eq!(Some(set_picks(set)), view_picks(fa, e), "picks of {}", e);
        }
        let resolved = fa.get_resolved(&e).map(|(head, _)| *head);
        let head = *fa.folding().head(&e);
        prop_assert_eq!(resolved, fa.get(&head).map(|_| head));
    }
    Ok(())
}

proptest! {
    #[test]
    fn l2_split_point_through_serde_is_exact_for_a_live_set(ops in ops()) {
        split_point_is_exact(&ops, set)?;
    }

    #[test]
    fn l2_split_point_through_serde_is_exact_for_a_history_log(ops in ops()) {
        split_point_is_exact(&ops, Log::new)?;
    }

    #[test]
    fn l3_without_absorb_edges_a_live_set_passes_through_exactly(ops in unfolded_ops()) {
        passes_through_exactly(&ops, set)?;
    }

    #[test]
    fn l3_without_absorb_edges_a_history_log_passes_through_exactly(ops in unfolded_ops()) {
        passes_through_exactly(&ops, Log::new)?;
    }

    /// Every live head's live-set aggregate is the replay of its view's
    /// allowed F/L lines; get is some exactly for live entities (L11).
    #[test]
    fn a_live_set_aggregate_agrees_with_the_view(ops in ops()) {
        let mut fa = FA::new(view_policy());
        for op in &ops {
            fa.apply_open_facts([fact(op)], set);
            check_against_views(&fa)?;
        }
    }

    /// A key not in the touched set kept its aggregate (or absence) and
    /// its status.
    #[test]
    fn touched_over_approximates_changes(ops in ops()) {
        let mut fa: FA<Log> = FA::new(view_policy());
        for chunk in ops.chunks(2) {
            let before: Vec<(Option<Log>, String)> = (0..ALL)
                .map(|e| (fa.get(&e).cloned(), format!("{:?}", fa.status(&e))))
                .collect();
            let touched = fa.apply_open_facts(chunk.iter().map(fact), Log::new);
            for e in (0..ALL).filter(|e| !touched.contains(e)) {
                let after = (fa.get(&e).cloned(), format!("{:?}", fa.status(&e)));
                prop_assert_eq!(&before[e as usize], &after, "untouched {} changed", e);
            }
        }
    }
}
