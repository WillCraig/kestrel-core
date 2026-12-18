//! Problem matchers: turn streamed compiler output into structured
//! [`Problem`]s linked to `file:line:col` locations.
//!
//! A [`ProblemParser`] consumes output in arbitrary chunks (daemon
//! `Output` frames split mid-line and mid-escape-sequence), strips ANSI
//! colour, and recognises the diagnostic shapes of the toolchains
//! Kestrel targets:
//!
//! | Matcher | Shapes |
//! |---|---|
//! | Rust ([`MatcherKind::Rust`]) | cargo/rustc blocks (`error[E0308]: …` then `--> src/main.rs:4:13`), `panicked at …` test failures, location-less summaries suppressed |
//! | Swift ([`MatcherKind::Swift`]) | `file.swift:12:34: error: …` (swiftc and xcodebuild share the shape) |
//! | Clang/GCC ([`MatcherKind::Clang`]) | `file.c:3:5: error: … [-W…]`, `fatal error:`, GCC `In function` prelude lines ignored, `collect2: error: …` location-less link failures; the printed column is converted to a char column over the following snippet/caret lines (#683) |
//! | TypeScript ([`MatcherKind::Tsc`]) | `src/main.ts(3,5): error TS2322: …`, the `file:3:5 - error TS…` form, and `--pretty` location-then-message blocks (`--pretty` snippets convert tsc's UTF-16 column to chars, #683) |
//! | Python ([`MatcherKind::Python`]) | tracebacks anchored at the innermost frame with the exception line as the message, pytest `test.py:12: SomeError` lines |
//! | Java ([`MatcherKind::Java`]) | javac `file.java:14: error: …` (the following source/caret lines supply the column and snippet context, #397), Gradle runtime stack traces anchored at the throw site (first frame; bare `printStackTrace()` headers included, #398), Gradle `* What went wrong:` failure blocks, Kotlin `e:`/`w:` diagnostics and DSL `Line N:` script errors, Groovy `build.gradle: N: …` errors (including the quoted `build file '…': N: … @ line N, column C` form and `* Where:` headers), JUnit 5 failures anchored at the first non-framework frame, plus Gradle's short console form (`<Exception> at File.java:N`, no frames) |
//!
//! Matchers auto-detect per line, so one parser fed the default
//! [`MatcherKind::ALL`] set handles mixed output (e.g. a Gradle build
//! invoking `javac` then a linker). Construct with
//! [`ProblemParser::for_program`] to restrict to one toolchain's
//! matchers — that also decides the [`MatcherKind`] stamped on
//! location-less problems such as linker errors.
//!
//! Streaming equivalence is an invariant: feeding text in any chunk
//! split yields exactly the problems [`parse_problems`] finds in the
//! whole text (property-tested). The parser never panics on arbitrary
//! input — compiler output is untrusted bytes from a remote host — and
//! is fuzzed (`fuzz/fuzz_targets/problem_match.rs`).
//!
//! # Example
//!
//! ```
//! use kestrel_tasks::problems::{parse_problems, Severity};
//!
//! let problems = parse_problems(
//!     "error[E0308]: mismatched types\n  --> src/main.rs:4:13\n   |\n 4 |     let x: i32 = \"hi\";\n",
//! );
//! assert_eq!(problems.len(), 1);
//! assert_eq!(problems[0].severity, Severity::Error);
//! assert_eq!(problems[0].file.as_deref(), Some("src/main.rs"));
//! assert_eq!((problems[0].line, problems[0].col), (Some(4), Some(13)));
//! assert_eq!(problems[0].code.as_deref(), Some("E0308"));
//! ```

/// How severe a [`Problem`] is. `Note` covers notes, hints and help
/// blocks — diagnostics that annotate another problem or suggest a fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    Error,
    Warning,
    Note,
}

impl Severity {
    /// Wire/UI spelling: `error`, `warning`, or `note`.
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Note => "note",
        }
    }
}

/// Which toolchain's matcher produced a [`Problem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MatcherKind {
    Rust,
    Swift,
    Clang,
    Tsc,
    Python,
    Java,
}

impl MatcherKind {
    pub const ALL: [MatcherKind; 6] = [
        MatcherKind::Rust,
        MatcherKind::Swift,
        MatcherKind::Clang,
        MatcherKind::Tsc,
        MatcherKind::Python,
        MatcherKind::Java,
    ];

    /// Short lowercase name for menus/logs (`rust`, `swift`, …).
    pub fn name(self) -> &'static str {
        match self {
            MatcherKind::Rust => "rust",
            MatcherKind::Swift => "swift",
            MatcherKind::Clang => "clang",
            MatcherKind::Tsc => "tsc",
            MatcherKind::Python => "python",
            MatcherKind::Java => "java",
        }
    }

    fn index(self) -> usize {
        match self {
            MatcherKind::Rust => 0,
            MatcherKind::Swift => 1,
            MatcherKind::Clang => 2,
            MatcherKind::Tsc => 3,
            MatcherKind::Python => 4,
            MatcherKind::Java => 5,
        }
    }

    /// The matcher set appropriate for a task program (basename match,
    /// case-insensitive): `cargo`/`rustc` → Rust, `swift`/`xcodebuild`
    /// → Swift, cc-family/`make`/`cmake` → Clang, `tsc`/`npm`/`bun`
    /// → Tsc, `python*`/`pytest` → Python, `java*`/`gradle*` → Java.
    /// Unknown programs get [`MatcherKind::ALL`] (auto-detect), which
    /// is the right answer for shell scripts wrapping a compiler.
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_tasks::problems::MatcherKind;
    ///
    /// assert_eq!(MatcherKind::for_program("cargo"), [MatcherKind::Rust]);
    /// assert_eq!(MatcherKind::for_program("/opt/tools/gradlew"), [MatcherKind::Java]);
    /// assert_eq!(MatcherKind::for_program("make").len(), 1);
    /// assert_eq!(MatcherKind::for_program("sh").len(), 6);
    /// ```
    pub fn for_program(program: &str) -> Vec<MatcherKind> {
        let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
        let base = base.to_ascii_lowercase();
        let one = |k: MatcherKind| vec![k];
        match base.as_str() {
            "cargo" | "rustc" | "rust-analyzer" => one(MatcherKind::Rust),
            "swift" | "swiftc" | "xcodebuild" => one(MatcherKind::Swift),
            "cc" | "c++" | "cpp" | "clang" | "clang++" | "gcc" | "g++" | "make" | "cmake"
            | "ctest" | "ld" => one(MatcherKind::Clang),
            "tsc" | "bun" | "node" | "npm" | "npx" | "deno" | "pnpm" | "yarn" => {
                one(MatcherKind::Tsc)
            }
            "python" | "python3" | "pytest" | "py" | "pyright" => one(MatcherKind::Python),
            "java" | "javac" | "gradle" | "gradlew" | "mvn" => one(MatcherKind::Java),
            _ => {
                // `python3.12`, `clang-17`, `gradlew.bat`, …: strip a
                // trailing version-ish suffix and retry the core name.
                let core = base.trim_end_matches([
                    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '.', '-', '_',
                ]);
                let core = core.trim_end_matches(".bat").trim_end_matches(".exe");
                if core != base {
                    return MatcherKind::for_program(core);
                }
                MatcherKind::ALL.to_vec()
            }
        }
    }

    /// The matcher kind implied by a source-file extension, for the
    /// shared `path:line:col: severity:` shape. Unknown extensions
    /// return `None` (the parser then falls back to its enabled set).
    pub(crate) fn from_extension(path: &str) -> Option<MatcherKind> {
        let ext = path.rsplit('.').next()?;
        if !ext.chars().all(|c| c.is_ascii_alphanumeric() || c == '+') {
            return None;
        }
        Some(match ext.to_ascii_lowercase().as_str() {
            "rs" => MatcherKind::Rust,
            "swift" => MatcherKind::Swift,
            "c" | "cc" | "cpp" | "cxx" | "c++" | "h" | "hh" | "hpp" | "hxx" | "m" | "mm" | "s"
            | "ld" => MatcherKind::Clang,
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => MatcherKind::Tsc,
            "py" | "pyi" => MatcherKind::Python,
            "java" | "kt" | "kts" | "scala" => MatcherKind::Java,
            _ => return None,
        })
    }
}

/// One compiler/runtime diagnostic matched in streamed output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub severity: Severity,
    /// Diagnostic text (severity prefix and location stripped). For a
    /// Python traceback this is the exception line; for a Java stack
    /// trace the exception header.
    pub message: String,
    /// File path as written by the toolchain (may be relative to the
    /// task's working directory). `None` for location-less problems
    /// (linker failures, `error: could not compile`-style summaries —
    /// the well-known summary lines are suppressed entirely).
    pub file: Option<String>,
    /// 1-based line, when the toolchain reported one.
    pub line: Option<u32>,
    /// 1-based char column, when reported (`None` for `path:line:`
    /// shapes and Python frames; javac's `path:line:` shape recovers
    /// it from the caret line that follows, #397 — javac aligns the
    /// caret in UTF-16 code units, which the parser converts to
    /// chars against the snippet line, #681).
    ///
    /// Toolchains print columns in their own units, which the parser
    /// normalises to chars against the snippet line where the stream
    /// carries one (#683, ground-truthed per toolchain): gcc prints
    /// *display* columns (tabstop 8, wide chars 2, combining marks
    /// 0), clang prints *byte* columns (`SourceManager::
    /// getColumnNumber` is a byte offset + 1) and tsc prints *UTF-16*
    /// columns. Where no snippet follows — clang/gcc with caret
    /// diagnostics off, tsc's piped non-pretty form (its default when
    /// captured) — the printed column is carried verbatim, so those
    /// streams keep the toolchain's units (gcc/clang then still
    /// overshoot on tab/wide-char lines; the information needed to
    /// convert is simply not in the stream). Both gcc and clang also
    /// expand tabs to spaces in printed snippets, so a gcc
    /// tab-indented line cannot be fully recovered either (the
    /// expanded snippet is indistinguishable from genuine spaces);
    /// clang's byte columns survive that expansion on ASCII lines.
    /// Swift and Kotlin printed columns are taken as-is (their units
    /// are unverified).
    pub col: Option<u32>,
    /// Machine code when present: rustc `E0308`, tsc `TS2322`,
    /// clang `-Wunused-variable`.
    pub code: Option<String>,
    /// Matcher that produced this problem.
    pub kind: MatcherKind,
    /// Following context lines (rustc snippet rows, Python source
    /// lines inside a traceback, …), capped by the parser. Empty for
    /// single-line diagnostics.
    pub context: Vec<String>,
}

impl Problem {
    /// Whether this problem is anchored to a file (tapping it can open
    /// the editor at [`Problem::line`]/[`Problem::col`]).
    pub fn has_location(&self) -> bool {
        self.file.is_some() && self.line.is_some()
    }

    pub(crate) fn new(severity: Severity, message: String, kind: MatcherKind) -> Self {
        Self {
            severity,
            message,
            file: None,
            line: None,
            col: None,
            code: None,
            kind,
            context: Vec::new(),
        }
    }

    pub(crate) fn located(
        severity: Severity,
        message: String,
        kind: MatcherKind,
        file: String,
        line: Option<u32>,
        col: Option<u32>,
    ) -> Self {
        let mut p = Self::new(severity, message, kind);
        // `0` positions are the toolchains' "unknown" sentinel
        // (`<unknown>:0: error:`); keep a real file, drop the position.
        p.file = if line == Some(0) && file == "<unknown>" {
            None
        } else {
            Some(file)
        };
        p.line = line.filter(|&n| n > 0);
        p.col = col.filter(|&n| n > 0).filter(|_| p.line.is_some());
        p
    }
}

/// Parses every problem in a complete output text. Equivalent to
/// feeding the text to a default [`ProblemParser`] and calling
/// [`finish`](ProblemParser::finish) — the streaming API exists for
/// output that arrives over time.
///
/// # Examples
///
/// ```
/// use kestrel_tasks::problems::parse_problems;
///
/// let problems = parse_problems("src/main.ts(3,5): error TS2322: bad type\n");
/// assert_eq!(problems.len(), 1);
/// assert_eq!(problems[0].code.as_deref(), Some("TS2322"));
/// ```
pub fn parse_problems(text: &str) -> Vec<Problem> {
    let mut parser = ProblemParser::default();
    parser.feed(text);
    parser.finish();
    parser.problems().to_vec()
}

/// Strips ANSI escape sequences (CSI colour/cursor, OSC hyperlinks,
/// charset designations) from a line of compiler output.
///
/// Total and idempotent: arbitrary/untrusted input cannot panic, and
/// stripping an already-clean string returns it unchanged. A lone
/// trailing `ESC` (a sequence split across chunks) is dropped rather
/// than emitted — the parser buffers whole lines before stripping, so
/// this only matters for direct callers. Non-escape control bytes
/// (tabs, UTF-8 text) pass through.
///
/// # Examples
///
/// ```
/// use kestrel_tasks::problems::strip_ansi;
///
/// assert_eq!(strip_ansi("\u{1b}[31merror\u{1b}[0m: boom"), "error: boom");
/// assert_eq!(strip_ansi("plain"), "plain");
/// ```
pub fn strip_ansi(s: &str) -> String {
    if !s.as_bytes().contains(&0x1b) {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            // Copy the run up to the next ESC (or end) verbatim; ASCII
            // ESC never occurs inside a multi-byte UTF-8 sequence. An
            // escape branch may have consumed part of a multi-byte
            // character (e.g. ESC followed by a lead byte); snap to the
            // next boundary so the slice below can never split a char.
            while i < bytes.len() && !s.is_char_boundary(i) {
                i += 1;
            }
            let start = i;
            while i < bytes.len() && bytes[i] != 0x1b {
                i += 1;
            }
            out.push_str(&s[start..i]);
            continue;
        }
        i += 1; // consume ESC
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'[' => {
                // CSI: parameter/intermediate bytes, then one final byte.
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
            }
            b']' => {
                // OSC: until BEL or ESC \ (ST).
                i += 1;
                while i < bytes.len() && bytes[i] != 0x07 && bytes[i] != 0x1b {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == 0x1b {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
            }
            b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/' => {
                // Charset designation: ESC ( X.
                i = (i + 2).min(bytes.len());
            }
            _ => {
                // Two-byte escape (ESC \, ESC M, …): drop both bytes.
                i += 1;
            }
        }
    }
    out
}

/// Cap on context lines retained per problem (rustc snippets, Python
/// source rows). Bounds memory when a hostile/broken tool floods
/// output after a diagnostic.
const MAX_CONTEXT_LINES: usize = 16;

/// A rustc/cargo diagnostic header awaiting its `--> file:line:col`
/// location line.
struct PendingDiag {
    severity: Severity,
    message: String,
    code: Option<String>,
}

/// An in-flight Python traceback.
struct PythonTrace {
    /// `(file, line)` per `File "…", line N` frame, outermost first.
    frames: Vec<(String, u32)>,
    /// Indented source/caret lines between frames.
    context: Vec<String>,
}

/// An in-flight Java stack trace.
struct JavaTrace {
    /// Exception header line (the message).
    header: String,
    /// `(file, line)` per located `at …(File.java:N)` frame, throw
    /// site first.
    frames: Vec<(String, u32)>,
    /// Resolved frames of the immediately enclosing trace, carried
    /// only into a `Caused by:` restart (#772): a trailing
    /// `... N more` line omits the cause's last N frames, which
    /// the JVM prints as identical to the enclosing trace's last
    /// N — they are appended from here when that line arrives, so
    /// a cause with no explicit frames still anchors at its throw
    /// site. Empty for an outermost (non-cause) trace.
    enclosing: Vec<(String, u32)>,
    /// Opened by a bare `printStackTrace()` header rather than
    /// `Exception in thread …` / `Caused by:` (#398): the bare
    /// shape is heuristic, so a frameless bare trace is dropped
    /// instead of surfacing as a location-less problem.
    bare: bool,
}

/// A javac colon diagnostic held for its source/caret lines: javac
/// prints `file.java:N: error: …` with no column, followed by the
/// source line and a caret line whose caret offset is the exact
/// column (#397) in UTF-16 code units (#681).
struct PendingJavac {
    problem: Problem,
    /// The indented source snippet line, once seen.
    snippet: Option<String>,
}

/// The 1-based char column a javac caret line points at in
/// `snippet` (#681). javac pads the caret line with spaces/tabs so
/// the caret's offset in that line is a count of UTF-16 code units
/// (Java chars — verified against javac 21: an emoji before the
/// error shifts the caret by 2, a CJK char by 1), while
/// [`Problem::col`] carries char columns, so the offset is mapped
/// through the snippet's own characters. A caret inside a non-BMP
/// char snaps down to that char and a caret at/past the snippet end
/// (the missing-`;` shape) clamps to `char_len + 1`, matching the
/// buffer index rules. Tabs count as one unit on both sides.
fn javac_caret_char_col(snippet: &str, caret_line: &str) -> Option<u32> {
    let at = caret_line.find('^')?;
    let caret_utf16: usize = caret_line[..at].chars().map(|c| c.len_utf16()).sum();
    let char_len = snippet.chars().count();
    let total_utf16: usize = snippet.chars().map(|c| c.len_utf16()).sum();
    if caret_utf16 >= total_utf16 {
        return Some(char_len as u32 + 1);
    }
    let mut offset = 0usize;
    for (index, c) in snippet.chars().enumerate() {
        if offset >= caret_utf16 {
            return Some(index as u32 + 1);
        }
        offset += c.len_utf16();
        if caret_utf16 < offset {
            return Some(index as u32 + 1);
        }
    }
    Some(char_len as u32 + 1)
}

/// The unit a toolchain printed its column in (#683). rustc already
/// prints char columns (verified); the colon-diag toolchains do not:
/// gcc prints display columns, clang byte columns, tsc UTF-16
/// columns (all ground-truthed — see [`Problem::col`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrintedColUnit {
    /// gcc: tabstop-8 display cells (wide = 2, combining = 0).
    Display,
    /// clang: UTF-8 bytes from the line start.
    Byte,
    /// tsc: UTF-16 code units from the line start.
    Utf16,
}

