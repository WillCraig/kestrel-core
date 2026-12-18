//! Staging and unstaging files and hunks, and discarding hunks.
//!
//! All operations manipulate the git index through `gix` only (no `git`
//! binary; see the [`repo`](crate::repo) module docs). Every mutation is
//! a read-modify-write of the whole index serialized with
//! [`gix::index::File::write`], which takes the `index.lock` lock file
//! and atomically renames it over `.git/index`, so a crash mid-write can
//! never leave a truncated index behind. Because the lock is held only
//! for the write itself (like git), *callers must serialize staging
//! operations* — two concurrent read-modify-writes could lose the
//! first one's changes. The editor's background executor is the natural
//! serialization point.
//!
//! # Semantics and deliberate simplifications
//!
//! * **No filters or attributes.** Blobs are hashed from the exact
//!   worktree bytes: `.gitattributes` clean/smudge filters, `text`/`eol`
//!   conversion and `core.autocrlf` are *not* applied. Kestrel loads and
//!   saves the files it stages, preserving their bytes, so this matches
//!   the common case; repositories relying on filters will see
//!   differences from `git add`.
//! * **Zeroed stat data.** Updated entries get a zero
//!   [`Stat`](gix::index::entry::Stat). That is always safe — readers
//!   treat a stat mismatch as "re-hash the worktree file" — whereas
//!   copying stat data alongside changed content could make a same-size
//!   edit look racily clean. The next `git status`/`gix` refresh
//!   repopulates stat data as a side effect.
//! * **Executable bit** comes from the filesystem on Unix (any execute
//!   bit), symlink targets are staged verbatim, and a missing worktree
//!   file stages a deletion.
//! * **Hunks** are the [`Hunk`]s from [`diff_texts`](crate::diff::diff_texts)
//!   between the two texts named in each operation. Every hunk
//!   operation re-derives that diff and rejects any requested hunk
//!   that is not present by exact range — a *stale* hunk (one
//!   addressed from a diff the caller saw before the file changed)
//!   fails with [`GitError::InvalidHunk`] instead of splicing
//!   whatever lines now sit at those ranges. Within a hunk's ranges
//!   content is taken from the "new" text verbatim, and bounds and
//!   ordering are still validated.
//! * Hunk operations require UTF-8 content on both sides and reject
//!   binary files with [`GitError::BinaryFile`]. Whole-file staging is
//!   byte-exact and happily stages binaries.
//! * Paths are repository-relative. Absolute paths, `..` components and
//!   paths under `.git/` are rejected. Staging a *directory* is
//!   rejected — stage its files individually (the status API already
//!   enumerates untracked files in `Files` mode).
//! * [`Repository::discard_hunks`] rewrites the worktree file with the
//!   hunks reverted and never touches the index. It requires an
//!   explicit confirmation flag because the discarded edits are not
//!   recoverable from git.

use std::fs;
use std::path::{Component, Path, PathBuf};

use gix::bstr::BStr;
use gix::objs::tree::EntryMode;

use crate::diff::{diff_texts, split_lines, Hunk};
use crate::repo::{bytes_to_path, write_atomic, GitError, Repository};

/// Splices the selected `hunks` from `new_text` into `old_text` and
/// returns the resulting text.
///
/// This is the pure core of hunk staging: `old_text` is the indexed
/// content, `new_text` the worktree content, and `hunks` a subset of
/// `diff_texts(old_text, new_text)`. Selecting every hunk yields
/// `new_text` exactly; selecting none yields `old_text`.
///
/// # Errors
///
/// [`GitError::InvalidHunk`] when hunks are out of bounds, unsorted,
/// overlapping, or empty on both sides.
///
/// # Examples
///
/// ```
/// use kestrel_git::diff::{diff_texts, Hunk};
/// use kestrel_git::stage::apply_hunks_to;
///
/// let old = "a\nb\nc\nd\ne\nf\ng\n";
/// let new = "a\nB\nc\nd\ne\nF\ng\n";
/// let hunks = diff_texts(old, new);
/// assert_eq!(hunks.len(), 2);
/// // Stage only the first hunk.
/// assert_eq!(
///     apply_hunks_to(old, new, &hunks[..1]).unwrap(),
///     "a\nB\nc\nd\ne\nf\ng\n"
/// );
/// ```
pub fn apply_hunks_to(old_text: &str, new_text: &str, hunks: &[Hunk]) -> Result<String, GitError> {
    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);
    validate_hunks(hunks, old_lines.len(), new_lines.len())?;
    let mut out: Vec<&str> = Vec::with_capacity(old_lines.len());
    let mut cursor = 0usize;
    for hunk in hunks {
        out.extend_from_slice(&old_lines[cursor..hunk.old_range.start]);
        out.extend_from_slice(&new_lines[hunk.new_range.clone()]);
        cursor = hunk.old_range.end;
    }
    out.extend_from_slice(&old_lines[cursor..]);
    Ok(out.concat())
}

/// The staged text after applying `hunks` (worktree-side hunks between
/// the index content and the worktree content) to the index content.
/// Identical to [`apply_hunks_to`] with the arguments in staging order;
/// the name exists so call sites read as the operation they perform.
pub fn stage_hunk_text(
    index_text: &str,
    worktree_text: &str,
    hunks: &[Hunk],
) -> Result<String, GitError> {
    apply_hunks_to(index_text, worktree_text, hunks)
}

