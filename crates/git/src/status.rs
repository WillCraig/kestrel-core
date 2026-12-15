//! Working-tree status: per-file index (staged) and worktree (unstaged)
//! state, computed with `gix` only.
//!
//! The design mirrors git's porcelain XY model, split into two typed axes
//! so the editor's source-control UI can render "staged changes" and
//! "changes" sections separately:
//!
//! * [`FileStatusEntry::index_status`] compares `HEAD` against the index
//!   (what is staged). Computed here from the HEAD tree and the index,
//!   with exact-object-id rename detection for staged renames.
//! * [`FileStatusEntry::worktree_status`] compares the index against the
//!   working tree (what is not staged yet), including untracked and
//!   optionally ignored files. Computed by `gix`'s index/worktree status
//!   iterator, which runs its directory walk on a producer thread when
//!   the `parallel` feature is enabled.
//!
//! All work is read-only: status never writes the index back (git
//! opportunistically refreshes stat information in the index; we
//! deliberately do not, so status is safe to run concurrently with other
//! readers and cannot contend with a writer). The cost is that files
//! whose stat data went stale are re-hashed on every status call.
//!
//! Known limitation, inherited from `gix`'s stat fast-path: a tracked
//! file modified within the same second the index recorded its stat,
//! without changing size, can still report clean until the index is
//! refreshed (the classic racily-clean case). The editor's own writes
//! are tracked through its buffer state, so the gutter does not depend
//! on this path; external tools that rewrite files in place within that
//! window are affected for at most one status refresh cycle once the
//! index is next written by any git operation.
//!
//! Status is cancellable through [`CancelToken`] and, via
//! [`Repository::spawn_status`], runs off the main thread entirely, as
//! required by the threading model in `ARCHITECTURE.md`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use gix::bstr::BStr;
use gix::objs::tree::EntryMode;
use gix::status::index_worktree::Item as StatusItem;
use gix::status::plumbing::index_as_worktree::traits::{FastEq, SubmoduleStatus};
use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
use gix::status::plumbing::index_as_worktree_with_renames::{
    Entry as DelegateEntry, VisitEntry as DelegateVisit,
};

use crate::repo::{bytes_to_path, GitError, Repository};

/// Cooperative cancellation token for status (and ahead/behind) work.
///
/// Cloning is cheap; every clone observes the same flag. Calling
/// [`CancelToken::cancel`] from any thread makes subsequent
/// [`CancelToken::check`] calls — and any in-flight status iteration —
/// abort with [`GitError::Cancelled`].
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    /// A fresh token that has not been cancelled.
    pub fn new() -> Self {
        CancelToken {
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Signal cancellation. Safe to call from any thread, any number of
    /// times.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    /// Whether cancellation has been requested through any clone.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// `Ok(())` while not cancelled, `Err(GitError::Cancelled)` afterwards.
    pub fn check(&self) -> Result<(), GitError> {
        if self.is_cancelled() {
            Err(GitError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// The shared flag, for handing to `gix`'s interruptible iterators.
    pub(crate) fn arc(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }
}

/// How untracked files are reported by [`Repository::status_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UntrackedFiles {
    /// Respect `status.showUntrackedFiles` from the repository config
    /// (git's default is collapsed directories). This is the default.
    #[default]
    AsConfigured,
    /// Do not report untracked files at all. Also disables the directory
    /// walk entirely, including ignored-file emission.
    None,
    /// Report each untracked directory once instead of the files inside
    /// it (like `git status`'s default "normal" mode).
    Collapsed,
    /// Report every untracked file individually.
    Files,
}

/// Options for [`Repository::status_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusOptions {
    /// How untracked files are reported.
    pub untracked: UntrackedFiles,
    /// Also report ignored files (with
    /// [`FileWorktreeStatus::Ignored`]). Ignored emission makes the
    /// directory walk report paths the editor normally hides, so it is
    /// off by default; it has no effect when `untracked` is
    /// [`UntrackedFiles::None`].
    pub include_ignored: bool,
}

impl Default for StatusOptions {
    fn default() -> Self {
        StatusOptions {
            untracked: UntrackedFiles::AsConfigured,
            include_ignored: false,
        }
    }
}

/// HEAD-to-index (staged) state of one path. Mirrors the first porcelain
/// status column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileIndexStatus {
    /// Index matches HEAD.
    Unmodified,
    /// Present in the index, absent from HEAD.
    Added,
    /// Present in both, with different content or permissions.
    Modified,
    /// Present in HEAD, removed from the index.
    Deleted,
    /// Moved from another path: see
    /// [`FileStatusEntry::rename_from`]. Detection is by exact object id
    /// and mode (see the module docs).
    Renamed,
    /// Present in both, but the kind changed (file ↔ symlink ↔ gitlink).
    TypeChanged,
    /// Unmerged: the index holds conflict stages for this path.
    Conflicted,
}

/// Index-to-worktree (unstaged) state of one path. Mirrors the second
/// porcelain status column, plus untracked/ignored extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileWorktreeStatus {
    /// Worktree matches the index.
    Unmodified,
    /// Tracked file modified (or exec-bit flipped) in the worktree.
    Modified,
    /// Tracked file deleted from the worktree.
    Deleted,
    /// Present in the worktree with a different kind (file ↔ symlink).
    TypeChanged,
    /// Not in the index and not ignored.
    Untracked,
    /// Matched by ignore rules; only reported when
    /// [`StatusOptions::include_ignored`] is set.
    Ignored,
    /// Worktree side of a merge conflict.
    Conflicted,
    /// Intent-to-add placeholder (`git add -N`).
    IntentToAdd,
}

