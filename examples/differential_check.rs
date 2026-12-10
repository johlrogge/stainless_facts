//! Differential check: before switching a fold to a checkpoint, run the
//! old way and the new way side by side on (a copy of) the production log
//! and compare every answer.
//!
//! ```text
//! cargo run --release --example differential_check --features index -- STREAM
//! ```
//!
//! `STREAM` is copied to a temporary directory: the file you name is only
//! read, and no sidecar is left next to it. Without it, a small stream is
//! generated. The exit status is 1 if anything differs.
//!
//! It compares, per entity and attribute:
//!
//! 1. **Old:** a full re-read of the stream folded with
//!    `aggregate_open_facts_into`, as an app does today on every page.
//! 2. **New, cold:** `Checkpointed<Aggregates<..>>` built from the stream.
//! 3. **New, resumed:** the same, saved after the first half of the lines
//!    and opened again after the rest was appended (what a restart does).
//! 4. **LiveView:** `Checkpointed<LiveView<..>>`, every live value with its
//!    first and last timestamps and source, against the old fold.
//!
//! A resumed open must extend the half-way checkpoint
//! (`Opened::Updated { update: Update::Extended { .. }, .. }`); anything
//! else (a rebuild) counts as a difference, since it did not test a
//! resume. A stream of less than two lines cannot be split, and is
//! reported as too short to test resume.
//!
//! The aggregator here keeps, per attribute tag, a `LiveSet` of values: the
//! naive "what is live" fold. Out of the box, with `Opaque`, every
//! attribute is unknown, so this checks only the unknown-attribute path.
//! To check your own migration, replace [`Live`] with your aggregator (it
//! needs `PartialEq`, `Debug`, `Default`, `Serialize`, `Deserialize`) and
//! `Opaque`/`AnyEntity` with your value and entity types, and compare what
//! your pages show. With your value type, also change the places that rely
//! on `Opaque` having no variant: the `match *value {}` in `Live`'s
//! `assert` and `retract` and in [`view_rows`], and the `continue` on
//! `AttrKey::Known` in `view_rows`, which would otherwise skip every known
//! attribute. Keep running the old fold in production next to the new one
//! for a while, logging any difference, before removing it.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use stainless_facts::index::{Aggregates, CheckpointId, Checkpointed, Opened, Update};
use stainless_facts::{
    aggregate_open_facts_into, Attr, AttrKey, AttrRule, EntityStatus, Fact, FactAggregator,
    FactStreamReader, FoldPolicy, LiveSet, LiveView, ReadError, RefKind, RefSchema, SchemaVersion,
    UnknownAttribute,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;

/// Any entity, kept as its JSON text.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct AnyEntity(String);

impl Serialize for AnyEntity {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        let value: serde_json::Value =
            serde_json::from_str(&self.0).map_err(serde::ser::Error::custom)?;
        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AnyEntity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde_json::Value::deserialize(deserializer).map(|v| AnyEntity(v.to_string()))
    }
}

/// A value type that knows no attribute: every attribute is unknown, so
/// any stream can be checked. Use your own value type for your fold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Opaque {}

impl SchemaVersion for Opaque {}

impl RefSchema<AnyEntity> for Opaque {
    type Attr = ();
    const REF_TAGS: &'static [&'static str] = &[];
    fn ref_target(&self) -> Option<((), &AnyEntity)> {
        match *self {}
    }
    fn kind((): ()) -> RefKind {
        RefKind::Ref
    }
}

type E = AnyEntity;
type V = Opaque;
type S = serde_json::Value;

/// The naive "what is live": per attribute tag, a `LiveSet` of the values
/// (as their JSON text).
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct Live(BTreeMap<String, LiveSet<String, S>>);

impl FactAggregator<E, V, S> for Live {
    fn assert(&mut self, value: &V, _: &S) {
        match *value {}
    }
    fn retract(&mut self, value: &V, _: &S) {
        match *value {}
    }
    fn apply_unknown(&mut self, fact: &Fact<E, UnknownAttribute, S>) {
        let attr = fact.value();
        self.0.entry(attr.t.clone()).or_default().update(
            fact.operation(),
            &attr.v.to_string(),
            *fact.timestamp(),
            fact.source(),
        );
    }
    fn is_retired(&self) -> bool {
        self.0.values().all(LiveSet::is_empty)
    }
}