/// Display width of one char at display offset `before` (0-based):
/// tabs advance to the next multiple of 8 (gcc's tabstop), other
/// chars use wcwidth via `unicode-width` (wide/fullwidth and most
/// emoji = 2, combining/zero-width = 0, control = 0). This is the
/// per-char sum gcc's own column computation effectively performs;
/// grapheme-cluster shaping (ZWJ emoji sequences) is not modelled,
/// matching glibc `wcwidth` iteration.
fn display_char_width(c: char, before: usize) -> usize {
    if c == '\t' {
        return 8 - (before % 8);
    }
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Maps a 1-based printed column in `unit` over `source` to the
/// 1-based char column of the same position (#683). A printed
/// offset landing *inside* a multi-unit char (the second cell of a
/// wide char, a trailing UTF-8 byte, the second half of a surrogate
/// pair) snaps down to that char, and a printed offset at/past the
/// source end clamps to `char_len + 1` — the same rules as
/// [`javac_caret_char_col`].
fn printed_col_to_char_col(source: &str, printed: u32, unit: PrintedColUnit) -> u32 {
    let target = printed.saturating_sub(1) as usize;
    let mut acc = 0usize;
    for (index, c) in source.chars().enumerate() {
        if acc >= target {
            return index as u32 + 1;
        }
        acc += match unit {
            PrintedColUnit::Display => display_char_width(c, acc),
            PrintedColUnit::Byte => c.len_utf8(),
            PrintedColUnit::Utf16 => c.len_utf16(),
        };
        if acc > target {
            return index as u32 + 1;
        }
    }
    source.chars().count() as u32 + 1
}

/// Extracts the source text from a gcc snippet line
/// (`    7 |     return x;` → `    return x;`), when the line has
/// gcc's `<line#> |` gutter. Clang never prints a gutter, so its
/// presence also identifies the display-column shape (#683). The
/// separator space after `|` is stripped (further spaces are the
/// source line's own indentation); gcc has already expanded tabs in
/// the source to spaces by the time it prints it.
fn parse_gcc_gutter_source(line: &str) -> Option<String> {
    let rest = line.trim_start_matches([' ', '\t']);
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let after = rest[digits..].trim_start_matches(' ');
    let after = after.strip_prefix('|')?;
    let source = after.strip_prefix(' ').unwrap_or(after);
    Some(source.trim_end().to_string())
}

/// Whether a line is a snippet caret line: `^`-led (clang and javac
/// style, optionally `^~~~` ranges) or gcc's gutter caret
/// (`      | ^~~~`). Used to confirm a held gcc/clang diagnostic's
/// snippet actually belongs to it (#683), mirroring the javac hold.
fn is_caret_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with('^') {
        return true;
    }
    trimmed
        .strip_prefix('|')
        .is_some_and(|rest| rest.trim_start().starts_with('^'))
}

/// Extracts the source text from a tsc `--pretty` snippet line
/// (`7 foo();` → `foo();`), when the line carries tsc's
/// `<line#> ` gutter (no pipe). One separator space is stripped;
/// tsc replaces tabs in the printed source with a single space,
/// which is one char there just as a tab is one char in the file,
/// so UTF-16 → char mapping over the result stays exact (#683).
fn parse_tsc_snippet_source(line: &str) -> Option<String> {
    let rest = line.trim_start_matches(' ');
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let source = rest[digits..].strip_prefix(' ')?;
    Some(source.trim_end().to_string())
}

/// Whether `line` could be a clang-style verbatim snippet line for
/// a held diagnostic (#683): anything that would itself open a
/// multi-line state or match a diagnostic below in the pipeline
/// disqualifies it, so the hold flushes and the line is processed
/// normally instead of being buffered as a snippet.
fn could_be_verbatim_snippet(line: &str, trimmed: &str) -> bool {
    if trimmed.is_empty() || is_caret_line(line) {
        return false;
    }
    if parse_colon_diag(line).is_some()
        || parse_bare_severity_line(trimmed).is_some()
        || parse_rust_header(trimmed).is_some()
        || parse_arrow_location(trimmed).is_some()
        || is_java_exception_header(line)
        || is_bare_java_exception_header(line)
        || line.starts_with("Traceback (most recent call last):")
        || trimmed == "* What went wrong:"
        || parse_gradle_where(trimmed).is_some()
        || parse_script_line(trimmed).is_some()
        || parse_junit_header(line, trimmed).is_some()
        || parse_tsc_location_only(trimmed).is_some()
        || parse_tsc_error_line(trimmed).is_some()
        || parse_tsc_paren(line).is_some()
        || parse_tsc_dash(line).is_some()
    {
        return false;
    }
    true
}

/// A gcc/clang colon diagnostic held for its snippet/caret lines:
/// the header's printed column is in the toolchain's own units, so
/// emission waits until the lines that follow identify the unit
/// and supply the source to map over (#683, the javac hold applied
/// to a header that *does* carry a column).
struct PendingClang {
    problem: Problem,
    /// The printed column, verbatim from the header.
    printed_col: u32,
    /// gcc gutter source (`<line#> | …`), once seen. Trusted
    /// without the caret line: the gutter shape cannot be ordinary
    /// output, and gcc prints no snippet at all when caret
    /// diagnostics are off.
    gutter_source: Option<String>,
    /// The raw gutter line, for `context`.
    gutter_raw: Option<String>,
    /// A verbatim (clang-shaped) candidate source line, awaiting
    /// its caret line for confirmation. Unconfirmed candidates are
    /// reprocessed as ordinary lines when the hold flushes, so
    /// buffering one can never swallow a real diagnostic.
    candidate: Option<String>,
}

/// A tsc `--pretty` diagnostic held for its snippet/tilde lines:
/// tsc's printed column is UTF-16-based, convertible only against
/// the source line pretty mode prints after a blank (#683).
struct PendingTscSnippet {
    problem: Problem,
    /// The printed (UTF-16) column, verbatim from the header.
    printed_col: u32,
    /// Snippet source (gutter stripped), once seen.
    snippet: Option<String>,
    /// The raw snippet line, for `context`.
    snippet_raw: Option<String>,
}

/// An in-flight Gradle `* What went wrong:` block.
struct GradleBlock {
    /// Trimmed block lines (the problem message joins them).
    lines: Vec<String>,
    /// Failing task from `Execution failed for task ':test'.`
    task: Option<String>,
}

/// An in-flight JUnit 5 failure report.
struct JunitFailure {
    /// Test name from the header (`Day01Test > part1()`), when seen.
    test: Option<String>,
    /// Exception line text (assertion message), when seen.
    exception: Option<String>,
    /// Exception class (the FQCN heading the exception line).
    code: Option<String>,
}

/// Streaming problem matcher. See the module docs for the invariant
/// (chunk-split equivalence) and the shape catalogue.
pub struct ProblemParser {
    enabled: [bool; 6],
    /// Incomplete trailing line (raw, ANSI not yet stripped).
    partial: String,
    pending: Option<PendingDiag>,
    pending_tsc: Option<(String, Option<u32>, Option<u32>)>,
    python: Option<PythonTrace>,
    java: Option<JavaTrace>,
    gradle_block: Option<GradleBlock>,
    junit: Option<JunitFailure>,
    /// Kotlin DSL `Line <n>:` awaiting its caret/message line.
    script_line: Option<u32>,
    /// Gradle `* Where:` location (`Build file '…' line: N`) awaiting
    /// the problem it locates (script-evaluation failures carry no
    /// per-line diagnostic of their own).
    gradle_where: Option<(String, u32, Option<u32>)>,
    /// Index into `problems` currently collecting rustc snippet lines.
    rust_context: Option<usize>,
    /// A column-less javac diagnostic awaiting its caret line (#397).
    pending_javac: Option<PendingJavac>,
    /// A gcc/clang diagnostic awaiting its snippet/caret lines so
    /// its printed column can be converted to chars (#683).
    pending_clang: Option<PendingClang>,
    /// A tsc `--pretty` diagnostic awaiting its snippet/tilde
    /// lines for the same conversion (#683).
    pending_tsc_snippet: Option<PendingTscSnippet>,
    problems: Vec<Problem>,
}

impl Default for ProblemParser {
    /// A parser with every matcher enabled (auto-detect per line).
    fn default() -> Self {
        Self::with_kinds(MatcherKind::ALL)
    }
}

impl ProblemParser {
    /// A parser recognising only `kinds`. An empty slice recognises
    /// nothing (every problem is still counted nowhere — feed/finish
    /// simply produce no problems).
    pub fn with_kinds(kinds: impl IntoIterator<Item = MatcherKind>) -> Self {
        let mut enabled = [false; 6];
        for k in kinds {
            enabled[k.index()] = true;
        }
        Self {
            enabled,
            partial: String::new(),
            pending: None,
            pending_tsc: None,
            python: None,
            java: None,
            gradle_block: None,
            junit: None,
            script_line: None,
            gradle_where: None,
            rust_context: None,
            pending_javac: None,
            pending_clang: None,
            pending_tsc_snippet: None,
            problems: Vec::new(),
        }
    }

    /// A parser restricted to [`MatcherKind::for_program`]'s set —
    /// the right default for a task whose program is known.
    pub fn for_program(program: &str) -> Self {
        Self::with_kinds(MatcherKind::for_program(program))
    }

    /// Whether `kind` is enabled in this parser.
    pub fn is_enabled(&self, kind: MatcherKind) -> bool {
        self.enabled[kind.index()]
    }

    /// All problems matched so far (including a just-emitted one whose
    /// context lines may still accumulate).
    pub fn problems(&self) -> &[Problem] {
        &self.problems
    }

    /// Drops the partial line, pending multi-line state, and all
    /// matched problems — ready to parse a fresh run's output.
    pub fn reset(&mut self) {
        self.partial.clear();
        self.pending = None;
        self.pending_tsc = None;
        self.python = None;
        self.java = None;
        self.gradle_block = None;
        self.junit = None;
        self.script_line = None;
        self.gradle_where = None;
        self.rust_context = None;
        self.pending_javac = None;
        self.pending_clang = None;
        self.pending_tsc_snippet = None;
        self.problems.clear();
    }

    /// Feeds one streamed chunk; returns the problems *completed* by
    /// this chunk (the rest are visible via [`problems`](Self::problems)).
    /// Chunks may split anywhere, including mid-line and mid-escape.
    pub fn feed(&mut self, chunk: &str) -> Vec<Problem> {
        let mut done = Vec::new();
        let mut rest = chunk;
        loop {
            match rest.find('\n') {
                Some(nl) => {
                    self.partial.push_str(&rest[..nl]);
                    let line = std::mem::take(&mut self.partial);
                    self.process_line(&line, &mut done);
                    rest = &rest[nl + 1..];
                }
                None => {
                    self.partial.push_str(rest);
                    break;
                }
            }
        }
        done
    }

    /// Feeds one complete line (no trailing `\n` needed). Equivalent
    /// to [`feed`](Self::feed) with a newline appended.
    pub fn feed_line(&mut self, line: &str) -> Vec<Problem> {
        let mut done = Vec::new();
        self.process_line(line, &mut done);
        done
    }