/// Per-file status with separate staged and unstaged axes.
///
/// A file that is both staged-modified and worktree-modified appears once,
/// with both axes set — unlike git porcelain, which prints two lines.
/// Paths are repository-relative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStatusEntry {
    /// Repository-relative path of the entry. For a staged rename this is
    /// the *new* path; the old path is in `rename_from`.
    pub path: PathBuf,
    /// HEAD → index (staged) state.
    pub index_status: FileIndexStatus,
    /// Index → worktree (unstaged) state.
    pub worktree_status: FileWorktreeStatus,
    /// Source path when either axis detected a rename. Currently only
    /// staged renames are detected (exact object-id match).
    pub rename_from: Option<PathBuf>,
}

impl FileStatusEntry {
    /// Whether this path is involved in a merge conflict on either axis.
    pub fn is_conflicted(&self) -> bool {
        matches!(self.index_status, FileIndexStatus::Conflicted)
            || matches!(self.worktree_status, FileWorktreeStatus::Conflicted)
    }

    /// Whether the entry represents an actual change worth surfacing to
    /// the user: anything staged, or any worktree state other than
    /// unmodified/ignored. (Ignored entries are informational only.)
    pub fn has_uncommitted_changes(&self) -> bool {
        !matches!(self.index_status, FileIndexStatus::Unmodified)
            || !matches!(
                self.worktree_status,
                FileWorktreeStatus::Unmodified | FileWorktreeStatus::Ignored
            )
    }
}

/// Handle for a [`Repository::spawn_status`] background computation.
///
/// Dropping the handle without joining cancels the work.
pub struct StatusTask {
    token: CancelToken,
    handle: Option<JoinHandle<Result<Vec<FileStatusEntry>, GitError>>>,
}

impl StatusTask {
    /// Request cancellation of the background computation.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Wait for the background computation to finish.
    ///
    /// # Panics
    ///
    /// Panics if called more than once (the handle has been taken).
    pub fn join(mut self) -> Result<Vec<FileStatusEntry>, GitError> {
        let handle = self.handle.take().expect("StatusTask::join called twice");
        match handle.join() {
            Ok(result) => result,
            Err(_) => Err(GitError::Object(
                "status worker thread panicked".to_string(),
            )),
        }
    }
}

impl Drop for StatusTask {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

impl fmt::Debug for StatusTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StatusTask")
            .field("cancelled", &self.token.is_cancelled())
            .field("finished", &self.handle.is_none())
            .finish()
    }
}

/// Identity of a blob/gitlink in HEAD or the index, for staged comparison
/// and exact rename detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TreeEntryInfo {
    oid: gix::hash::ObjectId,
    mode: EntryMode,
}

/// The coarse kind of a tree entry, for type-change detection. Executable
/// bit changes stay within `Regular` and surface as `Modified`, matching
/// git.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeKind {
    Regular,
    Symlink,
    Gitlink,
}

