//! Checkpointed projections (ADR-007): unit tests, schema evolution,
//! golden bytes, and the laws for `Aggregates`, `Folding` and
//! `FoldingAggregates`.

use super::attr_lines::{
    assert, catch_all_lines, f_at, isrc, line, raw_line, read_as, render, retract, stream,
    stream_of, temp_stream, ts, Id, Mixed, Val, ValNext, ValV1, WithOther, WithOtherNext,
    PRECISE_FLOATS,
};
use super::{append, extended, file_len, pos};
use crate::index::attr_line::probe;
use crate::index::projection_laws::{check_laws, Law};
use crate::index::sidecar::{fnv1a64, open_stream};
use crate::index::{
    Aggregates, CheckpointId, Checkpointable, Checkpointed, IndexError, Opened, Saved, Staleness,
    Unusable, Update,
};
use crate::refs::{RefKind, RefSchema};
use crate::{
    aggregate_open_facts_into, Attr, Fact, FactAggregator, FoldPolicy, Folding, FoldingAggregates,
    LiveSet, OpenFact, Operation, SchemaVersion, StreamPosition, UnknownAttribute,
};
use proptest::prelude::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

// ----------------------------------------------------------------------
// Projections of the tests
// ----------------------------------------------------------------------

/// A toy aggregator with state across lines: the live values of its
/// entity (known and unknown) as a `LiveSet`, the number of lines it saw,
/// and the tags of the unknown ones, in order. Retired when a retract
/// leaves nothing live.
///
/// A value is kept as whether it is known and its JSON text: an injective
/// key, equal exactly when the `Attr`s are. Not the `Attr` itself: an
/// unknown attribute does not always deserialize back as unknown (one
/// whose `v` had a duplicate key decodes once the duplicate is gone), and
/// a projection must resume to what it serialized.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Toy {
    live: LiveSet<(bool, String), String>,
    lines: u32,
    unknown: Vec<String>,
}

impl Toy {
    fn update<V: Serialize>(&mut self, fact: &Fact<Id, Attr<V>, String>) {
        self.lines += 1;
        let known = matches!(fact.value(), Attr::Known(_));
        let key = (known, serde_json::to_string(fact.value()).unwrap());
        self.live
            .update(fact.operation(), &key, *fact.timestamp(), fact.source());
    }
}

impl<V: Serialize + Clone> FactAggregator<Id, V, String> for Toy {
    fn assert(&mut self, _: &V, _: &String) {
        unreachable!("apply is overridden")
    }

    fn retract(&mut self, _: &V, _: &String) {
        unreachable!("apply is overridden")
    }

    fn apply(&mut self, fact: &Fact<Id, V, String>) {
        let (e, v, at, s, op) = fact.clone().into_parts();
        self.update(&Fact::new(e, Attr::Known(v), at, s, op));
    }

    fn apply_unknown(&mut self, fact: &Fact<Id, UnknownAttribute, String>) {
        self.unknown.push(fact.value().t.clone());
        let (e, v, at, s, op) = fact.clone().into_parts();
        self.update(&Fact::new(e, Attr::<V>::Unknown(v), at, s, op));
    }

    fn is_retired(&self) -> bool {
        self.live.is_empty()
    }
}

type Agg = Aggregates<Id, Toy>;
type CpAgg<V> = Checkpointed<Agg, Id, V, String>;

/// A small projection for the golden bytes and the header tests: facts
/// per entity, and the tags of unknown attributes in order.
#[derive(Debug, Serialize, Deserialize)]
struct Count<V> {
    facts: BTreeMap<Id, u32>,
    unknown: Vec<String>,
    #[serde(skip)]
    value: std::marker::PhantomData<V>,
}

impl<V> Checkpointable<Id, V, String> for Count<V> {
    type Checkpoint = Count<V>;
    type Config = ();
    const NAME: &'static str = "count";
    const VERSION: u32 = 1;

    fn origin((): ()) -> Self {
        Count {
            facts: BTreeMap::new(),
            unknown: Vec::new(),
            value: std::marker::PhantomData,
        }
    }

    fn resume(checkpoint: Count<V>, (): ()) -> Self {
        checkpoint
    }

    fn observe(&mut self, fact: OpenFact<Id, V, String>) {
        *self.facts.entry(*fact.entity()).or_default() += 1;
        if let (_, Attr::Unknown(unknown), ..) = fact.into_parts() {
            self.unknown.push(unknown.t);
        }
    }
}

type CpCount = Checkpointed<Count<Val>, Id, Val, String>;

/// [`Count`] at version 2, under the same name.
#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct CountV2(Count<Val>);

impl Checkpointable<Id, Val, String> for CountV2 {
    type Checkpoint = Count<Val>;
    type Config = ();
    const NAME: &'static str = "count";
    const VERSION: u32 = 2;

    fn origin((): ()) -> Self {
        CountV2(Count::origin(()))
    }

    fn resume(checkpoint: Count<Val>, (): ()) -> Self {
        CountV2(checkpoint)
    }

    fn observe(&mut self, fact: OpenFact<Id, Val, String>) {
        self.0.observe(fact);
    }
}

/// Breaks the split law: it does not resume what it serialized.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Forgetful(u32);

impl Checkpointable<Id, Val, String> for Forgetful {
    type Checkpoint = Forgetful;
    type Config = ();
    const NAME: &'static str = "forgetful";
    const VERSION: u32 = 1;

    fn origin((): ()) -> Self {
        Forgetful(0)
    }

    fn resume(_: Forgetful, (): ()) -> Self {
        Forgetful(0)
    }

    fn observe(&mut self, _: OpenFact<Id, Val, String>) {
        self.0 += 1;
    }
}

fn cold<V: DeserializeOwned + Clone + Eq + Serialize + SchemaVersion>(path: &Path) -> CpAgg<V> {
    CpAgg::<V>::build(path, agg_id()).unwrap()
}

/// The id of the aggregates under test.
fn agg_id() -> CheckpointId {
    CheckpointId::new("agg", 1).unwrap()
}

fn state<P: Serialize>(projection: &P) -> String {
    serde_json::to_string(projection).unwrap()
}

/// The aggregates a reader's fold gives: `aggregate_open_facts_into` over
/// every fact an `OpenFact` reader accepts.
fn reader_fold<V: DeserializeOwned + Clone + Serialize>(bytes: &[u8]) -> HashMap<Id, Toy> {
    reader_fold_touched::<V>(bytes).0
}

/// [`reader_fold`] and the entities it touched.
fn reader_fold_touched<V: DeserializeOwned + Clone + Serialize>(
    bytes: &[u8],
) -> (HashMap<Id, Toy>, HashSet<Id>) {
    let mut map = HashMap::new();
    let touched = aggregate_open_facts_into::<Id, V, String, Toy, _>(
        &mut map,
        read_as::<V>(bytes).into_iter().map(|(_, fact)| fact),
    );
    (map, touched)
}

