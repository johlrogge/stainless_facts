//! The value index (AVET, ADR-006): unit tests and laws.

use super::{append, extended, file_len, pos, write_lines, Wide, BIG, TS};
use crate::index::sidecar::fnv1a64;
use crate::index::{
    Holder, IndexError, InvalidValueReason, Opened, Saved, Staleness, Unusable, Update, ValueIndex,
};
use crate::{Fact, Operation, StreamPosition};
use proptest::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

type Id = u64;

/// `Isrc`, `Score`, `Meta`, `Flag` and `Big` are opted in ([`TAGS`]),
/// `Label` is not. `Mood` is opted in but unknown to `Val`.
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

const TAGS: [&str; 6] = ["Score", "Isrc", "Meta", "Flag", "Big", "Mood"];
const SORTED_TAGS: [&str; 6] = ["Big", "Flag", "Isrc", "Meta", "Mood", "Score"];

type Index = ValueIndex<Id>;
type F = Fact<Id, Val, String>;
type Row = (Id, bool, Vec<StreamPosition>);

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
    Index::build(path, TAGS).unwrap()
}

fn row(h: Holder<'_, Id>) -> Row {
    (*h.entity, h.live, h.positions.to_vec())
}

fn history<T: Serialize + ?Sized>(index: &Index, tag: &str, value: &T) -> Vec<Row> {
    index.history(tag, value).unwrap().map(row).collect()
}

fn live<T: Serialize + ?Sized>(index: &Index, tag: &str, value: &T) -> Vec<Row> {
    index.holders(tag, value).unwrap().map(row).collect()
}

/// A canonical value as something that serializes to it.
fn json(key: &str) -> Box<RawValue> {
    RawValue::from_string(key.to_owned()).unwrap()
}

/// Every tag with values, sorted by tag, with every value (as canonical
/// JSON, in first-appearance order) and its holders, through the public
/// API.
type Observed = Vec<(String, Vec<(String, Vec<Row>)>)>;

fn observed(index: &Index) -> Observed {
    index
        .tags()
        .filter_map(|tag| {
            let values: Vec<(String, Vec<Row>)> = index
                .values(tag)
                .unwrap()
                .map(|key| (key.to_owned(), history(index, tag, &*json(key))))
                .collect();
            (!values.is_empty()).then(|| (tag.to_owned(), values))
        })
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
    assert!(history(&index, "Isrc", "nobody").is_empty());
    assert!(history(&index, "Flag", &()).is_empty());
    assert_eq!(index.indexed(), 10);
    assert!(index.skipped().is_empty());
    assert_eq!(index.end(), file_len(&path));
}

