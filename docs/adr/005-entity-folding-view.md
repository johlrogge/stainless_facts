# ADR-005: Entity folding is a read-time view over absorb ref facts
## Status
Accepted, 2026-12-07. Proposed 2026-12-07. Decisions F1 to F5 and the ADR-001 bindings (Decision 2) were made by the maintainer and are binding. Decisions 1 to 7 are as proposed, amended where the implementation settled details (see Amendments).
## Decision
1. **An absorb edge is an ordinary ref fact, and folding is a view.** `T absorbs X` is written as a plain ref fact on T (`RefKind::Ref` in the user's `RefSchema`). The reader says which ref attributes absorb, through `FoldPolicy::absorbs(|attr| ..)`, just as `RefPolicy::pins` says which refs pin (ADR-004 Decision 3). `RefKind` is unchanged, and absorb is not a `Component` (F3). The folded view is a pure function of the log prefix, like ADR-001's cardinality-as-view. Folding never restamps or rewrites anything, writes no tombstone on X, and never rewrites refs to X. A reader resolves them with `head(&X)`, like a MusicBrainz redirect. Un-folding means retracting the edge. Refs inside `Attr::Unknown` are never edges. (Amended 2026-12-07.)

2. **Retraction stays per entity (ADR-001, binding from the #14 discussion).** A Retract cancels the equal live value only on the entity it is written to. Lineage is not searched. "As if asserted on one entity" holds for asserts only. To remove a value from a folded view, write one Retract per origin. Views list the origins of each value, and `retract_folded(live, at, by)` produces those Retracts. Ordinals are local to the fold and never written.

3. **Two independent axes per attribute.** `Projection` (`Latest`, `Earliest`, `Union`; see #13) × `Lineage` (`Merge`, `KeepTarget`, `Drop`), set per attribute by `FoldPolicy::rule` as an `AttrRule`. The reference model works in two steps: compute live values per origin under ADR-001, then merge. (Amended 2026-12-07.)
   - Attributes are keyed by a trait, `FoldKey<V>`, that the user implements, typically for a fieldless enum with a variant per attribute. `()` implements it for every `V`, so the default key puts every known attribute under one rule. The key is a trait and not a closure so that annotations like `FoldPolicy<A>` keep working.
   - An unknown attribute is keyed `AttrKey::Unknown(t)`. The user's `rule` receives that key too and can override it. It is not just "the default rule", which is what a rule falls back to if it has nothing to say.
   - `Projection`, `Lineage` and `AttrRule` are `#[non_exhaustive]`; build rules with `AttrRule::new`.
   - `Projection` only decides `FoldedAttr::current`. In aggregate mode the aggregate's own `LatestWins` or `Union` projects.

4. **Lineage (F1).**
   - `Merge`: every origin in the class contributes.
   - `KeepTarget`: the head's own live entries for the attribute, if it has any. Otherwise fall back to the lineage, as under `Merge`.
   - `Drop`: absorbed origins never contribute. Only the head's own entries count.

   Within an attribute, entries are grouped by value with `==`. `first` is the minimum over origins, `last` the maximum, and `source` the source of the maximum. Each value's origins are listed.

   (Amended 2026-12-07.) `retract_folded` under `KeepTarget`: while the head has entries for the attribute, they are the origins. Retracting the head's last entry makes the attribute fall back to the lineage, so the same value can reappear from a member. That is a consequence of F1, and is documented.

5. **Competing claims (F2).** If two entities claim the same X, the edge with the earliest first stamp wins (timestamp, then log order), evaluated over **live** edges only. The losing edge stays inert and is reported by `claims()`. Retracting the winner hands X to the next claim. Self edges, repeated edges and cycles are inert too. Edges are directed and there is no symmetric closure, which avoids the owl:sameAs snowball. This is not configurable in v1.

6. **Prune (F4, F5).** A prune that pins the absorb attribute (`RefPolicy::pins`) leaves the folded view unchanged, because ADR-004 keeps live values, F/L stamps, sources and relative order. Without the pin, a prune can drop a target and break a fold, and that is documented. v1 has no "follows" cascade. As with ADR-004, history-dependent aggregates see the F/L reduction after a fold or un-fold. For an entity that is not folded, `FoldingAggregates` passes facts straight through and gives exactly the same result as `aggregate_facts_into_with`. (Amended 2026-12-07.) The hazards that remain, which pins cannot prevent:
   - Dropping an absorbed entity without the pin removes its values from the view.
   - Dropping the winning head of a competing claim hands X to a kept loser on the next fold.
   - Dropping a head with members un-folds them.
   - Retired entities (no live value) are dropped by prune (`DropReason::Empty`) whatever the rule says, so their status goes from `Retired` to `Unknown`.

7. **Placement and API.** The code lives in a core module, `src/folding.rs` (`stainless_facts::folding`), with no I/O, so it builds for wasm. (Amended 2026-12-07: the module is `folding`, renamed from `fold` to avoid clashing with the crate's aggregation sense of "fold".)
   - `Folding` keeps a per-entity ledger (a `LiveSet` over the whole `Attr<V>`) and a fold-local clock. From those it derives heads, members and claims, and it computes views on read. It offers `status`, `head`, `members`, `view`, `claims`, `observe`, `observe_open` and `take_touched`.
   - `EntityStatus` is `Live`, `FoldedInto(&head)`, `Retired` or `Unknown`, and is `#[non_exhaustive]`. `view(e)` is `Some` exactly when the status is `Live`; a live unfolded entity is a class of one.
   - `FoldingAggregates` keeps a `HashMap<head, A>` over a `Folding`. A head that has members is rebuilt lazily by replaying the members' live F/L lines in `(at, ord)` order. Its type parameters are `FoldingAggregates<E, V, S, A, K = ()>`, and `init` is also called on every rebuild.
   - The ledger is extracted from prune's private per-entity core and shared between prune and fold. A `pub(crate) LiveSet::assert_stamped` lets the global ordinal serve as `Stamp::seq`, so stamps compare across entities. The public `LiveSet` API is unchanged.
   - Checkpoints (Amended 2026-12-07): `Folding` and `FoldingAggregates` are `Serialize` but not `Deserialize`, because the policy holds closures. They serialize as `FoldingCheckpoint` and `FoldingAggregatesCheckpoint`, and `Folding::resume(cp, policy)` and `FoldingAggregates::resume(cp, policy)` take the same policy again. The serialization is deterministic: the ledgers are in first-seen order and the touched set in the order its members were first touched. Heads, members and claims are derived again on resume. The checkpoint holds the touched set; the dirty set is not in it, because it is always empty between batches. A split point gives exactly the same state.
   - Index: `read_folded` over the entity index (ADR-003) waits for VAET (#22).
   - ADR-002: under `Merge`, a `Part` on X appears in T's view with origin X. `RefIndex::owner` stays raw, and the resolved owner is `folding.head(owner)`, which the caller composes.

8. **How structure is kept (Amended 2026-12-07).** `observe` takes the next tick of the clock for every fact. A newly live absorb edge, or one that was cancelled, changes the structure. The fast path applies the procedure incrementally when the edge's first stamp is greater than the stamps of every live edge incident to either endpoint's class, inert edges included (a per-class maximum, `class_max`). Otherwise `Folding` recomputes the connected component of live edges, running the procedure over its edges in first-stamp order. Either way the result is a function of the live edges alone.

9. **How `FoldingAggregates` routes a fact (Amended 2026-12-07).** For an entity that is a class of one, the fact passes through. On a head with members, each fact is routed from the folding's state alone, so the result does not depend on how the log is split into batches:
   - **Pass through**, with the fact's entity as the origin and the head as the map key:
     - a `Merge` assert, except when a newly live value predates another member's copy of it (see below);
     - a `Merge` retract that cancels a value no other member holds;
     - a `KeepTarget` or `Drop` fact on the head, while the head keeps an own entry for the attribute (before and after the fact).
   - **Skip**: a `Drop` fact on a member, and a `KeepTarget` fact on a member while the head has own entries for the attribute. The view does not read them.
   - **Rebuild** (mark the head dirty): everything else, and any structural change. That covers a retract of a value another member holds, the head's last own entry under `KeepTarget`, a `KeepTarget` fact on a member when the head has no own entries, and a `Merge` assert that makes a value newly live on its origin while another member holds it with a later first stamp. Without that last case the aggregate's first-stamp and `Union` order would diverge from the view. A structural change (an edge asserted or retracted) marks every head whose member set changed, the freed entities and the absorbed ones.

   A dirty head is rebuilt before the next fact on any of its members reaches it, and at the end of the batch. Replay writes the F line with the source of L, because `Live` stores only the latest source. If nothing was replayed, or the aggregate is then retired, the entry is removed.

## Amendments
Settled during implementation, 2026-12-07; the decisions above carry the detail.
- **Module name.** `folding`, not `fold` (Decision 7).
- **Keys are a trait.** `FoldKey<V>`, with `()` as the default key, rather than a closure (Decision 3). `Projection`, `Lineage` and `AttrRule` are `#[non_exhaustive]`.
- **Unknown attributes.** The user's `rule` receives `AttrKey::Unknown(t)` and may override; it is not only the default rule (Decision 3).
- **`EntityStatus` is `#[non_exhaustive]`**, and `view(e)` is `Some` iff the status is `Live` (Decision 7).
- **Checkpoints.** `Folding` is not `Deserialize`; `FoldingCheckpoint` plus `Folding::resume(cp, policy)`, and the same for `FoldingAggregatesCheckpoint`. Serialization is deterministic. The touched set is in the checkpoint, the dirty set is not (Decision 7).
- **`KeepTarget` and `retract_folded`.** Retracting the head's last entry falls back to the lineage (Decision 4).
- **Aggregate rebuild triggers and routing** (Decision 9): structural change, plus facts the routing can neither pass through nor skip, including the `Merge` assert that predates another member's copy.
- **Replay source.** The replayed F line carries the source of L (Decision 9).
- **Type parameters.** `FoldingAggregates<E, V, S, A, K = ()>`; `init` also runs on every rebuild (Decision 7).
- **Structure fast path.** It uses the per-class maximum of the stamps of live incident edges, inert edges included (Decision 8).
- **Prune** (Decision 6): views are unchanged with pins, but retired entities go `Retired` to `Unknown`, a dropped winning head hands X to a kept loser, and a dropped head un-folds its members.
- **Performance.** The ledger finds a value by scanning an entity's distinct values linearly, shared with prune (see Consequences).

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
- **A closure for the attribute key** — rejected. A trait keeps `FoldPolicy<A>` annotations working and gives `()` as a free default.

## Consequences
**Positive**
- Fold and un-fold write only ordinary facts, are fully reversible, and leave the log and its positions untouched.
- Every folded value lists its origins, so retraction stays exact per entity.
- Lineage and projection are chosen per attribute, so file attributes can use `KeepTarget` and plays `Union` + `Merge`.
- Property-tested laws: agreement with the reference model, split-point equality, exact pass-through when nothing is folded, un-fold restoring the view, first-claim-wins, and prune invariance with pins.

**Negative**
- Removing a value from a folded view takes one Retract per origin (`retract_folded` helps). Under `KeepTarget`, retracting the head's last entry can bring the value back from a member.
- Readers must resolve refs through `head`. Raw refs to X still point at X.
- Folding keeps a ledger per entity in memory, the same cost as prune's pass 1.
- Ledgers find a value by scanning an entity's distinct values linearly, shared with prune. An entity with very many distinct values pays for it on every fact.
- A prune that doesn't pin the absorb attribute can break folds, and pins cannot stop it dropping a head.
- History-dependent aggregates see the F/L reduction after a fold or un-fold (F5).
- Out-of-order edges can force a component to be recomputed.

## Follow-ups
- `read_folded` over the entity index, after VAET (#22).
- A prune "follows" cascade for absorb edges.
- Lazy ledgers loaded from the index.
- A hashed variant of the ledger's value lookup, to replace the linear scan (shared with prune).
- Store the first assert's source in the ledger, so a rebuild's F line carries it rather than the source of L.

## References
- ADR-001, `docs/adr/001-retraction-identity-and-occurrence-modelling.md`
- ADR-002, `docs/adr/002-sub-entities-component-refs.md`
- ADR-003, `docs/adr/003-entity-index-sidecar.md`
- ADR-004, `docs/adr/004-prune-liveness-preserving-rewrite.md`
- Issue #14 (entity folding); related #13, #22.
