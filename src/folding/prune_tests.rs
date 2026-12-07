//! Folding and prune (ADR-005 Decision 6): L9, a prune that pins the absorb
//! attribute leaves every folded view unchanged; and the hazard of a prune
//! that does not pin it.

use super::tests::{t, view_policy, Id, Kind, RefAttr, Val, A, B, X};
use super::*;
use crate::{prune_with_refs, rule, DanglingRef, RefPolicy, UnknownAttribute, Verdict};
use proptest::prelude::*;
use serde_json::json;

type FV = Folding<Id, Val, u8, Kind>;

/// Entities that carry facts.
const ENTITIES: Id = 4;
/// Every entity looked at: entity 4 is only ever an edge target.
const ALL: Id = ENTITIES + 1;

const MOOD: &str = "Mood";

/// A verdict: drop if `drop`, else keep.
fn verdict(drop: bool) -> Verdict {
    if drop {
        Verdict::Drop
    } else {
        Verdict::Keep
    }
}

/// The ref policy that pins absorb edges.
fn pinning() -> RefPolicy<Id, RefAttr> {
    RefPolicy::new().pins(|attr| attr == RefAttr::Absorbs)
}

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
            t: MOOD.to_owned(),
            v: json!(n),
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

fn fold_facts<'a>(facts: impl IntoIterator<Item = &'a OpenFact<Id, Val, u8>>) -> FV {
    let mut folding = FV::new(view_policy());
    for fact in facts {
        folding.observe_open(fact);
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

/// An owned [`EntityStatus`].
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

/// A view, owned: the attribute of every key, empty ones included.
type ViewSnap = Option<Vec<(AttrKey<Kind>, AttrSnap)>>;

/// Everything a reader sees of a folding: per entity its status, head,
/// members and view; and the claims `(by, target, holder)`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    entities: Vec<(Status, Id, Vec<Id>, ViewSnap)>,
    claims: Vec<(Id, Id, Id)>,
}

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

fn snap_view(folding: &FV, entity: Id, seq: &dyn Fn(u64) -> u64) -> ViewSnap {
    let view = folding.view(&entity)?;
    Some(
        keys()
            .into_iter()
            .map(|key| {
                let attr = view.attr(&key);
                let snap = |l: &FoldedLive<'_, Id, Val, u8>| snap_live(l, seq);
                let attr = AttrSnap {
                    union: attr.union().iter().map(snap).collect(),
                    latest: attr.latest().map(snap),
                    earliest: attr.earliest().map(snap),
                    current: attr.current().iter().map(snap).collect(),
                };
                (key, attr)
            })
            .collect(),
    )
}

/// The snapshot of `folding`, with every stamp's `seq` mapped by `seq`.
fn snapshot(folding: &FV, seq: &dyn Fn(u64) -> u64) -> Snapshot {
    Snapshot {
        entities: (0..ALL)
            .map(|e| {
                (
                    folding.status(&e).into(),
                    *folding.head(&e),
                    folding.members(&e).to_vec(),
                    snap_view(folding, e, seq),
                )
            })
            .collect(),
        claims: folding
            .claims()
            .map(|c| (*c.by, *c.target, *c.holder))
            .collect(),
    }
}

/// The log indices, in `facts`, of the facts a prune kept, in order.
fn kept_indices<'a>(
    facts: &[OpenFact<Id, Val, u8>],
    kept: impl Iterator<Item = &'a OpenFact<Id, Val, u8>>,
) -> Vec<u64> {
    kept.map(|k| {
        facts
            .iter()
            .position(|f| std::ptr::eq(f, k))
            .expect("a kept fact is one of the facts") as u64
    })
    .collect()
}

/// What a prune that loses nothing a fold reads leaves of `before`: a
/// retired entity has no live value, so the prune drops all its lines
/// (ADR-004 `DropReason::Empty`) and it is never seen again. Nothing else
/// changes.
fn after_prune(before: &Snapshot) -> Snapshot {
    let entities = before
        .entities
        .iter()
        .map(|entry| match entry {
            (Status::Retired, e, _, view) => {
                debug_assert!(view.is_none());
                (Status::Unknown, *e, Vec::new(), None)
            }
            other => other.clone(),
        })
        .collect();
    Snapshot {
        entities,
        claims: before.claims.clone(),
    }
}

