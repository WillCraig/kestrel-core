//! Repository access: opening a repository, branch and upstream queries.
//!
//! Everything here is built on `gix` (gitoxide) only. Kestrel runs on
//! iPadOS, which cannot spawn processes, so neither libgit2 nor the `git`
//! binary are available at runtime; all repository access goes through the
//! pure-Rust `gix` implementation.
//!
//! [`Repository`] is a thin wrapper around `gix::Repository`. Per the
//! threading model in `ARCHITECTURE.md`, repository work must not run on
//! the UI thread: either move work to the background executor, or use
//! [`Repository::spawn_status`] (in the `status` module), which runs on its
//! own thread and can be cancelled through a [`CancelToken`](crate::status::CancelToken).

use std::ffi::OsString;
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crate::status::CancelToken;

/// Commit-count divergence between HEAD and its upstream tracking branch.
///
/// Counts follow `git rev-list --count <merge-base>..<tip>` semantics: the
/// number of commits reachable from HEAD (or from the upstream tip) that
/// are not reachable from the merge base. For every history except
/// criss-cross merges this equals git's own ahead/behind counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AheadBehind {
    /// Commits in HEAD that are not in the upstream branch.
    pub ahead: u64,
    /// Commits in the upstream branch that are not in HEAD.
    pub behind: u64,
}

