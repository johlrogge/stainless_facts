//! Sub-entities owned through component refs (ADR-002).
//!
//! A sub-entity (for example a cue position inside a track) is an ordinary
//! entity with an opaque, writer-minted id such as `Entity::Position(ulid)`.
//! Its data, including its ordering offset, are ordinary facts on it
//! (`At(offset)`, `Label(..)`, ...). Nothing about its owner is encoded in
//! its id.
//!
//! Ownership is a *component ref on the parent*: the parent carries a
//! cardinality-many attribute such as `Part(Entity::Position(ulid))`. This is
//! the Datomic orientation, where `:db/isComponent` is declared on the
//! parent's attribute. A value type declares which of its attributes are refs,
//! and which of those are components, by implementing [`RefSchema`].
//!
//! # Wiring
//!
//! Tee the facts you already fold into a [`RefIndex`] with
//! [`Iterator::inspect`], then lift the touched children to their parents
//! with [`touched_parents`]. Re-project those, together with the parents
//! that were touched themselves (their own facts changed):
//!
//! ```text
//! let touched = aggregate_facts_into_with(
//!     &mut nodes,
//!     facts.inspect(|f| refs.observe(f)),
//!     init,
//! );
//! let mut dirty = touched_parents(&touched, &mut refs);
//! dirty.extend(touched.iter().filter(|e| is_parent(e)).cloned());
//! for parent in dirty {
//!     let view = ordered_children(&refs, &parent, &nodes, key);
//!     // ... plus the parent's own aggregate, nodes.get(&parent)
//! }
//! ```
//!
//! # Rules
//!
//! - **Edge liveness is ADR-001.** Each `(parent, Part(child))` edge is an
//!   ordinary value on the parent: it is live iff the last fact on that
//!   `(entity, value)` in log order is an Assert. A Retract of an absent edge
//!   is a no-op and re-asserting a live edge is redundant.
//! - **Single owner is enforced by the view, not by writes.** Two live
//!   component edges to the same child are representable; the child is then
//!   [`Owner::Conflicted`], is placed under no parent and is reported by
//!   [`RefIndex::conflicts`]. A child with no live component edge is
//!   [`Owner::Orphan`] and is reported by [`orphans`]. Neither falls back to
//!   "latest wins".
//! - **Re-parent with [`replace`] in one batch:** `Retract(old_parent,
//!   Part(c))` then `Assert(new_parent, Part(c))`. No implicit replace
//!   happens on read.
//! - **Write the child's facts and its `Part` edge in one batch, edge last.**
//!   A torn tail then leaves at worst an orphan with data, never an edge to a
//!   child with no data.
//! - **Refs inside [`Attr::Unknown`] are invisible.** A reader that cannot
//!   decode an attribute cannot see a ref in it; [`RefIndex::observe_open`]
//!   ignores unknown attributes. So readers with different schemas may
//!   disagree on owner, orphans and conflicts; an older reader may report
//!   orphans a newer one would not.
//!
//! Only child-to-parent ownership through parent-side component refs is
//! supported. A child-side "component of" attribute (a `RefKind::ComponentOf`)
//! would invert Datomic and need a reverse index to read by parent; it is the
//! documented-departure option and is deliberately not offered.
//!
//! See ADR-002 in the repository:
//! docs/adr/002-sub-entities-component-refs.md
//!
//! # Example
//!
//! A track with two position children, ordered by their `At` offset:
//!
//! ```
//! use chrono::Utc;
//! use serde::Serialize;
//! use stainless_facts::{
//!     aggregate_facts_into_with, assert_ref_schema, ordered_children, touched_parents, Fact,
//!     FactAggregator, Operation, RefIndex, RefKind, RefSchema,
//! };
//! use std::collections::HashMap;
//!
//! #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
//! enum Entity {
//!     Track(u64),
//!     // A writer-minted, ULID-like opaque id.
//!     Position(u128),
//! }
//!
//! #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
//! #[serde(tag = "t", content = "v")]
//! enum Value {
//!     Title(String),
//!     Part(Entity),
//!     At(u64),
//! }
//!
//! #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
//! enum RefAttr {
//!     Part,
//! }
//!
//! impl RefSchema<Entity> for Value {
//!     type Attr = RefAttr;
//!     const REF_TAGS: &'static [&'static str] = &["Part"];
//!     fn ref_target(&self) -> Option<(RefAttr, &Entity)> {
//!         match self {
//!             Value::Part(child) => Some((RefAttr::Part, child)),
//!             _ => None,
//!         }
//!     }
//!     fn kind(_: RefAttr) -> RefKind {
//!         RefKind::Component
//!     }
//! }
//!
//! assert_ref_schema!(Value::Part(Entity::Position(1)), Value::At(0));
//!
//! #[derive(Default)]
//! struct Node {
//!     at: Option<u64>,
//! }
//!
//! impl FactAggregator<Entity, Value, &'static str> for Node {
//!     fn assert(&mut self, value: &Value, _: &&'static str) {
//!         if let Value::At(at) = value {
//!             self.at = Some(*at);
//!         }
//!     }
//!     fn retract(&mut self, value: &Value, _: &&'static str) {
//!         if matches!(value, Value::At(at) if self.at == Some(*at)) {
//!             self.at = None;
//!         }
//!     }
//! }
//!
//! let track = Entity::Track(1);
//! let intro = Entity::Position(0x0190_6A3C_0000_0000_0000_0000_0000_0001);
//! let drop = Entity::Position(0x0190_6A3C_0000_0000_0000_0000_0000_0002);
//! let fact = |e: &Entity, v| Fact::new(e.clone(), v, Utc::now(), "me", Operation::Assert);
//! // Each child's facts first, its edge last, in one batch.
//! let facts = vec![
//!     fact(&track, Value::Title("Song".into())),
//!     fact(&drop, Value::At(64_000)),
//!     fact(&track, Value::Part(drop.clone())),
//!     fact(&intro, Value::At(0)),
//!     fact(&track, Value::Part(intro.clone())),
//! ];
//!
//! let mut refs = RefIndex::new();
//! let mut nodes: HashMap<Entity, Node> = HashMap::new();
//! let touched = aggregate_facts_into_with(
//!     &mut nodes,
//!     facts.into_iter().inspect(|f| refs.observe(f)),
//!     |_| Node::default(),
//! );
//!
//! assert!(touched_parents(&touched, &mut refs).contains(&track));
//! let ordered = ordered_children(&refs, &track, &nodes, |_, node| node.at);
//! let order: Vec<&Entity> = ordered.placed.iter().map(|(child, _)| *child).collect();
//! assert_eq!(order, vec![&intro, &drop]);
//! assert!(ordered.unplaced.is_empty());
//! ```