// ----------------------------------------------------------------------
// Opening, updating, saving
// ----------------------------------------------------------------------

#[test]
fn checkpoint_path_appends_proj_and_the_name() {
    assert_eq!(
        CpCount::checkpoint_path("/data/facts.stream", &()).unwrap(),
        Path::new("/data/facts.stream.proj.count")
    );
    let tracks = CheckpointId::new("tracks-2.v1_x", 1).unwrap();
    assert_eq!(
        CpAgg::<Val>::checkpoint_path("facts.stream", &tracks).unwrap(),
        Path::new("facts.stream.proj.tracks-2.v1_x")
    );
}

#[test]
fn a_name_that_is_not_safe_in_a_file_name_is_rejected() {
    let long = "a".repeat(256);
    for name in [
        "",
        ".",
        "..",
        ".hidden",
        "a/b",
        "a\\b",
        "a b",
        "å",
        "a:b",
        long.as_str(),
    ] {
        assert!(
            matches!(
                CheckpointId::new(name.to_owned(), 1),
                Err(IndexError::InvalidName { name: n, .. }) if n == name
            ),
            "{name:?}"
        );
    }
    assert!(CheckpointId::new("a".repeat(255), 1).is_ok());

    /// A projection whose name comes from its configuration, unchecked.
    #[derive(Serialize)]
    struct Named;
    impl Checkpointable<Id, Val, String> for Named {
        type Checkpoint = ();
        type Config = &'static str;
        const NAME: &'static str = "named";
        const VERSION: u32 = 1;
        fn name(config: &&'static str) -> std::borrow::Cow<'static, str> {
            (*config).into()
        }
        fn origin(_: &'static str) -> Self {
            Named
        }
        fn resume((): (), _: &'static str) -> Self {
            Named
        }
        fn observe(&mut self, _: OpenFact<Id, Val, String>) {}
    }
    type CpNamed = Checkpointed<Named, Id, Val, String>;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    assert!(matches!(
        CpNamed::checkpoint_path(&path, &"../up"),
        Err(IndexError::InvalidName { .. })
    ));
    assert!(matches!(
        CpNamed::open_or_build(&path, "../up"),
        Err(IndexError::InvalidName { .. })
    ));
    assert_eq!(
        CpNamed::checkpoint_path(&path, &"ok").unwrap(),
        dir.path().join("facts.stream.proj.ok")
    );
}

/// Two aggregators of one stream, each in its own file; a version bump
/// rebuilds, and the header records the id's name and version.
#[test]
fn each_checkpoint_id_has_its_own_file_and_version() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let a = CheckpointId::new("a", 1).unwrap();
    let b = CheckpointId::new("b", 1).unwrap();
    let (_, _) = CpAgg::<Val>::open_or_build(&path, a.clone()).unwrap();
    let (_, opened) = CpAgg::<Val>::open_or_build(&path, b.clone()).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Missing,
                ..
            }
        ),
        "{opened:?}"
    );
    let file_a = CpAgg::<Val>::checkpoint_path(&path, &a).unwrap();
    let header: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file_a).unwrap()).unwrap();
    assert_eq!(
        (&header["name"], &header["projection_version"]),
        (&"a".into(), &1.into())
    );

    let a2 = CheckpointId::new("a", 2).unwrap();
    let (_, opened) = CpAgg::<Val>::open_or_build(&path, a2).unwrap();
    assert!(
        matches!(
            &opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::HeaderMismatch {
                    field: "projection_version",
                    ..
                }),
                ..
            }
        ),
        "{opened:?}"
    );
    // A file renamed to another id's name is not resumed as that id.
    std::fs::copy(&file_a, CpAgg::<Val>::checkpoint_path(&path, &b).unwrap()).unwrap();
    let (_, opened) = CpAgg::<Val>::open_or_build(&path, b).unwrap();
    assert!(
        matches!(
            &opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::HeaderMismatch { field: "name", .. }),
                ..
            }
        ),
        "{opened:?}"
    );
}

#[test]
fn open_or_build_builds_saves_then_extends_with_the_new_lines_only() {
    let (_dir, path, p) = stream_of(&[
        line(&assert(1, isrc("US1"))),
        line(&assert(2, Val::Flag)),
        "junk\n".to_owned(),
    ]);
    let (built, opened) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Missing,
                save: Saved::Written
            }
        ),
        "{opened:?}"
    );
    assert!(CpAgg::<Val>::checkpoint_path(&path, &agg_id())
        .unwrap()
        .exists());
    assert_eq!(built.observed(), 2);
    assert_eq!(built.skipped(), &[p[2]]);
    assert_eq!(built.get().touched(), &HashSet::from([1, 2]));

    let (mut again, opened) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(&opened, Opened::Updated { update, save: Saved::NotNeeded } if *update == extended(0, 0, false)),
        "{opened:?}"
    );
    assert_eq!(state(again.get()), state(built.get()));
    // Nothing was read, so nothing was touched.
    assert!(again.get_mut().take_touched().is_empty());

    append(&path, line(&retract(1, isrc("US1"))).as_bytes());
    let (opened_cp, opened) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(&opened, Opened::Updated { update, save: Saved::Written } if *update == extended(1, 0, true)),
        "{opened:?}"
    );
    assert_eq!(opened_cp.get().touched(), &HashSet::from([1]));
    // Retired by the retract.
    assert!(opened_cp.get().get(&1).is_none());
    assert_eq!(state(opened_cp.get()), state(cold::<Val>(&path).get()));
    assert_eq!(opened_cp.end(), file_len(&path));
}

#[test]
fn update_works_in_memory_and_save_writes_atomically() {
    let (dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let checkpoint = dir.path().join("elsewhere.proj");
    let (mut cp, _) = CpAgg::<Val>::open_or_build_at(&path, &checkpoint, agg_id()).unwrap();
    let saved = std::fs::read(&checkpoint).unwrap();

    append(&path, line(&assert(3, Val::Score(1))).as_bytes());
    assert_eq!(cp.update(&path).unwrap(), extended(1, 0, true));
    assert_eq!(std::fs::read(&checkpoint).unwrap(), saved);
    assert!(!CpAgg::<Val>::checkpoint_path(&path, &agg_id())
        .unwrap()
        .exists());

    cp.save(&checkpoint).unwrap();
    let loaded = CpAgg::<Val>::load(&checkpoint, agg_id()).unwrap();
    assert_eq!(state(loaded.get()), state(cp.get()));
    assert_eq!(loaded.end(), cp.end());
    assert_eq!(
        cp.checkpoint_bytes().unwrap(),
        std::fs::read(&checkpoint).unwrap()
    );
    let map = cp.into_inner().into_inner();
    assert_eq!(map.len(), 2);
}

#[test]
fn a_missing_stream_is_empty_and_nothing_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing");
    let (cp, opened) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                save: Saved::Skipped,
                ..
            }
        ),
        "{opened:?}"
    );
    assert!(cp.get().is_empty());
    assert_eq!(cp.end(), StreamPosition::START);
    assert!(!CpAgg::<Val>::checkpoint_path(&path, &agg_id())
        .unwrap()
        .exists());
}

