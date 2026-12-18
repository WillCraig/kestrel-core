//! Parallel worktree scanning into an in-memory [`FileTree`].
//!
//! A scan walks a project directory with the `ignore` crate's parallel
//! walker, honouring `.gitignore`, `.ignore`, the global gitignore and
//! `.git/info/exclude` (subject to [`ScanOptions`]), and pruning the
//! product-level [`crate::DEFAULT_IGNORED_DIRS`]
//! directories before descending into them. The result is a tree of
//! [`FileEntry`] nodes with stable ids, sorted children and per-entry
//! size/mtime metadata.
//!
//! Id stability is the central contract: an entry that survives a rescan
//! keeps its [`EntryId`] even when it moves within the sorted order,
//! entries that disappear are removed, and new entries always receive an
//! id greater than every id issued before. Ids are never reused, so a
//! stale id held by the editor can never silently alias a different file.
//!
//! ```rust
//! use kestrel_project::scan::{scan, ScanOptions};
//! use std::path::Path;
//!
//! let root = std::env::temp_dir().join(format!("kestrel-scan-doctest-{}", std::process::id()));
//! std::fs::create_dir_all(root.join("src")).unwrap();
//! std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
//! let tree = scan(&root, &ScanOptions::default()).unwrap();
//! assert!(tree.entry_by_path(Path::new("src/main.rs")).is_some());
//! std::fs::remove_dir_all(&root).unwrap();
//! ```

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use ignore::{
    DirEntry as IgnoreDirEntry, Error as IgnoreError, ParallelVisitor, ParallelVisitorBuilder,
    WalkBuilder, WalkState,
};

use crate::DEFAULT_IGNORED_DIRS;

/// A stable identifier for a [`FileEntry`] within a [`FileTree`].
///
/// Ids start at 1; [`EntryId::INVALID`] (0) never identifies a live entry.
/// Once issued, an id is never reused for a different path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntryId(u64);

impl EntryId {
    /// The invalid id. Never assigned to an entry.
    pub const INVALID: Self = Self(0);

    /// The raw numeric id.
    pub fn get(self) -> u64 {
        self.0
    }

    /// Whether this id may identify a live entry.
    pub fn is_valid(self) -> bool {
        self.0 != 0
    }
}

impl fmt::Display for EntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The effective kind of a tree entry.
///
/// For a symlink, this is the kind of the link target when
/// [`ScanOptions::follow_links`] is set, and [`EntryKind::Symlink`]
/// otherwise; [`FileEntry::is_symlink`] records link-ness either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntryKind {
    /// A directory. Listed first among siblings.
    Directory,
    /// A symbolic link that was not followed, or not followed to a
    /// directory/file.
    Symlink,
    /// A regular file.
    File,
    /// Anything else (socket, FIFO, device, missing file type, ...).
    Other,
}

impl EntryKind {
    /// Whether this kind is a directory.
    pub fn is_dir(self) -> bool {
        matches!(self, EntryKind::Directory)
    }

    /// Whether this kind is a regular file.
    pub fn is_file(self) -> bool {
        matches!(self, EntryKind::File)
    }

    /// Whether this kind is an unfollowed symlink.
    pub fn is_symlink(self) -> bool {
        matches!(self, EntryKind::Symlink)
    }
}

/// One node of a [`FileTree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    id: EntryId,
    /// Path relative to the tree root; empty for the root itself.
    path: PathBuf,
    file_name: OsString,
    kind: EntryKind,
    is_symlink: bool,
    size: u64,
    modified: Option<SystemTime>,
    parent: Option<EntryId>,
    children: Vec<EntryId>,
}

impl FileEntry {
    /// This entry's stable id.
    pub fn id(&self) -> EntryId {
        self.id
    }

    /// Path relative to the tree root; empty for the root itself.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The final path component. For the root this is the root
    /// directory's own name, when it has one.
    pub fn file_name(&self) -> &OsStr {
        &self.file_name
    }

    /// The entry's effective kind.
    pub fn kind(&self) -> EntryKind {
        self.kind
    }

    /// Whether the entry is (or, when followed, was) a symbolic link.
    pub fn is_symlink(&self) -> bool {
        self.is_symlink
    }

    /// Size in bytes. Zero for directories; for an unfollowed symlink,
    /// the length of the link itself (lstat size).
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Last-modified time, when the filesystem reported one.
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }

    /// The parent entry's id, or `None` for the root.
    pub fn parent(&self) -> Option<EntryId> {
        self.parent
    }

    /// Child ids, sorted directories-first then by file name.
    pub fn children(&self) -> &[EntryId] {
        &self.children
    }

    /// Number of direct children.
    pub fn child_count(&self) -> usize {
        self.children.len()
    }

    /// Whether this entry is a directory.
    pub fn is_dir(&self) -> bool {
        self.kind.is_dir()
    }

    /// Whether this entry is a regular file.
    pub fn is_file(&self) -> bool {
        self.kind.is_file()
    }
}

/// A non-fatal problem found while scanning one path.
///
/// Walker-level failures (an unreadable directory, a malformed
/// `.gitignore` line, a file deleted mid-scan, ...) do not abort a scan;
/// they are collected here so the caller can surface them without losing
/// the rest of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanIssue {
    /// Tree-relative path the problem concerns, when known. Problems on
    /// paths outside the project root keep their full path.
    path: PathBuf,
    /// Human-readable description.
    message: String,
}

impl ScanIssue {
    /// Creates an issue for `path` with `message`.
    pub fn new(path: PathBuf, message: String) -> Self {
        Self { path, message }
    }

    /// Tree-relative path the problem concerns, when known.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Human-readable description.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ScanIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

/// Fatal scan failures. Non-fatal per-entry problems are [`ScanIssue`]s.
#[derive(Debug)]
pub enum ScanError {
    /// The scan/walk root does not exist.
    RootNotFound {
        /// The missing path.
        path: PathBuf,
    },
    /// The scan root exists but is not a directory.
    RootNotDirectory {
        /// The offending path.
        path: PathBuf,
    },
    /// A path given for rescanning is not a valid tree-relative path.
    InvalidPath {
        /// The offending path.
        path: PathBuf,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// A rescan targeted a path that is not (or no longer) a directory.
    NotADirectory {
        /// Tree-relative path that was targeted.
        path: PathBuf,
    },
    /// The parent of a new subtree is not present in the tree, so the
    /// subtree cannot be attached. Scan the parent first.
    ParentNotInTree {
        /// Tree-relative parent path that is missing.
        path: PathBuf,
    },
    /// An I/O failure reading the scan root.
    Io {
        /// The path that could not be read.
        path: PathBuf,
        /// The underlying I/O error.
        error: io::Error,
    },
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScanError::RootNotFound { path } => write!(f, "path not found: {}", path.display()),
            ScanError::RootNotDirectory { path } => {
                write!(f, "not a directory: {}", path.display())
            }
            ScanError::InvalidPath { path, reason } => {
                write!(f, "invalid path {}: {}", path.display(), reason)
            }
            ScanError::NotADirectory { path } => {
                write!(f, "not a directory in tree: {}", path.display())
            }
            ScanError::ParentNotInTree { path } => {
                write!(f, "parent not in tree: {}", path.display())
            }
            ScanError::Io { path, error } => {
                write!(f, "I/O error at {}: {}", path.display(), error)
            }
        }
    }
}

impl Error for ScanError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ScanError::Io { error, .. } => Some(error),
            ScanError::RootNotFound { .. }
            | ScanError::RootNotDirectory { .. }
            | ScanError::InvalidPath { .. }
            | ScanError::NotADirectory { .. }
            | ScanError::ParentNotInTree { .. } => None,
        }
    }
}

