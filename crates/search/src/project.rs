//! Project-wide text search over a worktree.
//!
//! This module is the ripgrep-class engine behind Kestrel's project search:
//! literal or regex patterns (backed by the MIT/Unlicense `grep-regex`
//! matcher), case options, whole-word matching, include/exclude globs, and
//! traversal with the `ignore` crate's walker (which honours `.gitignore`,
//! `.ignore`, global ignore files and hidden-file rules). Files are scanned
//! with `grep-searcher`, which handles binary detection for us.
//!
//! Results are *streamed*: matches are delivered one line at a time as they
//! are found, so the first result can render long before a huge tree has
//! been fully scanned. Three consumption styles are offered:
//!
//! * [`search_with_sink`](crate::project::search_with_sink) — synchronous callback, deterministic order.
//! * [`search_streaming`](crate::project::search_streaming) — a background thread feeding a bounded channel,
//!   optionally walking in parallel. This is the style the editor UI uses:
//!   the search thread never blocks the UI thread, and dropping the
//!   receiver (or cancelling the token) stops the search promptly.
//! * [`collect_matches`](crate::project::collect_matches) — convenience collector for tests and tooling.
//!
//! Cancellation is cooperative and cheap: clone a
//! [`CancellationToken`](crate::project::CancellationToken) for
//! each search, call
//! [`CancellationToken::cancel`](crate::project::CancellationToken::cancel)
//! from any thread.
//!
//! [`preview_replace`](crate::project::preview_replace) / [`preview_replace_with_options`](crate::project::preview_replace_with_options) build the
//! replace-in-files *preview* model: they compute, per file and per line,
//! what the line would become after replacement. Nothing is written to disk;
//! applying replacements is a separate, later concern.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use grep_matcher::{Captures, Matcher};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder};
use grep_searcher::{Sink, SinkFinish, SinkMatch};
use ignore::{DirEntry, ParallelVisitor, ParallelVisitorBuilder, WalkBuilder, WalkState};

/// A thread-safe cancellation flag for a running search.
///
/// Cloning is cheap and all clones share one flag: cancelling any clone (or
/// the original) cancels the search. A search that observes cancellation
/// stops at the next file boundary and reports
/// [`SearchStats::cancelled`] as `true`; cancellation is not an error.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    /// Creates a fresh token that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels the search. Idempotent and safe to call from any thread.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

/// Whether the search pattern is a literal string or a regular expression.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PatternKind {
    /// The pattern matches exactly the given text. Regular-expression
    /// metacharacters such as `.`, `*` and `(` have no special meaning.
    /// Literal search is the default and the fastest path.
    #[default]
    Literal,
    /// The pattern is a regular expression in the syntax documented by the
    /// `regex` crate (`^`, `$`, character classes, groups, and so on).
    Regex,
}

/// How letter case is treated while matching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CaseSensitivity {
    /// Only exact-case matches.
    Sensitive,
    /// All matches regardless of case.
    Insensitive,
    /// Smart case (the default): matching is case-insensitive unless the
    /// pattern contains an uppercase letter, in which case it is sensitive.
    /// For literal patterns this is decided by inspecting the pattern text;
    /// for regex patterns the matcher decides from the literal characters
    /// appearing in the pattern, so e.g. `\p{Lu}` does not force sensitivity.
    #[default]
    Smart,
}

impl CaseSensitivity {
    /// Whether a search with this setting and `pattern` matches
    /// case-insensitively.
    ///
    /// ```
    /// use kestrel_search::project::CaseSensitivity;
    ///
    /// assert!(CaseSensitivity::Smart.is_insensitive_for("needle"));
    /// assert!(!CaseSensitivity::Smart.is_insensitive_for("Needle"));
    /// assert!(CaseSensitivity::Insensitive.is_insensitive_for("Needle"));
    /// ```
    pub fn is_insensitive_for(&self, pattern: &str) -> bool {
        match self {
            CaseSensitivity::Sensitive => false,
            CaseSensitivity::Insensitive => true,
            CaseSensitivity::Smart => !pattern.chars().any(char::is_uppercase),
        }
    }
}

/// Options controlling a project search.
///
/// Construct with [`SearchOptions::new`] (literal, smart case) or
/// [`SearchOptions::regex`], tweak fields or chain the `with_*`-style
/// builder methods, and pass by reference to the search functions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchOptions {
    /// The text or regular expression to search for. Must not be empty.
    pub pattern: String,
    /// Whether `pattern` is literal text or a regular expression.
    pub kind: PatternKind,
    /// Case handling; see [`CaseSensitivity`].
    pub case: CaseSensitivity,
    /// Only match occurrences that are not part of a larger word. A
    /// character adjacent to the match counts as a word character if it is
    /// alphanumeric or `_` (Unicode-aware).
    pub whole_word: bool,
    /// Glob patterns a file must match (at least one) to be searched. A glob
    /// without a `/` matches the file name at any depth (e.g. `*.rs`); a glob
    /// with a `/` matches against the path relative to the search root
    /// (e.g. `src/**/*.txt`). `*` does not cross `/`; use `**` for that.
    /// Empty means "search every file the walker yields".
    pub include_globs: Vec<String>,
    /// Glob patterns that exclude files from the search (same matching
    /// rules as `include_globs`). Exclusions win over inclusions.
    pub exclude_globs: Vec<String>,
    /// Maximum number of matched *lines* to deliver. `None` means unlimited.
    /// When the limit is reached the search stops early and
    /// [`SearchStats::truncated`] is set.
    pub max_results: Option<usize>,
    /// Whether to follow symlinked directories while walking. Symlinked
    /// files are always searched (opening them follows the link).
    pub follow_links: bool,
    /// Whether to search hidden files and directories (names starting with
    /// `.`). The `.git` directory itself is never searched, even with this
    /// enabled.
    pub search_hidden: bool,
    /// Whether to honour ignore files (`.ignore`, `.gitignore`, the global
    /// gitignore, and ignore files in parent directories). Note that
    /// `search_hidden` is independent of this flag.
    pub respect_ignore: bool,
    /// Walker parallelism for [`search_streaming`]: `0` means "auto" (the
    /// ignore walker chooses the worker count), `1` means sequential. Ignored by
    /// [`search_with_sink`] and [`collect_matches`], which are always
    /// sequential and therefore deterministic.
    pub threads: usize,
}

impl SearchOptions {
    /// Creates literal-search options with default settings (smart case,
    /// whole word off, ignore files respected, hidden files skipped).
    pub fn new(pattern: impl Into<String>) -> Self {
        Self::literal(pattern)
    }

    /// Creates options that treat `pattern` as literal text.
    pub fn literal(pattern: impl Into<String>) -> Self {
        SearchOptions {
            pattern: pattern.into(),
            kind: PatternKind::Literal,
            case: CaseSensitivity::Smart,
            whole_word: false,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            max_results: None,
            follow_links: false,
            search_hidden: false,
            respect_ignore: true,
            threads: 0,
        }
    }

    /// Creates options that treat `pattern` as a regular expression.
    pub fn regex(pattern: impl Into<String>) -> Self {
        let mut options = Self::literal(pattern);
        options.kind = PatternKind::Regex;
        options
    }

    /// Sets the case-sensitivity mode.
    pub fn with_case(mut self, case: CaseSensitivity) -> Self {
        self.case = case;
        self
    }

    /// Enables or disables whole-word matching.
    pub fn with_whole_word(mut self, yes: bool) -> Self {
        self.whole_word = yes;
        self
    }

    /// Adds an include glob (see [`SearchOptions::include_globs`]).
    pub fn with_include_glob(mut self, glob: impl Into<String>) -> Self {
        self.include_globs.push(glob.into());
        self
    }

    /// Adds an exclude glob (see [`SearchOptions::exclude_globs`]).
    pub fn with_exclude_glob(mut self, glob: impl Into<String>) -> Self {
        self.exclude_globs.push(glob.into());
        self
    }

    /// Caps the number of matched lines delivered.
    pub fn with_max_results(mut self, max_results: usize) -> Self {
        self.max_results = Some(max_results);
        self
    }

    /// Sets walker parallelism for streaming searches (see
    /// [`SearchOptions::threads`]).
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }
}

/// A byte range within a single line: `start..end` in bytes from the start
/// of the line (without its line terminator). Ranges index into
/// [`SearchMatch::line`] as delivered; for lines that contain invalid UTF-8
/// that string is a lossy conversion of the file's bytes, with U+FFFD
/// substitutions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MatchRange {
    /// Inclusive byte offset of the match start.
    pub start: usize,
    /// Exclusive byte offset of the match end.
    pub end: usize,
}

impl MatchRange {
    /// Creates a range `start..end`.
    pub fn new(start: usize, end: usize) -> Self {
        MatchRange { start, end }
    }

    /// Length of the range in bytes (`end - start`, saturating at 0).
    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// Whether the range is zero-width (e.g. a match of `$` or `\b`).
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// One matched line: the file, its 1-based line number, the line text
/// (without the line terminator), and every match range on that line, in
/// ascending order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    /// Path of the file containing the match.
    pub path: PathBuf,
    /// 1-based line number.
    pub line_number: u64,
    /// The matched line, without its trailing `\n` or `\r\n`.
    pub line: String,
    /// All match ranges on this line, in ascending order.
    pub ranges: Vec<MatchRange>,
}

impl SearchMatch {
    /// The first (leftmost) match range on this line, if any.
    pub fn first_range(&self) -> Option<MatchRange> {
        self.ranges.first().copied()
    }

    /// The matched text for `range`, when `range` lands on char boundaries
    /// of [`SearchMatch::line`]. Returns `None` otherwise.
    pub fn matched_text(&self, range: MatchRange) -> Option<&str> {
        self.line.get(range.start..range.end)
    }
}

