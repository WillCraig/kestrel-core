//! Realistic, deterministic editor workloads for the perf harness (#30).
//!
//! Every fixture is generated in code from its index (no files read, no RNG
//! crate worth vendoring for a test harness), so each run on each machine
//! exercises identical bytes:
//!
//! | Fixture | Generator | Full scale |
//! |---|---|---|
//! | 100k-line Rust/Swift/TS source | [`code_fixture`] | [`LARGE_CODE_LINES`] lines |
//! | 100 MB log file | [`log_fixture`] | [`LARGE_LOG_BYTES`] bytes |
//! | 50k-file project tree | [`file_tree`] | [`LARGE_TREE_FILES`] paths |
//! | Recorded typing session | [`recorded_session`] | [`RECORDED_SESSION_KEYSTROKES`] keystrokes |
//!
//! The workload runners ([`replay_typing`], [`scroll_sweep`],
//! [`open_chunked`], [`insert_at_cursors`], [`lines_containing`]) model the
//! editor operations through [`Buffer`], the buffer API that exists today.
//! The criterion benches in `benches/workloads.rs` additionally drive the
//! editor (`SelectionSet`), project (ignore rules) and search (fuzzy
//! matcher) APIs where those exist. Nothing here parses untrusted input —
//! scripts are typed values built in code — so no fuzz target applies.

use kestrel_buffer::Buffer;

/// Lines in a "large file" code fixture.
pub const LARGE_CODE_LINES: usize = 100_000;
/// Bytes in a "large file" log fixture (100 MB).
pub const LARGE_LOG_BYTES: usize = 100 * 1024 * 1024;
/// Paths in a "large project" file-tree fixture.
pub const LARGE_TREE_FILES: usize = 50_000;
/// Keystrokes in the canonical recorded typing session.
pub const RECORDED_SESSION_KEYSTROKES: usize = 1_000;

/// Seed of the canonical recorded session returned by [`recorded_session`].
const RECORDED_SESSION_SEED: u64 = 0x4b45_5354_5245_4c31; // "KESTREL1"

/// One benchmark's CI budget, in `budgets.toml`'s landed schema: a ceiling
/// on one criterion iteration's wall time on GitHub-hosted runners. A test
/// here fails if these consts and `budgets.toml` drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchBudget {
    /// Criterion benchmark name, e.g. `workloads/typing_replay_1000_keystrokes`.
    pub name: &'static str,
    /// Ceiling on one iteration, in nanoseconds, for shared GitHub-hosted
    /// runners (deliberately loose vs a developer machine).
    pub max_ns_per_iter: u64,
}

/// Typing replay of [`RECORDED_SESSION_KEYSTROKES`] keystrokes (frame path).
pub const TYPING_REPLAY_BUDGET: BenchBudget = BenchBudget {
    name: "workloads/typing_replay_1000_keystrokes",
    max_ns_per_iter: 5_000_000,
};
/// Scroll sweep over a 100k-line file at a 48-line viewport (frame path).
pub const SCROLL_SWEEP_BUDGET: BenchBudget = BenchBudget {
    name: "workloads/scroll_sweep_100k_lines",
    // Tightened from 500ms after the streaming line API (issue #126):
    // measured ~12.6ms locally, was ~52.3ms via per-line `Buffer::line`.
    max_ns_per_iter: 120_000_000,
};
/// Chunked open of the 100 MB log fixture (the large-file path).
pub const OPEN_LOG_BUDGET: BenchBudget = BenchBudget {
    name: "workloads/open_100mb_log_chunked",
    max_ns_per_iter: 1_000_000_000,
};
/// One simultaneous insert at 1,000 cursors in a 100k-line file (frame path).
pub const MULTI_CURSOR_BUDGET: BenchBudget = BenchBudget {
    name: "workloads/multi_cursor_edit_1000_cursors",
    max_ns_per_iter: 25_000_000,
};
/// Fuzzy file-finder query over the 50k-file tree, ignoring build dirs
/// (frame path).
pub const FUZZY_SEARCH_BUDGET: BenchBudget = BenchBudget {
    name: "workloads/fuzzy_search_50k_paths",
    max_ns_per_iter: 100_000_000,
};
/// Line-oriented text search over a 10 MB slice of the log fixture.
pub const LOG_SEARCH_BUDGET: BenchBudget = BenchBudget {
    name: "workloads/log_search_10mb",
    max_ns_per_iter: 50_000_000,
};

