# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0] - 2026-12-10

### Added
- Checkpointed projections (`index` feature, #18, ADR-007, README "Checkpointed projections"): a fold of a stream saved next to it, in `<stream>.proj.<name>`, and resumed by reading only the lines appended since
  - `Checkpointable<E, V, S>`: the trait for a fold that can be checkpointed (`Checkpoint`, `Config`, `NAME`, `VERSION`, `origin`, `resume`, `observe`, which takes each `OpenFact` by value, `name` and `version`, which take the name and version from the configuration and default to `NAME` and `VERSION`, and `serialize_checkpoint`, which writes the saved state and defaults to the projection's `Serialize`; what it leaves out is neither saved nor compared by `check_laws`)
  - `Checkpointed<P, E, V, S>`: drives a projection with the sidecar machinery of the indexes. `open_or_build`, `open_or_build_at` (a checkpoint file of your choosing), `build`, `load`, `save`, `update`, `checkpoint_path`, `get`, `get_mut`, `end`, `observed`, `skipped` and `into_inner`. Each line is decoded as an `OpenFact<E, V, S>` reader decodes it; the checkpoint records the projection's name and version, the type names of the projection, `E`, `V`, `S` and the checkpoint, `SchemaVersion::SCHEMA_VERSION` and the crate's decoding, and is rebuilt when any differ, when the stream was truncated or replaced, when the file is torn, or (`Staleness::SchemaChanged`) when a line the reader rejected, read as an unknown attribute, or read as a known value under another tag than its own reads differently after a load. Needs `V: Serialize + DeserializeOwned + SchemaVersion`
  - `CheckpointId`: the name (it names the file) and version of one use of a ready-made projection; the configuration of `Aggregates`, and with the `FoldPolicy` of `Folding` and `FoldingAggregates`. Bump the version when the aggregator or the policy changes. Names that differ only in case share a file on a case-insensitive filesystem
  - `Aggregates<E, A>`: any `FactAggregator` per entity as a projection, so an existing aggregator resumes with no rewrite (it needs `Serialize`, `Deserialize` and `Default`). It reads like the `HashMap<E, A>` and keeps the entities touched since `take_touched` (not checkpointed: a resumed `Aggregates` has touched nothing). It is its own checkpoint (`Serialize` and `Deserialize`, as a list of entity and aggregate pairs; a list naming an entity twice does not deserialize)
  - `Checkpointable` impls for `Folding` and `FoldingAggregates`, configured with a `CheckpointId` and the `FoldPolicy`
  - Touched sets are never checkpointed (ADR-007), one rule for every ready-made projection: the checkpoint of a `Folding` (or `LiveView`, or `FoldingAggregates`) lists no touched entity, and one resumed through `Checkpointed` starts with none, even from a file that lists some. So after `open_or_build` the touched set of `Aggregates`, `Folding`, `LiveView` and `FoldingAggregates` holds what the lines read since the load changed, every entity after a rebuild. Serializing a `Folding` yourself and `Folding::resume` are unchanged: the `FoldingCheckpoint` keeps the entities touched and not yet drained, and `resume` restores them
  - `index::projection_laws`: `check_laws`, `Law` and `LawViolation`, a test helper (no test framework needed) that checks the split, reader, rebuild and idempotence laws for your projection over a stream you give it
  - `IndexError::InvalidName`: a checkpoint name that is not safe in a file name (only ASCII letters, digits, `-`, `_` and `.`, not first `.`, at most 255 bytes)
  - `IndexError::SidecarIsStream`: the checkpoint path given is the stream itself (the same path, a symlink or a hard link to it), so nothing is opened or written
  - `IndexError::ForeignFile`: `open_or_build_at` does not replace a file at the path you chose that this crate did not write (it does not start as a checkpoint does); it returns the projection with `Saved::Failed(ForeignFile)` instead
- `FoldPolicy` is `Clone` whatever its type parameters (a clone shares the closures)
- `LiveView<E, V, S, K = ()>` (ADR-007, README "What is live: `LiveView`"): the ready-made "what is live" view, a type alias of `Folding` whose policy absorbs nothing. Per entity and attribute it gives the live values with provenance (`FoldedLive`: `first`, `last`, `source`) and the current one(s) under the attribute's `Projection`, exactly as an `OpenFact` reader folding each (entity, attribute) into a `LiveSet` with `LatestWins`, `EarliestWins` or `Union` would (property-tested, cold and resumed). `Checkpointed<LiveView<..>, E, V, S>` keeps it next to the stream, configured with a `CheckpointId` and `FoldPolicy::new().rule(..)`
- `Folding::view_only(rule)`: a `LiveView`, the same as `Folding::new(FoldPolicy::new().rule(rule))`
- `Folding::entities()`: the live heads in first-seen order, exactly the entities with a `view` (status `Live`); for a `LiveView`, the entities with at least one live value. `Folding::entities_with(&AttrKey<K>)`: those whose view has a value under the key (for a `LiveView`, a live value under it; with absorb edges, from a member the key's `Lineage` lets contribute). Both walk the folding's memory, never the stream, and need no new state, so checkpoints are unchanged
- `FoldingAggregates::take_touched`: the entities touched by the facts a `Checkpointed` fed it since the last call (`apply_facts` and `apply_open_facts` still return theirs and do not add to it)
- Adoption guide, `docs/guides/adoption.md`: positions, the entity index, `Checkpointed<Aggregates<..>>`, `Checkpointed<LiveView<..>>`, source-aware retracts (with a custom projection for legacy source-scoped logs), a differential check against existing code, a benchmark, and serde_json's `float_roundtrip`
- Examples (`index` feature): `bench_bootstrap` (full scan, `EntityIndex` and checkpoints, cold, warm and incremental, on a generated stream or a copy of yours, in a directory of your choosing with `--dir`; it fails if a warm or incremental open rebuilt instead of resuming), `differential_check` (an old full-reread fold against `Checkpointed<Aggregates<..>>` and `Checkpointed<LiveView<..>>`, cold and resumed, on a copy of a stream), `scoped_liveness` (source-scoped liveness for a legacy log as a custom `Checkpointable`, with its laws checked)

### Changed
- Floats are now read correctly rounded: serde_json's `float_roundtrip` feature is enabled. Before, a float could be read one ULP off, so a float written and read again (an unknown attribute's `v` in a checkpoint) need not be the same float. The value and attribute indexes record this in `decode_version`, now 2, so their sidecars are rebuilt once
  - Cargo features unify, so this enables `float_roundtrip` for every use of serde_json in your build, not only this crate's: more correct, and float parsing is slower
  - The minimum serde_json is now 1.0.54, the first release with `float_roundtrip`
  - Checkpoints you saved yourself under 0.5 or 0.6 (a `FoldingCheckpoint`, `FoldingAggregatesCheckpoint` or a serialized aggregator) may hold floats read up to one ULP off, and unknown attributes resumed as known values (see Fixed); fold the stream again rather than resume them
  - 0.6 cannot read a `FoldingCheckpoint` or `FoldingAggregatesCheckpoint` written by this release that holds an unknown attribute (it is stored tagged, see Fixed), so downgrading needs a fresh fold
- The value and attribute index sidecars (`.avet`, `.aevt`) gain a `retagged` list in their entries (see Fixed). Sidecars of 0.6 are rebuilt once anyway (`decode_version`)

### Fixed
- The value index, the attribute index and checkpointed projections now notice a variant added beside a catch-all (`#[serde(other)]`, an untagged fallback variant): a line whose tag the value type reads as a known value under another tag (a catch-all, or an alias) is recorded and checked again on the first update after a load, and gives `Staleness::SchemaChanged` when it now reads differently. Before, such a line read as known, so it was not recorded as unknown, and a variant added for its tag went unnoticed, unlike a fold of the whole stream. A line read through an alias reads the same after a load, so it is checked once and causes no rebuild. Not detectable: an untagged catch-all that serializes the line's own tag back
- A `Folding` or `FoldingAggregates` checkpoint (`FoldingCheckpoint`, `FoldingAggregatesCheckpoint`) now resumes an unknown attribute as unknown when `V` decodes its JSON (for example, the reader read it with a duplicate key in `v`, which `V` rejects, and its `v` holds the key once). Before, it resumed as the known value, which a later Retract of that value cancelled, unlike a fold of the whole stream. Unknown attributes are now stored as `{"unknown": {"t": .., "v": ..}}`; known values are stored as before, and checkpoints written before still load, as they did

### Internal
- The sidecar layer opens a sidecar at a given path and checks the indexed count per kind, so a projection kind fits it; the `.entities` and `.vaet` bytes are unchanged (golden tests), `.avet` and `.aevt` change only in `decode_version`, and the new `.proj.<name>` format is pinned by a golden test too
- Property tests check the laws for `Aggregates`, `Folding` and `FoldingAggregates` with a real reader, also over a checkpoint saved before a variant was added, over unknown attributes with a duplicate key, and over unknown attributes holding floats written with 17 significant digits

## [0.6.0] - 2026-12-10

### Added
- `ReverseIndex<E, V>` and `Referrer` (`index` feature): the reverse index (Datomic's VAET, for refs only) answering "who refers to X" without scanning the stream, in the `<stream>.vaet` sidecar (#22, ADR-006, README "Reverse index"). `build`, `load`, `save`, `update`, `open_or_build`, `sidecar_path`, `targets`, `refs_to` (live referrers), `ref_history` (every referrer seen), `owner`, `read_referrers` (every line of every referrer, live or not, in log order), `end`, `indexed` and `skipped`. Plain and component refs are both indexed
- `peek_entity_and_tag`: decodes only a line's entity and the attribute's `t` tag, for routing by attribute
- The `SchemaVersion` trait with `SCHEMA_VERSION` (default `0`): a value type's schema version, recorded by the reverse, value and attribute indexes, which are rebuilt when it changes. `ReverseIndex`, `ValueIndex` and `AttributeIndex` need it on the value type (an empty `impl` will do); `RefSchema` does not. Adding a variant or a field with a default needs no bump; bump it when lines already written change meaning while every stored value still decodes the same (a ref moved to another field, an alias removed, a field added that old lines already carry, a stricter `Deserialize` of the entity or provenance type under the same name; the value and attribute indexes catch an alias removed or a field added on each value's first line, which they store, so for them only later lines need the bump)
- `Staleness::SchemaChanged`: the index now reads a line differently than when it was built, so it is rebuilt: a line the reverse, value or attribute index had skipped now classifies (for the reverse index, it decodes with the value type), a line the value or attribute index read as an unknown attribute now decodes as a value of the value type (a variant was added), or (at `load`) a value the value or attribute index stored now decodes differently (a variant removed, a payload type changed, an alias removed, a variant renamed with its old name kept as an alias, an unknown attribute the value type now knows)
- `IndexError::HeaderMismatch`: a sidecar header field does not match this reader: for the reverse index another value type, other ref tags or another schema version (`value_type`, `ref_tags`, `schema_version`); for the value and attribute indexes another value or provenance type, schema version, crate decoding version or serde_json number handling (`value_type`, `source_type`, `schema_version`, `decode_version`, `probe`), and for the value index other tags (`tags`)
- `ValueIndex<E, V, S>`, `Holder` and `HeldValue` (`index` feature): the value index (Datomic's AVET, for the attributes you opt in by tag) answering "which entity has this value" without scanning the stream, in the `<stream>.avet` sidecar (#23, ADR-006, README "Value index"). `build`, `load` and `open_or_build` take the tags; `save`, `update`, `sidecar_path`, `tags`, `values` (each value, a `&Attr<V>`, with its holders), `holders` (live holders of a tag and payload), `history` (every holder seen), `holders_of` and `history_of` (by a whole value), `holders_of_attr` and `history_of_attr` (by an `Attr<V>`), `end`, `indexed` and `skipped`. It agrees exactly with an `OpenFact<E, V, S>` reader and a `LiveSet` fold: each line is decoded with the reader's own code path and values are told apart by `Attr<V>`'s `Eq`, so serde aliases, extra keys, the sequence form, sets in any order, defaulted fields, unknown attributes and integers wider than 64 bits mean what they mean to the reader, and lines the reader rejects are skipped. Every value, known or unknown, is stored as the attribute text of the line it was first read from and decoded back on load as the reader decodes it, so a value whose serialization does not round trip (a field skipped when serializing, a float that does not read back exactly) is still indexed exactly. Tags are serialized names. Needs `V: Serialize + DeserializeOwned + Eq + Hash + Clone + SchemaVersion`
- `AttributeIndex<E, V, S>` and `Holding` (`index` feature): the attribute index (Datomic's AEVT, for every attribute) answering "which entities have this attribute" without scanning the stream, in the `<stream>.aevt` sidecar (#24, ADR-006, README "Attribute index"). `build`, `load`, `save`, `update`, `open_or_build`, `sidecar_path`, `tags`, `entities_with` (entities with a live value of the attribute), `history` (every entity seen with it), `live_values` (one entity's live values as `&Attr<V>`, in exactly the order of a reader's `LiveSet`), `has`, `attributes_of` (the tags an entity has now), `end`, `indexed` and `skipped`. It decodes, identifies and stores values as the value index does, with a `LiveSet` of its own per entity and attribute, needs no list of tags, and keeps each entity's live values but not dead ones, whose lines stay as positions
- `IndexError::NotIndexed`: a value index was asked about a tag it was not built for
- `IndexError::InvalidValue` and `InvalidValueReason`: a payload or value to look up in a value index does not serialize to JSON or does not decode as an attribute, and why
- `IndexError::UnindexableLine`: the attribute index met a line the reader accepts whose value, known to the value type, has no serialized tag (it does not serialize as an object with a string `t`: a bug in the value type, such as an untagged variant, never in the data), so `build` and `update` fail at its position instead of skipping it. The value index never reports it: such a value cannot be under an opted-in tag

### Changed
- The `IndexError::NotAnIndex` message is now "Not an index of this kind" (it also covers a sidecar of another index's format)

### Fixed
- The sidecar header is now read on its own and the entries are decoded straight from the file, without going through `serde_json::Value`, so reverse index sidecars whose values contain integers wider than 64 bits load too (the `EntityIndex` case was fixed in 0.5.1)

### Internal
- The sidecar machinery (load, save, staleness checks, anchor) is shared by `EntityIndex`, `ReverseIndex`, `ValueIndex` and `AttributeIndex`; the `.entities` bytes are pinned by a golden test, so the format is unchanged, and the new `.vaet`, `.avet` and `.aevt` formats are pinned by golden tests too
- The value and attribute indexes share how they decode a line as the reader does, the value key (an `Attr<V>` with a hash consistent with its `Eq`), storing and restoring values, and the header fields (`src/index/attr_line.rs`); real-reader property tests check that both agree exactly with an `OpenFact` reader and a `LiveSet` fold, aliases, sets, unknown attributes and backdated asserts included, also for a value type that gained a defaulted field over a sidecar written before
- `LiveSet::from_parts` (crate-internal, used to restore the attribute index) checks the seqs too: `first.seq <= last.seq`, every seq below the next one, no seq twice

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
