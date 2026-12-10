# stainless-facts

A simple, immutable fact stream library inspired by Datomic, designed for systems that need schema evolution and time-travel capabilities.

## What is a Fact Stream?

A fact stream is an append-only log of immutable facts about entities. Each fact represents a single assertion or retraction about an entity's attribute at a specific point in time.

A fact consists of:
- **Entity** (`E`): What the fact is about
- **Value** (`V`): The attribute and its value
- **Timestamp**: When the fact was recorded
- **Source** (`S`): Who/what created this fact
- **Operation**: `Assert` or `Retract`
  - **Assert**: Add or update an attribute value
  - **Retract**: Remove an attribute value (for multi-valued attributes) or explicitly remove a single-valued attribute

Facts are aggregated into useful data structures using the `FactAggregator` trait, which handles both known and unknown attributes gracefully.

## Features

- **Core Fact System**: Immutable, timestamped facts with assert/retract operations
- **Aggregation**: Build domain models from fact streams using `FactAggregator`
- **Zero-Copy Capable**: Builder pattern for efficient aggregation with `Buildable` trait
- **I/O Support** (optional, `io` feature): Thread-safe fact storage with `FactStore`
- **Entity Index** (optional, `index` feature): Read one entity's facts without scanning the stream
- **Reverse Index** (optional, `index` feature): Find who refers to an entity, live or historically; see [Reverse index](#reverse-index-index-feature)
- **Checkpointed projections** (optional, `index` feature): Save a fold next to the stream and resume it, reading only the new lines; see [Checkpointed projections](#checkpointed-projections-index-feature)
- **Pruning**: Compact a stream to what is still live, by a rule you choose (planner in core, file rewrite with `io`); see [Pruning](#pruning)
- **Entity Folding**: Read several entities as one (a re-hashed file, a duplicate identity) through a plain ref fact, as a view; nothing is rewritten and retracting the edge un-folds; see [Entity folding](#entity-folding)
- **Incremental Sync**: Efficiently iterate from any timestamp for distributed systems
- **Async Support** (optional, `tokio` feature): Tokio-based async readers/writers
- **Schema Evolution**: Graceful handling of unknown attributes
- **Time Travel**: Query historical state by filtering facts
- **Audit Trail**: Complete history of all changes

## Optional Features

By default (`default = []`), stainless-facts provides only the core fact types and aggregation logic. The core depends only on `serde`, `serde_json` and `chrono`, and builds for `wasm32-unknown-unknown`.

Enable additional features as needed:

- **`io`**: Enables `FactStore`, `FactStreamReader`/`FactStreamWriter` (and their error types) and synchronous file I/O (adds `fs2`, `parking_lot` and `thiserror` dependencies)
- **`index`**: Enables `EntityIndex`, `read_subtree`, `ReverseIndex`, `ValueIndex` and `AttributeIndex`, rebuildable position indexes by entity, by ref target, by attribute value and by attribute, and `Checkpointed` projections (implies `io`, not `tokio`)
- **`tokio`**: Enables async I/O with tokio (implies `io`)

```toml
# Cargo.toml

# Core only (no file I/O)
stainless-facts = "0.6"

# With synchronous I/O
stainless-facts = { version = "0.6", features = ["io"] }

# With the entity index
stainless-facts = { version = "0.6", features = ["index"] }

# With async I/O
stainless-facts = { version = "0.6", features = ["tokio"] }
```

## Installation

```toml
[dependencies]
stainless-facts = "0.6"

# To use FactStore or the stream reader/writer:
# stainless-facts = { version = "0.6", features = ["io"] }
```

## Serialization Contract

**IMPORTANT**: Your value enum must use serde's adjacently tagged representation:

```rust
use serde::{Serialize, Deserialize};

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]  // Required!
enum MyValue {
    Bpm(u16),
    Title(String),
}
```

This produces the JSON format the fact stream expects:
```json
{"t": "Bpm", "v": 12800}
```

Use the `assert_fact_value_format!` macro to validate your types at compile time.

### Common Mistakes

❌ **Wrong - will fail validation:**
```rust
#[derive(Serialize, Deserialize)]
enum MyValue {
    Bpm(u16),  // Serializes as {"Bpm": 12800} - WRONG!
}

assert_fact_value_format!(MyValue::Bpm(12800));  // This will panic!
```

✅ **Correct - uses adjacently tagged format:**
```rust
use stainless_facts::assert_fact_value_format;

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum MyValue {
    Bpm(u16),  // Serializes as {"t": "Bpm", "v": 12800} - CORRECT!
}

// Validates the format:
assert_fact_value_format!(MyValue::Bpm(12800));
```

## Storage Format

Facts are stored as newline-delimited JSON arrays:

```json
["track1",{"t":"Bpm","v":12800},"2024-01-15T10:00:00Z","alice","Assert"]
["track1",{"t":"Tag","v":"techno"},"2024-01-15T10:01:00Z","alice","Assert"]
["track1",{"t":"Tag","v":"minimal"},"2024-01-15T10:02:00Z","alice","Assert"]
["track1",{"t":"Tag","v":"techno"},"2024-01-20T14:00:00Z","alice","Retract"]
```

## Quick Start

```rust
use stainless_facts::{Fact, Operation, FactAggregator, aggregate_facts, assert_fact_value_format};
use serde::{Serialize, Deserialize};
use std::collections::HashMap;

// Define your value types with the required format
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum MusicValue {
    Bpm(u16),
    Title(String),
    Tag(String),
}

// Validate the format at compile time
assert_fact_value_format!(MusicValue::Bpm(12800));
assert_fact_value_format!(MusicValue::Title("Test".to_string()));
assert_fact_value_format!(MusicValue::Tag("techno".to_string()));

// Define your aggregation structure
#[derive(Default)]
struct Track {
    bpm: Option<u16>,
    title: Option<String>,
    tags: Vec<String>,
}

// Implement the aggregator
impl FactAggregator<String, MusicValue, String> for Track {
    fn assert(&mut self, value: &MusicValue, _source: &String) {
        match value {
            MusicValue::Bpm(bpm) => self.bpm = Some(*bpm),
            MusicValue::Title(title) => self.title = Some(title.clone()),
            MusicValue::Tag(tag) => {
                if !self.tags.contains(tag) {
                    self.tags.push(tag.clone());
                }
            }
        }
    }

    fn retract(&mut self, value: &MusicValue, _retracted_by: &String) {
        match value {
            MusicValue::Tag(tag) => self.tags.retain(|t| t != tag),
            // Clear only when the retracted value is the current one
            MusicValue::Bpm(bpm) => {
                if self.bpm == Some(*bpm) {
                    self.bpm = None;
                }
            }
            MusicValue::Title(title) => {
                if self.title.as_ref() == Some(title) {
                    self.title = None;
                }
            }
        }
    }
}

// Use it
fn main() {
    let facts = vec![
        Fact::new(
            "track1".to_string(),
            MusicValue::Bpm(12800),
            "2024-01-15T10:00:00Z".parse().unwrap(),
            "alice".to_string(),
            Operation::Assert
        ),
        Fact::new(
            "track1".to_string(),
            MusicValue::Tag("techno".to_string()),
            "2024-01-15T10:01:00Z".parse().unwrap(),
            "alice".to_string(),
            Operation::Assert
        ),
    ];

    let tracks: HashMap<String, Track> = aggregate_facts(facts);
    println!("{:?}", tracks.get("track1"));
    // Some(Track { bpm: Some(12800), title: None, tags: ["techno"] })
}
```

## Using FactStore

`FactStore` requires the `io` feature (`stainless-facts = { version = "0.6", features = ["io"] }`), as do the examples in this section and the sync and thread-safety sections below; only the line codec works without it. It provides persistent, thread-safe fact storage with incremental synchronization:

```rust
use stainless_facts::{Fact, FactStore, Operation};
use serde::{Serialize, Deserialize};
use chrono::Utc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum MyValue {
    Name(String),
    Count(u32),
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Open or create a store
    let store: FactStore<String, MyValue, String> = 
        FactStore::open_or_create("data.facts")?;
    
    // Append facts (with timestamp ordering validation)
    let fact = Fact::new(
        "item1".to_string(),
        MyValue::Count(42),
        Utc::now(),
        "system".to_string(),
        Operation::Assert,
    );
    store.append(fact)?;
    
    // Time-travel query - facts at or after a timestamp.
    // Items are `Result<Fact, ReadError>`: a malformed line or I/O error is
    // yielded as an `Err`, not silently treated as the end of the stream.
    let since = "2024-01-15T00:00:00Z".parse()?;
    for fact in store.iter_from(since) {
        let fact = fact?;
        println!("Fact: {:?}", fact);
    }
    
    Ok(())
}
```

`iter_from` scans the file from the start and compares timestamps; it is not a sync mechanism. To sync, use `StreamPosition` (below).

### Syncing with StreamPosition (`io`)

Timestamps are not unique (a batch shares one), so they cannot mark where you stopped. A `StreamPosition` is an opaque byte position of the next unread line. `append`, `append_batch` and `FactStreamWriter::write_batch` return the position just past what they wrote; it is `Serialize`/`Deserialize`, so you can persist it:

```rust
use stainless_facts::StreamPosition;

// Writing returns the position after the written lines
let position: StreamPosition = store.append(fact)?;
let saved = serde_json::to_string(&position)?;   // persist wherever you like

// Later: resume exactly after that position
let position: StreamPosition = serde_json::from_str(&saved)?;
let mut reader = store.read_at(position)?;
for fact in &mut reader {
    let fact = fact?;
    // apply fact...
}
let saved = reader.position();                   // position after the last complete line
```

`StreamPosition::START` reads from the beginning. A position past the end of the file, or not on a line boundary, fails with `ReadError::InvalidPosition`. `AsyncFactStore::read_at` is the async twin (`tokio` feature).

Relays that forward lines without decoding them can use `read_lines_at(path, position, limit)` (`read_lines_at_async` with `tokio`), which returns up to `limit` raw lines and the position for the next page:

```rust
let (lines, next) = stainless_facts::read_lines_at("data.facts", position, 500)?;
```

### Line codec

The storage format is owned by the crate. `Fact::to_line`, `Fact::from_line` and `peek_entity` are available in core (no `io` feature) and match what the stream writers produce:

```rust
let line: String = fact.to_line()?;                       // one line, no trailing '\n'
let fact: Fact<String, MyValue, String> = Fact::from_line(&line)?;
let entity: String = stainless_facts::peek_entity(&line)?; // decodes only the entity
```

`peek_entity` works without knowing the line's value type, for example to route lines by entity. `peek_entity_and_tag` also returns the attribute's `t` tag, to route by attribute.

### Thread Safety

Reads never block writes:
- Readers take no locks and yield only complete (newline-terminated) lines, so a line still being appended is left for the next read
- Writers take an exclusive file lock for the duration of each write and release it afterwards
- `FactStore` also holds a mutex around appends, so the timestamp-ordering check and the write are atomic across threads
- A write waits up to 5 s (`DEFAULT_LOCK_TIMEOUT`) in total for the lock before failing, including any reopens of a replaced stream; change it with `FactStore::with_lock_timeout(Duration)` and read it with `lock_timeout()`
- Windows caveat: file locks there are mandatory (`LockFileEx`), so a read that overlaps a write can block or fail; on Unix they are advisory and readers are never blocked
- Replaced streams: the lock belongs to the open file, and a rewrite that renames a new file over the stream's path replaces that file. On Unix, writers check under the lock that their open file is still the one at the path, and reopen and retry if not, so appends land in the new file rather than the unlinked old one. A rewriter must take the stream's exclusive lock, check that its open file is still the file at the path, and keep the lock until after the rename; otherwise a write can land on the unlinked file. A deleted stream is not recreated by a long-lived writer: its write fails with `WriteError::Replaced` and writes nothing. Readers keep reading the file they opened; a tailing reader can call `is_replaced()` and reopen (from the start: old positions do not carry over). Replacement is not detected on other platforms, so there replace a stream only while no writer or reader has it open

### Timestamp Ordering

`FactStore` enforces timestamp ordering. A batch is rejected as a whole, with nothing written, if any fact is older than the latest fact in the store or older than the fact before it in the same batch. Equal timestamps are allowed:

```rust
// This will fail if facts are out of order
store.append_batch(&facts)?;  // Returns StoreError::TimestampOrdering
```

## Aggregation Patterns

### Simple Aggregation

Use `aggregate_facts` when your aggregator is the final result:

```rust
#[derive(Default)]
struct Track {
    bpm: Option<u16>,  // Optional fields - no validation
    title: Option<String>,
}

let tracks: HashMap<String, Track> = aggregate_facts(facts);
```

### Zero-Copy Aggregation with Validation

Use `aggregate_and_build` with the `Buildable` trait for zero-copy aggregation with validated results. The builder borrows data during fact processing, and only clones it when producing the final validated output:

```rust
use stainless_facts::{FactAggregator, Buildable, aggregate_and_build};
use std::borrow::Cow;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum MusicValue<'a> {
    #[serde(borrow)]
    Title(Cow<'a, str>),
}

#[derive(Default)]
struct TrackBuilder<'a> {
    title: Option<Cow<'a, str>>,  // Borrows during aggregation
}

struct Track {
    title: String,  // Required! Owns after building
}

impl<'a> Buildable for TrackBuilder<'a> {
    type Output = Track;
    type Error = BuildError;

    fn build(self) -> Result<Track, BuildError> {
        Ok(Track {
            title: self.title.ok_or(BuildError::MissingTitle)?.into_owned(),  // Clone only here
        })
    }
}

// Zero-copy during aggregation, validation on build
match aggregate_and_build::<_, _, _, TrackBuilder, _>(facts) {
    Ok(tracks) => println!("Built {} tracks", tracks.len()),
    Err(e) => eprintln!("Build failed: {}", e),
}
```

Key benefits:
- **Zero allocations during aggregation**: Borrows with `Cow<'a, str>`
- **Validation**: Required fields enforced at build time
- **Single clone**: Data cloned only once when building final output

### Seeing the Whole Fact with `apply`

`FactAggregator::apply(&Fact)` is the one hook every fold calls per fact. The default dispatches to `assert`/`retract`; override it when you need the timestamp or entity (`assert` and `retract` stay required):

```rust
fn apply(&mut self, fact: &Fact<String, MusicValue, String>) {
    if let MusicValue::Bpm(bpm) = fact.value() {
        if fact.operation() == Operation::Assert {
            self.bpm = Some((*bpm, *fact.timestamp()));
        }
    }
}
```

### Incremental Folding

`aggregate_facts_into` folds new facts into an existing map and returns the touched set: every key at least one fact was dispatched to, a superset of the keys whose state changed. Keys not in the set are guaranteed unchanged. A retract against an unknown entity is a no-op (no entry, not touched). Folding a suffix into the fold of a prefix gives the same map as folding everything. `retain_touched` then sweeps only those keys:

```rust
use stainless_facts::{aggregate_facts_into, retain_touched};

let mut tracks: HashMap<String, Track> = HashMap::new();
let touched = aggregate_facts_into(&mut tracks, new_facts);

// Drop touched tracks that ended up without a title
retain_touched(&mut tracks, &touched, |_key, track| track.title.is_some());
```

Override `FactAggregator::is_retired` to remove an aggregate automatically when a retract leaves it empty. Its key stays in the touched set, and a later assert recreates it.

### Keyed Init

`aggregate_facts_into_with` builds new entities from their key instead of `Default`, so `A` needs no `Default` impl:

```rust
let touched = aggregate_facts_into_with(&mut tracks, new_facts, |id: &String| Track::new(id));
```

`init` runs only when an assert reaches an entity not in the map.

## Unknown Attributes (Schema Evolution)

A reader whose value enum predates a newer writer would fail to deserialize the new attributes. Read the stream as `OpenFact<E, V, S>` instead: an attribute `V` cannot decode becomes `Attr::Unknown(UnknownAttribute { t, v })` (a missing `v` is `null`, and is re-emitted as `"v":null`) rather than an error. This includes a known tag whose payload changed type; deserialize plain `Fact` if you want that to be an error. Anything that is not an object with a string `t` and no keys other than `t` and `v` is still an error.

Fold open facts with `aggregate_open_facts_into` (or `aggregate_open_facts_into_with` for keyed init). Known facts go to `apply`; unknown ones go to `apply_unknown`, which by default calls `assert_unknown`/`retract_unknown`:

```rust
use stainless_facts::{aggregate_open_facts_into, FactAggregator, OpenFact};
use serde_json::Value as JsonValue;

impl FactAggregator<String, MusicValue, String> for Track {
    // ... assert/retract implementations ...

    fn assert_unknown(&mut self, attribute: &str, value: &JsonValue, _source: &String) {
        self.unknown.push((attribute.to_owned(), value.clone()));
    }
}

let line = r#"["track1",{"t":"Rating","v":5},"2024-01-15T10:00:00Z","alice","Assert"]"#;
let fact: OpenFact<String, MusicValue, String> = serde_json::from_str(line)?;

let mut tracks: HashMap<String, Track> = HashMap::new();
aggregate_open_facts_into(&mut tracks, vec![fact]);
```

Override `apply_unknown(&Fact<E, UnknownAttribute, S>)` if you need the timestamp or entity of an unknown fact. Unknown facts follow the same entity, touched-set and `is_retired` rules as known ones. Parsing lines needs only `serde_json`; reading them from a file via `FactStreamReader` requires the `io` feature.

## Cardinality Patterns

### Single-Valued (Latest Wins)

```rust
fn assert(&mut self, value: &MusicValue, _source: &String) {
    match value {
        MusicValue::Bpm(bpm) => self.bpm = Some(*bpm),  // Overwrites previous
        // ...
    }
}
```

### Multi-Valued (Accumulates)

```rust
fn assert(&mut self, value: &MusicValue, _source: &String) {
    match value {
        MusicValue::Tag(tag) => {
            if !self.tags.contains(tag) {
                self.tags.push(tag.clone());  // Accumulates
            }
        }
        // ...
    }
}

fn retract(&mut self, value: &MusicValue, _retracted_by: &String) {
    match value {
        MusicValue::Tag(tag) => {
            self.tags.retain(|t| t != tag);  // Removes specific value
        }
        // ...
    }
}
```

## Retraction semantics

A retract is matched by value, never by timestamp or source. The rule (see [ADR-001](docs/adr/001-retraction-identity-and-occurrence-modelling.md)):

> Identity of an assertion is (entity, value), where value is the whole tagged attribute `{t, v}`, compared with `V: Eq`. A value `v` is live on entity `e` iff the last fact on `(e, v)` in log order is an Assert.
> - A Retract cancels the live `(e, v)` if there is one; otherwise it is a no-op, not an error.
> - Asserting an already-live `(e, v)` is redundant for liveness. There is never more than one live copy, so one Retract always removes it.
> - A fact's timestamp and source describe *that line*: when it was recorded and by whom. On a Retract they describe the retraction, never the assertion it cancels. They are never part of matching.
> - `V`'s `Eq` is the retract identity, so it must be structural. Payloads that aren't `Eq` (e.g. floats with NaN) are unsuitable for retractable attributes. For unknown attributes, identity is `UnknownAttribute` equality (`t` plus JSON `v`). Note that JSON `1` and `1.0` differ.

The `retracted_by` parameter of `FactAggregator::retract` is the provenance of the retraction, not a match key. The folds only dispatch facts to your aggregator and do not enforce the rule; your `retract` implements it, or delegates to `LiveSet` (see [Fold strategies](#fold-strategies)).

### Alignment with Datomic

This follows Datomic on E/A/V identity, redundant re-asserts, redundant retracts, a retraction carrying the retracting transaction's time, and keeping provenance out of identity.

One deliberate departure: **cardinality-one is a view, not a write-time constraint.** Stainless writes no implicit retract. For a single-valued attribute, "current" is the most recent live value, so retracting it falls back to the previous live value (retracting a user BPM override restores the scanned BPM). To replace a value, write `Retract(old)` and `Assert(new)` in one batch. The live set of a frequently edited scalar grows until old values are retracted.

### Model occurrences as distinct values

Two equal asserts are one live value, so repeated events (plays) cannot be retracted individually. Give each occurrence its own identity inside the value, using an id minted by the writer (e.g. a ULID/UUIDv7; stainless does not depend on `ulid`):

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum MusicValue {
    // `PlayId` is any Eq id type, e.g. a ULID/UUIDv7 minted by the writer
    Played { play: PlayId, started_at: DateTime<Utc> },
    // ...
}
```

Domain time (`started_at`) lives in the value; the fact's timestamp is record time. Retracting that exact value removes that one play, and a UI can list the live values, each carrying its id. Use a separate entity (`Play(id)` with its own attributes) only when a play has several independently retractable attributes.

## Fold strategies

The `live` module implements the retraction rule for you. `LiveSet<V, S>` holds the live values of one attribute on one entity, each with the stamp of its first and latest assert and the source of the latest. It needs only `V: Eq`, so float payloads (with a hand-written `Eq`) and `Attr`/`UnknownAttribute` work. Three thin views pick what an aggregate reads:

- `LatestWins`: a scalar; `current()` is the most recently asserted live value.
- `EarliestWins`: a scalar; `current()` is the first asserted live value.
- `Union`: a multi-valued attribute; `values()` lists every live value in first-assert order.

Feed each set from your aggregator's `apply` (it needs the timestamp), routing each attribute to its set with `update`, and use `is_empty()` for `is_retired`:

```rust,ignore
#[derive(Default)]
struct Track {
    bpm: LatestWins<u16, String>,
    tags: Union<String, String>,
}

impl FactAggregator<TrackId, MusicValue, String> for Track {
    fn apply(&mut self, fact: &Fact<TrackId, MusicValue, String>) {
        let (op, at, by) = (fact.operation(), *fact.timestamp(), fact.source());
        match fact.value() {
            MusicValue::Bpm(bpm) => { self.bpm.update(op, bpm, at, by); }
            MusicValue::Tag(tag) => { self.tags.update(op, tag, at, by); }
        }
    }
    fn assert(&mut self, _: &MusicValue, _: &String) { unreachable!("apply handles every fact") }
    fn retract(&mut self, _: &MusicValue, _: &String) { unreachable!("apply handles every fact") }
    fn is_retired(&self) -> bool { self.bpm.is_empty() && self.tags.is_empty() }
}
```

With Bpm 120 (t1, scanner), Bpm 130 (t2, user), Bpm 120 (t3, user), `bpm.current()` is 120: the re-assert of 120 adds no copy but makes it current again. Retracting 120 then falls back to 130.

- A retract matches on value only; its timestamp and source are never compared. A retract of a value that is not live is a no-op.
- A redundant re-assert adds no copy. It refreshes the value's latest stamp and source if it is more recent, and always keeps its first stamp, so a backdated re-assert changes nothing.
- Recency is by timestamp, then by the set's own assert counter, so ties on equal timestamps go by log order. That order is fold-local: two folds agree on it if their sets saw the same-timestamp asserts in the same relative order, as byte-identical replicas do.
- Live sets grow until old values are retracted. To replace a value, write `Retract(old)` and `Assert(new)` in one batch.

The sets are `Serialize`/`Deserialize`, assert counter included, so a checkpointed fold resumes exactly. The `live` module docs have a complete, tested aggregator example.

## Sub-entities (component refs)

A sub-entity (a cue position in a track, say) is an ordinary entity with an opaque id minted by the writer, such as `Entity::Position(ulid)`. Nothing about its owner is encoded in the id; its data, including an ordering offset, are plain facts on it (`At(offset)`, `Label(..)`).

Ownership is a **component ref on the parent**: the parent carries a cardinality-many attribute, `Part(child)`. As in Datomic, where `:db/isComponent` is declared on the parent's attribute, the flag goes on the parent. The parent's own facts then say what it owns, so reading a parent's children needs no reverse index. A value type declares its refs by implementing `RefSchema`, and `assert_ref_schema!` checks in a unit test that `REF_TAGS` lists every ref attribute.

- **Single owner is enforced by the view, not by writes.** `RefIndex::owner` is `Owner::One(parent)`, `Owner::Orphan` (no live edge) or `Owner::Conflicted(parents)`. A conflicted child is placed under no parent and is listed by `RefIndex::conflicts`; orphans are listed by `orphans`. Neither falls back to "latest wins".
- **Re-parent with `replace` in one batch:** `Retract(old_parent, Part(c))` then `Assert(new_parent, Part(c))`. Nothing is replaced implicitly on read.
- **Write the child's facts and its edge in one batch, edge last.** A torn tail then leaves at worst an orphan with data, never an edge to a child with no data.
- Edge liveness is the ADR-001 rule above. Refs inside `Attr::Unknown` are invisible to the reader.

Reading is two-phase. Fold as usual while teeing the facts into a `RefIndex`, then ask the index which parents to re-project (`touched_parents`) and read their children in order (`ordered_children`; ties break by entity id, unplaced children are listed separately):

```rust
use stainless_facts::{
    aggregate_facts_into_with, assert_ref_schema, ordered_children, touched_parents,
    RefIndex, RefKind, RefSchema,
};

// `Value` is adjacently tagged; Part(Entity) is the component ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum RefAttr { Part }

impl RefSchema<Entity> for Value {
    type Attr = RefAttr;
    const REF_TAGS: &'static [&'static str] = &["Part"];
    fn ref_target(&self) -> Option<(RefAttr, &Entity)> {
        match self {
            Value::Part(child) => Some((RefAttr::Part, child)),
            _ => None,
        }
    }
    fn kind(_: RefAttr) -> RefKind { RefKind::Component }
}
assert_ref_schema!(Value::Part(Entity::Position(1)), Value::At(0));

// Phase 1: fold as usual, teeing the facts into the index.
let mut refs = RefIndex::new();
let mut nodes: HashMap<Entity, Node> = HashMap::new();
let touched = aggregate_facts_into_with(
    &mut nodes,
    facts.into_iter().inspect(|f| refs.observe(f)),
    |_| Node::default(),
);

// Phase 2: lift touched children to their parents, re-project only those.
for parent in touched_parents(&touched, &mut refs) {
    let ordered = ordered_children(&refs, &parent, &nodes, |_, node| node.at);
    // ordered.placed: Vec<(&Entity, &Node)>, sorted by (At, id)
    // ordered.unplaced: children with no aggregate or no key
}
```

The full runnable version is the `stainless_facts::refs` module doc. Reading a parent's children cold, without scanning the stream, is `read_subtree` in the entity index (below); general reverse references ("what points at X") are the `ReverseIndex` ([Reverse index](#reverse-index-index-feature)), and lookups by value ("which entity has this id") the `ValueIndex` ([Value index](#value-index-index-feature)). See [ADR-002](docs/adr/002-sub-entities-component-refs.md) for the decision and the rejected child-side alternative.

## Entity index (`index` feature)

The log is the primary index: everything, in time order. The `index` feature adds derived indexes (after Datomic's), each a sidecar file next to the stream, always rebuildable, and safe to delete:

| Index | Answers | Type | Sidecar |
|-------|---------|------|---------|
| Log (the stream) | everything, in time order | `FactStreamReader` | - |
| EAVT | the lines of one entity | `EntityIndex` | `<stream>.entities` |
| VAET | who refers to X ([Reverse index](#reverse-index-index-feature)) | `ReverseIndex` | `<stream>.vaet` |
| AVET | which entity has this value, for opted-in attributes ([Value index](#value-index-index-feature)) | `ValueIndex` | `<stream>.avet` |
| AEVT | which entities have this attribute, for every attribute ([Attribute index](#attribute-index-index-feature)) | `AttributeIndex` | `<stream>.aevt` |

See [ADR-006](docs/adr/006-index-family.md) for the family.

A stream is read front to back, so showing one entity (one track out of a 7 MB stream) would mean scanning all of it. `EntityIndex` maps each entity to the positions of its lines, so `read` seeks straight to them. It is derived from the stream, always rebuildable, and deleting it is safe. It is V-blind: lines are classified by their entity alone, so lines with attributes this reader does not know are still indexed.

```rust
use stainless_facts::index::EntityIndex;

// Load `data.facts.entities` and update it with what was appended since,
// or build it if it is missing or unusable; saves it if anything changed.
// A failed save is reported in `opened` (`Saved::Failed`), not as an error.
let (index, opened) = EntityIndex::<String>::open_or_build(store.path())?;

let positions = index.positions("item1");      // &[StreamPosition], ascending
let facts = index.read::<MyValue, String, _>(store.path(), "item1")?;
for fact in facts {
    let fact = fact?;                          // inner Result: one per line
    // ...
}
```

`entities()` lists the indexed entities in first-appearance order. Lines whose entity does not decode as `E` are listed by `skipped()`.

For a parent and everything it owns through component refs (see Sub-entities above), `read_subtree` reads the root and its transitive components, and returns the facts in log order with a `RefIndex` built from them:

```rust
use stainless_facts::index::read_subtree;

let sub = read_subtree::<Entity, Value, String>(&index, store.path(), &root)?;
// sub.facts: Vec<OpenFact<..>> in log order; sub.refs: RefIndex; sub.entities: root first
let mut nodes: HashMap<Entity, Node> = HashMap::new();
aggregate_open_facts_into_with(&mut nodes, sub.facts, |_| Node::default());
let ordered = ordered_children(&sub.refs, &root, &nodes, |_, node| node.at);
```

Only the subtree's own entities are read, so a conflicting component edge from a parent outside the subtree is not visible; see the `read_subtree` docs.

### Staleness and rebuild

Before each use the index checks that the stream still extends what it indexed: the stream is not shorter than the indexed part (`Truncated`), the 4 KiB before the indexed end hash (FNV-1a 64) to what they did (`Replaced`), and lines previously skipped still do not decode as `E` (`EntityTypeChanged`). `update` rebuilds a stale index and reports why in `Update::Rebuilt`; `read` returns `IndexError::Stale` instead. The check is cheap, not exhaustive: a same-length change outside that window is not detected by `update`. `read` and `read_subtree` also check that each position they read is still a line start and that its line still belongs to its entity (else `Moved`), but a rewrite that keeps the entity goes unnoticed, so delete the sidecar after editing old lines by hand. See [ADR-003](docs/adr/003-entity-index-sidecar.md).

### In a long-running process or a CLI

`update` works in memory and only scans what was appended, so a long-running process (a node) can keep the `EntityIndex` in memory and call `update(store.path())` per request. A short-lived CLI benefits from the sidecar: `open_or_build` loads it, scans only the new tail, and saves it atomically. `FactStore` does not maintain the index on append.

The index does blocking file I/O. From async code, call it inside `tokio::task::spawn_blocking`.

## Reverse index (`index` feature)

`EntityIndex` answers "what is on X". `ReverseIndex` answers the other question, "who refers to X", without scanning the stream: for every ref target it lists the referring entities and their ref values, with whether each is still live and the positions of its lines. Plain refs and component refs are both indexed. It is built, updated, checked and saved like the entity index, in `<stream>.vaet`.

```rust
use stainless_facts::index::ReverseIndex;

// Load `data.facts.vaet` and update it, or build it; saves it if anything changed.
let (index, opened) = ReverseIndex::<Entity, Value>::open_or_build(store.path())?;

// Which setlist items and playlists refer to this track now?
for referrer in index.refs_to(&track) {
    // referrer.source: &Entity   referrer.attr: RefAttr   referrer.kind: RefKind
    // referrer.value: &Value     referrer.live: bool      referrer.positions: &[StreamPosition]
}

// Everyone who ever did, including retracted refs.
let ever = index.ref_history(&track).count();

// Competing `Replaces` claims on a track.
let claims = index.refs_to(&track).filter(|r| r.attr == RefAttr::Replaces).count();

// Who owns this entity through component refs: Owner::{One, Orphan, Conflicted}.
let owner = index.owner(&entry);

// The lines themselves: every line of every referrer, live or not, in log order.
let lines = index.read_referrers::<String, _>(store.path(), &track)?;
for fact in lines {
    let fact = fact?;                          // inner Result: one per line
    // fold them, or filter by `refs_to`, to get the current state
}
```

`ReverseIndex::<E, V>` needs `V: RefSchema<E>` and `Eq` (not `Hash`). `refs_to` lists the live referrers (the last line with that source and value is an Assert, as in ADR-001) and `ref_history` all of them, both in first-appearance order. A `Referrer` is identified by `(source, value)`, so one source can refer to a target through several attributes, each a referrer of its own. `Referrer` is `#[non_exhaustive]`: read its fields, and use `..` to destructure. `owner` gives the same answer as `RefIndex::owner` after a fold of the stream. `targets()` lists the indexed targets, which stay listed when no referrer is live. `sidecar_path` gives `<stream>.vaet`, and `load`, `save`, `update`, `end`, `indexed` and `skipped` work as for `EntityIndex`.

`read_referrers` reads only the referrers' positions, and checks that each line still has its referrer's source and value (else `IndexError::Stale(Staleness::Moved)`). Lines appended after the index's `end` are not included; `update` first to include them.

### What it sees and when it rebuilds

Unlike `EntityIndex`, the reverse index is not V-blind: it reads the entity and the attribute's tag of each line (`peek_entity_and_tag`) and skips lines whose tag is not in `RefSchema::REF_TAGS`. A ref-tagged line is decoded; one that does not decode is listed by `skipped()`. So refs inside unknown attributes (`Attr::Unknown`) are invisible until you upgrade to a reader that knows them; the index then rebuilds.

The sidecar records the entity type, the value type, the sorted ref tags and `SchemaVersion::SCHEMA_VERSION` (`ReverseIndex` needs your value type to implement `SchemaVersion`; an empty `impl` will do). A sidecar for others is not loaded (`IndexError::HeaderMismatch`, or `EntityTypeMismatch` for the entity type) and `open_or_build` rebuilds. Bump `SCHEMA_VERSION` (default `0`) when what a ref attribute's payload means changes while its tag and the value type's name stay the same, for example a ref that moves to another field. A payload that old lines no longer decode with needs no bump: the first `update` after a `load` re-checks the skipped lines, and if one now decodes the index is rebuilt with `Staleness::SchemaChanged`. Truncated, Replaced and Moved are as for `EntityIndex`, with the same cheap-not-exhaustive check.

Pruning needs nothing special: a prune rewrites the stream, the check sees it, and the next `update` or `open_or_build` rebuilds.

### Routing lines by attribute

`peek_entity_and_tag` is public, for a router that wants the entity and the attribute's tag without knowing the value type:

```rust
let (entity, tag): (String, String) = stainless_facts::peek_entity_and_tag(&line)?;
```

## Value index (`index` feature)

`ValueIndex` answers "which entity has this value?" without scanning the stream: which track has this ISRC, this content hash, this purchase id. For each attribute you opt in, by tag, and each of its values, it lists the entities holding it, with whether the value is still live on each and the positions of its lines. As in Datomic, where AVET covers only attributes with `:db/index`, you choose the attributes: indexing every value would bloat the sidecar. It is built, updated, checked and saved like the entity index, in `<stream>.avet`.

```rust
use stainless_facts::index::ValueIndex;

// `Value` derives `Eq` and `Hash`, and implements `stainless_facts::SchemaVersion`
// (an empty `impl` will do).
// Load `data.facts.avet` and update it, or build it, for two attributes;
// saves it if anything changed.
let (index, opened) =
    ValueIndex::<Entity, Value, String>::open_or_build(store.path(), ["Isrc", "ContentHash"])?;

// Which track has this ISRC now? The value is the attribute's payload.
for holder in index.holders("Isrc", "USRC17607839")? {
    // holder.entity: &Entity   holder.live: bool   holder.positions: &[StreamPosition]
}

// Or look up by a whole value. Integers wider than 64 bits stay exact.
let tracks: Vec<&Entity> = index.holders_of(&Value::ContentHash(hash))?.map(|h| h.entity).collect();

// Everyone who ever had it, including retracted values.
let ever = index.history("Isrc", "USRC17607839")?.count();

// An attribute that is not opted in is an error, not an empty answer.
assert!(matches!(index.holders("Title", "Song"), Err(IndexError::NotIndexed { .. })));
```

`holders` lists the live holders (the last line with that entity and value is an Assert, as in ADR-001) and `history` all of them, both in first-appearance order. `holders(tag, &payload)` decodes `{"t": tag, "v": payload}` as a line's attribute is decoded, so `tag` may be a serde alias and a payload your value type does not take is looked up as the unknown attribute it is (this assumes an adjacently tagged value type, `#[serde(tag = "t", content = "v")]`; for one tagged otherwise, use `holders_of`); `holders_of` and `history_of` take a whole value, and `holders_of_attr` and `history_of_attr` an `Attr<V>` as a reader decoded it. A payload that does not serialize, or does not decode as an attribute, is `IndexError::InvalidValue`, whose `reason` says why. serde_json writes a non-finite float as `null`, so `holders("Score", &f64::NAN)` looks up `null`. `values(tag)` lists the distinct values of a tag (`HeldValue`: the value as a reader decodes it, a `&Attr<V>`, and its holders), and `tags()` the opted-in tags, sorted. An opted-in tag that is only an alias has no values. `Holder` and `HeldValue` are `#[non_exhaustive]`: read their fields, and use `..` to destructure. `sidecar_path` gives `<stream>.avet`, `load` takes the tags as `open_or_build` does, and `save`, `update`, `end`, `indexed` and `skipped` work as for `EntityIndex`.

### Agreeing with the reader

The value and attribute indexes answer as a reader of the stream does: decode each line as an `OpenFact<E, V, S>`, keep the lines it accepts, and fold each entity's attribute into a `LiveSet`. A value is live on an entity in the index exactly when it is in that `LiveSet`. So both take your entity, value and provenance types, `ValueIndex<E, V, S>` and `AttributeIndex<E, V, S>`, with `V: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion`:

- A line the reader rejects is listed by `skipped()`: one that does not parse, whose entity, timestamp, provenance or operation does not decode, or whose attribute is neither a value of `V` nor an unknown attribute (an object with a string `t`, an optional `v` and no other key). Each line is decoded with the reader's own code path, so the lines accepted are exactly the reader's.
- Values are told apart by `Attr<V>`'s own `Eq`, as a `LiveSet` tells them apart: `V`'s `Eq` for a value of `V`, `serde_json::Value`'s for an unknown attribute's `v`. So serde's aliases, extra keys of an adjacently tagged attribute, the sequence form `["Isrc", "US1"]`, a `v` written before its `t`, a set listed in another order and a field left out for its default all mean what they mean to the reader: an Assert under `"ISRC"` and a Retract under `"Isrc"` cancel each other. As for a `LiveSet`, `V` must be `Eq`, and also `Hash`: a value type with a `f64` or a `HashSet` field does not compile with these indexes, rather than give answers that differ from the reader's (use a `BTreeSet`, or an ordered float wrapper).
- An attribute's tag is the `t` of its serialized form. The tags you opt in are serialized names: opting in an alias matches nothing, and lines written under an alias are indexed under the name `V` serializes.
- The sidecar stores every value, of `V` or unknown, as the attribute text of the line it was first read from, and decodes it back on `load` as the reader does, so it is exactly what the reader read whatever `V`'s serialization does (a `skip_serializing` field another writer set, a float that does not read back exactly). `V` is serialized only to learn a value's tag. A value of `V` with no tag (it does not serialize as an object with a string `t`, a bug in the value type such as an untagged variant) is never skipped silently by the attribute index: `build` and `update` fail with `IndexError::UnindexableLine` at its position. The value index ignores such a line, as it cannot be under an opted-in tag.

### What it sees and when it rebuilds

The sidecar records the entity, value and provenance types (`type_name`), `SchemaVersion::SCHEMA_VERSION`, the sorted opted-in tags, the version of this crate's decoding (`decode_version`) and, as a safety net against serde_json features changing how numbers and keys are read, the round trip of a fixed JSON sample (`probe`). A sidecar for others is not loaded (`IndexError::HeaderMismatch`, or `EntityTypeMismatch` for the entity type) and `open_or_build` rebuilds, so changing the tags you pass rebuilds the index once.

`load` decodes every stored value's line text again, as the reader does: a field added with a default needs nothing, and a stored value that now decodes differently (a variant removed, a payload type changed, an alias removed, a variant renamed with its old name kept as an alias, so that the value is now under another tag, an unknown attribute that `V` now knows) or now equals another stored value fails the load with `Staleness::SchemaChanged`, so `open_or_build` rebuilds without a version bump. The index also records the lines it read as attributes `V` does not know, opted in or not. The first `update` after a `load` re-checks them with the skipped lines: if one now decodes as a value of `V`, or a skipped line is now accepted, the index is rebuilt with `Staleness::SchemaChanged`. So adding a variant to your value type needs nothing. A change in place (same type name) that makes a line read differently while every stored value still decodes the same does need a bump of `SCHEMA_VERSION` (default `0`) in your `impl SchemaVersion`, or deleting the sidecar: a value that means something else, an alias removed or a field added (the old type ignored it, the new one reads it) that a line other than a stored value's first carries, or an entity or provenance type whose `Deserialize` rejects lines it accepted. Truncated and Replaced are as for `EntityIndex`; there is no read path, so no `Moved`. Pruning needs nothing special.

## Attribute index (`index` feature)

`AttributeIndex` answers "which entities have this attribute?" without scanning the stream: every track with a content hash, every entity with a pending purchase, every unknown attribute an older reader left behind. For every attribute, by tag, it lists the entities seen with it, the values live on each now, and the positions of their lines. Unlike the value index there is nothing to opt in: every attribute is indexed, but only the live values are kept, so the sidecar grows with the current state and the number of lines, not with every value ever written. It is built, updated, checked and saved like the entity index, in `<stream>.aevt`, and agrees with the reader as the value index does (see [Agreeing with the reader](#agreeing-with-the-reader)).

```rust
use stainless_facts::index::AttributeIndex;

// Load `data.facts.aevt` and update it, or build it; saves it if anything changed.
let (index, opened) = AttributeIndex::<Entity, Value, String>::open_or_build(store.path())?;

// Which entities have a content hash now?
for holding in index.entities_with("ContentHash") {
    // holding.entity: &Entity   holding.live: bool   holding.positions: &[StreamPosition]
    // The live values as a reader decodes them, in the order of its LiveSet.
    let hashes: Vec<&Attr<Value>> = index.live_values("ContentHash", holding.entity).collect();
}

// Everyone who ever had one, including entities whose values were all retracted.
let ever = index.history("ContentHash").count();

// One entity: does it have the attribute, and which attributes does it have?
let hashed = index.has("ContentHash", &track);
let attrs: Vec<&str> = index.attributes_of(&track).collect();
```

`entities_with` lists the entities that have the attribute now (at least one value is live: the last line with that entity and value is an Assert, as in ADR-001) and `history` every entity seen with it, both in first-appearance order. An Assert of a value already live and a Retract of a value that is not live change nothing but the positions. `live_values` gives the live values of one entity (`&Attr<V>`, as a reader decodes them) in exactly the order `LiveSet::iter` gives for a fold of the same lines: by the timestamp of the Assert that made each live, then log order, so a backdated Assert comes first. `has` says whether there are any. `attributes_of` lists the tags an entity has now, from memory, one lookup per distinct tag. `tags()` lists every serialized tag seen, in first-appearance order. A tag that never appeared is simply empty: every tag is indexed, so there is no `NotIndexed` here. `Holding` is `#[non_exhaustive]`: read its fields, and use `..` to destructure. `sidecar_path` gives `<stream>.aevt`, and `load`, `save`, `update`, `end`, `indexed` and `skipped` work as for `EntityIndex`.

### What it sees and when it rebuilds

As for the value index: the sidecar records the entity, value and provenance types, `SchemaVersion::SCHEMA_VERSION`, `decode_version` and the `probe` (but no tags), and a sidecar for others is rebuilt; `load` decodes the stored live values again and fails with `SchemaChanged` if one no longer decodes; and a variant added to your value type rebuilds with `SchemaChanged` on the first `update` after a `load` (or at the `load`, if a value it now decodes is live). The same changes need a `SCHEMA_VERSION` bump. Truncated and Replaced are as for `EntityIndex`; there is no read path, so no `Moved`. Pruning needs nothing special.

## Checkpointed projections (`index` feature)

A process that folds the whole stream at every start (a CLI, a node after a restart) re-reads every line it has already seen. `Checkpointed` saves the fold next to the stream, `<stream>.proj.<name>`, and on the next open loads it and reads only the lines appended since. It reuses the indexes' machinery: the stream is checked before each use, saves are atomic, and anything that would make the saved fold differ from a fresh one rebuilds it from the stream. See [ADR-007](docs/adr/007-projections-and-checkpoints.md).

### Make an existing aggregator resume

An aggregator you already fold with `aggregate_facts_into` needs three things to resume instead of re-reading:

1. `Serialize` and `Deserialize` on the aggregator (it is the saved state), and `Default`.
2. `SchemaVersion` on the value type (an empty `impl` will do).
3. `Checkpointed<Aggregates<E, A>, E, V, S>` instead of the `HashMap` and the read loop, with a `CheckpointId`: a name for its file and a version you bump when the aggregator changes.

Before, every start reads the whole stream:

```rust
let mut tracks: HashMap<String, Track> = HashMap::new();
let reader = FactStreamReader::<String, Attr<MusicValue>, String>::open("music.facts")?;
// ... fold every line with aggregate_open_facts_into
```

After, the first start reads it once and saves `music.facts.proj.tracks`; later starts read only the new lines:

```rust
use serde::{Deserialize, Serialize};
use stainless_facts::index::{Aggregates, CheckpointId, Checkpointed};
use stainless_facts::{FactAggregator, SchemaVersion};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum MusicValue {
    Bpm(u16),
    Tag(String),
}

impl SchemaVersion for MusicValue {}

// The aggregator you already had, now Serialize + Deserialize.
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
            MusicValue::Tag(_) => {}
        }
    }
    fn retract(&mut self, value: &MusicValue, _: &String) {
        match value {
            MusicValue::Bpm(bpm) if self.bpm == Some(*bpm) => self.bpm = None,
            MusicValue::Tag(tag) => self.tags.retain(|t| t != tag),
            MusicValue::Bpm(_) => {}
        }
    }
}

type Tracks = Checkpointed<Aggregates<String, Track>, String, MusicValue, String>;

// The file is `music.facts.proj.tracks`. Bump the 1 when what `Track`
// does with a fact changes: the checkpoint is then rebuilt.
let id = CheckpointId::new("tracks", 1)?;

// Load the checkpoint and read what was appended since, or build it from
// the stream if it is missing or unusable; saves it if anything changed.
let (mut tracks, opened) = Tracks::open_or_build("music.facts", id.clone())?;

let track = tracks.get().get("track1");          // Option<&Track>: it reads like the HashMap
let changed = tracks.get_mut().take_touched();   // the entities the lines read just now changed

// In a long-running process: read new lines in memory, save when you like.
let update = tracks.update("music.facts")?;
tracks.save(Tracks::checkpoint_path("music.facts", &id)?)?;
```

`opened` says whether the checkpoint was loaded, extended or rebuilt, and why, and whether the save succeeded (a failed save is not an error: the fold is current and the next open tries again). After a rebuild (`Opened::Built`, or `Update::Rebuilt`) treat every entity as changed.

Give each aggregator of a stream its own name. The name is safe in a file name by construction: ASCII letters, digits, `-`, `_` and `.`, not first `.` (`CheckpointId::new` fails with `IndexError::InvalidName` otherwise). The name, the version and the type name of the aggregator are recorded, so a checkpoint is never resumed by another id or aggregator type; a change inside your `Track` cannot be seen, which is what the version is for. A field added with `#[serde(default)]` that old facts would not have set needs no bump. Names that differ only in case share a file on a case-insensitive filesystem (macOS, Windows), so keep them unique ignoring case. `open_or_build_at` takes an explicit path, to keep checkpoints elsewhere; it refuses a path that is the stream itself (`IndexError::SidecarIsStream`, also through a symlink or hard link), and it does not replace a file there that it did not write (it returns the fold with `Saved::Failed(IndexError::ForeignFile)`).

### Your own fold

For a fold that is not one aggregate per entity, implement `Checkpointable<E, V, S>`: a `NAME` (it names the file), a `VERSION` you bump when the fold's logic changes, `origin`, `resume` from the saved `Checkpoint`, and `observe`, which takes each `OpenFact` by value. The trait docs have a complete example. Override `name` and `version` to take them from the configuration when one type serves several projections of a stream. `Folding` and `FoldingAggregates` are checkpointable too, with `(CheckpointId, FoldPolicy)` as configuration: the policy is not saved, so bump the version when you change it.

Keep the contract: `observe` depends only on the facts and their order (no clock, no randomness), the state resumes to what it serialized, and it serializes in a fixed order (sorted maps). `index::projection_laws::check_laws` checks the laws for your projection over a stream you give it, from a plain unit test:

```rust
use stainless_facts::index::projection_laws::check_laws;

// The stream as bytes: include retracts, attributes your value type does
// not know, lines no reader accepts and a torn last line.
check_laws::<Aggregates<String, Track>, String, MusicValue, String>(stream, CheckpointId::new("tracks", 1)?)?;
```

A violation names the law, the line boundary and the two states that differ.

### What is live: `LiveView`

`LiveView<E, V, S, K = ()>` is the ready-made "what is live" projection: per entity and attribute, the live values under the [retraction rule](#retraction-semantics), the current one(s) under a per-attribute `Projection` (`Latest`, `Earliest`, `Union`), and the provenance of each value (`first` and `last` assert, `source` of the last). It answers exactly as an `OpenFact` reader folding each (entity, attribute) into a `LiveSet` with `LatestWins`, `EarliestWins` or `Union` on top would. It is a `Folding` (see [Entity folding](#entity-folding)) whose policy absorbs nothing, so it reads like a folded view, checkpoints with `(CheckpointId, FoldPolicy)`, and becomes the folded view if you turn on `absorbs`. The value type implements `RefSchema` as for any `Folding`; with no refs, that is a few lines:

```rust
use stainless_facts::index::{CheckpointId, Checkpointed};
use stainless_facts::{AttrKey, AttrRule, FoldPolicy, Lineage, LiveView, Projection, RefKind, RefSchema};

// A value type with no refs: nothing can fold.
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

type Live = Checkpointed<LiveView<String, MusicValue, String, Kind>, String, MusicValue, String>;

let rule = |key: &AttrKey<Kind>| match key {
    AttrKey::Known(Kind::Tag) => AttrRule::new(Projection::Union, Lineage::Merge),
    _ => AttrRule::default(), // Latest
};
let config = (CheckpointId::new("live", 1)?, FoldPolicy::new().rule(rule));
let (mut live, _opened) = Live::open_or_build("music.facts", config)?;

let tracks: Vec<String> = live.get().entities().cloned().collect(); // something live, first-seen order
let with_bpm = live.get().entities_with(&AttrKey::Known(Kind::Bpm)).count();
if let Some(track) = live.get().view(&"track-1".to_owned()) {
    for _bpm in track.attr(&AttrKey::Known(Kind::Bpm)).current() {
        // _bpm.value: &Attr<MusicValue>, bpm.source, bpm.first.at, bpm.last.at
    }
}
let changed = live.get_mut().take_touched(); // since the checkpoint was loaded
```

Without the `index` feature, `LiveView::view_only(rule)` builds one in memory; feed it with `observe` or `observe_open`. `entities()` lists the entities with at least one live value, in first-seen order (an entity whose every assert was retracted, or that only saw retracts, is `Retired` and not listed), and `entities_with(&key)` those with a live value under `key`, a known attribute's `FoldKey` or an unknown one's tag. Both walk the projection's memory, never the stream.

A Retract cancels the equal value whoever asserted it. For claims that must be retractable per source, model them as separate attributes or put the source in the value; a legacy log written with source-scoped retracts can be read with a projection of your own ([`examples/scoped_liveness.rs`](examples/scoped_liveness.rs)). The checkpoint keeps every distinct value each entity ever had, so it grows with history: keep high-cardinality events (plays) in an aggregator instead.

**A checkpoint never saves a touched set**, for `Aggregates`, `Folding`, `LiveView` and `FoldingAggregates` alike: through `Checkpointed`, after a cold build `take_touched` gives every entity; after a load, what the lines read since changed. (A `Folding` you serialize yourself keeps its touched set, as before.)

The [adoption guide](docs/guides/adoption.md) walks an existing app through positions, the entity index, `Aggregates`, `LiveView`, source-aware retracts, a differential check against the old code, and a benchmark to run on the target hardware.

### When it rebuilds

As for the indexes, the checkpoint is rebuilt when the stream was truncated or replaced, when the file is torn, and when it was saved for another name, version, projection, entity, value, provenance or checkpoint type, `SCHEMA_VERSION` or decoding. The checkpoint also records the lines the reader rejected, the lines it read as attributes your value type did not know, and the lines your value type read under another tag than their own (a `#[serde(other)]` catch-all, or an alias); if one of them reads differently after an upgrade, the next update rebuilds with `Staleness::SchemaChanged`. So adding a variant to your value type needs nothing: facts a newer writer added are seen by the new reader. A change that no recorded line reveals (a payload that still decodes but means something else) needs a version or `SCHEMA_VERSION` bump.

A resumed fold agrees with a fresh one also for values that do not read back as themselves: a `Folding` checkpoint keeps whether each value was known (an unknown attribute whose `v` had a duplicate key serializes like the known value without it), and floats are read correctly rounded, so a float written and read again is the same float.

## Pruning

Streams are append-only, so an ephemeral log (play events, browse history) grows forever. **Prune** rewrites the stream to what is still needed. It is a *liveness-preserving rewrite*: for every entity you keep, the [ADR-001](docs/adr/001-retraction-identity-and-occurrence-modelling.md) view (live values, their first and latest timestamps, sources and order) is unchanged. It is not Datomic excision: it drops by liveness and by a rule you supply, not by attribute, it keeps dangling refs (below), and it writes no audit fact. History is lost, irrevocably. See [ADR-004](docs/adr/004-prune-liveness-preserving-rewrite.md).

What a prune does, per entity:

- An entity with no live value is dropped (`DropReason::Empty`); the rule is not asked.
- For every other entity (for every *root*, with refs), your rule says `Verdict::Keep` or `Verdict::Drop`. Drop removes every line of the entity.
- A kept entity keeps, per live value, two lines: the assert that made it live (first) and the most recent assert (latest). Retracts and values that are no longer live go.

The planner is in core (`prune`, `Pruner`); rewriting a file needs the `io` feature (`PruneFile`, `FactStore::prune`).

### A first prune

The rule is a pure predicate over the folded view of one entity. Wrap the closure in `rule` (or `by_view`, if you ignore the context) so its parameter types are inferred. Compute a cut-off before the call and move it into the rule; the rule should not read the clock.

```rust
use stainless_facts::{rule, FactStore, Outcome, Verdict};

// `Value` must derive `Eq`; entities here are `String`s.
let store: FactStore<String, Value, String> = FactStore::open_or_create("explore.facts")?;

let cut_off = chrono::Utc::now() - chrono::Duration::days(90);
let report = store.prune(rule(|_entity, view, _ctx| match view.latest() {
    Some(live) if live.last.at >= cut_off => Verdict::Keep,
    _ => Verdict::Drop,
}))?;

assert!(matches!(report.outcome, Outcome::Rewritten | Outcome::Unchanged));
println!("{} -> {} lines", report.plan.lines, report.plan.kept_lines);
```

**The rule must not call back into the store.** `FactStore::prune` holds the store's append mutex, which is not reentrant: calling `append` or `latest_timestamp` from the rule deadlocks. This is why the cut-off is computed first.

Appends through the store wait for the prune, and writers elsewhere may fail with `LockTimeout` while it runs. From async code, run the prune in `tokio::task::spawn_blocking`.

For a file you have no store for, or for more options, use `PruneFile`. `PruneFile::new(path)` is typed by the stream's entity, value and source:

```rust
use stainless_facts::{rule, PruneFile, Unreadable, Verdict};

let report = PruneFile::<String, Value, String>::new("explore.facts")
    .lock_timeout(std::time::Duration::from_secs(30))
    .unreadable(Unreadable::Keep)               // default: Fail
    .approve(|plan| plan.conflated.is_empty())  // look before anything is written
    .run(rule(|_, view, _| match view.latest() {
        Some(live) if live.last.at >= cut_off => Verdict::Keep,
        _ => Verdict::Drop,
    }))?;
```

`approve` is called under the lock with the plan; returning `false` fails the run with `PruneError::NotApproved` and leaves the stream as it was. For a slice of facts in memory, `prune(&facts, rule)` and `prune_with_refs(&facts, policy, rule)` return the kept facts and the report.

### Dry run

`dry_run` plans without writing, and returns the `PruneReport`. It takes no lock, so writers are never blocked, and an unterminated last line (perhaps a write in progress) is ignored. It does not call `approve`.

```rust
let plan = PruneFile::<String, Value, String>::new("explore.facts")
    .dry_run(rule(|_, view, _| match view.latest() {
        Some(live) if live.last.at >= cut_off => Verdict::Keep,
        _ => Verdict::Drop,
    }))?;
println!("would drop {} of {} lines", plan.dropped_lines, plan.lines);
```

### Reading the report

`PruneReport` (`run` returns it as `report.plan`, inside a `FilePruneReport`) says exactly what happened:

- `lines`, `kept_lines`, `dropped_lines`, `kept_entities`: the counts.
- `dropped`: every dropped entity with a `DropReason`, in the order the rule was asked: `Empty` (no live value), `Rule`, `Owner(parent)` (its owner was dropped), `Orphan` and `Conflicted` (by your `RefPolicy`). Match it with a wildcard arm, as the enum is `#[non_exhaustive]`.
- `dangling`: live refs on a kept entity whose target was dropped. **They are kept, and reported**, not removed as Datomic excision would: removing the ref would change the kept entity's view. Retract them yourself if you want them gone. A ref to an entity that was already empty is not listed.
- `cycles`: component cycles that no root reaches. Their members are kept, with everything they own.
- `conflated`: kept entities whose lines were all kept verbatim, because this schema cannot tell some of their values apart (see below).
- `unknown_tags`: attributes this reader decoded as `Attr::Unknown`.

`FilePruneReport` adds `outcome` (`Rewritten`, or `Unchanged` when nothing would be dropped: the file is not touched), `old_len`, `new_len`, `first_change` and `unreadable_kept`.

```rust
for (entity, reason) in &plan.dropped {
    match reason {
        DropReason::Owner(parent) => println!("{entity:?} went with {parent:?}"),
        other => println!("{entity:?}: {other:?}"),
    }
}
for d in &plan.dangling {
    println!("{:?} still points at dropped {:?}", d.from, d.to);
}
```

### Component refs and pins

Without refs, every entity is a root. With refs (`PruneFile::with_refs(policy)`, `Pruner::with_refs`, `FactStore::prune_with_refs(policy, rule)`; the value type implements `RefSchema`, see [Sub-entities](#sub-entities-component-refs)), ownership decides the rest, as in Datomic where excising an entity takes its components:

- An owned entity follows its owner and the rule is not asked. The cascade is transitive: dropping a track drops its cue positions and what they own.
- An entity with several owners (`Owner::Conflicted`) and an orphan that should have an owner (`expects_owner`) get a `Disposition`: `Keep` (the default), `Drop` or `AskRule`. A conflicted entity that is kept still goes once all its owners are dropped.
- Any other orphan is a root, and the rule decides.
- **Pins** keep a target whatever else would drop it: a live ref with a pinning attribute, on a kept entity, keeps its target and what the target owns. Plain refs never cascade or pin.

```rust
use stainless_facts::{Disposition, RefPolicy};

let policy = RefPolicy::new()
    .expects_owner(|e| matches!(e, Entity::Position(_)))  // a position without a track is an orphan
    .orphans(Disposition::Drop)
    .pins(|attr| matches!(attr, RefAttr::Playlist));       // a kept playlist keeps its tracks

let report = PruneFile::<Entity, Value, String>::new("explore.facts")
    .with_refs(policy)
    .run(rule(|entity, view, _| /* decide roots only */ Verdict::Keep))?;
```

### Positions after a prune

A rewrite moves lines, so byte positions held by readers change. `FilePruneReport::first_change` is the end of the identical prefix: positions at or before it are still valid, and a reader holding a later one must re-read from `StreamPosition::START`. The library cannot tell a stale position from a good one (a stale position may land on a line boundary of the new stream and silently resume somewhere else), so compare stored positions with `first_change` yourself. An `EntityIndex` notices the rewrite and rebuilds.

### Concurrent writers

A prune follows the rewriter protocol documented on `FactStreamWriter`: take the stream's exclusive lock, check with `same_file` that the open file is still the file at the path, copy the kept lines to a temporary file next to the stream, rename it over the stream, flush the directory, and only then release the lock. Writers that opened the old file before the rename see that it was replaced, reopen and retry (`WriteError::Replaced` if that keeps failing). The kept lines are copied byte for byte, so formatting and unknown fields survive. A crash leaves the old stream or the new one, at worst plus a stray temporary file. A symbolic link is followed: the file it points to is replaced, and the link stays.

### Schema hazards

Prune compares values with your `V`, so **prune with the newest schema**. An older reader may decode two values a newer one tells apart into the same `V` (serde ignores fields it does not know), and a retract of one would seem to cancel the other. `PruneFile` keeps the raw JSON, and an entity where it sees this is *conflated*: it is kept verbatim (or dropped whole), never reduced, and listed in `conflated`. Lines that do not decode fail the run by default (`PruneError::Unreadable`, nothing written); `Unreadable::Keep` copies them through, and one whose entity still decodes travels with that entity.

### Recipe: compacting an explore log

An explore log records what was browsed or played, per track. Keep what was touched recently and drop the rest. Model "last played" as one value that you replace, so the log holds a retract and an assert per update, which prune compacts away:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum Value {
    LastPlayed(DateTime<Utc>),
}

// On every play, in one batch: Retract(LastPlayed(old)), Assert(LastPlayed(now)).

// Periodically: drop tracks whose latest play is older than 90 days.
let cut_off = Utc::now() - chrono::Duration::days(90); // computed before, not inside the rule
let report = store.prune(rule(|_, view, _| match view.latest() {
    Some(live) if live.last.at >= cut_off => Verdict::Keep,
    _ => Verdict::Drop,
}))?;
```

Each kept track ends up with a single `LastPlayed` assert. Check first with `dry_run`, and if you want a trace, append your own audit fact after a successful prune; prune writes none.

**Modelling note.** Prune never merges distinct values. An occurrence modelled as `Played(ts)` per play ([ADR-001](docs/adr/001-retraction-identity-and-occurrence-modelling.md)) is a distinct value for every play, so a live entity keeps every one of them (first and latest line of each): a prune drops whole entities, it does not thin out the repeated occurrences of one that stays. If you want compaction, model the aggregate explicitly (`LastPlayed(ts)` replaced on update, or a `PlayCount(n)` replaced as it grows). Aggregates that depend on history, such as counters built from many lines, see fewer lines after a prune unless the rule asks to keep every line of a value with `PruneRule::retention` returning `Retention::AllLines`.

## Entity folding

Sometimes two entities turn out to be one: a file is re-downloaded and gets a new content hash, or a duplicate identity is discovered later. **Folding** reads them as one entity without losing who said what. `T` absorbs `X` through an ordinary ref fact on `T`, such as `Replaces(X)`. While that fact is live, `X` is *folded into* `T`, the *head*. Folding is a read-time view, a pure function of the log prefix, like cardinality in [ADR-001](docs/adr/001-retraction-identity-and-occurrence-modelling.md):

- Nothing is rewritten or restamped, `X` gets no tombstone, and facts about `X` stay on `X`.
- Refs to `X` are not rewritten either. Resolve them at read time with `head(&X)`, like a MusicBrainz redirect.
- To un-fold, retract the edge. Facts written to `X` after the fold go back to `X` alone.

The module is `folding` (not `fold`, which would clash with the aggregation sense of "fold"). It is core, with no I/O. See [ADR-005](docs/adr/005-entity-folding-view.md).

### Declaring the edge

The absorb edge is a plain ref in your `RefSchema` (`RefKind::Ref`, not a component). The *reader* says which ref attributes absorb, as `RefPolicy::pins` says which refs pin:

```rust
use stainless_facts::{FoldPolicy, Folding};

// `Value::Replaces(old)` is a RefKind::Ref attribute, `RefAttr::Replaces`.
let policy = FoldPolicy::new().absorbs(|attr| attr == RefAttr::Replaces);
let mut folding: Folding<Entity, Value, String> = Folding::new(policy);

for fact in &facts {
    folding.observe(fact);          // in log order; observe_open takes OpenFacts
}

folding.status(&old);               // EntityStatus::FoldedInto(&new)
folding.head(&old);                 // &new (the entity itself if not folded or unknown)
folding.members(&new);              // &[new, old]: the head, then members in fold order
```

`status` is one of `Live`, `FoldedInto(&head)`, `Retired` (seen, no live value) or `Unknown`; the enum is `#[non_exhaustive]`, so match it with a wildcard arm. Refs inside `Attr::Unknown` values are never edges.

**Competing claims.** If two entities claim the same `X`, the live edge with the earliest first stamp (timestamp, then log order) wins. The other is inert and listed by `claims()` (`Claim { by, target, holder }`). Retracting the winner hands `X` to the next claim. Self edges, repeated edges and cycles are inert too (the first edge of a cycle folds, the one closing it does not). Edges are directed, with no symmetric closure, and the claim policy is not configurable.

### Reading a folded entity

`folding.view(&e)` is `Some` exactly when `e` is `Live` (an unfolded live entity is a class of one); view a folded entity's `head` instead. It is computed on read, so keep the view while you read several attributes.

How an attribute is read is a per-attribute `AttrRule` with two independent axes:

- `Lineage`, which members contribute: `Merge` (all of them), `KeepTarget` (the head's own live entries for the attribute if it has any, else all members), `Drop` (only the head's).
- `Projection`, which value is `current()`: `Latest`, `Earliest` or `Union` (the same choices as [Fold strategies](#fold-strategies)).

Attributes are keyed by a type you choose that implements `FoldKey<V>`, typically a fieldless enum with a variant per attribute. The default key `()` puts every known attribute under one rule. An attribute this reader cannot decode is `AttrKey::Unknown(tag)` and goes through the same rule function, so it is yours to override; the default rule is `Latest` + `Merge`.

```rust
use stainless_facts::{AttrKey, AttrRule, FoldKey, FoldPolicy, Lineage, Projection};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind { Tag, Title, File, Purchase, Play, Other }

impl FoldKey<Value> for Kind {
    fn fold_key(value: &Value) -> Self {
        match value {
            Value::Tag(_) => Kind::Tag,
            // ...
        }
    }
}

let policy = FoldPolicy::new()
    .absorbs(|attr| attr == RefAttr::Replaces)
    .rule(|key| match key {
        AttrKey::Known(Kind::Tag) => AttrRule::new(Projection::Latest, Lineage::Merge),
        AttrKey::Known(Kind::File) => AttrRule::new(Projection::Latest, Lineage::KeepTarget),
        AttrKey::Known(Kind::Purchase | Kind::Play) => AttrRule::new(Projection::Union, Lineage::Merge),
        _ => AttrRule::default(),
    });
let folding: Folding<Entity, Value, String, Kind> = Folding::new(policy);
```

`rule` replaces any earlier rule, and `AttrRule`, `Projection` and `Lineage` are `#[non_exhaustive]`, so build rules with `AttrRule::new`.

```rust
let view = folding.view(&new).unwrap();     // FoldedEntity
let tags = view.attr(&AttrKey::Known(Kind::Tag));   // FoldedAttr
tags.latest();      // Option<&FoldedLive>: greatest `last` stamp
tags.earliest();    // least `first` stamp
tags.union();       // every value, in first-stamp order
tags.current();     // per the attribute's AttrRule::projection
view.attrs();       // every non-empty attribute
```

Each `FoldedLive` carries the value, `first` and `last` stamps and the `source` of the latest assert (stamps compare across entities, so the view reads as if every contributing assert had been made on one entity), and `origins: Vec<Origin>`: the members the value is live on, each with its own stamps and source.

### Removing a value

A Retract cancels the equal live value only on the entity it is written to ([ADR-001](docs/adr/001-retraction-identity-and-occurrence-modelling.md)); the lineage is never searched, so what a retract means does not depend on fold state. "As if asserted on one entity" holds for asserts only. To remove a value from a folded view, write one Retract per origin; `retract_folded` does that:

```rust
use stainless_facts::retract_folded;

let live = tags.union().iter().find(|l| l.value == &Attr::Known(Value::Tag("rock".into()))).unwrap();
let retracts: Vec<OpenFact<_, _, _>> = retract_folded(live, now, "user".to_string());
// append them in one batch
```

**KeepTarget caveat.** Under `KeepTarget` the origins of a value are the head alone while the head has entries for the attribute. Retracting the head's last entry makes the attribute fall back to the lineage, so the same value can reappear from a member. Retract it there too, or retract the edge.

### Aggregates over folded entities

`FoldingAggregates` runs your existing `FactAggregator` over folded entities, one aggregate per head. It keeps the contract of `aggregate_facts_into_with`:

```rust
use stainless_facts::FoldingAggregates;

let mut tracks: FoldingAggregates<Entity, Value, String, Track> =
    FoldingAggregates::new(FoldPolicy::new().absorbs(|a| a == RefAttr::Replaces));
let touched = tracks.apply_facts(facts, |id| Track::new(id));   // apply_open_facts for OpenFacts

tracks.get(&new);               // Some(&Track), None for a folded entity
tracks.get_resolved(&old);      // Some((&new, &Track))
tracks.status(&old);
tracks.aggregates();            // heads and unfolded entities only
tracks.folding();               // the Folding underneath
```

- An entity nothing is folded into gets its facts passed straight through. With no absorb edge ever asserted, the map is exactly what `aggregate_facts_into_with` gives.
- On a head with members, a fact is passed through when the view changes exactly as the fact says, or skipped when the view does not read it. The fact's entity is then the *origin*, the member it was written to; the map key, and what `init` receives, is the head.
- Anything else, and every change of the classes (an edge asserted or retracted), marks the head for a rebuild: `init(&head)`, then the view's live values replayed as asserts in stamp order, two lines per value and origin (first and latest). `init` is therefore also called on every rebuild.
- The touched set is the `aggregate_facts_into` contract plus every entity whose status changed (which may be absent from the map afterwards).

**Caveat.** A rebuild replays the live values, not the history. An aggregate whose state depends on more (a counter of every assert) sees that reduction once a class is folded or un-folded, as after a [prune](#pruning). An aggregate built on `LiveSet`s agrees with the view. The ledger keeps only the source of a value's latest assert, so the replayed first line carries that source too.

### Checkpoint and resume

`Folding` and `FoldingAggregates` serialize (deterministically) as a `FoldingCheckpoint` and a `FoldingAggregatesCheckpoint`, but are not `Deserialize` themselves, because the policy holds closures. Deserialize the checkpoint and resume it under the same policy; the heads, members and claims are derived again:

```rust
let saved = serde_json::to_string(&folding)?;
let checkpoint: FoldingCheckpoint<Entity, Value, String> = serde_json::from_str(&saved)?;
let folding = Folding::resume(checkpoint, policy);
// FoldingAggregates::resume(checkpoint, policy), and keep passing the same `init`
```

Folding a prefix, checkpointing and folding the rest gives exactly the state of folding the whole log. Only deserialize what a `Folding` serialized. With the `index` feature, `Checkpointed` keeps a folding next to the stream, without its touched set (see [Checkpointed projections](#checkpointed-projections-index-feature)); a folding that absorbs nothing is a [`LiveView`](#what-is-live-liveview).

### Pruning folded entities

A prune that **pins the absorb attribute** (`RefPolicy::pins`) leaves every folded view unchanged: live values, stamps, sources and relative order are preserved, and a kept head keeps its targets.

```rust
let policy = RefPolicy::new().pins(|attr| attr == RefAttr::Replaces);
```

Hazards, because v1 has no "follows" cascade:

- Without the pin, a rule that drops an absorbed entity removes its values from the view.
- Dropping the *winning* head of a competing claim hands `X` to a kept loser on the next fold.
- Dropping a head un-folds its members. Pins cannot prevent this: pins keep targets of kept entities, not the heads themselves.
- An entity with no live value is dropped (`DropReason::Empty`) whatever the rule says, so a `Retired` entity becomes `Unknown`.

### Cost

A `Folding` keeps a ledger per seen entity: every distinct value, and the live ones with their stamps and sources, the cost of a prune's first pass. A ledger finds a value by scanning the entity's distinct values linearly (shared with prune), which matters for an entity with very many distinct values, such as a play per ULID. A hashed lookup is a follow-up. An edge older than edges already seen makes `Folding` re-run the procedure over its connected component.

### Recipe: a re-downloaded track (MDMA)

A track is identified by its content hash. Re-downloading it produces a new hash. The new track asserts `Replaces(old)`:

```rust
let policy = FoldPolicy::new()
    .absorbs(|attr| attr == RefAttr::Replaces)
    .rule(|key| match key {
        // Tags: by their real timestamps, whichever hash they were written to.
        AttrKey::Known(Kind::Tag) => AttrRule::new(Projection::Latest, Lineage::Merge),
        // Derived from the file on disk: the new file's values win while it has any.
        AttrKey::Known(Kind::File) => AttrRule::new(Projection::Latest, Lineage::KeepTarget),
        // Every purchase and every play counts, whichever hash it was on.
        AttrKey::Known(Kind::Purchase | Kind::Play) => AttrRule::new(Projection::Union, Lineage::Merge),
        _ => AttrRule::default(),
    });
```

- `Tag` (`Latest` + `Merge`) resolves by real timestamps across both hashes.
- File-derived attributes (`KeepTarget`) come from the new file once it has its own, and from the old one until then.
- Purchase ids and plays (`Union` + `Merge`) are all kept. A play logged late on the *old* hash shows under the new one, with the old hash as its origin.
- Retracting `Replaces(old)` undoes it: both entities read as they did before, and the late play stays on the old hash.

## Design Principles

- **Immutable Facts**: Never modify history, only append
- **Generic Core**: Works with any entity/value/source types
- **Schema Evolution**: Unknown attributes degrade gracefully
- **Eventual Consistency**: Aggregates can be rebuilt anytime
- **Type Safety**: Rust's type system enforces correct handling
- **Zero-Copy Capable**: Builder pattern enables efficient aggregation
- **Time Travel**: Query historical state by filtering facts
- **Audit Trail**: Complete history of all changes

## Use Cases

- **No Merge Conflicts**: Facts are immutable
- **Simple Backup**: Just copy the fact stream file
- **Easy Recovery**: Rebuild aggregates from facts
- **Graceful Evolution**: Add new attributes without breaking old code
- **Performance**: Zero-copy aggregation with builder pattern
- **Distributed Systems**: Incremental sync with `FactStore`

## Future Possibilities

- Compression support for large fact streams
- Query DSL for time-travel queries
- Reverse reference index ("what points at X", #22)
- Snapshot/restore functionality

## Examples

Check out the examples directory:

```bash
# Basic usage with FactStore
cargo run --example basic_usage --features io

# Incremental synchronization pattern
cargo run --example incremental_sync --features io

# Bootstrap benchmark: full scan vs EntityIndex vs checkpoints (any stream, copied first)
cargo run --release --example bench_bootstrap --features index -- [--opaque] [--dir PATH] [STREAM]

# Old fold vs checkpoints and LiveView, side by side on a stream (copied first)
cargo run --release --example differential_check --features index -- [STREAM]

# Source-scoped liveness for a legacy log, as a custom Checkpointable
cargo run --example scoped_liveness --features index
```

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE) or http://opensource.org/licenses/MIT)

at your option.

## Contributing

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
