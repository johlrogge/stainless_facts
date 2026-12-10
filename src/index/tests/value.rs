//! The value index (AVET, ADR-006): unit tests and laws.

use super::attr_lines::{
    assert, isrc, line, note_line, raw_line, read_as, render, retract, stream, stream_of, tag_of,
    tags, temp_stream, ts, Id, Item, Lossy, Mixed, Plain, Rendered, Stream, Val, ValC, ValLess,
    ValNext, ValV1, WithOther, WithOtherNext, IDS, PITCH,
};
use super::{append, extended, file_len, pos, Wide, BIG};
use crate::index::attr_line::probe;
use crate::index::sidecar::fnv1a64;
use crate::index::{
    Holder, IndexError, InvalidValueReason, Opened, Saved, Staleness, Unusable, Update, ValueIndex,
};
use crate::{Attr, LiveSet, SchemaVersion, StreamPosition};
use proptest::prelude::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::hash::Hash;
use std::io;
use std::path::{Path, PathBuf};

/// `Isrc`, `Score`, `Meta`, `Flag`, `Big` and `Tags` are opted in, `Label`
/// is not. `Mood` is opted in but unknown to `Val`; `Rating` is neither.
const TAGS: [&str; 7] = ["Score", "Isrc", "Meta", "Flag", "Big", "Mood", "Tags"];
const SORTED_TAGS: [&str; 7] = ["Big", "Flag", "Isrc", "Meta", "Mood", "Score", "Tags"];

type Index = ValueIndex<Id, Val, String>;
type Row = (Id, bool, Vec<StreamPosition>);

fn build(path: &Path) -> Index {
    Index::build(path, TAGS).unwrap()
}

fn row(h: Holder<'_, Id>) -> Row {
    (*h.entity, h.live, h.positions.to_vec())
}

fn history<T: Serialize + ?Sized>(index: &Index, tag: &str, payload: &T) -> Vec<Row> {
    index.history(tag, payload).unwrap().map(row).collect()
}

fn live<T: Serialize + ?Sized>(index: &Index, tag: &str, payload: &T) -> Vec<Row> {
    index.holders(tag, payload).unwrap().map(row).collect()
}

/// A JSON payload given as text.
fn json(text: &str) -> Box<RawValue> {
    RawValue::from_string(text.to_owned()).unwrap()
}

/// Every tag with values, sorted by tag, with every value (as the reader
/// decodes it, in first-appearance order) and its holders, through the
/// public API.
type Observed<V> = Vec<(String, Vec<(Attr<V>, Vec<Row>)>)>;

fn observed<V>(index: &ValueIndex<Id, V, String>) -> Observed<V>
where
    V: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion,
{
    index
        .tags()
        .filter_map(|tag| {
            let values: Vec<(Attr<V>, Vec<Row>)> = index
                .values(tag)
                .unwrap()
                .map(|held| (held.value.clone(), held.history().map(row).collect()))
                .collect();
            (!values.is_empty()).then(|| (tag.to_owned(), values))
        })
        .collect()
}

/// The values of `tag`.
fn values(index: &Index, tag: &str) -> Vec<Attr<Val>> {
    index
        .values(tag)
        .unwrap()
        .map(|held| held.value.clone())
        .collect()
}

/// The tags in the order the index keeps them.
fn tag_order(index: &Index) -> Vec<String> {
    index
        .0
        .entries
        .entries
        .iter()
        .map(|e| e.tag.clone())
        .collect()
}

fn known(value: Val) -> Attr<Val> {
    Attr::Known(value)
}

fn unknown(json: &str) -> Attr<Val> {
    Attr::Unknown(serde_json::from_str(json).unwrap())
}

// ----------------------------------------------------------------------
// Building and querying
// ----------------------------------------------------------------------

