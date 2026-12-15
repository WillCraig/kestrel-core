//! Crash-recovery swap store (issue #451).
//!
//! If iPadOS jetsams the app, the battery dies, or the app crashes,
//! every unsaved buffer edit would be gone. This module is the durable
//! half of the fix: one atomic file per unsaved buffer under a recovery
//! directory, written through the existing [`Fs`] trait (so production
//! runs on `LocalFs` with temp-file + fsync + rename semantics, and
//! tests run on `FakeFs`).
//!
//! The shell owns the trigger (autosave a couple of seconds after a
//! buffer-changed event while dirty) and the restore prompt UX; this
//! store owns durability: [`RecoveryStore::save`],
//! [`RecoveryStore::list`], [`RecoveryStore::restore`] and
//! [`RecoveryStore::discard`], plus caps pruning.
//!
//! # On-disk format
//!
//! One file per entry, named `<id>.kestrel-recovery` in the recovery
//! directory. The `id` is the FNV-1a hash of the caller's `key`
//! ([`id_for_key`]), so re-saving the same buffer overwrites its entry
//! in place — there is never more than one entry per key.
//!
//! File contents are one JSON header line terminated by `\n`, followed
//! by the raw payload bytes (typically `Buffer::to_bytes()` output, so
//! a restore is a plain `Buffer::load`). The header carries the format
//! version, id, key, target path, save time (unix millis), payload
//! length and hash, the caller-supplied fingerprint of the target
//! file at save time, a per-store monotonic save sequence
//! (`FORMAT_VERSION` 3, issue #649 — cap pruning orders by this, not
//! by the wall-clock save time, so a backward clock step cannot make
//! the newest entry read as the oldest), and (`FORMAT_VERSION` 2+) a
//! digest over all of those fields. Length and hashes are verified on every read, and
//! the id must be the hash of the header key: a torn or tampered
//! entry is a typed [`RecoveryError::Corrupt`], never a panic and
//! never silently-trusted bytes. Format 1 entries (no header digest)
//! remain readable when the id/key binding holds, so an upgrade does
//! not silently drop a pending crash recovery. The hash is FNV-1a —
//! corruption detection only, not a security boundary; ids are
//! validated to be exactly 16 lowercase hex characters before any path
//! is built from them, so a forged id cannot escape the directory.
//!
//! ```
//! use kestrel_project::fs::{block_on, FakeFs, Fs};
//! use kestrel_project::recovery::RecoveryStore;
//! use std::path::Path;
//! use std::sync::Arc;
//!
//! let fs = Arc::new(FakeFs::new());
//! block_on(fs.create_dir_all(Path::new("src"))).unwrap();
//! block_on(fs.write_atomic(Path::new("src/main.rs"), b"saved")).unwrap();
//! let store = RecoveryStore::new(fs, "recovery");
//! let id = store
//!     .save("src/main.rs", "src/main.rs", b"saved + unsaved edit", None)
//!     .unwrap();
//! let entries = store.list().unwrap();
//! assert_eq!(entries.len(), 1);
//! assert!(entries[0].differs_from_target);
//! assert_eq!(store.restore(&id).unwrap(), b"saved + unsaved edit");
//! store.discard(&id).unwrap();
//! assert!(store.list().unwrap().is_empty());
//! ```

use crate::fs::{block_on, Fs, FsError, FsErrorKind};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// File-name suffix of every recovery entry (see the module docs).
pub const ENTRY_SUFFIX: &str = ".kestrel-recovery";

/// On-disk format version written by this build. Version 2 adds the
/// `header_hash` digest (issue #646); version 3 adds the per-store
/// save `seq` (issue #649) to the header and its digest. Versions 1
/// (no digest) and 2 (digest without `seq`) are still read.
const FORMAT_VERSION: u32 = 3;

/// Format 2: digest present, but computed without `seq`.
const FORMAT_VERSION_2: u32 = 2;

/// Legacy format version without a header digest.
const LEGACY_FORMAT_VERSION: u32 = 1;

/// File name of the per-store sequence counter inside the recovery
/// directory (issue #649): the last issued `seq`, as decimal text.
/// It never matches [`ENTRY_SUFFIX`], so scans ignore it. Losing it
/// is recoverable — the next save derives the sequence from the
/// surviving entries (see [`RecoveryStore::next_seq`]).
const SEQ_FILE: &str = ".kestrel-seq";

/// Default cap on the number of recovery entries kept.
pub const DEFAULT_MAX_ENTRIES: usize = 64;

/// Default cap on the total payload bytes kept across all entries
/// (256 MiB): generous for an editing session, bounded so autosave can
/// never fill the device.
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

/// FNV-1a 64-bit hash of `bytes` as 16 lowercase hex characters.
///
/// Stable across releases and platforms (unlike `std`'s `DefaultHasher`
/// output, which is not a stability promise). Corruption detection
/// only — not cryptographic.
pub fn content_hash(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The recovery entry id for a caller-supplied `key` (e.g. a buffer's
/// file path or an untitled-buffer identifier).
///
/// Deterministic: re-saving the same key always overwrites the same
/// entry file in place.
pub fn id_for_key(key: &str) -> String {
    content_hash(key.as_bytes())
}

/// Whether `id` is a well-formed entry id (16 lowercase hex chars).
/// Anything else is rejected before it can reach a filesystem path.
fn is_valid_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// An error from a [`RecoveryStore`] operation.
///
/// Corrupt on-disk bytes (bad header JSON, truncated payload, length or
/// hash mismatch, unsupported format version) are always
/// [`RecoveryError::Corrupt`] — never a panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryError {
    /// An underlying filesystem operation failed.
    Io(FsError),
    /// No entry with this id exists in the store.
    NotFound {
        /// The id that was looked up.
        id: String,
    },
    /// The id is not a well-formed entry id (see [`id_for_key`]).
    InvalidId {
        /// The rejected id.
        id: String,
    },
    /// A caller argument is invalid (e.g. an empty key).
    InvalidInput {
        /// What was wrong with the argument.
        message: String,
    },
    /// An entry file exists but its bytes do not parse or verify.
    Corrupt {
        /// The entry file path (in the backend's path space).
        path: PathBuf,
        /// Why the entry failed validation.
        detail: String,
    },
}

impl fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecoveryError::Io(e) => write!(f, "recovery io: {e}"),
            RecoveryError::NotFound { id } => write!(f, "no recovery entry {id}"),
            RecoveryError::InvalidId { id } => write!(f, "invalid recovery entry id {id:?}"),
            RecoveryError::InvalidInput { message } => write!(f, "invalid argument: {message}"),
            RecoveryError::Corrupt { path, detail } => {
                write!(f, "corrupt recovery entry {}: {detail}", path.display())
            }
        }
    }
}

impl std::error::Error for RecoveryError {}

impl From<FsError> for RecoveryError {
    fn from(e: FsError) -> Self {
        RecoveryError::Io(e)
    }
}

