//! Branch listing, creation, checkout and deletion.
//!
//! Branch operations are built on `gix` only (no `git` binary: iPadOS
//! cannot spawn processes). Listing follows `git branch -a` ordering:
//! local branches first (alphabetical), then remote-tracking branches
//! (alphabetical). Each local branch carries its configured upstream
//! tracking ref and, when that ref has been fetched, ahead/behind
//! counts relative to it (merge-base semantics, shared with
//! [`Repository::ahead_behind`]).
//!
//! Checkout is conflict-aware: files whose content differs between the
//! current HEAD tree and the target tree must be clean in both the
//! index and the worktree, or the operation refuses with
//! [`GitError::CheckoutConflict`] listing the offending paths — the
//! same guarantee `git checkout` gives. Clean files that are identical
//! in both trees keep local modifications (they "carry over"), and
//! untracked files are kept unless the target tree contains the same
//! path with different content. The worktree and index are updated
//! before `HEAD` moves, so a failed checkout leaves `HEAD` untouched.
//! Intentional limitations: submodules (gitlink entries) are never
//! removed or descended into, and a file replaced by a directory (or
//! vice versa) at the same path across branches is not specially
//! handled beyond removing the old file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit};
use gix::refs::{FullName, Target};

use crate::repo::{bytes_to_path, write_atomic, AheadBehind, GitError, Repository};
use crate::status::{CancelToken, FileWorktreeStatus, StatusOptions, UntrackedFiles};

/// Upstream tracking details for a local branch (internal helper).
struct UpstreamInfo {
    name: Option<String>,
    remote: Option<String>,
    ahead_behind: Option<AheadBehind>,
}

/// One local or remote-tracking branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchInfo {
    /// Short name: `"main"` for a local branch, `"origin/main"` for a
    /// remote-tracking branch.
    pub name: String,
    /// Full ref name, e.g. `"refs/heads/main"` or
    /// `"refs/remotes/origin/main"`.
    pub full_name: String,
    /// Whether this is a remote-tracking branch (`refs/remotes/...`).
    pub is_remote: bool,
    /// Hex object id of the branch tip, or `None` if the ref does not
    /// resolve to an object (a symbolic ref).
    pub tip_oid: Option<String>,
    /// Whether `HEAD` currently points at this branch (local only).
    pub is_current: bool,
    /// Short name of the configured upstream tracking branch
    /// (e.g. `"origin/main"`), for local branches with one configured.
    pub upstream: Option<String>,
    /// Name of the upstream remote (e.g. `"origin"`), when known.
    pub upstream_remote: Option<String>,
    /// Ahead/behind counts against the upstream tip as last fetched;
    /// `None` when there is no upstream, it has not been fetched yet,
    /// or either side is unborn.
    pub ahead_behind: Option<AheadBehind>,
}

/// Where `HEAD` should point after a checkout.
enum HeadTarget {
    Symbolic(FullName),
    Direct(gix::hash::ObjectId),
}

impl Repository {
    /// List local and remote-tracking branches with upstream info.
    ///
    /// Local branches come first, then remote-tracking branches, each
    /// group sorted by name (like `git branch -a`).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> Result<(), kestrel_git::GitError> {
    /// use kestrel_git::Repository;
    ///
    /// let repo = Repository::open("/path/to/repo")?;
    /// for branch in repo.branches()? {
    ///     let mark = if branch.is_current { "*" } else { " " };
    ///     println!("{mark} {}", branch.name);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn branches(&self) -> Result<Vec<BranchInfo>, GitError> {
        let inner = self.inner();
        let current = inner
            .head_name()
            .ok()
            .flatten()
            .map(|name| name.to_string());
        let cancel = CancelToken::default();
        let mut out = Vec::new();

