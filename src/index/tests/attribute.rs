//! The attribute index (AEVT, ADR-006): unit tests and laws.

use super::attr_lines::{
    assert, f_at, isrc, line, note_line, raw_line, read_as, render, retract, stream, stream_of,
    tag_of, tags, temp_stream, ts, Id, Item, Lossy, Mixed, Stream, Val, ValC, ValLess, ValNext,
    ValV1, WithOther, WithOtherNext, IDS, PITCH,
};
use super::{append, extended, file_len, pos, Wide, BIG};
use crate::index::attr_line::probe;
use crate::index::sidecar::fnv1a64;
use crate::index::{
    AttributeIndex, Holding, IndexError, InvalidValueReason, Opened, Saved, Staleness, Unusable,
    Update, ValueIndex,
};
use crate::{Attr, LiveSet, OpenFact, Operation, SchemaVersion, StreamPosition};
use proptest::prelude::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::hash::Hash;
use std::io;
use std::path::{Path, PathBuf};

type Index = AttributeIndex<Id, Val, String>;

/// An entity, its live values (as the reader decodes them, in order) and
/// its positions.
type Row<V> = (Id, Vec<Attr<V>>, Vec<StreamPosition>);

/// What the generic helpers need of a value type.
trait Value: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion {}

impl<V: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion> Value for V {}

fn build(path: &Path) -> Index {
    Index::build(path).unwrap()
}

fn live_values<V: Value>(
    index: &AttributeIndex<Id, V, String>,
    tag: &str,
    entity: Id,
) -> Vec<Attr<V>> {
    index.live_values(tag, &entity).cloned().collect()
}

fn row<V: Value>(index: &AttributeIndex<Id, V, String>, tag: &str, h: Holding<'_, Id>) -> Row<V> {
    let values = live_values(index, tag, *h.entity);
    assert_eq!(h.live, !values.is_empty());
    (*h.entity, values, h.positions.to_vec())
}

fn history<V: Value>(index: &AttributeIndex<Id, V, String>, tag: &str) -> Vec<Row<V>> {
    index.history(tag).map(|h| row(index, tag, h)).collect()
}

fn live(index: &Index, tag: &str) -> Vec<Row<Val>> {
    index
        .entities_with(tag)
        .map(|h| row(index, tag, h))
        .collect()
}

fn known(value: Val) -> Attr<Val> {
    Attr::Known(value)
}

fn unknown(json: &str) -> Attr<Val> {
    Attr::Unknown(serde_json::from_str(json).unwrap())
}

/// Every tag, in order, with every entity's row.
type Observed<V> = Vec<(String, Vec<Row<V>>)>;

fn observed<V: Value>(index: &AttributeIndex<Id, V, String>) -> Observed<V> {
    index
        .tags()
        .map(|tag| (tag.to_owned(), history(index, tag)))
        .collect()
}

// ----------------------------------------------------------------------
// Building and querying
// ----------------------------------------------------------------------

