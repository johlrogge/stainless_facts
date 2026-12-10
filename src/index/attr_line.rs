//! What the value index (AVET) and the attribute index (AEVT) share
//! (ADR-006): decoding a line exactly as an [`OpenFact`](crate::OpenFact)
//! reader does, the key of a decoded attribute, storing and restoring it,
//! and the header fields that pin the types and the decoding.

use super::sidecar::{check_entity_type, check_field};
use super::{IndexError, InvalidValueReason, Staleness};
use crate::{Attr, Fact, Operation, SchemaVersion, StreamPosition, UnknownAttribute};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value as JsonValue};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

/// The version of how this crate decodes a line for the value and
/// attribute indexes (what [`Fact`] and [`Attr`] accept, and how a value
/// is keyed, stored and restored), recorded in their sidecar headers: bump
/// it on any change that makes a line read differently.
///
/// 2: floats are read correctly rounded (serde_json's `float_roundtrip`).
pub(crate) const DECODE_VERSION: u32 = 2;

/// A JSON text whose [`JsonValue`] round trip the value and attribute
/// indexes record in their headers ([`probe`]), a safety net: it is meant
/// to differ between builds whose serde_json reads or writes numbers or
/// object keys differently (features such as `arbitrary_precision` or
/// `preserve_order`, which a downstream crate can enable through feature
/// unification), so a sidecar written by one is rebuilt by the other. It
/// is not tested under those features here.
const PROBE: &str = concat!(
    r#"{"b":[1.00,-0.0,1E2,15e-8,0.30000000000000004,"#,
    r#"123456789012345678901234567890,1e21,"é\/"],"a":{"y":null,"x":true}}"#,
);

/// The [`PROBE`] read as a [`JsonValue`] and written back by this build.
pub(crate) fn probe() -> String {
    let value: JsonValue = serde_json::from_str(PROBE).expect("the probe is JSON");
    serde_json::to_string(&value).expect("a JSON value serializes")
}

/// A value as the reader decoded it, as the value and attribute indexes
/// key it: equal exactly when the [`Attr`]s are (`Attr`'s own `Eq`).
///
/// A value read from a line keeps the line's raw attribute text, which is
/// what is stored: decoded again as the reader decodes it, it gives
/// exactly the [`Attr`] the reader decoded, which a serialization need
/// not (a field skipped when serializing, a `Serialize` that writes a
/// value otherwise than it reads). The text plays no part in `Eq` or
/// `Hash`.
///
/// The hash is consistent with that `Eq`: a known value hashes as `V`
/// does, an unknown one by its tag and by the structure of its `v`, with
/// numbers hashed by their nearest `f64` (so two unknown values that
/// differ only in how a number is written may share a hash, never break
/// it).
#[derive(Debug, Clone)]
pub(crate) struct Key<V> {
    pub(crate) attr: Attr<V>,
    raw: Option<Box<RawValue>>,
}

impl<V> Key<V> {
    /// The key of `attr`, for a lookup.
    pub(crate) fn of(attr: Attr<V>) -> Self {
        Self { attr, raw: None }
    }

    pub(crate) fn is_known(&self) -> bool {
        matches!(self.attr, Attr::Known(_))
    }
}

impl<V: PartialEq> PartialEq for Key<V> {
    fn eq(&self, other: &Self) -> bool {
        self.attr == other.attr
    }
}

impl<V: Eq> Eq for Key<V> {}

impl<V: Hash> Hash for Key<V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match &self.attr {
            Attr::Known(value) => {
                0u8.hash(state);
                value.hash(state);
            }
            Attr::Unknown(UnknownAttribute { t, v }) => {
                1u8.hash(state);
                t.hash(state);
                hash_json(v, state);
            }
        }
    }
}

/// Hash `value` consistently with [`JsonValue`]'s `Eq`, whatever
/// serde_json's features: object members in key order, numbers by their
/// nearest `f64` with zeros as one.
fn hash_json<H: Hasher>(value: &JsonValue, state: &mut H) {
    match value {
        JsonValue::Null => 0u8.hash(state),
        JsonValue::Bool(b) => {
            1u8.hash(state);
            b.hash(state);
        }
        JsonValue::Number(n) => {
            2u8.hash(state);
            let f = n.as_f64().unwrap_or(f64::INFINITY);
            let f = if f == 0.0 { 0.0 } else { f };
            f.to_bits().hash(state);
        }
        JsonValue::String(s) => {
            3u8.hash(state);
            s.hash(state);
        }
        JsonValue::Array(items) => {
            4u8.hash(state);
            items.len().hash(state);
            for item in items {
                hash_json(item, state);
            }
        }
        JsonValue::Object(members) => {
            5u8.hash(state);
            members.len().hash(state);
            let mut members: Vec<_> = members.iter().collect();
            members.sort_unstable_by(|a, b| a.0.cmp(b.0));
            for (key, value) in members {
                key.hash(state);
                hash_json(value, state);
            }
        }
    }
}

