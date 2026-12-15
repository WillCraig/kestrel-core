//! Crash-recovery exports (issue #451): the C surface of
//! `kestrel_project::recovery::RecoveryStore`.
//!
//! The surface is stateless: every call takes the recovery directory
//! (`dir`), roots a `LocalFs` there (creating it when missing), and
//! runs one store operation with the default caps. The shell's flow:
//!
//! 1. Debounced autosave while a buffer is dirty:
//!    [`kestrel_recovery_save`] with the buffer's `Buffer::to_bytes()`
//!    payload (thread it through `kestrel_editor_save_bytes`).
//! 2. On launch, before opening restored tabs:
//!    [`kestrel_recovery_list`] — JSON entries whose
//!    `differs_from_target` is true are recovery candidates.
//! 3. [`kestrel_recovery_restore`] a candidate's payload and feed it
//!    to `kestrel_editor_open_bytes`; [`kestrel_recovery_discard`] the
//!    entry after a successful explicit save or a declined restore.
//!
//! Errors map onto the frozen [`KestrelStatus`] set:
//! [`RecoveryError::NotFound`] → [`KestrelStatus::NotFound`],
//! [`RecoveryError::Corrupt`] → [`KestrelStatus::Corrupt`], malformed
//! ids/arguments → [`KestrelStatus::InvalidArgument`], other I/O
//! failures → [`KestrelStatus::IoError`] (issue #503), a
//! missing/non-directory `dir` → [`KestrelStatus::InvalidPath`].
//! Out-parameters are zeroed on entry, so every error leaves them
//! [`KestrelString::EMPTY`].

use std::ffi::c_char;
use std::path::Path;
use std::sync::Arc;

use kestrel_project::fs::LocalFs;
use kestrel_project::recovery::{RecoveryEntry, RecoveryError, RecoveryStore};

use crate::{guard_status, json_out, required_string, KestrelStatus, KestrelString};

/// Maps a recovery-store error onto the frozen status set.
fn map_recovery_error(error: &RecoveryError) -> KestrelStatus {
    match error {
        RecoveryError::NotFound { .. } => KestrelStatus::NotFound,
        RecoveryError::Corrupt { .. } => KestrelStatus::Corrupt,
        RecoveryError::InvalidId { .. } | RecoveryError::InvalidInput { .. } => {
            KestrelStatus::InvalidArgument
        }
        // Genuine I/O failures (disk full, permissions) are not
        // caller bugs: report IoError like `kestrel_editor_save_to_path`
        // so the shell can tell retryable failures from bad arguments
        // (issue #503).
        RecoveryError::Io(_) => KestrelStatus::IoError,
    }
}

/// Builds the per-call store rooted at `dir` (created when missing).
///
/// The backend is rooted at the filesystem root and the store dir is
/// passed absolute (issue #500): rooting at the recovery directory
/// made `entry_meta` read `target_path` under the *recovery* dir, so
/// `differs_from_target` missed every real (absolute) target and was
/// effectively constant `true`. With a `/` root, absolute target
/// paths resolve through the same backend as the entries. The
/// shell should pass absolute target paths, as it does for saves:
/// a relative target would anchor at `/`, so list output forces
/// `differs_from_target == true` for those (issue #602).
fn store_for_dir(dir: &str) -> Result<RecoveryStore, KestrelStatus> {
    if dir.is_empty() {
        return Err(KestrelStatus::InvalidArgument);
    }
    std::fs::create_dir_all(dir).map_err(|_| KestrelStatus::InvalidPath)?;
    let abs_dir = std::fs::canonicalize(dir).map_err(|_| KestrelStatus::InvalidPath)?;
    let fs = LocalFs::new(Path::new("/")).map_err(|_| KestrelStatus::InvalidPath)?;
    Ok(RecoveryStore::new(Arc::new(fs), abs_dir))
}