        let references = inner
            .references()
            .map_err(|e| GitError::Walk(format!("{e}")))?;
        let locals = references
            .local_branches()
            .map_err(|e| GitError::Walk(format!("{e}")))?;
        for reference in locals {
            let reference = reference.map_err(|e| GitError::Walk(format!("{e}")))?;
            let full_name: FullName = reference.name().to_owned();
            let short = reference.name().shorten().to_string();
            let tip = reference.target().try_id().map(|id| id.to_string());
            let upstream_info = self.upstream_info(reference.name(), tip.as_deref(), &cancel)?;
            let (upstream, upstream_remote, ahead_behind) = (
                upstream_info.name,
                upstream_info.remote,
                upstream_info.ahead_behind,
            );
            out.push(BranchInfo {
                is_current: current.as_deref() == Some(full_name.to_string().as_str()),
                name: short,
                full_name: full_name.to_string(),
                is_remote: false,
                tip_oid: tip,
                upstream,
                upstream_remote,
                ahead_behind,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));

        let remotes = references
            .remote_branches()
            .map_err(|e| GitError::Walk(format!("{e}")))?;
        let mut remote_infos = Vec::new();
        for reference in remotes {
            let reference = reference.map_err(|e| GitError::Walk(format!("{e}")))?;
            remote_infos.push(BranchInfo {
                name: reference.name().shorten().to_string(),
                full_name: reference.name().to_string(),
                is_remote: true,
                tip_oid: reference.target().try_id().map(|id| id.to_string()),
                is_current: false,
                upstream: None,
                upstream_remote: None,
                ahead_behind: None,
            });
        }
        remote_infos.sort_by(|a, b| a.name.cmp(&b.name));
        out.extend(remote_infos);
        Ok(out)
    }

    /// Upstream info for a local branch ref.
    fn upstream_info(
        &self,
        branch_full_name: &gix::refs::FullNameRef,
        tip_oid: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<UpstreamInfo, GitError> {
        let inner = self.inner();
        let Some(tracking) =
            inner.branch_remote_tracking_ref_name(branch_full_name, gix::remote::Direction::Fetch)
        else {
            return Ok(UpstreamInfo {
                name: None,
                remote: None,
                ahead_behind: None,
            });
        };
        let tracking = tracking?;
        let tracking_str = tracking.to_string();
        let upstream = tracking_str
            .strip_prefix("refs/remotes/")
            .map(str::to_owned)
            .or_else(|| Some(tracking_str.clone()));
        let short = branch_full_name.shorten();
        let upstream_remote = inner
            .branch_remote_name(short, gix::remote::Direction::Fetch)
            .map(|name| match name {
                gix::remote::Name::Symbol(name) => name.into_owned(),
                gix::remote::Name::Url(url) => url.to_string(),
            });

        let ahead_behind = (|| {
            let tip_hex = tip_oid?;
            let tip = gix::hash::ObjectId::from_hex(tip_hex.as_bytes()).ok()?;
            let upstream_ref = inner.find_reference(tracking_str.as_str()).ok()?;
            let upstream_tip = upstream_ref.target().try_id()?.to_owned();
            if tip == upstream_tip {
                return Some(AheadBehind {
                    ahead: 0,
                    behind: 0,
                });
            }
            let merge_base = inner
                .merge_base_octopus([tip, upstream_tip])
                .ok()
                .map(|id| id.detach());
            let ahead = self.count_commits(tip, merge_base, cancel).ok()?;
            let behind = self.count_commits(upstream_tip, merge_base, cancel).ok()?;
            Some(AheadBehind { ahead, behind })
        })();
        Ok(UpstreamInfo {
            name: upstream,
            remote: upstream_remote,
            ahead_behind,
        })
    }

    /// Create a new local branch pointing at `at`.
    ///
    /// `at` may be `None` (the current `HEAD` commit), a commit hex id,
    /// or a ref name resolvable by [`Repository::resolve_commit`]
    /// (branch, tag, remote-tracking branch, or `HEAD`). The branch
    /// name is validated and must not already exist.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> Result<(), kestrel_git::GitError> {
    /// use kestrel_git::Repository;
    ///
    /// let repo = Repository::open("/path/to/repo")?;
    /// repo.create_branch("feature/editor", None)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn create_branch(&self, name: &str, at: Option<&str>) -> Result<BranchInfo, GitError> {
        let full_name: FullName = match format!("refs/heads/{name}").try_into() {
            Ok(full) => full,
            Err(e) => {
                return Err(GitError::InvalidRefName(format!(
                    "{name:?} is not a valid branch name: {e}"
                )))
            }
        };
        if self.inner().find_reference(full_name.as_ref()).is_ok() {
            return Err(GitError::RefEdit(format!("branch '{name}' already exists")));
        }
        let tip = match at {
            Some(rev) => self.resolve_commit(rev)?,
            None => self.inner().head_id().map(|id| id.detach()).map_err(|_| {
                GitError::BranchNotFound(
                    "HEAD does not point at a commit yet (unborn branch)".to_string(),
                )
            })?,
        };
        let message = match at {
            Some(rev) => format!("branch: Created from {rev}"),
            None => "branch: Created from HEAD".to_string(),
        };
        self.inner()
            .edit_reference(RefEdit {
                name: full_name.clone(),
                deref: false,
                change: Change::Update {
                    log: LogChange {
                        mode: gix::refs::transaction::RefLog::AndReference,
                        force_create_reflog: false,
                        message: message.into(),
                    },
                    expected: PreviousValue::MustNotExist,
                    new: Target::Object(tip),
                },
            })
            .map_err(|e| GitError::RefEdit(format!("{e}")))?;
        Ok(BranchInfo {
            name: name.to_string(),
            full_name: full_name.to_string(),
            is_remote: false,
            tip_oid: Some(tip.to_string()),
            is_current: false,
            upstream: None,
            upstream_remote: None,
            ahead_behind: None,
        })
    }

