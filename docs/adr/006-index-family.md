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
   | AEVT | `AttributeIndex<E>` (#24) | `<stream>.aevt` | attribute → entities, every attribute, with their live values (amended below) |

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
   - **AVET and AEVT** stay V-blind. They compare a canonical JSON encoding of the attribute's `v` (refined during #23; see Amendments):
     - a small hand-written writer, with object keys sorted by bytes, ~~`Number`'s display for numbers, and `-0.0` normalised to `0.0`~~ (amended below: exact digits for integers, the nearest `f64` for other numbers, every zero `0`);
     - not serde_json's own re-serialisation, because a downstream crate can enable `preserve_order` or `arbitrary_precision` through feature unification;
     - for unknown attributes this is exactly ADR-001's identity (up to the number normalisation, amended below);
     - for known attributes it can be finer than `V`'s `Eq` (for example two integers beyond `f64`'s precision in an `f64` field), ~~so the indexed live set can be a superset of the true one~~ and also coarser (amended below: `1.0` and `1` are one value, which a `serde_json::Value` payload tells apart), so the indexed live set can be a subset or a superset of the true one. That divergence is ADR-004 Decision 9's conflation, and it is documented.

7. **Fingerprints in the header.** A mismatch makes the sidecar unusable, so `open_or_build` rebuilds. The new error is `IndexError::HeaderMismatch { field, found, expected }`, which is additive because `IndexError` is `#[non_exhaustive]`.

   | Index | Fingerprint fields |
   |---|---|
   | EAVT | `entity_type` |
   | VAET | `entity_type`, `value_type`, sorted `ref_tags`, `schema_version` |
   | AVET | `entity_type`, sorted opted-in `tags`, `canon_version` and a `canon` probe (the canonical output of fixed samples, a safety net; amended below, as the encoding no longer depends on number features) |
   | AEVT | ~~`entity_type`~~ `entity_type`, `canon_version` and the `canon` probe (amended below, as it stores canonical values) |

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

