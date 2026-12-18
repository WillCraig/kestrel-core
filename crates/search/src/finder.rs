//! Incremental file-finder index: the Cmd-P list behind every keystroke.
//!
//! A [`FinderIndex`] holds the project's file paths (typically the file
//! entries of the worktree scanner's `FileTree` from `kestrel-project`,
//! issue #17), stays current as filesystem events arrive, and answers
//! per-keystroke queries ranked by the fuzzy matcher (issue #19) plus
//! recency and open-buffer boosts. Every hit carries the matched
//! character indices for highlighting.
//!
//! ```
//! use kestrel_search::finder::{FinderConfig, FinderIndex};
//! use std::path::Path;
//!
//! let mut index = FinderIndex::from_paths(
//!     &["src/lib.rs", "src/main.rs"],
//!     FinderConfig::default(),
//! );
//! index.record_access_at(Path::new("src/main.rs"), 1_000);
//! let hits = index.query_at("mrs", 1, 1_000);
//! assert_eq!(hits[0].display, "src/main.rs");
//! assert_eq!(hits[0].indices, vec![4, 9, 10]);
//! ```
//!
//! # Paths
//!
//! Paths are stored in normalized form (see [`FinderIndex::add`]): the
//! project-relative paths the scanner produces are already clean, and
//! `./x`, `a//b` or `a/../b` spellings collapse onto the same entry. The
//! *display* string is the `/`-joined path the fuzzy matcher scores and
//! the shell renders; highlight indices are character indices into it.
//! Non-UTF-8 paths are kept byte-exact as [`PathBuf`]s and matched
//! against their lossy display form.
//!
//! # Ranking
//!
//! A hit's combined score is `fuzzy_score + boost`, where the boost is a
//! flat open-buffer bonus (while the buffer is open) plus a recency
//! bonus that decays exponentially with the age of the last access
//! (half-life in [`FinderConfig`]). Only fuzzy matches are returned
//! (every path for an empty query, whose fuzzy score is 0 — the
//! empty-query list is therefore the most-recently-used list), ordered
//! by combined score, then latest access, then display string, which
//! makes results fully deterministic for a given index state.
//!
//! # Incremental updates
//!
//! `add` / `remove` / `rename` are O(1) on average (dense entries plus a
//! path map; removal swaps the last entry into the freed slot, so slot
//! order is an implementation detail, never observed except as the
//! final tie-break). `remove_under` / `rename_under` cover directory
//! events, `apply` consumes watcher [`FinderEvent`]s, and
//! `sync_with_paths` / `sync_with_file_tree` reconcile the whole index
//! against a fresh scan. Renames move an entry's recency/open state to
//! the new path, and touch records survive removal in a bounded history
//! so a file that is deleted and recreated (the usual atomic-save
//! pattern) re-enters the index with its recency intact.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kestrel_project::scan::{EntryKind, FileTree};

use crate::fuzzy::{fuzzy_batch_scores, fuzzy_match};

/// Ranking and history tuning for a [`FinderIndex`].
///
/// Scores are in the fuzzy matcher's units (see [`crate::fuzzy`]): a
/// matched character is worth roughly 16 points plus bonuses, so the
/// defaults below let a recently opened file with a slightly worse
/// fuzzy alignment overtake a stale exact match without ever hiding a
/// much better alignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinderConfig {
    /// Flat bonus while a file is open in a buffer.
    pub open_boost: i32,
    /// Maximum recency bonus, reached by a just-accessed file and
    /// decaying exponentially (see `recency_half_life_ms`). Set to 0 to
    /// disable the recency boost.
    pub recency_boost: i32,
    /// Age at which the recency bonus halves, in milliseconds. The
    /// default is 24 hours. Zero is treated as 1 ms (effectively
    /// immediate decay); set `recency_boost` to 0 to disable instead.
    pub recency_half_life_ms: u64,
    /// How many touch records for paths outside the index to retain, so
    /// a removed-then-recreated file (or one touched before the scan
    /// finished) re-enters with its recency intact. The oldest records
    /// are evicted first. Zero retains nothing.
    pub history_capacity: usize,
}

impl Default for FinderConfig {
    fn default() -> Self {
        Self {
            open_boost: 32,
            recency_boost: 24,
            recency_half_life_ms: 24 * 60 * 60 * 1000,
            history_capacity: 2048,
        }
    }
}

/// One indexed path with its touch state.
///
/// Paths are stored normalized (see the module docs); `display` is the
/// `/`-joined string queries match against and highlight indices refer
/// to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinderEntry {
    path: PathBuf,
    display: String,
    touch: TouchState,
}

impl FinderEntry {
    /// The normalized indexed path (byte-exact, even for non-UTF-8 names).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The `/`-joined display string queries are matched against.
    pub fn display(&self) -> &str {
        &self.display
    }

    /// Whether the file is currently open in a buffer.
    pub fn is_open(&self) -> bool {
        self.touch.open
    }

    /// Milliseconds since the Unix epoch of the last recorded access,
    /// when the file was ever accessed.
    pub fn last_access_ms(&self) -> Option<u64> {
        self.touch.last_access_ms
    }
}

impl AsRef<str> for FinderEntry {
    fn as_ref(&self) -> &str {
        &self.display
    }
}

impl AsRef<Path> for FinderEntry {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

/// Recency/open state for one path. `access_seq` is a monotonic
/// sequence number stamped on every access; it breaks ties between
/// files accessed in the same millisecond and picks history-eviction
/// victims (smallest sequence = oldest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TouchState {
    last_access_ms: Option<u64>,
    access_seq: u64,
    open: bool,
}

impl TouchState {
    /// The stronger record of two: newest access, open if either is.
    fn merge(self, other: Self) -> Self {
        Self {
            last_access_ms: match (self.last_access_ms, other.last_access_ms) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            },
            access_seq: self.access_seq.max(other.access_seq),
            open: self.open || other.open,
        }
    }
}

/// One query result: a matched path and everything the shell needs to
/// render and rank it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinderHit<'a> {
    /// The indexed (normalized) path.
    pub path: &'a Path,
    /// The display string the query was matched against.
    pub display: &'a str,
    /// Combined ranking score, `fuzzy_score + boost` (saturating).
    /// Higher is better; hits are sorted by it (see the module docs for
    /// the full ordering).
    pub score: i32,
    /// The fuzzy alignment score alone.
    pub fuzzy_score: i32,
    /// The recency + open-buffer boost added to `fuzzy_score`.
    pub boost: i32,
    /// Character indices into `display` of the matched query
    /// characters, for highlighting. Empty for an empty query.
    pub indices: Vec<u32>,
    /// Whether the file is currently open in a buffer.
    pub open: bool,
    /// Milliseconds since the Unix epoch of the last recorded access.
    pub last_access_ms: Option<u64>,
}

/// A filesystem change to apply to a [`FinderIndex`], as delivered by a
/// worktree watcher. Paths are project-relative, as from the scanner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinderEvent {
    /// A file appeared at this path.
    Added(PathBuf),
    /// The file at this path disappeared.
    Removed(PathBuf),
    /// The file moved from `from` to `to` (recency/open state moves
    /// with it).
    Renamed {
        /// Previous path.
        from: PathBuf,
        /// New path.
        to: PathBuf,
    },
}

/// What one `sync_*` call changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyncReport {
    /// Paths added to the index.
    pub added: usize,
    /// Paths removed from the index.
    pub removed: usize,
}