    /// Flushes the partial line and any pending multi-line diagnostic
    /// (an unterminated traceback, a rustc header whose location never
    /// arrived), returning the problems completed by the flush.
    pub fn finish(&mut self) -> Vec<Problem> {
        let mut done = Vec::new();
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.process_line(&line, &mut done);
        }
        self.flush_pending(&mut done);
        self.flush_javac(&mut done);
        self.flush_clang(&mut done);
        self.flush_tsc_snippet(&mut done);
        if let Some(trace) = self.python.take() {
            self.emit_python(trace, None, &mut done);
        }
        if let Some(trace) = self.java.take() {
            // A bare header that never collected a frame was a
            // stray mention, not a failure (#398).
            if !(trace.bare && trace.frames.is_empty()) {
                self.emit_java(trace, &mut done);
            }
        }
        if let Some(block) = self.gradle_block.take() {
            self.emit_gradle_block(block, &mut done);
        }
        self.flush_junit(&mut done);
        self.script_line = None;
        done
    }

    fn enabled_kind(&self, kind: MatcherKind) -> bool {
        self.enabled[kind.index()]
    }

    /// The fallback kind for location-less problems: the sole enabled
    /// kind, else the first enabled in `ALL` order, else Rust (the
    /// parser still only emits when at least one kind is enabled).
    fn fallback_kind(&self) -> MatcherKind {
        MatcherKind::ALL
            .into_iter()
            .find(|k| self.enabled_kind(*k))
            .unwrap_or(MatcherKind::Rust)
    }

    fn emit(&mut self, problem: Problem, done: &mut Vec<Problem>) {
        let mut problem = problem;
        // A Gradle `* Where:` header locates the next Java problem:
        // script-evaluation failures have no diagnostic line of
        // their own, and a script diagnostic that carries its own
        // location simply consumes the header.
        if problem.kind == MatcherKind::Java {
            if let Some((file, line, col)) = self.gradle_where.take() {
                if problem.file.is_none() {
                    problem.file = Some(file);
                    // Mirror `Problem::located`: 0 is the "unknown"
                    // sentinel, never a position (#673).
                    problem.line = Some(line).filter(|&n| n > 0);
                    problem.col = col.filter(|&c| c > 0).filter(|_| problem.line.is_some());
                }
            }
        }
        self.problems.push(problem);
        done.push(self.problems.last().unwrap().clone());
    }

    /// Emits a pending rustc header (location-less), honouring the
    /// summary-suppression rules.
    fn flush_pending(&mut self, done: &mut Vec<Problem>) {
        if let Some(p) = self.pending.take() {
            if !is_summary(&p.message) && self.enabled_kind(MatcherKind::Rust) {
                let mut prob = Problem::new(p.severity, p.message, MatcherKind::Rust);
                prob.code = p.code;
                self.emit(prob, done);
            }
        }
        self.pending_tsc = None;
    }

    /// Emits a colon diagnostic, holding a column-less Java one for
    /// the source/caret lines javac prints immediately after it
    /// (#397): the caret offset becomes the problem's column.
    /// Everything else emits at once, as before.
    fn hold_or_emit_javac(&mut self, problem: Problem, done: &mut Vec<Problem>) {
        let holdable = problem.kind == MatcherKind::Java
            && problem.col.is_none()
            && problem.line.is_some()
            && problem
                .file
                .as_deref()
                .is_some_and(|f| f.to_ascii_lowercase().ends_with(".java"));
        if holdable {
            // Mirror `emit`'s `* Where:` consumption now: a located
            // diagnostic consumes the header even though it is
            // re-emitted a line or two later.
            self.gradle_where.take();
            self.pending_javac = Some(PendingJavac {
                problem,
                snippet: None,
            });
        } else {
            self.emit(problem, done);
        }
    }

    /// Emits a held javac diagnostic unchanged (no caret line ever
    /// arrived, or the stream ended first).
    fn flush_javac(&mut self, done: &mut Vec<Problem>) {
        if let Some(held) = self.pending_javac.take() {
            self.emit(held.problem, done);
        }
    }

    /// Holds a gcc/clang colon diagnostic for its snippet/caret
    /// lines (#683): the printed column is in the toolchain's own
    /// units, so the char column can only be computed once the
    /// source line arrives. Only located Clang-kind problems with
    /// a column are held; everything else emits at once.
    fn hold_clang(&mut self, problem: Problem) {
        let printed_col = problem.col.unwrap_or(0);
        self.pending_clang = Some(PendingClang {
            problem,
            printed_col,
            gutter_source: None,
            gutter_raw: None,
            candidate: None,
        });
    }

    /// Emits a held gcc/clang diagnostic without (or before) its
    /// caret line. A gcc gutter snippet is a trusted shape, so it
    /// still converts (display units) and rides along as context;
    /// a merely-buffered verbatim candidate was never confirmed as
    /// the snippet, so the printed column stands and the candidate
    /// is reprocessed as an ordinary line (it may be the next
    /// diagnostic or plain output — buffering must not swallow it).
    /// Reprocessing is safe: candidates exclude every line shape
    /// that could re-enter this hold.
    fn flush_clang(&mut self, done: &mut Vec<Problem>) {
        let Some(held) = self.pending_clang.take() else {
            return;
        };
        let mut prob = held.problem;
        let candidate = if let Some(source) = &held.gutter_source {
            prob.col = Some(printed_col_to_char_col(
                source,
                held.printed_col,
                PrintedColUnit::Display,
            ));
            prob.context = vec![held.gutter_raw.clone().unwrap_or_default()];
            None
        } else {
            held.candidate.clone()
        };
        self.emit(prob, done);
        if let Some(candidate) = candidate {
            self.process_line(&candidate, done);
        }
    }

    /// Emits a held gcc/clang diagnostic at its caret line,
    /// converting the printed column over the confirmed snippet
    /// (#683). Gutter snippets are gcc's (display columns);
    /// verbatim snippets are clang's (byte columns) — except a
    /// snippet still containing tabs, which neither gcc nor clang
    /// ever prints (both expand tabs before printing): such a
    /// tab-preserving shape carries display columns by the only
    /// documented assumption for it, so it converts as display.
    fn emit_clang_at_caret(&mut self, caret_line: &str, done: &mut Vec<Problem>) {
        let Some(held) = self.pending_clang.take() else {
            return;
        };
        let mut prob = held.problem;
        let (source, raw, unit) = if let Some(source) = &held.gutter_source {
            (
                source.clone(),
                held.gutter_raw.clone().unwrap_or_default(),
                PrintedColUnit::Display,
            )
        } else {
            let candidate = held.candidate.clone().unwrap_or_default();
            let unit = if candidate.contains('\t') {
                PrintedColUnit::Display
            } else {
                PrintedColUnit::Byte
            };
            let raw = candidate.clone();
            (candidate, raw, unit)
        };
        prob.col = Some(printed_col_to_char_col(&source, held.printed_col, unit));
        prob.context = vec![raw, caret_line.trim_end().to_string()];
        self.emit(prob, done);
    }

    /// Holds a tsc `--pretty` diagnostic for its snippet/tilde
    /// lines (#683), or emits it at once when it carries no
    /// column to convert.
    fn hold_or_emit_tsc(&mut self, problem: Problem, done: &mut Vec<Problem>) {
        match problem.col {
            Some(printed_col) => {
                self.pending_tsc_snippet = Some(PendingTscSnippet {
                    problem,
                    printed_col,
                    snippet: None,
                    snippet_raw: None,
                });
            }
            None => self.emit(problem, done),
        }
    }

    /// Emits a held tsc diagnostic unchanged: its snippet/tilde
    /// pair never completed (non-pretty-shaped stream, or EOF), so
    /// the printed UTF-16 column stands as documented on
    /// [`Problem::col`].
    fn flush_tsc_snippet(&mut self, done: &mut Vec<Problem>) {
        if let Some(held) = self.pending_tsc_snippet.take() {
            self.emit(held.problem, done);
        }
    }

    fn emit_python(
        &mut self,
        trace: PythonTrace,
        exception: Option<String>,
        done: &mut Vec<Problem>,
    ) {
        if !self.enabled_kind(MatcherKind::Python) || trace.frames.is_empty() {
            return;
        }
        // The innermost frame is the *last* one listed.
        let (file, line) = trace.frames.last().unwrap().clone();
        let message = exception.unwrap_or_else(|| "Python traceback".to_string());
        let mut prob = Problem::located(
            Severity::Error,
            message.clone(),
            MatcherKind::Python,
            file,
            Some(line),
            None,
        );
        prob.context = trace.context.into_iter().take(MAX_CONTEXT_LINES).collect();
        self.emit(prob, done);
    }

    fn emit_java(&mut self, trace: JavaTrace, done: &mut Vec<Problem>) {
        if !self.enabled_kind(MatcherKind::Java) {
            return;
        }
        // The throw site is the *first* frame listed.
        let prob = match trace.frames.first() {
            Some((file, line)) => Problem::located(
                Severity::Error,
                trace.header.clone(),
                MatcherKind::Java,
                file.clone(),
                Some(*line),
                None,
            ),
            None => Problem::new(Severity::Error, trace.header.clone(), MatcherKind::Java),
        };
        self.emit(prob, done);
    }

    /// Emits a Kotlin DSL script error from its caret line
    /// (`^ Unresolved reference: …`): location-less with the script
    /// line recorded — the consumer resolves the build script file.
    fn emit_script_caret(&mut self, trimmed: &str, done: &mut Vec<Problem>) {
        let n = self.script_line.take();
        if !self.enabled_kind(MatcherKind::Java) {
            return;
        }
        let after = trimmed
            .rsplit('^')
            .next()
            .map(str::trim)
            .unwrap_or_default();
        let message = if after.is_empty() {
            "script compilation error".to_string()
        } else {
            after.to_string()
        };
        let mut prob = Problem::new(Severity::Error, message, MatcherKind::Java);
        // `Line 0:` is the toolchain's "unknown" sentinel, not a
        // 1-based line — drop it like `Problem::located` does
        // (#673, fuzz-found: a `Some(0)` line reached the UI).
        prob.line = n.filter(|&n| n > 0);
        self.emit(prob, done);
    }

    /// Emits a collected Gradle `* What went wrong:` block as one
    /// location-less problem (the failing task rides in `code`).
    fn emit_gradle_block(&mut self, block: GradleBlock, done: &mut Vec<Problem>) {
        if !self.enabled_kind(MatcherKind::Java) || block.lines.is_empty() {
            return;
        }
        let mut prob = Problem::new(Severity::Error, block.lines.join(" "), MatcherKind::Java);
        prob.code = block.task;
        self.emit(prob, done);
    }

    /// Flushes an armed JUnit failure that never reached a user
    /// frame: still worth one location-less problem so the failure
    /// does not vanish. A bare test header (no exception seen) is
    /// dropped — the Gradle summary block reports the failure.
    fn flush_junit(&mut self, done: &mut Vec<Problem>) {
        if let Some(j) = self.junit.take() {
            if !self.enabled_kind(MatcherKind::Java) {
                return;
            }
            if let Some(exception) = j.exception {
                let message = match j.test {
                    Some(test) => format!("{test}: {exception}"),
                    None => exception,
                };
                let mut prob = Problem::new(Severity::Error, message, MatcherKind::Java);
                prob.code = j.code;
                self.emit(prob, done);
            }
        }
    }

    /// Core per-line state machine. `raw` excludes the `\n`.
    fn process_line(&mut self, raw: &str, done: &mut Vec<Problem>) {
        let stripped = strip_ansi(raw);
        // CRLF first (one trailing CR), then CR-progress rewrites keep
        // only the segment after the last CR.
        let stripped = stripped.strip_suffix('\r').unwrap_or(&stripped);
        let line = match stripped.rfind('\r') {
            Some(at) => &stripped[at + 1..],
            None => stripped,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            self.flush_pending(done);
            self.flush_javac(done);
            self.flush_clang(done);
            // tsc `--pretty` prints a blank between the diagnostic
            // header and its snippet (#683): a hold still waiting
            // for its snippet survives blanks; one whose snippet
            // arrived but whose tilde line did not flushes here.
            let tsc_awaiting_snippet = self
                .pending_tsc_snippet
                .as_ref()
                .is_some_and(|p| p.snippet.is_none());
            if !tsc_awaiting_snippet {
                self.flush_tsc_snippet(done);
            }
            if let Some(trace) = self.java.take() {
                let has_frames = !trace.frames.is_empty();
                if has_frames {
                    self.emit_java(trace, done);
                }
            }
            // A blank line does not end a Gradle `* What went wrong:`
            // block (Kotlin script-error blocks contain blanks); it
            // ends at `* Try:` / `BUILD FAILED` / EOF (`finish`).
            self.flush_junit(done);
            self.script_line = None;
            self.rust_context = None;
            return;
        }

        // --- inside a Python traceback ---------------------------------
        if self.python.is_some() {
            if let Some((file, ln)) = parse_python_frame(trimmed) {
                let trace = self.python.as_mut().unwrap();
                trace.frames.push((file, ln));
                return;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                let trace = self.python.as_mut().unwrap();
                if trace.context.len() < MAX_CONTEXT_LINES {
                    trace.context.push(line.trim_end().to_string());
                }
                return;
            }
            // A non-indented line is the exception line — unless it
            // opens the *next* traceback, in which case this trace was
            // truncated (still worth emitting).
            let trace = self.python.take().unwrap();
            self.emit_python(trace, Some(line.trim_end().to_string()), done);
            if line.starts_with("Traceback (most recent call last):") {
                self.python = Some(PythonTrace {
                    frames: Vec::new(),
                    context: Vec::new(),
                });
            }
            return;
        }

        // --- inside a JUnit failure report ------------------------------
        if self.junit.is_some() {
            let terminator = trimmed.starts_with("> Task")
                || trimmed.starts_with("FAILURE:")
                || trimmed.starts_with("BUILD ")
                || trimmed == "* What went wrong:"
                || is_junit_summary_line(trimmed)
                || is_java_exception_header(line);
            // A bare exception header is deliberately NOT a JUnit
            // terminator (#398): unindented JUnit reports print the
            // exception line at column 0, where the bare shape
            // would claim it and anchor at the first (framework)
            // frame instead of the JUnit state's first user frame.
            if terminator {
                self.flush_junit(done);
                // Fall through: the line may open a Gradle block, a
                // stack trace, or a fresh failure below.
            } else if let Some((class, loc)) = parse_java_frame_full(trimmed) {
                match loc {
                    Some((file, ln))
                        if !is_framework_class(&class)
                            && MatcherKind::from_extension(&file) == Some(MatcherKind::Java) =>
                    {
                        let j = self.junit.take().unwrap();
                        let message = match (j.test, j.exception) {
                            (Some(test), Some(ex)) => format!("{test}: {ex}"),
                            (_, Some(ex)) => ex,
                            (Some(test), None) => test,
                            (None, None) => "JUnit failure".to_string(),
                        };
                        let mut prob = Problem::located(
                            Severity::Error,
                            message,
                            MatcherKind::Java,
                            file,
                            Some(ln),
                            None,
                        );
                        prob.code = j.code;
                        self.emit(prob, done);
                        return;
                    }
                    // Framework / unknown-source frame: keep waiting
                    // for the first user frame.
                    _ => return,
                }
            } else if self.junit.as_ref().is_some_and(|j| j.exception.is_none()) {
                // Gradle's short console format prints no frames to
                // wait for: `<Exception> at <File>.java:<line>` is
                // already the located failure.
                if let Some((code, exception, file, ln)) = parse_junit_short_exception(trimmed) {
                    let j = self.junit.take().unwrap();
                    let message = match j.test {
                        Some(test) => format!("{test}: {exception}"),
                        None => exception,
                    };
                    let mut prob = Problem::located(
                        Severity::Error,
                        message,
                        MatcherKind::Java,
                        file,
                        Some(ln),
                        None,
                    );
                    prob.code = Some(code);
                    self.emit(prob, done);
                    return;
                }
                match parse_junit_exception(trimmed) {
                    Some((code, message)) => {
                        let j = self.junit.as_mut().unwrap();
                        j.exception = Some(message);
                        j.code = Some(code);
                        return;
                    }
                    None if line.starts_with(' ') || line.starts_with('\t') => {
                        // Indented report furniture between the header
                        // and the exception (the console's
                        // `MethodSource […]` line): keep waiting.
                        return;
                    }
                    None => {
                        // A fresh non-indented line with no exception
                        // seen: drop the state silently and process
                        // the line afresh (it may be the next test's
                        // header or an unrelated diagnostic).
                        self.junit = None;
                    }
                }
            } else {
                // Exception seen but the report moved on without a
                // frame: flush location-less, then process afresh.
                self.flush_junit(done);
            }
        }

        // --- inside a Gradle `* What went wrong:` block -------------------
        if self.gradle_block.is_some() {
            if trimmed.starts_with("* Try:")
                || trimmed.starts_with("BUILD FAILED")
                || trimmed.starts_with("FAILURE:")
            {
                let block = self.gradle_block.take().unwrap();
                self.emit_gradle_block(block, done);
                // Fall through: `* Try:`/`BUILD FAILED` match nothing
                // below; `FAILURE:` re-enters via its own handling.
            } else {
                // Kotlin DSL script errors nest inside the block:
                // `Line 12:` + a caret line become their own problem
                // (the block summary still carries the rest).
                if self.script_line.is_some() && trimmed.contains('^') {
                    self.emit_script_caret(trimmed, done);
                    return;
                }
                if let Some(n) = parse_script_line(trimmed) {
                    self.script_line = Some(n);
                    return;
                }
                // Groovy DSL script diagnostics likewise nest inside
                // the block (`build file '…': 11: … @ line 11,
                // column 18`): their own located problem, with the
                // block summary still carrying the rest.
                if self.enabled_kind(MatcherKind::Java) {
                    if let Some(prob) = parse_gradle_script_diag(trimmed) {
                        self.emit(prob, done);
                        return;
                    }
                }
                let block = self.gradle_block.as_mut().unwrap();
                if block.task.is_none() {
                    block.task = gradle_task_code(trimmed);
                }
                if block.lines.len() < MAX_CONTEXT_LINES {
                    block.lines.push(trimmed.to_string());
                }
                return;
            }
        }

        // --- inside a Java stack trace ---------------------------------
        if self.java.is_some() {
            // `... N more` (#772): the JVM omits the cause's last N
            // frames because they duplicate the enclosing trace's
            // last N. Append them from the carried enclosing
            // frames so a frameless cause still anchors; with
            // explicit frames present this only completes the
            // trace (the anchor stays the first explicit frame).
            if let Some(more) = parse_java_more_line(trimmed) {
                let trace = self.java.as_mut().unwrap();
                let skip = trace.enclosing.len().saturating_sub(more);
                let omitted: Vec<(String, u32)> = trace.enclosing[skip..].to_vec();
                trace.frames.extend(omitted);
                return;
            }
            if let Some(loc) = parse_java_frame(trimmed) {
                if let Some(loc) = loc {
                    self.java.as_mut().unwrap().frames.push(loc);
                }
                return;
            }
            let strong_header = is_java_exception_header(line);
            let restarting = strong_header || is_bare_java_exception_header(line);
            let trace = self.java.take().unwrap();
            // Only a `Caused by:` restart inherits the enclosing
            // frames for a later `... N more` line (#772); a fresh
            // outermost trace never does.
            let enclosing = if line.trim_start().starts_with("Caused by:") {
                trace.frames.clone()
            } else {
                Vec::new()
            };
            if !trace.frames.is_empty() || (!restarting && !trace.bare) {
                self.emit_java(trace, done);
            } else {
                // Header with no frames yet, immediately superseded by
                // another header (chained `Caused by:`): drop it. A
                // bare header that produced no frames before ordinary
                // output resumed is dropped the same way (#398).
            }
            if restarting {
                self.java = Some(JavaTrace {
                    header: java_header_message(line),
                    frames: Vec::new(),
                    enclosing,
                    bare: !strong_header,
                });
                return;
            }
            // Otherwise fall through and process this line afresh.
        }

        // --- held javac diagnostic awaiting its caret line (#397) -------
        if self.pending_javac.is_some() {
            let have_snippet = self.pending_javac.as_ref().unwrap().snippet.is_some();
            if have_snippet && trimmed.starts_with('^') {
                let held = self.pending_javac.take().unwrap();
                let mut prob = held.problem;
                // javac aligns the caret by UTF-16 code units, not
                // chars (#681): convert against the snippet line so
                // `prob.col` stays in the char units every consumer
                // (jump-to-error, above all) expects.
                let snippet = held.snippet.unwrap();
                prob.col = javac_caret_char_col(&snippet, line);
                prob.context = vec![snippet, line.trim_end().to_string()];
                self.emit(prob, done);
                return;
            }
            if !have_snippet
                && (line.starts_with(' ') || line.starts_with('\t'))
                && parse_colon_diag(line).is_none()
                && !is_java_exception_header(line)
            {
                self.pending_javac.as_mut().unwrap().snippet = Some(line.trim_end().to_string());
                return;
            }
            // Anything else: no caret is coming for the held
            // diagnostic (or none was printed). Emit it unchanged
            // and process this line normally below.
            self.flush_javac(done);
        }

        // --- held gcc/clang diagnostic awaiting snippet/caret (#683) ----
        if self.pending_clang.is_some() {
            let awaiting_caret = self
                .pending_clang
                .as_ref()
                .is_some_and(|p| p.gutter_source.is_some() || p.candidate.is_some());
            if !awaiting_caret {
                if let Some(source) = parse_gcc_gutter_source(line) {
                    let held = self.pending_clang.as_mut().unwrap();
                    held.gutter_raw = Some(line.trim_end().to_string());
                    held.gutter_source = Some(source);
                    return;
                }
                if could_be_verbatim_snippet(line, trimmed) {
                    self.pending_clang.as_mut().unwrap().candidate =
                        Some(line.trim_end().to_string());
                    return;
                }
                // No snippet is coming (caret diagnostics off, or
                // back-to-back diagnostics): emit unchanged and
                // process this line normally below.
                self.flush_clang(done);
            } else if is_caret_line(line) {
                self.emit_clang_at_caret(line, done);
                return;
            } else {
                // Snippet seen but no caret follows: gutter shapes
                // still convert; a verbatim candidate flushes
                // unchanged and is reprocessed (see `flush_clang`).
                self.flush_clang(done);
            }
        }

        // --- held tsc `--pretty` diagnostic awaiting snippet/tilde (#683)
        if self.pending_tsc_snippet.is_some() {
            let have_snippet = self
                .pending_tsc_snippet
                .as_ref()
                .is_some_and(|p| p.snippet.is_some());
            if !have_snippet {
                if let Some(source) = parse_tsc_snippet_source(line) {
                    let held = self.pending_tsc_snippet.as_mut().unwrap();
                    held.snippet_raw = Some(line.trim_end().to_string());
                    held.snippet = Some(source);
                    return;
                }
                self.flush_tsc_snippet(done);
            } else if trimmed.starts_with('~') {
                let held = self.pending_tsc_snippet.take().unwrap();
                let mut prob = held.problem;
                prob.col = Some(printed_col_to_char_col(
                    held.snippet.as_deref().unwrap_or_default(),
                    held.printed_col,
                    PrintedColUnit::Utf16,
                ));
                prob.context = vec![
                    held.snippet_raw.unwrap_or_default(),
                    line.trim_end().to_string(),
                ];
                self.emit(prob, done);
                return;
            } else {
                // Snippet without its tilde line: emit unchanged
                // (the snippet line itself matched nothing below,
                // so consuming it loses no diagnostic).
                self.flush_tsc_snippet(done);
            }
        }

        // --- states that open a multi-line diagnostic -------------------
        if line.starts_with("Traceback (most recent call last):")
            && self.enabled_kind(MatcherKind::Python)
        {
            self.python = Some(PythonTrace {
                frames: Vec::new(),
                context: Vec::new(),
            });
            return;
        }
        let strong_header = is_java_exception_header(line);
        if (strong_header || is_bare_java_exception_header(line))
            && self.enabled_kind(MatcherKind::Java)
        {
            self.java = Some(JavaTrace {
                header: java_header_message(line),
                frames: Vec::new(),
                enclosing: Vec::new(),
                bare: !strong_header,
            });
            return;
        }
        // `* Where:` block header (`Build file '…' line: 11`): remember
        // the location for the next Java problem (consumed in `emit`).
        if self.enabled_kind(MatcherKind::Java) {
            if let Some(loc) = parse_gradle_where(trimmed) {
                self.gradle_where = Some(loc);
                return;
            }
        }
        if trimmed == "* What went wrong:" && self.enabled_kind(MatcherKind::Java) {
            self.gradle_block = Some(GradleBlock {
                lines: Vec::new(),
                task: None,
            });
            return;
        }
        if self.enabled_kind(MatcherKind::Java) {
            if let Some(test) = parse_junit_header(line, trimmed) {
                self.junit = Some(JunitFailure {
                    test: Some(test),
                    exception: None,
                    code: None,
                });
                return;
            }
            if let Some(test) = trimmed.strip_prefix("JUnit Jupiter:") {
                self.junit = Some(JunitFailure {
                    test: Some(test.trim().to_string()),
                    exception: None,
                    code: None,
                });
                return;
            }
        }

        // --- rustc pending header ---------------------------------------
        if self.pending.is_some() {
            if let Some((file, ln, col)) = parse_arrow_location(trimmed) {
                let p = self.pending.take().unwrap();
                let mut prob =
                    Problem::located(p.severity, p.message, MatcherKind::Rust, file, ln, col);
                prob.code = p.code;
                self.emit(prob, done);
                self.rust_context = Some(self.problems.len() - 1);
                return;
            }
            // Location never came: flush location-less, then process
            // this line as a fresh diagnostic below.
            self.flush_pending(done);
        }

        // --- tsc location awaiting its `error TS…` line -----------------
        if self.pending_tsc.is_some() {
            if let Some((sev, code, msg)) = parse_tsc_error_line(trimmed) {
                let (file, ln, col) = self.pending_tsc.take().unwrap();
                let mut prob = Problem::located(sev, msg, MatcherKind::Tsc, file, ln, col);
                prob.code = Some(code);
                // `--pretty` tails (blank/snippet/tilde) may follow
                // (#683); hold so the UTF-16 column can convert.
                self.hold_or_emit_tsc(prob, done);
                return;
            }
            self.pending_tsc = None;
        }

        // --- Kotlin DSL `Line <n>:` script-error opener -------------------
        if self.enabled_kind(MatcherKind::Java) {
            if let Some(n) = parse_script_line(trimmed) {
                self.script_line = Some(n);
                return;
            }
        }

        // --- Kotlin DSL script-error caret line -------------------------
        if self.script_line.is_some() {
            if trimmed.contains('^') {
                self.emit_script_caret(trimmed, done);
                return;
            }
            // The line after `Line <n>:` was not the caret line: the
            // pending script error is stale, drop it and move on.
            self.script_line = None;
        }

        // --- rustc snippet/context lines --------------------------------
        if let Some(idx) = self.rust_context {
            if is_rust_snippet_line(line) {
                let prob = &mut self.problems[idx];
                if prob.context.len() < MAX_CONTEXT_LINES {
                    prob.context.push(line.trim_end().to_string());
                }
                if let Some(p) = done.last_mut() {
                    if p.kind == MatcherKind::Rust {
                        p.context = self.problems[idx].context.clone();
                    }
                }
                return;
            }
        }
        self.rust_context = None;

        // --- rustc / cargo header ---------------------------------------
        if self.enabled_kind(MatcherKind::Rust) {
            if let Some(loc_problem) = parse_rust_panic(trimmed) {
                self.emit(loc_problem, done);
                return;
            }
            if let Some((sev, msg, code)) = parse_rust_header(trimmed) {
                if !is_summary(&msg) {
                    self.pending = Some(PendingDiag {
                        severity: sev,
                        message: msg,
                        code,
                    });
                }
                return;
            }
            // A bare `--> …` with no pending header is a secondary
            // span of an already-emitted diagnostic: ignore it.
            if parse_arrow_location(trimmed).is_some() {
                return;
            }
        }

        // --- tsc shapes ---------------------------------------------------
        if self.enabled_kind(MatcherKind::Tsc) {
            if let Some(prob) = parse_tsc_paren(line) {
                self.emit(prob, done);
                return;
            }
            if let Some(prob) = parse_tsc_dash(line) {
                // The dash form is tsc's `--pretty` header: a
                // blank, snippet and tilde lines follow (#683).
                // Held for conversion; streams without that tail
                // flush the problem unchanged (UTF-16 column).
                self.hold_or_emit_tsc(prob, done);
                return;
            }
            if let Some(loc) = parse_tsc_location_only(trimmed) {
                self.pending_tsc = Some(loc);
                return;
            }
        }

        // --- Kotlin `e:` / `w:` / `i:` diagnostics ------------------------
        if self.enabled_kind(MatcherKind::Java) {
            if let Some(prob) = parse_kotlin_diag(line) {
                self.emit(prob, done);
                return;
            }
        }

        // --- shared `path:line:col: severity:` shape ----------------------
        if let Some(colon) = parse_colon_diag(line) {
            let kind = colon.kind.unwrap_or_else(|| self.fallback_kind());
            // A located diagnostic whose implied kind is disabled is
            // not ours (e.g. a Swift line in a Rust-only parse).
            if colon.kind.is_none_or(|k| self.enabled_kind(k)) {
                let mut prob = match (colon.file, colon.line) {
                    (Some(f), ln) => Problem::located(
                        colon.severity,
                        colon.message.clone(),
                        kind,
                        f,
                        ln,
                        colon.col,
                    ),
                    _ => Problem::new(colon.severity, colon.message.clone(), kind),
                };
                prob.code = colon.code.clone();
                if !is_summary(&colon.message) {
                    // gcc/clang print the column in their own units
                    // (#683): hold located Clang problems for the
                    // snippet/caret lines that identify the unit.
                    // Column-less and other kinds keep the javac
                    // hold / immediate-emit behaviour.
                    if prob.kind == MatcherKind::Clang && prob.col.is_some() {
                        self.hold_clang(prob);
                    } else {
                        self.hold_or_emit_javac(prob, done);
                    }
                }
            }
            return;
        }

        // --- Groovy DSL `build.gradle: 5: …` script errors ----------------
        if self.enabled_kind(MatcherKind::Java) {
            if let Some(prob) = parse_gradle_script_diag(line) {
                self.emit(prob, done);
                return;
            }
        }

        // --- python `path.py:12: SomeError: …` (pytest short summary) -----
        if self.enabled_kind(MatcherKind::Python) {
            if let Some(prob) = parse_python_colon(line) {
                self.emit(prob, done);
                return;
            }
        }

        // --- location-less `error: …` / `warning: …` ------------------------
        if let Some((sev, msg)) = parse_bare_severity_line(trimmed) {
            if !is_summary(&msg) && self.enabled.contains(&true) {
                let kind = self.fallback_kind();
                // Only claim a bare line when it plausibly belongs to
                // an enabled toolchain. In auto-detect mode the Rust
                // header path above has already claimed rustc-shaped
                // lines (and suppressed its summaries); exclude
                // package-manager banners (`npm …`, `make …`). In
                // single-kind mode only bare *errors* are claimed
                // (linker/driver failures like swiftc's `error: link
                // command failed …`) — a single-kind parser fed a
                // foreign toolchain's bare warnings must stay silent,
                // and bare lines under an enabled Rust matcher were
                // already handled as rustc headers above.
                let n_enabled = self.enabled.iter().filter(|&&e| e).count();
                let emit = if n_enabled >= 6 {
                    !trimmed.starts_with("npm ") && !trimmed.starts_with("make")
                } else if n_enabled == 1 {
                    sev == Severity::Error && kind != MatcherKind::Rust
                } else {
                    false
                };
                if emit {
                    self.emit(Problem::new(sev, msg, kind), done);
                }
            }
        }
    }
}