/// Errors returned by repository and status operations.
///
/// Variants that wrap long-tail `gix` errors format the underlying error
/// into a [`GitError::Object`]/[`GitError::Walk`]/[`GitError::MergeBase`]
/// message; the hot paths (open, status) keep their typed errors. Typed
/// variants are boxed to keep `GitError` itself small (errors are the
/// cold path; returning them from performance-sensitive calls must not
/// copy hundreds of bytes).
#[derive(Debug)]
pub enum GitError {
    /// Opening a repository at an exact path failed.
    Open(Box<gix::open::Error>),
    /// Discovering a repository by walking up from a path failed.
    Discover(Box<gix::discover::Error>),
    /// Creating the status platform failed.
    StatusPlatform(Box<gix::status::Error>),
    /// The index/worktree status iterator failed while producing items.
    StatusIter(Box<gix::status::into_iter::Error>),
    /// An item produced by the status iterator carried an error.
    StatusIterItem(Box<gix::status::index_worktree::Error>),
    /// Reading the index failed.
    Index(Box<gix::worktree::open_index::Error>),
    /// Resolving a reference through the reference store failed.
    Reference(Box<gix::reference::find::existing::Error>),
    /// Resolving `HEAD` to a commit failed.
    HeadId(Box<gix::reference::head_id::Error>),
    /// Computing the upstream tracking ref name for a branch failed.
    BranchRemoteTracking(Box<gix::repository::branch_remote_tracking_ref_name::Error>),
    /// Computing the merge base between HEAD and its upstream failed.
    MergeBase(String),
    /// Walking commits (for ahead/behind) failed.
    Walk(String),
    /// Reading objects or trees failed.
    Object(String),
    /// The operation was cancelled through its [`CancelToken`].
    Cancelled,
    /// The operation requires a working tree but the repository is bare.
    BareRepository,
    /// A caller-supplied path is not a valid repository-relative path.
    InvalidPath(String),
    /// A destructive operation was requested without confirmation.
    ConfirmationRequired,
    /// Hunk ranges are out of bounds, overlapping, or otherwise stale.
    InvalidHunk(String),
    /// A hunk operation hit non-UTF-8 (binary) content at this path.
    BinaryFile(String),
    /// The index has unmerged (conflict-stage) entries for this path.
    UnmergedEntries(String),
    /// Writing the index (lock acquisition or commit) failed.
    IndexWrite(String),
    /// Reading or writing a worktree file failed.
    Io(String),
    /// No author/committer identity configured (and none supplied).
    MissingIdentity(String),
    /// A supplied or configured identity is malformed.
    InvalidIdentity(String),
    /// The commit message is empty after cleanup.
    EmptyCommitMessage,
    /// The index tree equals HEAD's tree (and empty commits are not allowed).
    NothingToCommit,
    /// Amend was requested but HEAD has no commit yet.
    NoHeadCommit,
    /// A branch or reference name is not valid.
    InvalidRefName(String),
    /// The named branch or revision could not be found.
    BranchNotFound(String),
    /// A checkout would overwrite uncommitted changes at these
    /// repository-relative paths.
    CheckoutConflict(Vec<PathBuf>),
    /// A reference transaction (create/delete/update) failed.
    RefEdit(String),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitError::Open(e) => write!(f, "failed to open repository: {e}"),
            GitError::Discover(e) => write!(f, "failed to discover repository: {e}"),
            GitError::StatusPlatform(e) => write!(f, "failed to create status platform: {e}"),
            GitError::StatusIter(e) => write!(f, "status iteration failed: {e}"),
            GitError::StatusIterItem(e) => write!(f, "status iteration failed: {e}"),
            GitError::Index(e) => write!(f, "failed to read index: {e}"),
            GitError::Reference(e) => write!(f, "failed to resolve reference: {e}"),
            GitError::HeadId(e) => write!(f, "failed to resolve HEAD: {e}"),
            GitError::BranchRemoteTracking(e) => {
                write!(f, "failed to compute upstream tracking ref: {e}")
            }
            GitError::MergeBase(m) => write!(f, "failed to compute merge base: {m}"),
            GitError::Walk(m) => write!(f, "commit walk failed: {m}"),
            GitError::Object(m) => write!(f, "failed to read object: {m}"),
            GitError::Cancelled => write!(f, "operation cancelled"),
            GitError::BareRepository => {
                write!(f, "operation requires a working tree (bare repository)")
            }
            GitError::InvalidPath(m) => write!(f, "invalid path: {m}"),
            GitError::ConfirmationRequired => {
                write!(f, "operation requires explicit confirmation")
            }
            GitError::InvalidHunk(m) => write!(f, "invalid hunk: {m}"),
            GitError::BinaryFile(m) => write!(f, "binary file: {m}"),
            GitError::UnmergedEntries(m) => write!(f, "unmerged entries for: {m}"),
            GitError::IndexWrite(m) => write!(f, "failed to write index: {m}"),
            GitError::Io(m) => write!(f, "io error: {m}"),
            GitError::MissingIdentity(m) => {
                write!(f, "missing {m} identity (set user.name/user.email)")
            }
            GitError::InvalidIdentity(m) => write!(f, "invalid identity: {m}"),
            GitError::EmptyCommitMessage => write!(f, "empty commit message"),
            GitError::NothingToCommit => write!(f, "nothing to commit"),
            GitError::NoHeadCommit => write!(f, "no HEAD commit to amend"),
            GitError::InvalidRefName(m) => write!(f, "invalid branch or reference name: {m}"),
            GitError::BranchNotFound(m) => write!(f, "branch or revision not found: {m}"),
            GitError::CheckoutConflict(paths) => write!(
                f,
                "checkout would overwrite uncommitted changes in {} path(s)",
                paths.len()
            ),
            GitError::RefEdit(m) => write!(f, "reference update failed: {m}"),
        }
    }
}

impl std::error::Error for GitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            GitError::Open(e) => Some(e.as_ref()),
            GitError::Discover(e) => Some(e.as_ref()),
            GitError::StatusPlatform(e) => Some(e.as_ref()),
            GitError::StatusIter(e) => Some(e.as_ref()),
            GitError::StatusIterItem(e) => Some(e.as_ref()),
            GitError::Index(e) => Some(e.as_ref()),
            GitError::Reference(e) => Some(e.as_ref()),
            GitError::HeadId(e) => Some(e.as_ref()),
            GitError::BranchRemoteTracking(e) => Some(e.as_ref()),
            GitError::MergeBase(_)
            | GitError::Walk(_)
            | GitError::Object(_)
            | GitError::Cancelled
            | GitError::BareRepository
            | GitError::ConfirmationRequired
            | GitError::InvalidPath(_)
            | GitError::InvalidHunk(_)
            | GitError::BinaryFile(_)
            | GitError::UnmergedEntries(_)
            | GitError::IndexWrite(_)
            | GitError::Io(_)
            | GitError::MissingIdentity(_)
            | GitError::InvalidIdentity(_)
            | GitError::EmptyCommitMessage
            | GitError::NothingToCommit
            | GitError::NoHeadCommit => None,
            GitError::InvalidRefName(_)
            | GitError::BranchNotFound(_)
            | GitError::CheckoutConflict(_)
            | GitError::RefEdit(_) => None,
        }
    }
}