/// A key as stored: the raw attribute text of the line it was first read
/// from.
pub(crate) struct StoredKey<'a, V>(pub(crate) &'a Key<V>);

impl<V: Serialize> Serialize for StoredKey<'_, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0.raw {
            Some(raw) => raw.serialize(serializer),
            // Keys in an index always come from a line; a lookup key is
            // never stored.
            None => self.0.attr.serialize(serializer),
        }
    }
}

/// Restore a stored key under the tag `tag`, decoding its text exactly as
/// a line's attribute is decoded. `Ok(None)` if it is now read differently
/// than when it was stored (a known value that no longer decodes as `V` or
/// no longer serializes under `tag`, or an unknown one that now decodes as
/// `V`): the value type changed, so the sidecar must be rebuilt.
pub(crate) fn restore_key<V>(
    raw: Box<RawValue>,
    known: bool,
    tag: &str,
) -> Result<Option<Key<V>>, IndexError>
where
    V: Serialize + DeserializeOwned,
{
    let attr = Attr::<V>::from_json_str(raw.get());
    match (known, attr) {
        (true, Ok(Attr::Known(value))) => match serialized_tag(&value) {
            Ok(t) if t == tag => Ok(Some(Key {
                attr: Attr::Known(value),
                raw: Some(raw),
            })),
            _ => Ok(None),
        },
        (true, _) | (false, Ok(Attr::Known(_))) => Ok(None),
        (false, Err(_)) => Err(IndexError::Inconsistent(
            "unknown value is not an attribute",
        )),
        (false, Ok(Attr::Unknown(unknown))) if unknown.t != tag => {
            Err(IndexError::Inconsistent("value is not under its tag"))
        }
        (false, Ok(attr)) => Ok(Some(Key {
            attr,
            raw: Some(raw),
        })),
    }
}

/// The load error for a sidecar whose stored value no longer decodes as
/// the value type, at the line `at`: it is rebuilt by `open_or_build`.
pub(crate) fn schema_changed(at: StreamPosition) -> IndexError {
    IndexError::Stale(Staleness::SchemaChanged { at })
}

/// A line as the value and attribute indexes extract it.
pub(crate) struct AttrLine<E, V> {
    pub(crate) entity: E,
    /// The serialized tag of the attribute.
    pub(crate) tag: String,
    pub(crate) key: Key<V>,
    pub(crate) at: DateTime<Utc>,
    pub(crate) op: Operation,
    /// Whether the value is known but its serialized tag is not the line's
    /// own `t` ([`is_retagged`]).
    pub(crate) retagged: bool,
}

