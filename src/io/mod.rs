// src/io/mod.rs
//
// Sync I/O with io feature, async I/O with tokio feature

// Atomic file replacement, used by the entity index and by prune.
pub(crate) mod atomic;
mod common;

// Sync I/O - available whenever this module is (io feature)
mod sync;
#[cfg(feature = "index")]
pub(crate) use sync::lines_at;
pub(crate) use sync::LineCursor;
pub use sync::{read_facts_at, read_lines_at, FactStreamReader, FactStreamWriter};

// Rewriting a stream to its live view (ADR-004)
mod prune;
pub use prune::{
    FilePruneReport, LineError, Outcome, PruneError, PruneFile, Unreadable, UnreadableLine,
};

// Async I/O - only with tokio feature
#[cfg(feature = "tokio")]
mod asyncio;

#[cfg(feature = "tokio")]
#[cfg_attr(docsrs, doc(cfg(feature = "tokio")))]
pub use asyncio::{
    read_lines_at as read_lines_at_async, AsyncFactStreamReader, AsyncFactStreamWriter,
};

#[cfg(test)]
mod tests;

use crate::StreamPosition;
use std::time::Duration;
use thiserror::Error;

/// An error from writing to a fact stream with a [`FactStreamWriter`] (or
/// the async writer, with the `tokio` feature).
///
/// [`Serialization`](Self::Serialization),
/// [`AlreadyLocked`](Self::AlreadyLocked),
/// [`LockTimeout`](Self::LockTimeout) and [`Replaced`](Self::Replaced) are
/// reported before anything is written. After an [`Io`](Self::Io) error from a write, the batch may
/// have been written in part or in full.
///
/// New variants may be added in minor releases, so a `match` needs a
/// wildcard arm.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WriteError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),

    /// Another writer holds the stream's exclusive lock and the writer was
    /// opened with a zero lock timeout.
    #[error("File is already locked by another process")]
    AlreadyLocked,

    /// Another writer held the stream's exclusive lock for longer than the
    /// writer's lock timeout.
    #[error("Failed to acquire lock within {0:?}")]
    LockTimeout(Duration),

    /// The stream's path no longer leads to a fact stream file the writer
    /// can append to: it was deleted (and not recreated), or it kept being
    /// replaced while the writer reopened it.
    ///
    /// A writer checks, under the lock, that its open file is still the
    /// file at its path. If the stream was replaced by renaming another
    /// file over the path (as a rewrite does), the writer reopens the path
    /// and retries, a bounded number of times, so its batch goes to the new
    /// file rather than the unlinked old one. A missing path is not
    /// recreated, since recreating a deleted stream silently would be
    /// surprising.
    ///
    /// This protects writers only if the rewriter follows the same
    /// protocol: a rewriter must take the stream's exclusive lock, check
    /// that its open file is still the file at the path, and keep the lock
    /// until after the rename; otherwise a write can land on the unlinked
    /// file.
    ///
    /// Nothing was written. The writer stays usable: a later write checks
    /// the path again, and appends once a stream file is back at the path.
    /// Replacement by rename is detected only on Unix; a missing path is
    /// reported on every platform.
    #[error("The stream file was deleted or replaced and could not be reopened")]
    Replaced,
}

/// An error from reading a fact stream with a [`FactStreamReader`],
/// [`read_lines_at`] or a store iterator (or their async twins, with the
/// `tokio` feature).
///
/// A [`Deserialization`](Self::Deserialization) error is per line: the
/// readers skip the line and can continue past it. An [`Io`](Self::Io)
/// error is not. [`InvalidPosition`](Self::InvalidPosition) is reported
/// when opening at a position that cannot belong to the stream, and per
/// item by [`read_facts_at`] for a position that is not the start of a
/// complete fact line.
///
/// New variants may be added in minor releases, so a `match` needs a
/// wildcard arm.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ReadError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Deserialization failed: {0}")]
    Deserialization(#[from] serde_json::Error),

    /// The position is past the end of the stream or not at the start of a
    /// line, so it cannot have come from this stream.
    #[error("Invalid stream position {0:?}: past the end or not at a line boundary")]
    InvalidPosition(StreamPosition),
}