/// Caps enforced by [`RecoveryStore::prune`] (and automatically, for
/// all entries other than the one just written, by
/// [`RecoveryStore::save`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryConfig {
    /// Maximum number of entries kept; oldest are pruned first.
    /// `0` prunes everything (except a just-saved entry, which is
    /// never pruned by its own save).
    pub max_entries: usize,
    /// Maximum total payload bytes kept across entries; oldest are
    /// pruned first. A single entry larger than this is still kept
    /// when it is the one just saved (see [`RecoveryStore::save`]).
    pub max_total_bytes: u64,
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

/// Metadata for one recovery entry, as returned by
/// [`RecoveryStore::list`]. Serialized verbatim into the C API's list
/// JSON (issue #451 capi surface).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryEntry {
    /// Entry id ([`id_for_key`] of the saved key).
    pub id: String,
    /// The caller-supplied key the entry was saved under.
    pub key: String,
    /// The file the buffer belongs to (empty for untitled buffers).
    pub target_path: String,
    /// Save time as unix epoch milliseconds.
    pub saved_at_ms: u64,
    /// Payload length in bytes.
    pub payload_len: u64,
    /// FNV-1a hex hash of the payload (see [`content_hash`]).
    pub payload_hash: String,
    /// Caller-supplied fingerprint of the target file at save time
    /// (e.g. a hash of its on-disk bytes), when the caller tracked one.
    pub saved_fingerprint: Option<String>,
    /// Whether the payload differs from the target file's current
    /// bytes — i.e. whether restoring would change anything.
    ///
    /// Best-effort: computed by reading `target_path` through the
    /// store's filesystem when it is readable there (missing target:
    /// differs iff the payload is non-empty; empty `target_path`:
    /// differs iff the payload is non-empty). When the target is not
    /// readable through this backend this is `true` — the safe answer,
    /// since the shell can still compare [`RecoveryEntry::payload_hash`]
    /// against its own fingerprint of the target, or call
    /// [`RecoveryStore::prune_clean`].
    pub differs_from_target: bool,
}

/// The JSON header line stored at the head of every entry file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct EntryHeader {
    version: u32,
    id: String,
    key: String,
    target_path: String,
    saved_at_ms: u64,
    payload_len: u64,
    payload_hash: String,
    saved_fingerprint: Option<String>,
    /// Monotonic per-store save sequence (issue #649): assigned from
    /// the store counter at save time so prune order survives wall-
    /// clock steps. Absent (0) in format 1/2 entries, which sort as
    /// older than any sequenced save.
    #[serde(default)]
    seq: u64,
    /// Digest over every other header field (see [`header_digest`]);
    /// absent in format 1 entries written before issue #646.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    header_hash: Option<String>,
}