fn mode_kind(mode: EntryMode) -> ModeKind {
    if mode.is_link() {
        ModeKind::Symlink
    } else if mode.is_commit() {
        ModeKind::Gitlink
    } else {
        ModeKind::Regular
    }
}

impl Repository {
    /// Working-tree status with default options: untracked reporting as
    /// configured by the repository, ignored files excluded, no
    /// cancellation.
    ///
    /// The result is sorted by path and contains only paths that differ
    /// from HEAD or the index (or that are untracked/ignored when those
    /// are being reported). Runs synchronously on the calling thread; for
    /// UI-thread callers prefer [`Repository::spawn_status`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> Result<(), kestrel_git::GitError> {
    /// use kestrel_git::Repository;
    ///
    /// let repo = Repository::open("/path/to/repo")?;
    /// for entry in repo.status()? {
    ///     println!("{:?} {:?}", entry.path, entry.worktree_status);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn status(&self) -> Result<Vec<FileStatusEntry>, GitError> {
        self.status_with_options(&StatusOptions::default(), &CancelToken::default())
    }

    /// Working-tree status with explicit options and cancellation.
    ///
    /// Safe to call from a background thread (it is designed for the
    /// executor described in `ARCHITECTURE.md`). Aborts with
    /// [`GitError::Cancelled`] once `cancel` has been triggered.
    pub fn status_with_options(
        &self,
        options: &StatusOptions,
        cancel: &CancelToken,
    ) -> Result<Vec<FileStatusEntry>, GitError> {
        cancel.check()?;
        let inner = self.inner();

        let (mut entries, head_born) = self.staged_entries(cancel)?;

        cancel.check()?;

        // Index ↔ worktree via gix, including the directory walk that
        // finds untracked (and optionally ignored) files.
        //
        // The high-level platform always prepares submodule status by
        // resolving the HEAD commit (it reads `.gitmodules` from the
        // HEAD tree as a fallback), which makes it fail outright on an
        // unborn branch. For that case, drive the same engine through
        // the low-level API with a no-op submodule delegate. Submodules
        // cannot meaningfully exist in a commit-less repository, so
        // nothing is lost.
        if head_born {
            self.apply_platform_worktree(inner, options, cancel, &mut entries)?;
        } else {
            self.apply_unborn_worktree(inner, options, cancel, &mut entries)?;
        }
        // If cancellation cut the iteration short, the loop above may
        // have ended without an error item; never return partial results
        // as if they were complete.
        cancel.check()?;

        let mut result: Vec<FileStatusEntry> = entries.into_values().collect();
        // Keep every entry with a non-unmodified axis. This deliberately
        // includes ignored-only entries (which
        // `FileStatusEntry::has_uncommitted_changes` reports as "not a
        // change"): they are the reason the caller asked for them.
        result.retain(|e| {
            !matches!(e.index_status, FileIndexStatus::Unmodified)
                || !matches!(e.worktree_status, FileWorktreeStatus::Unmodified)
        });
        // BTreeMap iteration is already path-sorted; retain preserves it.
        Ok(result)
    }

    /// Run [`Repository::status_with_options`] on a dedicated background
    /// thread and return a cancellable handle.
    ///
    /// This is the intended entry point from the UI thread: the heavy
    /// work (index scan, directory walk) never blocks the caller, and
    /// [`StatusTask::cancel`] stops it promptly. The repository is
    /// converted to its thread-safe form internally, so `self` does not
    /// need to be `Send`.
    pub fn spawn_status(&self, options: StatusOptions) -> std::io::Result<StatusTask> {
        let token = CancelToken::new();
        let worker_token = token.clone();
        let thread_safe = self.inner().clone().into_sync();
        let handle = std::thread::Builder::new()
            .name("kestrel-git-status".to_string())
            .spawn(move || {
                let repo = thread_safe.to_thread_local();
                let repo = Repository::from_gix(repo);
                repo.status_with_options(&options, &worker_token)
            })?;
        Ok(StatusTask {
            token,
            handle: Some(handle),
        })
    }

    /// Index ↔ worktree via the high-level `gix` status platform
    /// (born HEAD only; see `status_with_options`).
    fn apply_platform_worktree(
        &self,
        inner: &gix::Repository,
        options: &StatusOptions,
        cancel: &CancelToken,
        entries: &mut BTreeMap<PathBuf, FileStatusEntry>,
    ) -> Result<(), GitError> {
        let platform = inner.status(gix::progress::Discard)?;
        let platform = platform.should_interrupt_owned(cancel.arc());
        let platform = match options.untracked {
            UntrackedFiles::AsConfigured => platform,
            UntrackedFiles::None => platform.untracked_files(gix::status::UntrackedFiles::None),
            UntrackedFiles::Collapsed => {
                platform.untracked_files(gix::status::UntrackedFiles::Collapsed)
            }
            UntrackedFiles::Files => platform.untracked_files(gix::status::UntrackedFiles::Files),
        };
        let platform = if options.include_ignored {
            platform.dirwalk_options(|opts| {
                opts.emit_ignored(Some(gix_dir::walk::EmissionMode::Matching))
            })
        } else {
            platform
        };
        // The platform otherwise falls back to gix's shared index
        // snapshot, whose mtime-only staleness check can miss our
        // own same-tick index rewrites (see `staged_entries`).
        let platform = platform.index(self.fresh_index()?);
        let iter = platform.into_index_worktree_iter(Vec::<gix::bstr::BString>::new())?;

        for item in iter {
            cancel.check()?;
            let item = item?;
            apply_worktree_item(item, entries);
        }
        Ok(())
    }

    /// Index ↔ worktree via the low-level `gix` engine with a no-op
    /// submodule delegate (unborn HEAD only; see `status_with_options`).
    ///
    /// `AsConfigured` untracked reporting degrades to collapsed
    /// directories here: the configuration lookup the platform performs
    /// is not reachable through this API, and an unborn repository is by
    /// definition moments away from its first commit, after which the
    /// platform path takes over.
    fn apply_unborn_worktree(
        &self,
        inner: &gix::Repository,
        options: &StatusOptions,
        cancel: &CancelToken,
        entries: &mut BTreeMap<PathBuf, FileStatusEntry>,
    ) -> Result<(), GitError> {
        // Fresh read (see `staged_entries`): never gix's snapshot.
        let owned_state = self.load_index_state()?;
        let state: &gix::index::State = &owned_state;

        let dirwalk_options = match options.untracked {
            UntrackedFiles::None => None,
            UntrackedFiles::AsConfigured | UntrackedFiles::Collapsed => Some(
                inner
                    .dirwalk_options()
                    .map_err(|e| GitError::Object(format!("dirwalk options: {e}")))?
                    .emit_untracked(gix_dir::walk::EmissionMode::CollapseDirectory),
            ),
            UntrackedFiles::Files => Some(
                inner
                    .dirwalk_options()
                    .map_err(|e| GitError::Object(format!("dirwalk options: {e}")))?
                    .emit_untracked(gix_dir::walk::EmissionMode::Matching),
            ),
        };
        let dirwalk_options = dirwalk_options.map(|opts| {
            if options.include_ignored {
                opts.emit_ignored(Some(gix_dir::walk::EmissionMode::Matching))
            } else {
                opts
            }
        });

        let shared_entries = Arc::new(Mutex::new(std::mem::take(entries)));
        let mut collector = FallbackCollector {
            entries: Arc::clone(&shared_entries),
        };
        let flag = cancel.arc();
        let mut progress = gix::progress::Discard;
        let outcome = inner.index_worktree_status(
            state,
            Vec::<gix::bstr::BString>::new(),
            &mut collector,
            FastEq,
            NoSubmoduleStatus,
            &mut progress,
            &flag,
            gix::status::index_worktree::Options {
                sorting: None,
                dirwalk_options,
                rewrites: None,
                thread_limit: None,
            },
        );
        // Whatever the outcome, reclaim the entry map. On error the
        // caller aborts with the mapped error; on success the map holds
        // the merged worktree state.
        let mut guard = shared_entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *entries = std::mem::take(&mut *guard);
        outcome?;
        Ok(())
    }

    /// HEAD ↔ index (staged) entries as a path map, with
    /// [`FileWorktreeStatus::Unmodified`] placeholders the worktree pass
    /// then fills in. Fully-clean entries are filtered out by the caller.
    fn staged_entries(
        &self,
        cancel: &CancelToken,
    ) -> Result<(BTreeMap<PathBuf, FileStatusEntry>, bool), GitError> {
        let inner = self.inner();

        let mut head: BTreeMap<PathBuf, TreeEntryInfo> = BTreeMap::new();
        let head_born = match self.head_tree_id_if_born()? {
            Some(tree_id) => {
                collect_tree(inner, tree_id, Path::new(""), &mut head, cancel)?;
                true
            }
            None => false,
        };

        cancel.check()?;

        // Fresh read, not gix's mtime-validated snapshot: our own
        // index rewrites (stage/commit/checkout) can land in the
        // same mtime tick and would otherwise be invisible here.
        let index_state = self.load_index_state()?;
        let index = collect_index(&index_state, cancel)?;

        Ok((compute_staged(&head, &index), head_born))
    }

    /// Object id of the HEAD tree, or `None` when the branch is unborn
    /// (no commits yet — staged comparison is then against an empty tree).
    fn head_tree_id_if_born(&self) -> Result<Option<gix::hash::ObjectId>, GitError> {
        match self.inner().head_tree_id() {
            Ok(id) => Ok(Some(id.detach())),
            Err(err) => {
                // An unborn branch still has a symbolic HEAD name; a
                // detached HEAD without a tree is a genuine error.
                let unborn = self
                    .inner()
                    .head_name()
                    .map(|n| n.is_some())
                    .unwrap_or(false);
                if unborn {
                    Ok(None)
                } else {
                    Err(GitError::Object(format!("HEAD tree: {err}")))
                }
            }
        }
    }
}