/// Options controlling a scan. See [`ScanOptions::default`] for the
/// product defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanOptions {
    /// Walker thread count passed to the `ignore` crate. `0` selects its
    /// automatic heuristic; `1` forces a single worker. Traversal always
    /// uses the parallel walker.
    pub threads: usize,
    /// Maximum depth below the walked directory (`Some(0)` yields only
    /// that directory). `None` is unbounded.
    pub max_depth: Option<usize>,
    /// Follow symbolic links to files/directories. Off by default so a
    /// hostile or careless link cannot pull the scan outside the project
    /// or into a loop. A symlink given explicitly as the scan root is
    /// always resolved.
    pub follow_links: bool,
    /// Include dotfiles/dot-directories. On by default: an editor must
    /// show `.github`, `.env` and friends (`.git` is still pruned by the
    /// default ignores). Note this also surfaces the `.gitignore` /
    /// `.ignore` files themselves.
    pub include_hidden: bool,
    /// Respect `.ignore` files.
    pub respect_ignore: bool,
    /// Respect `.gitignore` files, including nested ones.
    pub respect_gitignore: bool,
    /// Respect the global gitignore (`core.excludesFile` /
    /// `$XDG_CONFIG_HOME/git/ignore`).
    pub respect_global_gitignore: bool,
    /// Respect `.git/info/exclude`.
    pub respect_git_exclude: bool,
    /// Respect ignore files in parent directories of the walked root.
    /// Needed by single-directory rescans so an ancestor's rules still
    /// apply; note it also means a full scan of a directory nested in a
    /// larger repository inherits that repository's rules.
    pub respect_parent_ignores: bool,
    /// Only apply git-related ignore rules inside a git repository.
    /// Off by default (unlike the `ignore` crate): Kestrel opens plain
    /// folders too, and a `.gitignore` in one is still meaningful.
    pub require_git: bool,
    /// Prune [`crate::DEFAULT_IGNORED_DIRS`]
    /// directories wherever they appear, before descending into them.
    /// This product policy wins over gitignore whitelist rules.
    pub use_default_ignores: bool,
    /// Additional directory names to prune wherever they appear,
    /// in addition to the default set when `use_default_ignores` is set.
    pub ignored_dir_names: Vec<String>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            threads: 0,
            max_depth: None,
            follow_links: false,
            include_hidden: true,
            respect_ignore: true,
            respect_gitignore: true,
            respect_global_gitignore: true,
            respect_git_exclude: true,
            respect_parent_ignores: true,
            require_git: false,
            use_default_ignores: true,
            ignored_dir_names: Vec::new(),
        }
    }
}

impl ScanOptions {
    /// Directory names pruned wherever they appear under this options set.
    fn ignored_name_set(&self) -> HashSet<OsString> {
        let mut set = HashSet::new();
        if self.use_default_ignores {
            for name in DEFAULT_IGNORED_DIRS {
                set.insert(OsString::from(name));
            }
        }
        for name in &self.ignored_dir_names {
            set.insert(OsString::from(name));
        }
        set
    }
}

/// Outcome of a [`FileTree::rescan_dir`] / [`FileTree::rescan`].
///
/// Counts include the rescanned directory itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RescanReport {
    dir_path: PathBuf,
    dir_id: Option<EntryId>,
    added: usize,
    removed: usize,
    updated: usize,
    unchanged: usize,
    errors: Vec<ScanIssue>,
}

impl RescanReport {
    /// Tree-relative directory that was rescanned; empty for the root.
    pub fn dir_path(&self) -> &Path {
        &self.dir_path
    }

    /// Id of the rescanned directory after the rescan, when it exists.
    pub fn dir_id(&self) -> Option<EntryId> {
        self.dir_id
    }

    /// Entries present now that were not in the rescanned subtree before.
    pub fn added(&self) -> usize {
        self.added
    }

    /// Entries that were in the subtree before and are gone now.
    pub fn removed(&self) -> usize {
        self.removed
    }

    /// Entries present before and after whose kind, size, mtime or
    /// symlink-ness changed.
    pub fn updated(&self) -> usize {
        self.updated
    }

    /// Entries present before and after with identical metadata.
    pub fn unchanged(&self) -> usize {
        self.unchanged
    }

    /// Non-fatal problems seen during this rescan.
    pub fn errors(&self) -> &[ScanIssue] {
        &self.errors
    }
}

/// A subtree detached from the tree by a rescan: everything needed to
/// reconcile the replacement entries against what used to be there.
#[derive(Debug, Default)]
struct RemovedSubtree {
    ids: Vec<EntryId>,
    id_by_path: HashMap<PathBuf, EntryId>,
    meta_by_path: HashMap<PathBuf, OldMeta>,
    parent_id: Option<EntryId>,
}

/// What a past version of an entry looked like, for rescan accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OldMeta {
    kind: EntryKind,
    is_symlink: bool,
    size: u64,
    modified: Option<SystemTime>,
}

/// One entry found by the walker, before id assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawEntry {
    /// Tree-relative path; empty only for the synthesized walk root.
    path: PathBuf,
    kind: EntryKind,
    is_symlink: bool,
    size: u64,
    modified: Option<SystemTime>,
}

/// A scanned project: an arena of [`FileEntry`]s keyed by stable id,
/// plus a path index. The root path is stored exactly as supplied to
/// [`FileTree::scan`] (never canonicalized), and entry paths are
/// relative to it.
#[derive(Debug, Clone)]
pub struct FileTree {
    root_path: PathBuf,
    root: EntryId,
    /// Slot `id - 1`; `None` for ids of removed entries.
    entries: Vec<Option<FileEntry>>,
    by_path: HashMap<PathBuf, EntryId>,
    next_id: u64,
    errors: Vec<ScanIssue>,
}

