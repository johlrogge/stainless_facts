//! The machinery every sidecar index shares: the anchor and staleness
//! check, the scan, update and rebuild, and loading, saving and checking
//! the sidecar file.
//!
//! An index kind ([`IndexKind`]) says how a line is classified, how a
//! classified line is added, and what its entries and header look like.
//! [`Sidecar`] does the rest. Nothing here is public: the public index
//! types are newtypes over a `Sidecar`.

use super::{IndexError, InvalidValueReason, Opened, Saved, Staleness, Unusable, Update};
use crate::io::{atomic, lines_at, LineCursor, ReadError};
use crate::StreamPosition;
use serde::de::{self, DeserializeOwned, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value as JsonValue};
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// How many bytes before the end of the indexed part the staleness check
/// hashes.
pub(crate) const ANCHOR_WINDOW: u64 = 4096;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// `stream`'s path with `suffix` appended to its file name.
pub(crate) fn with_suffix(stream: &Path, suffix: &str) -> PathBuf {
    let mut path = stream.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

/// Which existing file [`Sidecar::open_or_build_at`] may replace when it
/// cannot load it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Replace {
    /// Any: the path is the kind's own, next to the stream.
    Any,
    /// Only a file this crate wrote for the kind, even a torn one: the path
    /// is the caller's, and may hold anything.
    Ours,
}

/// `path` made absolute and canonical as far as it exists: a missing file
/// is its canonical parent joined with its name.
fn canonical(path: &Path) -> PathBuf {
    if let Ok(path) = fs::canonicalize(path) {
        return path;
    }
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    match (fs::canonicalize(parent), path.file_name()) {
        (Ok(parent), Some(name)) => parent.join(name),
        _ => std::path::absolute(path).unwrap_or_else(|_| path.to_owned()),
    }
}

/// Whether `a` and `b` name one file: the same canonical path (through
/// symlinks), or, on Unix, the same device and inode (hard links).
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    if canonical(a) == canonical(b) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (fs::metadata(a), fs::metadata(b)) {
            return a.dev() == b.dev() && a.ino() == b.ino();
        }
    }
    false
}