type Old = HashMap<E, Live>;
type CpAggregates = Checkpointed<Aggregates<E, Live>, E, V, S>;
type CpLive = Checkpointed<LiveView<E, V, S>, E, V, S>;

fn aggregates_id() -> CheckpointId {
    CheckpointId::new("check-aggregates", 1).expect("a safe name")
}

fn live_config() -> (CheckpointId, FoldPolicy<()>) {
    let rule = |_: &AttrKey<()>| AttrRule::default();
    (
        CheckpointId::new("check-live", 1).expect("a safe name"),
        FoldPolicy::new().rule(rule),
    )
}

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// The old way: read every line, fold it. Lines that do not decode are
/// skipped, as `Checkpointed` skips them; an I/O error stops the check.
fn old_fold(path: &Path) -> Outcome<Old> {
    let mut facts = Vec::new();
    for item in FactStreamReader::<E, Attr<V>, S>::open(path)? {
        match item {
            Ok(fact) => facts.push(fact),
            Err(ReadError::Deserialization(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let mut map = Old::new();
    aggregate_open_facts_into(&mut map, facts);
    Ok(map)
}

/// Whether `opened` extended the half-way checkpoint: a resume, not a
/// rebuild. Prints it; counts 1 difference if not.
fn check_resumed(what: &str, opened: &Opened) -> usize {
    let extended = matches!(
        opened,
        Opened::Updated {
            update: Update::Extended { .. },
            ..
        }
    );
    if extended {
        println!("{what}: resumed from the half-way checkpoint: {opened:?}");
        0
    } else {
        println!("{what}: DID NOT RESUME the half-way checkpoint: {opened:?}");
        1
    }
}

/// A live value as compared: JSON text, first and last timestamps, source.
type Row = (String, String, String, String);

/// Every live value of `old`, by entity and tag, in first-assert order.
fn old_rows(old: &Old) -> BTreeMap<(E, String), Vec<Row>> {
    let mut rows = BTreeMap::new();
    for (entity, live) in old {
        for (tag, set) in &live.0 {
            let values: Vec<Row> = set
                .iter()
                .map(|l| {
                    let first = l.first.at.to_rfc3339();
                    let last = l.last.at.to_rfc3339();
                    (l.value.clone(), first, last, l.source.to_string())
                })
                .collect();
            if !values.is_empty() {
                rows.insert((entity.clone(), tag.clone()), values);
            }
        }
    }
    rows
}

/// The same rows, from a `LiveView`.
fn view_rows(view: &LiveView<E, V, S>) -> BTreeMap<(E, String), Vec<Row>> {
    let mut rows = BTreeMap::new();
    for entity in view.entities() {
        let folded = view.view(entity).expect("a listed entity has a view");
        for attr in folded.attrs() {
            let AttrKey::Unknown(tag) = attr.key() else {
                // `Opaque` knows no attribute. With your value type, map
                // known attributes to rows here instead: this skips them.
                continue;
            };
            let values = attr
                .union()
                .iter()
                .map(|l| {
                    let v = match l.value {
                        Attr::Unknown(unknown) => unknown.v.to_string(),
                        // Only for `Opaque`: with your value type, format it.
                        Attr::Known(known) => match *known {},
                    };
                    let first = l.first.at.to_rfc3339();
                    let last = l.last.at.to_rfc3339();
                    (v, first, last, l.source.to_string())
                })
                .collect();
            rows.insert((entity.clone(), tag.clone()), values);
        }
    }
    rows
}

/// Report the differences between two folds; their count.
fn compare<T: PartialEq + std::fmt::Debug>(
    what: &str,
    old: &BTreeMap<(E, String), T>,
    new: &BTreeMap<(E, String), T>,
) -> usize {
    let keys: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    let mut differences = 0;
    for key in keys {
        let (a, b) = (old.get(key), new.get(key));
        if a != b {
            differences += 1;
            if differences <= 10 {
                println!(
                    "  {what}: {} {}:\n    old {a:?}\n    new {b:?}",
                    key.0 .0, key.1
                );
            }
        }
    }
    let verdict = if differences == 0 {
        "same"
    } else {
        "DIFFERENT"
    };
    println!(
        "{what}: {verdict} ({} keys, {differences} differ)",
        old.len().max(new.len())
    );
    differences
}

/// Rows of an aggregates map.
fn rows_of(map: &HashMap<E, Live>) -> BTreeMap<(E, String), Vec<Row>> {
    old_rows(map)
}

fn generate(path: &Path) -> std::io::Result<()> {
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    for i in 0..2_000u32 {
        let e = i % 50;
        let (attr, op) = match i % 7 {
            0..=2 => (format!(r#"{{"t":"Tag","v":"t{}"}}"#, i % 4), "Assert"),
            3 => (format!(r#"{{"t":"Tag","v":"t{}"}}"#, i % 4), "Retract"),
            4 => (format!(r#"{{"t":"Bpm","v":{}}}"#, 100 + i % 3), "Assert"),
            5 => (
                format!(r#"{{"t":"Ratio","v":{}}}"#, f64::from(i) / 7.0),
                "Assert",
            ),
            _ => (format!(r#"{{"t":"Bpm","v":{}}}"#, 100 + i % 3), "Retract"),
        };
        // Some backdated: timestamps go back and forth.
        let at = format!("2024-01-01T00:{:02}:{:02}Z", (i * 13) % 60, i % 60);
        writeln!(out, r#"["e{e}",{attr},"{at}","src{}","{op}"]"#, i % 3)?;
    }
    out.flush()
}

fn main() -> Outcome<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("check.stream");
    match std::env::args().nth(1) {
        Some(source) => {
            std::fs::copy(&source, &path)?;
            println!("stream: a copy of {source}");
        }
        None => {
            generate(&path)?;
            println!("stream: generated");
        }
    }

    let old = old_fold(&path)?;
    let want = rows_of(&old);
    let mut differences = 0;

    // New, cold.
    let cold = CpAggregates::build(&path, aggregates_id())?;
    differences += compare("aggregates, cold", &want, &rows_of(cold.get()));

    // New, resumed: saved after the first half of the lines, then the
    // rest appended and the checkpoint opened again.
    let bytes = std::fs::read(&path)?;
    let half = bytes[..bytes.len() / 2]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);

    // LiveView, cold, against the old fold.
    let live = CpLive::build(&path, live_config())?;
    differences += compare("live view, cold", &want, &view_rows(live.get()));
    let retired = old
        .keys()
        .filter(|e| !matches!(live.get().status(e), EntityStatus::Live));
    let retired = retired.count();
    if retired > 0 {
        println!("live view: {retired} entities in the old fold have nothing live");
        differences += retired;
    }

    let resume_tested = half > 0;
    if resume_tested {
        let split = dir.path().join("split.stream");
        std::fs::write(&split, &bytes[..half])?;
        let _ = CpAggregates::open_or_build(&split, aggregates_id())?;
        let _ = CpLive::open_or_build(&split, live_config())?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&split)?
            .write_all(&bytes[half..])?;

        let (resumed, opened) = CpAggregates::open_or_build(&split, aggregates_id())?;
        differences += check_resumed("aggregates", &opened);
        differences += compare("aggregates, resumed", &want, &rows_of(resumed.get()));

        let (live, opened) = CpLive::open_or_build(&split, live_config())?;
        differences += check_resumed("live view", &opened);
        differences += compare("live view, resumed", &want, &view_rows(live.get()));
    } else {
        println!("stream too short to test resume (it needs two lines or more)");
    }

    if differences > 0 {
        println!("\n{differences} differences");
        std::process::exit(1);
    }
    if resume_tested {
        println!("\nno differences");
    } else {
        println!("\nno differences (cold only: resume not tested)");
    }
    Ok(())
}