/// Aggregate counters for a finished (or stopped) search.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchStats {
    /// Files actually opened and scanned.
    pub files_searched: u64,
    /// Files that produced at least one matched line (and were not skipped).
    pub files_with_matches: u64,
    /// Matched lines delivered to the sink/receiver.
    pub matched_lines: u64,
    /// Individual match ranges delivered (one matched line can hold several).
    pub total_matches: u64,
    /// Sum of bytes scanned across searched files, as reported by the
    /// underlying searcher.
    pub bytes_searched: u64,
    /// Files/directories skipped due to I/O errors (unreadable files,
    /// walker errors). Such files never abort the search.
    pub files_skipped: u64,
    /// Whether the search stopped because the token was cancelled.
    pub cancelled: bool,
    /// Whether the search stopped early: the `max_results` cap was hit, the
    /// sink returned `false`, or (streaming) the receiver was dropped.
    pub truncated: bool,
}

/// Errors that abort a search before it starts. Per-file I/O problems do not
/// abort a search; they are counted in [`SearchStats::files_skipped`].
#[derive(Debug)]
pub enum SearchError {
    /// The pattern is empty. An empty query matches nothing useful and is
    /// almost certainly a caller bug (e.g. a search box that has not been
    /// typed into yet).
    EmptyPattern,
    /// The regular expression (or literal, which cannot fail in practice)
    /// could not be compiled. Carries the matcher's error message.
    InvalidRegex(String),
    /// An include/exclude glob could not be compiled. Carries the offending
    /// pattern and the glob error.
    InvalidGlob {
        /// The glob pattern that failed to compile.
        pattern: String,
        /// The underlying glob error message.
        message: String,
    },
    /// The search root does not exist.
    RootNotFound(PathBuf),
    /// An I/O error outside the per-file scan (e.g. checking the root).
    Io(io::Error),
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SearchError::EmptyPattern => write!(f, "search pattern is empty"),
            SearchError::InvalidRegex(msg) => write!(f, "invalid search pattern: {msg}"),
            SearchError::InvalidGlob { pattern, message } => {
                write!(f, "invalid glob {pattern:?}: {message}")
            }
            SearchError::RootNotFound(path) => {
                write!(f, "search root does not exist: {}", path.display())
            }
            SearchError::Io(err) => write!(f, "search I/O error: {err}"),
        }
    }
}

impl std::error::Error for SearchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SearchError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for SearchError {
    fn from(err: io::Error) -> Self {
        SearchError::Io(err)
    }
}

/// The validated, owned parts of a search: everything that can fail before
/// the search starts (root check, pattern compile, glob compile). Built
/// synchronously on the caller's thread; the [`Shared`] state that workers
/// use is assembled from it on whichever thread runs the search, which is
/// what lets the caller's sink stay a scoped borrow.
struct Prepared {
    root_is_file: bool,
    matcher: RegexMatcher,
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
}

#[derive(Default)]
struct CountState {
    matched_lines: u64,
    total_matches: u64,
}

fn lock_counts(counts: &Mutex<CountState>) -> MutexGuard<'_, CountState> {
    counts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// State shared by every worker of one search.
///
/// The sink is a scoped borrow: sequential searches lend a closure that
/// borrows the caller's `FnMut`, and the streaming search lends a closure
/// owned by its own thread. [`Shared::emit`] layers counting, the result
/// cap, and cancellation on top of it.
struct Shared<'s> {
    root: PathBuf,
    root_is_file: bool,
    options: SearchOptions,
    matcher: RegexMatcher,
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
    token: CancellationToken,
    sink: &'s (dyn Fn(SearchMatch) -> bool + Send + Sync),
    counts: Mutex<CountState>,
    files_searched: AtomicU64,
    // Distinct files with matches, incremented by the per-file sink
    // on its first delivered line (see `ForwardSink::flush`) instead
    // of a `HashSet<PathBuf>` insert (path clone + hash) per match.
    files_with_matches: AtomicU64,
    bytes_searched: AtomicU64,
    files_skipped: AtomicU64,
    truncated: AtomicBool,
}

impl<'s> Shared<'s> {
    fn new(
        root: PathBuf,
        prepared: Prepared,
        options: SearchOptions,
        token: CancellationToken,
        sink: &'s (dyn Fn(SearchMatch) -> bool + Send + Sync),
    ) -> Self {
        let truncated = options.max_results == Some(0);
        Shared {
            root,
            root_is_file: prepared.root_is_file,
            options,
            matcher: prepared.matcher,
            include: prepared.include,
            exclude: prepared.exclude,
            token,
            sink,
            counts: Mutex::new(CountState::default()),
            files_searched: AtomicU64::new(0),
            files_with_matches: AtomicU64::new(0),
            bytes_searched: AtomicU64::new(0),
            files_skipped: AtomicU64::new(0),
            // A zero cap truncates before anything is delivered.
            truncated: AtomicBool::new(truncated),
        }
    }

    /// Counts and delivers one matched line, enforcing cancellation and
    /// the result cap. Returns whether the search should continue.
    /// `first_in_file` marks the sink's first delivered line for its
    /// file, for the distinct-files counter. Taking the match by
    /// value lets the streaming sink hand it to its channel without
    /// cloning the line and ranges first.
    fn emit(&self, matched: SearchMatch, first_in_file: bool) -> bool {
        if self.token.is_cancelled() {
            return false;
        }
        let over_limit = {
            let mut counts = lock_counts(&self.counts);
            if matches!(self.options.max_results, Some(max) if counts.matched_lines >= max as u64) {
                self.truncated.store(true, Ordering::Relaxed);
                return false;
            }
            counts.matched_lines += 1;
            counts.total_matches += matched.ranges.len() as u64;
            matches!(self.options.max_results, Some(max) if counts.matched_lines >= max as u64)
        };
        if first_in_file {
            self.files_with_matches.fetch_add(1, Ordering::Relaxed);
        }
        let keep_going = (self.sink)(matched);
        if over_limit || !keep_going {
            self.truncated.store(true, Ordering::Relaxed);
        }
        keep_going && !over_limit
    }

    fn limit_reached(&self) -> bool {
        match self.options.max_results {
            Some(max) => lock_counts(&self.counts).matched_lines >= max as u64,
            None => false,
        }
    }

    fn stopped(&self) -> bool {
        self.token.is_cancelled() || self.truncated.load(Ordering::Relaxed) || self.limit_reached()
    }

    fn stats(&self) -> SearchStats {
        let counts = lock_counts(&self.counts);
        SearchStats {
            files_searched: self.files_searched.load(Ordering::Relaxed),
            files_with_matches: self.files_with_matches.load(Ordering::Relaxed),
            matched_lines: counts.matched_lines,
            total_matches: counts.total_matches,
            bytes_searched: self.bytes_searched.load(Ordering::Relaxed),
            files_skipped: self.files_skipped.load(Ordering::Relaxed),
            cancelled: self.token.is_cancelled(),
            truncated: self.truncated.load(Ordering::Relaxed),
        }
    }

    fn path_included(&self, path: &Path) -> bool {
        if let Some(exclude) = &self.exclude {
            if glob_matches(exclude, &self.root, path) {
                return false;
            }
        }
        match &self.include {
            Some(include) => glob_matches(include, &self.root, path),
            None => true,
        }
    }

    fn search_one(&self, searcher: &mut Searcher, path: &Path) {
        self.files_searched.fetch_add(1, Ordering::Relaxed);
        let mut sink = ForwardSink {
            shared: self,
            path: path.to_path_buf(),
            pending: None,
            counted_in_file: false,
        };
        if searcher
            .search_path(&self.matcher, path, &mut sink)
            .is_err()
        {
            self.files_skipped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// `grep-searcher` sink that turns raw matched lines into [`SearchMatch`]
/// values and forwards them to the shared counting sink.
///
/// `SinkMatch` carries no match ranges, so ranges are recomputed by running
/// the matcher over the (terminator-stripped) line — the same approach the
/// grep printer uses. Consecutive `matched` calls for one line (the
/// searcher may report a line once per match) are merged into a single
/// [`SearchMatch`].
struct ForwardSink<'a, 's> {
    shared: &'a Shared<'s>,
    path: PathBuf,
    pending: Option<SearchMatch>,
    /// Whether this file's first delivered line already counted the
    /// file in `files_with_matches`. A sink instance serves exactly
    /// one file, so this is the distinct-file tracking the old
    /// `HashSet<PathBuf>` did, without cloning/hashing paths.
    counted_in_file: bool,
}

impl ForwardSink<'_, '_> {
    /// Delivers the buffered line, if any. Returns whether to continue.
    fn flush(&mut self) -> bool {
        match self.pending.take() {
            Some(matched) => {
                let first_in_file = !self.counted_in_file;
                // Set before emit: if emit declines (limit/cancel) the
                // search stops, so no later line of this file flushes.
                self.counted_in_file = true;
                self.shared.emit(matched, first_in_file)
            }
            None => true,
        }
    }
}

impl Sink for ForwardSink<'_, '_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        let line_bytes = strip_line_terminator(mat.bytes());
        // Ranges are computed on the lossily-decoded line (identical to the
        // raw bytes for valid UTF-8): the Unicode matcher rejects invalid
        // UTF-8 haystacks, and delivered ranges should index into the
        // delivered `line` string either way.
        let line_cow = String::from_utf8_lossy(line_bytes);
        let mut ranges = Vec::new();
        self.shared
            .matcher
            .find_iter(line_cow.as_bytes(), |m| {
                ranges.push(MatchRange::new(m.start(), m.end()));
                true
            })
            .map_err(|err| io::Error::other(err.to_string()))?;
        // Delivered ranges must land on char boundaries of the delivered
        // line (the documented contract, and what highlight/replace
        // slicing assumes). Empty-matching patterns (`x*`, `\n?`, `$`)
        // can report zero-width matches at byte offsets inside a
        // multi-byte character, and byte-mode regexes (`(?-u).`) can
        // match partial characters outright — drop those ranges.
        ranges.retain(|range| {
            line_cow.is_char_boundary(range.start) && line_cow.is_char_boundary(range.end)
        });
        if ranges.is_empty() {
            // The searcher matched only the line terminator itself (e.g. a
            // pattern of `\n`); there is no in-line range to report.
            return Ok(true);
        }
        let line_number = mat.line_number().unwrap_or(0);
        let same_line = matches!(&self.pending, Some(p) if p.line_number == line_number);
        if same_line {
            let pending = self.pending.as_mut().expect("checked above");
            for range in ranges {
                if pending
                    .ranges
                    .last()
                    .is_none_or(|last| range.start >= last.end)
                {
                    pending.ranges.push(range);
                }
            }
            return Ok(true);
        }
        let keep_going = self.flush();
        if keep_going {
            self.pending = Some(SearchMatch {
                path: self.path.clone(),
                line_number,
                line: line_cow.into_owned(),
                ranges,
            });
        }
        Ok(keep_going)
    }

    fn finish(&mut self, _searcher: &Searcher, finish: &SinkFinish) -> Result<(), io::Error> {
        self.shared
            .bytes_searched
            .fetch_add(finish.byte_count(), Ordering::Relaxed);
        let _ = self.flush();
        Ok(())
    }
}

/// Strips one trailing line terminator (`\n`, `\r\n`, or a lone `\r`).
fn strip_line_terminator(line: &[u8]) -> &[u8] {
    match line.last() {
        Some(b'\n') => {
            let without_lf = &line[..line.len() - 1];
            match without_lf.last() {
                Some(b'\r') => &without_lf[..without_lf.len() - 1],
                _ => without_lf,
            }
        }
        Some(b'\r') => &line[..line.len() - 1],
        _ => line,
    }
}

fn build_matcher(options: &SearchOptions) -> Result<RegexMatcher, SearchError> {
    if options.pattern.is_empty() {
        return Err(SearchError::EmptyPattern);
    }
    let mut builder = RegexMatcherBuilder::new();
    builder.case_insensitive(options.case == CaseSensitivity::Insensitive);
    builder.case_smart(options.case == CaseSensitivity::Smart);
    builder.word(options.whole_word);
    // `^`/`$` anchor at line boundaries within the line being searched.
    builder.multi_line(true);
    if options.kind == PatternKind::Literal {
        builder.fixed_strings(true);
    }
    builder
        .build(&options.pattern)
        .map_err(|err| SearchError::InvalidRegex(err.to_string()))
}

fn build_globset(patterns: &[String]) -> Result<Option<GlobSet>, SearchError> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|err| SearchError::InvalidGlob {
                pattern: pattern.clone(),
                message: err.to_string(),
            })?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|err| SearchError::InvalidGlob {
            pattern: patterns.join(", "),
            message: err.to_string(),
        })
        .map(Some)
}