    /// Check out a local branch by short name (e.g. `"feature/editor"`).
    ///
    /// Refuses with [`GitError::CheckoutConflict`] when uncommitted
    /// changes exist at paths that differ between HEAD and the target
    /// branch. See the module docs for the exact rules. Checking out
    /// the already-current branch is a no-op success.
    pub fn checkout_branch(&self, name: &str) -> Result<(), GitError> {
        let full_name: FullName = match format!("refs/heads/{name}").try_into() {
            Ok(full) => full,
            Err(e) => {
                return Err(GitError::InvalidRefName(format!(
                    "{name:?} is not a valid branch name: {e}"
                )))
            }
        };
        let reference = self
            .inner()
            .find_reference(full_name.as_ref())
            .map_err(|_| GitError::BranchNotFound(format!("branch '{name}'")))?;
        let tip = reference
            .target()
            .try_id()
            .map(|id| id.to_owned())
            .ok_or_else(|| GitError::BranchNotFound(format!("branch '{name}' has no commit")))?;
        self.checkout_tree(tip, HeadTarget::Symbolic(full_name))
    }

    /// Check out a commit by hex id or any revision resolvable by
    /// [`Repository::resolve_commit`], detaching `HEAD`.
    pub fn checkout_commit(&self, rev: &str) -> Result<(), GitError> {
        let tip = self.resolve_commit(rev)?;
        self.checkout_tree(tip, HeadTarget::Direct(tip))
    }

    /// Delete a local branch.
    ///
    /// Refuses to delete the currently checked-out branch. Unless
    /// `force` is set, the branch tip must be fully merged into `HEAD`
    /// (reachable from it), mirroring `git branch -d`.
    pub fn delete_branch(&self, name: &str, force: bool) -> Result<(), GitError> {
        let full_name: FullName = match format!("refs/heads/{name}").try_into() {
            Ok(full) => full,
            Err(e) => {
                return Err(GitError::InvalidRefName(format!(
                    "{name:?} is not a valid branch name: {e}"
                )))
            }
        };
        let reference = self
            .inner()
            .find_reference(full_name.as_ref())
            .map_err(|_| GitError::BranchNotFound(format!("branch '{name}'")))?;
        let current = self.inner().head_name().ok().flatten();
        if current.as_ref() == Some(&full_name) {
            return Err(GitError::RefEdit(format!(
                "cannot delete branch '{name}' because it is checked out"
            )));
        }
        if !force {
            let tip = reference.target().try_id().map(|id| id.to_owned());
            let merged = match (tip, self.inner().head_id()) {
                (Some(tip), Ok(head)) => self
                    .inner()
                    .merge_base_octopus([tip, head.detach()])
                    .map(|base| base.detach() == tip)
                    .unwrap_or(false),
                _ => false,
            };
            if !merged {
                return Err(GitError::RefEdit(format!(
                    "branch '{name}' is not fully merged into HEAD (use force to delete)"
                )));
            }
        }
        reference
            .delete()
            .map_err(|e| GitError::RefEdit(format!("{e}")))
    }