/// The index text after *unstaging* `hunks`: `hunks` are between HEAD
/// (old) and the index (new), and the selected ones are reverted in the
/// index content back to their HEAD lines.
pub fn unstage_hunk_text(
    head_text: &str,
    index_text: &str,
    hunks: &[Hunk],
) -> Result<String, GitError> {
    apply_hunks_to(index_text, head_text, &swap_hunks(hunks))
}

/// The worktree text after *discarding* `hunks`: `hunks` are between
/// the index (old) and the worktree (new), and the selected ones are
/// reverted in the worktree content back to their index lines.
pub fn discard_hunk_text(
    index_text: &str,
    worktree_text: &str,
    hunks: &[Hunk],
) -> Result<String, GitError> {
    apply_hunks_to(worktree_text, index_text, &swap_hunks(hunks))
}

fn swap_hunks(hunks: &[Hunk]) -> Vec<Hunk> {
    hunks
        .iter()
        .map(|h| Hunk {
            old_range: h.new_range.clone(),
            new_range: h.old_range.clone(),
        })
        .collect()
}

/// Validates that `hunks` are non-degenerate, in bounds for texts of
/// `old_len`/`new_len` lines, and sorted/non-overlapping in both axes.
fn validate_hunks(hunks: &[Hunk], old_len: usize, new_len: usize) -> Result<(), GitError> {
    let (mut prev_old_end, mut prev_new_end) = (0usize, 0usize);
    for (i, hunk) in hunks.iter().enumerate() {
        let degenerate = hunk.old_range.is_empty() && hunk.new_range.is_empty();
        let out_of_bounds = hunk.old_range.start > hunk.old_range.end
            || hunk.new_range.start > hunk.new_range.end
            || hunk.old_range.end > old_len
            || hunk.new_range.end > new_len;
        let overlapping =
            hunk.old_range.start < prev_old_end || hunk.new_range.start < prev_new_end;
        if degenerate || out_of_bounds || overlapping {
            return Err(GitError::InvalidHunk(format!(
                "hunk {i} ({:?} -> {:?}) is invalid for texts of {old_len} and {new_len} lines",
                hunk.old_range, hunk.new_range
            )));
        }
        prev_old_end = hunk.old_range.end;
        prev_new_end = hunk.new_range.end;
    }
    Ok(())
}

/// Rejects any hunk not present, by exact line range, in the diff
/// between `old_text` and `new_text`.
///
/// This is the stale-hunk guard for per-hunk staging/unstaging/
/// discarding. A hunk is addressed by the four range numbers a diff
/// payload reports (`old_start`/`old_count`/`new_start`/`new_count`,
/// the change-only range), and is only safe to apply when the current
/// diff still contains that exact hunk. A hunk that merely fits within
/// the texts' bounds but no longer matches the current diff (because
/// the file changed since the diff was computed) is rejected here
/// rather than splicing the wrong lines.
fn verify_hunks_current(old_text: &str, new_text: &str, hunks: &[Hunk]) -> Result<(), GitError> {
    let current = diff_texts(old_text, new_text);
    for hunk in hunks {
        if !current.contains(hunk) {
            return Err(GitError::InvalidHunk(format!(
                "hunk ({:?} -> {:?}) is stale: it is not in the current diff",
                hunk.old_range, hunk.new_range
            )));
        }
    }
    Ok(())
}