impl From<gix::open::Error> for GitError {
    fn from(value: gix::open::Error) -> Self {
        GitError::Open(Box::new(value))
    }
}

impl From<gix::discover::Error> for GitError {
    fn from(value: gix::discover::Error) -> Self {
        GitError::Discover(Box::new(value))
    }
}

impl From<gix::status::Error> for GitError {
    fn from(value: gix::status::Error) -> Self {
        GitError::StatusPlatform(Box::new(value))
    }
}

impl From<gix::status::into_iter::Error> for GitError {
    fn from(value: gix::status::into_iter::Error) -> Self {
        GitError::StatusIter(Box::new(value))
    }
}

impl From<gix::status::index_worktree::Error> for GitError {
    fn from(value: gix::status::index_worktree::Error) -> Self {
        GitError::StatusIterItem(Box::new(value))
    }
}

impl From<gix::worktree::open_index::Error> for GitError {
    fn from(value: gix::worktree::open_index::Error) -> Self {
        GitError::Index(Box::new(value))
    }
}

impl From<gix::reference::find::existing::Error> for GitError {
    fn from(value: gix::reference::find::existing::Error) -> Self {
        GitError::Reference(Box::new(value))
    }
}

impl From<gix::reference::head_id::Error> for GitError {
    fn from(value: gix::reference::head_id::Error) -> Self {
        GitError::HeadId(Box::new(value))
    }
}

impl From<gix::repository::branch_remote_tracking_ref_name::Error> for GitError {
    fn from(value: gix::repository::branch_remote_tracking_ref_name::Error) -> Self {
        GitError::BranchRemoteTracking(Box::new(value))
    }
}

/// A git repository opened through `gix`.
///
/// `Repository` is intentionally not `Sync`: like `gix::Repository` it is
/// meant to be created and used on one thread. For work on the background
/// executor, call [`Repository::spawn_status`] (which converts to a
/// thread-safe handle internally), or open a second `Repository` on the
/// worker thread with [`Repository::open`]/[`Repository::discover`].
///
/// # Examples
///
/// ```no_run
/// # fn main() -> Result<(), kestrel_git::GitError> {
/// use kestrel_git::Repository;
///
/// let repo = Repository::open("/path/to/repo")?;
/// println!("branch: {:?}", repo.branch_name());
/// # Ok(())
/// # }
/// ```
pub struct Repository {
    inner: gix::Repository,
}

