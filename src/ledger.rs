//! The per-entity ledger: every distinct value seen on one entity, and the
//! live ones under the ADR-001 rule. Crate-internal, shared by prune and
//! entity folding.
//!
//! Values are grouped by `Attr<V>` equality; a value's index in first-seen
//! order is its group id, and the [`LiveSet`] holds the live group ids. So
//! the set needs no bound on `V`, and callers can keep per-group data of
//! their own in a parallel vector.

use crate::live::{Asserted, Live, LiveSet, Retracted, Stamp};
use crate::{Attr, UnknownAttribute};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// A value borrowed from a [`Fact`](crate::Fact) or an
/// [`OpenFact`](crate::OpenFact), matched against a ledger's values without
/// cloning it first.
pub(crate) enum AttrRef<'a, V> {
    Known(&'a V),
    Unknown(&'a UnknownAttribute),
}

impl<V> Clone for AttrRef<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V> Copy for AttrRef<'_, V> {}

impl<'a, V> From<&'a Attr<V>> for AttrRef<'a, V> {
    fn from(attr: &'a Attr<V>) -> Self {
        match attr {
            Attr::Known(value) => AttrRef::Known(value),
            Attr::Unknown(unknown) => AttrRef::Unknown(unknown),
        }
    }
}

impl<V: Eq + Clone> AttrRef<'_, V> {
    /// Whether `attr` is equal to this value.
    pub(crate) fn matches(self, attr: &Attr<V>) -> bool {
        match (self, attr) {
            (AttrRef::Known(a), Attr::Known(b)) => a == b,
            (AttrRef::Unknown(a), Attr::Unknown(b)) => a == b,
            _ => false,
        }
    }

    /// An owned copy of this value.
    pub(crate) fn to_attr(self) -> Attr<V> {
        match self {
            AttrRef::Known(v) => Attr::Known(v.clone()),
            AttrRef::Unknown(u) => Attr::Unknown(u.clone()),
        }
    }
}

/// The folded state of one entity: its distinct values, and the live ones
/// by index into `values`.
///
/// It is plain data, `Serialize` and `Deserialize`, so it can be part of a
/// checkpoint; deserializing does not validate it. See [`stored_values`]
/// for how the values are stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "V: Serialize, S: Serialize",
    deserialize = "V: DeserializeOwned, S: Deserialize<'de>"
))]
pub(crate) struct Ledger<V, S> {
    /// Every distinct value seen on the entity, in first-seen order. A
    /// value's index is its group id.
    #[serde(with = "stored_values")]
    values: Vec<Attr<V>>,
    /// The live group ids, under the ADR-001 rule.
    live: LiveSet<usize, S>,
}

/// How a ledger stores its values, so that each reads back as what it was.
///
/// A known value is stored as `V` serializes it, as before. An unknown
/// attribute is stored as `{"unknown": {"t": .., "v": ..}}`: stored plainly
/// (`{"t": .., "v": ..}`, as before 0.7) it would read back as a known
/// value whenever `V` decodes its JSON, though the reader had not decoded
/// it as one (a `v` with a duplicate key, say). A value of `V` is never in
/// the tagged form: the serialization contract has `V` write an object
/// with a `t`.
///
/// Reading accepts both forms: the tagged form is an unknown attribute,
/// and a plain value is read as an [`Attr`] is (a value of `V` if it
/// decodes, else unknown), so checkpoints written before still load, as
/// they did. JSON only, as [`Attr`] is.
mod stored_values {
    use crate::{Attr, UnknownAttribute};
    use serde::de::{DeserializeOwned, Error as _};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::value::RawValue;

    /// One value as stored.
    #[derive(Serialize)]
    #[serde(untagged)]
    enum StoredRef<'a, V> {
        Known(&'a V),
        Unknown { unknown: &'a UnknownAttribute },
    }

    /// The tagged form of an unknown attribute.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TaggedUnknown {
        unknown: UnknownAttribute,
    }

    pub(super) fn serialize<V: Serialize, Ser: Serializer>(
        values: &[Attr<V>],
        serializer: Ser,
    ) -> Result<Ser::Ok, Ser::Error> {
        serializer.collect_seq(values.iter().map(|value| match value {
            Attr::Known(known) => StoredRef::Known(known),
            Attr::Unknown(unknown) => StoredRef::Unknown { unknown },
        }))
    }

    pub(super) fn deserialize<'de, V: DeserializeOwned, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Attr<V>>, D::Error> {
        // Raw text, as for `Attr`: a `serde_json::Value` would lose
        // integers wider than 64 bits before `V` sees them.
        let raw = Vec::<Box<RawValue>>::deserialize(deserializer)?;
        raw.iter()
            .map(|raw| read(raw.get()).map_err(D::Error::custom))
            .collect()
    }

    /// One stored value, in either form.
    pub(super) fn read<V: DeserializeOwned>(raw: &str) -> serde_json::Result<Attr<V>> {
        if let Ok(TaggedUnknown { unknown }) = serde_json::from_str(raw) {
            return Ok(Attr::Unknown(unknown));
        }
        Attr::from_json_str(raw)
    }
}

impl<V, S> Default for Ledger<V, S> {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            live: LiveSet::new(),
        }
    }
}

impl<V, S> Ledger<V, S> {
    /// An empty ledger.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Every distinct value seen, by group id.
    pub(crate) fn values(&self) -> &[Attr<V>] {
        &self.values
    }

    /// The live group ids.
    pub(crate) fn live(&self) -> &LiveSet<usize, S> {
        &self.live
    }

    /// The value of a live entry of [`live`](Self::live).
    pub(crate) fn value_of(&self, live: &Live<usize, S>) -> &Attr<V> {
        &self.values[live.value]
    }