/// Whether `set` matches `path` relative to `root` or by bare file name
/// (the latter is what makes `*.rs` match at any depth).
fn glob_matches(set: &GlobSet, root: &Path, path: &Path) -> bool {
    let relative = path.strip_prefix(root).unwrap_or(path);
    if !set.matches(relative).is_empty() {
        return true;
    }
    match relative.file_name() {
        Some(name) => !set.matches(Path::new(name)).is_empty(),
        None => false,
    }
}

/// Checks the root exists and returns whether it is a single file.
fn validate_root(root: &Path) -> Result<bool, SearchError> {
    match std::fs::metadata(root) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Err(SearchError::RootNotFound(root.to_path_buf()))
        }
        Err(err) => Err(SearchError::Io(err)),
    }
}

fn build_searcher() -> Searcher {
    SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(0))
        .build()
}

/// Builds the ignore-crate walker shared by sequential and parallel runs.
fn walk_builder(root: &Path, options: &SearchOptions) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    // Set every filter explicitly instead of `standard_filters`, so the
    // interactions between `respect_ignore` and `search_hidden` are clear.
    builder.standard_filters(false);
    builder.hidden(!options.search_hidden);
    builder.ignore(options.respect_ignore);
    builder.git_ignore(options.respect_ignore);
    builder.git_global(options.respect_ignore);
    builder.parents(options.respect_ignore);
    builder.follow_links(options.follow_links);
    // The `.git` directory is never searched, even with ignore files and
    // hidden-file filtering disabled: its internals are binary packfiles.
    let root = root.to_path_buf();
    builder.filter_entry(move |entry| {
        !(entry.depth() > 0 && entry.path() != root.as_path() && entry.file_name() == ".git")
    });
    builder
}

fn is_searchable(entry: &DirEntry) -> bool {
    match entry.file_type() {
        Some(file_type) => file_type.is_file() || file_type.is_symlink(),
        None => false,
    }
}

fn run_sequential(shared: &Shared<'_>) {
    if shared.root_is_file {
        if !shared.stopped() && shared.path_included(&shared.root) {
            let mut searcher = build_searcher();
            shared.search_one(&mut searcher, &shared.root.clone());
        }
        return;
    }
    let mut builder = walk_builder(&shared.root, &shared.options);
    builder.sort_by_file_path(|a, b| a.cmp(b));
    let mut searcher = build_searcher();
    for entry in builder.build() {
        if shared.stopped() {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                shared.files_skipped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        if entry.depth() == 0 || !is_searchable(&entry) {
            continue;
        }
        let path = entry.path().to_path_buf();
        if !shared.path_included(&path) {
            continue;
        }
        shared.search_one(&mut searcher, &path);
    }
}

struct SharedVisitor<'s> {
    shared: &'s Shared<'s>,
    searcher: Searcher,
}

impl ParallelVisitor for SharedVisitor<'_> {
    fn visit(&mut self, entry: Result<DirEntry, ignore::Error>) -> WalkState {
        if self.shared.stopped() {
            return WalkState::Quit;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                self.shared.files_skipped.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            }
        };
        if entry.depth() == 0 || !is_searchable(&entry) {
            return WalkState::Continue;
        }
        let path = entry.path().to_path_buf();
        if self.shared.path_included(&path) {
            let shared = self.shared;
            shared.search_one(&mut self.searcher, &path);
        }
        if self.shared.stopped() {
            WalkState::Quit
        } else {
            WalkState::Continue
        }
    }
}

struct SharedVisitorBuilder<'s> {
    shared: &'s Shared<'s>,
}

impl<'s> ParallelVisitorBuilder<'s> for SharedVisitorBuilder<'s> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(SharedVisitor {
            shared: self.shared,
            searcher: build_searcher(),
        })
    }
}

fn run_parallel(shared: &Shared<'_>) {
    let mut builder = walk_builder(&shared.root, &shared.options);
    builder.threads(shared.options.threads);
    let parallel = builder.build_parallel();
    let mut visitor_builder = SharedVisitorBuilder { shared };
    parallel.visit(&mut visitor_builder);
}

/// Runs a prepared search. `parallel` is honoured only for directory roots
/// with `threads != 1`; everything else takes the deterministic path.
fn run_dispatch(shared: &Shared<'_>, parallel: bool) {
    if parallel && !shared.root_is_file && shared.options.threads != 1 {
        run_parallel(shared);
    } else {
        run_sequential(shared);
    }
}

/// Validates the root, pattern, and globs. This is where all synchronous
/// errors (empty pattern, bad regex, bad glob, missing root) come from.
fn prepare(root: &Path, options: &SearchOptions) -> Result<Prepared, SearchError> {
    Ok(Prepared {
        root_is_file: validate_root(root)?,
        matcher: build_matcher(options)?,
        include: build_globset(&options.include_globs)?,
        exclude: build_globset(&options.exclude_globs)?,
    })
}

/// Searches `root` (a directory tree, or a single file) and delivers each
/// matched line to `sink` in deterministic (sorted-path) order.
///
/// * `sink` returning `false` stops the search early.
/// * Cancelling `token` stops the search at the next file boundary.
/// * [`SearchOptions::max_results`] caps the number of matched lines
///   delivered.
///
/// Binary files are detected by the underlying searcher and skipped: a file
/// containing a NUL byte before any match produces no matches.
pub fn search_with_sink(
    root: &Path,
    options: &SearchOptions,
    token: &CancellationToken,
    sink: &mut (dyn FnMut(&SearchMatch) -> bool + Send),
) -> Result<SearchStats, SearchError> {
    let prepared = prepare(root, options)?;
    // Adapt the caller's `FnMut` to the shared `Fn` sink behind a mutex.
    // The search is sequential, so the lock is uncontended; it exists only
    // to satisfy the shared-sink shape used by the parallel walker.
    let sink = Mutex::new(sink);
    let adapter = |matched: SearchMatch| {
        let mut guard = sink.lock().unwrap_or_else(|p| p.into_inner());
        let f: &mut (dyn FnMut(&SearchMatch) -> bool + Send) = &mut **guard;
        f(&matched)
    };
    Ok(run_prepared(
        root, prepared, options, token, false, &adapter,
    ))
}

/// Runs a prepared search with an owned-match sink and returns its
/// stats. `parallel` selects the parallel walker for directory roots
/// (see [`run_dispatch`]).
fn run_prepared(
    root: &Path,
    prepared: Prepared,
    options: &SearchOptions,
    token: &CancellationToken,
    parallel: bool,
    sink: &(dyn Fn(SearchMatch) -> bool + Send + Sync),
) -> SearchStats {
    let shared = Shared::new(
        root.to_path_buf(),
        prepared,
        options.clone(),
        token.clone(),
        sink,
    );
    run_dispatch(&shared, parallel);
    shared.stats()
}

/// Searches `root` and collects every matched line into a `Vec`,
/// sorted by (path, line number).
///
/// Directory roots are scanned with the parallel walker (unless
/// `threads == 1`, a result cap is set, or the root is a single file,
/// which keep the deterministic sequential path so truncation picks
/// exactly the first matches in sorted order); results are sorted
/// afterwards, so the returned order matches the sequential scan
/// either way. Intended for tests, tooling, and small trees — the
/// editor UI should prefer [`search_streaming`] so a huge result set
/// does not have to fit in memory before anything can be shown.
pub fn collect_matches(
    root: &Path,
    options: &SearchOptions,
    token: &CancellationToken,
) -> Result<(Vec<SearchMatch>, SearchStats), SearchError> {
    let prepared = prepare(root, options)?;
    let parallel = !prepared.root_is_file && options.max_results.is_none() && options.threads != 1;
    if parallel {
        return collect_parallel_sorted(root, prepared, options, token);
    }
    let collected: Mutex<Vec<SearchMatch>> = Mutex::new(Vec::new());
    let sink = |matched: SearchMatch| {
        collected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(matched);
        true
    };
    let stats = run_prepared(root, prepared, options, token, false, &sink);
    let matches = collected
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Ok((matches, stats))
}

