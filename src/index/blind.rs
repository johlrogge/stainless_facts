//! What the V-blind indexes (AVET and AEVT, ADR-006) share: decoding a
//! line without the value type, the attribute kept as raw text and its
//! `v` canonicalised, and the header fields that pin the canonical
//! encoding.

use super::canon;
use super::sidecar::check_field;
use super::IndexError;
use crate::Operation;
use chrono::{DateTime, Utc};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value as JsonValue};

/// A line as a V-blind index decodes it: the entity, the attribute as raw
/// JSON text, the timestamp (decoded only to check it), the line's
/// provenance (skipped unparsed) and the operation.
#[derive(Deserialize)]
struct BlindLineIn<E>(
    E,
    Box<RawValue>,
    #[expect(dead_code, reason = "decoded only to check it")] DateTime<Utc>,
    IgnoredAny,
    Operation,
);

/// What a V-blind index extracts from a line it indexes.
pub(crate) struct BlindLine<E> {
    pub(super) entity: E,
    pub(super) tag: String,
    /// The canonical JSON of the attribute's `v`.
    pub(super) key: String,
    pub(super) op: Operation,
}

/// Decode `line` whole (entity, attribute, timestamp and operation, not
/// the provenance) and canonicalise the attribute's `v`, other keys of the
/// attribute ignored; `None` if any of it fails.
pub(crate) fn decode_line<E: DeserializeOwned>(line: &[u8]) -> Option<BlindLine<E>> {
    let BlindLineIn::<E>(entity, attr, _, _, op) =
        serde_json::from_slice(line.trim_ascii()).ok()?;
    let (tag, key) = canon::attribute(attr.get()).ok()?;
    Some(BlindLine {
        entity,
        tag,
        key,
        op,
    })
}

/// The canonical JSON `key` as a raw JSON value.
pub(crate) fn raw(key: String) -> Box<RawValue> {
    RawValue::from_string(key).expect("a canonical value is JSON")
}

/// The header fields that pin the canonical encoding: its version and, as
/// a safety net, the canonical form of fixed samples. Flattened into a
/// V-blind index's header, after its other fields.
#[derive(Serialize)]
pub(crate) struct CanonFields {
    canon_version: u64,
    canon: String,
}

impl CanonFields {
    /// The fields this build writes.
    pub(crate) fn current() -> Self {
        Self {
            canon_version: canon::CANON_VERSION,
            canon: canon::probe(),
        }
    }

    /// Check a sidecar's `canon_version` and `canon` against this build's
    /// ([`IndexError::HeaderMismatch`], or [`IndexError::NotAnIndex`] if
    /// missing).
    pub(crate) fn check(header: &Map<String, JsonValue>) -> Result<(), IndexError> {
        check_field(header, "canon_version", canon::CANON_VERSION.into())?;
        check_field(header, "canon", canon::probe().into())
    }
}