/// Recursively collect every non-tree entry of the tree at `tree_id` into
/// `out`, keyed by repository-relative path.
fn collect_tree(
    repo: &gix::Repository,
    tree_id: gix::hash::ObjectId,
    prefix: &Path,
    out: &mut BTreeMap<PathBuf, TreeEntryInfo>,
    cancel: &CancelToken,
) -> Result<(), GitError> {
    let tree = repo
        .find_tree(tree_id)
        .map_err(|e| GitError::Object(format!("tree {tree_id}: {e}")))?;
    for entry in tree.iter() {
        cancel.check()?;
        let entry = entry.map_err(|e| GitError::Object(format!("tree entry: {e}")))?;
        let mut path = prefix.to_path_buf();
        path.push(bytes_to_path(entry.filename()));
        if entry.mode().is_tree() {
            collect_tree(repo, entry.oid().to_owned(), &path, out, cancel)?;
        } else {
            out.insert(
                path,
                TreeEntryInfo {
                    oid: entry.oid().to_owned(),
                    mode: entry.mode(),
                },
            );
        }
    }
    Ok(())
}

/// Index entry reduced to what staged comparison needs.
#[derive(Debug, Clone, Copy)]
struct IndexEntryInfo {
    oid: gix::hash::ObjectId,
    mode: EntryMode,
    conflicted: bool,
}