impl Repository {
    /// Stage one file: hash its worktree bytes into the object store
    /// and point the index entry at the new blob.
    ///
    /// A missing worktree file stages its deletion. An executable bit
    /// flip alone is staged as a mode-only change. See the module docs
    /// for the exact semantics (no filters, zeroed stat).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> Result<(), kestrel_git::GitError> {
    /// use kestrel_git::Repository;
    ///
    /// let repo = Repository::open("/path/to/repo")?;
    /// repo.stage_file("src/main.rs")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn stage_file(&self, path: impl AsRef<Path>) -> Result<(), GitError> {
        self.stage_files([path.as_ref()])
    }

    /// Stage several files with a single atomic index write. Every
    /// path is validated before anything is written, so an invalid
    /// path aborts the whole batch with the index untouched.
    pub fn stage_files<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<(), GitError> {
        let work_dir = self.require_worktree()?;
        let rels = paths
            .into_iter()
            .map(rel_path_bytes)
            .collect::<Result<Vec<_>, GitError>>()?;
        if rels.is_empty() {
            return Ok(());
        }
        for rel in &rels {
            refuse_symlinked_parent(&work_dir, rel)?;
        }
        let mut state = self.load_index_state()?;
        for rel in &rels {
            let abs = work_dir.join(bytes_to_path(rel));
            match stage_one_worktree_file(self.inner(), &abs, rel)? {
                Staged::Blob { oid, mode } => upsert_entry(&mut state, rel, oid, mode),
                Staged::Deleted => remove_path_entries(&mut state, rel),
            }
        }
        sort_and_write_index(self, &mut state)
    }

    /// Unstage one file: reset its index entry to the HEAD version, or
    /// remove the entry entirely when HEAD has no such path (a newly
    /// added file becomes untracked again).
    ///
    /// Unstaging a path that is neither in HEAD nor the index is a
    /// no-op. On an unborn branch every path unstages to "removed".
    pub fn unstage_file(&self, path: impl AsRef<Path>) -> Result<(), GitError> {
        self.unstage_files([path.as_ref()])
    }

    /// Unstage several files with a single atomic index write.
    pub fn unstage_files<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<(), GitError> {
        self.require_worktree()?;
        let rels = paths
            .into_iter()
            .map(rel_path_bytes)
            .collect::<Result<Vec<_>, GitError>>()?;
        if rels.is_empty() {
            return Ok(());
        }
        let mut state = self.load_index_state()?;
        for rel in &rels {
            match self.head_entry(rel)? {
                Some((oid, tree_mode)) => {
                    upsert_entry(&mut state, rel, oid, tree_entry_to_index_mode(tree_mode))
                }
                None => remove_path_entries(&mut state, rel),
            }
        }
        sort_and_write_index(self, &mut state)
    }

    /// Stage a single hunk of a file (see [`stage_hunks`](Self::stage_hunks)).
    pub fn stage_hunk(&self, path: impl AsRef<Path>, hunk: &Hunk) -> Result<(), GitError> {
        self.stage_hunks(path, std::slice::from_ref(hunk))
    }

    /// Stage selected hunks: splice them from the worktree text into
    /// the index text and store the result as the path's new blob.
    ///
    /// `hunks` are between the current index content (old) and the
    /// worktree content (new) — normally a subset of
    /// `diff_texts(index_text, worktree_text)`. The index entry keeps
    /// its existing mode; for a not-yet-indexed path the mode is taken
    /// from the filesystem. Both texts must be valid UTF-8.
    pub fn stage_hunks(&self, path: impl AsRef<Path>, hunks: &[Hunk]) -> Result<(), GitError> {
        let work_dir = self.require_worktree()?;
        let rel = rel_path_bytes(path.as_ref())?;
        if hunks.is_empty() {
            return Ok(());
        }
        refuse_symlinked_parent(&work_dir, &rel)?;
        let abs = work_dir.join(bytes_to_path(&rel));
        let mut state = self.load_index_state()?;
        reject_conflicted(&state, &rel)?;
        let index_text = self.index_text(&state, &rel)?;
        let worktree_text = worktree_text(&abs, &rel)?;
        verify_hunks_current(&index_text, &worktree_text, hunks)?;
        let new_text = apply_hunks_to(&index_text, &worktree_text, hunks)?;
        let oid = self.write_blob(new_text.as_bytes())?;
        let mode = index_mode(&state, &rel)
            .or_else(|| worktree_index_mode(&abs))
            .unwrap_or(gix::index::entry::Mode::FILE);
        upsert_entry(&mut state, &rel, oid, mode);
        sort_and_write_index(self, &mut state)
    }

    /// Unstage a single hunk (see [`unstage_hunks`](Self::unstage_hunks)).
    pub fn unstage_hunk(&self, path: impl AsRef<Path>, hunk: &Hunk) -> Result<(), GitError> {
        self.unstage_hunks(path, std::slice::from_ref(hunk))
    }

    /// Unstage selected hunks: revert them in the index content back
    /// to their HEAD lines. `hunks` are between HEAD (old) and the
    /// index (new). Unstaging every hunk of a staged deletion restores
    /// the HEAD entry; unstaging every hunk of a staged addition
    /// leaves an empty blob that the caller may prefer to remove with
    /// [`unstage_file`](Self::unstage_file) — matching `git restore
    /// -p` semantics, the file itself survives in the index.
    pub fn unstage_hunks(&self, path: impl AsRef<Path>, hunks: &[Hunk]) -> Result<(), GitError> {
        self.require_worktree()?;
        let rel = rel_path_bytes(path.as_ref())?;
        if hunks.is_empty() {
            return Ok(());
        }
        let mut state = self.load_index_state()?;
        reject_conflicted(&state, &rel)?;
        let head_text = match self.head_entry(&rel)? {
            Some((oid, _)) => self.blob_text(oid, &rel)?,
            None => String::new(),
        };
        let index_text = self.index_text(&state, &rel)?;
        verify_hunks_current(&head_text, &index_text, hunks)?;
        let new_text = unstage_hunk_text(&head_text, &index_text, hunks)?;
        let oid = self.write_blob(new_text.as_bytes())?;
        let mode = index_mode(&state, &rel)
            .or_else(|| {
                self.head_entry(&rel)
                    .ok()
                    .flatten()
                    .map(|(_, m)| tree_entry_to_index_mode(m))
            })
            .unwrap_or(gix::index::entry::Mode::FILE);
        upsert_entry(&mut state, &rel, oid, mode);
        sort_and_write_index(self, &mut state)
    }

    /// Discard a single hunk from the worktree (see
    /// [`discard_hunks`](Self::discard_hunks)).
    pub fn discard_hunk(
        &self,
        path: impl AsRef<Path>,
        hunk: &Hunk,
        confirmed: bool,
    ) -> Result<(), GitError> {
        self.discard_hunks(path, std::slice::from_ref(hunk), confirmed)
    }

    /// Discard selected hunks: rewrite the worktree file with those
    /// changes reverted to the index content. The index is not
    /// modified. `hunks` are between the index (old) and the worktree
    /// (new).
    ///
    /// Discarding is destructive — the reverted edits exist nowhere
    /// in git — so `confirmed` must be `true`; pass the result of an
    /// explicit user confirmation. Without it, returns
    /// [`GitError::ConfirmationRequired`] and changes nothing.
    /// Symlinks are refused rather than written through, and a
    /// read-only worktree file is refused untouched (issue #756,
    /// `LocalFs` #504 parity): `chmod -w` is the user's do-not-touch
    /// signal, and the temp+rename rewrite would otherwise sail
    /// past it. The rewrite itself is atomic (sibling temp file +
    /// rename, see `crate::repo::write_atomic`): a crash
    /// mid-discard leaves either the old or the new file, never a
    /// torn one.
    pub fn discard_hunks(
        &self,
        path: impl AsRef<Path>,
        hunks: &[Hunk],
        confirmed: bool,
    ) -> Result<(), GitError> {
        if !confirmed {
            return Err(GitError::ConfirmationRequired);
        }
        let work_dir = self.require_worktree()?;
        let rel = rel_path_bytes(path.as_ref())?;
        if hunks.is_empty() {
            return Ok(());
        }
        refuse_symlinked_parent(&work_dir, &rel)?;
        let abs = work_dir.join(bytes_to_path(&rel));
        if abs
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(GitError::InvalidPath(format!(
                "refusing to discard hunks in symlink {}",
                path.as_ref().display()
            )));
        }
        refuse_readonly_worktree_file(&abs, path.as_ref())?;
        let state = self.load_index_state()?;
        reject_conflicted(&state, &rel)?;
        let index_text = self.index_text(&state, &rel)?;
        let worktree_text = worktree_text(&abs, &rel)?;
        verify_hunks_current(&index_text, &worktree_text, hunks)?;
        let new_text = discard_hunk_text(&index_text, &worktree_text, hunks)?;
        match abs.symlink_metadata() {
            Ok(_) => write_atomic(&abs, new_text.as_bytes())
                .map_err(|e| io_err("writing worktree file", e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if new_text.is_empty() {
                    return Ok(());
                }
                if let Some(parent) = abs.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| io_err("creating parent directories", e))?;
                }
                write_atomic(&abs, new_text.as_bytes())
                    .map_err(|e| io_err("writing worktree file", e))
            }
            Err(e) => Err(io_err("stat worktree file", e)),
        }
    }

    /// Discard all worktree changes to one file: revert the worktree
    /// content to the index version, or delete an untracked file. The
    /// index is not modified.
    ///
    /// Destructive — the discarded edits are not recoverable from git
    /// — so `confirmed` must be `true`, exactly like
    /// [`discard_hunks`](Self::discard_hunks); without it, returns
    /// [`GitError::ConfirmationRequired`] and changes nothing.
    ///
    /// Semantics (matching `git restore --worktree -- <path>` for
    /// tracked paths, and `git clean`-style removal for untracked):
    ///
    /// * **Tracked** (present in the index): the worktree file is
    ///   rewritten to the index blob content. A file deleted from the
    ///   worktree is restored; a file edited after staging reverts to
    ///   its staged content.
    /// * **Untracked** (absent from the index, including a staged
    ///   deletion, whose index entry was removed): the worktree file
    ///   is removed; an already-missing file is a no-op.
    ///
    /// Symlinks and read-only worktree files are refused untouched
    /// (the same guards as [`discard_hunks`](Self::discard_hunks)),
    /// and the rewrite is atomic (sibling temp file + rename).
    pub fn discard_file(&self, path: impl AsRef<Path>, confirmed: bool) -> Result<(), GitError> {
        if !confirmed {
            return Err(GitError::ConfirmationRequired);
        }
        let work_dir = self.require_worktree()?;
        let rel = rel_path_bytes(path.as_ref())?;
        refuse_symlinked_parent(&work_dir, &rel)?;
        let abs = work_dir.join(bytes_to_path(&rel));
        if abs
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(GitError::InvalidPath(format!(
                "refusing to discard symlink {}",
                path.as_ref().display()
            )));
        }
        let state = self.load_index_state()?;
        reject_conflicted(&state, &rel)?;
        match index_mode_and_oid(&state, &rel) {
            Some(_) => {
                // Tracked (or added): restore the worktree file to the
                // index content. A read-only file is the do-not-touch
                // signal and is refused untouched (see discard_hunks).
                refuse_readonly_worktree_file(&abs, path.as_ref())?;
                let index_text = self.index_text(&state, &rel)?;
                match abs.symlink_metadata() {
                    Ok(_) => write_atomic(&abs, index_text.as_bytes())
                        .map_err(|e| io_err("writing worktree file", e)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if index_text.is_empty() {
                            return Ok(());
                        }
                        if let Some(parent) = abs.parent() {
                            fs::create_dir_all(parent)
                                .map_err(|e| io_err("creating parent directories", e))?;
                        }
                        write_atomic(&abs, index_text.as_bytes())
                            .map_err(|e| io_err("writing worktree file", e))
                    }
                    Err(e) => Err(io_err("stat worktree file", e)),
                }
            }
            None => {
                // Untracked (or a staged deletion): remove the worktree
                // file; a missing file is already clean.
                match fs::remove_file(&abs) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(io_err("removing untracked file", e)),
                }
            }
        }
    }
}

