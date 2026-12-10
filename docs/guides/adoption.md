# Adopting checkpoints, indexes and `LiveView`

A guide for an app that already reads a stainless stream (written for MDMA, but it applies to any app). It assumes the app today:

- **(a)** re-reads the stream from the start on every page and after every write;
- **(b)** parses every line fully to read one entity;
- **(c)** has hand-written "what is live" folds, some with source-aware retracts;
- **(d)** shows projections without provenance (who said it, when).

Each section replaces one of these with a crate feature, then the last sections show how to switch safely: a differential check against the old code on the production log, and a benchmark to run on the target hardware (a Raspberry Pi).

Everything here needs the `index` feature (which implies `io`), from 0.7:

```toml
stainless-facts = { version = "0.7", features = ["index"] }
```

The snippets share these types (a value type with no refs; the `RefSchema` impl is only needed for `LiveView`):

```rust
use serde::{Deserialize, Serialize};
use stainless_facts::{FoldKey, RefKind, RefSchema, SchemaVersion};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum MusicValue {
    Bpm(u16),
    Tag(String),
    Title(String),
}

// Recorded by the sidecars; bump SCHEMA_VERSION (default 0) when lines
// already written change meaning. Adding a variant needs nothing.
impl SchemaVersion for MusicValue {}

// No refs: a LiveView of it folds nothing.
impl RefSchema<String> for MusicValue {
    type Attr = ();
    const REF_TAGS: &'static [&'static str] = &[];
    fn ref_target(&self) -> Option<((), &String)> {
        None
    }
    fn kind((): ()) -> RefKind {
        RefKind::Ref
    }
}

// The attribute of a value, for LiveView's per-attribute rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bpm,
    Tag,
    Title,
}

impl FoldKey<MusicValue> for Kind {
    fn fold_key(value: &MusicValue) -> Self {
        match value {
            MusicValue::Bpm(_) => Kind::Bpm,
            MusicValue::Tag(_) => Kind::Tag,
            MusicValue::Title(_) => Kind::Title,
        }
    }
}
```

## (a) Stop re-reading the stream

### Within a process: read from a position

A reader opened at a `StreamPosition` reads only what was appended after it. Keep the position next to your in-memory state and continue from it after each write or on each page:

```rust
use stainless_facts::{aggregate_open_facts_into, Attr, FactStreamReader, ReadError, StreamPosition};

/// Fold what was appended since `from` into `tracks`; the next `from`.
fn refresh(
    path: &Path,
    from: StreamPosition,
    tracks: &mut HashMap<String, Track>,
) -> Result<StreamPosition, ReadError> {
    let mut reader = FactStreamReader::<String, Attr<MusicValue>, String>::open_at(path, from)?;
    let mut facts = Vec::new();
    for item in reader.by_ref() {
        match item {
            Ok(fact) => facts.push(fact),
            // A line that does not decode: skip it, as the checkpoints do.
            Err(ReadError::Deserialization(_)) => {}
            // An I/O error: stop rather than fold a partial read.
            Err(e) => return Err(e),
        }
    }
    aggregate_open_facts_into(tracks, facts);
    Ok(reader.position())
}
```

(`reader.filter_map(Result::ok)` is shorter, but it also swallows I/O errors, and you would fold whatever was read before one as if it were everything.)

`FactStreamWriter::write_batch` returns the position after the batch. Only a **sole writer** can fold its own batch and continue from that position without reading it back: with several processes appending, another writer's lines may come before yours, and skipping to your position would skip them. Then fold from your previous position (your own lines come back with the others), or use `Checkpointed::update`, which does that. A position is only valid for the file it came from: a prune or any other rewrite invalidates it (`FactStreamReader::is_replaced` tells you), and the fold must start over. The checkpoints below do that check for you.

### Across restarts: keep the fold in a checkpoint

A position in memory does not survive a restart. `Checkpointed` saves the fold next to the stream (`<stream>.proj.<name>`), checks the stream before each use (truncated, replaced, a newer value type), and reads only the appended lines. The two ready-made folds are your existing aggregator (`Aggregates`, next section) and `LiveView` (section (c)).