/// Every workload budget, in bench-definition order. The benches in
/// `benches/workloads.rs` reference these constants by name, and
/// `budgets.toml` must carry an identical entry for each.
pub const WORKLOAD_BUDGETS: &[BenchBudget] = &[
    TYPING_REPLAY_BUDGET,
    SCROLL_SWEEP_BUDGET,
    OPEN_LOG_BUDGET,
    MULTI_CURSOR_BUDGET,
    FUZZY_SEARCH_BUDGET,
    LOG_SEARCH_BUDGET,
];

/// A programming language for [`code_fixture`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodeFileKind {
    /// Rust source (`.rs`).
    Rust,
    /// Swift source (`.swift`).
    Swift,
    /// TypeScript source (`.ts`).
    TypeScript,
}

impl CodeFileKind {
    /// The file extension typical for this language.
    pub fn extension(self) -> &'static str {
        match self {
            CodeFileKind::Rust => "rs",
            CodeFileKind::Swift => "swift",
            CodeFileKind::TypeScript => "ts",
        }
    }
}

/// Generates `lines` lines of deterministic, code-like text for `kind`.
///
/// Every line is terminated by `\n` (including the last), lines vary with
/// their index (handlers, locals, guards, comments), and every 997th line
/// is an over-long comment so fixtures are not degenerate. The output is a
/// pure function of (`kind`, `lines`): no clock, no randomness, no I/O.
///
/// # Example
///
/// ```
/// use kestrel_bench::workloads::{code_fixture, CodeFileKind};
///
/// assert_eq!(code_fixture(CodeFileKind::Rust, 3).lines().count(), 3);
/// assert!(code_fixture(CodeFileKind::Swift, 1).contains("func handle"));
/// ```
pub fn code_fixture(kind: CodeFileKind, lines: usize) -> String {
    let mut text = String::with_capacity(lines.saturating_mul(48));
    for i in 0..lines {
        text.push_str(&code_line(kind, i));
        text.push('\n');
    }
    text
}

fn code_line(kind: CodeFileKind, i: usize) -> String {
    if i != 0 && i.is_multiple_of(997) {
        return format!("// {}(line {i})", "benchmark ".repeat(8));
    }
    let threshold = i % 512 + 1;
    match kind {
        CodeFileKind::Rust => match i % 6 {
            0 => format!("pub fn handler_{i}(input: &str) -> Result<String, Error> {{"),
            1 => format!("    let value_{i} = compute(input, {i})?;"),
            2 => format!("    if value_{i}.len() > {threshold} {{ return Err(Error::TooLong); }}"),
            3 => format!("    let summary_{i} = summarize(&value_{i}, {i});"),
            4 => format!("    // step {i}: forwarded to the render worker"),
            _ => "}".to_string(),
        },
        CodeFileKind::Swift => match i % 6 {
            0 => format!("func handler{i}(_ input: String) -> Result<String, Error> {{"),
            1 => format!("    let value{i} = compute(input, {i})"),
            2 => format!("    guard value{i}.count > {threshold} else {{ throw Error.tooLong }}"),
            3 => format!("    let summary{i} = summarize(value{i}, mode: {i})"),
            4 => format!("    // step {i}: forwarded to the render worker"),
            _ => "}".to_string(),
        },
        CodeFileKind::TypeScript => match i % 6 {
            0 => format!("export function handler{i}(input: string): string {{"),
            1 => format!("  const value{i} = compute(input, {i});"),
            2 => {
                format!("  if (value{i}.length > {threshold}) {{ throw new Error(\"too long\"); }}")
            }
            3 => format!("  const summary{i} = summarize(value{i}, {i});"),
            4 => format!("  // step {i}: forwarded to the render worker"),
            _ => "}".to_string(),
        },
    }
}

