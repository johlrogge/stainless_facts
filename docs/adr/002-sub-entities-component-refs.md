# ADR-002: Sub-entities are opaque-id entities owned through component refs
## Status
Accepted, 2026-12-06
## Decision
1. **Sub-entities are opaque entities.** A sub-entity has a writer-minted ULID id, e.g. `Entity::Position(Ulid)`. Its offset and domain data are ordinary facts on it (`At(u64)`, `SetBy`, `Label`, ...). No structure lives in the id. Stainless mints no ids.

2. **Ownership is a component ref on the parent.** The parent asserts `Part(Entity::Position(ulid))`, e.g. on `Track/Recording`. It is a cardinality-many ref, and the parent's attribute is the component marker, as `:db/isComponent` is in Datomic.

   Why the parent side: in Datomic the component flag sits on the parent's attribute, and `retractEntity` recurses from parent to child. A child-side `Within(parent)` marked as a component would invert that. If it is ever needed it is a separate `RefKind::ComponentOf`, and reading by parent then requires a VAET index.

   Refs are declared through a trait on `V`, like a Datomic schema:
   ```rust
   pub enum RefKind { Ref, Component /*, ComponentOf */ }
   pub trait RefSchema<E> {
       type Attr: Copy + Eq + Hash + Ord + Debug;
       const REF_TAGS: &'static [&'static str];   // serde `t` tags of ref attrs (peek prefilter)
       fn ref_target(&self) -> Option<(Self::Attr, &E)>;
       fn kind(attr: Self::Attr) -> RefKind;
   }
   ```
   - One target per value.
   - Cardinality is not in the schema. ADR-001 makes cardinality a view.
   - `assert_ref_schema!(samples...)` checks that `REF_TAGS` is consistent with `ref_target`.

3. **Edge liveness is ADR-001's, unchanged. Single owner is enforced by the view.** Each `(parent, Part(child))` edge is an ordinary `(entity, value)` assertion with its own liveness. No exception is added. The component invariant (one owner) is checked when reading:
   ```rust
   enum Owner<'a, E> { One(&'a E), Orphan, Conflicted(Vec<&'a E>) }
   ```
   - A conflicted child is placed under no parent and is reported by `conflicts()`.
   - Re-parent is `Retract(old_parent, Part(c))` plus `Assert(new_parent, Part(c))` in one batch, built by a helper `fn replace(entity_old, old, entity_new, new, at, by) -> [Fact; 2]`. This writes the same shape to the log as Datomic's implicit replace.
   - There is no implicit replace on read: liveness would then depend on the attribute and on the reader's schema.
   - A LatestWins owner is rejected: a silent snap-back would move offsets across streams.
   - `At` stays a normal LatestWins view. Moving a cue is Retract plus Assert.