## (b) Read one entity without parsing every line

`EntityIndex` maps each entity to the positions of its lines (`<stream>.entities`); `read` seeks straight to them:

```rust
use stainless_facts::index::EntityIndex;
use stainless_facts::OpenFact;

fn one_track(path: &Path, id: &str) -> Result<Vec<OpenFact<String, MusicValue, String>>, Box<dyn Error>> {
    // Loads the sidecar and indexes what was appended, or builds it.
    let (index, _opened) = EntityIndex::<String>::open_or_build(path)?;
    let facts = index.read::<Attr<MusicValue>, String, _>(path, id)?;
    // One Result per line: a line that no longer decodes is an error.
    Ok(facts.into_iter().collect::<Result<_, _>>()?)
}
```

In a long-running process keep the index and call `index.update(path)` before reads (it reads only the tail); in a CLI, `open_or_build` per run is cheap (see the benchmark). Fold the returned facts with the same aggregator you use today. For "which entities have attribute X" or "which entity has value Y" use the `AttributeIndex` and `ValueIndex` (README).

**`AttributeIndex::entities_with` or `Folding::entities_with`?** Both list the entities with a live value of an attribute, in first-seen order, under the same ADR-001 rule. Use `AttributeIndex::entities_with(tag)` when you only need to find entities: it indexes every attribute by its tag, needs no `RefSchema` and no rule, and is a sidecar of its own. Use `entities_with(&AttrKey)` on a `LiveView` (section (c)) when you already keep one for its values and provenance: it answers from the view's memory, by your `FoldKey`, at no extra cost. On a `Folding` that absorbs entities, it lists live heads, following the key's `Lineage`, which the index knows nothing about.

## Keep your `FactAggregator`, stop re-reading: `Checkpointed<Aggregates<..>>`

An aggregator you fold with `aggregate_facts_into` today checkpoints without a rewrite. It needs `Serialize`, `Deserialize` and `Default`:

```rust
use stainless_facts::index::{Aggregates, CheckpointId, Checkpointed};
use stainless_facts::FactAggregator;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Track {
    bpm: Option<u16>,
    tags: Vec<String>,
}

impl FactAggregator<String, MusicValue, String> for Track {
    fn assert(&mut self, value: &MusicValue, _: &String) {
        match value {
            MusicValue::Bpm(bpm) => self.bpm = Some(*bpm),
            MusicValue::Tag(tag) if !self.tags.contains(tag) => self.tags.push(tag.clone()),
            _ => {}
        }
    }
    fn retract(&mut self, value: &MusicValue, _: &String) {
        match value {
            MusicValue::Bpm(bpm) if self.bpm == Some(*bpm) => self.bpm = None,
            MusicValue::Tag(tag) => self.tags.retain(|t| t != tag),
            _ => {}
        }
    }
}

type Tracks = Checkpointed<Aggregates<String, Track>, String, MusicValue, String>;

fn tracks(path: &Path) -> Result<Tracks, Box<dyn Error>> {
    // `<stream>.proj.tracks`. Bump the 1 whenever what `Track` does with a
    // fact changes: the checkpoint is then rebuilt rather than resumed.
    let id = CheckpointId::new("tracks", 1)?;
    let (mut tracks, _opened) = Tracks::open_or_build(path, id.clone())?;
    let _bpm = tracks.get().get("track-1").and_then(|t| t.bpm);
    // After your own write, in the same process: read the new lines.
    let _update = tracks.update(path)?; // Extended, or Rebuilt and why
    // Save when it suits you (on exit, or debounced): each save rewrites
    // the whole file.
    tracks.save(Tracks::checkpoint_path(path, &id)?)?;
    Ok(tracks)
}
```

`get()` reads like the `HashMap<String, Track>` you have now.

## (c, d) What is live, with provenance: `Checkpointed<LiveView<..>>`

