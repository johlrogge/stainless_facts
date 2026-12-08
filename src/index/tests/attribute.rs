//! The attribute index (AEVT, ADR-006): unit tests and laws.

use super::{append, extended, file_len, pos, write_lines, Wide, BIG, TS};
use crate::index::sidecar::fnv1a64;
use crate::index::{
    AttributeIndex, Holding, IndexError, Opened, Saved, Staleness, Unusable, Update,
};
use crate::{Fact, Operation, StreamPosition};
use proptest::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};

type Id = u64;

/// The value type of these tests. `Mood` and `Rating` are attributes it
/// does not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum Val {
    Isrc(String),
    Score(u32),
    Meta { a: u8, b: String },
    Flag,
    Big(u128),
    Label(String),
}

type Index = AttributeIndex<Id>;
type F = Fact<Id, Val, String>;
/// An entity, its live values (canonical JSON) and its positions.
type Row = (Id, Vec<String>, Vec<StreamPosition>);

fn f(entity: Id, value: Val, op: Operation) -> F {
    Fact::new(entity, value, TS.parse().unwrap(), "alice".to_owned(), op)
}

fn assert(entity: Id, value: Val) -> F {
    f(entity, value, Operation::Assert)
}

fn retract(entity: Id, value: Val) -> F {
    f(entity, value, Operation::Retract)
}

fn line(fact: &F) -> String {
    format!("{}\n", fact.to_line().unwrap())
}

/// A line with the attribute given as raw JSON text.
fn raw_line(entity: Id, attr: &str, op: &str) -> String {
    format!("[{entity},{attr},\"{TS}\",\"bob\",\"{op}\"]\n")
}

fn isrc(s: &str) -> Val {
    Val::Isrc(s.to_owned())
}

fn build(path: &Path) -> Index {
    Index::build(path).unwrap()
}

/// `h` as a row, its live values read through `live_values`; checks that
/// `live` and `has` agree with them.
fn row(index: &Index, tag: &str, h: Holding<'_, Id>) -> Row {
    let live: Vec<String> = index
        .live_values(tag, h.entity)
        .map(str::to_owned)
        .collect();
    assert_eq!(h.live, !live.is_empty(), "{tag} {}", h.entity);
    assert_eq!(index.has(tag, h.entity), h.live, "{tag} {}", h.entity);
    (*h.entity, live, h.positions.to_vec())
}

fn history(index: &Index, tag: &str) -> Vec<Row> {
    index.history(tag).map(|h| row(index, tag, h)).collect()
}

fn live(index: &Index, tag: &str) -> Vec<Row> {
    index
        .entities_with(tag)
        .map(|h| row(index, tag, h))
        .collect()
}

fn keys(keys: &[&str]) -> Vec<String> {
    keys.iter().map(|&k| k.to_owned()).collect()
}

/// Every tag in first-appearance order with every entity seen with it, in
/// first-appearance order, through the public API.
type Observed = Vec<(String, Vec<Row>)>;

fn observed(index: &Index) -> Observed {
    index
        .tags()
        .map(|tag| (tag.to_owned(), history(index, tag)))
        .collect()
}

/// Write `lines` to `facts.stream` in a fresh directory.
fn stream_of(lines: &[String]) -> (tempfile::TempDir, PathBuf, Vec<StreamPosition>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let starts = write_lines(&path, &refs);
    (dir, path, starts)
}

// ----------------------------------------------------------------------
// Building and querying
// ----------------------------------------------------------------------