/// Parallel collector for directory roots: walks once in sorted-path
/// order, then searches contiguous chunks of the path list on
/// scoped worker threads and concatenates the per-chunk results.
/// Chunk order is path order, so the output matches the sequential
/// collector exactly with no result sort (sorting 50k matches by
/// `Path` cost more than the walk saved). Each worker runs its own
/// [`Shared`] state over clones of the prepared matcher/globs and
/// merges stats at the end. Only called when no result cap is set,
/// so workers never race a truncation limit.
fn collect_parallel_sorted(
    root: &Path,
    prepared: Prepared,
    options: &SearchOptions,
    token: &CancellationToken,
) -> Result<(Vec<SearchMatch>, SearchStats), SearchError> {
    // Walk phase: the same sorted, filtered file list the sequential
    // path searches.
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut files_skipped: u64 = 0;
    {
        let mut builder = walk_builder(root, options);
        builder.sort_by_file_path(|a, b| a.cmp(b));
        for entry in builder.build() {
            if token.is_cancelled() {
                break;
            }
            match entry {
                Ok(entry) => {
                    if entry.depth() == 0 || !is_searchable(&entry) {
                        continue;
                    }
                    let path = entry.path().to_path_buf();
                    let included = match &prepared.exclude {
                        Some(exclude) if glob_matches(exclude, root, &path) => false,
                        _ => match &prepared.include {
                            Some(include) => glob_matches(include, root, &path),
                            None => true,
                        },
                    };
                    if included {
                        paths.push(path);
                    }
                }
                Err(_) => files_skipped += 1,
            }
        }
    }
    if token.is_cancelled() {
        return Ok((
            Vec::new(),
            SearchStats {
                files_skipped,
                cancelled: true,
                ..SearchStats::default()
            },
        ));
    }

    let workers = if options.threads == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    } else {
        options.threads
    }
    .clamp(1, 16)
    .min(paths.len().max(1));
    let chunk_size = paths.len().div_ceil(workers.max(1));
    // Clone the prepared matcher/globs per worker before scoping.
    let prepared_per_worker: Vec<Prepared> = (0..workers)
        .map(|_| Prepared {
            root_is_file: false,
            matcher: prepared.matcher.clone(),
            include: prepared.include.clone(),
            exclude: prepared.exclude.clone(),
        })
        .collect();
    let chunks: Vec<&[PathBuf]> = paths.chunks(chunk_size.max(1)).collect();

    let per_worker: Vec<(Vec<SearchMatch>, SearchStats)> = std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .iter()
            .zip(prepared_per_worker)
            .map(|(chunk, prepared_w)| {
                let root = root.to_path_buf();
                let options = options.clone();
                let token = token.clone();
                scope.spawn(move || {
                    let collected: Mutex<Vec<SearchMatch>> = Mutex::new(Vec::new());
                    let sink = |matched: SearchMatch| {
                        collected
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(matched);
                        true
                    };
                    let shared = Shared::new(root, prepared_w, options, token, &sink);
                    let mut searcher = build_searcher();
                    for path in *chunk {
                        if shared.stopped() {
                            break;
                        }
                        shared.search_one(&mut searcher, path);
                    }
                    let stats = shared.stats();
                    let matches = collected
                        .into_inner()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    (matches, stats)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("search worker panicked"))
            .collect()
    });

    let mut matches: Vec<SearchMatch> = Vec::new();
    let mut stats = SearchStats {
        files_skipped,
        ..SearchStats::default()
    };
    for (worker_matches, worker_stats) in per_worker {
        matches.extend(worker_matches);
        stats.files_searched += worker_stats.files_searched;
        stats.files_with_matches += worker_stats.files_with_matches;
        stats.matched_lines += worker_stats.matched_lines;
        stats.total_matches += worker_stats.total_matches;
        stats.bytes_searched += worker_stats.bytes_searched;
        stats.files_skipped += worker_stats.files_skipped;
        stats.cancelled |= worker_stats.cancelled;
        stats.truncated |= worker_stats.truncated;
    }
    Ok((matches, stats))
}

/// A running streaming search: matches arrive on `receiver` from a
/// background thread.
///
/// Drain `receiver` until it disconnects (the search thread exited), or
/// call [`SearchStream::cancel`] and keep draining — a bounded channel
/// means the search thread may be blocked trying to deliver a match, and
/// only draining (or dropping the whole stream) lets it observe the
/// cancellation. Finish with [`SearchStream::join`] to collect the final
/// [`SearchStats`]. Dropping the stream without joining detaches the
/// search thread; dropping the receiver makes its sends fail, which stops
/// the search with [`SearchStats::truncated`].
pub struct SearchStream {
    /// Channel of matched lines, in the order they were found. With
    /// parallel walking the order between files is unspecified; lines
    /// within one file are always in ascending line-number order.
    pub receiver: std::sync::mpsc::Receiver<SearchMatch>,
    handle: Option<JoinHandle<SearchStats>>,
    token: CancellationToken,
}

impl SearchStream {
    /// Requests cancellation of the underlying search.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Whether the search thread has finished (and its result is ready for
    /// [`SearchStream::join`]).
    pub fn is_finished(&self) -> bool {
        self.handle
            .as_ref()
            .map(|h| h.is_finished())
            .unwrap_or(true)
    }

    /// Waits for the search thread and returns its final stats. The
    /// receiver is dropped by this call, so drain it first if you want
    /// every match.
    pub fn join(mut self) -> Result<SearchStats, SearchError> {
        match self.handle.take() {
            Some(handle) => match handle.join() {
                Ok(stats) => Ok(stats),
                Err(_) => Err(SearchError::Io(io::Error::other("search thread panicked"))),
            },
            None => Ok(SearchStats::default()),
        }
    }
}

/// Starts a streaming search on a background thread with a bounded channel
/// of the given capacity (see [`search_streaming`] for semantics). The
/// capacity bounds how many matched lines can sit in memory undelivered;
/// when full, the search thread blocks (backpressure) until the consumer
/// receives more.
pub fn search_streaming_with_capacity(
    root: &Path,
    options: &SearchOptions,
    token: &CancellationToken,
    capacity: usize,
) -> Result<SearchStream, SearchError> {
    // Validation errors surface here, synchronously, before spawning.
    let prepared = prepare(root, options)?;
    let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
    let root = root.to_path_buf();
    let options = options.clone();
    let token = token.clone();
    let stream_token = token.clone();
    let handle = std::thread::spawn(move || {
        let channel_sink = |matched: SearchMatch| sender.send(matched).is_ok();
        let shared = Shared::new(root, prepared, options, token, &channel_sink);
        run_dispatch(&shared, true);
        shared.stats()
    });
    Ok(SearchStream {
        receiver,
        handle: Some(handle),
        token: stream_token,
    })
}

/// Starts a streaming search on a background thread and delivers matches
/// over a channel as they are found.
///
/// Pattern/glob validation and root checks happen synchronously, before
/// the thread is spawned, so configuration errors are returned by this
/// call rather than on the thread. Walker parallelism follows
/// [`SearchOptions::threads`] (`0` = auto).
///
/// ```
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// use kestrel_search::project::{search_streaming, SearchOptions, CancellationToken};
/// use std::path::Path;
///
/// let options = SearchOptions::literal("TODO").with_whole_word(true);
/// let stream = search_streaming(Path::new("."), &options, &CancellationToken::new())?;
/// for matched in stream.receiver.iter() {
///     println!("{}:{}: {}", matched.path.display(), matched.line_number, matched.line);
/// }
/// let stats = stream.join()?;
/// println!("{} matches in {} files", stats.total_matches, stats.files_with_matches);
/// # Ok(()) }
/// ```
pub fn search_streaming(
    root: &Path,
    options: &SearchOptions,
    token: &CancellationToken,
) -> Result<SearchStream, SearchError> {
    search_streaming_with_capacity(root, options, token, 256)
}

/// One line of a replace preview: what the line was, what it would become,
/// and where the matches are in the *original* line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineReplacePreview {
    /// 1-based line number.
    pub line_number: u64,
    /// The line as found (without terminator).
    pub original: String,
    /// The line after replacing every range with the replacement text
    /// (with `$` template expansion applied when the search was a regex;
    /// see [`preview_replace_with_options`]).
    pub replaced: String,
    /// Match ranges in `original`, ascending.
    pub ranges: Vec<MatchRange>,
}

/// All line previews for one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileReplacePreview {
    /// Path of the file that would change.
    pub path: PathBuf,
    /// One entry per matched line, in ascending line-number order.
    pub lines: Vec<LineReplacePreview>,
}

/// The replace-in-files preview model: the full effect of a replacement,
/// computed without touching the filesystem.
///
/// Build one from search results with [`preview_replace`] (literal
/// replacement text) or [`preview_replace_with_options`] (regex template
/// expansion), show it to the user for confirmation, and — in a later
/// issue — apply it. Files that would not change are not listed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplacePreview {
    /// Per-file previews, in the order files first appeared in the input.
    pub files: Vec<FileReplacePreview>,
    /// Number of files that would change.
    pub total_files: usize,
    /// Total number of match ranges that would be replaced.
    pub total_matches: usize,
}

