//! Crash-recovery swap store: durable snapshots of unsaved buffers
//! (issue #451).
//!
//! If iPadOS jetsams the app, the battery dies, or the process
//! crashes, edits that were never saved to their file would be lost
//! with the process. This module is the engine half of the defence:
//! the shell periodically snapshots each dirty buffer's encoded
//! bytes (`Buffer::to_bytes`) into a [`RecoveryStore`]; on the next
//! launch it lists the store and offers to restore anything whose
//! payload no longer matches the file on disk.
//!
//! Format: one file per entry, `<id>.krec`, containing a single-line
//! JSON header (`{"v":1,"id":…,"key":…,"target":…,
//! "saved_fingerprint":…,"payload_len":…}`) followed by a `\n` and
//! the payload bytes verbatim. Writes go through
//! [`Fs::write_atomic`] (sibling temp file + fsync + rename), so a
//! crash *during* a snapshot leaves the previous snapshot intact —
//! never a torn one. The id is a content fingerprint of the
//! caller-supplied key (typically the target file's path, or a
//! per-buffer UUID for untitled buffers), so re-saving the same
//! buffer overwrites its entry in place.
//!
//! Listing skips (and reports) files that do not parse: a snapshot
//! torn by an older crash, a truncated copy, or random disk litter
//! must never block recovery of the entries that are intact.
//! [`parse_recovery_file`] is the pure parser behind list/restore
//! and is fuzzed (`recovery_parse` target in `fuzz/`).
//!
//! ```
//! use kestrel_project::fs::{FakeFs, Fs};
//! use kestrel_project::recovery::RecoveryStore;
//! use std::sync::Arc;
//!
//! let fs: Arc<dyn Fs> = Arc::new(FakeFs::new());
//! let store = RecoveryStore::new(fs, "recovery");
//! let entry = store
//!     .save("/work/Day01.java", Some("/work/Day01.java"), b"unsaved work\n", 0)
//!     .unwrap();
//! let restored = store.restore(&entry.id).unwrap();
//! assert_eq!(restored.bytes, b"unsaved work\n");
//! assert_eq!(store.list().unwrap().entries.len(), 1);
//! ```

use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::fs::{block_on, Fs, FsError, FsErrorKind};

/// File-name suffix of recovery entries. Anything else in the store
/// directory (including atomic-save temp litter from snapshots
/// interrupted mid-write) is ignored by listing.
const ENTRY_SUFFIX: &str = ".krec";

/// Derives the entry id for `key`: a 16-hex-digit fingerprint of the
/// key bytes. Stable across launches (the hasher construction is
/// deterministic), so re-saving a buffer finds its entry. 64-bit
/// collisions across distinct keys need ~2^32 entries by birthday —
/// far beyond one device's buffer count — and a collision would
/// surface as a header/key mismatch on restore, not silent
/// cross-buffer data mixing (see [`parse_recovery_file`]).
fn entry_id_for_key(key: &str) -> String {
    let mut hasher = DefaultHasher::new();
    hasher.write(key.as_bytes());
    format!("{:016x}", hasher.finish())
}

/// Whether `id` is a shape this store mints (16 lowercase hex
/// digits). Checked before any path is built from a caller-supplied
/// id, so a hostile or garbled id can never escape the store
/// directory.
fn is_valid_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// On-disk JSON header (first line of every entry file). Serialized
/// with serde_json; the payload follows after the newline verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Header {
    /// Format version; only 1 exists.
    v: u32,
    /// Entry id (see [`entry_id_for_key`]); must match the key.
    id: String,
    /// Caller key (target path or per-buffer UUID).
    key: String,
    /// Human-readable target path for the restore prompt, if any.
    #[serde(default)]
    target: Option<String>,
    /// Opaque saved-baseline fingerprint supplied by the caller
    /// (0 = unknown). Informational; shells compare payload bytes
    /// against the file on disk directly.
    saved_fingerprint: u64,
    /// Payload length in bytes (everything after the header line).
    payload_len: u64,
}

