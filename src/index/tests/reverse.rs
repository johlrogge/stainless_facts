//! The reverse index (VAET, ADR-006): unit tests and the laws D1–D8.

use super::{append, extended, file_len, pos, write_lines, Wide, BIG, TS};
use crate::index::sidecar::{fnv1a64, ANCHOR_WINDOW};
use crate::index::{
    IndexError, Opened, Referrer, ReverseIndex, Saved, Staleness, Unusable, Update,
};
use crate::io::ReadError;
use crate::{
    rule, Attr, Fact, FactStreamReader, Operation, Owner, PruneFile, RefIndex, RefKind, RefSchema,
    StreamPosition, Verdict,
};
use proptest::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

type Id = u64;

/// `Part` and `PartAt` are component refs sharing the `Part` attribute,
/// `Link` is a plain ref, `MaybeLink` is a plain ref when it holds an id
/// (a ref tag whose value need not be a ref), `At` and `Label` are not
/// refs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum Val {
    Part(Id),
    PartAt(Id, u8),
    Link(Id),
    MaybeLink(Option<Id>),
    At(u64),
    Label(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum RefAttr {
    Part,
    Link,
}

impl crate::SchemaVersion for Val {}
impl RefSchema<Id> for Val {
    type Attr = RefAttr;
    const REF_TAGS: &'static [&'static str] = &["Part", "PartAt", "Link", "MaybeLink"];

    fn ref_target(&self) -> Option<(RefAttr, &Id)> {
        match self {
            Val::Part(id) | Val::PartAt(id, _) => Some((RefAttr::Part, id)),
            Val::Link(id) | Val::MaybeLink(Some(id)) => Some((RefAttr::Link, id)),
            Val::MaybeLink(None) | Val::At(_) | Val::Label(_) => None,
        }
    }

    fn kind(attr: RefAttr) -> RefKind {
        match attr {
            RefAttr::Part => RefKind::Component,
            RefAttr::Link => RefKind::Ref,
        }
    }
}

/// A `Link` target in the evolved schema: a number, or `{"to": id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Target {
    Id(Id),
    To { to: Id },
}

/// [`Val`] after a schema change: `Link` also takes `{"to": id}`. Same
/// tags, same version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum Val2 {
    Part(Id),
    PartAt(Id, u8),
    Link(Target),
    MaybeLink(Option<Id>),
    At(u64),
    Label(String),
}

impl crate::SchemaVersion for Val2 {}
impl RefSchema<Id> for Val2 {
    type Attr = RefAttr;
    const REF_TAGS: &'static [&'static str] = &["Link", "MaybeLink", "Part", "PartAt"];

    fn ref_target(&self) -> Option<(RefAttr, &Id)> {
        match self {
            Val2::Part(id) | Val2::PartAt(id, _) => Some((RefAttr::Part, id)),
            Val2::Link(Target::Id(id) | Target::To { to: id }) | Val2::MaybeLink(Some(id)) => {
                Some((RefAttr::Link, id))
            }
            Val2::MaybeLink(None) | Val2::At(_) | Val2::Label(_) => None,
        }
    }

    fn kind(attr: RefAttr) -> RefKind {
        Val::kind(attr)
    }
}

/// [`Val`] after a schema change that makes some skipped lines irrelevant:
/// `Link` also takes `null`, which is not a ref. Same tags, same version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum Val3 {
    Part(Id),
    PartAt(Id, u8),
    Link(Option<Id>),
    MaybeLink(Option<Id>),
    At(u64),
    Label(String),
}

impl crate::SchemaVersion for Val3 {}
impl RefSchema<Id> for Val3 {
    type Attr = RefAttr;
    const REF_TAGS: &'static [&'static str] = <Val as RefSchema<Id>>::REF_TAGS;

    fn ref_target(&self) -> Option<(RefAttr, &Id)> {
        match self {
            Val3::Part(id) | Val3::PartAt(id, _) => Some((RefAttr::Part, id)),
            Val3::Link(Some(id)) | Val3::MaybeLink(Some(id)) => Some((RefAttr::Link, id)),
            Val3::Link(None) | Val3::MaybeLink(None) | Val3::At(_) | Val3::Label(_) => None,
        }
    }

    fn kind(attr: RefAttr) -> RefKind {
        Val::kind(attr)
    }
}

/// [`Val`] over the wider entity type [`Wide`]: numbers or strings. Same
/// tags, same version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum WideVal {
    Part(Wide),
    PartAt(Wide, u8),
    Link(Wide),
    MaybeLink(Option<Wide>),
    At(u64),
    Label(String),
}

impl crate::SchemaVersion for WideVal {}
impl RefSchema<Wide> for WideVal {
    type Attr = RefAttr;
    const REF_TAGS: &'static [&'static str] = <Val as RefSchema<Id>>::REF_TAGS;

    fn ref_target(&self) -> Option<(RefAttr, &Wide)> {
        match self {
            WideVal::Part(id) | WideVal::PartAt(id, _) => Some((RefAttr::Part, id)),
            WideVal::Link(id) | WideVal::MaybeLink(Some(id)) => Some((RefAttr::Link, id)),
            WideVal::MaybeLink(None) | WideVal::At(_) | WideVal::Label(_) => None,
        }
    }

    fn kind(attr: RefAttr) -> RefKind {
        Val::kind(attr)
    }
}

/// [`Val`] with `REF_TAGS` and `SCHEMA_VERSION` chosen per test.
macro_rules! val_variant {
    ($name:ident, $tags:expr, $version:expr) => {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(transparent)]
        struct $name(Val);

        impl crate::SchemaVersion for $name {
            const SCHEMA_VERSION: u32 = $version;
        }

        impl RefSchema<Id> for $name {
            type Attr = RefAttr;
            const REF_TAGS: &'static [&'static str] = $tags;

            fn ref_target(&self) -> Option<(RefAttr, &Id)> {
                self.0.ref_target()
            }

            fn kind(attr: RefAttr) -> RefKind {
                Val::kind(attr)
            }
        }
    };
}

val_variant!(ValV1, &["Part", "PartAt", "Link", "MaybeLink"], 1);
val_variant!(
    ValMoreTags,
    &["Part", "PartAt", "Link", "MaybeLink", "Section"],
    0
);
val_variant!(
    ValShuffledTags,
    &["MaybeLink", "Link", "PartAt", "Part", "Link"],
    0
);

type Index = ReverseIndex<Id, Val>;
type F = Fact<Id, Val, String>;
type Row = (Id, Val, bool, Vec<StreamPosition>);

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

fn row(r: Referrer<'_, Id, Val>) -> Row {
    (*r.source, r.value.clone(), r.live, r.positions.to_vec())
}

fn history(index: &Index, target: Id) -> Vec<Row> {
    index.ref_history(&target).map(row).collect()
}

fn live(index: &Index, target: Id) -> Vec<Row> {
    index.refs_to(&target).map(row).collect()
}

/// Every target with every referrer, as the index lists them.
fn observed(index: &Index) -> Vec<(Id, Vec<Row>)> {
    index
        .targets()
        .map(|&target| (target, history(index, target)))
        .collect()
}

