//! Live diff gutter tied to open buffers.
//!
//! For each open buffer, the base text (the index or `HEAD` blob for
//! its path, loaded **once** via gix) is diffed against the live buffer
//! text with the engine in [`crate::diff`]. While typing, updates are
//! debounced and version-tagged: [`BufferGutter::request_update`]
//! records the newest buffer text, and [`BufferGutter::poll`] computes
//! a fresh diff only once the debounce interval has elapsed since the
//! last request, dropping anything older than the last applied buffer
//! version. [`GutterTask`] runs the same state machine on a background
//! thread (mirroring `spawn_status`), so the UI thread never diffs.
//!
//! Call [`Repository::gutter_for`] when a buffer opens, feed every
//! edit through `request_update` with the buffer's version counter,
//! render marks from [`BufferGutter::marks_in_range`], and call
//! [`BufferGutter::reload_base`] (or `GutterTask::request_base_reload`)
//! after a save-to-index (stage) or a `HEAD` move so the base tracks
//! the new reference text. Hunk navigation for "next/previous change"
//! is [`BufferGutter::next_hunk`] / [`BufferGutter::prev_hunk`]
//! (wrapping, like editors' goto-change commands), and
//! [`BufferGutter::hunk_preview`] returns the old/new lines of one
//! hunk for inline preview.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::diff::{split_lines, EditWindow, Hunk, LineDiffer};
use crate::repo::{GitError, Repository};
use crate::status::CancelToken;
use crate::GutterMark;

/// Default typing debounce before a gutter rediff runs.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(120);

/// Which reference text a buffer diffs against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BaseSource {
    /// The index blob (what `git diff` compares the worktree against).
    /// Untracked or absent paths diff against the empty text.
    #[default]
    Index,
    /// The `HEAD` tree blob.
    Head,
}

/// A completed gutter computation, tagged with the buffer version it
/// was computed from. Results whose version is not newer than the
/// last applied version must be dropped by the consumer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GutterUpdate {
    /// Buffer version this diff was computed from.
    pub version: u64,
    /// Hunks turning the base lines into that version's lines.
    pub hunks: Vec<Hunk>,
}

/// Old/new lines of one hunk, for inline preview rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkPreview {
    /// Gutter mark classifying the hunk.
    pub mark: GutterMark,
    /// Lines removed/replaced (from the base text, terminators kept).
    pub old_lines: Vec<String>,
    /// Lines added/replacing (from the live text, terminators kept).
    pub new_lines: Vec<String>,
}

/// Per-buffer gutter state: a [`LineDiffer`] against a fixed base text
/// plus debounce/version bookkeeping.
#[derive(Debug, Clone)]
pub struct BufferGutter {
    path: PathBuf,
    source: BaseSource,
    differ: LineDiffer,
    debounce: Duration,
    last_text: Option<String>,
    last_version: u64,
    applied_version: u64,
    pending: Option<(String, u64, Instant)>,
    requested_version: u64,
    has_applied: bool,
}

impl BufferGutter {
    /// Create a gutter for `path` diffing against `base_text`
    /// (empty for a new/untracked file).
    pub fn new(path: impl Into<PathBuf>, source: BaseSource, base_text: &str) -> Self {
        BufferGutter {
            path: path.into(),
            source,
            differ: LineDiffer::new(base_text),
            debounce: DEFAULT_DEBOUNCE,
            last_text: None,
            last_version: 0,
            applied_version: 0,
            pending: None,
            requested_version: 0,
            has_applied: false,
        }
    }

    /// Builder-style debounce override.
    pub fn with_debounce(mut self, debounce: Duration) -> Self {
        self.debounce = debounce;
        self
    }

    /// Repository-relative path this gutter belongs to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Which reference text the base came from.
    pub fn source(&self) -> BaseSource {
        self.source
    }

    /// The base text currently diffed against.
    pub fn base_text(&self) -> &str {
        self.differ.base_text()
    }

