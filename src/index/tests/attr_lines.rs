//! Lines for the value and attribute index tests, and the reader they must
//! agree with: every way of writing an attribute that an
//! [`OpenFact`](crate::OpenFact) reader accepts or rejects.

use super::{pos, BIG};
use crate::{Attr, Fact, OpenFact, Operation, SchemaVersion, StreamPosition};
use proptest::prelude::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub(super) type Id = u64;
pub(super) type F = Fact<Id, Val, String>;
pub(super) type Open = OpenFact<Id, Val, String>;

/// The value type of the tests. `Isrc` is also read under the aliases
/// `ISRC` and `isrc` (which differ from it only in case), as after a
/// rename that kept the old names. `Tags` is a set: lines that list its
/// elements in another order, or one twice, are one value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub(super) enum Val {
    #[serde(alias = "ISRC", alias = "isrc")]
    Isrc(String),
    Score(u32),
    Meta {
        a: u8,
        b: String,
    },
    Flag,
    Big(u128),
    Label(String),
    Tags(BTreeSet<String>),
}

impl SchemaVersion for Val {}

/// [`Val`] with a `Mood` variant added: a reader that learned `Mood`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub(super) enum ValNext {
    #[serde(alias = "ISRC", alias = "isrc")]
    Isrc(String),
    Score(u32),
    Meta {
        a: u8,
        b: String,
    },
    Flag,
    Big(u128),
    Label(String),
    Tags(BTreeSet<String>),
    Mood {
        level: u8,
    },
}

impl SchemaVersion for ValNext {}

/// [`Val`] with a field added to `Meta`, with a default: a reader that
/// learned `c`, of lines written with and without it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub(super) enum ValC {
    #[serde(alias = "ISRC", alias = "isrc")]
    Isrc(String),
    Score(u32),
    Meta {
        a: u8,
        b: String,
        #[serde(default)]
        c: u8,
    },
    Flag,
    Big(u128),
    Label(String),
    Tags(BTreeSet<String>),
}

impl SchemaVersion for ValC {}

/// [`Val`] with the `Score` variant removed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub(super) enum ValLess {
    #[serde(alias = "ISRC", alias = "isrc")]
    Isrc(String),
    Meta {
        a: u8,
        b: String,
    },
    Flag,
    Big(u128),
    Label(String),
    Tags(BTreeSet<String>),
}

impl SchemaVersion for ValLess {}

/// A value type with a catch-all: `#[serde(other)]` reads an attribute
/// with any tag it does not know, and no `v` or a null one, as `Other`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub(super) enum WithOther {
    Isrc(String),
    #[serde(other)]
    Other,
}

impl SchemaVersion for WithOther {}

/// [`WithOther`] with a `Live` variant added: `{"t":"Live"}` is no longer
/// `Other`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub(super) enum WithOtherNext {
    Isrc(String),
    Live,
    #[serde(other)]
    Other,
}

impl SchemaVersion for WithOtherNext {}

/// The lines of the catch-all tests: a known value, then `Live` and `Mood`
/// attributes, which [`WithOther`] reads as `Other`, and only `Mood` of
/// which [`WithOtherNext`] reads as `Other`.
pub(super) fn catch_all_lines() -> Vec<String> {
    vec![
        raw_line(1, r#"{"t":"Isrc","v":"US1"}"#, "Assert"),
        raw_line(2, r#"{"t":"Live"}"#, "Assert"),
        raw_line(3, r#"{"t":"Mood","v":null}"#, "Assert"),
    ]
}

/// [`Val`] at schema version 1.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct ValV1(pub(super) Val);

impl SchemaVersion for ValV1 {
    const SCHEMA_VERSION: u32 = 1;
}

/// A value type whose serialization does not round trip: `Note` has a
/// field another writer sets but this type skips when serializing, and
/// `Pitch` a float that reads back differently (written with `f32`
/// precision).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub(super) enum Lossy {
    Note {
        text: String,
        #[serde(skip_serializing, default)]
        secret: u8,
    },
    Pitch(Approx),
}

impl SchemaVersion for Lossy {}

/// A float kept by its bits, written with `f32` precision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Approx(pub(super) u64);

impl Serialize for Approx {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[allow(clippy::cast_possible_truncation)]
        serializer.serialize_f32(f64::from_bits(self.0) as f32)
    }
}

impl<'de> Deserialize<'de> for Approx {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        f64::deserialize(deserializer).map(|f| Approx(f.to_bits()))
    }
}