/// The incremental file-finder index. See the module docs for the
/// path, ranking and update contracts.
#[derive(Debug, Clone)]
pub struct FinderIndex {
    config: FinderConfig,
    /// Dense entry storage; removals swap the last entry into the
    /// freed slot (see `by_path`).
    entries: Vec<FinderEntry>,
    by_path: HashMap<PathBuf, u32>,
    /// Touch records for paths outside the index (bounded by
    /// `config.history_capacity`), plus mirrors of indexed entries'
    /// touches so removal loses nothing.
    history: HashMap<PathBuf, TouchState>,
    next_access_seq: u64,
}

impl FinderIndex {
    /// An empty index with `config`.
    pub fn new(config: FinderConfig) -> Self {
        Self {
            config,
            entries: Vec::new(),
            by_path: HashMap::new(),
            history: HashMap::new(),
            next_access_seq: 1,
        }
    }

    /// An empty index that can hold at least `capacity` paths without
    /// reallocating.
    pub fn with_capacity(config: FinderConfig, capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
            by_path: HashMap::with_capacity(capacity),
            ..Self::new(config)
        }
    }

    /// An index pre-filled with `paths` (see [`FinderIndex::add`] for
    /// normalization and duplicate handling).
    pub fn from_paths(paths: &[impl AsRef<Path>], config: FinderConfig) -> Self {
        let mut index = Self::with_capacity(config, paths.len());
        index.add_all(paths);
        index
    }

    /// An index built from a worktree scan: every file entry of `tree`
    /// (regular files and symlinks — including unfollowed links, which
    /// are openable leaves; directories and special files are left to
    /// the file tree's own UI).
    pub fn from_file_tree(tree: &FileTree, config: FinderConfig) -> Self {
        let mut index = Self::new(config);
        index.sync_with_file_tree(tree);
        index
    }

    /// The configuration this index ranks with.
    pub fn config(&self) -> &FinderConfig {
        &self.config
    }

    /// Number of indexed paths.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the index holds no paths.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether `path` (in any spelling that normalizes to an indexed
    /// path) is in the index.
    pub fn contains(&self, path: &Path) -> bool {
        normalize_path(path).is_some_and(|norm| self.by_path.contains_key(&norm))
    }

    /// The entry for `path`, when indexed.
    pub fn entry(&self, path: &Path) -> Option<&FinderEntry> {
        let norm = normalize_path(path)?;
        let slot = *self.by_path.get(&norm)? as usize;
        self.entries.get(slot)
    }

    /// Every indexed entry, in slot order (an implementation detail
    /// that changes as entries are removed; do not sort UI by it —
    /// use [`FinderIndex::query`]).
    pub fn entries(&self) -> impl Iterator<Item = &FinderEntry> {
        self.entries.iter()
    }

    /// Every indexed path, in slot order.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.entries.iter().map(|entry| entry.path.as_path())
    }

    /// Adds `path` to the index and returns `true`, or `false` when the
    /// path is already indexed.
    ///
    /// The path is normalized first: `.` components are dropped, `..`
    /// components resolve lexically, and duplicate separators collapse,
    /// so `./src/main.rs`, `src//main.rs` and `src/x/../main.rs` are
    /// the same entry. The project root itself (`""`, `"."`) and
    /// relative paths that escape the root (`../x`) are rejected
    /// (`false`); absolute paths are accepted when the caller uses
    /// them consistently. A previously touched path re-enters with its
    /// recorded recency/open state.
    pub fn add(&mut self, path: &Path) -> bool {
        let Some(norm) = normalize_path(path) else {
            return false;
        };
        if self.by_path.contains_key(&norm) {
            return false;
        }
        let touch = self.history.get(&norm).copied().unwrap_or_default();
        self.insert_entry(norm, touch);
        true
    }

    /// Adds every path from `paths`; returns how many were newly
    /// indexed.
    pub fn add_all(&mut self, paths: &[impl AsRef<Path>]) -> usize {
        paths.iter().filter(|path| self.add(path.as_ref())).count()
    }

    /// Removes `path` from the index, returning whether it was present.
    /// Its touch record is retained in the history (bounded by
    /// `history_capacity`), so re-adding the path restores its recency.
    pub fn remove(&mut self, path: &Path) -> bool {
        let Some(norm) = normalize_path(path) else {
            return false;
        };
        match self.remove_entry(&norm) {
            Some(touch) => {
                if touch != TouchState::default() {
                    self.history_put(norm, touch);
                }
                true
            }
            None => false,
        }
    }

    /// Renames the entry at `from` to `to` (the watcher-event case):
    /// the entry moves, keeping its recency/open state, and any entry
    /// already at `to` is replaced with the merged touch state.
    ///
    /// Returns `true` when `from` was indexed. When it was not, the
    /// destination is still ensured — created from `from`'s history
    /// record if one exists — because a rename event asserts the file
    /// now lives at `to`; the return value is then `false`. Renaming a
    /// path onto itself is a no-op that reports whether it is indexed.
    /// Invalid paths (see [`FinderIndex::add`]) return `false` without
    /// changing the index.
    pub fn rename(&mut self, from: &Path, to: &Path) -> bool {
        let (Some(from_norm), Some(to_norm)) = (normalize_path(from), normalize_path(to)) else {
            return false;
        };
        if from_norm == to_norm {
            return self.by_path.contains_key(&from_norm);
        }
        let from_touch = self.remove_entry(&from_norm);
        let was_indexed = from_touch.is_some();
        let mut merged = from_touch.unwrap_or_default();
        if let Some(touch) = self.history.remove(&from_norm) {
            merged = merged.merge(touch);
        }
        if let Some(touch) = self.remove_entry(&to_norm) {
            merged = merged.merge(touch);
        }
        if let Some(touch) = self.history.get(&to_norm).copied() {
            merged = merged.merge(touch);
        }
        self.insert_entry(to_norm.clone(), merged);
        if merged != TouchState::default() {
            self.history_put(to_norm, merged);
        }
        was_indexed
    }

    /// Removes every entry at or under `prefix` (a directory-deletion
    /// event) and returns how many were removed. An invalid or empty
    /// prefix removes nothing; use [`FinderIndex::clear`] to empty the
    /// index.
    pub fn remove_under(&mut self, prefix: &Path) -> usize {
        let Some(prefix) = normalize_path(prefix) else {
            return 0;
        };
        let doomed: Vec<PathBuf> = self
            .entries
            .iter()
            .filter(|entry| entry.path == prefix || entry.path.starts_with(&prefix))
            .map(|entry| entry.path.clone())
            .collect();
        doomed.iter().filter(|path| self.remove(path)).count()
    }

    /// Renames every entry at or under `from` to the same relative
    /// location under `to` (a directory-rename event), preserving
    /// touch state, and returns how many entries moved. Collisions
    /// with existing entries merge touch state, as in
    /// [`FinderIndex::rename`].
    pub fn rename_under(&mut self, from: &Path, to: &Path) -> usize {
        let (Some(from_norm), Some(to_norm)) = (normalize_path(from), normalize_path(to)) else {
            return 0;
        };
        if from_norm == to_norm {
            return 0;
        }
        let affected: Vec<PathBuf> = self
            .entries
            .iter()
            .filter(|entry| entry.path == from_norm || entry.path.starts_with(&from_norm))
            .map(|entry| entry.path.clone())
            .collect();
        let mut moved = 0;
        for old in &affected {
            if let Ok(suffix) = old.strip_prefix(&from_norm) {
                let new_path = to_norm.join(suffix);
                self.rename(old, &new_path);
                if self.by_path.contains_key(&new_path) {
                    moved += 1;
                }
            }
        }
        moved
    }

    /// Applies one watcher [`FinderEvent`]; the return value is that of
    /// the corresponding `add` / `remove` / `rename` call.
    pub fn apply(&mut self, event: FinderEvent) -> bool {
        match event {
            FinderEvent::Added(path) => self.add(&path),
            FinderEvent::Removed(path) => self.remove(&path),
            FinderEvent::Renamed { from, to } => self.rename(&from, &to),
        }
    }

    /// Applies a batch of watcher events in order.
    pub fn apply_all(&mut self, events: impl IntoIterator<Item = FinderEvent>) {
        for event in events {
            self.apply(event);
        }
    }

    /// Reconciles the index with a complete path set (the post-rescan
    /// case): indexed paths missing from `paths` are removed, new
    /// paths are added, and survivors keep their touch state. Runs in
    /// O(index + paths) — fs-event scale, not per-keystroke.
    pub fn sync_with_paths(&mut self, paths: &[impl AsRef<Path>]) -> SyncReport {
        let incoming: HashSet<PathBuf> = paths
            .iter()
            .filter_map(|path| normalize_path(path.as_ref()))
            .collect();
        let current: Vec<PathBuf> = self
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        let mut removed = 0;
        for path in &current {
            if !incoming.contains(path) && self.remove(path) {
                removed += 1;
            }
        }
        let mut added = 0;
        for path in paths {
            if self.add(path.as_ref()) {
                added += 1;
            }
        }
        SyncReport { added, removed }
    }

    /// Reconciles the index with a (re)scanned worktree: the same diff
    /// as [`FinderIndex::sync_with_paths`] over the tree's file
    /// entries. This is the steady-state loop — scan, index, then
    /// `sync_with_file_tree` after each incremental rescan, with
    /// watcher events applied in between.
    pub fn sync_with_file_tree(&mut self, tree: &FileTree) -> SyncReport {
        let paths = scanner_file_paths(tree);
        self.sync_with_paths(&paths)
    }

    /// Empties the index. Touch history is retained (bounded by
    /// `history_capacity`), so rebuilding from a fresh scan restores
    /// recency for the paths that return.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.by_path.clear();
    }

    /// Records an access to `path` at the current time: it becomes the
    /// most-recently-used path. Works for paths not (yet) indexed —
    /// their record is kept in the history and applied when they are
    /// added. Returns whether `path` is indexed.
    pub fn record_access(&mut self, path: &Path) -> bool {
        self.record_access_at(path, now_ms())
    }

    /// [`FinderIndex::record_access`] with an explicit access time
    /// (milliseconds since the Unix epoch) — restored sessions, tests,
    /// and remote filesystems whose clocks differ from the device.
    pub fn record_access_at(&mut self, path: &Path, at_ms: u64) -> bool {
        let Some(norm) = normalize_path(path) else {
            return false;
        };
        let indexed = self.by_path.contains_key(&norm);
        let seq = self.alloc_seq();
        {
            let record = self.history.entry(norm.clone()).or_default();
            record.last_access_ms = Some(at_ms);
            record.access_seq = seq;
        }
        self.enforce_history_capacity();
        if let Some(&slot) = self.by_path.get(&norm) {
            let entry = &mut self.entries[slot as usize];
            entry.touch.last_access_ms = Some(at_ms);
            entry.touch.access_seq = seq;
        }
        indexed
    }

    /// Marks `path` open (or closed) in a buffer. Opening also records
    /// an access at the current time; closing keeps the recency of the
    /// last access. Works for unindexed paths (see
    /// [`FinderIndex::record_access`]). Returns whether `path` is
    /// indexed.
    pub fn set_open(&mut self, path: &Path, open: bool) -> bool {
        self.set_open_at(path, open, now_ms())
    }

    /// [`FinderIndex::set_open`] with an explicit access time, used
    /// when opening. The time is ignored when closing.
    pub fn set_open_at(&mut self, path: &Path, open: bool, at_ms: u64) -> bool {
        let Some(norm) = normalize_path(path) else {
            return false;
        };
        let indexed = self.by_path.contains_key(&norm);
        let mut record = self.history.get(&norm).copied().unwrap_or_default();
        if open {
            record.last_access_ms = Some(at_ms);
            record.access_seq = self.alloc_seq();
        }
        record.open = open;
        self.history_put(norm.clone(), record);
        if let Some(&slot) = self.by_path.get(&norm) {
            self.entries[slot as usize].touch = record;
        }
        indexed
    }

    /// The top `limit` hits for `query`, ranked as described in the
    /// module docs, with "now" taken from the system clock. Per-keystroke
    /// cost at 100k paths is dominated by the fuzzy batch scoring this
    /// shares with `fuzzy_top_k` (see the `search/finder_query_100k`
    /// bench, budget 16 ms).
    pub fn query(&self, query: &str, limit: usize) -> Vec<FinderHit<'_>> {
        self.query_at(query, limit, now_ms())
    }

    /// [`FinderIndex::query`] with an explicit "now" (milliseconds
    /// since the Unix epoch) for recency decay — restored sessions,
    /// tests, and benchmarks.
    ///
    /// An empty query matches every path and ranks purely by boost
    /// (the MRU list). A non-empty query returns only fuzzy
    /// (smart-case subsequence) matches. `limit == 0` returns nothing.
    pub fn query_at(&self, query: &str, limit: usize, now_ms: u64) -> Vec<FinderHit<'_>> {
        if limit == 0 || self.entries.is_empty() {
            return Vec::new();
        }
        let scores = fuzzy_batch_scores(query, &self.entries);
        let capacity = limit.min(self.entries.len());
        let mut heap: BinaryHeap<HeapHit<'_>> = BinaryHeap::with_capacity(capacity);
        for (slot, entry) in self.entries.iter().enumerate() {
            let Some(fuzzy) = scores[slot] else {
                continue;
            };
            let boost = boost_for_touch(&entry.touch, &self.config, now_ms);
            let candidate = HeapHit {
                combined: fuzzy.saturating_add(boost),
                fuzzy,
                boost,
                seq: entry.touch.access_seq,
                display: &entry.display,
                slot,
            };
            if heap.len() < capacity {
                heap.push(candidate);
            } else if let Some(worst) = heap.peek() {
                if rank_cmp(&candidate, worst) == Ordering::Less {
                    heap.pop();
                    heap.push(candidate);
                }
            }
        }
        let mut ranked: Vec<HeapHit<'_>> = heap.into_vec();
        ranked.sort_by(rank_cmp);
        ranked
            .into_iter()
            .map(|hit| {
                let entry = &self.entries[hit.slot];
                let indices = fuzzy_match(query, &entry.display)
                    .map(|matched| {
                        debug_assert_eq!(matched.score, hit.fuzzy);
                        matched.indices
                    })
                    .unwrap_or_default();
                FinderHit {
                    path: &entry.path,
                    display: &entry.display,
                    score: hit.combined,
                    fuzzy_score: hit.fuzzy,
                    boost: hit.boost,
                    indices,
                    open: entry.touch.open,
                    last_access_ms: entry.touch.last_access_ms,
                }
            })
            .collect()
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_access_seq;
        self.next_access_seq = self.next_access_seq.saturating_add(1);
        seq
    }

    fn insert_entry(&mut self, path: PathBuf, touch: TouchState) {
        debug_assert!(!self.by_path.contains_key(&path));
        let display = display_for_path(&path);
        let slot = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
        self.by_path.insert(path.clone(), slot);
        self.entries.push(FinderEntry {
            path,
            display,
            touch,
        });
    }

    /// Removes the entry at `norm` (swap-with-last) and returns its
    /// touch state. Does not touch the history.
    fn remove_entry(&mut self, norm: &Path) -> Option<TouchState> {
        let slot = *self.by_path.get(norm)? as usize;
        self.by_path.remove(norm);
        let removed = self.entries.swap_remove(slot);
        if slot < self.entries.len() {
            let moved_path = self.entries[slot].path.clone();
            self.by_path
                .insert(moved_path, u32::try_from(slot).unwrap_or(u32::MAX));
        }
        Some(removed.touch)
    }

    fn history_put(&mut self, path: PathBuf, touch: TouchState) {
        if self.config.history_capacity == 0 {
            return;
        }
        self.history.insert(path, touch);
        self.enforce_history_capacity();
    }

    /// Evicts oldest-accessed history records until the history fits
    /// `history_capacity`. Indexed entries keep their inline touch
    /// state; only the out-of-index mirror is dropped.
    fn enforce_history_capacity(&mut self) {
        while self.history.len() > self.config.history_capacity {
            let oldest = self
                .history
                .iter()
                .min_by_key(|(_, touch)| touch.access_seq)
                .map(|(path, _)| path.clone());
            match oldest {
                Some(path) => {
                    self.history.remove(&path);
                }
                None => break,
            }
        }
    }
}