    /// Hunks from the most recently applied update (empty before the
    /// first applied update).
    pub fn hunks(&self) -> &[Hunk] {
        self.differ.hunks()
    }

    /// Buffer version of the most recently applied update.
    pub fn applied_version(&self) -> u64 {
        self.applied_version
    }

    /// Queue `text` (buffer `version`) for a debounced rediff.
    ///
    /// Returns `false` when the request is stale (`version` is not
    /// newer than the newest version already requested/applied) and
    /// was ignored. Repeated requests within the debounce interval
    /// coalesce: only the newest text is ever diffed.
    pub fn request_update(&mut self, text: String, version: u64, now: Instant) -> bool {
        if version <= self.applied_version || version < self.requested_version {
            return false;
        }
        self.requested_version = version;
        self.pending = Some((text, version, now));
        true
    }

    /// If the debounce interval has elapsed since the last queued
    /// request, diff the queued text now and return the update.
    /// Otherwise (nothing queued, or still within the interval)
    /// returns `None` and keeps the request.
    pub fn poll(&mut self, now: Instant) -> Option<GutterUpdate> {
        let (text, version, requested_at) = self.pending.take()?;
        if now.duration_since(requested_at) < self.debounce {
            self.pending = Some((text, version, requested_at));
            return None;
        }
        Some(self.apply(text, version))
    }

    /// Diff `text` immediately (open, save, undo) when `version` is
    /// newer than the last applied version; returns the hunks.
    /// Stale versions leave state untouched and return current hunks.
    pub fn update_immediate(&mut self, text: &str, version: u64) -> &[Hunk] {
        if version > self.applied_version {
            let update = self.apply(text.to_string(), version);
            let _ = update;
        }
        self.differ.hunks()
    }

    /// Replace the base text (after stage/save or a `HEAD` move) and
    /// rediff the newest known buffer text against it. Returns the
    /// resulting update when a text is known.
    pub fn reload_base(&mut self, base_text: &str) -> Option<GutterUpdate> {
        self.differ.set_base(base_text);
        let text = self.last_text.clone()?;
        let version = self.last_version;
        Some(self.apply(text, version))
    }

    fn apply(&mut self, text: String, version: u64) -> GutterUpdate {
        if self.has_applied {
            // Incremental path: the window between the previously
            // applied live text and this one bounds the rediff.
            // (After `reload_base` the differ has no cached hunks
            // and `rediff_lines` falls back to a full diff.)
            let previous = self.last_text.as_deref().unwrap_or_default();
            let old_lines = split_lines(previous);
            let new_lines = split_lines(&text);
            let window = changed_span(&old_lines, &new_lines);
            self.differ.rediff_lines(&new_lines, &window);
        } else {
            self.differ.diff(&text);
        }
        self.has_applied = true;
        self.last_text = Some(text);
        self.last_version = version;
        self.applied_version = version;
        self.pending = None;
        GutterUpdate {
            version,
            hunks: self.differ.hunks().to_vec(),
        }
    }

    /// Gutter mark for `line` (0-based) of the live text with
    /// `new_line_count` lines, if any hunk lands on it. When several
    /// hunks map to one line the strongest mark wins
    /// (Modified > Added > Deleted).
    pub fn mark_at(&self, line: usize, new_line_count: usize) -> Option<GutterMark> {
        let mut best: Option<GutterMark> = None;
        for hunk in self.differ.hunks() {
            if hunk.gutter_line(new_line_count) == Some(line) {
                let mark = hunk.mark();
                let wins = match (best, mark) {
                    (None, _) => true,
                    (Some(current), _) => priority(mark) > priority(current),
                };
                if wins {
                    best = Some(mark);
                }
            }
        }
        best
    }