/// The `t` of an attribute's raw text as written: the member `t` of an
/// object, or the first element of the sequence form `[t, v]`. `None` if
/// there is none, or it is not a string.
pub(crate) fn raw_tag(raw: &str) -> Option<String> {
    struct RawTag(Option<String>);

    impl<'de> Deserialize<'de> for RawTag {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(RawTagVisitor)
        }
    }

    struct RawTagVisitor;

    impl<'de> serde::de::Visitor<'de> for RawTagVisitor {
        type Value = RawTag;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an attribute")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<RawTag, A::Error> {
            let mut tag = None;
            while let Some(key) = map.next_key::<String>()? {
                if key == "t" && tag.is_none() {
                    tag = map.next_value::<JsonValue>()?.as_str().map(str::to_owned);
                } else {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
            Ok(RawTag(tag))
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<RawTag, A::Error> {
            let tag = seq
                .next_element::<JsonValue>()?
                .and_then(|t| t.as_str().map(str::to_owned));
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(RawTag(tag))
        }
    }

    serde_json::from_str::<RawTag>(raw).ok().and_then(|t| t.0)
}

/// Whether `attr`, decoded from the raw attribute text `raw`, is a known
/// value whose serialized tag (`tag`, `None` if it has none) is not the
/// line's own `t`: read through an alias, or a catch-all variant (such as
/// `#[serde(other)]`) that takes tags the value type does not otherwise
/// know. A value type that learns the line's own attribute reads it
/// differently, so such a line is re-checked after a load, as an unknown
/// one is. An unknown attribute is never retagged.
pub(crate) fn is_retagged<V>(attr: &Attr<V>, tag: Option<&str>, raw: &str) -> bool {
    match attr {
        Attr::Unknown(_) => false,
        Attr::Known(_) => match (tag, raw_tag(raw)) {
            (Some(tag), Some(own)) => tag != own,
            _ => true,
        },
    }
}

/// Why [`decode_line`] gives no line.
pub(crate) enum Undecoded {
    /// The reader rejects the line.
    Rejected,
    /// The reader accepts the line, but its value, known to `V`, has no
    /// serialized tag: a bug in the value type's `Serialize`.
    NoTag(InvalidValueReason),
}

/// Decode `line` exactly as an [`OpenFact<E, V, S>`](crate::OpenFact)
/// reader does, and key its attribute.
///
/// The reader decodes the attribute from its raw text with
/// [`Attr::from_json_str`]; so does this, keeping the text (see [`Key`]).
/// Every element decodes on its own, so the lines accepted are the
/// reader's. A known value is serialized only to learn its tag.
pub(crate) fn decode_line<E, V, S>(line: &[u8]) -> Result<AttrLine<E, V>, Undecoded>
where
    E: DeserializeOwned,
    V: Serialize + DeserializeOwned,
    S: DeserializeOwned,
{
    let fact = Fact::<E, Box<RawValue>, S>::decode_bytes(line).map_err(|_| Undecoded::Rejected)?;
    let (entity, raw, at, _, op) = fact.into_parts();
    let attr = Attr::<V>::from_json_str(raw.get()).map_err(|_| Undecoded::Rejected)?;
    let tag = attr_tag(&attr).map_err(Undecoded::NoTag)?;
    let retagged = is_retagged(&attr, Some(&tag), raw.get());
    Ok(AttrLine {
        entity,
        tag,
        key: Key {
            attr,
            raw: Some(raw),
        },
        at,
        op,
        retagged,
    })
}

/// Check the retagged positions of an index on their own: strictly
/// ascending, before `end`, and apart from the `unknown` ones (a retagged
/// value is known).
pub(crate) fn check_retagged(
    retagged: &[StreamPosition],
    unknown: &HashSet<StreamPosition>,
    end: StreamPosition,
) -> Result<(), &'static str> {
    if !retagged.windows(2).all(|w| w[0] < w[1]) {
        return Err("retagged positions not strictly ascending");
    }
    if retagged.last().is_some_and(|&last| last >= end) {
        return Err("retagged position at or past end");
    }
    if retagged.iter().any(|p| unknown.contains(p)) {
        return Err("retagged position is also unknown");
    }
    Ok(())
}

/// Whether `line` reads as a known value with no serialized tag, or under
/// another tag than its own ([`is_retagged`]): what a retagged position
/// of the value and attribute indexes must still read as after a load.
pub(crate) fn still_retagged<E, V, S>(line: &[u8]) -> bool
where
    E: DeserializeOwned,
    V: Serialize + DeserializeOwned,
    S: DeserializeOwned,
{
    match decode_line::<E, V, S>(line) {
        Ok(line) => line.retagged,
        Err(Undecoded::NoTag(_)) => true,
        Err(Undecoded::Rejected) => false,
    }
}

/// The `t` of a serialized value.
#[derive(Deserialize)]
struct Tag {
    t: String,
}

/// The serialized tag of `value`: the `t` of the object it serializes to.
pub(crate) fn serialized_tag<V: Serialize>(value: &V) -> Result<String, InvalidValueReason> {
    let json = serde_json::to_string(value).map_err(|_| InvalidValueReason::NotJson)?;
    if !json.starts_with('{') {
        return Err(InvalidValueReason::NotAnAttribute);
    }
    let Tag { t } = serde_json::from_str(&json).map_err(|_| InvalidValueReason::NotAnAttribute)?;
    Ok(t)
}

/// The serialized tag of `attr`.
pub(crate) fn attr_tag<V: Serialize>(attr: &Attr<V>) -> Result<String, InvalidValueReason> {
    match attr {
        Attr::Known(value) => serialized_tag(value),
        Attr::Unknown(unknown) => Ok(unknown.t.clone()),
    }
}