impl Repository {
    /// Open the repository whose git directory is at `path`, or whose
    /// worktree root is at `path`.
    ///
    /// Unlike [`Repository::discover`], this does not walk up parent
    /// directories: pass a repository root (worktree or `.git` directory).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> Result<(), kestrel_git::GitError> {
    /// use kestrel_git::Repository;
    ///
    /// let repo = Repository::open("/path/to/repo")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn open(path: impl AsRef<Path>) -> Result<Self, GitError> {
        Ok(Repository {
            inner: gix::open(path.as_ref())?,
        })
    }

    /// Discover the repository containing `path` by walking up parent
    /// directories towards the filesystem root (like `git -C <dir>`).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> Result<(), kestrel_git::GitError> {
    /// use kestrel_git::Repository;
    ///
    /// let repo = Repository::discover("/path/to/repo/src/deep/dir")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn discover(path: impl AsRef<Path>) -> Result<Self, GitError> {
        Ok(Repository {
            inner: gix::discover(path.as_ref())?,
        })
    }

    /// The underlying `gix` repository. Crate-private: the rest of Kestrel
    /// should program against this crate's own types, not raw `gix` types.
    pub(crate) fn inner(&self) -> &gix::Repository {
        &self.inner
    }

    /// Wrap an already-open `gix` repository.
    pub(crate) fn from_gix(inner: gix::Repository) -> Self {
        Repository { inner }
    }

    /// Path of the git directory (`.git`) for this repository.
    pub fn path(&self) -> &Path {
        self.inner.path()
    }

    /// Path of the worktree root, or `None` for bare repositories.
    pub fn work_dir(&self) -> Option<&Path> {
        self.inner.workdir()
    }

    /// Whether this is a bare repository (no worktree).
    pub fn is_bare(&self) -> bool {
        self.inner.is_bare()
    }

    /// Short name of the currently checked-out branch (e.g. `"main"`).
    ///
    /// Returns `None` when HEAD is detached, or when HEAD cannot be
    /// resolved to a branch ref at all. An unborn branch (no commits yet)
    /// still reports its name.
    pub fn branch_name(&self) -> Option<String> {
        self.inner
            .head_name()
            .ok()
            .flatten()
            .map(|name| name.shorten().to_string())
    }

    /// Hex object id of the commit HEAD points at, or `None` when HEAD is
    /// unborn (no commits yet) or cannot be resolved.
    ///
    /// This is the identity callers can tag status snapshots with, in the
    /// spirit of the buffer-version tagging in `ARCHITECTURE.md`.
    pub fn head_oid(&self) -> Option<String> {
        self.inner.head_id().ok().map(|id| id.detach().to_string())
    }

    /// Ahead/behind counts of HEAD relative to its upstream tracking
    /// branch, with no cancellation.
    ///
    /// Returns `Ok(None)` when there is nothing to compare against: HEAD
    /// is detached, the branch has no upstream configured, the upstream
    /// tracking ref has not been fetched yet, or the branch is unborn.
    /// No network or fetch is performed; the locally known tracking ref
    /// is used as-is, exactly like the ahead/behind badge in `git status`.
    pub fn ahead_behind(&self) -> Result<Option<AheadBehind>, GitError> {
        self.ahead_behind_cancellable(&CancelToken::default())
    }

    /// Like [`Repository::ahead_behind`], but aborts with
    /// [`GitError::Cancelled`] when `cancel` is triggered.
    ///
    /// Safe to call from a background thread; intended to run off the main
    /// thread (see the module docs).
    pub fn ahead_behind_cancellable(
        &self,
        cancel: &CancelToken,
    ) -> Result<Option<AheadBehind>, GitError> {
        cancel.check()?;

        // The full ref name of the current branch; `None` means detached.
        let Some(head_name) = self.inner.head_name()? else {
            return Ok(None);
        };

        let tracking_name = match self
            .inner
            .branch_remote_tracking_ref_name(head_name.as_ref(), gix::remote::Direction::Fetch)
        {
            None => return Ok(None),
            Some(res) => res?,
        };

        // The upstream tip as last fetched. If the tracking ref does not
        // exist yet, there is no upstream OID to compare against.
        let upstream = match self.inner.find_reference(tracking_name.as_ref()) {
            Ok(reference) => reference.id().detach(),
            Err(_) => return Ok(None),
        };

        // Unborn HEAD (branch without commits) has nothing to count.
        let head = match self.inner.head_id() {
            Ok(id) => id.detach(),
            Err(_) => return Ok(None),
        };

        if head == upstream {
            return Ok(Some(AheadBehind {
                ahead: 0,
                behind: 0,
            }));
        }

        cancel.check()?;

        // Prune both walks at the merge base. If there is no merge base
        // (unrelated histories), fall back to counting full ancestries,
        // which is both correct and bounded by the walk itself. Genuine
        // corruption that breaks merge-base computation also surfaces as
        // a walk error below.
        let merge_base = self
            .inner
            .merge_base_octopus([head, upstream])
            .ok()
            .map(|id| id.detach());

        let ahead = self.count_commits(head, merge_base, cancel)?;
        let behind = self.count_commits(upstream, merge_base, cancel)?;

        Ok(Some(AheadBehind { ahead, behind }))
    }

    /// Count commits reachable from `tip`, optionally pruning the walk at
    /// (and excluding) `prune`.
    pub(crate) fn count_commits(
        &self,
        tip: gix::hash::ObjectId,
        prune: Option<gix::hash::ObjectId>,
        cancel: &CancelToken,
    ) -> Result<u64, GitError> {
        let platform = self.inner.rev_walk([tip]);
        let platform = match prune {
            Some(base) => platform.with_hidden([base]),
            None => platform,
        };
        let walk = platform.all().map_err(|e| GitError::Walk(format!("{e}")))?;
        let mut count: u64 = 0;
        for item in walk {
            cancel.check()?;
            item.map_err(|e| GitError::Walk(format!("{e}")))?;
            count += 1;
        }
        Ok(count)
    }
}