use crate::{Attr, Fact, OpenFact, Operation};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Debug;
use std::hash::Hash;

/// What a ref attribute means for ownership; see [`RefSchema::kind`].
///
/// A child-side "component of" kind is deliberately absent: it would invert
/// Datomic, where `:db/isComponent` sits on the parent's attribute (see
/// ADR-002, docs/adr/002-sub-entities-component-refs.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefKind {
    /// A plain reference. It never implies ownership and is ignored by
    /// [`RefIndex`].
    Ref,
    /// A component reference on the parent: the target is owned by the
    /// entity carrying the attribute (Datomic `:db/isComponent`).
    Component,
}

/// Declares which attributes of a value type reference other entities, like a
/// Datomic schema does for `:db.type/ref` attributes.
///
/// Implement it on your value enum `V`. Cardinality is not part of the
/// schema: as in ADR-001, cardinality is a view. A component attribute is
/// naturally cardinality-many (a parent has many parts).
///
/// Check that [`REF_TAGS`](Self::REF_TAGS) agrees with
/// [`ref_target`](Self::ref_target) with [`assert_ref_schema!`](crate::assert_ref_schema).
pub trait RefSchema<E> {
    /// The ref attributes, as a small fieldless enum.
    ///
    /// It is hashed as part of the [`RefIndex`] key `(source, attribute,
    /// target)`, which is why the value type itself need not be `Hash`.
    type Attr: Copy + Eq + Hash + Ord + Debug;

    /// The serialized `t` tags of every ref attribute.
    ///
    /// Lets a reader prefilter lines by tag without decoding them. Must list
    /// the tag of every value for which `ref_target()` is `Some`.
    const REF_TAGS: &'static [&'static str];

    /// The version of this schema's ref attributes, `0` unless set.
    ///
    /// Indexes derived from refs, such as the reverse index (with the
    /// `index` feature), record it and are rebuilt when it changes. Bump it
    /// when what a ref attribute's payload means changes without its tag or
    /// the value type's name changing, for example when a ref moves to
    /// another field of the payload. A payload that older lines no longer
    /// decode with is caught without a bump.
    const SCHEMA_VERSION: u32 = 0;

    /// The ref attribute and the referenced entity, if this value is a ref.
    ///
    /// One value references at most one target.
    fn ref_target(&self) -> Option<(Self::Attr, &E)>;

    /// Whether `attr` is a plain ref or a component (ownership) ref.
    fn kind(attr: Self::Attr) -> RefKind;
}

/// Implementation detail of [`assert_ref_schema!`](crate::assert_ref_schema).
#[doc(hidden)]
pub fn __assert_ref_schema_sample<E, V>(sample: &V)
where
    V: RefSchema<E> + Serialize,
{
    if sample.ref_target().is_none() {
        return;
    }
    let json = serde_json::to_value(sample).expect("Failed to serialize value");
    let tag = json
        .get("t")
        .and_then(|t| t.as_str())
        .expect("Value must serialize to an object with a string 't' (tag) field");
    assert!(
        V::REF_TAGS.contains(&tag),
        "`{tag}` is a ref attribute (ref_target() is Some) but is missing from REF_TAGS {:?}",
        V::REF_TAGS
    );
}

/// Validates that a [`RefSchema`]'s `REF_TAGS` lists every ref attribute.
///
/// For each sample value whose `ref_target()` is `Some`, asserts that the
/// sample's serialized `t` tag is in `REF_TAGS`. Pass one sample per
/// attribute; non-ref samples are accepted and skipped. Like
/// [`assert_fact_value_format!`](crate::assert_fact_value_format), it is meant
/// for a unit test.
///
/// The entity type is inferred when `V` implements `RefSchema` for a single
/// entity type; otherwise name it with `for E;`.
///
/// ```
/// # use stainless_facts::{assert_ref_schema, RefKind, RefSchema};
/// # #[derive(serde::Serialize)]
/// # #[serde(tag = "t", content = "v")]
/// # enum Value { Part(u64), At(u64) }
/// # impl RefSchema<u64> for Value {
/// #     type Attr = ();
/// #     const REF_TAGS: &'static [&'static str] = &["Part"];
/// #     fn ref_target(&self) -> Option<((), &u64)> {
/// #         match self { Value::Part(c) => Some(((), c)), _ => None }
/// #     }
/// #     fn kind(_: ()) -> RefKind { RefKind::Component }
/// # }
/// assert_ref_schema!(Value::Part(1), Value::At(0));
/// assert_ref_schema!(for u64; Value::Part(1), Value::At(0));
/// ```
#[macro_export]
macro_rules! assert_ref_schema {
    (for $entity:ty; $($sample:expr),+ $(,)?) => {{
        $( $crate::__assert_ref_schema_sample::<$entity, _>(&$sample); )+
    }};
    ($($sample:expr),+ $(,)?) => {{
        $( $crate::__assert_ref_schema_sample(&$sample); )+
    }};
}