    /// The group id of the first value `matches` accepts, adding the value
    /// `make` builds if there is none. Also returns whether it was added.
    pub(crate) fn group_or_insert(
        &mut self,
        matches: impl FnMut(&Attr<V>) -> bool,
        make: impl FnOnce() -> Attr<V>,
    ) -> (usize, bool) {
        match self.values.iter().position(matches) {
            Some(group) => (group, false),
            None => {
                self.values.push(make());
                (self.values.len() - 1, true)
            }
        }
    }

    /// The group id of the first value `matches` accepts, if any.
    pub(crate) fn group_of(&self, matches: impl FnMut(&Attr<V>) -> bool) -> Option<usize> {
        self.values.iter().position(matches)
    }

    /// Assert the value of `group`; see [`LiveSet::assert`].
    pub(crate) fn assert(&mut self, group: usize, at: DateTime<Utc>, source: S) -> Asserted {
        self.live.assert(group, at, source)
    }

    /// Assert the value of `group` with a caller-supplied `stamp`; see
    /// `LiveSet::assert_stamped` for what the caller guarantees.
    ///
    /// Use either this or [`assert`](Self::assert) on one ledger, not both:
    /// with stamps from a shared counter, the set's own counter only tracks
    /// the last supplied `seq`, so comparing a stamp to it says nothing
    /// about whether this assert refreshed `last`.
    pub(crate) fn assert_stamped(&mut self, group: usize, stamp: Stamp, source: S) -> Asserted {
        self.live.assert_stamped(group, stamp, source)
    }

    /// Retract the value of `group`; see [`LiveSet::retract`].
    pub(crate) fn retract(&mut self, group: usize) -> Retracted<usize, S> {
        self.live.retract(&group)
    }
}

impl<V: Eq, S> Ledger<V, S> {
    /// The live entry of the value equal to `value`, if any.
    pub(crate) fn get(&self, value: &Attr<V>) -> Option<&Live<usize, S>> {
        let group = self.values.iter().position(|v| v == value)?;
        self.live.get(&group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(n: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + n, 0).expect("valid timestamp")
    }

    fn insert(ledger: &mut Ledger<u8, &'static str>, value: u8) -> (usize, bool) {
        let attr = Attr::Known(value);
        ledger.group_or_insert(|v| *v == attr, || attr.clone())
    }

    #[test]
    fn group_ids_are_first_seen_order_and_stable() {
        let mut ledger = Ledger::new();
        assert_eq!(insert(&mut ledger, 7), (0, true));
        assert_eq!(insert(&mut ledger, 3), (1, true));
        assert_eq!(insert(&mut ledger, 7), (0, false));
        assert_eq!(ledger.values(), &[Attr::Known(7), Attr::Known(3)]);
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "t", content = "v")]
    enum Tv {
        Meta { a: u8 },
    }

    fn unknown(t: &str, v: serde_json::Value) -> Attr<Tv> {
        Attr::Unknown(UnknownAttribute { t: t.to_owned(), v })
    }

    /// An unknown attribute whose JSON `Tv` decodes (the reader read it
    /// with a duplicate key) reads back unknown, and a known value is
    /// stored as `Tv` serializes it.
    #[test]
    fn values_read_back_as_they_were() {
        let mut ledger: Ledger<Tv, String> = Ledger::new();
        for value in [
            Attr::Known(Tv::Meta { a: 1 }),
            unknown("Meta", serde_json::json!({"a": 1})),
            unknown("New", serde_json::json!(2)),
        ] {
            let _ = ledger.group_or_insert(|v| *v == value, || value.clone());
        }
        let json = serde_json::to_string(&ledger).unwrap();
        assert_eq!(
            json,
            r#"{"values":[{"t":"Meta","v":{"a":1}},{"unknown":{"t":"Meta","v":{"a":1}}},{"unknown":{"t":"New","v":2}}],"live":{"live":[],"next_seq":0}}"#
        );
        let back: Ledger<Tv, String> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ledger);
    }

    /// A ledger stored before 0.7, with unknown attributes in the plain
    /// form, reads as it did: a value of `Tv` if it decodes, else unknown.
    #[test]
    fn values_in_the_plain_form_read_as_before() {
        let json = r#"{"values":[{"t":"Meta","v":{"a":1}},{"t":"New","v":2}],"live":{"live":[],"next_seq":0}}"#;
        let ledger: Ledger<Tv, String> = serde_json::from_str(json).unwrap();
        assert_eq!(
            ledger.values(),
            &[
                Attr::Known(Tv::Meta { a: 1 }),
                unknown("New", serde_json::json!(2))
            ]
        );
        // Not an attribute in either form.
        assert!(stored_values::read::<Tv>(r#"{"unknown":{"t":"X"},"t":"Y"}"#).is_err());
        assert!(stored_values::read::<Tv>("3").is_err());
    }

    #[test]
    fn liveness_follows_the_set_and_is_found_by_value() {
        let mut ledger = Ledger::new();
        let (seven, _) = insert(&mut ledger, 7);
        let (three, _) = insert(&mut ledger, 3);
        assert_eq!(ledger.assert(seven, t(1), "a"), Asserted::New);
        assert_eq!(ledger.assert(three, t(2), "b"), Asserted::New);
        assert!(matches!(ledger.retract(seven), Retracted::Cancelled(_)));
        assert!(matches!(ledger.retract(seven), Retracted::Absent));

        assert!(ledger.get(&Attr::Known(7)).is_none());
        let live = ledger.get(&Attr::Known(3)).expect("3 is live");
        assert_eq!((ledger.value_of(live), live.source), (&Attr::Known(3), "b"));
        assert_eq!(ledger.live().len(), 1);
        // A value never seen has no group.
        assert!(ledger.get(&Attr::Known(9)).is_none());
    }
}
