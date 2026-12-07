# ADR-003: Entity index is a derived, rebuildable sidecar (EAVT)
## Status
Accepted, 2026-12-06
## Decision
1. **The index maps entity to the positions of its lines.** `EntityIndex<E>` is Datomic's EAVT in the only form a single append-only stream needs: entity -> ascending `StreamPosition`s. `positions(&e)` is a lookup, `read(stream, &e)` seeks to those positions (`io::read_facts_at`) and decodes only those lines. `entities()` lists entities in first-appearance order.

2. **The sidecar is `<stream file name>.entities`, one JSON object, v1.** It is rewritten whole on save. Unknown fields are ignored.
   ```json
   {"format":"stainless-facts/entity-index","version":1,"entity_type":"<type_name::<E>()>",
    "end":N,"anchor":{"len":min(end,4096),"fnv1a64":H},"indexed":N,"skipped":[..],
    "entries":[[E,[pos,..]],..]}
   ```
   `end` is the position just past the last complete line indexed. `indexed` counts indexed lines. `skipped` lists lines whose entity did not decode as `E` or that are not well-formed five-element lines; blank lines are neither. Entries are in first-appearance order with ascending positions.

3. **The index is derived and always rebuildable.** The stream is the only source of truth, so deleting the sidecar is safe. Anything unusable (missing, torn, wrong format, wrong version, different `entity_type`, duplicate entity, contradictory fields) is not loaded, and `open_or_build` builds from the stream instead and reports why (`Opened::Built { reason, .. }`, with `reason: Unusable`).

4. **Staleness is checked cheaply and handled by rebuilding.** Before using the stream the index checks that it still covers a prefix of it:
   - **Truncated**: the stream is shorter than `end`.
   - **Replaced**: FNV-1a 64 over the window `[end - 4096, end)` differs from the stored hash. FNV-1a is hand-written (a dozen lines), so there is no crypto or hashing dependency. The window is fixed rather than "the last line" because a line can be arbitrarily long.
   - **Entity type changed**: after a load, the `skipped` lines are re-peeked once; if any now decodes as `E`, the index is wrong.

   `update` rebuilds on any of these and returns `Update::Rebuilt { reason, .. }`; `read` returns `IndexError::Stale(reason)` instead, since it does not mutate. If the stream changes between the check and the scan so that `end` is no longer a line start, `update` rebuilds once (`Truncated` or `Replaced`).
   - **Moved**: `read` and `read_subtree` check that each indexed position is still a line start and that the line there still belongs to the entity it is listed under (decoded, or peeked if it does not decode). Either failure fails the whole read with `Stale(Moved { at })`, never a per-item `InvalidPosition`; `read_facts_at`, which takes arbitrary caller positions, keeps reporting those per item. This narrows the known limit below: a line rewritten in place for another entity is reported, not returned as this entity's.

5. **`update` is in memory; `save` is atomic.** `update` scans only from `end` to the length snapshot taken when it opened the stream, so a line still being appended is left for the next update. `save` writes `<sidecar>.tmp.<pid>.<seq>` (a per-process sequence number, so concurrent saves never share a temp file), `sync_all`s, then renames over the sidecar. There are no locks and no directory fsync: a crash leaves the old sidecar or the new one, plus at worst a stray temp file, and the last rename wins. `open_or_build` saves only if something changed, and saves nothing for a missing stream (a missing stream is an empty stream). A save error does not fail `open_or_build`: the current index is returned with `Saved::Failed`, and the old sidecar is kept.

6. **Consistency is checked on load, not trusted.** `load` rejects a sidecar with the wrong `format` (`NotAnIndex`), `version` (`UnsupportedVersion`) or `entity_type` (`EntityTypeMismatch`), or with duplicate entities (`DuplicateEntity`). It also rejects one whose fields disagree with each other (`Inconsistent`):
   - a positions list that is empty or not strictly ascending;
   - a position at or past `end`;
   - a position listed under two entities;
   - an `indexed` count that doesn't match the number of positions;
   - `skipped` not strictly ascending, at or past `end`, or overlapping an indexed position;
   - an anchor length other than `min(end, 4096)`. `load` does not look at the stream; the following `update` does.

7. **`read` checks staleness on the handle it reads from.** The stream is opened once, the anchor is checked on that handle, and the positions are read from the same handle, so a replace between check and read cannot be missed.

