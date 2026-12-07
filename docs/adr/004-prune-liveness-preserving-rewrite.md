# ADR-004: Prune is a liveness-preserving rewrite of the stream
## Status
Accepted, 2026-12-07. Proposed 2026-12-06. Decisions 1 to 9 are as proposed, amended where the implementation settled details (see Amendments).
## Decision
1. **The reduction.** Prune rewrites the stream so that, per entity and per live value, only the lines needed to reproduce ADR-001's view remain. Group each entity's lines by value (`Attr<V>`, compared with `==`, as in ADR-001). Look at the asserts after the group's last Retract:
   - **None**: the value is not live. Drop every line of the group (asserts, retracts and no-op retracts).
   - **Otherwise**: keep **F**, the first such assert in log order (it sets `first`), and **L**, the one with the greatest `(at, log order)` (it sets `last` and `source`). F may be L. Every Retract line is dropped.
   - `Attr::Unknown` follows the same rule, with `UnknownAttribute` equality.
   - An entity with no live value vanishes.

   **Equivalence contract.** For every kept non-empty entity, any aggregate that splits facts into `LiveSet`s by a function of the *whole value* re-folds to identical live values, `first.at`, `last.at`, `source` and stamp order, so the LatestWins, EarliestWins and Union views are identical. Only `Stamp::seq` is renumbered, because it counts the set's own asserts, so compare projections that ignore `seq`. Arbitrary aggregates are not covered: history-dependent ones (counters, multisets such as legacy `TrackStarted(ByQueue)`) see fewer lines. The escape hatch is `Retention::AllLines`, chosen per value by the rule, which keeps every line of that group.

   Lines that do not decode are an error by default. Pass 1 collects all of them and fails before any temp file exists. `Unreadable::Keep` copies them verbatim instead. A torn tail counts as unreadable. Blank lines are not emitted, but blank lines alone never trigger a rewrite: only a dropped line does (`Outcome::Unchanged` otherwise). `dry_run` takes no lock and ignores a torn tail, which may be a write in progress. (Amended 2026-12-07.)

2. **The rule is a pure predicate over the folded view.** It is not a `FactAggregator`. The cut-off is a parameter of the rule, there is no `Utc::now`, and the rule must not depend on `Stamp::seq` values.
   ```rust
   pub enum Verdict { Keep, Drop }
   #[non_exhaustive] pub enum Retention { #[default] Live, AllLines }
   pub trait PruneRule<E, V, S> {
       fn verdict(&mut self, e: &E, view: &EntityView<'_, V, S>, ctx: &Context<'_, E, V, S>) -> Verdict;
       fn retention(&self, _v: &Attr<V>) -> Retention { Retention::Live }
   }
   // blanket impl for FnMut(&E, &EntityView, &Context) -> Verdict
   ```
   `EntityView` offers `iter`, `get`, `latest`, `earliest` and `len`, yielding `LiveValue { value, first, last, source }`. `Context` offers `get(e)` and `owner(e)`.

   Prune runs in two passes. Pass 1 observes every line with its position (a `LiveSet` per entity, a `RefIndex`, conflation and unknown-tag bookkeeping), then the rule decides. Pass 2 re-scans the stream and emits the kept lines.

3. **The component cascade (ADR-002 Decision 6).** The rule decides only for roots.
   - An entity with no live values is dropped as `Empty`, and the rule is not asked.
   - `Owner::One(p)` inherits the verdict of `p`. The rule is not asked.
   - `Owner::Conflicted`, and an `Orphan` for which `expects_owner` is true, get a `Disposition`. The default is `Keep`; `Drop` and `AskRule` are opt-in.
   - Every other orphan is a root. The rule is asked in **plan order**: by the position of each entity's first line that would be kept if the rule kept it (an entity with no live value is placed by its first line). This is not first appearance, since an entity's first line may be dropped (a no-op retract). A prune preserves plan order, so pruning the output asks the rule about the same entities in the same order.
   - The cascade is a **fixpoint**, not a memoised DFS: it is transitive and monotone (more kept owners or held entities never drop anything). A conflicted child kept by its disposition (or by the rule under `AskRule`) follows its owners: kept while one is kept, dropped as `Owner` once all are dropped. Component cycles are unreachable from any root, so they are kept, with everything they own, and reported in `cycles`.
   - Pins are opt-in per ref attribute, and apply to any ref attribute (component or plain). A pinned ref from a kept entity keeps its target, and through the cascade what the target owns, whatever the rule, owner or disposition said. Pinning repeats to a fixpoint, and a pin on a dropped entity pins nothing. Plain refs never cascade or pin by default.
   - **Cycle caveat.** The idempotence law (law 2) does not compare `cycles`: a cycle reached through an owner the first prune dropped is no longer reached in the output, so the second prune reports it.

   The policy is a builder, `RefPolicy { expects_owner, pins, orphans, conflicted }`, with defaults of Keep and no pins.