/// Whether the file at `path` is a sidecar of kind `K` as this crate
/// writes it, or a torn one: its bytes and the start every such sidecar
/// has (`{"format":"<format>"`) are one a prefix of the other. An empty
/// file is one. A file that cannot be read is not.
fn written_by_us<K: IndexKind>(path: &Path) -> bool {
    let start = format!(r#"{{"format":"{}""#, K::FORMAT);
    let mut head = Vec::with_capacity(start.len());
    let read = File::open(path).and_then(|file| {
        file.take(start.len() as u64).read_to_end(&mut head)?;
        Ok(())
    });
    match read {
        Ok(()) => start.as_bytes().starts_with(&head),
        // Gone since: nothing to replace.
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// FNV-1a, 64 bit.
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET_BASIS, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

/// A fingerprint of the bytes `[end - len, end)` of the stream, where `len`
/// is `min(end, 4096)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Anchor {
    len: u64,
    fnv1a64: u64,
}

impl Anchor {
    /// The anchor of an empty prefix.
    const EMPTY: Self = Self {
        len: 0,
        fnv1a64: FNV_OFFSET_BASIS,
    };

    /// The anchor of `file` at `end`. Fails with
    /// [`io::ErrorKind::UnexpectedEof`] if the file is shorter than `end`.
    fn read(mut file: &File, end: u64) -> io::Result<Self> {
        let len = end.min(ANCHOR_WINDOW);
        let mut window = vec![0; len as usize];
        file.seek(SeekFrom::Start(end - len))?;
        file.read_exact(&mut window)?;
        Ok(Self {
            len,
            fnv1a64: fnv1a64(&window),
        })
    }
}

/// How an index kind classifies one non-blank line.
pub(crate) enum Class<L> {
    /// The line is added to the entries, as `L`.
    Indexed(L),
    /// The line is understood but not this index's business.
    Irrelevant,
    /// The line cannot be classified; its position is recorded in
    /// `skipped` and re-checked after a load.
    Skipped,
    /// The line is this index's business but cannot be placed (a value
    /// with no serialized tag): the scan fails with
    /// [`IndexError::UnindexableLine`].
    Unindexable(InvalidValueReason),
}

/// One kind of sidecar index. Implemented by the type of the index's
/// entries, so a [`Sidecar`] holds its entries directly and needs no
/// bounds of its own.
///
/// The entries may carry the kind's runtime configuration (the value
/// index's opted-in tags): every hook that depends on it takes `&self`,
/// and [`emptied`](Self::emptied) carries it over to a fresh index.
pub(crate) trait IndexKind: Serialize + Sized {
    /// The sidecar's `format` field.
    const FORMAT: &'static str;
    /// The sidecar format version this crate writes and reads.
    const VERSION: u64;

    /// Appended to the stream's path to name the sidecar.
    const SUFFIX: &'static str;

    /// The kind's own header fields, written after `version` (flattened).
    type Header: Serialize;
    /// The `entries` field as read, before [`restored`](Self::restored).
    type Stored: DeserializeOwned;
    /// What [`classify`](Self::classify) extracts from an indexed line.
    type Line;

    /// Empty entries with the same configuration as `self`.
    fn emptied(&self) -> Self;

    /// The header fields this reader writes.
    fn header(&self) -> Self::Header;

    /// Check the kind's header fields of a sidecar whose format and version
    /// already matched.
    fn check_header(&self, header: &Map<String, JsonValue>) -> Result<(), IndexError>;

    /// The entries from their stored form, with the configuration of
    /// `self`, rejecting duplicates.
    fn restored(&self, stored: Self::Stored) -> Result<Self, IndexError>;

    /// Classify one non-blank line. Pure: the scan classifies every line
    /// first and applies them only once the scan succeeded.
    fn classify(&self, line: &[u8]) -> Class<Self::Line>;

    /// Add the line at `at`, in log order.
    fn apply(&mut self, at: StreamPosition, line: Self::Line);

    /// Check the entries on their own against `end`, naming the first
    /// failed check, and return every position they list. The generic
    /// checks (count, skipped, anchor) follow.
    fn check_entries(&self, end: StreamPosition) -> Result<HashSet<StreamPosition>, &'static str>;

    /// Check the sidecar's `indexed` count against the positions
    /// [`check_entries`](Self::check_entries) returned. By default an index
    /// lists every line it indexed, so the two must be equal; a kind that
    /// lists only some of its lines (a projection lists its unknown
    /// attributes only) checks what it can.
    fn check_count(indexed: u64, positions: &HashSet<StreamPosition>) -> Result<(), &'static str> {
        if indexed != positions.len() as u64 {
            return Err("indexed does not match the number of positions");
        }
        Ok(())
    }

    /// Why the index is stale when the skipped line at `at` now
    /// classifies as something other than [`Class::Skipped`], or the line
    /// at an [`unknown_positions`](Self::unknown_positions) position no
    /// longer reads as unknown.
    fn rechecked(at: StreamPosition) -> Staleness;

    /// Positions of lines the kind read as an attribute the value type
    /// does not know, ascending: re-checked after a load, like the skipped
    /// lines, so that a value type that learned the attribute rebuilds the
    /// index. None by default.
    fn unknown_positions(&self) -> &[StreamPosition] {
        &[]
    }

    /// Whether `line`, at one of the
    /// [`unknown_positions`](Self::unknown_positions), still reads as an
    /// attribute the value type does not know.
    fn still_unknown(&self, _line: &[u8]) -> bool {
        true
    }

    /// Positions of lines the kind read as a known value under another tag
    /// than the line's own `t` (an alias, or a catch-all variant such as
    /// `#[serde(other)]`), ascending: re-checked after a load, like the
    /// unknown ones, so that a value type that learned the line's own
    /// attribute rebuilds the index. None by default.
    fn retagged_positions(&self) -> &[StreamPosition] {
        &[]
    }

    /// Whether `line`, at one of the
    /// [`retagged_positions`](Self::retagged_positions), still reads as a
    /// known value under another tag than its own.
    fn still_retagged(&self, _line: &[u8]) -> bool {
        true
    }
}

/// A sidecar index of kind `K`: its entries plus what every kind keeps.
///
/// Two sidecars are equal when they have the same entries, end, anchor,
/// count and skipped lines.
#[derive(Clone)]
pub(crate) struct Sidecar<K> {
    pub(super) entries: K,
    /// Just past the last complete line scanned.
    pub(super) end: StreamPosition,
    pub(super) anchor: Anchor,
    /// The number of lines indexed.
    pub(super) indexed: u64,
    pub(super) skipped: Vec<StreamPosition>,
    /// Whether the skipped lines are known to still be skipped. Set after a
    /// scan; cleared when the index comes from elsewhere and the reader's
    /// types may have changed.
    pub(super) skipped_verified: bool,
}

impl<K: PartialEq> PartialEq for Sidecar<K> {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
            && self.end == other.end
            && self.anchor == other.anchor
            && self.indexed == other.indexed
            && self.skipped == other.skipped
    }
}