/// One recovery entry's metadata (payload excluded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryEntry {
    /// Stable id derived from the key; the file is `<id>.krec`.
    pub id: String,
    /// Caller key the entry was saved under.
    pub key: String,
    /// Target path for the restore prompt, when the buffer had one.
    pub target: Option<String>,
    /// Caller-supplied saved-baseline fingerprint (0 = unknown).
    pub saved_fingerprint: u64,
    /// Payload size in bytes.
    pub payload_len: u64,
    /// Entry-file modification time when the backend reports one
    /// (real time on `LocalFs`, the logical clock on `FakeFs`).
    pub saved_at: Option<SystemTime>,
}

/// A restored entry: metadata plus payload bytes (encoded buffer
/// bytes — feed them to `Buffer::load` / `kestrel_editor_open_bytes`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryPayload {
    /// The entry this payload belongs to.
    pub entry: RecoveryEntry,
    /// Payload bytes exactly as saved.
    pub bytes: Vec<u8>,
}

/// Result of [`RecoveryStore::list`]: intact entries (oldest first)
/// plus the file names that failed to parse.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryList {
    /// Parseable entries, oldest `saved_at` first (id tie-break).
    pub entries: Vec<RecoveryEntry>,
    /// `*.krec` file names that were corrupt/truncated; the shell
    /// may discard them via [`RecoveryStore::discard`] (by stem id)
    /// or delete them itself. Corrupt files never fail the listing.
    pub corrupt_files: Vec<String>,
}

/// Errors from recovery-store operations.
#[derive(Debug)]
pub enum RecoveryError {
    /// The underlying filesystem failed.
    Fs(FsError),
    /// No entry with this id exists.
    NotFound {
        /// The id that was looked up.
        id: String,
    },
    /// An entry file did not parse (bad header, wrong version,
    /// truncated payload, id/key mismatch).
    Corrupt {
        /// File name (or id) that failed to parse.
        file: String,
        /// Why it failed.
        reason: String,
    },
    /// The caller supplied an id this store never mints.
    InvalidId {
        /// The offending id.
        id: String,
    },
    /// `save` was called with an empty key.
    InvalidKey,
}

impl fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecoveryError::Fs(e) => write!(f, "recovery store: {e}"),
            RecoveryError::NotFound { id } => write!(f, "no recovery entry {id}"),
            RecoveryError::Corrupt { file, reason } => {
                write!(f, "corrupt recovery entry {file}: {reason}")
            }
            RecoveryError::InvalidId { id } => write!(f, "invalid recovery id {id:?}"),
            RecoveryError::InvalidKey => write!(f, "empty recovery key"),
        }
    }
}

impl std::error::Error for RecoveryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RecoveryError::Fs(e) => Some(e),
            _ => None,
        }
    }
}

impl From<FsError> for RecoveryError {
    fn from(e: FsError) -> Self {
        RecoveryError::Fs(e)
    }
}

fn corrupt(file: &str, reason: impl Into<String>) -> RecoveryError {
    RecoveryError::Corrupt {
        file: file.to_string(),
        reason: reason.into(),
    }
}

/// A parsed entry header plus the offset where its payload starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRecovery {
    /// Entry metadata (`saved_at` unset — the store fills it from
    /// file metadata).
    pub entry: RecoveryEntry,
    /// Byte offset of the payload within the file bytes.
    pub payload_offset: usize,
}

