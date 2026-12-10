//! Source-scoped liveness for a legacy log: a custom `Checkpointable`.
//!
//! ```text
//! cargo run --example scoped_liveness --features index
//! ```
//!
//! stainless has one liveness rule (ADR-001): a value is identified by
//! (entity, value), so a Retract cancels the equal live value whoever
//! asserted it. A log written under *source-scoped* semantics meant
//! something else: a Retract by one source cancels only that source's
//! claim. New data should be modelled the Datomic way instead (one
//! attribute per source, or the source inside the value; ADR-007,
//! decision 9). To *read* such a legacy log, write the scoped fold as a
//! projection of your own, as here, and it still gets checkpoints.
//!
//! This is a reader view for legacy data only. Everything else in
//! stainless keeps (entity, value) identity: `LiveSet`, `LiveView`,
//! `Folding`, the `Pruner`, the value and attribute indexes. This view
//! diverges from them whenever a Retract's scope differs from the scope
//! that asserted the value. Where two scopes assert the same value and one
//! retracts it, they say "not live" and this view says "live, claimed by
//! the other scope". Where scope B retracts a value only scope A asserted,
//! they cancel it and this view keeps it (B had no claim to cancel). In
//! particular, a prune keeps what stainless considers live, so do not
//! prune a log you read this way.
//!
//! Rules of this view:
//!
//! - `scope(source)` maps a raw source to a stable principal. Here: the
//!   tool and the origin kind, with the version ignored, so
//!   `bpm-scanner/file@1.0` and `bpm-scanner/file@1.1` are one scope and an
//!   upgraded tool can still retract what the old version asserted.
//! - A claim is (scope, value). A Retract cancels the claim of its own
//!   scope only.
//! - A value is live while any scope's claim on it is live.

use serde::{Deserialize, Serialize};
use stainless_facts::index::projection_laws::check_laws;
use stainless_facts::index::{CheckpointId, Checkpointable, Checkpointed};
use stainless_facts::{
    Attr, AttrKey, AttrRule, Fact, FactStreamWriter, LiveSet, LiveView, OpenFact, Operation,
    RefKind, RefSchema, SchemaVersion, UnknownAttribute,
};
use std::borrow::Cow;
use std::collections::BTreeMap;

type Entity = String;
/// The source as written: `tool/origin-kind@version`.
type Source = String;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum Value {
    Bpm(u16),
    Genre(String),
}

impl SchemaVersion for Value {}

/// A stable principal: who claims a value, whatever the tool's version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
struct Scope(String);

/// Tool and origin kind, version ignored: `bpm-scanner/file@1.1` is
/// `bpm-scanner/file`.
fn scope(source: &Source) -> Scope {
    Scope(source.split('@').next().unwrap_or(source).to_owned())
}

/// The scope rule a projection is configured with.
type ScopeFn = fn(&Source) -> Scope;

/// One scope's claim on one value.
///
/// The value is kept as whether it was known and its JSON text, not as an
/// `Attr<Value>`: an unknown attribute does not always read back as itself
/// (one whose `v` had a duplicate key reads back as the known value), and
/// a projection must resume to exactly what it saved.
///
/// So two attributes are one value when their known flag and their JSON
/// text are equal. That assumes `Value`'s `Serialize` is injective and
/// consistent with its `Eq`: equal values serialize alike, so a Retract
/// finds its Assert, and different ones differently. A float field breaks
/// it (`-0.0 == 0.0`, but they serialize differently). For an unknown
/// attribute, without serde_json's `preserve_order` feature the keys of
/// `v` are sorted, so key order does not matter, as for stainless's own
/// comparison; with it, they keep the order the line had, and two lines
/// that differ only in key order are two values here and one value for
/// stainless.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Claim {
    scope: Scope,
    known: bool,
    value: String,
}

/// Live claims per entity and attribute tag. `BTreeMap`s, so the state
/// serializes in a fixed order (the law helper compares saved states).
type Claims = BTreeMap<Entity, BTreeMap<String, LiveSet<Claim, Source>>>;

/// The projection: the claims, and the scope rule (not saved).
#[derive(Serialize)]
struct ScopedLive {
    claims: Claims,
    #[serde(skip)]
    scope: ScopeFn,
}