/// One deterministic log line; `i` drives the timestamp, level, worker,
/// path, status and elapsed fields, so no two lines are alike.
///
/// # Example
///
/// ```
/// use kestrel_bench::workloads::log_line;
///
/// assert!(log_line(0).starts_with("2026-01-01T12:00:00Z INFO"));
/// assert!(log_line(9).contains("ERROR"));
/// ```
pub fn log_line(i: usize) -> String {
    let level = match i % 10 {
        0..=6 => "INFO",
        7..=8 => "WARN",
        _ => "ERROR",
    };
    let status = match i % 10 {
        9 => 500,
        8 => 404,
        _ => 200,
    };
    format!(
        "2026-01-01T12:{:02}:{:02}Z {level} kestrel.worker[{}] request {} \
         path=/src/module_{}/file_{}.rs status={} elapsed_ms={}",
        (i / 60) % 60,
        i % 60,
        1000 + i % 400,
        i,
        i % 250,
        i % 97,
        status,
        i % 250,
    )
}

/// Generates at least `bytes` bytes of log lines ([`log_line`] `0, 1, …`),
/// stopping at a line boundary, so a "100 MB log file" is
/// `log_fixture(LARGE_LOG_BYTES)`. `log_fixture(0)` is empty.
pub fn log_fixture(bytes: usize) -> String {
    let mut text = String::with_capacity(bytes.saturating_add(128));
    let mut i = 0;
    while text.len() < bytes {
        text.push_str(&log_line(i));
        text.push('\n');
        i += 1;
    }
    text
}

/// Generates `files` unique, deterministic project paths.
///
/// Roots rotate through source trees and two default-ignored build dirs
/// (`target/debug`, `node_modules/lib`) so search workloads exercise
/// ignore filtering; the file index embedded in every path guarantees
/// uniqueness. Order is generation order, not sorted order.
pub fn file_tree(files: usize) -> Vec<String> {
    const ROOTS: &[&str] = &[
        "src",
        "crates/app",
        "crates/core",
        "apps/ios",
        "lib",
        "tools",
        "target/debug",
        "node_modules/lib",
    ];
    const EXTS: &[&str] = &["rs", "swift", "ts", "md", "json", "toml"];
    (0..files)
        .map(|i| {
            format!(
                "{}/module_{:03}/sub_{:02}/file_{:05}.{}",
                ROOTS[i % ROOTS.len()],
                i % 250,
                (i / 250) % 20,
                i,
                EXTS[i % EXTS.len()],
            )
        })
        .collect()
}

/// One keystroke in a recorded typing session. [`Newline`] and [`Tab`]
/// insert their character at the replay cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keystroke {
    /// Types one character.
    Insert(char),
    /// Deletes the character before the cursor (no-op at offset 0).
    Backspace,
    /// Deletes the character after the cursor (no-op at end of buffer).
    Delete,
    /// Types a newline.
    Newline,
    /// Types a tab.
    Tab,
}