/// Collect the index as a path map, folding conflict stages (multiple
/// entries per path) into one `conflicted` entry. Sparse-checkout
/// directory entries (mode without a tree equivalent) are skipped: they
/// denote directory cones, not files.
fn collect_index(
    state: &gix::index::State,
    cancel: &CancelToken,
) -> Result<BTreeMap<PathBuf, IndexEntryInfo>, GitError> {
    let mut out: BTreeMap<PathBuf, IndexEntryInfo> = BTreeMap::new();
    for (path, (oid, mode, stage)) in state.entries_with_paths_by_filter_map(|_path, entry| {
        Some((
            entry.id,
            entry.mode.to_tree_entry_mode(),
            entry.flags.stage(),
        ))
    }) {
        cancel.check()?;
        let Some(mode) = mode else {
            continue;
        };
        let conflicted = stage != gix::index::entry::Stage::Unconflicted;
        let path = bytes_to_path(path);
        match out.entry(path) {
            std::collections::btree_map::Entry::Occupied(mut occupied) => {
                occupied.get_mut().conflicted = true;
            }
            std::collections::btree_map::Entry::Vacant(vacant) => {
                vacant.insert(IndexEntryInfo {
                    oid,
                    mode,
                    conflicted,
                });
            }
        }
    }
    Ok(out)
}