4. **Dangling refs are kept and reported, never removed.** A live ref whose target is dropped stays in the stream and appears in the report as `DanglingRef { from, to, component }`. **This deliberately departs from Datomic excision, which removes inbound references.** Reason: kept entities must fold exactly as before, and removing a ref fact from a kept entity would change its view. The maintainer chose this explicitly on 2026-12-06. The caller decides what to do with a dangling ref, for example retract it later.

5. **Output is a raw byte copy.** Pass 2 re-scans the stream sequentially against the sorted list of kept positions and copies those lines byte for byte. Nothing is re-encoded, so formatting, key order and unknown fields survive. Writing goes to a temp file `<stream>.prune.tmp.<pid>.<seq>` with the stream's permissions copied, then `sync_all`, rename over the stream, and an fsync of the directory (mandatory on Unix). It uses the shared `io::atomic` helper, extracted from `EntityIndex::save` for this. If nothing would be dropped, nothing is rewritten (`Outcome::Unchanged`).

6. **The writer lock is held for the whole prune.** A rename replaces the inode, and the `fs2` lock belongs to the inode. Prune follows the rewriter protocol documented on `FactStreamWriter`: take the lock, check `same_file` (handle against path), and hold the lock until after the rename. Pass 1, pass 2, the fsyncs and the rename all happen under it. Writers that open the stream before the rename detect that it was replaced and reopen (fixed in a5a27c3, with `WriteError::Replaced` when retries run out and `FactStreamReader::is_replaced()`). Writers may see `LockTimeout` while a prune runs, and this is documented. The lock is taken with one deadline across reopens, and the timeout is configurable. (Amended 2026-12-07 after review.) The path is canonicalized first, so a symlinked stream keeps its link and the file it points to is what is locked, checked and replaced. The lock is taken on a read-only handle. The new file is locked from before the rename until the directory fsync is done, so a writer that opens the new stream in between waits until the rename is durable. A missing stream fails with `PruneError::Io` (`NotFound`). `FactStore::prune(rule)` and `prune_with_refs(policy, rule)` use the store's path and lock timeout, and the rule must not call back into the store: the append mutex is not reentrant, so that deadlocks.

7. **Positions.** A mapping from old to new positions is unsound: a position held by a reader may point at a dropped line, and the mapping cannot say what the holder has already folded. Prune therefore returns `first_change`, the offset of the first dropped line. Positions at or before it remain valid. Any consumer holding a later position re-syncs from the start. The entity index is handled by ADR-003's staleness check and rebuilds. Anchored `StreamCheckpoint`s come later. The epoch, meaning when and whether consumers re-sync, is the caller's concern. (Amended 2026-12-07.) `first_change` is the end of the identical prefix of old and new stream, the start of the first dropped or blank line, or the end of the stream if nothing moved. A stale position past it cannot be detected: it may land on a line boundary of the new stream, and a reader opened there resumes silently somewhere else. The caller must compare its stored positions with `first_change`. Anchored checkpoints, which can tell, are a follow-up.

8. **Audit: prune writes nothing of its own.** It returns a `PruneReport` and the caller may append its own audit fact. Datomic records every excision permanently, but the library cannot write such a fact without knowing the caller's `E`, `V` and `S` types. The maintainer chose this on 2026-12-06. The report is `#[non_exhaustive]` and carries the line counts, kept entities, `dropped: Vec<(E, DropReason<E>)>` (`Empty`, `Rule`, `Owner(E)`, `Orphan`, `Conflicted`), `dangling`, `conflated`, `cycles` and `unknown_tags`. An `approve(FnOnce(&PruneReport) -> bool)` hook and a `dry_run` let the caller look before anything is written (`PruneError::NotApproved`).