/// A `Pitch` attribute that does not survive [`Approx`]'s serialization.
pub(super) const PITCH: &str = r#"{"t":"Pitch","v":0.123456789012345}"#;

/// A `Note` line with the skipped field `secret` set.
pub(super) fn note_line(entity: Id, secret: u8, op: &str) -> String {
    raw_line(
        entity,
        &format!(r#"{{"t":"Note","v":{{"text":"a","secret":{secret}}}}}"#),
        op,
    )
}

/// A value type with a variant that does not serialize as an attribute
/// (a bug in the type): `Bare` has no tag.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Mixed {
    Tagged(Plain),
    Bare(String),
}

impl SchemaVersion for Mixed {}

/// The tagged values of [`Mixed`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub(super) enum Plain {
    Isrc(String),
}

/// A `Tags` value.
pub(super) fn tags(elements: &[&str]) -> Val {
    Val::Tags(elements.iter().map(|s| (*s).to_owned()).collect())
}

/// The `n`th timestamp of the tests, a second apart.
pub(super) fn ts(n: u8) -> String {
    format!("2024-01-15T10:00:0{n}Z")
}

pub(super) fn f_at(entity: Id, value: Val, n: u8, op: Operation) -> F {
    Fact::new(
        entity,
        value,
        ts(n).parse().unwrap(),
        "alice".to_owned(),
        op,
    )
}

pub(super) fn f(entity: Id, value: Val, op: Operation) -> F {
    f_at(entity, value, 0, op)
}

pub(super) fn assert(entity: Id, value: Val) -> F {
    f(entity, value, Operation::Assert)
}

pub(super) fn retract(entity: Id, value: Val) -> F {
    f(entity, value, Operation::Retract)
}

pub(super) fn line(fact: &F) -> String {
    format!("{}\n", fact.to_line().unwrap())
}

/// A line with the attribute given as raw JSON text.
pub(super) fn raw_line(entity: Id, attr: &str, op: &str) -> String {
    format!("[{entity},{attr},\"{}\",\"bob\",\"{op}\"]\n", ts(0))
}

pub(super) fn isrc(s: &str) -> Val {
    Val::Isrc(s.to_owned())
}

pub(super) fn op_text(op: Operation) -> &'static str {
    match op {
        Operation::Assert => "Assert",
        Operation::Retract => "Retract",
    }
}

/// The tag and the JSON text of the `v` of `value`, as serde writes them
/// (`null` for a unit attribute).
pub(super) fn tag_and_v(value: &Val) -> (String, String) {
    if let Val::Big(n) = value {
        return ("Big".to_owned(), n.to_string());
    }
    let json = serde_json::to_value(value).unwrap();
    let tag = json["t"].as_str().unwrap().to_owned();
    let v = json.get("v").cloned().unwrap_or(serde_json::Value::Null);
    (tag, v.to_string())
}