/// Classify one path's HEAD → index axis.
fn classify_staged(head: Option<&TreeEntryInfo>, index: &IndexEntryInfo) -> FileIndexStatus {
    if index.conflicted {
        return FileIndexStatus::Conflicted;
    }
    match head {
        None => FileIndexStatus::Added,
        Some(head) => {
            if head.oid == index.oid && head.mode == index.mode {
                FileIndexStatus::Unmodified
            } else if mode_kind(head.mode) != mode_kind(index.mode) {
                FileIndexStatus::TypeChanged
            } else {
                FileIndexStatus::Modified
            }
        }
    }
}

/// Build the staged (HEAD ↔ index) entry map, including exact renames.
fn compute_staged(
    head: &BTreeMap<PathBuf, TreeEntryInfo>,
    index: &BTreeMap<PathBuf, IndexEntryInfo>,
) -> BTreeMap<PathBuf, FileStatusEntry> {
    let mut out: BTreeMap<PathBuf, FileStatusEntry> = BTreeMap::new();
    // (oid, mode bits) -> source paths, for exact rename detection.
    let mut deleted: HashMap<(gix::hash::ObjectId, EntryMode), VecDeque<PathBuf>> = HashMap::new();
    let mut added: Vec<(PathBuf, gix::hash::ObjectId, EntryMode)> = Vec::new();

    for (path, idx) in index {
        let status = classify_staged(head.get(path), idx);
        match status {
            FileIndexStatus::Added => {
                added.push((path.clone(), idx.oid, idx.mode));
            }
            FileIndexStatus::Unmodified => continue,
            _ => {}
        }
        out.insert(
            path.clone(),
            FileStatusEntry {
                path: path.clone(),
                index_status: status,
                worktree_status: FileWorktreeStatus::Unmodified,
                rename_from: None,
            },
        );
    }

    for (path, head_entry) in head {
        if !index.contains_key(path) {
            deleted
                .entry((head_entry.oid, head_entry.mode))
                .or_default()
                .push_back(path.clone());
            out.insert(
                path.clone(),
                FileStatusEntry {
                    path: path.clone(),
                    index_status: FileIndexStatus::Deleted,
                    worktree_status: FileWorktreeStatus::Unmodified,
                    rename_from: None,
                },
            );
        }
    }

    // Exact renames: a staged deletion and addition with identical object
    // id and mode are almost certainly `git mv`. Similarity-based rename
    // detection (what `git status` does at 50% similarity) is deliberately
    // not attempted yet; a renamed-and-modified file therefore shows up
    // as Deleted + Added.
    for (path, oid, mode_bits) in added {
        if let Some(queue) = deleted.get_mut(&(oid, mode_bits)) {
            if let Some(source) = queue.pop_front() {
                out.remove(&source);
                if let Some(entry) = out.get_mut(&path) {
                    entry.index_status = FileIndexStatus::Renamed;
                    entry.rename_from = Some(source);
                }
            }
        }
    }

    out
}

/// Get or create the entry for `path` (staged axis defaulting to
/// unmodified), returning a mutable reference.
fn entry_for(map: &mut BTreeMap<PathBuf, FileStatusEntry>, path: PathBuf) -> &mut FileStatusEntry {
    map.entry(path.clone()).or_insert(FileStatusEntry {
        path,
        index_status: FileIndexStatus::Unmodified,
        worktree_status: FileWorktreeStatus::Unmodified,
        rename_from: None,
    })
}

/// Map a `gix` entry status to our worktree axis. `None` means "no
/// observable change" (stat refresh only).
fn classify_entry_status<S>(status: &EntryStatus<(), S>) -> Option<FileWorktreeStatus> {
    match status {
        EntryStatus::Conflict { .. } => Some(FileWorktreeStatus::Conflicted),
        EntryStatus::Change(change) => Some(match change {
            Change::Removed => FileWorktreeStatus::Deleted,
            Change::Type { .. } => FileWorktreeStatus::TypeChanged,
            Change::Modification { .. } | Change::SubmoduleModification(_) => {
                FileWorktreeStatus::Modified
            }
        }),
        EntryStatus::NeedsUpdate(_) => None,
        EntryStatus::IntentToAdd => Some(FileWorktreeStatus::IntentToAdd),
    }
}

/// Map a directory-walk entry status to our worktree axis.
fn classify_dirwalk_status(status: &gix_dir::entry::Status) -> Option<FileWorktreeStatus> {
    match status {
        gix_dir::entry::Status::Untracked => Some(FileWorktreeStatus::Untracked),
        gix_dir::entry::Status::Ignored(_) => Some(FileWorktreeStatus::Ignored),
        _ => None,
    }
}