impl fmt::Debug for Repository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Repository")
            .field("path", &self.path())
            .field("branch", &self.branch_name())
            .finish()
    }
}

/// Convert raw git path bytes to a [`PathBuf`].
///
/// Git paths are byte strings and are not guaranteed to be valid UTF-8.
/// On Unix (including iOS) the bytes are preserved exactly via
/// `OsStringExt`; elsewhere lossy conversion is used.
pub(crate) fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Refuses when any ancestor of `work_dir.join(rel)` strictly
/// between the worktree root and the final component is a symlink
/// (issue #774; the stage/discard analogue is #718). Joining and
/// then creating/reading/removing would follow the link out of
/// the worktree. The final component is not checked (it has its
/// own per-operation semantics) and neither is `work_dir` itself,
/// which may legitimately be a symlink (macOS `/tmp`). A missing
/// ancestor is not a symlink and passes.
pub(crate) fn refuse_symlinked_parent_path(work_dir: &Path, rel: &Path) -> Result<(), GitError> {
    let components: Vec<_> = rel.components().collect();
    let mut current = work_dir.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        let std::path::Component::Normal(name) = component else {
            return Err(GitError::InvalidPath(format!(
                "refusing to follow non-normal path component in {}",
                rel.display()
            )));
        };
        current.push(name);
        if current
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(GitError::InvalidPath(format!(
                "refusing to follow symlinked parent directory in {}",
                rel.display()
            )));
        }
    }
    Ok(())
}