`LiveView` is the crate's "what is live" fold: per entity and attribute, the live values under the ADR-001 rule, the current one(s) under a per-attribute `Projection` (`Latest`, `Earliest` or `Union`), and for each value its first and last assert and the source of the last. It answers exactly as a fold of an `OpenFact` reader into a `LiveSet` per (entity, attribute), with `LatestWins`/`EarliestWins`/`Union` on top (property-tested, including unknown attributes, aliases, retracts without asserts and backdated timestamps). It is a `Folding` that absorbs nothing, so it checkpoints like one:

```rust
use stainless_facts::index::IndexError;
use stainless_facts::{AttrKey, AttrRule, FoldPolicy, Lineage, LiveView, Projection};

type Live = Checkpointed<LiveView<String, MusicValue, String, Kind>, String, MusicValue, String>;

/// The name and the rule; bump the 1 when the rule changes (it is not saved).
fn live_config() -> Result<(CheckpointId, FoldPolicy<(), Kind>), IndexError> {
    let rule = |key: &AttrKey<Kind>| match key {
        AttrKey::Known(Kind::Tag) => AttrRule::new(Projection::Union, Lineage::Merge),
        // Bpm, Title, and attributes this reader does not know: the latest.
        _ => AttrRule::default(),
    };
    Ok((CheckpointId::new("live", 1)?, FoldPolicy::new().rule(rule)))
}

fn show(path: &Path) -> Result<(), Box<dyn Error>> {
    let (mut live, _opened) = Live::open_or_build(path, live_config()?)?;
    let view = live.get();

    // Every entity with something live, in first-seen order; those with a BPM.
    let _all: Vec<&String> = view.entities().collect();
    let _with_bpm: Vec<&String> = view.entities_with(&AttrKey::Known(Kind::Bpm)).collect();

    if let Some(track) = view.view(&"track-1".to_owned()) {
        let bpm = track.attr(&AttrKey::Known(Kind::Bpm));
        for value in bpm.current() {
            // value.value: &Attr<MusicValue>, value.source: &String,
            // value.first.at / value.last.at: when it became live / was last asserted.
            println!("{:?} by {} since {}", value.value, value.source, value.first.at);
        }
        let _all_tags = track.attr(&AttrKey::Known(Kind::Tag)).current().len();
    }

    // What changed since the checkpoint was loaded: refresh only those.
    let _changed = live.get_mut().take_touched();
    Ok(())
}
```

`status(&e)` tells `Live`, `Retired` (seen, nothing live) and `Unknown` apart. An attribute this reader cannot decode is `AttrKey::Unknown(tag)` and is listed too.

**Touched sets.** `Checkpointed` never saves the touched set of a ready-made projection. After a cold build (`Opened::Built`, `Update::Rebuilt`) it holds every entity; after a load, what the lines read since changed. Drain it with `take_touched` when you have refreshed what depends on it.

**Cost.** A `LiveView` checkpoint keeps every distinct value ever asserted on each entity, live or not (a play per ULID, say), so it grows with history, not with the current state: on the benchmark's generated stream it is larger than the stream itself. Keep high-cardinality event attributes (plays) out of it, by folding them with an aggregator instead, if the file size or load time matters.

## Source-aware retracts

stainless has one liveness rule (ADR-001): a value is identified by (entity, value), so a Retract cancels the equal live value whoever asserted it. `LiveView`, `LiveSet`, `Folding`, the `Pruner` and the indexes all use it. ADR-007 (decision 9) keeps it that way. For claims that must be retractable per source, model them as different facts, the Datomic way:

- **one attribute per source**, `ScannedBpm(u16)` and `UserBpm(u16)`, with the view preferring one (a `Kind` per attribute, and your page picks); or
- **the source inside the value**, `Bpm { bpm: u16, by: Principal }`: a Retract of the scanner's claim then names the scanner and cannot cancel the user's.