/// `s` with every character but ASCII letters and digits as a `\u`
/// escape.
pub(super) fn escape_all(s: &str) -> String {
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

/// `value` with whitespace, object keys reversed and strings fully
/// escaped, numbers as they are: the same value to any serde reader.
pub(super) fn respace(value: &serde_json::Value) -> String {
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

/// The serialized tag of an attribute as a reader decoded it.
pub(super) fn tag_of<V: Serialize>(attr: &Attr<V>) -> String {
    #[derive(Deserialize)]
    struct Tag {
        t: String,
    }
    // Through text: a `u128` payload does not fit a `serde_json::Value`.
    let json = serde_json::to_string(attr).unwrap();
    serde_json::from_str::<Tag>(&json).unwrap().t
}

/// One line of a generated stream.
#[derive(Debug, Clone)]
pub(super) enum Item {
    /// A fact as `to_line` writes it.
    Fact(F),
    /// The same fact, an `Isrc` written under the alias `ISRC` (`upper`)
    /// or `isrc`.
    Alias(F, bool),
    /// The same fact respaced, `v` before `t`: serde then buffers `v`
    /// without 128-bit integers, so a `Big` is read as unknown.
    Respaced(F),
    /// The same fact in sequence form, `[t, v]`.
    SeqForm(F),
    /// The same fact with keys besides `t` and `v`, which serde ignores.
    ExtraKeys(F),
    /// An attribute `Val` does not know; with an extra key if set, which a
    /// reader rejects.
    Mood(Id, u8, Operation, bool),
    /// An unknown attribute with an integer wider than 64 bits, which a
    /// reader holds as the nearest `f64`, so `BIG` and `BIG + 1` are one
    /// value.
    MoodWide(Id, u8, Operation),
    /// An unknown attribute that is not opted in, as an integer or (if
    /// set) as a float, which a reader tells apart.
    Rating(Id, u8, bool, Operation),
    /// An unknown attribute whose `v` is a float of [`PRECISE_FLOATS`] (by
    /// index), which reads back as itself only if floats are read
    /// correctly rounded.
    Ratio(Id, usize, Operation),
    /// `Meta` with a key twice: `Val` rejects it, so a reader reads it as
    /// unknown, the key's last value kept.
    DupKey(Id, Operation),
    /// `Tags` with its elements (indexes into [`SET_ELEMENTS`]) in the
    /// given order, repeats kept: one set to a reader, whatever the order.
    SetForm(Id, Vec<usize>, Operation),
    /// `Meta { a, b: "" }` as written by [`ValC`], with `c`: `Val` ignores
    /// it, `ValC` reads it.
    MetaC(Id, u8, u8, Operation),
    BadTimestamp(Id),
    /// A provenance that is not a `String`.
    BadSource(Id),
    /// An attribute that is not an object.
    Untagged(Id),
    WrongEntity,
    Garbage,
    Blank,
}

fn fact_line(e: impl std::fmt::Display, attr: &str, at: &str, by: &str, op: Operation) -> String {
    format!("[{e},{attr},{at},{by},\"{}\"]", op_text(op))
}

impl Item {
    /// The line without its terminator.
    pub(super) fn body(&self) -> String {
        let at = |fact: &F| serde_json::to_string(fact.timestamp()).unwrap();
        let t0 = format!("\"{}\"", ts(0));
        let with = |fact: &F, attr: String| {
            fact_line(
                fact.entity(),
                &attr,
                &at(fact),
                "\"alice\"",
                fact.operation(),
            )
        };
        match self {
            Item::Fact(fact) => fact.to_line().unwrap(),
            Item::Alias(fact, upper) => match fact.value() {
                Val::Isrc(s) => {
                    let tag = if *upper { "ISRC" } else { "isrc" };
                    with(fact, format!("{{\"t\":\"{tag}\",\"v\":{}}}", escape_all(s)))
                }
                _ => fact.to_line().unwrap(),
            },
            Item::Respaced(fact) => {
                let (tag, v) = tag_and_v(fact.value());
                let v = match fact.value() {
                    Val::Big(_) => v,
                    _ => respace(&serde_json::from_str(&v).unwrap()),
                };
                with(
                    fact,
                    format!("{{ \"v\" : {v} , \"t\" : {} }}", escape_all(&tag)),
                )
            }
            Item::SeqForm(fact) => {
                let (tag, v) = tag_and_v(fact.value());
                with(fact, format!("[\"{tag}\",{v}]"))
            }
            Item::ExtraKeys(fact) => {
                let (tag, v) = tag_and_v(fact.value());
                with(
                    fact,
                    format!(
                        "{{\"by\":\"tool\",\"t\":\"{tag}\",\"x\":{{\"a\":1,\"a\":[2]}},\"v\":{v},\"n\":1e999}}"
                    ),
                )
            }
            Item::Mood(e, level, op, extra) => {
                let by = if *extra { ",\"by\":\"tool\"" } else { "" };
                let attr = format!("{{\"t\":\"Mood\",\"v\":{{\"level\":{level}}}{by}}}");
                fact_line(e, &attr, &t0, "\"bob\"", *op)
            }
            Item::MoodWide(e, n, op) => {
                let attr = format!("{{\"t\":\"Mood\",\"v\":{}}}", BIG + u128::from(*n));
                fact_line(e, &attr, &t0, "\"bob\"", *op)
            }
            Item::Rating(e, stars, float, op) => {
                let v = if *float {
                    format!("{stars}.0")
                } else {
                    stars.to_string()
                };
                let attr = format!("{{\"t\":\"Rating\",\"v\":{v}}}");
                fact_line(e, &attr, &t0, "\"bob\"", *op)
            }
            Item::Ratio(e, i, op) => {
                let attr = format!("{{\"t\":\"Ratio\",\"v\":{}}}", PRECISE_FLOATS[*i]);
                fact_line(e, &attr, &t0, "\"bob\"", *op)
            }
            Item::DupKey(e, op) => fact_line(
                e,
                r#"{"t":"Meta","v":{"a":1,"a":1,"b":""}}"#,
                &t0,
                "\"bob\"",
                *op,
            ),
            Item::SetForm(e, elements, op) => {
                let elements: Vec<String> = elements
                    .iter()
                    .map(|&i| escape_all(SET_ELEMENTS[i]))
                    .collect();
                let attr = format!("{{\"t\":\"Tags\",\"v\":[{}]}}", elements.join(", "));
                fact_line(e, &attr, &t0, "\"bob\"", *op)
            }
            Item::MetaC(e, a, c, op) => {
                let attr = format!("{{\"t\":\"Meta\",\"v\":{{\"a\":{a},\"b\":\"\",\"c\":{c}}}}}");
                fact_line(e, &attr, &t0, "\"bob\"", *op)
            }
            Item::BadTimestamp(e) => fact_line(
                e,
                r#"{"t":"Isrc","v":"US1"}"#,
                "\"yesterday\"",
                "\"bob\"",
                Operation::Assert,
            ),
            Item::BadSource(e) => {
                fact_line(e, r#"{"t":"Isrc","v":"US1"}"#, &t0, "5", Operation::Assert)
            }
            Item::Untagged(e) => fact_line(e, "\"x\"", &t0, "\"bob\"", Operation::Assert),
            Item::WrongEntity => fact_line(
                "\"e\"",
                r#"{"t":"Isrc","v":"US1"}"#,
                &t0,
                "\"bob\"",
                Operation::Assert,
            ),
            Item::Garbage => "not json".to_owned(),
            Item::Blank => "  ".to_owned(),
        }
    }
}

pub(super) const IDS: [Id; 4] = [1, 2, 3, 4];

/// Floats as Rust and serde_json write them (the shortest text that reads
/// back as the float), most with 17 significant digits. The last one reads
/// one ULP off without serde_json's `float_roundtrip`.
pub(super) const PRECISE_FLOATS: [&str; 4] = [
    "0.30000000000000004",
    "1.0000000000000002",
    "0.1",
    "2.8992814028881753e233",
];

/// The elements a generated `Tags` set draws from.
pub(super) const SET_ELEMENTS: [&str; 3] = ["a", "b", "é"];

pub(super) fn id() -> impl Strategy<Value = Id> {
    prop::sample::select(IDS.to_vec())
}

pub(super) fn value() -> impl Strategy<Value = Val> {
    prop_oneof![
        3 => prop::sample::select(vec!["US1", "GB2", "é/x"]).prop_map(isrc),
        3 => (0..3u32).prop_map(Val::Score),
        2 => (0..2u8, prop::sample::select(vec!["", "é\""]))
            .prop_map(|(a, b)| Val::Meta { a, b: b.to_owned() }),
        1 => Just(Val::Flag),
        2 => (0..2u128).prop_map(|n| Val::Big(BIG + n)),
        2 => prop::sample::select(vec!["x", "y"]).prop_map(|s| Val::Label(s.to_owned())),
        2 => prop::sample::subsequence(SET_ELEMENTS.to_vec(), 0..=2).prop_map(|s| tags(&s)),
    ]
}

pub(super) fn op() -> impl Strategy<Value = Operation> {
    prop::bool::weighted(0.65).prop_map(|is_assert| {
        if is_assert {
            Operation::Assert
        } else {
            Operation::Retract
        }
    })
}

/// A fact at one of three timestamps, so that some are backdated.
pub(super) fn fact() -> impl Strategy<Value = F> {
    (id(), value(), 0..3u8, op()).prop_map(|(e, v, n, op)| f_at(e, v, n, op))
}

pub(super) fn item() -> impl Strategy<Value = Item> {
    prop_oneof![
        8 => fact().prop_map(Item::Fact),
        3 => (fact(), any::<bool>()).prop_map(|(f, upper)| Item::Alias(f, upper)),
        3 => fact().prop_map(Item::Respaced),
        2 => fact().prop_map(Item::SeqForm),
        2 => fact().prop_map(Item::ExtraKeys),
        3 => (id(), 0..2u8, op(), prop::bool::weighted(0.2))
            .prop_map(|(e, l, op, extra)| Item::Mood(e, l, op, extra)),
        1 => (id(), 0..2u8, op()).prop_map(|(e, n, op)| Item::MoodWide(e, n, op)),
        2 => (id(), 0..2u8, any::<bool>(), op())
            .prop_map(|(e, s, float, op)| Item::Rating(e, s, float, op)),
        1 => (id(), 0..PRECISE_FLOATS.len(), op()).prop_map(|(e, i, op)| Item::Ratio(e, i, op)),
        1 => (id(), op()).prop_map(|(e, op)| Item::DupKey(e, op)),
        3 => (id(), prop::collection::vec(0..SET_ELEMENTS.len(), 0..4), op())
            .prop_map(|(e, elements, op)| Item::SetForm(e, elements, op)),
        2 => (id(), 0..2u8, 0..2u8, op()).prop_map(|(e, a, c, op)| Item::MetaC(e, a, c, op)),
        1 => id().prop_map(Item::BadTimestamp),
        1 => id().prop_map(Item::BadSource),
        1 => id().prop_map(Item::Untagged),
        1 => Just(Item::WrongEntity),
        1 => Just(Item::Garbage),
        1 => Just(Item::Blank),
    ]
}

/// Lines (each with a CRLF flag), and an optional torn tail: a line cut
/// short before its newline.
pub(super) type Stream = (Vec<(Item, bool)>, Option<(Id, usize)>);

pub(super) fn stream(max_lines: usize) -> impl Strategy<Value = Stream> {
    (
        prop::collection::vec((item(), any::<bool>()), 0..max_lines),
        prop::option::of((id(), any::<usize>())),
    )
}

/// A stream as the reader reads it.
pub(super) struct Rendered {
    pub(super) bytes: Vec<u8>,
    /// The lines the reader accepts, with their positions, in log order.
    pub(super) accepted: Vec<(StreamPosition, Open)>,
    /// The non-blank lines the reader rejects.
    pub(super) rejected: Vec<StreamPosition>,
    /// The end of the complete lines.
    pub(super) end: StreamPosition,
}

/// The stream's bytes, and what an [`OpenFact`](crate::OpenFact) reader
/// makes of each line.
pub(super) fn render((lines, torn): &Stream) -> Rendered {
    let mut rendered = Rendered {
        bytes: Vec::new(),
        accepted: Vec::new(),
        rejected: Vec::new(),
        end: StreamPosition::START,
    };
    for (item, crlf) in lines {
        let at = pos(rendered.bytes.len());
        let body = item.body();
        rendered.bytes.extend(body.as_bytes());
        rendered
            .bytes
            .extend_from_slice(if *crlf { b"\r\n" } else { b"\n" });
        if matches!(item, Item::Blank) {
            continue;
        }
        match Open::from_line(&body) {
            Ok(fact) => rendered.accepted.push((at, fact)),
            Err(_) => rendered.rejected.push(at),
        }
    }
    rendered.end = pos(rendered.bytes.len());
    if let Some((e, cut)) = torn {
        let body = assert(*e, isrc("US1")).to_line().unwrap();
        rendered
            .bytes
            .extend_from_slice(&body.as_bytes()[..=cut % body.len()]);
    }
    rendered
}

/// The complete lines of `bytes` an [`OpenFact<Id, V, String>`] reader
/// accepts, with their positions, in log order.
pub(super) fn read_as<V: DeserializeOwned>(
    bytes: &[u8],
) -> Vec<(StreamPosition, OpenFact<Id, V, String>)> {
    let mut accepted = Vec::new();
    let mut start = 0;
    while let Some(len) = bytes[start..].iter().position(|&b| b == b'\n') {
        let line = std::str::from_utf8(&bytes[start..start + len]).unwrap_or("");
        if let Ok(fact) = OpenFact::<Id, V, String>::from_line(line) {
            accepted.push((pos(start), fact));
        }
        start += len + 1;
    }
    accepted
}

pub(super) fn temp_stream(bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    std::fs::write(&path, bytes).unwrap();
    (dir, path)
}

/// Write `lines` to `facts.stream` in a fresh directory.
pub(super) fn stream_of(
    lines: &[String],
) -> (tempfile::TempDir, std::path::PathBuf, Vec<StreamPosition>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("facts.stream");
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let starts = super::write_lines(&path, &refs);
    (dir, path, starts)
}

/// The reader's view, checked against itself: the generators produce what
/// they claim.
#[test]
fn the_reader_reads_the_lines_as_the_tests_expect() {
    let read = |attr: &str| Open::from_line(raw_line(1, attr, "Assert").trim());
    let known = |attr: &str| read(attr).unwrap().value().clone();
    assert_eq!(known(r#"{"t":"ISRC","v":"US1"}"#), Attr::Known(isrc("US1")));
    assert_eq!(known(r#"{"t":"isrc","v":"US1"}"#), Attr::Known(isrc("US1")));
    assert_eq!(known(r#"["Isrc","US1"]"#), Attr::Known(isrc("US1")));
    assert_eq!(
        known(r#"{"by":"tool","t":"Isrc","v":"US1","n":1e999}"#),
        Attr::Known(isrc("US1"))
    );
    // `v` before `t` loses a wide integer.
    let late = format!(r#"{{"v":{BIG},"t":"Big"}}"#);
    assert!(matches!(known(&late), Attr::Unknown(_)));
    // Unknown attributes: no extra keys; numbers as `serde_json::Value`.
    assert!(read(r#"{"t":"Mood","v":1,"by":"tool"}"#).is_err());
    assert_ne!(
        known(r#"{"t":"Mood","v":1}"#),
        known(r#"{"t":"Mood","v":1.0}"#)
    );
    let wide = |n: u128| known(&format!(r#"{{"t":"Mood","v":{n}}}"#));
    assert_eq!(wide(BIG), wide(BIG + 1));
    assert!(matches!(
        known(r#"{"t":"Meta","v":{"a":1,"a":1,"b":""}}"#),
        Attr::Unknown(_)
    ));
    assert!(read("\"x\"").is_err());
    // A set is a set, whatever the order and repeats.
    assert_eq!(
        known(r#"{"t":"Tags","v":["b","a","b"]}"#),
        Attr::Known(tags(&["a", "b"]))
    );
    // `Val` ignores a field it does not know; `ValC` defaults one missing.
    let meta = Val::Meta {
        a: 1,
        b: String::new(),
    };
    assert_eq!(
        known(r#"{"t":"Meta","v":{"a":1,"b":"","c":1}}"#),
        Attr::Known(meta)
    );
    let read_c = |attr: &str| {
        OpenFact::<Id, ValC, String>::from_line(raw_line(1, attr, "Assert").trim())
            .unwrap()
            .value()
            .clone()
    };
    assert_eq!(
        read_c(r#"{"t":"Meta","v":{"a":1,"b":""}}"#),
        read_c(r#"{"t":"Meta","v":{"a":1,"b":"","c":0}}"#)
    );
    let bad_source = format!(r#"[1,{{"t":"Isrc","v":"US1"}},"{}",5,"Assert"]"#, ts(0));
    assert!(Open::from_line(&bad_source).is_err());
    // A catch-all reads tags it does not know as known; a new variant
    // takes its own tag.
    let catch_all = |line: &str| {
        let other = OpenFact::<Id, WithOther, String>::from_line(line.trim()).unwrap();
        let next = OpenFact::<Id, WithOtherNext, String>::from_line(line.trim()).unwrap();
        (other.value().clone(), next.value().clone())
    };
    let lines = catch_all_lines();
    assert_eq!(
        catch_all(&lines[1]),
        (
            Attr::Known(WithOther::Other),
            Attr::Known(WithOtherNext::Live)
        )
    );
    assert_eq!(
        catch_all(&lines[2]),
        (
            Attr::Known(WithOther::Other),
            Attr::Known(WithOtherNext::Other)
        )
    );
}
