//! Git panel C ABI for the Swift shell (issue #197).
//!
//! Wraps `kestrel-git` behind one opaque handle so the app's git panel
//! can show status, diff hunks, branches and log, and stage / commit /
//! branch without shelling out to a `git` binary (impossible on iPadOS).
//! All exports follow the crate contract in [`crate`]: panic-guarded,
//! [`KestrelStatus`] errors, core-owned [`KestrelString`] outs freed
//! with [`kestrel_string_free`](crate::kestrel_string_free).
//!
//! # Synchronous calls and threading
//!
//! Every operation runs synchronously on the calling thread: status
//! walks the worktree, commits write objects and the index. A handle
//! is **not** thread-safe — serialize calls per handle in the shell
//! (one thread at a time), and call the heavier queries (status, log,
//! branches) off the main thread, per the threading model in
//! ARCHITECTURE.md. There is no background queue in this layer yet;
//! `Repository::spawn_status` exists in `kestrel-git` if the shell
//! needs cancellable status later.
//!
//! # JSON payloads
//!
//! Panel-shaped results cross as UTF-8 JSON text so Swift can decode
//! them with `JSONSerialization` / `Codable` without a struct per
//! call:
//!
//! - status: `{"branch": string|null, "head_oid": string|null,
//!   "entries": [{"path": string, "rename_from": string|null,
//!   "index": string, "worktree": string}]}`. `index` is one of
//!   `unmodified|added|modified|deleted|renamed|type_changed|conflicted`;
//!   `worktree` is one of
//!   `unmodified|modified|deleted|type_changed|untracked|ignored|intent_to_add|conflicted`.
//!   Paths are repository-relative, lossy UTF-8.
//! - branches: `[{"name", "full_name", "is_remote": bool,
//!   "tip_oid": string|null, "is_current": bool,
//!   "upstream": string|null, "upstream_remote": string|null,
//!   "ahead_behind": {"ahead": n, "behind": n}|null}]`.
//! - log / file history: `[{"id", "short_id", "summary", "body",
//!   "author_name", "author_email", "author_time": i64,
//!   "parents": [string]}]`.
//! - diff: `{"path": string, "staged": bool, "hunks": [{"old_start",
//!   "old_count", "new_start", "new_count", "mark":
//!   "added"|"modified"|"deleted", "lines": [{"kind":
//!   "context"|"delete"|"insert", "old_line": n|null,
//!   "new_line": n|null, "text": string}]}]}`. Line numbers in
//!   `lines` are 1-based; `old_start`/`old_count`/`new_start`/
//!   `new_count` are the **change-only** range (0-based start, line
//!   counts) of each hunk — the same four numbers that address a hunk
//!   in [`kestrel_git_stage_hunk`], [`kestrel_git_unstage_hunk`] and
//!   [`kestrel_git_discard_hunk`], which reject a stale hunk whose
//!   ranges are no longer in the current diff.
//!
//! # Errors
//!
//! Engine failures map onto [`KestrelStatus`]: `BranchNotFound` →
//! [`KestrelStatus::NotFound`], `InvalidPath` →
//! [`KestrelStatus::InvalidPath`], everything else (identity missing,
//! nothing to commit, checkout conflicts, index I/O, …) →
//! [`KestrelStatus::InvalidArgument`] with the engine's message in the
//! handle's last-error string ([`kestrel_git_last_error`]). On any
//! error out-parameters are zeroed and the repository is left as the
//! engine left it (staging/commit validate before writing).
//!
//! # Fetch / pull / push
//!
//! [`kestrel_git_fetch`] / [`kestrel_git_pull`] / [`kestrel_git_push`]
//! run the engine's blocking transport (HTTPS via rustls, SSH via an
//! in-process russh client — never a spawned `ssh`; local paths via
//! gix's file transport, which needs a `git-upload-pack` binary and
//! so works on desktop/CI hosts but not inside the iOS sandbox).
//! Pull is fetch + fast-forward only; divergence is reported, not
//! merged. Secrets never touch this layer's JSON: HTTPS credentials,
//! SSH private keys and host-key decisions come from C callbacks the
//! shell installs ([`kestrel_git_set_credential_callback`],
//! [`kestrel_git_set_ssh_callback`]), typically backed by the
//! Keychain. Callbacks run on the calling thread (the thread running
//! fetch/pull/push, which the shell should keep off the main
//! thread); progress arrives through
//! [`kestrel_git_set_progress_callback`] on that same thread. User
//! data pointers must stay valid while the handle is alive and
//! transport calls are made — the handle does not own them.
//! [`kestrel_git_request_cancel`] is the one call that may run
//! concurrently with a transport operation on another thread.
//!
//! # Example
//!
//! ```
//! use kestrel_capi::git::*;
//! use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
//!
//! unsafe {
//!     let mut status = KestrelStatus::Ok;
//!     let git = kestrel_git_open(c"/nonexistent/kestrel-git-demo".as_ptr(), &mut status, std::ptr::null_mut());
//!     assert!(git.is_null());
//!     assert_eq!(status, KestrelStatus::InvalidPath);
//! }
//! ```

use std::ffi::{c_char, c_void, CString};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use kestrel_git::commit::{CommitOptions, Identity};
use kestrel_git::diff::split_lines;
use kestrel_git::gutter::BaseSource;
use kestrel_git::{
    diff_texts, CancelToken, Credential, CredentialProvider, CredentialRequest, FileIndexStatus,
    FileWorktreeStatus, GitError, Hunk, LogOptions, ProgressEvent, ProgressSink, PullOutcome,
    RemoteOptions, RemoteRef, Repository, SshAuthProvider, StatusOptions, Transport,
    UntrackedFiles,
};

use crate::{
    guard, guard_status, json_out, optional_string, required_string, string_free_impl, string_out,
    KestrelStatus, KestrelString,
};

/// Opaque git handle. Created by [`kestrel_git_open`] /
/// [`kestrel_git_discover`], released by [`kestrel_git_close`]; never
/// construct or inspect one directly. Not thread-safe: serialize
/// calls per handle (see the module docs).
pub struct KestrelGit {
    repo: Repository,
    last_error: String,
    credentials: Option<Arc<dyn CredentialProvider>>,
    ssh: Option<Arc<dyn SshAuthProvider>>,
    progress: Option<Arc<dyn ProgressSink>>,
    /// Token of the in-flight transport operation, for
    /// `kestrel_git_request_cancel` from another thread. A fresh
    /// token is installed per operation (cancel never poisons the
    /// next call) and cleared when the operation returns.
    active_cancel: Mutex<Option<CancelToken>>,
}

/// How untracked files are included in [`kestrel_git_status`].
/// Discriminants are stable ABI (append-only); the export takes the
/// code as `i32` so unknown codes report
/// [`KestrelStatus::InvalidArgument`] instead of being UB.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KestrelGitUntrackedMode {
    /// Respect `status.showUntrackedFiles` (engine default).
    AsConfigured = 0,
    /// Do not report untracked files.
    None = 1,
    /// Report each untracked directory once.
    Collapsed = 2,
    /// Report every untracked file individually.
    Files = 3,
}

impl KestrelGitUntrackedMode {
    /// All variants, in discriminant order.
    pub const ALL: [Self; 4] = [Self::AsConfigured, Self::None, Self::Collapsed, Self::Files];

    /// The stable integer code crossing the C boundary.
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// Maps an integer code back to a mode, or `None` for unknown codes.
    pub fn from_i32(code: i32) -> Option<Self> {
        Some(match code {
            0 => Self::AsConfigured,
            1 => Self::None,
            2 => Self::Collapsed,
            3 => Self::Files,
            _ => return None,
        })
    }

    fn to_engine(self) -> UntrackedFiles {
        match self {
            Self::AsConfigured => UntrackedFiles::AsConfigured,
            Self::None => UntrackedFiles::None,
            Self::Collapsed => UntrackedFiles::Collapsed,
            Self::Files => UntrackedFiles::Files,
        }
    }
}

/// Transport a remote URL needs, as returned by
/// [`kestrel_git_transport_for_url`]. Discriminants are stable ABI.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KestrelGitTransport {
    /// SSH (including scp-style `git@host:path`).
    Ssh = 0,
    /// HTTPS.
    Https = 1,
    /// Local path.
    Local = 2,
}

impl KestrelGitTransport {
    /// All variants, in discriminant order.
    pub const ALL: [Self; 3] = [Self::Ssh, Self::Https, Self::Local];

    /// The stable integer code crossing the C boundary.
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// Maps an integer code back to a transport, or `None` for
    /// unknown codes.
    pub fn from_i32(code: i32) -> Option<Self> {
        Some(match code {
            0 => Self::Ssh,
            1 => Self::Https,
            2 => Self::Local,
            _ => return None,
        })
    }

    fn from_engine(transport: Transport) -> Self {
        match transport {
            Transport::Ssh => Self::Ssh,
            Transport::Https => Self::Https,
            Transport::Local => Self::Local,
        }
    }
}

// ---------------------------------------------------------------------------
// Inner helpers.
// ---------------------------------------------------------------------------

/// Maps an engine error onto the frozen status set. Detail for the
/// `InvalidArgument` bucket lives in the handle's last-error string.
fn map_git_error(error: &GitError) -> KestrelStatus {
    match error {
        GitError::BranchNotFound(_) => KestrelStatus::NotFound,
        GitError::InvalidPath(_) => KestrelStatus::InvalidPath,
        GitError::Open(_)
        | GitError::Discover(_)
        | GitError::StatusPlatform(_)
        | GitError::StatusIter(_)
        | GitError::StatusIterItem(_)
        | GitError::Index(_)
        | GitError::Reference(_)
        | GitError::HeadId(_)
        | GitError::BranchRemoteTracking(_)
        | GitError::MergeBase(_)
        | GitError::Walk(_)
        | GitError::Object(_)
        | GitError::Cancelled
        | GitError::BareRepository
        | GitError::ConfirmationRequired
        | GitError::InvalidHunk(_)
        | GitError::BinaryFile(_)
        | GitError::UnmergedEntries(_)
        | GitError::IndexWrite(_)
        | GitError::Io(_)
        | GitError::MissingIdentity(_)
        | GitError::InvalidIdentity(_)
        | GitError::EmptyCommitMessage
        | GitError::NothingToCommit
        | GitError::NoHeadCommit
        | GitError::InvalidRefName(_)
        | GitError::CheckoutConflict(_)
        | GitError::RefEdit(_) => KestrelStatus::InvalidArgument,
    }
}

/// Runs one engine operation, recording/clearing the last-error
/// string. `Ok` clears any previous error so
/// [`kestrel_git_last_error`] always describes the most recent call.
fn run<T>(
    state: &mut KestrelGit,
    op: impl FnOnce(&Repository) -> Result<T, GitError>,
) -> Result<T, KestrelStatus> {
    match op(&state.repo) {
        Ok(value) => {
            state.last_error.clear();
            Ok(value)
        }
        Err(error) => {
            state.last_error = error.to_string();
            Err(map_git_error(&error))
        }
    }
}

/// Borrows the handle state, or reports a null handle.
///
/// # Safety
/// `git` must be a live handle or null (reported, not dereferenced).
unsafe fn state_mut<'a>(git: *mut KestrelGit) -> Result<&'a mut KestrelGit, KestrelStatus> {
    if git.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    Ok(unsafe { &mut *git })
}

/// Borrows the handle state, or reports a null handle.
///
/// # Safety
/// `git` must be a live handle or null (reported, not dereferenced).
unsafe fn state_ref<'a>(git: *const KestrelGit) -> Result<&'a KestrelGit, KestrelStatus> {
    if git.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    Ok(unsafe { &*git })
}

/// Zeroes a string out-parameter (after the null check) so error
/// paths leave [`KestrelString::EMPTY`] behind.
///
/// # Safety
/// `out` must be writable for one `KestrelString`.
unsafe fn zero_out(out: *mut KestrelString) {
    unsafe { *out = KestrelString::EMPTY };
}