/// Fold one index ↔ worktree item from `gix` into the entry map.
fn apply_worktree_item(item: StatusItem, entries: &mut BTreeMap<PathBuf, FileStatusEntry>) {
    match item {
        StatusItem::Modification {
            rela_path, status, ..
        } => {
            if let Some(worktree_status) = classify_entry_status(&status) {
                entry_for(entries, bytes_to_path(&rela_path)).worktree_status = worktree_status;
            }
        }
        StatusItem::DirectoryContents { entry, .. } => {
            if let Some(worktree_status) = classify_dirwalk_status(&entry.status) {
                entry_for(entries, bytes_to_path(&entry.rela_path)).worktree_status =
                    worktree_status;
            }
        }
        StatusItem::Rewrite { dirwalk_entry, .. } => {
            // Rewrite tracking is never enabled by this crate (matching
            // `git status`, which only detects staged renames). If gix
            // ever emits one anyway, the destination is untracked from
            // the user's point of view.
            entry_for(entries, bytes_to_path(&dirwalk_entry.rela_path)).worktree_status =
                FileWorktreeStatus::Untracked;
        }
    }
}

/// Submodule status delegate that never reports a submodule change.
/// Only used on the unborn-HEAD fallback path (see
/// `Repository::apply_unborn_worktree`).
#[derive(Clone)]
struct NoSubmoduleStatus;

impl SubmoduleStatus for NoSubmoduleStatus {
    type Output = ();
    type Error = std::convert::Infallible;

    fn status(
        &mut self,
        _entry: &gix::index::Entry,
        _rela_path: &BStr,
    ) -> Result<Option<()>, std::convert::Infallible> {
        Ok(None)
    }
}

/// Delegate collecting low-level `index_worktree_status` visits into the
/// shared entry map (the engine may visit from multiple threads, hence
/// the lock).
struct FallbackCollector {
    entries: Arc<Mutex<BTreeMap<PathBuf, FileStatusEntry>>>,
}

impl<'index> DelegateVisit<'index> for FallbackCollector {
    type ContentChange = ();
    type SubmoduleStatus = ();