/// What [`ScopedLive`] saves: the claims only.
#[derive(Deserialize)]
struct ScopedLiveCheckpoint {
    claims: Claims,
}

/// One live value of an attribute, with the scopes claiming it.
#[derive(Debug, PartialEq)]
struct LiveValue {
    /// The attribute as a reader decodes it.
    value: Attr<Value>,
    /// The scopes with a live claim, by their first assert.
    scopes: Vec<Scope>,
}

impl ScopedLive {
    /// The live values of attribute `tag` on `entity`, in order of their
    /// first live claim, each with the scopes claiming it.
    fn live(&self, entity: &str, tag: &str) -> serde_json::Result<Vec<LiveValue>> {
        let Some(set) = self.claims.get(entity).and_then(|attrs| attrs.get(tag)) else {
            return Ok(Vec::new());
        };
        let mut values: Vec<(&Claim, Vec<Scope>)> = Vec::new();
        for live in set.iter() {
            let claim = &live.value;
            match values
                .iter_mut()
                .find(|(c, _)| (c.known, &c.value) == (claim.known, &claim.value))
            {
                Some((_, scopes)) => scopes.push(claim.scope.clone()),
                None => values.push((claim, vec![claim.scope.clone()])),
            }
        }
        values
            .into_iter()
            .map(|(claim, scopes)| {
                // Decoded as what it was: an unknown attribute stays one.
                let value = if claim.known {
                    Attr::Known(serde_json::from_str::<Value>(&claim.value)?)
                } else {
                    Attr::Unknown(serde_json::from_str::<UnknownAttribute>(&claim.value)?)
                };
                Ok(LiveValue { value, scopes })
            })
            .collect()
    }
}

impl Checkpointable<Entity, Value, Source> for ScopedLive {
    type Checkpoint = ScopedLiveCheckpoint;
    /// A name and version for the file, and the scope rule. Bump the
    /// version when the rule changes: it is not saved.
    type Config = (CheckpointId, ScopeFn);
    const NAME: &'static str = "scoped-live";
    const VERSION: u32 = 1;

    fn name((id, _): &Self::Config) -> Cow<'static, str> {
        Cow::Owned(id.name().to_owned())
    }

    fn version((id, _): &Self::Config) -> u32 {
        id.version()
    }

    fn origin((_, scope): Self::Config) -> Self {
        ScopedLive {
            claims: Claims::new(),
            scope,
        }
    }

    fn resume(checkpoint: ScopedLiveCheckpoint, (_, scope): Self::Config) -> Self {
        ScopedLive {
            claims: checkpoint.claims,
            scope,
        }
    }

    fn observe(&mut self, fact: OpenFact<Entity, Value, Source>) {
        let (entity, attr, at, source, op) = fact.into_parts();
        let json = serde_json::to_value(&attr).expect("an attribute serializes");
        let tag = json["t"].as_str().unwrap_or_default().to_owned();
        let claim = Claim {
            scope: (self.scope)(&source),
            known: matches!(attr, Attr::Known(_)),
            value: json.to_string(),
        };
        match op {
            Operation::Assert => {
                let attrs = self.claims.entry(entity).or_default();
                attrs.entry(tag).or_default().assert(claim, at, source);
            }
            // Only this scope's claim; a retract of nothing is a no-op.
            Operation::Retract => {
                if let Some(set) = self.claims.get_mut(&entity).and_then(|a| a.get_mut(&tag)) {
                    set.retract(&claim);
                }
            }
        }
    }
}

type Scoped = Checkpointed<ScopedLive, Entity, Value, Source>;