/// The attribute a line with the attribute `{"t": tag, "v": payload}`
/// has, `payload` as serde_json serializes it: decoded as [`Attr<V>`]
/// exactly as a line is.
pub(crate) fn payload_attr<V, T>(tag: &str, payload: &T) -> Result<Attr<V>, InvalidValueReason>
where
    V: DeserializeOwned,
    T: Serialize + ?Sized,
{
    let payload = serde_json::to_string(payload).map_err(|_| InvalidValueReason::NotJson)?;
    let tag = serde_json::to_string(tag).map_err(|_| InvalidValueReason::NotJson)?;
    let text = format!(r#"{{"t":{tag},"v":{payload}}}"#);
    Attr::<V>::from_json_str(&text).map_err(|_| InvalidValueReason::NotAnAttribute)
}

/// The header fields that pin what the value and attribute indexes decode
/// with: the entity, value and provenance types and the value type's
/// schema version.
#[derive(Serialize)]
pub(crate) struct TypeFields {
    entity_type: &'static str,
    value_type: &'static str,
    source_type: &'static str,
    schema_version: u32,
}

impl TypeFields {
    pub(crate) fn current<E, V: SchemaVersion, S>() -> Self {
        Self {
            entity_type: std::any::type_name::<E>(),
            value_type: std::any::type_name::<V>(),
            source_type: std::any::type_name::<S>(),
            schema_version: V::SCHEMA_VERSION,
        }
    }

    /// Check a sidecar's type fields: the entity type as for the entity
    /// index ([`IndexError::EntityTypeMismatch`]), then the others
    /// ([`IndexError::HeaderMismatch`], or [`IndexError::NotAnIndex`] if
    /// missing).
    pub(crate) fn check<E, V: SchemaVersion, S>(
        header: &Map<String, JsonValue>,
    ) -> Result<(), IndexError> {
        check_entity_type::<E>(header)?;
        check_field(header, "value_type", std::any::type_name::<V>().into())?;
        check_field(header, "source_type", std::any::type_name::<S>().into())?;
        check_field(header, "schema_version", V::SCHEMA_VERSION.into())
    }
}

/// The header fields that pin how this build decodes: [`DECODE_VERSION`]
/// and the [`probe`].
#[derive(Serialize)]
pub(crate) struct DecodeFields {
    decode_version: u32,
    probe: String,
}

impl DecodeFields {
    /// The fields this build writes.
    pub(crate) fn current() -> Self {
        Self {
            decode_version: DECODE_VERSION,
            probe: probe(),
        }
    }

    /// Check a sidecar's `decode_version` and `probe` against this build's.
    pub(crate) fn check(header: &Map<String, JsonValue>) -> Result<(), IndexError> {
        check_field(header, "decode_version", DECODE_VERSION.into())?;
        check_field(header, "probe", probe().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;

    fn hash_of(value: &JsonValue) -> u64 {
        let mut hasher = DefaultHasher::new();
        hash_json(value, &mut hasher);
        hasher.finish()
    }

    #[test]
    fn the_probe_is_pinned() {
        assert_eq!(
            probe(),
            concat!(
                r#"{"a":{"x":true,"y":null},"b":[1.0,-0.0,100.0,1.5e-7,0.30000000000000004,"#,
                r#"1.2345678901234568e29,1e21,"é/"]}"#
            )
        );
    }

    proptest::proptest! {
        /// Equal JSON values hash equally, whatever their spelling.
        #[test]
        fn equal_json_values_hash_equally(
            a in proptest::sample::select(vec![
                "1", "1.0", "1.00", "1e0", "-0", "-0.0", "0", "0.0",
                r#"{"a":1,"b":[2.5,"x"]}"#, r#"{"b":[2.50,"x"],"a":1}"#,
                "18446744073709551615", "1.8446744073709552e19", "null", "[]", "{}",
            ]),
            b in proptest::sample::select(vec![
                "1", "1.0", "1.00", "1e0", "-0", "-0.0", "0", "0.0",
                r#"{"a":1,"b":[2.5,"x"]}"#, r#"{"b":[2.50,"x"],"a":1}"#,
                "18446744073709551615", "1.8446744073709552e19", "null", "[]", "{}",
            ]),
        ) {
            let a: JsonValue = serde_json::from_str(a).unwrap();
            let b: JsonValue = serde_json::from_str(b).unwrap();
            if a == b {
                proptest::prop_assert_eq!(hash_of(&a), hash_of(&b));
            }
        }
    }
}