    /// Resolve `rev` to a commit object id.
    ///
    /// Accepts a full hex object id, `HEAD`, a short branch name, a
    /// remote-tracking name (`"origin/main"`), a tag name, or a full
    /// ref name. Annotated tags peel to their commit.
    pub fn resolve_commit(&self, rev: &str) -> Result<gix::hash::ObjectId, GitError> {
        let inner = self.inner();
        let peel = |id: gix::hash::ObjectId| -> Result<gix::hash::ObjectId, GitError> {
            let object = inner
                .find_object(id)
                .map_err(|e| GitError::Object(format!("{e}")))?;
            let commit = object
                .peel_to_commit()
                .map_err(|e| GitError::Object(format!("{e}")))?;
            Ok(commit.id)
        };
        if let Ok(id) = gix::hash::ObjectId::from_hex(rev.as_bytes()) {
            return peel(id);
        }
        let candidates: Vec<String> = if let Some(rest) = rev.strip_prefix("refs/") {
            let _ = rest;
            vec![rev.to_string()]
        } else {
            vec![
                format!("refs/heads/{rev}"),
                format!("refs/remotes/{rev}"),
                format!("refs/tags/{rev}"),
                rev.to_string(),
            ]
        };
        for candidate in candidates {
            let mut current = candidate;
            // Follow symbolic refs (notably `HEAD` -> `refs/heads/main`).
            for _ in 0..8 {
                let Ok(reference) = inner.find_reference(current.as_str()) else {
                    break;
                };
                match reference.target() {
                    gix::refs::TargetRef::Object(id) => return peel(id.to_owned()),
                    gix::refs::TargetRef::Symbolic(name) => current = name.to_string(),
                }
            }
        }
        Err(GitError::BranchNotFound(format!("revision '{rev}'")))
    }