/// Who owns a child, as seen by a [`RefIndex`]: the single-owner invariant
/// of components, enforced by the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner<'a, E> {
    /// Exactly one entity has live component edges to the child.
    One(&'a E),
    /// No entity has a live component edge to the child, for example after a
    /// torn tail or a retracted edge. Report these with [`orphans`].
    Orphan,
    /// More than one entity has a live component edge to the child, sorted
    /// by `E`. The child is placed under none of them; see
    /// [`RefIndex::conflicts`].
    Conflicted(Vec<&'a E>),
}

/// The live component edges of a fact stream, by parent and by child.
///
/// Feed it every fact in log order, usually by teeing the facts you fold:
/// `facts.inspect(|f| refs.observe(f))` passed to
/// [`aggregate_facts_into_with`](crate::aggregate_facts_into_with). It only
/// looks at values whose [`RefSchema::ref_target`] is `Some` with a
/// [`RefKind::Component`] attribute.
///
/// Edge liveness follows the ADR-001 rule exactly: the identity of an edge is
/// `(source entity, value)`, and it is live iff the last fact on it in log
/// order is an Assert. A Retract of an absent edge is a no-op; re-asserting a
/// live edge is redundant. Timestamp and source are never consulted. So
/// observing a prefix and then a suffix yields the same index as observing
/// the whole stream.
///
/// Plain [`RefKind::Ref`] edges are not tracked at all, so they never affect
/// [`owner`](Self::owner), [`children`](Self::children) or
/// [`conflicts`](Self::conflicts).
///
/// Refs inside [`Attr::Unknown`] are invisible: see
/// [`observe_open`](Self::observe_open). So readers with different schemas
/// may disagree on owner, orphans and conflicts; an older reader may report
/// orphans a newer one would not.
///
/// # Bounds
///
/// The methods need `E: Eq + Hash + Ord + Clone` and
/// `V: RefSchema<E> + Eq + Clone`. Entities are hashed and sorted because
/// they key the index and its results are ordered by `E`. Values only need
/// `Eq`, not `Hash`: live values are stored under their
/// `(source, attribute, target)`, which is hashable through
/// [`RefSchema::Attr`], and compared with `==` among the few values sharing
/// that key. So a value enum carrying `f32` or `f64` fields (with a
/// hand-written `Eq`) can be indexed.
///
/// See the [module docs](crate::refs) for wiring and the ownership rules.
#[derive(Debug, Clone)]
pub struct RefIndex<E, V: RefSchema<E>> {
    /// Live component values, keyed by `(source, attribute, target)`. The
    /// `Vec` holds the distinct live values with that key; the ADR-001
    /// identity of an edge is still `(source, value)`.
    live: HashMap<(E, V::Attr, E), Vec<V>>,
    /// parent -> child -> number of live component values parent -> child.
    by_parent: BTreeMap<E, BTreeMap<E, usize>>,
    /// child -> parent -> number of live component values parent -> child.
    by_child: BTreeMap<E, BTreeMap<E, usize>>,
    /// Parents whose children may have changed since the last drain.
    changed: HashSet<E>,
}

impl<E, V: RefSchema<E>> Default for RefIndex<E, V> {
    fn default() -> Self {
        Self {
            live: HashMap::new(),
            by_parent: BTreeMap::new(),
            by_child: BTreeMap::new(),
            changed: HashSet::new(),
        }
    }
}

impl<E, V> RefIndex<E, V>
where
    E: Eq + Hash + Ord + Clone,
    V: RefSchema<E> + Eq + Clone,
{
    /// An empty index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe one fact, in log order.
    ///
    /// Facts whose value is not a component ref are ignored. An Assert of a
    /// new edge, or a Retract of a live one, records as changed (see
    /// [`take_changed_parents`](Self::take_changed_parents)) the fact's
    /// entity and every other entity with a live component edge to the same
    /// child, since the child's [`Owner`] may change for all of them.
    /// Redundant asserts and absent retracts change nothing and record
    /// nothing.
    pub fn observe<S>(&mut self, fact: &Fact<E, V, S>) {
        self.apply(fact.entity(), fact.value(), fact.operation());
    }

    /// Observe one [`OpenFact`], in log order; like [`observe`](Self::observe).
    ///
    /// [`Attr::Unknown`] facts are ignored: a ref this reader cannot decode
    /// is invisible to it. So readers with different schemas may disagree on
    /// owner, orphans and conflicts; an older reader may report orphans a
    /// newer one would not.
    pub fn observe_open<S>(&mut self, fact: &OpenFact<E, V, S>) {
        if let Attr::Known(value) = fact.value() {
            self.apply(fact.entity(), value, fact.operation());
        }
    }

    pub(crate) fn apply(&mut self, source: &E, value: &V, operation: Operation) {
        let Some((attr, child)) = value.ref_target() else {
            return;
        };
        if V::kind(attr) != RefKind::Component {
            return;
        }
        let key = (source.clone(), attr, child.clone());
        match operation {
            Operation::Assert => {
                let live = self.live.entry(key).or_default();
                if live.contains(value) {
                    return; // Redundant re-assert.
                }
                live.push(value.clone());
                self.mark_parents_of(child);
                self.changed.insert(source.clone());
                add_edge(&mut self.by_parent, source, child);
                add_edge(&mut self.by_child, child, source);
            }
            Operation::Retract => {
                let Some(live) = self.live.get_mut(&key) else {
                    return; // Absent retract.
                };
                let Some(at) = live.iter().position(|v| v == value) else {
                    return; // Absent retract.
                };
                live.remove(at);
                if live.is_empty() {
                    self.live.remove(&key);
                }
                // `source` is among the parents of `child` here.
                self.mark_parents_of(child);
                remove_edge(&mut self.by_parent, source, child);
                remove_edge(&mut self.by_child, child, source);
            }
        }
    }

    fn mark_parents_of(&mut self, child: &E) {
        if let Some(parents) = self.by_child.get(child) {
            self.changed.extend(parents.keys().cloned());
        }
    }

    /// The children placed under `parent`, sorted by `E`.
    ///
    /// Only live component edges count, and only children whose
    /// [`owner`](Self::owner) is [`Owner::One`]`(parent)`: a conflicted child
    /// is under no parent.
    pub fn children(&self, parent: &E) -> impl Iterator<Item = &E> + '_ {
        self.by_parent
            .get_key_value(parent)
            .into_iter()
            .flat_map(move |(parent, children)| {
                children
                    .keys()
                    .filter(move |child| self.sole_owner(child) == Some(parent))
            })
    }

    /// Every target of a live component edge from `parent`, sorted by `E`,
    /// whatever the target's [`owner`](Self::owner): unlike
    /// [`children`](Self::children), conflicted targets are included.
    #[cfg_attr(not(feature = "index"), allow(dead_code))]
    pub(crate) fn component_targets(&self, parent: &E) -> impl Iterator<Item = &E> + '_ {
        self.by_parent
            .get(parent)
            .into_iter()
            .flat_map(BTreeMap::keys)
    }

    /// Whether `child` has at least one live component edge (it is not
    /// [`Owner::Orphan`]); like [`owner`](Self::owner) but never allocates.
    fn has_owner(&self, child: &E) -> bool {
        self.by_child.contains_key(child)
    }

    fn sole_owner(&self, child: &E) -> Option<&E> {
        match self.by_child.get(child) {
            Some(parents) if parents.len() == 1 => parents.keys().next(),
            _ => None,
        }
    }

    /// The owner of `child` through live component edges.
    pub fn owner(&self, child: &E) -> Owner<'_, E> {
        match self.by_child.get(child) {
            None => Owner::Orphan,
            Some(parents) if parents.len() == 1 => {
                Owner::One(parents.keys().next().expect("one parent"))
            }
            Some(parents) => Owner::Conflicted(parents.keys().collect()),
        }
    }

    /// Every child with more than one owner, with its owners. Children and
    /// owners are sorted by `E`.
    pub fn conflicts(&self) -> impl Iterator<Item = (&E, Vec<&E>)> + '_ {
        self.by_child
            .iter()
            .filter(|(_, parents)| parents.len() > 1)
            .map(|(child, parents)| (child, parents.keys().collect()))
    }

    /// Drain the parents recorded as changed by [`observe`](Self::observe)
    /// since the last call.
    ///
    /// A parent is recorded when it gains or loses a live component edge,
    /// and when another parent gains or loses one to a child it also has an
    /// edge to. So a re-parent records both the old and the new parent.
    /// [`touched_parents`] drains this for you.
    pub fn take_changed_parents(&mut self) -> HashSet<E> {
        std::mem::take(&mut self.changed)
    }
}