impl FileTree {
    /// Scans `root` (a directory, or a symlink to one) in parallel.
    ///
    /// # Errors
    ///
    /// Returns [`ScanError::RootNotFound`] when `root` does not exist,
    /// [`ScanError::RootNotDirectory`] when it is not a directory, and
    /// [`ScanError::Io`] for other root metadata failures. Problems with
    /// individual entries below the root are collected in
    /// [`FileTree::errors`] instead of failing the scan.
    pub fn scan(root: &Path, options: &ScanOptions) -> Result<Self, ScanError> {
        let meta_pair = effective_dir_metadata(root).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ScanError::RootNotFound {
                    path: root.to_path_buf(),
                }
            } else {
                ScanError::Io {
                    path: root.to_path_buf(),
                    error,
                }
            }
        })?;
        let Some((root_meta, root_is_symlink)) = meta_pair else {
            return Err(ScanError::RootNotDirectory {
                path: root.to_path_buf(),
            });
        };

        let (raw, errors) = collect_walk(root, Path::new(""), options);
        let mut tree = Self::empty(root);
        tree.replace_subtree(
            Path::new(""),
            RawEntry {
                path: PathBuf::new(),
                kind: EntryKind::Directory,
                is_symlink: root_is_symlink,
                size: 0,
                modified: root_meta.modified().ok(),
            },
            raw,
            errors,
        );
        Ok(tree)
    }

    /// An empty tree containing only a placeholder root entry for
    /// `root` (assumed to be a directory). Prefer [`FileTree::scan`];
    /// this exists so callers can build a tree up with
    /// [`FileTree::rescan_dir`] calls.
    pub fn empty(root: &Path) -> Self {
        let modified = fs::symlink_metadata(root).and_then(|md| md.modified()).ok();
        let root_id = EntryId(1);
        let entry = FileEntry {
            id: root_id,
            path: PathBuf::new(),
            file_name: root
                .file_name()
                .map_or_else(|| root.as_os_str().to_owned(), OsStr::to_owned),
            kind: EntryKind::Directory,
            is_symlink: false,
            size: 0,
            modified,
            parent: None,
            children: Vec::new(),
        };
        Self {
            root_path: root.to_path_buf(),
            root: root_id,
            entries: vec![Some(entry)],
            by_path: HashMap::from([(PathBuf::new(), root_id)]),
            next_id: 2,
            errors: Vec::new(),
        }
    }

    /// The root path exactly as supplied to [`FileTree::scan`].
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    /// The root entry's id.
    pub fn root_id(&self) -> EntryId {
        self.root
    }

    /// The root entry, when present.
    pub fn root_entry(&self) -> Option<&FileEntry> {
        self.get(self.root)
    }

    /// Non-fatal problems from the most recent scan of each subtree.
    pub fn errors(&self) -> &[ScanIssue] {
        &self.errors
    }

    /// Looks up an entry by stable id. Removed or never-issued ids
    /// return `None`.
    pub fn get(&self, id: EntryId) -> Option<&FileEntry> {
        slot_index(id)
            .and_then(|idx| self.entries.get(idx))
            .and_then(Option::as_ref)
    }

    fn get_mut(&mut self, id: EntryId) -> Option<&mut FileEntry> {
        slot_index(id)
            .and_then(move |idx| self.entries.get_mut(idx))
            .and_then(Option::as_mut)
    }

    /// Looks up an entry by tree-relative path (`""` and `"."` denote
    /// the root). Absolute paths and paths escaping the root via `..`
    /// never match.
    pub fn entry_by_path(&self, path: &Path) -> Option<&FileEntry> {
        self.id_by_path(path).and_then(|id| self.get(id))
    }

    /// Looks up the id for a tree-relative path. See
    /// [`FileTree::entry_by_path`].
    pub fn id_by_path(&self, path: &Path) -> Option<EntryId> {
        let normalized = normalize_lookup_path(path)?;
        self.by_path.get(&normalized).copied()
    }

    /// Whether a tree-relative path is present. See
    /// [`FileTree::entry_by_path`] for the accepted forms.
    pub fn contains_path(&self, path: &Path) -> bool {
        self.id_by_path(path).is_some()
    }

    /// Direct children of `id` in stored (sorted) order; empty when the
    /// id is unknown or the entry has no children.
    pub fn children(&self, id: EntryId) -> &[EntryId] {
        self.get(id).map_or(&[], FileEntry::children)
    }

    /// The parent of `id`, when known.
    pub fn parent(&self, id: EntryId) -> Option<EntryId> {
        self.get(id).and_then(FileEntry::parent)
    }

    /// Tree-relative path of `id`, when known.
    pub fn path(&self, id: EntryId) -> Option<&Path> {
        self.get(id).map(FileEntry::path)
    }

    /// Every live entry, in id order.
    pub fn entries(&self) -> impl Iterator<Item = &FileEntry> {
        self.entries.iter().filter_map(Option::as_ref)
    }

    /// Every live entry, in id order. Alias of [`FileTree::entries`].
    pub fn iter(&self) -> impl Iterator<Item = &FileEntry> {
        self.entries()
    }

    /// Number of live entries, including the root. A tree always
    /// contains its root, so it is never empty in the `len == 0` sense.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.by_path.len()
    }

    /// Number of live entries whose effective kind is a regular file.
    pub fn file_count(&self) -> usize {
        self.entries().filter(|e| e.is_file()).count()
    }

    /// Number of live entries whose effective kind is a directory,
    /// including the root.
    pub fn directory_count(&self) -> usize {
        self.entries().filter(|e| e.is_dir()).count()
    }

    /// Ids of all descendants of `id` (excluding `id` itself) in
    /// depth-first pre-order following the sorted children order.
    /// Empty for unknown ids and leaves.
    pub fn descendants(&self, id: EntryId) -> Vec<EntryId> {
        if self.get(id).is_none() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut stack: Vec<EntryId> = self.children(id).iter().rev().copied().collect();
        while let Some(current) = stack.pop() {
            out.push(current);
            stack.extend(self.children(current).iter().rev().copied());
        }
        out
    }

    /// Rescans the whole tree, preserving ids of surviving paths.
    ///
    /// # Errors
    ///
    /// As [`FileTree::scan`] for a missing/non-directory root.
    pub fn rescan(&mut self, options: &ScanOptions) -> Result<RescanReport, ScanError> {
        self.rescan_dir(Path::new(""), options)
    }

    /// Incrementally rescans one directory: re-walks only
    /// `relative_dir` (tree-relative; `""`/`"."` mean the root) and
    /// reconciles that subtree in place. Entries outside it are
    /// untouched and keep their ids; surviving entries inside keep
    /// theirs; removed entries are dropped without their ids ever being
    /// reused.
    ///
    /// If `relative_dir` no longer exists on disk, its subtree is
    /// removed and reported (it is not an error), unless the path was
    /// never in the tree.
    ///
    /// # Errors
    ///
    /// [`ScanError::InvalidPath`] for absolute paths or `..` escapes,
    /// [`ScanError::NotADirectory`] when the target is present in the
    /// tree as a non-directory or exists on disk as a non-directory,
    /// [`ScanError::ParentNotInTree`] when attaching a previously
    /// unknown directory whose parent is not in the tree, and
    /// [`ScanError::RootNotFound`] when the target is missing on disk
    /// and was never in the tree.
    pub fn rescan_dir(
        &mut self,
        relative_dir: &Path,
        options: &ScanOptions,
    ) -> Result<RescanReport, ScanError> {
        let rel_dir = normalize_relative_path(relative_dir)?;
        let absolute = self.root_path.join(&rel_dir);
        let existing_id = self.by_path.get(&rel_dir).copied();
        if let Some(id) = existing_id {
            if self.get(id).is_none_or(|e| !e.is_dir() && !e.is_symlink()) {
                return Err(ScanError::NotADirectory {
                    path: rel_dir.clone(),
                });
            }
        }

        let (meta, is_symlink) = match effective_dir_metadata(&absolute) {
            Ok(Some(pair)) => pair,
            Ok(None) => {
                return Err(ScanError::NotADirectory { path: rel_dir });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if rel_dir.as_os_str().is_empty() {
                    return Err(ScanError::RootNotFound { path: absolute });
                }
                if existing_id.is_some() {
                    return Ok(self.remove_subtree(&rel_dir));
                }
                return Err(ScanError::RootNotFound { path: absolute });
            }
            Err(error) => {
                return Err(ScanError::Io {
                    path: absolute,
                    error,
                });
            }
        };

        if !rel_dir.as_os_str().is_empty() && existing_id.is_none() {
            let parent = rel_dir.parent().unwrap_or_else(|| Path::new(""));
            if !self.by_path.contains_key(parent) {
                return Err(ScanError::ParentNotInTree {
                    path: parent.to_path_buf(),
                });
            }
        }

        let (raw, errors) = collect_walk(&absolute, &rel_dir, options);
        Ok(self.replace_subtree(
            &rel_dir,
            RawEntry {
                path: rel_dir.clone(),
                kind: EntryKind::Directory,
                is_symlink,
                size: 0,
                modified: meta.modified().ok(),
            },
            raw,
            errors,
        ))
    }

    fn allocate_id(&mut self) -> EntryId {
        let id = EntryId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    fn ensure_slot(&mut self, id: EntryId) {
        if let Some(idx) = slot_index(id) {
            if self.entries.len() <= idx {
                self.entries.resize_with(idx + 1, || None);
            }
        }
    }

    fn sort_children_of(&mut self, id: EntryId) {
        let Some(idx) = slot_index(id) else {
            return;
        };
        let Some(children) = self
            .entries
            .get_mut(idx)
            .and_then(Option::as_mut)
            .map(|entry| std::mem::take(&mut entry.children))
        else {
            return;
        };
        let mut sorted = children;
        sorted.sort_by(|a, b| {
            let (ea, eb) = (self.get(*a), self.get(*b));
            match (ea, eb) {
                (Some(ea), Some(eb)) => entry_order(ea, eb),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => a.cmp(b),
            }
        });
        if let Some(entry) = self.entries.get_mut(idx).and_then(Option::as_mut) {
            entry.children = sorted;
        }
    }

    /// Removes the subtree at `rel_dir` from the arena and path index,
    /// returning what was there for rescan reconciliation. The returned
    /// id-by-path map is discarded by callers that only remove.
    fn snapshot_and_remove_subtree(&mut self, rel_dir: &Path) -> RemovedSubtree {
        let Some(&root_id) = self.by_path.get(rel_dir) else {
            return RemovedSubtree::default();
        };
        let parent_id = self.parent(root_id);
        let mut subtree = vec![root_id];
        let mut stack = self.children(root_id).to_vec();
        while let Some(id) = stack.pop() {
            subtree.push(id);
            stack.extend(self.children(id).iter().copied());
        }

        let mut old_map = HashMap::with_capacity(subtree.len());
        let mut old_meta = HashMap::with_capacity(subtree.len());
        for &id in &subtree {
            if let Some(entry) = self.get(id) {
                old_map.insert(entry.path().to_path_buf(), id);
                old_meta.insert(
                    entry.path().to_path_buf(),
                    OldMeta {
                        kind: entry.kind(),
                        is_symlink: entry.is_symlink(),
                        size: entry.size(),
                        modified: entry.modified(),
                    },
                );
            }
        }
        for &id in &subtree {
            if let Some(idx) = slot_index(id) {
                if let Some(slot) = self.entries.get_mut(idx) {
                    *slot = None;
                }
            }
        }
        for path in old_map.keys() {
            self.by_path.remove(path);
        }
        if let Some(pid) = parent_id {
            if let Some(parent) = self.get_mut(pid) {
                parent.children.retain(|child| *child != root_id);
            }
        }
        RemovedSubtree {
            ids: subtree,
            id_by_path: old_map,
            meta_by_path: old_meta,
            parent_id,
        }
    }

    fn remove_subtree(&mut self, rel_dir: &Path) -> RescanReport {
        let removed = self.snapshot_and_remove_subtree(rel_dir);
        if let Some(pid) = removed.parent_id {
            self.sort_children_of(pid);
        }
        self.errors.retain(|issue| !is_under(issue.path(), rel_dir));
        RescanReport {
            dir_path: rel_dir.to_path_buf(),
            dir_id: None,
            added: 0,
            removed: removed.ids.len(),
            updated: 0,
            unchanged: 0,
            errors: Vec::new(),
        }
    }

    /// Replaces the subtree at `rel_dir` with `subtree_root` + `raw`
    /// (unsorted), preserving ids by path where possible.
    fn replace_subtree(
        &mut self,
        rel_dir: &Path,
        subtree_root: RawEntry,
        mut raw: Vec<RawEntry>,
        walk_errors: Vec<ScanIssue>,
    ) -> RescanReport {
        raw.push(subtree_root);
        raw.sort_by(|a, b| a.path.cmp(&b.path));
        raw.dedup_by(|a, b| a.path == b.path);

        let removed = self.snapshot_and_remove_subtree(rel_dir);
        let RemovedSubtree {
            ids: old_ids,
            id_by_path: old_map,
            meta_by_path: old_meta,
            parent_id,
        } = removed;
        let old_paths: HashSet<PathBuf> = old_map.keys().cloned().collect();

        let mut reused: HashSet<EntryId> = HashSet::new();
        let mut new_paths: HashSet<PathBuf> = HashSet::new();
        let mut new_ids: Vec<EntryId> = Vec::new();
        let mut added = 0usize;
        let mut updated = 0usize;
        let mut unchanged = 0usize;
        let mut orphan_issues: Vec<ScanIssue> = Vec::new();

        for entry in raw {
            let parent_id = match entry.path.parent() {
                Some(parent_path) => match self.by_path.get(parent_path) {
                    Some(&pid) => Some(pid),
                    None => {
                        orphan_issues.push(ScanIssue::new(
                            entry.path.clone(),
                            "parent directory is not in the tree; entry skipped".to_owned(),
                        ));
                        continue;
                    }
                },
                None => None,
            };

            let id = match old_map.get(&entry.path) {
                Some(&old_id) if !reused.contains(&old_id) => {
                    reused.insert(old_id);
                    old_id
                }
                _ => self.allocate_id(),
            };

            match old_meta.get(&entry.path) {
                Some(old) => {
                    let meta = OldMeta {
                        kind: entry.kind,
                        is_symlink: entry.is_symlink,
                        size: entry.size,
                        modified: entry.modified,
                    };
                    if *old == meta {
                        unchanged += 1;
                    } else {
                        updated += 1;
                    }
                }
                None => added += 1,
            }

            let file_name = entry.path.file_name().map_or_else(
                || {
                    self.root_path
                        .file_name()
                        .map_or_else(|| self.root_path.as_os_str().to_owned(), OsStr::to_owned)
                },
                OsStr::to_owned,
            );
            let node = FileEntry {
                id,
                path: entry.path.clone(),
                file_name,
                kind: entry.kind,
                is_symlink: entry.is_symlink,
                size: entry.size,
                modified: entry.modified,
                parent: parent_id,
                children: Vec::new(),
            };
            self.ensure_slot(id);
            if let Some(idx) = slot_index(id) {
                if let Some(slot) = self.entries.get_mut(idx) {
                    *slot = Some(node);
                }
            }
            self.by_path.insert(entry.path.clone(), id);
            new_paths.insert(entry.path.clone());
            new_ids.push(id);
            if let Some(pid) = parent_id {
                if let Some(parent) = self.get_mut(pid) {
                    parent.children.push(id);
                }
            }
        }

        for &id in &new_ids {
            self.sort_children_of(id);
        }
        if let Some(pid) = parent_id {
            self.sort_children_of(pid);
        }

        let mut all_issues = walk_errors;
        all_issues.extend(orphan_issues);
        self.errors.retain(|issue| !is_under(issue.path(), rel_dir));
        self.errors.extend(all_issues.iter().cloned());

        let survived = old_paths.intersection(&new_paths).count();
        RescanReport {
            dir_path: rel_dir.to_path_buf(),
            dir_id: self.by_path.get(rel_dir).copied(),
            added,
            removed: old_ids.len().saturating_sub(survived),
            updated,
            unchanged,
            errors: all_issues,
        }
    }
}