    /// Switch the worktree, index and `HEAD` to the tree of commit
    /// `tip`, refusing when uncommitted changes overlap the difference
    /// between the current HEAD tree and the target tree.
    fn checkout_tree(&self, tip: gix::hash::ObjectId, head: HeadTarget) -> Result<(), GitError> {
        let inner = self.inner();
        let work_dir = inner
            .workdir()
            .map(|p| p.to_owned())
            .ok_or_else(|| GitError::Object("bare repository has no worktree".into()))?;

        let target_tree = inner
            .find_object(tip)
            .map_err(|e| GitError::Object(format!("{e}")))?
            .peel_to_tree()
            .map_err(|e| GitError::Object(format!("{e}")))?
            .id;
        let new_entries = tree_entries(self, target_tree)?;
        let old_entries = match inner.head_id() {
            Ok(head_id) => {
                let old_tree = inner
                    .find_object(head_id.detach())
                    .map_err(|e| GitError::Object(format!("{e}")))?
                    .peel_to_tree()
                    .map_err(|e| GitError::Object(format!("{e}")))?
                    .id;
                tree_entries(self, old_tree)?
            }
            Err(_) => BTreeMap::new(),
        };

        // Paths whose tracked content differs between the trees.
        let mut affected: Vec<PathBuf> = Vec::new();
        for (path, new) in &new_entries {
            if old_entries.get(path) != Some(new) {
                affected.push(path.clone());
            }
        }
        for path in old_entries.keys() {
            if !new_entries.contains_key(path) {
                affected.push(path.clone());
            }
        }

        // Refuse when any affected path carries uncommitted changes.
        let status = self.status_with_options(
            &StatusOptions {
                untracked: UntrackedFiles::Files,
                include_ignored: false,
            },
            &CancelToken::default(),
        )?;
        let mut conflicts: Vec<PathBuf> = Vec::new();
        for entry in &status {
            if !entry.has_uncommitted_changes() {
                continue;
            }
            let touched = affected.contains(&entry.path)
                || entry
                    .rename_from
                    .as_ref()
                    .is_some_and(|from| affected.contains(from));
            if touched {
                conflicts.push(entry.path.clone());
            }
        }
        if !conflicts.is_empty() {
            conflicts.sort();
            conflicts.dedup();
            return Err(GitError::CheckoutConflict(conflicts));
        }

        // Snapshot worktree-dirty files on unaffected paths: the
        // checkout below rewrites index-listed files whose stat does
        // not match, so dirty contents (and worktree deletions) on
        // carried-over paths are restored afterwards, like git does.
        let mut snapshots: Vec<(PathBuf, WorktreeSnapshot)> = Vec::new();
        for entry in &status {
            if affected.contains(&entry.path) {
                continue;
            }
            match entry.worktree_status {
                FileWorktreeStatus::Modified
                | FileWorktreeStatus::TypeChanged
                | FileWorktreeStatus::Deleted => {
                    // Fallible capture (issue #589): a dirty path
                    // that cannot be snapshotted exactly aborts the
                    // checkout here, before anything is mutated.
                    snapshots.push((
                        entry.path.clone(),
                        WorktreeSnapshot::of(&work_dir.join(&entry.path))?,
                    ));
                }
                _ => {}
            }
        }

        // Remove files that exist in the old tree but not the new one.
        for path in old_entries.keys() {
            if new_entries.contains_key(path) {
                continue;
            }
            let abs = work_dir.join(path);
            if abs.is_file() || abs.is_symlink() {
                let _ = std::fs::remove_file(&abs);
            }
            prune_empty_parents(&work_dir, abs.parent());
        }

        // Start from the actual index (preserving staged entries and
        // stat data on unaffected paths), drop every affected entry,
        // then push the target entries for affected paths.
        let mut index = match inner.open_index() {
            Ok(index) => index,
            Err(_) => inner
                .index_from_tree(&target_tree)
                .map_err(|e| GitError::Object(format!("{e}")))?,
        };
        index.remove_entries(|_, path, _| {
            affected.iter().any(|p| bytes_to_path(path.as_ref()) == *p)
        });
        for (path, (id, mode_bits)) in &new_entries {
            if !affected.contains(path) {
                continue;
            }
            let path_bytes = path_to_bytes(path);
            index.dangerously_push_entry(
                gix::index::entry::Stat::default(),
                *id,
                gix::index::entry::Flags::empty(),
                gix::index::entry::Mode::from_bits_truncate(*mode_bits),
                gix::bstr::BStr::new(&path_bytes),
            );
        }
        index.sort_entries();
        index.remove_tree();
        let mut opts = inner
            .checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)
            .map_err(|e| GitError::Object(format!("{e}")))?;
        opts.destination_is_initially_empty = false;
        let odb = inner
            .objects
            .clone()
            .into_arc()
            .map_err(|e| GitError::Object(format!("{e}")))?;
        let interrupt = AtomicBool::new(false);
        let files_progress = gix::progress::Discard;
        let bytes_progress = gix::progress::Discard;
        gix::worktree::state::checkout(
            &mut index,
            &work_dir,
            odb,
            &files_progress,
            &bytes_progress,
            &interrupt,
            opts,
        )
        .map_err(|e| GitError::Object(format!("{e}")))?;
        for (path, snapshot) in &snapshots {
            // Propagate (issue #589): HEAD/index move only after
            // every snapshot is back, so a failed restore cannot
            // leave a silently-truncated worktree credited as a
            // successful checkout.
            snapshot.restore(&work_dir.join(path))?;
        }
        index
            .write(Default::default())
            .map_err(|e| GitError::Object(format!("{e}")))?;