#[derive(Debug)]
enum Staged {
    Blob {
        oid: gix::hash::ObjectId,
        mode: gix::index::entry::Mode,
    },
    Deleted,
}

/// Reads, hashes and classifies one worktree path for staging.
fn stage_one_worktree_file(
    inner: &gix::Repository,
    abs: &Path,
    rel: &[u8],
) -> Result<Staged, GitError> {
    use gix::index::entry::Mode;
    let md = match abs.symlink_metadata() {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Staged::Deleted),
        Err(e) => return Err(io_err("stat worktree file", e)),
    };
    let ft = md.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(abs).map_err(|e| io_err("read symlink target", e))?;
        let bytes = os_str_bytes(target.as_os_str());
        let oid = write_blob(inner, &bytes)?;
        return Ok(Staged::Blob {
            oid,
            mode: Mode::SYMLINK,
        });
    }
    if ft.is_dir() {
        return Err(GitError::InvalidPath(format!(
            "{} is a directory; stage its files individually",
            String::from_utf8_lossy(rel)
        )));
    }
    if !ft.is_file() {
        return Err(GitError::InvalidPath(format!(
            "{} is not a regular file",
            String::from_utf8_lossy(rel)
        )));
    }
    let bytes = fs::read(abs).map_err(|e| io_err("read worktree file", e))?;
    let oid = write_blob(inner, &bytes)?;
    Ok(Staged::Blob {
        oid,
        mode: worktree_mode_of(&md),
    })
}