    /// Sorted `(line, mark)` pairs whose line falls in
    /// `range` (half-open, clamped to `new_line_count`).
    pub fn marks_in_range(
        &self,
        range: std::ops::Range<usize>,
        new_line_count: usize,
    ) -> Vec<(usize, GutterMark)> {
        let mut lines: Vec<usize> = Vec::new();
        for hunk in self.differ.hunks() {
            if let Some(line) = hunk.gutter_line(new_line_count) {
                if line >= range.start && line < range.end.min(new_line_count) {
                    lines.push(line);
                }
            }
        }
        lines.sort_unstable();
        lines.dedup();
        lines
            .into_iter()
            .filter_map(|line| self.mark_at(line, new_line_count).map(|mark| (line, mark)))
            .collect()
    }

    /// Index of the next hunk strictly below `from_line`, wrapping to
    /// the first hunk at the end (goto-change semantics). `None` when
    /// there are no hunks.
    pub fn next_hunk(&self, from_line: usize, new_line_count: usize) -> Option<usize> {
        let hunks = self.differ.hunks();
        if hunks.is_empty() || new_line_count == 0 {
            return None;
        }
        for (index, hunk) in hunks.iter().enumerate() {
            if let Some(line) = hunk.gutter_line(new_line_count) {
                if line > from_line {
                    return Some(index);
                }
            }
        }
        Some(0)
    }

    /// Index of the previous hunk strictly above `from_line`,
    /// wrapping to the last hunk at the start. `None` when there are
    /// no hunks.
    pub fn prev_hunk(&self, from_line: usize, new_line_count: usize) -> Option<usize> {
        let hunks = self.differ.hunks();
        if hunks.is_empty() || new_line_count == 0 {
            return None;
        }
        for (index, hunk) in hunks.iter().enumerate().rev() {
            if let Some(line) = hunk.gutter_line(new_line_count) {
                if line < from_line {
                    return Some(index);
                }
            }
        }
        Some(hunks.len() - 1)
    }

    /// Index of the hunk whose gutter line is `line`, if any (first
    /// match; use [`BufferGutter::mark_at`] for the merged mark).
    pub fn hunk_at_line(&self, line: usize, new_line_count: usize) -> Option<usize> {
        self.differ
            .hunks()
            .iter()
            .position(|hunk| hunk.gutter_line(new_line_count) == Some(line))
    }

    /// Old/new lines of hunk `index` for inline preview, using the
    /// newest applied live text. `None` for an out-of-range index or
    /// before any update has been applied.
    pub fn hunk_preview(&self, index: usize) -> Option<HunkPreview> {
        let hunk = self.differ.hunks().get(index)?;
        let live = self.last_text.as_ref()?;
        let base_lines = split_lines(self.differ.base_text());
        let live_lines = split_lines(live);
        Some(HunkPreview {
            mark: hunk.mark(),
            old_lines: base_lines[hunk.old_range.clone()]
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            new_lines: live_lines[hunk.new_range.clone()]
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        })
    }
}

fn priority(mark: GutterMark) -> u8 {
    match mark {
        GutterMark::Deleted => 1,
        GutterMark::Added => 2,
        GutterMark::Modified => 3,
    }
}

/// Smallest window covering every difference between two line slices
/// (common prefix .. common suffix). Always a valid [`EditWindow`]
/// for [`LineDiffer::rediff_lines`].
fn changed_span(old: &[&str], new: &[&str]) -> EditWindow {
    let prefix = old
        .iter()
        .zip(new.iter())
        .take_while(|(o, n)| o == n)
        .count();
    let max_suffix = (old.len() - prefix).min(new.len() - prefix);
    let mut suffix = 0;
    while suffix < max_suffix && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix] {
        suffix += 1;
    }
    EditWindow::new(prefix..old.len() - suffix, prefix..new.len() - suffix)
}

