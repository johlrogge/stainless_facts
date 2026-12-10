//! `LiveView` (ADR-007, P2): its answers equal a naive fold of an
//! `OpenFact` reader with a `LiveSet` per (entity, attribute), cold, fed
//! by hand and resumed from a checkpoint; its laws; and the touched-set
//! rule of the ready-made projections.

use super::append;
use super::attr_lines::{
    assert, isrc, line, read_as, render, retract, stream, temp_stream, Id, Val, IDS,
};
use crate::index::projection_laws::check_laws;
use crate::index::{CheckpointId, Checkpointed, Opened};
use crate::live::Stamp;
use crate::refs::{RefKind, RefSchema};
use crate::{
    Attr, AttrKey, AttrRule, EntityStatus, FoldKey, FoldPolicy, FoldedLive, FoldingAggregates,
    Lineage, LiveSet, LiveView, OpenFact, Operation, Projection,
};
use proptest::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// `Val` has no refs: a `LiveView` of it folds nothing.
impl RefSchema<Id> for Val {
    type Attr = ();
    const REF_TAGS: &'static [&'static str] = &[];

    fn ref_target(&self) -> Option<((), &Id)> {
        None
    }

    fn kind((): ()) -> RefKind {
        RefKind::Ref
    }
}

/// The attribute of a [`Val`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Vk {
    Isrc,
    Score,
    Meta,
    Flag,
    Big,
    Label,
    Tags,
}

impl FoldKey<Val> for Vk {
    fn fold_key(value: &Val) -> Self {
        match value {
            Val::Isrc(_) => Vk::Isrc,
            Val::Score(_) => Vk::Score,
            Val::Meta { .. } => Vk::Meta,
            Val::Flag => Vk::Flag,
            Val::Big(_) => Vk::Big,
            Val::Label(_) => Vk::Label,
            Val::Tags(_) => Vk::Tags,
        }
    }
}

type View = LiveView<Id, Val, String, Vk>;
type Policy = FoldPolicy<(), Vk>;
type CpView = Checkpointed<View, Id, Val, String>;

/// Every key the tests look at: each known attribute, the tags of the
/// unknown attributes the generator writes (`Meta` with a duplicate key is
/// unknown under its own tag), and one that never appears.
fn keys() -> Vec<AttrKey<Vk>> {
    let mut keys: Vec<AttrKey<Vk>> = [
        Vk::Isrc,
        Vk::Score,
        Vk::Meta,
        Vk::Flag,
        Vk::Big,
        Vk::Label,
        Vk::Tags,
    ]
    .into_iter()
    .map(AttrKey::Known)
    .collect();
    for tag in ["Mood", "Rating", "Ratio", "Meta", "Nope"] {
        keys.push(AttrKey::Unknown(tag.to_owned()));
    }
    keys
}

/// A rule giving key `i` of [`keys`] the projection `projections[i]`.
fn rule(projections: &[Projection]) -> impl Fn(&AttrKey<Vk>) -> AttrRule + Send + Sync + 'static {
    let projections: Arc<Vec<Projection>> = Arc::new(projections.to_vec());
    let keys = keys();
    move |key: &AttrKey<Vk>| {
        let i = keys.iter().position(|k| k == key).unwrap_or(0);
        AttrRule::new(projections[i % projections.len()], Lineage::Merge)
    }
}

/// The view-only policy of [`rule`]: it absorbs nothing.
fn policy(projections: &[Projection]) -> Policy {
    FoldPolicy::new().rule(rule(projections))
}

fn config(projections: &[Projection]) -> (CheckpointId, Policy) {
    (CheckpointId::new("live", 1).unwrap(), policy(projections))
}

fn projection() -> impl Strategy<Value = Projection> {
    prop_oneof![
        Just(Projection::Latest),
        Just(Projection::Earliest),
        Just(Projection::Union),
    ]
}

fn projections() -> impl Strategy<Value = Vec<Projection>> {
    prop::collection::vec(projection(), keys().len())
}