/// A `path:line:col: severity: msg` (or `path:line:`) diagnostic.
struct ColonDiag {
    severity: Severity,
    message: String,
    code: Option<String>,
    file: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    /// Kind implied by the file extension, if known.
    kind: Option<MatcherKind>,
}

/// Finds `: error:` / `: warning:` / `: note:` / `: fatal error:`
/// segments and parses the location to their left. Returns the first
/// segment that yields a located (or plausible location-less, e.g.
/// `collect2: error:`) diagnostic.
fn parse_colon_diag(line: &str) -> Option<ColonDiag> {
    for (idx, _) in line.match_indices(':') {
        let rest = line[idx + 1..].trim_start();
        let (severity, after) = if let Some(a) = rest.strip_prefix("fatal error:") {
            (Severity::Error, a)
        } else if let Some(a) = rest.strip_prefix("error:") {
            (Severity::Error, a)
        } else if let Some(a) = rest.strip_prefix("warning:") {
            (Severity::Warning, a)
        } else if let Some(a) = rest.strip_prefix("note:") {
            (Severity::Note, a)
        } else {
            continue;
        };
        let left = &line[..idx];
        let (message, code) = clean_message(after.trim());
        return match parse_location_suffix(left) {
            Some((file, ln, col)) => {
                let kind = MatcherKind::from_extension(&file);
                Some(ColonDiag {
                    severity,
                    message,
                    code,
                    file: Some(file),
                    line: ln,
                    col,
                    kind,
                })
            }
            None => {
                // `collect2: error: ld returned 1 …`, `clang: error: …`:
                // a bare tool name (no path separators/digits) before
                // the severity is a location-less failure, not junk.
                let tool = left.trim();
                if !tool.is_empty()
                    && !tool.contains(' ')
                    && !tool.chars().any(|c| c.is_ascii_digit())
                {
                    Some(ColonDiag {
                        severity,
                        message,
                        code,
                        file: None,
                        line: None,
                        col: None,
                        kind: None,
                    })
                } else {
                    None
                }
            }
        };
    }
    None
}

/// Parses a trailing `:line[:col]` (or `:line`) off `s`, returning
/// `(file, line, col)`. `line`/`col` are `Some(0)`-preserving — callers
/// map the toolchains' 0 sentinel via [`Problem::located`]. The file
/// part must be non-empty.
fn parse_location_suffix(s: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    let s = s.trim_end();
    let (first_colon, first_num) = split_leading_number(s)?;
    // first_* is the *last* `:digits` group (column, or line when
    // there is no column). Look for a preceding `:digits` (the line).
    match split_trailing_number(first_colon) {
        Some((file, ln)) => {
            if file.is_empty() {
                return None;
            }
            Some((file.to_string(), Some(ln), Some(first_num)))
        }
        None => {
            if first_colon.is_empty() {
                return None;
            }
            Some((first_colon.to_string(), Some(first_num), None))
        }
    }
}

/// Splits `s` at its last `:` when the tail is all digits.
fn split_leading_number(s: &str) -> Option<(&str, u32)> {
    let at = s.rfind(':')?;
    let tail = &s[at + 1..];
    if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((&s[..at], tail.parse().ok()?))
}

fn split_trailing_number(s: &str) -> Option<(&str, u32)> {
    split_leading_number(s)
}

/// Strips a trailing clang-style `[-Wflag]` into a code, and trims.
fn clean_message(msg: &str) -> (String, Option<String>) {
    let msg = msg.trim();
    if let Some(close) = msg.strip_suffix(']') {
        if let Some(open) = close.rfind('[') {
            let inner = &close[open + 1..];
            if inner.starts_with('-') && !inner.contains(' ') {
                return (msg[..open].trim_end().to_string(), Some(inner.to_string()));
            }
        }
    }
    (msg.to_string(), None)
}

/// Summary lines cargo/rustc print after the real diagnostics; the
/// real problems were already emitted, so these would double-count.
fn is_summary(message: &str) -> bool {
    message.starts_with("could not compile")
        || message.starts_with("aborting")
        || message.starts_with("build failed")
}

/// Parses a bare `error: msg` / `warning: msg` / `note: msg` line.
fn parse_bare_severity_line(trimmed: &str) -> Option<(Severity, String)> {
    for (word, sev) in [
        ("error:", Severity::Error),
        ("warning:", Severity::Warning),
        ("note:", Severity::Note),
    ] {
        if let Some(rest) = trimmed.strip_prefix(word) {
            return Some((sev, rest.trim().to_string()));
        }
    }
    None
}

/// Parses `error[E0308]: msg` / `warning: msg` / `note: msg` /
/// `help: msg` rustc headers (on the trimmed line).
fn parse_rust_header(trimmed: &str) -> Option<(Severity, String, Option<String>)> {
    let (sev, rest) = if let Some(r) = trimmed.strip_prefix("error") {
        (Severity::Error, r)
    } else if let Some(r) = trimmed.strip_prefix("warning") {
        (Severity::Warning, r)
    } else if let Some(r) = trimmed.strip_prefix("note") {
        (Severity::Note, r)
    } else {
        (Severity::Note, trimmed.strip_prefix("help")?)
    };
    let (code, rest) = if let Some(inner) = rest.strip_prefix('[') {
        let close = inner.find(']')?;
        (Some(inner[..close].to_string()), &inner[close + 1..])
    } else {
        (None, rest)
    };
    let msg = rest.strip_prefix(':')?.trim();
    if msg.is_empty() {
        return None;
    }
    Some((sev, msg.to_string(), code))
}

/// Parses `-->` / `:::` location lines: `--> src/main.rs:4:13`.
fn parse_arrow_location(trimmed: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    let rest = trimmed
        .strip_prefix("-->")
        .or_else(|| trimmed.strip_prefix(":::"))?;
    let token = rest.split_whitespace().next()?;
    let token = token.strip_suffix(':').unwrap_or(token);
    parse_location_suffix(token)
}

/// Whether a line is rustc snippet/gutter context for the previous
/// diagnostic: `   |`, ` 2 | let x = …;`, `   = note: …`.
fn is_rust_snippet_line(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with('|') || t.starts_with('=') {
        return true;
    }
    // `<digits> | …` source rows (also right-aligned gutter numbers).
    let t = t.trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ');
    t.starts_with('|')
}

/// Parses rustc panic lines in both spellings:
/// `thread 'x' panicked at src/main.rs:2:5:` (message on following
/// lines — emitted as the message tail when present) and the legacy
/// `thread 'x' panicked at 'msg', src/main.rs:2:5`.
fn parse_rust_panic(trimmed: &str) -> Option<Problem> {
    let at = trimmed.find("panicked at ")?;
    if !trimmed[..at].contains("thread ") {
        return None;
    }
    let rest = trimmed[at + "panicked at ".len()..].trim();
    // Legacy: `panicked at 'explicit panic', src/main.rs:2:5`
    if let Some(quoted) = rest.strip_prefix('\'') {
        if let Some(end) = quoted.find('\'') {
            let msg = quoted[..end].to_string();
            let loc = quoted[end + 1..].trim_start_matches([',', ' ']);
            let token = loc.split_whitespace().next().unwrap_or(loc);
            let token = token.strip_suffix(':').unwrap_or(token);
            if let Some((file, ln, col)) = parse_location_suffix(token) {
                return Some(Problem::located(
                    Severity::Error,
                    msg,
                    MatcherKind::Rust,
                    file,
                    ln,
                    col,
                ));
            }
            return Some(Problem::new(Severity::Error, msg, MatcherKind::Rust));
        }
    }
    // Modern: `panicked at src/main.rs:2:5:` + optional `: message`
    let (tok_raw, tail) = match rest.find(|c: char| c.is_whitespace()) {
        Some(at) => (&rest[..at], rest[at..].trim()),
        None => (rest, ""),
    };
    let token = tok_raw.strip_suffix(':').unwrap_or(tok_raw);
    let tail = tail.trim_start_matches(':').trim();
    if let Some((file, ln, col)) = parse_location_suffix(token) {
        let message = if tail.is_empty() {
            "panicked".to_string()
        } else {
            tail.to_string()
        };
        return Some(Problem::located(
            Severity::Error,
            message,
            MatcherKind::Rust,
            file,
            ln,
            col,
        ));
    }
    None
}

/// Parses `src/main.ts(3,5): error TS2322: msg` (column optional).
fn parse_tsc_paren(line: &str) -> Option<Problem> {
    let open = line.find('(')?;
    let close = line[open..].find(')')? + open;
    let inside = &line[open + 1..close];
    let mut nums = inside.split(',');
    let ln: u32 = nums.next()?.trim().parse().ok()?;
    let col: Option<u32> = match nums.next() {
        Some(c) => {
            if nums.next().is_some() {
                return None;
            }
            Some(c.trim().parse().ok()?)
        }
        None => None,
    };
    let file = line[..open].trim();
    if file.is_empty() {
        return None;
    }
    let rest = line[close + 1..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let (sev, code, msg) = parse_tsc_severity(rest)?;
    let mut prob = Problem::located(sev, msg, MatcherKind::Tsc, file.to_string(), Some(ln), col);
    prob.code = Some(code);
    Some(prob)
}

/// Parses `src/main.ts:3:5 - error TS2322: msg` (tsc's non-pretty
/// long form, also printed plainly with `--pretty false` variants).
fn parse_tsc_dash(line: &str) -> Option<Problem> {
    for (marker, sev) in [
        (" - error TS", Severity::Error),
        (" - warning TS", Severity::Warning),
    ] {
        if let Some(at) = line.find(marker) {
            let (file, ln, col) = parse_location_suffix(&line[..at])?;
            let rest = &line[at + marker.len()..];
            let code_end = rest.find(':')?;
            let code = format!("TS{}", rest[..code_end].trim());
            let msg = rest[code_end + 1..].trim().to_string();
            if msg.is_empty() {
                return None;
            }
            let mut prob = Problem::located(sev, msg, MatcherKind::Tsc, file, ln, col);
            prob.code = Some(code);
            return Some(prob);
        }
    }
    None
}

/// Parses a `error TS2322: msg` / `warning TS6133: msg` severity
/// segment (the part after a location, in either tsc shape).
fn parse_tsc_severity(rest: &str) -> Option<(Severity, String, String)> {
    let (sev, rest) = if let Some(r) = rest.strip_prefix("error TS") {
        (Severity::Error, r)
    } else {
        (Severity::Warning, rest.strip_prefix("warning TS")?)
    };
    let colon = rest.find(':')?;
    let digits = rest[..colon].trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let msg = rest[colon + 1..].trim().to_string();
    if msg.is_empty() {
        None
    } else {
        Some((sev, format!("TS{digits}"), msg))
    }
}

/// Parses a following-line `error TS2322: msg` (tsc `--pretty` block).
fn parse_tsc_error_line(trimmed: &str) -> Option<(Severity, String, String)> {
    parse_tsc_severity(trimmed)
}

/// Whether the whole trimmed line is just a `path:line[:col]`
/// location (tsc `--pretty` prints the location on its own line).
fn parse_tsc_location_only(trimmed: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    if trimmed.contains(' ') {
        return None;
    }
    let (file, ln, col) = parse_location_suffix(trimmed)?;
    // Require a source-ish extension so stray `12:30` times or
    // `error: …` fragments never arm the pending state, and the file
    // must carry the location (a bare number line is not a location).
    MatcherKind::from_extension(&file).filter(|k| *k == MatcherKind::Tsc)?;
    Some((file, ln, col))
}

/// Parses a Python frame line body: `File "x.py", line 12, in f`
/// (on the trimmed line).
fn parse_python_frame(trimmed: &str) -> Option<(String, u32)> {
    let rest = trimmed.strip_prefix("File \"")?;
    let close = rest.find('"')?;
    let file = &rest[..close];
    let after = rest[close..].strip_prefix("\", line ")?.trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || file.is_empty() {
        return None;
    }
    Some((file.to_string(), digits.parse().ok()?))
}

/// Parses a pytest-style `tests/test_x.py:12: SomeError: msg` line
/// (file must be a `.py` path; the tail must start with an
/// exception-shaped identifier — capitalised, followed by `:` or the
/// end of the line).
fn parse_python_colon(line: &str) -> Option<Problem> {
    let trimmed = line.trim();
    // Anchor on the first `.py:` so directories named `*.py` in the
    // middle of a path cannot confuse the split.
    let path_end = trimmed.find(".py:")? + 3;
    let file = &trimmed[..path_end];
    let rest = &trimmed[path_end..];
    let rest = rest.strip_prefix(':')?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let num: u32 = digits.parse().ok()?;
    if num == 0 {
        return None;
    }
    let tail = rest[digits.len()..].strip_prefix(':')?.trim();
    let name_len = tail
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(tail.len());
    let name = &tail[..name_len];
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_uppercase()) || name.len() < 2 {
        return None;
    }
    // The identifier must head the tail: end of line, or `name: …`,
    // or `name message` summaries from pytest (`AssertionError: …`
    // is the common shape; `Error` suffixes dominate but builtins
    // like `KeyboardInterrupt` lack one, so capitalisation plus a
    // separator suffices).
    let after = &tail[name_len..];
    if !(after.is_empty() || after.starts_with(':') || after.starts_with(' ')) {
        return None;
    }
    Some(Problem::located(
        Severity::Error,
        tail.to_string(),
        MatcherKind::Python,
        file.to_string(),
        Some(num),
        None,
    ))
}

/// Whether a line opens a Java exception header.
fn is_java_exception_header(line: &str) -> bool {
    line.starts_with("Exception in thread")
        || line.starts_with("Caused by:")
        || line.starts_with("Error in thread")
}

/// Whether a line is a bare `Throwable.printStackTrace()` header —
/// `com.example.FailureException: message`, or the class name
/// alone (#398). The JVM prints no `Exception in thread` prefix for
/// caught exceptions, so without this shape the wrapper trace (and
/// its anchoring frame) was dropped entirely.
///
/// Deliberately strict, since ordinary output lines must not open
/// a trace: column 0 (indented lines are frames or report
/// furniture), and the head before the first `:` is a dotted
/// class-shaped name ending in `Exception`/`Error`/`Throwable`.
/// Log lines fail on the spaces in their head; `path.java:14:
/// error:` fails on the `/` and the `.java` ending.
fn is_bare_java_exception_header(line: &str) -> bool {
    if line.chars().next().is_none_or(|c| c.is_whitespace()) {
        return false;
    }
    let head = match line.find(':') {
        Some(at) => &line[..at],
        None => line.trim_end(),
    };
    head.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && head.contains('.')
        && (head.ends_with("Exception") || head.ends_with("Error") || head.ends_with("Throwable"))
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '$'))
}

/// The message for a Java trace: the header minus `Caused by: `.
fn java_header_message(line: &str) -> String {
    line.trim_end()
        .strip_prefix("Caused by:")
        .map(str::trim_start)
        .unwrap_or_else(|| line.trim_end())
        .to_string()
}