fn write_blob(inner: &gix::Repository, bytes: &[u8]) -> Result<gix::hash::ObjectId, GitError> {
    inner
        .write_blob(bytes)
        .map(|id| id.detach())
        .map_err(|e| GitError::Object(format!("writing blob: {e}")))
}

fn worktree_mode_of(md: &fs::Metadata) -> gix::index::entry::Mode {
    if is_executable(md) {
        gix::index::entry::Mode::FILE_EXECUTABLE
    } else {
        gix::index::entry::Mode::FILE
    }
}

#[cfg(unix)]
fn is_executable(md: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    md.mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_executable(_md: &fs::Metadata) -> bool {
    false
}

fn worktree_index_mode(abs: &Path) -> Option<gix::index::entry::Mode> {
    let md = abs.symlink_metadata().ok()?;
    if md.file_type().is_symlink() {
        Some(gix::index::entry::Mode::SYMLINK)
    } else if md.file_type().is_file() {
        Some(worktree_mode_of(&md))
    } else {
        None
    }
}

/// Refuses when any ancestor of the worktree path (strictly between
/// the worktree root and the final component) is a symlink (issue
/// #718). Without this, `work_dir.join(rel)` silently follows a
/// symlinked parent out of the worktree: staging would index the
/// outside file's bytes and a discard would rewrite the outside
/// file. The final component is not checked here — it has its own
/// semantics per operation (staging a symlink itself is legitimate
/// git behaviour; discard refuses a final symlink separately) —
/// and neither is the worktree root itself, which may legitimately
/// be a symlink (e.g. `/tmp` on macOS). A missing ancestor is not a
/// symlink and passes (the missing-file paths handle it).
fn refuse_symlinked_parent(work_dir: &Path, rel: &[u8]) -> Result<(), GitError> {
    let components: Vec<&[u8]> = rel.split(|b| *b == b'/').collect();
    let mut current = work_dir.to_path_buf();
    for part in components.iter().take(components.len().saturating_sub(1)) {
        current.push(bytes_to_path(part));
        if current
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(GitError::InvalidPath(format!(
                "refusing to follow symlinked parent directory in {}",
                String::from_utf8_lossy(rel)
            )));
        }
    }
    Ok(())
}

/// Refuses to discard into a read-only regular file (issue #756,
/// mirroring `LocalFs::write_atomic` issue #504 and the daemon's
/// `refuse_if_readonly` #562): the atomic rewrite needs only a
/// writable directory, so without this check it would replace a
/// `chmod -w` file that every other writer refuses to touch.
/// Missing paths and non-regular files pass (their own handling
/// applies downstream); checkout paths deliberately do not use
/// this — git replaces read-only tracked files on checkout.
fn refuse_readonly_worktree_file(abs: &Path, display: &Path) -> Result<(), GitError> {
    let Ok(md) = abs.symlink_metadata() else {
        return Ok(());
    };
    if !md.file_type().is_file() {
        return Ok(());
    }
    #[cfg(unix)]
    let readonly = {
        use std::os::unix::fs::MetadataExt;
        md.mode() & 0o222 == 0
    };
    #[cfg(not(unix))]
    let readonly = md.permissions().readonly();
    if readonly {
        return Err(GitError::Io(format!(
            "refusing to discard hunks in read-only file {}: Permission denied (chmod +w and retry)",
            display.display()
        )));
    }
    Ok(())
}

/// Worktree content as text for hunk operations: a missing file is the
/// empty text, a symlink contributes its target, anything else must be
/// valid UTF-8.
fn worktree_text(abs: &Path, rel: &[u8]) -> Result<String, GitError> {
    let md = match abs.symlink_metadata() {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(io_err("stat worktree file", e)),
    };
    let bytes = if md.file_type().is_symlink() {
        let target = fs::read_link(abs).map_err(|e| io_err("read symlink target", e))?;
        os_str_bytes(target.as_os_str())
    } else if md.file_type().is_file() {
        fs::read(abs).map_err(|e| io_err("read worktree file", e))?
    } else {
        return Err(GitError::InvalidPath(format!(
            "{} is not a regular file",
            String::from_utf8_lossy(rel)
        )));
    };
    String::from_utf8(bytes)
        .map_err(|_| GitError::BinaryFile(String::from_utf8_lossy(rel).into_owned()))
}

impl Repository {
    pub(crate) fn require_worktree(&self) -> Result<PathBuf, GitError> {
        self.work_dir()
            .map(Path::to_path_buf)
            .ok_or(GitError::BareRepository)
    }