9. **Schema hazards.** Prune compares values by `V`'s `Eq`, so it is only as good as the reader's schema.
   - **Conflation guard.** Decode each line as `Fact<E, JsonValue, S>` and derive `Attr<V>`. If a redundant assert or a cancelling retract has JSON `v` different from the group's representative, even though `V` calls them equal, the entity is *conflated* (for example a schema that dropped a field). All its lines are kept verbatim and the entity is reported.
   - **`unknown_tags`.** Tags the reader decoded as `Attr::Unknown` are listed in the report. This tells the caller that a reader with a newer schema might have grouped them differently.
   - **`approve`.** The caller can inspect `conflated`, `unknown_tags`, `dangling` and `cycles` before the rewrite.
   - **Prune with the newest schema.** Documented: an older reader sees newer values as unknown and groups them only by JSON equality, which can differ from the newer `Eq`.

   **Conflation rules** (Amended 2026-12-07; the guard is `Pruner::observe_raw`, which `PruneFile` always uses):
   - A conflated entity is not reduced. If kept, all its lines are kept verbatim. It is still decided by the rule, its owner or its disposition, and dropped whole if so: dropping a whole entity loses nothing a finer schema would have kept and this one would not.
   - It is never dropped as `Empty`, since it may only look empty under this schema. The rule cannot judge an empty view, so it is not asked: such an entity is kept.
   - A line that does not decode as a fact but whose entity does (`peek_entity`) travels with that entity, kept or dropped with it, under `Unreadable::Keep`. The entity is conflated.
   - A kept conflated entity holds the target of every ref value it ever asserted, as a pin would (and so what those own), because a newer reader may still see the ref live.
   - JSON that differs but that any reader treats as equal (`1` and `1.0`) is a false alarm that only costs a few lines. The guard cannot help a reader whose identity is coarser than the pruner's.

## Amendments
Settled during implementation, 2026-12-07; the decisions above carry the detail.
- **Roots are asked in plan order**, not first-appearance order (Decision 3).
- **The cascade is a monotone fixpoint**, including conflicted children under `Keep` or `AskRule`, which are dropped once all their owners are (Decision 3).
- **Pins apply to any ref attribute** (Decision 3).
- **Law caveats.** Law 2 (idempotence) does not compare `cycles`. Law 6 (the rule is asked about kept entities in the same order on the output) holds strictly only without pins, `AskRule` on conflicted entities, or conflated input: a pinned entity whose owner was dropped is an orphan in the output, and a conflicted entity may have a single owner left. Otherwise it holds for the entities asked in both runs.
- **`first_change`, blank lines, `dry_run`** (Decisions 1 and 7), **lock and path handling** (Decision 6) and **conflation rules** (Decision 9) are as amended inline.
- **Review fixes:** symlink canonicalization, and the new file stays locked until the rename and directory fsync are done.
- **API as built:** `PruneFile::new(path)` builds its own `Pruner` (`with_refs(policy)` switches to refs), rather than taking one; `dry_run(rule)` returns the `PruneReport`, `run(rule)` a `FilePruneReport`; `FactStore::prune(rule)` takes no pruner.

## Why
Issue #20, raised from the downstream MDMA project: the ephemeral explore log grows forever, and consumers hand-roll rewrites. ADR-001 defines when a value is live, ADR-002 defines component ownership, and ADR-003 indexes the stream by position. Each of these constrains what a rewrite may do. The log is otherwise append-only, and an untested rewrite loses data silently.

