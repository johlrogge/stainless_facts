# ADR-007: Projections are checkpointed folds on the sidecar layer
## Status
Accepted, 2026-12-10. Decisions 1, 2, 7 and 9 were made by the maintainer and are binding. Phase 1 (checkpoints, #18) is implemented first; the entity view follows.
## Decision
1. **A checkpoint is a projection kind on the sidecar layer (maintainer decision).** A user fold implements a public `Projection` trait, and `Checkpointed<P>` drives it with the ADR-003/ADR-006 machinery:
   - the anchor window and FNV check (Truncated, Replaced → rebuild);
   - incremental `update` from the recorded `end` up to a length snapshot, so lines appended during an update are seen by the next one;
   - atomic whole-file save; a torn file fails to load and is rebuilt;
   - `open_or_build`, which loads, checks, updates and saves if anything changed.

   Sketch (amended: the trait is `Checkpointable`, with `name` and `version` taken from the configuration, and `serialize_checkpoint`, which writes the saved state; see Amendments):
   ```rust
   pub trait Projection<E, V, S>: Serialize + Sized {
       type Checkpoint: DeserializeOwned; // what Self serializes as
       type Config: Clone;                // e.g. FoldPolicy; () if none
       const NAME: &'static str;          // stable id; names the file
       const VERSION: u32;                // bump when the fold's logic changes
       fn origin(config: Self::Config) -> Self;
       fn resume(cp: Self::Checkpoint, config: Self::Config) -> Self;
       fn observe(&mut self, fact: &OpenFact<E, V, S>);
   }
   ```
   `Checkpointed<P>` offers `open_or_build(stream, config)`, `open_or_build_at(stream, path, config)`, `update`, `save`, `get`, `get_mut`, `end`, `skipped`.

   The rejected alternative is #18's standalone `Checkpoint<S>`. It cannot tell when the saved state holds unknown attributes that `V` has since learned, so a resumed fold could differ from a fresh one, which breaks the rule that derived structures agree with the reader.

2. **A projection always observes `OpenFact` (maintainer decision).** The driver decodes each line exactly as the reader does (`Fact::<E, Attr<V>, S>`).
   - A line the reader rejects is Skipped, recorded, and re-checked after a load.
   - A line that decodes as an unknown attribute has its position recorded. After a load, if it now decodes as a known value, the result is `Staleness::SchemaChanged` and a rebuild. So adding a variant needs no version bump.
   - Changes that no recorded line reveals (a changed meaning, a removed alias, a stricter `Deserialize`) need a `VERSION` or `V::SCHEMA_VERSION` bump, as for the indexes.

3. **The header fingerprints everything the state depends on.** `NAME`, `VERSION`, the `type_name` of `E`, `V`, `S` and `P::Checkpoint`, `V::SCHEMA_VERSION` and `DECODE_VERSION`. A mismatch gives `HeaderMismatch` and a rebuild. `type_name` is not stable across compilers or renames; the worst it causes is a needless rebuild.

4. **No positions in `observe`.** ADR-001 rejected positions as identity, and a fold that used them would not survive a prune. Folds get facts only.

5. **File location.** `<stream>.proj.<NAME>` by default; `open_or_build_at` takes an explicit path.

6. **Save policy as for the indexes.** `open_or_build` saves when something changed; `update` works in memory; `save` is explicit. A TUI should debounce saves or save on exit: each save rewrites the whole file. Several processes may share one file without a lock: each save is atomic and describes a valid prefix, and if saves race, the last one wins and the next open replays the difference.

7. **The canned entity view is a non-absorbing `Folding` (maintainer decision).** (Amended: the alias is to be named `LiveView`, as `EntityView` is taken; see Amendments.)
   - `pub type EntityView<E, V, S, K = ()> = Folding<E, V, S, K>;` and `Folding::view_only(rule)`, which absorbs nothing.
   - New listing: `Folding::entities()` (live heads in first-seen order) and `entities_with(&AttrKey<K>)`.
   - It is a `Projection`, so `Checkpointed<EntityView<..>>` is the ready-made "what is live", with provenance (`FoldedLive { first, last, source, origins }`) per live value.
   - Configuration stays the type-level `FoldKey` plus the runtime `FoldPolicy::rule`. Unknown attributes get `AttrKey::Unknown(t)`.
   - Turning on `absorbs` makes it the folded view of ADR-005, with no other change.
   - `FoldPolicy` becomes `Clone` (its closures move from `Box` to `Arc`), which `Config: Clone` needs.

8. **No history strategy.** History is `EntityIndex`'s job (positions plus reads). A projection that kept history would grow with every assert.

9. **Source-aware liveness: guidance only (maintainer decision).** ADR-001's identity, (entity, value), stays the only liveness in the crate. For claims that must be retractable per source, model them as different facts, the Datomic way:
   - one attribute per source (`ScannedBpm`, `UserBpm`), with the view preferring one; or
   - the source inside the value (ADR-001 Decision 6).

   A user who must read a legacy log written under source-scoped semantics can write that fold as their own `Projection`, for example over `LiveSet<(Scope, Attr<V>), S>`, and still gets checkpoints.

10. **Ready-made `Projection` impls.**
    - `Aggregates<E, A>`: a newtype over `HashMap<E, A>` driven by `aggregate_open_facts_into`, for any `A: FactAggregator + Default + Serialize + DeserializeOwned`. It serializes as a list of pairs (JSON object keys must be strings) and keeps the last touched set. This lets an existing aggregator stop re-reading the stream with no rewrite.
    - `Folding<E, V, S, K>` and `FoldingAggregates`.

11. **Sync only, behind the `index` feature.** Projections share the sidecar layer, which lives behind `index`. Async callers use `spawn_blocking`.

12. **The sidecar layer generalises.** `IndexKind`'s consistency check currently requires `indexed == positions.len()`; a projection holds no positions, so that check becomes per kind. The kind trait stays crate-private; `Projection` is the public face.

## Laws
Property-tested, with a public test helper so users can check their own projections:
1. **Split:** for every line boundary k, opening a checkpoint saved after the first k lines and updating to the end equals a cold build.
2. **Reader:** a cold build equals `origin` folded over every fact an `OpenFact` reader accepts, in log order.
3. **Rebuild:** after a truncation, replacement, version or type change, torn file, or newly known variant, the result equals law 2.
4. **Idempotent:** an update with no new lines changes nothing and saves nothing.
5. **Snapshot:** lines appended during an update are not seen until the next one. (Amended, stated precisely: see Amendments.)

The laws hold only if `observe` is deterministic, depends only on the facts and their order (no wall clock, no `HashMap` iteration order leaking into state), and `resume(deserialize(serialize_checkpoint(p)))` behaves like `p` (`serialize_checkpoint` is the projection's `Serialize` unless overridden; see the P2 touched-set amendment). The helper compares states as `serialize_checkpoint` writes them, so what it leaves out is never compared. That is the user's side of the contract, and the test helper exists to catch violations.

## Why
MDMA re-reads its stream from the start on every page and after every write, which makes bootstrap quadratic, and has written "what is live" three times. `StreamPosition` and `aggregate_facts_into` already let a fold resume, but nothing saves the state and checks it against the stream. The sidecar layer already does exactly that for the indexes, including the schema-evolution checks that keep derived state equal to the reader. Reusing it gives checkpoints those guarantees for free, and `Folding` already is the per-attribute "what is live" view with provenance.

## Alternatives considered
- **Standalone `Checkpoint<S>` (#18 as written)** — rejected (maintainer decision): cannot detect schema evolution inside opaque state.
- **The fold chooses `Fact` or `OpenFact`** — rejected (maintainer decision): more API surface; `OpenFact` already gives known values directly.
- **A separate `EntityView` type** — rejected (maintainer decision): duplicates `Folding`, and its reader agreement would have to be re-proven.
- **A `ScopedLiveSet` for source-aware liveness** — rejected (maintainer decision): stainless keeps one liveness rule; per-source claims are modelled as different facts.
- **Save on every update** — rejected: write amplification; callers decide.
- **Positions passed to `observe`** — rejected (ADR-001).

## Consequences
**Positive**
- A fold's cost on open is proportional to the lines added since the last save.
- Existing aggregators, `Folding` and `FoldingAggregates` become checkpointable without a rewrite.
- Checkpoints get the same staleness and schema-evolution guarantees as the indexes.

**Negative**
- A cold build buffers the tail before applying it (as the indexes do); for very large streams this needs a streaming apply.
- Every save rewrites the whole file.
- `type_name` changes cause needless rebuilds.
- `Ledger` keeps every distinct value ever seen, so a `Folding` checkpoint grows with history.
- An in-place edit outside the 4 KiB anchor window is still undetected (ADR-003).

## Phasing
- **P1 (0.7.0):** sidecar generalisation, `Projection` (implemented as `Checkpointable`), `Checkpointed`, `Aggregates`, the `Folding`/`FoldingAggregates` impls, the laws and the test helper (#18).
- **P2:** `EntityView` (to be named `LiveView`, see Amendments), `view_only`, entity listing, `FoldPolicy: Clone`; an MDMA adoption guide.
- **Later:** a single-scan driver feeding indexes and projections together; async; rolling back to `first_change` after a prune.

## References
- ADR-001 (identity, Decision 6), ADR-003 (sidecar), ADR-005 (folding), ADR-006 (index family, `SchemaVersion`, `DECODE_VERSION`).
- Issue #18.

## Amendments
Phase 1 as implemented. These settle details the decisions left open and record where the implementation departs from the text; none changes decisions 1, 2, 7 or 9.

- **The trait is `Checkpointable` (maintainer decision, review of P1).** The text's `Projection` would clash with the crate root's `Projection`, the folding enum (`Latest`, `Earliest`, `Union`). The trait is `index::Checkpointable` and is re-exported at the crate root with `Checkpointed`, `CheckpointId` and `Aggregates`. Where the decisions say "a `Projection`", read "a `Checkpointable`"; "projection" stays the name of the concept.
- **Per-instance name and version (maintainer decision, review of P1).** The sketch's `NAME` and `VERSION` stay, as defaults of two new trait functions:
  ```rust
  fn name(config: &Self::Config) -> Cow<'static, str> { Cow::Borrowed(Self::NAME) }
  fn version(config: &Self::Config) -> u32 { Self::VERSION }
  ```
  The ready-made impls take theirs from the configuration: `Aggregates` is configured with a `CheckpointId` (a name and a version), `Folding` and `FoldingAggregates` with `(CheckpointId, FoldPolicy)`. So each aggregator of a stream gets its own file from `open_or_build`, and a user bumps the version when the aggregator or the policy (not saved) changes. Their `NAME` and `VERSION` are not used. The header records the effective name and version (decision 3), and decision 5's file is `<stream>.proj.<name>`.
- **Names are safe in a file name.** A name is 1 to 255 bytes of ASCII letters, digits, `-`, `_` and `.`, not starting with `.`; anything else is `IndexError::InvalidName`. `CheckpointId::new` checks it, and so do `checkpoint_path` and `open_or_build`, for a name a user's `name` returns. `open_or_build_at` takes any path and does not check.
- **Type parameters.** The driver is `Checkpointed<P, E, V, S>`, not `Checkpointed<P>`: `Checkpointable<E, V, S>` is generic over the stream's types, so one type can project streams of several types.
- **Extra methods.** Besides decision 1's list: `build(stream, config)`, `load(path, config)`, `checkpoint_path(stream, &config)` (a `Result`, as the name is checked), `observed()` (facts observed) and `into_inner()`. `update` reports the facts observed as `Update`'s `indexed`.
- **Header (decision 3).** Fields, in order: `name`, `projection_version`, `entity_type`, `value_type`, `source_type`, `schema_version`, `projection_type`, `checkpoint_type`, `decode_version`, `probe`, under the format `stainless-facts/projection` version 1. `projection_type` is `type_name::<P>()` (added in review of P1): the checkpoint type alone does not tell projections apart, since `FoldingAggregatesCheckpoint` leaves out the `FoldKey`, which drives the state, and two user projections with `Checkpoint = Vec<..>` share a checkpoint type. The entity type and decoding fields are the value and attribute indexes' own (`attr_line`), so an entity type mismatch is reported as `EntityTypeMismatch` rather than `HeaderMismatch`, and the serde_json `probe` is recorded as for those indexes. The entries are `{"unknown": [position, ..], "retagged": [position, ..], "state": <P>}`.
- **Consistency check (decision 12).** `IndexKind` checks the indexed count per kind; a projection checks only that it observed no fewer lines than it recorded as unknown or retagged, and that the unknown and the retagged positions are each strictly ascending, before `end`, apart from each other and apart from the skipped ones.
- **`observe` takes the fact by value (review of P1).** The sketch's `observe(&mut self, fact: &OpenFact<E, V, S>)` is `observe(&mut self, fact: OpenFact<E, V, S>)`: the driver owns each decoded fact, records an unknown attribute's position before handing it over, and a projection that keeps values (`Aggregates`, through `aggregate_open_facts_into`) takes them without a clone. So `Aggregates` needs no `V: Clone` or `S: Clone`.
- **Retagged lines (review of P1).** Decision 3 promises a rebuild when a line reads differently after a load. Skipped and unknown lines were re-checked, but a value type with a catch-all variant (`#[serde(other)]`, or an untagged fallback) reads a tag it does not know as a known value, so the line was neither, and a variant added for that tag later went unnoticed. The driver (and the value and attribute indexes, ADR-006) now also records a line whose known value serializes under another tag than the line's raw `t`, or under none, and re-checks it on the first update after a load: still a known value whose tag differs from the line's, or `Staleness::SchemaChanged`. A line read through an alias is recorded too and reads the same after a load, so it is checked once and rebuilds nothing. This needs `V: Serialize` on the driver. An untagged catch-all that serializes the line's own tag back is not detectable this way.
- **The checkpoint file is never the stream, and a caller's file is not clobbered (review of P1).** `open_or_build_at(stream, path, ..)` with `path` naming the stream (the same path, a symlink or a hard link) would rename the checkpoint over the stream. The sidecar layer refuses that with `IndexError::SidecarIsStream` before reading or writing: both paths are canonicalised (a missing file by its canonical parent), and on Unix their device and inode are compared when both exist. `open_or_build` checks it too (a hard link at the default path). And at a path the caller chose, `open_or_build_at` does not replace a file that does not load and does not start as a checkpoint does (`{"format":"stainless-facts/projection"`, or a prefix of it, so a torn or empty checkpoint is still replaced): it returns the rebuilt projection with `Saved::Failed(IndexError::ForeignFile)`. An explicit `save` replaces whatever is at the path, as documented.
- **Touched sets (review of P1).** What a projection reports as touched after a resume is per impl, and `Checkpointed::get_mut` documents it: `Folding` saves its touched set in its checkpoint, so drain it (`take_touched`) before saving or a resumed fold reports it again; `Aggregates` does not save it, and `resume` starts empty; `FoldingAggregates` exposes none through `Checkpointed`. P2 should settle one rule (likely: never saved) before a listing builds on it.
- **Law 5, stated precisely.** An update takes the stream's length when it starts and reads lines while its cursor is before that length: a line that starts before the length is read if its newline is there when the update reaches it, even if the newline was appended after the update started; a line that starts at or after the length is not read until the next update.
- **Case-insensitive filesystems.** Two checkpoint names differing only in case (`Mood` and `mood`) name one file on a case-insensitive filesystem (macOS and Windows by default), so their saves replace each other and each open rebuilds. Keep names unique ignoring case. The kind's suffix stays a constant (`.proj`); `Checkpointed` computes the file name, and the sidecar layer gained `open_or_build_at`, which takes the sidecar's path.
- **`Aggregates` (decision 10).** It serializes as pairs sorted by entity, so it needs `E: Ord`; that makes the file deterministic, which the law helper relies on. It is its own checkpoint type (`Deserialize` reads the pairs back and rejects an entity listed twice, so such a file is unreadable and rebuilt rather than collapsed). The touched set is not saved: after a load it holds what the update read.
- **Renaming decision 7's alias (review of P1).** The crate root already re-exports `prune::EntityView` (released in 0.5), so P2's non-absorbing `Folding` alias is to be named `LiveView` (`pub type LiveView<E, V, S, K = ()> = Folding<E, V, S, K>`); the rest of decision 7 stands.
- **`FoldPolicy: Clone`** was done in P1, as `Config: Clone` needs it for the `Folding` impls (decision 7 placed it in P2).
- **Law helper.** `index::projection_laws::check_laws` checks laws 1 to 4 (for law 3: a truncation, a torn checkpoint, a projection version or type change, and, when the stream's last 4 KiB hold more than newlines, a replacement of the same length) over a stream given as bytes, and returns a `LawViolation` naming the law and the line boundary. Law 5 needs a writer racing the update and is tested inside the crate only. The helper compares serialized states, so it also needs deterministic serialization.
- **Unknown attributes in a `Folding` checkpoint (fixed in P1, maintainer decision).** A line whose attribute `V` rejects for a duplicate key in `v` is an unknown attribute to the reader, and its `Attr` re-serializes as JSON that `V` decodes. The `Ledger` in `FoldingCheckpoint` and `FoldingAggregatesCheckpoint` stored values as plain `Attr`s, so such a value resumed as the known one, which a later Retract of it cancelled in the resumed fold but not in a cold build. `Ledger` now stores an unknown value tagged, `{"unknown": {"t": .., "v": ..}}`, which reads back as unknown, and a known value as before. It reads both forms, so checkpoints written by 0.5 and 0.6 still load, with their old reading. A value type whose own serialization is an object with the single key `unknown` would be read as tagged; no `Attr` value type serializes so (`V` serializes as `{"t": .., "v": ..}`). The law tests generate such lines for `Folding` and `FoldingAggregates`.
- **Phase 2 as implemented: `LiveView`.** `pub type LiveView<E, V, S, K = ()> = Folding<E, V, S, K>;` in the `folding` module, re-exported at the crate root (core, no feature). The alias carries no bounds (Rust does not check them on aliases); `Folding`'s own `V: RefSchema<E>` applies, so a value type with no refs implements `RefSchema` with no tags and a `ref_target` that is always `None` (shown in the docs). `Folding::view_only(rule)` is `Folding::new(FoldPolicy::new().rule(rule))`; checkpointed, the configuration is `(CheckpointId, FoldPolicy::new().rule(..))`, so no new `Checkpointable` impl was needed. A property test checks that its answers (statuses, `entities`, `entities_with`, every key's live values with stamps, sources and origins, and the current ones under each `Projection`) equal a fold of an `OpenFact` reader into a `LiveSet` per (entity, attribute), cold, fed by hand and resumed at any line boundary, and `check_laws` holds for it.
- **`entities()` and `entities_with` (P2).** A *live head* is an entity whose `status` is `Live`: seen, not folded into another head, and with at least one live value. `entities()` lists exactly those, in first-seen order (the order of the first fact observed on each, whatever its operation), so exactly the entities with a `view`; for a `LiveView`, the entities with something live. An entity that only saw retracts, or whose every assert was retracted, is `Retired` and not listed, as for the reader's `LiveSet`s, which are then empty. `entities_with(key)` lists the entities `e` of `entities()` whose `view(e).attr(key)` is not empty: for a `LiveView`, those with a live value under the key; with absorb edges, those with a member the key's `Lineage` lets contribute (`Drop`: the head itself; `Merge`, `KeepTarget`: any member). Both are computed from the ledgers on each call, walking the seen entities (and for `entities_with` their live values), never the stream; they need no new state, so `FoldingCheckpoint` is unchanged and a resumed folding answers as a fresh one. A per-key index would need `K: Hash` on `observe`, which `Folding`'s released API does not require; it is left until a measurement asks for it.
- **Touched sets are never saved (P2, settles the P1 amendment).** One rule for `Aggregates`, `Folding` (so `LiveView`) and `FoldingAggregates`: a projection built from `origin` has touched every entity its facts touched; one resumed has touched nothing, and each update adds what it reads. A touched set is a change notification, not state: saving it made the file grow with every un-drained entity (all of them after a cold build) and made "what changed" depend on whether the user saved after draining. The rule holds on the `Checkpointed` path only: the released `Serialize` of `Folding` and `Folding::resume` (0.5, 0.6) keep the entities touched and not yet drained in `FoldingCheckpoint` and restore them, and users who serialize a `Folding` themselves keep that. `Checkpointable` gained `serialize_checkpoint`, which writes the saved state and defaults to the projection's `Serialize`; `Checkpointed` and `check_laws` serialize through it, so what it leaves out is neither saved nor compared by the laws. `Folding` overrides it to write its `FoldingCheckpoint` with `"touched": []` (the same format, so a `Checkpointed` file still deserializes as a `FoldingCheckpoint`), and its `Checkpointable::resume` drains what a file lists (one written by P1). `FoldingAggregates` needs no override, since `apply_open_facts` drains its folding's set after each batch; its `Checkpointable::resume` drains what a file lists too. `FoldingAggregates` gained `take_touched`, filled only by its `Checkpointable::observe` (the touched sets `apply_open_facts` returns); `apply_facts` and `apply_open_facts` still return theirs and add nothing to it, so users who feed it themselves do not accumulate a set they never drain.
- **Measured (P2 benchmark, `examples/bench_bootstrap.rs`).** Two costs to note, neither a correctness issue. A checkpoint re-decodes every line it recorded as an unknown attribute on the first update after each load (decision 2), so a stream mostly unknown to the reader pays a near full decode on every open (a generated 50,000-fact stream: the warm open of `Checkpointed<Aggregates>` took 97 ms read with a value type that knows nothing, against 1.3 ms with known attributes). And a `LiveView` checkpoint keeps every distinct value each entity ever had (the `Ledger`, see Negative consequences): for the same stream (4.4 MiB, a unique play per fact) the `Checkpointed<LiveView>` file was 6.6 MiB, against 205 KiB for `Checkpointed<Aggregates>` and 462 KiB for the `EntityIndex` sidecar, and loading and saving it dominates its warm and incremental opens (55 and 84 ms, against 1.3 and 2.6 ms for `Checkpointed<Aggregates>`).
- **Floats are read correctly rounded.** serde_json's `float_roundtrip` feature is enabled, so a float written and read again is the same float (an unknown attribute's `v` in a checkpoint, for one). That changes how lines read, so `DECODE_VERSION` is 2 and value and attribute index files from 0.6 are rebuilt once. Consequences outside the crate's own files: Cargo features unify, so every serde_json in a user's build reads floats this way (more correct, slower); the minimum serde_json is 1.0.54, the first with `float_roundtrip`; checkpoints users saved themselves under 0.5 or 0.6 (`FoldingCheckpoint`, aggregator snapshots) may hold floats read up to one ULP off and unknown values resumed as known, so they should be re-folded; and 0.6 cannot read a 0.7 `FoldingCheckpoint` holding a tagged unknown value.