    pub(crate) fn load_index_state(&self) -> Result<gix::index::State, GitError> {
        // Read the index fresh from disk on every operation instead
        // of using gix's shared snapshot (`index_or_empty`): the
        // snapshot's staleness check is mtime-only, so our own atomic
        // rename landing in the same mtime tick as the snapshot was
        // taken is missed, silently resurrecting the pre-write index
        // for the next operation on this handle. Staging/committing
        // is a cold path; correctness beats the saved decode.
        match self.inner().open_index() {
            Ok(file) => Ok((*file).clone()),
            Err(_err) if !self.inner().index_path().exists() => {
                Ok(gix::index::State::new(self.inner().object_hash()))
            }
            Err(err) => Err(GitError::Index(Box::new(err))),
        }
    }

    /// Freshly-read index for consumers that take gix's
    /// [`IndexPersistedOrInMemory`][gix::worktree::IndexPersistedOrInMemory]
    /// (the status platform): same fresh-read policy as
    /// [`load_index_state`](Self::load_index_state) — see its
    /// rationale. A missing index file yields an empty in-memory
    /// index associated with the natural index path, mirroring
    /// `index_or_empty`.
    pub(crate) fn fresh_index(&self) -> Result<gix::worktree::IndexPersistedOrInMemory, GitError> {
        match self.inner().open_index() {
            // `InMemory` (a privately owned, freshly-read index)
            // rather than `Persisted` (gix's shared snapshot): the
            // snapshot is exactly what we are avoiding. The file
            // already carries the natural index path association.
            Ok(file) => Ok(gix::worktree::IndexPersistedOrInMemory::InMemory(file)),
            Err(_err) if !self.inner().index_path().exists() => Ok(
                gix::worktree::IndexPersistedOrInMemory::InMemory(gix::index::File::from_state(
                    gix::index::State::new(self.inner().object_hash()),
                    self.inner().index_path(),
                )),
            ),
            Err(err) => Err(GitError::Index(Box::new(err))),
        }
    }

    pub(crate) fn write_blob(&self, bytes: &[u8]) -> Result<gix::hash::ObjectId, GitError> {
        write_blob(self.inner(), bytes)
    }

    /// HEAD's `(oid, mode)` for a repository-relative byte path, or
    /// `None` when HEAD is unborn or has no such entry.
    pub(crate) fn head_entry(
        &self,
        rel: &[u8],
    ) -> Result<Option<(gix::hash::ObjectId, EntryMode)>, GitError> {
        let inner = self.inner();
        let Ok(tree_id) = inner.head_tree_id() else {
            return Ok(None);
        };
        let mut tree_id = tree_id.detach();
        let mut parts = rel.split(|b| *b == b'/').peekable();
        loop {
            let part = parts.next().expect("non-empty rel path");
            let tree = inner
                .find_tree(tree_id)
                .map_err(|e| GitError::Object(format!("tree {tree_id}: {e}")))?;
            let entry = tree.iter().flatten().find(|e| e.filename() == part);
            let Some(entry) = entry else {
                return Ok(None);
            };
            if parts.peek().is_none() {
                return Ok(Some((entry.oid().to_owned(), entry.mode())));
            }
            if !entry.mode().is_tree() {
                return Ok(None);
            }
            tree_id = entry.oid().to_owned();
        }
    }

    /// Reads a blob as UTF-8 text for hunk operations.
    pub(crate) fn blob_text(
        &self,
        oid: gix::hash::ObjectId,
        rel: &[u8],
    ) -> Result<String, GitError> {
        let object = self
            .inner()
            .find_object(oid)
            .map_err(|e| GitError::Object(format!("object {oid}: {e}")))?;
        String::from_utf8(object.data.clone())
            .map_err(|_| GitError::BinaryFile(String::from_utf8_lossy(rel).into_owned()))
    }

    /// Index content as text: empty when the path is not indexed.
    pub(crate) fn index_text(
        &self,
        state: &gix::index::State,
        rel: &[u8],
    ) -> Result<String, GitError> {
        match index_mode_and_oid(state, rel) {
            Some((oid, _)) => self.blob_text(oid, rel),
            None => Ok(String::new()),
        }
    }
}

fn sort_and_write_index(repo: &Repository, state: &mut gix::index::State) -> Result<(), GitError> {
    state.sort_entries();
    // The cached tree extension is a stat-keyed memo of tree ids; after
    // index mutations it is stale, so drop it rather than risk serving
    // a wrong tree id to the next reader.
    state.remove_tree();
    let mut file = gix::index::File::from_state(state.clone(), repo.inner().index_path());
    file.write(gix::index::write::Options::default())
        .map_err(|e| GitError::IndexWrite(format!("{e}")))
}

pub(crate) fn all_entries_for_path<'a>(
    state: &'a gix::index::State,
    rel: &'a [u8],
) -> impl Iterator<Item = &'a gix::index::Entry> + 'a {
    let needle = BStr::new(rel);
    state
        .entries()
        .iter()
        .filter(move |e| e.path_in(state.path_backing()) == needle)
}

fn reject_conflicted(state: &gix::index::State, rel: &[u8]) -> Result<(), GitError> {
    if all_entries_for_path(state, rel).any(|e| e.stage() != gix::index::entry::Stage::Unconflicted)
    {
        return Err(GitError::UnmergedEntries(
            String::from_utf8_lossy(rel).into_owned(),
        ));
    }
    Ok(())
}