        let head_name: FullName = "HEAD"
            .try_into()
            .map_err(|e| GitError::RefEdit(format!("{e}")))?;
        let new_head = match head {
            HeadTarget::Symbolic(full) => Target::Symbolic(full),
            HeadTarget::Direct(id) => Target::Object(id),
        };
        inner
            .edit_reference(RefEdit {
                name: head_name,
                deref: false,
                change: Change::Update {
                    log: LogChange::default(),
                    expected: PreviousValue::Any,
                    new: new_head,
                },
            })
            .map_err(|e| GitError::RefEdit(format!("{e}")))?;
        Ok(())
    }
}

/// Flattened tree entry: `(object id, mode bits)` keyed by path. Modes
/// come from the index built from the tree, so they are the git mode
/// values (`0o100644`, `0o100755`, `0o120000`, `0o160000`).
type TreeEntryMap = BTreeMap<PathBuf, (gix::hash::ObjectId, u32)>;

fn tree_entries(repo: &Repository, tree: gix::hash::ObjectId) -> Result<TreeEntryMap, GitError> {
    let index = repo
        .inner()
        .index_from_tree(&tree)
        .map_err(|e| GitError::Object(format!("{e}")))?;
    let mut out = TreeEntryMap::new();
    for entry in index.entries() {
        let mode = entry.mode.bits();
        if entry.mode == gix::index::entry::Mode::COMMIT {
            // Gitlink (submodule): never treat as a plain file.
            continue;
        }
        let path = bytes_to_path(entry.path(&index).as_ref());
        out.insert(path, (entry.id, mode));
    }
    Ok(out)
}

/// On-disk state of one carried-over dirty path, restored after the
/// checkout rewrites the worktree.
#[derive(Debug)]
enum WorktreeSnapshot {
    Missing,
    File { bytes: Vec<u8>, mode: u32 },
    Symlink(PathBuf),
}

impl WorktreeSnapshot {
    /// Captures the worktree state at `abs` for later restore.
    ///
    /// Fallible by design (issue #589): callers snapshot *before*
    /// checkout mutates anything, so a dirty file that cannot be
    /// captured exactly — unreadable, a symlink whose target cannot
    /// be read, or a non-regular file — aborts the checkout with
    /// the worktree untouched, rather than snapshotting as empty /
    /// missing and truncating or deleting the user's bytes during
    /// restore.
    fn of(abs: &Path) -> Result<Self, GitError> {
        match std::fs::symlink_metadata(abs) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(WorktreeSnapshot::Missing),
            Err(e) => Err(snapshot_io_err("stat worktree file", abs, &e)),
            Ok(meta) if meta.file_type().is_symlink() => match std::fs::read_link(abs) {
                Ok(target) => Ok(WorktreeSnapshot::Symlink(target)),
                Err(e) => Err(snapshot_io_err("read symlink target", abs, &e)),
            },
            Ok(meta) if meta.is_file() => match std::fs::read(abs) {
                Ok(bytes) => Ok(WorktreeSnapshot::File {
                    bytes,
                    mode: file_mode(&meta),
                }),
                Err(e) => Err(snapshot_io_err("read worktree file", abs, &e)),
            },
            Ok(_) => Err(GitError::InvalidPath(format!(
                "{} is not a regular file or symlink; refusing to snapshot it across checkout",
                abs.display()
            ))),
        }
    }

    /// Restores the captured state at `abs`, recreating parent
    /// directories checkout may have pruned. Errors propagate
    /// (issue #589): `checkout_tree` updates HEAD/index only after
    /// every restore, so a failed restore leaves HEAD unmoved
    /// instead of silently losing the carried-over dirty content.
    fn restore(&self, abs: &Path) -> Result<(), GitError> {
        match self {
            WorktreeSnapshot::Missing => match std::fs::remove_file(abs) {
                Ok(()) => Ok(()),
                // Already gone (checkout never recreated it): fine.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(snapshot_io_err("remove worktree file", abs, &e)),
            },
            WorktreeSnapshot::Symlink(target) => {
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| snapshot_io_err("create parent directories", abs, &e))?;
                }
                match std::fs::remove_file(abs) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(snapshot_io_err("remove worktree file", abs, &e)),
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(target, abs)
                    .map_err(|e| snapshot_io_err("recreate symlink", abs, &e))?;
                #[cfg(not(unix))]
                write_atomic(abs, &path_to_bytes(target))
                    .map_err(|e| snapshot_io_err("recreate symlink", abs, &e))?;
                Ok(())
            }
            WorktreeSnapshot::File { bytes, mode } => {
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| snapshot_io_err("create parent directories", abs, &e))?;
                }
                write_atomic(abs, bytes)
                    .map_err(|e| snapshot_io_err("restore worktree file", abs, &e))?;
                set_file_mode(abs, *mode);
                Ok(())
            }
        }
    }
}