/// A live value with its provenance: value, first, last, source, and the
/// origins `(entity, first, last, source)`.
type LiveSnap = (
    Attr<Val>,
    Stamp,
    Stamp,
    String,
    Vec<(Id, Stamp, Stamp, String)>,
);

/// Per key: every live value (by first stamp), and the current ones.
type AttrSnap = (AttrKey<Vk>, Vec<LiveSnap>, Vec<LiveSnap>);

/// What a `LiveView` answers about a stream.
#[derive(Debug, PartialEq)]
struct Answers {
    /// Each of [`IDS`] with its status: live, retired, unknown.
    statuses: Vec<(Id, &'static str)>,
    entities: Vec<Id>,
    /// Per key, `entities_with`.
    with: Vec<(AttrKey<Vk>, Vec<Id>)>,
    /// Per live entity, every key.
    views: Vec<(Id, Vec<AttrSnap>)>,
}

fn snap_folded(live: &FoldedLive<'_, Id, Val, String>) -> LiveSnap {
    (
        live.value.clone(),
        live.first,
        live.last,
        live.source.clone(),
        live.origins
            .iter()
            .map(|o| (*o.entity, o.first, o.last, o.source.clone()))
            .collect(),
    )
}

fn answers(view: &View, projections: &[Projection]) -> Answers {
    let status = |e: &Id| match view.status(e) {
        EntityStatus::Live => "live",
        EntityStatus::Retired => "retired",
        EntityStatus::Unknown => "unknown",
        _ => "folded",
    };
    let entities: Vec<Id> = view.entities().copied().collect();
    let views = entities
        .iter()
        .map(|e| {
            let folded = view.view(e).expect("a listed entity has a view");
            let attrs = keys()
                .into_iter()
                .enumerate()
                .map(|(i, key)| {
                    let attr = folded.attr(&key);
                    assert_eq!(attr.rule().projection, projections[i]);
                    let union = attr.union().iter().map(snap_folded).collect();
                    let current = attr.current().iter().map(snap_folded).collect();
                    (key, union, current)
                })
                .collect();
            (*e, attrs)
        })
        .collect();
    Answers {
        statuses: IDS.iter().map(|e| (*e, status(e))).collect(),
        with: keys()
            .into_iter()
            .map(|key| {
                let with = view.entities_with(&key).copied().collect();
                (key, with)
            })
            .collect(),
        entities,
        views,
    }
}

/// The naive fold's state: a `LiveSet` per (entity, attribute).
type Sets = HashMap<(Id, AttrKey<Vk>), LiveSet<Attr<Val>, String>>;

fn key_of(value: &Attr<Val>) -> AttrKey<Vk> {
    match value {
        Attr::Known(known) => AttrKey::Known(Vk::fold_key(known)),
        Attr::Unknown(unknown) => AttrKey::Unknown(unknown.t.clone()),
    }
}

/// The naive fold: every fact a reader accepts, in log order, into a
/// `LiveSet` per (entity, attribute), stamped with the fact's index (one
/// clock across the sets, so stamps compare across entities, as the
/// view's do); the current values picked as `LatestWins`, `EarliestWins`
/// and `Union` pick them.
fn model(facts: &[OpenFact<Id, Val, String>], projections: &[Projection]) -> Answers {
    let mut seen: Vec<Id> = Vec::new();
    let mut sets: Sets = HashMap::new();
    for (seq, fact) in facts.iter().enumerate() {
        let entity = *fact.entity();
        if !seen.contains(&entity) {
            seen.push(entity);
        }
        let set = sets.entry((entity, key_of(fact.value()))).or_default();
        match fact.operation() {
            Operation::Assert => {
                let stamp = Stamp {
                    at: *fact.timestamp(),
                    seq: seq as u64,
                };
                set.assert_stamped(fact.value().clone(), stamp, fact.source().clone());
            }
            Operation::Retract => {
                set.retract(fact.value());
            }
        }
    }
    let live_under =
        |e: Id, key: &AttrKey<Vk>| sets.get(&(e, key.clone())).filter(|s| !s.is_empty());
    let is_live = |e: Id| {
        keys_of(&sets, e)
            .iter()
            .any(|key| live_under(e, key).is_some())
    };
    let entities: Vec<Id> = seen.iter().copied().filter(|e| is_live(*e)).collect();
    let snap = |e: Id, live: &crate::Live<Attr<Val>, String>| -> LiveSnap {
        (
            live.value.clone(),
            live.first,
            live.last,
            live.source.clone(),
            vec![(e, live.first, live.last, live.source.clone())],
        )
    };
    let views = entities
        .iter()
        .map(|&e| {
            let attrs = keys()
                .into_iter()
                .enumerate()
                .map(|(i, key)| {
                    let set = live_under(e, &key);
                    let union: Vec<LiveSnap> = set
                        .into_iter()
                        .flat_map(|s| s.iter())
                        .map(|l| snap(e, l))
                        .collect();
                    let current = match projections[i] {
                        Projection::Union => union.clone(),
                        Projection::Latest => set
                            .and_then(|s| s.latest())
                            .map(|l| snap(e, l))
                            .into_iter()
                            .collect(),
                        Projection::Earliest => set
                            .and_then(|s| s.earliest())
                            .map(|l| snap(e, l))
                            .into_iter()
                            .collect(),
                    };
                    (key, union, current)
                })
                .collect();
            (e, attrs)
        })
        .collect();
    Answers {
        statuses: IDS
            .iter()
            .map(|&e| {
                let status = if !seen.contains(&e) {
                    "unknown"
                } else if is_live(e) {
                    "live"
                } else {
                    "retired"
                };
                (e, status)
            })
            .collect(),
        with: keys()
            .into_iter()
            .map(|key| {
                let with = entities
                    .iter()
                    .copied()
                    .filter(|&e| live_under(e, &key).is_some())
                    .collect();
                (key, with)
            })
            .collect(),
        entities,
        views,
    }
}

/// The keys `e` has a set under.
fn keys_of(sets: &Sets, e: Id) -> Vec<AttrKey<Vk>> {
    sets.keys()
        .filter(|(entity, _)| *entity == e)
        .map(|(_, key)| key.clone())
        .collect()
}

fn reader_facts(bytes: &[u8]) -> Vec<OpenFact<Id, Val, String>> {
    read_as::<Val>(bytes).into_iter().map(|(_, f)| f).collect()
}

/// The line boundaries of the complete lines of `bytes`: where a
/// checkpoint can be saved.
fn boundaries(bytes: &[u8]) -> Vec<usize> {
    let mut cuts = vec![0];
    cuts.extend(
        bytes
            .iter()
            .enumerate()
            .filter(|(_, &b)| b == b'\n')
            .map(|(i, _)| i + 1),
    );
    cuts
}

#[test]
fn a_live_view_answers_as_the_reader_on_a_hand_written_stream() {
    let projections = vec![Projection::Latest; keys().len()];
    let stream = [
        line(&assert(1, isrc("US1"))),
        // Through an alias: the same value.
        "[1,{\"t\":\"ISRC\",\"v\":\"US1\"},\"2024-01-15T10:00:02Z\",\"bob\",\"Assert\"]\n"
            .to_owned(),
        line(&retract(2, isrc("US1"))),
        "[3,{\"t\":\"Mood\",\"v\":1},\"2024-01-15T10:00:00Z\",\"bob\",\"Assert\"]\n".to_owned(),
        "junk\n".to_owned(),
    ]
    .concat();
    let facts = reader_facts(stream.as_bytes());
    let mut view = View::new(policy(&projections));
    for fact in &facts {
        view.observe_open(fact);
    }
    let got = answers(&view, &projections);
    assert_eq!(got, model(&facts, &projections));
    assert_eq!(got.entities, [1, 3]);
    assert_eq!(view.status(&2), EntityStatus::Retired);
    let mood = AttrKey::Unknown("Mood".to_owned());
    assert_eq!(view.entities_with(&mood).collect::<Vec<_>>(), [&3]);
    // One value on 1, refreshed by the alias line: source bob.
    let one = view.view(&1).unwrap();
    let isrcs = one.attr(&AttrKey::Known(Vk::Isrc));
    assert_eq!(isrcs.union().len(), 1);
    assert_eq!(isrcs.current()[0].source, "bob");
}

/// Old-format state inside a checkpoint file (P1 saved the touched set):
/// it loads, resumes, and reports no touched entity.
#[test]
fn a_checkpoint_listing_touched_entities_loads_with_none_touched() {
    let projections = vec![Projection::Union; keys().len()];
    let stream = [line(&assert(1, isrc("US1"))), line(&assert(2, isrc("GB2")))].concat();
    let (_dir, path) = temp_stream(stream.as_bytes());
    let (built, _) = CpView::open_or_build(&path, config(&projections)).unwrap();
    // Serialized by hand, the folding keeps its touched set (0.5/0.6)...
    assert_eq!(
        serde_json::to_value(built.get()).unwrap()["touched"],
        serde_json::json!([1, 2])
    );
    // ... but the checkpoint file has none.
    let checkpoint = CpView::checkpoint_path(&path, &config(&projections)).unwrap();
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&checkpoint).unwrap()).unwrap();
    assert_eq!(json["entries"]["state"]["touched"], serde_json::json!([]));
    json["entries"]["state"]["touched"] = serde_json::json!([2, 1]);
    std::fs::write(&checkpoint, json.to_string()).unwrap();

    let (mut opened, how) = CpView::open_or_build(&path, config(&projections)).unwrap();
    assert!(matches!(how, Opened::Updated { .. }), "{how:?}");
    assert_eq!(
        serde_json::to_value(opened.get()).unwrap()["touched"],
        serde_json::json!([])
    );
    assert!(opened.get_mut().take_touched().is_empty());
    assert_eq!(
        answers(opened.get(), &projections),
        answers(built.get(), &projections)
    );

    // The same for a `FoldingAggregates`, whose folding lists them.
    type CpAgg = Checkpointed<FoldingAggregates<Id, Val, String, LiveCount, Vk>, Id, Val, String>;
    let id = || (CheckpointId::new("agg", 1).unwrap(), policy(&projections));
    let (built, _) = CpAgg::open_or_build(&path, id()).unwrap();
    let checkpoint = CpAgg::checkpoint_path(&path, &id()).unwrap();
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&checkpoint).unwrap()).unwrap();
    assert_eq!(
        json["entries"]["state"]["folding"]["touched"],
        serde_json::json!([])
    );
    json["entries"]["state"]["folding"]["touched"] = serde_json::json!([2, 1]);
    std::fs::write(&checkpoint, json.to_string()).unwrap();

    let (mut opened, how) = CpAgg::open_or_build(&path, id()).unwrap();
    assert!(matches!(how, Opened::Updated { .. }), "{how:?}");
    assert_eq!(
        serde_json::to_value(opened.get()).unwrap(),
        serde_json::to_value(built.get()).unwrap()
    );
    assert!(opened.get_mut().take_touched().is_empty());
}