/// For the comparison with stainless's own rule: `Value` has no refs.
impl RefSchema<Entity> for Value {
    type Attr = ();
    const REF_TAGS: &'static [&'static str] = &[];
    fn ref_target(&self) -> Option<((), &Entity)> {
        None
    }
    fn kind((): ()) -> RefKind {
        RefKind::Ref
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("music.facts");
    let at = |s: &str| s.parse::<chrono::DateTime<chrono::Utc>>();
    let fact = |value: Value, ts: &str, by: &str, op| -> Result<_, chrono::ParseError> {
        Ok(Fact::new(
            "track-1".to_owned(),
            value,
            at(ts)?,
            by.to_owned(),
            op,
        ))
    };
    let mut writer = FactStreamWriter::open(&path)?;
    writer.write_batch(&[
        fact(
            Value::Bpm(120),
            "2024-01-01T10:00:00Z",
            "bpm-scanner/file@1.0",
            Operation::Assert,
        )?,
        fact(
            Value::Bpm(120),
            "2024-01-02T10:00:00Z",
            "user/ui@3.2",
            Operation::Assert,
        )?,
        fact(
            Value::Genre("jazz".into()),
            "2024-01-02T11:00:00Z",
            "tagger/web@0.9",
            Operation::Assert,
        )?,
        // The upgraded scanner retracts what its old version asserted.
        fact(
            Value::Bpm(120),
            "2024-01-03T10:00:00Z",
            "bpm-scanner/file@1.1",
            Operation::Retract,
        )?,
        // The tagger retracts its genre: no other scope claims it.
        fact(
            Value::Genre("jazz".into()),
            "2024-01-04T10:00:00Z",
            "tagger/web@1.0",
            Operation::Retract,
        )?,
    ])?;

    // `music.facts.proj.scoped-live`; bump the 1 when `scope` changes.
    let config = || -> Result<_, Box<dyn std::error::Error>> {
        Ok((CheckpointId::new("scoped-live", 1)?, scope as ScopeFn))
    };
    let (scoped, opened) = Scoped::open_or_build(&path, config()?)?;
    println!("opened: {opened:?}");

    let bpm = scoped.get().live("track-1", "Bpm")?;
    println!("track-1 Bpm, scoped: {bpm:?}");
    assert_eq!(
        bpm,
        [LiveValue {
            value: Attr::Known(Value::Bpm(120)),
            scopes: vec![Scope("user/ui".into())],
        }]
    );
    assert!(scoped.get().live("track-1", "Genre")?.is_empty());

    // stainless's own rule disagrees: the scanner's Retract cancels the
    // value, whoever else asserted it.
    let rule = |_: &AttrKey<()>| AttrRule::default();
    let mut own: LiveView<Entity, Value, Source> = LiveView::view_only(rule);
    for fact in stainless_facts::FactStreamReader::<Entity, Attr<Value>, Source>::open(&path)? {
        own.observe_open(&fact?);
    }
    println!(
        "track-1 under ADR-001: status {:?}",
        own.status(&"track-1".to_owned())
    );
    assert!(own.view(&"track-1".to_owned()).is_none());

    // Appended later: read from the checkpoint, not from the start.
    writer.write_batch(&[fact(
        Value::Bpm(121),
        "2024-01-05T10:00:00Z",
        "bpm-scanner/file@1.1",
        Operation::Assert,
    )?])?;
    let (scoped, opened) = Scoped::open_or_build(&path, config()?)?;
    println!("reopened: {opened:?}");
    let bpm = scoped.get().live("track-1", "Bpm")?;
    assert_eq!(bpm.len(), 2);
    println!("track-1 Bpm, scoped: {bpm:?}");

    // The laws of ADR-007 over this stream, with a line no reader accepts,
    // an attribute `Value` does not know (retracted by another scope, so
    // still live) and a torn last line.
    let mut stream = std::fs::read(&path)?;
    stream.extend_from_slice(b"junk\n");
    stream.extend_from_slice(
        br#"["track-2",{"t":"Mood","v":"calm"},"2024-01-06T10:00:00Z","mood/ml@2","Assert"]"#,
    );
    stream.push(b'\n');
    stream.extend_from_slice(
        br#"["track-2",{"t":"Mood","v":"calm"},"2024-01-07T10:00:00Z","user/ui@3.2","Retract"]"#,
    );
    stream.push(b'\n');
    stream.extend_from_slice(br#"["track-2",{"t":"Bpm","v""#);
    check_laws::<ScopedLive, Entity, Value, Source>(&stream, config()?)?;
    println!("laws: ok");

    // The unknown `Mood` stays live (another scope retracted it), and
    // reads back as an unknown attribute.
    let laws = dir.path().join("laws.facts");
    std::fs::write(&laws, &stream)?;
    let scoped = Scoped::build(&laws, config()?)?;
    let mood = scoped.get().live("track-2", "Mood")?;
    println!("track-2 Mood, scoped: {mood:?}");
    assert!(matches!(&mood[..], [LiveValue { value: Attr::Unknown(u), .. }] if u.t == "Mood"));
    Ok(())
}