/// Counter making [`write_atomic`]'s sibling temp names unique within
/// the process (the pid component covers cross-process collisions).
static WRITE_ATOMIC_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Builds a unique sibling temp file name for [`write_atomic`]:
/// `.kestrel-git-tmp-<pid>-<counter>-<name>`, truncated so the whole
/// name stays within 200 bytes (issue #505). Appending a long
/// filename verbatim pushed the temp name past the 255-byte
/// `NAME_MAX`, making such worktree files unwritable; the name
/// component is purely diagnostic (pid+counter carry uniqueness).
fn atomic_temp_name(file_name: &OsString) -> String {
    let mut name = format!(
        ".kestrel-git-tmp-{}-{}-{}",
        std::process::id(),
        WRITE_ATOMIC_COUNTER.fetch_add(1, Ordering::Relaxed),
        file_name.to_string_lossy()
    );
    if name.len() > 200 {
        let mut end = 200;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

/// Atomically replaces the worktree file at `path` with `data`
/// (issue #453): writes a uniquely named sibling temp file
/// (`.kestrel-git-tmp-<pid>-<counter>-<name>`), fsyncs it, copies an
/// existing regular file's permissions onto it (Unix), renames it over
/// `path`, then fsyncs the parent directory. Readers therefore see
/// either the complete old file or the complete new file — never a
/// torn write — and a failure before the rename leaves the original
/// untouched and removes the temp file.
///
/// The parent directory must already exist. Callers must not pass a
/// symlink path they intend to write *through*: the rename replaces
/// the link itself (the discard path refuses symlinks outright).
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_atomic_with_mode(path, data, None)
}

/// Like [`write_atomic`], but the replacement file gets
/// `mode_override` permissions (Unix `0o7777` bits) instead of
/// preserving the existing destination's. The mode is applied to
/// the temp file before any content is written, so there is never
/// a window where the new bytes sit at the wrong permissions —
/// the failure mode issue #506 fixed for the preserve case, and
/// issue #757 for the snapshot-restore case, where the destination
/// at restore time carries the *checkout's* mode, not the
/// snapshot's. Off Unix the override is ignored, like every other
/// mode handling here.
pub(crate) fn write_atomic_with_mode(
    path: &Path,
    data: &[u8],
    #[allow(unused_variables)] mode_override: Option<u32>,
) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
    })?;
    #[cfg(unix)]
    let existing_mode = mode_override.map(|m| m & 0o7777).or_else(|| {
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|md| md.file_type().is_file())
            .map(|md| md.permissions().mode() & 0o7777)
    });
    let file_name = path
        .file_name()
        .map_or_else(|| OsString::from("file"), ToOwned::to_owned);
    // Create the temp file, skipping names a crashed earlier
    // process with this pid left behind (issue #586): the counter
    // restarts at 0 per process, so pid reuse after a reboot
    // replays the same names. A collision is never fatal and
    // never deletes the other file — the next counter value
    // names a fresh temp.
    const MAX_TEMP_ATTEMPTS: usize = 4096;
    let mut created: Option<(PathBuf, std::fs::File)> = None;
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let candidate = parent.join(atomic_temp_name(&file_name));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let Some((temp, mut file)) = created else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free atomic temp name",
        ));
    };
    let write_result: std::io::Result<()> = (|| {
        // Apply preserved permissions before writing content
        // (issue #506): chmodding after write+fsync briefly left the
        // new contents at the default umask mode.
        #[cfg(unix)]
        if let Some(mode) = existing_mode {
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        Ok(())
    })();
    match write_result {
        Ok(()) => {
            #[cfg(unix)]
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_error_display_and_source() {
        let cancelled = GitError::Cancelled;
        assert_eq!(cancelled.to_string(), "operation cancelled");
        assert!(std::error::Error::source(&cancelled).is_none());

        let walk = GitError::Walk("boom".to_string());
        assert!(walk.to_string().contains("boom"));
    }

    #[test]
    fn bytes_to_path_roundtrip() {
        assert_eq!(bytes_to_path(b"src/main.rs"), PathBuf::from("src/main.rs"));
        assert_eq!(bytes_to_path(b""), PathBuf::from(""));
    }

    #[cfg(unix)]
    #[test]
    fn bytes_to_path_preserves_non_utf8() {
        use std::os::unix::ffi::OsStringExt;
        let raw: &[u8] = b"bad-\xff-name.rs";
        let path = bytes_to_path(raw);
        assert_eq!(
            path.into_os_string().into_vec(),
            raw.to_vec(),
            "non-UTF-8 bytes must survive the conversion"
        );
    }

    /// Minimal unique tempdir for write_atomic tests (removed on drop).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            loop {
                let candidate = std::env::temp_dir().join(format!(
                    "kestrel-git-atomic-test-{}-{}",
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

        fn path(&self) -> &Path {
            &self.0
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn write_atomic_creates_replaces_exactly_and_leaves_no_temp() {
        let temp = TempDir::new();
        let file = temp.path().join("f.txt");
        write_atomic(&file, b"hello\r\n").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"hello\r\n");
        // A shorter overwrite replaces exactly — no trailing stale bytes.
        write_atomic(&file, b"x").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
        assert_eq!(temp.names(), ["f.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_preserves_existing_mode() {
        let temp = TempDir::new();
        let file = temp.path().join("script.sh");
        write_atomic(&file, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();
        write_atomic(&file, b"#!/bin/sh\nexit 0\n").unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
    }

    /// Issue #757: `write_atomic_with_mode` lands the override mode
    /// (not the existing destination's) on the replacement, while
    /// `None` keeps the preserve-existing behaviour.
    #[cfg(unix)]
    #[test]
    fn write_atomic_with_mode_applies_override_mode() {
        let temp = TempDir::new();
        let file = temp.path().join("data.txt");
        write_atomic(&file, b"one").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        write_atomic_with_mode(&file, b"two", Some(0o600)).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o600);

        // None preserves whatever the destination now has.
        write_atomic_with_mode(&file, b"three", None).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o600);
    }

    #[test]
    fn write_atomic_long_filename_at_name_max() {
        // Regression (issue #505): temp name overflow made 255-byte
        // filenames unwritable; the temp name is truncated to fit.
        let temp = TempDir::new();
        let name = format!("{}.txt", "a".repeat(251));
        assert_eq!(name.len(), 255);
        let file = temp.path().join(&name);
        write_atomic(&file, b"data").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"data");
        write_atomic(&file, b"x").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
        assert_eq!(temp.names(), [name]);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_skips_stale_temp_from_crashed_process() {
        // Regression (issue #586): a temp left by a process that died
        // mid-write (jetsam) blocks the write whose replayed counter
        // reaches the same name after pid reuse. The write must skip
        // to a free name instead of failing AlreadyExists, and must
        // not delete the stale file it collided with.
        let temp = TempDir::new();
        let file = temp.path().join("f.txt");
        write_atomic(&file, b"old").unwrap();
        let next = WRITE_ATOMIC_COUNTER.load(Ordering::Relaxed);
        let mut planted = Vec::new();
        for c in next..next + 8 {
            let name = format!(".kestrel-git-tmp-{}-{c}-f.txt", std::process::id());
            std::fs::write(temp.path().join(&name), b"stale").unwrap();
            planted.push(name);
        }
        write_atomic(&file, b"new content").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new content");
        for name in &planted {
            assert_eq!(
                std::fs::read(temp.path().join(name)).unwrap(),
                b"stale",
                "stale temp {name} must be left untouched"
            );
        }
    }

    #[test]
    fn write_atomic_missing_parent_errors_without_litter() {
        let temp = TempDir::new();
        let file = temp.path().join("nope/f.txt");
        assert!(write_atomic(&file, b"x").is_err());
        assert_eq!(temp.names(), Vec::<String>::new());
    }

    /// Issue #781 helper semantics: only *parent* components below
    /// the worktree root are refused — a final-component symlink
    /// and a missing ancestor both pass, a symlinked ancestor at
    /// any depth refuses.
    #[cfg(unix)]
    #[test]
    fn refuse_symlinked_parent_path_checks_only_parent_components() {
        let temp = TempDir::new();
        let root = temp.path();
        std::fs::create_dir_all(root.join("real/deep")).unwrap();
        std::os::unix::fs::symlink("real", root.join("linkdir")).unwrap();
        std::os::unix::fs::symlink("real/deep", root.join("link")).unwrap();

        // Final-component symlink: legitimate tracked content.
        assert!(refuse_symlinked_parent_path(root, Path::new("link")).is_ok());
        // Missing ancestors pass (tree replacement creates them).
        assert!(refuse_symlinked_parent_path(root, Path::new("missing/file.txt")).is_ok());
        assert!(refuse_symlinked_parent_path(root, Path::new("real/deep/file.txt")).is_ok());
        // Symlinked parent at the first and at a deeper level.
        let err = refuse_symlinked_parent_path(root, Path::new("linkdir/file.txt")).unwrap_err();
        assert!(
            matches!(err, GitError::InvalidPath(ref m) if m.contains("linkdir/file.txt")),
            "{err:?}"
        );
        assert!(
            refuse_symlinked_parent_path(root, Path::new("link/file.txt")).is_err(),
            "a symlink used as a parent component refuses even when final"
        );
        // Root-level file: no parent components at all.
        assert!(refuse_symlinked_parent_path(root, Path::new("file.txt")).is_ok());
    }

    /// A failed save (here: the parent directory rejects the temp
    /// file) must leave the original bytes intact — the property the
    /// old truncate-and-write lacked. Skipped where the test process
    /// can write anyway (e.g. running as root).
    #[cfg(unix)]
    #[test]
    fn write_atomic_failure_leaves_original_intact() {
        let temp = TempDir::new();
        let file = temp.path().join("keep.txt");
        write_atomic(&file, b"original").unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = write_atomic(&file, b"replacement");
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if result.is_ok() {
            return;
        }
        assert_eq!(std::fs::read(&file).unwrap(), b"original");
        assert_eq!(temp.names(), ["keep.txt"]);
    }
}