8. **The index is V-blind.** A line is classified by decoding only its entity (`peek_entity`), so lines whose value type this reader does not know are still indexed. Reading can use `OpenFact` to tolerate unknown attributes. A reader's `V` changing never invalidates the index; only `E` can.

9. **`read_subtree` composes the index with `RefIndex` (ADR-002).** It reads the root and, transitively, the targets of live component edges, breadth-first with a visited set, from one open handle with one anchor check. The facts come back in log order together with a `RefIndex`, so the caller projects them like a full fold. This is pull `*` over components.

10. **No async twins and no auto-maintenance.** The index does blocking I/O; async callers use `spawn_blocking`. `FactStore::append` does not touch the index. The owner of the index decides when to `update` and `save`.

## Why
Issue #17, raised from the downstream MDMA project: show one track without scanning about 7 MB of stream. ADR-002 also needs read-by-parent without a startup scan: `positions(parent)`, a fold of its live `Part` edges, then `positions(child)` for each.

Datomic answers "facts about E" from EAVT, a derived index over the log. The stream here is already ordered by time, so the same idea is a map from entity to line positions, and since the index is derived it can be thrown away and rebuilt at any time.

The stream's reader contract fits it. Readers take no locks and see only complete lines, so the index only ever records positions of complete lines, and a positioned read either lands on a line boundary or fails with `InvalidPosition`.

## Alternatives considered
- **JSONL append for the sidecar** — rejected. Appending to the sidecar needs a lock or an atomicity story of its own, and a torn tail would need repair. A whole-file atomic rewrite is simpler and the sidecar is small.
- **Checksum of the whole indexed prefix** — rejected. It makes every check O(bytes), which is the cost the index exists to avoid. The 4 KiB tail window is O(1).
- **Inode / mtime check** — rejected. Not portable, not stable across copies and backups, and a rewrite that reuses the inode defeats it.
- **Cryptographic hash (SHA-256, BLAKE3)** — rejected. This is change detection, not security, and a new dependency is not worth it. FNV-1a 64 is enough.
- **Anchor on the last line** — rejected. A line has no upper bound, so the check would not be O(1). A fixed window is bounded, and works when a line is torn or long.
- **A `FactStreamReader::read_at` method** — rejected. A reader holds a cursor and a buffer; a positioned multi-read is a free function over a path (`read_facts_at`), which `EntityIndex::read` can call on its own handle.
- **Auto-maintenance on append** — rejected. It would couple `FactStore` to the index, make every append pay for it, and fail for writers that do not use `FactStore`. A reader process keeps its own index.

## Consequences
**Positive**
- A cold read of one entity costs a sidecar load plus the entity's lines, instead of a scan of the stream.
- The sidecar is disposable. Corruption, version bumps and entity type changes degrade to a rebuild, never to a wrong answer (within the limit below).
- Unknown value types do not break indexing, and the stream format does not change.
- Works with concurrent writers: appends only extend the stream, and `update` stops at its length snapshot.

**Negative**
- **Known limit:** a change that keeps the stream at least as long and leaves the 4 KiB window before `end` byte-identical is not detected by `update`; reads detect it only when a line read now belongs to another entity. The streams are append-only, so this means out-of-band editing of old lines; the limit is pinned by a test. Delete the sidecar after such an edit.
- A scan is O(bytes), not O(lines): the parts of a line after the entity are skipped without being decoded but are still tokenized.
- The sidecar is about 11% of the stream in size.
- A rebuild is a full scan, so a replaced stream costs one.
- Positions are only valid against the stream they were built from; the staleness check is what guards that.

## Follow-ups
- #16: `with_positions()` on the reader, using `LineCursor::next_line_with_start`.
- #22: the reverse (VAET) index, in its own sidecar (ADR-002, amendment 2026-12-06). Specified by ADR-006, which also adds AVET (#23) and AEVT (#24) and extracts this ADR's machinery into a shared layer.

## References
- Datomic index model, https://docs.datomic.com/indexes/index-model.html. EAVT is the entity-first index.
- ADR-001, `docs/adr/001-retraction-identity-and-occurrence-modelling.md`
- ADR-002, `docs/adr/002-sub-entities-component-refs.md`
- Issue #17 (entity index); related #16, #22.