proptest! {
    /// L9: a prune that pins the absorb attribute leaves every folded view
    /// unchanged: statuses, heads, members, claims, and every view's
    /// values, their `first`/`last` stamps, sources and origins. Stamps are
    /// compared through the line each came from, so up to fold-local
    /// ordinals only. The rule keeps everything, except a chosen subset of
    /// the folded entities, which the pins must keep anyway; an empty
    /// subset is a keep-all rule. Retired entities, which the prune drops
    /// whole, become unknown.
    #[test]
    fn l9_a_prune_pinning_absorb_edges_leaves_every_view(
        ops in ops(),
        drop_mask in any::<u8>(),
    ) {
        let facts: Vec<OpenFact<Id, Val, u8>> = ops.iter().map(fact).collect();
        let before_fold = fold_facts(&facts);
        let before = snapshot(&before_fold, &|s| s);
        let expected = after_prune(&before);

        for mask in [0, drop_mask] {
            // The folded entities the rule drops.
            let dropped: HashSet<Id> = (0..ALL)
                .filter(|e| mask & (1 << e) != 0)
                .filter(|e| matches!(before.entities[*e as usize].0, Status::FoldedInto(_)))
                .collect();
            let (kept, report) = prune_with_refs(
                &facts,
                pinning(),
                rule(|e, _, _| verdict(dropped.contains(e))),
            );
            let lines = kept_indices(&facts, kept);
            let after_fold = fold_facts(lines.iter().map(|&i| &facts[i as usize]));
            let back = |s: u64| lines[s as usize];
            prop_assert_eq!(snapshot(&after_fold, &back), expected.clone(), "dropping {:?}", dropped);
            prop_assert!(report.dangling.is_empty(), "dangling {:?}", report.dangling);
        }
    }
}

/// ADR-005 Decision 6, the hazard: a prune that does not pin the absorb
/// attribute can drop an absorbed entity while keeping its head. The edge
/// is kept (a dangling ref, ADR-004), so the target still folds, but its
/// values are gone from the head's view. Pinning keeps them.
#[test]
fn without_the_pin_a_prune_dropping_the_target_removes_its_values_from_the_view() {
    let facts: Vec<OpenFact<Id, Val, u8>> = vec![
        Fact::new(X, Attr::Known(Val::Tag(9)), t(1), 0, Operation::Assert),
        Fact::new(B, Attr::Known(Val::Tag(1)), t(2), 0, Operation::Assert),
        Fact::new(B, Attr::Known(Val::Absorbs(X)), t(3), 0, Operation::Assert),
    ];
    let tags = |folding: &FV| -> Vec<(Attr<Val>, Vec<Id>)> {
        let view = folding.view(&B).expect("B is a live head");
        view.attr(&AttrKey::Known(Kind::Tag))
            .union()
            .iter()
            .map(|l| {
                (
                    l.value.clone(),
                    l.origins.iter().map(|o| *o.entity).collect(),
                )
            })
            .collect()
    };
    let drop_x = || rule(|e: &Id, _, _| verdict(*e == X));

    let before = fold_facts(&facts);
    assert_eq!(before.members(&B), &[B, X]);
    assert_eq!(
        tags(&before),
        vec![
            (Attr::Known(Val::Tag(9)), vec![X]),
            (Attr::Known(Val::Tag(1)), vec![B]),
        ]
    );

    // Without the pin: X's lines go, B's edge stays and dangles.
    let (kept, report) = prune_with_refs(&facts, RefPolicy::new(), drop_x());
    let after = fold_facts(kept);
    assert_eq!(
        report.dangling,
        vec![DanglingRef {
            from: B,
            to: X,
            component: false,
        }]
    );
    assert_eq!(after.status(&X), EntityStatus::FoldedInto(&B));
    assert_eq!(after.members(&B), &[B, X]);
    assert_eq!(tags(&after), vec![(Attr::Known(Val::Tag(1)), vec![B])]);

    // With the pin, the same rule keeps X, and the view.
    let (kept, report) = prune_with_refs(&facts, pinning(), drop_x());
    let after = fold_facts(kept);
    assert!(report.dangling.is_empty());
    assert_eq!(tags(&after), tags(&before));
}

/// The prune keeps the folded view's own lines only: a sanity check that
/// L9 compares more than an unpruned log, since redundant asserts and
/// retracts go.
#[test]
fn l9_example_redundant_lines_go_and_the_view_stays() {
    let facts: Vec<OpenFact<Id, Val, u8>> = vec![
        Fact::new(X, Attr::Known(Val::Tag(1)), t(1), 0, Operation::Assert),
        Fact::new(X, Attr::Known(Val::Tag(1)), t(2), 1, Operation::Assert),
        Fact::new(X, Attr::Known(Val::Tag(1)), t(3), 0, Operation::Assert),
        Fact::new(A, Attr::Known(Val::Tag(2)), t(1), 0, Operation::Assert),
        Fact::new(A, Attr::Known(Val::Tag(2)), t(1), 0, Operation::Retract),
        Fact::new(A, Attr::Known(Val::Tag(1)), t(2), 1, Operation::Assert),
        Fact::new(A, Attr::Known(Val::Absorbs(X)), t(0), 0, Operation::Assert),
    ];
    let before = fold_facts(&facts);
    let (kept, report) = prune_with_refs(&facts, pinning(), rule(|e: &Id, _, _| verdict(*e == X)));
    let lines = kept_indices(&facts, kept);
    assert_eq!(lines, vec![0, 2, 5, 6]);
    assert_eq!(report.kept_entities, 2);
    let after = fold_facts(lines.iter().map(|&i| &facts[i as usize]));
    let back = |s: u64| lines[s as usize];
    assert_eq!(snapshot(&after, &back), snapshot(&before, &|s| s));
}