fn save_impl(
    dir: &str,
    key: &str,
    target_path: &str,
    payload: &[u8],
    out_id: *mut KestrelString,
) -> KestrelStatus {
    if !out_id.is_null() {
        // SAFETY: caller guarantees `out_id` writable when non-null.
        unsafe { *out_id = KestrelString::EMPTY };
    }
    let store = match store_for_dir(dir) {
        Ok(store) => store,
        Err(status) => return status,
    };
    match store.save(key, target_path, payload, None) {
        Ok(id) => {
            if out_id.is_null() {
                KestrelStatus::Ok
            } else {
                // SAFETY: `out_id` checked non-null and writable.
                unsafe { crate::string_out(out_id, id.as_bytes()) }
            }
        }
        Err(e) => map_recovery_error(&e),
    }
}

fn list_impl(dir: &str, out_json: *mut KestrelString) -> KestrelStatus {
    if out_json.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out_json` writable.
    unsafe { *out_json = KestrelString::EMPTY };
    let store = match store_for_dir(dir) {
        Ok(store) => store,
        Err(status) => return status,
    };
    match store.list() {
        Ok(mut entries) => {
            force_differs_for_relative_targets(&mut entries);
            match serde_json::to_value(&entries) {
                Ok(value) => {
                    // SAFETY: `out_json` checked non-null and writable.
                    unsafe { json_out(out_json, &value) }
                }
                Err(_) => KestrelStatus::InvalidArgument,
            }
        }
        Err(e) => map_recovery_error(&e),
    }
}

/// Forces `differs_from_target` for entries whose target cannot be
/// resolved through this C API's `/`-rooted backend (issue #602):
/// a relative target would anchor at the filesystem root, where a
/// coincidental equal-bytes file could suppress the restore offer
/// for genuinely unsaved edits. Empty payloads keep the core
/// semantics (nothing to lose by skipping the offer).
fn force_differs_for_relative_targets(entries: &mut [RecoveryEntry]) {
    for entry in entries {
        if entry.payload_len > 0
            && !entry.target_path.is_empty()
            && Path::new(&entry.target_path).is_relative()
        {
            entry.differs_from_target = true;
        }
    }
}

fn restore_impl(dir: &str, id: &str, out_bytes: *mut KestrelString) -> KestrelStatus {
    if out_bytes.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out_bytes` writable.
    unsafe { *out_bytes = KestrelString::EMPTY };
    let store = match store_for_dir(dir) {
        Ok(store) => store,
        Err(status) => return status,
    };
    match store.restore(id) {
        Ok(payload) => {
            // SAFETY: `out_bytes` checked non-null and writable.
            unsafe { crate::string_out(out_bytes, &payload) }
        }
        Err(e) => map_recovery_error(&e),
    }
}

fn discard_impl(dir: &str, id: &str) -> KestrelStatus {
    let store = match store_for_dir(dir) {
        Ok(store) => store,
        Err(status) => return status,
    };
    match store.discard(id) {
        Ok(()) => KestrelStatus::Ok,
        Err(e) => map_recovery_error(&e),
    }
}

/// Zeroes `out` (when non-null) and reads one length-prefixed byte
/// argument (`data`/`len`): null with non-zero length is
/// [`KestrelStatus::InvalidArgument`], null with length 0 is empty.
///
/// # Safety
/// `out` must be writable for one [`KestrelString`] or null; `data`
/// must point at `len` readable bytes (or be null with `len == 0`).
unsafe fn bytes_arg<'a>(data: *const u8, len: usize) -> Result<&'a [u8], KestrelStatus> {
    if data.is_null() {
        return if len == 0 {
            Ok(&[])
        } else {
            Err(KestrelStatus::InvalidArgument)
        };
    }
    // SAFETY: caller guarantees `len` readable bytes at `data`.
    Ok(unsafe { std::slice::from_raw_parts(data, len) })
}