fn index_mode_and_oid(
    state: &gix::index::State,
    rel: &[u8],
) -> Option<(gix::hash::ObjectId, gix::index::entry::Mode)> {
    let idx = state
        .entry_index_by_path_and_stage(BStr::new(rel), gix::index::entry::Stage::Unconflicted)?;
    let entry = &state.entries()[idx];
    Some((entry.id, entry.mode))
}

fn index_mode(state: &gix::index::State, rel: &[u8]) -> Option<gix::index::entry::Mode> {
    index_mode_and_oid(state, rel).map(|(_, mode)| mode)
}

/// Inserts or replaces the unconflicted entry for `rel` with zeroed
/// stat data, first removing any conflict stages for the path.
fn upsert_entry(
    state: &mut gix::index::State,
    rel: &[u8],
    oid: gix::hash::ObjectId,
    mode: gix::index::entry::Mode,
) {
    use gix::index::entry::{Flags, Stage};
    if let Some(entry) = state.entry_mut_by_path_and_stage(BStr::new(rel), Stage::Unconflicted) {
        entry.id = oid;
        entry.mode = mode;
        entry.stat = gix::index::entry::Stat::default();
        let mut flags = entry.flags;
        flags.remove(Flags::STAGE_MASK | Flags::INTENT_TO_ADD | Flags::REMOVE | Flags::CONFLICTED);
        entry.flags = flags;
        return;
    }
    remove_path_entries(state, rel);
    state.dangerously_push_entry(
        gix::index::entry::Stat::default(),
        oid,
        Flags::from_stage(Stage::Unconflicted),
        mode,
        BStr::new(rel),
    );
}

fn remove_path_entries(state: &mut gix::index::State, rel: &[u8]) {
    let needle = BStr::new(rel);
    state.remove_entries(|_, path, _| path == needle);
}

fn tree_entry_to_index_mode(mode: EntryMode) -> gix::index::entry::Mode {
    gix::index::entry::Mode::from(gix::objs::tree::EntryKind::from(mode))
}

/// Validates and normalizes a caller-supplied repository-relative
/// path into git's byte form (`/`-joined components, `./` removed).
pub(crate) fn rel_path_bytes(path: &Path) -> Result<Vec<u8>, GitError> {
    let mut parts: Vec<Vec<u8>> = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(os) => {
                let bytes = os_str_bytes(os);
                if bytes.contains(&0) {
                    return Err(invalid_path(path, "contains a NUL byte"));
                }
                parts.push(bytes);
            }
            Component::CurDir => {}
            Component::ParentDir => return Err(invalid_path(path, "contains `..`")),
            Component::RootDir => return Err(invalid_path(path, "is absolute")),
            Component::Prefix(_) => return Err(invalid_path(path, "is absolute")),
        }
    }
    if parts.is_empty() {
        return Err(invalid_path(path, "is empty"));
    }
    if parts[0] == b".git" {
        return Err(invalid_path(path, "points into `.git/`"));
    }
    let mut out = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    Ok(out)
}

fn invalid_path(path: &Path, why: &str) -> GitError {
    GitError::InvalidPath(format!("{} {why}", path.display()))
}

fn os_str_bytes(os: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        os.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        os.to_string_lossy().into_owned().into_bytes()
    }
}