New writes should do one of these. For a **legacy log** already written under source-scoped semantics, write that fold as your own `Checkpointable`. It still gets checkpoints, the staleness checks and the law helper. The complete program is [`examples/scoped_liveness.rs`](../../examples/scoped_liveness.rs) (`cargo run --example scoped_liveness --features index`); the projection is:

```rust
use stainless_facts::index::{CheckpointId, Checkpointable, Checkpointed};
use stainless_facts::{Attr, LiveSet, OpenFact, Operation, UnknownAttribute};
use std::borrow::Cow;
use std::collections::BTreeMap;

type Entity = String;
/// The source as written: `tool/origin-kind@version`.
type Source = String;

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
```

Open it and query it like any projection, and check its laws in a unit test over a stream that has what it must survive (retracts by another scope, an attribute your value type does not know, a line no reader accepts, a torn last line):

```rust
let config = (CheckpointId::new("scoped-live", 1)?, scope as ScopeFn);
let (scoped, _opened) = Scoped::open_or_build(&path, config.clone())?;
// [LiveValue { value: Known(Bpm(120)), scopes: [Scope("user/ui")] }]
let bpm = scoped.get().live("track-1", "Bpm")?;

stainless_facts::index::projection_laws::check_laws::<ScopedLive, Entity, Value, Source>(&stream_bytes, config)?;
```

In the example, `bpm-scanner/file@1.0` and `user/ui@3.2` both assert `Bpm(120)`, and `bpm-scanner/file@1.1` retracts it: the scoped view keeps `Bpm(120)`, claimed by `user/ui`, while a `LiveView` of the same stream says the track has nothing live.

**This is a reader view for legacy data.** Everything else in the crate keeps (entity, value) identity, so `LiveView`, `LiveSet`, the `ValueIndex`/`AttributeIndex` and the `Pruner` disagree with this view whenever a Retract's scope differs from the scope that asserted the value: where two scopes assert a value and one retracts it, they say "not live" and this view keeps it, claimed by the other; and where scope B retracts a value only scope A asserted, they cancel it and this view keeps it (B had no claim to cancel). In particular a prune keeps only what ADR-001 considers live: do not prune a log you read with scoped semantics (it would drop the `user/ui` claim above). Plan to migrate such attributes to one of the two models above.

## Migrating: a differential check on the production log

Switch one fold at a time, and before removing the old code, compare it with the new one on (a copy of) the production log. [`examples/differential_check.rs`](../../examples/differential_check.rs) is a runnable harness:

```bash
cp /var/lib/mdma/music.facts /tmp/music.facts.copy
cargo run --release --example differential_check --features index -- /tmp/music.facts.copy
```

It copies the stream again into a temporary directory (nothing is written next to your file) and compares, per entity and attribute, the old way (a full re-read folded with `aggregate_open_facts_into`) with:

1. `Checkpointed<Aggregates<..>>`, built cold;
2. the same, saved after the first half of the lines and opened again after the rest was appended (what a restart after new writes does);
3. `Checkpointed<LiveView<..>>`, cold and resumed: every live value with its first and last timestamps and source.

It prints the first differences and exits with status 1 if there are any. A resumed open that rebuilds instead of extending the half-way checkpoint counts as a difference (it did not test a resume), and a stream of less than two lines is reported as too short to test resume. Out of the box it reads every attribute as unknown (it does not know your types) and compares a naive per-attribute `LiveSet` fold, which works on any stream but checks only the unknown-attribute path. To check your own migration:

- put your entity and value types in place of `AnyEntity` and `Opaque`, and change what relies on `Opaque` having no variant: the `match *value {}` arms, and the `continue` on `AttrKey::Known` in `view_rows`, which would otherwise skip every known attribute;
- put your existing aggregator in place of `Live` (add `PartialEq`, `Debug`, `Serialize`, `Deserialize`, `Default`), and compare what your pages show;
- for a hand-written "what is live" fold, compare its answers per entity and attribute with `LiveView`'s `view(e).attr(key).current()` (value, `first.at`, `last.at`, `source`).