fn ok_facts(items: Vec<Result<F, ReadError>>) -> Vec<F> {
    items.into_iter().map(Result::unwrap).collect()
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
fn build_lists_each_targets_referrers_with_their_liveness() {
    let lines = vec![
        line(&assert(1, Val::Part(10))),
        line(&assert(1, Val::Label("x".into()))),
        line(&assert(2, Val::Link(10))),
        line(&assert(3, Val::Part(20))),
        line(&retract(1, Val::Part(10))),
        line(&assert(1, Val::PartAt(10, 5))),
        // Redundant re-assert.
        line(&assert(2, Val::Link(10))),
        format!("[1,{{\"t\":\"Mood\",\"v\":\"calm\"}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        // Absent retract: recorded, never live.
        line(&retract(9, Val::Link(10))),
    ];
    let (_dir, path, p) = stream_of(&lines);

    let index = Index::build(&path).unwrap();

    assert_eq!(index.targets().copied().collect::<Vec<_>>(), [10, 20]);
    assert_eq!(index.targets().len(), 2);
    assert_eq!(
        history(&index, 10),
        vec![
            (1, Val::Part(10), false, vec![p[0], p[4]]),
            (2, Val::Link(10), true, vec![p[2], p[6]]),
            (1, Val::PartAt(10, 5), true, vec![p[5]]),
            (9, Val::Link(10), false, vec![p[8]]),
        ]
    );
    assert_eq!(
        live(&index, 10),
        vec![
            (2, Val::Link(10), true, vec![p[2], p[6]]),
            (1, Val::PartAt(10, 5), true, vec![p[5]]),
        ]
    );
    assert_eq!(live(&index, 20), vec![(3, Val::Part(20), true, vec![p[3]])]);
    assert!(history(&index, 1).is_empty());
    assert_eq!(index.indexed(), 7);
    assert!(index.skipped().is_empty());
    assert_eq!(index.end(), file_len(&path));

    let kinds: Vec<(RefAttr, RefKind)> = index.ref_history(&10).map(|r| (r.attr, r.kind)).collect();
    assert_eq!(
        kinds,
        [
            (RefAttr::Part, RefKind::Component),
            (RefAttr::Link, RefKind::Ref),
            (RefAttr::Part, RefKind::Component),
            (RefAttr::Link, RefKind::Ref),
        ]
    );
}

#[test]
fn owner_counts_live_component_sources_once_and_ignores_plain_refs() {
    let facts = [
        assert(1, Val::Part(10)),
        assert(1, Val::PartAt(10, 1)),
        assert(2, Val::Link(10)),
        assert(3, Val::Part(11)),
        assert(4, Val::Part(11)),
        assert(5, Val::Part(12)),
        retract(5, Val::Part(12)),
        assert(6, Val::Link(13)),
    ];
    let lines: Vec<String> = facts.iter().map(line).collect();
    let (_dir, path, _) = stream_of(&lines);
    let index = Index::build(&path).unwrap();

    assert_eq!(index.owner(&10), Owner::One(&1));
    assert_eq!(index.owner(&11), Owner::Conflicted(vec![&3, &4]));
    assert_eq!(index.owner(&12), Owner::Orphan);
    assert_eq!(index.owner(&13), Owner::Orphan);
    assert_eq!(index.owner(&99), Owner::Orphan);

    let mut refs = RefIndex::<Id, Val>::new();
    facts.iter().for_each(|fact| refs.observe(fact));
    for id in [10, 11, 12, 13, 99] {
        assert_eq!(index.owner(&id), refs.owner(&id), "owner of {id}");
    }
}

#[test]
fn lines_are_classified_by_tag_then_by_value() {
    let lines = vec![
        // 0: a ref with `t` after `v`: indexed.
        format!("[1,{{\"v\":10,\"t\":\"Part\"}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 1: a ref tag whose payload does not decode: skipped.
        format!("[1,{{\"t\":\"Link\",\"v\":{{\"to\":10}}}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 2: an unknown, non-ref tag: irrelevant.
        format!("[1,{{\"t\":\"Mood\",\"v\":\"calm\"}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 3: an attribute without a tag: irrelevant.
        format!("[1,\"Song\",\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 4: an entity of another type: skipped.
        format!("[\"e\",{{\"t\":\"Part\",\"v\":10}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 5: not JSON: skipped.
        "junk\n".to_owned(),
        // 6: a ref with a bad timestamp: skipped.
        "[1,{\"t\":\"Part\",\"v\":10},\"yesterday\",\"bob\",\"Assert\"]\n".to_owned(),
        // 7: a known non-ref value: irrelevant.
        line(&assert(1, Val::At(3))),
        // 8: blank.
        " \r\n".to_owned(),
        // 9: wrong arity: skipped.
        format!("[1,{{\"t\":\"Part\",\"v\":10}},\"{TS}\",\"bob\"]\n"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = Index::build(&path).unwrap();

    assert_eq!(
        history(&index, 10),
        vec![(1, Val::Part(10), true, vec![p[0]])]
    );
    assert_eq!(index.indexed(), 1);
    assert_eq!(index.skipped(), &[p[1], p[4], p[5], p[6], p[9]]);
}

#[test]
fn a_ref_tagged_value_that_is_not_a_ref_is_irrelevant() {
    let lines = vec![
        line(&assert(1, Val::MaybeLink(None))),
        line(&assert(1, Val::MaybeLink(Some(10)))),
        line(&retract(2, Val::MaybeLink(None))),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = Index::build(&path).unwrap();

    assert_eq!(index.targets().copied().collect::<Vec<_>>(), [10]);
    assert_eq!(
        history(&index, 10),
        vec![(1, Val::MaybeLink(Some(10)), true, vec![p[1]])]
    );
    assert_eq!(index.indexed(), 1);
    assert!(index.skipped().is_empty());
}

/// A value type over `String` entities, to look up by `&str`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum NamedVal {
    Part(String),
    Name(String),
}

impl crate::SchemaVersion for NamedVal {}
impl RefSchema<String> for NamedVal {
    type Attr = RefAttr;
    const REF_TAGS: &'static [&'static str] = &["Part"];

    fn ref_target(&self) -> Option<(RefAttr, &String)> {
        match self {
            NamedVal::Part(child) => Some((RefAttr::Part, child)),
            NamedVal::Name(_) => None,
        }
    }

    fn kind(attr: RefAttr) -> RefKind {
        Val::kind(attr)
    }
}

#[test]
fn lookups_borrow_the_entity_type() {
    let named = |entity: &str, value: NamedVal| {
        Fact::new(
            entity.to_owned(),
            value,
            TS.parse().unwrap(),
            "alice".to_owned(),
            Operation::Assert,
        )
    };
    let facts = [
        named("parent", NamedVal::Part("child".into())),
        named("child", NamedVal::Name("c".into())),
    ];
    let lines: Vec<String> = facts
        .iter()
        .map(|fact| format!("{}\n", fact.to_line().unwrap()))
        .collect();
    let (_dir, path, _) = stream_of(&lines);
    let index = ReverseIndex::<String, NamedVal>::build(&path).unwrap();
    let parent = "parent".to_owned();

    let child: &str = "child";
    let live: Vec<&String> = index.refs_to(child).map(|r| r.source).collect();
    assert_eq!(live, ["parent"]);
    assert_eq!(index.ref_history(child).count(), 1);
    assert_eq!(index.owner(child), Owner::One(&parent));
    let read = index.read_referrers::<String, str>(&path, child).unwrap();
    assert_eq!(
        read.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
        [facts[0].clone()]
    );
    assert!(index.refs_to("nobody").next().is_none());

    let child = "child".to_owned();
    assert_eq!(index.refs_to(&child).count(), 1);
    assert_eq!(index.ref_history(&child).count(), 1);
    assert_eq!(index.owner(&child), Owner::One(&parent));
    assert_eq!(
        index
            .read_referrers::<String, _>(&path, &child)
            .unwrap()
            .len(),
        1
    );
}

/// serde's derived adjacently tagged enums also accept the sequence form
/// `[tag, content]`, so `Attr<Val>`, and with it `RefIndex`, decodes such
/// attributes.
#[test]
fn probe_an_adjacently_tagged_value_also_decodes_from_a_sequence() {
    assert_eq!(
        serde_json::from_str::<Val>(r#"["Part",10]"#).unwrap(),
        Val::Part(10)
    );
    assert_eq!(
        serde_json::from_str::<Val>(r#"["PartAt",[10,5]]"#).unwrap(),
        Val::PartAt(10, 5)
    );
}

#[test]
fn a_ref_in_sequence_form_is_indexed_like_ref_index_sees_it() {
    let lines = vec![
        // 0: a ref in sequence form: indexed.
        format!("[1,[\"Part\",10],\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 1: a non-ref value in sequence form: irrelevant.
        format!("[1,[\"At\",3],\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 2: a ref tag whose payload does not decode, in sequence form:
        // irrelevant, as it is not an open fact either.
        format!("[1,[\"Part\",\"x\"],\"{TS}\",\"bob\",\"Assert\"]\n"),
        // 3: a ref in sequence form with a bad timestamp: irrelevant.
        "[1,[\"Part\",10],\"yesterday\",\"bob\",\"Assert\"]\n".to_owned(),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let index = Index::build(&path).unwrap();

    assert_eq!(
        history(&index, 10),
        vec![(1, Val::Part(10), true, vec![p[0]])]
    );
    assert_eq!(index.indexed(), 1);
    assert!(index.skipped().is_empty());
    assert_eq!(index.owner(&10), Owner::One(&1));

    let mut refs = RefIndex::<Id, Val>::new();
    FactStreamReader::<Id, Attr<Val>, String>::open(&path)
        .unwrap()
        .filter_map(Result::ok)
        .for_each(|fact| refs.observe_open(&fact));
    assert_eq!(refs.owner(&10), Owner::One(&1));

    let read = ok_facts(index.read_referrers(&path, &10).unwrap());
    let bob = Fact::new(
        1,
        Val::Part(10),
        TS.parse().unwrap(),
        "bob".to_owned(),
        Operation::Assert,
    );
    assert_eq!(read, vec![bob]);
}

#[test]
fn schema_version_defaults_to_zero() {
    assert_eq!(<Val as crate::SchemaVersion>::SCHEMA_VERSION, 0);
    assert_eq!(<ValV1 as crate::SchemaVersion>::SCHEMA_VERSION, 1);
}

#[test]
fn sidecar_path_appends_vaet_to_the_file_name() {
    assert_eq!(
        Index::sidecar_path("/data/facts.stream"),
        PathBuf::from("/data/facts.stream.vaet")
    );
}

#[test]
fn a_missing_stream_is_an_empty_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing");
    let index = Index::build(&path).unwrap();
    assert_eq!(index.targets().len(), 0);
    assert_eq!(index.end(), StreamPosition::START);
    assert!(index
        .read_referrers::<String, _>(&path, &1)
        .unwrap()
        .is_empty());
}

// ----------------------------------------------------------------------
// Reading
// ----------------------------------------------------------------------

#[test]
fn read_referrers_returns_every_line_of_every_referrer_in_log_order() {
    let facts = [
        assert(1, Val::Part(10)),
        assert(2, Val::Link(10)),
        assert(3, Val::Part(20)),
        retract(1, Val::Part(10)),
        assert(1, Val::PartAt(10, 5)),
    ];
    let lines: Vec<String> = facts.iter().map(line).collect();
    let (_dir, path, _) = stream_of(&lines);
    let index = Index::build(&path).unwrap();

    let read = ok_facts(index.read_referrers(&path, &10).unwrap());
    assert_eq!(
        read,
        vec![
            facts[0].clone(),
            facts[1].clone(),
            facts[3].clone(),
            facts[4].clone()
        ]
    );
    assert!(index
        .read_referrers::<String, _>(&path, &99)
        .unwrap()
        .is_empty());

    // Appending does not change what was indexed.
    append(&path, line(&assert(4, Val::Link(10))).as_bytes());
    assert_eq!(
        index.read_referrers::<String, _>(&path, &10).unwrap().len(),
        4
    );
}

#[test]
fn read_referrers_reports_a_line_whose_source_does_not_decode_as_an_inner_error() {
    let lines = vec![line(&assert(1, Val::Part(10)))];
    let (_dir, path, _) = stream_of(&lines);
    let index = Index::build(&path).unwrap();

    let items = index.read_referrers::<u32, _>(&path, &10).unwrap();
    assert!(
        matches!(items[..], [Err(ReadError::Deserialization(_))]),
        "{items:?}"
    );
}

#[test]
fn read_referrers_of_a_changed_stream_is_stale() {
    let lines = vec![
        line(&assert(1, Val::Part(10))),
        line(&assert(2, Val::Part(10))),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let index = Index::build(&path).unwrap();
    let end = index.end();

    write_lines(
        &path,
        &[
            &line(&assert(3, Val::Part(10))),
            &line(&assert(4, Val::Part(10))),
        ],
    );
    let replaced = index.read_referrers::<String, _>(&path, &10);
    assert!(
        matches!(replaced, Err(IndexError::Stale(Staleness::Replaced { end: e })) if e == end),
        "{replaced:?}"
    );

    std::fs::write(&path, b"").unwrap();
    let truncated = index.read_referrers::<String, _>(&path, &10);
    assert!(
        matches!(
            truncated,
            Err(IndexError::Stale(Staleness::Truncated { .. }))
        ),
        "{truncated:?}"
    );
}

/// A stream whose first line is `first`, then more than 4 KiB of other
/// lines, so the first line is outside the anchor window.
fn long_stream(first: &F) -> (tempfile::TempDir, PathBuf) {
    let mut lines = vec![line(first)];
    lines.extend((0..100).map(|n| line(&assert(2, Val::At(n)))));
    let (dir, path, _) = stream_of(&lines);
    assert!(file_len(&path).offset() > ANCHOR_WINDOW + lines[0].len() as u64);
    (dir, path)
}

#[test]
fn read_referrers_of_a_line_rewritten_in_place_is_moved() {
    // The source changes: 1 becomes 3.
    let (_dir, path) = long_stream(&assert(1, Val::Link(10)));
    let index = Index::build(&path).unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..3], b"[1,");
    bytes[1] = b'3';
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(index.clone().update(&path).unwrap(), extended(0, 0, false));
    let read = index.read_referrers::<String, _>(&path, &10);
    assert!(
        matches!(read, Err(IndexError::Stale(Staleness::Moved { at })) if at == pos(0)),
        "{read:?}"
    );

    // The value changes: the line now refers to 19.
    let (_dir, path) = long_stream(&assert(1, Val::Link(10)));
    let index = Index::build(&path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replacen("\"v\":10", "\"v\":19", 1)).unwrap();
    let read = index.read_referrers::<String, _>(&path, &10);
    assert!(
        matches!(read, Err(IndexError::Stale(Staleness::Moved { at })) if at == pos(0)),
        "{read:?}"
    );

    // The line no longer decodes and its value differs: still moved.
    let (_dir, path) = long_stream(&assert(1, Val::Link(10)));
    let index = Index::build(&path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replacen("\"v\":10", "\"v\":\"x\"", 1)
            .replacen(",\"alice\"", ",\"alic\"", 1),
    )
    .unwrap();
    let read = index.read_referrers::<String, _>(&path, &10);
    assert!(
        matches!(read, Err(IndexError::Stale(Staleness::Moved { at })) if at == pos(0)),
        "{read:?}"
    );
}

/// The last line of a referrer decides its liveness, so an in-place rewrite
/// that flips its operation (same source and value) is caught too.
#[test]
fn read_referrers_of_a_last_line_whose_operation_was_rewritten_is_moved() {
    let (_dir, path) = long_stream(&assert(1, Val::Link(10)));
    let index = Index::build(&path).unwrap();
    assert_eq!(live(&index, 10).len(), 1);
    let text = std::fs::read_to_string(&path).unwrap();
    // Same length: one byte off the provenance, one onto the operation.
    let rewritten = text.replacen("\"alice\",\"Assert\"", "\"alic\",\"Retract\"", 1);
    assert_eq!(rewritten.len(), text.len());
    std::fs::write(&path, rewritten).unwrap();

    let read = index.read_referrers::<String, _>(&path, &10);
    assert!(
        matches!(read, Err(IndexError::Stale(Staleness::Moved { at })) if at == pos(0)),
        "{read:?}"
    );
}

/// Only the last line is checked: an earlier line of a referrer may have
/// either operation.
#[test]
fn read_referrers_checks_the_operation_of_the_last_line_only() {
    let facts = [
        assert(1, Val::Link(10)),
        retract(1, Val::Link(10)),
        assert(1, Val::Link(10)),
        retract(2, Val::Part(10)),
    ];
    let lines: Vec<String> = facts.iter().map(line).collect();
    let (_dir, path, _) = stream_of(&lines);
    let index = Index::build(&path).unwrap();
    assert_eq!(ok_facts(index.read_referrers(&path, &10).unwrap()), facts);
}

/// As for the entity index: a rewrite outside the anchor window that leaves
/// an indexed position mid-line fails the read.
#[test]
fn read_referrers_of_a_position_that_is_no_longer_a_line_start_is_moved() {
    let with = |source: Id, provenance: &str| {
        let fact = Fact::new(
            source,
            Val::Link(10),
            TS.parse().unwrap(),
            provenance.to_owned(),
            Operation::Assert,
        );
        format!("{}\n", fact.to_line().unwrap())
    };
    let (first, second) = (with(1, "alice"), with(2, "alice"));
    let mut lines = vec![first.clone(), second.clone()];
    lines.extend((0..100).map(|n| line(&assert(3, Val::At(n)))));
    let (_dir, path, p) = stream_of(&lines);
    assert!(file_len(&path).offset() > ANCHOR_WINDOW + (first.len() + second.len()) as u64);
    let index = Index::build(&path).unwrap();
    let shifted = p[1];

    // Same length, but the second line now starts one byte later; the
    // first still has its source and value.
    let rewrite = format!("{}{}", with(1, "alicex"), with(2, "alic"));
    assert_eq!(rewrite.len(), first.len() + second.len());
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[..rewrite.len()].copy_from_slice(rewrite.as_bytes());
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(index.clone().update(&path).unwrap(), extended(0, 0, false));

    let read = index.read_referrers::<String, _>(&path, &10);
    assert!(
        matches!(read, Err(IndexError::Stale(Staleness::Moved { at })) if at == shifted),
        "{read:?}"
    );
}

// ----------------------------------------------------------------------
// The sidecar
// ----------------------------------------------------------------------

fn mixed_stream() -> (tempfile::TempDir, PathBuf, Vec<StreamPosition>) {
    stream_of(&[
        line(&assert(2, Val::Link(10))),
        line(&assert(1, Val::Part(10))),
        "junk\n".to_owned(),
        line(&retract(1, Val::Part(10))),
        line(&assert(3, Val::At(1))),
    ])
}

#[test]
fn sidecar_is_the_documented_json_object() {
    let (_dir, path, p) = mixed_stream();
    let index = Index::build(&path).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let end = bytes.len() as u64;
    let o = |i: usize| p[i].offset();

    assert_eq!(
        json,
        serde_json::json!({
            "format": "stainless-facts/reverse-index",
            "version": 1,
            "entity_type": std::any::type_name::<Id>(),
            "value_type": std::any::type_name::<Val>(),
            "ref_tags": ["Link", "MaybeLink", "Part", "PartAt"],
            "schema_version": 0,
            "end": end,
            "anchor": {"len": end, "fnv1a64": fnv1a64(&bytes)},
            "indexed": 3,
            "skipped": [o(2)],
            "entries": [[10, [
                [2, {"t": "Link", "v": 10}, true, [0]],
                [1, {"t": "Part", "v": 10}, false, [o(1), o(3)]],
            ]]],
        })
    );
    let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 11);
}

#[test]
fn save_and_load_round_trip_with_identical_bytes() {
    let (dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let index = Index::build(&path).unwrap();
    index.save(&sidecar).unwrap();

    let loaded = Index::load(&sidecar).unwrap();
    assert_eq!(loaded, index);
    assert!(!loaded.0.skipped_verified);
    assert_eq!(
        std::fs::read(&sidecar).unwrap(),
        index.sidecar_bytes().unwrap()
    );
    let resaved = dir.path().join("resaved.vaet");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        std::fs::read(&sidecar).unwrap()
    );
}

/// A stream for the golden sidecar test: a plain and a component ref to one
/// target, CRLF, a junk line, a blank line, an unknown attribute, a
/// component ref with a tuple payload to another target, a retract, and a
/// torn tail.
const GOLDEN_STREAM: &str = concat!(
    r#"[2,{"t":"Link","v":10},"2024-01-15T10:00:00Z","alice","Assert"]"#,
    "\n",
    r#"[1,{"t":"Part","v":10},"2024-01-15T10:00:00Z","alice","Assert"]"#,
    "\r\n",
    "junk\n",
    "\n",
    r#"[1,{"t":"Mood","v":"calm"},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[3,{"t":"PartAt","v":[11,2]},"2024-01-15T10:00:00Z","bob","Assert"]"#,
    "\n",
    r#"[1,{"t":"Part","v":10},"2024-01-15T10:00:00Z","alice","Retract"]"#,
    "\n",
    r#"[4,{"t":"Part","v":11},"#,
);

/// The end of the complete lines of [`GOLDEN_STREAM`].
const GOLDEN_END: usize = 334;

/// The exact sidecar bytes for [`GOLDEN_STREAM`]. Pinned so that a change
/// of the sidecar code cannot change the file format.
fn golden_sidecar() -> String {
    format!(
        concat!(
            r#"{{"format":"stainless-facts/reverse-index","version":1,"#,
            r#""entity_type":"{}","value_type":"{}","#,
            r#""ref_tags":["Link","MaybeLink","Part","PartAt"],"schema_version":0,"#,
            r#""end":334,"anchor":{{"len":334,"fnv1a64":10707978140171933758}},"#,
            r#""indexed":4,"skipped":[129],"#,
            r#""entries":[[10,[[2,{{"t":"Link","v":10}},true,[0]],"#,
            r#"[1,{{"t":"Part","v":10}},false,[64,269]]]],"#,
            r#"[11,[[3,{{"t":"PartAt","v":[11,2]}},true,[201]]]]]}}"#,
        ),
        std::any::type_name::<Id>(),
        std::any::type_name::<Val>(),
    )
}

#[test]
fn sidecar_bytes_are_pinned_by_a_golden_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    std::fs::write(&path, GOLDEN_STREAM).unwrap();
    let index = Index::build(&path).unwrap();
    let sidecar = Index::sidecar_path(&path);
    index.save(&sidecar).unwrap();

    assert_eq!(index.end(), pos(GOLDEN_END));
    assert_eq!(
        fnv1a64(&GOLDEN_STREAM.as_bytes()[..GOLDEN_END]),
        10_707_978_140_171_933_758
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
    let resaved = dir.path().join("resaved.vaet");
    loaded.save(&resaved).unwrap();
    assert_eq!(
        std::fs::read(&resaved).unwrap(),
        golden_sidecar().into_bytes()
    );
}

/// Edit the saved sidecar's JSON with `edit` and load it as `ReverseIndex<Id, V>`.
fn load_edited_as<V>(
    edit: impl FnOnce(&mut serde_json::Value),
) -> Result<ReverseIndex<Id, V>, IndexError>
where
    V: RefSchema<Id> + crate::SchemaVersion + Serialize + serde::de::DeserializeOwned + Eq + Clone,
{
    let (_dir, path, _) = mixed_stream();
    let index = Index::build(&path).unwrap();
    let mut json: serde_json::Value =
        serde_json::from_slice(&index.sidecar_bytes().unwrap()).unwrap();
    edit(&mut json);
    let sidecar = Index::sidecar_path(&path);
    std::fs::write(&sidecar, json.to_string()).unwrap();
    ReverseIndex::<Id, V>::load(&sidecar)
}

fn load_edited(edit: impl FnOnce(&mut serde_json::Value)) -> Result<Index, IndexError> {
    load_edited_as::<Val>(edit)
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
fn load_rejects_another_value_type_ref_tags_or_schema_version() {
    let value_type = std::any::type_name::<Val>();
    assert_header_mismatch(
        load_edited(|j| j["value_type"] = "other".into()),
        "value_type",
        "other",
        value_type,
    );
    assert_header_mismatch(
        load_edited(|j| j["ref_tags"] = serde_json::json!(["Part"])),
        "ref_tags",
        r#"["Part"]"#,
        r#"["Link","MaybeLink","Part","PartAt"]"#,
    );
    assert_header_mismatch(
        load_edited(|j| j["schema_version"] = 7.into()),
        "schema_version",
        "7",
        "0",
    );
    assert_header_mismatch(
        load_edited(|j| j["schema_version"] = "0".into()),
        "schema_version",
        r#""0""#,
        "0",
    );

    // Relabelled as if the value type had evolved: the other fields differ.
    let relabel = |j: &mut serde_json::Value, name: &str| j["value_type"] = name.into();
    assert_header_mismatch(
        load_edited_as::<ValV1>(|j| relabel(j, std::any::type_name::<ValV1>())),
        "schema_version",
        "0",
        "1",
    );
    assert_header_mismatch(
        load_edited_as::<ValMoreTags>(|j| relabel(j, std::any::type_name::<ValMoreTags>())),
        "ref_tags",
        r#"["Link","MaybeLink","Part","PartAt"]"#,
        r#"["Link","MaybeLink","Part","PartAt","Section"]"#,
    );
    // Order and duplicates in REF_TAGS do not matter.
    let shuffled =
        load_edited_as::<ValShuffledTags>(|j| relabel(j, std::any::type_name::<ValShuffledTags>()));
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
    for field in ["entity_type", "value_type", "ref_tags", "schema_version"] {
        let missing = load_edited(|j| {
            j.as_object_mut().unwrap().remove(field);
        });
        assert!(
            matches!(missing, Err(IndexError::NotAnIndex)),
            "{field}: {missing:?}"
        );
    }
    let entity_index = load_edited(|j| j["format"] = "stainless-facts/entity-index".into());
    assert!(
        matches!(entity_index, Err(IndexError::NotAnIndex)),
        "{entity_index:?}"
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
    let duplicate = load_edited(|j| {
        let entries = j["entries"].as_array_mut().unwrap();
        let first = entries[0].clone();
        entries.push(first);
    });
    assert!(
        matches!(duplicate, Err(IndexError::DuplicateEntity)),
        "{duplicate:?}"
    );

    assert_inconsistent("referrer listed twice under one target", |j| {
        let skipped = j["skipped"][0].clone();
        let referrers = j["entries"][0][1].as_array_mut().unwrap();
        let mut again = referrers[0].clone();
        again[3] = serde_json::json!([skipped]);
        referrers.push(again);
        j["skipped"] = serde_json::json!([]);
    });
    assert_inconsistent("value does not refer to its target", |j| {
        j["entries"][0][1][0][1] = serde_json::json!({"t": "Link", "v": 11});
    });
    assert_inconsistent("value does not refer to its target", |j| {
        j["entries"][0][1][0][1] = serde_json::json!({"t": "At", "v": 10});
    });
    assert_inconsistent("empty referrer list", |j| {
        j["entries"][0][1] = serde_json::json!([]);
        j["indexed"] = 0.into();
    });
    assert_inconsistent("empty positions list", |j| {
        j["entries"][0][1][0][3] = serde_json::json!([]);
    });
    assert_inconsistent("positions not strictly ascending", |j| {
        j["entries"][0][1][1][3].as_array_mut().unwrap().reverse();
    });
    assert_inconsistent("position at or past end", |j| {
        let end = j["end"].clone();
        j["entries"][0][1][0][3] = serde_json::json!([end]);
    });
    assert_inconsistent("position under two referrers", |j| {
        j["entries"][0][1][0][3] = j["entries"][0][1][1][3].clone();
        j["indexed"] = 4.into();
    });
    assert_inconsistent("indexed does not match the number of positions", |j| {
        j["indexed"] = 4.into();
    });
    assert_inconsistent("skipped position is also indexed", |j| {
        j["skipped"] = serde_json::json!([0]);
    });
    let bad_body = load_edited(|j| j["entries"][0][1][0][2] = "yes".into());
    assert!(matches!(bad_body, Err(IndexError::Json(_))), "{bad_body:?}");
}

#[test]
fn header_mismatch_and_schema_changed_display_readably() {
    let mismatch = IndexError::HeaderMismatch {
        field: "schema_version",
        found: "0".to_owned(),
        expected: "1".to_owned(),
    };
    assert_eq!(
        mismatch.to_string(),
        "Index header field schema_version is 0, expected 1"
    );
    assert_eq!(
        Staleness::SchemaChanged { at: pos(9) }.to_string(),
        "the line at byte 9 is read differently than when it was indexed, so the schema changed"
    );
    assert_eq!(
        Staleness::Moved { at: pos(9) }.to_string(),
        "the line at byte 9 is no longer what the index lists there"
    );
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

    append(&path, line(&assert(4, Val::Part(10))).as_bytes());
    let (index, opened) = Index::open_or_build(&path).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::Written } if update == extended(1, 0, true)),
        "{opened:?}"
    );
    assert_eq!(index, Index::build(&path).unwrap());
    assert_eq!(
        std::fs::read(&sidecar).unwrap(),
        index.sidecar_bytes().unwrap()
    );
}

// ----------------------------------------------------------------------
// Schema evolution (D7)
// ----------------------------------------------------------------------

/// Index `stream` with `ReverseIndex<Id, Val>`, save it, relabel the
/// sidecar as written for `ReverseIndex<E2, V2>` (as if the types had
/// evolved into them) and load it.
fn load_as<E2, V2>(stream: &Path) -> ReverseIndex<E2, V2>
where
    E2: Serialize + serde::de::DeserializeOwned + Eq + std::hash::Hash + Clone,
    V2: RefSchema<E2> + crate::SchemaVersion + Serialize + serde::de::DeserializeOwned + Eq + Clone,
{
    let sidecar = Index::sidecar_path(stream);
    Index::build(stream).unwrap().save(&sidecar).unwrap();
    let text = std::fs::read_to_string(&sidecar).unwrap();
    let field = |key: &str, name: &str| format!(r#""{key}":"{name}""#);
    let relabelled = text
        .replace(
            &field("entity_type", std::any::type_name::<Id>()),
            &field("entity_type", std::any::type_name::<E2>()),
        )
        .replace(
            &field("value_type", std::any::type_name::<Val>()),
            &field("value_type", std::any::type_name::<V2>()),
        );
    assert_ne!(relabelled, text);
    std::fs::write(&sidecar, relabelled).unwrap();
    ReverseIndex::<E2, V2>::load(&sidecar).unwrap()
}

/// [`load_as`] with [`Val2`].
fn load_as_val2(stream: &Path) -> ReverseIndex<Id, Val2> {
    load_as::<Id, Val2>(stream)
}

/// A skipped line that now decodes to a value that is not a ref also
/// rebuilds: one rebuild, after which the entries are as before and only
/// the skipped lines changed.
#[test]
fn a_skipped_line_that_now_decodes_to_a_non_ref_rebuilds_with_the_same_entries() {
    let lines = vec![
        line(&assert(1, Val::Part(10))),
        format!("[2,{{\"t\":\"Link\",\"v\":null}},\"{TS}\",\"bob\",\"Assert\"]\n"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    let old = Index::build(&path).unwrap();
    assert_eq!(old.skipped(), &[p[1]]);

    let mut evolved = load_as::<Id, Val3>(&path);
    let update = evolved.update(&path).unwrap();
    assert_eq!(
        update,
        Update::Rebuilt {
            reason: Staleness::SchemaChanged { at: p[1] },
            indexed: 1,
            skipped: 0
        }
    );
    assert_eq!(evolved, ReverseIndex::<Id, Val3>::build(&path).unwrap());
    assert!(evolved.skipped().is_empty());
    assert_eq!(
        evolved
            .ref_history(&10)
            .map(|r| (*r.source, r.live, r.positions.to_vec()))
            .collect::<Vec<_>>(),
        old.ref_history(&10)
            .map(|r| (*r.source, r.live, r.positions.to_vec()))
            .collect::<Vec<_>>()
    );
    assert_eq!(evolved.update(&path).unwrap(), extended(0, 0, false));
}

#[test]
fn a_wider_entity_type_rebuilds_with_schema_changed() {
    let lines = vec![
        line(&assert(1, Val::Part(10))),
        format!("[\"e\",{{\"t\":\"Part\",\"v\":10}},\"{TS}\",\"bob\",\"Assert\"]\n"),
        "junk\n".to_owned(),
    ];
    let (_dir, path, p) = stream_of(&lines);
    assert_eq!(Index::build(&path).unwrap().skipped(), &[p[1], p[2]]);

    let mut wide = load_as::<Wide, WideVal>(&path);
    assert_eq!(wide.ref_history(&Wide::Num(10)).count(), 1);
    let update = wide.update(&path).unwrap();
    assert_eq!(
        update,
        Update::Rebuilt {
            reason: Staleness::SchemaChanged { at: p[1] },
            indexed: 2,
            skipped: 1
        }
    );
    assert_eq!(wide, ReverseIndex::<Wide, WideVal>::build(&path).unwrap());
    let sources: Vec<Wide> = wide
        .refs_to(&Wide::Num(10))
        .map(|r| r.source.clone())
        .collect();
    assert_eq!(sources, [Wide::Num(1), Wide::Str("e".into())]);
}

/// The anchor is checked first: a stale stream rebuilds for that reason,
/// without re-checking the skipped lines.
#[test]
fn the_skipped_recheck_is_not_run_when_the_stream_is_already_stale() {
    let lines = vec![
        line(&assert(1, Val::Part(10))),
        format!("[2,{{\"t\":\"Link\",\"v\":{{\"to\":10}}}},\"{TS}\",\"bob\",\"Assert\"]\n"),
    ];
    let (_dir, path, _) = stream_of(&lines);
    let mut evolved = load_as_val2(&path);
    let end = evolved.end();

    // Same length, a byte changed inside the anchor window.
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replacen("[1,", "[3,", 1)).unwrap();
    let update = evolved.update(&path).unwrap();
    assert!(
        matches!(update, Update::Rebuilt { reason: Staleness::Replaced { end: e }, .. } if e == end),
        "{update:?}"
    );
    assert_eq!(evolved, ReverseIndex::<Id, Val2>::build(&path).unwrap());
}

#[test]
fn a_skipped_ref_line_that_now_decodes_rebuilds_with_schema_changed() {
    let lines = vec![
        line(&assert(1, Val::Part(10))),
        "junk\n".to_owned(),
        format!("[2,{{\"t\":\"Link\",\"v\":{{\"to\":10}}}},\"{TS}\",\"bob\",\"Assert\"]\n"),
    ];
    let (_dir, path, p) = stream_of(&lines);
    assert_eq!(Index::build(&path).unwrap().skipped(), &[p[1], p[2]]);

    let mut evolved = load_as_val2(&path);
    assert!(!evolved.0.skipped_verified);
    let update = evolved.update(&path).unwrap();
    assert_eq!(
        update,
        Update::Rebuilt {
            reason: Staleness::SchemaChanged { at: p[2] },
            indexed: 2,
            skipped: 1
        }
    );
    assert_eq!(evolved, ReverseIndex::<Id, Val2>::build(&path).unwrap());
    assert_eq!(evolved.owner(&10), Owner::One(&1));
    let linked: Vec<Id> = evolved.refs_to(&10).map(|r| *r.source).collect();
    assert_eq!(linked, [1, 2]);
}

#[test]
fn skipped_lines_that_still_fail_are_verified_once_without_a_rebuild() {
    let lines = vec![line(&assert(1, Val::Part(10))), "junk\n".to_owned()];
    let (_dir, path, _) = stream_of(&lines);
    let mut evolved = load_as_val2(&path);
    assert_eq!(evolved.update(&path).unwrap(), extended(0, 0, false));
    assert!(evolved.0.skipped_verified);
    assert_eq!(evolved, ReverseIndex::<Id, Val2>::build(&path).unwrap());
}

#[test]
fn open_or_build_rebuilds_a_sidecar_with_another_header() {
    let (_dir, path, _) = mixed_stream();
    let sidecar = Index::sidecar_path(&path);
    let built = Index::build(&path).unwrap();
    built.save(&sidecar).unwrap();

    // Another value type, schema version and tags: each rebuilds.
    let (index, opened) = ReverseIndex::<Id, ValV1>::open_or_build(&path).unwrap();
    assert!(
        matches!(
            opened,
            Opened::Built {
                reason: Unusable::Unreadable(IndexError::HeaderMismatch {
                    field: "value_type",
                    ..
                }),
                save: Saved::Written
            }
        ),
        "{opened:?}"
    );
    assert_eq!(index, ReverseIndex::<Id, ValV1>::build(&path).unwrap());

    for (field, value) in [
        ("ref_tags", serde_json::json!(["Part"])),
        ("schema_version", serde_json::json!(3)),
    ] {
        let mut json: serde_json::Value =
            serde_json::from_slice(&built.sidecar_bytes().unwrap()).unwrap();
        json[field] = value;
        std::fs::write(&sidecar, json.to_string()).unwrap();
        let (index, opened) = Index::open_or_build(&path).unwrap();
        assert!(
            matches!(
                &opened,
                Opened::Built {
                    reason: Unusable::Unreadable(IndexError::HeaderMismatch { field: f, .. }),
                    save: Saved::Written
                } if *f == field
            ),
            "{field}: {opened:?}"
        );
        assert_eq!(index, built);
        assert_eq!(
            std::fs::read(&sidecar).unwrap(),
            built.sidecar_bytes().unwrap()
        );
    }
}

// ----------------------------------------------------------------------
// Laws
// ----------------------------------------------------------------------

const IDS: [Id; 5] = [1, 2, 3, 4, 5];

/// One line of a generated stream.
#[derive(Debug, Clone)]
enum Item {
    /// A fact as `to_line` writes it.
    Fact(F),
    /// The same fact with `v` before `t` in the attribute.
    VFirst(F),
    /// The same fact with the attribute in sequence form, `[t, v]`, which
    /// serde's adjacently tagged enums also accept.
    SeqForm(F),
    /// An attribute this schema does not know, with a non-ref tag.
    Unknown(Id),
    /// A `Link` with an object payload: [`Val`] cannot decode it, [`Val2`]
    /// can.
    NewLink(Id, Id),
    /// A ref tag whose payload no schema here decodes.
    BadRef(Id),
    /// A ref with a timestamp that does not decode.
    BadTimestamp(Id, Id),
    /// An attribute that is not an object.
    Untagged(Id),
    /// An entity of another type.
    WrongEntity,
    Garbage,
    Blank,
}

impl Item {
    /// The line without its terminator.
    fn body(&self) -> String {
        match self {
            Item::Fact(fact) => fact.to_line().unwrap(),
            Item::VFirst(fact) => {
                let attr = serde_json::to_value(fact.value()).unwrap();
                let op = serde_json::to_value(fact.operation()).unwrap();
                format!(
                    "[{},{{\"v\":{},\"t\":{}}},\"{TS}\",\"alice\",{op}]",
                    fact.entity(),
                    attr["v"],
                    attr["t"]
                )
            }
            Item::SeqForm(fact) => {
                let attr = serde_json::to_value(fact.value()).unwrap();
                let op = serde_json::to_value(fact.operation()).unwrap();
                format!(
                    "[{},[{},{}],\"{TS}\",\"alice\",{op}]",
                    fact.entity(),
                    attr["t"],
                    attr["v"]
                )
            }
            Item::Unknown(e) => {
                format!("[{e},{{\"t\":\"Mood\",\"v\":\"calm\"}},\"{TS}\",\"bob\",\"Assert\"]")
            }
            Item::NewLink(e, to) => format!(
                "[{e},{{\"t\":\"Link\",\"v\":{{\"to\":{to}}}}},\"{TS}\",\"bob\",\"Assert\"]"
            ),
            Item::BadRef(e) => {
                format!("[{e},{{\"t\":\"Part\",\"v\":\"x\"}},\"{TS}\",\"bob\",\"Assert\"]")
            }
            Item::BadTimestamp(e, to) => {
                format!("[{e},{{\"t\":\"Part\",\"v\":{to}}},\"yesterday\",\"bob\",\"Assert\"]")
            }
            Item::Untagged(e) => format!("[{e},\"x\",\"{TS}\",\"bob\",\"Assert\"]"),
            Item::WrongEntity => {
                format!("[\"e\",{{\"t\":\"Part\",\"v\":1}},\"{TS}\",\"bob\",\"Assert\"]")
            }
            Item::Garbage => "not json".to_owned(),
            Item::Blank => "  ".to_owned(),
        }
    }

    /// Whether the line is a fact an `OpenFact<Id, Val, String>` decodes.
    fn is_open_fact(&self) -> bool {
        matches!(
            self,
            Item::Fact(_)
                | Item::VFirst(_)
                | Item::SeqForm(_)
                | Item::Unknown(_)
                | Item::NewLink(..)
                | Item::BadRef(_)
        )
    }
}

fn id() -> impl Strategy<Value = Id> {
    prop::sample::select(IDS.to_vec())
}

fn fact() -> impl Strategy<Value = F> {
    let value = prop_oneof![
        3 => id().prop_map(Val::Part),
        2 => (id(), 0..2u8).prop_map(|(id, n)| Val::PartAt(id, n)),
        3 => id().prop_map(Val::Link),
        1 => prop::option::of(id()).prop_map(Val::MaybeLink),
        1 => (0..3u64).prop_map(Val::At),
        1 => (0..2u8).prop_map(|n| Val::Label(format!("l{n}"))),
    ];
    (id(), value, prop::bool::weighted(0.65)).prop_map(|(e, v, is_assert)| {
        let op = if is_assert {
            Operation::Assert
        } else {
            Operation::Retract
        };
        f(e, v, op)
    })
}

fn item() -> impl Strategy<Value = Item> {
    prop_oneof![
        10 => fact().prop_map(Item::Fact),
        2 => fact().prop_map(Item::VFirst),
        2 => fact().prop_map(Item::SeqForm),
        1 => id().prop_map(Item::Unknown),
        1 => (id(), id()).prop_map(|(e, to)| Item::NewLink(e, to)),
        1 => id().prop_map(Item::BadRef),
        1 => (id(), id()).prop_map(|(e, to)| Item::BadTimestamp(e, to)),
        1 => id().prop_map(Item::Untagged),
        1 => Just(Item::WrongEntity),
        1 => Just(Item::Garbage),
        1 => Just(Item::Blank),
    ]
}

/// Lines (each with a CRLF flag), and an optional torn tail: a ref line cut
/// short before its newline.
type Stream = (Vec<(Item, bool)>, Option<(Id, Id, usize)>);

fn stream(max_lines: usize) -> impl Strategy<Value = Stream> {
    (
        prop::collection::vec((item(), any::<bool>()), 0..max_lines),
        prop::option::of((id(), id(), any::<usize>())),
    )
}

/// What an index of a stream must hold, worked out from its items alone.
#[derive(Debug, PartialEq)]
struct Model {
    targets: Vec<(Id, Vec<Row>)>,
    skipped: Vec<StreamPosition>,
    indexed: u64,
    end: StreamPosition,
}

impl Model {
    /// The naive fold: group by (target, source, value), positions in log
    /// order, live iff the last line is an Assert.
    fn add(&mut self, at: StreamPosition, fact: &F) {
        let Some((_, &target)) = fact.value().ref_target() else {
            return;
        };
        self.indexed += 1;
        let slot = match self.targets.iter().position(|(t, _)| *t == target) {
            Some(slot) => slot,
            None => {
                self.targets.push((target, Vec::new()));
                self.targets.len() - 1
            }
        };
        let rows = &mut self.targets[slot].1;
        let is_live = fact.operation() == Operation::Assert;
        match rows
            .iter_mut()
            .find(|(s, v, ..)| s == fact.entity() && v == fact.value())
        {
            Some(row) => {
                row.2 = is_live;
                row.3.push(at);
            }
            None => rows.push((*fact.entity(), fact.value().clone(), is_live, vec![at])),
        }
    }
}

/// The stream's bytes and its model.
fn render((lines, torn): &Stream) -> (Vec<u8>, Model) {
    let mut bytes = Vec::new();
    let mut model = Model {
        targets: Vec::new(),
        skipped: Vec::new(),
        indexed: 0,
        end: StreamPosition::START,
    };
    for (item, crlf) in lines {
        let at = pos(bytes.len());
        bytes.extend(item.body().into_bytes());
        bytes.extend_from_slice(if *crlf { b"\r\n" } else { b"\n" });
        match item {
            Item::Fact(fact) | Item::VFirst(fact) | Item::SeqForm(fact) => model.add(at, fact),
            Item::Unknown(_) | Item::Untagged(_) | Item::Blank => {}
            Item::NewLink(..)
            | Item::BadRef(_)
            | Item::BadTimestamp(..)
            | Item::WrongEntity
            | Item::Garbage => model.skipped.push(at),
        }
    }
    model.end = pos(bytes.len());
    if let Some((e, to, cut)) = torn {
        let body = assert(*e, Val::Part(*to)).to_line().unwrap();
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

/// Every id that can be a target or a source, plus one that never is.
fn all_ids() -> impl Iterator<Item = Id> {
    IDS.into_iter().chain([99])
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// D1: build equals the naive fold, and refs_to is its live part.
    #[test]
    fn d1_build_equals_the_naive_fold(s in stream(30)) {
        let (bytes, model) = render(&s);
        let (_dir, path) = temp_stream(&bytes);

        let index = Index::build(&path).unwrap();

        prop_assert_eq!(observed(&index), model.targets.clone());
        prop_assert_eq!(index.skipped(), model.skipped.as_slice());
        prop_assert_eq!(index.indexed(), model.indexed);
        prop_assert_eq!(index.end(), model.end);
        for target in all_ids() {
            let want: Vec<Row> = history(&index, target).into_iter().filter(|r| r.2).collect();
            prop_assert_eq!(live(&index, target), want);
            for r in index.ref_history(&target) {
                let (attr, &to) = r.value.ref_target().unwrap();
                prop_assert_eq!((r.attr, r.kind, to), (attr, Val::kind(attr), target));
            }
        }
    }

    /// D2: owner agrees with a RefIndex folded from every open fact of the
    /// stream, and so do the live component sources.
    #[test]
    fn d2_owner_agrees_with_a_ref_index_after_a_full_fold(s in stream(30)) {
        let (bytes, _) = render(&s);
        let (_dir, path) = temp_stream(&bytes);
        let index = Index::build(&path).unwrap();

        let mut refs = RefIndex::<Id, Val>::new();
        let reader = FactStreamReader::<Id, Attr<Val>, String>::open(&path).unwrap();
        let decoded: Vec<_> = reader.filter_map(Result::ok).collect();
        let expected_open = s.0.iter().filter(|(item, _)| item.is_open_fact()).count();
        prop_assert_eq!(decoded.len(), expected_open);
        decoded.iter().for_each(|fact| refs.observe_open(fact));

        for target in all_ids() {
            prop_assert_eq!(index.owner(&target), refs.owner(&target), "owner of {}", target);
            let mut sources: Vec<Id> = index
                .refs_to(&target)
                .filter(|r| r.kind == RefKind::Component)
                .map(|r| *r.source)
                .collect();
            sources.sort_unstable();
            sources.dedup();
            let want: Vec<Id> = match refs.owner(&target) {
                Owner::Orphan => vec![],
                Owner::One(&one) => vec![one],
                Owner::Conflicted(all) => all.into_iter().copied().collect(),
            };
            prop_assert_eq!(sources, want, "component sources of {}", target);
        }
    }

    /// D4: load(save(x)) == x, and saving it again gives the same bytes.
    #[test]
    fn d4_save_load_round_trips_with_stable_bytes(s in stream(30)) {
        let (bytes, _) = render(&s);
        let (dir, path) = temp_stream(&bytes);
        let sidecar = Index::sidecar_path(&path);
        let index = Index::build(&path).unwrap();
        index.save(&sidecar).unwrap();

        let loaded = Index::load(&sidecar).unwrap();
        prop_assert_eq!(&loaded, &index);
        let resaved = dir.path().join("resaved.vaet");
        loaded.save(&resaved).unwrap();
        prop_assert_eq!(std::fs::read(&resaved).unwrap(), std::fs::read(&sidecar).unwrap());
        prop_assert_eq!(std::fs::read(&sidecar).unwrap(), index.sidecar_bytes().unwrap());
    }

    /// D4: a loaded index extends exactly like the one that was saved.
    #[test]
    fn d4_a_loaded_index_extends_like_the_saved_one(s in stream(20), more in stream(20)) {
        let (bytes, _) = render(&(s.0, None));
        let (more, _) = render(&more);
        let (_dir, path) = temp_stream(&bytes);
        let sidecar = Index::sidecar_path(&path);
        Index::build(&path).unwrap().save(&sidecar).unwrap();

        let mut loaded = Index::load(&sidecar).unwrap();
        append(&path, &more);
        let update = loaded.update(&path).unwrap();
        prop_assert!(matches!(update, Update::Extended { .. }), "{:?}", update);
        prop_assert_eq!(&loaded, &Index::build(&path).unwrap());
    }

    /// D5: a truncated stream rebuilds as Truncated, a byte changed in the
    /// anchor window as Replaced, and both equal a fresh build. A no-op
    /// update changes nothing.
    #[test]
    fn d5_staleness_rebuilds_to_a_fresh_build(
        s in stream(30),
        cut in any::<prop::sample::Index>(),
        flip in any::<prop::sample::Index>(),
    ) {
        let (bytes, _) = render(&s);
        let (_dir, path) = temp_stream(&bytes);
        let built = Index::build(&path).unwrap();
        let end = built.end();

        let mut same = built.clone();
        let update = same.update(&path).unwrap();
        prop_assert_eq!(update, extended(0, 0, false));
        prop_assert!(!update.changed());
        prop_assert_eq!(&same, &built);

        let end_len = end.offset() as usize;
        if end_len == 0 {
            return Ok(());
        }
        // Truncated.
        let k = cut.index(end_len);
        std::fs::write(&path, &bytes[..k]).unwrap();
        let mut index = built.clone();
        let update = index.update(&path).unwrap();
        prop_assert!(
            matches!(update, Update::Rebuilt { reason: Staleness::Truncated { end: e, len }, .. }
                if e == end && len == k as u64),
            "{:?}", update
        );
        prop_assert_eq!(&index, &Index::build(&path).unwrap());

        // Replaced: one byte in [end - window, end) changed.
        let window = end_len.min(ANCHOR_WINDOW as usize);
        let at = end_len - window + flip.index(window);
        let mut changed = bytes.clone();
        changed[at] ^= 0x01;
        std::fs::write(&path, &changed).unwrap();
        let mut index = built.clone();
        let update = index.update(&path).unwrap();
        prop_assert!(
            matches!(update, Update::Rebuilt { reason: Staleness::Replaced { end: e }, .. } if e == end),
            "{:?}", update
        );
        prop_assert_eq!(&index, &Index::build(&path).unwrap());
    }

    /// D5: a torn sidecar is rebuilt and replaced.
    #[test]
    fn d5_a_torn_sidecar_is_rebuilt(s in stream(12), cut in any::<prop::sample::Index>()) {
        let (bytes, _) = render(&s);
        let (_dir, path) = temp_stream(&bytes);
        let built = Index::build(&path).unwrap();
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

    /// D6: appending lines of unknown, non-ref or untagged attributes moves
    /// only the end and the anchor.
    #[test]
    fn d6_irrelevant_lines_change_only_end_and_anchor(
        s in stream(20),
        extra in prop::collection::vec(
            prop_oneof![
                id().prop_map(Item::Unknown),
                id().prop_map(Item::Untagged),
                (0..3u64).prop_map(|n| Item::Fact(assert(1, Val::At(n)))),
                Just(Item::Blank),
            ],
            1..6,
        ),
    ) {
        let (bytes, _) = render(&(s.0, None));
        let (_dir, path) = temp_stream(&bytes);
        let built = Index::build(&path).unwrap();

        let mut index = built.clone();
        for item in &extra {
            append(&path, format!("{}\n", item.body()).as_bytes());
        }
        let update = index.update(&path).unwrap();
        prop_assert_eq!(update, extended(0, 0, true));
        prop_assert_eq!(observed(&index), observed(&built));
        prop_assert_eq!(index.skipped(), built.skipped());
        prop_assert_eq!(index.indexed(), built.indexed());
        prop_assert_eq!(index.end(), file_len(&path));
        prop_assert_ne!(index.0.anchor, built.0.anchor);
        prop_assert_eq!(&index, &Index::build(&path).unwrap());
    }

    /// D7: ref lines the old value type cannot decode are skipped; with the
    /// evolved one the first update rebuilds with SchemaChanged, equal to
    /// a build with the evolved type.
    #[test]
    fn d7_a_schema_change_is_caught_by_the_skipped_recheck(s in stream(20)) {
        let (bytes, model) = render(&s);
        let (_dir, path) = temp_stream(&bytes);
        let first_new_link = s.0.iter().zip(rendered_starts(&s)).find_map(|((item, _), at)| {
            matches!(item, Item::NewLink(..)).then_some(at)
        });
        if let Some(at) = first_new_link {
            prop_assert!(model.skipped.contains(&at));
        }

        let mut evolved = load_as_val2(&path);
        let update = evolved.update(&path).unwrap();
        match first_new_link {
            Some(at) => prop_assert!(
                matches!(update, Update::Rebuilt { reason: Staleness::SchemaChanged { at: a }, .. } if a == at),
                "{:?}", update
            ),
            None => prop_assert_eq!(update, extended(0, 0, false)),
        }
        prop_assert_eq!(&evolved, &ReverseIndex::<Id, Val2>::build(&path).unwrap());
    }

    /// D8: after a prune, the live referrers of kept sources are unchanged
    /// and the reopened index equals a fresh build.
    #[test]
    fn d8_prune_keeps_the_live_refs_of_kept_sources(
        facts in prop::collection::vec(
            prop_oneof![4 => fact().prop_map(Item::Fact), 1 => id().prop_map(Item::Unknown)],
            0..30,
        ),
        keep in prop::collection::hash_set(id(), 0..=IDS.len()),
    ) {
        let lines: Vec<(Item, bool)> = facts.into_iter().map(|item| (item, false)).collect();
        let (bytes, _) = render(&(lines, None));
        let (_dir, path) = temp_stream(&bytes);
        let (before, _) = Index::open_or_build(&path).unwrap();
        let kept_live = |index: &Index, target: Id| -> Vec<(Id, Val)> {
            let mut refs: Vec<(Id, Val)> = index
                .refs_to(&target)
                .filter(|r| keep.contains(r.source))
                .map(|r| (*r.source, r.value.clone()))
                .collect();
            refs.sort_by_key(|(source, value)| (*source, serde_json::to_string(value).unwrap()));
            refs
        };
        let expected: HashMap<Id, Vec<(Id, Val)>> =
            all_ids().map(|t| (t, kept_live(&before, t))).collect();

        let keep_set: HashSet<Id> = keep.clone();
        let report = PruneFile::<Id, Val, String>::new(&path)
            .run(rule::<Id, Val, String, _>(move |entity, _, _| {
                if keep_set.contains(entity) { Verdict::Keep } else { Verdict::Drop }
            }))
            .unwrap();

        let (after, _) = Index::open_or_build(&path).unwrap();
        prop_assert_eq!(&after, &Index::build(&path).unwrap());
        for target in all_ids() {
            prop_assert_eq!(&kept_live(&after, target), &expected[&target], "target {}", target);
            for r in after.refs_to(&target) {
                prop_assert!(keep.contains(r.source), "dropped source {} still refers: {:?}", r.source, report);
            }
        }
    }
}

/// Where each line of `s` starts.
fn rendered_starts((lines, _): &Stream) -> Vec<StreamPosition> {
    let mut at = 0;
    lines
        .iter()
        .map(|(item, crlf)| {
            let start = pos(at);
            at += item.body().len() + if *crlf { 2 } else { 1 };
            start
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// D3: build(prefix) + update == build(whole) at every byte split,
    /// torn tail included, with identical sidecar bytes.
    #[test]
    fn d3_update_at_every_byte_split_equals_build(s in stream(8)) {
        let (bytes, _) = render(&s);
        let (_dir, path) = temp_stream(&bytes);
        let full = Index::build(&path).unwrap();
        let full_bytes = full.sidecar_bytes().unwrap();

        for k in 0..=bytes.len() {
            std::fs::write(&path, &bytes[..k]).unwrap();
            let mut index = Index::build(&path).unwrap();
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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// D3: two chained splits equal one build, and never rebuild.
    #[test]
    fn d3_chained_updates_at_two_splits_equal_build(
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
        let full = Index::build(&path).unwrap();

        std::fs::write(&path, &bytes[..k1]).unwrap();
        let mut index = Index::build(&path).unwrap();
        append(&path, &bytes[k1..k2]);
        let first = index.update(&path).unwrap();
        prop_assert!(matches!(first, Update::Extended { .. }), "{:?}", first);
        append(&path, &bytes[k2..]);
        let second = index.update(&path).unwrap();
        prop_assert!(matches!(second, Update::Extended { .. }), "{:?}", second);

        prop_assert_eq!(&index, &full);
        prop_assert_eq!(index.sidecar_bytes().unwrap(), full.sidecar_bytes().unwrap());
    }
}

/// An entity holding an integer wider than 64 bits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
enum BigId {
    Position(u128),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum BigVal {
    Part(BigId),
}

impl crate::SchemaVersion for BigVal {}
impl RefSchema<BigId> for BigVal {
    type Attr = RefAttr;
    const REF_TAGS: &'static [&'static str] = &["Part"];

    fn ref_target(&self) -> Option<(RefAttr, &BigId)> {
        match self {
            BigVal::Part(id) => Some((RefAttr::Part, id)),
        }
    }

    fn kind(attr: RefAttr) -> RefKind {
        Val::kind(attr)
    }
}

#[test]
fn entities_and_values_wider_than_64_bits_load_and_are_not_rebuilt() {
    let (parent, child) = (BigId::Position(BIG), BigId::Position(BIG + 1));
    let fact = Fact::new(
        parent.clone(),
        BigVal::Part(child.clone()),
        TS.parse().unwrap(),
        "alice".to_owned(),
        Operation::Assert,
    );
    let (_dir, path, _) = stream_of(&[format!("{}\n", fact.to_line().unwrap())]);
    let sidecar = ReverseIndex::<BigId, BigVal>::sidecar_path(&path);
    let index = ReverseIndex::<BigId, BigVal>::build(&path).unwrap();
    assert_eq!(index.owner(&child), Owner::One(&parent));
    index.save(&sidecar).unwrap();

    assert_eq!(
        ReverseIndex::<BigId, BigVal>::load(&sidecar).unwrap(),
        index
    );
    let (opened_index, opened) = ReverseIndex::<BigId, BigVal>::open_or_build(&path).unwrap();
    assert!(
        matches!(opened, Opened::Updated { update, save: Saved::NotNeeded } if update == extended(0, 0, false)),
        "{opened:?}"
    );
    assert_eq!(opened_index, index);
}

/// A missing sidecar is `NotFound`, like the entity index.
#[test]
fn load_of_a_missing_sidecar_is_not_found() {
    let missing = Index::load("/definitely/not/here.vaet");
    assert!(
        matches!(&missing, Err(IndexError::Io(e)) if e.kind() == io::ErrorKind::NotFound),
        "{missing:?}"
    );
}

/// `NamedTempFile` works as a stream path too.
#[test]
fn a_named_temp_file_stream_builds() {
    let temp = NamedTempFile::new().unwrap();
    write_lines(temp.path(), &[&line(&assert(1, Val::Part(2)))]);
    let index = Index::build(temp.path()).unwrap();
    assert_eq!(index.owner(&2), Owner::One(&1));
}