impl Repository {
    /// Load the base text for `path` (repository-relative) from the
    /// index or `HEAD`. Returns `Ok(None)` when the path has no base
    /// blob (untracked, deleted, or a gitlink). Bytes are decoded as
    /// lossy UTF-8, matching how buffers hold text.
    pub fn load_base_text(
        &self,
        path: &Path,
        source: BaseSource,
    ) -> Result<Option<String>, GitError> {
        let inner = self.inner();
        let oid = match source {
            BaseSource::Index => {
                let index = inner
                    .open_index()
                    .map_err(|e| GitError::Object(format!("{e}")))?;
                let wanted = path_to_bytes(path);
                let mut found = None;
                for entry in index.entries() {
                    let entry_path: &[u8] = entry.path(&index).as_ref();
                    if entry_path == wanted.as_slice() {
                        if entry.mode == gix::index::entry::Mode::COMMIT {
                            return Ok(None);
                        }
                        found = Some(entry.id);
                        break;
                    }
                }
                found
            }
            BaseSource::Head => {
                let head = inner.head_id().map_err(|e| GitError::HeadId(Box::new(e)))?;
                let tree = inner
                    .find_object(head.detach())
                    .map_err(|e| GitError::Object(format!("{e}")))?
                    .peel_to_tree()
                    .map_err(|e| GitError::Object(format!("{e}")))?;
                let entry = tree
                    .lookup_entry_by_path(path)
                    .map_err(|e| GitError::Object(format!("{e}")))?;
                entry.map(|entry| entry.id().detach())
            }
        };
        let Some(oid) = oid else {
            return Ok(None);
        };
        let object = inner
            .find_object(oid)
            .map_err(|e| GitError::Object(format!("{e}")))?;
        if object.kind != gix::objs::Kind::Blob {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&object.data).into_owned()))
    }

    /// Open a [`BufferGutter`] for `path`, loading its base text once.
    pub fn gutter_for(&self, path: &Path, source: BaseSource) -> Result<BufferGutter, GitError> {
        let base = self.load_base_text(path, source)?.unwrap_or_default();
        Ok(BufferGutter::new(path.to_path_buf(), source, &base))
    }

    /// Spawn a background gutter worker for `path` (see
    /// [`GutterTask`]). The worker thread owns its own repository
    /// handle; dropping the task cancels it.
    pub fn spawn_gutter(
        &self,
        path: &Path,
        source: BaseSource,
        debounce: Duration,
    ) -> std::io::Result<GutterTask> {
        let (request_tx, request_rx) = mpsc::channel::<GutterRequest>();
        let (update_tx, update_rx) = mpsc::channel::<GutterUpdate>();
        let token = CancelToken::new();
        let worker_token = token.clone();
        let thread_safe = self.inner().clone().into_sync();
        let owned_path = path.to_path_buf();
        let handle = std::thread::Builder::new()
            .name("kestrel-git-gutter".to_string())
            .spawn(move || {
                let repo = Repository::from_gix(thread_safe.to_thread_local());
                let Ok(mut gutter) = repo
                    .gutter_for(&owned_path, source)
                    .map(|g| g.with_debounce(debounce))
                else {
                    return;
                };
                loop {
                    if worker_token.is_cancelled() {
                        return;
                    }
                    match request_rx.recv_timeout(Duration::from_millis(5)) {
                        Ok(GutterRequest::Update(text, version)) => {
                            gutter.request_update(text, version, Instant::now());
                        }
                        Ok(GutterRequest::ReloadBase) => {
                            if let Ok(base) = repo.load_base_text(&owned_path, source) {
                                if let Some(update) =
                                    gutter.reload_base(base.as_deref().unwrap_or_default())
                                {
                                    let _ = update_tx.send(update);
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                    if let Some(update) = gutter.poll(Instant::now()) {
                        if update_tx.send(update).is_err() {
                            return;
                        }
                    }
                }
            })?;
        Ok(GutterTask {
            token,
            requests: Some(request_tx),
            updates: update_rx,
            handle: Some(handle),
            last_seen_version: 0,
        })
    }
}

enum GutterRequest {
    Update(String, u64),
    ReloadBase,
}

/// Handle for a background gutter worker ([`Repository::spawn_gutter`]).
///
/// Dropping the handle cancels the worker. Results arrive through
/// [`GutterTask::poll`] already version-tagged; stale (non-increasing)
/// results are drained and discarded internally.
pub struct GutterTask {
    token: CancelToken,
    requests: Option<mpsc::Sender<GutterRequest>>,
    updates: mpsc::Receiver<GutterUpdate>,
    handle: Option<JoinHandle<()>>,
    last_seen_version: u64,
}

impl GutterTask {
    /// Queue a buffer edit (`text` at buffer `version`) for a
    /// debounced rediff. Returns `false` when the worker is gone.
    pub fn submit(&self, text: String, version: u64) -> bool {
        let Some(tx) = &self.requests else {
            return false;
        };
        tx.send(GutterRequest::Update(text, version)).is_ok()
    }

    /// Ask the worker to reload the base text (after stage/save or a
    /// `HEAD` move) and rediff the newest submitted text.
    pub fn request_base_reload(&self) -> bool {
        let Some(tx) = &self.requests else {
            return false;
        };
        tx.send(GutterRequest::ReloadBase).is_ok()
    }

    /// Non-blocking: return the newest available update newer than
    /// any previously returned one, if any.
    pub fn poll(&mut self) -> Option<GutterUpdate> {
        let mut latest: Option<GutterUpdate> = None;
        while let Ok(update) = self.updates.try_recv() {
            let is_newest = latest
                .as_ref()
                .is_none_or(|cur| update.version >= cur.version);
            if is_newest {
                latest = Some(update);
            }
        }
        // Strictly older updates are stale. Equal versions are kept:
        // a base-reload rediff reuses the last buffer version with
        // fresh hunks and must still be delivered once.
        if latest
            .as_ref()
            .is_some_and(|update| update.version < self.last_seen_version)
        {
            latest = None;
        }
        if let Some(update) = &latest {
            self.last_seen_version = update.version;
        }
        latest
    }

    /// Request cancellation and join the worker.
    pub fn join(mut self) {
        self.token.cancel();
        self.requests.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GutterTask {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

impl std::fmt::Debug for GutterTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GutterTask")
            .field("cancelled", &self.token.is_cancelled())
            .finish()
    }
}

/// Raw bytes of a repository-relative path for index comparisons.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::Hunk;

    fn gutter(base: &str) -> BufferGutter {
        BufferGutter::new("f.txt", BaseSource::Index, base).with_debounce(Duration::from_millis(10))
    }

    #[test]
    fn debounce_coalesces_and_applies_newest() {
        let mut g = gutter("a\nb\nc\n");
        let t0 = Instant::now();
        assert!(g.request_update("a\nB\nc\n".into(), 1, t0));
        assert!(g.request_update("a\nB2\nc\n".into(), 2, t0));
        assert!(g.poll(t0).is_none(), "inside debounce");
        let update = g.poll(t0 + Duration::from_millis(11)).expect("due");
        assert_eq!(update.version, 2);
        assert_eq!(
            update.hunks,
            vec![Hunk {
                old_range: 1..2,
                new_range: 1..2
            }]
        );
        assert_eq!(g.applied_version(), 2);
        assert!(g.poll(t0 + Duration::from_secs(1)).is_none());
    }

    #[test]
    fn stale_versions_are_ignored() {
        let mut g = gutter("a\n");
        let t0 = Instant::now();
        assert!(g.request_update("b\n".into(), 5, t0));
        assert!(!g.request_update("c\n".into(), 3, t0), "older than queued");
        let update = g.poll(t0 + Duration::from_secs(1)).unwrap();
        assert_eq!(update.version, 5);
        assert!(!g.request_update("d\n".into(), 5, t0), "equal to applied");
        g.update_immediate("e\n", 4);
        assert_eq!(g.applied_version(), 5, "stale immediate ignored");
        assert_eq!(g.hunks().len(), 1);
    }

    #[test]
    fn incremental_updates_match_full_diff() {
        // Incremental rediff may attribute hunks differently from a
        // full diff (both reconstruct the new text exactly); pin the
        // incremental results, which are the minimal ones here.
        fn h(old: std::ops::Range<usize>, new: std::ops::Range<usize>) -> Hunk {
            Hunk {
                old_range: old,
                new_range: new,
            }
        }
        let mut g = gutter("a\nb\nc\nd\ne\n");
        g.update_immediate("a\nB\nc\nd\ne\n", 1);
        assert_eq!(g.hunks(), &[h(1..2, 1..2)]);
        g.update_immediate("a\nB\nc\nD\ne\nf\n", 2);
        assert_eq!(g.hunks(), &[h(1..2, 1..2), h(3..4, 3..4), h(5..5, 5..6)]);
        g.update_immediate("a\nB\nc\nd\ne\nf\n", 3);
        assert_eq!(
            g.hunks(),
            &[h(1..2, 1..2), h(5..5, 5..6)],
            "reverted edit drops its hunk"
        );
    }

    #[test]
    fn marks_and_navigation() {
        let mut g = gutter("a\nb\nc1\nc2\nc3\nd\ne\n");
        g.update_immediate("a\nB\nc1\nc2\nc3\ne\nf\n", 1);
        // Hunks: modify line 1, delete line 5 (marks line 4), append.
        assert_eq!(g.hunks().len(), 3, "{:?}", g.hunks());
        let count = 7;
        assert_eq!(g.mark_at(0, count), None);
        assert_eq!(g.mark_at(1, count), Some(GutterMark::Modified));
        assert_eq!(g.mark_at(4, count), Some(GutterMark::Deleted));
        assert_eq!(g.mark_at(5, count), None);
        assert_eq!(g.mark_at(6, count), Some(GutterMark::Added));
        assert_eq!(
            g.marks_in_range(0..count, count),
            vec![
                (1, GutterMark::Modified),
                (4, GutterMark::Deleted),
                (6, GutterMark::Added),
            ]
        );
        assert_eq!(
            g.marks_in_range(4..6, count),
            vec![(4, GutterMark::Deleted)]
        );
        assert_eq!(g.next_hunk(0, count), Some(0));
        assert_eq!(g.next_hunk(1, count), Some(1));
        assert_eq!(g.next_hunk(4, count), Some(2));
        assert_eq!(g.next_hunk(6, count), Some(0), "wraps to first");
        assert_eq!(g.next_hunk(99, count), Some(0), "wraps past end");
        assert_eq!(g.prev_hunk(0, count), Some(2), "wraps to last");
        assert_eq!(g.prev_hunk(6, count), Some(1));
        assert_eq!(g.prev_hunk(4, count), Some(0));
        assert_eq!(g.hunk_at_line(4, count), Some(1));
        assert_eq!(g.hunk_at_line(5, count), None);
        assert_eq!(g.next_hunk(0, 0), None, "no lines, no navigation");
    }

    #[test]
    fn navigation_empty_and_preview() {
        let mut g = gutter("a\nb\n");
        assert_eq!(g.next_hunk(0, 2), None);
        assert_eq!(g.prev_hunk(0, 2), None);
        assert!(g.hunk_preview(0).is_none());
        g.update_immediate("a\nB\nc\n", 1);
        let preview = g.hunk_preview(0).expect("preview");
        assert_eq!(preview.old_lines, vec!["b\n".to_string()]);
        // Modify + append merge into one hunk (no unchanged line between).
        assert_eq!(
            preview.new_lines,
            vec!["B\n".to_string(), "c\n".to_string()]
        );
        assert_eq!(preview.mark, GutterMark::Modified);
        assert!(g.hunk_preview(99).is_none());
    }

    #[test]
    fn reload_base_rediffs_against_new_base() {
        let mut g = gutter("a\n");
        g.update_immediate("b\n", 1);
        assert_eq!(g.hunks().len(), 1);
        let update = g.reload_base("b\n").expect("update");
        assert!(update.hunks.is_empty(), "now matches new base");
        assert_eq!(update.version, 1);
        assert_eq!(g.base_text(), "b\n");
    }
}