/// Saves `len` payload bytes as the recovery entry for `key` under
/// `dir` (issue #451), creating `dir` when missing.
///
/// On success, when `out_id` is non-null it receives the entry id as a
/// core-owned [`KestrelString`] (release with
/// [`crate::kestrel_string_free`]); a null `out_id` means the caller
/// does not want the id back right now (it can be re-read with
/// [`kestrel_recovery_list`]). Re-saving the same `key` overwrites the
/// same entry in place. `target_path` names the file the buffer
/// belongs to (empty for untitled buffers) and is recorded verbatim.
///
/// Returns [`KestrelStatus::NullString`] for a null `dir`/`key`/
/// `target_path`, [`KestrelStatus::InvalidUtf8`] for non-UTF-8 strings,
/// [`KestrelStatus::InvalidArgument`] for a null `data` with non-zero
/// `len` or an empty `key`, [`KestrelStatus::InvalidPath`] when `dir`
/// cannot be created or is not a directory, and
/// [`KestrelStatus::IoError`] for other I/O failures. On any
/// error `*out_id` (when non-null) is [`KestrelString::EMPTY`].
///
/// # Safety
/// `dir`/`key`/`target_path` must be valid NUL-terminated strings (or
/// null, reported); `data` must point at `len` readable bytes (or be
/// null with `len == 0`); `out_id` must be writable for one
/// [`KestrelString`] or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_recovery_save(
    dir: *const c_char,
    key: *const c_char,
    target_path: *const c_char,
    data: *const u8,
    len: usize,
    out_id: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: caller guarantees the string/byte contracts above;
        // nulls are reported by the helpers, never dereferenced.
        // Zero any out_id up front so even a panic caught by
        // `guard_status` leaves it EMPTY (save_impl re-zeroes).
        if !out_id.is_null() {
            // SAFETY: caller guarantees `out_id` writable when non-null.
            unsafe { *out_id = KestrelString::EMPTY };
        }
        let dir = match unsafe { required_string(dir) } {
            Ok(v) => v,
            Err(status) => return status,
        };
        let key = match unsafe { required_string(key) } {
            Ok(v) => v,
            Err(status) => return status,
        };
        let target_path = match unsafe { required_string(target_path) } {
            Ok(v) => v,
            Err(status) => return status,
        };
        let payload = match unsafe { bytes_arg(data, len) } {
            Ok(v) => v,
            Err(status) => return status,
        };
        save_impl(&dir, &key, &target_path, payload, out_id)
    })
}

/// Lists the recovery entries under `dir` (issue #451) as a JSON array
/// in a core-owned [`KestrelString`] written to `out_json` (zeroed
/// first; release with [`crate::kestrel_string_free`]). Each element
/// is an object with `id`, `key`, `target_path`, `saved_at_ms`,
/// `payload_len`, `payload_hash`, `saved_fingerprint` (string or
/// null) and `differs_from_target` (bool); entries are oldest first.
/// A missing `dir` is created and lists as empty. Corrupt entries are
/// skipped (see `RecoveryStore::list` in core).
///
/// Returns [`KestrelStatus::InvalidArgument`] for a null `out_json`,
/// [`KestrelStatus::NullString`] for a null `dir`,
/// [`KestrelStatus::InvalidUtf8`] for a non-UTF-8 `dir`,
/// [`KestrelStatus::InvalidPath`] when `dir` cannot be created or is
/// not a directory, and [`KestrelStatus::Panic`] on panic.
///
/// # Safety
/// `dir` must be a valid NUL-terminated string (or null, reported),
/// and `out_json` must be writable for one [`KestrelString`] (or null,
/// reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_recovery_list(
    dir: *const c_char,
    out_json: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out_json.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out_json` writable.
        unsafe { *out_json = KestrelString::EMPTY };
        // SAFETY: caller guarantees `dir` is a valid NUL-terminated
        // string or null, reported by the helper.
        let dir = match unsafe { required_string(dir) } {
            Ok(dir) => dir,
            Err(status) => return status,
        };
        list_impl(&dir, out_json)
    })
}

/// Restores the payload bytes for recovery entry `id` under `dir`
/// (issue #451) as a core-owned [`KestrelString`] written to
/// `out_bytes` (zeroed first; release with
/// [`crate::kestrel_string_free`]). Feed the bytes to
/// `kestrel_editor_open_bytes` to reopen the buffer.
///
/// Returns [`KestrelStatus::NotFound`] when no such entry exists,
/// [`KestrelStatus::Corrupt`] when the entry's bytes do not verify,
/// [`KestrelStatus::InvalidArgument`] for a null `out_bytes` or a
/// malformed `id`, [`KestrelStatus::NullString`] for a null
/// `dir`/`id`, [`KestrelStatus::InvalidUtf8`] for non-UTF-8 strings,
/// [`KestrelStatus::InvalidPath`] when `dir` cannot be created or is
/// not a directory, and [`KestrelStatus::Panic`] on panic. On any
/// error `*out_bytes` is [`KestrelString::EMPTY`].
///
/// # Safety
/// `dir`/`id` must be valid NUL-terminated strings (or null,
/// reported), and `out_bytes` must be writable for one
/// [`KestrelString`] (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_recovery_restore(
    dir: *const c_char,
    id: *const c_char,
    out_bytes: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out_bytes.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out_bytes` writable.
        unsafe { *out_bytes = KestrelString::EMPTY };
        // SAFETY: caller guarantees `dir`/`id` are valid
        // NUL-terminated strings or null, reported by the helper.
        let dir = match unsafe { required_string(dir) } {
            Ok(dir) => dir,
            Err(status) => return status,
        };
        let id = match unsafe { required_string(id) } {
            Ok(id) => id,
            Err(status) => return status,
        };
        restore_impl(&dir, &id, out_bytes)
    })
}