/// Builds a replace preview in which every match range is replaced by the
/// literal text `replacement` (a `$` in `replacement` has no special
/// meaning). This is exact for literal searches.
///
/// `matches` is expected to come from [`search_with_sink`],
/// [`collect_matches`] or [`search_streaming`]; ranges are trusted to be
/// in bounds, but overlapping or out-of-bounds ranges (from hand-built
/// input) are handled defensively: overlapping ranges after the first are
/// skipped and ranges are clamped to the line.
///
/// ```
/// use kestrel_search::project::{preview_replace, MatchRange, SearchMatch};
/// use std::path::PathBuf;
///
/// let matches = vec![SearchMatch {
///     path: PathBuf::from("src/main.rs"),
///     line_number: 3,
///     line: "let needle = 1;".to_string(),
///     ranges: vec![MatchRange::new(4, 10)],
/// }];
/// let preview = preview_replace(&matches, "haystack");
/// assert_eq!(preview.total_files, 1);
/// assert_eq!(preview.total_matches, 1);
/// assert_eq!(preview.files[0].lines[0].replaced, "let haystack = 1;");
/// ```
pub fn preview_replace(matches: &[SearchMatch], replacement: &str) -> ReplacePreview {
    build_preview(matches, &|_, _| replacement.as_bytes().to_vec())
}

/// Builds a replace preview honouring `options`: for
/// [`PatternKind::Regex`] searches, `replacement` is a template in which
/// `$name` / `${name}` / `$1` refer to capture groups of each match
/// (`$0` is the whole match, `$$` is a literal `$`, unknown names expand
/// to the empty string — the same rules as the `regex` crate). For
/// [`PatternKind::Literal`] searches this is identical to
/// [`preview_replace`].
///
/// Returns [`SearchError::InvalidRegex`] if the pattern in `options` no
/// longer compiles.
pub fn preview_replace_with_options(
    matches: &[SearchMatch],
    options: &SearchOptions,
    replacement: &str,
) -> Result<ReplacePreview, SearchError> {
    let matcher = build_matcher(options)?;
    let replacement_for = |matched: &SearchMatch, range: MatchRange| -> Vec<u8> {
        if options.kind == PatternKind::Regex {
            expand_template(&matcher, matched.line.as_bytes(), range, replacement)
                .unwrap_or_else(|| replacement.as_bytes().to_vec())
        } else {
            replacement.as_bytes().to_vec()
        }
    };
    Ok(build_preview(matches, &replacement_for))
}

/// Groups matches by file (first-appearance order; parallel streams can
/// interleave files) and splices each line independently.
fn build_preview(
    matches: &[SearchMatch],
    replacement_for: &dyn Fn(&SearchMatch, MatchRange) -> Vec<u8>,
) -> ReplacePreview {
    let mut files: Vec<FileReplacePreview> = Vec::new();
    let mut total_matches = 0usize;
    for matched in matches {
        let index = match files.iter().position(|f| f.path == matched.path) {
            Some(index) => index,
            None => {
                files.push(FileReplacePreview {
                    path: matched.path.clone(),
                    lines: Vec::new(),
                });
                files.len() - 1
            }
        };
        // Count only ranges actually spliced (#838): the doc says
        // "ranges that would be replaced", and splice_line skips
        // overlapping/reversed/out-of-bounds hand-built ranges.
        let (replaced, spliced) = splice_line(&matched.line, &matched.ranges, |range| {
            replacement_for(matched, range)
        });
        total_matches += spliced;
        files[index].lines.push(LineReplacePreview {
            line_number: matched.line_number,
            original: matched.line.clone(),
            replaced,
            ranges: matched.ranges.clone(),
        });
    }
    for file in &mut files {
        file.lines.sort_by_key(|line| line.line_number);
    }
    ReplacePreview {
        total_files: files.len(),
        total_matches,
        files,
    }
}

/// Replaces every (non-overlapping, in-bounds) range in `line` with the
/// bytes produced by `replacement_for`. Overlapping ranges after the first
/// and out-of-bounds ranges are skipped, and ends are clamped to the line,
/// so hand-built matches cannot cause a panic. Splicing is byte-based; for
/// valid inputs the result is valid UTF-8.
fn splice_line(
    line: &str,
    ranges: &[MatchRange],
    replacement_for: impl Fn(MatchRange) -> Vec<u8>,
) -> (String, usize) {
    let bytes = line.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut cursor = 0usize;
    let mut spliced = 0usize;
    for range in ranges {
        if range.end < range.start || range.start < cursor || range.start > bytes.len() {
            continue;
        }
        let end = range.end.min(bytes.len());
        out.extend_from_slice(&bytes[cursor..range.start]);
        out.extend_from_slice(&replacement_for(*range));
        cursor = end;
        spliced += 1;
    }
    out.extend_from_slice(&bytes[cursor..]);
    (String::from_utf8_lossy(&out).into_owned(), spliced)
}