#[test]
fn a_truncated_or_replaced_stream_rebuilds() {
    let (_dir, path, _) =
        stream_of(&[line(&assert(1, isrc("US1"))), line(&assert(2, isrc("GB2")))]);
    let mut cp = cold::<Val>(&path);
    let end = cp.end();

    std::fs::write(&path, line(&assert(3, Val::Flag))).unwrap();
    let len = file_len(&path).offset();
    assert_eq!(
        cp.update(&path).unwrap(),
        Update::Rebuilt {
            reason: Staleness::Truncated { end, len },
            indexed: 1,
            skipped: 0
        }
    );
    assert_eq!(state(cp.get()), state(cold::<Val>(&path).get()));

    let end = cp.end();
    std::fs::write(&path, line(&assert(4, Val::Flag))).unwrap();
    assert_eq!(
        cp.update(&path).unwrap(),
        Update::Rebuilt {
            reason: Staleness::Replaced { end },
            indexed: 1,
            skipped: 0
        }
    );
    assert_eq!(cp.get().keys().collect::<Vec<_>>(), [&4]);
}

/// Law 5: lines appended after the update took the stream's length are
/// not seen until the next update.
#[test]
fn lines_appended_during_an_update_are_seen_by_the_next_one() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let mut cp = cold::<Val>(&path);
    append(&path, line(&assert(2, isrc("GB2"))).as_bytes());
    let (file, len) = open_stream(&path).unwrap();
    // Appended after the length was taken.
    append(&path, line(&assert(3, isrc("XX3"))).as_bytes());

    let update = cp.0.finish_update(&path, file, len, None).unwrap();
    assert_eq!(update, extended(1, 0, true));
    assert_eq!(cp.end().offset(), len);
    assert!(cp.get().get(&3).is_none());

    assert_eq!(cp.update(&path).unwrap(), extended(1, 0, true));
    assert!(cp.get().get(&3).is_some());
    assert_eq!(state(cp.get()), state(cold::<Val>(&path).get()));
}

#[test]
fn debug_output_names_the_checkpoint_and_its_projection() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let debug = format!("{:?}", CpCount::build(&path, ()).unwrap());
    assert!(debug.starts_with("Checkpointed {"), "{debug}");
    assert!(debug.contains("facts: {1: 1}"), "{debug}");
}

// ----------------------------------------------------------------------
// The file
// ----------------------------------------------------------------------

/// A stream for the golden file: an assert, CRLF, junk, a blank line, an
/// unknown attribute, a retract, and a torn tail.
const GOLDEN_STREAM: &str = concat!(
    r#"[2,{"t":"Isrc","v":"US1"},"2024-01-15T10:00:00Z","alice","Assert"]"#,
    "\r\n",
    "junk\n",
    "\n",
    r#"[5,{"t":"Rating","v":5},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[2,{"t":"Isrc","v":"US1"},"2024-01-15T10:00:01Z","alice","Retract"]"#,
    "\n",
    r#"[7,{"t":"Isrc","v":"#,
);

/// The end of the complete lines of [`GOLDEN_STREAM`].
const GOLDEN_END: usize = 205;

/// The exact checkpoint bytes for [`GOLDEN_STREAM`].
fn golden_checkpoint() -> String {
    format!(
        concat!(
            r#"{{"format":"stainless-facts/projection","version":1,"#,
            r#""name":"count","projection_version":1,"#,
            r#""entity_type":"{}","value_type":"{}","source_type":"{}","schema_version":0,"#,
            r#""projection_type":"{}","checkpoint_type":"{}","#,
            r#""decode_version":2,"probe":"{{\"a\":{{\"x\":true,\"y\":null}},"#,
            r#"\"b\":[1.0,-0.0,100.0,1.5e-7,0.30000000000000004,1.2345678901234568e29,1e21,\"é/\"]}}","#,
            r#""end":205,"anchor":{{"len":205,"fnv1a64":{}}},"#,
            r#""indexed":3,"skipped":[68],"#,
            r#""entries":{{"unknown":[74],"retagged":[],"#,
            r#""state":{{"facts":{{"2":2,"5":1}},"unknown":["Rating"]}}}}}}"#,
        ),
        std::any::type_name::<Id>(),
        std::any::type_name::<Val>(),
        std::any::type_name::<String>(),
        std::any::type_name::<Count<Val>>(),
        std::any::type_name::<Count<Val>>(),
        fnv1a64(&GOLDEN_STREAM.as_bytes()[..GOLDEN_END]),
    )
}

#[test]
fn checkpoint_bytes_are_pinned_by_a_golden_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    std::fs::write(&path, GOLDEN_STREAM).unwrap();
    let (cp, _) = CpCount::open_or_build(&path, ()).unwrap();

    assert_eq!(cp.end(), pos(GOLDEN_END));
    let written =
        String::from_utf8(std::fs::read(CpCount::checkpoint_path(&path, &()).unwrap()).unwrap())
            .unwrap();
    assert_eq!(written, golden_checkpoint());
}

#[test]
fn load_then_save_reproduces_the_golden_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    let checkpoint = CpCount::checkpoint_path(&path, &()).unwrap();
    std::fs::write(&checkpoint, golden_checkpoint()).unwrap();

    let loaded = CpCount::load(&checkpoint, ()).unwrap();
    let resaved = dir.path().join("resaved");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        golden_checkpoint().into_bytes()
    );
}