Then run both side by side in production for a while: keep the old fold, compute the new one, log any difference, and only then remove the old code. A difference is either a bug in the old fold (often a retract matched by source, or by timestamp) or in stainless; the crate's rule is that a derived view gives exactly the answers of a fresh fold over an `OpenFact` reader, so report the latter.

## Benchmark on the target: `examples/bench_bootstrap.rs`

Measure bootstrap on the Pi itself, on a copy of the production log, with the copy and its sidecars on the disk the production log is on (`--dir`; the default temporary directory may be a RAM disk, which flatters every row):

```bash
cargo run --release --example bench_bootstrap --features index -- --dir /var/lib/mdma/bench /var/lib/mdma/music.facts
# or a generated stream:
cargo run --release --example bench_bootstrap --features index -- --dir /var/lib/mdma/bench --facts 50000 --entities 5000 --append 100
```

It copies the stream to `--dir` (your file is only read; the copy is writable whatever your file's mode, and gets a final newline if your last line is torn) and prints one table: a full scan (what (a) costs today), `EntityIndex` cold build, warm open and the mean per-entity read ((b)), and `Checkpointed<Aggregates<..>>` and `Checkpointed<LiveView<..>>` cold build, warm open and incremental open after appending `--append` facts. The warm and incremental rows note how many lines the resumed sidecar read, and the run fails if one was rebuilt instead of resumed. Each row is timed once with `Instant`: run it a few times. With `--dir`, the directory is kept: remove it when done.

The benchmark does not know your value type, so an existing stream is read with `Opaque`, a type that knows no attribute. The scan, the entity index and the cold builds cost about what they will with your types, but the warm and incremental opens do not: a checkpoint records each line it read as an unknown attribute and decodes those lines again on the first update after every load, so that a variant your value type learns later is noticed (ADR-007, decision 2). With `Opaque` that is every line, a worst case. Compare a generated stream with and without `--opaque`, and for real numbers put your value type in place of `Opaque` in `main`. The same applies in production: a stream with many attributes your reader does not know pays a re-decode of those lines on every open.

On a development laptop (x86-64, release build), a generated 50,000-fact, 4.4 MiB stream over 5,000 entities read with a known value type gave:

| step | ms |
|------|---:|
| full scan | 29 |
| `EntityIndex` cold / warm | 18 / 4.5 |
| `EntityIndex` read, one entity | 0.03 |
| `Checkpointed<Aggregates>` cold / warm / +100 facts | 60 / 1.3 / 2.6 |
| `Checkpointed<LiveView>` cold / warm / +100 facts | 87 / 55 / 84 |

The `LiveView` checkpoint was 6.6 MiB (every distinct play is kept), so loading and saving it dominates its warm and incremental rows; see Cost above.

## Floats: serde_json `float_roundtrip`

Since 0.7 the crate enables serde_json's `float_roundtrip` feature. Cargo unifies features, so it is on for every serde_json in your build, including your own code, even if you never enabled it (a dependency cannot turn a feature off). What it means for retracts of long floats:

- With `float_roundtrip`, parsing is correctly rounded: for any `f64` written with the shortest round-trip text (what Rust's and serde_json's formatters write), `parse(write(x)) == x`. Without it, a float could be read up to one ULP off.
- An Assert line and its Retract line are both parsed by the same parser in the same build, so comparing a line with a line stays consistent either way: if the writer wrote the same text, they read as the same float.
- The risk is mixing parsers: state persisted from the old parser (a checkpoint or snapshot of your own holding floats read without `float_roundtrip`) compared with lines read now. Re-fold such state from the stream rather than resume it. The crate's own sidecars record their decoding (`decode_version`) and rebuild themselves.
- Text written by a writer that does not print the shortest round-trip form (a fixed number of decimals, say) and compared *as text* can differ from what a reader re-serializes. Compare parsed values, not text.

Verify with your service values with long floats: write each as a fact, read it back, check that the float is bit-identical (`f64::to_bits`), and that a Retract written from the read-back value cancels the Assert in a `LiveView`.