/// Records `message` and returns `status` (open-path failures have no
/// handle to store the message on, so it goes to the error out).
fn fail_open(
    status: KestrelStatus,
    message: &str,
    status_out: *mut KestrelStatus,
    error_out: *mut KestrelString,
) -> *mut KestrelGit {
    if !status_out.is_null() {
        // SAFETY: caller guarantees non-null outs are writable.
        unsafe { *status_out = status };
    }
    if !error_out.is_null() {
        // SAFETY: caller guarantees non-null outs are writable.
        let _ = unsafe { string_out(error_out, message.as_bytes()) };
    }
    std::ptr::null_mut()
}

fn open_impl(
    path: *const c_char,
    discover: bool,
    status_out: *mut KestrelStatus,
    error_out: *mut KestrelString,
) -> *mut KestrelGit {
    if !error_out.is_null() {
        // SAFETY: caller guarantees non-null outs are writable.
        unsafe { zero_out(error_out) };
    }
    // SAFETY: caller guarantees `path` is NUL-terminated or null.
    let Ok(path) = (unsafe { required_string(path) }) else {
        // required_string collapses null/UTF-8; recover which one.
        let status = if path.is_null() {
            KestrelStatus::NullString
        } else {
            KestrelStatus::InvalidUtf8
        };
        return fail_open(
            status,
            "repository path is null or not UTF-8",
            status_out,
            error_out,
        );
    };
    if !Path::new(&path).exists() {
        return fail_open(
            KestrelStatus::InvalidPath,
            &format!("repository path does not exist: {path}"),
            status_out,
            error_out,
        );
    }
    let result = if discover {
        Repository::discover(&path)
    } else {
        Repository::open(&path)
    };
    match result {
        Ok(repo) => {
            if !status_out.is_null() {
                // SAFETY: caller guarantees non-null outs are writable.
                unsafe { *status_out = KestrelStatus::Ok };
            }
            Box::into_raw(Box::new(KestrelGit {
                repo,
                last_error: String::new(),
                credentials: None,
                ssh: None,
                progress: None,
                active_cancel: Mutex::new(None),
            }))
        }
        Err(error) => fail_open(
            map_git_error(&error),
            &error.to_string(),
            status_out,
            error_out,
        ),
    }
}

fn index_status_name(status: FileIndexStatus) -> &'static str {
    match status {
        FileIndexStatus::Unmodified => "unmodified",
        FileIndexStatus::Added => "added",
        FileIndexStatus::Modified => "modified",
        FileIndexStatus::Deleted => "deleted",
        FileIndexStatus::Renamed => "renamed",
        FileIndexStatus::TypeChanged => "type_changed",
        FileIndexStatus::Conflicted => "conflicted",
    }
}

fn worktree_status_name(status: FileWorktreeStatus) -> &'static str {
    match status {
        FileWorktreeStatus::Unmodified => "unmodified",
        FileWorktreeStatus::Modified => "modified",
        FileWorktreeStatus::Deleted => "deleted",
        FileWorktreeStatus::TypeChanged => "type_changed",
        FileWorktreeStatus::Untracked => "untracked",
        FileWorktreeStatus::Ignored => "ignored",
        FileWorktreeStatus::IntentToAdd => "intent_to_add",
        FileWorktreeStatus::Conflicted => "conflicted",
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Strips one trailing LF (and a preceding CR) for display text.
fn display_line(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// Builds the diff JSON value for one file. Pure over the two texts
/// plus the already-computed hunks, so context expansion is testable
/// without a repository.
fn diff_json(
    path: &str,
    staged: bool,
    old_text: &str,
    new_text: &str,
    context_lines: usize,
) -> serde_json::Value {
    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);
    let hunks = diff_texts(old_text, new_text);
    // One JSON hunk per engine hunk, each with its own context window
    // (windows of nearby hunks may overlap when context_lines is
    // large; the panel renders hunks independently, so that is fine
    // and keeps every hunk's ranges exact).
    let mark_name = |hunk: &kestrel_git::Hunk| match hunk.mark() {
        kestrel_git::GutterMark::Added => "added",
        kestrel_git::GutterMark::Modified => "modified",
        kestrel_git::GutterMark::Deleted => "deleted",
    };
    let mut values = Vec::new();
    for hunk in &hunks {
        let old_start = hunk.old_range.start.saturating_sub(context_lines);
        let new_start = hunk.new_range.start.saturating_sub(context_lines);
        let old_end = (hunk.old_range.end + context_lines).min(old_lines.len());
        let new_end = (hunk.new_range.end + context_lines).min(new_lines.len());
        let mut lines = Vec::new();
        let (mut o, mut n) = (old_start, new_start);
        while o < hunk.old_range.start && n < hunk.new_range.start {
            lines.push(serde_json::json!({
                "kind": "context",
                "old_line": o + 1,
                "new_line": n + 1,
                "text": display_line(old_lines[o]),
            }));
            o += 1;
            n += 1;
        }
        while o < hunk.old_range.end {
            lines.push(serde_json::json!({
                "kind": "delete",
                "old_line": o + 1,
                "new_line": null,
                "text": display_line(old_lines[o]),
            }));
            o += 1;
        }
        while n < hunk.new_range.end {
            lines.push(serde_json::json!({
                "kind": "insert",
                "old_line": null,
                "new_line": n + 1,
                "text": display_line(new_lines[n]),
            }));
            n += 1;
        }
        while o < old_end && n < new_end {
            lines.push(serde_json::json!({
                "kind": "context",
                "old_line": o + 1,
                "new_line": n + 1,
                "text": display_line(old_lines[o]),
            }));
            o += 1;
            n += 1;
        }
        values.push(serde_json::json!({
            "old_start": hunk.old_range.start,
            "old_count": hunk.old_len(),
            "new_start": hunk.new_range.start,
            "new_count": hunk.new_len(),
            "mark": mark_name(hunk),
            "lines": lines,
        }));
    }
    serde_json::json!({
        "path": path,
        "staged": staged,
        "hunks": values,
    })
}

// ---------------------------------------------------------------------------
// Exports.
// ---------------------------------------------------------------------------

/// Opens the repository at `path` (a worktree root or `.git`
/// directory; no parent walking — see [`kestrel_git_discover`] for
/// that). Returns a handle on success (and `Ok` in `status_out` when
/// non-null), or null with the failure in `status_out` and a message
/// in `error_out` (both may be null to ignore; `error_out` is zeroed
/// on entry when non-null, and the caller owns its bytes on success
/// of the write — free with [`kestrel_string_free`](crate::kestrel_string_free)).
///
/// # Safety
/// `path` must be a valid NUL-terminated string or null (reported);
/// non-null outs must be writable for one `KestrelStatus` /
/// `KestrelString`.
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_open(
    path: *const c_char,
    status_out: *mut KestrelStatus,
    error_out: *mut KestrelString,
) -> *mut KestrelGit {
    guard(|| open_impl(path, false, status_out, error_out)).unwrap_or(std::ptr::null_mut())
}

/// Like [`kestrel_git_open`], but discovers the repository by walking
/// up from `path` (like `git -C <dir>`), so any folder inside the
/// worktree works.
///
/// # Safety
/// Same contract as [`kestrel_git_open`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_discover(
    path: *const c_char,
    status_out: *mut KestrelStatus,
    error_out: *mut KestrelString,
) -> *mut KestrelGit {
    guard(|| open_impl(path, true, status_out, error_out)).unwrap_or(std::ptr::null_mut())
}

/// Frees a git handle from [`kestrel_git_open`]. Null is a no-op
/// returning `Ok`.
///
/// # Safety
/// `git` must come from `kestrel_git_open`/`kestrel_git_discover` and
/// must not be used (or freed again) afterwards.
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_close(git: *mut KestrelGit) -> KestrelStatus {
    guard_status(|| {
        if git.is_null() {
            return KestrelStatus::Ok;
        }
        // SAFETY: caller guarantees a live handle, unused afterwards.
        drop(unsafe { Box::from_raw(git) });
        KestrelStatus::Ok
    })
}

/// Writes the most recent failure message for this handle (empty when
/// the last call succeeded) to `out`.
///
/// # Safety
/// `git` must be a live handle (or null, reported), and `out` writable
/// for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_last_error(
    git: *const KestrelGit,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { string_out(out, state.last_error.as_bytes()) }
    })
}

/// Writes the worktree root path to `out` (empty for a bare
/// repository).
///
/// # Safety
/// `git` must be a live handle (or null, reported), and `out` writable
/// for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_workdir(
    git: *const KestrelGit,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(git) }) else {
            return KestrelStatus::NullHandle;
        };
        let text = state.repo.work_dir().map_or_else(String::new, path_text);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { string_out(out, text.as_bytes()) }
    })
}

/// Writes the current branch name to `out` (empty when HEAD is
/// detached or unborn-branch naming is unavailable).
///
/// # Safety
/// Same out contract as [`kestrel_git_workdir`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_branch_name(
    git: *const KestrelGit,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(git) }) else {
            return KestrelStatus::NullHandle;
        };
        let text = state.repo.branch_name().unwrap_or_default();
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { string_out(out, text.as_bytes()) }
    })
}

/// Writes the hex object id of HEAD to `out` (empty when HEAD is
/// unborn or unresolvable).
///
/// # Safety
/// Same out contract as [`kestrel_git_workdir`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_head_oid(
    git: *const KestrelGit,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(git) }) else {
            return KestrelStatus::NullHandle;
        };
        let text = state.repo.head_oid().unwrap_or_default();
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { string_out(out, text.as_bytes()) }
    })
}