/// The file entries of a scanned tree: regular files and symlinks.
fn scanner_file_paths(tree: &FileTree) -> Vec<PathBuf> {
    tree.entries()
        .filter(|entry| matches!(entry.kind(), EntryKind::File | EntryKind::Symlink))
        .map(|entry| entry.path().to_path_buf())
        .collect()
}

/// A query survivor before it becomes a [`FinderHit`].
struct HeapHit<'a> {
    combined: i32,
    fuzzy: i32,
    boost: i32,
    seq: u64,
    display: &'a str,
    slot: usize,
}

/// Best-first ordering: combined score, then latest access, then
/// display string, then slot (so the order is total and deterministic
/// for any given index state). `Less` means `a` ranks before `b`.
fn rank_cmp(a: &HeapHit<'_>, b: &HeapHit<'_>) -> Ordering {
    b.combined
        .cmp(&a.combined)
        .then_with(|| b.seq.cmp(&a.seq))
        .then_with(|| a.display.cmp(b.display))
        .then_with(|| a.slot.cmp(&b.slot))
}

impl Ord for HeapHit<'_> {
    /// `BinaryHeap` pops the maximum; ranking `Less` is *better*, so
    /// the worst-ranked hit must compare greatest to sit at the peek.
    fn cmp(&self, other: &Self) -> Ordering {
        rank_cmp(self, other)
    }
}