#[test]
fn one_value_written_differently_is_one_value() {
    let lines = vec![
        raw_line(1, r#"{"t":"Score","v":7}"#, "Assert"),
        raw_line(1, r#" { "v" : 7.0 , "t" : "Score" } "#, "Retract"),
        raw_line(1, r#"["Score",7e0]"#, "Assert"),
        raw_line(2, r#"{"t":"Meta","v":{"a":1,"b":"é"}}"#, "Assert"),
        raw_line(2, r#"{"t":"Meta","v":{ "b" : "é", "a" : 1 }}"#, "Retract"),
        raw_line(3, r#"{"t":"Flag"}"#, "Assert"),
        raw_line(3, r#"{"t":"Flag","v":null}"#, "Retract"),
        raw_line(4, r#"{"t":"Isrc","v":"US\/1"}"#, "Assert"),
        raw_line(4, r#"{"t":"Score","v":-0}"#, "Assert"),
        raw_line(5, r#"{"t":"Score","v":-0.0}"#, "Assert"),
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
    assert_eq!(
        history(&index, "Flag", &()),
        vec![(3, false, vec![p[5], p[6]])]
    );
    assert_eq!(
        index
            .history_of(&Val::Flag)
            .unwrap()
            .map(row)
            .collect::<Vec<_>>(),
        vec![(3, false, vec![p[5], p[6]])]
    );
    assert_eq!(live(&index, "Isrc", "US/1"), vec![(4, true, vec![p[7]])]);
    assert_eq!(
        live(&index, "Score", &0),
        vec![(4, true, vec![p[8]]), (5, true, vec![p[9]])]
    );
    assert_eq!(
        index.values("Score").unwrap().collect::<Vec<_>>(),
        ["7", "0"]
    );
    assert_eq!(
        index.values("Meta").unwrap().collect::<Vec<_>>(),
        [r#"{"a":1,"b":"é"}"#]
    );
}

#[test]
fn lines_are_classified_by_tag_then_by_value() {
    let lines = vec![
        // 0: opted in, `t` after `v`: indexed.
        raw_line(1, r#"{"v":"US1","t":"Isrc"}"#, "Assert"),
        // 1: opted in, an object with a key twice: skipped.
        raw_line(1, r#"{"t":"Meta","v":{"a":1,"a":2}}"#, "Assert"),
        // 2: opted in, keys besides `t` and `v`: indexed, the keys
        // ignored as serde's adjacently tagged enums do.
        raw_line(
            1,
            r#"{"t":"Isrc","w":{"a":1,"a":2},"v":"US1","n":1e999}"#,
            "Assert",
        ),
        // 3: opted in, a number out of range: skipped.
        raw_line(1, r#"{"t":"Score","v":1e999}"#, "Assert"),
        // 4: not opted in, known: irrelevant.
        line(&assert(1, Val::Label("x".into()))),
        // 5: not opted in, unknown, malformed payload: irrelevant.
        raw_line(1, r#"{"t":"Rating","v":{"a":1,"a":2}}"#, "Assert"),
        // 6: an attribute without a tag: irrelevant.
        raw_line(1, r#""Song""#, "Assert"),
        // 7: an entity of another type: skipped.
        format!("[\"e\",{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 8: not JSON: skipped.
        "junk\n".to_owned(),
        // 9: opted in, a bad timestamp: skipped.
        "[1,{\"t\":\"Isrc\",\"v\":\"US1\"},\"yesterday\",\"bob\",\"Assert\"]\n".to_owned(),
        // 10: not opted in, a bad timestamp: irrelevant.
        "[1,{\"t\":\"Label\",\"v\":\"x\"},\"yesterday\",\"bob\",\"Assert\"]\n".to_owned(),
        // 11: blank.
        " \r\n".to_owned(),
        // 12: wrong arity: skipped.
        format!("[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",\"bob\"]\n"),
        // 13: opted in, a bad operation: skipped.
        format!("[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",\"bob\",\"Maybe\"]\n"),
        // 14: opted in, any provenance: indexed.
        format!("[1,{{\"t\":\"Isrc\",\"v\":\"US1\"}},\"{TS}\",{{\"who\":[1]}},\"Assert\"]\n"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        history(&index, "Isrc", "US1"),
        vec![(1, true, vec![p[0], p[2], p[14]])]
    );
    assert_eq!(index.indexed(), 3);
    assert_eq!(
        index.skipped(),
        &[p[1], p[3], p[7], p[8], p[9], p[12], p[13]]
    );
}

/// serde's adjacently tagged enums ignore keys besides `t` and `v`, so an
/// [`OpenFact`](crate::OpenFact) reader reads such an attribute as known
/// (its `Attr` tries `V` first). An attribute `V` does not know, read as
/// [`UnknownAttribute`](crate::UnknownAttribute), must have no other keys.
#[test]
fn serde_ignores_keys_besides_t_and_v_but_the_unknown_path_does_not() {
    let extra = r#"{"t":"Isrc","v":"US1","by":"tool","x":{"a":1,"a":2},"n":1e999}"#;
    assert_eq!(serde_json::from_str::<Val>(extra).unwrap(), isrc("US1"));
    let open = crate::OpenFact::<Id, Val, String>::from_line(raw_line(1, extra, "Retract").trim())
        .unwrap();
    assert_eq!(open.value(), &crate::Attr::Known(isrc("US1")));
    // A key twice is an error.
    assert!(serde_json::from_str::<Val>(r#"{"t":"Isrc","t":"Isrc","v":"US1"}"#).is_err());
    assert!(serde_json::from_str::<Val>(r#"{"t":"Isrc","v":"US1","v":"US1"}"#).is_err());
    // Unknown to `Val`: no other keys.
    let mood = raw_line(1, r#"{"t":"Mood","v":"calm","by":"tool"}"#, "Assert");
    assert!(crate::OpenFact::<Id, Val, String>::from_line(mood.trim()).is_err());
}

/// With `v` before `t`, serde buffers `v` in a form without `u128`, so a
/// `u128` payload does not decode and an `OpenFact` reader takes the
/// attribute as unknown, its `v` the nearest `f64`. The index keeps the
/// exact digits either way.
#[test]
fn serde_loses_a_wide_integer_written_before_its_tag() {
    let early = format!(r#"{{"t":"Big","v":{BIG}}}"#);
    let late = format!(r#"{{"v":{BIG},"t":"Big"}}"#);
    assert_eq!(serde_json::from_str::<Val>(&early).unwrap(), Val::Big(BIG));
    assert!(serde_json::from_str::<Val>(&late).is_err());
    let open =
        crate::OpenFact::<Id, Val, String>::from_line(raw_line(1, &late, "Assert").trim()).unwrap();
    assert!(matches!(open.value(), crate::Attr::Unknown(_)), "{open:?}");

    let (_dir, path, p) = stream_of(&[raw_line(1, &late, "Assert")]);
    assert_eq!(
        live(&build(&path), "Big", &BIG),
        vec![(1, true, vec![p[0]])]
    );
}

/// A Retract whose attribute has an extra key cancels the value for a
/// reader, so it must for the index too, or `holders` would over-report.
#[test]
fn an_attribute_with_extra_keys_is_the_same_value() {
    let lines = vec![
        line(&assert(1, isrc("US1"))),
        raw_line(1, r#"{"t":"Isrc","v":"US1","by":"tool"}"#, "Retract"),
        raw_line(2, r#"{"by":["tool"],"v":"US1","t":"Isrc"}"#, "Assert"),
        // Unknown to `Val`, so a reader rejects it; the index takes it.
        raw_line(3, r#"{"t":"Mood","v":"calm","by":"tool"}"#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        history(&index, "Isrc", "US1"),
        vec![(1, false, vec![p[0], p[1]]), (2, true, vec![p[2]])]
    );
    assert_eq!(live(&index, "Mood", "calm"), vec![(3, true, vec![p[3]])]);
    assert!(index.skipped().is_empty());
}

#[test]
fn an_attribute_in_sequence_form_is_indexed_like_its_object_form() {
    let lines = vec![
        // 0: opted in: indexed.
        raw_line(1, r#"["Isrc","US1"]"#, "Assert"),
        // 1: the object form of the same value.
        raw_line(1, r#"{"t":"Isrc","v":"US1"}"#, "Retract"),
        // 2: not opted in: irrelevant.
        raw_line(1, r#"["Label","x"]"#, "Assert"),
        // 3: opted in, a bad timestamp: skipped, as for the object form.
        "[1,[\"Isrc\",\"US1\"],\"yesterday\",\"bob\",\"Assert\"]\n".to_owned(),
        // 4: not a pair: irrelevant.
        raw_line(1, r#"["Isrc"]"#, "Assert"),
        // 5: a duplicate `t`: the tag may be opted in, so skipped.
        raw_line(1, r#"{"t":"Isrc","t":"Isrc","v":"US1"}"#, "Assert"),
        // 6: a pair with a value with a key twice: skipped.
        raw_line(1, r#"["Meta",{"a":1,"a":1}]"#, "Assert"),
        // 7: a duplicate `t` of tags that are not opted in: skipped all the
        // same, as the tag cannot be told.
        raw_line(1, r#"{"t":"Label","t":"Rating"}"#, "Assert"),
        // 8: an opted-in pair with a number out of range: skipped.
        raw_line(1, r#"["Score",1e999]"#, "Assert"),
        // 9: the same for a tag that is not opted in: irrelevant.
        raw_line(1, r#"["Label",1e999]"#, "Assert"),
        // 10: not opted in, a bad timestamp: irrelevant.
        "[1,[\"Label\",\"x\"],\"yesterday\",\"bob\",\"Assert\"]\n".to_owned(),
        // 11: `t` twice, one not a string: skipped.
        raw_line(1, r#"{"t":5,"t":"Isrc","v":"US1"}"#, "Assert"),
        // 12: a non-string `t`: not an attribute, irrelevant.
        raw_line(1, r#"{"t":5,"v":"US1"}"#, "Assert"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = build(&path);

    assert_eq!(
        history(&index, "Isrc", "US1"),
        vec![(1, false, vec![p[0], p[1]])]
    );
    assert_eq!(index.indexed(), 2);
    assert_eq!(index.skipped(), &[p[3], p[5], p[6], p[7], p[8], p[11]]);
}

#[test]
fn integers_wider_than_64_bits_are_distinct_values() {
    assert!(BIG as f64 == (BIG + 1) as f64);
    let lines = vec![
        line(&assert(1, Val::Big(BIG))),
        line(&assert(2, Val::Big(BIG + 1))),
        line(&assert(3, Val::Big(u128::MAX))),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let sidecar = Index::sidecar_path(&path);
    let index = build(&path);

    assert_eq!(live(&index, "Big", &BIG), vec![(1, true, vec![p[0]])]);
    assert_eq!(live(&index, "Big", &(BIG + 1)), vec![(2, true, vec![p[1]])]);
    assert_eq!(
        index
            .holders_of(&Val::Big(u128::MAX))
            .unwrap()
            .map(row)
            .collect::<Vec<_>>(),
        vec![(3, true, vec![p[2]])]
    );
    assert_eq!(
        index.values("Big").unwrap().collect::<Vec<_>>(),
        [
            BIG.to_string(),
            (BIG + 1).to_string(),
            u128::MAX.to_string()
        ]
    );

    // Saved and loaded without a rebuild.
    index.save(&sidecar).unwrap();
    assert_eq!(Index::load(&sidecar, TAGS).unwrap(), index);
    let (opened_index, opened) = Index::open_or_build(&path, TAGS).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::NotNeeded } if update == extended(0, 0, false)),
        "{opened:?}"
    );
    assert_eq!(opened_index, index);
}

/// A map whose keys are not strings, which JSON cannot hold.
fn unserializable() -> HashMap<(u8, u8), u8> {
    HashMap::from([((1, 2), 3)])
}

#[test]
fn a_tag_that_is_not_opted_in_is_an_error_not_an_empty_answer() {
    let lines = vec![line(&assert(1, Val::Label("x".into())))];
    let (_dir, path, _) = stream_of(&lines);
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
            .history_of(&Val::Label("x".into()))
            .map(Iterator::count),
    );
    not_indexed(index.values("Label").map(|v| v.count()));
    // Checked before the value.
    not_indexed(
        index
            .holders("Label", &unserializable())
            .map(Iterator::count),
    );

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
fn a_value_without_a_canonical_form_is_an_invalid_value() {
    let lines = vec![line(&assert(1, isrc("US1")))];
    let (_dir, path, _) = stream_of(&lines);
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
    invalid(
        index.holders_of(&unserializable()).map(Iterator::count),
        InvalidValueReason::NotJson,
    );
    // A key twice, a number out of range, nested too deep.
    invalid(
        index
            .holders("Meta", &*json(r#"{"a":1,"a":2}"#))
            .map(Iterator::count),
        InvalidValueReason::DuplicateKey,
    );
    let huge = format!("1{}", "0".repeat(400));
    invalid(
        index.holders("Score", &*json(&huge)).map(Iterator::count),
        InvalidValueReason::OutOfRange,
    );
    let deep = format!("{}{}", "[".repeat(129), "]".repeat(129));
    invalid(
        index.holders("Meta", &*json(&deep)).map(Iterator::count),
        InvalidValueReason::TooDeep,
    );
    // Not an attribute.
    invalid(
        index.holders_of(&5).map(Iterator::count),
        InvalidValueReason::NotAnAttribute,
    );
    invalid(
        index.holders_of("Isrc").map(Iterator::count),
        InvalidValueReason::NotAnAttribute,
    );
    invalid(
        index.history_of(&("Isrc", "US1", 3)).map(Iterator::count),
        InvalidValueReason::NotAnAttribute,
    );
    // A whole attribute in sequence form is one.
    assert_eq!(index.holders_of(&("Isrc", "US1")).unwrap().count(), 1);
    let error = index.holders_of(&5).map(Iterator::count).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Value cannot be looked up: not an attribute: an object with a string `t`, \
         or a pair `[tag, v]` with a string tag"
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
    let lines = vec![raw_line(1, r#"{"t":"Mood","v":null}"#, "Assert")];
    let (_dir, path, _) = stream_of(&lines);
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
    assert_eq!(index.tags().len(), 2);
    assert_eq!(
        index.values("Isrc").unwrap().collect::<Vec<_>>(),
        [r#""b""#, r#""a""#]
    );
    // Same tags in another order and with duplicates: the same index.
    assert_eq!(index, Index::build(&path, ["Isrc", "Score"]).unwrap());
    // Other tags: another index, also when they add nothing.
    assert_ne!(index, Index::build(&path, ["Isrc"]).unwrap());
    // No tags: nothing indexed, everything irrelevant.
    let none = Index::build(&path, [] as [&str; 0]).unwrap();
    assert_eq!(none.tags().len(), 0);
    assert_eq!(none.indexed(), 0);
    assert!(none.skipped().is_empty());
    assert_eq!(none.end(), file_len(&path));
    // Owned strings work too.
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
            "tags": SORTED_TAGS,
            "canon_version": 1,
            "canon": crate::index::canon::probe(),
            "end": end,
            "anchor": {"len": end, "fnv1a64": fnv1a64(&bytes)},
            "indexed": 3,
            "skipped": [o(2)],
            "entries": [
                ["Isrc", [["US1", [[2, true, [0]]]]]],
                ["Score", [[7, [[1, false, [o(1), o(3)]]]]]],
            ],
        })
    );
    let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 11);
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
    assert_eq!(
        std::fs::read(&sidecar).unwrap(),
        index.sidecar_bytes().unwrap()
    );
    let resaved = dir.path().join("resaved.avet");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        std::fs::read(&sidecar).unwrap()
    );
}

/// A stream for the golden sidecar test: a string value on two entities,
/// a float that equals an integer and its retract, CRLF, a junk line, a
/// blank line, a tag that is not opted in, an object value with keys out of
/// order and escapes, an integer wider than 64 bits, a unit attribute, and
/// a torn tail.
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
    r#"[5,{"t":"Isrc","v":"US1"},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[6,{"t":"Flag"},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[7,{"t":"Isrc","v":"#,
);

/// The end of the complete lines of [`GOLDEN_STREAM`].
const GOLDEN_END: usize = 565;

/// The exact sidecar bytes for [`GOLDEN_STREAM`]. Pinned so that a change
/// of the sidecar code or of the canonical encoding cannot change the file
/// format.
fn golden_sidecar() -> String {
    format!(
        concat!(
            r#"{{"format":"stainless-facts/value-index","version":1,"#,
            r#""entity_type":"{}","tags":["Big","Flag","Isrc","Meta","Mood","Score"],"#,
            r#""canon_version":1,"canon":"[1,0,0,100,0.00000015,0.1,-2500,123456789012345678901234567890,"#,
            r#"1000000000000000000000,\"é\\\"\\\\\\n\\u0001😀/\","#,
            r#"{{\" \":[],\"a\":{{}},\"b\":[true,false,null]}}]","#,
            r#""end":565,"anchor":{{"len":565,"fnv1a64":7705838141835522241}},"#,
            r#""indexed":7,"skipped":[134],"#,
            r#""entries":[["Isrc",[["US1",[[2,true,[0]],[5,true,[445]]]]]],"#,
            r#"["Score",[[7,[[1,false,[67,282]]]]]],"#,
            r#"["Meta",[[{{"a":1,"b":"é\""}},[[3,true,[204]]]]]],"#,
            r#"["Big",[[340282366920938463463374607431768211455,[[4,true,[347]]]]]],"#,
            r#"["Flag",[[null,[[6,true,[510]]]]]]]}}"#,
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
        7_705_838_141_835_522_241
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

    let loaded = Index::load(&sidecar, TAGS).unwrap();
    let resaved = dir.path().join("resaved.avet");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        golden_sidecar().into_bytes()
    );
}

/// Edit the saved sidecar's JSON with `edit` and load it for `tags`.
fn load_edited_for<'a>(
    tags: impl IntoIterator<Item = &'a str>,
    edit: impl FnOnce(&mut serde_json::Value),
) -> Result<Index, IndexError> {
    let (_dir, path, _) = mixed_stream();
    let index = build(&path);
    let mut json: serde_json::Value =
        serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
    edit(&mut json);
    let sidecar = Index::sidecar_path(&path);
    std::fs::write(&sidecar, json.to_string()).unwrap();
    Index::load(&sidecar, tags)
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
fn load_rejects_other_tags_or_another_canonical_encoding() {
    assert_header_mismatch(
        load_edited_for(["Isrc"], |_| {}),
        "tags",
        r#"["Big","Flag","Isrc","Meta","Mood","Score"]"#,
        r#"["Isrc"]"#,
    );
    assert_header_mismatch(
        load_edited(|j| j["tags"] = serde_json::json!(["Isrc", "Score"])),
        "tags",
        r#"["Isrc","Score"]"#,
        r#"["Big","Flag","Isrc","Meta","Mood","Score"]"#,
    );
    // Unsorted in the file: not what this crate writes.
    assert_header_mismatch(
        load_edited(|j| j["tags"] = serde_json::json!(TAGS)),
        "tags",
        r#"["Score","Isrc","Meta","Flag","Big","Mood"]"#,
        r#"["Big","Flag","Isrc","Meta","Mood","Score"]"#,
    );
    // A build whose numbers come out differently.
    let other = crate::index::canon::probe().replace("0.00000015", "1.5e-7");
    assert_header_mismatch(
        load_edited(|j| j["canon"] = other.clone().into()),
        "canon",
        &other,
        &crate::index::canon::probe(),
    );
    // Another version of the encoding, even with the same probe.
    assert_header_mismatch(
        load_edited(|j| j["canon_version"] = 2.into()),
        "canon_version",
        "2",
        "1",
    );
    assert_header_mismatch(
        load_edited(|j| j["canon_version"] = "1".into()),
        "canon_version",
        r#""1""#,
        "1",
    );
    // Order and duplicates of the tags asked for do not matter.
    let shuffled = load_edited_for(
        ["Mood", "Big", "Big", "Score", "Isrc", "Meta", "Flag"],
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
    for field in ["entity_type", "tags", "canon_version", "canon"] {
        let missing = load_edited(|j| {
            j.as_object_mut().unwrap().remove(field);
        });
        assert!(
            matches!(missing, Err(IndexError::NotAnIndex)),
            "{field}: {missing:?}"
        );
    }
    let reverse = load_edited(|j| j["format"] = "stainless-facts/reverse-index".into());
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
    assert_inconsistent("tag is not opted in", |j| {
        j["entries"][0][0] = "Label".into();
    });
    assert_inconsistent("tag listed twice", |j| {
        let entries = j["entries"].as_array_mut().unwrap();
        let first = entries[0].clone();
        entries.push(first);
    });
    assert_inconsistent("value is not canonical", |j| {
        j["entries"][1][1][0][0] = serde_json::json!(7.0);
    });
    assert_inconsistent("value listed twice under one tag", |j| {
        let values = j["entries"][0][1].as_array_mut().unwrap();
        let first = values[0].clone();
        values.push(first);
    });
    let duplicate = load_edited(|j| {
        let holders = j["entries"][0][1][0][1].as_array_mut().unwrap();
        let first = holders[0].clone();
        holders.push(first);
    });
    assert!(
        matches!(duplicate, Err(IndexError::DuplicateEntity)),
        "{duplicate:?}"
    );
    assert_inconsistent("empty value list", |j| {
        j["entries"][0][1] = serde_json::json!([]);
    });
    assert_inconsistent("empty holder list", |j| {
        j["entries"][0][1][0][1] = serde_json::json!([]);
    });
    assert_inconsistent("empty positions list", |j| {
        j["entries"][0][1][0][1][0][2] = serde_json::json!([]);
    });
    assert_inconsistent("positions not strictly ascending", |j| {
        j["entries"][1][1][0][1][0][2]
            .as_array_mut()
            .unwrap()
            .reverse();
    });
    assert_inconsistent("position at or past end", |j| {
        let end = j["end"].clone();
        j["entries"][0][1][0][1][0][2] = serde_json::json!([end]);
    });
    assert_inconsistent("position under two holders", |j| {
        j["entries"][0][1][0][1][0][2] = j["entries"][1][1][0][1][0][2].clone();
        j["indexed"] = 4.into();
    });
    assert_inconsistent("indexed does not match the number of positions", |j| {
        j["indexed"] = 4.into();
    });
    assert_inconsistent("skipped position is also indexed", |j| {
        j["skipped"] = serde_json::json!([0]);
    });
    let bad_body = load_edited(|j| j["entries"][0][1][0][1][0][1] = "yes".into());
    assert!(matches!(bad_body, Err(IndexError::Json(_))), "{bad_body:?}");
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
    assert_eq!(
        std::fs::read(&sidecar).unwrap(),
        index.sidecar_bytes().unwrap()
    );
}

#[test]
fn open_or_build_rebuilds_for_another_tag_set_or_canonical_encoding() {
    let (_dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let built = build(&path);
    built.save(&sidecar).unwrap();

    let (index, opened) = Index::open_or_build(&path, ["Isrc"]).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::HeaderMismatch { field: "tags", .. }),
                save: Saved::Written
            }
        ),
        "{opened:?}"
    );
    assert_eq!(index, Index::build(&path, ["Isrc"]).unwrap());
    assert_eq!(Index::load(&sidecar, ["Isrc"]).unwrap(), index);

    let mut json: serde_json::Value =
        serde_json::from_slice(&built.sidecar_bytes().unwrap()).unwrap();
    json["canon"] = "[]".into();
    std::fs::write(&sidecar, json.to_string()).unwrap();
    let (index, opened) = Index::open_or_build(&path, TAGS).unwrap();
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
    let (index, opened) = Index::open_or_build(&path, TAGS).unwrap();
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
fn load_as_wide(stream: &Path) -> ValueIndex<Wide> {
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
    ValueIndex::<Wide>::load(&sidecar, TAGS).unwrap()
}

/// A skipped line that now classifies is reported as
/// [`Staleness::SchemaChanged`], not as an entity type change: other
/// changes (a relaxed encoding, a chrono or `Operation` that reads more)
/// can do that too.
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
    assert_eq!(wide, ValueIndex::<Wide>::build(&path, TAGS).unwrap());
    let holders: Vec<Wide> = wide
        .holders("Isrc", "US1")
        .unwrap()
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
    assert_eq!(wide, ValueIndex::<Wide>::build(&path, TAGS).unwrap());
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
    /// An opted-in attribute `Val` does not know.
    Mood(Id, u8, Operation),
    /// An attribute that is not opted in, unknown to `Val`.
    Other(Id),
    /// An opted-in attribute whose value has a key twice.
    DupKey(Id),
    /// The same fact with keys besides `t` and `v`, which are ignored.
    ExtraKeys(F),
    /// An opted-in attribute with a timestamp that does not decode.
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

/// The canonical value of `value`, worked out without the canonical
/// encoder: serde_json's `Value` writes its keys sorted, and these values
/// hold no floats and no integers wider than 64 bits but `Big`'s.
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
            Item::Other(e) => {
                format!("[{e},{{\"t\":\"Rating\",\"v\":5}},\"{TS}\",\"bob\",\"Assert\"]")
            }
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
        1 => id().prop_map(Item::Other),
        1 => id().prop_map(Item::DupKey),
        2 => fact().prop_map(Item::ExtraKeys),
        1 => id().prop_map(Item::BadTimestamp),
        1 => id().prop_map(Item::Untagged),
        1 => Just(Item::WrongEntity),
        1 => Just(Item::Garbage),
        1 => Just(Item::Blank),
    ]
}

/// Lines (each with a CRLF flag), and an optional torn tail: an opted-in
/// line cut short before its newline.
type Stream = (Vec<(Item, bool)>, Option<(Id, usize)>);

fn stream(max_lines: usize) -> impl Strategy<Value = Stream> {
    (
        prop::collection::vec((item(), any::<bool>()), 0..max_lines),
        prop::option::of((id(), any::<usize>())),
    )
}

/// What an index of a stream must hold, worked out from its items alone.
#[derive(Debug, PartialEq)]
struct Model {
    /// Tags in first-appearance order.
    tags: Observed,
    skipped: Vec<StreamPosition>,
    indexed: u64,
    end: StreamPosition,
}

impl Model {
    /// The naive fold: group by (tag, value, entity), positions in log
    /// order, live iff the last line is an Assert.
    fn add(&mut self, at: StreamPosition, entity: Id, (tag, key): (String, String), op: Operation) {
        if !TAGS.contains(&tag.as_str()) {
            return;
        }
        self.indexed += 1;
        let t = match self.tags.iter().position(|(t, _)| *t == tag) {
            Some(t) => t,
            None => {
                self.tags.push((tag, Vec::new()));
                self.tags.len() - 1
            }
        };
        let values = &mut self.tags[t].1;
        let v = match values.iter().position(|(k, _)| *k == key) {
            Some(v) => v,
            None => {
                values.push((key, Vec::new()));
                values.len() - 1
            }
        };
        let rows = &mut values[v].1;
        let is_live = op == Operation::Assert;
        match rows.iter_mut().find(|(e, ..)| *e == entity) {
            Some(row) => {
                row.1 = is_live;
                row.2.push(at);
            }
            None => rows.push((entity, is_live, vec![at])),
        }
    }

    /// As [`observed`] lists it: sorted by tag.
    fn sorted(&self) -> Observed {
        let mut tags = self.tags.clone();
        tags.sort_by(|a, b| a.0.cmp(&b.0));
        tags
    }

    fn tag_order(&self) -> Vec<String> {
        self.tags.iter().map(|(t, _)| t.clone()).collect()
    }

    /// The live holders of `key` under `tag`.
    fn live(&self, tag: &str, key: &str) -> Vec<Row> {
        self.tags
            .iter()
            .filter(|(t, _)| t == tag)
            .flat_map(|(_, values)| values.iter().filter(|(k, _)| k == key))
            .flat_map(|(_, rows)| rows.iter().filter(|r| r.1).cloned())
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
            Item::Other(_) | Item::Untagged(_) | Item::Blank => {}
            Item::DupKey(_) | Item::BadTimestamp(_) | Item::WrongEntity | Item::Garbage => {
                model.skipped.push(at)
            }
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

/// Every value the generators can produce, plus one they never do.
fn all_values() -> Vec<Val> {
    let mut values: Vec<Val> = ["US1", "GB2", "é/x", "none"].map(isrc).to_vec();
    values.extend((0..4).map(Val::Score));
    for a in 0..2 {
        for b in ["", "é\""] {
            values.push(Val::Meta { a, b: b.to_owned() });
        }
    }
    values.push(Val::Flag);
    values.extend((0..3).map(|n| Val::Big(BIG + n)));
    values
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Build equals the naive fold, and holders are its live part, by tag
    /// and value and by whole attribute.
    #[test]
    fn build_equals_the_naive_fold(s in stream(30)) {
        let (bytes, model) = render(&s);
        let (_dir, path) = temp_stream(&bytes);

        let index = build(&path);

        prop_assert_eq!(observed(&index), model.sorted());
        prop_assert_eq!(tag_order(&index), model.tag_order());
        prop_assert_eq!(index.skipped(), model.skipped.as_slice());
        prop_assert_eq!(index.indexed(), model.indexed);
        prop_assert_eq!(index.end(), model.end);
        for value in all_values() {
            let (tag, key) = model_key(&value);
            let want = model.live(&tag, &key);
            prop_assert_eq!(&live(&index, &tag, &*json(&key)), &want, "{:?}", value);
            let by_attr: Vec<Row> = index.holders_of(&value).unwrap().map(row).collect();
            prop_assert_eq!(&by_attr, &want, "{:?}", value);
        }
        for level in 0..3 {
            let key = format!("{{\"level\":{level}}}");
            let mood: Vec<Row> = index
                .holders("Mood", &serde_json::json!({"level": level}))
                .unwrap()
                .map(row)
                .collect();
            prop_assert_eq!(mood, model.live("Mood", &key));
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

        let loaded = Index::load(&sidecar, TAGS).unwrap();
        prop_assert_eq!(&loaded, &index);
        let resaved = dir.path().join("resaved.avet");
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

        let mut loaded = Index::load(&sidecar, TAGS).unwrap();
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

        let (index, opened) = Index::open_or_build(&path, TAGS).unwrap();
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
    /// An opted-in attribute `Val` does not know; with an extra key if set
    /// (which a reader rejects).
    Mood(Id, u8, Operation, bool),
    /// An attribute that is neither known nor opted in.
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
        1 => (id(), 0..2u8, op()).prop_map(|(e, s, op)| ReaderItem::Rating(e, s, op)),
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
    /// with a [`LiveSet`](crate::LiveSet) per entity, and the live values of
    /// the opted-in tags are exactly what `holders` gives. The index skips
    /// none of the lines the reader accepts.
    #[test]
    fn holders_agree_with_a_live_set_fold_of_an_open_fact_reader(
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
        let mut want = std::collections::BTreeSet::new();
        for (entity, set) in &sets {
            for live in set.iter() {
                let (tag, key) = reader_key(&live.value);
                if TAGS.contains(&tag.as_str()) {
                    want.insert((tag, key, *entity));
                }
            }
        }
        let mut got = std::collections::BTreeSet::new();
        for tag in index.tags() {
            for key in index.values(tag).unwrap() {
                for holder in index.holders(tag, &*json(key)).unwrap() {
                    got.insert((tag.to_owned(), key.to_owned(), *holder.entity));
                }
            }
        }
        prop_assert_eq!(got, want);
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