/// Writes ahead/behind counts against HEAD's upstream tracking
/// branch (as last fetched; no network is performed).
/// `has_out` receives 1 when an upstream comparison exists, else 0
/// with both counts 0. Non-null outs are zeroed first; a null out
/// reports [`KestrelStatus::InvalidArgument`].
///
/// # Safety
/// `git` must be a live handle (or null, reported); each out must be
/// writable for one `u64`/`u32` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_ahead_behind(
    git: *mut KestrelGit,
    ahead_out: *mut u64,
    behind_out: *mut u64,
    has_out: *mut u32,
) -> KestrelStatus {
    guard_status(|| {
        for ptr in [ahead_out, behind_out] {
            if !ptr.is_null() {
                // SAFETY: caller guarantees non-null outs are writable.
                unsafe { *ptr = 0 };
            }
        }
        if !has_out.is_null() {
            // SAFETY: caller guarantees non-null outs are writable.
            unsafe { *has_out = 0 };
        }
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        if ahead_out.is_null() || behind_out.is_null() || has_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        let result = run(state, |repo| repo.ahead_behind());
        match result {
            Ok(Some(counts)) => {
                // SAFETY: checked non-null above and writable per contract.
                unsafe {
                    *ahead_out = counts.ahead;
                    *behind_out = counts.behind;
                    *has_out = 1;
                }
                KestrelStatus::Ok
            }
            Ok(None) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Writes the status snapshot JSON (see the module docs) to `out`.
/// `untracked_mode` is a [`KestrelGitUntrackedMode`] code as `i32`.
/// Runs synchronously: call off the main thread for large trees.
///
/// # Safety
/// `git` must be a live handle (or null, reported), and `out` writable
/// for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_status(
    git: *mut KestrelGit,
    untracked_mode: i32,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        let Some(mode) = KestrelGitUntrackedMode::from_i32(untracked_mode) else {
            state.last_error = format!("unknown untracked mode {untracked_mode}");
            return KestrelStatus::InvalidArgument;
        };
        let options = StatusOptions {
            untracked: mode.to_engine(),
            include_ignored: false,
        };
        let entries = match run(state, |repo| {
            repo.status_with_options(&options, &Default::default())
        }) {
            Ok(entries) => entries,
            Err(status) => return status,
        };
        let value = serde_json::json!({
            "branch": state.repo.branch_name(),
            "head_oid": state.repo.head_oid(),
            "entries": entries.iter().map(|entry| serde_json::json!({
                "path": path_text(&entry.path),
                "rename_from": entry.rename_from.as_deref().map(path_text),
                "index": index_status_name(entry.index_status),
                "worktree": worktree_status_name(entry.worktree_status),
            })).collect::<Vec<_>>(),
        });
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Stages every path with uncommitted changes (tracked
/// modifications/deletions and untracked files as reported by
/// default status) in one atomic index write.
///
/// # Safety
/// `git` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_stage_all(git: *mut KestrelGit) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        let paths: Vec<PathBuf> = match run(state, |repo| repo.status()) {
            Ok(entries) => entries
                .into_iter()
                .filter(|e| e.has_uncommitted_changes())
                .map(|e| e.path)
                .collect(),
            Err(status) => return status,
        };
        if paths.is_empty() {
            state.last_error.clear();
            return KestrelStatus::Ok;
        }
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        match run(state, |repo| repo.stage_files(refs)) {
            Ok(()) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Stages one repository-relative `path` (a missing worktree file
/// stages its deletion).
///
/// # Safety
/// `git` must be a live handle (or null, reported); `path` must be a
/// valid NUL-terminated string (or null, reported as
/// [`KestrelStatus::NullString`]).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_stage_file(
    git: *mut KestrelGit,
    path: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `path` NUL-terminated or null.
        let Ok(path) = (unsafe { required_string(path) }) else {
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        match run(state, |repo| repo.stage_file(&path)) {
            Ok(()) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Unstages one repository-relative `path` (resets its index entry
/// to HEAD; a newly added file becomes untracked again).
///
/// # Safety
/// Same contract as [`kestrel_git_stage_file`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_unstage_file(
    git: *mut KestrelGit,
    path: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `path` NUL-terminated or null.
        let Ok(path) = (unsafe { required_string(path) }) else {
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        match run(state, |repo| repo.unstage_file(&path)) {
            Ok(()) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Validates the path and hunk-range arguments shared by the per-hunk
/// exports, returning the owned path and a reconstructed [`Hunk`].
/// Degenerate (zero lines on both sides) or overflowing ranges are
/// rejected as [`KestrelStatus::InvalidArgument`] before any engine
/// call.
///
/// # Safety
/// `path` must be a valid NUL-terminated string or null (reported).
unsafe fn hunk_args(
    state: &mut KestrelGit,
    path: *const c_char,
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
) -> Result<(String, Hunk), KestrelStatus> {
    // SAFETY: caller guarantees `path` NUL-terminated or null.
    let Ok(path) = (unsafe { required_string(path) }) else {
        return Err(if path.is_null() {
            KestrelStatus::NullString
        } else {
            KestrelStatus::InvalidUtf8
        });
    };
    let (Some(old_end), Some(new_end)) = (
        old_start.checked_add(old_count),
        new_start.checked_add(new_count),
    ) else {
        state.last_error =
            format!("hunk range ({old_start}..+{old_count}, {new_start}..+{new_count}) overflows");
        return Err(KestrelStatus::InvalidArgument);
    };
    if old_end == old_start && new_end == new_start {
        state.last_error = "hunk is empty on both sides".to_string();
        return Err(KestrelStatus::InvalidArgument);
    }
    Ok((
        path,
        Hunk {
            old_range: old_start..old_end,
            new_range: new_start..new_end,
        },
    ))
}

/// Stages one hunk of repository-relative `path`. The hunk is
/// addressed exactly as [`kestrel_git_diff_file`] emits it:
/// `old_start`/`old_count`/`new_start`/`new_count` are the change-only
/// range (0-based start and line counts) of a hunk in the index→
/// worktree diff. The engine re-derives the current diff and rejects a
/// stale hunk (ranges no longer present — the file changed since the
/// diff was shown) with [`KestrelStatus::InvalidArgument`] and a
/// last-error message, rather than splicing the wrong lines. An empty
/// hunk (zero lines on both sides) is rejected too.
///
/// # Safety
/// `git` must be a live handle (or null, reported); `path` must be a
/// valid NUL-terminated string (or null, reported as
/// [`KestrelStatus::NullString`]).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_stage_hunk(
    git: *mut KestrelGit,
    path: *const c_char,
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `path` NUL-terminated or null.
        let (path, hunk) =
            match unsafe { hunk_args(state, path, old_start, old_count, new_start, new_count) } {
                Ok(args) => args,
                Err(status) => return status,
            };
        match run(state, |repo| repo.stage_hunk(&path, &hunk)) {
            Ok(()) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Unstages one hunk of repository-relative `path`. The hunk is
/// addressed exactly as [`kestrel_git_diff_file`] emits it for the
/// staged (HEAD → index) diff: `old_start`/`old_count`/`new_start`/
/// `new_count` are the change-only range. Stale hunks are rejected as
/// in [`kestrel_git_stage_hunk`].
///
/// # Safety
/// Same contract as [`kestrel_git_stage_hunk`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_unstage_hunk(
    git: *mut KestrelGit,
    path: *const c_char,
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `path` NUL-terminated or null.
        let (path, hunk) =
            match unsafe { hunk_args(state, path, old_start, old_count, new_start, new_count) } {
                Ok(args) => args,
                Err(status) => return status,
            };
        match run(state, |repo| repo.unstage_hunk(&path, &hunk)) {
            Ok(()) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Discards (reverts) one hunk of repository-relative `path` in the
/// worktree, restoring those lines to their index content. Addressed
/// as in [`kestrel_git_stage_hunk`]; stale hunks are rejected. The
/// index is not modified.
///
/// Destructive — the discarded edits are not recoverable from git —
/// so `confirmed` must be non-zero (the result of an explicit user
/// confirmation). With `confirmed` zero the engine returns
/// [`KestrelStatus::InvalidArgument`] (with the confirmation-required
/// message in the handle's last error) and changes nothing.
///
/// # Safety
/// Same contract as [`kestrel_git_stage_hunk`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_discard_hunk(
    git: *mut KestrelGit,
    path: *const c_char,
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    confirmed: u32,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `path` NUL-terminated or null.
        let (path, hunk) =
            match unsafe { hunk_args(state, path, old_start, old_count, new_start, new_count) } {
                Ok(args) => args,
                Err(status) => return status,
            };
        match run(state, |repo| {
            repo.discard_hunk(&path, &hunk, confirmed != 0)
        }) {
            Ok(()) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Discards all worktree changes to one repository-relative `path`:
/// reverts the worktree file to its index content, or deletes an
/// untracked file. The index is not modified. See the engine's
/// `Repository::discard_file` for the exact semantics (tracked →
/// restored to index content; untracked or staged-deletion → removed).
///
/// Destructive, so `confirmed` must be non-zero as in
/// [`kestrel_git_discard_hunk`].
///
/// # Safety
/// Same contract as [`kestrel_git_stage_hunk`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_discard_file(
    git: *mut KestrelGit,
    path: *const c_char,
    confirmed: u32,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `path` NUL-terminated or null.
        let Ok(path) = (unsafe { required_string(path) }) else {
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        match run(state, |repo| repo.discard_file(&path, confirmed != 0)) {
            Ok(()) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Commits the current index with `message` and writes the new commit
/// hex id to `oid_out`. Author/committer name+email may each be null
/// (use repository config); setting exactly one half of a pair
/// reports [`KestrelStatus::InvalidArgument`]. `allow_empty` non-zero
/// permits a commit whose tree equals HEAD's.
///
/// # Safety
/// `git` must be a live handle (or null, reported); `message` must be
/// a valid NUL-terminated string; identity strings must be valid
/// NUL-terminated strings or null; `oid_out` must be writable for one
/// `KestrelString` (or null, reported — but then a successful commit's
/// id is lost, so pass a real out).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_commit(
    git: *mut KestrelGit,
    message: *const c_char,
    author_name: *const c_char,
    author_email: *const c_char,
    committer_name: *const c_char,
    committer_email: *const c_char,
    allow_empty: u32,
    oid_out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if oid_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `oid_out` writable.
        unsafe { zero_out(oid_out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees all strings NUL-terminated or null.
        let (message, author, committer) = unsafe {
            match (
                required_string(message),
                optional_string(author_name),
                optional_string(author_email),
                optional_string(committer_name),
                optional_string(committer_email),
            ) {
                (Ok(m), Ok(an), Ok(ae), Ok(cn), Ok(ce)) => {
                    let pair = |name: Option<String>, email: Option<String>| match (name, email) {
                        (Some(n), Some(e)) => Ok(Some(Identity::new(n, e))),
                        (None, None) => Ok(None),
                        _ => Err(KestrelStatus::InvalidArgument),
                    };
                    match (pair(an, ae), pair(cn, ce)) {
                        (Ok(a), Ok(c)) => (m, a, c),
                        _ => {
                            state.last_error =
                                "identity name and email must be set together".to_string();
                            return KestrelStatus::InvalidArgument;
                        }
                    }
                }
                _ => {
                    return if message.is_null() {
                        KestrelStatus::NullString
                    } else {
                        KestrelStatus::InvalidUtf8
                    }
                }
            }
        };
        let options = CommitOptions {
            message: Some(message),
            author,
            committer,
            allow_empty: allow_empty != 0,
            template: None,
        };
        match run(state, |repo| repo.commit(&options)) {
            Ok(oid) => {
                // SAFETY: `oid_out` checked non-null and writable.
                unsafe { string_out(oid_out, oid.as_bytes()) }
            }
            Err(status) => status,
        }
    })
}

/// Amends HEAD: replaces the HEAD commit with a new commit carrying
/// the current index tree and HEAD's parents, matching
/// `git commit --amend`, and writes the new commit hex id to
/// `oid_out`. Staged changes are included (the index tree); an
/// unchanged index still rewrites the commit (reword-only amend).
///
/// `message` may be null to keep HEAD's existing message, or a
/// non-empty string to replace it (an empty string fails like
/// `git commit --amend -m ""`). Author/committer handling matches the
/// engine: the author name, email **and timestamp** are preserved from
/// the amended commit unless `author_name`/`author_email` override
/// them (timestamp still preserved); the committer comes from the
/// repository config unless `committer_name`/`committer_email`
/// override it, and is stamped with the current time. Setting exactly
/// one half of a name/email pair reports
/// [`KestrelStatus::InvalidArgument`].
///
/// # Safety
/// `git` must be a live handle (or null, reported); every string must
/// be a valid NUL-terminated string or null; `oid_out` must be
/// writable for one `KestrelString` (or null, reported — but then the
/// new id is lost, so pass a real out).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_amend(
    git: *mut KestrelGit,
    message: *const c_char,
    author_name: *const c_char,
    author_email: *const c_char,
    committer_name: *const c_char,
    committer_email: *const c_char,
    oid_out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if oid_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `oid_out` writable.
        unsafe { zero_out(oid_out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees all strings NUL-terminated or null.
        let (message, author, committer) = unsafe {
            match (
                optional_string(message),
                optional_string(author_name),
                optional_string(author_email),
                optional_string(committer_name),
                optional_string(committer_email),
            ) {
                (Ok(m), Ok(an), Ok(ae), Ok(cn), Ok(ce)) => {
                    let pair = |name: Option<String>, email: Option<String>| match (name, email) {
                        (Some(n), Some(e)) => Ok(Some(Identity::new(n, e))),
                        (None, None) => Ok(None),
                        _ => Err(KestrelStatus::InvalidArgument),
                    };
                    match (pair(an, ae), pair(cn, ce)) {
                        (Ok(a), Ok(c)) => (m, a, c),
                        _ => {
                            state.last_error =
                                "identity name and email must be set together".to_string();
                            return KestrelStatus::InvalidArgument;
                        }
                    }
                }
                _ => return KestrelStatus::InvalidUtf8,
            }
        };
        // `allow_empty` is irrelevant for amend (reword-only amend is
        // always permitted); `message: None` keeps HEAD's message.
        let options = CommitOptions {
            message,
            author,
            committer,
            allow_empty: false,
            template: None,
        };
        match run(state, |repo| repo.amend(&options)) {
            Ok(oid) => {
                // SAFETY: `oid_out` checked non-null and writable.
                unsafe { string_out(oid_out, oid.as_bytes()) }
            }
            Err(status) => status,
        }
    })
}

/// Writes the default commit-message template (comment lines the
/// engine strips on commit) to `out`.
///
/// # Safety
/// `out` must be writable for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_commit_template(out: *mut KestrelString) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { string_out(out, kestrel_git::default_commit_template().as_bytes()) }
    })
}

/// Writes the branches JSON array (see module docs) to `out`.
///
/// # Safety
/// Same out contract as [`kestrel_git_workdir`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_branches(
    git: *mut KestrelGit,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        let branches = match run(state, |repo| repo.branches()) {
            Ok(branches) => branches,
            Err(status) => return status,
        };
        let value = serde_json::json!(branches
            .iter()
            .map(|b| {
                serde_json::json!({
                    "name": b.name,
                    "full_name": b.full_name,
                    "is_remote": b.is_remote,
                    "tip_oid": b.tip_oid,
                    "is_current": b.is_current,
                    "upstream": b.upstream,
                    "upstream_remote": b.upstream_remote,
                    "ahead_behind": b.ahead_behind.map(|ab| serde_json::json!({
                        "ahead": ab.ahead,
                        "behind": ab.behind,
                    })),
                })
            })
            .collect::<Vec<_>>());
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Creates a local branch `name` at revision `at_rev` (null or empty
/// = HEAD).
///
/// # Safety
/// `git` must be a live handle (or null, reported); `name` must be a
/// valid NUL-terminated string; `at_rev` must be NUL-terminated or
/// null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_create_branch(
    git: *mut KestrelGit,
    name: *const c_char,
    at_rev: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees strings NUL-terminated or null.
        let (Ok(name), Ok(at)) = (unsafe { required_string(name) }, unsafe {
            optional_string(at_rev)
        }) else {
            return if name.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let at = at.filter(|s| !s.is_empty());
        match run(state, |repo| repo.create_branch(&name, at.as_deref())) {
            Ok(_) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Checks out local branch `name` (conflict-aware: refuses when
/// uncommitted changes would be overwritten; see the engine docs).
///
/// # Safety
/// Same string contract as [`kestrel_git_create_branch`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_checkout_branch(
    git: *mut KestrelGit,
    name: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `name` NUL-terminated or null.
        let Ok(name) = (unsafe { required_string(name) }) else {
            return if name.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        match run(state, |repo| repo.checkout_branch(&name)) {
            Ok(()) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

/// Deletes local branch `name`. `force` non-zero deletes even when
/// unmerged into HEAD (like `git branch -D`).
///
/// # Safety
/// Same string contract as [`kestrel_git_create_branch`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_delete_branch(
    git: *mut KestrelGit,
    name: *const c_char,
    force: u32,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `name` NUL-terminated or null.
        let Ok(name) = (unsafe { required_string(name) }) else {
            return if name.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        match run(state, |repo| repo.delete_branch(&name, force != 0)) {
            Ok(()) => KestrelStatus::Ok,
            Err(status) => status,
        }
    })
}

fn log_value(commits: &[kestrel_git::CommitInfo]) -> serde_json::Value {
    serde_json::json!(commits
        .iter()
        .map(|c| {
            serde_json::json!({
                "id": c.id,
                "short_id": c.short_id,
                "summary": c.summary,
                "body": c.body,
                "author_name": c.author_name,
                "author_email": c.author_email,
                "author_time": c.author_time,
                "parents": c.parents,
            })
        })
        .collect::<Vec<_>>())
}

/// Writes one page of HEAD's history (newest first) as JSON to `out`:
/// at most `limit` commits after skipping `skip`.
///
/// # Safety
/// Same out contract as [`kestrel_git_workdir`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_log(
    git: *mut KestrelGit,
    limit: usize,
    skip: usize,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        let options = LogOptions { limit, skip };
        let commits = match run(state, |repo| repo.log(&options)) {
            Ok(commits) => commits,
            Err(status) => return status,
        };
        let value = log_value(&commits);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Writes the history of repository-relative `path` (commits changing
/// it, newest first) as JSON to `out`. `rev` null/empty means `HEAD`.
///
/// # Safety
/// `git` must be a live handle (or null, reported); `path` must be a
/// valid NUL-terminated string; `rev` must be NUL-terminated or null;
/// `out` must be writable (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_file_history(
    git: *mut KestrelGit,
    path: *const c_char,
    rev: *const c_char,
    limit: usize,
    skip: usize,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees strings NUL-terminated or null.
        let (Ok(path), Ok(rev)) = (unsafe { required_string(path) }, unsafe {
            optional_string(rev)
        }) else {
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let rev = rev.filter(|s| !s.is_empty());
        let rev = rev.as_deref().unwrap_or("HEAD");
        let options = LogOptions { limit, skip };
        let commits = match run(state, |repo| {
            repo.file_history(Path::new(&path), rev, &options)
        }) {
            Ok(commits) => commits,
            Err(status) => return status,
        };
        let value = log_value(&commits);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Validates a caller-supplied repository-relative path for
/// [`kestrel_git_diff_file`], mirroring the engine's component rules
/// (`rel_path_bytes` in kestrel-git stage): no absolute paths, no
/// `..`, not empty, never into `.git/`. The diff export reads the
/// worktree file by joining this path onto the workdir, so anything
/// the engine would reject must be rejected here first.
fn validate_diff_path(path: &str) -> Result<(), String> {
    let mut parts = 0usize;
    let mut first_is_git = false;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(os) => {
                if parts == 0 {
                    first_is_git = os == ".git";
                }
                parts += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!("{path} contains `..`"));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("{path} is absolute"));
            }
        }
    }
    if parts == 0 {
        return Err(format!("{path} is empty"));
    }
    if first_is_git {
        return Err(format!("{path} points into `.git/`"));
    }
    Ok(())
}

/// Writes the diff JSON for one repository-relative `path` to `out`
/// (see the module docs for the shape). Paths that are absolute,
/// contain `..`, are empty, or point into `.git/` are rejected with
/// [`KestrelStatus::InvalidPath`] before anything is read.
///
/// With `staged` non-zero the diff is HEAD → index. Otherwise it is
/// index → worktree, where the new side is `live_text` when non-null
/// (the editor buffer, including unsaved changes) and the on-disk
/// worktree file otherwise (lossy UTF-8; a missing file diffs as
/// empty). `context_lines` unchanged lines of context surround each
/// hunk. Paths with no base blob diff against empty text, matching
/// the gutter engine.
///
/// # Safety
/// `git` must be a live handle (or null, reported); `path` must be a
/// valid NUL-terminated string; `live_text` must be NUL-terminated
/// or null (ignored when `staged` is non-zero); `out` must be
/// writable (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_diff_file(
    git: *mut KestrelGit,
    path: *const c_char,
    staged: u32,
    live_text: *const c_char,
    context_lines: usize,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees strings NUL-terminated or null.
        let (Ok(path), Ok(live)) = (unsafe { required_string(path) }, unsafe {
            optional_string(live_text)
        }) else {
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        if let Err(message) = validate_diff_path(&path) {
            state.last_error = format!("invalid path: {message}");
            return KestrelStatus::InvalidPath;
        }
        let rel = Path::new(&path);
        let staged_flag = staged != 0;
        let (old_text, new_text) = if staged_flag {
            let old = match run(state, |repo| repo.load_base_text(rel, BaseSource::Head)) {
                Ok(text) => text.unwrap_or_default(),
                Err(status) => return status,
            };
            let new = match run(state, |repo| repo.load_base_text(rel, BaseSource::Index)) {
                Ok(text) => text.unwrap_or_default(),
                Err(status) => return status,
            };
            (old, new)
        } else {
            let old = match run(state, |repo| repo.load_base_text(rel, BaseSource::Index)) {
                Ok(text) => text.unwrap_or_default(),
                Err(status) => return status,
            };
            let new = match live {
                Some(text) => text,
                None => {
                    let work_dir = state.repo.work_dir().map(Path::to_path_buf);
                    match work_dir {
                        Some(root) => std::fs::read(root.join(rel))
                            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                            .unwrap_or_default(),
                        None => String::new(),
                    }
                }
            };
            (old, new)
        };
        let value = diff_json(&path, staged_flag, &old_text, &new_text, context_lines);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

// ---------------------------------------------------------------------------
// Transport callbacks (credentials / SSH / progress) and fetch/pull/push.
// ---------------------------------------------------------------------------

/// Supplies HTTPS credentials. Called on the fetch/pull/push thread
/// when the remote asks for authentication: return non-zero and fill
/// `username_out` / `password_out` with core-owned strings (allocate
/// them with `kestrel_string_clone`; the core frees them after
/// copying) to supply credentials, or 0 to give up. `username` is
/// null when the remote did not name one.
pub type KestrelGitCredentialCallback = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        url: *const c_char,
        username: *const c_char,
        username_out: *mut KestrelString,
        password_out: *mut KestrelString,
    ) -> i32,
>;

/// Persists credentials the remote accepted (`store` action). All
/// arguments are valid NUL-terminated strings for the call.
pub type KestrelGitStoreCallback = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        url: *const c_char,
        username: *const c_char,
        password: *const c_char,
    ),
>;

/// Supplies an SSH private key. Return non-zero and fill `key_out`
/// with a core-owned string holding the PEM/OpenSSH bytes (see
/// `kestrel_string_clone`) to supply a key for `user`@`host`, or 0
/// when no key is available.
pub type KestrelGitSshKeyCallback = Option<
    unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, *mut KestrelString) -> i32,
>;

/// Decides whether an SSH host key is trusted. `fingerprint` is the
/// SHA-256 fingerprint, base64 without the `SHA256:` prefix. The
/// first string argument is an empty username placeholder (the
/// engine's policy trait receives no username). Return non-zero to
/// trust. A changed host key must return 0 (hard failure, never
/// auto-trusted).
pub type KestrelGitSshHostKeyCallback = Option<
    unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, u16, *const c_char) -> i32,
>;

/// Receives coarse transport progress on the fetch/pull/push
/// thread. `current` / `maximum` are -1 when unknown.
pub type KestrelGitProgressCallback =
    Option<unsafe extern "C" fn(*mut c_void, *const c_char, i64, i64)>;

/// Copies and frees a callback-written core string (lossy UTF-8:
/// credentials are text by construction in every provider we know).
fn take_callback_string(s: &KestrelString) -> String {
    let text = if s.len == 0 || s.ptr.is_null() {
        String::new()
    } else {
        // SAFETY: `s` came from the callback's kestrel_string_clone.
        let bytes = unsafe { std::slice::from_raw_parts(s.ptr.cast::<u8>(), s.len) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    let _ = string_free_impl(s);
    text
}

struct CredentialBridge {
    get: KestrelGitCredentialCallback,
    get_data: *mut c_void,
    store: KestrelGitStoreCallback,
    store_data: *mut c_void,
}

// SAFETY: the bridge is only invoked with the shell's user-data
// pointers, whose validity while the handle lives is the caller's
// documented contract; the bridge itself holds no interior state.
unsafe impl Send for CredentialBridge {}
unsafe impl Sync for CredentialBridge {}

impl CredentialProvider for CredentialBridge {
    fn get_credentials(&self, request: &CredentialRequest) -> Option<Credential> {
        let callback = self.get?;
        let Ok(url) = CString::new(request.url.as_str()) else {
            return None;
        };
        let username = match request.username.as_deref() {
            Some(name) => match CString::new(name) {
                Ok(name) => Some(name),
                Err(_) => return None,
            },
            None => None,
        };
        let username_ptr = username
            .as_ref()
            .map_or(std::ptr::null(), |name| name.as_ptr());
        let mut username_out = KestrelString::EMPTY;
        let mut password_out = KestrelString::EMPTY;
        let supplied = guard(|| unsafe {
            callback(
                self.get_data,
                url.as_ptr(),
                username_ptr,
                &mut username_out,
                &mut password_out,
            )
        })
        .unwrap_or(0);
        let username_text = take_callback_string(&username_out);
        let password_text = take_callback_string(&password_out);
        (supplied != 0).then_some(Credential {
            username: username_text,
            password: password_text,
        })
    }

    fn store_credentials(&self, url: &str, credential: &Credential) {
        let Some(callback) = self.store else { return };
        let (Ok(url), Ok(u), Ok(p)) = (
            CString::new(url),
            CString::new(credential.username.as_str()),
            CString::new(credential.password.as_str()),
        ) else {
            return;
        };
        let _ =
            guard(|| unsafe { callback(self.store_data, url.as_ptr(), u.as_ptr(), p.as_ptr()) });
    }
}

struct SshBridge {
    key: KestrelGitSshKeyCallback,
    key_data: *mut c_void,
    host_key: KestrelGitSshHostKeyCallback,
    host_key_data: *mut c_void,
}

// SAFETY: same user-data contract as CredentialBridge.
unsafe impl Send for SshBridge {}
unsafe impl Sync for SshBridge {}

impl SshAuthProvider for SshBridge {
    fn private_key(&self, user: &str, host: &str) -> Option<Vec<u8>> {
        let callback = self.key?;
        let (Ok(user), Ok(host)) = (CString::new(user), CString::new(host)) else {
            return None;
        };
        let mut out = KestrelString::EMPTY;
        let supplied =
            guard(|| unsafe { callback(self.key_data, user.as_ptr(), host.as_ptr(), &mut out) })
                .unwrap_or(0);
        let bytes = if out.len == 0 || out.ptr.is_null() {
            Vec::new()
        } else {
            // SAFETY: `out` came from the callback's kestrel_string_clone.
            unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
        };
        let _ = string_free_impl(&out);
        (supplied != 0 && !bytes.is_empty()).then_some(bytes)
    }

    fn check_host_key(&self, host: &str, port: u16, fingerprint_sha256_b64: &str) -> bool {
        let Some(callback) = self.host_key else {
            return false;
        };
        let (Ok(host), Ok(fp)) = (CString::new(host), CString::new(fingerprint_sha256_b64)) else {
            return false;
        };
        // The engine trait has no username; pass "" so the callback
        // signature stays uniform with the key callback.
        let empty = CString::new("").expect("static empty");
        guard(|| unsafe {
            callback(
                self.host_key_data,
                empty.as_ptr(),
                host.as_ptr(),
                port,
                fp.as_ptr(),
            )
        })
        .unwrap_or(0)
            != 0
    }
}

struct ProgressBridge {
    callback: KestrelGitProgressCallback,
    user_data: *mut c_void,
}

// SAFETY: same user-data contract as CredentialBridge.
unsafe impl Send for ProgressBridge {}
unsafe impl Sync for ProgressBridge {}

impl ProgressSink for ProgressBridge {
    fn progress(&self, event: ProgressEvent) {
        let Some(callback) = self.callback else {
            return;
        };
        let Ok(phase) = CString::new(event.phase) else {
            return;
        };
        let _ = guard(|| unsafe {
            callback(
                self.user_data,
                phase.as_ptr(),
                event.current.map_or(-1, |v| v as i64),
                event.maximum.map_or(-1, |v| v as i64),
            )
        });
    }
}

/// Builds transport options borrowing the handle's bridges and the
/// per-operation cancel token.
fn remote_options<'a>(state: &'a KestrelGit, token: &'a CancelToken) -> RemoteOptions<'a> {
    RemoteOptions {
        credentials: state.credentials.as_deref(),
        ssh: state.ssh.clone(),
        progress: state.progress.clone(),
        cancel: token,
    }
}

/// Selects the remote for a transport call: `remote_is_url` non-zero
/// treats `remote` as an ad-hoc URL, zero as a configured remote
/// name (usually `"origin"`).
fn remote_ref<'a>(remote: &'a str, is_url: bool) -> RemoteRef<'a> {
    if is_url {
        RemoteRef::Url(remote)
    } else {
        RemoteRef::Named(remote)
    }
}

/// Installs the HTTPS credential callbacks (null `get` clears). The
/// shell typically backs these with the Keychain. `user_data`
/// pointers must stay valid while the handle is alive.
///
/// # Safety
/// `git` must be a live handle (or null, reported); callbacks must
/// be valid C callbacks (or null) honoring the
/// [`KestrelGitCredentialCallback`] contract whenever invoked.
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_set_credential_callback(
    git: *mut KestrelGit,
    get: KestrelGitCredentialCallback,
    get_user_data: *mut c_void,
    store: KestrelGitStoreCallback,
    store_user_data: *mut c_void,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        state.credentials = get.map(|get| {
            Arc::new(CredentialBridge {
                get: Some(get),
                get_data: get_user_data,
                store,
                store_data: store_user_data,
            }) as Arc<dyn CredentialProvider>
        });
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Installs the SSH callbacks (null `key` disables key supply; null
/// `host_key` trusts nothing — every SSH operation then fails before
/// authentication, which is the safe default).
///
/// # Safety
/// Same contract as [`kestrel_git_set_credential_callback`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_set_ssh_callback(
    git: *mut KestrelGit,
    key: KestrelGitSshKeyCallback,
    key_user_data: *mut c_void,
    host_key: KestrelGitSshHostKeyCallback,
    host_key_user_data: *mut c_void,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        state.ssh = Some(Arc::new(SshBridge {
            key,
            key_data: key_user_data,
            host_key,
            host_key_data: host_key_user_data,
        }) as Arc<dyn SshAuthProvider>);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Installs (or clears, with null) the transport progress callback.
///
/// # Safety
/// Same contract as [`kestrel_git_set_credential_callback`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_set_progress_callback(
    git: *mut KestrelGit,
    callback: KestrelGitProgressCallback,
    user_data: *mut c_void,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(git) }) else {
            return KestrelStatus::NullHandle;
        };
        state.progress = callback.map(|callback| {
            Arc::new(ProgressBridge {
                callback: Some(callback),
                user_data,
            }) as Arc<dyn ProgressSink>
        });
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Requests cancellation of the in-flight fetch/pull/push, if any.
/// This is the one export that may be called from another thread
/// while a transport operation runs on this handle; with nothing in
/// flight it is a no-op and never poisons the next operation.
///
/// # Safety
/// `git` must be a live handle (or null, reported). Do not race
/// this with [`kestrel_git_close`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_request_cancel(git: *mut KestrelGit) -> KestrelStatus {
    guard_status(|| {
        if git.is_null() {
            return KestrelStatus::NullHandle;
        }
        // SAFETY: caller guarantees a live handle not being closed
        // concurrently; only the Mutex-guarded token slot is touched.
        let slot = unsafe { &(*git).active_cancel };
        let token = slot.lock().ok().and_then(|guard| guard.clone());
        if let Some(token) = token {
            token.cancel();
        }
        KestrelStatus::Ok
    })
}

fn pull_outcome_value(outcome: &PullOutcome) -> serde_json::Value {
    match outcome {
        PullOutcome::UpToDate => serde_json::json!({"outcome": "up_to_date"}),
        PullOutcome::FastForwarded { branch, from, to } => serde_json::json!({
            "outcome": "fast_forwarded", "branch": branch, "from": from, "to": to,
        }),
        PullOutcome::Diverged { ahead, behind } => serde_json::json!({
            "outcome": "diverged", "ahead": ahead, "behind": behind,
        }),
        PullOutcome::NoUpstream => serde_json::json!({"outcome": "no_upstream"}),
        PullOutcome::DetachedHead => serde_json::json!({"outcome": "detached_head"}),
    }
}

/// Fetches from `remote` (a configured name like `"origin"`, or an
/// ad-hoc URL when `remote_is_url` is non-zero), updating
/// remote-tracking refs, and writes
/// `{"received_pack": bool, "refs": [{"local_ref", "old_oid"|null,
/// "new_oid"}]}` to `out`. Blocking: call off the main thread.
///
/// # Safety
/// `git` must be a live handle (or null, reported); `remote` must be
/// a valid NUL-terminated string; `out` must be writable (or null,
/// reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_fetch(
    git: *mut KestrelGit,
    remote: *const c_char,
    remote_is_url: u32,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        if git.is_null() {
            return KestrelStatus::NullHandle;
        }
        // SAFETY: caller guarantees `remote` NUL-terminated or null.
        let Ok(remote) = (unsafe { required_string(remote) }) else {
            return if remote.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees a live handle; this shared borrow
        // only lasts for the transport call. The cancel slot is
        // Mutex-guarded so kestrel_git_request_cancel may run
        // concurrently on another thread.
        let state: &KestrelGit = unsafe { &*git };
        let token = CancelToken::new();
        if let Ok(mut slot) = state.active_cancel.lock() {
            *slot = Some(token.clone());
        }
        let options = remote_options(state, &token);
        let result = state
            .repo
            .fetch(remote_ref(&remote, remote_is_url != 0), &options);
        if let Ok(mut slot) = state.active_cancel.lock() {
            *slot = None;
        }
        // SAFETY: transport call finished; no borrow of state is live
        // on this thread, so a unique borrow for last_error is sound
        // (concurrent request_cancel only touches the Mutex slot).
        let state_mut: &mut KestrelGit = unsafe { &mut *git };
        match result {
            Ok(outcome) => {
                state_mut.last_error.clear();
                let value = serde_json::json!({
                    "received_pack": outcome.received_pack,
                    "refs": outcome.refs.iter().map(|r| serde_json::json!({
                        "local_ref": r.local_ref,
                        "old_oid": r.old_oid,
                        "new_oid": r.new_oid,
                    })).collect::<Vec<_>>(),
                });
                // SAFETY: `out` checked non-null and writable.
                unsafe { json_out(out, &value) }
            }
            Err(error) => {
                state_mut.last_error = error.to_string();
                map_git_error(&error)
            }
        }
    })
}

/// Fetches from `remote`, then fast-forwards the current branch to
/// its upstream (merge/rebase are not attempted; divergence is
/// reported). Writes an outcome object to `out`: `up_to_date`,
/// `fast_forwarded` (+branch/from/to), `diverged` (+ahead/behind),
/// `no_upstream`, or `detached_head`. Blocking: call off the main
/// thread.
///
/// # Safety
/// Same contract as [`kestrel_git_fetch`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_pull(
    git: *mut KestrelGit,
    remote: *const c_char,
    remote_is_url: u32,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        if git.is_null() {
            return KestrelStatus::NullHandle;
        }
        // SAFETY: caller guarantees `remote` NUL-terminated or null.
        let Ok(remote) = (unsafe { required_string(remote) }) else {
            return if remote.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: see kestrel_git_fetch for the borrow discipline.
        let state: &KestrelGit = unsafe { &*git };
        let token = CancelToken::new();
        if let Ok(mut slot) = state.active_cancel.lock() {
            *slot = Some(token.clone());
        }
        let options = remote_options(state, &token);
        let result = state
            .repo
            .pull(remote_ref(&remote, remote_is_url != 0), &options);
        if let Ok(mut slot) = state.active_cancel.lock() {
            *slot = None;
        }
        // SAFETY: see kestrel_git_fetch.
        let state_mut: &mut KestrelGit = unsafe { &mut *git };
        match result {
            Ok(outcome) => {
                state_mut.last_error.clear();
                let value = pull_outcome_value(&outcome);
                // SAFETY: `out` checked non-null and writable.
                unsafe { json_out(out, &value) }
            }
            Err(error) => {
                state_mut.last_error = error.to_string();
                map_git_error(&error)
            }
        }
    })
}

/// Pushes to `remote`. `refspec` is one refspec (`src:dst`, `src`, or
/// `:dst` to delete; branch name, full ref, or hex oid); null or
/// empty pushes the current branch to its upstream (or same-named
/// branch). Writes `{"unpack_ok": bool, "pack_bytes": n, "refs":
/// [{"ref_name", "accepted": bool, "message"|null}]}` to `out`.
/// Blocking: call off the main thread.
///
/// # Safety
/// `git` must be a live handle (or null, reported); `remote` and
/// `refspec` must be valid NUL-terminated strings (`refspec` may be
/// null); `out` must be writable (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_push(
    git: *mut KestrelGit,
    remote: *const c_char,
    remote_is_url: u32,
    refspec: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        if git.is_null() {
            return KestrelStatus::NullHandle;
        }
        // SAFETY: caller guarantees strings NUL-terminated or null.
        let (Ok(remote), Ok(spec)) = (unsafe { required_string(remote) }, unsafe {
            optional_string(refspec)
        }) else {
            return if remote.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let specs: Vec<String> = match spec {
            Some(s) if !s.is_empty() => vec![s],
            _ => Vec::new(),
        };
        let spec_refs: Vec<&str> = specs.iter().map(String::as_str).collect();
        // SAFETY: see kestrel_git_fetch for the borrow discipline.
        let state: &KestrelGit = unsafe { &*git };
        let token = CancelToken::new();
        if let Ok(mut slot) = state.active_cancel.lock() {
            *slot = Some(token.clone());
        }
        let options = remote_options(state, &token);
        let result = state.repo.push(
            remote_ref(&remote, remote_is_url != 0),
            &spec_refs,
            &options,
        );
        if let Ok(mut slot) = state.active_cancel.lock() {
            *slot = None;
        }
        // SAFETY: see kestrel_git_fetch.
        let state_mut: &mut KestrelGit = unsafe { &mut *git };
        match result {
            Ok(outcome) => {
                state_mut.last_error.clear();
                let value = serde_json::json!({
                    "unpack_ok": outcome.unpack_ok,
                    "pack_bytes": outcome.pack_bytes,
                    "refs": outcome.refs.iter().map(|r| serde_json::json!({
                        "ref_name": r.ref_name,
                        "accepted": r.accepted,
                        "message": r.message,
                    })).collect::<Vec<_>>(),
                });
                // SAFETY: `out` checked non-null and writable.
                unsafe { json_out(out, &value) }
            }
            Err(error) => {
                state_mut.last_error = error.to_string();
                map_git_error(&error)
            }
        }
    })
}

/// Classifies `url` (a remote URL) as SSH / HTTPS / local and writes
/// the [`KestrelGitTransport`] code to `transport_out` (zeroed first;
/// null out reports [`KestrelStatus::InvalidArgument`]). Pure: no
/// handle needed, so the panel can label a remote before opening a
/// repository.
///
/// # Safety
/// `url` must be a valid NUL-terminated string (or null, reported);
/// `transport_out` must be writable for one `u32` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_git_transport_for_url(
    url: *const c_char,
    transport_out: *mut u32,
) -> KestrelStatus {
    guard_status(|| {
        if !transport_out.is_null() {
            // SAFETY: caller guarantees non-null outs are writable.
            unsafe { *transport_out = 0 };
        }
        // SAFETY: caller guarantees `url` NUL-terminated or null.
        let Ok(url) = (unsafe { required_string(url) }) else {
            return if url.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        if transport_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        let code = KestrelGitTransport::from_engine(kestrel_git::transport_for_url(&url)).as_i32();
        // SAFETY: checked non-null above and writable per contract.
        unsafe { *transport_out = code as u32 };
        KestrelStatus::Ok
    })
}

/// Text-lines view used by [`diff_json`] tests (kept crate-private:
/// line splitting is `kestrel-git's` own model, terminators included).
#[cfg(test)]
fn lines_of(text: &str) -> Vec<&str> {
    split_lines(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kestrel_string_free;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kestrel-capi-git-test-{}-{label}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    struct Fixture {
        dir: PathBuf,
        home: PathBuf,
    }

    impl Fixture {
        fn new() -> Option<Self> {
            let dir = temp_dir("repo");
            let home = PathBuf::from(format!("{}-home", dir.display()));
            let _ = fs::remove_dir_all(&home);
            fs::create_dir_all(&home).ok()?;
            let fx = Fixture { dir, home };
            // Skip (rather than fail) where the git CLI is unavailable;
            // CI images for this repo ship it (the engine's own git
            // tests require it the same way).
            if fx.git(&["init", "-b", "main"]).is_err() {
                let _ = fs::remove_dir_all(&fx.dir);
                return None;
            }
            fx.git_ok(&["config", "user.email", "kestrel-test@example.com"]);
            fx.git_ok(&["config", "user.name", "Kestrel Test"]);
            fx.git_ok(&["config", "commit.gpgsign", "false"]);
            Some(fx)
        }

        fn git(&self, args: &[&str]) -> Result<String, String> {
            let output = Command::new("git")
                .args(args)
                .current_dir(&self.dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &self.home)
                .env("GIT_CONFIG_GLOBAL", self.home.join(".gitconfig"))
                .env_remove("GIT_AUTHOR_NAME")
                .env_remove("GIT_AUTHOR_EMAIL")
                .env_remove("GIT_COMMITTER_NAME")
                .env_remove("GIT_COMMITTER_EMAIL")
                .env_remove("GIT_CONFIG_COUNT")
                .output()
                .map_err(|e| e.to_string())?;
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if output.status.success() {
                Ok(text)
            } else {
                Err(text)
            }
        }

        fn git_ok(&self, args: &[&str]) -> String {
            self.git(args)
                .unwrap_or_else(|e| panic!("git {args:?} failed: {e}"))
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.dir.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, text).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
            let _ = fs::remove_dir_all(&self.home);
        }
    }

    /// Reads a core-owned string out and frees it.
    /// # Safety-caller: `out` must hold a live core string.
    unsafe fn take_string(out: &KestrelString) -> String {
        let bytes = if out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
        };
        assert_eq!(unsafe { kestrel_string_free(out) }, KestrelStatus::Ok);
        String::from_utf8(bytes).unwrap()
    }

    /// Opens through the C ABI and unwraps the handle.
    fn open_fixture(fx: &Fixture) -> *mut KestrelGit {
        let path = std::ffi::CString::new(fx.dir.to_string_lossy().as_ref()).unwrap();
        let mut status = KestrelStatus::Panic;
        let mut error = KestrelString::EMPTY;
        let git = unsafe { kestrel_git_open(path.as_ptr(), &mut status, &mut error) };
        assert_eq!(status, KestrelStatus::Ok);
        assert!(error.ptr.is_null() && error.len == 0, "no error on success");
        assert!(!git.is_null());
        git
    }

    fn json_at(out: &KestrelString) -> serde_json::Value {
        let text = unsafe { take_string(out) };
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("bad JSON {text:?}: {e}"))
    }

    #[test]
    fn open_errors_report_status_and_message() {
        let mut status = KestrelStatus::Ok;
        let mut error = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        unsafe {
            // Null path.
            let git = kestrel_git_open(std::ptr::null(), &mut status, &mut error);
            assert!(git.is_null());
            assert_eq!(status, KestrelStatus::NullString);
            assert!(!take_string(&error).is_empty());

            // Missing path.
            let missing = std::ffi::CString::new("/nonexistent/kestrel-capi-git").unwrap();
            let git = kestrel_git_open(missing.as_ptr(), &mut status, &mut error);
            assert!(git.is_null());
            assert_eq!(status, KestrelStatus::InvalidPath);
            assert!(take_string(&error).contains("does not exist"));

            // Invalid UTF-8.
            let bad: [u8; 2] = [0xFF, 0x00];
            let git = kestrel_git_open(bad.as_ptr().cast(), &mut status, &mut error);
            assert!(git.is_null());
            assert_eq!(status, KestrelStatus::InvalidUtf8);
            let _ = take_string(&error);

            // Null outs are tolerated on open.
            let git =
                kestrel_git_open(missing.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut());
            assert!(git.is_null());
        }
    }

    #[test]
    fn panel_flow_status_stage_commit_branch_log_diff() {
        let Some(fx) = Fixture::new() else { return };
        fx.write("src/main.rs", "fn main() {}\n");
        fx.git_ok(&["add", "."]);
        fx.git_ok(&["commit", "-m", "seed"]);
        let git = open_fixture(&fx);
        unsafe {
            // Header queries.
            let mut out = KestrelString::EMPTY;
            assert_eq!(kestrel_git_branch_name(git, &mut out), KestrelStatus::Ok);
            assert_eq!(take_string(&out), "main");
            assert_eq!(kestrel_git_head_oid(git, &mut out), KestrelStatus::Ok);
            let head = take_string(&out);
            assert_eq!(head.len(), 40, "hex oid: {head}");

            let (mut ahead, mut behind, mut has) = (9u64, 9u64, 9u32);
            assert_eq!(
                kestrel_git_ahead_behind(git, &mut ahead, &mut behind, &mut has),
                KestrelStatus::Ok
            );
            assert_eq!((ahead, behind, has), (0, 0, 0), "no upstream configured");

            // Clean tree: no entries.
            assert_eq!(
                kestrel_git_status(git, KestrelGitUntrackedMode::Files.as_i32(), &mut out),
                KestrelStatus::Ok
            );
            let value = json_at(&out);
            assert_eq!(value["branch"], "main");
            assert_eq!(value["entries"].as_array().unwrap().len(), 0);

            // Modify + add: status reflects both axes; diff shows hunks.
            fx.write("src/main.rs", "fn main() { println!(\"hi\"); }\n");
            fx.write("notes.txt", "scratch\n");
            assert_eq!(
                kestrel_git_status(git, KestrelGitUntrackedMode::Files.as_i32(), &mut out),
                KestrelStatus::Ok
            );
            let value = json_at(&out);
            let entries = value["entries"].as_array().unwrap();
            assert_eq!(entries.len(), 2);
            let main_entry = entries
                .iter()
                .find(|e| e["path"] == "src/main.rs")
                .expect("main.rs entry");
            assert_eq!(main_entry["index"], "unmodified");
            assert_eq!(main_entry["worktree"], "modified");
            let notes = entries.iter().find(|e| e["path"] == "notes.txt").unwrap();
            assert_eq!(notes["worktree"], "untracked");

            // Worktree diff against the on-disk file.
            let path = std::ffi::CString::new("src/main.rs").unwrap();
            assert_eq!(
                kestrel_git_diff_file(git, path.as_ptr(), 0, std::ptr::null(), 0, &mut out),
                KestrelStatus::Ok
            );
            let value = json_at(&out);
            let hunks = value["hunks"].as_array().unwrap();
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0]["mark"], "modified");
            let kinds: Vec<&str> = hunks[0]["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["kind"].as_str().unwrap())
                .collect();
            assert_eq!(kinds, ["delete", "insert"]);

            // Stage everything, then the staged diff flips sides.
            assert_eq!(kestrel_git_stage_all(git), KestrelStatus::Ok);
            assert_eq!(
                kestrel_git_status(git, KestrelGitUntrackedMode::Files.as_i32(), &mut out),
                KestrelStatus::Ok
            );
            let value = json_at(&out);
            for entry in value["entries"].as_array().unwrap() {
                assert_eq!(entry["worktree"], "unmodified", "{entry}");
            }
            assert_eq!(
                kestrel_git_diff_file(git, path.as_ptr(), 1, std::ptr::null(), 0, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(json_at(&out)["hunks"].as_array().unwrap().len(), 1);

            // Commit through the C ABI; log shows it.
            let msg = std::ffi::CString::new("change main").unwrap();
            assert_eq!(
                kestrel_git_commit(
                    git,
                    msg.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    &mut out,
                ),
                KestrelStatus::Ok
            );
            let oid = take_string(&out);
            assert_eq!(oid.len(), 40);
            assert_ne!(oid, head);
            // Cross-check with the real git CLI.
            assert_eq!(fx.git_ok(&["rev-parse", "HEAD"]).trim(), oid);

            assert_eq!(kestrel_git_log(git, 10, 0, &mut out), KestrelStatus::Ok);
            let value = json_at(&out);
            let commits = value.as_array().unwrap();
            assert_eq!(commits.len(), 2);
            assert_eq!(commits[0]["summary"], "change main");
            assert_eq!(commits[0]["id"], oid);

            // Empty-message commit fails without moving HEAD and
            // leaves a last-error; the next success clears it.
            let empty = std::ffi::CString::new("  \n# only a comment\n").unwrap();
            assert_eq!(
                kestrel_git_commit(
                    git,
                    empty.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    &mut out,
                ),
                KestrelStatus::InvalidArgument
            );
            assert!(out.ptr.is_null() && out.len == 0, "oid out zeroed on error");
            assert_eq!(kestrel_git_last_error(git, &mut out), KestrelStatus::Ok);
            assert!(!take_string(&out).is_empty());
            assert_eq!(fx.git_ok(&["rev-parse", "HEAD"]).trim(), oid);

            // Branch lifecycle.
            let feature = std::ffi::CString::new("feature/x").unwrap();
            assert_eq!(
                kestrel_git_create_branch(git, feature.as_ptr(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_git_branches(git, &mut out), KestrelStatus::Ok);
            let value = json_at(&out);
            let names: Vec<&str> = value
                .as_array()
                .unwrap()
                .iter()
                .map(|b| b["name"].as_str().unwrap())
                .collect();
            assert!(names.contains(&"feature/x"), "{names:?}");
            assert_eq!(
                kestrel_git_checkout_branch(git, feature.as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_git_branch_name(git, &mut out), KestrelStatus::Ok);
            assert_eq!(take_string(&out), "feature/x");
            let main_name = std::ffi::CString::new("main").unwrap();
            assert_eq!(
                kestrel_git_checkout_branch(git, main_name.as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_git_delete_branch(git, feature.as_ptr(), 0),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_git_checkout_branch(git, feature.as_ptr()),
                KestrelStatus::NotFound
            );
            assert_eq!(kestrel_git_close(git), KestrelStatus::Ok);
        }
    }

    #[test]
    fn error_paths_zero_outs_and_map_statuses() {
        let Some(fx) = Fixture::new() else { return };
        let git = open_fixture(&fx);
        let sentinel = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        unsafe {
            // Null handle + stale out is zeroed.
            let mut out = sentinel;
            assert_eq!(
                kestrel_git_status(std::ptr::null_mut(), 0, &mut out),
                KestrelStatus::NullHandle
            );
            assert!(out.ptr.is_null() && out.len == 0);
            // Null out.
            assert_eq!(
                kestrel_git_status(git, 0, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            // Unknown untracked mode.
            let mut out = sentinel;
            assert_eq!(
                kestrel_git_status(git, 99, &mut out),
                KestrelStatus::InvalidArgument
            );
            assert!(out.ptr.is_null() && out.len == 0);
            // Escaping path.
            let escape = std::ffi::CString::new("../escape.txt").unwrap();
            assert_eq!(
                kestrel_git_stage_file(git, escape.as_ptr()),
                KestrelStatus::InvalidPath
            );
            // Null path string.
            assert_eq!(
                kestrel_git_unstage_file(git, std::ptr::null()),
                KestrelStatus::NullString
            );
            // Missing branch delete.
            let nope = std::ffi::CString::new("nope").unwrap();
            assert_eq!(
                kestrel_git_delete_branch(git, nope.as_ptr(), 1),
                KestrelStatus::NotFound
            );
            // Half an identity pair.
            let msg = std::ffi::CString::new("x").unwrap();
            let name = std::ffi::CString::new("Will").unwrap();
            let mut oid = sentinel;
            assert_eq!(
                kestrel_git_commit(
                    git,
                    msg.as_ptr(),
                    name.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    &mut oid
                ),
                KestrelStatus::InvalidArgument
            );
            assert!(oid.ptr.is_null() && oid.len == 0);
            assert_eq!(kestrel_git_close(git), KestrelStatus::Ok);
            assert_eq!(kestrel_git_close(std::ptr::null_mut()), KestrelStatus::Ok);
        }
    }

    #[test]
    fn diff_file_rejects_paths_outside_the_repo() {
        let Some(fx) = Fixture::new() else {
            return;
        };
        fx.write("tracked.txt", "one\n");
        fx.git_ok(&["add", "tracked.txt"]);
        fx.git_ok(&["commit", "-m", "init"]);
        // A secret target outside the worktree, reachable both
        // absolutely and via `..` from the repo root.
        let secret_name = format!(
            "kestrel-diff-secret-{}-{}.txt",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let secret = fx.dir.parent().unwrap().join(&secret_name);
        fs::write(&secret, "SECRET\n").unwrap();
        let git = open_fixture(&fx);
        let mut out = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        let attempts: Vec<(String, u32)> = vec![
            (secret.to_string_lossy().into_owned(), 0),
            (format!("../{secret_name}"), 0),
            (format!("../{secret_name}"), 1),
            (".git/config".to_string(), 0),
            (String::new(), 0),
            (".".to_string(), 0),
        ];
        for (raw, staged) in &attempts {
            let path = std::ffi::CString::new(raw.as_str()).unwrap();
            assert_eq!(
                unsafe {
                    kestrel_git_diff_file(
                        git,
                        path.as_ptr(),
                        *staged,
                        std::ptr::null(),
                        0,
                        &mut out,
                    )
                },
                KestrelStatus::InvalidPath,
                "path {raw:?} staged={staged}"
            );
            assert!(
                out.ptr.is_null() && out.len == 0,
                "out zeroed on error for {raw:?}"
            );
            out = KestrelString {
                ptr: b"stale!".as_ptr().cast(),
                len: 99,
            };
        }
        let mut error = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_git_last_error(git, &mut error) },
            KestrelStatus::Ok
        );
        assert!(
            unsafe { take_string(&error) }.contains("invalid path"),
            "sticky error describes the rejection"
        );
        // A normal in-repo path still diffs.
        let path = std::ffi::CString::new("tracked.txt").unwrap();
        assert_eq!(
            unsafe { kestrel_git_diff_file(git, path.as_ptr(), 0, std::ptr::null(), 0, &mut out) },
            KestrelStatus::Ok
        );
        assert_eq!(json_at(&out)["path"], "tracked.txt");
        assert_eq!(unsafe { kestrel_git_close(git) }, KestrelStatus::Ok);
        let _ = fs::remove_file(&secret);
    }

    #[test]
    fn diff_json_expands_context_and_uses_live_text() {
        let text = "a\nb\nc\nd\ne\nf\ng\n";
        let value = diff_json("x.rs", false, text, "a\nb\nC\nd\ne\nf\ng\n", 1);
        let hunks = value["hunks"].as_array().unwrap();
        assert_eq!(hunks.len(), 1);
        let lines = hunks[0]["lines"].as_array().unwrap();
        let kinds: Vec<&str> = lines.iter().map(|l| l["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["context", "delete", "insert", "context"]);
        assert_eq!(lines[0]["text"], "b");
        assert_eq!(lines[0]["old_line"], 2);
        assert_eq!(lines[1]["text"], "c");
        assert_eq!(lines[2]["text"], "C");
        assert_eq!(lines[2]["new_line"], 3);
        assert_eq!(lines[3]["text"], "d");
        assert_eq!(lines_of(text).len(), 7);
    }

    #[test]
    fn transport_and_mode_codes_round_trip() {
        for mode in KestrelGitUntrackedMode::ALL {
            assert_eq!(KestrelGitUntrackedMode::from_i32(mode.as_i32()), Some(mode));
        }
        assert_eq!(KestrelGitUntrackedMode::from_i32(-1), None);
        assert_eq!(KestrelGitUntrackedMode::from_i32(4), None);
        for transport in KestrelGitTransport::ALL {
            assert_eq!(
                KestrelGitTransport::from_i32(transport.as_i32()),
                Some(transport)
            );
        }
        unsafe {
            let mut code = 99u32;
            let ssh = std::ffi::CString::new("git@github.com:WillCraig/kestrel.git").unwrap();
            assert_eq!(
                kestrel_git_transport_for_url(ssh.as_ptr(), &mut code),
                KestrelStatus::Ok
            );
            assert_eq!(code, KestrelGitTransport::Ssh.as_i32() as u32);
            let https = std::ffi::CString::new("https://github.com/x/y").unwrap();
            assert_eq!(
                kestrel_git_transport_for_url(https.as_ptr(), &mut code),
                KestrelStatus::Ok
            );
            assert_eq!(code, KestrelGitTransport::Https.as_i32() as u32);
            assert_eq!(
                kestrel_git_transport_for_url(std::ptr::null(), &mut code),
                KestrelStatus::NullString
            );
            assert_eq!(code, 0, "out zeroed on error");
        }
    }

    #[test]
    fn commit_template_is_a_freeable_owned_copy() {
        let mut out = KestrelString::EMPTY;
        unsafe {
            assert_eq!(kestrel_git_commit_template(&mut out), KestrelStatus::Ok);
            let text = take_string(&out);
            assert_eq!(text, kestrel_git::default_commit_template());
            assert_eq!(
                kestrel_git_commit_template(std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
        }
    }
    #[test]
    fn transport_fetch_pull_push_over_local_remote() {
        // Mirrors the engine's own transport fixtures
        // (crates/git/tests/transport.rs): a bare origin, a CLI clone
        // as the working repo, ad-hoc URL remotes (the named-remote
        // path goes through the same engine code but the URL shape is
        // the one the engine tests pin).
        let Some(fx) = Fixture::new() else { return };
        let run = |dir: &Path, args: &[&str]| -> String {
            let output = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &fx.home)
                .env("GIT_CONFIG_GLOBAL", fx.home.join(".gitconfig"))
                .env_remove("GIT_AUTHOR_NAME")
                .env_remove("GIT_AUTHOR_EMAIL")
                .env_remove("GIT_COMMITTER_NAME")
                .env_remove("GIT_COMMITTER_EMAIL")
                .env_remove("GIT_CONFIG_COUNT")
                .output()
                .expect("spawn git");
            assert!(
                output.status.success(),
                "git {args:?} in {dir:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        fx.write("app.txt", "one\n");
        fx.git_ok(&["add", "."]);
        fx.git_ok(&["commit", "-m", "seed"]);
        let bare = temp_dir("bare");
        let init = Command::new("git")
            .args(["init", "--bare", "-b", "main"])
            .arg(&bare)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &fx.home)
            .output()
            .expect("spawn git init --bare");
        assert!(init.status.success(), "bare init failed");
        fx.git_ok(&["push", bare.to_str().unwrap(), "main"]);
        let seed = fx.git_ok(&["rev-parse", "HEAD"]).trim().to_owned();

        // Working clone (has origin/main upstream configured by clone).
        let work = temp_dir("work");
        let clone = Command::new("git")
            .args(["clone"])
            .arg(&bare)
            .arg(&work)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &fx.home)
            .output()
            .expect("spawn git clone");
        assert!(clone.status.success(), "clone failed");
        run(&work, &["config", "user.email", "kestrel-test@example.com"]);
        run(&work, &["config", "user.name", "Kestrel Test"]);
        run(&work, &["config", "commit.gpgsign", "false"]);
        assert_eq!(run(&work, &["rev-parse", "HEAD"]), seed);

        let work_windows = work.clone();
        let fx2 = Fixture {
            dir: work_windows,
            home: fx.home.clone(),
        };
        let git = open_fixture(&fx2);
        let bare_c = std::ffi::CString::new(bare.to_string_lossy().as_ref()).unwrap();
        unsafe {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_git_set_credential_callback(
                    git,
                    None,
                    std::ptr::null_mut(),
                    None,
                    std::ptr::null_mut()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_git_request_cancel(std::ptr::null_mut()),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_git_request_cancel(git), KestrelStatus::Ok);

            // Fetch with nothing new: no ref updates.
            assert_eq!(
                kestrel_git_fetch(git, bare_c.as_ptr(), 1, &mut out),
                KestrelStatus::Ok
            );
            let value = json_at(&out);
            assert_eq!(value["refs"].as_array().unwrap().len(), 0, "{value}");

            // Advance origin from a second clone (CLI), then pull
            // fast-forwards the working clone through the C ABI.
            let other = temp_dir("other");
            let clone2 = Command::new("git")
                .args(["clone"])
                .arg(&bare)
                .arg(&other)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &fx.home)
                .output()
                .expect("spawn git clone");
            assert!(clone2.status.success(), "clone2 failed");
            run(&other, &["config", "user.email", "other@example.com"]);
            run(&other, &["config", "user.name", "Other"]);
            fs::write(other.join("app.txt"), "two\n").unwrap();
            run(&other, &["add", "."]);
            run(&other, &["commit", "-m", "advance"]);
            let advanced = run(&other, &["rev-parse", "HEAD"]);
            run(&other, &["push", "origin", "main"]);

            assert_eq!(
                kestrel_git_pull(git, bare_c.as_ptr(), 1, &mut out),
                KestrelStatus::Ok
            );
            let value = json_at(&out);
            assert_eq!(value["outcome"], "fast_forwarded", "{value}");
            assert_eq!(value["to"], advanced);
            assert_eq!(fs::read_to_string(work.join("app.txt")).unwrap(), "two\n");

            // New local commit, pushed through the C ABI by refspec.
            fs::write(work.join("app.txt"), "three\n").unwrap();
            run(&work, &["add", "."]);
            run(&work, &["commit", "-m", "third"]);
            let tip = run(&work, &["rev-parse", "HEAD"]);
            let spec = std::ffi::CString::new("main:main").unwrap();
            assert_eq!(
                kestrel_git_push(git, bare_c.as_ptr(), 1, spec.as_ptr(), &mut out),
                KestrelStatus::Ok,
                "push failed: {}",
                {
                    let mut e = KestrelString::EMPTY;
                    let _ = kestrel_git_last_error(git, &mut e);
                    take_string(&e)
                }
            );
            let value = json_at(&out);
            assert_eq!(value["unpack_ok"], true, "{value}");
            let refs = value["refs"].as_array().unwrap();
            assert_eq!(refs.len(), 1);
            assert_eq!(refs[0]["accepted"], true, "{value}");
            assert_eq!(run(&bare, &["rev-parse", "refs/heads/main"]), tip);

            // Unknown named remote: engine error + last-error detail.
            let nope = std::ffi::CString::new("no-such-remote").unwrap();
            let mut err_out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_git_fetch(git, nope.as_ptr(), 0, &mut err_out),
                KestrelStatus::InvalidArgument
            );
            assert!(err_out.ptr.is_null() && err_out.len == 0);
            assert_eq!(kestrel_git_last_error(git, &mut err_out), KestrelStatus::Ok);
            assert!(!take_string(&err_out).is_empty());

            assert_eq!(kestrel_git_close(git), KestrelStatus::Ok);
        }
        let _ = fs::remove_dir_all(&bare);
        let _ = fs::remove_dir_all(&work);
    }

    const EIGHT: &str = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
    const EIGHT_EDITED: &str = "line1\nLINE2\nline3\nline4\nline5\nline6\nLINE7\nline8\n";
    const FIRST_ONLY: &str = "line1\nLINE2\nline3\nline4\nline5\nline6\nline7\nline8\n";

    /// The change-only range of the `i`th hunk in a diff payload.
    fn hunk_range(value: &serde_json::Value, i: usize) -> (usize, usize, usize, usize) {
        let hunk = &value["hunks"][i];
        (
            hunk["old_start"].as_u64().unwrap() as usize,
            hunk["old_count"].as_u64().unwrap() as usize,
            hunk["new_start"].as_u64().unwrap() as usize,
            hunk["new_count"].as_u64().unwrap() as usize,
        )
    }

    /// Index content of `rel` via the CLI, trailing newline trimmed.
    fn index_text(fx: &Fixture, rel: &str) -> String {
        fx.git_ok(&["show", &format!(":{rel}")])
            .trim_end_matches('\n')
            .to_string()
    }

    #[test]
    fn per_hunk_stage_unstage_and_discard_roundtrip() {
        let Some(fx) = Fixture::new() else { return };
        fx.write("tracked.txt", EIGHT);
        fx.git_ok(&["add", "."]);
        fx.git_ok(&["commit", "-m", "seed"]);
        fx.write("tracked.txt", EIGHT_EDITED);
        let git = open_fixture(&fx);
        let path = std::ffi::CString::new("tracked.txt").unwrap();
        unsafe {
            let mut out = KestrelString::EMPTY;
            // Two hunks in the worktree diff.
            assert_eq!(
                kestrel_git_diff_file(git, path.as_ptr(), 0, std::ptr::null(), 0, &mut out),
                KestrelStatus::Ok
            );
            let value = json_at(&out);
            assert_eq!(value["hunks"].as_array().unwrap().len(), 2);

            // Stage only the first hunk, addressed by its change-only
            // range from the diff payload.
            let (os, oc, ns, nc) = hunk_range(&value, 0);
            assert_eq!(
                kestrel_git_stage_hunk(git, path.as_ptr(), os, oc, ns, nc),
                KestrelStatus::Ok
            );
            assert_eq!(
                index_text(&fx, "tracked.txt"),
                FIRST_ONLY.trim_end_matches('\n')
            );

            // Unstage it again.
            assert_eq!(
                kestrel_git_unstage_hunk(git, path.as_ptr(), os, oc, ns, nc),
                KestrelStatus::Ok
            );
            assert_eq!(index_text(&fx, "tracked.txt"), EIGHT.trim_end_matches('\n'));

            // Discard the second hunk from the worktree; unconfirmed is
            // refused untouched, confirmed reverts only that hunk.
            let (os, oc, ns, nc) = hunk_range(&value, 1);
            assert_eq!(
                kestrel_git_discard_hunk(git, path.as_ptr(), os, oc, ns, nc, 0),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                fs::read_to_string(fx.dir.join("tracked.txt")).unwrap(),
                EIGHT_EDITED,
                "unconfirmed discard must not touch the file"
            );
            assert_eq!(
                kestrel_git_discard_hunk(git, path.as_ptr(), os, oc, ns, nc, 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                fs::read_to_string(fx.dir.join("tracked.txt")).unwrap(),
                FIRST_ONLY,
                "second hunk discarded, first kept"
            );

            // Discard the whole file (confirmed): revert to HEAD.
            assert_eq!(
                kestrel_git_discard_file(git, path.as_ptr(), 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                fs::read_to_string(fx.dir.join("tracked.txt")).unwrap(),
                EIGHT,
                "discard file reverts to HEAD content"
            );
            assert_eq!(kestrel_git_close(git), KestrelStatus::Ok);
        }
    }

    #[test]
    fn amend_rewrites_head_with_reword_and_staged_changes() {
        let Some(fx) = Fixture::new() else { return };
        fx.write("a.txt", "one\n");
        fx.git_ok(&["add", "."]);
        fx.git_ok(&["commit", "-m", "seed"]);
        // A second commit so the amended commit has a parent to
        // preserve.
        fx.write("a.txt", "one plus\n");
        fx.git_ok(&["add", "."]);
        fx.git_ok(&["commit", "-m", "second"]);
        let git = open_fixture(&fx);
        unsafe {
            let mut out = KestrelString::EMPTY;
            let seed = fx.git_ok(&["rev-parse", "HEAD~1"]).trim().to_string();
            let original = fx.git_ok(&["rev-parse", "HEAD"]).trim().to_string();

            // Reword-only amend with an explicit author override.
            let msg = std::ffi::CString::new("second (reworded)").unwrap();
            let name = std::ffi::CString::new("Override").unwrap();
            let email = std::ffi::CString::new("o@example.com").unwrap();
            assert_eq!(
                kestrel_git_amend(
                    git,
                    msg.as_ptr(),
                    name.as_ptr(),
                    email.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut out,
                ),
                KestrelStatus::Ok
            );
            let amended = take_string(&out);
            assert_ne!(amended, original);
            assert_eq!(fx.git_ok(&["rev-parse", "HEAD"]).trim(), amended);
            assert_eq!(
                fx.git_ok(&["log", "-1", "--format=%s"]).trim(),
                "second (reworded)"
            );
            assert_eq!(fx.git_ok(&["log", "-1", "--format=%an"]).trim(), "Override");
            assert_eq!(fx.git_ok(&["log", "-1", "--format=%P"]).trim(), seed);

            // Amend again with a staged change and a null message: the
            // tree updates, the message and author are preserved.
            fx.write("a.txt", "two\n");
            fx.git_ok(&["add", "a.txt"]);
            assert_eq!(
                kestrel_git_amend(
                    git,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut out,
                ),
                KestrelStatus::Ok
            );
            let amended2 = take_string(&out);
            assert_ne!(amended2, amended);
            assert_eq!(
                fx.git_ok(&["log", "-1", "--format=%s"]).trim(),
                "second (reworded)"
            );
            assert_eq!(fx.git_ok(&["log", "-1", "--format=%an"]).trim(), "Override");
            assert_eq!(fx.git_ok(&["show", "HEAD:a.txt"]).trim(), "two");

            assert_eq!(kestrel_git_close(git), KestrelStatus::Ok);
        }
    }

    #[test]
    fn per_hunk_error_paths_and_stale_rejection() {
        let Some(fx) = Fixture::new() else { return };
        fx.write("tracked.txt", EIGHT);
        fx.git_ok(&["add", "."]);
        fx.git_ok(&["commit", "-m", "seed"]);
        fx.write("tracked.txt", EIGHT_EDITED);
        let git = open_fixture(&fx);
        let path = std::ffi::CString::new("tracked.txt").unwrap();
        unsafe {
            // Null handle.
            assert_eq!(
                kestrel_git_stage_hunk(std::ptr::null_mut(), path.as_ptr(), 0, 1, 0, 1),
                KestrelStatus::NullHandle
            );
            // Null path.
            assert_eq!(
                kestrel_git_stage_hunk(git, std::ptr::null(), 0, 1, 0, 1),
                KestrelStatus::NullString
            );
            // Empty hunk (zero lines on both sides).
            assert_eq!(
                kestrel_git_stage_hunk(git, path.as_ptr(), 0, 0, 0, 0),
                KestrelStatus::InvalidArgument
            );
            // Stale hunk: an unchanged first line is not a hunk of the
            // current diff, so it is rejected rather than spliced.
            assert_eq!(
                kestrel_git_stage_hunk(git, path.as_ptr(), 0, 1, 0, 1),
                KestrelStatus::InvalidArgument
            );
            let mut err = KestrelString::EMPTY;
            assert_eq!(kestrel_git_last_error(git, &mut err), KestrelStatus::Ok);
            assert!(
                take_string(&err).contains("stale"),
                "last error must explain the stale hunk"
            );
            // Discard requires confirmation.
            assert_eq!(
                kestrel_git_discard_file(git, path.as_ptr(), 0),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_git_discard_hunk(git, path.as_ptr(), 6, 1, 6, 1, 0),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(kestrel_git_close(git), KestrelStatus::Ok);
        }
    }
}