/// Scans `root` into a fresh [`FileTree`]. Equivalent to
/// [`FileTree::scan`].
///
/// # Errors
///
/// See [`FileTree::scan`].
pub fn scan(root: &Path, options: &ScanOptions) -> Result<FileTree, ScanError> {
    FileTree::scan(root, options)
}

fn slot_index(id: EntryId) -> Option<usize> {
    id.get()
        .checked_sub(1)
        .and_then(|index| usize::try_from(index).ok())
}

/// Sibling order: directories first (by effective kind), then
/// symlinks, files and others; by file name within a kind.
fn entry_order(a: &FileEntry, b: &FileEntry) -> Ordering {
    kind_rank(a.kind())
        .cmp(&kind_rank(b.kind()))
        .then_with(|| a.file_name().cmp(b.file_name()))
}

fn kind_rank(kind: EntryKind) -> u8 {
    match kind {
        EntryKind::Directory => 0,
        EntryKind::Symlink => 1,
        EntryKind::File => 2,
        EntryKind::Other => 3,
    }
}

fn is_under(path: &Path, base: &Path) -> bool {
    path.starts_with(base)
}

/// Normalizes a rescan target to a clean tree-relative path, rejecting
/// absolute paths and `..` escapes.
fn normalize_relative_path(path: &Path) -> Result<PathBuf, ScanError> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(ScanError::InvalidPath {
                    path: path.to_path_buf(),
                    reason: "\"..\" would escape the tree root",
                });
            }
            Component::RootDir => {
                return Err(ScanError::InvalidPath {
                    path: path.to_path_buf(),
                    reason: "absolute paths are not tree-relative",
                });
            }
            Component::Prefix(_) => {
                return Err(ScanError::InvalidPath {
                    path: path.to_path_buf(),
                    reason: "absolute paths are not tree-relative",
                });
            }
        }
    }
    Ok(out)
}