#[test]
fn the_checkpoint_is_the_documented_json_object() {
    // The last line is read through an alias, so it is recorded as
    // retagged.
    let (_dir, path, p) = stream_of(&[
        line(&assert(1, isrc("US1"))),
        "junk\n".to_owned(),
        raw_line(4, r#"{"t":"Mood","v":1}"#, "Assert"),
        raw_line(5, r#"{"t":"isrc","v":"US2"}"#, "Assert"),
    ]);
    let cp = CpCount::build(&path, ()).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&cp.checkpoint_bytes().unwrap()).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let end = bytes.len() as u64;
    assert_eq!(
        json,
        serde_json::json!({
            "format": "stainless-facts/projection",
            "version": 1,
            "name": "count",
            "projection_version": 1,
            "entity_type": std::any::type_name::<Id>(),
            "value_type": std::any::type_name::<Val>(),
            "source_type": std::any::type_name::<String>(),
            "schema_version": 0,
            "projection_type": std::any::type_name::<Count<Val>>(),
            "checkpoint_type": std::any::type_name::<Count<Val>>(),
            "decode_version": 2,
            "probe": probe(),
            "end": end,
            "anchor": {"len": end, "fnv1a64": fnv1a64(&bytes)},
            "indexed": 3,
            "skipped": [p[1].offset()],
            "entries": {
                "unknown": [p[2].offset()],
                "retagged": [p[3].offset()],
                "state": {"facts": {"1": 1, "4": 1, "5": 1}, "unknown": ["Mood"]},
            },
        })
    );
}

fn load_edited(edit: impl FnOnce(&mut serde_json::Value)) -> Result<CpCount, IndexError> {
    let (_dir, path, _) = stream_of(&[
        line(&assert(1, isrc("US1"))),
        "junk\n".to_owned(),
        raw_line(4, r#"{"t":"Mood","v":1}"#, "Assert"),
        raw_line(5, r#"{"t":"isrc","v":"US2"}"#, "Assert"),
    ]);
    let cp = CpCount::build(&path, ()).unwrap();
    let mut json: serde_json::Value =
        serde_json::from_slice(&cp.checkpoint_bytes().unwrap()).unwrap();
    edit(&mut json);
    let checkpoint = CpCount::checkpoint_path(&path, &()).unwrap();
    std::fs::write(&checkpoint, json.to_string()).unwrap();
    CpCount::load(&checkpoint, ())
}

fn assert_header_mismatch(
    loaded: Result<CpCount, IndexError>,
    field: &str,
    found: &str,
    expected: &str,
) {
    assert!(
        matches!(
            &loaded,
            Err(IndexError::HeaderMismatch { field: fld, found: fnd, expected: exp })
                if *fld == field && fnd == found && exp == expected
        ),
        "expected a mismatch of {field}: {loaded:?}"
    );
}

#[test]
fn load_rejects_each_kind_of_bad_header() {
    assert_header_mismatch(
        load_edited(|j| j["name"] = "other".into()),
        "name",
        "other",
        "count",
    );
    assert_header_mismatch(
        load_edited(|j| j["projection_version"] = 2.into()),
        "projection_version",
        "2",
        "1",
    );
    assert_header_mismatch(
        load_edited(|j| j["value_type"] = "Other".into()),
        "value_type",
        "Other",
        std::any::type_name::<Val>(),
    );
    assert_header_mismatch(
        load_edited(|j| j["source_type"] = "u8".into()),
        "source_type",
        "u8",
        std::any::type_name::<String>(),
    );
    assert_header_mismatch(
        load_edited(|j| j["schema_version"] = 3.into()),
        "schema_version",
        "3",
        "0",
    );
    assert_header_mismatch(
        load_edited(|j| j["projection_type"] = "Other".into()),
        "projection_type",
        "Other",
        std::any::type_name::<Count<Val>>(),
    );
    assert_header_mismatch(
        load_edited(|j| j["checkpoint_type"] = "Other".into()),
        "checkpoint_type",
        "Other",
        std::any::type_name::<Count<Val>>(),
    );
    assert_header_mismatch(
        load_edited(|j| j["decode_version"] = 1.into()),
        "decode_version",
        "1",
        "2",
    );
    assert_header_mismatch(
        load_edited(|j| j["probe"] = "[]".into()),
        "probe",
        "[]",
        &probe(),
    );
    let entity_type = load_edited(|j| j["entity_type"] = "String".into());
    assert!(
        matches!(entity_type, Err(IndexError::EntityTypeMismatch { .. })),
        "{entity_type:?}"
    );
    for field in [
        "name",
        "projection_version",
        "entity_type",
        "value_type",
        "source_type",
        "schema_version",
        "projection_type",
        "checkpoint_type",
        "decode_version",
        "probe",
    ] {
        let missing = load_edited(|j| {
            j.as_object_mut().unwrap().remove(field);
        });
        assert!(
            matches!(missing, Err(IndexError::NotAnIndex)),
            "{field}: {missing:?}"
        );
    }
    let format = load_edited(|j| j["format"] = "stainless-facts/attribute-index".into());
    assert!(matches!(format, Err(IndexError::NotAnIndex)), "{format:?}");
}

fn assert_inconsistent(check: &str, edit: impl FnOnce(&mut serde_json::Value)) {
    let loaded = load_edited(edit);
    assert!(
        matches!(loaded, Err(IndexError::Inconsistent(c)) if c == check),
        "expected {check:?}: {loaded:?}"
    );
}

#[test]
fn load_rejects_inconsistent_fields() {
    assert_inconsistent("unknown positions not strictly ascending", |j| {
        let unknown = j["entries"]["unknown"][0].clone();
        j["entries"]["unknown"] = serde_json::json!([unknown, unknown]);
    });
    assert_inconsistent("unknown position at or past end", |j| {
        let end = j["end"].clone();
        j["entries"]["unknown"] = serde_json::json!([end]);
    });
    assert_inconsistent("fewer lines observed than recorded positions", |j| {
        j["indexed"] = 1.into();
    });
    assert_inconsistent("retagged positions not strictly ascending", |j| {
        let retagged = j["entries"]["retagged"][0].clone();
        j["entries"]["retagged"] = serde_json::json!([retagged, retagged]);
    });
    assert_inconsistent("retagged position at or past end", |j| {
        let end = j["end"].clone();
        j["entries"]["retagged"] = serde_json::json!([end]);
    });
    assert_inconsistent("retagged position is also unknown", |j| {
        let unknown = j["entries"]["unknown"].clone();
        j["entries"]["retagged"] = unknown;
    });
    assert_inconsistent("skipped position is also indexed", |j| {
        let retagged = j["entries"]["retagged"].clone();
        j["skipped"] = retagged;
    });
    assert_inconsistent("skipped position is also indexed", |j| {
        let unknown = j["entries"]["unknown"].clone();
        j["skipped"] = unknown;
    });
    assert_inconsistent("anchor length is not min(end, 4096)", |j| {
        j["anchor"]["len"] = 1.into();
    });
    // A state that does not decode.
    let state = load_edited(|j| j["entries"]["state"] = serde_json::json!([1, 2]));
    assert!(matches!(state, Err(IndexError::Json(_))), "{state:?}");
}

// ----------------------------------------------------------------------
// Schema evolution
// ----------------------------------------------------------------------

/// Rewrite the checkpoint at `path`'s default location for `to`'s type
/// name instead of `from`'s, everywhere (the value and checkpoint types).
fn relabel<From, To>(checkpoint: &Path) {
    let text = std::fs::read_to_string(checkpoint).unwrap();
    let relabelled = text.replace(std::any::type_name::<From>(), std::any::type_name::<To>());
    assert_ne!(relabelled, text);
    std::fs::write(checkpoint, relabelled).unwrap();
}

#[test]
fn an_added_variant_rebuilds_with_schema_changed() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        raw_line(2, r#"{"t":"Rating","v":5}"#, "Assert"),
        raw_line(3, r#"{"t":"Mood","v":{"level":1}}"#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let (_, _) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    let checkpoint = CpAgg::<Val>::checkpoint_path(&path, &agg_id()).unwrap();
    relabel::<Val, ValNext>(&checkpoint);

    let (next, opened) = CpAgg::<ValNext>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(
            &opened,
            Opened::Updated {
                update: Update::Rebuilt { reason: Staleness::SchemaChanged { at }, indexed: 3, skipped: 0 },
                save: Saved::Written
            } if *at == p[2]
        ),
        "{opened:?}"
    );
    assert_eq!(state(next.get()), state(cold::<ValNext>(&path).get()));
    assert!(next.get()[&3].unknown.is_empty());

    // Still unknown to the new type: checked once, no rebuild.
    let (_dir, path, _) = stream_of(&lines[..2]);
    let (_, _) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    relabel::<Val, ValNext>(&CpAgg::<Val>::checkpoint_path(&path, &agg_id()).unwrap());
    let (_, opened) = CpAgg::<ValNext>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(&opened, Opened::Updated { update, save: Saved::NotNeeded } if *update == extended(0, 0, false)),
        "{opened:?}"
    );
}

#[test]
fn a_skipped_line_the_new_value_type_accepts_rebuilds_with_schema_changed() {
    // `Val` rejects a bare string attribute; `Mixed` decodes it.
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        raw_line(2, r#""x""#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let (built, _) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    assert_eq!(built.skipped(), &[p[1]]);
    relabel::<Val, Mixed>(&CpAgg::<Val>::checkpoint_path(&path, &agg_id()).unwrap());

    let (mixed, opened) = CpAgg::<Mixed>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(
            &opened,
            Opened::Updated {
                update: Update::Rebuilt { reason: Staleness::SchemaChanged { at }, indexed: 2, skipped: 0 },
                ..
            } if *at == p[1]
        ),
        "{opened:?}"
    );
    assert_eq!(state(mixed.get()), state(cold::<Mixed>(&path).get()));
}

#[test]
fn a_new_version_name_schema_version_or_type_rebuilds_with_header_mismatch() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let rebuilt_for = |opened: &Opened, field: &str| {
        assert!(
            matches!(
                opened,
                Opened::Built {
                    reason: Unusable::Unreadable(IndexError::HeaderMismatch { field: f, .. }),
                    save: Saved::Written
                } if *f == field
            ),
            "{field}: {opened:?}"
        );
    };

    // VERSION.
    let (_, _) = CpCount::open_or_build(&path, ()).unwrap();
    let (v2, opened) = Checkpointed::<CountV2, Id, Val, String>::open_or_build(&path, ()).unwrap();
    rebuilt_for(&opened, "projection_version");
    assert_eq!(v2.get().0.facts[&1], 1);

    // SCHEMA_VERSION: the same value type at version 1.
    let (_, _) = CpCount::open_or_build(&path, ()).unwrap();
    relabel::<Val, ValV1>(&CpCount::checkpoint_path(&path, &()).unwrap());
    let (_, opened) =
        Checkpointed::<Count<ValV1>, Id, ValV1, String>::open_or_build(&path, ()).unwrap();
    rebuilt_for(&opened, "schema_version");

    // Another projection type, or checkpoint type, under the same name and
    // types.
    for field in ["projection_type", "checkpoint_type"] {
        let (_, _) = CpCount::open_or_build(&path, ()).unwrap();
        let checkpoint = CpCount::checkpoint_path(&path, &()).unwrap();
        let text = std::fs::read_to_string(&checkpoint).unwrap();
        let from = format!(r#""{field}":"{}""#, std::any::type_name::<Count<Val>>());
        assert!(text.contains(&from), "{text}");
        std::fs::write(
            &checkpoint,
            text.replace(&from, &format!(r#""{field}":"other::Type""#)),
        )
        .unwrap();
        let (_, opened) = CpCount::open_or_build(&path, ()).unwrap();
        rebuilt_for(&opened, field);
    }

    // Projections of one checkpoint type are told apart: `CountV2`
    // serializes as `Count<Val>`, its checkpoint type.
    let (_, _) = CpCount::open_or_build(&path, ()).unwrap();
    let checkpoint = CpCount::checkpoint_path(&path, &()).unwrap();
    let text = std::fs::read_to_string(&checkpoint).unwrap();
    std::fs::write(
        &checkpoint,
        text.replace(r#""projection_version":1"#, r#""projection_version":2"#),
    )
    .unwrap();
    let (_, opened) = Checkpointed::<CountV2, Id, Val, String>::open_or_build(&path, ()).unwrap();
    rebuilt_for(&opened, "projection_type");

    // Another value type: `Count<ValNext>` under the same name.
    let (_, _) = CpCount::open_or_build(&path, ()).unwrap();
    let (_, opened) =
        Checkpointed::<Count<ValNext>, Id, ValNext, String>::open_or_build(&path, ()).unwrap();
    rebuilt_for(&opened, "value_type");
}

#[test]
fn a_torn_checkpoint_is_rebuilt() {
    let (_dir, path, _) =
        stream_of(&[line(&assert(1, isrc("US1"))), line(&assert(2, isrc("GB2")))]);
    let (built, _) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    let checkpoint = CpAgg::<Val>::checkpoint_path(&path, &agg_id()).unwrap();
    let bytes = std::fs::read(&checkpoint).unwrap();
    std::fs::write(&checkpoint, &bytes[..bytes.len() - 3]).unwrap();
    let (rebuilt, opened) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::Json(_)),
                save: Saved::Written
            }
        ),
        "{opened:?}"
    );
    assert_eq!(state(rebuilt.get()), state(built.get()));
    assert_eq!(std::fs::read(&checkpoint).unwrap(), bytes);
}

/// A catch-all variant reads a tag `V` does not know as known, so the line
/// is not unknown; it is recorded as retagged (its serialized tag is
/// `Other`, not its own), and a variant added for it rebuilds.
#[test]
fn a_variant_added_beside_a_catch_all_rebuilds_with_schema_changed() {
    let lines = catch_all_lines();
    let (_dir, path, p) = stream_of(&lines);
    let (built, _) = CpAgg::<WithOther>::open_or_build(&path, agg_id()).unwrap();
    assert!(built.0.entries.unknown.is_empty());
    assert_eq!(built.0.entries.retagged, [p[1], p[2]]);
    relabel::<WithOther, WithOtherNext>(
        &CpAgg::<WithOther>::checkpoint_path(&path, &agg_id()).unwrap(),
    );

    let (next, opened) = CpAgg::<WithOtherNext>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(
            &opened,
            Opened::Updated {
                update: Update::Rebuilt { reason: Staleness::SchemaChanged { at }, indexed: 3, skipped: 0 },
                save: Saved::Written
            } if *at == p[1]
        ),
        "{opened:?}"
    );
    assert_eq!(state(next.get()), state(cold::<WithOtherNext>(&path).get()));
    assert_eq!(next.0.entries.retagged, [p[2]]);

    // Still a catch-all line to the new type: checked once, no rebuild.
    let (_dir, path, _) = stream_of(&[lines[0].clone(), lines[2].clone()]);
    let (_, _) = CpAgg::<WithOther>::open_or_build(&path, agg_id()).unwrap();
    relabel::<WithOther, WithOtherNext>(
        &CpAgg::<WithOther>::checkpoint_path(&path, &agg_id()).unwrap(),
    );
    let (_, opened) = CpAgg::<WithOtherNext>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(&opened, Opened::Updated { update, save: Saved::NotNeeded } if *update == extended(0, 0, false)),
        "{opened:?}"
    );
}