/// Parses a JVM `... N more` stack-trace line (#772): the N frames
/// the cause shares with its enclosing trace, omitted from the
/// printout. Returns the count; anything else is not this line.
fn parse_java_more_line(trimmed: &str) -> Option<usize> {
    let rest = trimmed.strip_prefix("...")?.trim();
    let digits = rest.strip_suffix("more")?.trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Parses a Java frame line `at pkg.Class.method(File.java:12)`.
/// Returns `Some(None)` for a frame with no usable location (native /
/// unknown source), `Some(Some((file, line)))` for a located frame,
/// and `None` when the line is not a frame at all.
fn parse_java_frame(trimmed: &str) -> Option<Option<(String, u32)>> {
    // Only the `at …` spelling counts as a frame for stack traces —
    // a bare `pkg.Class.method(File.java:12)` line is the JUnit
    // Platform Console's frame form, handled by the JUnit state via
    // [`parse_java_frame_full`].
    let (_class, loc) = parse_java_frame_full(trimmed)?;
    if trimmed.starts_with("at ") {
        Some(loc)
    } else {
        None
    }
}

/// Parses a Java frame in either spelling — `at pkg.Class.method(…)`
/// (daemon/Gradle traces) or the bare `pkg.Class.method(…)` form the
/// JUnit Platform Console prints — returning `(class, location)`.
/// `location` is `None` for native/unknown-source frames. The bare
/// form must carry a location so stray parenthesised lines inside a
/// JUnit report are not mistaken for frames.
pub(crate) fn parse_java_frame_full(trimmed: &str) -> Option<(String, Option<(String, u32)>)> {
    let bare = !trimmed.starts_with("at ");
    let rest = trimmed.strip_prefix("at ").unwrap_or(trimmed);
    let open = rest.rfind('(')?;
    let inside = rest[open + 1..].strip_suffix(')')?;
    let head = &rest[..open];
    let (class, method) = head.rsplit_once('.')?;
    if class.is_empty() || method.is_empty() || class.contains(' ') || method.contains(' ') {
        return None;
    }
    let loc = match parse_location_suffix(inside) {
        Some((file, Some(ln), _)) if ln > 0 && !file.is_empty() => Some((file, ln)),
        _ => None,
    };
    if bare && loc.is_none() {
        return None;
    }
    Some((class.to_string(), loc))
}

/// Framework classes whose frames JUnit/Gradle prints before the
/// user's own code; a failure anchors at the first frame that is
/// *not* one of these.
pub(crate) fn is_framework_class(class: &str) -> bool {
    class.starts_with("org.junit.")
        || class.starts_with("org.opentest4j.")
        || class.starts_with("java.")
        || class.starts_with("jdk.")
        || class.starts_with("sun.")
        || class.starts_with("org.gradle.")
}

/// Parses a Gradle JUnit header `Day01Test > part1() FAILED`
/// (non-indented, contains ` > `). Returns the test name.
fn parse_junit_header(line: &str, trimmed: &str) -> Option<String> {
    if line.starts_with(' ') || line.starts_with('\t') {
        return None;
    }
    if trimmed.starts_with("> Task") {
        return None;
    }
    let name = trimmed.strip_suffix(" FAILED")?;
    if !name.contains(" > ") || name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

/// Parses a JUnit exception line (indented under the header, or the
/// console's `=> …` form): `org.opentest4j.AssertionFailedError:
/// expected: <42> but was: <41>`. Returns `(exception class, text)`.
pub(crate) fn parse_junit_exception(trimmed: &str) -> Option<(String, String)> {
    let text = trimmed.strip_prefix("=> ").unwrap_or(trimmed);
    let colon = text.find(':')?;
    let head = &text[..colon];
    if head.is_empty()
        || head.contains(' ')
        || !head.contains('.')
        || !(head.ends_with("Exception")
            || head.ends_with("Error")
            || head.contains("opentest4j.")
            || head.contains("junit."))
    {
        return None;
    }
    Some((head.to_string(), text.trim_end().to_string()))
}

/// Parses Gradle's *short* JUnit console exception line (the
/// default `testLogging` format, which prints no stack trace and
/// no assertion message):
/// `org.opentest4j.AssertionFailedError at Day01Test.java:8`.
/// Returns `(exception class, exception text, file, line)`; the
/// exception text is the class alone, or `class: message` when the
/// toolchain prints one. Only JVM-source locations count, mirroring
/// the frame anchor in the JUnit state.
fn parse_junit_short_exception(trimmed: &str) -> Option<(String, String, String, u32)> {
    let text = trimmed.strip_prefix("=> ").unwrap_or(trimmed);
    let at = text.rfind(" at ")?;
    let (head, loc) = (&text[..at], &text[at + " at ".len()..]);
    let (file, line, _col) = parse_location_suffix(loc)?;
    let line = line?;
    if line == 0 || file.is_empty() {
        return None;
    }
    if MatcherKind::from_extension(&file) != Some(MatcherKind::Java) {
        return None;
    }
    let (code, message) = match head.split_once(": ") {
        Some((code, message)) => (code, Some(message.trim_end())),
        None => (head, None),
    };
    if code.is_empty()
        || code.contains(' ')
        || !code.contains('.')
        || !(code.ends_with("Exception")
            || code.ends_with("Error")
            || code.contains("opentest4j.")
            || code.contains("junit."))
    {
        return None;
    }
    let exception = match message {
        Some(message) if !message.is_empty() => format!("{code}: {message}"),
        _ => code.to_string(),
    };
    Some((code.to_string(), exception, file, line))
}

/// Gradle's run summary: `1 test completed, 1 failed`.
pub(crate) fn is_junit_summary_line(trimmed: &str) -> bool {
    trimmed.starts_with(|c: char| c.is_ascii_digit())
        && trimmed.contains(" test")
        && trimmed.contains("failed")
}

/// Extracts the failing task from a Gradle block line:
/// `Execution failed for task ':test'.` → `:test`.
fn gradle_task_code(line: &str) -> Option<String> {
    let at = line.find("Execution failed for task '")? + "Execution failed for task '".len();
    let rest = &line[at..];
    let end = rest.find('\'')?;
    let task = &rest[..end];
    if task.is_empty() {
        None
    } else {
        Some(task.to_string())
    }
}

/// Parses a Kotlin compiler diagnostic:
/// `e: file:///…/build.gradle.kts:12:5: Unresolved reference: …`
/// (`w:` warning, `i:` info). The location may be a plain path or a
/// `file://` URL (percent-decoded); the anchor is the
/// `:line[:col]:` segment whose path ends in a JVM source extension.
/// Also accepts Gradle's colon-less daemon spellings
/// (`file.kt:7:13 message` and `file.kt: (7, 13): message`).
fn parse_kotlin_diag(line: &str) -> Option<Problem> {
    let (severity, rest) = [
        ("e: ", Severity::Error),
        ("w: ", Severity::Warning),
        ("i: ", Severity::Note),
    ]
    .into_iter()
    .find_map(|(prefix, sev)| line.strip_prefix(prefix).map(|r| (sev, r)))?;
    // Gradle's Kotlin daemon also spells the location without the
    // colon after the column (`file.kt:7:13 message`) and in
    // parenthesised form (`file.kt: (7, 13): message`). Both are
    // disjoint from the colon form below (space or `(` where the
    // colon form has `:`), so try them first.
    if let Some(p) = parse_kotlin_space_diag(rest, severity) {
        return Some(p);
    }
    if let Some(p) = parse_kotlin_paren_diag(rest, severity) {
        return Some(p);
    }
    // Scan anchors from the right: the message itself contains
    // colons, and `:12:` must not win over the full `:12:5:` anchor.
    for (idx, _) in rest.match_indices(':').rev() {
        let Some((file, ln, col)) = parse_location_suffix(&rest[..idx]) else {
            continue;
        };
        let file = file
            .strip_prefix("file://")
            .unwrap_or(file.as_str())
            .to_string();
        let file = percent_decode(&file);
        let is_jvm_source = [".kts", ".kt", ".java", ".gradle", ".scala"]
            .iter()
            .any(|ext| file.ends_with(ext));
        if !is_jvm_source {
            continue;
        }
        let message = rest[idx + 1..].trim();
        if message.is_empty() {
            return None;
        }
        return Some(Problem::located(
            severity,
            message.to_string(),
            MatcherKind::Java,
            file,
            ln,
            col,
        ));
    }
    None
}

/// Normalises a Kotlin diagnostic's file part: strips a `file://`
/// prefix, percent-decodes, and requires a JVM source extension.
fn kotlin_jvm_file(raw: &str) -> Option<String> {
    let file = raw.strip_prefix("file://").unwrap_or(raw);
    let file = percent_decode(file);
    let is_jvm_source = [".kts", ".kt", ".java", ".gradle", ".scala"]
        .iter()
        .any(|ext| file.ends_with(ext));
    if is_jvm_source && !file.is_empty() {
        Some(file)
    } else {
        None
    }
}

/// Parses the leading digit run of `s`, returning `(value, len)`.
fn leading_digits(s: &str) -> Option<(u32, usize)> {
    let len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if len == 0 {
        return None;
    }
    Some((s[..len].parse().ok()?, len))
}

/// Parses `file:line:col message` (space, no colon, after the
/// column) — the spelling Gradle's Kotlin daemon prints.
fn parse_kotlin_space_diag(rest: &str, severity: Severity) -> Option<Problem> {
    for (idx, _) in rest.match_indices(':').rev() {
        let Some((ln, n1)) = leading_digits(&rest[idx + 1..]) else {
            continue;
        };
        let after_line = &rest[idx + 1 + n1..];
        let Some(after_colon) = after_line.strip_prefix(':') else {
            continue;
        };
        let Some((col, n2)) = leading_digits(after_colon) else {
            continue;
        };
        let tail = &after_colon[n2..];
        // The colon form has `:` here; only claim the space form.
        if !tail.starts_with(' ') && !tail.starts_with('\t') {
            continue;
        }
        let message = tail.trim();
        if message.is_empty() {
            continue;
        }
        let Some(file) = kotlin_jvm_file(&rest[..idx]) else {
            continue;
        };
        return Some(Problem::located(
            severity,
            message.to_string(),
            MatcherKind::Java,
            file,
            Some(ln),
            Some(col),
        ));
    }
    None
}

/// Parses `file: (line, col): message` (the parenthesised spelling
/// in Android/Gradle Kotlin logs).
fn parse_kotlin_paren_diag(rest: &str, severity: Severity) -> Option<Problem> {
    let at = rest.find(": (")?;
    let file = kotlin_jvm_file(&rest[..at])?;
    let after = &rest[at + 3..];
    let (ln, n1) = leading_digits(after)?;
    let after_line = after[n1..].strip_prefix(',')?.trim_start();
    let (col, n2) = leading_digits(after_line)?;
    let tail = after_line[n2..].strip_prefix(')')?.trim_start();
    let message = tail.strip_prefix(':').unwrap_or(tail).trim();
    if message.is_empty() {
        return None;
    }
    Some(Problem::located(
        severity,
        message.to_string(),
        MatcherKind::Java,
        file,
        Some(ln),
        Some(col),
    ))
}

/// Minimal `%XX` percent-decoding for `file://` URL paths (Kotlin
/// prints them percent-encoded); invalid escapes pass through
/// verbatim, lossy on non-UTF-8 results.
fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a Kotlin DSL script-error opener line: `Line 12: <source>`.
fn parse_script_line(trimmed: &str) -> Option<u32> {
    let rest = trimmed.strip_prefix("Line ")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = &rest[digits.len()..];
    if !after.starts_with(':') {
        return None;
    }
    digits.parse().ok()
}

/// Parses a Groovy DSL script error: `…/build.gradle: 5: <msg>`
/// (the space after the first colon is kotlinc/Groovy's spelling),
/// or the quoted form real Gradle prints inside a `* What went
/// wrong:` block: `build file '…/build.gradle': 11: Invalid octal
/// number @ line 11, column 18 @ line 11, column 18.` The trailing
/// `@ line …, column …` repeats become the problem's column.
fn parse_gradle_script_diag(line: &str) -> Option<Problem> {
    let at = line.find(".gradle")?;
    let mut path_end = at + ".gradle".len();
    if line[path_end..].starts_with(".kts") {
        path_end += ".kts".len();
    }
    // Quoted path (`build file '…'`): the file is between the quotes.
    let file = match line[..at].rfind(['\'', '"']) {
        Some(q) => &line[q + 1..path_end],
        None => line[..path_end].trim(),
    };
    if file.is_empty() || file.contains(char::is_whitespace) && !file.contains('/') {
        return None;
    }
    let mut rest = &line[path_end..];
    if rest.starts_with('\'') || rest.starts_with('"') {
        rest = &rest[1..];
    }
    let rest = rest.strip_prefix(':')?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let ln: u32 = digits.parse().ok()?;
    if ln == 0 {
        return None;
    }
    let message = rest[digits.len()..].strip_prefix(':')?.trim();
    if message.is_empty() || message.starts_with("error:") || message.starts_with("warning:") {
        return None;
    }
    let (message, col) = match message.find(" @ line ") {
        Some(at) => {
            let suffix = &message[at + " @ line ".len()..];
            let col = suffix.split(", column ").nth(1).and_then(|c| {
                let digits: String = c.chars().take_while(|ch| ch.is_ascii_digit()).collect();
                digits.parse().ok()
            });
            (message[..at].trim_end(), col)
        }
        None => (message, None),
    };
    if message.is_empty() {
        return None;
    }
    Some(Problem::located(
        Severity::Error,
        message.to_string(),
        MatcherKind::Java,
        file.to_string(),
        Some(ln),
        col,
    ))
}

/// Parses a Gradle `* Where:` header line: `Build file
/// '/…/build.gradle' line: 11` (or `Settings file '…' line: 3,
/// column 1`). Returns `(file, line, col)`.
fn parse_gradle_where(trimmed: &str) -> Option<(String, u32, Option<u32>)> {
    let rest = trimmed
        .strip_prefix("Build file ")
        .or_else(|| trimmed.strip_prefix("Settings file "))?;
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let end = rest[1..].find(quote)? + 1;
    let path = &rest[1..end];
    if path.is_empty() {
        return None;
    }
    let after = rest[end + 1..]
        .trim_start()
        .strip_prefix("line:")?
        .trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let line: u32 = digits.parse().ok()?;
    if line == 0 {
        return None;
    }
    let tail = after[digits.len()..].trim_start();
    let col = tail
        .strip_prefix(',')
        .and_then(|t| t.trim_start().strip_prefix("column"))
        .and_then(|t| {
            let t = t.trim_start();
            let t = t.strip_prefix(':').unwrap_or(t);
            let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().ok()
        });
    Some((path.to_string(), line, col))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Recorded outputs, modelled on the toolchains' real spellings.

    const CARGO_RUSTC: &str = "\
   Compiling demo v0.1.0 (/home/dev/demo)
warning: unused variable: `y`
  --> src/main.rs:2:9
   |
 2 |     let y = 3;
   |         ^
   |
   = note: `#[warn(unused_variables)]` on by default

error[E0308]: mismatched types
  --> src/main.rs:4:13
   |
 4 |     let x: i32 = \"hello\";
   |                ^^^^^^^ expected integer, found `&str`
   |
   = note: expected type `i32`
             found type `&str`

error: could not compile `demo` (bin \"demo\") due to 1 previous error
";

    const CARGO_TEST_PANIC: &str = "\
running 1 test
test tests::it_panics ... FAILED

failures:

---- tests::it_panics stdout ----

thread 'tests::it_panics' panicked at src/main.rs:2:5:
explicit panic

failures:
    tests::it_panics
";

    const SWIFT: &str = "\
/home/dev/app/Sources/App/main.swift:12:9: error: cannot find 'foo' in scope
/home/dev/app/Sources/App/main.swift:20:5: warning: immutable value 'x' was never used; consider replacing it with '_' or removing it
/home/dev/app/Sources/App/main.swift:25:13: note: did you mean 'bar'?
/home/dev/app/Sources/App/App.swift:3: error: expected ',' separator
error: link command failed with exit code 1 (use -v to see invocation)
";

    const CLANG: &str = "\
src/main.c:3:5: warning: unused variable 'y' [-Wunused-variable]
src/main.c:5:9: error: use of undeclared identifier 'z'
src/main.c:5:9: note: previous implicit declaration is here
src/helper.h:1:10: fatal error: 'missing.h' file not found
1 warning and 1 error generated.
";

    const GCC: &str = "\
src/main.c: In function \u{2018}main\u{2019}:
src/main.c:7:13: error: \u{2018}x\u{2019} undeclared (first use in this function)
    7 |     return x;
      |             ^
src/main.c:7:13: note: each undeclared identifier is reported only once for each function it appears in
";

    const TSC_PAREN: &str = "\
src/main.ts(3,5): error TS2322: Type 'string' is not assignable to type 'number'.
src/lib.ts(10,1): error TS2304: Cannot find name 'foo'.
src/main.ts(5,9): warning TS6133: 'y' is declared but its value is never read.
";

    const TSC_PRETTY: &str = "\
src/main.ts:7:3 - error TS2552: Cannot find name 'foo'. Did you mean 'bar'?

7 foo();
  ~~~
src/main.ts:9:1
error TS2304: Cannot find name 'baz'.
";

    const PYTHON_TRACEBACK: &str = "\
Traceback (most recent call last):
  File \"/home/dev/day01.py\", line 9, in <module>
    run()
  File \"/home/dev/day01.py\", line 5, in run
    total = solve(data)
  File \"/home/dev/solve.py\", line 21, in solve
    return sum(int(x) for x in values) / 0
ZeroDivisionError: division by zero
";

    const PYTHON_SYNTAX: &str = "\
Traceback (most recent call last):
  File \"/home/dev/day01.py\", line 3
    def broken(:
               ^
SyntaxError: invalid syntax
";

    const JAVAC: &str = "\
src/aoc/Day01.java:14: error: ';' expected
        solve(data)
                    ^
src/aoc/Day01.java:20: warning: [unchecked] unchecked call to add(E) as a member of the raw type List
Note: Some input files use unchecked or unsafe operations.
2 errors
1 warning
";

    const JAVA_TRACE: &str = "\
Exception in thread \"main\" java.lang.ArithmeticException: / by zero
\tat aoc.Day01.solve(Day01.java:21)
\tat aoc.Day01.run(Day01.java:9)
\tat aoc.Day01.main(Day01.java:5)
";

    const GRADLE_COMPILE_FAILURE: &str = "\
> Task :compileJava FAILED
/home/dev/aoc/src/main/java/aoc/day01/Day01.java:19: error: ';' expected
        return total
                    ^
/home/dev/aoc/src/main/java/aoc/day01/Day01.java:15: warning: [unchecked] unchecked call to add(E) as a member of the raw type List
2 errors
1 warning

FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':compileJava'.
> Compilation failed; see the compiler error output for details.

* Try:
> Run with --stacktrace option to get the stack trace.
> Run with --info or --debug option to get more log output.

BUILD FAILED in 1s
";

    const GRADLE_JUNIT_FAILURE: &str = "\
> Task :test
Day01Test > part1() FAILED
    org.opentest4j.AssertionFailedError: expected: <42> but was: <41>
        at org.junit.jupiter.api.AssertionUtils.fail(AssertionUtils.java:55)
        at org.junit.jupiter.api.Assertions.fail(Assertions.java:112)
        at aoc.day01.Day01Test.part1(Day01Test.java:42)

1 test completed, 1 failed

> Task :test FAILED
FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':test'.
> There were failing tests. See the report at: file:///home/dev/aoc/build/reports/tests/test/index.html

* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 2s
";

    /// Gradle's default short test-logging format (Gradle 8.10,
    /// verified live): no stack frames, no assertion message —
    /// just `<Exception> at <File>.java:<line>` under each header.
    const GRADLE_JUNIT_SHORT_FAILURE: &str = "\
> Task :test FAILED

Day02Test > npe() FAILED
    java.lang.NullPointerException at Day02Test.java:15

Day02Test > boom() FAILED
    java.lang.IllegalStateException at Day02Test.java:9

Day01Test > part1() FAILED
    org.opentest4j.AssertionFailedError at Day01Test.java:8

3 tests completed, 3 failed

FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':test'.
> There were failing tests. See the report at: file:///home/dev/aoc/build/reports/tests/test/index.html

* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 8s
";

    /// Groovy `build.gradle` compile failure (real Gradle 8.10
    /// output): `* Where:` header + a quoted script diagnostic
    /// nested inside the `* What went wrong:` block.
    const GROOVY_SCRIPT_ERROR: &str = "\
FAILURE: Build failed with an exception.

* Where:
Build file '/home/dev/aoc/build.gradle' line: 11

* What went wrong:
Could not compile build file '/home/dev/aoc/build.gradle'.
> startup failed:
  build file '/home/dev/aoc/build.gradle': 11: Invalid octal number @ line 11, column 18 @ line 11, column 18.
         mavenCentral(0999broken
                      ^
  
  1 error


* Try:
> Run with --stacktrace option to get the stack trace.
> Run with --info or --debug option to get more log output.
> Run with --scan to get full insights.
> Get more help at https://help.gradle.org.

BUILD FAILED in 3s
";

    /// Same shape for `settings.gradle` (real Gradle 8.10 output).
    const GROOVY_SETTINGS_ERROR: &str = "\
FAILURE: Build failed with an exception.

* Where:
Settings file '/home/dev/aoc/settings.gradle' line: 3

* What went wrong:
Could not compile settings file '/home/dev/aoc/settings.gradle'.
> startup failed:
  settings file '/home/dev/aoc/settings.gradle': 3: Unexpected input: 'thisIsNotGroovy(' @ line 3, column 1.
  1 error


* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 3s
";

    /// Groovy runtime evaluation failure (real Gradle 8.10 output):
    /// the `* Where:` header is the only location reported.
    const GROOVY_EVAL_ERROR: &str = "\
FAILURE: Build failed with an exception.

* Where:
Build file '/home/dev/aoc/build.gradle' line: 18

* What went wrong:
A problem occurred evaluating root project 'aoc'.
> Could not find method frobnicate() for arguments [] on root project 'aoc' of type org.gradle.api.Project.

* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 4s
";

    const JUNIT_CONSOLE: &str = "\
JUnit Jupiter:Day01Test:part1()
  MethodSource [className = 'aoc.day01.Day01Test', methodName = 'part1', methodParameterTypes = '']
  => org.opentest4j.AssertionFailedError: expected: <42> but was: <41>
     aoc.day01.Day01Test.part1(Day01Test.java:42)
";

    const KOTLIN_DSL: &str = "\
e: file:///Users/Will%20Craig/aoc/build.gradle.kts:12:5: Unresolved reference: repositories
w: /Users/Will Craig/aoc/src/main/kotlin/Main.kt:3:9: parameter 'x' is never used
";

    const KOTLIN_SCRIPT: &str = "\
FAILURE: Build failed with an exception.

* What went wrong:
Script compilation errors:

  Line 12:     repositories {
                    ^ Unresolved reference: repositories

1 error

* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 1s
";

    const GRADLE_SUCCESS: &str = "\
> Task :compileJava
> Task :test
Day01Test > part1() PASSED

BUILD SUCCESSFUL in 2s
5 actionable tasks: 5 executed
";

    #[test]
    fn cargo_rustc_block_with_snippet_and_summary_suppression() {
        let problems = parse_problems(CARGO_RUSTC);
        assert_eq!(problems.len(), 2, "{problems:?}");
        let warn = &problems[0];
        assert_eq!(warn.severity, Severity::Warning);
        assert_eq!(warn.file.as_deref(), Some("src/main.rs"));
        assert_eq!((warn.line, warn.col), (Some(2), Some(9)));
        assert!(warn.message.contains("unused variable"), "{}", warn.message);
        assert!(!warn.context.is_empty(), "snippet rows kept as context");
        let err = &problems[1];
        assert_eq!(err.severity, Severity::Error);
        assert_eq!(err.code.as_deref(), Some("E0308"));
        assert_eq!((err.line, err.col), (Some(4), Some(13)));
        assert!(err.has_location());
    }

    #[test]
    fn cargo_test_panic_is_located() {
        let problems = parse_problems(CARGO_TEST_PANIC);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Error);
        assert_eq!(problems[0].file.as_deref(), Some("src/main.rs"));
        assert_eq!((problems[0].line, problems[0].col), (Some(2), Some(5)));
        assert_eq!(problems[0].kind, MatcherKind::Rust);
    }

    #[test]
    fn swift_lines_with_and_without_col_and_linker_error() {
        let mut parser = ProblemParser::for_program("swift");
        parser.feed(SWIFT);
        parser.finish();
        let problems = parser.problems();
        assert_eq!(problems[0].severity, Severity::Error);
        assert_eq!(problems[0].kind, MatcherKind::Swift);
        assert_eq!((problems[0].line, problems[0].col), (Some(12), Some(9)));
        assert_eq!(problems[1].severity, Severity::Warning);
        assert_eq!(problems[2].severity, Severity::Note);
        // No-column form: line present, col absent.
        assert_eq!((problems[3].line, problems[3].col), (Some(3), None));
        assert_eq!(
            problems[3].file.as_deref(),
            Some("/home/dev/app/Sources/App/App.swift")
        );
        // The linker line is the 5th line; swift-only parser emits it
        // location-less via the bare-severity fallback.
        assert_eq!(problems.len(), 5, "{problems:?}");
        assert_eq!(problems[4].severity, Severity::Error);
        assert!(!problems[4].has_location());
        assert!(problems[4].message.starts_with("link command failed"));
    }

    #[test]
    fn clang_warning_code_stripped_fatal_error_and_note() {
        let problems = parse_problems(CLANG);
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Warning);
        assert_eq!(problems[0].code.as_deref(), Some("-Wunused-variable"));
        assert!(
            !problems[0].message.contains("[-W"),
            "{}",
            problems[0].message
        );
        assert_eq!(problems[1].severity, Severity::Error);
        assert_eq!(problems[2].severity, Severity::Note);
        assert_eq!(problems[3].severity, Severity::Error);
        assert_eq!((problems[3].line, problems[3].col), (Some(1), Some(10)));
        assert!(
            problems[3].message.starts_with("'missing.h'"),
            "{}",
            problems[3].message
        );
        assert!(problems.iter().all(|p| p.kind == MatcherKind::Clang));
    }

    #[test]
    fn gcc_function_prelude_ignored_caret_lines_ignored() {
        let problems = parse_problems(GCC);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!((problems[0].line, problems[0].col), (Some(7), Some(13)));
        assert_eq!(problems[0].severity, Severity::Error);
        assert_eq!(problems[1].severity, Severity::Note);
    }

    #[test]
    fn tsc_paren_and_pretty_forms() {
        let problems = parse_problems(TSC_PAREN);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(problems[0].code.as_deref(), Some("TS2322"));
        assert_eq!((problems[0].line, problems[0].col), (Some(3), Some(5)));
        assert_eq!(problems[2].severity, Severity::Warning);
        assert_eq!(problems[2].code.as_deref(), Some("TS6133"));

        let pretty = parse_problems(TSC_PRETTY);
        assert_eq!(pretty.len(), 2, "{pretty:?}");
        assert_eq!(pretty[0].code.as_deref(), Some("TS2552"));
        assert_eq!((pretty[0].line, pretty[0].col), (Some(7), Some(3)));
        assert_eq!(pretty[1].code.as_deref(), Some("TS2304"));
        assert_eq!(pretty[1].file.as_deref(), Some("src/main.ts"));
        assert_eq!((pretty[1].line, pretty[1].col), (Some(9), Some(1)));
    }

    #[test]
    fn python_traceback_anchored_at_innermost_frame() {
        let problems = parse_problems(PYTHON_TRACEBACK);
        assert_eq!(problems.len(), 1, "{problems:?}");
        let p = &problems[0];
        assert_eq!(p.severity, Severity::Error);
        assert_eq!(p.file.as_deref(), Some("/home/dev/solve.py"));
        assert_eq!(p.line, Some(21));
        assert_eq!(p.col, None);
        assert_eq!(p.message, "ZeroDivisionError: division by zero");
        assert_eq!(p.kind, MatcherKind::Python);
        assert!(!p.context.is_empty());

        let syntax = parse_problems(PYTHON_SYNTAX);
        assert_eq!(syntax.len(), 1, "{syntax:?}");
        assert_eq!(syntax[0].line, Some(3));
        assert_eq!(syntax[0].message, "SyntaxError: invalid syntax");
    }

    #[test]
    fn pytest_colon_line_parses() {
        let problems =
            parse_problems("tests/test_day01.py:14: ZeroDivisionError: division by zero\n");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].file.as_deref(), Some("tests/test_day01.py"));
        assert_eq!(problems[0].line, Some(14));
    }

    #[test]
    fn javac_errors_and_runtime_trace() {
        let problems = parse_problems(JAVAC);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Error);
        // The fixture's caret line (20 spaces + `^`) supplies the
        // column javac omitted from the diagnostic line (#397). The
        // caret sits one past the 19-char snippet's end (the
        // missing-`;` position), so the char column clamps to
        // snippet_len + 1 = 20 (#681; the pre-#681 expectation of
        // 21 was the caret line's own char count + 1).
        assert_eq!((problems[0].line, problems[0].col), (Some(14), Some(20)));
        assert_eq!(problems[1].severity, Severity::Warning);

        let trace = parse_problems(JAVA_TRACE);
        assert_eq!(trace.len(), 1, "{trace:?}");
        // Java lists the throw site first.
        assert_eq!(trace[0].file.as_deref(), Some("Day01.java"));
        assert_eq!(trace[0].line, Some(21));
        assert!(
            trace[0].message.contains("ArithmeticException"),
            "{}",
            trace[0].message
        );
        assert_eq!(trace[0].kind, MatcherKind::Java);
    }

    #[test]
    fn bare_print_stack_trace_header_anchors_wrapper_and_cause() {
        // `printStackTrace()` prints a bare FQCN header (no
        // `Exception in thread`): both the wrapper and its
        // `Caused by:` chain anchor at their first frames (#398).
        let text = "\
java.lang.RuntimeException: wrapper
\tat aoc.Day01.run(Day01.java:9)
Caused by: java.io.IOException: disk
\tat aoc.Day01.solve(Day01.java:21)
\t... 1 more
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].file.as_deref(), Some("Day01.java"));
        assert_eq!(problems[0].line, Some(9));
        assert_eq!(problems[0].message, "java.lang.RuntimeException: wrapper");
        assert_eq!(problems[0].kind, MatcherKind::Java);
        assert_eq!(problems[1].file.as_deref(), Some("Day01.java"));
        assert_eq!(problems[1].line, Some(21));
        assert_eq!(problems[1].message, "java.io.IOException: disk");

        // Bare header with no chain: one anchored problem, also
        // when the header carries no `: message` suffix.
        let text = "\
aoc.Day01$BadInputException
\tat aoc.Day01.solve(Day01.java:33)
\tat aoc.Day01.main(Day01.java:5)
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].line, Some(33));
        assert_eq!(problems[0].message, "aoc.Day01$BadInputException");
    }

    #[test]
    fn caused_by_more_line_anchors_at_first_omitted_frame() {
        // Issue #772: real OpenJDK 21 output — the cause shares its
        // only frame with the enclosing trace, printed as
        // `... 1 more`. The cause must anchor there instead of
        // surfacing as a location-less problem.
        let text = "\
Exception in thread \"main\" java.lang.IllegalStateException: boom
\tat Day15R.main(Day15R.java:3)
Caused by: java.io.IOException: disk gone
\t... 1 more
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].file.as_deref(), Some("Day15R.java"));
        assert_eq!(problems[0].line, Some(3));
        assert_eq!(problems[1].file.as_deref(), Some("Day15R.java"));
        assert_eq!(problems[1].line, Some(3));
        assert_eq!(problems[1].message, "java.io.IOException: disk gone");

        // `... 2 more` after two shared frames: the cause's first
        // (throw-site) frame is the *first* omitted frame, i.e.
        // enclosing[len - 2], not the enclosing throw site.
        let text = "\
java.lang.RuntimeException: wrapper
\tat aoc.Day15.wrap(Day15.java:10)
\tat aoc.Day15.solve(Day15.java:20)
\tat aoc.Day15.main(Day15.java:30)
Caused by: java.io.IOException: disk
\t... 2 more
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[1].file.as_deref(), Some("Day15.java"));
        assert_eq!(problems[1].line, Some(20));

        // Explicit cause frames still anchor the cause; the
        // trailing `... more` only completes the trace.
        let text = "\
java.lang.RuntimeException: wrapper
\tat aoc.Day15.wrap(Day15.java:10)
\tat aoc.Day15.main(Day15.java:30)
Caused by: java.io.IOException: disk
\tat aoc.Day15.read(Day15.java:7)
\t... 1 more
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[1].line, Some(7));

        // Three-deep chain: the innermost cause resolves its
        // omitted frames against the middle trace *including* the
        // middle trace's own omitted frames.
        let text = "\
java.lang.RuntimeException: outer
\tat aoc.Day15.a(Day15.java:10)
\tat aoc.Day15.main(Day15.java:30)
Caused by: java.lang.IllegalStateException: middle
\tat aoc.Day15.b(Day15.java:11)
\t... 1 more
Caused by: java.io.IOException: inner
\t... 2 more
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(problems[1].line, Some(11), "middle anchors explicitly");
        assert_eq!(
            problems[2].line,
            Some(11),
            "inner's first omitted = middle[0]"
        );

        // N larger than the enclosing trace clamps to all of it;
        // a `... more` line with no enclosing trace (orphan) adds
        // nothing and keeps the previous location-less behavior.
        let text = "\
java.lang.RuntimeException: wrapper
\tat aoc.Day15.main(Day15.java:30)
Caused by: java.io.IOException: disk
\t... 99 more
Trailing output
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[1].line, Some(30));
    }

    #[test]
    fn unindented_junit_report_still_anchors_at_user_frame() {
        // Some emitters print the JUnit exception line at column
        // 0, where it also matches the bare-header shape (#398).
        // The JUnit state must keep priority: anchor at the first
        // user frame, not the framework frame a bare trace would
        // pick.
        let text = "\
Day01Test > part1() FAILED
org.opentest4j.AssertionFailedError: expected: <42> but was: <41>
at org.junit.jupiter.api.Assertions.fail(Assertions.java:112)
at aoc.day01.Day01Test.part1(Day01Test.java:10)
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].file.as_deref(), Some("Day01Test.java"));
        assert_eq!(problems[0].line, Some(10));
    }

    #[test]
    fn bare_exception_mentions_without_frames_stay_silent() {
        // A stray class-name mention followed by ordinary output
        // must not surface as a location-less problem (#398).
        let text = "\
com.example.SomeExceptionalHandler helps parsing
BUILD SUCCESSFUL in 2s
";
        assert!(
            parse_problems(text).is_empty(),
            "{:?}",
            parse_problems(text)
        );
        // `ExceptionalHandler` fails the suffix rule; a real bare
        // header at EOF with no frames is dropped too.
        let text = "java.lang.IllegalStateException: never thrown\n";
        assert!(parse_problems(text).is_empty());
        // Ordinary lookalikes: log lines (spaces in the head),
        // javac lines, and non-dotted Python-style headers.
        for text in [
            "2026-12-15 INFO  com.example.FailureException - retrying\n",
            "/home/dev/aoc/Day01.java:14: error: ';' expected\n",
            "ZeroDivisionError: division by zero\n",
            "FAILURE: Build failed with an exception.\n",
        ] {
            let problems = parse_problems(text);
            assert!(
                problems
                    .iter()
                    .all(|p| p.kind != MatcherKind::Java || p.file.is_some()),
                "{text:?} -> {problems:?}"
            );
        }
        // …and the javac line still parses as its own diagnostic.
        let problems = parse_problems("/home/dev/aoc/Day01.java:14: error: ';' expected\n");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].line, Some(14));
    }

    #[test]
    fn gradle_failure_block_becomes_location_less_problem() {
        let problems = parse_problems(GRADLE_COMPILE_FAILURE);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Error);
        assert_eq!(problems[0].line, Some(19));
        assert_eq!(problems[1].severity, Severity::Warning);
        let block = &problems[2];
        assert_eq!(block.kind, MatcherKind::Java);
        assert!(!block.has_location());
        assert_eq!(block.code.as_deref(), Some(":compileJava"));
        assert!(
            block.message.contains("Compilation failed"),
            "{}",
            block.message
        );
        assert!(
            block.message.contains("Execution failed for task"),
            "{}",
            block.message
        );
    }

    #[test]
    fn junit_gradle_failure_anchors_at_user_frame() {
        let problems = parse_problems(GRADLE_JUNIT_FAILURE);
        assert_eq!(problems.len(), 2, "{problems:?}");
        let p = &problems[0];
        assert_eq!(p.kind, MatcherKind::Java);
        assert_eq!(p.file.as_deref(), Some("Day01Test.java"));
        assert_eq!(p.line, Some(42));
        assert_eq!(
            p.code.as_deref(),
            Some("org.opentest4j.AssertionFailedError")
        );
        assert!(p.message.contains("Day01Test > part1()"), "{}", p.message);
        assert!(
            p.message.contains("expected: <42> but was: <41>"),
            "{}",
            p.message
        );
        // The Gradle summary block still surfaces, location-less.
        assert_eq!(problems[1].code.as_deref(), Some(":test"));
        assert!(!problems[1].has_location());
    }

    #[test]
    fn junit_console_form_parses() {
        let problems = parse_problems(JUNIT_CONSOLE);
        assert_eq!(problems.len(), 1, "{problems:?}");
        let p = &problems[0];
        assert_eq!(p.file.as_deref(), Some("Day01Test.java"));
        assert_eq!(p.line, Some(42));
        assert!(p.message.contains("part1"), "{}", p.message);
        assert!(
            p.message.contains("expected: <42> but was: <41>"),
            "{}",
            p.message
        );
    }

    #[test]
    fn junit_short_console_format_anchors_each_failure() {
        let problems = parse_problems(GRADLE_JUNIT_SHORT_FAILURE);
        // One located problem per FAILED block, plus the location-less
        // `:test` summary from the `* What went wrong:` block.
        assert_eq!(problems.len(), 4, "{problems:?}");
        let cases = [
            (
                "Day02Test > npe(): java.lang.NullPointerException",
                "java.lang.NullPointerException",
                "Day02Test.java",
                15,
            ),
            (
                "Day02Test > boom(): java.lang.IllegalStateException",
                "java.lang.IllegalStateException",
                "Day02Test.java",
                9,
            ),
            (
                "Day01Test > part1(): org.opentest4j.AssertionFailedError",
                "org.opentest4j.AssertionFailedError",
                "Day01Test.java",
                8,
            ),
        ];
        for (problem, (message, code, file, line)) in problems.iter().zip(cases) {
            assert_eq!(problem.severity, Severity::Error);
            assert_eq!(problem.kind, MatcherKind::Java);
            assert_eq!(problem.message, message);
            assert_eq!(problem.code.as_deref(), Some(code));
            assert_eq!(problem.file.as_deref(), Some(file));
            assert_eq!(problem.line, Some(line));
            assert_eq!(problem.col, None);
        }
        let summary = &problems[3];
        assert!(!summary.has_location(), "{summary:?}");
        assert_eq!(summary.code.as_deref(), Some(":test"));
    }

    #[test]
    fn junit_short_format_keeps_an_optional_message() {
        let text = "Day02Test > boom() FAILED\n    java.lang.IllegalStateException: boom goes here at Day02Test.java:9\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(
            problems[0].message,
            "Day02Test > boom(): java.lang.IllegalStateException: boom goes here"
        );
        assert_eq!(problems[0].line, Some(9));
    }

    #[test]
    fn junit_short_format_rejects_non_jvm_and_framework_only_lines() {
        // A native/unknown-source location or a non-JVM file must not
        // anchor (same conservative rule as the frame anchor).
        for text in [
            "Day01Test > part1() FAILED\n    org.opentest4j.AssertionFailedError at Native Method\n",
            "Day01Test > part1() FAILED\n    org.opentest4j.AssertionFailedError at notes.txt:8\n",
            "Day01Test > part1() FAILED\n    some helper at Day01Test.java:8\n",
        ] {
            let problems = parse_problems(text);
            assert!(
                problems.iter().all(|p| !p.has_location()),
                "{text:?} -> {problems:?}"
            );
        }
    }

    #[test]
    fn junit_failure_without_user_frame_still_emits() {
        let text = "\
Day01Test > part2() FAILED
    org.opentest4j.AssertionFailedError: expected: <7> but was: <6>
        at org.junit.jupiter.api.Assertions.fail(Assertions.java:112)

BUILD FAILED in 1s
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(!problems[0].has_location());
        assert_eq!(
            problems[0].code.as_deref(),
            Some("org.opentest4j.AssertionFailedError")
        );
        assert!(
            problems[0].message.contains("part2"),
            "{}",
            problems[0].message
        );
    }

    #[test]
    fn kotlin_e_w_lines_parse_with_url_decoding() {
        let problems = parse_problems(KOTLIN_DSL);
        assert_eq!(problems.len(), 2, "{problems:?}");
        let err = &problems[0];
        assert_eq!(err.severity, Severity::Error);
        assert_eq!(err.kind, MatcherKind::Java);
        assert_eq!(
            err.file.as_deref(),
            Some("/Users/Will Craig/aoc/build.gradle.kts")
        );
        assert_eq!((err.line, err.col), (Some(12), Some(5)));
        assert_eq!(err.message, "Unresolved reference: repositories");
        assert_eq!(problems[1].severity, Severity::Warning);
        assert_eq!((problems[1].line, problems[1].col), (Some(3), Some(9)));
    }

    #[test]
    fn kotlin_colonless_daemon_forms_keep_the_column() {
        // Space form (no colon after the column), as Gradle's
        // Kotlin daemon prints it.
        let space = parse_problems(
            "e: file:///home/dev/aoc/src/main/kotlin/Main.kt:7:13 Unresolved reference: solve\n",
        );
        assert_eq!(space.len(), 1, "{space:?}");
        assert_eq!(space[0].severity, Severity::Error);
        assert_eq!(
            space[0].file.as_deref(),
            Some("/home/dev/aoc/src/main/kotlin/Main.kt")
        );
        assert_eq!((space[0].line, space[0].col), (Some(7), Some(13)));
        assert_eq!(space[0].message, "Unresolved reference: solve");

        // Parenthesised form from Android/Gradle Kotlin logs.
        let paren = parse_problems(
            "e: /home/dev/aoc/app/src/main/java/com/example/MainActivity.kt: (18, 30): Unresolved reference: foo\n\
             w: /home/dev/aoc/Main.kt: (3, 9) unused variable\n",
        );
        assert_eq!(paren.len(), 2, "{paren:?}");
        assert_eq!((paren[0].line, paren[0].col), (Some(18), Some(30)));
        assert!(
            paren[0].message.contains("Unresolved reference"),
            "{}",
            paren[0].message
        );
        assert_eq!(paren[1].severity, Severity::Warning);
        assert_eq!((paren[1].line, paren[1].col), (Some(3), Some(9)));

        // The colon form is unchanged (the space scan must not
        // steal it: `:` follows the column there).
        let colon = parse_problems("e: /home/dev/aoc/Main.kt:7:13: Unresolved reference: solve\n");
        assert_eq!(colon.len(), 1, "{colon:?}");
        assert_eq!((colon[0].line, colon[0].col), (Some(7), Some(13)));
    }

    #[test]
    fn javac_cannot_find_symbol_multiline_detail() {
        // The location line is the diagnostic; the indented
        // symbol/location detail lines that follow are context
        // furniture, not new problems.
        let text = "\
/home/dev/aoc/src/main/java/aoc/Day01.java:14: error: cannot find symbol
        return total + missing;
                       ^
  symbol:   variable missing
  location: class Day01
1 error
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].line, Some(14));
        assert!(
            problems[0].message.contains("cannot find symbol"),
            "{}",
            problems[0].message
        );
        assert_eq!(problems[0].kind, MatcherKind::Java);
        // The caret line pins the column (23 spaces + `^` -> col
        // 24, under `missing` in the snippet) with the snippet kept
        // as context (#397).
        assert_eq!(problems[0].col, Some(24));
        assert_eq!(
            problems[0].context,
            vec![
                "        return total + missing;".to_string(),
                "                       ^".to_string(),
            ]
        );
    }

    #[test]
    fn javac_caret_line_derives_column_and_context() {
        let text = "\
/home/dev/aoc/src/Day01.java:14: error: illegal start of expression
        int x = ;
                ^
1 error
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        // 16 spaces before the caret: column 17 (the `;`).
        assert_eq!(problems[0].col, Some(17));
        assert_eq!(problems[0].line, Some(14));
        assert_eq!(problems[0].severity, Severity::Error);
        assert_eq!(problems[0].context[0], "        int x = ;", "{problems:?}");
        // Warnings derive the column too.
        let warn = "\
/home/dev/aoc/src/Day01.java:3: warning: [deprecation] old() has been deprecated
        old();
        ^
";
        let problems = parse_problems(warn);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Warning);
        assert_eq!(problems[0].col, Some(9));
    }

    #[test]
    fn javac_caret_column_is_char_units_not_javac_utf16() {
        // Recorded javac 21 shapes (#681): the caret line pads by
        // UTF-16 code units, `Problem.col` must be the char column.
        // Emoji before the error: char col 28, javac caret col 30
        // (29 spaces) — the old char-count-of-caret-line code
        // emitted 30 and jump-to-error landed inside `totl`.
        let snippet = "        Object o = \"\u{1f600}\u{1f600}x\" + totl;";
        let text = format!(
            "/aoc/src/main/java/Day15.java:3: error: cannot find symbol\n{snippet}\n{}^\n1 error\n",
            " ".repeat(29)
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(28), "{problems:?}");
        assert_eq!(problems[0].context[0], snippet);

        // CJK discriminator: char col 28 and UTF-16 col 28 agree, but
        // byte col (32) and display col (32) do not — javac pads 27
        // spaces, so only a UTF-16-based conversion stays at 28.
        let snippet = "        Object o = \"\u{4e2d}\u{6587}x\" + totl;";
        let text = format!(
            "/aoc/src/main/java/Day15.java:3: error: cannot find symbol\n{snippet}\n{}^\n1 error\n",
            " ".repeat(27)
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(28), "{problems:?}");

        // Tab-indented line: the caret line carries the tab through,
        // and a tab is one char (and one UTF-16 unit) on both sides.
        // `totl` is char 17; the caret line is tab + 15 spaces + `^`.
        let snippet = "\treturn tota1 + totl;";
        let text = format!(
            "/aoc/src/main/java/Day15.java:5: error: cannot find symbol\n{snippet}\n\t{}^\n1 error\n",
            " ".repeat(15)
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(17), "{problems:?}");

        // Missing-`;` shape: the caret sits past the snippet end
        // (javac pads 22 spaces for a 22-char snippet), clamping to
        // char_len + 1.
        let snippet = "        long total = 0";
        assert_eq!(snippet.chars().count(), 22);
        let text = format!(
            "/aoc/src/main/java/Day15.java:3: error: ';' expected\n{snippet}\n{}^\n1 error\n",
            " ".repeat(22)
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(23), "{problems:?}");

        // The conversion itself: a caret inside a non-BMP char snaps
        // down to that char; no caret yields no column.
        assert_eq!(
            javac_caret_char_col("a\u{1f600}b", " ^"),
            Some(2),
            "caret at UTF-16 offset 1 is inside the emoji (char 2)"
        );
        assert_eq!(javac_caret_char_col("abc", "   "), None);
    }

    #[test]
    fn javac_diagnostic_without_caret_line_keeps_no_column() {
        // Back-to-back diagnostics: the first had no snippet/caret
        // printed (annotation-processing style), so it flushes
        // unchanged when the next diagnostic line arrives.
        let text = "\
/home/dev/aoc/src/Day01.java:10: error: annotation processor exploded
/home/dev/aoc/src/Day02.java:3: error: ';' expected
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].col, None);
        assert!(problems[0].context.is_empty(), "{problems:?}");
        assert_eq!(
            problems[1].file.as_deref(),
            Some("/home/dev/aoc/src/Day02.java")
        );
        // EOF right after the snippet line: finish() flushes.
        let text = "/home/dev/aoc/src/Day01.java:14: error: broken\n        int x = ;\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, None);
        // A blank line between snippet and caret also flushes.
        let text = "/home/dev/aoc/src/Day01.java:14: error: broken\n        int x = ;\n\n                ^\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, None);
    }

    #[test]
    fn javac_caret_applies_only_to_java_files() {
        // Same shape from another toolchain: no holding, no column
        // recovery, and the snippet/caret lines stay inert.
        let text = "\
/home/dev/aoc/src/main.swift:14: error: something broke
        int x = ;
                ^
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, None);
        assert!(problems[0].context.is_empty(), "{problems:?}");
        // ECJ-style lines already carry a column: untouched.
        let text = "\
/home/dev/aoc/src/Day01.java:14:5: error: The method foo() is undefined
        foo();
        ^^^