Settled during the AVET implementation (#23), 2026-12-08:
- **Runtime configuration in the layer.** AVET's opted-in tags are chosen at runtime, not by a type, so the kind hooks that depend on them (`header`, `check_header`, `classify`, and building entries from their stored form) take `&self`: the entries carry the configuration, and `emptied()` carries it over to a rebuild. `Sidecar::build`, `load` and `open_or_build` take the empty entries to use. EAVT and VAET pass their `Default`; their behaviour and bytes are unchanged.
- **The canonical encoding (decision 6), refined.** It is computed from the raw text of the attribute by a hand-written parser (`src/index/canon.rs`), never through `serde_json::Value`. Numbers are not written with `Number`'s display: an integer token (no `.`, `e` or `E`) keeps its exact digits, also beyond 64 bits (`Number` would hold those as `f64`), and `-0` becomes `0`; any other number is the nearest `f64` written with Rust's `Display`, which never uses an exponent, and every zero is `0`. So `1.0`, `1e0` and `1` are one value, `-0.0` equals `0`, and a number beyond `f64`'s range has no canonical form, also an integer (serde_json does not read it either). Strings are decoded and re-encoded by serde_json. An object with the same key twice has no canonical form, so such a line is skipped rather than given an arbitrary identity. A missing `v` is the same value as `"v":null`, as for `UnknownAttribute`. Keys of the attribute besides `t` and `v` are ignored, as serde's adjacently tagged enums ignore them (an `OpenFact` reader reads such an attribute as known), with their values only checked to be JSON as serde's `IgnoredAny` reads it; `t` or `v` twice is an error. The encoding can thus also be coarser than `V`'s `Eq` (a `serde_json::Value` payload tells `1` from `1.0`), which is documented with the finer case.
- **The encoding is a persisted contract.** `canon::CANON_VERSION` (1) names it and is written as the `canon_version` header field; it is bumped on any change to the encoding. The `canon` probe is only a safety net for a change that forgot the bump.
- **AVET's fingerprint fields** are `tags` (sorted, deduplicated), `canon_version` and `canon`, the canonical form of fixed samples: floats, zeros, an exponent, an integer beyond 64 bits, a string with escapes and non-ASCII, and an object with unsorted keys.
- **What AVET classifies.** As for VAET: the tag is peeked first, and an opted-in line's entity, attribute (raw), timestamp and operation are decoded and the provenance is not. If the tag peek fails, a pair `[tag, v]` is classified by its tag exactly like an object (so an opted-in pair that fails to decode is skipped, unlike VAET, where it is irrelevant), an object with `t` twice is skipped whatever its tags (they cannot be told, so they may be opted in), and anything else without a string `t` is irrelevant. The skipped re-check gives the neutral `SchemaChanged`, not `EntityTypeChanged`: besides a wider entity type, a build that reads more of a line (a relaxed encoding, a newer chrono or `Operation`) can make a skipped line classify.
- **Where AVET and an `OpenFact` reader differ** on the lines they accept: the reader's unknown path requires an object with no keys besides `t` and `v`, while AVET takes extra keys and the sequence form for unknown tags too; and serde buffers a `v` written before `t` without 128-bit integers, so the reader reads such a `u128` payload as unknown with the nearest `f64`, where AVET keeps the digits. A property test compares `holders` with a `LiveSet` fold of an `OpenFact` reader on the lines the reader accepts.
- **AVET entries** are `tag → value → [holder]`, each in first-appearance order, as for VAET. A Retract with no Assert before it is recorded as a dead holder, as VAET does. The value is stored as the canonical JSON itself, and loading checks that it is canonical.
- **AVET lookups** take the payload (`holders(tag, &value)`, `history`) or a whole attribute (`holders_of(&attr)`, `history_of`). A tag that is not opted in is `IndexError::NotIndexed`, so "not indexed" is never confused with "no holders", and a value without a canonical JSON form is `IndexError::InvalidValue { reason }`, with a public `#[non_exhaustive]` `InvalidValueReason`. serde_json writes a non-finite float as `null`, so looking one up looks up `null`. A positioned read like `read_referrers` is left out: read the holders' lines through the entity index.

Settled during the AEVT implementation (#24), 2026-12-08:
- **AEVT stores the full canonical value of each live value (maintainer decision).** Liveness is per (entity, value) (decision 5), so knowing whether an entity has an attribute now needs the live values, not a flag: entries are `tag → entity → { live values, positions }`. An Assert of a value already live and a Retract of a value that is not live change only the positions. A value that is no longer live is dropped from `live`; its lines stay as positions, so history survives. An entity has the attribute iff `live` is non-empty; an entity whose every line for the tag is a Retract is still listed, with no live value, as VAET and AVET list dead entries. Live values are kept in the log order of the Assert that made each live (the first Assert after its last Retract), so a value retracted and asserted again moves to the end. This is line order, not timestamp order: `LiveSet::iter` sorts by the stamp (timestamp, then sequence) of the first Assert, so a backdated Assert comes earlier there; a unit test pins the difference, and the reader property test (one fixed timestamp) compares the ordered lists.
- **Fingerprint.** Because it stores canonical values, AEVT's header is `entity_type`, `canon_version` and the `canon` probe, the same fields and check as AVET (shared in `src/index/blind.rs`, with the line decoding; the `.avet` bytes are unchanged). No tag set: every attribute is indexed.
- **What AEVT classifies.** Every line is decoded as AVET decodes an opted-in line (entity, attribute as raw text, timestamp and operation, not the provenance; object form with extra keys ignored, or the sequence form). There is no irrelevant line: a line that does not decode, including an attribute with no string `t` (which AVET calls irrelevant, as it cannot be opted in), is skipped, and the skipped re-check gives `SchemaChanged`. Where AEVT and an `OpenFact` reader differ is as for AVET; a property test compares the live values of every (tag, entity), unknown attributes included, with a `LiveSet` fold of an `OpenFact` reader on the lines the reader accepts.
- **Load checks.** Besides the generic ones: each tag listed once and with an entity, no entity twice under a tag (`DuplicateEntity`), live values canonical and listed once per entity, at least as many positions as live values (each needs an Assert), positions non-empty, strictly ascending, before `end` and never under two entries (a line has one tag and one entity).
- **API.** `tags()` (first-appearance order), `entities_with(tag)` (live holders) and `history(tag)` as `Holding { entity, live, positions }` (`#[non_exhaustive]`, `Copy`, consistent with `Holder` and `Referrer`; `live` means "has the attribute now"), `live_values(tag, &entity)` (canonical JSON, `&str`), `has(tag, &entity)`, and `attributes_of(&entity)`. A tag that never appeared is empty rather than `NotIndexed`, since every tag is indexed. `attributes_of` is kept because it is cheap (one hash lookup per distinct tag, no extra storage) and answers from memory what EAVT can only answer by reading and decoding every line of the entity. Lookups take `&Q` where `E: Borrow<Q>`.
- **Cost.** Applying a line scans the entity's live values of that tag linearly; an entity with very many live values of one attribute pays for that (see Follow-ups).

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
- AVET and AEVT liveness can over- or under-approximate when serde and the canonical encoding disagree on what is one value.
- AVET and AEVT identify an attribute by its literal tag, so a variant read under several names (serde `alias`, or a `rename` keeping the old name as an alias) is one attribute to a reader but several tags to the index: an Assert under `"ISRC"` and a Retract under `"Isrc"` leave it live under `"ISRC"` in the index, retracted in a fold.
- VAET needs `V` decoded for ref lines, and refs in unknown attributes are invisible until an upgrade.
- An in-place edit outside the 4 KiB anchor window is still undetected (inherited from ADR-003).

## Follow-ups
- A single-scan driver for several indexes.
- A cold `read_folded` over VAET and EAVT (ADR-005), with its own laws.
- `read_subtree` using VAET's `owner` to remove its blind spot.
- ~~`Attr<V>` decodes through `serde_json::Value`, so wide integers in values are lost outside the indexes too (a separate fix).~~ Fixed in 0.5.1.
- Rolling an index back to `first_change` after a prune.
- A typed range order for AVET.
- AVET memory: a value with a single holder (unique-valued attributes such as content hashes) still pays for a per-value holder map; a leaner per-value layout could help large stores.
- `retract_entity` (ADR-002).
- AEVT: a per-entity set for the live values if an attribute with very many live values on one entity shows up (applying a line is linear in them now). Live values are held as plain strings and written as raw JSON on save.
- AEVT and AVET memory: each tag's (AVET: each value's) slot map holds its own clone of the entity, so an entity with many attributes is cloned once per tag; an interned entity id could share them.
- AVET and AEVT parse each line several times (tag peek, the five-element decode with the attribute as raw text, then the canonical parse of the attribute); a single pass could save time on large scans.

## References
- ADR-001, ADR-002 (VAET amendment), ADR-003 (the machinery), ADR-004 (conflation, prune), ADR-005 (folding).
- Issues #22, #23, #24.
- Datomic index model, https://docs.datomic.com/indexes/index-model.html.