/// Parses one entry file's bytes: header line + payload length
/// check. Pure and total — arbitrary input yields `Err`, never a
/// panic (fuzz target `recovery_parse`).
///
/// Rejects: missing header newline, non-JSON or wrong-shaped header,
/// `v != 1`, an id that is not the fingerprint of the header key,
/// and payloads whose length disagrees with the header (truncated
/// or padded files). Extra bytes after the payload are corruption,
/// not slack.
pub fn parse_recovery_file(bytes: &[u8]) -> Result<ParsedRecovery, RecoveryError> {
    let newline = bytes
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| corrupt("", "missing header newline"))?;
    let header: Header = serde_json::from_slice(&bytes[..newline])
        .map_err(|e| corrupt("", format!("bad header JSON: {e}")))?;
    if header.v != 1 {
        return Err(corrupt("", format!("unsupported version {}", header.v)));
    }
    if header.id != entry_id_for_key(&header.key) {
        return Err(corrupt("", "id does not match key fingerprint"));
    }
    if !is_valid_id(&header.id) {
        return Err(corrupt("", "malformed id"));
    }
    let payload_offset = newline + 1;
    let actual = (bytes.len() - payload_offset) as u64;
    if actual != header.payload_len {
        return Err(corrupt(
            &header.id,
            format!(
                "payload length mismatch: header {} vs file {actual}",
                header.payload_len
            ),
        ));
    }
    Ok(ParsedRecovery {
        entry: RecoveryEntry {
            id: header.id,
            key: header.key,
            target: header.target,
            saved_fingerprint: header.saved_fingerprint,
            payload_len: header.payload_len,
            saved_at: None,
        },
        payload_offset,
    })
}

/// Durable store of unsaved-buffer snapshots under one directory of
/// an [`Fs`] backend (tests use `FakeFs`; the app uses `LocalFs`
/// over its support directory).
///
/// All methods are synchronous: they drive the backend's futures
/// with [`block_on`]. The bundled backends complete synchronously
/// against std I/O / memory, so this is a bounded syscall sequence,
/// not a wait — but callers should still keep it off the frame path
/// (autosave belongs to the shell's background work).
pub struct RecoveryStore {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
}

impl RecoveryStore {
    /// Opens (lazily — created on first [`save`](Self::save)) the
    /// store at `dir` in `fs` path space.
    pub fn new(fs: Arc<dyn Fs>, dir: impl Into<PathBuf>) -> Self {
        Self {
            fs,
            dir: dir.into(),
        }
    }