/// Like [`normalize_relative_path`] but for lookups: `None` instead of
/// an error for paths that cannot be in the tree.
fn normalize_lookup_path(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Metadata for `path` when it is (effectively) a directory: the lstat
/// metadata for a plain directory, the followed metadata for a symlink
/// to a directory. Returns `(metadata, is_symlink)`.
fn effective_dir_metadata(path: &Path) -> io::Result<Option<(Metadata, bool)>> {
    let meta = fs::symlink_metadata(path)?;
    let is_symlink = meta.file_type().is_symlink();
    if meta.is_dir() {
        return Ok(Some((meta, is_symlink)));
    }
    if is_symlink {
        let followed = fs::metadata(path)?;
        if followed.is_dir() {
            return Ok(Some((followed, true)));
        }
    }
    Ok(None)
}

/// Resolves a symlinked walk root so the walker descends into it;
/// other roots are used as given.
fn resolve_walk_root(path: &Path) -> PathBuf {
    if fs::symlink_metadata(path).is_ok_and(|md| md.file_type().is_symlink()) {
        if let Ok(canonical) = fs::canonicalize(path) {
            return canonical;
        }
    }
    path.to_path_buf()
}

fn kind_of(entry: &IgnoreDirEntry, md: Option<&Metadata>) -> EntryKind {
    if let Some(ft) = entry.file_type() {
        if ft.is_dir() {
            return EntryKind::Directory;
        }
        if ft.is_file() {
            return EntryKind::File;
        }
        if ft.is_symlink() {
            return EntryKind::Symlink;
        }
        return EntryKind::Other;
    }
    match md {
        Some(md) if md.is_dir() => EntryKind::Directory,
        Some(md) if md.is_file() => EntryKind::File,
        _ => EntryKind::Other,
    }
}

fn ignore_error_path(error: &IgnoreError) -> Option<PathBuf> {
    match error {
        IgnoreError::WithPath { path, .. } => Some(path.clone()),
        IgnoreError::Loop { child, .. } => Some(child.clone()),
        IgnoreError::WithLineNumber { err, .. } | IgnoreError::WithDepth { err, .. } => {
            ignore_error_path(err)
        }
        IgnoreError::Partial(errors) => errors.iter().find_map(ignore_error_path),
        IgnoreError::Io(_)
        | IgnoreError::Glob { .. }
        | IgnoreError::UnrecognizedFileType(_)
        | IgnoreError::InvalidDefinition => None,
    }
}

struct CollectData {
    raw: Vec<RawEntry>,
    issues: Vec<ScanIssue>,
}

fn lock_collect(data: &Mutex<CollectData>) -> MutexGuard<'_, CollectData> {
    data.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Per-thread parallel-walk visitor. Entries accumulate locally (no
/// locking on the hot path) and merge into the shared sink on drop.
struct Collector {
    shared: Arc<Mutex<CollectData>>,
    strip_base: PathBuf,
    /// Tree-relative path of the walked root, prepended to every
    /// walked entry so paths stay project-relative during a
    /// single-directory rescan.
    prefix: PathBuf,
    ignored_names: Arc<HashSet<OsString>>,
    prune_default_dirs: bool,
    local_raw: Vec<RawEntry>,
    local_issues: Vec<ScanIssue>,
}

impl Collector {
    fn project_rel(&self, full: &Path) -> PathBuf {
        match full.strip_prefix(&self.strip_base) {
            Ok(rel) => join_prefix(&self.prefix, rel),
            Err(_) => full.to_path_buf(),
        }
    }
}

fn join_prefix(prefix: &Path, rel: &Path) -> PathBuf {
    if prefix.as_os_str().is_empty() {
        rel.to_path_buf()
    } else if rel.as_os_str().is_empty() {
        prefix.to_path_buf()
    } else {
        prefix.join(rel)
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        let mut data = lock_collect(&self.shared);
        data.raw.append(&mut self.local_raw);
        data.issues.append(&mut self.local_issues);
    }
}

impl ParallelVisitor for Collector {
    fn visit(&mut self, result: Result<IgnoreDirEntry, IgnoreError>) -> WalkState {
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                let path = ignore_error_path(&error)
                    .map_or_else(|| self.prefix.clone(), |p| self.project_rel(&p));
                self.local_issues
                    .push(ScanIssue::new(path, error.to_string()));
                return WalkState::Continue;
            }
        };
        if entry.is_stdin() {
            return WalkState::Continue;
        }
        let rel_to_walk = match entry.path().strip_prefix(&self.strip_base) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => {
                self.local_issues.push(ScanIssue::new(
                    entry.path().to_path_buf(),
                    "entry outside the walked root; skipped".to_owned(),
                ));
                return WalkState::Continue;
            }
        };
        let rel_path = join_prefix(&self.prefix, &rel_to_walk);
        if let Some(error) = entry.error() {
            self.local_issues
                .push(ScanIssue::new(rel_path.clone(), error.to_string()));
        }
        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        if self.prune_default_dirs
            && entry.depth() > 0
            && is_dir
            && self.ignored_names.contains(entry.file_name())
        {
            return WalkState::Skip;
        }
        if rel_to_walk.as_os_str().is_empty() {
            // The walk root itself; its metadata comes from the caller.
            return WalkState::Continue;
        }

        let md = match entry.metadata() {
            Ok(md) => Some(md),
            Err(error) => {
                self.local_issues
                    .push(ScanIssue::new(rel_path.clone(), error.to_string()));
                None
            }
        };
        let kind = kind_of(&entry, md.as_ref());
        self.local_raw.push(RawEntry {
            size: if kind == EntryKind::Directory {
                0
            } else {
                md.as_ref().map_or(0, Metadata::len)
            },
            modified: md.and_then(|md| md.modified().ok()),
            path: rel_path,
            kind,
            is_symlink: entry.path_is_symlink(),
        });
        WalkState::Continue
    }
}

struct CollectorBuilder {
    shared: Arc<Mutex<CollectData>>,
    strip_base: PathBuf,
    prefix: PathBuf,
    ignored_names: Arc<HashSet<OsString>>,
    prune_default_dirs: bool,
}

impl<'s> ParallelVisitorBuilder<'s> for CollectorBuilder {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(Collector {
            shared: Arc::clone(&self.shared),
            strip_base: self.strip_base.clone(),
            prefix: self.prefix.clone(),
            ignored_names: Arc::clone(&self.ignored_names),
            prune_default_dirs: self.prune_default_dirs,
            local_raw: Vec::new(),
            local_issues: Vec::new(),
        })
    }
}