/// The touched-set rule (ADR-007): never saved; everything after a cold
/// build, nothing after a load, then what the lines read touch.
#[test]
fn touched_sets_are_never_saved_for_views_and_folding_aggregates() {
    let projections = vec![Projection::Latest; keys().len()];
    let stream = [line(&assert(1, isrc("US1"))), line(&assert(2, isrc("GB2")))].concat();
    let (_dir, path) = temp_stream(stream.as_bytes());

    let (mut cold, _) = CpView::open_or_build(&path, config(&projections)).unwrap();
    assert_eq!(cold.get_mut().take_touched(), HashSet::from([1, 2]));
    let (mut warm, _) = CpView::open_or_build(&path, config(&projections)).unwrap();
    assert!(warm.get_mut().take_touched().is_empty());
    append(&path, line(&retract(2, isrc("GB2"))).as_bytes());
    let _ = warm.update(&path).unwrap();
    assert_eq!(warm.get_mut().take_touched(), HashSet::from([2]));
    assert_eq!(warm.get().entities().collect::<Vec<_>>(), [&1]);

    type Agg = FoldingAggregates<Id, Val, String, LiveCount, Vk>;
    type CpAgg = Checkpointed<Agg, Id, Val, String>;
    let id = || (CheckpointId::new("agg", 1).unwrap(), policy(&projections));
    let (mut cold, _) = CpAgg::open_or_build(&path, id()).unwrap();
    assert_eq!(cold.get_mut().take_touched(), HashSet::from([1, 2]));
    let (mut warm, _) = CpAgg::open_or_build(&path, id()).unwrap();
    assert!(warm.get_mut().take_touched().is_empty());
    append(&path, line(&assert(3, isrc("US1"))).as_bytes());
    let _ = warm.update(&path).unwrap();
    assert_eq!(warm.get_mut().take_touched(), HashSet::from([3]));
    // Fed by hand, it collects nothing.
    let mut fed = Agg::new(policy(&projections));
    let touched = fed.apply_facts([assert(1, isrc("US1"))], |_| LiveCount::default());
    assert_eq!(touched, HashSet::from([1]));
    assert!(fed.take_touched().is_empty());
}