/// The authenticated digest of a header: FNV-1a (via
/// [`content_hash`]) over a length-prefixed canonical encoding of
/// every field except `header_hash` itself, so no field
/// (`target_path`, `key`, `saved_at_ms`, …) can be edited — or an
/// entry copied under another entry's file name — without detection
/// (issue #646). Length-prefixing keeps field boundaries
/// unambiguous (`"ab"|"c"` never collides with `"a"|"bc"`).
fn header_digest(header: &EntryHeader, include_seq: bool) -> String {
    fn put(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    let mut buf: Vec<u8> = Vec::new();
    put(&mut buf, &header.version.to_le_bytes());
    put(&mut buf, header.id.as_bytes());
    put(&mut buf, header.key.as_bytes());
    put(&mut buf, header.target_path.as_bytes());
    put(&mut buf, &header.saved_at_ms.to_le_bytes());
    put(&mut buf, &header.payload_len.to_le_bytes());
    put(&mut buf, header.payload_hash.as_bytes());
    // Format 2 digests predate `seq` (issue #649); including it there
    // would make every surviving format-2 entry read as corrupt.
    if include_seq {
        put(&mut buf, &header.seq.to_le_bytes());
    }
    match &header.saved_fingerprint {
        None => buf.push(0),
        Some(fingerprint) => {
            buf.push(1);
            put(&mut buf, fingerprint.as_bytes());
        }
    }
    content_hash(&buf)
}

/// A parsed entry file: validated header plus payload bytes.
struct ParsedEntry {
    header: EntryHeader,
    payload: Vec<u8>,
}

fn corrupt(path: &Path, detail: impl Into<String>) -> RecoveryError {
    RecoveryError::Corrupt {
        path: path.to_path_buf(),
        detail: detail.into(),
    }
}

/// Encodes one entry file: JSON header line + `\n` + payload. The
/// header digest is (re)computed here so every written entry carries
/// it, whatever the caller left in `header_hash`.
fn encode_entry(
    header: &EntryHeader,
    payload: &[u8],
    source: &Path,
) -> Result<Vec<u8>, RecoveryError> {
    let mut header = header.clone();
    header.header_hash = Some(header_digest(&header, true));
    let mut out = serde_json::to_vec(&header)
        .map_err(|e| corrupt(source, format!("could not encode header: {e}")))?;
    out.push(b'\n');
    out.extend_from_slice(payload);
    Ok(out)
}

/// Parses and fully verifies one entry file's bytes. Total over
/// arbitrary input: every malformed shape is [`RecoveryError::Corrupt`].
fn parse_entry(bytes: &[u8], source: &Path) -> Result<ParsedEntry, RecoveryError> {
    let Some(newline) = bytes.iter().position(|&b| b == b'\n') else {
        return Err(corrupt(source, "missing header newline"));
    };
    let header: EntryHeader = serde_json::from_slice(&bytes[..newline])
        .map_err(|e| corrupt(source, format!("invalid header JSON: {e}")))?;
    if header.version != FORMAT_VERSION
        && header.version != FORMAT_VERSION_2
        && header.version != LEGACY_FORMAT_VERSION
    {
        return Err(corrupt(
            source,
            format!("unsupported format version {}", header.version),
        ));
    }
    if !is_valid_id(&header.id) {
        return Err(corrupt(source, "header id is not a valid entry id"));
    }
    // The id is derived from the key (issue #646): an entry copied
    // under another entry's file name, or with a swapped header id,
    // fails here even before the digest check.
    if id_for_key(&header.key) != header.id {
        return Err(corrupt(source, "header id does not match header key"));
    }
    if header.version == FORMAT_VERSION || header.version == FORMAT_VERSION_2 {
        // Format 3 digests cover `seq`; format 2 digests predate it.
        let expected = header_digest(&header, header.version == FORMAT_VERSION);
        match &header.header_hash {
            Some(digest) if *digest == expected => {}
            Some(_) => return Err(corrupt(source, "header hash mismatch")),
            None => return Err(corrupt(source, "missing header hash")),
        }
    }
    let payload = &bytes[newline + 1..];
    if payload.len() as u64 != header.payload_len {
        return Err(corrupt(
            source,
            format!(
                "payload length {} does not match header {}",
                payload.len(),
                header.payload_len
            ),
        ));
    }
    if content_hash(payload) != header.payload_hash {
        return Err(corrupt(source, "payload hash mismatch"));
    }
    Ok(ParsedEntry {
        header,
        payload: payload.to_vec(),
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The crash-recovery swap store, rooted at a directory on an [`Fs`]
/// backend.
///
/// All operations are synchronous (the [`Fs`] futures are driven with
/// [`block_on`]): autosave and the launch-time recovery prompt are not
/// frame-path work, and the C API is synchronous by contract. One
/// store is cheap; construct it per recovery directory (the C API does
/// exactly that per call).
pub struct RecoveryStore {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    config: RecoveryConfig,
}

impl RecoveryStore {
    /// Opens the store at `dir` on `fs` with the default caps
    /// ([`RecoveryConfig::default`]). The directory is created lazily
    /// on the first save; listing a missing directory yields no
    /// entries, not an error.
    pub fn new(fs: Arc<dyn Fs>, dir: impl Into<PathBuf>) -> Self {
        Self::with_config(fs, dir, RecoveryConfig::default())
    }

    /// Opens the store at `dir` on `fs` with explicit caps.
    pub fn with_config(fs: Arc<dyn Fs>, dir: impl Into<PathBuf>, config: RecoveryConfig) -> Self {
        Self {
            fs,
            dir: dir.into(),
            config,
        }
    }

    /// The recovery directory (in the backend's path space).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The caps this store enforces.
    pub fn config(&self) -> RecoveryConfig {
        self.config
    }

    fn entry_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}{ENTRY_SUFFIX}"))
    }

    fn validate_id(id: &str) -> Result<(), RecoveryError> {
        if is_valid_id(id) {
            Ok(())
        } else {
            Err(RecoveryError::InvalidId { id: id.to_owned() })
        }
    }

    /// Saves `payload` (typically `Buffer::to_bytes()` output) as the
    /// recovery entry for `key`, stamped with the current time.
    ///
    /// Re-saving the same key overwrites its entry in place via
    /// [`Fs::write_atomic`] and returns the same id. After the write,
    /// caps are enforced over all *other* entries ([`RecoveryConfig`],
    /// oldest first): the just-saved entry is never pruned by its own
    /// save, even if it alone exceeds the byte cap — the save either
    /// durably matters or reports an error.
    ///
    /// `saved_fingerprint` is the caller's fingerprint of the target
    /// file at save time, stored verbatim for the shell to compare
    /// against later.
    pub fn save(
        &self,
        key: &str,
        target_path: &str,
        payload: &[u8],
        saved_fingerprint: Option<&str>,
    ) -> Result<String, RecoveryError> {
        self.save_at(key, target_path, payload, saved_fingerprint, now_ms())
    }

    /// [`RecoveryStore::save`] with an explicit save timestamp
    /// (unix millis). The public [`RecoveryStore::save`] stamps
    /// wall-clock time; tests use this for deterministic prune order.
    pub(crate) fn save_at(
        &self,
        key: &str,
        target_path: &str,
        payload: &[u8],
        saved_fingerprint: Option<&str>,
        saved_at_ms: u64,
    ) -> Result<String, RecoveryError> {
        if key.is_empty() {
            return Err(RecoveryError::InvalidInput {
                message: "key must not be empty".to_owned(),
            });
        }
        let id = id_for_key(key);
        block_on(self.fs.create_dir_all(&self.dir))?;
        let seq = self.next_seq()?;
        let header = EntryHeader {
            version: FORMAT_VERSION,
            id: id.clone(),
            key: key.to_owned(),
            target_path: target_path.to_owned(),
            saved_at_ms,
            payload_len: payload.len() as u64,
            payload_hash: content_hash(payload),
            saved_fingerprint: saved_fingerprint.map(str::to_owned),
            seq,
            // Filled in by encode_entry (see header_digest).
            header_hash: None,
        };
        let path = self.entry_path(&id);
        let bytes = encode_entry(&header, payload, &path)?;
        block_on(self.fs.write_atomic(&path, &bytes))?;
        // Best-effort counter bump: the entry above is the durable
        // artefact. If this write fails, the next save re-derives the
        // sequence from the surviving entries (see next_seq).
        let _ = block_on(
            self.fs
                .write_atomic(&self.dir.join(SEQ_FILE), seq.to_string().as_bytes()),
        );
        self.prune_excluding(Some(&id))?;
        Ok(id)
    }

    /// The sequence number for the next save (issue #649): one past
    /// the counter file's last issued value. A missing or corrupt
    /// counter falls back to one past the largest `seq` among the
    /// surviving entries, so losing the counter can duplicate a
    /// sequence in a crash window but can never restart ordering
    /// behind existing entries. Concurrent saves may still race the
    /// read-modify-write and share a sequence; scan order then
    /// tie-breaks on save time and id.
    fn next_seq(&self) -> Result<u64, RecoveryError> {
        match block_on(self.fs.read(&self.dir.join(SEQ_FILE))) {
            Ok(bytes) => {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    if let Ok(last) = text.trim().parse::<u64>() {
                        return Ok(last.saturating_add(1).max(1));
                    }
                }
                self.seq_after_scan()
            }
            Err(e) if e.kind() == FsErrorKind::NotFound => self.seq_after_scan(),
            Err(e) => Err(RecoveryError::Io(e)),
        }
    }

    fn seq_after_scan(&self) -> Result<u64, RecoveryError> {
        let max = self
            .scan()?
            .iter()
            .map(|entry| entry.header.seq)
            .max()
            .unwrap_or(0);
        Ok(max.saturating_add(1).max(1))
    }

    /// Lists every valid entry in the store, oldest first (by save
    /// sequence, then save time, then id — issue #649; the sequence,
    /// not the wall-clock stamp, so a backward clock step cannot make
    /// the newest entry read as the oldest).
    ///
    /// Files that do not parse or verify (bad header, truncated
    /// payload, hash mismatch, wrong suffix, malformed id) are skipped
    /// rather than failing the whole listing: one torn entry must not
    /// hide the recoverable ones at launch. [`RecoveryStore::restore`]
    /// on such an entry's id still reports the typed
    /// [`RecoveryError::Corrupt`].
    pub fn list(&self) -> Result<Vec<RecoveryEntry>, RecoveryError> {
        self.scan()?.iter().map(|p| self.entry_meta(p)).collect()
    }

    /// Restores the payload bytes for `id` — feed them to
    /// `Buffer::load` / `kestrel_editor_open_bytes`.
    ///
    /// Fails with [`RecoveryError::NotFound`] when no such entry
    /// exists, [`RecoveryError::InvalidId`] for a malformed id, and
    /// [`RecoveryError::Corrupt`] when the entry's bytes do not verify.
    pub fn restore(&self, id: &str) -> Result<Vec<u8>, RecoveryError> {
        Ok(self.restore_entry(id)?.1)
    }

    /// Like [`RecoveryStore::restore`], but also returns the entry
    /// metadata (target path, save time, …) alongside the payload.
    pub fn restore_entry(&self, id: &str) -> Result<(RecoveryEntry, Vec<u8>), RecoveryError> {
        Self::validate_id(id)?;
        let path = self.entry_path(id);
        let bytes = match block_on(self.fs.read(&path)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == FsErrorKind::NotFound => {
                return Err(RecoveryError::NotFound { id: id.to_owned() });
            }
            Err(e) => return Err(RecoveryError::Io(e)),
        };
        let parsed = parse_entry(&bytes, &path)?;
        if parsed.header.id != id {
            return Err(corrupt(
                &path,
                format!(
                    "header id {} does not match file name {id}",
                    parsed.header.id
                ),
            ));
        }
        let meta = self.entry_meta(&parsed)?;
        Ok((meta, parsed.payload))
    }

    /// Discards the entry for `id`. Discarding a missing entry is a
    /// no-op (cleanup races are expected: the shell discards after a
    /// successful save or a declined restore).
    pub fn discard(&self, id: &str) -> Result<(), RecoveryError> {
        Self::validate_id(id)?;
        match block_on(self.fs.remove(&self.entry_path(id))) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == FsErrorKind::NotFound => Ok(()),
            Err(e) => Err(RecoveryError::Io(e)),
        }
    }

    /// Enforces the store caps ([`RecoveryConfig`]): while there are
    /// too many entries or too many payload bytes, the oldest entry is
    /// discarded. Returns how many entries were removed.
    pub fn prune(&self) -> Result<usize, RecoveryError> {
        self.prune_excluding(None)
    }

    fn prune_excluding(&self, keep: Option<&str>) -> Result<usize, RecoveryError> {
        // Re-scan per removal: the snapshot that justifies a delete
        // must be fresh, and a delete that loses the claim race
        // (issue #647) stops this pass — the next save/prune retries
        // against current state rather than acting on stale verdicts.
        let mut removed = 0;
        loop {
            let entries = self.scan()?;
            let total: u64 = entries.iter().map(|e| e.header.payload_len).sum();
            let over_count = entries.len() > self.config.max_entries;
            let over_bytes = total > self.config.max_total_bytes;
            if !over_count && !over_bytes {
                break;
            }
            // scan() is oldest-first, so the first non-kept entry is
            // the oldest prunable one.
            let Some(victim) = entries.iter().find(|e| Some(e.header.id.as_str()) != keep) else {
                break; // only the kept entry remains
            };
            if self.discard_if_unchanged(victim)? {
                removed += 1;
            } else {
                break;
            }
        }
        Ok(removed)
    }

    /// Deletes the entry `expected` was scanned as, but only if it is
    /// still exactly that entry (issue #647): the file is first
    /// claimed by renaming it to a trash name no scan recognises,
    /// the claimed bytes are verified against the snapshot, and only
    /// a match is deleted. A concurrent re-save (autosave is
    /// frequent by design, and store methods take `&self`) therefore
    /// survives: a changed claim is renamed back when the entry path
    /// is free, or dropped as superseded when a newer save already
    /// landed there. Returns whether an entry was deleted.
    fn discard_if_unchanged(&self, expected: &ParsedEntry) -> Result<bool, RecoveryError> {
        let id = &expected.header.id;
        let path = self.entry_path(id);
        let trash = self.prune_trash_path(id);
        match block_on(self.fs.rename(&path, &trash)) {
            Ok(()) => {}
            Err(e) if e.kind() == FsErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(RecoveryError::Io(e)),
        }
        let claimed = block_on(self.fs.read(&trash))
            .ok()
            .and_then(|bytes| parse_entry(&bytes, &trash).ok());
        let unchanged = claimed.as_ref().is_some_and(|claimed| {
            claimed.header == expected.header && claimed.payload == expected.payload
        });
        if !unchanged {
            match block_on(self.fs.metadata(&path)) {
                // Nobody re-saved in the window: put the entry back.
                Err(e) if e.kind() == FsErrorKind::NotFound => {
                    block_on(self.fs.rename(&trash, &path))?;
                }
                // A newer save already occupies the path; the claimed
                // copy is strictly older, so it can go.
                Ok(_) => {
                    let _ = block_on(self.fs.remove(&trash));
                }
                Err(e) => return Err(RecoveryError::Io(e)),
            }
            return Ok(false);
        }
        match block_on(self.fs.remove(&trash)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == FsErrorKind::NotFound => Ok(true),
            Err(e) => Err(RecoveryError::Io(e)),
        }
    }

    /// A trash name for a prune claim: under the store dir, carrying
    /// the entry id for debuggability, never ending in
    /// [`ENTRY_SUFFIX`] (scans must not see claimed files), and unique
    /// across processes/restarts via pid + counter (best-effort: a
    /// colliding name from a crashed claim is overwritten by the
    /// rename, which only ever holds an already-superseded copy).
    fn prune_trash_path(&self, id: &str) -> PathBuf {
        static CLAIM_COUNTER: AtomicU64 = AtomicU64::new(0);
        self.dir.join(format!(
            ".kestrel-prune-{}-{}-{id}",
            std::process::id(),
            CLAIM_COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// Discards every entry for `target_path` whose payload already
    /// equals the target file's current bytes — the entry is clean,
    /// restoring it would be a no-op. Returns how many were removed.
    ///
    /// This is the precise counterpart to `differs_from_target` in
    /// [`RecoveryStore::list`] for shells whose target files are not
    /// readable through this store's backend: the shell reads the
    /// target itself and hands the bytes here.
    pub fn prune_clean(
        &self,
        target_path: &str,
        target_bytes: &[u8],
    ) -> Result<usize, RecoveryError> {
        // Claim-and-verify per entry (issue #647): equality is judged
        // on the scan snapshot, but the delete only lands when the
        // claimed file still matches it.
        let entries = self.scan()?;
        let mut removed = 0;
        for parsed in &entries {
            if parsed.header.target_path == target_path
                && parsed.payload == target_bytes
                && self.discard_if_unchanged(parsed)?
            {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Reads and parses every entry file in the recovery directory,
    /// oldest first. Unparseable or unreadable files are skipped
    /// (see [`RecoveryStore::list`]); only a failure to list the
    /// directory itself (other than it not existing yet) is an error.
    fn scan(&self) -> Result<Vec<ParsedEntry>, RecoveryError> {
        let dir_entries = match block_on(self.fs.read_dir(&self.dir)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == FsErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(RecoveryError::Io(e)),
        };
        let mut parsed = Vec::new();
        for entry in dir_entries {
            if entry.is_dir {
                continue;
            }
            let Some(name) = entry.name.to_str() else {
                continue;
            };
            let Some(id) = name.strip_suffix(ENTRY_SUFFIX) else {
                continue;
            };
            if !is_valid_id(id) {
                continue;
            }
            let bytes = match block_on(self.fs.read(&entry.path)) {
                Ok(bytes) => bytes,
                // Unreadable siblings are skipped like corrupt ones
                // (issue #602): one bad entry file (permissions,
                // EIO, a symlink to a directory) must not hide the
                // recoverable entries — or fail a save whose
                // post-write pruning scan hits it after the entry
                // was durably written. restore() reports by id.
                Err(_) => continue,
            };
            // Corrupt siblings never fail a scan; restore() reports them.
            if let Ok(entry) = parse_entry(&bytes, &entry.path) {
                if entry.header.id == id {
                    parsed.push(entry);
                }
            }
        }
        // Oldest first by save sequence (issue #649); the stamp and id
        // only tie-break legacy (seq 0) and racing concurrent saves.
        parsed.sort_by(|a, b| {
            a.header
                .seq
                .cmp(&b.header.seq)
                .then_with(|| a.header.saved_at_ms.cmp(&b.header.saved_at_ms))
                .then_with(|| a.header.id.cmp(&b.header.id))
        });
        Ok(parsed)
    }

    fn entry_meta(&self, parsed: &ParsedEntry) -> Result<RecoveryEntry, RecoveryError> {
        let h = &parsed.header;
        let differs = if h.target_path.is_empty() {
            !parsed.payload.is_empty()
        } else {
            match block_on(self.fs.read(Path::new(&h.target_path))) {
                Ok(target) => target != parsed.payload,
                // Missing target: an empty payload loses nothing by
                // being kept or dropped; a non-empty one is a new file
                // that was never saved -> differs.
                Err(e) if e.kind() == FsErrorKind::NotFound => !parsed.payload.is_empty(),
                // Unreadable through this backend (outside its root,
                // permissions, …): assume differs — keeping a recovery
                // entry is always the safe side.
                Err(_) => true,
            }
        };
        Ok(RecoveryEntry {
            id: h.id.clone(),
            key: h.key.clone(),
            target_path: h.target_path.clone(),
            saved_at_ms: h.saved_at_ms,
            payload_len: h.payload_len,
            payload_hash: h.payload_hash.clone(),
            saved_fingerprint: h.saved_fingerprint.clone(),
            differs_from_target: differs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{FakeFs, FsFuture, LocalFs};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    fn fake_store() -> (Arc<dyn Fs>, RecoveryStore) {
        let fs: Arc<dyn Fs> = Arc::new(FakeFs::new());
        let store = RecoveryStore::new(Arc::clone(&fs), "recovery");
        (fs, store)
    }

    fn fake_store_with(config: RecoveryConfig) -> (Arc<dyn Fs>, RecoveryStore) {
        let fs: Arc<dyn Fs> = Arc::new(FakeFs::new());
        let store = RecoveryStore::with_config(Arc::clone(&fs), "recovery", config);
        (fs, store)
    }

    #[test]
    fn save_list_restore_roundtrip_on_fakefs() {
        let (fs, store) = fake_store();
        block_on(fs.create_dir_all(Path::new("src"))).unwrap();
        block_on(fs.write_atomic(Path::new("src/main.rs"), b"saved")).unwrap();

        let id = store
            .save(
                "src/main.rs",
                "src/main.rs",
                b"saved + unsaved edit",
                Some("fp-1"),
            )
            .unwrap();
        assert_eq!(id, id_for_key("src/main.rs"));

        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(e.id, id);
        assert_eq!(e.key, "src/main.rs");
        assert_eq!(e.target_path, "src/main.rs");
        assert_eq!(e.payload_len, 20);
        assert_eq!(e.payload_hash, content_hash(b"saved + unsaved edit"));
        assert_eq!(e.saved_fingerprint.as_deref(), Some("fp-1"));
        assert!(e.differs_from_target);
        assert!(e.saved_at_ms > 0);

        assert_eq!(store.restore(&id).unwrap(), b"saved + unsaved edit");
        let (meta, payload) = store.restore_entry(&id).unwrap();
        assert_eq!(meta.target_path, "src/main.rs");
        assert_eq!(payload, b"saved + unsaved edit");
    }

    #[test]
    fn list_reports_clean_when_target_matches_payload() {
        let (fs, store) = fake_store();
        block_on(fs.create_dir_all(Path::new("src"))).unwrap();
        block_on(fs.write_atomic(Path::new("src/main.rs"), b"same bytes")).unwrap();
        store.save("k", "src/main.rs", b"same bytes", None).unwrap();
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].differs_from_target);
    }

    #[test]
    fn list_differs_when_target_missing_and_payload_nonempty() {
        let (_fs, store) = fake_store();
        store
            .save("new-file", "src/new.rs", b"brand new", None)
            .unwrap();
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].differs_from_target);
    }

    #[test]
    fn resaving_same_key_overwrites_in_place() {
        let (_fs, store) = fake_store();
        let id1 = store.save("k", "t.rs", b"first", None).unwrap();
        let id2 = store.save("k", "t.rs", b"second version", None).unwrap();
        assert_eq!(id1, id2);
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].payload_len, 14);
        assert_eq!(store.restore(&id1).unwrap(), b"second version");
    }

    #[test]
    fn different_keys_get_different_ids_and_entries() {
        let (_fs, store) = fake_store();
        let a = store.save("a.rs", "a.rs", b"aaa", None).unwrap();
        let b = store.save("b.rs", "b.rs", b"bbb", None).unwrap();
        assert_ne!(a, b);
        assert_eq!(store.list().unwrap().len(), 2);
    }

    #[test]
    fn binary_payload_with_nuls_and_newlines_roundtrips() {
        let (_fs, store) = fake_store();
        // Buffer::to_bytes output can be UTF-16LE with BOM and interior
        // NULs/newlines; the store must not care.
        let payload: Vec<u8> = vec![
            0xFF, 0xFE, b'a', 0, b'\n', 0, 0, 0x00, b'b', 0, b'\r', 0, b'\n', 0,
        ];
        let id = store.save("utf16", "a.txt", &payload, None).unwrap();
        assert_eq!(store.restore(&id).unwrap(), payload);
    }

    #[test]
    fn discard_removes_entry_and_is_idempotent() {
        let (_fs, store) = fake_store();
        let id = store.save("k", "t", b"data", None).unwrap();
        store.discard(&id).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert_eq!(
            store.restore(&id),
            Err(RecoveryError::NotFound { id: id.clone() })
        );
        // Second discard: still Ok (cleanup race tolerance).
        store.discard(&id).unwrap();
    }

    #[test]
    fn empty_key_is_rejected() {
        let (_fs, store) = fake_store();
        assert!(matches!(
            store.save("", "t", b"x", None),
            Err(RecoveryError::InvalidInput { .. })
        ));
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn malformed_ids_are_rejected_before_any_path_use() {
        let (_fs, store) = fake_store();
        for bad in [
            "",
            "../escape",
            "zzzz",
            "0123456789abcdeg",
            "0123456789ABCDEF",
        ] {
            assert_eq!(
                store.restore(bad),
                Err(RecoveryError::InvalidId { id: bad.to_owned() }),
                "id {bad:?}"
            );
            assert_eq!(
                store.discard(bad),
                Err(RecoveryError::InvalidId { id: bad.to_owned() }),
                "id {bad:?}"
            );
        }
    }

    #[test]
    fn prune_enforces_entry_cap_oldest_first() {
        let (_fs, store) = fake_store_with(RecoveryConfig {
            max_entries: 2,
            max_total_bytes: u64::MAX,
        });
        store.save_at("a", "a", b"1", None, 100).unwrap();
        store.save_at("b", "b", b"2", None, 200).unwrap();
        store.save_at("c", "c", b"3", None, 300).unwrap();
        let keys: Vec<String> = store
            .list()
            .unwrap()
            .iter()
            .map(|e| e.key.clone())
            .collect();
        assert_eq!(keys, ["b", "c"]);
    }

    #[test]
    fn prune_enforces_byte_cap_oldest_first() {
        let (_fs, store) = fake_store_with(RecoveryConfig {
            max_entries: usize::MAX,
            max_total_bytes: 10,
        });
        store.save_at("a", "a", b"0123456789", None, 100).unwrap(); // 10 bytes
                                                                    // Saving b (6 more bytes) pushes the total over; a (oldest) goes.
        store.save_at("b", "b", b"abcdef", None, 200).unwrap();
        let keys: Vec<String> = store
            .list()
            .unwrap()
            .iter()
            .map(|e| e.key.clone())
            .collect();
        assert_eq!(keys, ["b"]);
    }

    #[test]
    fn save_never_prunes_the_entry_it_just_wrote() {
        let (_fs, store) = fake_store_with(RecoveryConfig {
            max_entries: usize::MAX,
            max_total_bytes: 4,
        });
        // A single oversized payload survives its own save.
        let id = store.save("big", "big", b"0123456789", None).unwrap();
        assert_eq!(store.restore(&id).unwrap(), b"0123456789");
        // An explicit prune with no exclusion may still remove it.
        assert_eq!(store.prune().unwrap(), 1);
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn prune_orders_by_save_sequence_not_wall_clock() {
        // Regression (issue #649): a backward clock step stamps the
        // newest entry with the smallest saved_at_ms; ordering by
        // stamp then prunes the newest entry as "oldest".
        let (_fs, store) = fake_store_with(RecoveryConfig {
            max_entries: 2,
            max_total_bytes: u64::MAX,
        });
        store.save_at("a", "a", b"1", None, 300).unwrap();
        store.save_at("b", "b", b"2", None, 100).unwrap(); // clock stepped back
        store.save_at("c", "c", b"3", None, 200).unwrap();
        // Save order is a, b, c: the oldest (a) is pruned, even though
        // b carries the smallest stamp. list() follows save order too.
        let keys: Vec<String> = store
            .list()
            .unwrap()
            .iter()
            .map(|e| e.key.clone())
            .collect();
        assert_eq!(keys, ["b", "c"]);
    }

    #[test]
    fn sequence_recovers_when_counter_file_is_lost() {
        let (fs, store) = fake_store_with(RecoveryConfig {
            max_entries: 2,
            max_total_bytes: u64::MAX,
        });
        store.save_at("a", "a", b"1", None, 300).unwrap();
        store.save_at("b", "b", b"2", None, 100).unwrap();
        // Lose the counter file; the next save must still sequence
        // after b (derived from the surviving entries), not restart.
        let _ = block_on(fs.remove(&Path::new("recovery").join(SEQ_FILE)));
        store.save_at("c", "c", b"3", None, 200).unwrap();
        let keys: Vec<String> = store
            .list()
            .unwrap()
            .iter()
            .map(|e| e.key.clone())
            .collect();
        assert_eq!(keys, ["b", "c"]);
    }

    #[test]
    fn prune_clean_only_removes_entries_matching_target_bytes() {
        let (_fs, store) = fake_store();
        store
            .save("k1", "src/main.rs", b"on-disk now", None)
            .unwrap();
        store
            .save("k2", "src/main.rs", b"still unsaved", None)
            .unwrap();
        store.save("k3", "other.rs", b"on-disk now", None).unwrap();
        let removed = store.prune_clean("src/main.rs", b"on-disk now").unwrap();
        assert_eq!(removed, 1);
        let keys: Vec<String> = store
            .list()
            .unwrap()
            .iter()
            .map(|e| e.key.clone())
            .collect();
        assert_eq!(keys, ["k2", "k3"]);
    }

    #[test]
    fn discard_if_unchanged_spares_just_resaved_entry() {
        // Regression (issue #647): a re-save between the prune scan
        // and the delete must not lose its newest payload.
        let (_fs, store) = fake_store();
        let id = store.save("k", "t.rs", b"payload-one", None).unwrap();
        let snapshot = store.scan().unwrap().remove(0);
        assert_eq!(snapshot.header.id, id);
        store.save("k", "t.rs", b"payload-two", None).unwrap();
        assert!(!store.discard_if_unchanged(&snapshot).unwrap());
        assert_eq!(store.restore(&id).unwrap(), b"payload-two");
        // A fresh snapshot of the current entry discards normally.
        let current = store.scan().unwrap().remove(0);
        assert!(store.discard_if_unchanged(&current).unwrap());
        assert!(matches!(
            store.restore(&id),
            Err(RecoveryError::NotFound { .. })
        ));
    }

    /// Test `Fs` wrapper: fires a one-shot hook the first time a
    /// prune claim rename (`to` under `.kestrel-prune-`) passes
    /// through, simulating a concurrent re-save landing between the
    /// prune scan and the delete (issue #647).
    struct ClaimHookFs {
        inner: Arc<FakeFs>,
        hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl ClaimHookFs {
        fn rename_hook(&self, to: &Path) {
            let is_claim = to
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".kestrel-prune-"));
            if is_claim {
                if let Some(hook) = self.hook.lock().unwrap().take() {
                    hook();
                }
            }
        }
    }

    impl Fs for ClaimHookFs {
        fn read<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Vec<u8>, FsError>> {
            self.inner.read(path)
        }

        fn write_atomic<'a>(
            &'a self,
            path: &'a Path,
            data: &'a [u8],
        ) -> FsFuture<'a, Result<(), FsError>> {
            self.inner.write_atomic(path, data)
        }

        fn metadata<'a>(
            &'a self,
            path: &'a Path,
        ) -> FsFuture<'a, Result<crate::fs::Metadata, FsError>> {
            self.inner.metadata(path)
        }

        fn read_dir<'a>(
            &'a self,
            path: &'a Path,
        ) -> FsFuture<'a, Result<Vec<crate::fs::DirEntry>, FsError>> {
            self.inner.read_dir(path)
        }

        fn create_dir_all<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<(), FsError>> {
            self.inner.create_dir_all(path)
        }

        fn rename<'a>(&'a self, from: &'a Path, to: &'a Path) -> FsFuture<'a, Result<(), FsError>> {
            self.rename_hook(to);
            self.inner.rename(from, to)
        }

        fn remove<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<(), FsError>> {
            self.inner.remove(path)
        }

        fn watch<'a>(
            &'a self,
            path: &'a Path,
        ) -> FsFuture<'a, Result<crate::fs::WatchStream, FsError>> {
            self.inner.watch(path)
        }
    }

    #[test]
    fn prune_clean_does_not_delete_entry_resaved_mid_prune() {
        // Regression (issue #647), barrier form: the re-save lands
        // after prune_clean's scan judged the entry clean, before
        // the delete. The new payload must survive.
        let inner = Arc::new(FakeFs::new());
        let id = RecoveryStore::new(Arc::clone(&inner) as Arc<dyn Fs>, "recovery")
            .save("k", "t.rs", b"on-disk", None)
            .unwrap();
        let hook_inner = Arc::clone(&inner);
        let fs: Arc<dyn Fs> = Arc::new(ClaimHookFs {
            inner: Arc::clone(&inner),
            hook: std::sync::Mutex::new(Some(Box::new(move || {
                RecoveryStore::new(hook_inner as Arc<dyn Fs>, "recovery")
                    .save("k", "t.rs", b"newer unsaved edit", None)
                    .unwrap();
            }))),
        });
        let store = RecoveryStore::new(fs, "recovery");
        // "on-disk" was clean at scan time; the hooked re-save must
        // stop the delete and the count must report it.
        assert_eq!(store.prune_clean("t.rs", b"on-disk").unwrap(), 0);
        assert_eq!(store.restore(&id).unwrap(), b"newer unsaved edit");
        // No claim-file litter left in the store directory.
        let names: Vec<String> = block_on(
            RecoveryStore::new(Arc::clone(&inner) as Arc<dyn Fs>, "recovery")
                .fs
                .read_dir(Path::new("recovery")),
        )
        .unwrap()
        .iter()
        .map(|e| e.name.to_string_lossy().into_owned())
        .filter(|name| name != SEQ_FILE)
        .collect();
        assert_eq!(names, vec![format!("{id}{ENTRY_SUFFIX}")]);
    }

    #[test]
    fn list_on_missing_directory_is_empty_not_error() {
        let (fs, _store) = fake_store();
        let store = RecoveryStore::new(fs, "never-created");
        assert!(store.list().unwrap().is_empty());
        assert_eq!(store.prune().unwrap(), 0);
    }

    /// Writes mutated entry bytes over a saved entry and returns the id.
    fn corrupt_entry(
        fs: &Arc<dyn Fs>,
        store: &RecoveryStore,
        mutate: impl Fn(&mut Vec<u8>),
    ) -> String {
        let id = store
            .save("victim", "v.rs", b"payload-bytes", None)
            .unwrap();
        let path = Path::new("recovery").join(format!("{id}{ENTRY_SUFFIX}"));
        let mut bytes = block_on(fs.read(&path)).unwrap();
        mutate(&mut bytes);
        block_on(fs.write_atomic(&path, &bytes)).unwrap();
        id
    }

    #[test]
    fn corrupt_entries_restore_as_typed_errors_never_panics() {
        // Truncated payload (valid header, short body).
        {
            let (fs, store) = fake_store();
            let id = corrupt_entry(&fs, &store, |bytes| {
                bytes.truncate(bytes.len() - 4);
            });
            assert!(matches!(
                store.restore(&id),
                Err(RecoveryError::Corrupt { .. })
            ));
            // list() skips the corrupt entry instead of failing wholesale.
            assert!(store.list().unwrap().is_empty());
        }
        // Bit flip in the payload (hash mismatch).
        {
            let (fs, store) = fake_store();
            let id = corrupt_entry(&fs, &store, |bytes| {
                let last = bytes.len() - 1;
                bytes[last] ^= 0xFF;
            });
            assert!(matches!(
                store.restore(&id),
                Err(RecoveryError::Corrupt { .. })
            ));
        }
        // No header newline at all.
        {
            let (fs, store) = fake_store();
            let id = corrupt_entry(&fs, &store, |bytes| {
                bytes.clear();
                bytes.extend_from_slice(b"not a recovery entry");
            });
            assert!(matches!(
                store.restore(&id),
                Err(RecoveryError::Corrupt { .. })
            ));
        }
        // Bad header JSON.
        {
            let (fs, store) = fake_store();
            let id = corrupt_entry(&fs, &store, |bytes| {
                bytes.clear();
                bytes.extend_from_slice(b"{oops\npayload-bytes");
            });
            assert!(matches!(
                store.restore(&id),
                Err(RecoveryError::Corrupt { .. })
            ));
        }
        // Unsupported format version.
        {
            let (fs, store) = fake_store();
            let id = corrupt_entry(&fs, &store, |bytes| {
                let text = String::from_utf8(bytes.clone()).unwrap();
                let bumped = text.replacen("\"version\":3", "\"version\":99", 1);
                assert_ne!(bumped, text, "version field shape changed");
                *bytes = bumped.into_bytes();
            });
            assert!(matches!(
                store.restore(&id),
                Err(RecoveryError::Corrupt { .. })
            ));
        }
    }

    #[test]
    fn tampered_header_fields_are_corrupt_never_trusted() {
        // Issue #646: the payload hash covered only the payload, so
        // editing target_path/key/saved_at_ms in the header JSON
        // still verified — list() then computed
        // differs_from_target against the forged target and
        // prune_clean could delete believing the forged path clean.
        // Target path tamper.
        {
            let (fs, store) = fake_store();
            let id = corrupt_entry(&fs, &store, |bytes| {
                let text = String::from_utf8(bytes.clone()).unwrap();
                let tampered = text.replacen("\"v.rs\"", "\"evil.rs\"", 1);
                assert_ne!(tampered, text, "target_path field shape changed");
                *bytes = tampered.into_bytes();
            });
            assert!(matches!(
                store.restore(&id),
                Err(RecoveryError::Corrupt { .. })
            ));
            assert!(store.list().unwrap().is_empty());
        }
        // Key tamper (also breaks the id <-> key binding).
        {
            let (fs, store) = fake_store();
            let id = corrupt_entry(&fs, &store, |bytes| {
                let text = String::from_utf8(bytes.clone()).unwrap();
                let tampered = text.replacen("\"victim\"", "\"victimX\"", 1);
                assert_ne!(tampered, text, "key field shape changed");
                *bytes = tampered.into_bytes();
            });
            assert!(matches!(
                store.restore(&id),
                Err(RecoveryError::Corrupt { .. })
            ));
        }
        // saved_at_ms tamper (would reorder cap pruning).
        {
            let (fs, store) = fake_store();
            let id = corrupt_entry(&fs, &store, |bytes| {
                let text = String::from_utf8(bytes.clone()).unwrap();
                let at = text.find("\"saved_at_ms\":").unwrap() + "\"saved_at_ms\":".len();
                let digit = &mut bytes[at];
                *digit = if *digit == b'0' { b'1' } else { b'0' };
            });
            assert!(matches!(
                store.restore(&id),
                Err(RecoveryError::Corrupt { .. })
            ));
        }
    }

    #[test]
    fn entry_copied_under_another_id_is_corrupt() {
        // Issue #646: entry A's file copied over B's file name with
        // only the header id string swapped used to restore A's
        // payload under B's id (payload hash still matched), so B's
        // recovery prompt would resurrect the wrong file's edits.
        let (fs, store) = fake_store();
        let id_a = store.save("a.rs", "a.rs", b"payload-A", None).unwrap();
        let id_b = store.save("b.rs", "b.rs", b"payload-B", None).unwrap();
        let path_a = Path::new("recovery").join(format!("{id_a}{ENTRY_SUFFIX}"));
        let path_b = Path::new("recovery").join(format!("{id_b}{ENTRY_SUFFIX}"));
        let bytes_a = block_on(fs.read(&path_a)).unwrap();
        let text_a = String::from_utf8(bytes_a).unwrap();
        let forged = text_a.replacen(
            &format!("\"id\":\"{id_a}\""),
            &format!("\"id\":\"{id_b}\""),
            1,
        );
        assert_ne!(forged, text_a, "id field shape changed");
        block_on(fs.write_atomic(&path_b, forged.as_bytes())).unwrap();
        assert!(
            matches!(store.restore(&id_b), Err(RecoveryError::Corrupt { .. })),
            "forged entry B must not restore A's payload"
        );
        // The genuine entry A is untouched and still listed alone.
        assert_eq!(store.restore(&id_a).unwrap(), b"payload-A");
        let listed: Vec<String> = store.list().unwrap().iter().map(|e| e.id.clone()).collect();
        assert_eq!(listed, [id_a]);
    }

    #[test]
    fn legacy_v1_entry_restores_only_with_matching_key_binding() {
        // Entries written by format v1 carry no header hash; they
        // stay restorable (an upgrade must not silently drop a
        // pending crash recovery), but only when the id is the
        // hash of the header key.
        let (fs, store) = fake_store();
        block_on(fs.create_dir_all(Path::new("recovery"))).unwrap();
        let payload: &[u8] = b"legacy-bytes";
        let id = id_for_key("victim");
        let path = Path::new("recovery").join(format!("{id}{ENTRY_SUFFIX}"));
        let v1 = |key: &str| -> Vec<u8> {
            let header = format!(
                "{{\"version\":1,\"id\":\"{id}\",\"key\":\"{key}\",\"target_path\":\"v.rs\",\"saved_at_ms\":5,\"payload_len\":{},\"payload_hash\":\"{}\",\"saved_fingerprint\":null}}",
                payload.len(),
                content_hash(payload)
            );
            let mut bytes = header.into_bytes();
            bytes.push(b'\n');
            bytes.extend_from_slice(payload);
            bytes
        };
        block_on(fs.write_atomic(&path, &v1("victim"))).unwrap();
        assert_eq!(store.restore(&id).unwrap(), payload);
        block_on(fs.write_atomic(&path, &v1("victim2"))).unwrap();
        assert!(matches!(
            store.restore(&id),
            Err(RecoveryError::Corrupt { .. })
        ));
    }

    #[test]
    fn every_truncation_of_an_entry_is_ok_or_typed_corrupt() {
        let (fs, store) = fake_store();
        let id = store
            .save("victim", "v.rs", b"payload-bytes", None)
            .unwrap();
        let path = Path::new("recovery").join(format!("{id}{ENTRY_SUFFIX}"));
        let full = block_on(fs.read(&path)).unwrap();
        for len in 0..full.len() {
            block_on(fs.write_atomic(&path, &full[..len])).unwrap();
            match store.restore(&id) {
                Ok(_) => panic!("truncation to {len} bytes unexpectedly restored"),
                Err(RecoveryError::Corrupt { .. }) => {}
                Err(other) => panic!("truncation to {len}: unexpected error {other:?}"),
            }
        }
        block_on(fs.write_atomic(&path, &full)).unwrap();
        assert_eq!(store.restore(&id).unwrap(), b"payload-bytes");
    }

    #[test]
    fn unrelated_files_in_recovery_dir_are_ignored() {
        let (fs, store) = fake_store();
        let id = store.save("k", "t", b"data", None).unwrap();
        block_on(fs.write_atomic(Path::new("recovery/README.txt"), b"hi")).unwrap();
        block_on(fs.write_atomic(Path::new("recovery/not-an-id.kestrel-recovery"), b"junk"))
            .unwrap();
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, id);
    }

    /// Minimal unique tempdir for LocalFs tests (std-only, removed on drop).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            loop {
                let candidate = std::env::temp_dir().join(format!(
                    "kestrel-recovery-test-{}-{}",
                    std::process::id(),
                    COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
                ));
                match std::fs::create_dir(&candidate) {
                    Ok(()) => return Self(candidate),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("cannot create tempdir: {e}"),
                }
            }
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn localfs_roundtrip_survives_reopening_the_store() {
        let temp = TempDir::new();
        let fs: Arc<dyn Fs> = Arc::new(LocalFs::new(temp.path()).unwrap());
        block_on(fs.create_dir_all(Path::new("src"))).unwrap();
        block_on(fs.write_atomic(Path::new("src/main.rs"), b"saved")).unwrap();

        let id = RecoveryStore::new(Arc::clone(&fs), "recovery")
            .save("src/main.rs", "src/main.rs", b"saved + edit", None)
            .unwrap();

        // A fresh store over the same backend/dir (i.e. after a crash
        // and relaunch) sees the entry and can restore it.
        let reopened = RecoveryStore::new(Arc::clone(&fs), "recovery");
        let entries = reopened.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].differs_from_target);
        assert_eq!(reopened.restore(&id).unwrap(), b"saved + edit");

        reopened.discard(&id).unwrap();
        assert!(reopened.list().unwrap().is_empty());
        // No temp-file litter from the atomic writes: only the
        // sequence counter remains (issue #649).
        let names: Vec<String> = block_on(fs.read_dir(Path::new("recovery")))
            .unwrap()
            .iter()
            .map(|e| e.name.to_string_lossy().into_owned())
            .filter(|name| name != SEQ_FILE)
            .collect();
        assert!(names.is_empty(), "leftovers: {names:?}");
    }

    #[test]
    #[cfg(unix)]
    fn scan_skips_unreadable_sibling_entries() {
        // Regression (#602): one unreadable entry file must not
        // brick list() — or save(), whose post-write pruning runs
        // the same scan and used to report failure for an entry
        // it had durably written. A symlink-to-directory named
        // like an entry fails to read (IsDirectory) for every
        // user, root included.
        let temp = TempDir::new();
        let fs: Arc<dyn Fs> = Arc::new(LocalFs::new(temp.path()).unwrap());
        let store = RecoveryStore::new(Arc::clone(&fs), "recovery");
        let id = store.save("k1", "a.rs", b"one", None).unwrap();
        block_on(fs.create_dir_all(Path::new("recovery/subdir"))).unwrap();
        std::os::unix::fs::symlink(
            temp.path().join("recovery/subdir"),
            temp.path()
                .join("recovery/0123456789abcdef.kestrel-recovery"),
        )
        .unwrap();
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, id);
        store.save("k2", "b.rs", b"two", None).unwrap();
        assert_eq!(store.restore(&id).unwrap(), b"one");
    }
}