#[test]
fn build_lists_each_values_holders_with_their_liveness() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        line(&assert(2, isrc("US1"))),
        line(&assert(1, Val::Label("x".into()))),
        line(&assert(3, Val::Score(7))),
        line(&retract(1, isrc("US1"))),
        // Redundant re-assert.
        line(&assert(2, isrc("US1"))),
        // Unknown to `Val`, but opted in.
        raw_line(4, r#"{"t":"Mood","v":"calm"}"#, "Assert"),
        // Absent retract: recorded, never live.
        line(&retract(9, isrc("US1"))),
        line(&assert(1, isrc("GB2"))),
        // Retract, then assert again: live.
        line(&retract(3, Val::Score(7))),
        line(&assert(3, Val::Score(7))),
        // Unknown, not opted in: recorded as unknown only.
        raw_line(4, r#"{"t":"Rating","v":5}"#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);

    let index = build(&path);

    assert_eq!(tag_order(&index), ["Isrc", "Score", "Mood"]);
    assert_eq!(
        history(&index, "Isrc", "US1"),
        vec![
            (1, false, vec![p[0], p[4]]),
            (2, true, vec![p[1], p[5]]),
            (9, false, vec![p[7]]),
        ]
    );
    assert_eq!(
        live(&index, "Isrc", "US1"),
        vec![(2, true, vec![p[1], p[5]])]
    );
    assert_eq!(live(&index, "Isrc", "GB2"), vec![(1, true, vec![p[8]])]);
    assert_eq!(
        live(&index, "Score", &7),
        vec![(3, true, vec![p[3], p[9], p[10]])]
    );
    assert_eq!(live(&index, "Mood", "calm"), vec![(4, true, vec![p[6]])]);
    assert_eq!(
        values(&index, "Isrc"),
        [known(isrc("US1")), known(isrc("GB2"))]
    );
    assert_eq!(
        values(&index, "Mood"),
        [unknown(r#"{"t":"Mood","v":"calm"}"#)]
    );
    assert!(history(&index, "Isrc", "nobody").is_empty());
    assert!(history(&index, "Flag", &()).is_empty());
    assert_eq!(index.0.entries.unknown, [p[6], p[11]]);
    assert_eq!(index.indexed(), 11);
    assert!(index.skipped().is_empty());
    assert_eq!(index.end(), file_len(&path));
}

/// A variant read under several names is one attribute, as it is to a
/// reader: an Assert under an alias and a Retract under the serialized
/// name cancel each other.
#[test]
fn aliases_are_one_value_under_the_serialized_tag() {
    let lines = vec![
        raw_line(1, r#"{"t":"ISRC","v":"US1"}"#, "Assert"),
        raw_line(1, r#"{"t":"Isrc","v":"US1"}"#, "Retract"),
        raw_line(2, r#"{"t":"isrc","v":"US1"}"#, "Assert"),
        raw_line(3, r#"{"t":"Isrc","v":"US1"}"#, "Assert"),
        raw_line(3, r#"{"t":"ISRC","v":"US1"}"#, "Retract"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        history(&index, "Isrc", "US1"),
        vec![
            (1, false, vec![p[0], p[1]]),
            (2, true, vec![p[2]]),
            (3, false, vec![p[3], p[4]]),
        ]
    );
    // Looked up under an alias: the same attribute.
    assert_eq!(live(&index, "ISRC", "US1"), vec![(2, true, vec![p[2]])]);
    assert_eq!(live(&index, "isrc", "US1"), vec![(2, true, vec![p[2]])]);
    assert_eq!(values(&index, "Isrc"), [known(isrc("US1"))]);

    // Opting in an alias matches nothing: tags are serialized names.
    // The lines written under an alias are only recorded, for the
    // re-check after a load.
    let by_alias = Index::build(&path, ["ISRC"]).unwrap();
    assert_eq!(by_alias.values("ISRC").unwrap().len(), 0);
    assert_eq!(by_alias.indexed(), 3);
    assert_eq!(by_alias.0.entries.retagged, [p[0], p[2], p[4]]);
    assert_eq!(index.0.entries.retagged, [p[0], p[2], p[4]]);
    assert!(matches!(
        by_alias.holders("ISRC", "US1").map(Iterator::count),
        Err(IndexError::NotIndexed { tag }) if tag == "Isrc"
    ));
}

#[test]
fn one_value_written_differently_is_one_value_as_for_the_reader() {
    let lines = vec![
        raw_line(1, r#"{"t":"Score","v":7}"#, "Assert"),
        raw_line(1, r#" { "v" : 7 , "t" : "Score" } "#, "Retract"),
        raw_line(1, r#"["Score",7]"#, "Assert"),
        raw_line(2, r#"{"t":"Meta","v":{"a":1,"b":"é"}}"#, "Assert"),
        raw_line(2, r#"{"t":"Meta","v":{ "b" : "é", "a" : 1 }}"#, "Retract"),
        raw_line(4, r#"{"t":"Isrc","v":"US\/1","by":"tool"}"#, "Assert"),
        // A float is not a `u32`: an unknown attribute, another value.
        raw_line(5, r#"{"t":"Score","v":7.0}"#, "Assert"),
        // An unknown attribute's numbers are `serde_json::Value`s.
        raw_line(6, r#"{"t":"Mood","v":1}"#, "Assert"),
        raw_line(6, r#"{"t":"Mood","v":1.0}"#, "Retract"),
        raw_line(6, r#"{"t":"Mood","v":-0.0}"#, "Assert"),
        raw_line(6, r#"{"t":"Mood","v":0.0}"#, "Retract"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        history(&index, "Score", &7),
        vec![(1, true, vec![p[0], p[1], p[2]])]
    );
    let meta = Val::Meta {
        a: 1,
        b: "é".into(),
    };
    assert_eq!(
        index
            .history_of(&meta)
            .unwrap()
            .map(row)
            .collect::<Vec<_>>(),
        vec![(2, false, vec![p[3], p[4]])]
    );
    assert_eq!(live(&index, "Isrc", "US/1"), vec![(4, true, vec![p[5]])]);
    assert_eq!(live(&index, "Score", &7.0), vec![(5, true, vec![p[6]])]);
    assert_eq!(
        values(&index, "Score"),
        [known(Val::Score(7)), unknown(r#"{"t":"Score","v":7.0}"#)]
    );
    assert_eq!(live(&index, "Mood", &1), vec![(6, true, vec![p[7]])]);
    assert_eq!(history(&index, "Mood", &1.0), vec![(6, false, vec![p[8]])]);
    assert_eq!(
        history(&index, "Mood", &0.0),
        vec![(6, false, vec![p[9], p[10]])]
    );
}

/// Without `t` first, serde buffers `v` without 128-bit integers: a reader
/// reads such a `Big` as unknown, its `v` the nearest `f64`, so two such
/// lines one apart are one value, and neither is the known `Big`.
#[test]
fn a_wide_integer_before_its_tag_is_the_unknown_value_a_reader_reads() {
    assert!(BIG as f64 == (BIG + 1) as f64);
    let late = |n: u128| format!(r#"{{"v":{n},"t":"Big"}}"#);
    let lines = vec![
        line(&assert(1, Val::Big(BIG))),
        line(&assert(2, Val::Big(BIG + 1))),
        raw_line(3, &late(BIG), "Assert"),
        raw_line(3, &late(BIG + 1), "Retract"),
        raw_line(4, &late(BIG), "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(live(&index, "Big", &BIG), vec![(1, true, vec![p[0]])]);
    assert_eq!(live(&index, "Big", &(BIG + 1)), vec![(2, true, vec![p[1]])]);
    let read = |l: &str| {
        crate::OpenFact::<Id, Val, String>::from_line(l.trim())
            .unwrap()
            .value()
            .clone()
    };
    let wide = read(&lines[2]);
    assert!(matches!(wide, Attr::Unknown(_)));
    assert_eq!(
        index
            .history_of_attr(&wide)
            .unwrap()
            .map(row)
            .collect::<Vec<_>>(),
        vec![(3, false, vec![p[2], p[3]]), (4, true, vec![p[4]])]
    );
    assert_eq!(values(&index, "Big").len(), 3);
}

/// Values are told apart by the value type's `Eq`: a set listed in another
/// order, or with an element twice, is the same set.
#[test]
fn a_set_written_in_any_order_is_one_value() {
    let lines = vec![
        raw_line(1, r#"{"t":"Tags","v":["b","a"]}"#, "Assert"),
        raw_line(1, r#"{"t":"Tags","v":["a","b","a"]}"#, "Retract"),
        raw_line(2, r#"{"t":"Tags","v":["é","a"]}"#, "Assert"),
        raw_line(2, r#"{"t":"Tags","v":["a","é","é"]}"#, "Assert"),
    ];
    let (dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        history(&index, "Tags", &["a", "b"]),
        vec![(1, false, vec![p[0], p[1]])]
    );
    assert_eq!(
        index
            .holders_of(&tags(&["é", "a"]))
            .unwrap()
            .map(row)
            .collect::<Vec<_>>(),
        vec![(2, true, vec![p[2], p[3]])]
    );
    assert_eq!(
        values(&index, "Tags"),
        [known(tags(&["a", "b"])), known(tags(&["a", "é"]))]
    );
    // Stored as its first line wrote it, and read back as the same set.
    let json: serde_json::Value = serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
    assert_eq!(
        json["entries"]["attributes"][0][1][0][0],
        serde_json::json!({"t": "Tags", "v": ["b", "a"]})
    );
    let sidecar = dir.path().join("facts.stream.avet");
    index.save(&sidecar).unwrap();
    assert_eq!(Index::load(&sidecar, TAGS).unwrap(), index);
}

/// A value is stored as its line wrote it, so the index reads what the
/// reader reads whatever the value type's serialization does: a field set
/// by another writer but skipped when serializing, a float that does not
/// read back exactly. Nothing fails, before or after a save and load.
#[test]
fn values_whose_serialization_does_not_round_trip_index_as_the_reader_reads_them() {
    let lines = vec![
        note_line(1, 2, "Assert"),
        note_line(2, 1, "Assert"),
        note_line(1, 1, "Retract"),
        raw_line(3, PITCH, "Assert"),
        raw_line(4, PITCH, "Assert"),
        raw_line(4, PITCH, "Retract"),
        note_line(2, 1, "Assert"),
    ];
    let (dir, path, p) = stream_of(&lines);
    let tags = ["Note", "Pitch"];
    let mut index = ValueIndex::<Id, Lossy, String>::build(&path, tags).unwrap();
    let accepted = read_as::<Lossy>(&std::fs::read(&path).unwrap());
    assert_eq!(accepted.len(), lines.len());
    for (_, fact) in &accepted {
        let Attr::Known(value) = fact.value() else {
            panic!("{fact:?}")
        };
        let back: Lossy = serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap();
        assert_ne!(&back, value, "the test values must not round trip");
    }
    agrees_with_the_reader(&index, &tags, &accepted).unwrap();
    assert_eq!(
        index
            .history_of(&Lossy::Note {
                text: "a".into(),
                secret: 1
            })
            .unwrap()
            .map(row)
            .collect::<Vec<_>>(),
        vec![(2, true, vec![p[1], p[6]]), (1, false, vec![p[2]])]
    );

    let sidecar = dir.path().join("facts.stream.avet");
    index.save(&sidecar).unwrap();
    let mut loaded = ValueIndex::<Id, Lossy, String>::load(&sidecar, tags).unwrap();
    assert_eq!(loaded, index);
    agrees_with_the_reader(&loaded, &tags, &accepted).unwrap();

    append(&path, note_line(3, 3, "Assert").as_bytes());
    assert!(index.update(&path).unwrap().changed());
    assert!(loaded.update(&path).unwrap().changed());
    assert_eq!(loaded, index);
    let accepted = read_as::<Lossy>(&std::fs::read(&path).unwrap());
    agrees_with_the_reader(&loaded, &tags, &accepted).unwrap();
}

/// A value the value type knows but that has no serialized tag (a bug in
/// the value type, or an untagged catch-all) cannot be under an opted-in
/// tag: the value index only records its position for the re-check, on
/// build, update and load, rather than fail.
#[test]
fn a_value_with_no_tag_does_not_break_the_value_index() {
    let lines = vec![
        raw_line(1, r#""x""#, "Assert"),
        raw_line(2, r#"{"t":"Isrc","v":"US1"}"#, "Assert"),
        raw_line(1, r#""x""#, "Retract"),
    ];
    let (dir, path, p) = stream_of(&lines);
    let mut index = ValueIndex::<Id, Mixed, String>::build(&path, ["Isrc"]).unwrap();
    let us1 = Mixed::Tagged(Plain::Isrc("US1".into()));
    let holders = |index: &ValueIndex<Id, Mixed, String>| -> Vec<Row> {
        index.holders_of(&us1).unwrap().map(row).collect()
    };
    assert_eq!(holders(&index), vec![(2, true, vec![p[1]])]);
    assert_eq!(index.indexed(), 3);
    assert_eq!(index.0.entries.retagged, [p[0], p[2]]);
    assert!(index.skipped().is_empty());

    append(&path, raw_line(3, r#""y""#, "Assert").as_bytes());
    assert!(index.update(&path).unwrap().changed());
    assert_eq!(index.indexed(), 4);
    let sidecar = dir.path().join("facts.stream.avet");
    index.save(&sidecar).unwrap();
    let mut loaded = ValueIndex::<Id, Mixed, String>::load(&sidecar, ["Isrc"]).unwrap();
    assert_eq!(loaded, index);
    assert!(!loaded.update(&path).unwrap().changed());
    assert_eq!(holders(&loaded), vec![(2, true, vec![p[1]])]);
}

#[test]
fn integers_wider_than_64_bits_are_distinct_values_and_load_without_a_rebuild() {
    let lines = vec![
        line(&assert(1, Val::Big(BIG))),
        line(&assert(2, Val::Big(BIG + 1))),
        line(&assert(3, Val::Big(u128::MAX))),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let sidecar = Index::sidecar_path(&path);
    let index = build(&path);

    assert_eq!(
        index
            .holders_of(&Val::Big(u128::MAX))
            .unwrap()
            .map(row)
            .collect::<Vec<_>>(),
        vec![(3, true, vec![p[2]])]
    );
    assert_eq!(
        values(&index, "Big"),
        [BIG, BIG + 1, u128::MAX].map(|n| known(Val::Big(n)))
    );

    index.save(&sidecar).unwrap();
    assert_eq!(Index::load(&sidecar, TAGS).unwrap(), index);
    let (opened_index, opened) = Index::open_or_build(&path, TAGS).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::NotNeeded } if update == extended(0, 0, false)),
        "{opened:?}"
    );
    assert_eq!(opened_index, index);
}

#[test]
fn lines_are_classified_as_the_reader_reads_them() {
    let lines = vec![
        // 0: opted in: indexed.
        raw_line(1, r#"{"v":"US1","t":"Isrc"}"#, "Assert"),
        // 1: `Meta` with a key twice: unknown to the reader, indexed.
        raw_line(1, r#"{"t":"Meta","v":{"a":1,"a":2,"b":""}}"#, "Assert"),
        // 2: known with extra keys: indexed as the same value.
        raw_line(1, r#"{"t":"Isrc","w":{"a":1,"a":2},"v":"US1"}"#, "Assert"),
        // 3: unknown with an extra key: rejected.
        raw_line(1, r#"{"t":"Mood","v":1,"by":"tool"}"#, "Assert"),
        // 4: not opted in, known: irrelevant.
        line(&assert(1, Val::Label("x".into()))),
        // 5: not opted in, unknown: recorded as unknown.
        raw_line(1, r#"{"t":"Rating","v":{"a":1,"a":2}}"#, "Assert"),
        // 6: not an attribute: rejected.
        raw_line(1, r#""Song""#, "Assert"),
        // 7: an entity of another type: rejected.
        format!(
            "[\"e\",{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{}\",\"bob\",\"Assert\"]\n",
            ts(0)
        ),
        // 8: not JSON.
        "junk\n".to_owned(),
        // 9: a bad timestamp, whatever the tag.
        "[1,{\"t\":\"Label\",\"v\":\"x\"},\"yesterday\",\"bob\",\"Assert\"]\n".to_owned(),
        // 10: blank.
        " \r\n".to_owned(),
        // 11: wrong arity.
        format!(
            "[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{}\",\"bob\"]\n",
            ts(0)
        ),
        // 12: a bad operation.
        format!(
            "[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{}\",\"bob\",\"Maybe\"]\n",
            ts(0)
        ),
        // 13: a provenance that is not a `String`: rejected.
        format!(
            "[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{}\",{{\"who\":[1]}},\"Assert\"]\n",
            ts(0)
        ),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        history(&index, "Isrc", "US1"),
        vec![(1, true, vec![p[0], p[2]])]
    );
    assert_eq!(
        values(&index, "Meta"),
        [unknown(r#"{"t":"Meta","v":{"a":2,"b":""}}"#)]
    );
    assert_eq!(index.0.entries.unknown, [p[1], p[5]]);
    assert_eq!(index.indexed(), 4);
    assert_eq!(
        index.skipped(),
        &[p[3], p[6], p[7], p[8], p[9], p[11], p[12], p[13]]
    );
}

/// A map whose keys are not strings, which JSON cannot hold.
fn unserializable() -> HashMap<(u8, u8), u8> {
    HashMap::from([((1, 2), 3)])
}

#[test]
fn a_tag_that_is_not_opted_in_is_an_error_not_an_empty_answer() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, Val::Label("x".into())))]);
    let index = build(&path);

    let not_indexed = |result: Result<usize, IndexError>| {
        assert!(
            matches!(&result, Err(IndexError::NotIndexed { tag }) if tag == "Label"),
            "{result:?}"
        );
    };
    not_indexed(index.holders("Label", "x").map(Iterator::count));
    not_indexed(index.history("Label", "x").map(Iterator::count));
    not_indexed(
        index
            .holders_of(&Val::Label("x".into()))
            .map(Iterator::count),
    );
    not_indexed(
        index
            .history_of_attr(&Attr::Known(Val::Label("x".into())))
            .map(Iterator::count),
    );
    not_indexed(index.values("Label").map(|v| v.count()));

    // An opted-in tag with no lines is empty, not an error.
    assert_eq!(index.holders("Isrc", "x").unwrap().count(), 0);
    assert_eq!(index.values("Flag").unwrap().len(), 0);
    assert_eq!(
        IndexError::NotIndexed {
            tag: "Label".into()
        }
        .to_string(),
        "Tag Label is not indexed"
    );
}

#[test]
fn a_payload_that_does_not_decode_is_an_invalid_value() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let index = build(&path);

    let invalid = |result: Result<usize, IndexError>, want: InvalidValueReason| {
        assert!(
            matches!(&result, Err(IndexError::InvalidValue { reason }) if *reason == want),
            "{result:?}"
        );
    };
    invalid(
        index
            .holders("Isrc", &unserializable())
            .map(Iterator::count),
        InvalidValueReason::NotJson,
    );
    invalid(
        index
            .history("Isrc", &unserializable())
            .map(Iterator::count),
        InvalidValueReason::NotJson,
    );
    // The reader rejects a number out of range, and nesting too deep.
    let huge = format!("1{}", "0".repeat(400));
    invalid(
        index.holders("Mood", &*json(&huge)).map(Iterator::count),
        InvalidValueReason::NotAnAttribute,
    );
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    invalid(
        index.holders("Mood", &*json(&deep)).map(Iterator::count),
        InvalidValueReason::NotAnAttribute,
    );
    let error = index
        .holders("Mood", &*json(&huge))
        .map(Iterator::count)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Value cannot be looked up: not an attribute: an object with a string `t` that decodes as one"
    );
    assert_eq!(
        InvalidValueReason::NotJson.to_string(),
        "it does not serialize to JSON"
    );
}

/// serde_json writes a non-finite float as `null`, so looking one up looks
/// up `null`.
#[test]
fn a_non_finite_float_is_looked_up_as_null() {
    assert_eq!(serde_json::to_string(&f64::NAN).unwrap(), "null");
    let (_dir, path, _) = stream_of(&[raw_line(1, r#"{"t":"Mood","v":null}"#, "Assert")]);
    let index = build(&path);
    assert_eq!(index.holders("Mood", &f64::NAN).unwrap().count(), 1);
    assert_eq!(index.holders("Mood", &f64::INFINITY).unwrap().count(), 1);
}

#[test]
fn tags_are_sorted_and_deduplicated_and_values_keep_their_first_appearance() {
    let lines = vec![
        line(&assert(1, isrc("b"))),
        line(&assert(2, isrc("a"))),
        line(&assert(3, isrc("b"))),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let index = Index::build(&path, ["Score", "Isrc", "Score"]).unwrap();

    assert_eq!(index.tags().collect::<Vec<_>>(), ["Isrc", "Score"]);
    assert_eq!(values(&index, "Isrc"), [known(isrc("b")), known(isrc("a"))]);
    assert_eq!(index, Index::build(&path, ["Isrc", "Score"]).unwrap());
    assert_ne!(index, Index::build(&path, ["Isrc"]).unwrap());
    let none = Index::build(&path, [] as [&str; 0]).unwrap();
    assert_eq!(none.tags().len(), 0);
    assert_eq!(none.indexed(), 0);
    assert!(none.skipped().is_empty());
    let owned = Index::build(&path, vec![String::from("Isrc"), String::from("Score")]).unwrap();
    assert_eq!(owned, index);
}

#[test]
fn sidecar_path_appends_avet_to_the_file_name() {
    assert_eq!(
        Index::sidecar_path("/data/facts.stream"),
        PathBuf::from("/data/facts.stream.avet")
    );
}

#[test]
fn a_missing_stream_is_an_empty_index() {
    let dir = tempfile::tempdir().unwrap();
    let index = build(&dir.path().join("missing"));
    assert_eq!(index.end(), StreamPosition::START);
    assert_eq!(index.indexed(), 0);
    assert_eq!(index.tags().collect::<Vec<_>>(), SORTED_TAGS);
    assert!(observed(&index).is_empty());
}

#[test]
fn update_adds_appended_lines_like_a_build() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let mut index = build(&path);
    append(&path, line(&retract(1, isrc("US1"))).as_bytes());
    append(&path, b"junk\n");
    append(&path, line(&assert(2, Val::Label("x".into()))).as_bytes());

    let update = index.update(&path).unwrap();
    assert_eq!(update, extended(1, 1, true));
    assert_eq!(index, build(&path));
    assert_eq!(live(&index, "Isrc", "US1"), vec![]);
}

// ----------------------------------------------------------------------
// The sidecar
// ----------------------------------------------------------------------

fn mixed_stream() -> (tempfile::TempDir, PathBuf, Vec<StreamPosition>) {
    stream_of(&[
        line(&assert(2, isrc("US1"))),
        line(&assert(1, Val::Score(7))),
        "junk\n".to_owned(),
        line(&retract(1, Val::Score(7))),
        line(&assert(3, Val::Label("x".into()))),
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
            "format": "stainless-facts/value-index",
            "version": 1,
            "entity_type": std::any::type_name::<Id>(),
            "value_type": std::any::type_name::<Val>(),
            "source_type": std::any::type_name::<String>(),
            "schema_version": 0,
            "tags": SORTED_TAGS,
            "decode_version": 2,
            "probe": probe(),
            "end": end,
            "anchor": {"len": end, "fnv1a64": fnv1a64(&bytes)},
            "indexed": 4,
            "skipped": [o(2)],
            "entries": {
                "attributes": [
                    ["Isrc", [[{"t": "Isrc", "v": "US1"}, true, [[2, true, [0]]]]]],
                    ["Score", [[{"t": "Score", "v": 7}, true, [[1, false, [o(1), o(3)]]]]]],
                    ["Mood", [[{"t": "Mood", "v": 1}, false, [[4, true, [o(5)]]]]]],
                ],
                "unknown": [o(5)],
                "retagged": [],
            },
        })
    );
    let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 14);
}

#[test]
fn save_and_load_round_trip_with_identical_bytes() {
    let (dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let index = build(&path);
    index.save(&sidecar).unwrap();

    let loaded = Index::load(&sidecar, TAGS).unwrap();
    assert_eq!(loaded, index);
    assert!(!loaded.0.skipped_verified);
    let resaved = dir.path().join("resaved.avet");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        std::fs::read(&sidecar).unwrap()
    );
}

/// A stream for the golden sidecar test: a string value on two entities
/// (one under an alias), a float where an integer is expected (an unknown
/// value) and the integer's retract, CRLF, a junk line, a blank line, a
/// tag that is not opted in, an object value with keys out of order and
/// escapes, an integer wider than 64 bits, a unit attribute, an unknown
/// attribute that is not opted in, a set listed out of order with a
/// repeat, and a torn tail. Every value, known or unknown, is stored as its
/// first line wrote it.
const GOLDEN_STREAM: &str = concat!(
    r#"[2,{"t":"Isrc","v":"US1"},"2024-01-15T10:00:00Z","alice","Assert"]"#,
    "\n",
    r#"[1,{"v":7.0,"t":"Score"},"2024-01-15T10:00:00Z","alice","Assert"]"#,
    "\r\n",
    "junk\n",
    "\n",
    r#"[1,{"t":"Label","v":"x"},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[3,{"t":"Meta","v":{"b":"é\"","a":1}},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[1,{"t":"Score","v":7},"2024-01-15T10:00:00Z","alice","Retract"]"#,
    "\n",
    r#"[4,{"t":"Big","v":340282366920938463463374607431768211455},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[5,{"t":"ISRC","v":"US1"},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[6,{"t":"Flag"},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[6,{"t":"Rating","v":5},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[8,{"t":"Tags","v":["b","a","b"]},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[7,{"t":"Isrc","v":"#,
);

/// The end of the complete lines of [`GOLDEN_STREAM`].
const GOLDEN_END: usize = 701;

/// The exact sidecar bytes for [`GOLDEN_STREAM`]. Pinned so that a change
/// of the sidecar code or of how values are stored cannot change the file
/// format.
fn golden_sidecar() -> String {
    format!(
        concat!(
            r#"{{"format":"stainless-facts/value-index","version":1,"#,
            r#""entity_type":"{}","value_type":"{}","source_type":"{}","schema_version":0,"#,
            r#""tags":["Big","Flag","Isrc","Meta","Mood","Score","Tags"],"#,
            r#""decode_version":2,"probe":"{{\"a\":{{\"x\":true,\"y\":null}},"#,
            r#"\"b\":[1.0,-0.0,100.0,1.5e-7,0.30000000000000004,1.2345678901234568e29,1e21,\"é/\"]}}","#,
            r#""end":701,"anchor":{{"len":701,"fnv1a64":{}}},"#,
            r#""indexed":9,"skipped":[134],"#,
            r#""entries":{{"attributes":["#,
            r#"["Isrc",[[{{"t":"Isrc","v":"US1"}},true,[[2,true,[0]],[5,true,[445]]]]]],"#,
            r#"["Score",[[{{"v":7.0,"t":"Score"}},false,[[1,true,[67]]]],"#,
            r#"[{{"t":"Score","v":7}},true,[[1,false,[282]]]]]],"#,
            r#"["Meta",[[{{"t":"Meta","v":{{"b":"é\"","a":1}}}},true,[[3,true,[204]]]]]],"#,
            r#"["Big",[[{{"t":"Big","v":340282366920938463463374607431768211455}},true,[[4,true,[347]]]]]],"#,
            r#"["Flag",[[{{"t":"Flag"}},true,[[6,true,[510]]]]]],"#,
            r#"["Tags",[[{{"t":"Tags","v":["b","a","b"]}},true,[[8,true,[628]]]]]]],"#,
            r#""unknown":[67,565],"retagged":[445]}}}}"#,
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

    let loaded = Index::load(&sidecar, TAGS).unwrap();
    let resaved = dir.path().join("resaved.avet");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        golden_sidecar().into_bytes()
    );
}

/// The saved sidecar of [`mixed_stream`] edited with `edit`, written back;
/// returns the stream's path.
fn edited_sidecar(edit: impl FnOnce(&mut serde_json::Value)) -> (tempfile::TempDir, PathBuf) {
    let (dir, path, _) = mixed_stream();
    let index = build(&path);
    let mut json: serde_json::Value =
        serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
    edit(&mut json);
    std::fs::write(Index::sidecar_path(&path), json.to_string()).unwrap();
    (dir, path)
}

fn load_edited_for<'a>(
    tags: impl IntoIterator<Item = &'a str>,
    edit: impl FnOnce(&mut serde_json::Value),
) -> Result<Index, IndexError> {
    let (_dir, path) = edited_sidecar(edit);
    Index::load(Index::sidecar_path(&path), tags)
}

fn load_edited(edit: impl FnOnce(&mut serde_json::Value)) -> Result<Index, IndexError> {
    load_edited_for(TAGS, edit)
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
fn load_rejects_other_types_schema_version_tags_or_decoding() {
    let val = std::any::type_name::<Val>();
    assert_header_mismatch(
        load_edited(|j| j["value_type"] = "Other".into()),
        "value_type",
        "Other",
        val,
    );
    assert_header_mismatch(
        load_edited(|j| j["source_type"] = "u8".into()),
        "source_type",
        "u8",
        std::any::type_name::<String>(),
    );
    assert_header_mismatch(
        load_edited(|j| j["schema_version"] = 1.into()),
        "schema_version",
        "1",
        "0",
    );
    assert_header_mismatch(
        load_edited_for(["Isrc"], |_| {}),
        "tags",
        r#"["Big","Flag","Isrc","Meta","Mood","Score","Tags"]"#,
        r#"["Isrc"]"#,
    );
    assert_header_mismatch(
        load_edited(|j| j["tags"] = serde_json::json!(TAGS)),
        "tags",
        r#"["Score","Isrc","Meta","Flag","Big","Mood","Tags"]"#,
        r#"["Big","Flag","Isrc","Meta","Mood","Score","Tags"]"#,
    );
    // A build whose serde_json reads numbers differently.
    let other = probe().replace("1.5e-7", "0.00000015");
    assert_header_mismatch(
        load_edited(|j| j["probe"] = other.clone().into()),
        "probe",
        &other,
        &probe(),
    );
    assert_header_mismatch(
        load_edited(|j| j["decode_version"] = 1.into()),
        "decode_version",
        "1",
        "2",
    );
    let shuffled = load_edited_for(
        [
            "Mood", "Tags", "Big", "Big", "Score", "Isrc", "Meta", "Flag",
        ],
        |_| {},
    );
    assert!(shuffled.is_ok(), "{shuffled:?}");
}

#[test]
fn load_rejects_each_kind_of_bad_header() {
    let entity_type = load_edited(|j| j["entity_type"] = "String".into());
    assert!(
        matches!(&entity_type, Err(IndexError::EntityTypeMismatch { found, expected })
            if found == "String" && expected == std::any::type_name::<Id>()),
        "{entity_type:?}"
    );
    for field in [
        "entity_type",
        "value_type",
        "source_type",
        "schema_version",
        "tags",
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
    let reverse = load_edited(|j| j["format"] = "stainless-facts/attribute-index".into());
    assert!(
        matches!(reverse, Err(IndexError::NotAnIndex)),
        "{reverse:?}"
    );
    let version = load_edited(|j| j["version"] = 2.into());
    assert!(
        matches!(
            version,
            Err(IndexError::UnsupportedVersion {
                found: 2,
                expected: 1
            })
        ),
        "{version:?}"
    );
    let missing = Index::load("/definitely/not/here.avet", TAGS);
    assert!(
        matches!(&missing, Err(IndexError::Io(e)) if e.kind() == io::ErrorKind::NotFound),
        "{missing:?}"
    );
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
    // entries.attributes: [Isrc, Score, Mood]; Mood's position is unknown.
    let attrs = |j: &mut serde_json::Value| j["entries"]["attributes"].clone();
    assert_inconsistent("tag is not opted in", |j| {
        j["entries"]["attributes"][0][0] = "Label".into();
    });
    assert_inconsistent("tag listed twice", |j| {
        let first = attrs(j)[0].clone();
        j["entries"]["attributes"]
            .as_array_mut()
            .unwrap()
            .push(first);
    });
    assert_inconsistent("unknown value is not an attribute", |j| {
        j["entries"]["attributes"][2][1][0][0] = serde_json::json!({"v": 7, "x": 1});
    });
    assert_inconsistent("value is not under its tag", |j| {
        j["entries"]["attributes"][2][1][0][0] = serde_json::json!({"t": "Rating", "v": 1});
    });
    assert_inconsistent("value listed twice under one tag", |j| {
        let first = attrs(j)[0][1][0].clone();
        j["entries"]["attributes"][0][1]
            .as_array_mut()
            .unwrap()
            .push(first);
    });
    let duplicate = load_edited(|j| {
        let first = attrs(j)[0][1][0][2][0].clone();
        j["entries"]["attributes"][0][1][0][2]
            .as_array_mut()
            .unwrap()
            .push(first);
    });
    assert!(
        matches!(duplicate, Err(IndexError::DuplicateEntity)),
        "{duplicate:?}"
    );
    assert_inconsistent("empty value list", |j| {
        j["entries"]["attributes"][0][1] = serde_json::json!([]);
    });
    assert_inconsistent("empty holder list", |j| {
        j["entries"]["attributes"][0][1][0][2] = serde_json::json!([]);
    });
    assert_inconsistent("empty positions list", |j| {
        j["entries"]["attributes"][0][1][0][2][0][2] = serde_json::json!([]);
    });
    assert_inconsistent("positions not strictly ascending", |j| {
        j["entries"]["attributes"][1][1][0][2][0][2]
            .as_array_mut()
            .unwrap()
            .reverse();
    });
    assert_inconsistent("position at or past end", |j| {
        let end = j["end"].clone();
        j["entries"]["attributes"][0][1][0][2][0][2] = serde_json::json!([end]);
    });
    assert_inconsistent("position under two holders", |j| {
        j["entries"]["attributes"][0][1][0][2][0][2] = attrs(j)[1][1][0][2][0][2].clone();
        j["indexed"] = 5.into();
    });
    assert_inconsistent("unknown positions do not match the values", |j| {
        j["entries"]["unknown"] = serde_json::json!([]);
        j["indexed"] = 3.into();
    });
    assert_inconsistent("unknown positions not strictly ascending", |j| {
        let unknown = j["entries"]["unknown"][0].clone();
        j["entries"]["unknown"] = serde_json::json!([unknown, unknown]);
    });
    assert_inconsistent("unknown position at or past end", |j| {
        let end = j["end"].clone();
        j["entries"]["unknown"] = serde_json::json!([end]);
    });
    assert_inconsistent("indexed does not match the number of positions", |j| {
        j["indexed"] = 5.into();
    });
    assert_inconsistent("skipped position is also indexed", |j| {
        j["skipped"] = serde_json::json!([0]);
    });
    let bad_body = load_edited(|j| j["entries"]["attributes"][0][1][0][2][0][1] = "yes".into());
    assert!(matches!(bad_body, Err(IndexError::Json(_))), "{bad_body:?}");
}

/// A stored value the value type no longer reads as it was read when
/// indexed: the schema changed, so the load fails with
/// [`Staleness::SchemaChanged`] at the value's first line, and
/// `open_or_build` rebuilds.
#[test]
fn load_reports_a_stored_value_read_differently_as_a_schema_change() {
    // entries.attributes: [Isrc (entity 2 at 0), Score (entity 1), Mood].
    let (_dir, _path, p) = mixed_stream();
    let changed = |edit: fn(&mut serde_json::Value), at: StreamPosition| {
        let loaded = load_edited(edit);
        assert!(
            matches!(loaded, Err(IndexError::Stale(Staleness::SchemaChanged { at: a })) if a == at),
            "{loaded:?}"
        );
    };
    // A known value that no longer decodes.
    changed(
        |j| j["entries"]["attributes"][1][1][0][0] = serde_json::json!({"t": "Score", "v": -1}),
        p[1],
    );
    // A known value that decodes, but under another tag.
    changed(
        |j| j["entries"]["attributes"][1][1][0][0] = serde_json::json!({"t": "Isrc", "v": "x"}),
        p[1],
    );
    // An unknown value that now decodes.
    changed(
        |j| j["entries"]["attributes"][2][1][0][1] = true.into(),
        p[5],
    );
    changed(
        |j| j["entries"]["attributes"][1][1][0][1] = false.into(),
        p[1],
    );
    // Two values written differently that now decode to one.
    changed(
        |j| {
            let mut alias = j["entries"]["attributes"][0][1][0].clone();
            alias[0] = serde_json::json!({"t": "ISRC", "v": "US1"});
            alias[2][0][0] = 4.into();
            j["entries"]["attributes"][0][1]
                .as_array_mut()
                .unwrap()
                .push(alias);
        },
        p[0],
    );
}

#[test]
fn open_or_build_builds_saves_and_then_updates() {
    let (_dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let (index, opened) = Index::open_or_build(&path, TAGS).unwrap();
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
    assert_eq!(Index::load(&sidecar, TAGS).unwrap(), index);

    let (_, opened) = Index::open_or_build(&path, TAGS).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::NotNeeded } if update == extended(0, 0, false)),
        "{opened:?}"
    );

    append(&path, line(&assert(4, isrc("US1"))).as_bytes());
    let (index, opened) = Index::open_or_build(&path, TAGS).unwrap();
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
fn open_or_build_rebuilds_for_other_tags_types_or_schema_version() {
    let (_dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let built = build(&path);
    built.save(&sidecar).unwrap();

    let (index, opened) = Index::open_or_build(&path, ["Isrc"]).unwrap();
    assert_rebuilt_for(&opened, "tags");
    assert_eq!(index, Index::build(&path, ["Isrc"]).unwrap());

    // Another value type.
    built.save(&sidecar).unwrap();
    let (_, opened) = ValueIndex::<Id, ValV1, String>::open_or_build(&path, TAGS).unwrap();
    assert_rebuilt_for(&opened, "value_type");

    // The same value type at another schema version.
    let mut json: serde_json::Value =
        serde_json::from_slice(&built.sidecar_bytes().unwrap()).unwrap();
    json["value_type"] = std::any::type_name::<ValV1>().into();
    std::fs::write(&sidecar, json.to_string()).unwrap();
    let (index, opened) = ValueIndex::<Id, ValV1, String>::open_or_build(&path, TAGS).unwrap();
    assert_rebuilt_for(&opened, "schema_version");
    assert_eq!(
        index,
        ValueIndex::<Id, ValV1, String>::build(&path, TAGS).unwrap()
    );

    // Another provenance type.
    built.save(&sidecar).unwrap();
    let (_, opened) = ValueIndex::<Id, Val, serde_json::Value>::open_or_build(&path, TAGS).unwrap();
    assert_rebuilt_for(&opened, "source_type");

    json["value_type"] = std::any::type_name::<Val>().into();
    json["probe"] = "[]".into();
    std::fs::write(&sidecar, json.to_string()).unwrap();
    let (index, opened) = Index::open_or_build(&path, TAGS).unwrap();
    assert_rebuilt_for(&opened, "probe");
    assert_eq!(index, built);
}

// ----------------------------------------------------------------------
// Type evolution
// ----------------------------------------------------------------------

/// Save `index`'s sidecar for `stream` with `from` in its header replaced
/// by `to`, as if the type had evolved under the same name.
fn relabel(stream: &Path, bytes: Vec<u8>, field: &str, from: &str, to: &str) {
    let text = String::from_utf8(bytes).unwrap();
    let relabelled = text.replace(
        &format!(r#""{field}":"{from}""#),
        &format!(r#""{field}":"{to}""#),
    );
    assert_ne!(relabelled, text);
    std::fs::write(Index::sidecar_path(stream), relabelled).unwrap();
}

/// A skipped line that now classifies is reported as
/// [`Staleness::SchemaChanged`].
#[test]
fn a_wider_entity_type_rebuilds_with_schema_changed() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        format!(
            "[\"e\",{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{}\",\"bob\",\"Assert\"]\n",
            ts(0)
        ),
        "junk\n".to_owned(),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);
    assert_eq!(index.skipped(), &[p[1], p[2]]);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "entity_type",
        std::any::type_name::<Id>(),
        std::any::type_name::<Wide>(),
    );

    let mut wide = ValueIndex::<Wide, Val, String>::load(Index::sidecar_path(&path), TAGS).unwrap();
    assert!(!wide.0.skipped_verified);
    let update = wide.update(&path).unwrap();
    assert_eq!(
        update,
        Update::Rebuilt {
            reason: Staleness::SchemaChanged { at: p[1] },
            indexed: 2,
            skipped: 1
        }
    );
    assert_eq!(
        wide,
        ValueIndex::<Wide, Val, String>::build(&path, TAGS).unwrap()
    );
}

/// A variant added to the value type: lines read as unknown before now
/// decode. A stored unknown value of an opted-in tag that now decodes
/// fails the load; a line of another tag is found by the first update
/// after a load. Either way the index is rebuilt without a version bump.
/// A catch-all variant reads a tag `V` does not know as known, so the line
/// is not unknown; it is recorded as retagged, opted in or not, and a
/// variant added for it rebuilds the index on the next update. Under
/// [`WithOther`], `Live` and `Mood` are both `Other`, so the retract
/// cancels the assert; under [`WithOtherNext`], `Live` is held.
#[test]
fn a_variant_added_beside_a_catch_all_rebuilds_with_schema_changed() {
    let lines = vec![
        raw_line(1, r#"{"t":"Isrc","v":"US1"}"#, "Assert"),
        raw_line(2, r#"{"t":"Live"}"#, "Assert"),
        raw_line(2, r#"{"t":"Mood","v":null}"#, "Retract"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let relabelled = |index: &ValueIndex<Id, WithOther, String>| {
        relabel(
            &path,
            index.sidecar_bytes().unwrap(),
            "value_type",
            std::any::type_name::<WithOther>(),
            std::any::type_name::<WithOtherNext>(),
        );
    };
    // Not opted in: only the positions are recorded; the update finds
    // them.
    let index = ValueIndex::<Id, WithOther, String>::build(&path, ["Isrc"]).unwrap();
    assert!(index.0.entries.unknown.is_empty());
    assert_eq!(index.0.entries.retagged, [p[1], p[2]]);
    relabelled(&index);
    let mut next =
        ValueIndex::<Id, WithOtherNext, String>::load(Index::sidecar_path(&path), ["Isrc"])
            .unwrap();
    assert_eq!(
        next.update(&path).unwrap(),
        Update::Rebuilt {
            reason: Staleness::SchemaChanged { at: p[1] },
            // `Live` is now under its own tag, which is not opted in.
            indexed: 2,
            skipped: 0
        }
    );
    assert_eq!(
        next,
        ValueIndex::<Id, WithOtherNext, String>::build(&path, ["Isrc"]).unwrap()
    );
    assert_eq!(next.0.entries.retagged, [p[2]]);

    // `Other` opted in: recorded as well, and its stored value (the text of
    // the `Live` line) no longer serializes under `Other`, so the load
    // fails.
    let tags = ["Isrc", "Live", "Other"];
    let index = ValueIndex::<Id, WithOther, String>::build(&path, tags).unwrap();
    assert_eq!(index.0.entries.retagged, [p[1], p[2]]);
    relabelled(&index);
    let loaded = ValueIndex::<Id, WithOtherNext, String>::load(Index::sidecar_path(&path), tags);
    assert!(
        matches!(loaded, Err(IndexError::Stale(Staleness::SchemaChanged { at })) if at == p[1]),
        "{loaded:?}"
    );
    let (next, _) = ValueIndex::<Id, WithOtherNext, String>::open_or_build(&path, tags).unwrap();
    assert_eq!(
        next,
        ValueIndex::<Id, WithOtherNext, String>::build(&path, tags).unwrap()
    );

    // Still a catch-all line to the new type: checked once, no rebuild.
    let (_dir, path, _) = stream_of(&[lines[0].clone(), lines[2].clone()]);
    let index = ValueIndex::<Id, WithOther, String>::build(&path, ["Isrc"]).unwrap();
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<WithOther>(),
        std::any::type_name::<WithOtherNext>(),
    );
    let mut next =
        ValueIndex::<Id, WithOtherNext, String>::load(Index::sidecar_path(&path), ["Isrc"])
            .unwrap();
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
    assert_eq!(index.0.entries.unknown, [p[1], p[2], p[3]]);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<Val>(),
        std::any::type_name::<ValNext>(),
    );
    let loaded = ValueIndex::<Id, ValNext, String>::load(Index::sidecar_path(&path), TAGS);
    assert!(
        matches!(loaded, Err(IndexError::Stale(Staleness::SchemaChanged { at })) if at == p[2]),
        "{loaded:?}"
    );
    let (opened_index, opened) =
        ValueIndex::<Id, ValNext, String>::open_or_build(&path, TAGS).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::Stale(Staleness::SchemaChanged { .. })),
                ..
            }
        ),
        "{opened:?}"
    );
    assert_eq!(
        opened_index,
        ValueIndex::<Id, ValNext, String>::build(&path, TAGS).unwrap()
    );

    // `Mood` not opted in: only its positions are recorded, and the update
    // finds them.
    let tags = ["Isrc", "Score"];
    let index = Index::build(&path, tags).unwrap();
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<Val>(),
        std::any::type_name::<ValNext>(),
    );
    let mut next =
        ValueIndex::<Id, ValNext, String>::load(Index::sidecar_path(&path), tags).unwrap();
    let update = next.update(&path).unwrap();
    assert_eq!(
        update,
        Update::Rebuilt {
            reason: Staleness::SchemaChanged { at: p[2] },
            indexed: 2,
            skipped: 0
        }
    );
    assert_eq!(
        next,
        ValueIndex::<Id, ValNext, String>::build(&path, tags).unwrap()
    );
    let mood = ValNext::Mood { level: 1 };
    assert_eq!(opened_index.history_of(&mood).unwrap().count(), 1);
    assert_eq!(opened_index.0.entries.unknown, [p[1]]);

    // Unknown lines that are still unknown: verified once, no rebuild.
    let (_dir, path, _) = stream_of(&lines[..2]);
    let index = build(&path);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<Val>(),
        std::any::type_name::<ValNext>(),
    );
    let mut next =
        ValueIndex::<Id, ValNext, String>::load(Index::sidecar_path(&path), TAGS).unwrap();
    assert_eq!(next.update(&path).unwrap(), extended(0, 0, false));
    assert!(next.0.skipped_verified);
}

/// A field added with a default: the stored values, written without it,
/// load as the new type reads them, so a line written with the field
/// retracts a value asserted without it, as it does for a reader. No
/// rebuild, no version bump.
#[test]
fn a_field_added_with_a_default_needs_no_rebuild() {
    let lines = vec![
        raw_line(1, r#"{"t":"Meta","v":{"a":1,"b":""}}"#, "Assert"),
        raw_line(2, r#"{"t":"Meta","v":{"a":1,"b":""}}"#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);
    relabel(
        &path,
        index.sidecar_bytes().unwrap(),
        "value_type",
        std::any::type_name::<Val>(),
        std::any::type_name::<ValC>(),
    );

    let mut next = ValueIndex::<Id, ValC, String>::load(Index::sidecar_path(&path), TAGS).unwrap();
    let at = file_len(&path);
    append(
        &path,
        raw_line(1, r#"{"t":"Meta","v":{"a":1,"b":"","c":0}}"#, "Retract").as_bytes(),
    );
    assert_eq!(next.update(&path).unwrap(), extended(1, 0, true));
    assert_eq!(
        next,
        ValueIndex::<Id, ValC, String>::build(&path, TAGS).unwrap()
    );
    let meta = ValC::Meta {
        a: 1,
        b: String::new(),
        c: 0,
    };
    let rows: Vec<Row> = next.history_of(&meta).unwrap().map(row).collect();
    assert_eq!(
        rows,
        vec![(1, false, vec![p[0], at]), (2, true, vec![p[1]])]
    );
}

/// A variant removed: its stored values no longer decode, so the load
/// fails with [`Staleness::SchemaChanged`] and `open_or_build` rebuilds,
/// reading its lines as unknown attributes.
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
    let loaded = ValueIndex::<Id, ValLess, String>::load(&sidecar, TAGS);
    assert!(
        matches!(loaded, Err(IndexError::Stale(Staleness::SchemaChanged { at })) if at == p[1]),
        "{loaded:?}"
    );

    let (less, opened) = ValueIndex::<Id, ValLess, String>::open_or_build(&path, TAGS).unwrap();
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
    assert_eq!(less.0.entries.unknown, [p[1]]);
    assert_eq!(less.holders("Score", &7).unwrap().count(), 1);
    assert_eq!(
        less,
        ValueIndex::<Id, ValLess, String>::load(&sidecar, TAGS).unwrap()
    );
}

// ----------------------------------------------------------------------
// Laws
// ----------------------------------------------------------------------

/// What an index of a stream must hold, worked out from what the reader
/// accepts: the naive fold, by (serialized tag, key, entity), positions in
/// log order, live iff the last line is an Assert.
#[derive(Debug, PartialEq)]
struct Model {
    /// Tags in first-appearance order.
    tags: Observed<Val>,
    unknown: Vec<StreamPosition>,
    indexed: u64,
}

fn model(rendered: &Rendered) -> Model {
    let mut model = Model {
        tags: Vec::new(),
        unknown: Vec::new(),
        indexed: 0,
    };
    for (at, fact) in &rendered.accepted {
        let tag = tag_of(fact.value());
        let known = matches!(fact.value(), Attr::Known(_));
        let opted_in = TAGS.contains(&tag.as_str());
        if !known {
            model.unknown.push(*at);
        }
        if opted_in || !known {
            model.indexed += 1;
        }
        if !opted_in {
            continue;
        }
        let t = match model.tags.iter().position(|(t, _)| *t == tag) {
            Some(t) => t,
            None => {
                model.tags.push((tag, Vec::new()));
                model.tags.len() - 1
            }
        };
        let values = &mut model.tags[t].1;
        let key = fact.value().clone();
        let v = match values.iter().position(|(k, _)| *k == key) {
            Some(v) => v,
            None => {
                values.push((key, Vec::new()));
                values.len() - 1
            }
        };
        let rows = &mut values[v].1;
        let is_live = fact.operation() == crate::Operation::Assert;
        match rows.iter_mut().find(|(e, ..)| e == fact.entity()) {
            Some(row) => {
                row.1 = is_live;
                row.2.push(*at);
            }
            None => rows.push((*fact.entity(), is_live, vec![*at])),
        }
    }
    model
}

/// Against the real reader, exactly: fold the lines it accepts with a
/// [`LiveSet`] per (entity, serialized tag); every value the reader has
/// seen has, in the index, exactly the holders whose set holds it, looked
/// up as the reader decoded it and by whole value; the index has no other
/// live holder, and no other value.
fn agrees_with_the_reader<V>(
    index: &ValueIndex<Id, V, String>,
    tags: &[&str],
    accepted: &[(StreamPosition, crate::OpenFact<Id, V, String>)],
) -> Result<(), TestCaseError>
where
    V: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion + std::fmt::Debug,
{
    let mut sets: HashMap<(Id, String), LiveSet<Attr<V>, String>> = HashMap::new();
    let mut seen: Vec<Attr<V>> = Vec::new();
    for (_, fact) in accepted {
        sets.entry((*fact.entity(), tag_of(fact.value())))
            .or_default()
            .apply(fact);
        if !seen.contains(fact.value()) {
            seen.push(fact.value().clone());
        }
    }
    let mut pairs = 0;
    let mut indexed_values = 0;
    for value in &seen {
        let tag = tag_of(value);
        let opted_in = tags.contains(&tag.as_str());
        let mut want: Vec<Id> = IDS
            .iter()
            .copied()
            .filter(|e| {
                sets.get(&(*e, tag.clone()))
                    .is_some_and(|set| set.contains(value))
            })
            .collect();
        want.sort_unstable();
        let got = index.holders_of_attr(value);
        if !opted_in {
            prop_assert!(
                matches!(got, Err(IndexError::NotIndexed { .. })),
                "{:?}",
                value
            );
            continue;
        }
        indexed_values += 1;
        let mut got: Vec<Id> = got.unwrap().map(|h| *h.entity).collect();
        got.sort_unstable();
        prop_assert_eq!(&got, &want, "{:?}", value);
        pairs += want.len();
        if let Attr::Known(known) = value {
            let mut by_value: Vec<Id> = index
                .holders_of(known)
                .unwrap()
                .map(|h| *h.entity)
                .collect();
            by_value.sort_unstable();
            prop_assert_eq!(&by_value, &want, "{:?}", value);
        }
    }
    let live_pairs: usize = index
        .tags()
        .map(|tag| {
            index
                .values(tag)
                .unwrap()
                .map(|held| held.holders().count())
                .sum::<usize>()
        })
        .sum();
    prop_assert_eq!(live_pairs, pairs);
    let values: usize = index
        .tags()
        .map(|tag| index.values(tag).unwrap().len())
        .sum();
    prop_assert_eq!(values, indexed_values);
    Ok(())
}

/// `s` with every `c` written as `0`: lines a [`Val`] writer may have
/// written before `ValC` (where `Val` ignores a `c` it does not know, so a
/// non-zero one would change meaning when `ValC` learns it).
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

fn sorted(mut tags: Observed<Val>) -> Observed<Val> {
    tags.sort_by(|a, b| a.0.cmp(&b.0));
    tags
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Build equals the naive fold of what the reader accepts, and skips
    /// exactly what the reader rejects.
    #[test]
    fn build_equals_the_naive_fold_of_the_reader(s in stream(30)) {
        let rendered = render(&s);
        let (_dir, path) = temp_stream(&rendered.bytes);
        let model = model(&rendered);

        let index = build(&path);

        prop_assert_eq!(observed(&index), sorted(model.tags.clone()));
        prop_assert_eq!(
            tag_order(&index),
            model.tags.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>()
        );
        prop_assert_eq!(&index.0.entries.unknown, &model.unknown);
        prop_assert_eq!(index.skipped(), rendered.rejected.as_slice());
        prop_assert_eq!(index.indexed(), model.indexed);
        prop_assert_eq!(index.end(), rendered.end);
    }

    /// Against the real reader, exactly: fold the lines it accepts with a
    /// [`LiveSet`] per (entity, serialized tag); every value the reader
    /// has seen has, in the index, exactly the holders whose set holds it,
    /// looked up as the reader decoded it, by whole value or by payload;
    /// and the index has no other live holder.
    #[test]
    fn holders_agree_with_a_live_set_fold_of_an_open_fact_reader(s in stream(40)) {
        let rendered = render(&s);
        let (_dir, path) = temp_stream(&rendered.bytes);
        let index = build(&path);

        agrees_with_the_reader(&index, &TAGS, &rendered.accepted)?;
        // By payload, for the payloads a `serde_json::Value` holds.
        for (_, fact) in &rendered.accepted {
            let value = fact.value();
            if let Attr::Known(Val::Isrc(_) | Val::Score(_) | Val::Meta { .. } | Val::Tags(_)) = value {
                let payload = serde_json::to_value(value).unwrap();
                let tag = tag_of(value);
                let by_value: Vec<Row> = index.history_of_attr(value).unwrap().map(row).collect();
                let by_payload: Vec<Row> = index.history(&tag, &payload["v"]).unwrap().map(row).collect();
                prop_assert_eq!(&by_payload, &by_value, "{:?}", value);
            }
        }
    }

    /// A field added with a default ([`ValC`]) over a sidecar written with
    /// [`Val`]: the loaded index extends without a rebuild and agrees
    /// exactly with a `ValC` reader of the whole stream, lines written
    /// without the field and with it alike.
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

        let mut index = ValueIndex::<Id, ValC, String>::load(&sidecar, TAGS).unwrap();
        append(&path, &more.bytes);
        let update = index.update(&path).unwrap();
        prop_assert!(matches!(update, Update::Extended { .. }), "{:?}", update);
        prop_assert_eq!(&index, &ValueIndex::<Id, ValC, String>::build(&path, TAGS).unwrap());
        let bytes = std::fs::read(&path).unwrap();
        agrees_with_the_reader(&index, &TAGS, &read_as::<ValC>(&bytes))?;
    }

    /// load(save(x)) == x, and saving it again gives the same bytes.
    #[test]
    fn save_load_round_trips_with_stable_bytes(s in stream(30)) {
        let rendered = render(&s);
        let (dir, path) = temp_stream(&rendered.bytes);
        let sidecar = Index::sidecar_path(&path);
        let index = build(&path);
        index.save(&sidecar).unwrap();

        let loaded = Index::load(&sidecar, TAGS).unwrap();
        prop_assert_eq!(&loaded, &index);
        let resaved = dir.path().join("resaved.avet");
        loaded.save(&resaved).unwrap();
        prop_assert_eq!(std::fs::read(&resaved).unwrap(), std::fs::read(&sidecar).unwrap());
    }

    /// A loaded index extends exactly like the one that was saved, without
    /// a rebuild.
    #[test]
    fn a_loaded_index_extends_like_the_saved_one(s in stream(20), more in stream(20)) {
        let rendered = render(&(s.0, None));
        let more = render(&more);
        let (_dir, path) = temp_stream(&rendered.bytes);
        let sidecar = Index::sidecar_path(&path);
        build(&path).save(&sidecar).unwrap();

        let mut loaded = Index::load(&sidecar, TAGS).unwrap();
        append(&path, &more.bytes);
        let update = loaded.update(&path).unwrap();
        prop_assert!(matches!(update, Update::Extended { .. }), "{:?}", update);
        prop_assert_eq!(&loaded, &build(&path));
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

        let (index, opened) = Index::open_or_build(&path, TAGS).unwrap();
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

    /// build(prefix) + update == build(whole) at every byte split, torn
    /// tail included, with identical sidecar bytes.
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

/// Unused generator variants would hide a gap in the laws.
#[test]
fn every_item_kind_is_generated() {
    let _ = |item: Item| match item {
        Item::Fact(_)
        | Item::Alias(..)
        | Item::Respaced(_)
        | Item::SeqForm(_)
        | Item::ExtraKeys(_)
        | Item::Mood(..)
        | Item::MoodWide(..)
        | Item::Rating(..)
        | Item::Ratio(..)
        | Item::DupKey(..)
        | Item::SetForm(..)
        | Item::MetaC(..)
        | Item::BadTimestamp(_)
        | Item::BadSource(_)
        | Item::Untagged(_)
        | Item::WrongEntity
        | Item::Garbage
        | Item::Blank => {}
    };
}