/// SplitMix64-style step: a tiny deterministic PRNG, local to the harness
/// so fixtures need no RNG dependency. Pure function of (`state`, steps).
fn next_rand(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Builds a deterministic typing script of exactly `keystrokes` keystrokes
/// from `seed`: mostly typed words (from a fixed vocabulary), with
/// occasional `Backspace`/`Delete`/`Newline`/`Tab`, modelling a realistic
/// editing session rather than uniform random characters.
///
/// # Example
///
/// ```
/// use kestrel_bench::workloads::typing_session;
///
/// assert_eq!(typing_session(42, 10).len(), 10);
/// assert_eq!(typing_session(42, 10), typing_session(42, 10));
/// ```
pub fn typing_session(seed: u64, keystrokes: usize) -> Vec<Keystroke> {
    const WORDS: &[&str] = &[
        "kestrel", "buffer", "rope", "cursor", "scroll", "render", "worker", "module", "handler",
        "compute", "value", "input", "search", "window", "project",
    ];
    let mut state = seed;
    let mut script = Vec::with_capacity(keystrokes);
    // Pending characters of the current word, last element typed next.
    let mut pending: Vec<char> = Vec::new();
    while script.len() < keystrokes {
        match next_rand(&mut state) % 100 {
            0..=4 => script.push(Keystroke::Backspace),
            5..=6 => script.push(Keystroke::Delete),
            7..=8 => script.push(Keystroke::Tab),
            9..=11 => script.push(Keystroke::Newline),
            _ => {
                if pending.is_empty() {
                    let word = WORDS[(next_rand(&mut state) as usize) % WORDS.len()];
                    pending = word.chars().chain([' ']).collect();
                    pending.reverse();
                }
                script.push(Keystroke::Insert(pending.pop().expect("refilled above")));
            }
        }
    }
    script
}

/// The canonical recorded session: [`RECORDED_SESSION_KEYSTROKES`]
/// keystrokes from a fixed seed, replayed by the typing bench.
pub fn recorded_session() -> Vec<Keystroke> {
    typing_session(RECORDED_SESSION_SEED, RECORDED_SESSION_KEYSTROKES)
}

/// Result of [`replay_typing`]: where the cursor ended up and how many
/// keystrokes actually mutated the buffer (boundary no-ops excluded).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplayOutcome {
    /// Cursor (char offset) after the last keystroke.
    pub cursor: usize,
    /// Keystrokes that changed the buffer.
    pub edits: usize,
}

/// Replays `script` against `buffer` starting at `start_cursor` (clamped
/// to the buffer length), through [`Buffer::insert`]/[`Buffer::delete`] —
/// the per-keystroke path a real session takes.
///
/// # Example
///
/// ```
/// use kestrel_bench::workloads::{replay_typing, Keystroke};
/// use kestrel_buffer::Buffer;
///
/// let mut buffer = Buffer::new();
/// let script = [Keystroke::Insert('a'), Keystroke::Insert('b')];
/// let outcome = replay_typing(&mut buffer, &script, 0);
/// assert_eq!(buffer.text(), "ab");
/// assert_eq!(outcome.cursor, 2);
/// ```
pub fn replay_typing(
    buffer: &mut Buffer,
    script: &[Keystroke],
    start_cursor: usize,
) -> ReplayOutcome {
    let mut cursor = start_cursor.min(buffer.len_chars());
    let mut edits = 0;
    for keystroke in script {
        match keystroke {
            Keystroke::Insert(c) => {
                let mut utf8 = [0u8; 4];
                buffer.insert(cursor, c.encode_utf8(&mut utf8));
                cursor += 1;
                edits += 1;
            }
            Keystroke::Newline => {
                buffer.insert(cursor, "\n");
                cursor += 1;
                edits += 1;
            }
            Keystroke::Tab => {
                buffer.insert(cursor, "\t");
                cursor += 1;
                edits += 1;
            }
            Keystroke::Backspace if cursor > 0 => {
                buffer.delete(cursor - 1..cursor);
                cursor -= 1;
                edits += 1;
            }
            Keystroke::Delete if cursor < buffer.len_chars() => {
                buffer.delete(cursor..cursor + 1);
                edits += 1;
            }
            Keystroke::Backspace | Keystroke::Delete => {}
        }
    }
    ReplayOutcome { cursor, edits }
}

/// Inserts `text` at every cursor simultaneously (multi-cursor edit) and
/// returns the cursor positions afterwards: each advanced past its own
/// insertion and shifted right by the insertions before it.
///
/// `cursors` must be strictly increasing char offsets within the buffer
/// (debug-asserted); insertions run right-to-left so earlier offsets stay
/// valid while editing. This is the algorithm a multi-cursor transaction
/// uses over the `SelectionSet` heads the editor crate maintains.
///
/// # Example
///
/// ```
/// use kestrel_bench::workloads::insert_at_cursors;
/// use kestrel_buffer::Buffer;
///
/// let mut buffer = Buffer::from_text("abcd");
/// let cursors = insert_at_cursors(&mut buffer, &[0, 2, 4], "x");
/// assert_eq!(buffer.text(), "xabxcdx");
/// assert_eq!(cursors, [1, 4, 7]);
/// ```
pub fn insert_at_cursors(buffer: &mut Buffer, cursors: &[usize], text: &str) -> Vec<usize> {
    debug_assert!(
        cursors.windows(2).all(|w| w[0] < w[1]),
        "cursors must be strictly increasing"
    );
    let inserted = text.chars().count();
    for &pos in cursors.iter().rev() {
        buffer.insert(pos, text);
    }
    cursors
        .iter()
        .enumerate()
        .map(|(i, pos)| pos + (i + 1) * inserted)
        .collect()
}