/// Walks `walk_root` (excluding the root entry itself) honoring
/// `options`. Entry paths are made relative to the project root:
/// `prefix` is the walked root's tree-relative path (`""` for a full
/// scan), prepended to each entry's path relative to the (possibly
/// symlink-resolved) walk root.
fn collect_walk(
    walk_root: &Path,
    prefix: &Path,
    options: &ScanOptions,
) -> (Vec<RawEntry>, Vec<ScanIssue>) {
    let strip_base = resolve_walk_root(walk_root);
    let ignored_names = Arc::new(options.ignored_name_set());
    let prune_default_dirs = !ignored_names.is_empty();

    let mut builder = WalkBuilder::new(&strip_base);
    builder
        .threads(options.threads)
        .max_depth(options.max_depth)
        .follow_links(options.follow_links)
        .hidden(!options.include_hidden)
        .parents(options.respect_parent_ignores)
        .ignore(options.respect_ignore)
        .git_ignore(options.respect_gitignore)
        .git_global(options.respect_global_gitignore)
        .git_exclude(options.respect_git_exclude)
        .require_git(options.require_git);
    if prune_default_dirs {
        // `filter_entry` also applies in parallel mode: a filtered-out
        // directory is never yielded or descended into, which prunes
        // huge build trees before any per-entry work happens in them.
        let names = Arc::clone(&ignored_names);
        builder.filter_entry(move |entry: &IgnoreDirEntry| {
            !(entry.file_type().is_some_and(|ft| ft.is_dir()) && names.contains(entry.file_name()))
        });
    }

    let shared = Arc::new(Mutex::new(CollectData {
        raw: Vec::new(),
        issues: Vec::new(),
    }));
    let mut collector_builder = CollectorBuilder {
        shared: Arc::clone(&shared),
        strip_base,
        prefix: prefix.to_path_buf(),
        ignored_names,
        prune_default_dirs,
    };
    builder.build_parallel().visit(&mut collector_builder);

    let mut data = lock_collect(&shared);
    (
        std::mem::take(&mut data.raw),
        std::mem::take(&mut data.issues),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A unique temp-dir fixture tree, removed on drop.
    struct TempTree {
        root: PathBuf,
    }

    impl TempTree {
        fn new(tag: &str) -> Self {
            let n = TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "kestrel-scan-test-{}-{tag}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn root(&self) -> &Path {
            &self.root
        }

        fn write(&self, rel: &str, contents: &str) {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, contents).unwrap();
        }

        fn write_bytes(&self, rel: &Path, contents: &[u8]) {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, contents).unwrap();
        }

        fn mkdir(&self, rel: &str) {
            fs::create_dir_all(self.root.join(rel)).unwrap();
        }

        fn remove(&self, rel: &str) {
            let path = self.root.join(rel);
            if path.is_dir() && !path.is_symlink() {
                fs::remove_dir_all(&path).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// Deterministic options for fixtures: machine-global gitignore and
    /// ancestors of the temp dir must not leak into expectations.
    fn test_options() -> ScanOptions {
        ScanOptions {
            respect_global_gitignore: false,
            respect_parent_ignores: false,
            ..ScanOptions::default()
        }
    }

    fn child_names(tree: &FileTree, id: EntryId) -> Vec<String> {
        tree.children(id)
            .iter()
            .map(|child| {
                tree.get(*child)
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// The tree invariants every scan/rescan must preserve: parent and
    /// children agree, children are sorted and duplicate-free, ids are
    /// unique and valid, and the path index round-trips.
    fn assert_tree_invariants(tree: &FileTree) {
        let root = tree.root_entry().expect("root entry exists");
        assert_eq!(root.path(), Path::new(""));
        assert_eq!(root.parent(), None);

        let mut ids: HashSet<EntryId> = HashSet::new();
        for entry in tree.entries() {
            assert!(entry.id().is_valid(), "live entry has invalid id");
            assert!(ids.insert(entry.id()), "duplicate id {:?}", entry.id());
            assert_eq!(
                tree.id_by_path(entry.path()),
                Some(entry.id()),
                "path index round-trip for {:?}",
                entry.path()
            );
            assert_eq!(tree.get(entry.id()), Some(entry));

            if let Some(parent_id) = entry.parent() {
                let parent = tree.get(parent_id).expect("parent exists");
                assert!(
                    parent.children().contains(&entry.id()),
                    "parent {:?} lists child {:?}",
                    parent.path(),
                    entry.path()
                );
                assert_eq!(entry.path().parent(), Some(parent.path()));
            }

            let mut previous: Option<&FileEntry> = None;
            let mut seen: HashSet<EntryId> = HashSet::new();
            for child_id in entry.children() {
                assert!(seen.insert(*child_id), "duplicate child");
                let child = tree.get(*child_id).expect("child exists");
                assert_eq!(child.parent(), Some(entry.id()));
                if let Some(prev) = previous {
                    assert_eq!(
                        entry_order(prev, child),
                        Ordering::Less,
                        "children of {:?} sorted: {:?} before {:?}",
                        entry.path(),
                        prev.file_name(),
                        child.file_name()
                    );
                }
                previous = Some(child);
            }
        }
        assert_eq!(ids.len(), tree.len(), "entry count matches id set");
    }

    #[test]
    fn scans_nested_tree_with_sorted_children_and_metadata() {
        let fixture = TempTree::new("basic");
        fixture.write("src/main.rs", "fn main() {}\n");
        fixture.write("src/lib.rs", "pub fn x() {}\n");
        fixture.write("README.md", "# hi\n");
        fixture.write("assets/logo.bin", "PNG");
        fixture.mkdir("src/empty");

        let tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        assert_tree_invariants(&tree);
        assert_eq!(tree.root_path(), fixture.root());

        // Directories first (assets, src), then files (README.md).
        assert_eq!(
            child_names(&tree, tree.root_id()),
            vec!["assets", "src", "README.md"]
        );
        let src = tree.entry_by_path(Path::new("src")).unwrap();
        assert_eq!(
            child_names(&tree, src.id()),
            vec!["empty", "lib.rs", "main.rs"]
        );

        let main = tree.entry_by_path(Path::new("src/main.rs")).unwrap();
        assert_eq!(main.kind(), EntryKind::File);
        assert_eq!(main.size(), "fn main() {}\n".len() as u64);
        assert!(main.modified().is_some());
        assert!(!main.is_symlink());
        assert_eq!(main.parent(), Some(src.id()));

        let empty = tree.entry_by_path(Path::new("src/empty")).unwrap();
        assert!(empty.is_dir());
        assert_eq!(empty.size(), 0);
        assert!(empty.children().is_empty());

        assert!(tree.entry_by_path(Path::new("./src/main.rs")).is_some());
        assert_eq!(tree.entry_by_path(Path::new(".")), tree.root_entry());
        assert_eq!(tree.entry_by_path(Path::new("")), tree.root_entry());
        assert!(tree.entry_by_path(Path::new("src/nope.rs")).is_none());
        assert!(tree.entry_by_path(Path::new("../outside.rs")).is_none());
        assert!(tree.entry_by_path(Path::new("/etc/hosts")).is_none());
        assert_eq!(tree.file_count(), 4);
        // assets, src, src/empty, plus the root itself.
        assert_eq!(tree.directory_count(), 4);
    }

    #[test]
    fn honours_root_gitignore_and_dot_ignore_with_negation() {
        let fixture = TempTree::new("root-ignore");
        fixture.write(".gitignore", "*.log\nbuild/\n!important.log\n");
        fixture.write(".ignore", "secret.txt\n");
        fixture.write("app.log", "log");
        fixture.write("important.log", "keep me");
        fixture.write("secret.txt", "nope");
        fixture.write("build/out.bin", "nope");
        fixture.write("keep.rs", "fn main() {}");

        let tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        assert_tree_invariants(&tree);
        assert!(tree.entry_by_path(Path::new("keep.rs")).is_some());
        assert!(
            tree.entry_by_path(Path::new("important.log")).is_some(),
            "negated *.log file survives"
        );
        assert!(tree.entry_by_path(Path::new("app.log")).is_none());
        assert!(tree.entry_by_path(Path::new("secret.txt")).is_none());
        assert!(tree.entry_by_path(Path::new("build")).is_none());
        assert!(tree.entry_by_path(Path::new("build/out.bin")).is_none());
    }

    #[test]
    fn honours_nested_gitignores() {
        let fixture = TempTree::new("nested-ignore");
        fixture.write(".gitignore", "*.tmp\n");
        fixture.write("top.tmp", "nope");
        fixture.write("sub/.gitignore", "gen.rs\n!y.tmp\n");
        fixture.write("sub/gen.rs", "nope");
        fixture.write("sub/keep.rs", "ok");
        fixture.write("sub/y.tmp", "negated by sub");
        fixture.write("sub/z.tmp", "nope");
        fixture.write("other/gen.rs", "ok elsewhere");

        let tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        assert_tree_invariants(&tree);
        assert!(tree.entry_by_path(Path::new("top.tmp")).is_none());
        assert!(tree.entry_by_path(Path::new("sub/gen.rs")).is_none());
        assert!(tree.entry_by_path(Path::new("sub/z.tmp")).is_none());
        assert!(tree.entry_by_path(Path::new("sub/keep.rs")).is_some());
        assert!(
            tree.entry_by_path(Path::new("sub/y.tmp")).is_some(),
            "nested negation overrides the root *.tmp rule"
        );
        assert!(tree.entry_by_path(Path::new("other/gen.rs")).is_some());
    }

    #[test]
    fn parent_gitignore_applies_to_single_directory_rescan() {
        let fixture = TempTree::new("rescan-parent-ignore");
        fixture.write(".gitignore", "*.log\n");
        fixture.write("src/main.rs", "fn main() {}");

        let mut options = test_options();
        options.respect_parent_ignores = true;
        let mut tree = FileTree::scan(fixture.root(), &options).unwrap();

        fixture.write("src/debug.log", "noise");
        fixture.write("src/extra.rs", "ok");
        let report = tree.rescan_dir(Path::new("src"), &options).unwrap();
        assert!(report.errors().is_empty(), "errors: {:?}", report.errors());
        assert!(tree.entry_by_path(Path::new("src/debug.log")).is_none());
        assert!(tree.entry_by_path(Path::new("src/extra.rs")).is_some());
        assert_tree_invariants(&tree);
    }

    #[test]
    fn default_ignored_dirs_are_pruned_and_configurable() {
        let fixture = TempTree::new("default-ignored");
        fixture.write("node_modules/pkg/index.js", "nope");
        fixture.write("target/debug/app", "nope");
        fixture.write(".git/config", "nope");
        fixture.write("__pycache__/x.pyc", "nope");
        fixture.write("vendor/lib.rs", "custom ignored");
        fixture.write("src/main.rs", "fn main() {}");
        // A *file* named like a default-ignored dir is not a directory
        // and must survive.
        fixture.write("src/target", "just a file");

        let mut options = test_options();
        options.ignored_dir_names = vec!["vendor".to_owned()];
        let tree = FileTree::scan(fixture.root(), &options).unwrap();
        assert_tree_invariants(&tree);
        for gone in ["node_modules", "target", ".git", "__pycache__", "vendor"] {
            assert!(
                tree.entry_by_path(Path::new(gone)).is_none(),
                "{gone} pruned"
            );
        }
        assert!(tree.entry_by_path(Path::new("src/main.rs")).is_some());
        assert!(tree.entry_by_path(Path::new("src/target")).is_some());

        let mut with_defaults = test_options();
        with_defaults.use_default_ignores = false;
        let tree = FileTree::scan(fixture.root(), &with_defaults).unwrap();
        assert!(tree
            .entry_by_path(Path::new("node_modules/pkg/index.js"))
            .is_some());
        assert!(tree.entry_by_path(Path::new("target/debug/app")).is_some());
    }

    #[test]
    fn hidden_files_included_by_default_and_excluded_on_request() {
        let fixture = TempTree::new("hidden");
        fixture.write(".env", "SECRET=1");
        fixture.write(".github/workflows/ci.yml", "ci");
        fixture.write("src/main.rs", "fn main() {}");

        let tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        assert!(tree.entry_by_path(Path::new(".env")).is_some());
        assert!(tree
            .entry_by_path(Path::new(".github/workflows/ci.yml"))
            .is_some());

        let mut options = test_options();
        options.include_hidden = false;
        let tree = FileTree::scan(fixture.root(), &options).unwrap();
        assert!(tree.entry_by_path(Path::new(".env")).is_none());
        assert!(tree
            .entry_by_path(Path::new(".github/workflows/ci.yml"))
            .is_none());
        assert!(tree.entry_by_path(Path::new("src/main.rs")).is_some());
    }

    #[test]
    fn respects_gitignore_even_without_a_git_repository_by_default() {
        let fixture = TempTree::new("no-git");
        fixture.write(".gitignore", "ignored.rs\n");
        fixture.write("ignored.rs", "nope");
        fixture.write("kept.rs", "ok");
        assert!(!fixture.root().join(".git").exists());

        let tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        assert!(tree.entry_by_path(Path::new("ignored.rs")).is_none());
        assert!(tree.entry_by_path(Path::new("kept.rs")).is_some());
    }

    #[test]
    fn max_depth_limits_the_walk() {
        let fixture = TempTree::new("max-depth");
        fixture.write("src/deep/main.rs", "fn main() {}");

        let mut options = test_options();
        options.max_depth = Some(1);
        let tree = FileTree::scan(fixture.root(), &options).unwrap();
        assert!(tree.entry_by_path(Path::new("src")).is_some());
        assert!(tree.entry_by_path(Path::new("src/deep")).is_none());
        assert!(tree.entry_by_path(Path::new("src/deep/main.rs")).is_none());

        options.max_depth = Some(0);
        let tree = FileTree::scan(fixture.root(), &options).unwrap();
        assert_eq!(tree.len(), 1);
        assert!(tree.root_entry().unwrap().children().is_empty());
    }

    #[test]
    fn empty_directory_scans_to_a_bare_root() {
        let fixture = TempTree::new("empty");
        let tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        assert_tree_invariants(&tree);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.file_count(), 0);
        assert_eq!(tree.directory_count(), 1);
    }

    #[test]
    fn scan_rejects_missing_and_file_roots() {
        let fixture = TempTree::new("bad-roots");
        fixture.write("file.txt", "x");

        let missing = fixture.root().join("does-not-exist");
        match FileTree::scan(&missing, &test_options()) {
            Err(ScanError::RootNotFound { path }) => assert_eq!(path, missing),
            other => panic!("expected RootNotFound, got {other:?}"),
        }
        match FileTree::scan(&fixture.root().join("file.txt"), &test_options()) {
            Err(ScanError::RootNotDirectory { .. }) => {}
            other => panic!("expected RootNotDirectory, got {other:?}"),
        }
    }

    #[test]
    fn rescan_dir_is_incremental_and_preserves_ids() {
        let fixture = TempTree::new("incremental");
        fixture.write("src/a.rs", "a");
        fixture.write("src/b.rs", "bb");
        fixture.write("src/gone.rs", "gone");
        fixture.write("other/c.rs", "c");

        let mut tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        let ids_before: HashMap<PathBuf, EntryId> = tree
            .entries()
            .map(|e| (e.path().to_path_buf(), e.id()))
            .collect();
        let max_id_before = ids_before.values().map(|id| id.get()).max().unwrap();

        fixture.write("src/b.rs", "bbb-changed");
        fixture.write("src/new.rs", "new");
        fixture.remove("src/gone.rs");
        fixture.write("other/late.rs", "outside the rescanned dir");

        let report = tree.rescan_dir(Path::new("src"), &test_options()).unwrap();
        assert_tree_invariants(&tree);

        // Survivors in src keep their ids, including the modified file.
        for kept in ["src", "src/a.rs", "src/b.rs"] {
            assert_eq!(
                tree.id_by_path(Path::new(kept)),
                Some(ids_before[Path::new(kept)]),
                "{kept} keeps its id"
            );
        }
        // The deleted file is gone and its id resolves to nothing.
        assert!(tree.entry_by_path(Path::new("src/gone.rs")).is_none());
        assert!(tree.get(ids_before[Path::new("src/gone.rs")]).is_none());

        // The new file gets a fresh id beyond every previously issued id.
        let new_id = tree.id_by_path(Path::new("src/new.rs")).unwrap();
        assert!(new_id.get() > max_id_before);
        assert!(report.added() >= 1);
        assert_eq!(report.removed(), 1);
        assert!(report.updated() >= 1, "b.rs size changed: {:?}", report);
        assert_eq!(report.dir_id(), Some(ids_before[Path::new("src")]));

        // Outside src nothing was touched: c.rs keeps its id and the
        // late other/ file was not picked up by the src rescan.
        assert_eq!(
            tree.id_by_path(Path::new("other/c.rs")),
            Some(ids_before[Path::new("other/c.rs")])
        );
        assert!(tree.entry_by_path(Path::new("other/late.rs")).is_none());

        // Rescanning other/ picks the late file up with a fresh id and
        // still does not disturb src ids.
        let report = tree
            .rescan_dir(Path::new("other"), &test_options())
            .unwrap();
        assert_eq!(report.added(), 1);
        let late_id = tree.id_by_path(Path::new("other/late.rs")).unwrap();
        assert!(late_id.get() > max_id_before && late_id != new_id);
        assert_eq!(
            tree.id_by_path(Path::new("src/a.rs")),
            Some(ids_before[Path::new("src/a.rs")])
        );
        assert_tree_invariants(&tree);
    }

    #[test]
    fn full_rescan_preserves_survivor_ids_and_reuses_none() {
        let fixture = TempTree::new("full-rescan");
        fixture.write("a.rs", "a");
        fixture.write("dir/b.rs", "b");

        let mut tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        let root_id = tree.root_id();
        let a_id = tree.id_by_path(Path::new("a.rs")).unwrap();
        let b_id = tree.id_by_path(Path::new("dir/b.rs")).unwrap();
        let max_before = [root_id, a_id, b_id]
            .iter()
            .map(|id| id.get())
            .max()
            .unwrap();

        fixture.remove("dir");
        fixture.write("c.rs", "c");
        let report = tree.rescan(&test_options()).unwrap();
        assert_tree_invariants(&tree);

        assert_eq!(tree.root_id(), root_id);
        assert_eq!(tree.id_by_path(Path::new("a.rs")), Some(a_id));
        assert!(tree.get(b_id).is_none(), "removed dir id must not resolve");
        let c_id = tree.id_by_path(Path::new("c.rs")).unwrap();
        assert!(c_id.get() > max_before, "new id exceeds all previous ids");
        assert_eq!(report.removed(), 2, "dir/ and dir/b.rs");
        assert_eq!(report.added(), 1);
    }

    #[test]
    fn rescan_of_deleted_directory_removes_its_subtree() {
        let fixture = TempTree::new("rescan-deleted");
        fixture.write("keep.rs", "ok");
        fixture.write("sub/inner.rs", "ok");

        let mut tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        let sub_id = tree.id_by_path(Path::new("sub")).unwrap();

        fixture.remove("sub");
        let report = tree.rescan_dir(Path::new("sub"), &test_options()).unwrap();
        assert_eq!(report.removed(), 2);
        assert_eq!(report.dir_id(), None);
        assert!(tree.entry_by_path(Path::new("sub")).is_none());
        assert!(tree.get(sub_id).is_none());
        assert!(tree.entry_by_path(Path::new("keep.rs")).is_some());
        assert_tree_invariants(&tree);

        // A path that is neither on disk nor in the tree is an error.
        match tree.rescan_dir(Path::new("sub"), &test_options()) {
            Err(ScanError::RootNotFound { .. }) => {}
            other => panic!("expected RootNotFound, got {other:?}"),
        }
    }

    #[test]
    fn rescan_can_attach_a_previously_unknown_directory() {
        let fixture = TempTree::new("rescan-unknown");
        fixture.write("src/main.rs", "fn main() {}");

        let mut options = test_options();
        options.max_depth = Some(1);
        let mut tree = FileTree::scan(fixture.root(), &options).unwrap();
        assert!(tree.entry_by_path(Path::new("src/nested")).is_none());

        fixture.write("src/nested/deep.rs", "x");
        let full = test_options();
        let report = tree.rescan_dir(Path::new("src/nested"), &full).unwrap();
        assert_eq!(report.added(), 2);
        assert!(tree
            .entry_by_path(Path::new("src/nested/deep.rs"))
            .is_some());
        assert_tree_invariants(&tree);
    }

    #[test]
    fn rescan_rejects_escapes_files_and_orphans() {
        let fixture = TempTree::new("rescan-errors");
        fixture.write("src/main.rs", "fn main() {}");

        let mut tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        match tree.rescan_dir(Path::new("../outside"), &test_options()) {
            Err(ScanError::InvalidPath { .. }) => {}
            other => panic!("expected InvalidPath, got {other:?}"),
        }
        match tree.rescan_dir(Path::new("/absolute/path"), &test_options()) {
            Err(ScanError::InvalidPath { .. }) => {}
            other => panic!("expected InvalidPath, got {other:?}"),
        }
        match tree.rescan_dir(Path::new("src/main.rs"), &test_options()) {
            Err(ScanError::NotADirectory { .. }) => {}
            other => panic!("expected NotADirectory, got {other:?}"),
        }

        // Parent chain missing from the tree (max-depth scan): the new
        // subtree cannot be attached. src/deeper exists on disk but is
        // beyond the shallow scan's depth, so neither it nor its child
        // is in the tree.
        fixture.write("src/deeper/inner/x.rs", "x");
        let mut shallow = test_options();
        shallow.max_depth = Some(1);
        let mut tree = FileTree::scan(fixture.root(), &shallow).unwrap();
        assert!(tree.entry_by_path(Path::new("src/deeper")).is_none());
        match tree.rescan_dir(Path::new("src/deeper/inner"), &test_options()) {
            Err(ScanError::ParentNotInTree { .. }) => {}
            other => panic!("expected ParentNotInTree, got {other:?}"),
        }
    }

    #[test]
    fn malformed_gitignore_is_reported_not_fatal() {
        let fixture = TempTree::new("bad-gitignore");
        fixture.write(".gitignore", "[invalid\n");
        fixture.write("kept.rs", "ok");

        let tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        assert!(tree.entry_by_path(Path::new("kept.rs")).is_some());
        assert!(
            !tree.errors().is_empty(),
            "malformed .gitignore should surface as a ScanIssue, got none"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_recorded_not_followed_by_default() {
        use std::os::unix::fs::symlink;

        let fixture = TempTree::new("symlinks");
        fixture.write("real.txt", "contents");
        fixture.write("realdir/inner.rs", "inner");
        symlink(
            fixture.root().join("real.txt"),
            fixture.root().join("link.txt"),
        )
        .unwrap();
        symlink(
            fixture.root().join("realdir"),
            fixture.root().join("dirlink"),
        )
        .unwrap();

        let tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        assert_tree_invariants(&tree);

        let link = tree.entry_by_path(Path::new("link.txt")).unwrap();
        assert_eq!(link.kind(), EntryKind::Symlink);
        assert!(link.is_symlink());
        assert!(link.modified().is_some());

        let dirlink = tree.entry_by_path(Path::new("dirlink")).unwrap();
        assert_eq!(dirlink.kind(), EntryKind::Symlink);
        assert!(dirlink.children().is_empty(), "symlinked dir not descended");
        assert!(tree.entry_by_path(Path::new("dirlink/inner.rs")).is_none());
        assert!(tree.entry_by_path(Path::new("realdir/inner.rs")).is_some());

        let mut options = test_options();
        options.follow_links = true;
        let tree = FileTree::scan(fixture.root(), &options).unwrap();
        assert_tree_invariants(&tree);
        let followed_file = tree.entry_by_path(Path::new("link.txt")).unwrap();
        assert_eq!(followed_file.kind(), EntryKind::File);
        assert!(followed_file.is_symlink());
        assert_eq!(followed_file.size(), "contents".len() as u64);
        let followed_dir = tree.entry_by_path(Path::new("dirlink")).unwrap();
        assert_eq!(followed_dir.kind(), EntryKind::Directory);
        assert!(followed_dir.is_symlink());
        assert!(tree.entry_by_path(Path::new("dirlink/inner.rs")).is_some());
    }

    // Linux only: macOS APFS rejects invalid-UTF-8 file names at
    // creation time (EILSEQ), so this fixture cannot exist there. The
    // scanner itself is OsStr-based throughout and handles such names
    // wherever the filesystem permits them.
    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn non_utf8_file_names_scan_without_panicking() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let fixture = TempTree::new("non-utf8");
        let weird = OsString::from_vec(vec![b'f', 0xFF, b'.', b'r', b's']);
        fixture.write_bytes(Path::new(&weird), b"x");
        fixture.write("plain.rs", "ok");

        let tree = FileTree::scan(fixture.root(), &test_options()).unwrap();
        assert_tree_invariants(&tree);
        let entry = tree
            .entries()
            .find(|e| e.file_name() == weird.as_os_str())
            .expect("non-UTF8 entry present");
        assert_eq!(tree.entry_by_path(entry.path()), Some(entry));
    }

    mod property {
        use super::*;
        use tear_pbt::prelude::*;

        fn segment() -> Gen<String> {
            // 1-4 char names from a small alphabet: collisions and
            // shared directories are frequent, and no segment can be a
            // default-ignored dir name (all are longer).
            const REST: &[char] = &[
                'a', 'b', 'c', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '_',
            ];
            gens::tuple((
                gens::char_range('a'..='c'),
                gens::string_of(gens::constant_from(REST.iter().copied()), 0..=3),
            ))
            .map(|(first, rest)| format!("{first}{rest}"))
        }

        fn rel_file_path() -> Gen<PathBuf> {
            gens::vec(segment(), 1..=3).map(|segments| segments.iter().collect())
        }

        /// Generated trees scan to trees satisfying the structural
        /// invariants, every generated file is found, and a full
        /// rescan keeps every surviving id stable.
        #[test]
        fn generated_trees_satisfy_invariants_and_stable_rescan() {
            property(
                gens::vec(rel_file_path(), 0..12),
                |_cx, files: Vec<PathBuf>| {
                    assume!(files
                        .iter()
                        .all(|p| { p.file_name().is_some_and(|n| !n.is_empty()) }));

                    let mut unique: std::collections::BTreeSet<PathBuf> =
                        std::collections::BTreeSet::new();
                    for path in &files {
                        unique.insert(path.clone());
                    }
                    // A generated file may not also be an ancestor directory
                    // of another generated file ("aa" and "aa/a" cannot both
                    // be files on a real filesystem).
                    assume!(unique
                        .iter()
                        .all(|a| { unique.iter().all(|b| a == b || !b.starts_with(a)) }));

                    let fixture = TempTree::new("tear");
                    for path in &unique {
                        fixture.write_bytes(path, format!("content-{}", path.display()).as_bytes());
                    }

                    let mut options = test_options();
                    options.threads = 2;
                    let mut tree = FileTree::scan(fixture.root(), &options).unwrap();
                    assert_tree_invariants(&tree);

                    for path in &unique {
                        let entry = tree
                            .entry_by_path(path)
                            .unwrap_or_else(|| panic!("generated file {path:?} in tree"));
                        prop_assert!(entry.is_file());
                    }
                    prop_assert_eq!(tree.file_count(), unique.len());

                    let ids_before: HashMap<PathBuf, EntryId> = tree
                        .entries()
                        .map(|e| (e.path().to_path_buf(), e.id()))
                        .collect();
                    let report = tree.rescan(&options).unwrap();
                    prop_assert_eq!(report.added(), 0);
                    prop_assert_eq!(report.removed(), 0);
                    for (path, id) in &ids_before {
                        prop_assert_eq!(tree.id_by_path(path), Some(*id));
                    }
                    assert_tree_invariants(&tree);
                },
            )
            .runs(48)
            .failure_dir("none")
            .check();
        }
    }
}