/// Expands a `$`-template against the captures of the match at `range` in
/// `haystack`. Returns `None` (caller falls back to a literal replacement)
/// when the captures at that position are not exactly `range`.
fn expand_template(
    matcher: &RegexMatcher,
    haystack: &[u8],
    range: MatchRange,
    template: &str,
) -> Option<Vec<u8>> {
    let mut captures = matcher.new_captures().ok()?;
    if !matcher
        .captures_at(haystack, range.start, &mut captures)
        .ok()?
    {
        return None;
    }
    let whole = captures.as_match();
    if whole.start() != range.start || whole.end() != range.end {
        return None;
    }
    let mut out = Vec::new();
    captures.interpolate(
        |name| matcher.capture_index(name),
        haystack,
        template.as_bytes(),
        &mut out,
    );
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("kestrel-search-test-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Fixture { root }
        }

        fn write(&self, rel: &str, contents: &str) -> PathBuf {
            self.write_bytes(rel, contents.as_bytes())
        }

        fn write_bytes(&self, rel: &str, contents: &[u8]) -> PathBuf {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, contents).unwrap();
            path
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.root.join(rel)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn collect(root: &Path, options: &SearchOptions) -> (Vec<SearchMatch>, SearchStats) {
        collect_matches(root, options, &CancellationToken::new()).unwrap()
    }

    fn rel_paths(root: &Path, matches: &[SearchMatch]) -> Vec<String> {
        let mut v: Vec<String> = matches
            .iter()
            .map(|m| {
                m.path
                    .strip_prefix(root)
                    .unwrap_or(&m.path)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn empty_regex_matches_never_split_a_char() {
        // Regression (fuzz crash): pattern `\n?` matches empty at every
        // byte offset, including inside the multi-byte chars below.
        // Delivered ranges must stay on char boundaries.
        let fx = Fixture::new();
        fx.write("a.txt", "\u{e9}\u{1f600}x\n");
        let options = SearchOptions::regex("\\n?");
        let (matches, _) = collect(&fx.root, &options);
        assert!(
            !matches.is_empty(),
            "boundary empty matches still delivered"
        );
        for matched in &matches {
            for range in &matched.ranges {
                assert!(
                    matched.line.is_char_boundary(range.start),
                    "start {range:?}"
                );
                assert!(matched.line.is_char_boundary(range.end), "end {range:?}");
                assert!(matched.matched_text(*range).is_some());
            }
        }
    }

    #[test]
    fn literal_search_reports_file_line_and_ranges() {
        let fx = Fixture::new();
        fx.write(
            "src/main.rs",
            "fn main() {}\nlet needle = 1;\nlet other = needle + needle;\n",
        );
        fx.write("notes.txt", "nothing here\n");
        let (matches, stats) = collect(
            &fx.root,
            &SearchOptions::literal("needle").with_case(CaseSensitivity::Sensitive),
        );
        assert_eq!(matches.len(), 2);
        let first = &matches[0];
        assert_eq!(first.path, fx.path("src/main.rs"));
        assert_eq!(first.line_number, 2);
        assert_eq!(first.line, "let needle = 1;");
        assert_eq!(first.ranges, vec![MatchRange::new(4, 10)]);
        assert_eq!(first.matched_text(first.ranges[0]), Some("needle"));
        assert_eq!(matches[1].line_number, 3);
        assert_eq!(
            matches[1].ranges,
            vec![MatchRange::new(12, 18), MatchRange::new(21, 27)]
        );
        assert_eq!(stats.files_searched, 2);
        assert_eq!(stats.files_with_matches, 1);
        assert_eq!(stats.matched_lines, 2);
        assert_eq!(stats.total_matches, 3);
        assert!(!stats.cancelled && !stats.truncated);
    }

    #[test]
    fn literal_search_treats_metacharacters_literally() {
        let fx = Fixture::new();
        fx.write("a.txt", "a.c abc aac\ncall foo(bar)\n");
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("a.c").with_case(CaseSensitivity::Sensitive),
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].ranges, vec![MatchRange::new(0, 3)]);
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("foo(").with_case(CaseSensitivity::Sensitive),
        );
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn regex_search_supports_groups_and_anchors() {
        let fx = Fixture::new();
        fx.write("a.rs", "fn main() {}\nxx fn helper()\nfn other() {}\n");
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::regex("^fn (\\w+)").with_case(CaseSensitivity::Sensitive),
        );
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].line_number, 1);
        assert_eq!(matches[0].ranges, vec![MatchRange::new(0, 7)]);
        assert_eq!(matches[1].line_number, 3);
    }

    #[test]
    fn invalid_regex_and_empty_pattern_are_errors() {
        let fx = Fixture::new();
        fx.write("a.txt", "hello\n");
        let err = collect_matches(
            &fx.root,
            &SearchOptions::regex("("),
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert!(matches!(err, SearchError::InvalidRegex(_)), "{err:?}");
        for options in [SearchOptions::literal(""), SearchOptions::regex("")] {
            let err = collect_matches(&fx.root, &options, &CancellationToken::new()).unwrap_err();
            assert!(matches!(err, SearchError::EmptyPattern), "{err:?}");
        }
    }

    #[test]
    fn case_modes() {
        let fx = Fixture::new();
        fx.write("a.txt", "Foo foo FOO\n");
        let count = |options: &SearchOptions| {
            collect(&fx.root, options)
                .0
                .iter()
                .map(|m| m.ranges.len())
                .sum::<usize>()
        };
        assert_eq!(
            count(&SearchOptions::literal("Foo").with_case(CaseSensitivity::Sensitive)),
            1
        );
        assert_eq!(
            count(&SearchOptions::literal("Foo").with_case(CaseSensitivity::Insensitive)),
            3
        );
        // Smart: all-lowercase pattern is insensitive, mixed case sensitive.
        assert_eq!(count(&SearchOptions::literal("foo")), 3);
        assert_eq!(count(&SearchOptions::literal("Foo")), 1);
        assert!(CaseSensitivity::Smart.is_insensitive_for("foo2_"));
        assert!(!CaseSensitivity::Smart.is_insensitive_for("foO"));
    }

    #[test]
    fn whole_word_excludes_partial_words() {
        let fx = Fixture::new();
        fx.write("a.txt", "cat cats concatenate cat, (cat) my_cat cat2\n");
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("cat")
                .with_case(CaseSensitivity::Sensitive)
                .with_whole_word(true),
        );
        assert_eq!(matches.len(), 1);
        // "cat", "cat,", "(cat)" — but not cats/concatenate/my_cat/cat2.
        assert_eq!(matches[0].ranges.len(), 3);
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::regex("cat")
                .with_case(CaseSensitivity::Sensitive)
                .with_whole_word(true),
        );
        assert_eq!(matches[0].ranges.len(), 3);
    }

    #[test]
    fn include_globs_match_name_at_any_depth_and_paths() {
        let fx = Fixture::new();
        fx.write("src/main.rs", "needle\n");
        fx.write("top.rs", "needle\n");
        fx.write("src/deep/readme.txt", "needle\n");
        fx.write("other/note.txt", "needle\n");

        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("needle").with_include_glob("*.rs"),
        );
        assert_eq!(
            rel_paths(&fx.root, &matches),
            vec!["src/main.rs".to_string(), "top.rs".to_string()]
        );

        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("needle").with_include_glob("src/**/*.txt"),
        );
        assert_eq!(
            rel_paths(&fx.root, &matches),
            vec!["src/deep/readme.txt".to_string()]
        );
    }

    #[test]
    fn exclude_globs_win_over_includes() {
        let fx = Fixture::new();
        fx.write("keep.rs", "needle\n");
        fx.write("skip.rs", "needle\n");
        fx.write("gen/out.rs", "needle\n");
        let options = SearchOptions::literal("needle")
            .with_include_glob("*.rs")
            .with_exclude_glob("skip.rs")
            .with_exclude_glob("gen/**");
        let (matches, _) = collect(&fx.root, &options);
        assert_eq!(rel_paths(&fx.root, &matches), vec!["keep.rs".to_string()]);
    }

    #[test]
    fn invalid_glob_is_an_error_before_search() {
        let fx = Fixture::new();
        fx.write("a.txt", "needle\n");
        let options = SearchOptions::literal("needle").with_include_glob("[");
        let err = collect_matches(&fx.root, &options, &CancellationToken::new()).unwrap_err();
        assert!(
            matches!(err, SearchError::InvalidGlob { ref pattern, .. } if pattern == "["),
            "{err:?}"
        );
    }

    #[test]
    fn ignore_files_hidden_files_and_git_dir() {
        let fx = Fixture::new();
        fx.write(".git/HEAD", "needle in git internals\n");
        fx.write(".gitignore", "ignored.txt\n");
        fx.write("ignored.txt", "needle\n");
        fx.write(".hidden.txt", "needle\n");
        fx.write("visible.txt", "needle\n");

        // Defaults: .gitignore honoured, hidden skipped, .git skipped.
        let (matches, _) = collect(&fx.root, &SearchOptions::literal("needle"));
        assert_eq!(
            rel_paths(&fx.root, &matches),
            vec!["visible.txt".to_string()]
        );

        // Searching hidden files still skips .git internals.
        let mut options = SearchOptions::literal("needle");
        options.search_hidden = true;
        let (matches, _) = collect(&fx.root, &options);
        assert_eq!(
            rel_paths(&fx.root, &matches),
            vec![".hidden.txt".to_string(), "visible.txt".to_string()]
        );

        // Ignoring ignore files finds ignored.txt too (but still not .git).
        options.respect_ignore = false;
        let (matches, _) = collect(&fx.root, &options);
        assert_eq!(
            rel_paths(&fx.root, &matches),
            vec![
                ".hidden.txt".to_string(),
                "ignored.txt".to_string(),
                "visible.txt".to_string()
            ]
        );
    }

    #[test]
    fn binary_files_produce_no_matches() {
        let fx = Fixture::new();
        fx.write_bytes("bin.dat", b"\x00\x01 needle\nneedle\n");
        fx.write("text.txt", "needle\n");
        let (matches, stats) = collect(&fx.root, &SearchOptions::literal("needle"));
        assert_eq!(rel_paths(&fx.root, &matches), vec!["text.txt".to_string()]);
        assert_eq!(stats.files_with_matches, 1);
    }

    #[test]
    fn crlf_lines_are_stripped_and_ranges_are_in_line_coordinates() {
        let fx = Fixture::new();
        fx.write_bytes("a.txt", b"foo\r\nbar foo\r\nlast foo");
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("foo").with_case(CaseSensitivity::Sensitive),
        );
        assert_eq!(matches.len(), 3);
        assert_eq!(matches[1].line, "bar foo");
        assert_eq!(matches[1].ranges, vec![MatchRange::new(4, 7)]);
        assert_eq!(matches[2].line_number, 3);
    }

    #[test]
    fn non_utf8_lines_do_not_panic() {
        let fx = Fixture::new();
        fx.write_bytes("a.txt", b"\xff needle\xff \xff\nplain needle\n");
        fx.write("bom.txt", "\u{feff}needle\n");
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("needle").with_case(CaseSensitivity::Sensitive),
        );
        assert_eq!(matches.len(), 3);
        assert!(matches[0].line.contains("needle"));
        assert!(matches[0].line.contains('\u{fffd}'));
        // A UTF-8 BOM is stripped by the searcher, not part of line 1.
        let bom = matches.iter().find(|m| m.line == "needle").unwrap();
        assert_eq!(bom.ranges, vec![MatchRange::new(0, 6)]);
    }

    #[test]
    fn empty_and_no_match_trees_report_zeroes() {
        let fx = Fixture::new();
        fx.write("empty.txt", "");
        fx.write("a.txt", "nothing\n");
        let (matches, stats) = collect(&fx.root, &SearchOptions::literal("needle"));
        assert!(matches.is_empty());
        assert_eq!(stats.files_searched, 2);
        assert_eq!(stats.files_with_matches, 0);
        assert_eq!(stats.total_matches, 0);
    }

    #[test]
    fn nonexistent_root_is_an_error() {
        let missing = std::env::temp_dir().join("kestrel-search-does-not-exist-xyz");
        let err = collect_matches(
            &missing,
            &SearchOptions::literal("needle"),
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err, SearchError::RootNotFound(ref p) if p == &missing),
            "{err:?}"
        );
    }

    #[test]
    fn single_file_root_searches_that_file() {
        let fx = Fixture::new();
        let file = fx.write("a.txt", "needle\n");
        let (matches, _) = collect(&file, &SearchOptions::literal("needle"));
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, file);
        let (matches, _) = collect(
            &file,
            &SearchOptions::literal("needle").with_include_glob("*.rs"),
        );
        assert!(matches.is_empty());
    }

    #[test]
    fn sink_false_and_max_results_stop_early() {
        let fx = Fixture::new();
        fx.write("a.txt", "needle\n".repeat(5).as_str());
        let mut delivered = 0usize;
        let stats = search_with_sink(
            &fx.root,
            &SearchOptions::literal("needle"),
            &CancellationToken::new(),
            &mut |_| {
                delivered += 1;
                delivered < 2
            },
        )
        .unwrap();
        assert_eq!(delivered, 2);
        assert!(stats.truncated);

        let (matches, stats) = collect(
            &fx.root,
            &SearchOptions::literal("needle").with_max_results(3),
        );
        assert_eq!(matches.len(), 3);
        assert!(stats.truncated);
        assert_eq!(stats.total_matches, 3);
    }

    #[test]
    fn pre_cancelled_token_delivers_nothing() {
        let fx = Fixture::new();
        fx.write("a.txt", "needle\n");
        let token = CancellationToken::new();
        token.cancel();
        let (matches, stats) =
            collect_matches(&fx.root, &SearchOptions::literal("needle"), &token).unwrap();
        assert!(matches.is_empty());
        assert!(stats.cancelled);
    }

    #[test]
    fn streaming_delivers_all_matches_and_joins_stats() {
        let fx = Fixture::new();
        for i in 0..60 {
            fx.write(&format!("dir{i}/f.txt"), "needle\nnope\nneedle\n");
        }
        let stream = search_streaming(
            &fx.root,
            &SearchOptions::literal("needle").with_threads(0),
            &CancellationToken::new(),
        )
        .unwrap();
        let mut matches: Vec<SearchMatch> = stream.receiver.iter().collect();
        let stats = stream.join().unwrap();
        assert_eq!(matches.len(), 120);
        assert_eq!(stats.files_searched, 60);
        assert_eq!(stats.files_with_matches, 60);
        assert_eq!(stats.total_matches, 120);
        assert!(!stats.cancelled && !stats.truncated);
        matches.sort_by_key(|m| (m.path.clone(), m.line_number));
        let mut expected: Vec<PathBuf> =
            (0..60).map(|i| fx.path(&format!("dir{i}/f.txt"))).collect();
        expected.sort();
        let got: Vec<PathBuf> = matches.iter().map(|m| m.path.clone()).collect();
        let mut got_unique = got.clone();
        got_unique.dedup();
        assert_eq!(got_unique, expected);
    }

    #[test]
    fn streaming_single_thread_matches_sequential_order() {
        let fx = Fixture::new();
        fx.write("b.txt", "needle\n");
        fx.write("a.txt", "needle\nneedle\n");
        let stream = search_streaming(
            &fx.root,
            &SearchOptions::literal("needle").with_threads(1),
            &CancellationToken::new(),
        )
        .unwrap();
        let streamed: Vec<SearchMatch> = stream.receiver.iter().collect();
        stream.join().unwrap();
        let (sequential, _) = collect(&fx.root, &SearchOptions::literal("needle"));
        assert_eq!(streamed, sequential);
    }

    #[test]
    fn collect_matches_parallel_equals_sequential() {
        // Default threads (0 = auto) takes the parallel collector;
        // it must return exactly the sequential scan's matches in
        // the same (path, line) order, with the same stats.
        let fx = Fixture::new();
        for dir in 0..6 {
            for file in 0..10 {
                fx.write(
                    &format!("dir{dir}/sub/file{file}.txt"),
                    "needle\nnope\nx needle y\n",
                );
            }
        }
        fx.write("top.txt", "needle needle\n");
        let parallel = collect(
            &fx.root,
            &SearchOptions::literal("needle").with_case(CaseSensitivity::Sensitive),
        );
        let sequential = collect(
            &fx.root,
            &SearchOptions::literal("needle")
                .with_case(CaseSensitivity::Sensitive)
                .with_threads(1),
        );
        assert_eq!(parallel.0, sequential.0);
        assert_eq!(parallel.1, sequential.1);
        assert_eq!(parallel.1.files_with_matches, 61);
    }

    #[test]
    fn streaming_cancellation_mid_search_stops_delivery() {
        let fx = Fixture::new();
        for i in 0..1500 {
            fx.write(&format!("f{i}.txt"), "needle\n");
        }
        let token = CancellationToken::new();
        let stream = search_streaming_with_capacity(
            &fx.root,
            &SearchOptions::literal("needle").with_threads(1),
            &token,
            1,
        )
        .unwrap();
        let first = stream.receiver.recv().unwrap();
        assert_eq!(first.line, "needle");
        token.cancel();
        // Drain until the channel disconnects: the search thread observes
        // cancellation at its next delivery attempt and exits.
        let mut delivered = 1usize;
        while stream.receiver.recv().is_ok() {
            delivered += 1;
        }
        let stats = stream.join().unwrap();
        assert!(stats.cancelled);
        assert!(
            delivered < 100,
            "cancellation should stop delivery early, got {delivered}"
        );
    }

    #[test]
    fn streaming_configuration_errors_are_synchronous() {
        let fx = Fixture::new();
        fx.write("a.txt", "needle\n");
        let err = search_streaming(
            &fx.root,
            &SearchOptions::regex("("),
            &CancellationToken::new(),
        )
        .err()
        .unwrap();
        assert!(matches!(err, SearchError::InvalidRegex(_)));
        let err = search_streaming(
            &fx.path("missing"),
            &SearchOptions::literal("needle"),
            &CancellationToken::new(),
        )
        .err()
        .unwrap();
        assert!(matches!(err, SearchError::RootNotFound(_)));
    }

    #[test]
    fn replace_preview_literal_groups_files_and_does_not_write() {
        let fx = Fixture::new();
        let a = fx.write("a.txt", "needle and needle\nkeep\nneedle\n");
        let b = fx.write("b.txt", "x needle y\n");
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("needle").with_case(CaseSensitivity::Sensitive),
        );
        let preview = preview_replace(&matches, "hay");
        assert_eq!(preview.total_files, 2);
        assert_eq!(preview.total_matches, 4);
        assert_eq!(preview.files[0].path, a);
        assert_eq!(preview.files[0].lines.len(), 2);
        assert_eq!(preview.files[0].lines[0].original, "needle and needle");
        assert_eq!(preview.files[0].lines[0].replaced, "hay and hay");
        assert_eq!(preview.files[0].lines[0].line_number, 1);
        assert_eq!(preview.files[0].lines[1].replaced, "hay");
        assert_eq!(preview.files[1].path, b);
        assert_eq!(preview.files[1].lines[0].replaced, "x hay y");
        // Preview only: the files on disk are untouched.
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            "needle and needle\nkeep\nneedle\n"
        );
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "x needle y\n");
    }

    #[test]
    fn replace_preview_regex_expands_capture_templates() {
        let fx = Fixture::new();
        fx.write("a.txt", "user@example.com root@example.com\n");
        let options = SearchOptions::regex("(\\w+)@example\\.com");
        let (matches, _) = collect(&fx.root, &options);
        assert_eq!(matches.len(), 1);
        let preview = preview_replace_with_options(&matches, &options, "$1@kestrel.dev").unwrap();
        assert_eq!(preview.total_matches, 2);
        assert_eq!(
            preview.files[0].lines[0].replaced,
            "user@kestrel.dev root@kestrel.dev"
        );
        // $0 is the whole match; $$ is a literal dollar.
        let preview = preview_replace_with_options(&matches, &options, "[$0]$$").unwrap();
        assert_eq!(
            preview.files[0].lines[0].replaced,
            "[user@example.com]$ [root@example.com]$"
        );
        // Literal mode ignores $ templates under preview_replace_with_options:
        // the (whole-email) input ranges are replaced by the literal text.
        let literal = SearchOptions::literal("user");
        let preview = preview_replace_with_options(&matches, &literal, "$1").unwrap();
        assert_eq!(preview.files[0].lines[0].ranges.len(), 2);
        assert_eq!(preview.files[0].lines[0].replaced, "$1 $1");
    }

    #[test]
    fn replace_preview_empty_input_is_empty() {
        let preview = preview_replace(&[], "x");
        assert_eq!(preview, ReplacePreview::default());
    }

    #[test]
    fn replace_preview_total_counts_only_spliced_ranges() {
        // #838: skipped (overlapping/out-of-bounds/reversed) ranges
        // must not count toward total_matches.
        let matches = vec![SearchMatch {
            path: PathBuf::from("f"),
            line_number: 1,
            line: "abcdefgh".to_string(),
            ranges: vec![
                MatchRange::new(1, 3),
                MatchRange::new(2, 5),
                MatchRange::new(9, 20),
                MatchRange::new(6, 4),
                MatchRange::new(5, 6),
            ],
        }];
        let preview = preview_replace(&matches, "X");
        assert_eq!(preview.files[0].lines[0].replaced, "aXdeXgh");
        assert_eq!(preview.total_matches, 2);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directories_follow_follow_links() {
        let fx = Fixture::new();
        let outside = Fixture::new();
        outside.write("outside.txt", "needle\n");
        std::os::unix::fs::symlink(outside.root.clone(), fx.path("linked")).unwrap();
        fx.write("real.txt", "needle\n");

        let (matches, _) = collect(&fx.root, &SearchOptions::literal("needle"));
        assert_eq!(rel_paths(&fx.root, &matches), vec!["real.txt".to_string()]);

        let mut options = SearchOptions::literal("needle");
        options.follow_links = true;
        let (matches, _) = collect(&fx.root, &options);
        assert!(rel_paths(&fx.root, &matches).contains(&"linked/outside.txt".to_string()));
    }

    #[test]
    fn matched_text_rejects_non_boundary_out_of_bounds_and_reversed_ranges() {
        // Documented: `matched_text` returns Some only when the range
        // lands on char boundaries of the line. Real search ranges are
        // always valid (covered by the tear property below); these are the
        // hand-built neighbours.
        let matched = SearchMatch {
            path: PathBuf::from("f.txt"),
            line_number: 1,
            // "éxy": é is bytes 0..2, x is 2, y is 3.
            line: "\u{e9}xy".to_string(),
            ranges: vec![],
        };
        assert_eq!(matched.first_range(), None);
        assert_eq!(matched.matched_text(MatchRange::new(0, 2)), Some("\u{e9}"));
        assert_eq!(
            matched.matched_text(MatchRange::new(0, 1)),
            None,
            "mid-scalar end"
        );
        assert_eq!(
            matched.matched_text(MatchRange::new(1, 2)),
            None,
            "mid-scalar start"
        );
        assert_eq!(
            matched.matched_text(MatchRange::new(2, 1)),
            None,
            "reversed"
        );
        assert_eq!(
            matched.matched_text(MatchRange::new(0, 99)),
            None,
            "out of bounds"
        );
        assert_eq!(matched.matched_text(MatchRange::new(3, 3)), Some(""));
        assert_eq!(
            matched.matched_text(MatchRange::new(5, 5)),
            None,
            "empty past end of 4-byte line"
        );
        // Byte length saturates at 0 for a reversed range (documented).
        assert_eq!(MatchRange::new(5, 2).len(), 0);
        assert!(MatchRange::new(4, 4).is_empty());
    }

    #[test]
    fn cancellation_token_clones_share_one_flag() {
        let token = CancellationToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        clone.cancel();
        assert!(
            token.is_cancelled(),
            "cancelling a clone cancels the original"
        );
        assert!(clone.is_cancelled());
        token.cancel(); // idempotent
        assert!(token.is_cancelled());
        assert!(!CancellationToken::default().is_cancelled());
    }

    #[test]
    fn search_options_defaults_and_builder_accumulation() {
        let options = SearchOptions::new("needle");
        assert_eq!(options.kind, PatternKind::Literal);
        assert_eq!(options.case, CaseSensitivity::Smart);
        assert!(!options.whole_word);
        assert!(options.include_globs.is_empty());
        assert!(options.exclude_globs.is_empty());
        assert_eq!(options.max_results, None);
        assert!(!options.follow_links);
        assert!(!options.search_hidden);
        assert!(options.respect_ignore);
        assert_eq!(options.threads, 0);
        assert_eq!(SearchOptions::regex("x").kind, PatternKind::Regex);

        let built = SearchOptions::literal("x")
            .with_case(CaseSensitivity::Sensitive)
            .with_whole_word(true)
            .with_include_glob("*.rs")
            .with_include_glob("*.txt")
            .with_exclude_glob("target/**")
            .with_max_results(7)
            .with_threads(3);
        assert_eq!(built.case, CaseSensitivity::Sensitive);
        assert!(built.whole_word);
        assert_eq!(
            built.include_globs,
            vec!["*.rs".to_string(), "*.txt".to_string()]
        );
        assert_eq!(built.exclude_globs, vec!["target/**".to_string()]);
        assert_eq!(built.max_results, Some(7));
        assert_eq!(built.threads, 3);
    }

    #[test]
    fn search_error_display_and_source() {
        assert_eq!(
            SearchError::EmptyPattern.to_string(),
            "search pattern is empty"
        );
        assert_eq!(
            SearchError::InvalidRegex("boom".into()).to_string(),
            "invalid search pattern: boom"
        );
        assert_eq!(
            SearchError::InvalidGlob {
                pattern: "[".into(),
                message: "bad".into()
            }
            .to_string(),
            "invalid glob \"[\": bad"
        );
        assert_eq!(
            SearchError::RootNotFound(PathBuf::from("/nope")).to_string(),
            "search root does not exist: /nope"
        );
        let io = SearchError::Io(io::Error::new(io::ErrorKind::NotFound, "missing"));
        assert_eq!(io.to_string(), "search I/O error: missing");
        assert_eq!(
            std::error::Error::source(&io).map(ToString::to_string),
            Some("missing".to_string())
        );
        for err in [
            SearchError::EmptyPattern,
            SearchError::InvalidRegex("x".into()),
            SearchError::InvalidGlob {
                pattern: "[".into(),
                message: "bad".into(),
            },
            SearchError::RootNotFound(PathBuf::from("/nope")),
        ] {
            assert!(std::error::Error::source(&err).is_none(), "{err}");
        }
    }

    #[test]
    fn replace_preview_template_edges_and_fallback() {
        let matches = vec![SearchMatch {
            path: PathBuf::from("a.txt"),
            line_number: 1,
            line: "user@example.com".to_string(),
            ranges: vec![MatchRange::new(0, 16)],
        }];
        let options = SearchOptions::regex(r"(\w+)@example\.com");
        let replaced = |template: &str| {
            preview_replace_with_options(&matches, &options, template)
                .unwrap()
                .files[0]
                .lines[0]
                .replaced
                .clone()
        };
        // Unknown names and out-of-range groups expand to empty.
        assert_eq!(replaced("$nope|X"), "|X");
        assert_eq!(replaced("${nope}|X"), "|X");
        assert_eq!(replaced("$2|X"), "|X");
        // Braces delimit the group name; without them `$1x` is one
        // (unknown) name and also expands to empty.
        assert_eq!(replaced("${1}x"), "userx");
        assert_eq!(replaced("$1x"), "");
        // An empty template deletes the match.
        assert_eq!(replaced(""), "");
        assert_eq!(
            preview_replace_with_options(&matches, &options, "")
                .unwrap()
                .total_matches,
            1
        );

        let named_matches = vec![SearchMatch {
            path: PathBuf::from("a.txt"),
            line_number: 1,
            line: "user@example.com".to_string(),
            ranges: vec![MatchRange::new(0, 16)],
        }];
        let named = SearchOptions::regex(r"(?P<user>\w+)@example\.com");
        for template in ["$user@x", "${user}@x"] {
            let preview = preview_replace_with_options(&named_matches, &named, template).unwrap();
            assert_eq!(preview.files[0].lines[0].replaced, "user@x", "{template}");
        }

        // A hand-built range that is not exactly the capture at its
        // position falls back to the literal replacement text.
        let partial = vec![SearchMatch {
            path: PathBuf::from("a.txt"),
            line_number: 1,
            line: "user@example.com".to_string(),
            ranges: vec![MatchRange::new(0, 4)],
        }];
        let preview = preview_replace_with_options(&partial, &options, "$1@kestrel.dev").unwrap();
        assert_eq!(
            preview.files[0].lines[0].replaced,
            "$1@kestrel.dev@example.com"
        );

        // A pattern that no longer compiles is an error, not a preview.
        let err =
            preview_replace_with_options(&matches, &SearchOptions::regex("("), "x").unwrap_err();
        assert!(matches!(err, SearchError::InvalidRegex(_)), "{err:?}");
    }

    #[test]
    fn replace_preview_interleaved_input_keeps_first_seen_file_order() {
        let mk = |path: &str, line_number: u64, line: &str| SearchMatch {
            path: PathBuf::from(path),
            line_number,
            line: line.to_string(),
            ranges: vec![MatchRange::new(0, 6)],
        };
        let matches = vec![
            mk("b.txt", 2, "needle2"),
            mk("a.txt", 1, "needle1"),
            mk("b.txt", 1, "needle1"),
        ];
        let preview = preview_replace(&matches, "hay");
        assert_eq!(preview.total_files, 2);
        assert_eq!(preview.total_matches, 3);
        assert_eq!(preview.files[0].path, PathBuf::from("b.txt"));
        assert_eq!(preview.files[1].path, PathBuf::from("a.txt"));
        let b_lines: Vec<u64> = preview.files[0]
            .lines
            .iter()
            .map(|l| l.line_number)
            .collect();
        assert_eq!(b_lines, vec![1, 2], "lines within a file are sorted");
        assert_eq!(preview.files[0].lines[0].replaced, "hay1");
        assert_eq!(preview.files[0].lines[1].replaced, "hay2");
    }

    #[test]
    fn max_results_zero_delivers_nothing_and_truncates() {
        let fx = Fixture::new();
        fx.write("a.txt", "needle\nneedle\n");
        let (matches, stats) = collect(
            &fx.root,
            &SearchOptions::literal("needle").with_max_results(0),
        );
        assert!(matches.is_empty());
        assert_eq!(stats.matched_lines, 0);
        assert_eq!(stats.total_matches, 0);
        assert!(stats.truncated, "a zero cap truncates before delivery");
    }

    #[test]
    fn whole_word_is_unicode_aware() {
        let fx = Fixture::new();
        fx.write("a.txt", "caf\u{e9}x caf\u{e9} xcaf\u{e9} caf\u{e9}.\n");
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("caf\u{e9}")
                .with_case(CaseSensitivity::Sensitive)
                .with_whole_word(true),
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches[0].ranges,
            vec![MatchRange::new(7, 12), MatchRange::new(20, 25)]
        );
        for range in &matches[0].ranges {
            assert_eq!(matches[0].matched_text(*range), Some("caf\u{e9}"));
        }
    }

    #[test]
    fn last_line_without_newline_is_searched() {
        let fx = Fixture::new();
        fx.write("a.txt", "first\nlast needle");
        let (matches, _) = collect(
            &fx.root,
            &SearchOptions::literal("needle").with_case(CaseSensitivity::Sensitive),
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line_number, 2);
        assert_eq!(matches[0].line, "last needle");
        assert_eq!(matches[0].ranges, vec![MatchRange::new(5, 11)]);
    }

    mod proptests {
        use super::*;
        use tear_pbt::prelude::*;

        #[test]
        fn smart_case_property() {
            property(gens::string().max_len(128), |_cx, pattern: String| {
                let smart = CaseSensitivity::Smart.is_insensitive_for(&pattern);
                prop_assert_eq!(smart, !pattern.chars().any(char::is_uppercase));
                prop_assert!(!CaseSensitivity::Sensitive.is_insensitive_for(&pattern));
                prop_assert!(CaseSensitivity::Insensitive.is_insensitive_for(&pattern));
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn match_range_len_property() {
            property(
                gens::tuple((gens::usize_range(0..=999), gens::usize_range(0..=999))),
                |_cx, (start, len): (usize, usize)| {
                    let range = MatchRange::new(start, start + len);
                    prop_assert_eq!(range.len(), len);
                    prop_assert_eq!(range.is_empty(), len == 0);
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn preview_replace_splices_ranges_property() {
            const SEG_CHARS: &[char] = &[
                'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p',
                'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', ' ',
            ];
            let segment = gens::string_of(gens::constant_from(SEG_CHARS.iter().copied()), 0..=5);
            property(
                gens::tuple((
                    gens::vec(gens::tuple((segment, gens::bool())), 0..8),
                    gens::string_of(gens::constant_from(vec!['x', '$']), 0..=4),
                )),
                |_cx, (segments, replacement): (Vec<(String, bool)>, String)| {
                    let line: String = segments.iter().map(|(s, _)| s.as_str()).collect();
                    let mut ranges = Vec::new();
                    let mut offset = 0usize;
                    for (segment, take) in &segments {
                        if *take {
                            ranges.push(MatchRange::new(offset, offset + segment.len()));
                        }
                        offset += segment.len();
                    }
                    let matches = vec![SearchMatch {
                        path: PathBuf::from("f.txt"),
                        line_number: 1,
                        line: line.clone(),
                        ranges: ranges.clone(),
                    }];
                    let preview = preview_replace(&matches, &replacement);
                    // Independently splice the expected result.
                    let mut expected = String::new();
                    let mut cursor = 0usize;
                    for range in &ranges {
                        expected.push_str(&line[cursor..range.start]);
                        expected.push_str(&replacement);
                        cursor = range.end;
                    }
                    expected.push_str(&line[cursor..]);
                    prop_assert_eq!(
                        preview.files[0].lines[0].replaced.as_str(),
                        expected.as_str()
                    );
                    prop_assert_eq!(preview.total_matches, ranges.len());
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn search_ranges_always_slice_to_the_pattern_property() {
            property(
                gens::vec(
                    gens::constant_from(vec!["alpha", "beta", "needle", "x"]),
                    1..12,
                ),
                |_cx, words: Vec<&'static str>| {
                    let fx = Fixture::new();
                    let line = words.join(" ");
                    fx.write("f.txt", &format!("{line}\n"));
                    let (matches, _) = collect_matches(
                        &fx.root,
                        &SearchOptions::literal("needle").with_case(CaseSensitivity::Sensitive),
                        &CancellationToken::new(),
                    )
                    .unwrap();
                    for m in &matches {
                        prop_assert_eq!(m.line_number, 1);
                        let mut prev_end = 0usize;
                        for range in &m.ranges {
                            prop_assert!(range.start >= prev_end);
                            prop_assert_eq!(m.line.get(range.start..range.end), Some("needle"));
                            prev_end = range.end;
                        }
                    }
                    let expected = words.iter().filter(|w| **w == "needle").count();
                    prop_assert_eq!(
                        matches.iter().map(|m| m.ranges.len()).sum::<usize>(),
                        expected
                    );
                },
            )
            .example(vec!["alpha"])
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