fn add_edge<E: Ord + Clone>(map: &mut BTreeMap<E, BTreeMap<E, usize>>, from: &E, to: &E) {
    *map.entry(from.clone())
        .or_default()
        .entry(to.clone())
        .or_insert(0) += 1;
}

fn remove_edge<E: Ord>(map: &mut BTreeMap<E, BTreeMap<E, usize>>, from: &E, to: &E) {
    let Some(inner) = map.get_mut(from) else {
        return;
    };
    if let Some(count) = inner.get_mut(to) {
        *count -= 1;
        if *count == 0 {
            inner.remove(to);
        }
    }
    if inner.is_empty() {
        map.remove(from);
    }
}

/// The parents whose projection may have changed: lift the entities touched
/// by a fold to their owners.
///
/// Returns the owners of every touched child (all owners of a conflicted
/// child) together with [`RefIndex::take_changed_parents`], which it drains.
/// Call it after both the fold and the index have seen the same facts.
///
/// `touched` is the set returned by
/// [`aggregate_facts_into_with`](crate::aggregate_facts_into_with) and
/// friends. A touched child that was retired (absent from the aggregate map)
/// still lifts to its owner as long as an edge to it is live.
///
/// The result over-approximates: a parent not in it has the same children,
/// in the same order, with the same aggregates, as before the facts were
/// observed. That guarantee has three preconditions:
///
/// - **"Same order" needs a pure key.** It holds only if the `key` you pass
///   to [`ordered_children`] is a pure function of `(&E, &C)`. A key that
///   reads anything else (a clock, another map) can reorder children of a
///   parent that is not reported.
/// - **It lifts exactly one level.** A touched child lifts to its owner, not
///   to its owner's owner: a grandchild's change reports its parent, not the
///   grandparent. If you project nested levels, lift again from the result.
/// - **It does not include parents whose own facts changed.** A parent is
///   reported only for changes to its children or its edges. A parent whose
///   own data changed is in `touched` but not necessarily in the result, so
///   also re-project the parents in `touched` for parent-level data (see the
///   wiring example in the [module docs](crate::refs)).
pub fn touched_parents<E, V>(touched: &HashSet<E>, refs: &mut RefIndex<E, V>) -> HashSet<E>
where
    E: Eq + Hash + Ord + Clone,
    V: RefSchema<E> + Eq + Clone,
{
    let mut parents = refs.take_changed_parents();
    for child in touched {
        match refs.owner(child) {
            Owner::One(parent) => {
                parents.insert(parent.clone());
            }
            Owner::Conflicted(owners) => parents.extend(owners.into_iter().cloned()),
            Owner::Orphan => {}
        }
    }
    parents
}

/// The children of one parent, as returned by [`ordered_children`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ordered<'a, E, C> {
    /// Children with an aggregate and a key, with their aggregate, sorted by
    /// `(key, E)`.
    pub placed: Vec<(&'a E, &'a C)>,
    /// Children with no aggregate in the map, or whose key is `None`, sorted
    /// by `E`.
    pub unplaced: Vec<&'a E>,
}

/// The children of `parent`, ordered by a key read from their aggregates.
///
/// Children are those of [`RefIndex::children`] (so conflicted children are
/// excluded). Each one is looked up in `children`; `key` reads its sort key,
/// for example its `At` offset. Ties are broken by `E: Ord`, which for
/// time-ordered ids such as ULIDs is creation order. A child with no
/// aggregate, or for which `key` returns `None`, goes to
/// [`Ordered::unplaced`].
///
/// This is a pure projection: it depends only on the index and the map, so it
/// gives the same result after a split fold as after a whole one.
pub fn ordered_children<'a, E, V, C, K>(
    refs: &'a RefIndex<E, V>,
    parent: &E,
    children: &'a HashMap<E, C>,
    key: impl Fn(&E, &C) -> Option<K>,
) -> Ordered<'a, E, C>
where
    E: Eq + Hash + Ord + Clone,
    V: RefSchema<E> + Eq + Clone,
    K: Ord,
{
    let mut placed = Vec::new();
    let mut unplaced = Vec::new();
    for child in refs.children(parent) {
        match children.get_key_value(child) {
            Some((child, aggregate)) => match key(child, aggregate) {
                Some(k) => placed.push((k, child, aggregate)),
                None => unplaced.push(child),
            },
            None => unplaced.push(child),
        }
    }
    placed.sort_by(|(ka, ea, _), (kb, eb, _)| ka.cmp(kb).then_with(|| ea.cmp(eb)));
    Ordered {
        placed: placed.into_iter().map(|(_, e, c)| (e, c)).collect(),
        unplaced,
    }
}

/// The entities in `children` that should have an owner but have none,
/// sorted by `E`.
///
/// `expects_owner` selects the sub-entities (for example
/// `|e| matches!(e, Entity::Position(_))`); among those, the ones whose
/// [`RefIndex::owner`] is [`Owner::Orphan`] are returned. Conflicted children
/// are not orphans; they are reported by [`RefIndex::conflicts`]. Orphans
/// arise from a torn tail or a retracted edge, and there is no "latest
/// owner" fallback for them.
pub fn orphans<'a, E, V, C>(
    refs: &RefIndex<E, V>,
    children: &'a HashMap<E, C>,
    expects_owner: impl Fn(&E) -> bool,
) -> Vec<&'a E>
where
    E: Eq + Hash + Ord + Clone,
    V: RefSchema<E> + Eq + Clone,
{
    let mut orphans: Vec<&E> = children
        .keys()
        .filter(|child| expects_owner(child) && !refs.has_owner(child))
        .collect();
    orphans.sort();
    orphans
}

