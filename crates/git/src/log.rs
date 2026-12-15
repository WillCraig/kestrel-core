//! Paged commit log and per-file history.
//!
//! History is walked newest-first (by commit time) with `gix` revwalk
//! and consumed incrementally: `skip` commits are dropped and at most
//! `limit` are materialised, so paging through a long history never
//! allocates the whole walk. All operations are cancellable through
//! [`CancelToken`] and are meant to run off the main thread (see the
//! threading model in `ARCHITECTURE.md`).
//!
//! Per-file history emits a commit when the blob (or tree, for a
//! directory path) at that path differs from the first parent's —
//! including the commit that creates the path and the commit that
//! deletes it. Merge commits whose tree is identical to their first
//! parent at that path are skipped, like `git log -- <path>` without
//! `-m`.

use std::path::Path;

use gix::revision::walk::Sorting;

use crate::repo::{GitError, Repository};
use crate::status::CancelToken;

/// One commit in a log page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    /// Full hex object id.
    pub id: String,
    /// Shortened id as configured by `core.abbrev` (7 chars default).
    pub short_id: String,
    /// First line of the commit message.
    pub summary: String,
    /// Remainder of the commit message (empty for one-line messages).
    pub body: String,
    /// Author display name.
    pub author_name: String,
    /// Author email.
    pub author_email: String,
    /// Author time as seconds since the Unix epoch (UTC).
    pub author_time: i64,
    /// Parent commit ids, first parent first.
    pub parents: Vec<String>,
}

/// Paging options for [`Repository::log`] and friends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogOptions {
    /// Maximum number of commits to return.
    pub limit: usize,
    /// Number of matching commits to skip before collecting.
    pub skip: usize,
}

impl Default for LogOptions {
    fn default() -> Self {
        LogOptions { limit: 50, skip: 0 }
    }
}

impl Repository {
    /// Page of commits reachable from `HEAD`, newest first.
    ///
    /// An unborn `HEAD` (no commits yet) yields an empty page.
    pub fn log(&self, options: &LogOptions) -> Result<Vec<CommitInfo>, GitError> {
        self.log_cancellable(options, &CancelToken::default())
    }

    /// Like [`Repository::log`], but aborts with [`GitError::Cancelled`]
    /// when `cancel` is triggered.
    pub fn log_cancellable(
        &self,
        options: &LogOptions,
        cancel: &CancelToken,
    ) -> Result<Vec<CommitInfo>, GitError> {
        match self.inner().head_id() {
            Ok(head) => self.log_from_cancellable(&head.detach().to_string(), options, cancel),
            Err(_) => Ok(Vec::new()),
        }
    }

    /// Page of commits reachable from `rev` (any revision resolvable
    /// by [`Repository::resolve_commit`]), newest first.
    pub fn log_from(&self, rev: &str, options: &LogOptions) -> Result<Vec<CommitInfo>, GitError> {
        self.log_from_cancellable(rev, options, &CancelToken::default())
    }

    /// Like [`Repository::log_from`], but cancellable.
    pub fn log_from_cancellable(
        &self,
        rev: &str,
        options: &LogOptions,
        cancel: &CancelToken,
    ) -> Result<Vec<CommitInfo>, GitError> {
        let tip = self.resolve_commit(rev)?;
        self.collect_log(tip, options, cancel, None)
    }

    /// History of one repository-relative `path` (file or directory),
    /// walking back from `rev`: newest first, only commits that change
    /// the path relative to their first parent. `options.skip` counts
    /// emitted (matching) commits, not walked ones.
    pub fn file_history(
        &self,
        path: &Path,
        rev: &str,
        options: &LogOptions,
    ) -> Result<Vec<CommitInfo>, GitError> {
        self.file_history_cancellable(path, rev, options, &CancelToken::default())
    }

    /// Like [`Repository::file_history`], but cancellable.
    pub fn file_history_cancellable(
        &self,
        path: &Path,
        rev: &str,
        options: &LogOptions,
        cancel: &CancelToken,
    ) -> Result<Vec<CommitInfo>, GitError> {
        let tip = self.resolve_commit(rev)?;
        self.collect_log(tip, options, cancel, Some(path))
    }

    fn collect_log(
        &self,
        tip: gix::hash::ObjectId,
        options: &LogOptions,
        cancel: &CancelToken,
        path_filter: Option<&Path>,
    ) -> Result<Vec<CommitInfo>, GitError> {
        let inner = self.inner();
        let walk = inner
            .rev_walk([tip])
            .sorting(Sorting::ByCommitTime(
                gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
            ))
            .all()
            .map_err(|e| GitError::Walk(format!("{e}")))?;
        let mut out: Vec<CommitInfo> = Vec::new();
        let mut skipped = 0usize;
        for item in walk {
            cancel.check()?;
            let info = item.map_err(|e| GitError::Walk(format!("{e}")))?;
            if let Some(path) = path_filter {
                let current = blob_oid_at(inner, info.id, path)?;
                let first_parent = info.parent_ids().next().map(|id| id.detach());
                let parent_oid = match first_parent {
                    Some(parent) => blob_oid_at(inner, parent, path)?,
                    None => None,
                };
                if current == parent_oid {
                    continue;
                }
            }
            if skipped < options.skip {
                skipped += 1;
                continue;
            }
            if out.len() >= options.limit {
                break;
            }
            out.push(commit_info(&info)?);
        }
        Ok(out)
    }
}

/// Object id of the entry at `path` in the tree of commit `commit`
/// (`None` when the path does not exist there).
fn blob_oid_at(
    repo: &gix::Repository,
    commit: gix::hash::ObjectId,
    path: &Path,
) -> Result<Option<gix::hash::ObjectId>, GitError> {
    let object = repo
        .find_object(commit)
        .map_err(|e| GitError::Object(format!("{e}")))?;
    let tree = object
        .peel_to_tree()
        .map_err(|e| GitError::Object(format!("{e}")))?;
    let entry = tree
        .lookup_entry_by_path(path)
        .map_err(|e| GitError::Object(format!("{e}")))?;
    Ok(entry.map(|entry| entry.id().detach()))
}

fn commit_info(info: &gix::revision::walk::Info<'_>) -> Result<CommitInfo, GitError> {
    let commit = info
        .object()
        .map_err(|e| GitError::Object(format!("{e}")))?;
    let decoded = commit
        .decode()
        .map_err(|e| GitError::Object(format!("{e}")))?;
    let author = decoded
        .author()
        .map_err(|e| GitError::Object(format!("{e}")))?;
    let raw_message = commit.message_raw_sloppy().to_string();
    let mut lines = raw_message.lines();
    let summary = lines.next().unwrap_or_default().trim_end().to_string();
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    let short_id = commit
        .short_id()
        .map(|prefix| prefix.to_string())
        .unwrap_or_else(|_| first_seven(&info.id.to_string()));
    let parents = info
        .parent_ids()
        .map(|id| id.detach().to_string())
        .collect();
    Ok(CommitInfo {
        id: info.id.to_string(),
        short_id,
        summary,
        body,
        author_name: author.name.to_string(),
        author_email: author.email.to_string(),
        author_time: author.time().map(|t| t.seconds).unwrap_or(0),
        parents,
    })
}

fn first_seven(id: &str) -> String {
    id.chars().take(7).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_options_default_is_one_page() {
        let options = LogOptions::default();
        assert_eq!(options.limit, 50);
        assert_eq!(options.skip, 0);
    }

    #[test]
    fn first_seven_truncates() {
        assert_eq!(first_seven("abcdef123456"), "abcdef1");
        assert_eq!(first_seven("abc"), "abc");
    }
}