/// Discards recovery entry `id` under `dir` (issue #451). Discarding
/// a missing (but well-formed) id is [`KestrelStatus::Ok`]: cleanup
/// races between save/restore/discard are expected.
///
/// Returns [`KestrelStatus::InvalidArgument`] for a malformed `id`,
/// [`KestrelStatus::NullString`] for a null `dir`/`id`,
/// [`KestrelStatus::InvalidUtf8`] for non-UTF-8 strings,
/// [`KestrelStatus::InvalidPath`] when `dir` cannot be created or is
/// not a directory, and [`KestrelStatus::Panic`] on panic.
///
/// # Safety
/// `dir`/`id` must be valid NUL-terminated strings (or null,
/// reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_recovery_discard(
    dir: *const c_char,
    id: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: caller guarantees `dir`/`id` are valid
        // NUL-terminated strings or null, reported by the helper.
        let dir = match unsafe { required_string(dir) } {
            Ok(dir) => dir,
            Err(status) => return status,
        };
        let id = match unsafe { required_string(id) } {
            Ok(id) => id,
            Err(status) => return status,
        };
        discard_impl(&dir, &id)
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn relative_targets_force_differs_in_list_output() {
        // Regression (#602): a relative target anchors at the
        // `/`-rooted backend, where a coincidental equal-bytes
        // file used to report clean and suppress the restore
        // offer. Absolute targets and empty payloads keep the
        // core-computed verdict.
        fn entry(target_path: &str, payload_len: u64) -> super::RecoveryEntry {
            super::RecoveryEntry {
                id: "0123456789abcdef".to_string(),
                key: "k".to_string(),
                target_path: target_path.to_string(),
                saved_at_ms: 0,
                payload_len,
                payload_hash: String::new(),
                saved_fingerprint: None,
                differs_from_target: false,
            }
        }
        let mut entries = vec![
            entry("src/main.rs", 3),
            entry("/abs/main.rs", 3),
            entry("src/empty.rs", 0),
            entry("", 3),
        ];
        super::force_differs_for_relative_targets(&mut entries);
        assert!(entries[0].differs_from_target, "relative + payload");
        assert!(!entries[1].differs_from_target, "absolute untouched");
        assert!(!entries[2].differs_from_target, "empty payload untouched");
        assert!(!entries[3].differs_from_target, "empty target untouched");
    }

    use super::*;
    use crate::{kestrel_string_free, KestrelString};
    use std::ffi::CString;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Minimal unique tempdir (std-only, removed on drop).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            loop {
                let candidate = std::env::temp_dir().join(format!(
                    "kestrel-capi-recovery-test-{}-{}",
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

        fn dir_string(&self) -> CString {
            CString::new(self.0.to_string_lossy().as_ref()).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Reads a core-owned out-string and frees it.
    /// # Safety-caller: `out` must hold a just-written core string.
    unsafe fn take_string(out: &KestrelString) -> Vec<u8> {
        let bytes = if out.len == 0 {
            Vec::new()
        } else {
            // SAFETY: produced by the export under test.
            unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
        };
        assert_eq!(
            unsafe { kestrel_string_free(out) },
            KestrelStatus::Ok,
            "freeing the out-string"
        );
        bytes
    }

    #[test]
    fn save_list_restore_discard_roundtrip() {
        let temp = TempDir::new();
        let dir = temp.dir_string();
        let payload = b"saved + unsaved edit";
        unsafe {
            let mut out_id = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_save(
                    dir.as_ptr(),
                    c"src/main.rs".as_ptr(),
                    c"src/main.rs".as_ptr(),
                    payload.as_ptr(),
                    payload.len(),
                    &mut out_id,
                ),
                KestrelStatus::Ok
            );
            let id_bytes = take_string(&out_id);
            let id = String::from_utf8(id_bytes).unwrap();
            assert_eq!(id.len(), 16);

            let mut out_json = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_list(dir.as_ptr(), &mut out_json),
                KestrelStatus::Ok
            );
            let json_text = String::from_utf8(take_string(&out_json)).unwrap();
            let listed: serde_json::Value = serde_json::from_str(&json_text).unwrap();
            let arr = listed.as_array().unwrap();
            assert_eq!(arr.len(), 1);
            assert_eq!(arr[0]["id"], serde_json::json!(id));
            assert_eq!(arr[0]["key"], serde_json::json!("src/main.rs"));
            assert_eq!(arr[0]["target_path"], serde_json::json!("src/main.rs"));
            assert_eq!(arr[0]["payload_len"], serde_json::json!(20));
            assert_eq!(arr[0]["differs_from_target"], serde_json::json!(true));
            // Target files are outside the recovery root here, so the
            // saved fingerprint is null (the C save takes no fingerprint).
            assert!(arr[0]["saved_fingerprint"].is_null());

            let id_c = CString::new(id.clone()).unwrap();
            let mut out_bytes = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_restore(dir.as_ptr(), id_c.as_ptr(), &mut out_bytes),
                KestrelStatus::Ok
            );
            assert_eq!(take_string(&out_bytes), payload);

            assert_eq!(
                kestrel_recovery_discard(dir.as_ptr(), id_c.as_ptr()),
                KestrelStatus::Ok
            );
            // Discard is idempotent, restore now reports NotFound and
            // leaves the out-param zeroed.
            assert_eq!(
                kestrel_recovery_discard(dir.as_ptr(), id_c.as_ptr()),
                KestrelStatus::Ok
            );
            let sentinel = KestrelString {
                ptr: b"stale!".as_ptr().cast(),
                len: 99,
            };
            let mut out = sentinel;
            assert_eq!(
                kestrel_recovery_restore(dir.as_ptr(), id_c.as_ptr(), &mut out),
                KestrelStatus::NotFound
            );
            assert!(out.ptr.is_null() && out.len == 0);

            let mut out_json = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_list(dir.as_ptr(), &mut out_json),
                KestrelStatus::Ok
            );
            assert_eq!(take_string(&out_json), b"[]");
        }
    }

    #[test]
    fn list_differs_from_target_compares_absolute_target_path() {
        // Issue #500: differs_from_target used to read the target
        // through a LocalFs rooted at the recovery directory, so an
        // absolute target path always missed (OutsideRoot) and every
        // non-empty payload reported differs == true — even when the
        // file on disk already matched the recovery bytes.
        let temp = TempDir::new();
        let recovery_dir = temp.0.join("recovery");
        let target = temp.0.join("src").join("main.rs");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"on disk").unwrap();
        let dir = CString::new(recovery_dir.to_string_lossy().as_ref()).unwrap();
        let target_c = CString::new(target.to_string_lossy().as_ref()).unwrap();
        unsafe {
            // Payload identical to the target's current bytes.
            assert_eq!(
                kestrel_recovery_save(
                    dir.as_ptr(),
                    c"k1".as_ptr(),
                    target_c.as_ptr(),
                    b"on disk".as_ptr(),
                    7,
                    std::ptr::null_mut(),
                ),
                KestrelStatus::Ok
            );
            // Payload with an unsaved edit.
            assert_eq!(
                kestrel_recovery_save(
                    dir.as_ptr(),
                    c"k2".as_ptr(),
                    target_c.as_ptr(),
                    b"unsaved edit".as_ptr(),
                    12,
                    std::ptr::null_mut(),
                ),
                KestrelStatus::Ok
            );

            let mut out_json = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_list(dir.as_ptr(), &mut out_json),
                KestrelStatus::Ok
            );
            let listed: serde_json::Value =
                serde_json::from_slice(&take_string(&out_json)).unwrap();
            let arr = listed.as_array().unwrap();
            assert_eq!(arr.len(), 2);
            let by_key = |key: &str| {
                arr.iter()
                    .find(|e| e["key"] == serde_json::json!(key))
                    .unwrap()
                    .clone()
            };
            assert_eq!(
                by_key("k1")["differs_from_target"],
                serde_json::json!(false),
                "payload equal to the target file must not report differs"
            );
            assert_eq!(
                by_key("k2")["differs_from_target"],
                serde_json::json!(true),
                "payload with unsaved edits must report differs"
            );
        }
    }

    #[test]
    fn save_creates_missing_dir_and_allows_null_out_id() {
        let temp = TempDir::new();
        let nested = temp.0.join("deep").join("recovery");
        let dir = CString::new(nested.to_string_lossy().as_ref()).unwrap();
        unsafe {
            assert_eq!(
                kestrel_recovery_save(
                    dir.as_ptr(),
                    c"k".as_ptr(),
                    c"".as_ptr(),
                    b"x".as_ptr(),
                    1,
                    std::ptr::null_mut(),
                ),
                KestrelStatus::Ok
            );
            let mut out_json = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_list(dir.as_ptr(), &mut out_json),
                KestrelStatus::Ok
            );
            let listed: serde_json::Value =
                serde_json::from_slice(&take_string(&out_json)).unwrap();
            assert_eq!(listed.as_array().unwrap().len(), 1);
            assert_eq!(listed[0]["target_path"], serde_json::json!(""));
        }
    }

    #[test]
    fn corrupt_entry_restores_as_corrupt_status_and_is_not_listed() {
        let temp = TempDir::new();
        let dir = temp.dir_string();
        unsafe {
            let mut out_id = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_save(
                    dir.as_ptr(),
                    c"k".as_ptr(),
                    c"t".as_ptr(),
                    b"payload".as_ptr(),
                    7,
                    &mut out_id,
                ),
                KestrelStatus::Ok
            );
            let id = String::from_utf8(take_string(&out_id)).unwrap();
            // Tamper with the entry file on disk.
            let entry = temp.0.join(format!("{id}.kestrel-recovery"));
            let mut bytes = std::fs::read(&entry).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 0xFF;
            std::fs::write(&entry, &bytes).unwrap();

            let id_c = CString::new(id).unwrap();
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_restore(dir.as_ptr(), id_c.as_ptr(), &mut out),
                KestrelStatus::Corrupt
            );
            assert!(out.ptr.is_null() && out.len == 0);

            let mut out_json = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_list(dir.as_ptr(), &mut out_json),
                KestrelStatus::Ok
            );
            assert_eq!(take_string(&out_json), b"[]");
        }
    }

    /// Issue #503: a genuine I/O failure (here: unwritable recovery
    /// dir, so the atomic entry write fails) must report `IoError`,
    /// not `InvalidArgument`, and still zero the out-param.
    #[cfg(unix)]
    #[test]
    fn io_failure_on_save_maps_to_io_error() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new();
        let dir_path = temp.0.join("recovery");
        std::fs::create_dir_all(&dir_path).unwrap();
        let dir = CString::new(dir_path.to_string_lossy().as_ref()).unwrap();
        std::fs::set_permissions(&dir_path, std::fs::Permissions::from_mode(0o500)).unwrap();
        let sentinel = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        let mut out_id = sentinel;
        let status = unsafe {
            kestrel_recovery_save(
                dir.as_ptr(),
                c"k".as_ptr(),
                c"t".as_ptr(),
                b"data".as_ptr(),
                4,
                &mut out_id,
            )
        };
        std::fs::set_permissions(&dir_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        if status == KestrelStatus::Ok {
            // Running as root bypasses directory permissions; the
            // mapping is unobservable there (CI runs non-root).
            return;
        }
        assert_eq!(status, KestrelStatus::IoError);
        assert!(
            out_id.ptr.is_null() && out_id.len == 0,
            "out_id zeroed on error"
        );
    }

    #[test]
    fn argument_errors_zero_out_params_and_mutate_nothing() {
        let temp = TempDir::new();
        let dir = temp.dir_string();
        let sentinel = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        unsafe {
            // Null dir / key -> NullString; out zeroed.
            let mut out = sentinel;
            assert_eq!(
                kestrel_recovery_save(
                    std::ptr::null(),
                    c"k".as_ptr(),
                    c"t".as_ptr(),
                    b"x".as_ptr(),
                    1,
                    &mut out,
                ),
                KestrelStatus::NullString
            );
            assert!(out.ptr.is_null() && out.len == 0);
            assert_eq!(
                kestrel_recovery_save(
                    dir.as_ptr(),
                    std::ptr::null(),
                    c"t".as_ptr(),
                    b"x".as_ptr(),
                    1,
                    &mut out,
                ),
                KestrelStatus::NullString
            );
            // Null data with non-zero len -> InvalidArgument.
            assert_eq!(
                kestrel_recovery_save(
                    dir.as_ptr(),
                    c"k".as_ptr(),
                    c"t".as_ptr(),
                    std::ptr::null(),
                    3,
                    &mut out,
                ),
                KestrelStatus::InvalidArgument
            );
            assert!(out.ptr.is_null() && out.len == 0);
            // Invalid UTF-8 key -> InvalidUtf8.
            let bad_key: [u8; 2] = [0xFF, 0x00];
            assert_eq!(
                kestrel_recovery_save(
                    dir.as_ptr(),
                    bad_key.as_ptr().cast(),
                    c"t".as_ptr(),
                    b"x".as_ptr(),
                    1,
                    &mut out,
                ),
                KestrelStatus::InvalidUtf8
            );
            // Null out-params -> InvalidArgument.
            assert_eq!(
                kestrel_recovery_list(dir.as_ptr(), std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_recovery_restore(
                    dir.as_ptr(),
                    c"0123456789abcdef".as_ptr(),
                    std::ptr::null_mut(),
                ),
                KestrelStatus::InvalidArgument
            );
            // Malformed id -> InvalidArgument (never a path escape).
            let mut out2 = sentinel;
            assert_eq!(
                kestrel_recovery_restore(dir.as_ptr(), c"../escape".as_ptr(), &mut out2),
                KestrelStatus::InvalidArgument
            );
            assert!(out2.ptr.is_null() && out2.len == 0);
            assert_eq!(
                kestrel_recovery_discard(dir.as_ptr(), c"../escape".as_ptr()),
                KestrelStatus::InvalidArgument
            );
            // Nothing was saved by any of the failing calls.
            let mut out_json = KestrelString::EMPTY;
            assert_eq!(
                kestrel_recovery_list(dir.as_ptr(), &mut out_json),
                KestrelStatus::Ok
            );
            assert_eq!(take_string(&out_json), b"[]");
        }
    }
}
