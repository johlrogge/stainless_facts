# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `ReverseIndex<E, V>` and `Referrer` (`index` feature): the reverse index (Datomic's VAET, for refs only) answering "who refers to X" without scanning the stream, in the `<stream>.vaet` sidecar (#22, ADR-006, README "Reverse index"). `build`, `load`, `save`, `update`, `open_or_build`, `sidecar_path`, `targets`, `refs_to` (live referrers), `ref_history` (every referrer seen), `owner`, `read_referrers` (every line of every referrer, live or not, in log order), `end`, `indexed` and `skipped`. Plain and component refs are both indexed
- `peek_entity_and_tag`: decodes only a line's entity and the attribute's `t` tag, for routing by attribute
- `RefSchema::SCHEMA_VERSION` (default `0`): bump it when a ref attribute's payload changes meaning without its tag or the value type's name changing; the reverse index is rebuilt when it changes
- `Staleness::SchemaChanged`: a line the reverse index, the value index or the attribute index had skipped now classifies (for the reverse index, it decodes with the value type), so the index is rebuilt
- `IndexError::HeaderMismatch`: a sidecar header field does not match this reader: for the reverse index another value type, other ref tags or another schema version (`value_type`, `ref_tags`, `schema_version`); for the value index other tags or another canonical encoding (`tags`, `canon_version`, `canon`); for the attribute index another canonical encoding (`canon_version`, `canon`)
- `ValueIndex<E>` and `Holder` (`index` feature): the value index (Datomic's AVET, for the attributes you opt in by tag) answering "which entity has this value" without scanning the stream, in the `<stream>.avet` sidecar (#23, ADR-006, README "Value index"). `build`, `load` and `open_or_build` take the tags; `save`, `update`, `sidecar_path`, `tags`, `values`, `holders` (live holders of a tag and value), `history` (every holder seen), `holders_of` and `history_of` (by a whole attribute), `end`, `indexed` and `skipped`. V-blind: it has no value type, indexes unknown attributes too, and identifies a value by a canonical JSON encoding of its `v` computed from the raw text, so integers wider than 64 bits stay exact; keys of the attribute besides `t` and `v` are ignored, as serde ignores them. The sidecar records the tags, the version of the encoding and a probe of it, so other tags or another encoding rebuild it
- `IndexError::NotIndexed`: a value index was asked about a tag it was not built for
- `IndexError::InvalidValue` and `InvalidValueReason`: a value to look up in a value index has no canonical JSON form, and why
- `AttributeIndex<E>` and `Holding` (`index` feature): the attribute index (Datomic's AEVT, for every attribute) answering "which entities have this attribute" without scanning the stream, in the `<stream>.aevt` sidecar (#24, ADR-006, README "Attribute index"). `build`, `load`, `save`, `update`, `open_or_build`, `sidecar_path`, `tags`, `entities_with` (entities with a live value of the attribute), `history` (every entity seen with it), `live_values` (one entity's live values as canonical JSON), `has`, `attributes_of` (the tags an entity has now), `end`, `indexed` and `skipped`. V-blind and with the value index's canonical encoding: it indexes unknown attributes too, needs no list of tags, and keeps each entity's live values exactly (ADR-001) but not dead ones, whose lines stay as positions. The sidecar records the version of the encoding and a probe of it, so another encoding rebuilds it

### Changed
- The `IndexError::NotAnIndex` message is now "Not an index of this kind" (it also covers a sidecar of another index's format)

### Fixed
- The sidecar header is now read on its own and the entries are decoded straight from the file, without going through `serde_json::Value`, so reverse index sidecars whose values contain integers wider than 64 bits load too (the `EntityIndex` case was fixed in 0.5.1)

### Internal
- The sidecar machinery (load, save, staleness checks, anchor) is shared by `EntityIndex`, `ReverseIndex`, `ValueIndex` and `AttributeIndex`; the `.entities` bytes are pinned by a golden test, so the format is unchanged, and the new `.vaet`, `.avet` and `.aevt` formats are pinned by golden tests too
- The value and attribute indexes share how they decode a line without the value type and the header fields of the canonical encoding (`src/index/blind.rs`); the `.avet` bytes are unchanged

## [0.5.1] - 2026-12-08

### Fixed
- Attributes whose payload holds an integer wider than 64 bits (a `u128` or `i128` field above the `u64`/`i64` range) now decode as `Attr::Known` when read as an `OpenFact` (`serde_json::from_str`, `Fact::from_line`, the stream readers, `EntityIndex::read`, `read_subtree`, checkpoints). Before, `Attr` decoded through `serde_json::Value`, which rounds such integers to `f64`, so the reader's value type rejected them and they silently became `Attr::Unknown`; re-serializing wrote the rounded number. `Attr` now decodes from the raw JSON text (serde_json's `raw_value` feature is enabled). An unknown attribute still keeps its `v` as a `serde_json::Value`, so a wide integer inside an unknown attribute stays approximate (unless serde_json's `arbitrary_precision` feature is enabled); this is documented on `Attr` and `UnknownAttribute`
- `PruneFile` reads each line's value from its raw text for the same reason. Before, two distinct wide-integer values that round to the same `f64` were treated as one unknown value, so a Retract of one could cancel an Assert of the other and the prune dropped live lines. `Pruner::observe_raw` takes a `serde_json::Value` and so still sees rounded integers; this is documented
- `EntityIndex::load` decodes the sidecar from its bytes. Before, an entity type holding an integer wider than 64 bits (for example a `u128` id) failed to load with `IndexError::Json`, so `open_or_build` rebuilt the index from the whole stream on every open
- README: the dependency snippets now say `"0.5"` instead of `"0.4"`

### Changed
- `Attr<V>` now deserializes only through serde_json (as documented). `FoldingCheckpoint` and `FoldingAggregatesCheckpoint` contain `Attr`, so checkpoints saved in another self-describing format (CBOR, MessagePack, ...) no longer load; save them as JSON

## [0.5.0] - 2026-12-07

### Added
- Fold strategies implementing the ADR-001 retraction rule: the `live` module with `LiveSet<V, S>`, `Live`, `Stamp`, `Asserted` and `Retracted`, and the views `LatestWins`, `EarliestWins` and `Union`. A retract matches on value only and an absent retract is a no-op; a redundant re-assert adds no copy but refreshes recency and source if it is more recent; `update(op, &value, at, &source)` routes an unpacked fact to a set or view; ties on equal timestamps go by the set's own assert counter (log order). Needs only `V: Eq`, adds no dependency or feature, and the sets are `Serialize`/`Deserialize` for checkpoints (#13, README "Fold strategies")
- Pruning: a liveness-preserving rewrite of a stream (#20, ADR-004, README "Pruning"). The core planner `Pruner` (`observe`, `observe_open`, `observe_raw`, `plan`) with `prune` and `prune_with_refs` for slices, and the rule: `PruneRule`, the `rule` and `by_view` helpers, `Verdict`, `Retention` (`AllLines` for history-dependent aggregates), `EntityView`, `LiveValue` and `Context`. Per live value a kept entity keeps its first and latest assert, so the ADR-001 view is unchanged (only `Stamp::seq` is renumbered); entities with no live value vanish. Rules are asked in plan order, which a prune preserves
- Pruning follows component refs through `RefPolicy` (`expects_owner`, `pins`, `orphans`, `conflicted`) and `Disposition`: owned entities follow their owner, down the whole cascade; pins keep targets; unreachable component cycles are kept and reported. Dangling refs are kept and listed in `PruneReport::dangling`, a deliberate departure from Datomic excision
- `PruneReport` (counts, `dropped` with a `DropReason`, `dangling`, `cycles`, `conflated`, `unknown_tags`) and a conflation guard: an entity whose values the schema conflates (serde dropping unknown fields, say) is kept verbatim, never reduced
- `PruneFile` (`io` feature): prunes a stream file under its exclusive writer lock as a byte-for-byte copy through a temporary file renamed over the stream, with `with_refs`, `lock_timeout`, `unreadable` (`Unreadable::Fail` or `Keep`), `approve`, `dry_run` and `run`, which returns a `FilePruneReport` (`Outcome`, `old_len`, `new_len`, `first_change`, `unreadable_kept`) or a `PruneError`. `first_change` says which stored positions survive
- `FactStore::prune` and `FactStore::prune_with_refs`: prune the store's own stream. The rule must not call back into the store
- Entity folding: read one entity as the union of several, through a plain ref fact (#14, ADR-005, README "Entity folding"). The `folding` module (core, no I/O): `Folding` (`observe`, `observe_open`, `status`, `head`, `members`, `claims`, `view`, `take_touched`) derives, from the live absorb edges, which entity is the head of each class. `T absorbs X` is an ordinary ref fact that the reader declares with `FoldPolicy::absorbs`; nothing is rewritten, refs to `X` are resolved with `head`, and retracting the edge un-folds. Competing claims go to the earliest live edge, and the losers are reported by `claims()`. `EntityStatus` (`Live`, `FoldedInto`, `Retired`, `Unknown`) is `#[non_exhaustive]`
- Folded views with origins: `Folding::view` gives a `FoldedEntity` whose `FoldedAttr` offers `latest`, `earliest`, `union` and `current`, and whose `FoldedLive` values list their `Origin`s. Each attribute has an `AttrRule`, a `Projection` (`Latest`, `Earliest`, `Union`) and a `Lineage` (`Merge`, `KeepTarget`, `Drop`), chosen by `FoldPolicy::rule` over a `FoldKey` you implement (`()` is the default). `retract_folded` writes the one Retract per origin that removes a value from a view
- `FoldingAggregates`: your existing `FactAggregator` over folded entities, one aggregate per head. Facts on an entity nothing is folded into pass straight through (exactly `aggregate_facts_into_with` when nothing folds); a head with members is rebuilt by replaying its view when a fold changes it. A rebuild replays the live values, so history-dependent aggregates see the same reduction as after a prune (ADR-004). `get`, `get_resolved`, `status`, `aggregates`, `folding`
- Checkpoints: `Folding` and `FoldingAggregates` serialize as `FoldingCheckpoint` and `FoldingAggregatesCheckpoint` (deterministically). They are not `Deserialize`, because the policy holds closures: resume with `Folding::resume(checkpoint, policy)` or `FoldingAggregates::resume(checkpoint, policy)`
- Pruning keeps folded views unchanged when the absorb attribute is pinned (`RefPolicy::pins`); the README lists what happens without the pin
- `FactStreamReader::is_replaced` and `AsyncFactStreamReader::is_replaced`: whether the reader's open file is no longer the file at its path (replaced by a rename, or deleted), so a tailing reader can reopen
- `WriteError::Replaced`: a writer's stream path was deleted (it is not recreated) or kept being replaced; nothing was written, and the writer stays usable

### Fixed
- Appends after a rename-replace of the stream no longer go to the unlinked old file. The writers (`FactStreamWriter`, `AsyncFactStreamWriter`, and so `FactStore` and `AsyncFactStore`) check under the write lock that their open file is still the file at their path (device and inode, on Unix), and reopen the path and retry if it is not. Not detected on other platforms

## [0.4.0] - 2026-12-06

### Added
- Sub-entities owned through component refs: the `refs` module with `RefKind`, `RefSchema`, `assert_ref_schema!`, `Owner`, `RefIndex`, `touched_parents`, `Ordered`/`ordered_children`, `orphans` and `replace`. Ownership is a `Part(child)` component ref on the parent, single owner is enforced by the view (`Owner::One`/`Orphan`/`Conflicted`), and a fold teed into a `RefIndex` yields the parents to re-project (#21, ADR-002)
- `read_facts_at(path, positions)` (`io` feature): reads the facts at the given `StreamPosition`s, in the order given, with a per-position `InvalidPosition` for a mid-line, blank, past-the-end or unterminated position (#17)
- `EntityIndex<E>` (new `index` feature, implies `io`): maps each entity to the positions of its lines. `build`, `update` (incremental, in memory), `positions`, `entities`, `read`, and `open_or_build`, which loads and updates the `<stream>.entities` sidecar or rebuilds it. `save` is atomic (temp file, fsync, rename). A truncated, replaced or entity-type-changed stream is detected and rebuilt with a reported reason (`Update`, `Staleness`, `Opened`, `Unusable`, `IndexError`); reads also report a line that now belongs to another entity (`Staleness::Moved`). `open_or_build` reports whether it saved (`Saved`), and a failed save returns the index with `Saved::Failed` instead of an error (#17, ADR-003)
- `read_subtree` and `Subtree`: read an entity and everything it owns through component refs, without scanning the stream (#17, ADR-002)
- `FactStore::path` and `AsyncFactStore::path` (#17)

### Changed
- `thiserror` is no longer a core dependency; it comes with the `io` feature

### Documented
- ADR-002, sub-entities owned through component refs (`docs/adr/002-sub-entities-component-refs.md`; README "Sub-entities (component refs)")
- ADR-003, the entity index is a derived, rebuildable sidecar (`docs/adr/003-entity-index-sidecar.md`; README "Entity index")
- ADR-002 amendment: the reverse (VAET) index, #22, lives in its own sidecar file rather than a section of the `.entities` sidecar

### Internal
- CI tests and lints the `index` feature, alone and with `tokio`
- devenv inputs updated (devenv, devenv-nixpkgs, nixpkgs, rust-overlay, claude-code-nix)

## [0.3.1] - 2026-11-10

### Documented
- The canonical retraction rule: identity is (entity, value), a Retract cancels the equal live value or is a no-op, and timestamp and source are never part of matching (ADR-001, `docs/adr/001-retraction-identity-and-occurrence-modelling.md`; README "Retraction semantics")
- The `source` parameter of `FactAggregator::retract` and `retract_unknown` is renamed `retracted_by`: the provenance of the retraction, not a match key. Docs only, not breaking (parameter names are not API)

### Fixed
- Examples (README Quick Start, `aggregate_open_facts_into` doctest) cleared a single-valued field on any retract of the attribute; they now clear only when the retracted value equals the current one
- README install snippets said `0.2`; they now say `0.3`

### Internal
- CI uses `actions/checkout@v7`, which runs on Node 24 (v4 targeted the deprecated Node 20 runtime)

## [0.3.0] - 2026-11-03

### Added
- `FactAggregator::apply(&Fact)`, the single hook the folds call per fact. It sees the whole fact (entity, timestamp, source, operation); the default dispatches to `assert`/`retract` (#2)
- `aggregate_facts_into` resumes a fold into an existing map and returns the touched set: every key to which at least one fact was dispatched, a superset of the keys whose map state changed. Keys not in the set are guaranteed unchanged. A retract against an absent entity is a no-op: it is not dispatched and not touched. `retain_touched` sweeps only the touched keys, so cost scales with the delta (#3)
- `aggregate_facts_into_with` builds new entities with `init(&key)` instead of `Default`, and `FactAggregator::is_retired` (default `false`) removes an aggregate after a retract leaves it empty; its key stays in the touched set and a later assert recreates it (#4)
- `Attr<V>` and `OpenFact<E, V, S>` decode an attribute the reader's `V` cannot as `Attr::Unknown(UnknownAttribute)` instead of failing. `aggregate_open_facts_into` and `aggregate_open_facts_into_with` fold them, routing unknown facts to the new `FactAggregator::apply_unknown` (default: `assert_unknown`/`retract_unknown`). `Fact::into_parts` moves a fact's parts out (#6)
- The line codec `Fact::to_line`, `Fact::from_line` and `peek_entity` is public and available in core, without the `io` feature. The stream writers use the same encoder, so their output is `to_line` plus `'\n'` (#7)
- `StreamPosition`, an opaque, serde-serializable byte position in a fact stream, for resumable reads. `FactStreamReader::open_at` and `position`, `read_lines_at`/`read_lines_at_async` (raw lines for relays), `FactStore::read_at` and `AsyncFactStore::read_at`, and `ReadError::InvalidPosition` for positions past the end or not on a line boundary (#5)
- `FactStore::with_lock_timeout`/`lock_timeout` and `DEFAULT_LOCK_TIMEOUT` (5 s), with async equivalents on `AsyncFactStore` (#9)
- `AsyncFactStreamReader`, `AsyncFactStreamWriter` and `AsyncFactStore`'s error type are exported from the crate root (#8)

### Changed
- **BREAKING**: `aggregate_facts` and `aggregate_and_build` no longer create `Default` entries for entities that only see retracts (#3)
- `UnknownAttribute.v` now defaults to `null` when missing, so unit variants (`{"t":"X"}`) decode; they are re-emitted as `{"t":"X","v":null}` (#6)
- **BREAKING**: File I/O (`FactStore`, `FactStreamReader`/`FactStreamWriter` and their error types) now requires the new `io` feature; `tokio` implies `io`. This reverses the 0.2.0 note that the `io` feature was removed ("Simplified feature model: removed `io` feature").
- The MSRV is now 1.99
- **BREAKING**: `FactStreamWriter::write_batch`, `FactStore::append` and `append_batch` (and the async equivalents) return the `StreamPosition` just past the written lines instead of `()` (#5)
- **BREAKING**: Readers take no locks. `ReadError::AlreadyLocked`, `ReadError::LockTimeout` and the reader `open_with_timeout` are removed. Readers yield only complete (newline-terminated) lines (#9)
- **BREAKING**: `AsyncFactStore::latest_timestamp` is now `async` (#9)
- **BREAKING**: `FactStore` and `AsyncFactStore` iterators (`iter`, `iter_from`) yield `Result<Fact, ReadError>` instead of `Fact` (#8)
- **BREAKING**: `StoreError` is one type shared by `FactStore` and `AsyncFactStore` (#8)
- `iter_from(timestamp)` is documented as a time-travel query, not an efficient sync; use `read_at(position)` to sync (#5)
- **BREAKING**: `WriteError`, `ReadError` and `StoreError` are `#[non_exhaustive]`
- **BREAKING**: `append_batch` rejects a batch whose timestamps go backwards within the batch (`TimestampOrdering`). Previously such a batch was written
- Writers repair a torn tail (a file not ending in `'\n'`) by prefixing `'\n'`, so the fragment becomes one malformed line that readers skip
- Writers need read permission on the file
- An empty `append_batch` takes the file lock and returns a line-boundary position
- `read_lines_at` strips `"\r\n"`
- Dropping an async `write_batch`/`append_batch` future no longer cancels a write that has started: the batch lands and the lock is released afterwards
- The store timestamp cache is advanced before writing, so ordering holds even when an append is cancelled

### Fixed
- A long-lived reader no longer blocks writers (#9)
- Concurrent appends to one store no longer race the timestamp-ordering check or fail with `AlreadyLocked`: appends are serialized by a store mutex and wait up to the lock timeout (#9)
- Store iterators no longer silently stop at a malformed line or an I/O error; they yield an `Err` and continue (#8)
- The writer lock is released between writes, so concurrent reads are possible (2aa820a)
- A cancelled async write no longer leaks the exclusive file lock
- Non-contention lock errors (e.g. `ENOLCK`) surface as `Io` instead of a misleading `LockTimeout`
- `open_or_create` no longer fails on a non-UTF-8 line
- The latest-timestamp cache uses the batch max
- The io stream tests were never compiled; they now run in CI. CI also lints with clippy `--all-targets` and checks the core build on `wasm32-unknown-unknown`

### Internal
- Added `proptest` as a dev-dependency

### Migrating from 0.2
- Enable the `io` feature for `FactStore`, `FactStreamReader`/`FactStreamWriter` and their errors (`tokio` implies it).
- Store iterators yield `Result`: in `for fact in store.iter_from(t)` loops, add `let fact = fact?;` and decide how to handle `Err` (it no longer ends iteration silently).
- Retract-only entities no longer appear in `aggregate_facts`/`aggregate_and_build` results; do not rely on a `Default` entry for them.
- Remove matches on `ReadError::AlreadyLocked` and `ReadError::LockTimeout`, and calls to the reader `open_with_timeout`. Writers still report lock errors.
- Add `.await` to `AsyncFactStore::latest_timestamp`.
- Code that names the `()` result of `write_batch`/`append`/`append_batch` must expect `StreamPosition`; `append(f)?;` still compiles.
- For syncing, persist the `StreamPosition` returned by writes (or `FactStreamReader::position`) and resume with `read_at(position)` instead of `iter_from(timestamp)`.
- Match `WriteError`, `ReadError` and `StoreError` with a wildcard arm; they are `#[non_exhaustive]`.

## [0.2.0] - 2025-10-14

### Added
- `FactStore` for thread-safe, timestamp-ordered fact storage (sync I/O, always included)
- `AsyncFactStore` for async I/O with tokio (optional `tokio` feature)
- `iter_from(timestamp)` for efficient incremental synchronization
- Timestamp ordering validation on append
- Examples: `basic_usage`, `incremental_sync`, and `async_basic_usage`

### Changed
- **BREAKING**: Sync I/O dependencies (`fs2`, `parking_lot`) are now always included
- Simplified feature model: removed `io` feature, only `tokio` feature for async support
- `FactStore` and `AsyncFactStore` can coexist when `tokio` feature is enabled

## [0.1.0] - Initial Release

### Added
- Core fact types and operations
- Fact aggregation with `FactAggregator` trait
- Builder pattern with `Buildable` trait
- Basic I/O with sync and async readers/writers
- Unknown attribute handling