/// The number of live values of an entity, for `FoldingAggregates`.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct LiveCount(LiveSet<Val, String>);

impl crate::FactAggregator<Id, Val, String> for LiveCount {
    fn assert(&mut self, value: &Val, source: &String) {
        self.0
            .assert(value.clone(), chrono::DateTime::UNIX_EPOCH, source.clone());
    }

    fn retract(&mut self, value: &Val, _: &String) {
        self.0.retract(value);
    }

    fn is_retired(&self) -> bool {
        self.0.is_empty()
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// A `LiveView` fed by the reader, and a cold `Checkpointed` build,
    /// answer exactly as the naive fold: statuses, `entities`,
    /// `entities_with`, every key's live values with provenance and the
    /// current ones under each projection. The streams hold aliases,
    /// unknown attributes, retracts without asserts, re-asserts,
    /// backdated timestamps and lines the reader rejects.
    #[test]
    fn a_live_view_agrees_with_a_naive_fold_of_the_reader(
        s in stream(40),
        projections in projections(),
    ) {
        let rendered = render(&s);
        let facts = reader_facts(&rendered.bytes);
        let want = model(&facts, &projections);

        let mut fed = View::view_only(rule(&projections));
        for fact in &facts {
            fed.observe_open(fact);
        }
        prop_assert_eq!(&answers(&fed, &projections), &want);

        let (_dir, path) = temp_stream(&rendered.bytes);
        let cold = CpView::build(&path, config(&projections)).unwrap();
        prop_assert_eq!(&answers(cold.get(), &projections), &want);
    }

    /// Resumed from a checkpoint saved at any line boundary and updated to
    /// the end, it answers as the naive fold of the whole stream.
    #[test]
    fn a_resumed_live_view_agrees_with_a_naive_fold_of_the_reader(
        s in stream(30),
        projections in projections(),
        cut in any::<prop::sample::Index>(),
    ) {
        let rendered = render(&s);
        let cuts = boundaries(&rendered.bytes);
        let k = cuts[cut.index(cuts.len())];
        let (_dir, path) = temp_stream(&rendered.bytes[..k]);
        let (_, _) = CpView::open_or_build(&path, config(&projections)).unwrap();
        append(&path, &rendered.bytes[k..]);

        let (resumed, opened) = CpView::open_or_build(&path, config(&projections)).unwrap();
        // An empty stream saves no checkpoint, so it is built again.
        prop_assert!(k == 0 || matches!(opened, Opened::Updated { .. }), "{:?}", opened);
        let want = model(&reader_facts(&rendered.bytes), &projections);
        prop_assert_eq!(&answers(resumed.get(), &projections), &want);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Laws 1 to 4 for `LiveView`.
    #[test]
    fn a_live_view_keeps_the_laws(s in stream(12), projections in projections()) {
        let rendered = render(&s);
        if let Err(violation) = check_laws::<View, Id, Val, String>(&rendered.bytes, config(&projections)) {
            prop_assert!(false, "{}", violation);
        }
    }
}