fn snapshot_io_err(what: &str, path: &Path, error: &std::io::Error) -> GitError {
    GitError::Io(format!("{what} {}: {error}", path.display()))
}

#[cfg(unix)]
fn file_mode(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode()
}

#[cfg(not(unix))]
fn file_mode(_meta: &std::fs::Metadata) -> u32 {
    0o100644
}

#[cfg(unix)]
fn set_file_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path, _mode: u32) {}

/// Raw path bytes for index entry insertion.
fn path_to_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

/// Remove now-empty parent directories up to (not including) `root`.
fn prune_empty_parents(root: &Path, mut dir: Option<&Path>) {
    while let Some(path) = dir {
        if path == root || !path.starts_with(root) {
            break;
        }
        match std::fs::remove_dir(path) {
            Ok(()) => dir = path.parent(),
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_tempdir(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        use std::sync::atomic::Ordering as AtomicOrdering;
        let dir = std::env::temp_dir().join(format!(
            "kestrel-git-snapshot-test-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_of_unreadable_file_errors_instead_of_truncating() {
        // Regression (issue #589): the old capture used
        // unwrap_or_default(), snapshotting an unreadable dirty
        // file as empty so restore truncated it to zero bytes.
        use std::os::unix::fs::PermissionsExt;
        let dir = snapshot_tempdir("unreadable");
        let file = dir.join("dirty.txt");
        std::fs::write(&file, b"precious").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&file).is_ok() {
            // Root reads regardless of mode bits; nothing to prove.
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let err = WorktreeSnapshot::of(&file).unwrap_err();
        assert!(
            matches!(err, GitError::Io(_)),
            "capture must fail typed: {err:?}"
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"precious");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_of_fifo_errors_instead_of_missing() {
        // Regression (issue #589): a dirty FIFO at a tracked path
        // used to snapshot as Missing, and Missing-restore then
        // deleted the FIFO after checkout.
        let dir = snapshot_tempdir("fifo");
        let fifo = dir.join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let err = WorktreeSnapshot::of(&fifo).unwrap_err();
        assert!(
            matches!(err, GitError::InvalidPath(_)),
            "fifo capture must refuse: {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_snapshot_restore_recreates_pruned_parents() {
        // Regression (issue #589): symlink restore did not recreate
        // parent directories (the File variant did) and swallowed
        // the failure, losing the dirty symlink when checkout had
        // pruned its parent.
        let dir = snapshot_tempdir("symlink-parents");
        let link = dir.join("a/b/link");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("target.txt", &link).unwrap();
        let snap = WorktreeSnapshot::of(&link).unwrap();
        std::fs::remove_dir_all(dir.join("a")).unwrap();
        snap.restore(&link).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("target.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_stops_at_root() {
        let base =
            std::env::temp_dir().join(format!("kestrel-git-prune-test-{}", std::process::id()));
        let nested = base.join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();
        prune_empty_parents(&base, Some(&nested));
        assert!(!nested.exists());
        assert!(base.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