#[test]
fn build_lists_each_entitys_live_values_and_positions_per_attribute() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        line(&assert(2, Val::Score(7))),
        // A second value of the same attribute on the same entity.
        line(&assert(1, isrc("GB2"))),
        line(&retract(1, isrc("US1"))),
        // Redundant re-assert: no change to the live values.
        line(&assert(1, isrc("GB2"))),
        // Unknown to `Val`: indexed all the same.
        raw_line(3, r#"{"t":"Mood","v":"calm"}"#, "Assert"),
        // A retract of a value that is not live: recorded, nothing else.
        line(&retract(2, Val::Score(8))),
        // Only retracts: listed, never live.
        line(&retract(9, isrc("US1"))),
        // Retract, then assert again: live again, now after GB2.
        line(&assert(1, isrc("US1"))),
        line(&assert(2, Val::Label("x".into()))),
        line(&retract(2, Val::Score(7))),
    ];
    let (_dir, path, p) = stream_of(&lines);

    let index = build(&path);

    assert_eq!(
        index.tags().collect::<Vec<_>>(),
        ["Isrc", "Score", "Mood", "Label"]
    );
    assert_eq!(index.tags().len(), 4);
    assert_eq!(
        history(&index, "Isrc"),
        vec![
            (
                1,
                keys(&[r#""GB2""#, r#""US1""#]),
                vec![p[0], p[2], p[3], p[4], p[8]]
            ),
            (9, vec![], vec![p[7]]),
        ]
    );
    assert_eq!(
        live(&index, "Isrc"),
        vec![(
            1,
            keys(&[r#""GB2""#, r#""US1""#]),
            vec![p[0], p[2], p[3], p[4], p[8]]
        )]
    );
    assert_eq!(
        history(&index, "Score"),
        vec![(2, vec![], vec![p[1], p[6], p[10]])]
    );
    assert!(live(&index, "Score").is_empty());
    assert_eq!(
        live(&index, "Mood"),
        vec![(3, keys(&[r#""calm""#]), vec![p[5]])]
    );
    assert_eq!(
        live(&index, "Label"),
        vec![(2, keys(&[r#""x""#]), vec![p[9]])]
    );
    // A tag that never appeared is simply empty: every tag is indexed.
    assert!(history(&index, "Flag").is_empty());
    assert!(!index.has("Flag", &1));
    assert_eq!(index.live_values("Flag", &1).len(), 0);
    assert_eq!(index.live_values("Isrc", &404).len(), 0);
    assert_eq!(index.indexed(), 11);
    assert!(index.skipped().is_empty());
    assert_eq!(index.end(), file_len(&path));
}

#[test]
fn attributes_of_lists_the_tags_an_entity_has_now() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        line(&assert(1, Val::Score(7))),
        raw_line(1, r#"{"t":"Mood","v":"calm"}"#, "Assert"),
        line(&assert(2, Val::Score(1))),
        line(&retract(1, Val::Score(7))),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        index.attributes_of(&1).collect::<Vec<_>>(),
        ["Isrc", "Mood"]
    );
    assert_eq!(index.attributes_of(&2).collect::<Vec<_>>(), ["Score"]);
    assert_eq!(index.attributes_of(&3).count(), 0);
    assert!(index.has("Isrc", &1));
    assert!(!index.has("Score", &1));
    assert!(index.has("Score", &2));
}

/// Live values are in the log order of the Assert that made each live, not
/// in timestamp order: a backdated Assert comes last here, but first in a
/// `LiveSet`, which sorts by the timestamp of the first Assert.
#[test]
fn live_values_are_in_log_order_not_timestamp_order() {
    let lines = vec![
        format!("[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        "[1,{\"t\":\"Isrc\",\"v\":\"GB2\"},\"2020-01-01T00:00:00Z\",\"bob\",\"Assert\"]\n"
            .to_owned(),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let index = build(&path);
    assert_eq!(
        index.live_values("Isrc", &1).collect::<Vec<_>>(),
        [r#""US1""#, r#""GB2""#]
    );

    let mut set: crate::LiveSet<crate::Attr<Val>, String> = crate::LiveSet::default();
    for line in &lines {
        set.apply(&crate::OpenFact::<Id, Val, String>::from_line(line.trim()).unwrap());
    }
    let by_set: Vec<Val> = set
        .iter()
        .map(|live| match &live.value {
            crate::Attr::Known(v) => v.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(by_set, [isrc("GB2"), isrc("US1")]);
}

#[test]
fn lookups_take_a_borrowed_entity() {
    let lines = vec![
        "[\"a\",{\"t\":\"Isrc\",\"v\":\"US1\"},\"2024-01-15T10:00:00Z\",\"bob\",\"Assert\"]\n"
            .to_owned(),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = AttributeIndex::<String>::build(&path).unwrap();

    assert!(index.has("Isrc", "a"));
    assert_eq!(
        index.live_values("Isrc", "a").collect::<Vec<_>>(),
        [r#""US1""#]
    );
    assert_eq!(index.attributes_of("a").collect::<Vec<_>>(), ["Isrc"]);
    let holders: Vec<(&String, bool, &[StreamPosition])> = index
        .entities_with("Isrc")
        .map(|h| (h.entity, h.live, h.positions))
        .collect();
    assert_eq!(holders, [(&"a".to_owned(), true, &p[..1])]);
}

#[test]
fn one_value_written_differently_is_one_value() {
    let lines = vec![
        raw_line(1, r#"{"t":"Score","v":7}"#, "Assert"),
        raw_line(1, r#" { "v" : 7.0 , "t" : "Score" } "#, "Assert"),
        raw_line(1, r#"["Score",7e0]"#, "Retract"),
        raw_line(2, r#"{"t":"Meta","v":{"a":1,"b":"é"}}"#, "Assert"),
        raw_line(2, r#"{"t":"Meta","v":{ "b" : "é", "a" : 1 }}"#, "Assert"),
        raw_line(3, r#"{"t":"Flag"}"#, "Assert"),
        raw_line(3, r#"{"t":"Flag","v":null}"#, "Retract"),
        raw_line(4, r#"{"t":"Isrc","v":"US\/1"}"#, "Assert"),
        raw_line(4, r#"{"t":"Isrc","v":"US/1","by":"tool"}"#, "Assert"),
        raw_line(5, r#"{"t":"Score","v":-0}"#, "Assert"),
        raw_line(5, r#"{"t":"Score","v":-0.0}"#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        history(&index, "Score"),
        vec![
            (1, vec![], vec![p[0], p[1], p[2]]),
            (5, keys(&["0"]), vec![p[9], p[10]]),
        ]
    );
    assert_eq!(
        live(&index, "Meta"),
        vec![(2, keys(&[r#"{"a":1,"b":"é"}"#]), vec![p[3], p[4]])]
    );
    assert_eq!(history(&index, "Flag"), vec![(3, vec![], vec![p[5], p[6]])]);
    assert_eq!(
        live(&index, "Isrc"),
        vec![(4, keys(&[r#""US/1""#]), vec![p[7], p[8]])]
    );
}

#[test]
fn every_line_that_decodes_is_indexed_and_the_rest_skipped() {
    let lines = vec![
        // 0: `t` after `v`: indexed.
        raw_line(1, r#"{"v":"US1","t":"Isrc"}"#, "Assert"),
        // 1: a value with a key twice: skipped.
        raw_line(1, r#"{"t":"Meta","v":{"a":1,"a":2}}"#, "Assert"),
        // 2: keys besides `t` and `v`: indexed, the keys ignored as serde's
        // adjacently tagged enums do.
        raw_line(
            1,
            r#"{"t":"Isrc","w":{"a":1,"a":2},"v":"US1","n":1e999}"#,
            "Assert",
        ),
        // 3: a number out of range: skipped.
        raw_line(1, r#"{"t":"Score","v":1e999}"#, "Assert"),
        // 4: unknown to `Val`, with a payload `Val` could not read anyway.
        raw_line(1, r#"{"t":"Rating","v":{"stars":5}}"#, "Assert"),
        // 5: an attribute without a tag: skipped.
        raw_line(1, r#""Song""#, "Assert"),
        // 6: an entity of another type: skipped.
        format!("[\"e\",{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 7: not JSON: skipped.
        "junk\n".to_owned(),
        // 8: a bad timestamp: skipped.
        "[1,{\"t\":\"Isrc\",\"v\":\"US1\"},\"yesterday\",\"bob\",\"Assert\"]\n".to_owned(),
        // 9: blank.
        " \r\n".to_owned(),
        // 10: wrong arity: skipped.
        format!("[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",\"bob\"]\n"),
        // 11: a bad operation: skipped.
        format!("[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",\"bob\",\"Maybe\"]\n"),
        // 12: any provenance: indexed.
        format!("[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",{{\"who\":[1]}},\"Assert\"]\n"),
        // 13: the sequence form: indexed like the object form.
        raw_line(1, r#"["Label","x"]"#, "Assert"),
        // 14: `t` twice: skipped.
        raw_line(1, r#"{"t":"Isrc","t":"Isrc","v":"US1"}"#, "Assert"),
        // 15: a non-string `t`: skipped.
        raw_line(1, r#"{"t":5,"v":"US1"}"#, "Assert"),
        // 16: not a pair: skipped.
        raw_line(1, r#"["Isrc"]"#, "Assert"),
        // 17: `v` twice: skipped.
        raw_line(1, r#"{"t":"Isrc","v":"US1","v":"US2"}"#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        history(&index, "Isrc"),
        vec![(1, keys(&[r#""US1""#]), vec![p[0], p[2], p[12]])]
    );
    assert_eq!(
        live(&index, "Rating"),
        vec![(1, keys(&[r#"{"stars":5}"#]), vec![p[4]])]
    );
    assert_eq!(
        live(&index, "Label"),
        vec![(1, keys(&[r#""x""#]), vec![p[13]])]
    );
    assert_eq!(
        index.tags().collect::<Vec<_>>(),
        ["Isrc", "Rating", "Label"]
    );
    assert_eq!(index.indexed(), 5);
    assert_eq!(
        index.skipped(),
        &[p[1], p[3], p[5], p[6], p[7], p[8], p[10], p[11], p[14], p[15], p[16], p[17]]
    );
}

#[test]
fn integers_wider_than_64_bits_are_distinct_live_values() {
    assert!(BIG as f64 == (BIG + 1) as f64);
    let lines = vec![
        line(&assert(1, Val::Big(BIG))),
        line(&assert(1, Val::Big(BIG + 1))),
        line(&retract(1, Val::Big(BIG))),
        line(&assert(2, Val::Big(u128::MAX))),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let sidecar = Index::sidecar_path(&path);
    let index = build(&path);

    assert_eq!(
        live(&index, "Big"),
        vec![
            (1, vec![(BIG + 1).to_string()], vec![p[0], p[1], p[2]]),
            (2, vec![u128::MAX.to_string()], vec![p[3]]),
        ]
    );

    // Saved and loaded without a rebuild.
    index.save(&sidecar).unwrap();
    assert_eq!(Index::load(&sidecar).unwrap(), index);
    let (opened_index, opened) = Index::open_or_build(&path).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::NotNeeded } if update == extended(0, 0, false)),
        "{opened:?}"
    );
    assert_eq!(opened_index, index);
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
    assert!(index.skipped().is_empty());
}

#[test]
fn update_adds_appended_lines_like_a_build() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let mut index = build(&path);
    append(&path, line(&retract(1, isrc("US1"))).as_bytes());
    append(&path, b"junk\n");
    append(&path, line(&assert(2, Val::Label("x".into()))).as_bytes());

    let update = index.update(&path).unwrap();
    assert_eq!(update, extended(2, 1, true));
    assert_eq!(index, build(&path));
    assert!(live(&index, "Isrc").is_empty());
    assert_eq!(index.tags().collect::<Vec<_>>(), ["Isrc", "Label"]);
}

#[test]
fn debug_output_names_the_index_and_its_entries() {
    let (_dir, path, _) = stream_of(&[line(&assert(1, isrc("US1")))]);
    let debug = format!("{:?}", build(&path));
    assert!(debug.starts_with("AttributeIndex { entries: "), "{debug}");
    assert!(
        debug.contains(r#"("Isrc", [(1, ["\"US1\""], [StreamPosition(0)])])"#),
        "{debug}"
    );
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
            "canon_version": 1,
            "canon": crate::index::canon::probe(),
            "end": end,
            "anchor": {"len": end, "fnv1a64": fnv1a64(&bytes)},
            "indexed": 4,
            "skipped": [o(2)],
            "entries": [
                ["Isrc", [[2, ["US1"], [0]]]],
                ["Score", [[1, [], [o(1), o(3)]]]],
                ["Label", [[3, ["x"], [o(4)]]]],
            ],
        })
    );
    let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 10);
}

#[test]
fn save_and_load_round_trip_with_identical_bytes() {
    let (dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let index = build(&path);
    index.save(&sidecar).unwrap();

    let loaded = Index::load(&sidecar).unwrap();
    assert_eq!(loaded, index);
    assert!(!loaded.0.skipped_verified);
    assert_eq!(
        std::fs::read(&sidecar).unwrap(),
        index.sidecar_bytes().unwrap()
    );
    let resaved = dir.path().join("resaved.aevt");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        std::fs::read(&sidecar).unwrap()
    );
}

/// A stream for the golden sidecar test: two values of one attribute on
/// one entity, a float that equals an integer and its retract, CRLF, a junk
/// line, a blank line, an attribute `Val` does not know, an object value
/// with keys out of order and escapes, an integer wider than 64 bits, an
/// entity with only a retract of a unit attribute, a value retracted and
/// asserted again, and a torn tail.
const GOLDEN_STREAM: &str = concat!(
    r#"[2,{"t":"Isrc","v":"US1"},"2024-01-15T10:00:00Z","alice","Assert"]"#,
    "\n",
    r#"[1,{"v":7.0,"t":"Score"},"2024-01-15T10:00:00Z","alice","Assert"]"#,
    "\r\n",
    "junk\n",
    "\n",
    r#"[1,{"t":"Mood","v":"calm"},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[3,{"t":"Meta","v":{"b":"é\"","a":1}},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[1,{"t":"Score","v":7},"2024-01-15T10:00:00Z","alice","Retract"]"#,
    "\n",
    r#"[2,{"t":"Isrc","v":"GB2"},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[4,{"t":"Big","v":340282366920938463463374607431768211455},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[6,{"t":"Flag"},"2024-01-15T10:00:00Z","bob","Retract"]"#,
    "\n",
    r#"[2,{"t":"Isrc","v":"US1"},"2024-01-15T10:00:00Z","bob","Retract"]"#,
    "\n",
    r#"[2,{"t":"Isrc","v":"US1"},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[7,{"t":"Isrc","v":"#,
);

/// The end of the complete lines of [`GOLDEN_STREAM`].
const GOLDEN_END: usize = 699;

/// The exact sidecar bytes for [`GOLDEN_STREAM`]. Pinned so that a change
/// of the sidecar code or of the canonical encoding cannot change the file
/// format.
fn golden_sidecar() -> String {
    format!(
        concat!(
            r#"{{"format":"stainless-facts/attribute-index","version":1,"#,
            r#""entity_type":"{}","#,
            r#""canon_version":1,"canon":"[1,0,0,100,0.00000015,0.1,-2500,123456789012345678901234567890,"#,
            r#"1000000000000000000000,\"é\\\"\\\\\\n\\u0001😀/\","#,
            r#"{{\" \":[],\"a\":{{}},\"b\":[true,false,null]}}]","#,
            r#""end":699,"anchor":{{"len":699,"fnv1a64":1227361794520259610}},"#,
            r#""indexed":10,"skipped":[134],"#,
            r#""entries":[["Isrc",[[2,["GB2","US1"],[0,349,568,634]]]],"#,
            r#"["Score",[[1,[],[67,284]]]],"#,
            r#"["Mood",[[1,["calm"],[140]]]],"#,
            r#"["Meta",[[3,[{{"a":1,"b":"é\""}}],[206]]]],"#,
            r#"["Big",[[4,[340282366920938463463374607431768211455],[414]]]],"#,
            r#"["Flag",[[6,[],[512]]]]]}}"#,
        ),
        std::any::type_name::<Id>(),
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
    assert_eq!(
        fnv1a64(&GOLDEN_STREAM.as_bytes()[..GOLDEN_END]),
        1_227_361_794_520_259_610
    );
    let written = String::from_utf8(std::fs::read(&sidecar).unwrap()).unwrap();
    assert_eq!(written, golden_sidecar());
    assert_eq!(index.sidecar_bytes().unwrap(), golden_sidecar().as_bytes());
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

/// Edit the saved sidecar's JSON with `edit` and load it.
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
fn load_rejects_another_canonical_encoding() {
    let other = crate::index::canon::probe().replace("0.00000015", "1.5e-7");
    assert_header_mismatch(
        load_edited(|j| j["canon"] = other.clone().into()),
        "canon",
        &other,
        &crate::index::canon::probe(),
    );
    assert_header_mismatch(
        load_edited(|j| j["canon_version"] = 2.into()),
        "canon_version",
        "2",
        "1",
    );
}

#[test]
fn load_rejects_each_kind_of_bad_header() {
    let entity_type = load_edited(|j| j["entity_type"] = "String".into());
    assert!(
        matches!(&entity_type, Err(IndexError::EntityTypeMismatch { found, expected })
            if found == "String" && expected == std::any::type_name::<Id>()),
        "{entity_type:?}"
    );
    for field in ["entity_type", "canon_version", "canon"] {
        let missing = load_edited(|j| {
            j.as_object_mut().unwrap().remove(field);
        });
        assert!(
            matches!(missing, Err(IndexError::NotAnIndex)),
            "{field}: {missing:?}"
        );
    }
    let value = load_edited(|j| j["format"] = "stainless-facts/value-index".into());
    assert!(matches!(value, Err(IndexError::NotAnIndex)), "{value:?}");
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
    let missing = Index::load("/definitely/not/here.aevt");
    assert!(
        matches!(&missing, Err(IndexError::Io(e)) if e.kind() == io::ErrorKind::NotFound),
        "{missing:?}"
    );
}

/// Another index's sidecar is not an attribute index, and an attribute
/// index's sidecar is not a value index, also with matching tags.
#[test]
fn sidecars_of_other_kinds_are_not_loaded() {
    let (_dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    crate::index::ValueIndex::<Id>::build(&path, ["Isrc"])
        .unwrap()
        .save(&sidecar)
        .unwrap();
    assert!(matches!(Index::load(&sidecar), Err(IndexError::NotAnIndex)));
    build(&path).save(&sidecar).unwrap();
    assert!(matches!(
        crate::index::ValueIndex::<Id>::load(&sidecar, ["Isrc"]),
        Err(IndexError::NotAnIndex)
    ));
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
    assert_inconsistent("tag listed twice", |j| {
        let entries = j["entries"].as_array_mut().unwrap();
        let first = entries[0].clone();
        entries.push(first);
    });
    assert_inconsistent("live value is not canonical", |j| {
        j["entries"][2][1][0][1] = serde_json::json!([7.0]);
    });
    assert_inconsistent("live value listed twice", |j| {
        j["entries"][0][1][0][1] = serde_json::json!(["US1", "US1"]);
    });
    let duplicate = load_edited(|j| {
        let entities = j["entries"][0][1].as_array_mut().unwrap();
        let first = entities[0].clone();
        entities.push(first);
    });
    assert!(
        matches!(duplicate, Err(IndexError::DuplicateEntity)),
        "{duplicate:?}"
    );
    assert_inconsistent("empty entity list", |j| {
        j["entries"][0][1] = serde_json::json!([]);
    });
    assert_inconsistent("empty positions list", |j| {
        j["entries"][0][1][0][2] = serde_json::json!([]);
    });
    assert_inconsistent("more live values than positions", |j| {
        j["entries"][0][1][0][1] = serde_json::json!(["US1", "GB2"]);
    });
    assert_inconsistent("positions not strictly ascending", |j| {
        j["entries"][1][1][0][2].as_array_mut().unwrap().reverse();
    });
    assert_inconsistent("position at or past end", |j| {
        let end = j["end"].clone();
        j["entries"][0][1][0][2] = serde_json::json!([end]);
    });
    assert_inconsistent("position under two entries", |j| {
        j["entries"][0][1][0][2] = j["entries"][2][1][0][2].clone();
        j["indexed"] = 3.into();
    });
    assert_inconsistent("indexed does not match the number of positions", |j| {
        j["indexed"] = 5.into();
    });
    assert_inconsistent("skipped position is also indexed", |j| {
        j["skipped"] = serde_json::json!([0]);
    });
    let bad_body = load_edited(|j| j["entries"][0][1][0][1] = "US1".into());
    assert!(matches!(bad_body, Err(IndexError::Json(_))), "{bad_body:?}");
}

#[test]
fn open_or_build_builds_saves_and_then_updates() {
    let (_dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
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
    assert_eq!(Index::load(&sidecar).unwrap(), index);

    let (_, opened) = Index::open_or_build(&path).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::NotNeeded } if update == extended(0, 0, false)),
        "{opened:?}"
    );

    append(&path, line(&assert(4, isrc("US1"))).as_bytes());
    let (index, opened) = Index::open_or_build(&path).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::Written } if update == extended(1, 0, true)),
        "{opened:?}"
    );
    assert_eq!(index, build(&path));
    assert_eq!(
        std::fs::read(&sidecar).unwrap(),
        index.sidecar_bytes().unwrap()
    );
}

#[test]
fn open_or_build_rebuilds_for_another_canonical_encoding() {
    let (_dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let built = build(&path);

    let mut json: serde_json::Value =
        serde_json::from_slice(&built.sidecar_bytes().unwrap()).unwrap();
    json["canon"] = "[]".into();
    std::fs::write(&sidecar, json.to_string()).unwrap();
    let (index, opened) = Index::open_or_build(&path).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::HeaderMismatch { field: "canon", .. }),
                save: Saved::Written
            }
        ),
        "{opened:?}"
    );
    assert_eq!(index, built);
    assert_eq!(
        std::fs::read(&sidecar).unwrap(),
        built.sidecar_bytes().unwrap()
    );

    json["canon"] = crate::index::canon::probe().into();
    json["canon_version"] = 0.into();
    std::fs::write(&sidecar, json.to_string()).unwrap();
    let (index, opened) = Index::open_or_build(&path).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::HeaderMismatch {
                    field: "canon_version",
                    ..
                }),
                save: Saved::Written
            }
        ),
        "{opened:?}"
    );
    assert_eq!(index, built);
}

// ----------------------------------------------------------------------
// Entity type evolution
// ----------------------------------------------------------------------

/// Index `stream` with entity type `u64`, save it, relabel the sidecar as
/// written for [`Wide`] and load it.
fn load_as_wide(stream: &Path) -> AttributeIndex<Wide> {
    let sidecar = Index::sidecar_path(stream);
    build(stream).save(&sidecar).unwrap();
    let text = std::fs::read_to_string(&sidecar).unwrap();
    let field = |name: &str| format!(r#""entity_type":"{name}""#);
    let relabelled = text.replace(
        &field(std::any::type_name::<Id>()),
        &field(std::any::type_name::<Wide>()),
    );
    assert_ne!(relabelled, text);
    std::fs::write(&sidecar, relabelled).unwrap();
    AttributeIndex::<Wide>::load(&sidecar).unwrap()
}

#[test]
fn a_wider_entity_type_rebuilds_with_schema_changed() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        format!("[\"e\",{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        "junk\n".to_owned(),
    ];
    let (_dir, path, p) = stream_of(&lines);
    assert_eq!(build(&path).skipped(), &[p[1], p[2]]);

    let mut wide = load_as_wide(&path);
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
    assert_eq!(wide, AttributeIndex::<Wide>::build(&path).unwrap());
    let holders: Vec<Wide> = wide
        .entities_with("Isrc")
        .map(|h| h.entity.clone())
        .collect();
    assert_eq!(holders, [Wide::Num(1), Wide::Str("e".into())]);
}

#[test]
fn skipped_lines_that_still_fail_are_verified_once_without_a_rebuild() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        "junk\n".to_owned(),
        raw_line(1, r#"{"t":"Meta","v":{"a":1,"a":2}}"#, "Assert"),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let mut wide = load_as_wide(&path);
    assert_eq!(wide.update(&path).unwrap(), extended(0, 0, false));
    assert!(wide.0.skipped_verified);
    assert_eq!(wide, AttributeIndex::<Wide>::build(&path).unwrap());
}

// ----------------------------------------------------------------------
// Laws
// ----------------------------------------------------------------------

const IDS: [Id; 4] = [1, 2, 3, 4];

/// One line of a generated stream.
#[derive(Debug, Clone)]
enum Item {
    /// A fact as `to_line` writes it.
    Fact(F),
    /// The same fact written differently: `v` before `t`, whitespace,
    /// object keys reversed, strings fully escaped, integers as `n.0` and
    /// `"v":null` for a unit attribute.
    Restyled(F),
    /// The same fact with the attribute in sequence form, `[t, v]`.
    SeqForm(F),
    /// An attribute `Val` does not know.
    Mood(Id, u8, Operation),
    /// A value with a key twice.
    DupKey(Id),
    /// The same fact with keys besides `t` and `v`, which are ignored.
    ExtraKeys(F),
    /// A timestamp that does not decode.
    BadTimestamp(Id),
    /// An attribute that is not an object.
    Untagged(Id),
    /// An entity of another type.
    WrongEntity,
    Garbage,
    Blank,
}

/// `s` with every character but ASCII letters and digits as a `\u`
/// escape.
fn escape_all(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            let mut units = [0; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out.push('"');
    out
}

/// `value` written differently but canonically equal.
fn restyle(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Number(n) if n.is_u64() => format!("{}.0", n),
        serde_json::Value::String(s) => escape_all(s),
        serde_json::Value::Object(members) => {
            let members: Vec<String> = members
                .iter()
                .rev()
                .map(|(k, v)| format!(" {} : {} ", escape_all(k), restyle(v)))
                .collect();
            format!("{{ {} }}", members.join(" , "))
        }
        other => other.to_string(),
    }
}

/// The tag and the JSON text of the `v` of `value`, as serde writes them
/// (`null` for a unit attribute).
fn tag_and_v(value: &Val) -> (String, String) {
    if let Val::Big(n) = value {
        return ("Big".to_owned(), n.to_string());
    }
    let json = serde_json::to_value(value).unwrap();
    let tag = json["t"].as_str().unwrap().to_owned();
    let v = json.get("v").cloned().unwrap_or(serde_json::Value::Null);
    (tag, v.to_string())
}

/// The canonical tag and value of `value`, worked out without the
/// canonical encoder: serde_json's `Value` writes its keys sorted, and
/// these values hold no floats and no integers wider than 64 bits but
/// `Big`'s.
fn model_key(value: &Val) -> (String, String) {
    tag_and_v(value)
}

fn op_text(op: Operation) -> &'static str {
    match op {
        Operation::Assert => "Assert",
        Operation::Retract => "Retract",
    }
}

impl Item {
    /// The line without its terminator.
    fn body(&self) -> String {
        match self {
            Item::Fact(fact) => fact.to_line().unwrap(),
            Item::Restyled(fact) => {
                let (tag, v) = tag_and_v(fact.value());
                let v = match fact.value() {
                    Val::Big(_) => v,
                    _ => restyle(&serde_json::from_str(&v).unwrap()),
                };
                format!(
                    "[{}, {{ \"v\" : {v} , \"t\" : {} }} ,\"{TS}\",\"alice\",\"{}\"]",
                    fact.entity(),
                    escape_all(&tag),
                    op_text(fact.operation())
                )
            }
            Item::SeqForm(fact) => {
                let (tag, v) = tag_and_v(fact.value());
                format!(
                    "[{},[\"{tag}\",{v}],\"{TS}\",\"alice\",\"{}\"]",
                    fact.entity(),
                    op_text(fact.operation())
                )
            }
            Item::Mood(e, level, op) => format!(
                "[{e},{{\"t\":\"Mood\",\"v\":{{\"level\":{level}}}}},\"{TS}\",\"bob\",\"{}\"]",
                op_text(*op)
            ),
            Item::DupKey(e) => format!(
                "[{e},{{\"t\":\"Meta\",\"v\":{{\"a\":1,\"a\":1}}}},\"{TS}\",\"bob\",\"Assert\"]"
            ),
            Item::ExtraKeys(fact) => {
                let (tag, v) = tag_and_v(fact.value());
                format!(
                    "[{},{{\"by\":\"tool\",\"t\":\"{tag}\",\"x\":{{\"a\":1,\"a\":[2]}},\"v\":{v},\"n\":1e999}},\"{TS}\",\"alice\",\"{}\"]",
                    fact.entity(),
                    op_text(fact.operation())
                )
            }
            Item::BadTimestamp(e) => {
                format!("[{e},{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"yesterday\",\"bob\",\"Assert\"]")
            }
            Item::Untagged(e) => format!("[{e},\"x\",\"{TS}\",\"bob\",\"Assert\"]"),
            Item::WrongEntity => {
                format!("[\"e\",{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",\"bob\",\"Assert\"]")
            }
            Item::Garbage => "not json".to_owned(),
            Item::Blank => "  ".to_owned(),
        }
    }
}

fn id() -> impl Strategy<Value = Id> {
    prop::sample::select(IDS.to_vec())
}

fn value() -> impl Strategy<Value = Val> {
    prop_oneof![
        3 => prop::sample::select(vec!["US1", "GB2", "é/x"]).prop_map(isrc),
        3 => (0..3u32).prop_map(Val::Score),
        2 => (0..2u8, prop::sample::select(vec!["", "é\""]))
            .prop_map(|(a, b)| Val::Meta { a, b: b.to_owned() }),
        1 => Just(Val::Flag),
        2 => (0..2u128).prop_map(|n| Val::Big(BIG + n)),
        2 => prop::sample::select(vec!["x", "y"]).prop_map(|s| Val::Label(s.to_owned())),
    ]
}

fn op() -> impl Strategy<Value = Operation> {
    prop::bool::weighted(0.65).prop_map(|is_assert| {
        if is_assert {
            Operation::Assert
        } else {
            Operation::Retract
        }
    })
}

fn fact() -> impl Strategy<Value = F> {
    (id(), value(), op()).prop_map(|(e, v, op)| f(e, v, op))
}

fn item() -> impl Strategy<Value = Item> {
    prop_oneof![
        10 => fact().prop_map(Item::Fact),
        3 => fact().prop_map(Item::Restyled),
        2 => fact().prop_map(Item::SeqForm),
        2 => (id(), 0..2u8, op()).prop_map(|(e, l, op)| Item::Mood(e, l, op)),
        1 => id().prop_map(Item::DupKey),
        2 => fact().prop_map(Item::ExtraKeys),
        1 => id().prop_map(Item::BadTimestamp),
        1 => id().prop_map(Item::Untagged),
        1 => Just(Item::WrongEntity),
        1 => Just(Item::Garbage),
        1 => Just(Item::Blank),
    ]
}

/// Lines (each with a CRLF flag), and an optional torn tail: a line cut
/// short before its newline.
type Stream = (Vec<(Item, bool)>, Option<(Id, usize)>);

fn stream(max_lines: usize) -> impl Strategy<Value = Stream> {
    (
        prop::collection::vec((item(), any::<bool>()), 0..max_lines),
        prop::option::of((id(), any::<usize>())),
    )
}

/// The lines of one entity with one attribute: each line's canonical value
/// and operation, and their positions.
#[derive(Debug, PartialEq)]
struct ModelEntry {
    entity: Id,
    lines: Vec<(String, Operation)>,
    positions: Vec<StreamPosition>,
}

impl ModelEntry {
    /// The live values, worked out per value from its own lines alone
    /// (ADR-001): live iff its last line is an Assert, and ordered by the
    /// line that made it live, the first Assert after its last Retract.
    fn live(&self) -> Vec<String> {
        let mut distinct: Vec<&String> = Vec::new();
        for (key, _) in &self.lines {
            if !distinct.contains(&key) {
                distinct.push(key);
            }
        }
        let mut became: Vec<(usize, String)> = Vec::new();
        for key in distinct {
            let mine: Vec<(usize, Operation)> = self
                .lines
                .iter()
                .enumerate()
                .filter(|(_, (k, _))| k == key)
                .map(|(i, (_, op))| (i, *op))
                .collect();
            if mine.last().map(|(_, op)| *op) != Some(Operation::Assert) {
                continue;
            }
            let after = mine
                .iter()
                .rposition(|(_, op)| *op == Operation::Retract)
                .map_or(0, |r| r + 1);
            became.push((mine[after].0, key.clone()));
        }
        became.sort();
        became.into_iter().map(|(_, key)| key).collect()
    }
}

/// What an index of a stream must hold, worked out from its items alone.
#[derive(Debug)]
struct Model {
    /// Tags in first-appearance order, each with its entities in
    /// first-appearance order.
    tags: Vec<(String, Vec<ModelEntry>)>,
    skipped: Vec<StreamPosition>,
    indexed: u64,
    end: StreamPosition,
}

impl Model {
    /// The naive fold: group by (tag, entity), positions in log order.
    fn add(&mut self, at: StreamPosition, entity: Id, (tag, key): (String, String), op: Operation) {
        self.indexed += 1;
        let t = match self.tags.iter().position(|(t, _)| *t == tag) {
            Some(t) => t,
            None => {
                self.tags.push((tag, Vec::new()));
                self.tags.len() - 1
            }
        };
        let entries = &mut self.tags[t].1;
        let e = match entries.iter().position(|e| e.entity == entity) {
            Some(e) => e,
            None => {
                entries.push(ModelEntry {
                    entity,
                    lines: Vec::new(),
                    positions: Vec::new(),
                });
                entries.len() - 1
            }
        };
        entries[e].lines.push((key, op));
        entries[e].positions.push(at);
    }

    fn observed(&self) -> Observed {
        self.tags
            .iter()
            .map(|(tag, entries)| {
                let rows = entries
                    .iter()
                    .map(|e| (e.entity, e.live(), e.positions.clone()))
                    .collect();
                (tag.clone(), rows)
            })
            .collect()
    }
}

/// The stream's bytes and its model.
fn render((lines, torn): &Stream) -> (Vec<u8>, Model) {
    let mut bytes = Vec::new();
    let mut model = Model {
        tags: Vec::new(),
        skipped: Vec::new(),
        indexed: 0,
        end: StreamPosition::START,
    };
    for (item, crlf) in lines {
        let at = pos(bytes.len());
        bytes.extend(item.body().into_bytes());
        bytes.extend_from_slice(if *crlf { b"\r\n" } else { b"\n" });
        match item {
            Item::Fact(fact)
            | Item::Restyled(fact)
            | Item::SeqForm(fact)
            | Item::ExtraKeys(fact) => model.add(
                at,
                *fact.entity(),
                model_key(fact.value()),
                fact.operation(),
            ),
            Item::Mood(e, level, op) => model.add(
                at,
                *e,
                ("Mood".to_owned(), format!("{{\"level\":{level}}}")),
                *op,
            ),
            Item::Blank => {}
            Item::DupKey(_)
            | Item::BadTimestamp(_)
            | Item::Untagged(_)
            | Item::WrongEntity
            | Item::Garbage => model.skipped.push(at),
        }
    }
    model.end = pos(bytes.len());
    if let Some((e, cut)) = torn {
        let body = assert(*e, isrc("US1")).to_line().unwrap();
        bytes.extend_from_slice(&body.as_bytes()[..=cut % body.len()]);
    }
    (bytes, model)
}

fn temp_stream(bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    std::fs::write(&path, bytes).unwrap();
    (dir, path)
}

/// Every tag the generators can produce, plus one they never do.
const ALL_TAGS: [&str; 8] = [
    "Isrc", "Score", "Meta", "Flag", "Big", "Label", "Mood", "Never",
];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Build equals the naive fold; `entities_with`, `has` and
    /// `attributes_of` are its live part.
    #[test]
    fn build_equals_the_naive_fold(s in stream(30)) {
        let (bytes, model) = render(&s);
        let (_dir, path) = temp_stream(&bytes);

        let index = build(&path);

        let want = model.observed();
        prop_assert_eq!(observed(&index), want.clone());
        prop_assert_eq!(index.skipped(), model.skipped.as_slice());
        prop_assert_eq!(index.indexed(), model.indexed);
        prop_assert_eq!(index.end(), model.end);
        for tag in ALL_TAGS {
            let rows = want.iter().find(|(t, _)| t == tag).map_or(&[][..], |(_, r)| r.as_slice());
            let live_rows: Vec<Row> = rows.iter().filter(|r| !r.1.is_empty()).cloned().collect();
            prop_assert_eq!(live(&index, tag), live_rows, "{}", tag);
        }
        for entity in IDS {
            let want_tags: Vec<&str> = want
                .iter()
                .filter(|(_, rows)| rows.iter().any(|r| r.0 == entity && !r.1.is_empty()))
                .map(|(t, _)| t.as_str())
                .collect();
            prop_assert_eq!(index.attributes_of(&entity).collect::<Vec<_>>(), want_tags);
        }
    }

    /// load(save(x)) == x, and saving it again gives the same bytes.
    #[test]
    fn save_load_round_trips_with_stable_bytes(s in stream(30)) {
        let (bytes, _) = render(&s);
        let (dir, path) = temp_stream(&bytes);
        let sidecar = Index::sidecar_path(&path);
        let index = build(&path);
        index.save(&sidecar).unwrap();

        let loaded = Index::load(&sidecar).unwrap();
        prop_assert_eq!(&loaded, &index);
        prop_assert_eq!(observed(&loaded), observed(&index));
        let resaved = dir.path().join("resaved.aevt");
        loaded.save(&resaved).unwrap();
        prop_assert_eq!(std::fs::read(&resaved).unwrap(), std::fs::read(&sidecar).unwrap());
        prop_assert_eq!(std::fs::read(&sidecar).unwrap(), index.sidecar_bytes().unwrap());
    }

    /// A loaded index extends exactly like the one that was saved, without
    /// a rebuild.
    #[test]
    fn a_loaded_index_extends_like_the_saved_one(s in stream(20), more in stream(20)) {
        let (bytes, _) = render(&(s.0, None));
        let (more, _) = render(&more);
        let (_dir, path) = temp_stream(&bytes);
        let sidecar = Index::sidecar_path(&path);
        build(&path).save(&sidecar).unwrap();

        let mut loaded = Index::load(&sidecar).unwrap();
        append(&path, &more);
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
        let (bytes, _) = render(&s);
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
        let (bytes, _) = render(&s);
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

/// `value` with whitespace, object keys reversed and strings fully escaped,
/// but numbers as they are: the same value to any serde reader.
fn respace(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => escape_all(s),
        serde_json::Value::Object(members) => {
            let members: Vec<String> = members
                .iter()
                .rev()
                .map(|(k, v)| format!(" {} :\t{} ", escape_all(k), respace(v)))
                .collect();
            format!("{{ {} }}", members.join(" ,\t"))
        }
        other => other.to_string(),
    }
}

/// One line for the comparison with a real reader.
#[derive(Debug, Clone)]
enum ReaderItem {
    /// A fact as `to_line` writes it.
    Fact(F),
    /// The same fact respaced, `v` before `t`.
    Respaced(F),
    /// The same fact in sequence form.
    SeqForm(F),
    /// The same fact with keys besides `t` and `v`.
    ExtraKeys(F),
    /// An attribute `Val` does not know; with an extra key if set (which a
    /// reader rejects).
    Mood(Id, u8, Operation, bool),
    /// Another attribute `Val` does not know.
    Rating(Id, u8, Operation),
}

impl ReaderItem {
    fn body(&self) -> String {
        let line = |e: Id, attr: String, op: Operation| {
            format!("[{e},{attr},\"{TS}\",\"alice\",\"{}\"]", op_text(op))
        };
        match self {
            ReaderItem::Fact(fact) => fact.to_line().unwrap(),
            ReaderItem::Respaced(fact) => {
                let (tag, v) = tag_and_v(fact.value());
                let tag = escape_all(&tag);
                let attr = match fact.value() {
                    // With `v` before `t`, serde buffers `v` without `u128`
                    // support, so `Val` cannot decode it and the reader
                    // takes it as an unknown attribute whose `v` is the
                    // nearest `f64`; keep `t` first.
                    Val::Big(_) => format!("{{ \"t\" : {tag} ,\t\"v\" : {v} }}"),
                    _ => {
                        let v = respace(&serde_json::from_str(&v).unwrap());
                        format!("{{ \"v\" : {v} , \"t\" : {tag} }}")
                    }
                };
                line(*fact.entity(), attr, fact.operation())
            }
            ReaderItem::SeqForm(fact) => {
                let (tag, v) = tag_and_v(fact.value());
                line(*fact.entity(), format!("[\"{tag}\",{v}]"), fact.operation())
            }
            ReaderItem::ExtraKeys(fact) => {
                let (tag, v) = tag_and_v(fact.value());
                let attr = format!(
                    "{{\"by\":\"tool\",\"t\":\"{tag}\",\"x\":{{\"a\":1,\"a\":[2]}},\"v\":{v},\"n\":1e999}}"
                );
                line(*fact.entity(), attr, fact.operation())
            }
            ReaderItem::Mood(e, level, op, extra) => {
                let by = if *extra { ",\"by\":\"tool\"" } else { "" };
                let attr = format!("{{\"t\":\"Mood\",\"v\":{{\"level\":{level}}}{by}}}");
                line(*e, attr, *op)
            }
            ReaderItem::Rating(e, stars, op) => {
                line(*e, format!("{{\"t\":\"Rating\",\"v\":{stars}}}"), *op)
            }
        }
    }
}

fn reader_item() -> impl Strategy<Value = ReaderItem> {
    prop_oneof![
        6 => fact().prop_map(ReaderItem::Fact),
        3 => fact().prop_map(ReaderItem::Respaced),
        2 => fact().prop_map(ReaderItem::SeqForm),
        3 => fact().prop_map(ReaderItem::ExtraKeys),
        3 => (id(), 0..2u8, op(), prop::bool::weighted(0.3))
            .prop_map(|(e, l, op, extra)| ReaderItem::Mood(e, l, op, extra)),
        2 => (id(), 0..2u8, op()).prop_map(|(e, s, op)| ReaderItem::Rating(e, s, op)),
    ]
}

/// The canonical tag and value of an attribute as a reader decoded it.
fn reader_key(attr: &crate::Attr<Val>) -> (String, String) {
    crate::index::canon::attribute(&serde_json::to_string(attr).unwrap()).unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Against the real reader: decode each line as an
    /// [`OpenFact`](crate::OpenFact), keep the lines it accepts, fold them
    /// with a [`LiveSet`](crate::LiveSet) per entity, and the live values
    /// of every (tag, entity), known attributes and unknown ones alike, are
    /// exactly what `live_values` gives; `has`, `entities_with` and
    /// `attributes_of` agree. The index skips none of the lines the reader
    /// accepts.
    #[test]
    fn live_values_agree_with_a_live_set_fold_of_an_open_fact_reader(
        items in prop::collection::vec(reader_item(), 0..40),
    ) {
        let mut bytes = Vec::new();
        let mut sets: HashMap<Id, crate::LiveSet<crate::Attr<Val>, String>> = HashMap::new();
        for item in &items {
            let body = item.body();
            let Ok(fact) = crate::OpenFact::<Id, Val, String>::from_line(&body) else {
                // The reader rejects it: only an unknown attribute with an
                // extra key, which the index would take.
                prop_assert!(matches!(item, ReaderItem::Mood(.., true)), "{}", body);
                continue;
            };
            sets.entry(*fact.entity()).or_default().apply(&fact);
            bytes.extend(body.into_bytes());
            bytes.push(b'\n');
        }
        let (_dir, path) = temp_stream(&bytes);
        let index = build(&path);

        prop_assert!(index.skipped().is_empty(), "{:?}", index.skipped());
        // Every line has the same timestamp, so the set's first-assert
        // order is log order, the index's order too: compare ordered lists.
        let mut want: BTreeMap<(String, Id), Vec<String>> = BTreeMap::new();
        for (entity, set) in &sets {
            for live in set.iter() {
                let (tag, key) = reader_key(&live.value);
                want.entry((tag, *entity)).or_default().push(key);
            }
        }
        let mut got: BTreeMap<(String, Id), Vec<String>> = BTreeMap::new();
        for tag in index.tags() {
            for holding in index.entities_with(tag) {
                prop_assert!(index.has(tag, holding.entity));
                let keys: Vec<String> = index
                    .live_values(tag, holding.entity)
                    .map(str::to_owned)
                    .collect();
                got.insert((tag.to_owned(), *holding.entity), keys);
            }
        }
        prop_assert_eq!(&got, &want);
        for entity in IDS {
            let tags: BTreeSet<&str> = index.attributes_of(&entity).collect();
            let want_tags: BTreeSet<&str> = want
                .keys()
                .filter(|(_, e)| *e == entity)
                .map(|(t, _)| t.as_str())
                .collect();
            prop_assert_eq!(tags, want_tags);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// build(prefix) + update == build(whole) at every byte split, torn
    /// tail included, with identical sidecar bytes.
    #[test]
    fn update_at_every_byte_split_equals_build(s in stream(8)) {
        let (bytes, _) = render(&s);
        let (_dir, path) = temp_stream(&bytes);
        let full = build(&path);
        let full_bytes = full.sidecar_bytes().unwrap();

        for k in 0..=bytes.len() {
            std::fs::write(&path, &bytes[..k]).unwrap();
            let mut index = build(&path);
            let (indexed_before, skipped_before) = (index.indexed(), index.skipped().len() as u64);
            append(&path, &bytes[k..]);

            match index.update(&path).unwrap() {
                Update::Extended { indexed, skipped, .. } => {
                    prop_assert_eq!(indexed_before + indexed, full.indexed(), "k = {}", k);
                    prop_assert_eq!(skipped_before + skipped, full.skipped().len() as u64, "k = {}", k);
                }
                other => prop_assert!(false, "k = {}: {:?}", k, other),
            }
            prop_assert_eq!(&index, &full, "k = {}", k);
            prop_assert_eq!(index.sidecar_bytes().unwrap(), full_bytes.clone(), "k = {}", k);
        }
    }
}