    fn visit_entry(&mut self, entry: DelegateEntry<'index, (), ()>) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match entry {
            DelegateEntry::Modification {
                rela_path, status, ..
            } => {
                if let Some(worktree_status) = classify_entry_status(&status) {
                    entry_for(&mut entries, bytes_to_path(rela_path)).worktree_status =
                        worktree_status;
                }
            }
            DelegateEntry::DirectoryContents { entry, .. } => {
                if let Some(worktree_status) = classify_dirwalk_status(&entry.status) {
                    entry_for(&mut entries, bytes_to_path(&entry.rela_path)).worktree_status =
                        worktree_status;
                }
            }
            DelegateEntry::Rewrite { dirwalk_entry, .. } => {
                entry_for(&mut entries, bytes_to_path(&dirwalk_entry.rela_path)).worktree_status =
                    FileWorktreeStatus::Untracked;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree_info(oid_byte: u8, mode_bits: u32) -> TreeEntryInfo {
        TreeEntryInfo {
            oid: gix::hash::ObjectId::from_hex(&[oid_byte; 40]).unwrap(),
            mode: EntryMode::try_from(mode_bits).unwrap(),
        }
    }

    fn index_info(oid_byte: u8, mode_bits: u32, conflicted: bool) -> IndexEntryInfo {
        IndexEntryInfo {
            oid: gix::hash::ObjectId::from_hex(&[oid_byte; 40]).unwrap(),
            mode: EntryMode::try_from(mode_bits).unwrap(),
            conflicted,
        }
    }

    // git mode bits: 100644 regular, 100755 exec, 120000 symlink, 160000 gitlink.
    const REGULAR: u32 = 0o100644;
    const EXECUTABLE: u32 = 0o100755;
    const SYMLINK: u32 = 0o120000;
    const GITLINK: u32 = 0o160000;

    #[test]
    fn classify_staged_axes() {
        let head = tree_info(0x61, REGULAR);
        assert_eq!(
            classify_staged(Some(&head), &index_info(0x61, REGULAR, false)),
            FileIndexStatus::Unmodified
        );
        assert_eq!(
            classify_staged(Some(&head), &index_info(0x62, REGULAR, false)),
            FileIndexStatus::Modified
        );
        assert_eq!(
            classify_staged(Some(&head), &index_info(0x61, EXECUTABLE, false)),
            FileIndexStatus::Modified,
            "exec-bit-only change is a modification, not a type change"
        );
        assert_eq!(
            classify_staged(Some(&head), &index_info(0x61, SYMLINK, false)),
            FileIndexStatus::TypeChanged
        );
        assert_eq!(
            classify_staged(Some(&head), &index_info(0x61, GITLINK, false)),
            FileIndexStatus::TypeChanged
        );
        assert_eq!(
            classify_staged(None, &index_info(0x61, REGULAR, false)),
            FileIndexStatus::Added
        );
        assert_eq!(
            classify_staged(Some(&head), &index_info(0x61, REGULAR, true)),
            FileIndexStatus::Conflicted
        );
    }

    #[test]
    fn exact_renames_pair_deleted_and_added() {
        let mut head = BTreeMap::new();
        head.insert(PathBuf::from("old.txt"), tree_info(0x61, REGULAR));
        head.insert(PathBuf::from("kept.txt"), tree_info(0x62, REGULAR));
        let mut index = BTreeMap::new();
        index.insert(PathBuf::from("new.txt"), index_info(0x61, REGULAR, false));
        index.insert(PathBuf::from("kept.txt"), index_info(0x62, REGULAR, false));

        let staged = compute_staged(&head, &index);
        assert_eq!(staged.len(), 1, "only the rename remains: {staged:?}");
        let entry = staged.get(&PathBuf::from("new.txt")).unwrap();
        assert_eq!(entry.index_status, FileIndexStatus::Renamed);
        assert_eq!(entry.rename_from, Some(PathBuf::from("old.txt")));
    }

    #[test]
    fn modified_rename_is_add_plus_delete() {
        // Documented limitation: exact-match rename detection only.
        let mut head = BTreeMap::new();
        head.insert(PathBuf::from("old.txt"), tree_info(0x61, REGULAR));
        let mut index = BTreeMap::new();
        index.insert(PathBuf::from("new.txt"), index_info(0x63, REGULAR, false));

        let staged = compute_staged(&head, &index);
        assert_eq!(staged.len(), 2);
        assert_eq!(
            staged.get(&PathBuf::from("old.txt")).unwrap().index_status,
            FileIndexStatus::Deleted
        );
        assert_eq!(
            staged.get(&PathBuf::from("new.txt")).unwrap().index_status,
            FileIndexStatus::Added
        );
        assert!(staged.values().all(|e| e.rename_from.is_none()));
    }

    #[test]
    fn cancel_token_lifecycle() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());
        assert!(token.check().is_ok());

        let clone = token.clone();
        token.cancel();
        assert!(clone.is_cancelled());
        assert!(matches!(clone.check(), Err(GitError::Cancelled)));
    }

    #[test]
    fn default_token_is_not_cancelled() {
        let token = CancelToken::default();
        assert!(!token.is_cancelled());
        assert!(token.check().is_ok());
    }

    #[test]
    fn entry_helpers() {
        let clean = FileStatusEntry {
            path: PathBuf::from("a.rs"),
            index_status: FileIndexStatus::Unmodified,
            worktree_status: FileWorktreeStatus::Unmodified,
            rename_from: None,
        };
        assert!(!clean.is_conflicted());
        assert!(!clean.has_uncommitted_changes());

        let ignored = FileStatusEntry {
            worktree_status: FileWorktreeStatus::Ignored,
            ..clean.clone()
        };
        assert!(
            !ignored.has_uncommitted_changes(),
            "ignored files are informational, not changes"
        );

        let conflicted = FileStatusEntry {
            index_status: FileIndexStatus::Conflicted,
            ..clean.clone()
        };
        assert!(conflicted.is_conflicted());
        assert!(conflicted.has_uncommitted_changes());

        let untracked = FileStatusEntry {
            worktree_status: FileWorktreeStatus::Untracked,
            ..clean
        };
        assert!(untracked.has_uncommitted_changes());
    }

    #[test]
    fn status_options_default() {
        let options = StatusOptions::default();
        assert_eq!(options.untracked, UntrackedFiles::AsConfigured);
        assert!(!options.include_ignored);
    }
}