impl<K: Eq> Eq for Sidecar<K> {}

/// The sidecar as written: borrowed from the index.
#[derive(Serialize)]
struct SidecarOut<'a, H, K> {
    format: &'static str,
    version: u64,
    #[serde(flatten)]
    header: H,
    end: StreamPosition,
    anchor: Anchor,
    indexed: u64,
    skipped: &'a [StreamPosition],
    entries: &'a K,
}

/// The sidecar fields read once the header has been checked. Other fields
/// are ignored.
#[derive(Deserialize)]
struct SidecarIn<S> {
    end: StreamPosition,
    anchor: Anchor,
    indexed: u64,
    skipped: Vec<StreamPosition>,
    entries: S,
}

/// The top-level fields of a sidecar other than `entries` and `skipped`,
/// which are skipped unparsed, or `None` if the sidecar is JSON but not an
/// object.
///
/// The header is read on its own, rather than by parsing the whole sidecar
/// into a [`JsonValue`], because without serde_json's `arbitrary_precision`
/// a `JsonValue` turns an integer wider than 64 bits into a float. The
/// entries are then decoded straight from the bytes, so such an integer in
/// an entity or a value still decodes.
struct HeaderFields(Option<Map<String, JsonValue>>);

impl<'de> Deserialize<'de> for HeaderFields {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(HeaderVisitor)
    }
}

struct HeaderVisitor;