/// An alias is recorded as retagged too, and still reads so after a load:
/// no rebuild.
#[test]
fn a_line_read_through_an_alias_is_rechecked_without_a_rebuild() {
    let (_dir, path, p) = stream_of(&[
        raw_line(1, r#"{"t":"ISRC","v":"US1"}"#, "Assert"),
        raw_line(1, r#"["isrc","US2"]"#, "Assert"),
        raw_line(1, r#"["Isrc","US3"]"#, "Assert"),
        line(&assert(1, isrc("US4"))),
    ]);
    let (built, _) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    assert_eq!(built.0.entries.retagged, [p[0], p[1]]);
    let (_, opened) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    assert!(
        matches!(&opened, Opened::Updated { update, save: Saved::NotNeeded } if *update == extended(0, 0, false)),
        "{opened:?}"
    );
}

/// The checkpoint of a stream is never the stream: the same path, a
/// symlink or a hard link to it is refused before anything is written.
#[test]
fn a_checkpoint_path_that_is_the_stream_is_refused() {
    let (dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let bytes = std::fs::read(&path).unwrap();
    let refused = |result: Result<(CpAgg<Val>, Opened), IndexError>| {
        assert!(
            matches!(&result, Err(IndexError::SidecarIsStream { .. })),
            "{result:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    };
    refused(CpAgg::<Val>::open_or_build_at(&path, &path, agg_id()));
    // The same file under another spelling of its path.
    let spelled = dir.path().join(".").join("facts.stream");
    refused(CpAgg::<Val>::open_or_build_at(&path, &spelled, agg_id()));
    #[cfg(unix)]
    {
        let link = dir.path().join("symlink");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        refused(CpAgg::<Val>::open_or_build_at(&path, &link, agg_id()));
        // The default checkpoint file, hard linked to the stream.
        let hard = CpAgg::<Val>::checkpoint_path(&path, &agg_id()).unwrap();
        std::fs::hard_link(&path, &hard).unwrap();
        refused(CpAgg::<Val>::open_or_build(&path, agg_id()));
        refused(CpAgg::<Val>::open_or_build_at(&path, &hard, agg_id()));
    }
}

/// A caller's path that holds a file this crate did not write is left as
/// it is; one it wrote (torn, empty, or for another projection) is
/// replaced.
#[test]
fn open_or_build_at_does_not_replace_a_file_it_did_not_write() {
    let (dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let at = dir.path().join("notes.txt");
    let foreign: [&[u8]; 3] = [
        b"my notes\n",
        br#"{"format":"stainless-facts/attribute-index","version":1}"#,
        b"[1,2]",
    ];
    for bytes in foreign {
        std::fs::write(&at, bytes).unwrap();
        let (cp, opened) = CpAgg::<Val>::open_or_build_at(&path, &at, agg_id()).unwrap();
        assert!(
            matches!(
                &opened,
                Opened::Built {
                    reason: Unusable::Unreadable(_),
                    save: Saved::Failed(IndexError::ForeignFile { path: p })
                } if *p == at
            ),
            "{opened:?}"
        );
        assert_eq!(std::fs::read(&at).unwrap(), bytes);
        assert_eq!(cp.get().len(), 1);
    }

    let (cp, _) = CpAgg::<Val>::open_or_build_at(&path, dir.path().join("cp"), agg_id()).unwrap();
    let ours = cp.checkpoint_bytes().unwrap();
    let other_name = CheckpointId::new("other", 1).unwrap();
    let (other, _) =
        CpAgg::<Val>::open_or_build_at(&path, dir.path().join("o"), other_name).unwrap();
    let replaceable: [Vec<u8>; 4] = [
        Vec::new(),
        ours[..5].to_vec(),
        ours[..ours.len() / 2].to_vec(),
        other.checkpoint_bytes().unwrap(),
    ];
    for bytes in replaceable {
        std::fs::write(&at, &bytes).unwrap();
        let (_, opened) = CpAgg::<Val>::open_or_build_at(&path, &at, agg_id()).unwrap();
        assert!(
            matches!(
                &opened,
                Opened::Built {
                    save: Saved::Written,
                    ..
                }
            ),
            "{bytes:?}: {opened:?}"
        );
        assert_eq!(std::fs::read(&at).unwrap(), ours);
    }
}

/// A checkpoint of `Aggregates` that lists an entity twice is not
/// resumed: it does not deserialize, so `open_or_build` rebuilds it.
#[test]
fn an_aggregates_checkpoint_listing_an_entity_twice_is_rebuilt() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let (built, _) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    let checkpoint = CpAgg::<Val>::checkpoint_path(&path, &agg_id()).unwrap();
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&checkpoint).unwrap()).unwrap();
    let pair = json["entries"]["state"][0].clone();
    json["entries"]["state"] = serde_json::json!([pair, pair]);
    std::fs::write(&checkpoint, json.to_string()).unwrap();

    let loaded = CpAgg::<Val>::load(&checkpoint, agg_id());
    assert!(
        matches!(&loaded, Err(IndexError::Json(e)) if e.to_string().contains("listed twice")),
        "{loaded:?}"
    );
    let (rebuilt, opened) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
    assert!(matches!(opened, Opened::Built { .. }), "{opened:?}");
    assert_eq!(state(rebuilt.get()), state(built.get()));
}

// ----------------------------------------------------------------------
// The law helper
// ----------------------------------------------------------------------

#[test]
fn the_law_helper_accepts_a_lawful_projection_and_names_a_broken_one() {
    let stream = [
        line(&assert(1, isrc("US1"))),
        "junk\n".to_owned(),
        raw_line(2, r#"{"t":"Rating","v":5}"#, "Assert"),
        line(&retract(1, isrc("US1"))),
    ]
    .concat();
    check_laws::<Agg, Id, Val, String>(&stream, agg_id()).unwrap();
    check_laws::<Count<Val>, Id, Val, String>(&stream, ()).unwrap();
    check_laws::<Count<Val>, Id, Val, String>("", ()).unwrap();

    // Opening its checkpoint again forgets what it saw.
    let broken = check_laws::<Forgetful, Id, Val, String>(&stream, ()).unwrap_err();
    assert_eq!(broken.law, Law::Idempotent);
    assert_eq!(broken.at, None);
    assert!(
        broken
            .to_string()
            .starts_with("the idempotent law is broken: expected 3 (end "),
        "{broken}"
    );
}

// ----------------------------------------------------------------------
// Folding and FoldingAggregates
// ----------------------------------------------------------------------

/// A value type with an absorb edge, for `Folding`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum Fv {
    Absorbs(Id),
    Name(u8),
    Tag(u8),
    /// Also written with its key twice ([`FvItem::DupMeta`]), which the
    /// reader reads as an unknown attribute.
    Meta {
        a: u8,
    },
}

impl SchemaVersion for Fv {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum FvRef {
    Absorbs,
}

impl RefSchema<Id> for Fv {
    type Attr = FvRef;
    const REF_TAGS: &'static [&'static str] = &["Absorbs"];

    fn ref_target(&self) -> Option<(FvRef, &Id)> {
        match self {
            Fv::Absorbs(target) => Some((FvRef::Absorbs, target)),
            Fv::Name(_) | Fv::Tag(_) | Fv::Meta { .. } => None,
        }
    }

    fn kind(_: FvRef) -> RefKind {
        RefKind::Ref
    }
}

fn fv_policy() -> FoldPolicy<FvRef> {
    FoldPolicy::new().absorbs(|attr| attr == FvRef::Absorbs)
}

/// The configuration of a checkpointed folding: its id and policy.
fn fv_config() -> (CheckpointId, FoldPolicy<FvRef>) {
    (CheckpointId::new("fold", 1).unwrap(), fv_policy())
}

type Fold = Folding<Id, Fv, String>;
type FoldAgg = FoldingAggregates<Id, Fv, String, Toy>;

/// One line of a generated stream for the folding tests.
#[derive(Debug, Clone)]
enum FvItem {
    Fact(Id, Fv, u8, Operation),
    /// A ref from a newer writer this reader cannot decode.
    Merges(Id, Id, Operation),
    /// `Meta { a }` with the key twice: `Fv` rejects it, so the reader
    /// reads an unknown attribute whose JSON `Fv` decodes.
    DupMeta(Id, u8, Operation),
    /// An unknown attribute with a float of [`PRECISE_FLOATS`] (by index),
    /// which a `Folding` checkpoint holds and must read back exactly.
    Ratio(Id, usize, Operation),
    Junk,
    Blank,
}

impl FvItem {
    fn body(&self) -> String {
        let op = |op: &Operation| match op {
            Operation::Assert => "Assert",
            Operation::Retract => "Retract",
        };
        match self {
            FvItem::Fact(e, v, n, o) => Fact::new(
                *e,
                v.clone(),
                ts(*n).parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
                "alice".to_owned(),
                *o,
            )
            .to_line()
            .unwrap(),
            FvItem::Merges(e, x, o) => format!(
                r#"[{e},{{"t":"Merges","v":{x}}},"{}","bob","{}"]"#,
                ts(0),
                op(o)
            ),
            FvItem::DupMeta(e, a, o) => format!(
                r#"[{e},{{"t":"Meta","v":{{"a":{a},"a":{a}}}}},"{}","bob","{}"]"#,
                ts(0),
                op(o)
            ),
            FvItem::Ratio(e, i, o) => format!(
                r#"[{e},{{"t":"Ratio","v":{}}},"{}","bob","{}"]"#,
                PRECISE_FLOATS[*i],
                ts(0),
                op(o)
            ),
            FvItem::Junk => "junk".to_owned(),
            FvItem::Blank => " ".to_owned(),
        }
    }
}

fn fv_item() -> impl Strategy<Value = FvItem> {
    let id = || 1..5u64;
    let op = || {
        prop::bool::weighted(0.7).prop_map(|a| {
            if a {
                Operation::Assert
            } else {
                Operation::Retract
            }
        })
    };
    let value = prop_oneof![
        3 => id().prop_map(Fv::Absorbs),
        2 => (0..2u8).prop_map(Fv::Name),
        2 => (0..2u8).prop_map(Fv::Tag),
        1 => (0..2u8).prop_map(|a| Fv::Meta { a }),
    ];
    prop_oneof![
        8 => (id(), value, 0..3u8, op()).prop_map(|(e, v, n, o)| FvItem::Fact(e, v, n, o)),
        1 => (id(), id(), op()).prop_map(|(e, x, o)| FvItem::Merges(e, x, o)),
        1 => (id(), 0..2u8, op()).prop_map(|(e, a, o)| FvItem::DupMeta(e, a, o)),
        1 => (id(), 0..PRECISE_FLOATS.len(), op()).prop_map(|(e, i, o)| FvItem::Ratio(e, i, o)),
        1 => Just(FvItem::Junk),
        1 => Just(FvItem::Blank),
    ]
}

/// The bytes of a folding stream, with a torn tail if `torn`.
fn fv_stream(items: &[FvItem], torn: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    for item in items {
        bytes.extend(item.body().into_bytes());
        bytes.push(b'\n');
    }
    if torn {
        bytes.extend_from_slice(br#"[1,{"t":"Name","v""#);
    }
    bytes
}

#[test]
fn a_checkpointed_folding_agrees_with_a_folding_fed_by_the_reader() {
    let items = [
        FvItem::Fact(1, Fv::Name(1), 1, Operation::Assert),
        FvItem::Fact(2, Fv::Name(2), 2, Operation::Assert),
        FvItem::Fact(2, Fv::Absorbs(1), 3, Operation::Assert),
        FvItem::Merges(3, 1, Operation::Assert),
        FvItem::Junk,
    ];
    let bytes = fv_stream(&items, false);
    let (_dir, path) = temp_stream(&bytes);
    let (cp, _) = Checkpointed::<Fold, Id, Fv, String>::open_or_build(&path, fv_config()).unwrap();
    assert_eq!(cp.get().head(&1), &2);
    assert_eq!(cp.get().members(&2), &[2, 1]);

    let mut fed = Fold::new(fv_policy());
    for (_, fact) in read_as::<Fv>(&bytes) {
        fed.observe_open(&fact);
    }
    assert_eq!(state(cp.get()), state(&fed));

    // Resumed from the file, it keeps folding.
    append(
        &path,
        FvItem::Fact(2, Fv::Absorbs(1), 4, Operation::Retract)
            .body()
            .as_bytes(),
    );
    append(&path, b"\n");
    let (cp, opened) =
        Checkpointed::<Fold, Id, Fv, String>::open_or_build(&path, fv_config()).unwrap();
    assert!(matches!(opened, Opened::Updated { .. }), "{opened:?}");
    assert_eq!(cp.get().head(&1), &1);
    assert_eq!(
        CpFoldAgg::checkpoint_path("s", &fv_config()).unwrap(),
        Path::new("s.proj.fold")
    );
}

type CpFoldAgg = Checkpointed<FoldAgg, Id, Fv, String>;

/// A line whose attribute `Fv` rejects for a duplicate key is an unknown
/// attribute to the reader, with the key once in its `v`, so its JSON is
/// that of the known `Meta { a: 1 }`. The checkpoint stores it in the
/// tagged form, so a resumed folding keeps it unknown, as a cold build
/// does: the Retract of the known value does not cancel it.
#[test]
fn a_folding_resumes_an_unknown_attribute_with_a_duplicate_key_as_unknown() {
    // Both serialize alike; the retract tells them apart: it cancels the
    // known value, not the unknown one.
    let stream = concat!(
        r#"[1,{"t":"Meta","v":{"a":1,"a":1}},"2024-01-15T10:00:00Z","bob","Assert"]"#,
        "\n",
        r#"[1,{"t":"Meta","v":{"a":1}},"2024-01-15T10:00:01Z","bob","Retract"]"#,
        "\n",
    );
    let read = read_as::<Fv>(stream.as_bytes());
    assert!(matches!(read[0].1.value(), Attr::Unknown(_)), "{read:?}");
    assert!(matches!(read[1].1.value(), Attr::Known(_)), "{read:?}");
    check_laws::<Fold, Id, Fv, String>(stream, fv_config()).unwrap();
    check_laws::<FoldAgg, Id, Fv, String>(stream, fv_config()).unwrap();
}

#[test]
fn a_checkpointed_folding_aggregates_resolves_folded_entities() {
    let items = [
        FvItem::Fact(1, Fv::Tag(1), 1, Operation::Assert),
        FvItem::Fact(2, Fv::Absorbs(1), 2, Operation::Assert),
        FvItem::Fact(1, Fv::Tag(0), 3, Operation::Assert),
    ];
    let (_dir, path) = temp_stream(&fv_stream(&items, false));
    let (cp, _) = CpFoldAgg::open_or_build(&path, fv_config()).unwrap();
    assert!(cp.get().get(&1).is_none());
    let (head, toy) = cp.get().get_resolved(&1).unwrap();
    assert_eq!(*head, 2);
    assert_eq!(toy.live.len(), 3);
}

// ----------------------------------------------------------------------
// Laws
// ----------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Law 2 against the real reader, exactly: the aggregates of a cold
    /// build are `aggregate_open_facts_into` over every fact an `OpenFact`
    /// reader accepts, and the skipped lines are those it rejects.
    #[test]
    fn aggregates_agree_with_an_open_fact_reader(s in stream(40)) {
        let rendered = render(&s);
        let (_dir, path) = temp_stream(&rendered.bytes);
        let cp = cold::<Val>(&path);
        let (want, touched) = reader_fold_touched::<Val>(&rendered.bytes);
        prop_assert_eq!(cp.get().aggregates(), &want);
        prop_assert_eq!(cp.get().touched(), &touched);
        prop_assert_eq!(cp.skipped(), rendered.rejected.as_slice());
        prop_assert_eq!(cp.observed(), rendered.accepted.len() as u64);
        prop_assert_eq!(cp.end(), rendered.end);
    }

    /// A schema change over a saved checkpoint: whether it rebuilds or
    /// extends, the result is a cold build with the new value type.
    #[test]
    fn a_checkpoint_relabelled_for_an_added_variant_agrees_with_the_new_reader(
        s in stream(20),
        more in stream(20),
    ) {
        let rendered = render(&(s.0, None));
        let (_dir, path) = temp_stream(&rendered.bytes);
        let (_, _) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
        relabel::<Val, ValNext>(&CpAgg::<Val>::checkpoint_path(&path, &agg_id()).unwrap());
        append(&path, &render(&more).bytes);

        let (next, _) = CpAgg::<ValNext>::open_or_build(&path, agg_id()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        prop_assert_eq!(next.get().aggregates(), &reader_fold::<ValNext>(&bytes));
    }

    /// A torn checkpoint, cut anywhere, is rebuilt and replaced.
    #[test]
    fn a_checkpoint_torn_anywhere_is_rebuilt(s in stream(12), cut in any::<prop::sample::Index>()) {
        let rendered = render(&s);
        let (_dir, path) = temp_stream(&rendered.bytes);
        let built = cold::<Val>(&path);
        let bytes = built.checkpoint_bytes().unwrap();
        let k = cut.index(bytes.len());
        let checkpoint = CpAgg::<Val>::checkpoint_path(&path, &agg_id()).unwrap();
        std::fs::write(&checkpoint, &bytes[..k]).unwrap();

        let (cp, opened) = CpAgg::<Val>::open_or_build(&path, agg_id()).unwrap();
        prop_assert!(
            matches!(opened, Opened::Built { reason: Unusable::Unreadable(_), save: Saved::Written }),
            "k = {}: {:?}", k, opened
        );
        prop_assert_eq!(state(cp.get()), state(built.get()));
        prop_assert_eq!(std::fs::read(&checkpoint).unwrap(), bytes);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Laws 1 to 4 for `Aggregates` with an aggregator that keeps state
    /// across lines, over every way the reader accepts or rejects a line.
    #[test]
    fn aggregates_keep_the_laws(s in stream(12)) {
        let rendered = render(&s);
        if let Err(violation) = check_laws::<Agg, Id, Val, String>(&rendered.bytes, agg_id()) {
            prop_assert!(false, "{}", violation);
        }
    }

    /// Laws 1 to 4 for `Folding`.
    #[test]
    fn folding_keeps_the_laws(
        items in prop::collection::vec(fv_item(), 0..14),
        torn in any::<bool>(),
    ) {
        let bytes = fv_stream(&items, torn);
        if let Err(violation) = check_laws::<Fold, Id, Fv, String>(&bytes, fv_config()) {
            prop_assert!(false, "{}", violation);
        }
    }

    /// Laws 1 to 4 for `FoldingAggregates`.
    #[test]
    fn folding_aggregates_keep_the_laws(
        items in prop::collection::vec(fv_item(), 0..14),
        torn in any::<bool>(),
    ) {
        let bytes = fv_stream(&items, torn);
        if let Err(violation) = check_laws::<FoldAgg, Id, Fv, String>(&bytes, fv_config()) {
            prop_assert!(false, "{}", violation);
        }
    }
}

/// The test values: the facts the property tests use decode as the tests
/// expect.
#[test]
fn the_generated_lines_read_as_expected() {
    let fact = f_at(1, isrc("US1"), 0, Operation::Assert);
    assert_eq!(read_as::<Val>(line(&fact).as_bytes()).len(), 1);
    let merges = FvItem::Merges(1, 2, Operation::Assert).body() + "\n";
    let read = read_as::<Fv>(merges.as_bytes());
    assert!(matches!(read[0].1.value(), Attr::Unknown(u) if u.t == "Merges"));
    let dup = FvItem::DupMeta(1, 1, Operation::Assert).body() + "\n";
    let read = read_as::<Fv>(dup.as_bytes());
    assert!(matches!(read[0].1.value(), Attr::Unknown(u) if u.t == "Meta"));
    let json = serde_json::to_string(read[0].1.value()).unwrap();
    assert!(matches!(
        serde_json::from_str::<Attr<Fv>>(&json).unwrap(),
        Attr::Known(_)
    ));
}