/// The two facts that replace one value with another: a Retract of
/// `old_value` on `entity_old`, then an Assert of `new_value` on
/// `entity_new`, both stamped `at` and `by`.
///
/// Stainless writes no implicit retracts (ADR-001), so a writer that means
/// "replace" writes both facts, in this order, in one batch. Use it to
/// re-parent a child: `replace(old_parent, Part(c), new_parent, Part(c), ..)`.
/// [`touched_parents`] then reports both parents.
pub fn replace<E, V, S: Clone>(
    entity_old: E,
    old_value: V,
    entity_new: E,
    new_value: V,
    at: DateTime<Utc>,
    by: S,
) -> [Fact<E, V, S>; 2] {
    [
        Fact::new(entity_old, old_value, at, by.clone(), Operation::Retract),
        Fact::new(entity_new, new_value, at, by, Operation::Assert),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{aggregate_facts_into_with, FactAggregator, UnknownAttribute};
    use proptest::prelude::*;
    use serde::Deserialize;
    use serde_json::json;

    type Id = u64;

    /// Test schema: `Part` is a component ref on the parent, `Link` a plain
    /// ref, `At` the ordering offset and `Label` a domain attribute.
    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(tag = "t", content = "v")]
    enum Val {
        Part(Id),
        Link(Id),
        At(u64),
        Label(String),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    enum RefAttr {
        Part,
        Link,
    }

    impl RefSchema<Id> for Val {
        type Attr = RefAttr;
        const REF_TAGS: &'static [&'static str] = &["Part", "Link"];

        fn ref_target(&self) -> Option<(RefAttr, &Id)> {
            match self {
                Val::Part(id) => Some((RefAttr::Part, id)),
                Val::Link(id) => Some((RefAttr::Link, id)),
                _ => None,
            }
        }

        fn kind(attr: RefAttr) -> RefKind {
            match attr {
                RefAttr::Part => RefKind::Component,
                RefAttr::Link => RefKind::Ref,
            }
        }
    }

    /// Same values, but `Link` is forgotten in `REF_TAGS`.
    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
    #[serde(tag = "t", content = "v")]
    enum Broken {
        Part(Id),
        Link(Id),
        Label(String),
    }

    impl RefSchema<Id> for Broken {
        type Attr = RefAttr;
        const REF_TAGS: &'static [&'static str] = &["Part"];

        fn ref_target(&self) -> Option<(RefAttr, &Id)> {
            match self {
                Broken::Part(id) => Some((RefAttr::Part, id)),
                Broken::Link(id) => Some((RefAttr::Link, id)),
                Broken::Label(_) => None,
            }
        }

        fn kind(attr: RefAttr) -> RefKind {
            match attr {
                RefAttr::Part => RefKind::Component,
                RefAttr::Link => RefKind::Ref,
            }
        }
    }

    /// ADR-001 live set: last-asserted order, retired when empty.
    #[derive(Debug, Clone, PartialEq, Default)]
    struct Node {
        live: Vec<Val>,
    }

    impl Node {
        fn at(&self) -> Option<u64> {
            self.live.iter().rev().find_map(|v| match v {
                Val::At(at) => Some(*at),
                _ => None,
            })
        }
    }

    impl FactAggregator<Id, Val, String> for Node {
        fn assert(&mut self, value: &Val, _source: &String) {
            // A redundant re-assert refreshes recency.
            self.live.retain(|v| v != value);
            self.live.push(value.clone());
        }

        fn retract(&mut self, value: &Val, _retracted_by: &String) {
            self.live.retain(|v| v != value);
        }

        fn is_retired(&self) -> bool {
            self.live.is_empty()
        }
    }

    fn ts() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp")
    }

    fn f(entity: Id, value: Val, op: Operation) -> Fact<Id, Val, String> {
        Fact::new(entity, value, ts(), "test".to_owned(), op)
    }

    fn assert(entity: Id, value: Val) -> Fact<Id, Val, String> {
        f(entity, value, Operation::Assert)
    }

    fn retract(entity: Id, value: Val) -> Fact<Id, Val, String> {
        f(entity, value, Operation::Retract)
    }

    fn index(facts: &[Fact<Id, Val, String>]) -> RefIndex<Id, Val> {
        let mut refs = RefIndex::new();
        for fact in facts {
            refs.observe(fact);
        }
        refs
    }

    fn set(items: &[Id]) -> HashSet<Id> {
        items.iter().copied().collect()
    }

    fn kids(refs: &RefIndex<Id, Val>, parent: Id) -> Vec<Id> {
        refs.children(&parent).copied().collect()
    }

    fn at_key(_: &Id, node: &Node) -> Option<u64> {
        node.at()
    }

    #[test]
    fn replace_writes_retract_then_assert_with_same_stamp_and_source() {
        let [old, new] = replace(1, Val::Part(10), 2, Val::Part(10), ts(), "me".to_owned());

        assert_eq!(old, retract_by(1, Val::Part(10), "me"));
        assert_eq!(new, assert_by(2, Val::Part(10), "me"));
    }

    fn retract_by(entity: Id, value: Val, by: &str) -> Fact<Id, Val, String> {
        Fact::new(entity, value, ts(), by.to_owned(), Operation::Retract)
    }

    fn assert_by(entity: Id, value: Val, by: &str) -> Fact<Id, Val, String> {
        Fact::new(entity, value, ts(), by.to_owned(), Operation::Assert)
    }

    #[test]
    fn reparent_via_replace_touches_both_parents_and_moves_the_child() {
        let mut refs = index(&[assert(1, Val::Part(10)), assert(2, Val::Part(20))]);
        refs.take_changed_parents();
        assert_eq!(refs.owner(&10), Owner::One(&1));

        for fact in replace(1, Val::Part(10), 2, Val::Part(10), ts(), "me".to_owned()) {
            refs.observe(&fact);
        }

        assert_eq!(touched_parents(&HashSet::new(), &mut refs), set(&[1, 2]));
        assert_eq!(refs.owner(&10), Owner::One(&2));
        assert_eq!(kids(&refs, 1), Vec::<Id>::new());
        assert_eq!(kids(&refs, 2), vec![10, 20]);
        // The buffer was drained.
        assert!(refs.take_changed_parents().is_empty());
    }

    #[test]
    fn two_live_part_edges_conflict_and_the_child_is_under_no_parent() {
        let refs = index(&[
            assert(1, Val::Part(10)),
            assert(2, Val::Part(10)),
            assert(2, Val::Part(20)),
        ]);

        assert_eq!(refs.owner(&10), Owner::Conflicted(vec![&1, &2]));
        assert_eq!(kids(&refs, 1), Vec::<Id>::new());
        assert_eq!(kids(&refs, 2), vec![20]);
        let conflicts: Vec<(&Id, Vec<&Id>)> = refs.conflicts().collect();
        assert_eq!(conflicts, vec![(&10, vec![&1, &2])]);

        let mut nodes = HashMap::new();
        nodes.insert(10, Node::default());
        nodes.insert(20, Node::default());
        let ordered = ordered_children(&refs, &1, &nodes, at_key);
        assert!(ordered.placed.is_empty() && ordered.unplaced.is_empty());
        // Conflicted is not orphaned: it is reported through `conflicts`.
        assert!(orphans(&refs, &nodes, |_| true).is_empty());
    }

    #[test]
    fn conflict_resolves_when_one_edge_is_retracted_and_both_parents_are_touched() {
        let mut refs = index(&[assert(1, Val::Part(10)), assert(2, Val::Part(10))]);
        refs.take_changed_parents();

        refs.observe(&retract(2, Val::Part(10)));

        assert_eq!(refs.owner(&10), Owner::One(&1));
        assert_eq!(kids(&refs, 1), vec![10]);
        assert_eq!(refs.take_changed_parents(), set(&[1, 2]));
    }

    #[test]
    fn retracted_edge_leaves_an_orphan_reported_by_orphans() {
        let refs = index(&[
            assert(1, Val::Part(10)),
            assert(1, Val::Part(11)),
            retract(1, Val::Part(10)),
        ]);

        assert_eq!(refs.owner(&10), Owner::Orphan);
        assert_eq!(refs.owner(&11), Owner::One(&1));

        let mut nodes = HashMap::new();
        nodes.insert(10, Node::default());
        nodes.insert(11, Node::default());
        nodes.insert(12, Node::default());
        nodes.insert(1, Node::default());
        assert_eq!(orphans(&refs, &nodes, |e| *e >= 10), vec![&10, &12]);
    }

    #[test]
    fn absent_retract_is_a_noop() {
        let mut refs = index(&[assert(1, Val::Part(10))]);
        refs.take_changed_parents();

        refs.observe(&retract(2, Val::Part(10)));
        refs.observe(&retract(1, Val::Part(11)));

        assert_eq!(refs.owner(&10), Owner::One(&1));
        assert_eq!(refs.owner(&11), Owner::Orphan);
        assert!(refs.take_changed_parents().is_empty());
    }

    #[test]
    fn redundant_reassert_is_still_one_edge() {
        let mut refs = index(&[assert(1, Val::Part(10)), assert(1, Val::Part(10))]);
        assert_eq!(refs.take_changed_parents(), set(&[1]));

        refs.observe(&assert(1, Val::Part(10)));
        assert!(refs.take_changed_parents().is_empty());

        // One retract removes it.
        refs.observe(&retract(1, Val::Part(10)));
        assert_eq!(refs.owner(&10), Owner::Orphan);
        assert_eq!(kids(&refs, 1), Vec::<Id>::new());
    }

    #[test]
    fn plain_ref_edges_never_affect_owner_or_children() {
        let mut refs = index(&[
            assert(1, Val::Link(10)),
            assert(2, Val::Part(11)),
            assert(3, Val::Link(11)),
        ]);

        assert_eq!(refs.owner(&10), Owner::Orphan);
        assert_eq!(refs.owner(&11), Owner::One(&2));
        assert_eq!(kids(&refs, 1), Vec::<Id>::new());
        assert_eq!(kids(&refs, 3), Vec::<Id>::new());
        assert_eq!(refs.conflicts().count(), 0);
        assert_eq!(refs.take_changed_parents(), set(&[2]));
    }

    #[test]
    fn observe_open_ignores_unknown_and_handles_known() {
        let mut refs: RefIndex<Id, Val> = RefIndex::new();
        let unknown: OpenFact<Id, Val, String> = Fact::new(
            1,
            Attr::Unknown(UnknownAttribute {
                t: "Section".to_owned(),
                v: json!(10),
            }),
            ts(),
            "test".to_owned(),
            Operation::Assert,
        );
        refs.observe_open(&unknown);
        assert_eq!(refs.owner(&10), Owner::Orphan);
        assert!(refs.take_changed_parents().is_empty());

        let known: OpenFact<Id, Val, String> = Fact::new(
            1,
            Attr::Known(Val::Part(10)),
            ts(),
            "test".to_owned(),
            Operation::Assert,
        );
        refs.observe_open(&known);
        assert_eq!(refs.owner(&10), Owner::One(&1));
    }

    #[test]
    fn ordered_children_breaks_ties_by_entity_and_lists_unplaced() {
        let refs = index(&[
            assert(1, Val::Part(13)),
            assert(1, Val::Part(12)),
            assert(1, Val::Part(11)),
            assert(1, Val::Part(14)),
            assert(1, Val::Part(15)),
        ]);
        let mut nodes = HashMap::new();
        nodes.insert(
            13,
            Node {
                live: vec![Val::At(5)],
            },
        );
        nodes.insert(
            11,
            Node {
                live: vec![Val::At(5)],
            },
        );
        nodes.insert(
            12,
            Node {
                live: vec![Val::At(1)],
            },
        );
        // 14 has an aggregate but no key; 15 has no aggregate at all.
        nodes.insert(
            14,
            Node {
                live: vec![Val::Label("x".to_owned())],
            },
        );

        let ordered = ordered_children(&refs, &1, &nodes, at_key);

        let placed: Vec<Id> = ordered.placed.iter().map(|(e, _)| **e).collect();
        assert_eq!(placed, vec![12, 11, 13]);
        assert_eq!(ordered.placed[0].1, &nodes[&12]);
        assert_eq!(ordered.unplaced, vec![&14, &15]);
    }

    #[test]
    fn retired_child_with_a_live_edge_still_lifts_to_its_owner() {
        let mut refs = index(&[assert(1, Val::Part(10))]);
        refs.take_changed_parents();
        // `10` was touched but retired: absent from the aggregate map.
        assert_eq!(touched_parents(&set(&[10, 99]), &mut refs), set(&[1]));
    }

    #[test]
    fn touched_conflicted_child_lifts_to_all_owners() {
        let mut refs = index(&[assert(1, Val::Part(10)), assert(2, Val::Part(10))]);
        refs.take_changed_parents();
        assert_eq!(touched_parents(&set(&[10]), &mut refs), set(&[1, 2]));
    }

    /// A value type with a float: `Eq` by hand (NaN-free by construction in
    /// these tests) and no `Hash`. `Part`, `PartAt` and `Section` are all
    /// component refs; `Part` and `PartAt` share the `Part` attribute.
    #[derive(Debug, Clone, PartialEq)]
    enum FVal {
        Part(Id),
        PartAt(Id, f64),
        Section(Id),
        Gain(f64),
    }

    impl Eq for FVal {}

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    enum FAttr {
        Part,
        Section,
    }

    impl RefSchema<Id> for FVal {
        type Attr = FAttr;
        const REF_TAGS: &'static [&'static str] = &["Part", "PartAt", "Section"];

        fn ref_target(&self) -> Option<(FAttr, &Id)> {
            match self {
                FVal::Part(id) | FVal::PartAt(id, _) => Some((FAttr::Part, id)),
                FVal::Section(id) => Some((FAttr::Section, id)),
                FVal::Gain(_) => None,
            }
        }

        fn kind(_: FAttr) -> RefKind {
            RefKind::Component
        }
    }

    fn fv(entity: Id, value: FVal, op: Operation) -> Fact<Id, FVal, String> {
        Fact::new(entity, value, ts(), "test".to_owned(), op)
    }

    #[test]
    fn float_values_without_hash_and_several_edges_to_one_child_keep_one_owner() {
        use Operation::{Assert, Retract};
        let mut refs: RefIndex<Id, FVal> = RefIndex::new();
        refs.observe(&fv(1, FVal::Gain(0.5), Assert));
        refs.observe(&fv(1, FVal::Part(10), Assert));
        refs.observe(&fv(1, FVal::Section(10), Assert));
        refs.observe(&fv(1, FVal::PartAt(10, 1.5), Assert));
        // Redundant re-assert: still three live values, one owner.
        refs.observe(&fv(1, FVal::PartAt(10, 1.5), Assert));

        assert_eq!(refs.owner(&10), Owner::One(&1));
        assert_eq!(refs.children(&1).copied().collect::<Vec<_>>(), vec![10]);
        assert_eq!(refs.by_parent[&1][&10], 3);
        assert_eq!(refs.by_child[&10][&1], 3);
        assert_eq!(refs.live[&(1, FAttr::Part, 10)].len(), 2);
        assert_eq!(refs.take_changed_parents(), set(&[1]));

        refs.observe(&fv(1, FVal::Part(10), Retract));
        // Absent retracts: already retracted, and a different float payload.
        refs.observe(&fv(1, FVal::Part(10), Retract));
        refs.observe(&fv(1, FVal::PartAt(10, 2.5), Retract));
        assert_eq!(refs.owner(&10), Owner::One(&1));
        assert_eq!(refs.by_parent[&1][&10], 2);

        refs.observe(&fv(1, FVal::PartAt(10, 1.5), Retract));
        assert_eq!(refs.owner(&10), Owner::One(&1));
        refs.observe(&fv(1, FVal::Section(10), Retract));

        assert_eq!(refs.owner(&10), Owner::Orphan);
        assert!(refs.live.is_empty());
        assert!(refs.by_parent.is_empty());
        assert!(refs.by_child.is_empty());
    }

    #[test]
    fn assert_ref_schema_accepts_a_consistent_schema() {
        assert_ref_schema!(
            Val::Part(1),
            Val::Link(2),
            Val::At(3),
            Val::Label("x".to_owned())
        );
        assert_ref_schema!(for Id; Val::Part(1), Val::Link(2));
    }

    #[test]
    #[should_panic(expected = "REF_TAGS")]
    fn assert_ref_schema_catches_a_missing_tag() {
        assert_ref_schema!(
            Broken::Part(1),
            Broken::Label("x".to_owned()),
            Broken::Link(2)
        );
    }

    mod split_fold {
        use super::*;

        const PARENTS: [Id; 3] = [1, 2, 3];
        /// Ref targets and data-carrying entities: the sub-entities plus
        /// `PARENTS[0]`, which is then both a parent and a child.
        const CHILDREN: [Id; 5] = [101, 102, 103, 104, PARENTS[0]];

        #[derive(Debug, Clone, Copy)]
        enum Kind {
            Part,
            Link,
            At,
            Label,
        }

        fn facts_strategy() -> impl Strategy<Value = Vec<Fact<Id, Val, String>>> {
            let kind = prop_oneof![
                4 => Just(Kind::Part),
                1 => Just(Kind::Link),
                1 => Just(Kind::At),
                1 => Just(Kind::Label),
            ];
            prop::collection::vec(
                (
                    kind,
                    0..PARENTS.len(),
                    0..CHILDREN.len(),
                    0..3u64,
                    prop::bool::weighted(0.65),
                ),
                0..32,
            )
            .prop_map(|raw| {
                raw.into_iter()
                    .map(|(kind, p, c, n, is_assert)| {
                        let op = if is_assert {
                            Operation::Assert
                        } else {
                            Operation::Retract
                        };
                        let child = CHILDREN[c];
                        // `PARENTS[0]` is a child of another parent, never
                        // of itself.
                        let parent = if PARENTS[p] == child {
                            PARENTS[1]
                        } else {
                            PARENTS[p]
                        };
                        let (entity, value) = match kind {
                            Kind::Part => (parent, Val::Part(child)),
                            Kind::Link => (parent, Val::Link(child)),
                            Kind::At => (child, Val::At(n)),
                            Kind::Label => (child, Val::Label(format!("l{n}"))),
                        };
                        f(entity, value, op)
                    })
                    .collect()
            })
        }

        type Projection = (Vec<(Id, Node)>, Vec<Id>);
        type State = (RefIndex<Id, Val>, HashMap<Id, Node>);

        fn projection(
            refs: &RefIndex<Id, Val>,
            nodes: &HashMap<Id, Node>,
            parent: Id,
        ) -> Projection {
            let ordered = ordered_children(refs, &parent, nodes, at_key);
            (
                ordered
                    .placed
                    .into_iter()
                    .map(|(e, n)| (*e, n.clone()))
                    .collect(),
                ordered.unplaced.into_iter().copied().collect(),
            )
        }

        fn fold(
            refs: &mut RefIndex<Id, Val>,
            nodes: &mut HashMap<Id, Node>,
            facts: &[Fact<Id, Val, String>],
        ) -> HashSet<Id> {
            aggregate_facts_into_with(
                nodes,
                facts.iter().cloned().inspect(|fact| refs.observe(fact)),
                |_| Node::default(),
            )
        }

        fn same_state(
            a: &RefIndex<Id, Val>,
            b: &RefIndex<Id, Val>,
            nodes_a: &HashMap<Id, Node>,
            nodes_b: &HashMap<Id, Node>,
        ) -> Result<(), TestCaseError> {
            prop_assert_eq!(&a.live, &b.live);
            prop_assert_eq!(&a.by_parent, &b.by_parent);
            prop_assert_eq!(&a.by_child, &b.by_child);
            for child in &CHILDREN {
                prop_assert_eq!(a.owner(child), b.owner(child));
            }
            prop_assert_eq!(
                a.conflicts().collect::<Vec<_>>(),
                b.conflicts().collect::<Vec<_>>()
            );
            let expects = |e: &Id| CHILDREN.contains(e);
            prop_assert_eq!(orphans(a, nodes_a, expects), orphans(b, nodes_b, expects));
            for parent in PARENTS {
                prop_assert_eq!(kids(a, parent), kids(b, parent), "children of {}", parent);
                prop_assert_eq!(
                    projection(a, nodes_a, parent),
                    projection(b, nodes_b, parent),
                    "ordered children of {}",
                    parent
                );
            }
            Ok(())
        }

        /// Fold `facts` whole, then split at every `k` and fold prefix and
        /// suffix: the states must agree, a parent not reported by
        /// [`touched_parents`] must keep its projection, and plain `Link`
        /// refs must not affect the index at all. Returns the whole fold.
        fn check_all_splits(facts: &[Fact<Id, Val, String>]) -> Result<State, TestCaseError> {
            let mut whole_refs = RefIndex::new();
            let mut whole_nodes = HashMap::new();
            fold(&mut whole_refs, &mut whole_nodes, facts);

            // Plain refs never affect owner or children.
            let without_links: Vec<_> = facts
                .iter()
                .filter(|fact| !matches!(fact.value(), Val::Link(_)))
                .cloned()
                .collect();
            let no_link_refs = index(&without_links);
            prop_assert_eq!(&whole_refs.live, &no_link_refs.live);
            prop_assert_eq!(&whole_refs.by_parent, &no_link_refs.by_parent);
            prop_assert_eq!(&whole_refs.by_child, &no_link_refs.by_child);

            for k in 0..=facts.len() {
                let (prefix, suffix) = facts.split_at(k);
                let mut refs = RefIndex::new();
                let mut nodes = HashMap::new();
                fold(&mut refs, &mut nodes, prefix);
                refs.take_changed_parents();
                let before: Vec<Projection> = PARENTS
                    .iter()
                    .map(|p| projection(&refs, &nodes, *p))
                    .collect();

                let touched = fold(&mut refs, &mut nodes, suffix);
                let lifted = touched_parents(&touched, &mut refs);

                same_state(&refs, &whole_refs, &nodes, &whole_nodes)?;
                for (i, parent) in PARENTS.iter().enumerate() {
                    if !lifted.contains(parent) {
                        prop_assert_eq!(
                            &projection(&refs, &nodes, *parent),
                            &before[i],
                            "untouched parent {} changed, k = {}",
                            parent,
                            k
                        );
                    }
                }
            }
            Ok((whole_refs, whole_nodes))
        }

        /// The index and aggregates after folding only `facts[..k]`.
        fn prefix_state(facts: &[Fact<Id, Val, String>], k: usize) -> State {
            let mut refs = RefIndex::new();
            let mut nodes = HashMap::new();
            fold(&mut refs, &mut nodes, &facts[..k]);
            (refs, nodes)
        }

        #[test]
        fn split_fold_conflict_appears_and_resolves() {
            let facts = vec![
                assert(101, Val::At(5)),
                assert(1, Val::Part(101)),
                assert(2, Val::Part(101)),
                retract(2, Val::Part(101)),
            ];
            let (refs, nodes) = check_all_splits(&facts).unwrap();
            assert_eq!(refs.owner(&101), Owner::One(&1));
            assert_eq!(refs.conflicts().count(), 0);
            assert_eq!(
                projection(&refs, &nodes, 1).0,
                vec![(101, nodes[&101].clone())]
            );

            let (mid, mid_nodes) = prefix_state(&facts, 3);
            assert_eq!(mid.owner(&101), Owner::Conflicted(vec![&1, &2]));
            assert_eq!(projection(&mid, &mid_nodes, 1), (vec![], vec![]));
            assert_eq!(projection(&mid, &mid_nodes, 2), (vec![], vec![]));
        }

        #[test]
        fn split_fold_orphan_with_an_aggregate() {
            let facts = vec![
                assert(101, Val::At(5)),
                assert(1, Val::Part(101)),
                assert(102, Val::Label("torn".to_owned())),
                retract(1, Val::Part(101)),
            ];
            let (refs, nodes) = check_all_splits(&facts).unwrap();
            assert!(nodes.contains_key(&101) && nodes.contains_key(&102));
            let expects = |e: &Id| *e > 100;
            assert_eq!(orphans(&refs, &nodes, expects), vec![&101, &102]);
            assert_eq!(projection(&refs, &nodes, 1), (vec![], vec![]));
        }

        #[test]
        fn split_fold_reparent_of_a_child_with_data() {
            let mut facts = vec![
                assert(101, Val::At(5)),
                assert(101, Val::Label("intro".to_owned())),
                assert(1, Val::Part(101)),
            ];
            facts.extend(replace(
                1,
                Val::Part(101),
                2,
                Val::Part(101),
                ts(),
                "test".to_owned(),
            ));
            let (refs, nodes) = check_all_splits(&facts).unwrap();
            assert_eq!(refs.owner(&101), Owner::One(&2));
            assert_eq!(projection(&refs, &nodes, 1), (vec![], vec![]));
            assert_eq!(
                projection(&refs, &nodes, 2),
                (vec![(101, nodes[&101].clone())], vec![])
            );

            let (before, _) = prefix_state(&facts, 3);
            assert_eq!(before.owner(&101), Owner::One(&1));
            // Split right before the replace: both parents are reported.
            let mut refs = before;
            refs.take_changed_parents();
            for fact in &facts[3..] {
                refs.observe(fact);
            }
            assert_eq!(touched_parents(&HashSet::new(), &mut refs), set(&[1, 2]));
        }

        proptest! {
            #[test]
            fn split_fold_equals_whole_fold_and_touched_parents_over_approximates(
                facts in facts_strategy()
            ) {
                check_all_splits(&facts)?;
            }
        }
    }
}
