//! Filesystem payloads shared by the `Fs*` messages.
//!
//! Paths are strings exactly as the daemon sees them (absolute, or relative
//! to the requested root). Times travel as Unix seconds so the protocol
//! needs no date type; `None` means the daemon could not provide one.

use serde::{Deserialize, Serialize};

/// What a filesystem entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link (target not followed for `FsStat` purposes).
    Symlink,
    /// Anything else: fifo, socket, device, …
    Other,
}

/// One entry of an `FsList` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEntry {
    /// File name component only (no separators).
    pub name: String,
    /// Full path as usable in a follow-up request.
    pub path: String,
    /// Entry kind.
    pub kind: FsKind,
    /// Length in bytes; `None` for directories and special files.
    #[serde(default)]
    pub size: Option<u64>,
    /// Last-modification time as Unix seconds.
    #[serde(default)]
    pub modified_unix_secs: Option<i64>,
}

/// Metadata answer to `FsStat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsStat {
    /// Path the metadata describes.
    pub path: String,
    /// Entry kind.
    pub kind: FsKind,
    /// Length in bytes; `None` for directories and special files.
    #[serde(default)]
    pub size: Option<u64>,
    /// Last-modification time as Unix seconds.
    #[serde(default)]
    pub modified_unix_secs: Option<i64>,
    /// Whether the entry rejects writes.
    #[serde(default)]
    pub readonly: bool,
}

/// One change reported by an `FsWatch` subscription.
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::WatchEvent;
/// let ev = WatchEvent::Renamed { from: "/w/a.rs".into(), to: "/w/b.rs".into() };
/// assert!(matches!(ev, WatchEvent::Renamed { .. }));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WatchEvent {
    /// A path appeared.
    Created {
        /// The new path.
        path: String,
    },
    /// A path's contents or metadata changed.
    Modified {
        /// The changed path.
        path: String,
    },
    /// A path disappeared.
    Removed {
        /// The vanished path.
        path: String,
    },
    /// A path was renamed.
    Renamed {
        /// Previous path.
        from: String,
        /// New path.
        to: String,
    },
}