    /// The store directory path in backend path space.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn entry_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}{ENTRY_SUFFIX}"))
    }

    fn check_id(id: &str) -> Result<(), RecoveryError> {
        if is_valid_id(id) {
            Ok(())
        } else {
            Err(RecoveryError::InvalidId { id: id.to_string() })
        }
    }

    fn fill_saved_at(&self, entry: &mut RecoveryEntry) {
        if let Ok(md) = block_on(self.fs.metadata(&self.entry_path(&entry.id))) {
            entry.saved_at = md.modified;
        }
    }

    /// Snapshots `payload` under `key`, atomically replacing any
    /// previous snapshot for the same key. `target` is the display
    /// path for a later restore prompt (`None` for untitled
    /// buffers); `saved_fingerprint` is the caller's opaque
    /// saved-baseline fingerprint (0 = unknown). Creates the store
    /// directory when missing.
    pub fn save(
        &self,
        key: &str,
        target: Option<&str>,
        payload: &[u8],
        saved_fingerprint: u64,
    ) -> Result<RecoveryEntry, RecoveryError> {
        if key.is_empty() {
            return Err(RecoveryError::InvalidKey);
        }
        let header = Header {
            v: 1,
            id: entry_id_for_key(key),
            key: key.to_string(),
            target: target.map(str::to_string),
            saved_fingerprint,
            payload_len: payload.len() as u64,
        };
        // Header serialization of owned strings cannot fail in
        // practice; surface the impossible case as corruption-grade
        // input error rather than panicking.
        let header_line = serde_json::to_string(&header)
            .map_err(|e| corrupt(&header.id, format!("header encode failed: {e}")))?;
        let mut file = header_line.into_bytes();
        file.push(b'\n');
        file.extend_from_slice(payload);

        block_on(self.fs.create_dir_all(&self.dir))?;
        block_on(self.fs.write_atomic(&self.entry_path(&header.id), &file))?;

        let mut entry = RecoveryEntry {
            id: header.id,
            key: header.key,
            target: header.target,
            saved_fingerprint: header.saved_fingerprint,
            payload_len: header.payload_len,
            saved_at: None,
        };
        self.fill_saved_at(&mut entry);
        Ok(entry)
    }

    /// Lists every entry in the store, oldest first. A missing
    /// store directory is an empty listing, not an error. Files
    /// that fail to parse land in
    /// [`RecoveryList::corrupt_files`] by name and never fail the
    /// call.
    pub fn list(&self) -> Result<RecoveryList, RecoveryError> {
        let entries = match block_on(self.fs.read_dir(&self.dir)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == FsErrorKind::NotFound => {
                return Ok(RecoveryList::default());
            }
            Err(e) => return Err(RecoveryError::Fs(e)),
        };
        let mut list = RecoveryList::default();
        for dir_entry in entries {
            if dir_entry.is_dir {
                continue;
            }
            let name = dir_entry.name.to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(ENTRY_SUFFIX) else {
                continue;
            };
            if !is_valid_id(id) {
                list.corrupt_files.push(name);
                continue;
            }
            match block_on(self.fs.read(&dir_entry.path)) {
                Ok(bytes) => match parse_recovery_file(&bytes) {
                    Ok(parsed) if parsed.entry.id == id => {
                        let mut entry = parsed.entry;
                        self.fill_saved_at(&mut entry);
                        list.entries.push(entry);
                    }
                    Ok(_) => list.corrupt_files.push(name),
                    Err(_) => list.corrupt_files.push(name),
                },
                Err(_) => list.corrupt_files.push(name),
            }
        }
        list.entries
            .sort_by(|a, b| (a.saved_at, &a.id).cmp(&(b.saved_at, &b.id)));
        list.corrupt_files.sort();
        Ok(list)
    }

    /// Restores the entry `id`: metadata plus payload bytes.
    ///
    /// Fails with [`RecoveryError::NotFound`] when the entry is gone
    /// and [`RecoveryError::Corrupt`] when its file does not parse
    /// (including an id/key mismatch — a collision or a swapped
    /// file must never restore the wrong buffer silently).
    pub fn restore(&self, id: &str) -> Result<RecoveryPayload, RecoveryError> {
        Self::check_id(id)?;
        let bytes = match block_on(self.fs.read(&self.entry_path(id))) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == FsErrorKind::NotFound => {
                return Err(RecoveryError::NotFound { id: id.to_string() });
            }
            Err(e) => return Err(RecoveryError::Fs(e)),
        };
        let parsed = parse_recovery_file(&bytes).map_err(|e| match e {
            RecoveryError::Corrupt { reason, .. } => corrupt(id, reason),
            other => other,
        })?;
        if parsed.entry.id != id {
            return Err(corrupt(id, "entry id does not match requested id"));
        }
        let mut entry = parsed.entry;
        self.fill_saved_at(&mut entry);
        Ok(RecoveryPayload {
            entry,
            bytes: bytes[parsed.payload_offset..].to_vec(),
        })
    }

    /// Deletes the entry `id`. Returns `true` when a file was
    /// removed, `false` when it was already gone (idempotent
    /// cleanup: safe to call after a restore the shell accepted,
    /// or twice).
    pub fn discard(&self, id: &str) -> Result<bool, RecoveryError> {
        Self::check_id(id)?;
        match block_on(self.fs.remove(&self.entry_path(id))) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == FsErrorKind::NotFound => Ok(false),
            Err(e) => Err(RecoveryError::Fs(e)),
        }
    }

    /// Evicts oldest entries until both caps hold: at most
    /// `max_entries` entries and at most `max_total_payload_bytes`
    /// summed payload bytes (`usize::MAX`/`u64::MAX` = unbounded).
    /// A 0 cap retains nothing. Corrupt files are left for the
    /// shell to discard explicitly. Returns how many entries were
    /// removed.
    pub fn prune(
        &self,
        max_entries: usize,
        max_total_payload_bytes: u64,
    ) -> Result<usize, RecoveryError> {
        let list = self.list()?;
        let entries = list.entries;
        let mut total: u64 = entries.iter().map(|e| e.payload_len).sum();
        let mut removed = 0usize;
        // entries are oldest-first; evict from the front.
        let mut idx = 0usize;
        while idx < entries.len()
            && (entries.len() - idx > max_entries || total > max_total_payload_bytes)
        {
            let victim = entries[idx].clone();
            if self.discard(&victim.id)? {
                removed += 1;
            }
            total -= victim.payload_len;
            idx += 1;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{FakeFs, LocalFs};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fake_store() -> (Arc<dyn Fs>, RecoveryStore) {
        let fs: Arc<dyn Fs> = Arc::new(FakeFs::new());
        let store = RecoveryStore::new(Arc::clone(&fs), "recovery");
        (fs, store)
    }

    /// Plants a file directly in the store dir, bypassing save().
    fn plant(fs: &dyn Fs, dir: &Path, name: &str, bytes: &[u8]) {
        block_on(fs.create_dir_all(dir)).unwrap();
        block_on(fs.write_atomic(&dir.join(name), bytes)).unwrap();
    }

    #[test]
    fn save_list_restore_roundtrip() {
        let (_fs, store) = fake_store();
        let entry = store
            .save(
                "/work/Day01.java",
                Some("/work/Day01.java"),
                b"line1\nline2\n",
                42,
            )
            .unwrap();
        assert_eq!(entry.key, "/work/Day01.java");
        assert_eq!(entry.target.as_deref(), Some("/work/Day01.java"));
        assert_eq!(entry.saved_fingerprint, 42);
        assert_eq!(entry.payload_len, 12);

        let list = store.list().unwrap();
        assert_eq!(list.entries.len(), 1);
        assert_eq!(list.entries[0].id, entry.id);
        assert!(list.corrupt_files.is_empty());

        let restored = store.restore(&entry.id).unwrap();
        assert_eq!(restored.bytes, b"line1\nline2\n");
        assert_eq!(restored.entry.key, "/work/Day01.java");
    }

    #[test]
    fn payload_may_contain_newlines_and_header_like_text() {
        // Only the first line is the header; payload bytes are opaque.
        let (_fs, store) = fake_store();
        let payload = b"{\"v\":1,\"id\":\"spoof\"}\nnot a header\n";
        let entry = store.save("k", None, payload, 0).unwrap();
        assert_eq!(store.restore(&entry.id).unwrap().bytes, payload);
    }

    #[test]
    fn resaving_same_key_overwrites_in_place() {
        let (_fs, store) = fake_store();
        let first = store.save("k", None, b"v1", 0).unwrap();
        let second = store.save("k", None, b"v2-longer", 0).unwrap();
        assert_eq!(first.id, second.id, "id derives from key alone");
        let list = store.list().unwrap();
        assert_eq!(list.entries.len(), 1);
        assert_eq!(store.restore(&second.id).unwrap().bytes, b"v2-longer");
    }

    #[test]
    fn distinct_keys_get_distinct_entries_oldest_first() {
        let (_fs, store) = fake_store();
        let a = store.save("a", None, b"1", 0).unwrap();
        let b = store.save("b", None, b"2", 0).unwrap();
        assert_ne!(a.id, b.id);
        let list = store.list().unwrap();
        let ids: Vec<&str> = list.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, [a.id.as_str(), b.id.as_str()], "FakeFs tick order");
    }

    #[test]
    fn untitled_buffer_roundtrips_with_no_target() {
        let (_fs, store) = fake_store();
        let entry = store.save("uuid-1234", None, b"scratch", 0).unwrap();
        assert_eq!(entry.target, None);
        assert_eq!(store.restore(&entry.id).unwrap().entry.target, None);
    }

    #[test]
    fn empty_key_is_rejected() {
        let (_fs, store) = fake_store();
        assert!(matches!(
            store.save("", None, b"x", 0),
            Err(RecoveryError::InvalidKey)
        ));
        assert!(store.list().unwrap().entries.is_empty());
    }

    #[test]
    fn missing_store_lists_empty_and_restore_not_found() {
        let (_fs, store) = fake_store();
        let list = store.list().unwrap();
        assert!(list.entries.is_empty() && list.corrupt_files.is_empty());
        let id = entry_id_for_key("never-saved");
        assert!(matches!(
            store.restore(&id),
            Err(RecoveryError::NotFound { .. })
        ));
        assert!(!store.discard(&id).unwrap());
    }

    #[test]
    fn discard_removes_and_is_idempotent() {
        let (_fs, store) = fake_store();
        let entry = store.save("k", None, b"x", 0).unwrap();
        assert!(store.discard(&entry.id).unwrap());
        assert!(!store.discard(&entry.id).unwrap());
        assert!(store.list().unwrap().entries.is_empty());
    }

    #[test]
    fn invalid_ids_never_touch_paths() {
        let (_fs, store) = fake_store();
        for bad in [
            "",
            "../escape",
            "zzzzzzzzzzzzzzzz",
            "ABCDEF0123456789",
            "abc",
        ] {
            assert!(
                matches!(store.restore(bad), Err(RecoveryError::InvalidId { .. })),
                "restore {bad:?}"
            );
            assert!(
                matches!(store.discard(bad), Err(RecoveryError::InvalidId { .. })),
                "discard {bad:?}"
            );
        }
    }

    #[test]
    fn corrupt_files_are_reported_not_fatal() {
        let (fs, store) = fake_store();
        let good = store.save("good", None, b"ok", 0).unwrap();
        plant(
            &*fs,
            Path::new("recovery"),
            "deadbeefdeadbeef.krec",
            b"not json\n",
        );
        plant(&*fs, Path::new("recovery"), "short", b"junk"); // not .krec: ignored
        let list = store.list().unwrap();
        assert_eq!(list.entries.len(), 1);
        assert_eq!(list.entries[0].id, good.id);
        assert_eq!(list.corrupt_files, ["deadbeefdeadbeef.krec"]);
        // Restoring the corrupt id is a typed error, not a panic.
        assert!(matches!(
            store.restore("deadbeefdeadbeef"),
            Err(RecoveryError::Corrupt { .. })
        ));
    }

    fn fabricated_file(payload: &[u8], claimed_len: u64) -> Vec<u8> {
        let header = format!(
            "{{\"v\":1,\"id\":\"{}\",\"key\":\"k\",\"target\":null,\"saved_fingerprint\":0,\"payload_len\":{claimed_len}}}",
            entry_id_for_key("k")
        );
        let mut file = header.into_bytes();
        file.push(b'\n');
        file.extend_from_slice(payload);
        file
    }

    #[test]
    fn truncated_and_padded_payloads_are_corrupt() {
        // Exact length parses; short (truncated) and long (padded)
        // payloads disagreeing with the header are corrupt.
        assert!(parse_recovery_file(&fabricated_file(b"12345", 5)).is_ok());
        assert!(matches!(
            parse_recovery_file(&fabricated_file(b"123", 5)),
            Err(RecoveryError::Corrupt { .. })
        ));
        assert!(matches!(
            parse_recovery_file(&fabricated_file(b"12345EXTRA", 5)),
            Err(RecoveryError::Corrupt { .. })
        ));
    }

    #[test]
    fn header_id_must_match_key_fingerprint() {
        // A file whose header id does not derive from its key (swap
        // or collision) is corrupt even if the name matches.
        let mut file = Vec::new();
        file.extend_from_slice(b"{\"v\":1,\"id\":\"0000000000000000\",\"key\":\"k\",\"target\":null,\"saved_fingerprint\":0,\"payload_len\":1}\nX");
        assert!(matches!(
            parse_recovery_file(&file),
            Err(RecoveryError::Corrupt { .. })
        ));
    }

    #[test]
    fn prune_evicts_oldest_to_caps() {
        let (_fs, store) = fake_store();
        for i in 0..5 {
            store.save(&format!("k{i}"), None, &[b'x'; 10], 0).unwrap();
        }
        // Count cap: keep newest 2.
        assert_eq!(store.prune(2, u64::MAX).unwrap(), 3);
        let list = store.list().unwrap();
        assert_eq!(list.entries.len(), 2);
        assert_eq!(list.entries[0].key, "k3");
        // Byte cap: 2 entries x 10 bytes; cap 15 keeps newest 1.
        assert_eq!(store.prune(usize::MAX, 15).unwrap(), 1);
        assert_eq!(store.list().unwrap().entries[0].key, "k4");
        // Zero cap clears.
        assert_eq!(store.prune(0, u64::MAX).unwrap(), 1);
        assert!(store.list().unwrap().entries.is_empty());
        // Pruning an empty store removes nothing.
        assert_eq!(store.prune(0, 0).unwrap(), 0);
    }

    /// Minimal unique tempdir for LocalFs tests (removed on drop).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            loop {
                let candidate = std::env::temp_dir().join(format!(
                    "kestrel-recovery-test-{}-{}",
                    std::process::id(),
                    COUNTER.fetch_add(1, Ordering::Relaxed)
                ));
                match std::fs::create_dir(&candidate) {
                    Ok(()) => return Self(candidate),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("cannot create tempdir: {e}"),
                }
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn localfs_roundtrip_and_saved_at() {
        let temp = TempDir::new();
        let fs: Arc<dyn Fs> = Arc::new(LocalFs::new(&temp.0).unwrap());
        let store = RecoveryStore::new(fs, "recovery");
        let entry = store
            .save("/work/Day01.java", Some("/work/Day01.java"), b"wip\r\n", 7)
            .unwrap();
        assert!(entry.saved_at.is_some(), "LocalFs reports real mtimes");
        let restored = store.restore(&entry.id).unwrap();
        assert_eq!(restored.bytes, b"wip\r\n");
        // The entry really is one .krec file under the store dir.
        let names: Vec<String> = std::fs::read_dir(temp.0.join("recovery"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [format!("{}.krec", entry.id)]);
        assert!(store.discard(&entry.id).unwrap());
    }

    mod proptest_cases {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// The parser is total: arbitrary bytes never panic, and
            /// a successful parse always lands payload_len exactly
            /// on the remaining bytes with offset inside the input.
            #[test]
            fn parse_is_total_and_consistent(data in prop::collection::vec(any::<u8>(), 0..512)) {
                match parse_recovery_file(&data) {
                    Ok(parsed) => {
                        prop_assert_eq!(
                            parsed.entry.payload_len as usize,
                            data.len() - parsed.payload_offset
                        );
                        prop_assert!(data[..parsed.payload_offset].ends_with(b"\n"));
                        prop_assert_eq!(parsed.entry.id.len(), 16);
                    }
                    Err(RecoveryError::Corrupt { .. }) => {}
                    Err(other) => prop_assert!(false, "unexpected: {other:?}"),
                }
            }

            /// Save/restore round-trips arbitrary payloads and keys
            /// (including newline-bearing payloads) on FakeFs.
            #[test]
            fn save_restore_roundtrips(
                key in "[a-zA-Z0-9/_.-]{1,40}",
                payload in prop::collection::vec(any::<u8>(), 0..200),
                fingerprint in any::<u64>(),
            ) {
                let (_fs, store) = fake_store();
                let target = format!("/work/{key}");
                let entry = store.save(&key, Some(&target), &payload, fingerprint).unwrap();
                prop_assert_eq!(entry.payload_len, payload.len() as u64);
                prop_assert_eq!(entry.saved_fingerprint, fingerprint);
                let restored = store.restore(&entry.id).unwrap();
                prop_assert_eq!(&restored.bytes, &payload);
                prop_assert_eq!(restored.entry.target.as_deref(), Some(target.as_str()));
            }
        }
    }
}