";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(5));
    }

    #[test]
    fn javac_caret_survives_arbitrary_chunk_splits() {
        // The held diagnostic completes only at the caret line,
        // however the stream was chunked (#397 streaming invariant).
        let text = "/home/dev/aoc/src/Day01.java:14: error: illegal start of expression\n        int x = ;\n                ^\n1 error\n";
        let mut parser = ProblemParser::for_program("gradlew");
        let mut got = Vec::new();
        for chunk in text.as_bytes().chunks(7) {
            got.extend(parser.feed(std::str::from_utf8(chunk).unwrap()));
        }
        got.extend(parser.finish());
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].col, Some(17));
        assert_eq!(got, parse_problems(text));
    }

    #[test]
    fn printed_col_conversion_units() {
        // Direct walks (#683): display (tabstop 8, wide = 2,
        // combining = 0), byte and UTF-16 units all land on the
        // same char semantics — snap down inside a multi-unit
        // char, clamp past the end (the javac caret rules).
        let d = PrintedColUnit::Display;
        let b = PrintedColUnit::Byte;
        let u = PrintedColUnit::Utf16;
        // Tabs: `\t\tx` — x is char 3 at display col 17 (two
        // tabstop advance of 8); display col 9 is the second tab.
        assert_eq!(printed_col_to_char_col("\t\tx", 17, d), 3);
        assert_eq!(printed_col_to_char_col("\t\tx", 9, d), 2);
        assert_eq!(printed_col_to_char_col("\t\tx", 1, d), 1);
        // Wide char: `a中b` — 中 is char 2 spanning display 2..=3.
        assert_eq!(printed_col_to_char_col("a\u{4e2d}b", 2, d), 2);
        assert_eq!(
            printed_col_to_char_col("a\u{4e2d}b", 3, d),
            2,
            "inside the wide char snaps down"
        );
        assert_eq!(printed_col_to_char_col("a\u{4e2d}b", 4, d), 3);
        // Combining mark is zero-width: `e` + mark share display
        // cell 1, so x is display col 2. A printed col at that
        // cell snaps down to the first char starting there (the
        // mark, char 2 — zero-width boundaries are ambiguous in
        // the source, and no separator can intervene in real
        // code); display col 3 is past `x`, clamped to len + 1.
        assert_eq!(printed_col_to_char_col("e\u{301}x", 2, d), 2);
        assert_eq!(printed_col_to_char_col("e\u{301}x", 3, d), 4);
        // Byte: `aéx` — é is bytes 2..=3 in 1-based byte cols.
        assert_eq!(
            printed_col_to_char_col("a\u{e9}x", 3, b),
            2,
            "trailing byte snaps down"
        );
        assert_eq!(printed_col_to_char_col("a\u{e9}x", 4, b), 3);
        assert_eq!(
            printed_col_to_char_col("\treturn totl;", 9, b),
            9,
            "tab is one byte"
        );
        // UTF-16: `a😀x` — emoji is the second surrogate pair unit.
        assert_eq!(
            printed_col_to_char_col("a\u{1f600}x", 3, u),
            2,
            "inside the pair snaps down"
        );
        assert_eq!(printed_col_to_char_col("a\u{1f600}x", 4, u), 3);
        // Past the end clamps to char_len + 1; empty source is 1.
        assert_eq!(printed_col_to_char_col("ab", 99, d), 3);
        assert_eq!(printed_col_to_char_col("ab", 3, d), 3);
        assert_eq!(printed_col_to_char_col("", 5, u), 1);
        assert_eq!(printed_col_to_char_col("", 1, b), 1);
    }

    #[test]
    fn gcc_display_cols_convert_to_char_cols_over_the_snippet() {
        // Real gcc 16 output shapes (#683; gcc 13 ground truth in
        // the issue agrees): the header carries the *display*
        // column, the gutter snippet the source. CJK prefix:
        // char 35, byte 39, display 37 — gcc prints 37.
        let cjk_snippet = "    const char *s = \"\u{4e2d}\u{6587}x\"; return totl;";
        let gutter = format!("    3 | {cjk_snippet}");
        let gutter_caret = format!("      |{}^~~~", " ".repeat(37));
        let text = format!(
            "src/main.c: In function \u{2018}main\u{2019}:\n\
             src/main.c:3:37: error: \u{2018}totl\u{2019} undeclared (first use in this function)\n\
             {gutter}\n{gutter_caret}\n\
             src/main.c:3:37: note: each undeclared identifier is reported only once for each function it appears in\n",
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(
            (problems[0].line, problems[0].col),
            (Some(3), Some(35)),
            "{problems:?}"
        );
        assert_eq!(problems[0].kind, MatcherKind::Clang);
        assert_eq!(
            problems[0].context.len(),
            2,
            "snippet + caret kept as context"
        );
        assert!(
            problems[0].context[0].contains("\u{4e2d}\u{6587}x"),
            "{problems:?}"
        );
        // The note (no snippet of its own in the stream) flushes
        // with its printed column unchanged.
        assert_eq!(problems[1].severity, Severity::Note);
        assert_eq!(problems[1].col, Some(37));

        // Combining marks are zero-width for gcc: char 37 but
        // display 35 — the conversion can also move *forward*.
        let comb_snippet = "    const char *s = \"e\u{301}e\u{301}x\"; return totl;";
        let gutter = format!("    2 | {comb_snippet}");
        let gutter_caret = format!("      |{}^~~~", " ".repeat(35));
        let text = format!(
            "src/main.c:2:35: error: \u{2018}totl\u{2019} undeclared\n\
             {gutter}\n{gutter_caret}\n",
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(37), "{problems:?}");

        // A gutter snippet whose caret line never arrives (the
        // next diagnostic intervenes) still converts: the shape
        // alone identifies gcc's display units.
        let gutter = format!("    3 | {cjk_snippet}");
        let text = format!(
            "src/main.c:3:37: error: \u{2018}totl\u{2019} undeclared\n\
             {gutter}\n\
             src/main.c:4:1: error: next thing broke\n",
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].col, Some(35), "{problems:?}");
        assert_eq!(
            problems[0].context.len(),
            1,
            "gutter line only, no caret seen"
        );
        assert_eq!(problems[1].col, Some(1));
    }

    #[test]
    fn gcc_tab_indented_line_keeps_display_col_documented_limitation() {
        // Real gcc output for a tab-indented line (#683): `totl`
        // is char 9 in the file, gcc prints display 16, and the
        // snippet it prints has the tab *expanded* to 8 spaces.
        // That expanded snippet is byte-identical to the output
        // for a genuinely space-indented line (char 16, also
        // printed 16), so the original char column is not
        // recoverable from the stream — the display column
        // stands, as documented on `Problem::col`.
        let text = "\
src/main.c:2:16: error: \u{2018}totl\u{2019} undeclared (first use in this function)\n\
    2 |         return totl;\n\
      |                ^~~~\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(16), "{problems:?}");
    }

    #[test]
    fn clang_byte_cols_convert_to_char_cols_over_the_snippet() {
        // Clang prints *byte* columns (`SourceManager::
        // getColumnNumber` = byte offset + 1) over a verbatim
        // snippet — so the conversion unit follows the snippet
        // shape, not the matcher (#683). CJK prefix: char 35,
        // display 37, byte 39 — a clang header carries 39.
        let caret = format!("{}^~~~", " ".repeat(36));
        let text = format!(
            "src/main.c:3:39: error: use of undeclared identifier 'totl'\n\
             {snippet}\n{caret}\n",
            snippet = "    const char *s = \"\u{4e2d}\u{6587}x\"; return totl;",
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(35), "{problems:?}");
        assert!(
            problems[0].context[0].contains("\u{4e2d}\u{6587}x"),
            "{problems:?}"
        );

        // Narrow multibyte discriminator: é is char/display 35
        // but byte 37 — clang prints 37 and conversion must give
        // 35 (a display walk would wrongly land on 37).
        let caret = format!("{}^~~~", " ".repeat(34));
        let text = format!(
            "src/main.c:2:37: error: use of undeclared identifier 'totl'\n\
             {snippet}\n{caret}\n",
            snippet = "    const char *s = \"\u{e9}\u{e9}x\"; return totl;",
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(35), "{problems:?}");

        // Tab-indented ASCII line: clang's byte column counts the
        // tab as 1 (char 9), and its snippet expands the tab to
        // spaces — byte-walking the expanded ASCII snippet still
        // yields the original char column (byte offset == char
        // index on both rulers), unlike gcc's display column.
        let caret = format!("{}^~~~", " ".repeat(15));
        let text = format!(
            "src/main.c:2:9: error: use of undeclared identifier 'totl'\n\
             {snippet}\n{caret}\n",
            snippet = "        return totl;",
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(9), "{problems:?}");
    }

    #[test]
    fn verbatim_snippet_with_tabs_converts_as_display_col() {
        // A snippet still containing a real tab was not printed
        // by gcc or clang (both expand tabs before printing):
        // the tab-preserving shape assumed by the #683 sketch
        // carries display columns, and converts over the tab
        // (char 9, display 16) exactly.
        let text = "src/main.c:2:16: error: use of undeclared identifier 'totl'\n\
\treturn totl;\n\
               ^~~~\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(9), "{problems:?}");
        assert_eq!(problems[0].context[0], "\treturn totl;");
    }

    #[test]
    fn clang_diagnostic_without_snippet_flushes_unchanged() {
        // No snippet lines at all (caret diagnostics off, or a
        // bare summary next): the held problem flushes with its
        // printed column, and following lines process normally.
        let text = "\
src/main.c:3:5: warning: unused variable 'y' [-Wunused-variable]\n\
src/main.c:5:9: error: use of undeclared identifier 'z'\n\
1 error generated.\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].col, Some(5));
        assert_eq!(problems[1].col, Some(9));
        assert!(
            problems.iter().all(|p| p.context.is_empty()),
            "{problems:?}"
        );

        // A buffered ordinary line that turns out not to be a
        // snippet is reprocessed, never swallowed: the bare
        // linker error after it still surfaces.
        let text = "\
src/main.c:5:9: error: first boom\n\
ld: error: ld returned 1 exit status\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].col, Some(9));
        assert!(!problems[1].has_location(), "{problems:?}");
        assert!(problems[1].message.contains("ld returned"), "{problems:?}");

        let text = "\
src/main.c:5:9: error: first boom\n\
error: link command failed with exit code 1\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].col, Some(9));
        assert!(!problems[1].has_location(), "{problems:?}");
        assert!(
            problems[1].message.starts_with("link command failed"),
            "{problems:?}"
        );

        // EOF immediately after the header: finish() flushes.
        let problems = parse_problems("src/main.c:5:9: error: first boom\n");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(9));
    }

    #[test]
    fn held_clang_survives_arbitrary_chunk_splits() {
        // The held diagnostic completes only at the caret line,
        // however the stream was chunked (#683 streaming
        // invariant, gcc shape).
        let snippet = "    const char *s = \"\u{4e2d}\u{6587}x\"; return totl;";
        let gutter = format!("    3 | {snippet}");
        let gutter_caret = format!("      |{}^~~~", " ".repeat(37));
        let text = format!(
            "src/main.c:3:37: error: \u{2018}totl\u{2019} undeclared\n\
             {gutter}\n{gutter_caret}\n",
        );
        let mut parser = ProblemParser::for_program("gcc");
        let mut got = Vec::new();
        let mut idx = 0;
        for ch in text.chars() {
            got.extend(parser.feed(&text[idx..idx + ch.len_utf8()]));
            idx += ch.len_utf8();
        }
        got.extend(parser.finish());
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].col, Some(35));
        assert_eq!(got, parse_problems(&text));
    }

    #[test]
    fn tsc_pretty_utf16_cols_convert_to_char_cols_over_the_snippet() {
        // Real tsc 5.9 `--pretty` output (ANSI stripped): header
        // col 38 is UTF-16 (two emoji before `totl`: char 36),
        // snippet verbatim, tilde line confirms. The blank
        // between header and snippet must not flush the hold.
        let tilde = format!("{}~~~~", " ".repeat(39));
        let text = format!(
            "emoji.ts:1:38 - error TS2304: Cannot find name 'totl'.\n\
             \n\
             1 const s = \"\u{1f600}\u{1f600}x\"; const y: number = totl;\n\
             {tilde}\n\
             \n\
             Found 1 error in emoji.ts:1\n",
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(
            (problems[0].line, problems[0].col),
            (Some(1), Some(36)),
            "{problems:?}"
        );
        assert_eq!(problems[0].kind, MatcherKind::Tsc);
        assert_eq!(problems[0].code.as_deref(), Some("TS2304"));
        assert_eq!(
            problems[0].context.len(),
            2,
            "snippet + tilde kept as context"
        );

        // Tab-indented tsc line: the tab is one UTF-16 unit and
        // tsc prints it as one space in the snippet, so char ==
        // UTF-16 == 20 and the conversion is exact.
        let tilde = format!("{}~~~~", " ".repeat(21));
        let text = format!(
            "tab.ts:1:20 - error TS2304: Cannot find name 'totl'.\n\
             \n\
             1  const x: number = totl;\n\
             {tilde}\n",
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(20), "{problems:?}");
    }

    #[test]
    fn tsc_dash_without_pretty_tail_flushes_unchanged() {
        // Dash form with no blank/snippet/tilde after it: held
        // problem flushes unchanged when the next diagnostic
        // arrives (UTF-16 column carried, per `Problem::col`).
        let text = "\
src/main.ts:7:3 - error TS2552: Cannot find name 'foo'.\n\
src/main.ts:9:1 - error TS2304: Cannot find name 'baz'.\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].col, Some(3));
        assert_eq!(problems[1].col, Some(1));
        assert!(
            problems.iter().all(|p| p.context.is_empty()),
            "{problems:?}"
        );
    }

    #[test]
    fn tsc_nonpretty_paren_col_is_utf16_and_carried_verbatim() {
        // Verified against tsc 5.9.3 (#683 audit): piped (the
        // daemon case) tsc prints only the paren form with a
        // UTF-16 column — emoji prefix: char 36, UTF-16 38, and
        // 38 is what it prints — and no snippet follows to
        // convert against. The paren form therefore emits at
        // once carrying UTF-16 units, as documented on
        // `Problem::col`; only `--pretty` streams convert.
        let text = "emoji.ts(1,38): error TS2304: Cannot find name 'totl'.\n";
        let problems = parse_problems(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].col, Some(38), "{problems:?}");
        assert!(problems[0].context.is_empty());
    }

    #[test]
    fn kotlin_script_line_and_caret_parse() {
        let problems = parse_problems(KOTLIN_SCRIPT);
        assert_eq!(problems.len(), 2, "{problems:?}");
        let script = &problems[0];
        assert_eq!(script.kind, MatcherKind::Java);
        assert_eq!(script.line, Some(12));
        assert_eq!(script.file, None);
        assert_eq!(script.message, "Unresolved reference: repositories");
        assert!(
            problems[1].message.contains("Script compilation errors"),
            "{}",
            problems[1].message
        );
    }

    #[test]
    fn zero_positions_are_dropped_not_emitted() {
        // Fuzz-found (#673): `Line 0:` produced `line: Some(0)` on
        // the script-caret problem (0 is the toolchains' "unknown"
        // sentinel, never a 1-based position). The problem itself
        // is kept, location-less — mirroring `Problem::located`.
        let text = KOTLIN_SCRIPT.replace("Line 12:", "Line 0:");
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].line, None);
        assert_eq!(problems[0].message, "Unresolved reference: repositories");

        // Same sentinel in a `* Where:` header column: the header
        // still locates the block summary by file/line, but a
        // column of 0 must not survive.
        let text = "\
FAILURE: Build failed with an exception.