/// Tallies from [`scroll_sweep`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScrollStats {
    /// Viewport positions visited.
    pub frames: usize,
    /// Lines read across all frames.
    pub lines_read: usize,
    /// Characters read across all frames.
    pub chars_read: usize,
}

/// Models a scroll sweep: starting at line 0, repeatedly "draws" a
/// viewport of `viewport_lines` lines and advances by `step_lines`.
/// Each frame streams its lines through
/// [`Buffer::for_each_line_in_range`] (one seek per frame, borrowed
/// chunk slices, no per-line allocation). Zero viewport/step are
/// treated as 1.
pub fn scroll_sweep(buffer: &Buffer, viewport_lines: usize, step_lines: usize) -> ScrollStats {
    let viewport = viewport_lines.max(1);
    let step = step_lines.max(1);
    let total = buffer.line_count();
    let mut stats = ScrollStats::default();
    let mut start = 0;
    while start < total {
        let end = (start + viewport).min(total);
        buffer.for_each_line_in_range(start..end, |line| {
            stats.chars_read += line.chars().count();
        });
        stats.lines_read += end - start;
        stats.frames += 1;
        start += step;
    }
    stats
}

/// Opens `text` the large-file way (ARCHITECTURE.md: chunked lazy load):
/// appends slices of roughly `chunk_bytes` (rounded up to a char boundary,
/// so multi-byte characters are never split) to a fresh [`Buffer`].
pub fn open_chunked(text: &str, chunk_bytes: usize) -> Buffer {
    let chunk = chunk_bytes.max(1);
    let mut buffer = Buffer::new();
    let mut pos = 0;
    while pos < text.len() {
        let mut end = (pos + chunk).min(text.len());
        while end < text.len() && !text.is_char_boundary(end) {
            end += 1;
        }
        buffer.insert(buffer.len_chars(), &text[pos..end]);
        pos = end;
    }
    buffer
}

