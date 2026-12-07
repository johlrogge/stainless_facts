# ADR-006: The standard indexes are a family of derived sidecars
## Status
Accepted, 2026-12-07. Proposed 2026-12-07. Decisions 5, 6, 8 and 10 were made by the maintainer and are binding. VAET (#22) shipped with this ADR; AVET (#23) and AEVT (#24) follow it. Amended where implementation and review settled details (see Amendments).
## Decision
1. **Datomic's indexes, mapped onto one append-only stream.** Each is derived from the stream, which stays the only source of truth.

   | Datomic | Here | Sidecar | Holds |
   |---|---|---|---|
   | Log | the stream itself | — | — |
   | EAVT | `EntityIndex<E>` (ADR-003) | `<stream>.entities` | entity → positions of its lines |
   | VAET | `ReverseIndex<E, V>` (#22) | `<stream>.vaet` | ref target → referrers, refs only |
   | AVET | `ValueIndex<E>` (#23) | `<stream>.avet` | attribute → value → entities, opt-in tags only |
   | AEVT | `AttributeIndex<E>` (#24) | `<stream>.aevt` | attribute → entities |

   All of them sit behind the existing `index` feature and add no dependencies. You opt in at runtime, by constructing the index you want.

2. **One sidecar per index.** Each index is built, checked, rebuilt and saved independently. This supersedes #22's original proposal of a section in the `.entities` file, as ADR-002's amendment already said. An index nobody uses costs nothing.

3. **Shared machinery, extracted from ADR-003.** A crate-private generic layer (`src/index/sidecar.rs`) owns everything ADR-003 specified for the entity index:
   - the anchor window and FNV-1a check (Truncated, Replaced);
   - incremental `update` from `end` up to a length snapshot;
   - rebuild on staleness;
   - load-time consistency checks;
   - atomic whole-file save;
   - `open_or_build`;
   - Moved verification on positioned reads.

   An index kind supplies:
   - its format name, version and file suffix;
   - its header (fingerprint) fields;
   - a pure `classify(line)` → `Indexed(line) | Irrelevant | Skipped`;
   - `apply(entries, position, line)` in log order;
   - its own consistency checks;
   - a per-line verification for reads.

   Public types are newtypes over the generic layer. `EntityIndex`'s public API and its `.entities` bytes are unchanged; a golden-bytes test pins them.

4. **Indexes store positions, not facts.** As in ADR-003, entries point at line positions, and reads seek to them. VAET also stores the ref value, so that `retract_entity` can write exact retracts.

5. **Every entry keeps its own liveness (ADR-001).** Retraction identity is (entity, value), so the liveness of an (entity, value) pair depends only on the lines with that same entity and value. Each index entry therefore tracks `live` as the operation of its last line in log order, incrementally and exactly. An absent retract is a no-op, and a redundant assert is idempotent. Indexes answer for the current state from memory, and the stored positions give the history (maintainer decision: VAET keeps dead entries with a `live` flag).

6. **Value identity depends on the index (maintainer decision).**
   - **VAET** decodes `V` (it needs `ref_target` anyway) and uses `V`'s `Eq`, exactly like `RefIndex`.
   - **AVET and AEVT** stay V-blind. They compare a canonical JSON encoding of the attribute's `v`:
     - a small hand-written writer, with object keys sorted by bytes, `Number`'s display for numbers, and `-0.0` normalised to `0.0`;
     - not serde_json's own re-serialisation, because a downstream crate can enable `preserve_order` or `arbitrary_precision` through feature unification;
     - for unknown attributes this is exactly ADR-001's identity;
     - for known attributes it can be finer than `V`'s `Eq` (for example `1` and `1.0` in an `f64` field), so the indexed live set can be a superset of the true one. That divergence is ADR-004 Decision 9's conflation, and it is documented.

7. **Fingerprints in the header.** A mismatch makes the sidecar unusable, so `open_or_build` rebuilds. The new error is `IndexError::HeaderMismatch { field, found, expected }`, which is additive because `IndexError` is `#[non_exhaustive]`.

   | Index | Fingerprint fields |
   |---|---|
   | EAVT | `entity_type` |
   | VAET | `entity_type`, `value_type`, sorted `ref_tags`, `schema_version` |
   | AVET | `entity_type`, sorted opted-in tags, a `canon` probe (the canonical output of fixed numbers, so a binary with different number features is rejected) |
   | AEVT | `entity_type` |

8. **Schema version (maintainer decision).** `RefSchema` gets `const SCHEMA_VERSION: u32 = 0;`. It is defaulted, so the change is additive. A line whose tag is a ref tag but whose value `V` can't decode is `Skipped`. The first update after a load re-checks the skipped lines, and if one now decodes, the result is `Staleness::SchemaChanged { at }` and a rebuild. So a changed payload is caught even without a version bump.

9. **VAET (#22).**
   - **Classifying a line:**
     - `peek_entity_and_tag` decodes only the entity and the `t` tag;
     - a tag outside `REF_TAGS` is `Irrelevant`, and nothing more is decoded;
     - otherwise the value is decoded, and `ref_target()` gives the target and attribute.
   - **Entries:** `target → [(source, value, live, positions)]`, in first-appearance order. The attribute is recomputed from the value and checked on load.
   - **Ref kinds:** plain refs and component refs are both indexed, as in Datomic's VAET. `RefIndex` tracks components only.
   - **API sketch:**
     - `refs_to(&target)` gives the live referrers, and `ref_history(&target)` all of them, as `Referrer { source, attr, kind, value, live, positions }`;
     - `owner(&child)` agrees with `RefIndex::owner`;
     - `read_referrers(stream, &target)` reads those lines on one handle with one anchor check, and verifies Moved;
     - plus `build`, `load`, `save`, `open_or_build`, `update` and `sidecar_path`, as for `EntityIndex`.
   - Refs inside `Attr::Unknown` stay invisible until the reader upgrades, which `SchemaChanged` or a header mismatch then catches.

10. **`peek_entity_and_tag` is public (maintainer decision).** It lives in the codec next to `peek_entity` and returns `(E, String)`. It is pure, so core stays wasm-clean, and routers can dispatch lines by attribute without decoding values.

11. **Each index scans on its own, for now.** At MDMA's scale (about 7 MB) a scan per index costs tens of milliseconds. `classify` is pure and separate from `apply`, so a single-scan driver feeding several indexes stays possible later.

12. **Prune needs nothing special.** A rewrite changes the anchor window, which gives Replaced or Truncated and then a rebuild. Rolling an index back to `first_change` is a possible later optimisation.

## Amendments
Settled during implementation and review, 2026-12-07:
- **Layout.** The shared layer is `src/index/sidecar.rs`; the kinds are `src/index/entities.rs` and `src/index/reverse.rs`, with `src/index.rs` as the module root (the same layout as `folding`). The kind trait is implemented by the entries type itself, so the public newtypes gain no bounds.
- **Loading.** A sidecar is read in two passes: the header fields into a map (skipping `entries` and `skipped`), then the whole file directly into its typed form. Going through `serde_json::Value` lost integers wider than 64 bits, so such sidecars never loaded and were rebuilt on every open; that bug dated from ADR-003 (0.4.0) and is fixed here. A sidecar with a duplicate top-level key now fails to load (and is rebuilt).
- **Header errors.** A wrong `entity_type` stays `EntityTypeMismatch`, as for `EntityIndex`. The other fingerprint fields give `HeaderMismatch` when they differ and `NotAnIndex` when missing. `NotAnIndex` now reads "Not an index of this kind". The `Moved` and `SchemaChanged` messages are neutral between index kinds.
- **What VAET classifies as a ref line.** The tag is peeked first. If the attribute has no string `t` (serde's sequence form, `["Part", 10]`), the line is decoded in full, so VAET sees the same refs as `RefIndex`. The timestamp is decoded on ref lines, so a line `RefIndex`'s fold would reject is not indexed. Provenance (`S`) is not decoded: `owner` agrees with `RefIndex::owner` over a fold of every line whose entity, value, timestamp and operation decode. A tag missing from `REF_TAGS` hides those refs until fixed (`assert_ref_schema!` catches it); the fingerprint then rebuilds.
- **`SchemaChanged`** also fires when a skipped line becomes irrelevant (a ref tag whose new value is not a ref): one rebuild that only changes the skipped list, never a wrong answer. It also covers an entity type that widened.
- **`read_referrers`** returns every line of every referrer of the target, live or not, in log order. It checks that each line still decodes to its source and value, and that each referrer's last line has the operation its `live` flag came from; anything else is `Moved`. All positions are read in one pass on one handle with one anchor check.
- **`Referrer` stays `Copy`**: it is `#[non_exhaustive]`, and any future field must be `Copy` too.
- **`targets()`** lists referenced entities in first-appearance order, like `entities()`.
- **Golden bytes** pin both `.entities` and `.vaet`.

## Why
MDMA asks for lookups that a full scan answers too slowly:
- who refers to a track (setlists, recordings, folding's competing claims);
- which entity has a content hash or a purchase id;
- every entity with an attribute.

Datomic answers these with four covering indexes over its log. A single append-only stream needs the same orderings but not the covering B-trees. A position map per ordering, derived and rebuildable, is enough at this scale, and ADR-003 has already proven the machinery. ADR-001's per-(entity, value) liveness is what lets each entry maintain the current state on its own, which Datomic gets from its tree of current datoms.

## Alternatives considered
- **One sidecar holding every index** — rejected. Every index would pay for the others, and a change to one would invalidate all of them.
- **Covering indexes (store the facts)** — rejected. They duplicate the stream, and a position map plus a seek is cheap at this scale. VAET stores the ref value only because `retract_entity` needs it.
- **Re-serialising `serde_json::Value` as the canonical key** — rejected. Feature unification can change its output.
- **Decoding `V` in every index** — rejected (maintainer decision). AVET and AEVT would lose V-blindness and could not index unknown attributes.
- **Indexing every attribute's values (AVET for all)** — rejected. The sidecar would bloat; Datomic on-prem also asks for `:db/index`.
- **Live-only VAET** — rejected (maintainer decision). It would have no history and no path to rollback.
- **A sorted on-disk format** — deferred to a later ADR. In-memory maps with whole-file rewrites are fine at MDMA's scale.

## Consequences
**Positive**
- All of Datomic's orderings are available, each opt-in and independently rebuildable.
- Indexes answer for the current state from memory, and the stored positions give history.
- Prune, folding and the entity index compose unchanged.

**Negative**
- Every index is held in memory and rewritten whole on save. That doesn't suit very large stores.
- AVET and AEVT liveness can over-approximate when serde conflates values.
- VAET needs `V` decoded for ref lines, and refs in unknown attributes are invisible until an upgrade.
- An in-place edit outside the 4 KiB anchor window is still undetected (inherited from ADR-003).

## Follow-ups
- A single-scan driver for several indexes.
- A cold `read_folded` over VAET and EAVT (ADR-005), with its own laws.
- `read_subtree` using VAET's `owner` to remove its blind spot.
- `Attr<V>` decodes through `serde_json::Value`, so wide integers in values are lost outside the indexes too (a separate fix).
- Rolling an index back to `first_change` after a prune.
- A typed range order for AVET.
- `retract_entity` (ADR-002).

## References
- ADR-001, ADR-002 (VAET amendment), ADR-003 (the machinery), ADR-004 (conflation, prune), ADR-005 (folding).
- Issues #22, #23, #24.
- Datomic index model, https://docs.datomic.com/indexes/index-model.html.
