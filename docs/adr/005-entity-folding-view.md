# ADR-005: Entity folding is a read-time view over absorb ref facts
## Status
Proposed, 2026-12-07. Decisions F1 to F5 and the ADR-001 bindings (Decision 2) were made by the maintainer and are binding. The API in Decision 7 is a sketch.
## Decision
1. **An absorb edge is an ordinary ref fact, and folding is a view.** `T absorbs X` is written as a plain ref fact on T (`RefKind::Ref` in the user's `RefSchema`). The reader says which ref attributes absorb, through `FoldPolicy::absorbs(|attr| ..)`, just as `RefPolicy::pins` says which refs pin (ADR-004 Decision 3). `RefKind` is unchanged, and absorb is not a `Component` (F3). The folded view is a pure function of the log prefix, like ADR-001's cardinality-as-view. Folding never restamps or rewrites anything, writes no tombstone on X, and never rewrites refs to X. A reader resolves them with `head(&X)`, like a MusicBrainz redirect. Un-folding means retracting the edge.

2. **Retraction stays per entity (ADR-001, binding from the #14 discussion).** A Retract cancels the equal live value only on the entity it is written to. Lineage is not searched. "As if asserted on one entity" holds for asserts only. To remove a value from a folded view, write one Retract per origin. Views list the origins of each value, and `retract_folded(live, at, by)` produces those Retracts. Ordinals are local to the fold and never written.

3. **Two independent axes per attribute.** `Projection` (`Latest`, `Earliest`, `Union`; see #13) × `Lineage` (`Merge`, `KeepTarget`, `Drop`), set per attribute by `FoldPolicy::rule`. Unknown attributes are keyed by tag and get the default rule. The reference model works in two steps: compute live values per origin under ADR-001, then merge.

4. **Lineage (F1).**
   - `Merge`: every origin in the class contributes.
   - `KeepTarget`: the head's own live entries for the attribute, if it has any. Otherwise fall back to the lineage, as under `Merge`.
   - `Drop`: absorbed origins never contribute. Only the head's own entries count.

   Within an attribute, entries are grouped by value with `==`. `first` is the minimum over origins, `last` the maximum, and `source` the source of the maximum. Each value's origins are listed.

5. **Competing claims (F2).** If two entities claim the same X, the edge with the earliest first stamp wins (timestamp, then log order), evaluated over **live** edges only. The losing edge stays inert and is reported by `claims()`. Retracting the winner hands X to the next claim. Self edges, repeated edges and cycles are inert too. Edges are directed and there is no symmetric closure, which avoids the owl:sameAs snowball. This is not configurable in v1.

6. **Prune (F4, F5).** A prune that pins the absorb attribute (`RefPolicy::pins`) leaves the folded view unchanged, because ADR-004 keeps live values, F/L stamps, sources and relative order. Without the pin, a prune can drop a target and break a fold, and that is documented. v1 has no "follows" cascade. As with ADR-004, history-dependent aggregates see the F/L reduction after a fold or un-fold. For an entity that is not folded, `FoldingAggregates` passes facts straight through and gives exactly the same result as `aggregate_facts_into_with`.

7. **Placement and API.** The code lives in a core module, `src/folding.rs` (`stainless_facts::folding`), with no I/O, so it builds for wasm.
   - `Folding` keeps a per-entity ledger (a `LiveSet` over the whole `Attr<V>`) and a fold-local clock. From those it derives heads, members and claims, and it computes views on read. It offers `status`, `head`, `members`, `view`, `claims`, `observe` and `take_touched`.
   - `FoldingAggregates` keeps a `HashMap<head, A>` over a `Folding`. A head that has members is rebuilt lazily by replaying the members' live F/L lines in `(at, ord)` order.
   - The ledger is extracted from prune's private per-entity core and shared between prune and fold. A `pub(crate) LiveSet::assert_stamped` lets the global ordinal serve as `Stamp::seq`, so stamps compare across entities. The public `LiveSet` API is unchanged.
   - Both types are their own checkpoint (Serialize/Deserialize), and a split point gives exactly the same state.
   - Index: `read_folded` over the entity index (ADR-003) waits for VAET (#22).
   - ADR-002: under `Merge`, a `Part` on X appears in T's view with origin X. `RefIndex::owner` stays raw, and the resolved owner is `folding.head(owner)`, which the caller composes.

## Why
Issue #14, from MDMA: a file re-hashed, or a duplicate identity discovered later, must read as one entity without losing who said what. The log is append-only and its positions are indexed (ADR-003), so a merge that rewrites the log would carry ADR-004's costs every time something folds. ADR-001 already treats cardinality as a view over immutable facts, and folding takes the same approach.

Prior art follows the same pattern. Datomic has no merge primitive: equivalence is a recursive rule over a ref attribute, evaluated at query time. owl:sameAs is a view that can be un-merged by retraction, and it warns about snowballing closures. MusicBrainz redirects merged IDs to a survivor. Entity resolution builds clusters over immutable records. Event sourcing records an `Absorbed` event on the survivor.

## Alternatives considered
- **Rewrite or restamp X's facts onto T** — rejected. It is irreversible, it loses origins, it invalidates positions (ADR-003, ADR-004 Decision 7), and an un-fold cannot be expressed.
- **A new `RefKind::Absorb`** — rejected (F3). A plain ref plus a reader-side policy keeps the schema stable and mirrors `RefPolicy::pins`.
- **Absorb as a `Component` (ADR-002)** — rejected. The ownership cascade and the retract semantics are wrong for identity.
- **A Retract that searches the lineage** — rejected (ADR-001 binding). It would make a retraction's meaning depend on fold state, which can change later.
- **Symmetric or transitive sameAs closure** — rejected. It snowballs. Directed edges with inert competing claims are predictable.
- **A configurable claim policy** — deferred (F2). First claim wins is enough for v1.
- **A prune "follows" cascade** — deferred (F4). Pinning covers v1.

## Consequences
**Positive**
- Fold and un-fold write only ordinary facts, are fully reversible, and leave the log and its positions untouched.
- Every folded value lists its origins, so retraction stays exact per entity.
- Lineage and projection are chosen per attribute, so file attributes can use `KeepTarget` and plays `Union` + `Merge`.
- Property-tested laws: agreement with the reference model, split-point equality, exact pass-through when nothing is folded, un-fold restoring the view, first-claim-wins, and prune invariance with pins.

**Negative**
- Removing a value from a folded view takes one Retract per origin (`retract_folded` helps).
- Readers must resolve refs through `head`. Raw refs to X still point at X.
- Folding keeps a ledger per entity in memory, the same cost as prune's pass 1.
- A prune that doesn't pin the absorb attribute can break folds.
- History-dependent aggregates see the F/L reduction after a fold or un-fold (F5).
- Out-of-order edges can force a component to be recomputed.

## Follow-ups
- `read_folded` over the entity index, after VAET (#22).
- A prune "follows" cascade for absorb edges.
- Lazy ledgers loaded from the index.
- Mark this ADR Accepted once the implementation lands, with amendments.

## References
- ADR-001, `docs/adr/001-retraction-identity-and-occurrence-modelling.md`
- ADR-002, `docs/adr/002-sub-entities-component-refs.md`
- ADR-003, `docs/adr/003-entity-index-sidecar.md`
- ADR-004, `docs/adr/004-prune-liveness-preserving-rewrite.md`
- Issue #14 (entity folding); related #13, #22.