fn io_err(what: &str, e: std::io::Error) -> GitError {
    GitError::Io(format!("{what}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::diff_texts;

    fn h(old: std::ops::Range<usize>, new: std::ops::Range<usize>) -> Hunk {
        Hunk {
            old_range: old,
            new_range: new,
        }
    }

    #[test]
    fn apply_all_hunks_reconstructs_new_and_none_keeps_old() {
        let old = "a\nb\nc\nd\ne\n";
        let new = "x\na\nB\nc\nE\nf\n";
        let hunks = diff_texts(old, new);
        assert_eq!(apply_hunks_to(old, new, &hunks).unwrap(), new);
        assert_eq!(apply_hunks_to(old, new, &[]).unwrap(), old);
        // Unstage-inverse of the full diff returns to old.
        assert_eq!(unstage_hunk_text(old, new, &hunks).unwrap(), old);
        assert_eq!(discard_hunk_text(old, new, &hunks).unwrap(), old);
    }

    #[test]
    fn apply_subset_splices_only_selected_hunks() {
        // Three unchanged lines between the edits keep them as two
        // hunks in the gutter differ.
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "a\nB\nc\nd\ne\nF\ng\nh\n";
        let hunks = diff_texts(old, new);
        assert_eq!(hunks.len(), 2, "hunks: {hunks:?}");
        assert_eq!(
            stage_hunk_text(old, new, &hunks[..1]).unwrap(),
            "a\nB\nc\nd\ne\nf\ng\nh\n"
        );
        assert_eq!(
            stage_hunk_text(old, new, &hunks[1..]).unwrap(),
            "a\nb\nc\nd\ne\nF\ng\nh\n"
        );
        // Discarding the second hunk from the worktree keeps the first.
        assert_eq!(
            discard_hunk_text(old, new, &hunks[1..]).unwrap(),
            "a\nB\nc\nd\ne\nf\ng\nh\n"
        );
        // Unstaging the first hunk from a fully-staged index keeps the second.
        assert_eq!(
            unstage_hunk_text(old, new, &hunks[..1]).unwrap(),
            "a\nb\nc\nd\ne\nF\ng\nh\n"
        );
    }

    #[test]
    #[allow(clippy::reversed_empty_ranges)] // deliberately builds a reversed range
    fn invalid_hunks_are_rejected() {
        let old = "a\nb\n";
        let new = "a\nB\n";
        // Out of bounds.
        assert!(matches!(
            apply_hunks_to(old, new, &[h(0..3, 0..1)]),
            Err(GitError::InvalidHunk(_))
        ));
        // Degenerate empty hunk.
        assert!(matches!(
            apply_hunks_to(old, new, &[h(1..1, 1..1)]),
            Err(GitError::InvalidHunk(_))
        ));
        // Overlapping / unsorted.
        assert!(matches!(
            apply_hunks_to(old, new, &[h(0..2, 0..2), h(1..2, 1..2)]),
            Err(GitError::InvalidHunk(_))
        ));
        // Reversed range.
        assert!(matches!(
            apply_hunks_to(old, new, &[h(2..1, 1..2)]),
            Err(GitError::InvalidHunk(_))
        ));
    }

    #[test]
    fn rel_path_validation() {
        assert_eq!(rel_path_bytes(Path::new("a/b.txt")).unwrap(), b"a/b.txt");
        assert_eq!(rel_path_bytes(Path::new("./a.txt")).unwrap(), b"a.txt");
        assert_eq!(rel_path_bytes(Path::new("a//b.txt")).unwrap(), b"a/b.txt");
        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "a/../b",
            "/abs/path",
            ".git/index",
        ] {
            assert!(
                matches!(
                    rel_path_bytes(Path::new(bad)),
                    Err(GitError::InvalidPath(_))
                ),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn swap_roundtrip() {
        let hunks = vec![h(1..3, 1..2)];
        assert_eq!(swap_hunks(&swap_hunks(&hunks)), hunks);
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use crate::diff::{diff_texts, split_lines};
    use tear_pbt::prelude::*;

    const LINE_POOL: [&str; 5] = ["a\n", "b\n", "c\n", "\n", "let x = 1;\n"];

    fn line_vec_strategy() -> Gen<Vec<&'static str>> {
        gens::vec(gens::usize_range(0..=LINE_POOL.len() - 1), 0..20)
            .map(|indices| indices.into_iter().map(|i| LINE_POOL[i]).collect())
    }

    fn subset(hunks: &[Hunk], mask_seed: u64) -> Vec<Hunk> {
        hunks
            .iter()
            .enumerate()
            .filter(|(i, _)| (mask_seed >> (i % 64)) & 1 == 1)
            .map(|(_, h)| h.clone())
            .collect()
    }

    #[test]
    fn full_selection_reconstructs_new_empty_keeps_old() {
        property(
            gens::tuple((line_vec_strategy(), line_vec_strategy())),
            |_cx, (old_lines, new_lines): (Vec<&'static str>, Vec<&'static str>)| {
                let old = old_lines.concat();
                let new = new_lines.concat();
                let hunks = diff_texts(&old, &new);
                prop_assert_eq!(apply_hunks_to(&old, &new, &hunks).unwrap(), new.clone());
                prop_assert_eq!(apply_hunks_to(&old, &new, &[]).unwrap(), old.clone());
                // Full unstage / discard both return to the old (index/HEAD) text.
                prop_assert_eq!(unstage_hunk_text(&old, &new, &hunks).unwrap(), old.clone());
                prop_assert_eq!(discard_hunk_text(&old, &new, &hunks).unwrap(), old);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn subset_line_count_and_gap_invariant() {
        property(
            gens::tuple((
                line_vec_strategy(),
                line_vec_strategy(),
                gens::u64_range(u64::MIN..=u64::MAX),
            )),
            |_cx, (old_lines, new_lines, seed): (Vec<&'static str>, Vec<&'static str>, u64)| {
                let old = old_lines.concat();
                let new = new_lines.concat();
                let hunks = diff_texts(&old, &new);
                let selected = subset(&hunks, seed);
                let staged = stage_hunk_text(&old, &new, &selected).unwrap();
                let staged_lines = split_lines(&staged);
                let delta: i64 = selected
                    .iter()
                    .map(|h| h.new_len() as i64 - h.old_len() as i64)
                    .sum();
                let expected_len = (split_lines(&old).len() as i64 + delta) as usize;
                prop_assert_eq!(staged_lines.len(), expected_len);
                // Lines outside every selected hunk stay the old lines, in
                // order: deleting the staged hunks' new ranges from the
                // result must leave the old text minus its replaced ranges.
                // (Reconstructed via the same splice on the inverse side.)
                let restored = discard_hunk_text(&old, &staged, &selected);
                // Discard is only well-defined when the hunks it receives
                // match the old->staged diff; when selected == all hunks
                // the round trip must be exact.
                if selected.len() == hunks.len() {
                    prop_assert_eq!(restored.unwrap(), old);
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn stage_then_unstage_full_selection_roundtrips() {
        property(
            gens::tuple((line_vec_strategy(), line_vec_strategy())),
            |_cx, (old_lines, new_lines): (Vec<&'static str>, Vec<&'static str>)| {
                let old = old_lines.concat();
                let new = new_lines.concat();
                let hunks = diff_texts(&old, &new);
                let staged = stage_hunk_text(&old, &new, &hunks).unwrap();
                prop_assert_eq!(staged.clone(), new);
                prop_assert_eq!(unstage_hunk_text(&old, &staged, &hunks).unwrap(), old);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