impl<'de> Visitor<'de> for HeaderVisitor {
    type Value = HeaderFields;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<HeaderFields, A::Error> {
        let mut header = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if key == "entries" || key == "skipped" {
                map.next_value::<IgnoredAny>()?;
            } else {
                let value = map.next_value::<JsonValue>()?;
                header.insert(key, value);
            }
        }
        Ok(HeaderFields(Some(header)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<HeaderFields, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(HeaderFields(None))
    }

    fn visit_unit<E: de::Error>(self) -> Result<HeaderFields, E> {
        Ok(HeaderFields(None))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<HeaderFields, E> {
        Ok(HeaderFields(None))
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<HeaderFields, E> {
        Ok(HeaderFields(None))
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<HeaderFields, E> {
        Ok(HeaderFields(None))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<HeaderFields, E> {
        Ok(HeaderFields(None))
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<HeaderFields, E> {
        Ok(HeaderFields(None))
    }
}

/// Check the header field `entity_type`: [`IndexError::NotAnIndex`] if it
/// is missing or not a string, [`IndexError::EntityTypeMismatch`] if it is
/// not `E`'s [`type_name`](std::any::type_name).
pub(crate) fn check_entity_type<E>(header: &Map<String, JsonValue>) -> Result<(), IndexError> {
    let expected = std::any::type_name::<E>();
    let found = header
        .get("entity_type")
        .and_then(JsonValue::as_str)
        .ok_or(IndexError::NotAnIndex)?;
    if found != expected {
        return Err(IndexError::EntityTypeMismatch {
            found: found.to_owned(),
            expected: expected.to_owned(),
        });
    }
    Ok(())
}

/// Check that the header field `field` is `expected`. A missing field is
/// [`IndexError::NotAnIndex`], another value [`IndexError::HeaderMismatch`].
pub(crate) fn check_field(
    header: &Map<String, JsonValue>,
    field: &'static str,
    expected: JsonValue,
) -> Result<(), IndexError> {
    let found = header.get(field).ok_or(IndexError::NotAnIndex)?;
    if *found == expected {
        return Ok(());
    }
    let text = |value: &JsonValue| match (value, &expected) {
        (JsonValue::String(s), JsonValue::String(_)) => s.clone(),
        _ => value.to_string(),
    };
    Err(IndexError::HeaderMismatch {
        field,
        found: text(found),
        expected: text(&expected),
    })
}

/// Check the sidecar header: a JSON object (`None` if the sidecar is not
/// one) with `K`'s format, version and kind-specific fields, as `kind`
/// expects them.
fn check_header<K: IndexKind>(
    kind: &K,
    header: Option<&Map<String, JsonValue>>,
) -> Result<(), IndexError> {
    let header = header.ok_or(IndexError::NotAnIndex)?;
    if header.get("format").and_then(JsonValue::as_str) != Some(K::FORMAT) {
        return Err(IndexError::NotAnIndex);
    }
    let version = header
        .get("version")
        .and_then(JsonValue::as_u64)
        .ok_or(IndexError::NotAnIndex)?;
    if version != K::VERSION {
        return Err(IndexError::UnsupportedVersion {
            found: version,
            expected: K::VERSION,
        });
    }
    kind.check_header(header)
}

/// Open `path`, treating a missing file as an empty stream (`None`).
pub(crate) fn open_stream(path: &Path) -> io::Result<(Option<File>, u64)> {
    match File::open(path) {
        Ok(file) => {
            let len = file.metadata()?.len();
            Ok((Some(file), len))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((None, 0)),
        Err(e) => Err(e),
    }
}

/// Read the lines at `positions`, each through `verify`, which returns
/// `Ok(None)` if the line no longer belongs where the index lists it. Such
/// a line, or a position that is no longer the start of a line, fails the
/// whole read with [`Staleness::Moved`]. Other inner errors are
/// `verify`'s.
// The nested result is the point: outer for the stream, inner per line.
#[allow(clippy::type_complexity)]
pub(crate) fn read_verified<T>(
    reader: &mut BufReader<File>,
    positions: &[StreamPosition],
    verify: impl FnMut(&[u8]) -> Result<Option<T>, ReadError>,
) -> Result<Vec<Result<T, ReadError>>, IndexError> {
    let items = lines_at(reader, positions, verify)?;
    positions
        .iter()
        .zip(items)
        .map(|(&at, item)| match item {
            Ok(Some(found)) => Ok(Ok(found)),
            Ok(None) | Err(ReadError::InvalidPosition(_)) => {
                Err(IndexError::Stale(Staleness::Moved { at }))
            }
            Err(e) => Ok(Err(e)),
        })
        .collect()
}

impl<K: IndexKind> Sidecar<K> {
    /// An index of nothing, with `entries`, which must be empty.
    pub(super) fn empty(entries: K) -> Self {
        Self {
            entries,
            end: StreamPosition::START,
            anchor: Anchor::EMPTY,
            indexed: 0,
            skipped: Vec::new(),
            skipped_verified: true,
        }
    }

    /// Index the whole stream at `stream` into `entries`, which must be
    /// empty; a missing stream is empty.
    pub(super) fn build(stream: &Path, entries: K) -> Result<Self, IndexError> {
        let mut index = Self::empty(entries);
        let _ = index.update(stream)?;
        Ok(index)
    }

    /// `stream`'s path with [`IndexKind::SUFFIX`] appended.
    pub(super) fn sidecar_path(stream: &Path) -> PathBuf {
        with_suffix(stream, K::SUFFIX)
    }

    /// Load a sidecar as `kind` (empty entries with the expected
    /// configuration) expects it: header, then fields, then the kind's
    /// entries (duplicates), then consistency.
    pub(super) fn load(sidecar: &Path, kind: &K) -> Result<Self, IndexError> {
        let bytes = fs::read(sidecar)?;
        // The whole sidecar is parsed here, so invalid JSON fails first.
        let HeaderFields(header) = serde_json::from_slice(&bytes)?;
        check_header(kind, header.as_ref())?;
        let stored: SidecarIn<K::Stored> = serde_json::from_slice(&bytes)?;
        let index = Self {
            entries: kind.restored(stored.entries)?,
            end: stored.end,
            anchor: stored.anchor,
            indexed: stored.indexed,
            skipped: stored.skipped,
            skipped_verified: false,
        };
        index
            .check_consistency()
            .map_err(IndexError::Inconsistent)?;
        Ok(index)
    }

    /// Check that the fields agree with each other, naming the first
    /// failed check.
    fn check_consistency(&self) -> Result<(), &'static str> {
        let end = self.end;
        let indexed = self.entries.check_entries(end)?;
        K::check_count(self.indexed, &indexed)?;
        if !self.skipped.windows(2).all(|w| w[0] < w[1]) {
            return Err("skipped not strictly ascending");
        }
        if self.skipped.last().is_some_and(|&last| last >= end) {
            return Err("skipped position at or past end");
        }
        if self.skipped.iter().any(|p| indexed.contains(p)) {
            return Err("skipped position is also indexed");
        }
        if self.anchor.len != end.offset().min(ANCHOR_WINDOW) {
            return Err("anchor length is not min(end, 4096)");
        }
        Ok(())
    }

    /// Save to `sidecar`, replacing it atomically.
    pub(super) fn save(&self, sidecar: &Path) -> Result<(), IndexError> {
        let bytes = self.sidecar_bytes()?;
        atomic::write_atomically(sidecar, "", |file| file.write_all(&bytes), false)?;
        Ok(())
    }

    /// The sidecar's bytes, as [`save`](Self::save) writes them.
    pub(super) fn sidecar_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(&SidecarOut {
            format: K::FORMAT,
            version: K::VERSION,
            header: self.entries.header(),
            end: self.end,
            anchor: self.anchor,
            indexed: self.indexed,
            skipped: &self.skipped,
            entries: &self.entries,
        })
    }

    /// Load the sidecar of `stream` as `kind` (empty entries with the
    /// expected configuration) expects it and update it, or build into
    /// `kind` if it is missing or unusable; save if the index changed and
    /// the stream exists.
    pub(super) fn open_or_build(stream: &Path, kind: K) -> Result<(Self, Opened), IndexError> {
        Self::open_or_build_at(stream, &Self::sidecar_path(stream), kind, Replace::Any)
    }

    /// [`open_or_build`](Self::open_or_build) with the sidecar at
    /// `sidecar`, which `replace` says whether it may replace.
    ///
    /// Fails with [`IndexError::SidecarIsStream`], before reading anything,
    /// if `sidecar` is the stream itself.
    pub(super) fn open_or_build_at(
        stream: &Path,
        sidecar: &Path,
        kind: K,
        replace: Replace,
    ) -> Result<(Self, Opened), IndexError> {
        if same_file(stream, sidecar) {
            return Err(IndexError::SidecarIsStream {
                path: sidecar.to_owned(),
            });
        }
        let (index, loaded) = match Self::load(sidecar, &kind) {
            Ok(mut index) => {
                let update = index.update(stream)?;
                (index, Ok(update))
            }
            Err(e) => {
                let unusable = match e {
                    IndexError::Io(e) if e.kind() == io::ErrorKind::NotFound => Unusable::Missing,
                    e => Unusable::Unreadable(e),
                };
                (Self::build(stream, kind)?, Err(unusable))
            }
        };
        let changed = loaded.as_ref().map_or(true, Update::changed);
        // A sidecar that loaded, or is missing, is not someone else's file.
        let foreign = replace == Replace::Ours
            && matches!(loaded, Err(Unusable::Unreadable(_)))
            && !written_by_us::<K>(sidecar);
        let save = if !changed {
            Saved::NotNeeded
        } else if foreign {
            Saved::Failed(IndexError::ForeignFile {
                path: sidecar.to_owned(),
            })
        } else {
            match stream.try_exists() {
                Ok(false) => Saved::Skipped,
                Ok(true) => match index.save(sidecar) {
                    Ok(()) => Saved::Written,
                    Err(e) => Saved::Failed(e),
                },
                Err(e) => Saved::Failed(IndexError::Io(e)),
            }
        };
        let opened = match loaded {
            Ok(update) => Opened::Updated { update, save },
            Err(reason) => Opened::Built { reason, save },
        };
        Ok((index, opened))
    }

    /// Bring the index up to date with `stream`, in memory. Nothing changes
    /// on error.
    pub(super) fn update(&mut self, stream: &Path) -> Result<Update, IndexError> {
        let (file, len) = open_stream(stream)?;
        let mut reason = self.staleness(file.as_ref(), len)?;
        if reason.is_none() && !self.skipped_verified {
            if let Some(file) = &file {
                reason = self.recheck_skipped(file)?;
            }
        }
        self.finish_update(stream, file, len, reason)
    }

    /// The rest of [`update`](Self::update) once the stream at `stream` was
    /// opened as `file` (`None` if missing) with length `len` and checked:
    /// `reason` is why the index is stale, if it is. Rebuilds once if the
    /// scan finds that `end` is no longer a line start.
    pub(super) fn finish_update(
        &mut self,
        stream: &Path,
        file: Option<File>,
        len: u64,
        reason: Option<Staleness>,
    ) -> Result<Update, IndexError> {
        if let Some(reason) = reason {
            return self.rebuild(file, len, reason);
        }
        let end_before = self.end;
        let scanned = match file {
            Some(file) => self.scan(file, len)?,
            None => Some((0, 0)),
        };
        let Some((indexed, skipped)) = scanned else {
            // The stream changed after the check.
            let (file, len) = open_stream(stream)?;
            let end = self.end;
            let reason = if len < end.offset() {
                Staleness::Truncated { end, len }
            } else {
                Staleness::Replaced { end }
            };
            return self.rebuild(file, len, reason);
        };
        self.skipped_verified = true;
        Ok(Update::Extended {
            indexed,
            skipped,
            end_moved: self.end != end_before,
        })
    }

    /// Replace the index with one built from `file` (length `len`), for
    /// `reason`. Nothing changes on error.
    fn rebuild(
        &mut self,
        file: Option<File>,
        len: u64,
        reason: Staleness,
    ) -> Result<Update, IndexError> {
        let mut fresh = Self::empty(self.entries.emptied());
        let (indexed, skipped) = match file {
            // The start is always a line start, so `None` cannot happen.
            Some(file) => fresh.scan(file, len)?.ok_or(IndexError::Stale(reason))?,
            None => (0, 0),
        };
        *self = fresh;
        Ok(Update::Rebuilt {
            reason,
            indexed,
            skipped,
        })
    }

    /// Why the index does not cover a prefix of the stream, if it doesn't.
    /// `file` is the open stream (`None` if missing) and `len` its length.
    pub(super) fn staleness(&self, file: Option<&File>, len: u64) -> io::Result<Option<Staleness>> {
        let end = self.end;
        if len < end.offset() {
            return Ok(Some(Staleness::Truncated { end, len }));
        }
        let Some(file) = file else {
            return Ok(None);
        };
        match Anchor::read(file, end.offset()) {
            Ok(anchor) if anchor == self.anchor => Ok(None),
            Ok(_) => Ok(Some(Staleness::Replaced { end })),
            // Shrank since `len` was taken.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                Ok(Some(Staleness::Replaced { end }))
            }
            Err(e) => Err(e),
        }
    }

    /// Open `stream` for reading and check it still matches the index.
    /// `None` if it is missing (then the index is empty too).
    pub(super) fn open_checked(&self, stream: &Path) -> Result<Option<File>, IndexError> {
        let (file, len) = open_stream(stream)?;
        if let Some(reason) = self.staleness(file.as_ref(), len)? {
            return Err(IndexError::Stale(reason));
        }
        Ok(file)
    }

    /// The first skipped line that no longer classifies as skipped, line at
    /// an unknown position that no longer reads as unknown, or line at a
    /// retagged position that no longer reads as retagged, if any.
    fn recheck_skipped(&self, file: &File) -> io::Result<Option<Staleness>> {
        let mut reader = BufReader::new(file);
        let mut first_changed = |positions: &[StreamPosition], changed: &dyn Fn(&[u8]) -> bool| {
            let changed = lines_at(&mut reader, positions, |line| Ok(changed(line)))?;
            Ok::<_, io::Error>(
                positions
                    .iter()
                    .zip(changed)
                    .find(|(_, changed)| matches!(changed, Ok(true)))
                    .map(|(&at, _)| at),
            )
        };
        let skipped = first_changed(&self.skipped, &|line| {
            !matches!(self.entries.classify(line), Class::Skipped)
        })?;
        let unknown = first_changed(self.entries.unknown_positions(), &|line| {
            !self.entries.still_unknown(line)
        })?;
        let retagged = first_changed(self.entries.retagged_positions(), &|line| {
            !self.entries.still_retagged(line)
        })?;
        Ok(skipped
            .into_iter()
            .chain(unknown)
            .chain(retagged)
            .min()
            .map(K::rechecked))
    }

    /// Add the complete lines from `end` up to (about) `len`. Returns the
    /// number of lines indexed and skipped, or `None` (changing nothing) if
    /// `end` is no longer a line start of `file`.
    ///
    /// Nothing changes on error: the lines are classified first and applied
    /// only after the scan and the new anchor succeeded. A test cannot
    /// inject an error after some lines were read without a faulty
    /// reader, so this is by construction rather than tested.
    fn scan(&mut self, file: File, len: u64) -> Result<Option<(u64, u64)>, IndexError> {
        let mut cursor = match LineCursor::open_at(file, self.end) {
            Ok(cursor) => cursor,
            Err(ReadError::InvalidPosition(_)) => return Ok(None),
            Err(ReadError::Io(e)) => return Err(IndexError::Io(e)),
            Err(ReadError::Deserialization(e)) => return Err(IndexError::Json(e)),
        };

        // Irrelevant lines are not kept: applying them would do nothing.
        let mut lines = Vec::new();
        while cursor.position().offset() < len {
            let Some(line) = cursor.next_line_with_start() else {
                break;
            };
            let (start, line) = line?;
            let at = StreamPosition::from_offset(start);
            match self.entries.classify(line) {
                Class::Irrelevant => {}
                Class::Unindexable(reason) => {
                    return Err(IndexError::UnindexableLine { at, reason });
                }
                class => lines.push((at, class)),
            }
        }
        let end = cursor.position();
        let anchor = if end == self.end {
            self.anchor
        } else {
            Anchor::read(&cursor.into_file(), end.offset())?
        };

        let (mut indexed, mut skipped) = (0, 0);
        for (at, class) in lines {
            match class {
                Class::Indexed(line) => {
                    self.entries.apply(at, line);
                    indexed += 1;
                }
                Class::Irrelevant | Class::Unindexable(_) => {}
                Class::Skipped => {
                    self.skipped.push(at);
                    skipped += 1;
                }
            }
        }
        self.indexed += indexed;
        self.end = end;
        self.anchor = anchor;
        Ok(Some((indexed, skipped)))
    }
}