4. **Read-by-parent needs no reverse index.** It is `positions(parent)` (#17), a fold of the live `Part` edges, then `positions(child)` for each. #17 stays V-blind. A general VAET sidecar (behind the `index` feature) comes later, in its own issue. (Amended 2026-12-06: it lives in its own file, e.g. `<stream>.vaet`, not as a section of the `.entities` sidecar. That sidecar is rewritten whole by whoever updates it, so an updater unaware of VAET would drop the section, and VAET is invalidated by a different fingerprint, the schema. See ADR-003.)
   - Contents: `target -> attr -> { source -> (live V, last_assert pos) }`, with liveness per ADR-001.
   - A `peek_entity_and_tag` prefilter on `REF_TAGS`.
   - Unknown refs are invisible, and this is documented.
   - Persisted with a schema fingerprint (sorted `REF_TAGS` plus `SCHEMA_VERSION`).
   - It is needed for "who refers to X", for `retract_entity`, and for the child-side variant.

5. **Phase-2 helpers are pure projections in core (wasm-clean).** Callers tee facts into them via `.inspect`.
   ```rust
   pub struct RefIndex<E, V: RefSchema<E>> { /* live edges keyed by (source, attr, target) + changed-parents buffer */ }
   impl<E: Eq + Hash + Ord + Clone, V: RefSchema<E> + Eq + Clone> RefIndex<E, V> {
       pub fn observe<S>(&mut self, fact: &Fact<E, V, S>);
       pub fn observe_open<S>(&mut self, fact: &OpenFact<E, V, S>);   // Unknown ignored
       pub fn children(&self, parent: &E) -> impl Iterator<Item = &E>; // component edges only
       pub fn owner(&self, child: &E) -> Owner<'_, E>;
       pub fn conflicts(&self) -> impl Iterator<Item = (&E, Vec<&E>)>;
       pub fn take_changed_parents(&mut self) -> HashSet<E>;
   }
   pub fn touched_parents<E, V>(touched: &HashSet<E>, refs: &mut RefIndex<E, V>) -> HashSet<E>;
   pub fn ordered_children<'a, E: Ord + Eq + Hash, V, C, K: Ord>(
       refs: &'a RefIndex<E, V>, parent: &E, children: &'a HashMap<E, C>,
       key: impl Fn(&E, &C) -> Option<K>,
   ) -> Ordered<'a, E, C>;   // { placed sorted by (K, E), unplaced }
   pub fn orphans<'a, E, V, C>(refs: &RefIndex<E, V>, children: &'a HashMap<E, C>,
       expects_owner: impl Fn(&E) -> bool) -> Vec<&'a E>;
   ```
   - `V` needs only `Eq`, not `Hash`, so a value enum with float fields (BPM, gain) can be used. Live edges are keyed by `(source, Attr, target)`, with the distinct live values per key compared by `==`. That keeps ADR-001 identity (the whole `V`) without hashing `V`. (Amended 2026-12-06 during implementation review; the original sketch required `V: Hash`.)
   - Children are ordered by a user key, with ties broken by `E: Ord` (ULIDs are time-ordered).
   - A re-parent touches both the old and the new owner. A retired child still lifts to its owner.
   - Proptest (3 parents, 4 children, random Part/At/domain facts), for every split point k: (1) `RefIndex`, `owner`, `conflicts`, `orphans` and `ordered_children` are equal for split and whole folds; (2) touched over-approximates, so an untouched parent's projection is unchanged; (3) a deterministic re-parent test.

6. **Lifecycle follows Datomic and writes nothing implicitly.**
   - **Prune (#20)** cascades through component edges. A component target is live iff its owner is live, its edge is live, and it is `Owner::One`. Plain refs never cascade. Orphans and conflicted children are kept by default.
   - **Merge (#14)** leaves children with their original stream, unless the caller supplies an opt-in mapping `Fn(&E_child, &C) -> Option<i64>`.
   - **`retract_entity`** is deferred, until needed. It needs #13 and either VAET or a full `RefIndex`. Semantics as in Datomic: the root's live values, recursion into components, and live refs *to* the root. Single writer only.
   - **Orphans** are representable (e.g. a torn tail). Views report them via `orphans(..., expects_owner)`, with no LatestWins fallback. Writer guidance: write the child's facts and its `Part` edge in one batch, edge last.

7. **Provenance goes in `S`.** Who placed or moved a position is the fact's source, which is a user type and can carry structured provenance (node, tool, version). It is not part of the id or an extra edge attribute. For data about a whole batch, optionally write ordinary facts about a batch entity (e.g. `Entity::Batch(ulid)`) whose id `S` carries. That is the stainless analogue of Datomic's reified transaction. There are no per-fact addresses (ADR-001).

**Sequencing.** Today, with zero library changes, MDMA can use `Entity::Position(Ulid)`, `Part(Entity)` on parents and `At` on positions, tee an edge map by hand with ADR-001 liveness, and do phase 2 itself (about 80-100 lines). What is missing is a cold read of one parent without a startup scan. Order: (0) this ADR accepted, MDMA commits to the parent-side `Part` orientation and the entity serialization; (1) #21a minimal slice: `RefSchema`, `assert_ref_schema!`, `RefIndex`, `touched_parents`, `ordered_children`, `orphans`, `replace`, in core, independent of #13 and #17, in 0.4.0; (2) #13 `LiveSet`; (3) #17 entity index, which also gives cold read-by-parent; (4) #20 prune with component cascade; (5) #14 merge; (6) VAET sidecar; (7) `retract_entity` on demand.

## Why
Issue #21, raised from the downstream MDMA project, needs audio positions (cue points, markers) inside a track or recording. Constraints:
- Positions are point entities only. Spans are derived in aggregation, not stored.
- Only the node that owns the stream writes.
- Stainless has one `E` per stream. A position needs an identity, plus a way to say which stream it belongs to, without breaking that model.
- ADR-001 fixes retraction identity as `(entity, value)` and makes cardinality a view. Whatever we add must fit that.

The maintainer's rule: **follow Datomic unless there is a really good reason not to, and keep no structure in entity values.** The Datomic mechanisms were checked against its documentation:
- Components: "A component entity is one that exists only as part of a larger parent entity" (https://docs.datomic.com/schema/schema-reference.html). The flag, `:db/isComponent`, is on the parent's ref attribute.
- Retraction: `retractEntity` recurses ("Entities that are components of the given entity are also recursively retracted") and also "retracts all the attribute values where the given entity id is either the entity or value" (https://docs.datomic.com/transactions/transaction-functions.html). Refs to the retracted entity go too.
- Reverse navigation: VAET "is also known as the reverse index" and holds only `:db.type/ref` attributes (https://docs.datomic.com/indexes/index-model.html). Reading a parent's children needs no reverse index when the ref is on the parent: it is a plain EAV lookup. Finding a child's parent does.
- Reading: pull `*` "recursively pulls any component attributes" (https://docs.datomic.com/query/query-pull.html). Component structure is a read-time concern.

So: opaque ids, a ref attribute on the parent, schema-declared ref-ness, and reverse lookup as an index.

## Alternatives considered
- **Structural id `Position { stream, at }`** — rejected. It is a real contender and has real advantages:
  - Drift and orphans are unrepresentable: the id names its stream, so a child cannot lose or change its parent.
  - A V-blind index suffices, since the owner is readable from the id.
  - It is unknown-safe: no ref schema is needed, so old readers and `Attr::Unknown` lose nothing.
  - Free dedup: the same point asserted twice is the same entity.

  Its costs: the offset is in the id, so points are immovable (moving a cue means a new entity and retracting the old one, losing its history), and it puts structure in entity values, against the maintainer's rule and Datomic's model. We accept the loss of those advantages in exchange for Datomic fidelity and movable points, and surface orphans and conflicts in the view instead.
- **Child-side `Within(parent)` as the component** — rejected: it inverts Datomic, where `isComponent` is on the parent's attribute. It also needs VAET for read-by-parent. Kept as a possible `RefKind::ComponentOf`.
- **Component refs as cardinality-one with implicit replace** — rejected: ADR-001 declines write-time cardinality, and implicit replace would make liveness depend on the attribute and the reader's schema.
- **LatestWins owner** — rejected: a silent snap-back moves offsets across streams.
- **Push hook (library calls back on ref changes)** — rejected: callers tee facts via `.inspect` and own their state. No callbacks in a fold.
- **Children auto-following merges** — rejected: children stay with their original stream unless the caller maps them.
- **Building the VAET sidecar first** — rejected for now: #21 does not need it, and it requires `V` decoded and a schema fingerprint. See Follow-ups.

## Consequences
**Positive**
- Datomic-faithful: opaque ids, component refs on the parent, schema-declared refs, reverse index as a sidecar.
- Moving a marker is an `At` edit (Retract plus Assert). The identity and history of the position are stable.
- #17 stays V-blind.
- Split-fold equivalence holds, and is property-tested.
- No format change; old logs fold unchanged.
- Core stays wasm-clean and dependency-light.

**Negative**
- Orphans and multiple owners are representable and must be surfaced by the view (`Owner::Orphan`, `Owner::Conflicted`, `conflicts()`, `orphans()`).
- Two entities are written per new position (child facts and the parent's `Part` edge), and a crash can split them. Mitigation: one batch, edge last.
- The VAET sidecar needs `V` decoded and a schema fingerprint, and unknown refs are invisible to it.
- A child does not know its parent without the index.
- Until #17 lands, a cold read of one parent needs a startup scan or a hand-teed edge map.
- Callers carry an extra schema (`RefSchema` impl) for their `V`.

## Follow-ups
- #21a helpers (0.4.0): `RefSchema`, `assert_ref_schema!`, `RefIndex`, `touched_parents`, `ordered_children`, `orphans`, `replace`. Independent of #13 and #17.
- #13: `LiveSet`, the liveness primitive from ADR-001.
- #17: V-blind entity index, giving cold read-by-parent.
- #20: prune, with the component cascade in Decision 6.
- #14: merge, with the opt-in child mapping.
- #22: VAET sidecar (its own file, e.g. `<stream>.vaet`, `index` feature; amended 2026-12-06) plus `peek_entity_and_tag`. See ADR-006.
- `retract_entity`: on demand, after #13 and VAET or a full `RefIndex`.

## References
- Datomic schema reference, https://docs.datomic.com/schema/schema-reference.html. "A component entity is one that exists only as part of a larger parent entity."
- Datomic transaction functions, https://docs.datomic.com/transactions/transaction-functions.html. "Entities that are components of the given entity are also recursively retracted." `retractEntity` "retracts all the attribute values where the given entity id is either the entity or value."
- Datomic index model, https://docs.datomic.com/indexes/index-model.html. VAET "is also known as the reverse index"; it holds only `:db.type/ref` attributes.
- Datomic pull, https://docs.datomic.com/query/query-pull.html. `*` "recursively pulls any component attributes."
- ADR-001, `docs/adr/001-retraction-identity-and-occurrence-modelling.md`
- Issue #21 (MDMA audio positions); related #13, #14, #17, #20.