/// Counts lines containing `needle` — the line-oriented core of a
/// project text search over a file's contents. An empty needle matches
/// nothing (rather than every line).
pub fn lines_containing(text: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    text.lines().filter(|line| line.contains(needle)).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use tear_pbt::prelude::*;

    /// Naive `Vec<char>` model of [`replay_typing`] semantics.
    fn model_replay(script: &[Keystroke], start: usize) -> (String, ReplayOutcome) {
        let mut chars: Vec<char> = Vec::new();
        let mut cursor = start.min(chars.len());
        let mut edits = 0;
        for keystroke in script {
            match keystroke {
                Keystroke::Insert(c) => {
                    chars.insert(cursor, *c);
                    cursor += 1;
                    edits += 1;
                }
                Keystroke::Newline => {
                    chars.insert(cursor, '\n');
                    cursor += 1;
                    edits += 1;
                }
                Keystroke::Tab => {
                    chars.insert(cursor, '\t');
                    cursor += 1;
                    edits += 1;
                }
                Keystroke::Backspace if cursor > 0 => {
                    chars.remove(cursor - 1);
                    cursor -= 1;
                    edits += 1;
                }
                Keystroke::Delete if cursor < chars.len() => {
                    chars.remove(cursor);
                    edits += 1;
                }
                Keystroke::Backspace | Keystroke::Delete => {}
            }
        }
        (chars.into_iter().collect(), ReplayOutcome { cursor, edits })
    }

    #[test]
    fn code_fixture_has_requested_lines() {
        property(
            gens::tuple((
                gens::constant_from(vec![
                    CodeFileKind::Rust,
                    CodeFileKind::Swift,
                    CodeFileKind::TypeScript,
                ]),
                gens::usize_range(0..=599),
            )),
            |_cx, (kind, lines): (CodeFileKind, usize)| {
                let fixture = code_fixture(kind, lines);
                prop_assert_eq!(fixture.lines().count(), lines);
                prop_assert_eq!(code_fixture(kind, lines), fixture, "must be deterministic");
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn log_fixture_covers_requested_bytes() {
        property(gens::usize_range(0..=199_999), |_cx, bytes: usize| {
            let fixture = log_fixture(bytes);
            prop_assert!(fixture.len() >= bytes);
            prop_assert!(fixture.len() < bytes + 512, "overshoot is at most one line");
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn replay_matches_string_model() {
        property(
            gens::tuple((
                gens::u64_range(u64::MIN..=u64::MAX),
                gens::usize_range(0..=399),
            )),
            |_cx, (seed, n): (u64, usize)| {
                let script = typing_session(seed, n);
                prop_assert_eq!(script.len(), n);
                let mut buffer = Buffer::new();
                let outcome = replay_typing(&mut buffer, &script, 0);
                let (model_text, model_outcome) = model_replay(&script, 0);
                prop_assert_eq!(buffer.text(), model_text);
                prop_assert_eq!(outcome, model_outcome);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn code_fixture_at_full_scale() {
        for kind in [
            CodeFileKind::Rust,
            CodeFileKind::Swift,
            CodeFileKind::TypeScript,
        ] {
            let fixture = code_fixture(kind, LARGE_CODE_LINES);
            assert_eq!(fixture.lines().count(), LARGE_CODE_LINES);
        }
        assert_eq!(CodeFileKind::Rust.extension(), "rs");
        assert_eq!(CodeFileKind::Swift.extension(), "swift");
        assert_eq!(CodeFileKind::TypeScript.extension(), "ts");
        let rust = code_fixture(CodeFileKind::Rust, LARGE_CODE_LINES);
        assert!(rust.lines().last().unwrap().contains("99999"));
        assert!(code_fixture(CodeFileKind::Swift, 1).contains("func handler0"));
        assert!(code_fixture(CodeFileKind::TypeScript, 1).contains("export function handler0"));
    }

    #[test]
    fn log_fixture_shape_and_determinism() {
        let fixture = log_fixture(10_000);
        assert!(fixture.len() >= 10_000);
        assert!(fixture.starts_with("2026-01-01T12:00:00Z INFO"));
        assert!(fixture.lines().any(|l| l.contains("ERROR")));
        assert!(fixture.lines().any(|l| l.contains("WARN")));
        assert_eq!(log_fixture(10_000), fixture);
        assert!(log_fixture(0).is_empty());
    }

    #[test]
    fn file_tree_at_full_scale_is_unique_and_deterministic() {
        let tree = file_tree(LARGE_TREE_FILES);
        assert_eq!(tree.len(), LARGE_TREE_FILES);
        let unique: HashSet<&String> = tree.iter().collect();
        assert_eq!(unique.len(), LARGE_TREE_FILES);
        assert_eq!(file_tree(LARGE_TREE_FILES), tree);
        // Build-dir roots are present so ignore filtering has work to do.
        assert!(tree.iter().any(|p| p.starts_with("target/debug/")));
        assert!(tree.iter().any(|p| p.starts_with("node_modules/lib/")));
        assert!(tree[0].starts_with("src/"));
    }

    #[test]
    fn recorded_session_is_the_canonical_1000_keystrokes() {
        let session = recorded_session();
        assert_eq!(session.len(), RECORDED_SESSION_KEYSTROKES);
        assert_eq!(
            session,
            typing_session(RECORDED_SESSION_SEED, RECORDED_SESSION_KEYSTROKES)
        );
        assert!(session.contains(&Keystroke::Backspace));
        assert!(session.contains(&Keystroke::Newline));
        let inserts = session
            .iter()
            .filter(|k| matches!(k, Keystroke::Insert(_)))
            .count();
        assert!(
            inserts > 500,
            "a typing session is mostly insertions: {inserts}"
        );
    }

    #[test]
    fn replay_hand_computed_and_boundaries() {
        let mut buffer = Buffer::new();
        let script = [
            Keystroke::Backspace, // no-op at 0
            Keystroke::Delete,    // no-op at end
            Keystroke::Insert('a'),
            Keystroke::Insert('b'),
            Keystroke::Newline,
            Keystroke::Insert('c'),
            Keystroke::Backspace,
            Keystroke::Insert('d'),
        ];
        let outcome = replay_typing(&mut buffer, &script, 0);
        assert_eq!(buffer.text(), "ab\nd");
        assert_eq!(
            outcome,
            ReplayOutcome {
                cursor: 4,
                edits: 6
            }
        );
        // Start cursor past the end clamps to the end.
        let mut buffer = Buffer::from_text("ab");
        let outcome = replay_typing(&mut buffer, &[Keystroke::Insert('c')], 99);
        assert_eq!(buffer.text(), "abc");
        assert_eq!(outcome.cursor, 3);
    }

    #[test]
    fn insert_at_cursors_exact_and_empty() {
        let mut buffer = Buffer::from_text("abcd");
        assert_eq!(insert_at_cursors(&mut buffer, &[0, 2, 4], "x"), [1, 4, 7]);
        assert_eq!(buffer.text(), "xabxcdx");
        assert_eq!(
            insert_at_cursors(&mut buffer, &[1, 3], ""),
            [1, 3],
            "empty text leaves cursors put"
        );
        assert_eq!(buffer.text(), "xabxcdx");
        let mut buffer = Buffer::from_text("ab");
        assert!(insert_at_cursors(&mut buffer, &[], "x").is_empty());
        assert_eq!(buffer.text(), "ab");
    }

    #[test]
    fn scroll_sweep_exact() {
        let buffer = Buffer::from_text("a\nb\nc\nd");
        assert_eq!(
            scroll_sweep(&buffer, 2, 1),
            ScrollStats {
                frames: 4,
                lines_read: 7,
                chars_read: 12
            }
        );
        // Zero viewport/step degrade to 1 instead of looping forever.
        let buffer = Buffer::from_text("a\nb");
        assert_eq!(
            scroll_sweep(&buffer, 0, 0),
            ScrollStats {
                frames: 2,
                lines_read: 2,
                chars_read: 3
            }
        );
    }

    #[test]
    fn open_chunked_roundtrips_at_any_chunk_size() {
        let text = "héllo 🌍\nsecond\tline\n";
        for chunk in [1usize, 2, 3, 64] {
            assert_eq!(open_chunked(text, chunk).text(), text, "chunk {chunk}");
        }
        assert!(open_chunked("", 8).is_empty());
        let log = log_fixture(100_000);
        assert_eq!(open_chunked(&log, 4096).text(), log);
    }

    #[test]
    fn lines_containing_counts() {
        let text = "ERROR one\nok\nERROR two\n";
        assert_eq!(lines_containing(text, "ERROR"), 2);
        assert_eq!(lines_containing(text, "missing"), 0);
        assert_eq!(lines_containing(text, ""), 0);
    }

    #[test]
    fn budgets_toml_mirrors_the_consts() {
        let toml = include_str!("../budgets.toml");
        let names: HashSet<&str> = WORKLOAD_BUDGETS.iter().map(|b| b.name).collect();
        assert_eq!(
            names.len(),
            WORKLOAD_BUDGETS.len(),
            "budget names must be unique"
        );
        for budget in WORKLOAD_BUDGETS {
            let entry = toml
                .split("[[bench]]")
                .find(|block| block.contains(&format!("name = \"{}\"", budget.name)))
                .unwrap_or_else(|| panic!("budgets.toml is missing {}", budget.name));
            assert!(
                entry.contains(&format!("max_ns_per_iter = {}", budget.max_ns_per_iter)),
                "{}: budgets.toml max_ns_per_iter drifted from the const",
                budget.name
            );
        }
    }
}