impl PartialOrd for HeapHit<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Eq for HeapHit<'_> {}

impl PartialEq for HeapHit<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.combined == other.combined
            && self.seq == other.seq
            && self.display == other.display
            && self.slot == other.slot
    }
}

/// Open + decayed-recency bonus for one touch state at `now_ms`.
/// Timestamps in the future (clock skew, restored sessions) count as
/// age zero.
fn boost_for_touch(touch: &TouchState, config: &FinderConfig, now_ms: u64) -> i32 {
    let mut boost: i64 = 0;
    if touch.open {
        boost += i64::from(config.open_boost);
    }
    if config.recency_boost != 0 {
        if let Some(at) = touch.last_access_ms {
            let half_life = config.recency_half_life_ms.max(1);
            let age = now_ms.saturating_sub(at);
            // Past 64 half-lives the decayed bonus truncates to zero
            // for any configurable boost; skip the powf there (and for
            // the never-accessed majority).
            if age < half_life.saturating_mul(64) {
                let decay = 0.5_f64.powf(age as f64 / half_life as f64);
                boost += (f64::from(config.recency_boost) * decay) as i64;
            }
        }
    }
    boost.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Lexically normalized form of `path`, or `None` when it cannot name
/// an indexed entry (the root itself, or a relative path escaping the
/// root). See [`FinderIndex::add`].
fn normalize_path(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let mut absolute = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => absolute = true,
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !absolute {
                    return None;
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if absolute {
        let mut rooted = PathBuf::from("/");
        rooted.push(&out);
        return (rooted != Path::new("/")).then_some(rooted);
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// The `/`-joined string for a normalized path.
fn display_for_path(path: &Path) -> String {
    let mut display = String::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => display.push_str(&prefix.as_os_str().to_string_lossy()),
            Component::RootDir => display.push('/'),
            Component::CurDir | Component::ParentDir => {}
            Component::Normal(part) => {
                if !display.is_empty() && !display.ends_with('/') {
                    display.push('/');
                }
                display.push_str(&part.to_string_lossy());
            }
        }
    }
    display
}

/// Milliseconds since the Unix epoch (0 before it, saturating after).
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tear_pbt::prelude::*;

    fn displays<'a>(hits: &[FinderHit<'a>]) -> Vec<&'a str> {
        hits.iter().map(|hit| hit.display).collect()
    }

    #[test]
    fn add_contains_remove_and_normalize() {
        let mut index = FinderIndex::new(FinderConfig::default());
        assert!(index.is_empty());
        assert!(index.add(Path::new("src/main.rs")));
        assert!(!index.add(Path::new("src/main.rs")), "duplicate add");
        assert!(
            !index.add(Path::new("./src/main.rs")),
            "same entry, other spelling"
        );
        assert!(!index.add(Path::new("src//main.rs")));
        assert!(!index.add(Path::new("src/x/../main.rs")));
        assert!(index.add(Path::new("src/lib.rs")));
        assert_eq!(index.len(), 2);
        assert!(index.contains(Path::new("src/./main.rs")));
        assert_eq!(
            index.entry(Path::new("src/main.rs")).unwrap().display(),
            "src/main.rs"
        );
        assert_eq!(
            index.entry(Path::new("src/main.rs")).unwrap().path(),
            Path::new("src/main.rs")
        );

        assert!(index.remove(Path::new("./src/main.rs")));
        assert!(!index.remove(Path::new("src/main.rs")), "already removed");
        assert!(!index.contains(Path::new("src/main.rs")));
        assert_eq!(index.len(), 1);
        assert_eq!(
            index.paths().collect::<Vec<_>>(),
            vec![Path::new("src/lib.rs")]
        );
    }

    #[test]
    fn invalid_paths_are_rejected() {
        let mut index = FinderIndex::new(FinderConfig::default());
        for bad in ["", ".", "/", "../outside.rs", "a/../../outside.rs"] {
            assert!(!index.add(Path::new(bad)), "{bad:?} must be rejected");
            assert!(!index.contains(Path::new(bad)));
            assert!(!index.remove(Path::new(bad)));
            assert!(!index.record_access_at(Path::new(bad), 1));
            assert!(!index.set_open_at(Path::new(bad), true, 1));
        }
        assert!(index.is_empty());
        assert!(
            index.add(Path::new("/abs/file.rs")),
            "absolute paths are consistent"
        );
        assert!(index.contains(Path::new("/abs/../abs/file.rs")));
    }

    #[test]
    fn rename_moves_entry_and_keeps_touch_state() {
        let mut index =
            FinderIndex::from_paths(&["src/old.rs", "src/keep.rs"], FinderConfig::default());
        index.record_access_at(Path::new("src/old.rs"), 5_000);
        index.set_open_at(Path::new("src/old.rs"), true, 6_000);

        assert!(index.rename(Path::new("src/old.rs"), Path::new("src/new.rs")));
        assert!(!index.contains(Path::new("src/old.rs")));
        let entry = index.entry(Path::new("src/new.rs")).unwrap();
        assert_eq!(entry.last_access_ms(), Some(6_000));
        assert!(entry.is_open());
        // The renamed file tops the empty-query MRU list.
        let hits = index.query_at("", 2, 6_000);
        assert_eq!(hits[0].display, "src/new.rs");
        assert!(hits[0].open);

        // Renaming onto itself is a no-op reporting presence.
        assert!(index.rename(Path::new("src/new.rs"), Path::new("./src/new.rs")));
        assert!(!index.rename(Path::new("src/missing.rs"), Path::new("src/missing.rs")));
    }

    #[test]
    fn rename_onto_existing_merges_and_unknown_rename_adopts_history() {
        let mut index = FinderIndex::from_paths(&["src/a.rs", "src/b.rs"], FinderConfig::default());
        index.record_access_at(Path::new("src/a.rs"), 1_000);
        index.record_access_at(Path::new("src/b.rs"), 2_000);
        index.set_open_at(Path::new("src/b.rs"), true, 2_000);

        // Rename-over: destination survives with merged touch state.
        assert!(index.rename(Path::new("src/a.rs"), Path::new("src/b.rs")));
        assert_eq!(index.len(), 1);
        let entry = index.entry(Path::new("src/b.rs")).unwrap();
        assert_eq!(entry.last_access_ms(), Some(2_000));
        assert!(entry.is_open());

        // Rename of a never-indexed path that was touched: the
        // destination is created with the touch record, reported false.
        index.record_access_at(Path::new("src/seen.rs"), 3_000);
        assert!(!index.rename(Path::new("src/seen.rs"), Path::new("src/adopted.rs")));
        assert!(index.contains(Path::new("src/adopted.rs")));
        assert_eq!(
            index
                .entry(Path::new("src/adopted.rs"))
                .unwrap()
                .last_access_ms(),
            Some(3_000)
        );
        assert!(!index.contains(Path::new("src/seen.rs")));

        // Invalid rename changes nothing.
        assert!(!index.rename(Path::new("src/b.rs"), Path::new("../escape.rs")));
        assert!(index.contains(Path::new("src/b.rs")));
    }

    #[test]
    fn directory_events_remove_and_rename_subtrees() {
        let mut index = FinderIndex::from_paths(
            &["src/a.rs", "src/deep/b.rs", "src2/c.rs", "top.rs"],
            FinderConfig::default(),
        );
        index.record_access_at(Path::new("src/deep/b.rs"), 1_000);

        assert_eq!(index.rename_under(Path::new("src"), Path::new("lib")), 2);
        assert!(index.contains(Path::new("lib/a.rs")));
        assert!(index.contains(Path::new("lib/deep/b.rs")));
        assert!(!index.contains(Path::new("src/a.rs")));
        assert!(
            index.contains(Path::new("src2/c.rs")),
            "src2 is not under src"
        );
        assert_eq!(
            index
                .entry(Path::new("lib/deep/b.rs"))
                .unwrap()
                .last_access_ms(),
            Some(1_000),
            "touch state survives a directory rename"
        );

        assert_eq!(index.remove_under(Path::new("lib/deep")), 1);
        assert!(!index.contains(Path::new("lib/deep/b.rs")));
        assert_eq!(
            index.remove_under(Path::new("")),
            0,
            "empty prefix removes nothing"
        );
        assert_eq!(index.remove_under(Path::new("nope")), 0);
        assert_eq!(index.rename_under(Path::new("nope"), Path::new("x")), 0);
        assert_eq!(index.len(), 3);
    }

    #[test]
    fn events_apply_incrementally() {
        let mut index = FinderIndex::new(FinderConfig::default());
        index.apply(FinderEvent::Added(PathBuf::from("src/main.rs")));
        index.apply_all([
            FinderEvent::Added(PathBuf::from("src/lib.rs")),
            FinderEvent::Renamed {
                from: PathBuf::from("src/lib.rs"),
                to: PathBuf::from("src/util.rs"),
            },
        ]);
        assert!(index.contains(Path::new("src/main.rs")));
        assert!(index.contains(Path::new("src/util.rs")));
        assert!(!index.contains(Path::new("src/lib.rs")));
        assert!(index.apply(FinderEvent::Removed(PathBuf::from("src/main.rs"))));
        assert!(!index.contains(Path::new("src/main.rs")));
        assert_eq!(index.query_at("util", 4, 0).len(), 1);
    }

    #[test]
    fn recency_boost_ranks_recent_first_and_decays() {
        // `a/main.rs` and `b/main.rs` score identically for "main".
        let config = FinderConfig {
            recency_half_life_ms: 1_000,
            ..FinderConfig::default()
        };
        let mut index = FinderIndex::from_paths(&["b/main.rs", "a/main.rs"], config.clone());
        index.record_access_at(Path::new("b/main.rs"), 10_000);

        let hits = index.query_at("main", 2, 10_000);
        assert_eq!(hits[0].display, "b/main.rs");
        assert_eq!(hits[0].fuzzy_score, hits[1].fuzzy_score);
        assert_eq!(hits[0].boost, config.recency_boost);
        assert_eq!(hits[0].score, hits[0].fuzzy_score + hits[0].boost);
        assert_eq!(hits[1].boost, 0);

        // One half-life later the boost halves (24 -> 12).
        let hits = index.query_at("main", 2, 11_000);
        assert_eq!(hits[0].display, "b/main.rs");
        assert_eq!(hits[0].boost, 12);

        // Many half-lives later it has decayed away entirely.
        let hits = index.query_at("main", 2, 10_000 + 100_000);
        assert_eq!(hits[0].boost, 0);
        assert_eq!(hits[0].score, hits[1].score);
    }

    #[test]
    fn open_boost_applies_while_open_only() {
        let mut index =
            FinderIndex::from_paths(&["b/main.rs", "a/main.rs"], FinderConfig::default());
        // Untouched and closed: display order breaks the fuzzy tie.
        let hits = index.query_at("main", 2, 5_000);
        assert_eq!(displays(&hits), vec!["a/main.rs", "b/main.rs"]);

        assert!(index.set_open_at(Path::new("b/main.rs"), true, 5_000));
        let hits = index.query_at("main", 2, 5_000);
        assert_eq!(hits[0].display, "b/main.rs");
        assert!(hits[0].open);
        assert_eq!(hits[0].boost, 32 + 24, "open bonus plus fresh recency");

        assert!(index.set_open_at(Path::new("b/main.rs"), false, 6_000));
        let hits = index.query_at("main", 2, 6_000);
        assert!(!hits[0].open || hits[0].display == "a/main.rs");
        let b_hit = hits.iter().find(|h| h.display == "b/main.rs").unwrap();
        assert!(!b_hit.open, "closed again");
        assert!(b_hit.boost < 32 + 24, "open bonus gone: {}", b_hit.boost);
    }

    #[test]
    fn empty_query_is_the_mru_list() {
        let mut index = FinderIndex::from_paths(&["c.rs", "a.rs", "b.rs"], FinderConfig::default());
        index.record_access_at(Path::new("a.rs"), 1_000);
        index.record_access_at(Path::new("c.rs"), 2_000);
        index.record_access_at(Path::new("b.rs"), 3_000);
        let hits = index.query_at("", 3, 3_000);
        assert_eq!(displays(&hits), vec!["b.rs", "c.rs", "a.rs"]);
        assert!(hits
            .iter()
            .all(|h| h.fuzzy_score == 0 && h.indices.is_empty()));

        // Untouched paths follow, in display order.
        let mut index = FinderIndex::from_paths(&["c.rs", "a.rs"], FinderConfig::default());
        index.record_access_at(Path::new("c.rs"), 1_000);
        let hits = index.query_at("", 2, 1_000);
        assert_eq!(displays(&hits), vec!["c.rs", "a.rs"]);
    }

    #[test]
    fn hits_carry_highlight_indices_and_smart_case() {
        let index = FinderIndex::from_paths(
            &["src/main.rs", "src/Mé.rs", "README.md"],
            FinderConfig::default(),
        );
        // "mrs" subsequence-matches both "src/main.rs" and the shorter
        // "src/Mé.rs"; the main.rs hit carries its tight indices.
        let hits = index.query_at("mrs", 4, 0);
        assert_eq!(hits.len(), 2);
        let main_hit = hits.iter().find(|h| h.display == "src/main.rs").unwrap();
        assert_eq!(main_hit.indices, vec![4, 9, 10]);
        assert_eq!(
            fuzzy_match("mrs", "src/main.rs").unwrap().score,
            main_hit.fuzzy_score
        );

        // Character (not byte) indices: `é` is one character.
        let hits = index.query_at("mé", 4, 0);
        assert_eq!(displays(&hits), vec!["src/Mé.rs"]);
        assert_eq!(hits[0].indices, vec![4, 5]);

        // Smart case is the fuzzy matcher's: uppercase query is sensitive.
        assert!(index.query_at("Main", 4, 0).is_empty());
        assert_eq!(index.query_at("main", 4, 0).len(), 1);
        assert!(index.query_at("zzz", 4, 0).is_empty());
        assert!(index.query_at("mrs", 0, 0).is_empty(), "limit 0");
    }

    #[test]
    fn touch_before_index_and_remove_readd_keep_recency() {
        let mut index = FinderIndex::new(FinderConfig::default());
        // Touched before the scan delivered the path.
        assert!(!index.record_access_at(Path::new("src/main.rs"), 7_000));
        assert!(!index.set_open_at(Path::new("src/other.rs"), true, 7_000));
        assert!(index.add(Path::new("src/main.rs")));
        assert!(index.add(Path::new("src/other.rs")));
        let main = index.entry(Path::new("src/main.rs")).unwrap();
        assert_eq!(main.last_access_ms(), Some(7_000));
        let other = index.entry(Path::new("src/other.rs")).unwrap();
        assert!(other.is_open());
        assert_eq!(other.last_access_ms(), Some(7_000));

        // Delete + recreate (atomic save) keeps the record.
        assert!(index.remove(Path::new("src/main.rs")));
        assert!(index.add(Path::new("src/main.rs")));
        assert_eq!(
            index
                .entry(Path::new("src/main.rs"))
                .unwrap()
                .last_access_ms(),
            Some(7_000)
        );
    }

    #[test]
    fn history_capacity_evicts_oldest_touch() {
        let config = FinderConfig {
            history_capacity: 2,
            ..FinderConfig::default()
        };
        let mut index = FinderIndex::new(config);
        index.record_access_at(Path::new("old.rs"), 1_000);
        index.record_access_at(Path::new("mid.rs"), 2_000);
        index.record_access_at(Path::new("new.rs"), 3_000);
        assert!(index.add(Path::new("old.rs")));
        assert!(index.add(Path::new("new.rs")));
        assert_eq!(
            index.entry(Path::new("old.rs")).unwrap().last_access_ms(),
            None,
            "oldest record evicted"
        );
        assert_eq!(
            index.entry(Path::new("new.rs")).unwrap().last_access_ms(),
            Some(3_000)
        );
        assert_eq!(index.history.len(), 2);
    }

    #[test]
    fn future_timestamps_count_as_just_accessed() {
        let mut index = FinderIndex::from_paths(&["a.rs"], FinderConfig::default());
        index.record_access_at(Path::new("a.rs"), 10_000);
        let hits = index.query_at("", 1, 0);
        assert_eq!(hits[0].boost, 24, "age clamps to zero, never negative");
    }

    #[test]
    fn sync_with_paths_diffs_and_preserves_survivors() {
        let mut index = FinderIndex::from_paths(
            &["src/a.rs", "src/b.rs", "src/gone.rs"],
            FinderConfig::default(),
        );
        index.record_access_at(Path::new("src/a.rs"), 4_000);
        let report = index.sync_with_paths(&["src/b.rs", "src/a.rs", "src/new.rs"]);
        assert_eq!(
            report,
            SyncReport {
                added: 1,
                removed: 1
            }
        );
        assert!(!index.contains(Path::new("src/gone.rs")));
        assert!(index.contains(Path::new("src/new.rs")));
        assert_eq!(
            index.entry(Path::new("src/a.rs")).unwrap().last_access_ms(),
            Some(4_000),
            "survivor keeps its touch state"
        );
        // A later sync that brings the removed path back restores its
        // (retained) history record.
        index.record_access_at(Path::new("src/gone.rs"), 3_000);
        let report = index.sync_with_paths(&["src/a.rs", "src/b.rs", "src/new.rs", "src/gone.rs"]);
        assert_eq!(report.added, 1);
        assert_eq!(
            index
                .entry(Path::new("src/gone.rs"))
                .unwrap()
                .last_access_ms(),
            Some(3_000)
        );

        index.clear();
        assert!(index.is_empty());
        assert!(index.add(Path::new("src/a.rs")));
        assert_eq!(
            index.entry(Path::new("src/a.rs")).unwrap().last_access_ms(),
            Some(4_000),
            "clear keeps history for the rebuild"
        );
    }

    #[test]
    fn finder_config_defaults_match_documented_values() {
        let config = FinderConfig::default();
        assert_eq!(config.open_boost, 32);
        assert_eq!(config.recency_boost, 24);
        assert_eq!(config.recency_half_life_ms, 24 * 60 * 60 * 1000);
        assert_eq!(config.history_capacity, 2048);
    }

    #[test]
    fn add_all_counts_only_newly_indexed_valid_paths() {
        let mut index = FinderIndex::new(FinderConfig::default());
        // Documented: returns how many paths were newly indexed, so a
        // duplicate and an escaping path do not count.
        assert_eq!(
            index.add_all(&["src/a.rs", "src/a.rs", "../bad.rs", "src/b.rs"]),
            2
        );
        assert_eq!(index.len(), 2);
        assert_eq!(index.add_all(&["src/a.rs", "src/c.rs"]), 1);
        assert_eq!(index.len(), 3);
    }

    #[test]
    fn zero_recency_half_life_decays_immediately() {
        // Documented: a zero half-life is treated as 1 ms, so the boost
        // halves 1 ms after access and is gone almost immediately.
        let config = FinderConfig {
            recency_half_life_ms: 0,
            ..FinderConfig::default()
        };
        let mut index = FinderIndex::from_paths(&["a.rs", "b.rs"], config);
        assert!(index.record_access_at(Path::new("b.rs"), 1_000));
        let boost_at = |now| {
            index
                .query_at("b.rs", 4, now)
                .iter()
                .find(|h| h.display == "b.rs")
                .unwrap()
                .boost
        };
        assert_eq!(boost_at(1_000), 24);
        assert_eq!(boost_at(1_001), 12);
        assert_eq!(boost_at(2_000), 0);
    }

    #[test]
    fn sync_with_empty_paths_clears_the_index() {
        let mut index = FinderIndex::from_paths(&["src/a.rs", "src/b.rs"], FinderConfig::default());
        let report = index.sync_with_paths(&[] as &[&str]);
        assert_eq!(
            report,
            SyncReport {
                added: 0,
                removed: 2
            }
        );
        assert!(index.is_empty());
        assert!(index.query_at("rs", 4, 0).is_empty());
    }

    // ---- scanner integration (issue #17) ----

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempTree {
        root: PathBuf,
    }

    impl TempTree {
        fn new(tag: &str) -> Self {
            let n = TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "kestrel-finder-test-{}-{tag}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn write(&self, rel: &str) {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, "x").unwrap();
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn test_scan_options() -> kestrel_project::ScanOptions {
        kestrel_project::ScanOptions {
            respect_global_gitignore: false,
            respect_parent_ignores: false,
            ..kestrel_project::ScanOptions::default()
        }
    }

    #[test]
    fn from_file_tree_indexes_files_only() {
        let fixture = TempTree::new("from-tree");
        fixture.write("src/main.rs");
        fixture.write("src/lib.rs");
        fixture.write("README.md");
        fixture.write(".gitignore");
        fixture.write("ignored.log");
        std::fs::write(fixture.root.join(".gitignore"), "*.log\n").unwrap();
        fixture.write("target/blob.bin");

        let tree = FileTree::scan(&fixture.root, &test_scan_options()).unwrap();
        let index = FinderIndex::from_file_tree(&tree, FinderConfig::default());
        assert!(index.contains(Path::new("src/main.rs")));
        assert!(index.contains(Path::new("README.md")));
        assert!(index.contains(Path::new(".gitignore")));
        assert!(
            !index.contains(Path::new("src")),
            "directories are not indexed"
        );
        assert!(!index.contains(Path::new("ignored.log")), "gitignored");
        assert!(
            !index.contains(Path::new("target/blob.bin")),
            "default-ignored dir"
        );
        assert_eq!(index.len(), 4);
        assert_eq!(index.query_at("mrs", 1, 0)[0].display, "src/main.rs");
    }

    #[test]
    fn sync_with_file_tree_tracks_rescans() {
        let fixture = TempTree::new("sync-tree");
        fixture.write("src/a.rs");
        fixture.write("src/b.rs");
        let options = test_scan_options();
        let mut tree = FileTree::scan(&fixture.root, &options).unwrap();
        let mut index = FinderIndex::from_file_tree(&tree, FinderConfig::default());
        index.record_access_at(Path::new("src/a.rs"), 9_000);

        fixture.write("src/c.rs");
        std::fs::remove_file(fixture.root.join("src/b.rs")).unwrap();
        tree.rescan_dir(Path::new("src"), &options).unwrap();
        let report = index.sync_with_file_tree(&tree);
        assert_eq!(
            report,
            SyncReport {
                added: 1,
                removed: 1
            }
        );
        assert!(index.contains(Path::new("src/c.rs")));
        assert!(!index.contains(Path::new("src/b.rs")));
        assert_eq!(
            index.entry(Path::new("src/a.rs")).unwrap().last_access_ms(),
            Some(9_000),
            "rescan sync preserves survivor touches"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_index_and_match_lossily() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let weird = OsString::from_vec(vec![b's', b'r', b'c', b'/', b'f', 0xFF, b'.', b'r', b's']);
        let mut index = FinderIndex::new(FinderConfig::default());
        assert!(index.add(Path::new(&weird)));
        let entry = index.entry(Path::new(&weird)).unwrap();
        assert_eq!(entry.path(), Path::new(&weird), "path bytes preserved");
        assert_eq!(entry.display(), "src/f\u{FFFD}.rs", "display is lossy");
        let hits = index.query_at("rs", 1, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, Path::new(&weird));
    }

    // ---- property tests ----

    const POOL: [&str; 6] = ["a.rs", "b.rs", "src/a.rs", "src/b.rs", "lib/c.rs", "x.txt"];

    fn pool_path(i: usize) -> PathBuf {
        PathBuf::from(POOL[i % POOL.len()])
    }

    /// One random index operation, applied to index and model alike.
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Add(usize),
        Remove(usize),
        Rename(usize, usize),
        RemoveUnder(usize),
        RenameUnder(usize, usize),
        Access(usize, u64),
        SetOpen(usize, bool, u64),
    }

    fn op_strategy() -> Gen<Op> {
        let idx = gens::usize_range(0..=POOL.len() - 1);
        gens::tuple((
            gens::u32_range(0..=6),
            idx.clone(),
            idx,
            gens::u64_range(0..=3),
            gens::bool(),
        ))
        .map(|(kind, a, b, t, flag)| {
            let at = 1_000 + t * 1_000;
            match kind {
                0 => Op::Add(a),
                1 => Op::Remove(a),
                2 => Op::Rename(a, b),
                3 => Op::RemoveUnder(a),
                4 => Op::Access(a, at),
                5 => Op::SetOpen(a, flag, at),
                _ => Op::RenameUnder(a, b),
            }
        })
    }

    /// The model: indexed set plus touch records, mirroring the index's
    /// documented semantics (history never evicts at this pool size:
    /// default capacity 2048 against 6 paths).
    #[derive(Default)]
    struct Model {
        present: HashSet<PathBuf>,
        touches: HashMap<PathBuf, TouchState>,
        next_seq: u64,
    }

    impl Model {
        fn alloc_seq(&mut self) -> u64 {
            // Mirrors `FinderIndex::alloc_seq`: hand out the current
            // value, then advance (counters start at 1 on both sides).
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            seq
        }

        fn touch_mut(&mut self, path: &Path) -> &mut TouchState {
            self.touches.entry(path.to_path_buf()).or_default()
        }

        fn apply(&mut self, op: Op) {
            match op {
                Op::Add(i) => {
                    self.present.insert(pool_path(i));
                }
                Op::Remove(i) => {
                    self.present.remove(&pool_path(i));
                }
                Op::Rename(a, b) => {
                    let (from, to) = (pool_path(a), pool_path(b));
                    if from == to {
                        return;
                    }
                    let mut merged = TouchState::default();
                    if self.present.remove(&from) {
                        if let Some(t) = self.touches.get(&from) {
                            merged = merged.merge(*t);
                        }
                    }
                    if let Some(t) = self.touches.remove(&from) {
                        merged = merged.merge(t);
                    }
                    if self.present.remove(&to) {
                        if let Some(t) = self.touches.get(&to) {
                            merged = merged.merge(*t);
                        }
                    }
                    if let Some(t) = self.touches.get(&to) {
                        merged = merged.merge(*t);
                    }
                    self.present.insert(to.clone());
                    if merged != TouchState::default() {
                        self.touches.insert(to, merged);
                    }
                }
                Op::RemoveUnder(i) => {
                    let prefix = pool_path(i);
                    self.present
                        .retain(|p| !(p == &prefix || p.starts_with(&prefix)));
                }
                Op::RenameUnder(a, b) => {
                    let (from, to) = (pool_path(a), pool_path(b));
                    if from == to {
                        return;
                    }
                    let affected: Vec<PathBuf> = self
                        .present
                        .iter()
                        .filter(|p| **p == from || p.starts_with(&from))
                        .cloned()
                        .collect();
                    for old in affected {
                        let new_path = to.join(old.strip_prefix(&from).unwrap());
                        self.present.remove(&old);
                        let mut merged = self.touches.remove(&old).unwrap_or_default();
                        if let Some(t) = self.touches.get(&new_path) {
                            merged = merged.merge(*t);
                        }
                        self.present.remove(&new_path);
                        self.present.insert(new_path.clone());
                        if merged != TouchState::default() {
                            self.touches.insert(new_path, merged);
                        }
                    }
                }
                Op::Access(i, at) => {
                    let seq = self.alloc_seq();
                    let touch = self.touch_mut(&pool_path(i));
                    touch.last_access_ms = Some(at);
                    touch.access_seq = seq;
                }
                Op::SetOpen(i, open, at) => {
                    let path = pool_path(i);
                    let mut record = self.touches.get(&path).copied().unwrap_or_default();
                    if open {
                        record.last_access_ms = Some(at);
                        record.access_seq = self.alloc_seq();
                    }
                    record.open = open;
                    self.touches.insert(path, record);
                }
            }
        }
    }

    fn apply_op(index: &mut FinderIndex, op: Op) {
        match op {
            Op::Add(i) => {
                index.add(&pool_path(i));
            }
            Op::Remove(i) => {
                index.remove(&pool_path(i));
            }
            Op::Rename(a, b) => {
                index.rename(&pool_path(a), &pool_path(b));
            }
            Op::RemoveUnder(i) => {
                index.remove_under(&pool_path(i));
            }
            Op::RenameUnder(a, b) => {
                index.rename_under(&pool_path(a), &pool_path(b));
            }
            Op::Access(i, at) => {
                index.record_access_at(&pool_path(i), at);
            }
            Op::SetOpen(i, flag, at) => {
                index.set_open_at(&pool_path(i), flag, at);
            }
        }
    }

    /// Random op sequences keep the index and the model in lockstep:
    /// same path set, same touch state per path.
    #[test]
    fn ops_match_model() {
        property(gens::vec(op_strategy(), 0..24), |_cx, ops: Vec<Op>| {
            let mut index = FinderIndex::from_paths(&POOL, FinderConfig::default());
            let mut model = Model::default();
            for path in &POOL {
                model.present.insert(PathBuf::from(path));
            }
            model.next_seq = 1; // both counters hand out 1, 2, 3, ...
            for &op in &ops {
                apply_op(&mut index, op);
                model.apply(op);
            }
            let indexed: HashSet<PathBuf> = index.paths().map(Path::to_path_buf).collect();
            prop_assert_eq!(&indexed, &model.present);
            prop_assert_eq!(index.len(), model.present.len());
            for path in &model.present {
                let entry = index.entry(path).expect("model path is indexed");
                let touch = model.touches.get(path).copied().unwrap_or_default();
                prop_assert_eq!(entry.touch, touch, "touch state for {:?}", path);
                prop_assert!(index.contains(path));
                prop_assert_eq!(entry.display(), &display_for_path(path));
            }
        })
        .runs(48)
        .failure_dir("none")
        .check();
    }

    type QueryCase = (Vec<usize>, String, usize, Vec<(usize, u64, bool)>);

    /// Query results are complete, correctly ordered, and carry
    /// indices that really select the query.
    #[test]
    fn query_invariants() {
        const QUERY_CHARS: &[char] = &['a', 'b', 'm', 'r', 's', 'x', 'A', 'B', '/', '_', '\\', '.'];
        property(
            gens::tuple((
                gens::vec(gens::usize_range(0..=POOL.len() - 1), 0..=POOL.len()),
                gens::string_of(gens::constant_from(QUERY_CHARS.iter().copied()), 0..=4),
                gens::usize_range(0..=6),
                gens::vec(
                    gens::tuple((
                        gens::usize_range(0..=POOL.len() - 1),
                        gens::u64_range(0..=3),
                        gens::bool(),
                    )),
                    0..6,
                ),
            )),
            |_cx, (seed_paths, query, limit, touches): QueryCase| {
                let mut index = FinderIndex::new(FinderConfig::default());
                let mut seen = HashSet::new();
                for &i in &seed_paths {
                    if seen.insert(i) {
                        index.add(&pool_path(i));
                    }
                }
                for &(i, t, open) in &touches {
                    index.record_access_at(&pool_path(i), 1_000 + t * 7_000);
                    if open {
                        index.set_open_at(&pool_path(i), true, 1_000 + t * 7_000 + 1);
                    }
                }
                let now = 50_000u64;
                let hits = index.query_at(&query, limit, now);

                // Completeness: every fuzzy match, capped at the limit.
                let matching: Vec<&FinderEntry> = index
                    .entries()
                    .filter(|e| fuzzy_match(&query, e.display()).is_some())
                    .collect();
                prop_assert_eq!(hits.len(), limit.min(matching.len()));

                // Ordering: best first by the documented ranking.
                let mut previous: Option<HeapHit<'_>> = None;
                for hit in &hits {
                    let entry = index.entry(hit.path).unwrap();
                    let current = HeapHit {
                        combined: hit.score,
                        fuzzy: hit.fuzzy_score,
                        boost: hit.boost,
                        seq: entry.touch.access_seq,
                        display: hit.display,
                        slot: index.entries().position(|e| e.path() == hit.path).unwrap(),
                    };
                    if let Some(prev) = &previous {
                        prop_assert_eq!(rank_cmp(prev, &current), Ordering::Less);
                    }
                    previous = Some(current);

                    // Score composition and highlight honesty.
                    prop_assert_eq!(hit.score, hit.fuzzy_score.saturating_add(hit.boost));
                    prop_assert_eq!(hit.boost, boost_for_touch(&entry.touch, &index.config, now));
                    let matched = fuzzy_match(&query, hit.display).unwrap();
                    prop_assert_eq!(hit.fuzzy_score, matched.score);
                    prop_assert_eq!(&hit.indices, &matched.indices);
                    prop_assert_eq!(hit.open, entry.is_open());
                    prop_assert_eq!(hit.last_access_ms, entry.last_access_ms());
                }

                // No omitted candidate outranks the worst returned hit.
                if hits.len() == limit && limit > 0 {
                    let worst = hits.last().unwrap();
                    let worst_entry = index.entry(worst.path).unwrap();
                    let worst_hit = HeapHit {
                        combined: worst.score,
                        fuzzy: worst.fuzzy_score,
                        boost: worst.boost,
                        seq: worst_entry.touch.access_seq,
                        display: worst.display,
                        slot: index
                            .entries()
                            .position(|e| e.path() == worst.path)
                            .unwrap(),
                    };
                    for entry in &matching {
                        if entry.path() == worst.path || hits.iter().any(|h| h.path == entry.path())
                        {
                            continue;
                        }
                        let fuzzy = fuzzy_match(&query, entry.display()).unwrap().score;
                        let boost = boost_for_touch(&entry.touch, &index.config, now);
                        let cand = HeapHit {
                            combined: fuzzy.saturating_add(boost),
                            fuzzy,
                            boost,
                            seq: entry.touch.access_seq,
                            display: entry.display(),
                            slot: index
                                .entries()
                                .position(|e| e.path() == entry.path())
                                .unwrap(),
                        };
                        prop_assert!(
                            rank_cmp(&cand, &worst_hit) != Ordering::Less,
                            "omitted {:?} outranks worst hit {:?}",
                            entry.path(),
                            worst.path
                        );
                    }
                }
            },
        )
        .runs(48)
        .failure_dir("none")
        .check();
    }
}