Datomic never rewrites its log except by excision (https://docs.datomic.com/reference/excision.html). Verified 2026-12-06 against that page:
- Excision removes datoms from the log: "those same datoms will be removed from the transaction log". It targets an entity or attributes, with an optional `:db.excise/before` or `beforeT`. There is no per-value excision.
- "When excising an entire entity, all component entities are also excised, as are all inbound references to the excised entity."
- The request is transactional, and "Every excision creates a permanent record". Excise attributes cannot themselves be excised.
- Documented uses: "Removing data for privacy reasons" and "Removing data older than some domain-defined retention period". Also: "Excision should never be used to correct erroneous data". It is irrevocable, it burdens indexing, and requests should stay under a few thousand datoms.
- `:db/noHistory` exists "to conserve storage, not to make semantic guarantees about removing information".

The retention use is the one #20 needs. Stainless follows Datomic where it can: the cascade through components, a cut-off as the criterion, and a deliberate, irrevocable operation. It departs where its constraints differ: it drops by liveness rather than by attribute, it keeps dangling refs (Decision 4), and it records no audit fact itself (Decision 8).

## Alternatives considered
- **Keep only L, the last assert per live value** — rejected. Dropping F changes `first.at` and the EarliestWins view. Keeping F and L costs at most two lines per live value.
- **Re-encode kept facts** — rejected. A byte copy cannot change a line, which makes the equivalence proof simple and keeps unknown fields. It also avoids the `Attr` re-encoding differences ADR-001 warns about (`"v":null`, key order).
- **A `FactAggregator`-based rule** — rejected. Aggregators fold `(entity, fact)` one at a time, with no view of a whole entity, no owner and no cut-off. A pure predicate over the folded view is testable without I/O.
- **Removing dangling refs, as Datomic does** — rejected. It would change the fold of kept entities, which breaks the equivalence contract. The refs are reported, and the caller can retract them.
- **Position mapping** — rejected as unsound (Decision 7). `first_change` plus re-sync is correct. Anchored checkpoints are a follow-up.
- **An optimistic snapshot in v1** — deferred. Prune would read without the lock, then re-check and retry or abort if the stream grew. It shortens the writer stall but needs a catch-up pass, and holding the lock is correct today. Pruning an ephemeral log is rare.
- **The lock without inode detection** — rejected. The lock is per inode and a rename replaces it, so writers that opened the old file would append to an unlinked inode, with silent loss. This hazard exists for any rewrite, so the detection fix landed first, as its own change (a5a27c3).
- **Prune writing its own audit fact** — rejected. It would need the caller's types. The report is returned instead (Decision 8).

## Consequences
**Positive**
- A bounded log: the stream shrinks to the live view plus at most two lines per live value, and an ephemeral log can be pruned by a cut-off.
- Equivalence for kept entities is a stated, property-tested contract.
- No format change. The byte copy keeps formatting and unknown fields.
- Crash-safe: a crash leaves the old stream or the new one, plus at worst a stray temp file.
- The rule is a pure function, so it is testable without files, and `dry_run` and `approve` let a caller look first.
- Cascade, conflicts, cycles and dangling refs are reported rather than silently resolved.

**Negative**
- History is lost, and irrevocably: retracts, superseded asserts and the lines of dropped entities.
- History-dependent aggregates see fewer lines unless the rule asks for `Retention::AllLines`.
- Writers are blocked for the duration of the prune, and may fail with `LockTimeout`.
- Every position beyond `first_change` is invalid, and the library cannot detect a stale one. Consumers must re-sync from the start, the entity index rebuilds, and the caller owns the epoch.
- The rule must not call back into a `FactStore` it is pruning (deadlock).
- Dangling refs remain in the stream until the caller deals with them.
- The audit record is the caller's job. A caller that forgets leaves no trace.
- The result depends on the reader's schema (Decision 9). The conflation guard covers the known case and not every case.
- On Windows, same-file detection is not yet available (Follow-ups).

## Follow-ups
- Anchored `StreamCheckpoint`: a position plus an anchor, so a consumer can tell whether its position survived a prune (a stale position past `first_change` is undetectable today).
- Optimistic snapshot prune, to shorten the writer stall.
- Hashed sets for pass 1, if memory becomes a problem on large streams.
- Windows `same_file` (Unix compares `(dev, ino)`). Until then, document exclusive access or use the `same-file` crate.
- `retract_entity` (ADR-002): the prune cascade is its read-side twin.

## References
- Datomic excision, https://docs.datomic.com/reference/excision.html. "When excising an entire entity, all component entities are also excised, as are all inbound references to the excised entity." "Every excision creates a permanent record." Uses include "Removing data older than some domain-defined retention period".
- ADR-001, `docs/adr/001-retraction-identity-and-occurrence-modelling.md`
- ADR-002, `docs/adr/002-sub-entities-component-refs.md`
- ADR-003, `docs/adr/003-entity-index-sidecar.md`
- Issue #20 (prune); related #13, #14, #17, #21.