#[test]
fn build_lists_each_entitys_live_values_and_positions_per_attribute() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        line(&assert(2, isrc("GB2"))),
        line(&assert(1, Val::Label("x".into()))),
        line(&assert(1, isrc("US2"))),
        line(&retract(1, isrc("US1"))),
        // Redundant re-assert.
        line(&assert(2, isrc("GB2"))),
        // Absent retract: recorded, never live.
        line(&retract(9, Val::Flag)),
        raw_line(4, r#"{"t":"Mood","v":"calm"}"#, "Assert"),
        line(&retract(2, isrc("GB2"))),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        index.tags().collect::<Vec<_>>(),
        ["Isrc", "Label", "Flag", "Mood"]
    );
    assert_eq!(
        history(&index, "Isrc"),
        vec![
            (1, vec![known(isrc("US2"))], vec![p[0], p[3], p[4]]),
            (2, vec![], vec![p[1], p[5], p[8]]),
        ]
    );
    assert_eq!(live(&index, "Isrc").len(), 1);
    assert_eq!(history(&index, "Flag"), vec![(9, vec![], vec![p[6]])]);
    assert_eq!(
        live(&index, "Mood"),
        vec![(4, vec![unknown(r#"{"t":"Mood","v":"calm"}"#)], vec![p[7]])]
    );
    assert!(index.has("Label", &1));
    assert!(!index.has("Isrc", &2));
    assert!(!index.has("Nope", &1));
    assert_eq!(index.0.entries.unknown, [p[7]]);
    assert_eq!(index.indexed(), 9);
    assert!(index.skipped().is_empty());
    assert_eq!(index.end(), file_len(&path));
}

#[test]
fn attributes_of_lists_the_tags_an_entity_has_now() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        line(&assert(1, Val::Score(1))),
        line(&assert(2, Val::Flag)),
        line(&retract(1, isrc("US1"))),
        line(&assert(1, Val::Flag)),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let index = build(&path);
    assert_eq!(
        index.attributes_of(&1).collect::<Vec<_>>(),
        ["Score", "Flag"]
    );
    assert_eq!(index.attributes_of(&2).collect::<Vec<_>>(), ["Flag"]);
    assert_eq!(index.attributes_of(&3).count(), 0);
}

/// The live values are in the order of a reader's `LiveSet`: by the
/// timestamp of the assert that made each live, then log order; a
/// redundant re-assert does not move a value.
#[test]
fn live_values_are_in_live_set_order() {
    let lines = vec![
        line(&f_at(1, isrc("b"), 2, Operation::Assert)),
        line(&f_at(1, isrc("a"), 1, Operation::Assert)),
        line(&f_at(1, isrc("c"), 2, Operation::Assert)),
        // Redundant: stays where it is.
        line(&f_at(1, isrc("a"), 5, Operation::Assert)),
        // Backdated past every other.
        line(&f_at(1, isrc("d"), 0, Operation::Assert)),
        // Retracted and asserted again: placed by the new assert.
        line(&f_at(1, isrc("b"), 3, Operation::Retract)),
        line(&f_at(1, isrc("b"), 1, Operation::Assert)),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        live_values(&index, "Isrc", 1),
        ["d", "a", "b", "c"].map(|s| known(isrc(s)))
    );
    let sidecar = Index::sidecar_path(&path);
    index.save(&sidecar).unwrap();
    let loaded = Index::load(&sidecar).unwrap();
    assert_eq!(loaded, index);
    assert_eq!(
        live_values(&loaded, "Isrc", 1),
        live_values(&index, "Isrc", 1)
    );
}

#[test]
fn lookups_take_a_borrowed_entity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    let fact = crate::Fact::new(
        "e1".to_owned(),
        isrc("US1"),
        ts(0).parse().unwrap(),
        "bob".to_owned(),
        Operation::Assert,
    );
    std::fs::write(&path, format!("{}\n", fact.to_line().unwrap())).unwrap();
    let index = AttributeIndex::<String, Val, String>::build(&path).unwrap();
    assert!(index.has("Isrc", "e1"));
    assert_eq!(index.live_values("Isrc", "e1").len(), 1);
    assert_eq!(index.attributes_of("e1").collect::<Vec<_>>(), ["Isrc"]);
}

#[test]
fn aliases_are_one_attribute_under_the_serialized_tag() {
    let lines = vec![
        raw_line(1, r#"{"t":"ISRC","v":"US1"}"#, "Assert"),
        raw_line(1, r#"{"t":"Isrc","v":"US1"}"#, "Retract"),
        raw_line(2, r#"{"t":"Isrc","v":"US1"}"#, "Assert"),
        raw_line(2, r#"{"t":"isrc","v":"US1"}"#, "Retract"),
        raw_line(3, r#"{"t":"isrc","v":"US1"}"#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(index.tags().collect::<Vec<_>>(), ["Isrc"]);
    assert_eq!(
        history(&index, "Isrc"),
        vec![
            (1, vec![], vec![p[0], p[1]]),
            (2, vec![], vec![p[2], p[3]]),
            (3, vec![known(isrc("US1"))], vec![p[4]]),
        ]
    );
    // Tags are serialized names: an alias is not one.
    assert_eq!(index.history("ISRC").len(), 0);
}

#[test]
fn one_value_written_differently_is_one_value_as_for_the_reader() {
    let lines = vec![
        raw_line(1, r#"{"t":"Score","v":7}"#, "Assert"),
        raw_line(1, r#" { "v" : 7 , "t" : "Score" } "#, "Retract"),
        raw_line(2, r#"["Score",7]"#, "Assert"),
        raw_line(2, r#"{"t":"Score","v":7,"by":"x"}"#, "Retract"),
        raw_line(3, r#"{"t":"Score","v":7.0}"#, "Assert"),
        raw_line(3, r#"{"t":"Score","v":7}"#, "Assert"),
        raw_line(4, r#"{"t":"Mood","v":1}"#, "Assert"),
        raw_line(4, r#"{"t":"Mood","v":1.0}"#, "Assert"),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(live_values(&index, "Score", 1), []);
    assert_eq!(live_values(&index, "Score", 2), []);
    assert_eq!(
        live_values(&index, "Score", 3),
        [unknown(r#"{"t":"Score","v":7.0}"#), known(Val::Score(7))]
    );
    assert_eq!(
        live_values(&index, "Mood", 4),
        [
            unknown(r#"{"t":"Mood","v":1}"#),
            unknown(r#"{"t":"Mood","v":1.0}"#)
        ]
    );
}

#[test]
fn every_line_the_reader_accepts_is_indexed_and_the_rest_skipped() {
    let lines = vec![
        // 0: unknown with an extra key: rejected.
        raw_line(1, r#"{"t":"Mood","v":1,"by":"tool"}"#, "Assert"),
        // 1: known with an extra key: accepted.
        raw_line(1, r#"{"t":"Label","v":"x","by":"tool"}"#, "Assert"),
        // 2: not an attribute.
        raw_line(1, r#""Song""#, "Assert"),
        // 3: not JSON.
        "junk\n".to_owned(),
        // 4: a provenance that is not a `String`.
        format!(
            "[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{}\",7,\"Assert\"]\n",
            ts(0)
        ),
        // 5: blank.
        "\n".to_owned(),
        // 6: `Meta` with a key twice: unknown, accepted.
        raw_line(1, r#"{"t":"Meta","v":{"a":1,"a":2,"b":""}}"#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);
    assert_eq!(index.skipped(), &[p[0], p[2], p[3], p[4]]);
    assert_eq!(index.indexed(), 2);
    assert_eq!(index.0.entries.unknown, [p[6]]);
    assert_eq!(
        live_values(&index, "Meta", 1),
        [unknown(r#"{"t":"Meta","v":{"a":2,"b":""}}"#)]
    );
}

#[test]
fn integers_wider_than_64_bits_are_distinct_live_values() {
    let late = |n: u128| format!(r#"{{"v":{n},"t":"Big"}}"#);
    let lines = vec![
        line(&assert(1, Val::Big(BIG))),
        line(&assert(1, Val::Big(BIG + 1))),
        // `v` before `t`: unknown, the nearest `f64`: one value.
        raw_line(2, &late(BIG), "Assert"),
        raw_line(2, &late(BIG + 1), "Assert"),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let index = build(&path);
    assert_eq!(
        live_values(&index, "Big", 1),
        [known(Val::Big(BIG)), known(Val::Big(BIG + 1))]
    );
    assert_eq!(live_values(&index, "Big", 2).len(), 1);
    assert!(matches!(live_values(&index, "Big", 2)[0], Attr::Unknown(_)));
}

/// Values are told apart by the value type's `Eq`: a set listed in another
/// order, or with an element twice, is the same set.
#[test]
fn a_set_written_in_any_order_is_one_live_value() {
    let lines = vec![
        raw_line(1, r#"{"t":"Tags","v":["b","a"]}"#, "Assert"),
        raw_line(1, r#"{"t":"Tags","v":["a","b","a"]}"#, "Assert"),
        raw_line(2, r#"{"t":"Tags","v":["b","a"]}"#, "Assert"),
        raw_line(2, r#"{"t":"Tags","v":["a","a","b"]}"#, "Retract"),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let index = build(&path);
    assert_eq!(live_values(&index, "Tags", 1), [known(tags(&["a", "b"]))]);
    assert_eq!(live_values(&index, "Tags", 2), []);
}

/// A live value is stored as the line that made it live wrote it, so the
/// index reads what the reader reads whatever the value type's
/// serialization does: a field set by another writer but skipped when
/// serializing, a float that does not read back exactly. Nothing fails,
/// before or after a save and load.
#[test]
fn values_whose_serialization_does_not_round_trip_index_as_the_reader_reads_them() {
    let lines = vec![
        note_line(1, 2, "Assert"),
        note_line(1, 1, "Assert"),
        note_line(1, 2, "Retract"),
        raw_line(2, PITCH, "Assert"),
        note_line(2, 1, "Assert"),
        raw_line(3, PITCH, "Assert"),
        raw_line(3, PITCH, "Retract"),
    ];
    let (dir, path, _) = stream_of(&lines);
    let mut index = AttributeIndex::<Id, Lossy, String>::build(&path).unwrap();
    let accepted = read_as::<Lossy>(&std::fs::read(&path).unwrap());
    assert_eq!(accepted.len(), lines.len());
    for (_, fact) in &accepted {
        let Attr::Known(value) = fact.value() else {
            panic!("{fact:?}")
        };
        let back: Lossy = serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap();
        assert_ne!(&back, value, "the test values must not round trip");
    }
    assert_eq!(observed(&index), fold_observed(&fold(&accepted)));

    let sidecar = dir.path().join("facts.stream.aevt");
    index.save(&sidecar).unwrap();
    let mut loaded = AttributeIndex::<Id, Lossy, String>::load(&sidecar).unwrap();
    assert_eq!(loaded, index);
    assert_eq!(observed(&loaded), fold_observed(&fold(&accepted)));

    append(&path, note_line(3, 3, "Assert").as_bytes());
    assert!(index.update(&path).unwrap().changed());
    assert!(loaded.update(&path).unwrap().changed());
    assert_eq!(loaded, index);
    let accepted = read_as::<Lossy>(&std::fs::read(&path).unwrap());
    assert_eq!(observed(&loaded), fold_observed(&fold(&accepted)));
}

/// A line the reader accepts is never skipped silently: a value the value
/// type knows but that has no serialized tag (a bug in the value type)
/// cannot be placed under a tag, so it fails the build and the update,
/// which leaves the index as it was.
#[test]
fn a_value_with_no_tag_is_an_error() {
    let (_dir, path, _) = stream_of(&[raw_line(1, r#"{"t":"Isrc","v":"US1"}"#, "Assert")]);
    let mut index = AttributeIndex::<Id, Mixed, String>::build(&path).unwrap();
    let before = index.clone();
    let at = file_len(&path);
    append(&path, raw_line(1, r#""x""#, "Retract").as_bytes());
    let updated = index.update(&path);
    assert!(
        matches!(
            &updated,
            Err(IndexError::UnindexableLine { at: a, reason: InvalidValueReason::NotAnAttribute })
                if *a == at
        ),
        "{updated:?}"
    );
    assert_eq!(index, before);
    assert_eq!(
        updated.unwrap_err().to_string(),
        format!(
            "Line at byte {} cannot be indexed: not an attribute: an object with a string `t` that decodes as one",
            at.offset()
        )
    );
    let built = AttributeIndex::<Id, Mixed, String>::build(&path);
    assert!(
        matches!(&built, Err(IndexError::UnindexableLine { at: a, .. }) if *a == at),
        "{built:?}"
    );
}

#[test]
fn sidecar_path_appends_aevt_to_the_file_name() {
    assert_eq!(
        Index::sidecar_path("/data/facts.stream"),
        PathBuf::from("/data/facts.stream.aevt")
    );
}

#[test]
fn a_missing_stream_is_an_empty_index() {
    let dir = tempfile::tempdir().unwrap();
    let index = build(&dir.path().join("missing"));
    assert_eq!(index.end(), StreamPosition::START);
    assert_eq!(index.indexed(), 0);
    assert_eq!(index.tags().len(), 0);
}

#[test]
fn update_adds_appended_lines_like_a_build() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let mut index = build(&path);
    append(&path, line(&retract(1, isrc("US1"))).as_bytes());
    append(&path, b"junk\n");
    let update = index.update(&path).unwrap();
    assert_eq!(update, extended(1, 1, true));
    assert_eq!(index, build(&path));
}

#[test]
fn debug_output_names_the_index_and_its_entries() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let debug = format!("{:?}", build(&path));
    assert!(debug.starts_with("AttributeIndex {"), "{debug}");
    assert!(debug.contains("Isrc"), "{debug}");
}

// ----------------------------------------------------------------------
// The sidecar
// ----------------------------------------------------------------------

fn mixed_stream() -> (tempfile::TempDir, PathBuf, Vec<StreamPosition>) {
    stream_of(&[
        line(&f_at(2, isrc("US1"), 1, Operation::Assert)),
        line(&f_at(2, isrc("GB2"), 0, Operation::Assert)),
        "junk\n".to_owned(),
        line(&retract(1, Val::Score(7))),
        raw_line(4, r#"{"t":"Mood","v":1}"#, "Assert"),
    ])
}

#[test]
fn sidecar_is_the_documented_json_object() {
    let (_dir, path, p) = mixed_stream();
    let index = build(&path);
    let json: serde_json::Value = serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let end = bytes.len() as u64;
    let o = |i: usize| p[i].offset();

    assert_eq!(
        json,
        serde_json::json!({
            "format": "stainless-facts/attribute-index",
            "version": 1,
            "entity_type": std::any::type_name::<Id>(),
            "value_type": std::any::type_name::<Val>(),
            "source_type": std::any::type_name::<String>(),
            "schema_version": 0,
            "decode_version": 2,
            "probe": probe(),
            "end": end,
            "anchor": {"len": end, "fnv1a64": fnv1a64(&bytes)},
            "indexed": 4,
            "skipped": [o(2)],
            "entries": {
                "attributes": [
                    ["Isrc", [[2, 2, [
                        [{"t": "Isrc", "v": "GB2"}, true, ts(0), 1],
                        [{"t": "Isrc", "v": "US1"}, true, ts(1), 0],
                    ], [0, o(1)]]]],
                    ["Score", [[1, 0, [], [o(3)]]]],
                    ["Mood", [[4, 1, [[{"t": "Mood", "v": 1}, false, ts(0), 0]], [o(4)]]]],
                ],
                "unknown": [o(4)],
                "retagged": [],
            },
        })
    );
}

#[test]
fn save_and_load_round_trip_with_identical_bytes() {
    let (dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let index = build(&path);
    index.save(&sidecar).unwrap();

    let loaded = Index::load(&sidecar).unwrap();
    assert_eq!(loaded, index);
    let resaved = dir.path().join("resaved.aevt");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        std::fs::read(&sidecar).unwrap()
    );
}

/// A stream for the golden sidecar test: a backdated assert, an alias, a
/// redundant re-assert, CRLF, junk, a blank line, a retract of an absent
/// value, an object value with keys out of order and escapes, a wide
/// integer, an unknown attribute, a set listed out of order with a repeat,
/// and a torn tail.
const GOLDEN_STREAM: &str = concat!(
    r#"[2,{"t":"Isrc","v":"US1"},"2024-01-15T10:00:01Z","alice","Assert"]"#,
    "\n",
    r#"[2,{"t":"ISRC","v":"GB2"},"2024-01-15T10:00:00Z","alice","Assert"]"#,
    "\r\n",
    "junk\n",
    "\n",
    r#"[2,{"t":"Isrc","v":"US1"},"2024-01-15T10:00:02Z","alice","Assert"]"#,
    "\n",
    r#"[1,{"t":"Score","v":7},"2024-01-15T10:00:00Z","alice","Retract"]"#,
    "\n",
    r#"[3,{"t":"Meta","v":{"b":"é\"","a":1}},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[4,{"t":"Big","v":340282366920938463463374607431768211455},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[5,{"t":"Rating","v":5},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[8,{"t":"Tags","v":["b","a","b"]},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[7,{"t":"Isrc","v":"#,
);

/// The end of the complete lines of [`GOLDEN_STREAM`].
const GOLDEN_END: usize = 585;

/// The exact sidecar bytes for [`GOLDEN_STREAM`].
fn golden_sidecar() -> String {
    format!(
        concat!(
            r#"{{"format":"stainless-facts/attribute-index","version":1,"#,
            r#""entity_type":"{}","value_type":"{}","source_type":"{}","schema_version":0,"#,
            r#""decode_version":2,"probe":"{{\"a\":{{\"x\":true,\"y\":null}},"#,
            r#"\"b\":[1.0,-0.0,100.0,1.5e-7,0.30000000000000004,1.2345678901234568e29,1e21,\"é/\"]}}","#,
            r#""end":585,"anchor":{{"len":585,"fnv1a64":{}}},"#,
            r#""indexed":8,"skipped":[135],"#,
            r#""entries":{{"attributes":["#,
            r#"["Isrc",[[2,3,[[{{"t":"ISRC","v":"GB2"}},true,"2024-01-15T10:00:00Z",1],"#,
            r#"[{{"t":"Isrc","v":"US1"}},true,"2024-01-15T10:00:01Z",0]],[0,67,141]]]],"#,
            r#"["Score",[[1,0,[],[208]]]],"#,
            r#"["Meta",[[3,1,[[{{"t":"Meta","v":{{"b":"é\"","a":1}}}},true,"2024-01-15T10:00:00Z",0]],[273]]]],"#,
            r#"["Big",[[4,1,[[{{"t":"Big","v":340282366920938463463374607431768211455}},true,"2024-01-15T10:00:00Z",0]],[351]]]],"#,
            r#"["Rating",[[5,1,[[{{"t":"Rating","v":5}},false,"2024-01-15T10:00:00Z",0]],[449]]]],"#,
            r#"["Tags",[[8,1,[[{{"t":"Tags","v":["b","a","b"]}},true,"2024-01-15T10:00:00Z",0]],[512]]]]],"#,
            r#""unknown":[449],"retagged":[67]}}}}"#,
        ),
        std::any::type_name::<Id>(),
        std::any::type_name::<Val>(),
        std::any::type_name::<String>(),
        fnv1a64(&GOLDEN_STREAM.as_bytes()[..GOLDEN_END]),
    )
}

#[test]
fn sidecar_bytes_are_pinned_by_a_golden_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    std::fs::write(&path, GOLDEN_STREAM).unwrap();
    let index = build(&path);
    let sidecar = Index::sidecar_path(&path);
    index.save(&sidecar).unwrap();

    assert_eq!(index.end(), pos(GOLDEN_END));
    let written = String::from_utf8(std::fs::read(&sidecar).unwrap()).unwrap();
    assert_eq!(written, golden_sidecar());
}

#[test]
fn load_then_save_reproduces_the_golden_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    let sidecar = Index::sidecar_path(&path);
    std::fs::write(&sidecar, golden_sidecar()).unwrap();

    let loaded = Index::load(&sidecar).unwrap();
    let resaved = dir.path().join("resaved.aevt");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        golden_sidecar().into_bytes()
    );
}

fn load_edited(edit: impl FnOnce(&mut serde_json::Value)) -> Result<Index, IndexError> {
    let (_dir, path, _) = mixed_stream();
    let index = build(&path);
    let mut json: serde_json::Value =
        serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
    edit(&mut json);
    let sidecar = Index::sidecar_path(&path);
    std::fs::write(&sidecar, json.to_string()).unwrap();
    Index::load(&sidecar)
}

fn assert_header_mismatch<T: std::fmt::Debug>(
    loaded: Result<T, IndexError>,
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
        "entity_type",
        "value_type",
        "source_type",
        "schema_version",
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
    let missing = Index::load("/definitely/not/here.aevt");
    assert!(
        matches!(&missing, Err(IndexError::Io(e)) if e.kind() == io::ErrorKind::NotFound),
        "{missing:?}"
    );
}

#[test]
fn sidecars_of_other_kinds_are_not_loaded() {
    let (_dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    ValueIndex::<Id, Val, String>::build(&path, ["Isrc"])
        .unwrap()
        .save(&sidecar)
        .unwrap();
    let loaded = Index::load(&sidecar);
    assert!(matches!(loaded, Err(IndexError::NotAnIndex)), "{loaded:?}");
}

fn assert_inconsistent(check: &str, edit: impl FnOnce(&mut serde_json::Value)) {
    let loaded = load_edited(edit);
    assert!(
        matches!(loaded, Err(IndexError::Inconsistent(c)) if c == check),
        "expected {check:?}: {loaded:?}"
    );
}

#[test]
fn load_rejects_inconsistent_entries() {
    // attributes: Isrc [entity 2: GB2 (seq 1), US1 (seq 0)], Score [1],
    // Mood [4: unknown].
    let attrs = |j: &mut serde_json::Value| j["entries"]["attributes"].clone();
    assert_inconsistent("tag listed twice", |j| {
        let first = attrs(j)[0].clone();
        j["entries"]["attributes"]
            .as_array_mut()
            .unwrap()
            .push(first);
    });
    let duplicate = load_edited(|j| {
        let first = attrs(j)[1][1][0].clone();
        j["entries"]["attributes"][1][1]
            .as_array_mut()
            .unwrap()
            .push(first);
    });
    assert!(
        matches!(duplicate, Err(IndexError::DuplicateEntity)),
        "{duplicate:?}"
    );
    assert_inconsistent("unknown value is not an attribute", |j| {
        j["entries"]["attributes"][2][1][0][2][0][0] = serde_json::json!(["Mood", 1]);
    });
    assert_inconsistent("value is not under its tag", |j| {
        j["entries"]["attributes"][2][1][0][2][0][0] = serde_json::json!({"t": "Rating", "v": 1});
    });
    assert_inconsistent("live values share a seq", |j| {
        j["entries"]["attributes"][0][1][0][2][1][3] = 1.into();
    });
    assert_inconsistent("live values not sorted by their first assert", |j| {
        j["entries"]["attributes"][0][1][0][2]
            .as_array_mut()
            .unwrap()
            .reverse();
    });
    assert_inconsistent("live value stamped at or past the next seq", |j| {
        j["entries"]["attributes"][0][1][0][1] = 1.into();
    });
    assert_inconsistent("live value listed twice", |j| {
        j["entries"]["attributes"][0][1][0][2][1][0] = serde_json::json!({"t": "Isrc", "v": "GB2"});
    });
    assert_inconsistent("empty entity list", |j| {
        j["entries"]["attributes"][1][1] = serde_json::json!([]);
        j["indexed"] = 3.into();
    });
    assert_inconsistent("empty positions list", |j| {
        j["entries"]["attributes"][1][1][0][3] = serde_json::json!([]);
        j["indexed"] = 3.into();
    });
    assert_inconsistent("more asserts than positions", |j| {
        let first = attrs(j)[0][1][0][3][0].clone();
        j["entries"]["attributes"][0][1][0][3] = serde_json::json!([first]);
        j["indexed"] = 3.into();
    });
    assert_inconsistent("positions not strictly ascending", |j| {
        j["entries"]["attributes"][0][1][0][3]
            .as_array_mut()
            .unwrap()
            .reverse();
    });
    assert_inconsistent("position at or past end", |j| {
        let end = j["end"].clone();
        j["entries"]["attributes"][1][1][0][3] = serde_json::json!([end]);
    });
    assert_inconsistent("position under two entries", |j| {
        j["entries"]["attributes"][1][1][0][3] = serde_json::json!([0]);
    });
    assert_inconsistent("unknown live value without an unknown position", |j| {
        j["entries"]["unknown"] = serde_json::json!([]);
    });
    assert_inconsistent("unknown position is not indexed", |j| {
        let unknown = j["entries"]["unknown"][0].as_u64().unwrap();
        j["entries"]["unknown"] = serde_json::json!([unknown, unknown + 1]);
    });
    assert_inconsistent("unknown positions not strictly ascending", |j| {
        let unknown = j["entries"]["unknown"][0].clone();
        j["entries"]["unknown"] = serde_json::json!([unknown, unknown]);
    });
    assert_inconsistent("indexed does not match the number of positions", |j| {
        j["indexed"] = 9.into();
    });
}

/// A stored live value the value type no longer reads as it was read when
/// indexed: the load fails with [`Staleness::SchemaChanged`] at the first
/// line of its entity, and `open_or_build` rebuilds.
#[test]
fn load_reports_a_stored_value_read_differently_as_a_schema_change() {
    let (_dir, _path, p) = mixed_stream();
    let changed = |edit: fn(&mut serde_json::Value), at: StreamPosition| {
        let loaded = load_edited(edit);
        assert!(
            matches!(loaded, Err(IndexError::Stale(Staleness::SchemaChanged { at: a })) if a == at),
            "{loaded:?}"
        );
    };
    // A known value that no longer decodes, or not under its tag.
    changed(
        |j| j["entries"]["attributes"][0][1][0][2][0][0] = serde_json::json!({"t": "Isrc", "v": 1}),
        p[0],
    );
    changed(
        |j| {
            j["entries"]["attributes"][0][1][0][2][0][0] =
                serde_json::json!({"t": "Label", "v": "x"})
        },
        p[0],
    );
    // An unknown value that now decodes.
    changed(
        |j| j["entries"]["attributes"][2][1][0][2][0][1] = true.into(),
        p[4],
    );
    changed(
        |j| j["entries"]["attributes"][0][1][0][2][0][1] = false.into(),
        p[0],
    );
    // Two live values written differently that now decode to one.
    changed(
        |j| {
            j["entries"]["attributes"][0][1][0][2][1][0] =
                serde_json::json!({"t": "ISRC", "v": "GB2"})
        },
        p[0],
    );
}

#[test]
fn open_or_build_builds_saves_and_then_updates() {
    let (_dir, path, _) = mixed_stream();
    let (index, opened) = Index::open_or_build(&path).unwrap();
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
    let (again, opened) = Index::open_or_build(&path).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::NotNeeded } if update == extended(0, 0, false)),
        "{opened:?}"
    );
    assert_eq!(again, index);

    append(&path, line(&assert(9, Val::Flag)).as_bytes());
    let (index, opened) = Index::open_or_build(&path).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::Written } if update == extended(1, 0, true)),
        "{opened:?}"
    );
    assert_eq!(index, build(&path));
}

fn assert_rebuilt_for(opened: &Opened, field: &str) {
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::HeaderMismatch { field: f, .. }),
                save: Saved::Written
            } if *f == field
        ),
        "{opened:?}"
    );
}

#[test]
fn open_or_build_rebuilds_for_another_value_type_or_schema_version() {
    let (_dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let built = build(&path);

    built.save(&sidecar).unwrap();
    let (_, opened) = AttributeIndex::<Id, ValNext, String>::open_or_build(&path).unwrap();
    assert_rebuilt_for(&opened, "value_type");

    let mut json: serde_json::Value =
        serde_json::from_slice(&built.sidecar_bytes().unwrap()).unwrap();
    json["value_type"] = std::any::type_name::<ValV1>().into();
    std::fs::write(&sidecar, json.to_string()).unwrap();
    let (index, opened) = AttributeIndex::<Id, ValV1, String>::open_or_build(&path).unwrap();
    assert_rebuilt_for(&opened, "schema_version");
    assert_eq!(
        index,
        AttributeIndex::<Id, ValV1, String>::build(&path).unwrap()
    );
}

// ----------------------------------------------------------------------
// Type evolution
// ----------------------------------------------------------------------

fn relabel(stream: &Path, bytes: Vec<u8>, field: &str, from: &str, to: &str) {
    let text = String::from_utf8(bytes).unwrap();
    let relabelled = text.replace(
        &format!(r#""{field}":"{from}""#),
        &format!(r#""{field}":"{to}""#),
    );
    assert_ne!(relabelled, text);
    std::fs::write(Index::sidecar_path(stream), relabelled).unwrap();
}

#[test]
fn a_wider_entity_type_rebuilds_with_schema_changed() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        format!(
            "[\"e\",{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{}\",\"bob\",\"Assert\"]\n",
            ts(0)
        ),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "entity_type",
        std::any::type_name::<Id>(),
        std::any::type_name::<Wide>(),
    );
    let mut wide = AttributeIndex::<Wide, Val, String>::load(Index::sidecar_path(&path)).unwrap();
    assert_eq!(
        wide.update(&path).unwrap(),
        Update::Rebuilt {
            reason: Staleness::SchemaChanged { at: p[1] },
            indexed: 2,
            skipped: 0
        }
    );
    assert_eq!(
        wide,
        AttributeIndex::<Wide, Val, String>::build(&path).unwrap()
    );
}

/// The lines of the catch-all tests: under [`WithOther`], `Live` and
/// `Mood` are both `Other`, so the retract cancels the assert and nothing
/// is live or stored; under [`WithOtherNext`], `Live` is live.
fn catch_all_retracted() -> Vec<String> {
    vec![
        raw_line(1, r#"{"t":"Isrc","v":"US1"}"#, "Assert"),
        raw_line(2, r#"{"t":"Live"}"#, "Assert"),
        raw_line(2, r#"{"t":"Mood","v":null}"#, "Retract"),
    ]
}

/// A catch-all variant reads a tag `V` does not know as known, so the line
/// is not unknown; it is recorded as retagged, and a variant added for it
/// rebuilds the index on the next update.
#[test]
fn a_variant_added_beside_a_catch_all_rebuilds_with_schema_changed() {
    let (_dir, path, p) = stream_of(&catch_all_retracted());
    let index = AttributeIndex::<Id, WithOther, String>::build(&path).unwrap();
    assert!(index.0.entries.unknown.is_empty());
    assert_eq!(index.0.entries.retagged, [p[1], p[2]]);
    assert_eq!(index.live_values("Other", &2).len(), 0);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<WithOther>(),
        std::any::type_name::<WithOtherNext>(),
    );
    let mut next =
        AttributeIndex::<Id, WithOtherNext, String>::load(Index::sidecar_path(&path)).unwrap();
    assert_eq!(
        next.update(&path).unwrap(),
        Update::Rebuilt {
            reason: Staleness::SchemaChanged { at: p[1] },
            indexed: 3,
            skipped: 0
        }
    );
    assert_eq!(
        next,
        AttributeIndex::<Id, WithOtherNext, String>::build(&path).unwrap()
    );
    assert_eq!(next.live_values("Live", &2).len(), 1);
    assert_eq!(next.0.entries.retagged, [p[2]]);

    // Still a catch-all line to the new type: checked once, no rebuild.
    let lines = catch_all_retracted();
    let (_dir, path, _) = stream_of(&[lines[0].clone(), lines[2].clone()]);
    let index = AttributeIndex::<Id, WithOther, String>::build(&path).unwrap();
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<WithOther>(),
        std::any::type_name::<WithOtherNext>(),
    );
    let mut next =
        AttributeIndex::<Id, WithOtherNext, String>::load(Index::sidecar_path(&path)).unwrap();
    assert_eq!(next.update(&path).unwrap(), extended(0, 0, false));
}

#[test]
fn an_added_variant_rebuilds_with_schema_changed() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        raw_line(2, r#"{"t":"Rating","v":5}"#, "Assert"),
        raw_line(3, r#"{"t":"Mood","v":{"level":1}}"#, "Assert"),
        raw_line(3, r#"{"t":"Mood","v":{"level":1}}"#, "Retract"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<Val>(),
        std::any::type_name::<ValNext>(),
    );
    // No live `Mood` is stored: the update finds the lines.
    let mut next = AttributeIndex::<Id, ValNext, String>::load(Index::sidecar_path(&path)).unwrap();
    assert_eq!(
        next.update(&path).unwrap(),
        Update::Rebuilt {
            reason: Staleness::SchemaChanged { at: p[2] },
            indexed: 4,
            skipped: 0
        }
    );
    assert_eq!(
        next,
        AttributeIndex::<Id, ValNext, String>::build(&path).unwrap()
    );

    // A live `Mood` is stored: the load finds it.
    let (_dir, path, p) = stream_of(&lines[..3]);
    let index = build(&path);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<Val>(),
        std::any::type_name::<ValNext>(),
    );
    let loaded = AttributeIndex::<Id, ValNext, String>::load(Index::sidecar_path(&path));
    assert!(
        matches!(loaded, Err(IndexError::Stale(Staleness::SchemaChanged { at })) if at == p[2]),
        "{loaded:?}"
    );
    let (fresh, _) = AttributeIndex::<Id, ValNext, String>::open_or_build(&path).unwrap();
    assert!(fresh
        .live_values("Mood", &3)
        .all(|v| matches!(v, Attr::Known(_))));
    assert_eq!(fresh.live_values("Mood", &3).len(), 1);

    // Still unknown: verified once, no rebuild.
    let (_dir, path, _) = stream_of(&lines[..2]);
    let index = build(&path);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<Val>(),
        std::any::type_name::<ValNext>(),
    );
    let mut next = AttributeIndex::<Id, ValNext, String>::load(Index::sidecar_path(&path)).unwrap();
    assert_eq!(next.update(&path).unwrap(), extended(0, 0, false));
}

/// A field added with a default: the stored live values, written without
/// it, load as the new type reads them, so a line written with the field
/// retracts a value asserted without it, as it does for a reader.
#[test]
fn a_field_added_with_a_default_needs_no_rebuild() {
    let (_dir, path, _) = stream_of(&[raw_line(1, r#"{"t":"Meta","v":{"a":1,"b":""}}"#, "Assert")]);
    let index = build(&path);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<Val>(),
        std::any::type_name::<ValC>(),
    );
    let mut next = AttributeIndex::<Id, ValC, String>::load(Index::sidecar_path(&path)).unwrap();
    assert_eq!(
        live_values(&next, "Meta", 1),
        [Attr::Known(ValC::Meta {
            a: 1,
            b: String::new(),
            c: 0
        })]
    );
    append(
        &path,
        raw_line(1, r#"{"t":"Meta","v":{"a":1,"b":"","c":0}}"#, "Retract").as_bytes(),
    );
    assert_eq!(next.update(&path).unwrap(), extended(1, 0, true));
    assert!(!next.has("Meta", &1));
    assert_eq!(
        next,
        AttributeIndex::<Id, ValC, String>::build(&path).unwrap()
    );
}

/// A variant removed: its stored live values no longer decode, so the load
/// fails with [`Staleness::SchemaChanged`] and `open_or_build` rebuilds.
#[test]
fn a_removed_variant_rebuilds_with_schema_changed() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        line(&assert(2, Val::Score(7))),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<Val>(),
        std::any::type_name::<ValLess>(),
    );
    let sidecar = Index::sidecar_path(&path);
    let loaded = AttributeIndex::<Id, ValLess, String>::load(&sidecar);
    assert!(
        matches!(loaded, Err(IndexError::Stale(Staleness::SchemaChanged { at })) if at == p[1]),
        "{loaded:?}"
    );
    let (less, opened) = AttributeIndex::<Id, ValLess, String>::open_or_build(&path).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::Stale(Staleness::SchemaChanged { at })),
                save: Saved::Written
            } if at == p[1]
        ),
        "{opened:?}"
    );
    assert!(matches!(
        live_values(&less, "Score", 2)[..],
        [Attr::Unknown(_)]
    ));
    assert_eq!(less.0.entries.unknown, [p[1]]);
}

// ----------------------------------------------------------------------
// Laws
// ----------------------------------------------------------------------

/// The reader's fold: for each (serialized tag, entity), in first
/// appearance order, a `LiveSet` of what it accepts, and the positions.
type FoldRow<V> = (Id, LiveSet<Attr<V>, String>, Vec<StreamPosition>);

struct Fold<V> {
    tags: Vec<(String, Vec<FoldRow<V>>)>,
    unknown: Vec<StreamPosition>,
}

fn fold<V: Value>(accepted: &[(StreamPosition, OpenFact<Id, V, String>)]) -> Fold<V> {
    let mut fold = Fold {
        tags: Vec::new(),
        unknown: Vec::new(),
    };
    for (at, fact) in accepted {
        let tag = tag_of(fact.value());
        if matches!(fact.value(), Attr::Unknown(_)) {
            fold.unknown.push(*at);
        }
        let t = match fold.tags.iter().position(|(t, _)| *t == tag) {
            Some(t) => t,
            None => {
                fold.tags.push((tag, Vec::new()));
                fold.tags.len() - 1
            }
        };
        let rows = &mut fold.tags[t].1;
        let r = match rows.iter().position(|(e, ..)| e == fact.entity()) {
            Some(r) => r,
            None => {
                rows.push((*fact.entity(), LiveSet::new(), Vec::new()));
                rows.len() - 1
            }
        };
        rows[r].1.apply(fact);
        rows[r].2.push(*at);
    }
    fold
}

/// The fold as the index lists it: each live value in `LiveSet::iter`
/// order.
fn fold_observed<V: Value>(fold: &Fold<V>) -> Observed<V> {
    fold.tags
        .iter()
        .map(|(tag, rows)| {
            let rows = rows
                .iter()
                .map(|(e, set, positions)| {
                    let values = set.iter().map(|live| live.value.clone()).collect();
                    (*e, values, positions.clone())
                })
                .collect();
            (tag.clone(), rows)
        })
        .collect()
}

/// `s` with every `c` written as `0` (see the value index tests).
fn without_c((lines, torn): Stream) -> Stream {
    let lines = lines
        .into_iter()
        .map(|(item, crlf)| match item {
            Item::MetaC(e, a, _, op) => (Item::MetaC(e, a, 0, op), crlf),
            item => (item, crlf),
        })
        .collect();
    (lines, torn)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Against the real reader, exactly: every tag, entity, position and
    /// live value, in `LiveSet::iter` order, equals a fold of the lines an
    /// `OpenFact` reader accepts into a `LiveSet` per (entity, serialized
    /// tag); the index skips exactly the lines it rejects.
    #[test]
    fn live_values_agree_with_a_live_set_fold_of_an_open_fact_reader(s in stream(40)) {
        let rendered = render(&s);
        let (_dir, path) = temp_stream(&rendered.bytes);
        let fold = fold(&rendered.accepted);

        let index = build(&path);

        prop_assert_eq!(observed(&index), fold_observed(&fold));
        prop_assert_eq!(&index.0.entries.unknown, &fold.unknown);
        prop_assert_eq!(index.skipped(), rendered.rejected.as_slice());
        prop_assert_eq!(index.indexed(), rendered.accepted.len() as u64);
        prop_assert_eq!(index.end(), rendered.end);
        for (tag, rows) in &fold.tags {
            for (e, set, _) in rows {
                prop_assert_eq!(index.has(tag, e), !set.is_empty());
            }
        }
        for e in IDS {
            let want: Vec<&str> = fold
                .tags
                .iter()
                .filter(|(_, rows)| rows.iter().any(|(r, set, _)| *r == e && !set.is_empty()))
                .map(|(t, _)| t.as_str())
                .collect();
            prop_assert_eq!(index.attributes_of(&e).collect::<Vec<_>>(), want);
        }
    }

    /// load(save(x)) == x with stable bytes, and the loaded index extends
    /// like the saved one, without a rebuild, in the reader's order.
    #[test]
    fn a_loaded_index_extends_like_the_saved_one(s in stream(20), more in stream(20)) {
        let rendered = render(&(s.0, None));
        let more = render(&more);
        let (dir, path) = temp_stream(&rendered.bytes);
        let sidecar = Index::sidecar_path(&path);
        build(&path).save(&sidecar).unwrap();

        let mut loaded = Index::load(&sidecar).unwrap();
        prop_assert_eq!(&loaded, &build(&path));
        let resaved = dir.path().join("resaved.aevt");
        loaded.save(&resaved).unwrap();
        prop_assert_eq!(std::fs::read(&resaved).unwrap(), std::fs::read(&sidecar).unwrap());

        append(&path, &more.bytes);
        let update = loaded.update(&path).unwrap();
        prop_assert!(matches!(update, Update::Extended { .. }), "{:?}", update);
        let full = build(&path);
        prop_assert_eq!(observed(&loaded), observed(&full));
        prop_assert_eq!(&loaded, &full);
    }

    /// A field added with a default ([`ValC`]) over a sidecar written with
    /// [`Val`]: the loaded index extends without a rebuild and agrees
    /// exactly with a `ValC` reader's fold of the whole stream.
    #[test]
    fn a_field_added_with_a_default_agrees_with_the_new_reader(
        s in stream(20),
        more in stream(20),
    ) {
        let rendered = render(&(without_c(s).0, None));
        let more = render(&more);
        let (_dir, path) = temp_stream(&rendered.bytes);
        let sidecar = Index::sidecar_path(&path);
        let text = String::from_utf8(build(&path).sidecar_bytes().unwrap()).unwrap();
        std::fs::write(
            &sidecar,
            text.replace(std::any::type_name::<Val>(), std::any::type_name::<ValC>()),
        )
        .unwrap();

        let mut index = AttributeIndex::<Id, ValC, String>::load(&sidecar).unwrap();
        append(&path, &more.bytes);
        let update = index.update(&path).unwrap();
        prop_assert!(matches!(update, Update::Extended { .. }), "{:?}", update);
        let bytes = std::fs::read(&path).unwrap();
        let fold = fold(&read_as::<ValC>(&bytes));
        prop_assert_eq!(observed(&index), fold_observed(&fold));
        prop_assert_eq!(&index, &AttributeIndex::<Id, ValC, String>::build(&path).unwrap());
    }

    /// Two chained splits equal one build, and never rebuild.
    #[test]
    fn chained_updates_at_two_splits_equal_build(
        s in stream(16),
        a in any::<prop::sample::Index>(),
        b in any::<prop::sample::Index>(),
    ) {
        let bytes = render(&s).bytes;
        let (k1, k2) = {
            let (x, y) = (a.index(bytes.len() + 1), b.index(bytes.len() + 1));
            (x.min(y), x.max(y))
        };
        let (_dir, path) = temp_stream(&bytes);
        let full = build(&path);

        std::fs::write(&path, &bytes[..k1]).unwrap();
        let mut index = build(&path);
        append(&path, &bytes[k1..k2]);
        let first = index.update(&path).unwrap();
        prop_assert!(matches!(first, Update::Extended { .. }), "{:?}", first);
        append(&path, &bytes[k2..]);
        let second = index.update(&path).unwrap();
        prop_assert!(matches!(second, Update::Extended { .. }), "{:?}", second);

        prop_assert_eq!(&index, &full);
        prop_assert_eq!(index.sidecar_bytes().unwrap(), full.sidecar_bytes().unwrap());
    }

    /// A torn sidecar is rebuilt and replaced.
    #[test]
    fn a_torn_sidecar_is_rebuilt(s in stream(12), cut in any::<prop::sample::Index>()) {
        let bytes = render(&s).bytes;
        let (_dir, path) = temp_stream(&bytes);
        let built = build(&path);
        let sidecar_bytes = built.sidecar_bytes().unwrap();
        let k = cut.index(sidecar_bytes.len());
        let sidecar = Index::sidecar_path(&path);
        std::fs::write(&sidecar, &sidecar_bytes[..k]).unwrap();

        let (index, opened) = Index::open_or_build(&path).unwrap();
        prop_assert!(
            matches!(opened, Opened::Built { reason: Unusable::Unreadable(_), save: Saved::Written }),
            "k = {}: {:?}", k, opened
        );
        prop_assert_eq!(&index, &built);
        prop_assert_eq!(std::fs::read(&sidecar).unwrap(), sidecar_bytes);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// build(prefix) + update == build(whole) at every byte split.
    #[test]
    fn update_at_every_byte_split_equals_build(s in stream(8)) {
        let bytes = render(&s).bytes;
        let (_dir, path) = temp_stream(&bytes);
        let full = build(&path);
        let full_bytes = full.sidecar_bytes().unwrap();

        for k in 0..=bytes.len() {
            std::fs::write(&path, &bytes[..k]).unwrap();
            let mut index = build(&path);
            append(&path, &bytes[k..]);
            let update = index.update(&path).unwrap();
            prop_assert!(matches!(update, Update::Extended { .. }), "k = {}: {:?}", k, update);
            prop_assert_eq!(&index, &full, "k = {}", k);
            prop_assert_eq!(index.sidecar_bytes().unwrap(), full_bytes.clone(), "k = {}", k);
        }
    }
}