* Where:
Build file '/home/dev/aoc/build.gradle' line: 11, column: 0

* What went wrong:
Could not compile build file '/home/dev/aoc/build.gradle'.

* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 3s
";
        let problems = parse_problems(text);
        assert!(
            problems
                .iter()
                .all(|p| p.line.is_none_or(|n| n > 0) && p.col.is_none_or(|c| c > 0)),
            "zero position survived: {problems:?}"
        );
        let located = problems
            .iter()
            .find(|p| p.file.as_deref() == Some("/home/dev/aoc/build.gradle"))
            .expect("block summary located by the * Where: header");
        assert_eq!(located.line, Some(11));
        assert_eq!(located.col, None);
    }

    #[test]
    fn groovy_gradle_script_line_parses() {
        let problems = parse_problems("/home/dev/aoc/build.gradle: 5: unexpected token: @\n");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(
            problems[0].file.as_deref(),
            Some("/home/dev/aoc/build.gradle")
        );
        assert_eq!(problems[0].line, Some(5));
        assert_eq!(problems[0].severity, Severity::Error);
    }

    #[test]
    fn groovy_quoted_script_diag_parses_with_column() {
        let problems = parse_problems(GROOVY_SCRIPT_ERROR);
        assert_eq!(problems.len(), 2, "{problems:?}");
        let diag = &problems[0];
        assert_eq!(diag.kind, MatcherKind::Java);
        assert_eq!(diag.severity, Severity::Error);
        assert_eq!(diag.file.as_deref(), Some("/home/dev/aoc/build.gradle"));
        assert_eq!((diag.line, diag.col), (Some(11), Some(18)));
        assert_eq!(diag.message, "Invalid octal number");
        // The block summary remains, and the `* Where:` header is
        // consumed by the diagnostic — it must not locate the summary.
        let summary = &problems[1];
        assert!(!summary.has_location(), "{summary:?}");
        assert!(
            summary.message.contains("Could not compile build file"),
            "{}",
            summary.message
        );
    }

    #[test]
    fn groovy_settings_file_diag_parses() {
        let problems = parse_problems(GROOVY_SETTINGS_ERROR);
        assert_eq!(problems.len(), 2, "{problems:?}");
        let diag = &problems[0];
        assert_eq!(diag.file.as_deref(), Some("/home/dev/aoc/settings.gradle"));
        assert_eq!((diag.line, diag.col), (Some(3), Some(1)));
        assert_eq!(diag.message, "Unexpected input: 'thisIsNotGroovy('");
        assert!(!problems[1].has_location(), "{:?}", problems[1]);
    }

    #[test]
    fn groovy_where_header_locates_evaluation_error() {
        let problems = parse_problems(GROOVY_EVAL_ERROR);
        assert_eq!(problems.len(), 1, "{problems:?}");
        let prob = &problems[0];
        assert_eq!(prob.kind, MatcherKind::Java);
        assert_eq!(prob.file.as_deref(), Some("/home/dev/aoc/build.gradle"));
        assert_eq!(prob.line, Some(18));
        assert_eq!(prob.col, None);
        assert!(
            prob.message.contains("Could not find method frobnicate()"),
            "{}",
            prob.message
        );
    }

    #[test]
    fn groovy_where_header_is_consumed_once() {
        // Two failures back to back: only the first block inherits
        // the `* Where:` location; the second stays location-less.
        let text = format!(
            "{GROOVY_EVAL_ERROR}\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nA problem occurred evaluating root project 'aoc'.\n> Could not find method again() for arguments [].\n\nBUILD FAILED in 1s\n"
        );
        let problems = parse_problems(&text);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].has_location(), "{:?}", problems[0]);
        assert!(!problems[1].has_location(), "{:?}", problems[1]);
    }

    #[test]
    fn gradle_success_output_is_silent() {
        assert!(parse_problems(GRADLE_SUCCESS).is_empty());
    }

    #[test]
    fn ansi_colour_does_not_change_results() {
        let colored = "\u{1b}[1m\u{1b}[31merror\u{1b}[0m[E0308]: mismatched types\n  \u{1b}[36m-->\u{1b}[0m src/main.rs:4:13\n";
        let plain = "error[E0308]: mismatched types\n  --> src/main.rs:4:13\n";
        assert_eq!(parse_problems(colored), parse_problems(plain));
        // OSC hyperlinks (cargo/rustc can emit) are stripped too.
        let linked =
            "\u{1b}]8;;http://example.com\u{1b}\\src/main.rs:4:13: error: boom\u{1b}]8;;\u{1b}\\\n";
        let problems = parse_problems(linked);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].file.as_deref(), Some("src/main.rs"));
    }

    #[test]
    fn crlf_and_cr_progress_lines() {
        let problems =
            parse_problems("src/main.c:1:1: error: first\r\nsrc/main.c:2:1: error: second\r\n");
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].message, "first");
        // A CR rewrite keeps only the final segment of the line.
        let progress = parse_problems("noise\rsrc/main.c:3:1: error: third\n");
        assert_eq!(progress.len(), 1, "{progress:?}");
        assert_eq!(progress[0].message, "third");
    }

    #[test]
    fn kind_filtering_and_for_program_sets() {
        assert_eq!(MatcherKind::for_program("cargo"), [MatcherKind::Rust]);
        assert_eq!(
            MatcherKind::for_program("python3.12"),
            [MatcherKind::Python]
        );
        assert_eq!(MatcherKind::for_program("clang++-17"), [MatcherKind::Clang]);
        assert_eq!(MatcherKind::for_program("./gradlew"), [MatcherKind::Java]);
        assert_eq!(MatcherKind::for_program("swiftc"), [MatcherKind::Swift]);
        assert_eq!(MatcherKind::for_program("mystery-tool").len(), 6);

        // A Swift-only parser does not claim cargo/rustc lines: the
        // `error[E…]` header has no colon-severity shape, the bare
        // `warning:` is not claimed by a single-kind parser, and the
        // `could not compile` summary is suppressed.
        let mut swift_only = ProblemParser::with_kinds([MatcherKind::Swift]);
        swift_only.feed(CARGO_RUSTC);
        swift_only.finish();
        assert!(
            swift_only.problems().is_empty(),
            "{:?}",
            swift_only.problems()
        );

        // A Rust-only parser ignores every *located* Swift line; the
        // one bare `error: link command failed …` line is claimed
        // location-less by the rustc header path (bare `error:` lines
        // are common to all toolchains — parsers are chosen per
        // program via `for_program`, so this only matters on a
        // deliberately mismatched feed).
        let mut rust_only = ProblemParser::with_kinds([MatcherKind::Rust]);
        rust_only.feed(SWIFT);
        rust_only.finish();
        assert!(
            rust_only.problems().iter().all(|p| !p.has_location()),
            "{:?}",
            rust_only.problems()
        );
    }

    #[test]
    fn streaming_chunks_equal_one_shot() {
        for fixture in [
            CARGO_RUSTC,
            SWIFT,
            CLANG,
            GCC,
            PYTHON_TRACEBACK,
            TSC_PAREN,
            TSC_PRETTY,
            JAVA_TRACE,
            GRADLE_COMPILE_FAILURE,
            GRADLE_JUNIT_FAILURE,
            GRADLE_JUNIT_SHORT_FAILURE,
            GROOVY_SCRIPT_ERROR,
            GROOVY_SETTINGS_ERROR,
            GROOVY_EVAL_ERROR,
            JUNIT_CONSOLE,
            KOTLIN_DSL,
            KOTLIN_SCRIPT,
        ] {
            let expected = parse_problems(fixture);
            // Awkward splits: 1 byte at a time (also splits UTF-8 in
            // GCC fixture only if fed lossily — str chunks here are
            // char-boundary safe because we slice on char indices).
            let mut parser = ProblemParser::default();
            let mut idx = 0;
            for ch in fixture.chars() {
                parser.feed(&fixture[idx..idx + ch.len_utf8()]);
                idx += ch.len_utf8();
            }
            parser.finish();
            assert_eq!(
                parser.problems(),
                expected.as_slice(),
                "fixture: {fixture:.40}…"
            );
        }
    }

    #[test]
    fn strip_ansi_cases() {
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("\u{1b}[31merror\u{1b}[0m"), "error");
        assert_eq!(strip_ansi("\u{1b}[1;38;5;196mbold red\u{1b}[m"), "bold red");
        assert_eq!(strip_ansi("a\u{1b}"), "a");
        assert_eq!(strip_ansi("\u{1b}(Bxyz"), "xyz");
        assert_eq!(
            strip_ansi("\u{1b}]8;;uri\u{07}link\u{1b}]8;;\u{1b}\\end"),
            "linkend"
        );
        // Escape branches must not leave the cursor mid-character
        // (regression: ESC + lead byte of a multi-byte char panicked
        // slicing the next verbatim run; found by problem_match fuzz).
        assert_eq!(strip_ansi("\u{1b}\u{e9}x"), "x");
        assert_eq!(strip_ansi("\u{1b}(\u{e9}x"), "x");
        assert_eq!(strip_ansi("\u{1b}[\u{e9}mx"), "x");
        // Idempotent.
        let once = strip_ansi("\u{1b}[31mx\u{1b}[0m");
        assert_eq!(strip_ansi(&once), once);
    }

    #[test]
    fn zero_positions_normalised() {
        let problems = parse_problems("<unknown>:0: error: something broke\n");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].file, None);
        assert_eq!(problems[0].line, None);
    }

    #[test]
    fn reset_clears_state() {
        let mut parser = ProblemParser::default();
        parser.feed("error[E1]: boom\n  --> a.rs:1:1\npartial-no-newline");
        assert_eq!(parser.problems().len(), 1);
        parser.reset();
        assert!(parser.problems().is_empty());
        parser.feed("src/a.c:2:3: error: again\n");
        parser.finish();
        assert_eq!(parser.problems().len(), 1);
        assert_eq!(parser.problems()[0].kind, MatcherKind::Clang);
    }

    mod prop {
        use super::{parse_problems, strip_ansi, ProblemParser};
        use tear_pbt::prelude::*;

        /// Arbitrary text never panics, and every emitted problem
        /// obeys the field invariants the UI relies on.
        #[test]
        fn arbitrary_text_never_panics_and_problems_are_well_formed() {
            property(gens::string().max_len(4096), |_cx, text: String| {
                let problems = parse_problems(&text);
                for p in &problems {
                    prop_assert!(p.line.is_none_or(|n| n > 0), "line {p:?}");
                    prop_assert!(p.col.is_none_or(|n| n > 0), "col {p:?}");
                    if let Some(f) = &p.file {
                        prop_assert!(!f.is_empty(), "empty file {p:?}");
                        prop_assert!(!f.contains('\n'), "file newline {p:?}");
                    }
                    prop_assert!(!p.message.contains('\n'), "message newline {p:?}");
                    prop_assert!(p.context.len() <= 16, "context cap {p:?}");
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// Chunked feeding (any split points on char boundaries)
        /// yields exactly the one-shot result, context included.
        #[test]
        fn chunked_feed_equals_one_shot() {
            const CHARS: &[char] = &[
                'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p',
                'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', 'A', 'B', 'C', 'D', 'E', 'F',
                'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O', 'P', 'Q', 'R', 'S', 'T', 'U', 'V',
                'W', 'X', 'Y', 'Z', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', ' ', ':',
                ',', '.', '-', '[', ']', '(', ')', '\'', '"', '/', '\n', '\t',
            ];
            let part = gens::string_of(gens::constant_from(CHARS.iter().copied()), 1..=12);
            property(gens::vec(part, 0..24), |_cx, parts: Vec<String>| {
                let text: String = parts.concat();
                let expected = parse_problems(&text);
                let mut parser = ProblemParser::default();
                for part in &parts {
                    parser.feed(part);
                }
                parser.finish();
                prop_assert_eq!(parser.problems(), expected.as_slice());
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// strip_ansi output never contains ESC and is a fixed point.
        #[test]
        fn strip_ansi_total_and_idempotent() {
            property(gens::string().max_len(512), |_cx, text: String| {
                let once = strip_ansi(&text);
                prop_assert!(!once.contains('\u{1b}'), "ESC survived: {once:?}");
                prop_assert_eq!(strip_ansi(&once), once);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
